//! Trusted management operations for failed world channels.
//! Call outside the socket executor and simulation callbacks.
use super::{BattleWorldShard, HostedWorldMapShard, MultiRoomEdgeServer, NodeLifecycle};
use crate::{WorldShardSpec, battle_application::BattleApplication};
use infinite_cluster::durable::{
    Authority, ChannelKey, ControlError, DurableCluster, ImageStamp, MapImage, RecoveryPhase,
};
use infinite_cluster::{ChannelId, MapId, WorkloadDemand};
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

type Pair = (MapId, ChannelId);

#[derive(Default)]
pub(super) struct Installations(BTreeMap<Pair, Installation>);

struct Installation {
    stamp: ImageStamp,
    demand: WorkloadDemand,
    state: State,
}

#[derive(Clone, Copy)]
enum State {
    Loading,
    Parked(u64),
    Active(u64),
}

impl Installations {
    pub(super) fn check_mount(&self, key: Pair) -> Result<(), String> {
        if self
            .0
            .get(&key)
            .is_some_and(|i| !matches!(i.state, State::Active(_)))
        {
            return Err("world map recovery in progress".into());
        }
        Ok(())
    }

    pub(super) fn forget(&mut self, key: Pair) {
        self.0.remove(&key);
    }
}

// Application code and management round trips must never hold a host lock.
// Drop the reservation if initialization fails or unwinds.
struct Preparing<'a> {
    host: &'a MultiRoomEdgeServer,
    key: Pair,
    parked: bool,
}

impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        if self.parked {
            return;
        }
        let mut installs = self
            .host
            .shared
            .map_installation
            .lock()
            .expect("map installation lock");
        if installs
            .0
            .get(&self.key)
            .is_some_and(|i| matches!(i.state, State::Loading))
        {
            installs.forget(self.key);
        }
    }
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

    /// Prepare a trusted recovery request without admitting clients or ticking.
    /// Return this stamp to the director. An exact retransmission on the same
    /// host does not initialize a second application. A concurrent request
    /// during initialization must retry. Loaders must be free of side effects.
    pub fn prepare_world_recovery(
        &self,
        image: &MapImage,
        demand: WorkloadDemand,
        reconcile: impl FnOnce(&MapImage) -> Result<(), String>,
        load: impl FnOnce(&MapImage) -> Result<(WorldShardSpec, Box<dyn BattleApplication>), String>,
    ) -> Result<ImageStamp, RecoveryError> {
        let stamp = image.stamp;
        let owner = stamp.authority;
        let pair = (owner.key.map, owner.key.channel);
        if owner.node != self.node_id() || owner.epoch == 0 || !image.verify() {
            return Err(ControlError::InvalidImage.into());
        }
        {
            let mut installs = self
                .shared
                .map_installation
                .lock()
                .expect("map installation lock");
            if self.lifecycle() != NodeLifecycle::Active || *self.shared.stopping.borrow() {
                return Err(ControlError::Unavailable.into());
            }
            if let Some(slot) = installs.0.get(&pair) {
                if slot.stamp != stamp || slot.demand != demand {
                    return Err(ControlError::InventoryMismatch.into());
                }
                return match slot.state {
                    State::Parked(_) => Ok(stamp),
                    State::Loading | State::Active(_) => Err(ControlError::Unavailable.into()),
                };
            }
            let edge = self.shared.edge.lock().expect("edge lock");
            if edge.world_map_epoch(pair.0, pair.1).is_some()
                || !edge.accepts_map_epoch(pair.0, pair.1, owner.epoch)
            {
                return Err(ControlError::StaleOwner.into());
            }
            installs.0.insert(
                pair,
                Installation {
                    stamp,
                    demand,
                    state: State::Loading,
                },
            );
        }
        let mut reservation = Preparing {
            host: self,
            key: pair,
            parked: false,
        };
        reconcile(image).map_err(RecoveryError::Reconciliation)?;
        let (spec, app) = load(image).map_err(RecoveryError::Application)?;
        let id = self
            .shared
            .allocate_shard_id()
            .map_err(RecoveryError::Installation)?;
        let label = format!("app-map-{}-ch-{}", pair.0.0, pair.1.0);
        let mut shard = BattleWorldShard::from_spec(id, label, spec, app)
            .map_err(RecoveryError::Application)?;
        shard.set_worker_coalesce(true);
        shard.set_guard_config(self.shared.guard_config.clone());

        let mut installs = self
            .shared
            .map_installation
            .lock()
            .expect("map installation lock");
        let _change = self.shared.topology.lock().expect("topology lock");
        let mut edge = self.shared.edge.lock().expect("edge lock");
        if edge.world_map_epoch(pair.0, pair.1).is_some() || *self.shared.stopping.borrow() {
            return Err(ControlError::Unavailable.into());
        }
        let mut pool = self.shared.pool.lock().expect("pool lock");
        pool.insert_recovering(shard)
            .map_err(RecoveryError::Installation)?;
        if !edge.mount_world_map_shard(HostedWorldMapShard {
            map_id: pair.0,
            channel_id: pair.1,
            map_epoch: owner.epoch,
            demand,
        }) {
            pool.remove_shard(id);
            return Err(RecoveryError::Installation(
                "edge rejected installation".into(),
            ));
        }
        installs.0.get_mut(&pair).unwrap().state = State::Parked(id);
        reservation.parked = true;
        Ok(stamp)
    }

    /// Call only on a fresh, authenticated command after authorize_map_activation
    /// succeeded. A lost response can be recovered by repeating this command.
    /// Never recreate an absent shard on an activation retry.
    pub fn activate_world_recovery(&self, stamp: ImageStamp) -> Result<ImageStamp, RecoveryError> {
        let owner = stamp.authority;
        let pair = (owner.key.map, owner.key.channel);
        let mut installs = self
            .shared
            .map_installation
            .lock()
            .expect("map installation lock");
        let slot = installs
            .0
            .get_mut(&pair)
            .filter(|s| s.stamp == stamp)
            .ok_or(ControlError::StaleOwner)?;
        let _change = self.shared.topology.lock().expect("topology lock");
        let edge = self.shared.edge.lock().expect("edge lock");
        if edge.lifecycle() != NodeLifecycle::Active
            || *self.shared.stopping.borrow()
            || edge.world_map_epoch(pair.0, pair.1) != Some(owner.epoch)
        {
            return Err(ControlError::Unavailable.into());
        }
        let mut maps = self
            .shared
            .world_map_backing_shards
            .lock()
            .expect("map backing lock");
        let mut pool = self.shared.pool.lock().expect("pool lock");
        match slot.state {
            State::Parked(id) if !maps.contains_key(&pair) => {
                pool.activate_recovered(id);
                maps.insert(pair, id);
                slot.state = State::Active(id);
            }
            State::Active(id)
                if maps.get(&pair) == Some(&id) && !pool.failures().contains_key(&id) => {}
            _ => return Err(ControlError::Unavailable.into()),
        }
        Ok(stamp)
    }

    /// Retire a never-started generation. Only a positive response proves
    /// cancellation. A delayed cancel cannot stop an active or newer shard.
    pub fn cancel_world_recovery(&self, stamp: ImageStamp) -> bool {
        let owner = stamp.authority;
        let pair = (owner.key.map, owner.key.channel);
        let mut installs = self
            .shared
            .map_installation
            .lock()
            .expect("map installation lock");
        let Some(State::Parked(id)) = installs
            .0
            .get(&pair)
            .filter(|s| s.stamp == stamp)
            .map(|s| s.state)
        else {
            return false;
        };
        let _change = self.shared.topology.lock().expect("topology lock");
        if self
            .shared
            .edge
            .lock()
            .expect("edge lock")
            .unmount_world_map_shard(pair.0, pair.1, owner.epoch)
            .is_none()
        {
            return false;
        }
        self.shared.pool.lock().expect("pool lock").remove_shard(id);
        installs.forget(pair);
        true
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
    for (owner, phase) in control.map_recoveries()? {
        let mut attempt = || -> Result<ImageStamp, RecoveryError> {
            let (target, stamp) = if phase == RecoveryPhase::Activating {
                let target = *available
                    .get(&owner.node)
                    .ok_or(ControlError::Unavailable)?;
                let stamp = control.map_image(owner.key)?.stamp;
                control.authorize_map_activation(stamp, target.ws_endpoint(), now_ms())?;
                (target, stamp)
            } else {
                let image = control.plan_map_recovery(owner, now_ms(), |node, endpoint| {
                    available.get(&node).is_some_and(|host| {
                        host.ws_endpoint() == endpoint && host.lifecycle() == NodeLifecycle::Active
                    })
                })?;
                let target = available[&image.stamp.authority.node];
                let demand = control
                    .map_lease(owner.key)
                    .ok_or(ControlError::StaleOwner)?
                    .demand;
                let stamp =
                    target.prepare_world_recovery(&image, demand, &mut reconcile, &mut load)?;
                if let Err(error) =
                    control.authorize_map_activation(stamp, target.ws_endpoint(), now_ms())
                {
                    // A storage error has an unknown commit outcome. Keep the
                    // paused installation for reconciliation after reopening.
                    if !matches!(error, ControlError::Storage(_))
                        && target.cancel_world_recovery(stamp)
                    {
                        control.fence_map(stamp.authority)?;
                    }
                    return Err(error.into());
                }
                (target, stamp)
            };
            let started = target.activate_world_recovery(stamp)?;
            let live = target
                .control_inventory()
                .ok_or(ControlError::InventoryMismatch)?;
            control.confirm_map_recovery(started, &live, target.ws_endpoint(), now_ms())?;
            Ok(started)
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
