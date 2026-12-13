//! Read a retired player before entering the simulation turn. A ticket is
//! verified before doing I/O and checked again by the normal admission path.
use super::*;
use crate::world_worker_pool::ArchiveLookup;

impl EdgeDaemonShared {
    pub(super) async fn prefetch_hello(&self, hello: &[u8]) -> Result<Option<ArchiveImage>, EdgeAdmissionError> {
        use EdgeAdmissionError::UnknownLease;
        if !self.has_archives.load(Ordering::Acquire) { return Ok(None); }
        let (resume, realm) = match decode_cluster_frame(hello) {
            Ok(ClusterWireFrame::ClientRedirectResume(r)) => (r, None),
            Ok(ClusterWireFrame::GuestRedirectResume { resume, home_realm }) => (resume, Some(home_realm)),
            _ => return Ok(None),
        };
        if !resume.is_map_cutover || resume.authority_node_id != self.node_id.0 { return Ok(None); }
        let now = self.now_ms();
        ClusterPlacementTicket::verify_scoped_redirect_at(
            &self.cluster_secret, self.node_id, &resume, realm, self.start_unix_ms.saturating_add(now),
        ).map_err(EdgeAdmissionError::Ticket)?;
        if self.consumed_handshakes.lock().map_err(|_| UnknownLease)?.is_replayed(&resume.resume_ticket_mac, now) {
            return Err(EdgeAdmissionError::Ticket(infinite_cluster::TicketVerifyError::Expired));
        }
        self.prefetch_player(MapId(resume.aux_u32), ChannelId(resume.channel_id), resume.epoch,
            ShardAccount::from_parts(resume.account_id, realm)).await
    }

    pub(super) async fn prefetch_player(&self, map: MapId, channel: ChannelId, epoch: u64, identity: ShardAccount)
        -> Result<Option<ArchiveImage>, EdgeAdmissionError> {
        use EdgeAdmissionError::UnknownLease;
        if !self.has_archives.load(Ordering::Acquire) { return Ok(None); }
        if self.edge.lock().map_err(|_| UnknownLease)?.world_map_epoch(map, channel) != Some(epoch) {
            return Err(EdgeAdmissionError::EpochMismatch);
        }
        let id = self.world_map_backing_shards.lock().map_err(|_| UnknownLease)?
            .get(&(map, channel)).copied().ok_or(UnknownLease)?;
        let request = self.pool.lock().map_err(|_| UnknownLease)?.with_shard_mut(id, |s| {
            s.as_any_mut().downcast_mut::<BattleWorldShard>()?.archive_read(identity)
        }).ok_or(UnknownLease)?;
        let read = match request {
            None => return Ok(None),
            Some(ArchiveLookup::Warm(warm)) => return Ok(Some(warm)),
            Some(ArchiveLookup::Cold(read)) => read,
        };
        // Even cancelled or timed-out handshakes keep their permit until the
        // blocking OS read finishes. No pool, shard or topology lock is held.
        let work = async {
            let permit = self.archive_reads.clone().acquire_owned().await.map_err(|_| UnknownLease)?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                read.read()
            }).await.map(Some).map_err(|_| UnknownLease)
        };
        let mut stop = self.stopping.subscribe();
        until_shutdown(&mut stop, timeout(WS_HANDSHAKE_TIMEOUT, work))
            .await.map_err(|_| UnknownLease)?.map_err(|_| UnknownLease)?
    }
}
