//! Rebuild the same centre edges at load time and after authoritative edits.
use super::{CollisionMap, NAV_STEPS};

impl CollisionMap {
    // Even square grids and connected staggered grids have a complete 3x3
    // stencil. Odd square sizes can round a centre onto or away from a corner.
    pub(super) fn local_edges(&self) -> bool {
        self.connected_boundaries || (self.row_height.is_none() && self.cell_size % 2 == 0)
    }

    #[inline]
    fn edge_mask(&self, x: u32, y: u32) -> u8 {
        let (x, y) = (i64::from(x), i64::from(y));
        if !self.cell_is_open(x, y) { return 0; }
        if !self.local_edges() {
            let mut mask = 0;
            let from = y as u32 * self.width + x as u32;
            for (direction, &(dx, dy, _)) in NAV_STEPS.iter().enumerate() {
                if self.cell_is_open(x + dx, y + dy) {
                    let next = (y + dy) as u32 * self.width + (x + dx) as u32;
                    if self.nav_edge_is_clear_uncached(from, next) {
                        mask |= 1 << direction;
                    }
                }
            }
            return mask;
        }

        // On connected staggered rows one pair of diagonals shares a side.
        // The other pair crosses both guards. See nav_edge_is_clear_uncached.
        let east = self.cell_is_open(x + 1, y);
        let south = self.cell_is_open(x, y + 1);
        let west = self.cell_is_open(x - 1, y);
        let north = self.cell_is_open(x, y - 1);
        let short_east = self.connected_boundaries && y % 2 == 1;
        let short_west = self.connected_boundaries && y % 2 == 0;
        let se = self.cell_is_open(x + 1, y + 1) && (short_east || (east && south));
        let sw = self.cell_is_open(x - 1, y + 1) && (short_west || (west && south));
        let nw = self.cell_is_open(x - 1, y - 1) && (short_west || (west && north));
        let ne = self.cell_is_open(x + 1, y - 1) && (short_east || (east && north));
        u8::from(east) | (u8::from(south) << 1) | (u8::from(west) << 2) | (u8::from(north) << 3)
            | (u8::from(se) << 4) | (u8::from(sw) << 5) | (u8::from(nw) << 6) | (u8::from(ne) << 7)
    }

    pub(super) fn build_edges(&self, edges: &mut [u8]) {
        if self.local_edges() {
            for (y, row) in edges.chunks_exact_mut(self.width as usize).enumerate() {
                for (x, mask) in row.iter_mut().enumerate() {
                    *mask = self.edge_mask(x as u32, y as u32);
                }
            }
            return;
        }
        // For full segment scans visit each undirected edge only once.
        edges.fill(0);
        for y in 0..self.height {
            for x in 0..self.width {
                if !self.cell_is_open(i64::from(x), i64::from(y)) { continue; }
                let cell = y * self.width + x;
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
    }

    // All bits have their final values before we recompute the first mask.
    // Group dense patches without scanning a large empty rectangle for sparse
    // edits. Wire deltas arrive in row order, but arbitrary input is also valid.
    pub(super) fn refresh_edges(&mut self, changed: &[(u32, u32)]) {
        let Some(&(x, y)) = changed.first() else { return };
        let Some(mut edges) = self.navigation_edges.take() else { return };
        let radius = if self.local_edges() { 1 } else { 2 };
        let mut refresh = |left: u32, top: u32, right: u32, bottom: u32| {
            let x0 = left.saturating_sub(radius);
            let x1 = (right + radius).min(self.width - 1);
            let y0 = top.saturating_sub(radius);
            let y1 = (bottom + radius).min(self.height - 1);
            if let Some(cache) = &mut self.target_components {
                cache.invalidate(x0, y0, x1, y1);
            }
            for row in y0..=y1 {
                for col in x0..=x1 {
                    edges[(row * self.width + col) as usize] = self.edge_mask(col, row);
                }
            }
        };
        let (mut left, mut top, mut right, mut bottom) = (x, y, x, y);
        for &(cx, cy) in &changed[1..] {
            left = left.min(cx);
            top = top.min(cy);
            right = right.max(cx);
            bottom = bottom.max(cy);
        }
        let area = (right - left + 1) * (bottom - top + 1);
        if area as usize <= 2 * changed.len() {
            refresh(left, top, right, bottom);
        } else {
            let (mut start, mut end, mut row) = (x, x, y);
            for &(cx, cy) in &changed[1..] {
                if cy == row && cx >= end && cx - end <= 2 * radius + 1 {
                    end = cx;
                } else {
                    refresh(start, row, end, row);
                    (start, end, row) = (cx, cx, cy);
                }
            }
            refresh(start, row, end, row);
        }
        self.navigation_edges = Some(edges);
    }
}
