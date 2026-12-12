use std::collections::{HashMap, VecDeque};
use std::num::{NonZeroU16, NonZeroU32};

use crate::pathfinding::PathSearch;
use crate::{DEFAULT_NAVIGATION_WORK_LIMIT, EntityId, GridPosition, MAX_PATH_WAYPOINTS, PathError, Tick};

/// Default per-world queued search capacity (`NavigationConfig::default()`).
pub const DEFAULT_PENDING_NAVIGATIONS: usize = 32;
/// Maximum configurable queued search capacity for dense War3 RPG / TD swarm waves.
pub const MAX_PENDING_NAVIGATIONS: usize = 1024;
pub const NAVIGATION_WORK_SLICE: u32 = 8192;
pub const DEFAULT_QUEUED_WORK_RESERVE: u32 = 32768;
/// Must cover the largest atomic route conversion, including its starting point.
pub const MIN_NAVIGATION_WORK_SLICE: u32 = 4 * (MAX_PATH_WAYPOINTS as u32 + 1) + 1;
pub const MAX_NAVIGATION_CANCELLATIONS: usize = 256;

/// Validated once when creating a World; values cannot change mid-tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationConfig {
    pub work_per_tick: u32,
    pub work_per_slice: u32,
    pub queued_work_reserve: u32,
    pub queue_capacity: usize,
    /// None means no expiry. Includes both queue waiting and active search ticks.
    pub max_wait_ticks: Option<NonZeroU32>,
}

impl Default for NavigationConfig {
    fn default() -> Self {
        Self {
            work_per_tick: DEFAULT_NAVIGATION_WORK_LIMIT,
            work_per_slice: NAVIGATION_WORK_SLICE,
            queued_work_reserve: DEFAULT_QUEUED_WORK_RESERVE,
            queue_capacity: DEFAULT_PENDING_NAVIGATIONS,
            max_wait_ticks: None,
        }
    }
}

impl NavigationConfig {
    /// High-throughput navigation preset for dense War3 RPG / Tower Defense / Siege waves
    /// (`queue_capacity = 1024`, `work_per_tick = 262_144`).
    pub fn rpg_swarm() -> Self {
        Self {
            work_per_tick: 262_144,
            work_per_slice: 16_384,
            queued_work_reserve: 65_536,
            queue_capacity: MAX_PENDING_NAVIGATIONS,
            max_wait_ticks: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationConfigError {
    QueueCapacityOutOfRange,
    SliceTooSmall,
    ReserveBelowSlice,
    TickBudgetBelowReserve,
}

impl NavigationConfig {
    pub fn validate(&self) -> Result<(), NavigationConfigError> {
        if !(1..=MAX_PENDING_NAVIGATIONS).contains(&self.queue_capacity) {
            return Err(NavigationConfigError::QueueCapacityOutOfRange);
        }
        if self.work_per_slice < MIN_NAVIGATION_WORK_SLICE {
            return Err(NavigationConfigError::SliceTooSmall);
        }
        if self.queued_work_reserve < self.work_per_slice {
            return Err(NavigationConfigError::ReserveBelowSlice);
        }
        if self.work_per_tick < self.queued_work_reserve {
            return Err(NavigationConfigError::TickBudgetBelowReserve);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationPhase { Queued, CheckingDirect, Connecting, Searching, Tracing, BuildingPath }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationWait {
    pub enqueued_at: Tick,
    pub waited_ticks: u64,
    /// Current zero-based round-robin position, not an estimated completion time.
    pub queue_position: usize,
    pub phase: NavigationPhase,
    pub work_used: u64,
    pub movement_suspended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationCancelReason { Explicit, Stopped, Replaced, Relocated, Despawned, TimedOut }

/// A bounded record survives replacement of the snapshot or destruction of an entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavigationCancellation {
    pub entity: EntityId,
    pub target: GridPosition,
    pub reason: NavigationCancelReason,
    pub at_tick: Tick,
    pub waited_ticks: u64,
}

/// Latest queued-planning state, separate from the suspended/active movement.
/// Ready means a route was installed, not that the entity reached its goal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NavigationStatus {
    #[default]
    Idle,
    Pending { target: GridPosition },
    Ready { target: GridPosition },
    Failed { target: GridPosition, error: PathError },
    Cancelled { target: GridPosition, reason: NavigationCancelReason },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NavigationProgress {
    pub completed: usize,
    pub failed: usize,
    pub pending: usize,
    pub work_used: u32,
    pub timed_out: usize,
    /// Completed requests that reused an exact start/goal route in this World.
    pub cached: usize,
    /// Completed paths assembled from a shared reverse goal search.
    pub shared: usize,
}

pub(crate) struct NavigationJob {
    pub entity: EntityId,
    pub origin: GridPosition,
    pub target: GridPosition,
    pub speed: NonZeroU16,
    pub search: PathSearch,
    pub smooth:bool,
    pub enqueued_at: Tick,
    pub work_used: u64,
}

#[derive(Default)]
struct OriginCounts {
    total: usize,
    started: [usize; 2],
}

/// Per-planning-pass counts for large queues. Only the FIFO controls job order.
/// The current job stays in both totals until completion, so it cancels out in
/// the different-origin comparison. Only untouched jobs consult started counts.
pub(crate) struct NavigationGroups {
    goals: HashMap<GridPosition, usize>,
    routes: HashMap<(GridPosition, GridPosition), OriginCounts>,
}

impl NavigationGroups {
    pub fn new(jobs: &VecDeque<NavigationJob>) -> Self {
        let mut index = Self {
            goals: HashMap::with_capacity(jobs.len()),
            routes: HashMap::with_capacity(jobs.len()),
        };
        for job in jobs {
            *index.goals.entry(job.target).or_default() += 1;
            let counts = index.routes.entry((job.origin, job.target)).or_default();
            counts.total += 1;
            counts.started[job.smooth as usize] += usize::from(job.work_used > 0);
        }
        index
    }

    pub fn has_leader(&self, job: &NavigationJob) -> bool {
        self.routes[&(job.origin, job.target)].started[job.smooth as usize] != 0
    }

    pub fn has_other_origin(&self, job: &NavigationJob) -> bool {
        self.goals[&job.target] > self.routes[&(job.origin, job.target)].total
    }

    pub fn started(&mut self, job: &NavigationJob) {
        let counts = self.routes.get_mut(&(job.origin, job.target)).unwrap();
        counts.started[job.smooth as usize] += 1;
    }

    pub fn remove(&mut self, job: &NavigationJob) {
        *self.goals.get_mut(&job.target).unwrap() -= 1;
        let counts = self.routes.get_mut(&(job.origin, job.target)).unwrap();
        counts.total -= 1;
        counts.started[job.smooth as usize] -= usize::from(job.work_used > 0);
    }
}

// World owns an immutable map. Exact integer endpoints are sufficient keys;
// speed, entity identity and movement cursors never enter the cached value.
// FIFO bounds retained waypoint storage to 16 * MAX_PATH_WAYPOINTS points.
pub(crate) const ROUTE_CACHE_CAPACITY: usize = 16;
pub(crate) struct CachedRoute {
    pub origin: GridPosition,
    pub target: GridPosition,
    pub path: crate::PlannedPath,
    pub smooth:bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_counts_match_fifo_scans_across_yields_and_completions() {
        let mut jobs: VecDeque<_> = (0..256).map(|i| {
            let origin = GridPosition { x: i % 4, y: 0 };
            let target = GridPosition { x: i % 7, y: 8 };
            NavigationJob {
                entity: EntityId { index: i as u32, generation: 0 },
                origin, target, speed: NonZeroU16::MIN,
                search: PathSearch::new(origin, target),
                smooth: i % 3 == 0,
                enqueued_at: Tick(0),
                work_used: u64::from(i % 5 == 0),
            }
        }).collect();
        let mut groups = NavigationGroups::new(&jobs);
        while let Some(mut job) = jobs.pop_front() {
            if job.work_used == 0 {
                assert_eq!(groups.has_leader(&job), jobs.iter().any(|other| {
                    other.work_used > 0 && other.origin == job.origin
                        && other.target == job.target && other.smooth == job.smooth
                }));
            }
            assert_eq!(groups.has_other_origin(&job), jobs.iter().any(|other| {
                other.target == job.target && other.origin != job.origin
            }));
            if job.work_used == 0 && job.entity.index % 2 == 0 {
                groups.started(&job);
                job.work_used = 1;
                jobs.push_back(job);
            } else {
                groups.remove(&job);
            }
        }
        assert!(groups.goals.values().all(|&count| count == 0));
        assert!(groups.routes.values().all(|counts| counts.total == 0 && counts.started == [0, 0]));
    }
}
