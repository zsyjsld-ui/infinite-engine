//! Read a retired player before entering the simulation turn. A ticket is
//! verified before doing I/O and checked again by the normal admission path.
use super::*;
use crate::world_worker_pool::ArchiveRead;
mod shutdown;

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
        if let Some(gate)=&self.recovery {
            let mut stop=self.stopping.subscribe();
            if !until_shutdown(&mut stop,gate.hello()).await.unwrap_or(false) {
                return Err(EdgeAdmissionError::NodeNotAcceptingNewWorkloads);
            }
            let now=self.now_ms();
            if self.world_fence.as_ref().is_none_or(|f|!f.ready()) ||
                self.consumed_handshakes.lock().map_err(|_|UnknownLease)?.is_replayed(&resume.resume_ticket_mac,now) {
                return Err(UnknownLease);
            }
            ClusterPlacementTicket::verify_scoped_redirect_at(
                &self.cluster_secret,self.node_id,&resume,realm,self.start_unix_ms.saturating_add(now),
            ).map_err(EdgeAdmissionError::Ticket)?;
        }
        match self.lookup_player(MapId(resume.aux_u32), ChannelId(resume.channel_id), resume.epoch,
            ShardAccount::from_parts(resume.account_id, realm))? {
            None => Ok(None),
            Some(ArchiveLookup::Warm(warm)) => Ok(Some(warm)),
            Some(ArchiveLookup::Cold(read)) => self.read_archive(read).await.map(Some),
        }
    }

    pub(super) fn lookup_player(&self, map: MapId, channel: ChannelId, epoch: u64, identity: ShardAccount)
        -> Result<Option<ArchiveLookup>, EdgeAdmissionError> {
        use EdgeAdmissionError::UnknownLease;
        if !self.has_archives.load(Ordering::Acquire) { return Ok(None); }
        if self.edge.lock().map_err(|_| UnknownLease)?.world_map_epoch(map, channel) != Some(epoch) {
            return Err(EdgeAdmissionError::EpochMismatch);
        }
        let id = self.world_map_backing_shards.lock().map_err(|_| UnknownLease)?
            .get(&(map, channel)).copied().ok_or(UnknownLease)?;
        let request = self.pool.lock().map_err(|_| UnknownLease)?.with_shard_mut(id, |s| {
            let Some(shard) = s.as_any_mut().downcast_mut::<BattleWorldShard>() else { return Ok(None) };
            // Do not spend a read permit or decode a cold player we cannot retain.
            shard.check_archive_admission(identity).map_err(|_| UnknownLease)?;
            Ok(shard.archive_read(identity))
        }).ok_or(UnknownLease)?;
        request
    }

    pub(super) async fn read_archive(&self, read: ArchiveRead) -> Result<ArchiveImage, EdgeAdmissionError> {
        use EdgeAdmissionError::UnknownLease;
        // Even cancelled or timed-out handshakes keep their permit until the
        // blocking OS read finishes. No pool, shard or topology lock is held.
        let work = async {
            // A local backlog must not consume the host's remaining slots.
            let local = read.limit.clone().acquire_owned().await.map_err(|_| UnknownLease)?;
            let permit = self.archive_reads.clone().acquire_owned().await.map_err(|_| UnknownLease)?;
            tokio::task::spawn_blocking(move || {
                let _permits = (local, permit);
                read.read()
            }).await.map_err(|_| UnknownLease)
        };
        let mut stop = self.stopping.subscribe();
        until_shutdown(&mut stop, timeout(WS_HANDSHAKE_TIMEOUT, work))
            .await.map_err(|_| UnknownLease)?.map_err(|_| UnknownLease)?
    }
}

impl MultiRoomEdgeServer {
    /// After stopping admission and retiring players, drain a single map.
    /// Neither I/O nor the polling delay runs under the shared pool lock.
    /// Timeout leaves the shard and all pending jobs intact.
    pub async fn flush_world_map_archive(&self, map: MapId, channel: ChannelId, epoch: u64,
        limit: Duration) -> Result<(), String> {
        let id = self.world_map_shard_id(map, channel).ok_or("map not mounted")?;
        let mut stop = self.shared.stopping.subscribe();
        let work = async {
            loop {
                let done = {
                    let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
                    if self.world_map_shard_id(map, channel) != Some(id)
                        || self.shared.edge.lock().map_err(|_| "edge lock")?.world_map_epoch(map, channel) != Some(epoch) {
                        return Err("map changed during archive flush".into());
                    }
                    self.with_world_map_shard_mut(map, channel, |s| {
                        if s.player_count() != 0 || s.pending_retirement_count() != 0 {
                            return Err("retire players before archive flush".into());
                        }
                        s.poll_offline_archive()
                    }).ok_or("map unavailable")??
                };
                if done { return Ok(()); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        until_shutdown(&mut stop, timeout(limit, work)).await?
            .map_err(|_| "map archive flush timed out")?
    }
}

#[cfg(test)]
mod tests;
