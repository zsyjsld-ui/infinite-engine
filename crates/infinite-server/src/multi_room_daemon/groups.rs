//! Independent world clocks with one set of host resources. Only topology
//! changes and transfers need a consistent view of more than one pool.
use super::*;
use crate::world_worker_pool::{ManagedWorldShard, ShardFailure};
use std::sync::{MutexGuard, TryLockError};

pub(super) const MAX_GROUPS: usize = 4;

pub(super) struct Turns {
    admission: AsyncMutex<()>,
    pub(super) lanes: Vec<AsyncMutex<()>>,
}

impl Turns {
    pub(super) fn new(count: usize) -> Self {
        Self {
            admission: AsyncMutex::new(()),
            lanes: (0..count).map(|_| AsyncMutex::new(())).collect(),
        }
    }

    /// Keep the socket executor free while an admission waits. Never hold
    /// an idle lane waiting for a busy one on the normal retry path.
    pub(super) async fn lock(&self) -> Vec<tokio::sync::MutexGuard<'_, ()>> {
        let _ticket = self.admission.lock().await;
        let mut held = Vec::with_capacity(self.lanes.len());
        'retry: for _ in 0..self.lanes.len() * 2 {
            for lane in &self.lanes {
                match lane.try_lock() {
                    Ok(turn) => held.push(turn),
                    Err(_) => {
                        held.clear();
                        drop(lane.lock().await);
                        continue 'retry;
                    }
                }
            }
            return held;
        }
        // If independent lanes are continuously saturated, allow one
        // transaction to make progress in fixed lock order.
        for lane in &self.lanes { held.push(lane.lock().await); }
        held
    }
}

pub(super) struct Groups {
    pub(super) pools: Vec<Mutex<MultiWorldWorkerPool>>,
    // Readable while an application callback holds its pool. Never acquire
    // pool locks under the directory lock.
    directory: Mutex<BTreeMap<u64, usize>>,
}

pub(super) struct Locked<'a> {
    pools: Vec<MutexGuard<'a, MultiWorldWorkerPool>>,
    directory: &'a Mutex<BTreeMap<u64, usize>>,
}

impl Groups {
    pub(super) fn new(workers: NonZeroUsize, limit: usize) -> Self {
        let total = workers.get().min(64);
        let n = total.min(limit.clamp(1, MAX_GROUPS));
        let pools = (0..n).map(|i| {
            let size = total / n + usize::from(i < total % n);
            Mutex::new(MultiWorldWorkerPool::new(NonZeroUsize::new(size).unwrap()))
        }).collect();
        Self { pools, directory: Mutex::default() }
    }

    pub(super) fn len(&self) -> usize { self.pools.len() }

    pub(super) fn location(&self, id: u64) -> Option<usize> {
        self.directory.lock().ok()?.get(&id).copied()
    }

    /// Preserve atomic removal, replacement and identity handoff.
    pub(super) fn lock(&self) -> Result<Locked<'_>, &'static str> {
        let mut held = Vec::with_capacity(self.len());
        'retry: for _ in 0..self.len() * 2 {
            for pool in &self.pools {
                match pool.try_lock() {
                    Ok(guard) => held.push(guard),
                    Err(TryLockError::Poisoned(_)) => return Err("pool mutex poisoned"),
                    Err(TryLockError::WouldBlock) => {
                        held.clear();
                        drop(pool.lock().map_err(|_| "pool mutex poisoned")?);
                        continue 'retry;
                    }
                }
            }
            return Ok(Locked { pools: held, directory: &self.directory });
        }
        for pool in &self.pools {
            held.push(pool.lock().map_err(|_| "pool mutex poisoned")?);
        }
        Ok(Locked { pools: held, directory: &self.directory })
    }
}

impl Locked<'_> {
    fn location(&self, id: u64) -> Option<usize> {
        self.directory.lock().expect("shard directory").get(&id).copied()
    }

    fn destination(&self, id: u64) -> Result<usize, String> {
        if self.location(id).is_some() { return Err(format!("duplicate shard_id {id}")); }
        // Fill empty groups first. Do not migrate a live shard just because
        // its latest cost changed. Extra threads remain helpers in their group.
        Ok(self.pools.iter().enumerate().min_by_key(|(_, p)| {
            (p.shard_count() * 1024 / p.worker_count(), p.shard_count())
        }).unwrap().0)
    }

    pub(super) fn insert_shard(&mut self, shard: Box<dyn ManagedWorldShard>, budget: u32)
        -> Result<u64, String>
    {
        let i = self.destination(shard.shard_id())?;
        let id = self.pools[i].insert_shard(shard, budget)?;
        self.directory.lock().expect("shard directory").insert(id, i);
        Ok(id)
    }

    pub(super) fn insert_recovering(&mut self, shard: BattleWorldShard) -> Result<u64, String> {
        let i = self.destination(shard.shard_id())?;
        let id = self.pools[i].insert_recovering(shard)?;
        self.directory.lock().expect("shard directory").insert(id, i);
        Ok(id)
    }

    pub(super) fn activate_recovered(&mut self, id: u64) {
        let i = self.location(id).expect("prepared shard");
        self.pools[i].activate_recovered(id);
    }

    pub(super) fn ensure_removable(&self, id: u64) -> Result<(), String> {
        self.pools[self.location(id).ok_or("missing map shard")?].ensure_removable(id)
    }

    pub(super) fn poll_archive_shutdown(&mut self) -> Result<Option<String>, String> {
        let mut pending = None;
        let mut error = None;
        for p in &mut self.pools {
            match p.poll_archive_shutdown() {
                Ok(Some(s)) => { pending.get_or_insert(s); }
                Err(e) => { error.get_or_insert(e); }
                Ok(None) => {}
            }
        }
        error.map_or(Ok(pending), Err)
    }

    pub(super) fn remove_shard(&mut self, id: u64) -> Option<Box<dyn ManagedWorldShard>> {
        let i = self.location(id)?;
        let removed = self.pools[i].remove_shard(id)?;
        self.directory.lock().expect("shard directory").remove(&id);
        Some(removed)
    }

    pub(super) fn with_shard_mut<R>(&self, id: u64, f: impl FnOnce(&mut dyn ManagedWorldShard) -> R)
        -> Option<R>
    {
        self.pools[self.location(id)?].with_shard_mut(id, f)
    }

    pub(super) fn attached_shard(&self, account: ShardAccount) -> Option<(u64, u64)> {
        self.pools.iter().find_map(|p| p.attached_shard(account))
    }

    pub(super) fn record_attachment(&mut self, account: ShardAccount, id: u64, epoch: u64) -> Option<u64> {
        let target = self.location(id).expect("attached shard");
        let mut previous = None;
        for (i, pool) in self.pools.iter_mut().enumerate() {
            if i != target {
                if let Some(old) = pool.forget_attachment(account) {
                    previous = Some(old);
                }
            }
        }
        self.pools[target].record_attachment(account, id, epoch).or(previous)
    }

    pub(super) fn failed(&self, id: u64) -> bool {
        self.pools.iter().any(|p| p.failures().contains_key(&id))
    }

    pub(super) fn failures(&self) -> Vec<ShardFailure> {
        let mut failures = self.pools.iter().flat_map(|p| p.failures().values().cloned()).collect::<Vec<_>>();
        failures.sort_unstable_by_key(|f| f.shard_id);
        failures
    }

    pub(super) fn shard_count(&self) -> usize { self.pools.iter().map(|p| p.shard_count()).sum() }
    pub(super) fn dormant_shard_count(&self) -> usize {
        self.pools.iter().map(|p| p.dormant_shard_count()).sum()
    }
    pub(super) fn total_retained_memory_bytes_estimate(&self) -> usize {
        self.pools.iter().map(|p| p.total_retained_memory_bytes_estimate()).sum()
    }
    pub(super) fn stop_workers(&mut self) {
        for pool in &mut self.pools { pool.stop_workers(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinators_and_helpers_share_the_configured_worker_budget() {
        for (workers, limit, sizes) in [
            (1, 4, vec![1]),
            (2, 4, vec![1, 1]),
            (4, 1, vec![4]),
            (4, 10, vec![1, 1, 1, 1]),
            (7, 3, vec![3, 2, 2]),
        ] {
            let groups = Groups::new(NonZeroUsize::new(workers).unwrap(), limit);
            let mut locked = groups.lock().unwrap();
            let actual = locked.pools.iter().map(|pool| pool.worker_count()).collect::<Vec<_>>();
            assert_eq!(actual, sizes);
            assert_eq!(actual.iter().sum::<usize>(), workers);
            locked.stop_workers();
        }
    }
}
