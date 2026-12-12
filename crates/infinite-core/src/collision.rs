use std::num::NonZeroU32;

use crate::{GridPosition, NavigationBudget, PathError};
mod components;
mod staggered;
use staggered::StaggeredScan;
mod connected;
use connected::ConnectedScan;

/// At most 2 MiB of occupancy bits per map in this initial implementation.
pub const MAX_COLLISION_CELLS: u64 = 16 * 1024 * 1024;
pub(crate) const NAV_STEPS: [(i64, i64, u64); 8] = [
    (1, 0, 10), (0, 1, 10), (-1, 0, 10), (0, -1, 10),
    (1, 1, 14), (-1, 1, 14), (-1, -1, 14), (1, -1, 14),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    TooManyCells,
    OutsideCoordinateRange,
    CellOutOfBounds,
    InvalidCellGeometry,
}

/// Errors returned when validating dynamic tower/barricade placement (e.g. Maze TD
/// or asymmetric survival wall building) that must preserve spawn-to-goal paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DynamicObstacleError {
    Map(MapError),
    /// Attempted to place an obstacle directly onto a protected origin or goal cell.
    OverlapsAnchorCell,
    /// One of the supplied origin or goal cells is out of bounds or already blocked.
    InvalidAnchorCell,
    /// Placing the obstacle would cut off at least one origin from reaching any goal.
    BlocksRequiredPath,
    /// Bounded connectivity check exceeded `max_visited_cells`; obstacle was rolled back.
    ValidationBudgetExceeded,
}

/// Square or staggered-row occupancy, one bit per cell (one means blocked).
/// Coordinates and cell size use the same 1/16-pixel units as movement.
/// Point collision; rendering projection and resource import belong to the app.
pub struct CollisionMap {
    origin: GridPosition,
    width: u32,
    height: u32,
    cell_size: u32,
    row_height: Option<u32>,
    connected_boundaries: bool,
    blocked: Vec<u8>,
    edge_costs: [u64; 3],
    navigation_edges: Option<Vec<u8>>,
    target_components: Option<components::Components>,
    geometry_epoch: u64,
}

/// Resumable supercover: one square crossing or one staggered occupancy cell
/// (with at most two row-corner guards) per advance.
/// Bound to the immutable map used at construction (internal API only).
pub(crate) struct SegmentScan {
    pub result: Option<bool>,
    inner: ScanKind,
}

enum ScanKind { Square(SquareScan), Staggered(StaggeredScan), Connected(ConnectedScan) }

impl SegmentScan {
    pub fn new(map: &CollisionMap, from: GridPosition, to: GridPosition) -> Self {
        if map.connected_boundaries {
            let scan=ConnectedScan::new(map,from,to);
            Self {result:scan.result,inner:ScanKind::Connected(scan)}
        } else if map.row_height.is_some() {
            let scan = StaggeredScan::new(map, from, to);
            Self { result: scan.result, inner: ScanKind::Staggered(scan) }
        } else {
            let scan = SquareScan::new(map, from, to);
            Self { result: scan.result, inner: ScanKind::Square(scan) }
        }
    }
    pub fn advance(&mut self, map: &CollisionMap) {
        self.result = match &mut self.inner {
            ScanKind::Square(scan) => { scan.advance(map); scan.result },
            ScanKind::Staggered(scan) => { scan.advance(map); scan.result },
            ScanKind::Connected(scan) => { scan.advance(map); scan.result },
        };
    }
}

struct SquareScan {
    pub result: Option<bool>,
    x: i64,
    y: i64,
    end_x: i64,
    end_y: i64,
    step_x: i64,
    step_y: i64,
    ax: u64,
    ay: u64,
    next_x: u64,
    next_y: u64,
    along_vertical: bool,
    along_horizontal: bool,
}

impl SquareScan {
    pub fn new(map: &CollisionMap, from: GridPosition, to: GridPosition) -> Self {
        let size = i64::from(map.cell_size);
        let sx = i64::from(from.x) - i64::from(map.origin.x);
        let sy = i64::from(from.y) - i64::from(map.origin.y);
        let ex = i64::from(to.x) - i64::from(map.origin.x);
        let ey = i64::from(to.y) - i64::from(map.origin.y);
        let (x, y, end_x, end_y) = (sx / size, sy / size, ex / size, ey / size);
        let (dx, dy) = (ex - sx, ey - sy);
        let result = if !map.is_walkable(from) || !map.is_walkable(to) {
            Some(false)
        } else if x == end_x && y == end_y {
            Some(true)
        } else {
            None
        };
        Self {
            result, x, y, end_x, end_y, step_x: dx.signum(), step_y: dy.signum(),
            ax: dx.unsigned_abs(), ay: dy.unsigned_abs(),
            next_x: (if dx > 0 { (x + 1) * size - sx } else { sx - x * size }) as u64,
            next_y: (if dy > 0 { (y + 1) * size - sy } else { sy - y * size }) as u64,
            along_vertical: dx == 0 && sx % size == 0,
            along_horizontal: dy == 0 && sy % size == 0,
        }
    }

    pub fn advance(&mut self, map: &CollisionMap) {
        if self.result.is_some() { return; }
        let need_x = self.x != self.end_x;
        let need_y = self.y != self.end_y;
        let cross_x = need_x && (!need_y || u128::from(self.next_x) * u128::from(self.ay)
            <= u128::from(self.next_y) * u128::from(self.ax));
        let cross_y = need_y && (!need_x || u128::from(self.next_y) * u128::from(self.ax)
            <= u128::from(self.next_x) * u128::from(self.ay));
        if cross_x && cross_y
            && (!map.cell_is_open(self.x + self.step_x, self.y)
                || !map.cell_is_open(self.x, self.y + self.step_y))
        {
            self.result = Some(false);
            return;
        }
        if cross_x { self.x += self.step_x; self.next_x += u64::from(map.cell_size); }
        if cross_y { self.y += self.step_y; self.next_y += u64::from(map.cell_size); }
        if !map.touch_is_open(self.x, self.y, self.along_vertical, self.along_horizontal) {
            self.result = Some(false);
        } else if self.x == self.end_x && self.y == self.end_y {
            self.result = Some(true);
        }
    }
}

/// Connectivity rules checked atomically with a change to the collision grid.
#[derive(Clone, Copy)]
pub enum ObstaclePaths<'a> {
    AnyGoal { origins: &'a [(u32, u32)], goals: &'a [(u32, u32)] },
    OrderedLanes(&'a [Vec<(u32, u32)>]),
}

impl ObstaclePaths<'_> {
    fn contains(self, cell: (u32, u32)) -> bool {
        match self {
            Self::AnyGoal { origins, goals } => origins.contains(&cell) || goals.contains(&cell),
            Self::OrderedLanes(lanes) => lanes.iter().any(|lane| lane.contains(&cell)),
        }
    }

    pub(crate) fn reachable(self, map: &CollisionMap, budget: usize) -> Result<bool, DynamicObstacleError> {
        match self {
            Self::AnyGoal { origins, goals } => map.can_reach_all_origins(origins, goals, budget),
            Self::OrderedLanes(lanes) => {
                for lane in lanes {
                    for pair in lane.windows(2) {
                        if !map.can_reach_all_origins(&pair[..1], &pair[1..], budget)? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
        }
    }
}

impl CollisionMap {
    /// Create an initially open map. Left/top bounds are inclusive and
    /// right/bottom bounds exclusive; all representable positions must fit i32.
    pub fn new(
        origin: GridPosition,
        width: NonZeroU32,
        height: NonZeroU32,
        cell_size: NonZeroU32,
    ) -> Result<Self, MapError> {
        let (width, height, cell_size) = (width.get(), height.get(), cell_size.get());
        let cells = u64::from(width) * u64::from(height);
        if cells > MAX_COLLISION_CELLS {
            return Err(MapError::TooManyCells);
        }
        let available_x = (i64::from(i32::MAX) + 1 - i64::from(origin.x)) as u64;
        let available_y = (i64::from(i32::MAX) + 1 - i64::from(origin.y)) as u64;
        if u64::from(width) * u64::from(cell_size) > available_x
            || u64::from(height) * u64::from(cell_size) > available_y
        {
            return Err(MapError::OutsideCoordinateRange);
        }
        Ok(Self {
            origin, width, height, cell_size, row_height: None, connected_boundaries:false,
            blocked: vec![0; ((cells + 7) / 8) as usize],
            edge_costs: [10, 14, 14], navigation_edges: None,target_components:None,
            geometry_epoch: 1,
        })
    }

    /// Configure cells before transferring the map into a World.
    pub fn set_blocked(&mut self, x: u32, y: u32, blocked: bool) -> Result<(), MapError> {
        if x >= self.width || y >= self.height {
            return Err(MapError::CellOutOfBounds);
        }
        let index = y as usize * self.width as usize + x as usize;
        let mask = 1u8 << (index & 7);
        if (self.blocked[index >> 3] & mask != 0) != blocked {
            // A configured-map edit invalidates every cached edge.
            self.navigation_edges = None;
            self.target_components = None;
            self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
        }
        if blocked {
            self.blocked[index >> 3] |= mask;
        } else {
            self.blocked[index >> 3] &= !mask;
        }
        Ok(())
    }

    /// Internal blocked-cell edges and corners are solid, including tangency.
    pub fn is_walkable(&self, point: GridPosition) -> bool {
        if self.connected_boundaries { return self.connected_cell(point).is_some(); }
        if self.row_height.is_some() { return self.staggered_point_is_open(point); }
        let Some((x, y)) = self.local(point) else { return false };
        let size = i64::from(self.cell_size);
        self.touch_is_open(x / size, y / size, x % size == 0, y % size == 0)
    }

    /// Visit every cell touched by the closed segment using integer boundary
    /// fractions. No fixed-distance sampling, floating point, or allocation.
    pub fn segment_is_clear(&self, from: GridPosition, to: GridPosition) -> bool {
        self.scan_segment(from, to, || Ok(())).expect("unlimited scan")
    }

    pub(crate) fn navigation_segment_is_clear(
        &self, from: GridPosition, to: GridPosition, budget: &mut NavigationBudget,
    ) -> Result<bool, PathError> {
        self.scan_segment(from, to, || budget.charge(1))
    }

    // One unit covers endpoint checks; each crossing checks a bounded number
    // of cells. Ordinary movement supplies a statically no-op charger.
    fn scan_segment(
        &self, from: GridPosition, to: GridPosition,
        mut charge: impl FnMut() -> Result<(), PathError>,
    ) -> Result<bool, PathError> {
        charge()?;
        let mut scan = SegmentScan::new(self, from, to);
        loop {
            if let Some(clear) = scan.result { return Ok(clear); }
            charge()?;
            scan.advance(self);
        }
    }

    pub(crate) fn nav_dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Optional load-time preparation for immutable maps: one byte per cell,
    /// one bit per directed neighbour. Uses the SAME exact collision predicate
    /// as uncached search. Not part of a simulation tick; O(cells * 8) work.
    /// Occupancy edits invalidate this table; uncached navigation remains valid.
    pub fn prepare_navigation(&mut self) {
        let mut edges = vec![0u8; self.width as usize * self.height as usize];
        for y in 0..self.height {
            for x in 0..self.width {
                if !self.cell_is_open(i64::from(x), i64::from(y)) { continue; }
                let cell = y * self.width + x;
                // These are geometric centre-to-centre segments. Test each
                // pair once and store both directions of the same edge.
                for (direction, reverse) in [(0, 2), (1, 3), (4, 6), (5, 7)] {
                    let (dx, dy, _) = NAV_STEPS[direction];
                    let (nx, ny) = (i64::from(x) + dx, i64::from(y) + dy);
                    if !self.cell_is_open(nx, ny) { continue; }
                    let next = ny as u32 * self.width + nx as u32;
                    if self.nav_edge_is_clear_uncached(cell, next) {
                        edges[cell as usize] |= 1 << direction;
                        edges[next as usize] |= 1 << reverse;
                    }
                }
            }
        }
        self.navigation_edges = Some(edges);
    }

    pub fn navigation_cache_bytes(&self) -> usize {
        self.navigation_edges.as_ref().map_or(0, Vec::len)
            + self.target_components.as_ref().map_or(0, components::Components::bytes)
    }

    /// Prepare connectivity from the exact centre edges used for navigation.
    /// Local labels use two bytes per cell plus region and seam tables.
    pub fn prepare_target_selection(&mut self) {
        if self.navigation_edges.is_none() { self.prepare_navigation(); }
        self.target_components.get_or_insert_with(|| components::Components::new(self.width, self.height));
        self.target_labels();
    }

    fn target_labels(&self) -> Option<components::Labels<'_>> {
        Some(self.target_components.as_ref()?.labels(self, self.navigation_edges.as_deref()?))
    }

    /// Preserve a legal exact target. For a blocked target, select the closest
    /// reachable centre inside an application-chosen cell-radius (maximum32).
    /// Equal distances use row-major order. Requires prepare_target_selection
    /// for blocked targets. Incremental edits invalidate only affected blocks and their links.
    pub fn select_nearby_target(&self,start:GridPosition,target:GridPosition,radius:u8)->Option<GridPosition>{
        if radius > 32 || !self.is_walkable(start) { return None; }
        if self.is_walkable(target) { return Some(target); }
        self.select_reachable_target(start, target, radius, false)
    }

    /// Select a route in the start component. Unlike select_nearby_target, an
    /// open but disconnected destination cannot bypass connectivity checks.
    /// Requires prepare_target_selection. Shoreline fallback is opt-in for
    /// movement. Interactions should additionally enforce their range.
    pub fn select_reachable_target(
        &self, start: GridPosition, target: GridPosition, radius: u8, shoreline: bool,
    ) -> Option<GridPosition> {
        if radius > 32 || !self.is_walkable(start) { return None; }
        let source = self.nav_cell(start)?;
        if !self.segment_is_clear(start, self.nav_center(source)) { return None; }
        let labels = self.target_labels()?;
        let component = labels.component(source);
        if component == u32::MAX { return None; }
        if let Some(cell) = self.nav_cell(target) {
            if labels.component(cell) == component && self.is_walkable(target)
                && self.segment_is_clear(self.nav_center(cell), target)
            {
                return Some(target);
            }
        }

        let size = i64::from(self.cell_size);
        let ox = i64::from(target.x) - i64::from(self.origin.x);
        let oy = i64::from(target.y) - i64::from(self.origin.y);
        let (gx, gy) = if let Some(row) = self.row_height {
            let gy = (oy + i64::from(row / 2)).div_euclid(i64::from(row));
            ((ox - gy.rem_euclid(2) * (size / 2) + size / 2).div_euclid(size), gy)
        } else {
            (ox.div_euclid(size), oy.div_euclid(size))
        };
        let r = i64::from(radius);
        let mut best: Option<(u128, u32, GridPosition)> = None;
        let consider = |cell: u32, best: &mut Option<(u128, u32, GridPosition)>| {
            let point = self.nav_center(cell);
            let dx = i128::from(point.x) - i128::from(target.x);
            let dy = i128::from(point.y) - i128::from(target.y);
            let distance = (dx * dx + dy * dy) as u128;
            if best.is_none_or(|b| (distance, cell) < (b.0, b.1)) {
                *best = Some((distance, cell, point));
            }
        };
        for y in (gy - r).max(0)..=(gy + r).min(i64::from(self.height) - 1) {
            for x in (gx - r).max(0)..=(gx + r).min(i64::from(self.width) - 1) {
                let cell = (y * i64::from(self.width) + x) as u32;
                if labels.component(cell) == component { consider(cell, &mut best); }
            }
        }
        if shoreline && best.is_none() {
            // A missing edge marks a boundary. Reuse the already validated
            // navigation stencil instead of flooding every edge again in JS.
            let edges = self.navigation_edges.as_ref()?;
            for (left, top, right, bottom) in labels.shoreline_blocks(component) {
                if let Some((limit, _, _)) = best {
                    // Block rows start even. A staggered odd row may extend
                    // half a cell farther right than the final row.
                    let lo = self.nav_center(top * self.width + left);
                    let hi = self.nav_center((bottom - 1) * self.width + right - 1);
                    let pad = if self.row_height.is_some() { size / 2 } else { 0 };
                    let x = i64::from(target.x);
                    let dx = i128::from(x - x.clamp(i64::from(lo.x), i64::from(hi.x) + pad));
                    let dy = i128::from(target.y) - i128::from(target.y.clamp(lo.y, hi.y));
                    // Keep ties: block iteration is not row-major cell order.
                    if (dx * dx + dy * dy) as u128 > limit { continue; }
                }
                for y in top..bottom {
                    for cell in y * self.width + left..y * self.width + right {
                        if edges[cell as usize] != u8::MAX && labels.component(cell) == component {
                            consider(cell, &mut best);
                        }
                    }
                }
            }
        }
        best.map(|b| b.2)
    }

    pub(crate) fn nav_cell(&self, point: GridPosition) -> Option<u32> {
        if self.connected_boundaries { return self.connected_cell(point); }
        if let Some(row_height) = self.row_height {
            let y = (i64::from(point.y) - i64::from(self.origin.y) + i64::from(row_height / 2))
                .div_euclid(i64::from(row_height));
            let x = (i64::from(point.x) - i64::from(self.origin.x)
                - (y.rem_euclid(2) * i64::from(self.cell_size / 2)) + i64::from(self.cell_size / 2))
                .div_euclid(i64::from(self.cell_size));
            return (x >= 0 && y >= 0 && x < i64::from(self.width) && y < i64::from(self.height))
                .then_some((y * i64::from(self.width) + x) as u32);
        }
        let (x, y) = self.local(point)?;
        let size = i64::from(self.cell_size);
        Some((y / size) as u32 * self.width + (x / size) as u32)
    }

    pub(crate) fn nav_center(&self, cell: u32) -> GridPosition {
        let size = i64::from(self.cell_size);
        if let Some(row_height) = self.row_height {
            let row = cell / self.width;
            return GridPosition {
                x: (i64::from(self.origin.x) + i64::from(cell % self.width) * size + i64::from(row % 2) * (size / 2)) as i32,
                y: (i64::from(self.origin.y) + i64::from(row) * i64::from(row_height)) as i32,
            };
        }
        GridPosition {
            x: (i64::from(self.origin.x) + i64::from(cell % self.width) * size + size / 2) as i32,
            y: (i64::from(self.origin.y) + i64::from(cell / self.width) * size + size / 2) as i32,
        }
    }

    fn local(&self, point: GridPosition) -> Option<(i64, i64)> {
        let x = i64::from(point.x) - i64::from(self.origin.x);
        let y = i64::from(point.y) - i64::from(self.origin.y);
        let size = i64::from(self.cell_size);
        if x < 0 || y < 0 || x / size >= i64::from(self.width) || y / size >= i64::from(self.height) {
            None
        } else {
            Some((x, y))
        }
    }

    fn cell_is_open(&self, x: i64, y: i64) -> bool {
        if x < 0 || y < 0 || x >= i64::from(self.width) || y >= i64::from(self.height) {
            return false;
        }
        let index = y as usize * self.width as usize + x as usize;
        self.blocked[index >> 3] & (1u8 << (index & 7)) == 0
    }

    fn touch_is_open(&self, x: i64, y: i64, vertical: bool, horizontal: bool) -> bool {
        self.cell_is_open(x, y)
            && (!vertical || x == 0 || self.cell_is_open(x - 1, y))
            && (!horizontal || y == 0 || self.cell_is_open(x, y - 1))
            && (!vertical || !horizontal || x == 0 || y == 0 || self.cell_is_open(x - 1, y - 1))
    }

    /// Map grid dimensions `(width, height)` in cells.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Monotonically advancing revision of obstacle occupancy (`>= 1`).
    #[inline]
    pub fn geometry_epoch(&self) -> u64 {
        self.geometry_epoch
    }

    #[inline]
    pub fn blocked_bitset(&self) -> &[u8] {
        &self.blocked
    }

    /// Compute the exact set of `(cell_x, cell_y, is_now_blocked)` edits between `prev_bitset`
    /// and `self.blocked` using bytewise XOR + `TZCNT` bit-scanning (`0` heap allocs when `out` has capacity).
    pub fn diff_blocked_cells(&self, prev_bitset: &[u8], out: &mut Vec<(u32, u32, bool)>) {
        out.clear();
        if prev_bitset.len() != self.blocked.len() || self.width == 0 {
            return;
        }
        let total_cells = (self.width as usize).saturating_mul(self.height as usize);
        for (byte_idx, (&old_b, &new_b)) in prev_bitset.iter().zip(self.blocked.iter()).enumerate()
        {
            let mut diff = old_b ^ new_b;
            while diff != 0 {
                let bit = diff.trailing_zeros() as usize;
                diff &= diff - 1;
                let linear = byte_idx * 8 + bit;
                if linear >= total_cells {
                    break;
                }
                let cx = (linear as u32) % self.width;
                let cy = (linear as u32) / self.width;
                let now_blocked = (new_b & (1u8 << bit)) != 0;
                out.push((cx, cy, now_blocked));
            }
        }
    }

    /// Restore obstacle occupancy to a previously captured static `baseline` bitset and rebuild caches.
    pub fn reset_blocked_from_bitset(&mut self, baseline: &[u8]) -> bool {
        if baseline.len() != self.blocked.len() || baseline == self.blocked.as_slice() {
            return false;
        }
        self.blocked.copy_from_slice(baseline);
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1).max(1);
        if let Some(cache) = &mut self.target_components { cache.invalidate(0, 0, self.width - 1, self.height - 1); }
        if self.navigation_edges.is_some() {
            self.prepare_navigation();
        }
        true
    }

    #[inline]
    pub(crate) fn restore_geometry_epoch(&mut self, epoch: u64) {
        self.geometry_epoch = epoch;
    }

    /// Conservative inclusive world-space bounding box `(min, max)` whose walkability or
    /// segment clearance can be affected by toggling cell `(x, y)`.
    pub fn cell_touch_bounds(&self, x: u32, y: u32) -> Result<(GridPosition, GridPosition), MapError> {
        if x >= self.width || y >= self.height {
            return Err(MapError::CellOutOfBounds);
        }
        let c = self.nav_center(y * self.width + x);
        let pad_x = i64::from(self.cell_size) + 2;
        let pad_y = i64::from(self.row_height.unwrap_or(self.cell_size)) + 2;
        let min = GridPosition {
            x: (i64::from(c.x) - pad_x).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: (i64::from(c.y) - pad_y).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        };
        let max = GridPosition {
            x: (i64::from(c.x) + pad_x).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: (i64::from(c.y) + pad_y).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        };
        Ok((min, max))
    }

    /// Query whether cell `(x, y)` is currently marked blocked.
    pub fn is_cell_blocked(&self, x: u32, y: u32) -> Result<bool, MapError> {
        if x >= self.width || y >= self.height {
            return Err(MapError::CellOutOfBounds);
        }
        Ok(!self.cell_is_open(i64::from(x), i64::from(y)))
    }

    /// Dynamically toggle a single obstacle cell (such as placing/selling a TD tower or
    /// building/destroying a barricade) while updating `navigation_edges` incrementally
    /// within the local `5x5` neighbourhood instead of rebuilding the whole map cache.
    pub fn set_blocked_incremental(&mut self, x: u32, y: u32, blocked: bool) -> Result<(), MapError> {
        if x >= self.width || y >= self.height {
            return Err(MapError::CellOutOfBounds);
        }
        let index = y as usize * self.width as usize + x as usize;
        let mask = 1u8 << (index & 7);
        let was_blocked = (self.blocked[index >> 3] & mask) != 0;
        if was_blocked == blocked {
            return Ok(());
        }
        if blocked {
            self.blocked[index >> 3] |= mask;
        } else {
            self.blocked[index >> 3] &= !mask;
        }
        self.geometry_epoch = self.geometry_epoch.wrapping_add(1);
        if let Some(mut edges) = self.navigation_edges.take() {
            // Odd sizes round centres toward the top left. A diagonal can
            // miss a corner, or start on it for size one. Use the full scan.
            let pure_square = self.row_height.is_none() && !self.connected_boundaries
                && self.cell_size % 2 == 0;
            let radius = if pure_square { 1 } else { 2 };
            let min_x = x.saturating_sub(radius);
            let max_x = (x + radius).min(self.width - 1);
            let min_y = y.saturating_sub(radius);
            let max_y = (y + radius).min(self.height - 1);
            if let Some(cache) = &mut self.target_components {
                cache.invalidate(min_x, min_y, max_x, max_y);
            }
            for cy in min_y..=max_y {
                for cx in min_x..=max_x {
                    let cell = cy * self.width + cx;
                    let mut cell_mask = 0u8;
                    if self.cell_is_open(i64::from(cx), i64::from(cy)) {
                        for (direction, &(dx, dy, _)) in NAV_STEPS.iter().enumerate() {
                            let (nx, ny) = (i64::from(cx) + dx, i64::from(cy) + dy);
                            if !self.cell_is_open(nx, ny) {
                                continue;
                            }
                            let clear = if pure_square {
                                // Exact O(1) square-grid stencil: cardinal steps between open centres
                                // are always clear; diagonal steps require both orthogonal corner guards open.
                                (dx == 0 || dy == 0)
                                    || (self.cell_is_open(i64::from(cx) + dx, i64::from(cy))
                                        && self.cell_is_open(i64::from(cx), i64::from(cy) + dy))
                            } else {
                                let next = ny as u32 * self.width + nx as u32;
                                self.nav_edge_is_clear_uncached(cell, next)
                            };
                            if clear {
                                cell_mask |= 1 << direction;
                            }
                        }
                    }
                    edges[cell as usize] = cell_mask;
                }
            }
            self.navigation_edges = Some(edges);
        }
        Ok(())
    }

    /// Bounded multi-source reverse BFS verifying that every cell in `origins` can
    /// still reach at least one cell in `goals` using exact navigation step predicates.
    pub fn can_reach_all_origins(
        &self,
        origins: &[(u32, u32)],
        goals: &[(u32, u32)],
        max_visited_cells: usize,
    ) -> Result<bool, DynamicObstacleError> {
        let mut stack_origins = [0u32; 16];
        let mut heap_origins = Vec::new();
        let mut origin_len = 0usize;
        for &(ox, oy) in origins {
            if ox >= self.width || oy >= self.height || !self.cell_is_open(i64::from(ox), i64::from(oy)) {
                return Err(DynamicObstacleError::InvalidAnchorCell);
            }
            let idx = oy * self.width + ox;
            let exists = if origin_len <= stack_origins.len() {
                stack_origins[..origin_len].contains(&idx)
            } else {
                heap_origins.contains(&idx)
            };
            if !exists {
                if origin_len < stack_origins.len() {
                    stack_origins[origin_len] = idx;
                    origin_len += 1;
                } else {
                    if heap_origins.is_empty() {
                        heap_origins.extend_from_slice(&stack_origins);
                    }
                    heap_origins.push(idx);
                    origin_len += 1;
                }
            }
        }
        if origin_len == 0 {
            return Ok(true);
        }
        if goals.is_empty() {
            return Ok(false);
        }
        if max_visited_cells == 0 {
            return Err(DynamicObstacleError::ValidationBudgetExceeded);
        }
        let origin_slice: &[u32] = if heap_origins.is_empty() {
            &stack_origins[..origin_len]
        } else {
            &heap_origins
        };

        let total_cells = self.width as usize * self.height as usize;
        // Zero-heap stack bitset for maps up to 64x64 (4096 cells = 512 bytes on stack!).
        let mut stack_bitset = [0u64; 64];
        let mut heap_bitset = if total_cells > 4096 && total_cells <= 65_536 {
            vec![0u64; (total_cells + 63) / 64]
        } else {
            Vec::new()
        };
        let mut sparse_seen = if total_cells > 65_536 {
            std::collections::HashSet::with_capacity(max_visited_cells.min(4096))
        } else {
            std::collections::HashSet::new()
        };

        let mark_visited = |cell: u32,
                            stack_bits: &mut [u64; 64],
                            heap_bits: &mut [u64],
                            sparse: &mut std::collections::HashSet<u32>|
         -> bool {
            if total_cells <= 4096 {
                let word = (cell as usize) >> 6;
                let mask = 1u64 << (cell & 63);
                if (stack_bits[word] & mask) != 0 {
                    false
                } else {
                    stack_bits[word] |= mask;
                    true
                }
            } else if !heap_bits.is_empty() {
                let word = (cell as usize) >> 6;
                let mask = 1u64 << (cell & 63);
                if (heap_bits[word] & mask) != 0 {
                    false
                } else {
                    heap_bits[word] |= mask;
                    true
                }
            } else {
                sparse.insert(cell)
            }
        };

        let mut stack_queue = [0u32; 4096];
        let mut q_head = 0usize;
        let mut q_tail = 0usize;
        let mut heap_queue = if total_cells > 4096 {
            std::collections::VecDeque::with_capacity(goals.len().max(64))
        } else {
            std::collections::VecDeque::new()
        };

        let mut visited_count = 0usize;
        let mut remaining_origins = origin_slice.len();

        for &(gx, gy) in goals {
            if gx >= self.width || gy >= self.height || !self.cell_is_open(i64::from(gx), i64::from(gy)) {
                return Err(DynamicObstacleError::InvalidAnchorCell);
            }
            let goal_idx = gy * self.width + gx;
            if mark_visited(goal_idx, &mut stack_bitset, &mut heap_bitset, &mut sparse_seen) {
                visited_count += 1;
                if visited_count > max_visited_cells {
                    return Err(DynamicObstacleError::ValidationBudgetExceeded);
                }
                if origin_slice.contains(&goal_idx) {
                    remaining_origins -= 1;
                    if remaining_origins == 0 {
                        return Ok(true);
                    }
                }
                if total_cells <= 4096 {
                    stack_queue[q_tail] = goal_idx;
                    q_tail += 1;
                } else {
                    heap_queue.push_back(goal_idx);
                }
            }
        }

        loop {
            let curr = if total_cells <= 4096 {
                if q_head >= q_tail {
                    break;
                }
                let c = stack_queue[q_head];
                q_head += 1;
                c
            } else {
                let Some(c) = heap_queue.pop_front() else {
                    break;
                };
                c
            };

            let cx = i64::from(curr % self.width);
            let cy = i64::from(curr / self.width);
            for (direction, &(dx, dy, _)) in NAV_STEPS.iter().enumerate() {
                let px = cx - dx;
                let py = cy - dy;
                if !self.cell_is_open(px, py) {
                    continue;
                }
                let prev = py as u32 * self.width + px as u32;
                if !self.nav_edge_is_clear(prev, curr, direction) {
                    continue;
                }
                if mark_visited(prev, &mut stack_bitset, &mut heap_bitset, &mut sparse_seen) {
                    visited_count += 1;
                    if visited_count > max_visited_cells {
                        return Err(DynamicObstacleError::ValidationBudgetExceeded);
                    }
                    if origin_slice.contains(&prev) {
                        remaining_origins -= 1;
                        if remaining_origins == 0 {
                            return Ok(true);
                        }
                    }
                    if total_cells <= 4096 {
                        stack_queue[q_tail] = prev;
                        q_tail += 1;
                    } else {
                        heap_queue.push_back(prev);
                    }
                }
            }
        }

        Ok(false)
    }

    /// Atomically place or remove a dynamic obstacle (such as a Maze TD tower or
    /// destructible wall) only if every `origin` still retains a valid path to at
    /// least one `goal` within `max_visited_cells`. Automatically rolls back on illegal block.
    pub fn try_set_blocked_preserving_paths(
        &mut self,
        x: u32,
        y: u32,
        blocked: bool,
        origins: &[(u32, u32)],
        goals: &[(u32, u32)],
        max_visited_cells: usize,
    ) -> Result<(), DynamicObstacleError> {
        let was_blocked = self.is_cell_blocked(x, y).map_err(DynamicObstacleError::Map)?;
        if !blocked {
            return self.set_blocked_incremental(x, y, false).map_err(DynamicObstacleError::Map);
        }
        if origins.iter().any(|&(ox, oy)| ox == x && oy == y)
            || goals.iter().any(|&(gx, gy)| gx == x && gy == y)
        {
            return Err(DynamicObstacleError::OverlapsAnchorCell);
        }
        if was_blocked {
            return match self.can_reach_all_origins(origins, goals, max_visited_cells)? {
                true => Ok(()),
                false => Err(DynamicObstacleError::BlocksRequiredPath),
            };
        }
        let prev_epoch = self.geometry_epoch;
        self.set_blocked_incremental(x, y, true).map_err(DynamicObstacleError::Map)?;
        match self.can_reach_all_origins(origins, goals, max_visited_cells) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let _ = self.set_blocked_incremental(x, y, false);
                self.geometry_epoch = prev_epoch;
                Err(DynamicObstacleError::BlocksRequiredPath)
            }
            Err(err) => {
                let _ = self.set_blocked_incremental(x, y, false);
                self.geometry_epoch = prev_epoch;
                Err(err)
            }
        }
    }

    /// Atomically place or remove a multi-cell obstacle footprint (such as a `2x2` War3 TD tower
    /// or destructible gate) with a single reverse-BFS connectivity validation and full rollback on failure.
    pub fn try_set_blocked_batch_preserving_paths(
        &mut self,
        cells: &[(u32, u32)],
        blocked: bool,
        origins: &[(u32, u32)],
        goals: &[(u32, u32)],
        max_visited_cells: usize,
    ) -> Result<bool, DynamicObstacleError> {
        self.try_set_blocked_batch_with_paths(cells, blocked, ObstaclePaths::AnyGoal { origins, goals },
            max_visited_cells)
    }

    pub fn try_set_blocked_batch_with_paths(
        &mut self,
        cells: &[(u32, u32)],
        blocked: bool,
        paths: ObstaclePaths<'_>,
        max_visited_cells: usize,
    ) -> Result<bool, DynamicObstacleError> {
        for &(x, y) in cells {
            if x >= self.width || y >= self.height {
                return Err(DynamicObstacleError::Map(MapError::CellOutOfBounds));
            }
            if blocked && paths.contains((x, y)) {
                return Err(DynamicObstacleError::OverlapsAnchorCell);
            }
        }
        let prev_epoch = self.geometry_epoch;
        let mut flipped: Vec<(u32, u32)> = Vec::with_capacity(cells.len());
        for &(x, y) in cells {
            let was = self.is_cell_blocked(x, y).map_err(DynamicObstacleError::Map)?;
            if was != blocked {
                self.set_blocked_incremental(x, y, blocked)
                    .map_err(DynamicObstacleError::Map)?;
                flipped.push((x, y));
            }
        }
        if flipped.is_empty() {
            if blocked && !paths.reachable(self, max_visited_cells)? {
                return Err(DynamicObstacleError::BlocksRequiredPath);
            }
            return Ok(false);
        }
        if !blocked {
            self.geometry_epoch = prev_epoch.wrapping_add(1);
            return Ok(true);
        }
        match paths.reachable(self, max_visited_cells) {
            Ok(true) => {
                self.geometry_epoch = prev_epoch.wrapping_add(1);
                Ok(true)
            }
            Ok(false) => {
                for (rx, ry) in flipped.into_iter().rev() {
                    let _ = self.set_blocked_incremental(rx, ry, false);
                }
                self.geometry_epoch = prev_epoch;
                Err(DynamicObstacleError::BlocksRequiredPath)
            }
            Err(err) => {
                for (rx, ry) in flipped.into_iter().rev() {
                    let _ = self.set_blocked_incremental(rx, ry, false);
                }
                self.geometry_epoch = prev_epoch;
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod dynamic_obstacle_tests {
    use super::*;
    use crate::PathPlanner;

    #[test]
    fn maze_tower_placement_preserves_serpentine_path_and_rejects_seal() {
        let mut map = CollisionMap::new(
            GridPosition { x: 0, y: 0 },
            NonZeroU32::new(6).unwrap(),
            NonZeroU32::new(5).unwrap(),
            NonZeroU32::new(32).unwrap(),
        )
        .unwrap();
        map.prepare_navigation();

        let origins = [(0, 2)];
        let goals = [(5, 2)];

        // Build a vertical wall at x = 2 leaving only (2, 4) open: legal maze extension!
        for y in 0..4 {
            map.try_set_blocked_preserving_paths(2, y, true, &origins, &goals, 256)
                .expect("partial wall leaves y=4 open");
        }

        // Attempting to seal the final gap (2, 4) must fail and roll back cleanly!
        let err = map
            .try_set_blocked_preserving_paths(2, 4, true, &origins, &goals, 256)
            .unwrap_err();
        assert_eq!(err, DynamicObstacleError::BlocksRequiredPath);
        assert!(!map.is_cell_blocked(2, 4).unwrap());

        // Incremental navigation_edges must match a freshly prepared map bit-for-bit.
        let mut fresh = CollisionMap::new(
            GridPosition { x: 0, y: 0 },
            NonZeroU32::new(6).unwrap(),
            NonZeroU32::new(5).unwrap(),
            NonZeroU32::new(32).unwrap(),
        )
        .unwrap();
        for y in 0..4 {
            fresh.set_blocked(2, y, true).unwrap();
        }
        fresh.prepare_navigation();
        assert_eq!(map.navigation_edges, fresh.navigation_edges);

        // Actual PathPlanner routes from spawn to goal around the newly built TD wall.
        let mut planner = PathPlanner::default();
        let path = planner
            .plan(&map, map.nav_center(2 * 6), map.nav_center(2 * 6 + 5))
            .expect("detour around tower wall");
        assert!(!path.waypoints().is_empty());
    }
}
