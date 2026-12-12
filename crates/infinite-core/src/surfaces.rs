//! Optional overlapping floors. Each surface is a separate simulation world.
//! Pass the links currently allowed for the actor and instance. Resolve maps
//! from authoritative state, including dynamic collision, for each query.
use crate::{CollisionMap, GridPosition};
use std::collections::VecDeque;

pub const MAX_SURFACE_LINKS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfacePoint {
    pub surface: u32,
    pub position: GridPosition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceLink {
    pub id: u32,
    pub entry: SurfacePoint,
    pub arrival: SurfacePoint,
    /// In integer position units. The entry must be a walkable stop.
    pub radius: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SurfaceError {
    TooManyLinks,
    DuplicateLink,
    SameSurface,
}

#[derive(Debug)]
pub struct SurfaceGraph<'a> {
    links: &'a [SurfaceLink],
}

impl<'a> SurfaceGraph<'a> {
    pub fn new(links: &'a [SurfaceLink]) -> Result<Self, SurfaceError> {
        if links.len() > MAX_SURFACE_LINKS {
            return Err(SurfaceError::TooManyLinks);
        }
        for (i, link) in links.iter().enumerate() {
            if link.entry.surface == link.arrival.surface {
                return Err(SurfaceError::SameSurface);
            }
            if links[..i].iter().any(|other| other.id == link.id) {
                return Err(SurfaceError::DuplicateLink);
            }
        }
        Ok(Self { links })
    }

    /// Default interaction policy for stacked floors. A connector never
    /// grants visibility or permits attacks into a different world.
    pub fn clear_sight<'m>(
        from: SurfacePoint,
        to: SurfacePoint,
        map: impl Fn(u32) -> Option<&'m CollisionMap>,
    ) -> bool {
        from.surface == to.surface
            && map(from.surface).is_some_and(|m| m.segment_is_clear(from.position, to.position))
    }

    /// Resolve a requested link ID again immediately before a map handoff.
    /// The caller controls the actor position, policy and destination lease.
    pub fn transfer<'m>(
        &self,
        current: SurfacePoint,
        id: u32,
        map: impl Fn(u32) -> Option<&'m CollisionMap>,
    ) -> Option<SurfacePoint> {
        let link = self.links.iter().find(|l| l.id == id)?;
        let dx = i128::from(current.position.x) - i128::from(link.entry.position.x);
        let dy = i128::from(current.position.y) - i128::from(link.entry.position.y);
        if dx * dx + dy * dy > i128::from(link.radius).pow(2)
            || !Self::clear_sight(current, link.entry, &map)
            || !map(link.arrival.surface)?.is_walkable(link.arrival.position)
        {
            return None;
        }
        Some(link.arrival)
    }

    /// Fewest transitions, breaking ties in declaration order. The frontier
    /// is keyed by link, not floor, so disconnected islands stay distinct.
    /// Each ground leg needs prepared target labels. Walk it using the normal
    /// bounded planner and recheck transfer permissions on arrival.
    pub fn route<'m>(
        &self,
        start: SurfacePoint,
        end: SurfacePoint,
        map: impl Fn(u32) -> Option<&'m CollisionMap>,
    ) -> Option<Vec<u32>> {
        let connected = |a: SurfacePoint, b: SurfacePoint| {
            a.surface == b.surface && map(a.surface).is_some_and(|m| {
                m.select_reachable_target(a.position, b.position, 0, false) == Some(b.position)
            })
        };
        let root = self.links.len();
        let mut parent = vec![None; root];
        let mut queue = VecDeque::from([root]);
        while let Some(mut index) = queue.pop_front() {
            let here = self.links.get(index).map_or(start, |l| l.arrival);
            if connected(here, end) {
                let mut result = Vec::new();
                while index != root {
                    result.push(self.links[index].id);
                    index = parent[index]?;
                }
                result.reverse();
                return Some(result);
            }
            for (i, link) in self.links.iter().enumerate() {
                if parent[i].is_none() && connected(here, link.entry) {
                    parent[i] = Some(index);
                    queue.push_back(i);
                }
            }
        }
        None
    }
}
