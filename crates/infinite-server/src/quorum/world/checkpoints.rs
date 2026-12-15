//! Per-map application images. Role archives have independent health and timing.
use super::*;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointState {
    Pending, Skipped, Confirmed, Application, InvalidSize, Missing, Unavailable, Unconfirmed, Overdue,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckpointHealth {
    pub slot: u16,
    pub map: u32,
    pub channel: u16,
    pub required: bool,
    pub state: CheckpointState,
    /// Age of the last complete image checked against the majority in this
    /// generation. No estimate of a previous primary's wall clock is made.
    pub confirmed_age_ms: Option<u64>,
    pub consecutive_failures: u64,
}

impl CheckpointHealth {
    pub fn blocks_release(&self) -> bool {
        use CheckpointState::*;
        match self.state {
            Confirmed => false,
            Pending | Skipped => self.required,
            _ => true,
        }
    }
}

struct Sample {
    state: CheckpointState,
    observed: Instant,
    confirmed: Option<Instant>,
    failures: u64,
}

pub(super) struct Checkpoints {
    slots: Arc<Vec<ArchiveSpec>>,
    required: Vec<bool>,
    samples: Mutex<Vec<Sample>>,
    period: Duration,
}

impl Checkpoints {
    pub fn new(slots: Arc<Vec<ArchiveSpec>>, required: Vec<bool>, period: Duration) -> Self {
        let now = Instant::now();
        let samples = slots.iter().map(|_| Sample {
            state: CheckpointState::Pending, observed: now, confirmed: None, failures: 0,
        }).collect();
        Self { slots, required, period, samples: Mutex::new(samples) }
    }

    fn record(&self, index: usize, state: CheckpointState) -> bool {
        use CheckpointState::*;
        let mut samples = self.samples.lock().unwrap();
        let s = &mut samples[index];
        s.observed = Instant::now();
        match state {
            Confirmed => {
                s.confirmed = Some(s.observed);
                s.failures = 0;
            }
            // Declining to supply a new image cannot repair a failed save.
            Skipped if s.failures > 0 => return false,
            Skipped => {}
            _ => s.failures = s.failures.saturating_add(1),
        }
        s.state = state;
        true
    }

    pub fn snapshot(&self) -> Vec<CheckpointHealth> {
        let samples = self.samples.lock().unwrap();
        let now = Instant::now();
        let overdue = (self.period * 2).max(Duration::from_secs(2));
        self.slots.iter().enumerate().map(|(i, a)| {
            let s = &samples[i];
            CheckpointHealth {
                slot: a.slot, map: a.map.0, channel: a.channel.0,
                required: self.required[i],
                state: if s.failures == 0 && now.duration_since(s.observed) > overdue {
                    CheckpointState::Overdue
                } else { s.state },
                confirmed_age_ms: s.confirmed.map(|t| now.duration_since(t).as_millis() as u64),
                consecutive_failures: s.failures,
            }
        }).collect()
    }

    pub fn first_delay(&self) -> Duration {
        if self.required.contains(&true) { Duration::ZERO } else { self.period }
    }

    pub async fn capture(&self, host: &Arc<UnifiedEdgeHost>, fence: &Fence, images: &mut Images)
        -> Result<(), Error>
    {
        use CheckpointState::*;
        let mut failure = None;
        for (i, &a) in self.slots.iter().enumerate() {
            if !fence.ready() { return Err(Error::Stopped); }
            let target = host.clone();
            let result = tokio::task::spawn_blocking(move || {
                target.with_world_map_shard_mut(a.map, a.channel, |shard| shard.world_checkpoint())
            }).await;
            if !fence.ready() { return Err(Error::Stopped); }
            // Only skip errors known to precede all writes. In particular a
            // failed commit can leave the shared operation sequence uncertain.
            let (state, reason) = match result {
                Ok(Some(Err(e))) => (Application, e),
                Ok(Some(Ok(None))) if self.required[i] =>
                    (Missing, "required application image missing".into()),
                Ok(Some(Ok(None))) => {
                    if self.record(i, Skipped) { continue; }
                    failure.get_or_insert_with(|| Error::Archive(format!("slot {} still unconfirmed", a.slot)));
                    continue;
                }
                Ok(Some(Ok(Some(bytes)))) if !(1..=images::LIMIT).contains(&bytes.len()) =>
                    (InvalidSize, "invalid application image size".into()),
                Ok(Some(Ok(Some(bytes)))) => {
                    if let Err(error) = images.save(a.slot, &bytes).await {
                        self.record(i, Unconfirmed);
                        return Err(error);
                    }
                    if !fence.ready() { return Err(Error::Stopped); }
                    self.record(i, Confirmed);
                    continue;
                }
                _ => {
                    self.record(i, Unavailable);
                    return Err(Error::Stopped);
                }
            };
            self.record(i, state);
            failure.get_or_insert_with(|| Error::Archive(format!("slot {}: {reason}", a.slot)));
        }
        failure.map_or(Ok(()), Err)
    }
}

#[test]
fn overdue_is_detected_without_a_completed_callback() {
    use infinite_cluster::{MapId,ChannelId};
    let slots = vec![ArchiveSpec {slot: 2, map: MapId(18), channel: ChannelId::PRIMARY, hash: [7;32]}];
    let tracker = Checkpoints::new(Arc::new(slots),vec![false],Duration::from_secs(10));
    tracker.record(0,CheckpointState::Skipped);
    assert!(!tracker.snapshot()[0].blocks_release());
    tracker.samples.lock().unwrap()[0].observed -= Duration::from_secs(21);
    let m=tracker.snapshot()[0];
    assert_eq!(m.state,CheckpointState::Overdue);
    assert!(m.blocks_release() && m.confirmed_age_ms.is_none());
    tracker.record(0,CheckpointState::Confirmed);
    assert!(!tracker.snapshot()[0].blocks_release());
}
