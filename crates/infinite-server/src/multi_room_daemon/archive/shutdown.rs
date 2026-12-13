//! A planned stop retains ownership until all offline images are confirmed.
//! No map or topology lock spans an await or a blocking archive flush.
use super::*;

impl MultiRoomEdgeServer {
    pub(crate) fn world_stopping(&self) -> bool { *self.shared.stopping.borrow() }

    /// Unlike try_shutdown, retain the stopped shards for the final application
    /// snapshot. The owning world supervisor drops them after confirmation.
    pub(crate) async fn flush_world_for_stop(&self) -> Result<(),String> {
        self.shared.stopping.send_replace(true);
        for t in &self.tick_tasks { t.thread().unpark(); }
        #[cfg(feature = "webtransport")]
        if let Some(ep) = &self.wt_quinn_endpoint { ep.close(0u32.into(), b"shutdown"); }
        while self.tick_tasks.iter().any(|t| !t.is_finished()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.shared.stopping.closed().await;
        self.shared.pool.lock()?.stop_workers();
        loop {
            if self.shared.pool.lock()?.poll_archive_shutdown()?.is_none() { return Ok(()); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stop network input and simulation, retire archived players (including
    /// reconnect grace) and release map journals only after confirmation.
    /// A timeout or cancellation leaves this host stopped and retryable.
    /// Do not drop it or start a replacement after an error.
    pub async fn try_shutdown(&mut self, limit: Duration) -> Result<(), String> {
        self.shared.stopping.send_replace(true);
        for t in &self.tick_tasks { t.thread().unpark(); }
        #[cfg(feature = "webtransport")]
        if let Some(ep) = self.wt_quinn_endpoint.take() {
            ep.close(0u32.into(), b"shutdown");
        }
        let mut status = String::from("waiting for transports and simulation");
        let work = async {
            // Keep handles in the host across cancellation, even before an
            // accept task first subscribes to the shutdown watch.
            stop_listener(&mut self.accept_task).await;
            #[cfg(feature = "webtransport")]
            stop_listener(&mut self.wt_accept_task).await;
            stop_listener(&mut self.vpc_accept_task).await;
            while self.tick_tasks.iter().any(|t| !t.is_finished()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            for t in self.tick_tasks.drain(..) { let _ = t.join(); }
            self.shared.stopping.closed().await;
            self.shared.pool.lock()?.stop_workers();
            loop {
                let pending = self.shared.pool.lock()?.poll_archive_shutdown()?;
                let Some(reason) = pending else { break };
                status = reason;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // No concurrent mounts after stop. Remove only after *every* group
            // has confirmed its last generation, so a retry retains all maps.
            let maps: Vec<_> = {
                let edge = self.shared.edge.lock().map_err(|_| "edge lock")?;
                let backing = self.shared.world_map_backing_shards.lock().map_err(|_| "map lock")?;
                backing.keys().map(|&(m, c)| (m, c, edge.world_map_epoch(m, c))).collect()
            };
            for (map, channel, epoch) in maps {
                if !self.unmount_open_world_pack_shard(map, channel, epoch.ok_or("missing map epoch")?) {
                    return Err(format!("failed to release map {} channel {}", map.0, channel.0));
                }
            }
            Ok(())
        };
        timeout(limit, work).await.map_err(|_| format!("shutdown timed out: {status}"))?
    }

    /// Wait through temporary storage failures. For a bounded maintenance
    /// window, use try_shutdown on a borrowed host and keep it on failure.
    pub async fn shutdown(mut self) {
        while let Err(e) = self.try_shutdown(Duration::from_secs(30)).await {
            eprintln!("停机尚未完成，保留宿主等待归档确认。{e}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Unload an idle archive, including players in reconnect grace. Fail
    /// closed on active players, timeout, replacement or uncertain publication.
    pub async fn drain_and_unmount_world_map(&self, map: MapId, channel: ChannelId, epoch: u64,
        limit: Duration) -> Result<(), String> {
        let id = self.world_map_shard_id(map, channel).ok_or("map not mounted")?;
        let mut stop = self.shared.stopping.subscribe();
        let mut status = String::from("waiting for map");
        let work = async {
            let mut lease = None;
            loop {
                let pending = {
                    let _change = self.shared.topology.lock().map_err(|_| "topology lock")?;
                    if self.world_map_shard_id(map, channel) != Some(id)
                        || self.shared.edge.lock().map_err(|_| "edge lock")?.world_map_epoch(map, channel) != Some(epoch) {
                        return Err("map changed during archive unload".to_string());
                    }
                    self.with_world_map_shard_mut(map, channel, |s| {
                        if lease.is_none() { lease = Some(s.begin_archive_unload()?); }
                        s.drain_archive_step(false)
                    }).ok_or("map unavailable")??
                };
                let Some(reason) = pending else { break };
                status = reason;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Keep the admission fence through the atomic epoch and cleanliness check.
            if !self.unmount_open_world_pack_shard(map, channel, epoch) {
                return Err("map changed during archive unload".into());
            }
            Ok(())
        };
        until_shutdown(&mut stop, timeout(limit, work)).await?
            .map_err(|_| format!("archive unload timed out: {status}"))?
    }
}

async fn stop_listener(task: &mut Option<JoinHandle<()>>) {
    if let Some(handle) = task.as_mut() { let _ = handle.await; }
    *task = None;
}
