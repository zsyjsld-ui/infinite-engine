//! Keep cold restores off the trunk reader. Futures stay local to this trunk,
//! so closing a socket can never leave a detached admission task running.
use super::*;
use crate::world_worker_pool::ArchiveRead;
use futures_util::{future::BoxFuture, stream::FuturesUnordered};

// Keep room for other maps during a burst of reconnects on one channel.
const MAX_PENDING: usize = 128;
const PER_MAP: usize = 32;

struct Slot {
    map: (MapId, ChannelId),
    identity: ShardAccount,
    cancel: Option<oneshot::Sender<()>>,
}

type Completion = (u64, VpcTrunkFrame, Result<(u64, ArchiveImage), EdgeAdmissionError>);

#[derive(Default)]
pub(super) struct Pending<'a> {
    slots: BTreeMap<u64, Slot>,
    tasks: FuturesUnordered<BoxFuture<'a, Completion>>,
}

impl<'a> Pending<'a> {
    pub fn conflicts(&self, tunnel: u64, identity: ShardAccount) -> bool {
        self.slots.contains_key(&tunnel)
            || self.slots.values().any(|s| s.cancel.is_some() && s.identity == identity)
    }

    pub fn start(&mut self, host: &'a EdgeDaemonShared, tunnel: u64, identity: ShardAccount,
        map: (MapId, ChannelId), frame: VpcTrunkFrame, read: ArchiveRead, order: u64) -> bool {
        if self.slots.len() >= MAX_PENDING || self.slots.values().filter(|s| s.cancel.is_some() && s.map == map).count() >= PER_MAP {
            return false;
        }
        let (cancel, rx) = oneshot::channel();
        self.slots.insert(tunnel, Slot { map, identity, cancel: Some(cancel) });
        self.tasks.push(Box::pin(async move {
            let result = tokio::select! {
                _ = rx => Err(EdgeAdmissionError::UnknownLease),
                result = host.read_archive(read) => result,
            };
            (tunnel, frame, result.map(|image| (order, image)))
        }));
        true
    }

    pub fn cancel(&mut self, tunnel: u64) {
        if let Some(slot) = self.slots.get_mut(&tunnel) {
            slot.cancel.take();
        }
    }

    pub fn is_empty(&self) -> bool { self.slots.is_empty() }

    pub async fn next(&mut self) -> Option<Completion> {
        let result = self.tasks.next().await?;
        let slot = self.slots.remove(&result.0)?;
        // Even if the disk finished at the same time as ClosePlayerTunnel,
        // a processed close takes precedence over the ready result.
        slot.cancel.map(|_| result)
    }
}

// Keep header/body offsets inside the stream when a pending read wins select.
// Cancelling read_vpc_frame halfway through would desynchronise the trunk.
pub(super) fn frames(reader: OwnedReadHalf, body: Vec<u8>, counter: &AtomicU64)
    -> impl futures_util::Stream<Item = Result<VpcTrunkFrame, &'static str>> + '_ {
    futures_util::stream::unfold((reader, body), move |(reader, mut body)| async move {
        let frame = read_vpc_frame(&reader, &mut body, counter).await;
        Some((frame, (reader, body)))
    })
}
