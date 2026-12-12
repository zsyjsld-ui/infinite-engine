//! Heartbeats and route reads may pass queued image writes. A management
//! callback remains a FIFO fence for registration, handover and recovery.
use super::*;
use std::collections::VecDeque;

pub(super) const FAST_LIMIT: usize = 128;

#[derive(Clone, Copy, Debug, Default)]
pub struct ControlStats {
    pub pending: usize,
    pub peak_pending: usize,
    pub full: u64,
    pub heartbeats: u64,
    pub rejected_heartbeats: u64,
    pub routes: u64,
    pub max_priority_delay: Duration,
    pub max_barrier_delay: Duration,
    pub checkpoints: u64,
}

pub(super) enum Fast {
    Heartbeat(EdgeHeartbeatWire, u64, mpsc::SyncSender<bool>),
    Route(
        MapId,
        Option<ChannelId>,
        mpsc::SyncSender<Option<MapEntryRoute>>,
    ),
}

impl MapSubmitter {
    /// Capture the receipt time at admission, even if a disk operation is in
    /// progress. The reply is false for reports rejected by the director.
    pub fn try_heartbeat(
        &self,
        report: EdgeHeartbeatWire,
    ) -> std::result::Result<mpsc::Receiver<bool>, MapSubmitError> {
        self.priority(|reply| Fast::Heartbeat(report, self.clock.now(), reply))
    }

    /// Query the current confirmed topology. Does not wait for queued map
    /// saves. Use control() when a read depends on a prior write.
    pub fn try_route(
        &self,
        map: MapId,
        preferred: Option<ChannelId>,
    ) -> std::result::Result<mpsc::Receiver<Option<MapEntryRoute>>, MapSubmitError> {
        self.priority(|reply| Fast::Route(map, preferred, reply))
    }

    fn priority<T>(
        &self,
        make: impl FnOnce(mpsc::SyncSender<T>) -> Fast,
    ) -> std::result::Result<mpsc::Receiver<T>, MapSubmitError> {
        use MapSubmitError::*;
        let mut state = self.admission_lock()?;
        if state.control.pending >= FAST_LIMIT {
            state.control.full = state.control.full.saturating_add(1);
            return Err(Full);
        }
        // Each request has exactly one response. A single slot also lets the
        // dispatcher finish if the caller has not yet polled its ticket.
        let (reply, ticket) = mpsc::sync_channel(1);
        let command = Command::Fast(Instant::now(), make(reply));
        state
            .sender
            .as_ref()
            .unwrap()
            .try_send(command)
            .map_err(|err| match err {
                mpsc::TrySendError::Disconnected(_) => Closed,
                mpsc::TrySendError::Full(_) => Full,
            })?;
        state.control.pending += 1;
        state.control.peak_pending = state.control.peak_pending.max(state.control.pending);
        let wake = state.control.pending == 1;
        drop(state);
        // During I/O the dispatcher drains queued commands before sleeping.
        // Only the transition from no pending priority work needs a signal.
        if wake {
            let _ = self.wake.try_send(());
        }
        Ok(ticket)
    }

    fn finish_priority(&self, accepted: Option<bool>, delay: Duration) {
        let mut state = self.state.lock().unwrap();
        state.latencies.priority.push(delay);
        #[cfg(all(test, feature = "fault-injection"))]
        if let Some(samples) = &mut state.priority_samples {
            samples.push(delay);
        }
        let stats = &mut state.control;
        stats.pending -= 1;
        stats.max_priority_delay = stats.max_priority_delay.max(delay);
        let count = match accepted {
            Some(true) => &mut stats.heartbeats,
            Some(false) => &mut stats.rejected_heartbeats,
            None => &mut stats.routes,
        };
        *count = count.saturating_add(1);
    }

    pub fn control_stats(&self) -> ControlStats {
        self.state.lock().unwrap().control
    }

    /// Available after shutdown too. A maintenance error is separate from
    /// receipts for transactions that were already durably committed.
    pub fn checkpoint_error(&self) -> Option<Arc<JournalError>> {
        self.state.lock().unwrap().checkpoint_error.clone()
    }

    pub(super) fn checkpoint_result(&self, result: std::result::Result<bool, JournalError>) {
        match result {
            Ok(false) => {}
            Ok(true) => {
                let mut state = self.state.lock().unwrap();
                state.control.checkpoints = state.control.checkpoints.saturating_add(1);
            }
            Err(error) => {
                let mut state = self.state.lock().unwrap();
                state
                    .checkpoint_error
                    .get_or_insert_with(|| Arc::new(error));
                state.sender.take();
            }
        }
    }

    pub(super) fn drain_checkpoint(&self, c: &mut DurableCluster) {
        if c.journal.background_checkpoint_pending() {
            self.checkpoint_result(c.journal.drain_background_checkpoint().map(|_| true));
        }
    }
}

pub(super) struct Dispatch {
    rx: mpsc::Receiver<Command>,
    writes: VecDeque<Job>,
    fence: Option<(Instant, Control)>,
    remaining: usize,
}

impl Dispatch {
    pub fn new(rx: mpsc::Receiver<Command>) -> Self {
        Self {
            rx,
            writes: VecDeque::new(),
            fence: None,
            remaining: 0,
        }
    }

    pub fn begin(&mut self, c: &mut DurableCluster, client: &MapSubmitter) -> bool {
        self.remaining = FAST_LIMIT;
        if !self.writes.is_empty() || self.fence.is_some() {
            return true;
        }
        // Wake periodically only when a background checkpoint needs polling.
        let first = if c.journal.background_checkpoint_pending() {
            match self.rx.recv_timeout(Duration::from_millis(10)) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => return true,
                Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        } else {
            match self.rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => return false,
            }
        };
        self.accept_ready(first, c, client);
        true
    }

    fn accept_ready(&mut self, cmd: Command, c: &mut DurableCluster, client: &MapSubmitter) {
        if matches!(cmd, Command::Fast(..)) {
            self.remaining -= 1;
        }
        self.accept(
            cmd,
            client,
            &mut c.layout,
            &c.pending_maps,
            &c.pending_leases,
            c.journal.stopped(),
        );
    }

    fn next_command(&mut self) -> Option<Command> {
        if self.fence.is_some() {
            return None;
        }
        self.rx.try_recv().ok()
    }

    pub fn during_io(
        &mut self,
        client: &MapSubmitter,
        layout: &mut Layout,
        maps: &BTreeSet<ChannelKey>,
        leases: &BTreeSet<LeaseId>,
        status: &infinite_store::JournalStatus,
    ) -> bool {
        let Some(cmd) = self.next_command() else {
            return false;
        };
        self.accept(cmd, client, layout, maps, leases, status.stopped());
        true
    }

    // Cap work between writes. While the journal is busy, completion is
    // checked before each command instead, so refilling slots cannot starve it.
    pub fn service(&mut self, c: &mut DurableCluster, client: &MapSubmitter) {
        while self.remaining > 0 {
            let Some(cmd) = self.next_command() else {
                break;
            };
            self.accept_ready(cmd, c, client);
        }
    }

    fn accept(
        &mut self,
        cmd: Command,
        client: &MapSubmitter,
        layout: &mut Layout,
        maps: &BTreeSet<ChannelKey>,
        leases: &BTreeSet<LeaseId>,
        stopped: bool,
    ) {
        match cmd {
            Command::Write(queued, write, reply) => self.writes.push_back(Job {
                write,
                reply: Reply::Single(reply),
                queued,
            }),
            Command::Batch(queued, writes, reply) => {
                let group = std::rc::Rc::new(Group {
                    reply,
                    results: (0..writes.len()).map(|_| Default::default()).collect(),
                });
                self.writes
                    .extend(writes.into_iter().enumerate().map(|(index, write)| Job {
                        write,
                        reply: Reply::Batch(index, group.clone()),
                        queued,
                    }));
            }
            Command::Control(queued, op) => self.fence = Some((queued, op)),
            Command::Fast(queued, request) => {
                let delay = queued.elapsed();
                match request {
                    Fast::Heartbeat(report, received, reply) => {
                        let ok = !stopped && layout.ingest_heartbeat_at(report, received, leases);
                        client.finish_priority(Some(ok), delay);
                        let _ = reply.send(ok);
                    }
                    Fast::Route(map, preferred, reply) => {
                        let route = if stopped {
                            None
                        } else {
                            layout.route(map, preferred, client.now_ms(), maps, leases)
                        };
                        client.finish_priority(None, delay);
                        let _ = reply.send(route);
                    }
                }
            }
        }
    }

    pub fn has_backlog(&self) -> bool {
        !self.writes.is_empty()
    }

    pub fn next_write(&mut self, c: &mut DurableCluster, client: &MapSubmitter) -> Option<Job> {
        self.service(c, client);
        self.writes.pop_front()
    }

    pub fn barrier(&mut self, c: &mut DurableCluster, client: &MapSubmitter) {
        if self.writes.is_empty() {
            if let Some((queued, op)) = self.fence.take() {
                {
                    let mut state = client.state.lock().unwrap();
                    state.control.max_barrier_delay =
                        state.control.max_barrier_delay.max(queued.elapsed());
                }
                op(c, client.now_ms());
            }
        }
    }
}
