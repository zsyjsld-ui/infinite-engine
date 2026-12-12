//! Local connectivity survives unrelated edits. Crossing edges are cached
//! separately so a changed block never leaves stale links in its neighbours.
use super::{CollisionMap, NAV_STEPS};
use std::sync::OnceLock;

#[cfg(test)]
mod tests;

const SIDE: u32 = u32::BITS; // One bit per cell in RegionIds::OpenRows.
const EMPTY: u16 = u16::MAX;

#[derive(Default)]
struct Block {
    regions: OnceLock<Regions>,
    crossings: OnceLock<Box<[Crossing]>>,
}

struct Regions {
    width: u32,
    height: u32,
    count: u32,
    boundary: bool,
    ids: RegionIds,
}

enum RegionIds {
    Uniform,
    OpenRows(Box<[u32]>),
    Cells(Box<[u16]>),
}

impl RegionIds {
    fn bytes(&self) -> usize {
        match self {
            Self::Uniform => 0,
            Self::OpenRows(rows) => size_of_val(&**rows),
            Self::Cells(ids) => size_of_val(&**ids),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Crossing {
    other: u32,
    from: u16,
    to: u16,
}

struct Merged {
    bases: Vec<u32>,
    roots: Vec<u32>,
    block_bytes: usize,
}

pub(super) struct Components {
    cols: u32,
    rows: u32,
    blocks: Vec<Block>,
    merged: OnceLock<Merged>,
    retained: usize,
}

pub(super) struct Labels<'a> {
    index: &'a Components,
    merged: &'a Merged,
    width: u32,
}

impl Labels<'_> {
    /// Return cell bounds of blocks containing possible boundary candidates.
    /// Skip regions belonging entirely to another island, even at the same edge.
    pub(super) fn shoreline_blocks(
        &self,
        component: u32,
    ) -> impl Iterator<Item = (u32, u32, u32, u32)> + '_ {
        self.index.blocks.iter().enumerate().filter_map(move |(i, block)| {
            let r = block.regions.get().unwrap();
            if !r.boundary { return None; }
            let base = self.merged.bases[i] as usize;
            if !self.merged.roots[base..base + r.count as usize].contains(&component) {
                return None;
            }
            let x = i as u32 % self.index.cols * SIDE;
            let y = i as u32 / self.index.cols * SIDE;
            Some((x, y, x + r.width, y + r.height))
        })
    }

    #[inline]
    pub(super) fn component(&self, cell: u32) -> u32 {
        let (index, id) = self.index.local(cell % self.width, cell / self.width);
        if id == EMPTY {
            u32::MAX
        } else {
            self.merged.roots[(self.merged.bases[index] + u32::from(id)) as usize]
        }
    }
}

impl Components {
    pub(super) fn new(width: u32, height: u32) -> Self {
        let cols = width.div_ceil(SIDE);
        let rows = height.div_ceil(SIDE);
        Self {
            cols, rows, retained: 0,
            blocks: (0..cols * rows).map(|_| Block::default()).collect(),
            merged: OnceLock::new(),
        }
    }

    pub(super) fn bytes(&self) -> usize {
        let bytes = self.merged.get().map_or(self.retained, |m| {
            m.block_bytes + (m.roots.capacity() + m.bases.capacity()) * size_of::<u32>()
        });
        self.blocks.capacity() * size_of::<Block>() + bytes
    }

    /// Invalidating a batch only drops each affected allocation once.
    pub(super) fn invalidate(&mut self, x0: u32, y0: u32, x1: u32, y1: u32) {
        if let Some(old) = self.merged.take() {
            self.retained = old.block_bytes;
        }
        let (left, right) = (x0 / SIDE, x1 / SIDE);
        let (top, bottom) = (y0 / SIDE, y1 / SIDE);
        // A previously discarded block already lost all neighbouring links.
        if left == right && top == bottom
            && self.blocks[(top * self.cols + left) as usize].regions.get().is_none()
        {
            return;
        }
        for by in top.saturating_sub(1)..=(bottom + 1).min(self.rows - 1) {
            for bx in left.saturating_sub(1)..=(right + 1).min(self.cols - 1) {
                let block = &mut self.blocks[(by * self.cols + bx) as usize];
                if let Some(links) = block.crossings.take() {
                    self.retained -= size_of_val(&*links);
                }
                if (left..=right).contains(&bx) && (top..=bottom).contains(&by) {
                    if let Some(regions) = block.regions.take() {
                        self.retained -= regions.ids.bytes();
                    }
                }
            }
        }
    }

    #[inline]
    fn local(&self, x: u32, y: u32) -> (usize, u16) {
        let index = (y / SIDE * self.cols + x / SIDE) as usize;
        let r = self.blocks[index].regions.get().expect("regions built before merging");
        (index, r.id(x % SIDE, y % SIDE))
    }

    pub(super) fn labels<'a>(&'a self, map: &CollisionMap, edges: &[u8]) -> Labels<'a> {
        let merged = self.merged.get_or_init(|| {
            let mut bases = Vec::with_capacity(self.blocks.len());
            let mut count = 0;
            let mut block_bytes = 0;
            for (i, block) in self.blocks.iter().enumerate() {
                let r = block.regions.get_or_init(|| {
                    let x = i as u32 % self.cols * SIDE;
                    let y = i as u32 / self.cols * SIDE;
                    Regions::build(map, edges, x, y)
                });
                bases.push(count);
                count += r.count;
                block_bytes += r.ids.bytes();
            }
            // Rejoin from scratch so removing a bridge splits even a region
            // spanning the entire map. No per-cell flood crosses a block edge.
            let mut roots: Vec<_> = (0..count).collect();
            for (i, block) in self.blocks.iter().enumerate() {
                let links = block.crossings.get_or_init(|| self.crossings(i, map.width, edges));
                block_bytes += size_of_val(&**links);
                for link in links {
                    let a = root(&mut roots, bases[i] + u32::from(link.from));
                    let b = root(&mut roots, bases[link.other as usize] + u32::from(link.to));
                    roots[a.max(b) as usize] = a.min(b);
                }
            }
            // Parents always have smaller indices. One forward pass flattens all paths.
            for i in 0..roots.len() {
                roots[i] = roots[roots[i] as usize];
            }
            Merged { bases, roots, block_bytes }
        });
        Labels { index: self, merged, width: map.width }
    }

    fn crossings(&self, index: usize, width: u32, edges: &[u8]) -> Box<[Crossing]> {
        let x0 = index as u32 % self.cols * SIDE;
        let y0 = index as u32 / self.cols * SIDE;
        let r = self.blocks[index].regions.get().unwrap();
        let mut links = Vec::new();
        let mut emit = |x: u32, y: u32, directions: [usize; 3]| {
            let mask = edges[(y * width + x) as usize];
            let (_, from) = self.local(x, y);
            for direction in directions {
                if mask & (1 << direction) == 0 { continue; }
                let (dx, dy, _) = NAV_STEPS[direction];
                let (other, to) = self.local((i64::from(x) + dx) as u32, (i64::from(y) + dy) as u32);
                let link = Crossing { other: other as u32, from, to };
                if links.last() != Some(&link) {
                    links.push(link);
                }
            }
        };
        // Centre connectivity is symmetric. Visit east and south seams
        // including both diagonals, even at a four-block corner.
        if x0 + r.width < width {
            for y in y0..y0 + r.height {
                emit(x0 + r.width - 1, y, [0, 4, 7]);
            }
        }
        if y0 / SIDE + 1 < self.rows {
            for x in x0..x0 + r.width {
                emit(x, y0 + r.height - 1, [1, 4, 5]);
            }
        }
        links.into_boxed_slice()
    }
}

fn root(parents: &mut [u32], mut i: u32) -> u32 {
    while parents[i as usize] != i {
        let parent = parents[i as usize];
        parents[i as usize] = parents[parent as usize];
        i = parents[i as usize];
    }
    i
}

impl Regions {
    #[inline]
    fn id(&self, x: u32, y: u32) -> u16 {
        match &self.ids {
            RegionIds::Uniform => if self.count == 0 { EMPTY } else { 0 },
            RegionIds::OpenRows(rows) => if rows[y as usize] & (1 << x) == 0 { EMPTY } else { 0 },
            RegionIds::Cells(ids) => ids[(y * self.width + x) as usize],
        }
    }

    // A single horizontal run can seed both halves of the block. If every
    // run in the next row touches the previous row, all open cells connect
    // using only cardinal edges. Failing this proof requires the full flood.
    fn connected_rows(map: &CollisionMap, x: u32, y: u32, w: u32, h: u32) -> Option<Box<[u32]>> {
        if !map.local_edges() { return None; }
        let mut storage = [0u32; SIDE as usize];
        let rows = &mut storage[..h as usize];
        let mask = u32::MAX >> (32 - w);
        for (dy, row) in rows.iter_mut().enumerate() {
            let bit = ((y + dy as u32) * map.width + x) as usize;
            // Up to five bytes for an unaligned 32-bit row at the map tail.
            let bytes = &map.blocked[bit / 8..];
            let mut word = [0u8; 8];
            let n = bytes.len().min(5);
            word[..n].copy_from_slice(&bytes[..n]);
            *row = !(u64::from_le_bytes(word) >> (bit % 8)) as u32 & mask;
        }
        let seed = rows.iter().position(|&row| row != 0 && (row & !(row << 1)).is_power_of_two())?;
        for i in (0..seed).rev().chain(seed + 1..rows.len()) {
            let previous = if i < seed { rows[i + 1] } else { rows[i - 1] };
            let mut bits = rows[i];
            while bits != 0 {
                // Adding the lowest set bit clears the lowest run of ones.
                let remaining = bits & bits.wrapping_add(bits & bits.wrapping_neg());
                if (bits ^ remaining) & previous == 0 { return None; }
                bits = remaining;
            }
        }
        Some(rows.to_vec().into_boxed_slice())
    }

    fn build(map: &CollisionMap, edges: &[u8], x0: u32, y0: u32) -> Self {
        let width = SIDE.min(map.width - x0);
        let height = SIDE.min(map.height - y0);
        // A west edge from every non-first column and a north edge
        // from each row start prove a spanning tree. Uniform blocks need
        // neither an allocation nor a flood. Check the singleton too.
        let mut boundary = false;
        if map.cell_is_open(i64::from(x0), i64::from(y0)) && (0..height).all(|y| {
            let start = ((y0 + y) * map.width + x0) as usize;
            let row = &edges[start..start + width as usize];
            boundary |= row.iter().any(|&mask| mask != u8::MAX);
            (y == 0 || row[0] & (1 << 3) != 0) && row[1..].iter().all(|&mask| mask & (1 << 2) != 0)
        }) {
            return Self { width, height, count: 1, boundary, ids: RegionIds::Uniform };
        }
        if let Some(rows) = Self::connected_rows(map, x0, y0, width, height) {
            return Self { width, height, count: 1, boundary: true, ids: RegionIds::OpenRows(rows) };
        }
        let mut ids = vec![EMPTY; (width * height) as usize].into_boxed_slice();
        let mut queue = [0u16; (SIDE * SIDE) as usize];
        let mut count = 0u16;
        for seed in 0..width * height {
            if ids[seed as usize] != EMPTY || !map.cell_is_open(
                i64::from(x0 + seed % width), i64::from(y0 + seed / width),
            ) { continue; }
            queue[0] = seed as u16;
            ids[seed as usize] = count;
            let (mut read, mut len) = (0, 1);
            while read < len {
                let cell = u32::from(queue[read]);
                read += 1;
                let (x, y) = (cell % width, cell / width);
                let mask = edges[((y0 + y) * map.width + x0 + x) as usize];
                for (dir, &(dx, dy, _)) in NAV_STEPS.iter().enumerate() {
                    if mask & (1 << dir) == 0 { continue; }
                    let (nx, ny) = ((i64::from(x) + dx) as u32, (i64::from(y) + dy) as u32);
                    if nx >= width || ny >= height { continue; }
                    let next = (ny * width + nx) as usize;
                    if ids[next] == EMPTY {
                        ids[next] = count;
                        queue[len] = next as u16;
                        len += 1;
                    }
                }
            }
            count += 1;
        }
        let ids = if count == 0 { RegionIds::Uniform } else { RegionIds::Cells(ids) };
        Self { width, height, count: u32::from(count), boundary: count != 0, ids }
    }
}
