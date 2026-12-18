//! Per-channel recovery. Only the trusted control worker may attest isolation
//! or installation. Neither heartbeat expiry nor a missing inventory entry
//! establishes that an old simulation has stopped.
use super::*;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryPhase {
    /// The previous generation is fenced. Its image is still readable.
    Isolated,
    /// A new owner is reserved but has not proved it applied the image.
    Restoring,
    /// The prepared owner may start. Routing still awaits a live acknowledgement.
    Activating,
}

// A burst of displaced maps should not consume one warm node's entire
// egress allowance while other eligible nodes are idle. Compare the most
// constrained resource after placement, relative to its own safe ceiling.
pub(super) fn post_recovery_peak(node: &crate::NodeSnapshot, demand: WorkloadDemand) -> u64 {
    let share = |used: u32, extra: u32, limit: u32| {
        (u64::from(used) + u64::from(extra)) * 10_000 / u64::from(limit.max(1))
    };
    let cap = node.capacity;
    let cpu = share(
        node.effective_cpu_mcpu(),
        demand.cpu_millicores,
        cap.safe_cpu_ceiling_mcpu(),
    );
    let bandwidth = share(
        node.effective_egress_kbps(),
        demand.egress_kbps,
        cap.safe_egress_ceiling_kbps(),
    );
    let memory = share(
        node.reserved_memory_mib,
        demand.memory_mib,
        cap.safe_memory_ceiling_mib(),
    );
    cpu.max(bandwidth).max(memory)
}

impl DurableCluster {
    /// A stale process with the same node id must not retire an owner
    /// after its management endpoint has been replaced.
    pub fn fence_reported_map(&mut self, owner: Authority, endpoint: &str) -> Result<()> {
        self.ready()?;
        if endpoint.is_empty() || self.layout.director.node_endpoint(owner.node) != Some(endpoint) {
            return Err(ControlError::StaleOwner);
        }
        self.fence_map(owner)
    }

    /// Record an already isolated generation. Duplicate reports are harmless,
    /// including when no spare node or committed image exists yet.
    pub fn fence_map(&mut self, owner: Authority) -> Result<()> {
        self.ready()?;
        if self.authority(owner.key) != Some(owner) {
            return Err(ControlError::StaleOwner);
        }
        if self.layout.recovery.get(&owner.key) == Some(&RecoveryPhase::Isolated) {
            return Ok(());
        }
        let mut next = self.layout.fork();
        next.recovery.insert(owner.key, RecoveryPhase::Isolated);
        self.pending_maps.insert(owner.key);
        if let Some(lease) = self.map_lease(owner.key) {
            self.pending_leases.insert(lease.lease_id);
        }
        self.publish(next)
    }

    /// Includes work left by a previous control process. No simulation state
    /// is taken from a failed worker or inferred from a heartbeat.
    pub fn map_recoveries(&self) -> Result<Vec<(Authority, RecoveryPhase)>> {
        self.ready()?;
        self.layout
            .recovery
            .iter()
            .map(|(&key, &phase)| {
                let owner = self
                    .layout
                    .authority(key)
                    .ok_or(ControlError::InvalidLayout)?;
                Ok((owner, phase))
            })
            .collect()
    }

    /// Choose a registered, healthy destination reachable by this management
    /// channel. Retrying restoration uses the exact reservation and image.
    pub fn plan_map_recovery(
        &mut self,
        owner: Authority,
        now_ms: u64,
        eligible: impl Fn(NodeId, &str) -> bool,
    ) -> Result<MapImage> {
        self.ready()?;
        if self.authority(owner.key) != Some(owner) {
            return Err(ControlError::StaleOwner);
        }
        match self.layout.recovery.get(&owner.key) {
            Some(RecoveryPhase::Isolated) => self.reassign_matching(owner, None, now_ms, eligible),
            Some(RecoveryPhase::Restoring) => {
                self.check_destination(owner, now_ms, eligible)?;
                self.map_image(owner.key)
            }
            // Never reload an owner that might already be running.
            Some(RecoveryPhase::Activating) | None => Err(ControlError::StaleOwner),
        }
    }

    fn check_destination(
        &self,
        owner: Authority,
        now_ms: u64,
        eligible: impl Fn(NodeId, &str) -> bool,
    ) -> Result<()> {
        let director = &self.layout.director;
        if !director.nodes.get(&owner.node).is_some_and(|node| {
            director.active_at(node, now_ms) && eligible(owner.node, &node.ws_endpoint)
        }) {
            return Err(ControlError::Unavailable);
        }
        Ok(())
    }

    fn check_installation(
        &self,
        stamp: ImageStamp,
        endpoint: &str,
        now_ms: u64,
    ) -> Result<RecoveryPhase> {
        self.ready()?;
        let owner = stamp.authority;
        let phase = self
            .layout
            .recovery
            .get(&owner.key)
            .copied()
            .ok_or(ControlError::StaleOwner)?;
        if phase == RecoveryPhase::Isolated || self.authority(owner.key) != Some(owner) {
            return Err(ControlError::StaleOwner);
        }
        self.check_destination(owner, now_ms, |_, registered| registered == endpoint)?;
        if events::latest(self.journal.records(), owner)? != Some(stamp) {
            return Err(ControlError::InventoryMismatch);
        }
        Ok(phase)
    }

    /// Persist permission to start a prepared remote shard. Use the stamp
    /// returned by the authenticated destination. Retry on that same host
    /// until it proves activation or is positively fenced. This does not
    /// open routes, writes, or the lease.
    pub fn authorize_map_activation(
        &mut self,
        prepared: ImageStamp,
        endpoint: &str,
        now_ms: u64,
    ) -> Result<()> {
        if self.check_installation(prepared, endpoint, now_ms)? == RecoveryPhase::Activating {
            return Ok(());
        }
        // A destination can enter protection while loading. Only gate
        // the first authorization: after a lost reply it may already run.
        let owner = prepared.authority;
        let demand = self
            .map_lease(owner.key)
            .ok_or(ControlError::InvalidLayout)?
            .demand;
        let node = self
            .layout
            .director
            .nodes
            .get(&owner.node)
            .ok_or(ControlError::Unavailable)?;
        // A sample taken before mounting can contain unrelated reservations.
        // Allow overlap only when the edge reports an additional room and
        // enough of every resource. This never serves as installation proof.
        let included = node.reported_rooms > 0
            && node.reported_cpu_reservation >= demand.cpu_millicores
            && node.reported_egress_reservation >= demand.egress_kbps
            && node.measured_memory_mib >= demand.memory_mib
            && {
                let inventory = self.expected_inventory(owner.node);
                let rooms = inventory.leases.values().filter(|l| !l.migratable).count();
                usize::from(node.reported_rooms) > rooms + inventory.maps.len()
            };
        let projected = node.projected(included.then_some(demand));
        let cap = projected.capacity;
        if node.reported_cpu_reservation >= cap.total_cpu_millicores
            || node.reported_egress_reservation >= cap.total_egress_kbps
            || projected.effective_cpu_mcpu() > cap.safe_cpu_ceiling_mcpu()
            || projected.effective_egress_kbps() > cap.safe_egress_ceiling_kbps()
            || projected.reserved_memory_mib > cap.safe_memory_ceiling_mib()
            || !self.layout.director.activation_fits(owner.node, projected.effective_egress_kbps())
        {
            return Err(ControlError::Unavailable);
        }
        let mut next = self.layout.fork();
        next.recovery
            .insert(prepared.authority.key, RecoveryPhase::Activating);
        self.publish(next)
    }

    /// Confirm only this installation. An unrelated map or lease in another
    /// installation must remain pending. Does not refresh heartbeat liveness.
    pub fn confirm_map_recovery(
        &mut self,
        stamp: ImageStamp,
        live: &Inventory,
        endpoint: &str,
        now_ms: u64,
    ) -> Result<()> {
        // The stamp also exists while the destination is only reserved. A
        // matching report cannot substitute for the durable start decision.
        if self.check_installation(stamp, endpoint, now_ms)? != RecoveryPhase::Activating {
            return Err(ControlError::StaleOwner);
        }
        let owner = stamp.authority;
        if live.node != owner.node || live.maps.get(&owner.key) != Some(&owner.epoch) {
            return Err(ControlError::InventoryMismatch);
        }
        let id = self
            .map_lease(owner.key)
            .ok_or(ControlError::InvalidLayout)?
            .lease_id;
        let mut next = self.layout.fork();
        next.recovery.remove(&owner.key);
        self.publish(next)?;
        self.pending_maps.remove(&owner.key);
        self.pending_leases.remove(&id);
        Ok(())
    }
}
