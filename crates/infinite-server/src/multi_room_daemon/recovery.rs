//! Trusted in-process control worker for failed world channels.
//! Call outside the socket executor and simulation callbacks.
use super::{BattleWorldShard, HostedWorldMapShard, MultiRoomEdgeServer, NodeLifecycle};
use crate::{WorldShardSpec, battle_application::BattleApplication};
use infinite_cluster::durable::{
    Authority, ChannelKey, ControlError, DurableCluster, ImageStamp, MapImage,
};
use std::collections::BTreeMap;

#[derive(Debug)]
pub enum RecoveryError {
    Control(ControlError),
    Reconciliation(String),
    Application(String),
    Installation(String),
}

impl From<ControlError> for RecoveryError {
    fn from(e: ControlError) -> Self {
        Self::Control(e)
    }
}

#[derive(Debug)]
pub struct RecoveryOutcome {
    pub key: ChannelKey,
    pub result: Result<ImageStamp, RecoveryError>,
}

impl MultiRoomEdgeServer {
    /// Only return maps actually quarantined by this worker pool. Never
    /// interpret missing inventory, failed rooms or heartbeat lag as a fence.
    pub fn failed_world_maps(&self) -> Vec<Authority> {
        if self
            .shared
            .pool
            .lock()
            .expect("pool lock")
            .failures()
            .is_empty()
        {
            return Vec::new();
        }
        let _change = self.shared.topology.lock().expect("topology lock");
        let edge = self.shared.edge.lock().expect("edge lock");
        let maps = self
            .shared
            .world_map_backing_shards
            .lock()
            .expect("map backing lock");
        let pool = self.shared.pool.lock().expect("pool lock");
        maps.iter()
            .filter_map(|(&(map, channel), id)| {
                pool.failures().get(id)?;
                Some(Authority {
                    key: ChannelKey { map, channel },
                    node: self.node_id(),
                    epoch: edge.world_map_epoch(map, channel)?,
                })
            })
            .collect()
    }

    fn install_recovery(
        &self,
        control: &mut DurableCluster,
        stamp: ImageStamp,
        spec: WorldShardSpec,
        app: Box<dyn BattleApplication>,
        now_ms: &impl Fn() -> u64,
    ) -> Result<(), RecoveryError> {
        let owner = stamp.authority;
        let key = owner.key;
        let demand = control
            .map_lease(key)
            .ok_or(ControlError::StaleOwner)?
            .demand;
        let meta = HostedWorldMapShard {
            map_id: key.map,
            channel_id: key.channel,
            map_epoch: owner.epoch,
            demand,
        };
        let id = self
            .shared
            .allocate_shard_id()
            .map_err(RecoveryError::Installation)?;
        let label = format!("app-map-{}-ch-{}", key.map.0, key.channel.0);
        let mut shard = BattleWorldShard::from_spec(id, label, spec, app)
            .map_err(RecoveryError::Application)?;
        shard.set_worker_coalesce(true);
        shard.set_guard_config(self.shared.guard_config.clone());

        // Reserve the key against competing mounts. Keep the backing id
        // unpublished until the durable confirmation. Both public and relay
        // admissions require that id, and unmount cannot find it either.
        let _mount = self
            .shared
            .map_installation
            .lock()
            .expect("map installation lock");
        let pair = (key.map, key.channel);
        let live = {
            let _change = self.shared.topology.lock().expect("topology lock");
            let mut edge = self.shared.edge.lock().expect("edge lock");
            if edge.world_map_epoch(key.map, key.channel).is_some()
                || self
                    .shared
                    .world_map_backing_shards
                    .lock()
                    .expect("map backing lock")
                    .contains_key(&pair)
            {
                return Err(RecoveryError::Installation("map already mounted".into()));
            }
            let mut pool = self.shared.pool.lock().expect("pool lock");
            pool.insert_recovering(shard)
                .map_err(RecoveryError::Installation)?;
            if !edge.mount_world_map_shard(meta) {
                pool.remove_shard(id);
                return Err(RecoveryError::Installation(
                    "edge rejected installation".into(),
                ));
            }
            edge.control_inventory()
        };
        let result = live
            .as_ref()
            .ok_or(ControlError::InventoryMismatch)
            .and_then(|live| {
                control.confirm_map_recovery(stamp, live, self.ws_endpoint(), now_ms())
            });
        let change = self.shared.topology.lock().expect("topology lock");
        let result = result.and_then(|()| {
            if self.lifecycle() == NodeLifecycle::Active && !*self.shared.stopping.borrow() {
                Ok(())
            } else {
                Err(ControlError::Unavailable)
            }
        });
        if let Err(error) = result {
            self.shared
                .edge
                .lock()
                .expect("edge lock")
                .unmount_world_map_shard(key.map, key.channel, owner.epoch);
            self.shared.pool.lock().expect("pool lock").remove_shard(id);
            drop(change);
            // The edge has retired this epoch. A later attempt needs a new one.
            control.fence_map(owner)?;
            return Err(error.into());
        }
        let mut maps = self
            .shared
            .world_map_backing_shards
            .lock()
            .expect("map backing lock");
        self.shared
            .pool
            .lock()
            .expect("pool lock")
            .activate_recovered(id);
        maps.insert(pair, id);
        Ok(())
    }
}

/// Run one recovery pass over trusted hosts. The caller supplies a monotonic
/// director clock, a read-only settlement check and an idempotent loader.
/// Check exact committed receipts, not just a count or a generation number.
/// Never grant rewards or replay unconfirmed work here. Either callback may
/// run again after a failure, with the reservation closed until publication.
///
/// For an entire lost machine first fence it externally and record each
/// affected authority with DurableCluster::fence_map. Never infer fencing
/// from the absence of a host in this slice.
pub fn recover_world_maps(
    control: &mut DurableCluster,
    hosts: &[&MultiRoomEdgeServer],
    now_ms: impl Fn() -> u64,
    mut reconcile: impl FnMut(&MapImage) -> Result<(), String>,
    mut load: impl FnMut(&MapImage) -> Result<(WorldShardSpec, Box<dyn BattleApplication>), String>,
) -> Result<Vec<RecoveryOutcome>, ControlError> {
    let mut available = BTreeMap::new();
    for &host in hosts {
        if available.insert(host.node_id(), host).is_some() {
            return Err(ControlError::InventoryMismatch);
        }
    }
    // Stop routing every affected generation before attempting any load.
    for &host in hosts {
        for failed in host.failed_world_maps() {
            if control.authority(failed.key) != Some(failed) {
                continue;
            }
            control.fence_reported_map(failed, host.ws_endpoint())?;
            host.unmount_open_world_pack_shard(failed.key.map, failed.key.channel, failed.epoch);
        }
    }
    let mut outcomes = Vec::new();
    for (owner, _) in control.map_recoveries()? {
        let mut attempt = || -> Result<ImageStamp, RecoveryError> {
            let image = control.plan_map_recovery(owner, now_ms(), |node, endpoint| {
                available.get(&node).is_some_and(|host| {
                    host.ws_endpoint() == endpoint && host.lifecycle() == NodeLifecycle::Active
                })
            })?;
            let target = available[&image.stamp.authority.node];
            if !image.verify() {
                return Err(ControlError::InvalidImage.into());
            }
            reconcile(&image).map_err(RecoveryError::Reconciliation)?;
            let (spec, app) = load(&image).map_err(RecoveryError::Application)?;
            target.install_recovery(control, image.stamp, spec, app, &now_ms)?;
            Ok(image.stamp)
        };
        let result = attempt();
        if let Err(RecoveryError::Control(error @ ControlError::Storage(_))) = result {
            return Err(error);
        }
        outcomes.push(RecoveryOutcome {
            key: owner.key,
            result,
        });
    }
    Ok(outcomes)
}
