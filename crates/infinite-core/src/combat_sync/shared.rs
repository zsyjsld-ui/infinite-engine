//! Bounded, immutable projections for one capture. Sharing requires a proof
//! that every current entity has the same visibility in the other rectangle.
use super::*;
use std::sync::{Arc, OnceLock};

const GROUPS: usize = 4;
const MAX_ROWS: usize = 512;

#[derive(Default)]
pub(super) struct Views {
    enabled: bool,
    slots: [OnceLock<Projection>; GROUPS],
}

pub(super) struct Projection {
    inner: ViewRect,
    outer: ViewRect,
    pub rows: Vec<(EntityId, usize)>,
    pub states: Vec<VitalState>,
    pub feedback: Vec<CombatFeedback>,
    pub encoded: OnceLock<Arc<EventBytes>>,
}

/// The event suffix is independent of the recipient's state delta. Packet
/// scale depends on both sections, so never reuse bytes across the two units.
#[derive(Default)]
pub(crate) struct EventBytes {
    pub millis: OnceLock<Box<[u8]>>,
    pub steps: OnceLock<Box<[u8]>>,
}

impl Views {
    pub fn clear(&mut self) {
        for slot in &mut self.slots { slot.take(); }
    }

    pub fn eligible(&self, frame: &CombatFrame) -> bool {
        self.enabled && (crate::CombatConnections::CROWD_THRESHOLD..=MAX_ROWS).contains(&frame.states.len())
            && frame.events.len() <= MAX_ROWS
    }

    pub fn retained(&self) -> usize {
        self.slots.iter().filter_map(OnceLock::get).map(|p| {
            p.rows.capacity() * std::mem::size_of::<(EntityId, usize)>()
                + p.states.capacity() * std::mem::size_of::<VitalState>()
                + p.feedback.capacity() * std::mem::size_of::<CombatFeedback>()
                + p.encoded.get().map_or(0, |e| {
                    e.millis.get().map_or(0, |s| s.len()) + e.steps.get().map_or(0, |s| s.len())
                })
        }).sum()
    }

    pub fn find(&self, view: ViewRect) -> Option<&Projection> {
        self.slots.iter().filter_map(OnceLock::get).find(|p| {
            view.contains(p.inner.min) && view.contains(p.inner.max)
                && p.outer.contains(view.min) && p.outer.contains(view.max)
        })
    }

    pub fn publish(&self, frame: &CombatFrame, view: ViewRect, sender: &CombatSyncSender) -> Option<&Projection> {
        if sender.candidate.len() < crate::CombatConnections::CROWD_THRESHOLD { return None; }
        let slot = self.slots.iter().find(|slot| slot.get().is_none())?;
        // Include every visible point. Clip expansion at each hidden point.
        // The strict comparisons also keep +/-1 in range at the i32 limits.
        let mut inner = ViewRect { min: view.max, max: view.min };
        let mut outer = ViewRect {
            min: GridPosition { x: i32::MIN, y: i32::MIN },
            max: GridPosition { x: i32::MAX, y: i32::MAX },
        };
        for p in frame.spatial.positions() {
            if view.contains(p) {
                inner.min.x = inner.min.x.min(p.x);
                inner.min.y = inner.min.y.min(p.y);
                inner.max.x = inner.max.x.max(p.x);
                inner.max.y = inner.max.y.max(p.y);
            } else if p.x < view.min.x { outer.min.x = outer.min.x.max(p.x + 1); }
            else if p.x > view.max.x { outer.max.x = outer.max.x.min(p.x - 1); }
            else if p.y < view.min.y { outer.min.y = outer.min.y.max(p.y + 1); }
            else { outer.max.y = outer.max.y.min(p.y - 1); }
        }
        let projection = Projection {
            inner, outer, rows: sender.visible.rows.clone(), states: sender.candidate.clone(),
            feedback: sender.feedback.clone(), encoded: OnceLock::new(),
        };
        // A competing publisher may have a different view. In that case the
        // caller already has a correct private result and can just use it.
        slot.set(projection).ok()?;
        slot.get()
    }
}

impl CombatFrame {
    /// Enable bounded reuse for IC v9 recipients on dense maps. Off by
    /// default for standalone senders. The server enables it for group fanout.
    pub fn set_shared_views(&mut self, enabled: bool) {
        self.shared.enabled = enabled;
        if !enabled { self.shared.clear(); }
    }
}

#[cfg(test)]
mod tests;
