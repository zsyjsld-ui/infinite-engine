//! Bounded motion hints for a single recipient. The confirmed combat target
//! and recent incoming actions only affect rows already in the spatial view.
use super::{EntityId, MotionState};

#[derive(Default)]
pub(super) struct Opponents {
    owner: Option<EntityId>,
    target: Option<EntityId>,
    threats: [Option<(EntityId, u64)>; 4],
}

impl Opponents {
    pub fn observe(&mut self, owner: Option<EntityId>, target: Option<EntityId>,
        serial: u64, incoming: impl Iterator<Item = EntityId>)
    {
        if self.owner != owner {
            *self = Self { owner, ..Self::default() };
        }
        let Some(owner) = owner else { return; };
        self.target = target.filter(|&id| id != owner);
        for slot in &mut self.threats {
            if slot.is_some_and(|(_, end)| serial > end) {
                *slot = None;
            }
        }
        // Keep the most recent distinct sources. A pile-on must not make
        // an entire raid high priority. Ties have deterministic FIFO order.
        for source in incoming.filter(|&id| id != owner) {
            let last = self.threats.len() - 1;
            let index = self.threats.iter().position(|r| r.is_none_or(|(id, _)| id == source))
                .unwrap_or(last);
            self.threats[..=index].rotate_right(1);
            self.threats[0] = Some((source, serial.saturating_add(12)));
        }
    }

    pub fn enabled(&self) -> bool { self.owner.is_some() }

    pub fn contains(&self, id: EntityId) -> bool {
        self.target == Some(id) || self.threats.iter().flatten().any(|&(source, _)| source == id)
    }

    // Hold both movement state and coordinates. The caller has already
    // checked membership, generation and relocation against the last issue.
    pub fn select(&self, rows: &mut [MotionState], issued: &[MotionState]) -> bool {
        let mut changed = false;
        for (current, last) in rows.iter_mut().zip(issued) {
            if *current != *last {
                if self.contains(current.entity) {
                    changed = true;
                } else {
                    *current = *last;
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests;
