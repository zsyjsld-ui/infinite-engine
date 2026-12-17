use std::num::NonZeroU32;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use crate::{EntityId, GridPosition, MovementStatus, Tick, World};

pub const MAX_SYNC_ENTITIES: usize = 65_536;
pub const MAX_VISIBLE_ENTITIES: usize = 4096;
pub const MAX_MOTION_WINDOW_PACKETS: usize = 16;
pub const MAX_DATAGRAM_BASELINES: usize = 32;
const DELAYED_DATAGRAM_STRIDE: u8 = 10;
const MAX_VIEW_CELLS: i64 = 4096;
mod opponents;

pub(crate) fn key(id: EntityId) -> (u32,u32) { (id.index,id.generation) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionState {
    pub entity: EntityId,
    pub position: GridPosition,
    pub movement: MovementStatus,
    pub motion_revision: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewRect { pub min: GridPosition, pub max: GridPosition }
impl ViewRect {
    pub fn contains(self, p: GridPosition) -> bool {
        p.x >= self.min.x && p.x <= self.max.x && p.y >= self.min.y && p.y <= self.max.y
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncError {
    InvalidView, LimitExceeded, NoFrame, WaitingForAck, WrongStream,
    OutOfOrder, StaleTick, Malformed, MissingEntity, DuplicateEntity,
}
#[derive(Clone, Copy)]
struct Entry {
    cell: (i64,i64), state: MotionState,
    previous: Option<usize>, next: Option<usize>,
}
#[derive(Clone,Copy,Default,PartialEq,Eq)]
struct CellRevision { geometry:u64,membership:u64 }
#[derive(Clone)]
struct Bucket { head:usize,revision:CellRevision }
#[derive(Clone,Copy,PartialEq,Eq)]
struct CellRect { x0:i64,x1:i64,y0:i64,y1:i64 }
impl CellRect {
    fn cells(self)->impl Iterator<Item=(i64,i64)>{(self.x0..=self.x1).flat_map(move|x|(self.y0..=self.y1).map(move|y|(x,y)))}
    fn contains(self,(x,y):(i64,i64))->bool{x>=self.x0&&x<=self.x1&&y>=self.y0&&y<=self.y1}
    fn contains_rect(self,other:Self)->bool{self.contains((other.x0,other.y0))&&self.contains((other.x1,other.y1))}
    fn disjoint(self,other:Self)->bool{self.x1<other.x0||other.x1<self.x0||self.y1<other.y0||other.y1<self.y0}
}
#[derive(Clone)]
struct CellCrossing { row:usize,old:(i64,i64),new:(i64,i64),old_position:GridPosition }
#[derive(Clone)]
struct CrossingBlock { start:usize,end:usize,bounds:CellRect,positions:ViewRect }
const CROSSING_BLOCK_SIZE:usize=32;

/// One bounded membership cache per recipient. Strong identity prevents address
/// reuse after a source frame is dropped; it does not retain the frame itself.
#[derive(Default)]
pub(crate) struct VisibleRows {
    source:Option<Arc<()>>,revision:u64,view:Option<ViewRect>,
    pub(crate) rows:Vec<(EntityId,usize)>,
    cells:Option<CellRect>,cell_revisions:Vec<CellRevision>,
    candidates:Vec<(EntityId,usize)>,complete:bool,
    entering:Vec<(EntityId,usize)>,
}
impl VisibleRows{
    pub(crate) fn retained_payload_capacity_bytes(&self)->usize{
        (self.rows.capacity()+self.candidates.capacity()+self.entering.capacity())*std::mem::size_of::<(EntityId,usize)>()+self.cell_revisions.capacity()*std::mem::size_of::<CellRevision>()
    }
}

/// Capture once after all commands/movement for the tick; share this immutable
/// frame across recipients. Dense rows mirror the world's iteration order.
/// Capture scans rows, but only changes bucket membership for added/removed
/// rows or cell crossings. A geometry revision allows recipients to reuse sorted
/// membership while reading fresh component/movement state from the current rows.
pub struct SpatialFrame {
    cell_size: NonZeroU32,
    pub(crate) tick: Option<Tick>,
    entries: Vec<Entry>,
    buckets: HashMap<(i64,i64),Bucket>,
    geometry_source:Arc<()>,geometry_revision:u64,
    // A conservative bound. Incremental captures may widen it, never shrink
    // past an entity omitted from the motion journal.
    bounds: Option<ViewRect>,
    crossing_base:u64,layout_changed:bool,in_cell_moved:bool,
    crossings:Vec<CellCrossing>,crossing_blocks:Vec<CrossingBlock>,
    world_source:Option<Arc<()>>,
    structural_revision:u64,
    motion_cursor:u64,
    dirty_rows:Vec<usize>,
}
impl SpatialFrame {
    pub fn tick(&self)->Option<Tick>{self.tick}
    /// Retained element capacity, including indexed bucket payload. Excludes
    /// allocator metadata and hash-table control/unused allocation rounding.
    pub fn retained_payload_capacity_bytes(&self)->usize{
        self.entries.capacity()*std::mem::size_of::<Entry>()
        +self.buckets.capacity()*std::mem::size_of::<((i64,i64),Bucket)>()
        +self.crossings.capacity()*std::mem::size_of::<CellCrossing>()
        +self.crossing_blocks.capacity()*std::mem::size_of::<CrossingBlock>()
    }
    // Only for immutable retained frames. Two mutable forks must never share
    // geometry identity/revision, so SpatialFrame deliberately does not Clone.
    pub(crate) fn frozen_copy(&self)->Self{Self{cell_size:self.cell_size,tick:self.tick,entries:self.entries.clone(),buckets:self.buckets.clone(),geometry_source:self.geometry_source.clone(),geometry_revision:self.geometry_revision,bounds:self.bounds,crossing_base:self.crossing_base,layout_changed:self.layout_changed,in_cell_moved:self.in_cell_moved,crossings:self.crossings.clone(),crossing_blocks:self.crossing_blocks.clone(),world_source:self.world_source.clone(),structural_revision:self.structural_revision,motion_cursor:self.motion_cursor,dirty_rows:Vec::new()}}
    pub fn new(cell_size: NonZeroU32) -> Self { Self { cell_size, tick: None, entries: Vec::new(), buckets: HashMap::new(),geometry_source:Arc::new(()),geometry_revision:0,bounds:None,crossing_base:0,layout_changed:false,in_cell_moved:false,crossings:Vec::new(),crossing_blocks:Vec::new(),world_source:None,structural_revision:0,motion_cursor:0,dirty_rows:Vec::new() } }
    fn include_position(&mut self, p: GridPosition) {
        let bounds = self.bounds.get_or_insert(ViewRect { min: p, max: p });
        bounds.min.x = bounds.min.x.min(p.x);
        bounds.min.y = bounds.min.y.min(p.y);
        bounds.max.x = bounds.max.x.max(p.x);
        bounds.max.y = bounds.max.y.max(p.y);
    }

    pub fn capture(&mut self, world: &World) -> Result<(),SyncError> {
        if world.len() > MAX_SYNC_ENTITIES { return Err(SyncError::LimitExceeded); }
        self.crossing_base=self.geometry_revision;self.layout_changed=false;self.in_cell_moved=false;
        self.crossings.clear();self.crossing_blocks.clear();
        let size = i64::from(self.cell_size.get());
        let next_revision=self.geometry_revision.checked_add(1).unwrap_or(1);
        let mut geometry_changed=false;
        // Crowds often move together in the same cell. Its geometry stamp is
        // identical for this entire pass. Membership still needs its own write
        // for each change of entity identity.
        let mut stamped_cell = None;
        self.bounds = None;
        for (row,state) in world.motion_states().enumerate() {
            self.include_position(state.position);
            if let Some(old) = self.entries.get(row) {
                if old.state == state { continue; }
                // Even movement inside one bucket can cross a view boundary.
                geometry_changed|=old.state.entity!=state.entity||old.state.position!=state.position;
                let identity_changed=old.state.entity!=state.entity;
                self.layout_changed|=identity_changed;
                // Status/id-only changes and movement within a bucket do not
                // require unlinking. Slot reuse and dense swap removal are
                // handled by replacing this row's complete captured state.
                let mut relinked=false;
                if old.state.position != state.position {
                    let cell = (i64::from(state.position.x).div_euclid(size),i64::from(state.position.y).div_euclid(size));
                    if old.cell != cell {
                        self.crossings.push(CellCrossing{row,old:old.cell,new:cell,old_position:old.state.position});
                        self.unlink(row,next_revision);
                        self.entries[row].cell = cell;
                        self.link(row,next_revision);
                        relinked=true;
                    }else{self.in_cell_moved=true;}
                }
                if !relinked&&(identity_changed||self.entries[row].state.position!=state.position){
                    let cell = self.entries[row].cell;
                    if identity_changed || stamped_cell != Some(cell) {
                        let bucket = self.buckets.get_mut(&cell).expect("indexed bucket");
                        bucket.revision.geometry = next_revision;
                        if identity_changed { bucket.revision.membership = next_revision; }
                        stamped_cell = Some(cell);
                    }
                }
                self.entries[row].state = state;
            } else {
                self.layout_changed=true;
                geometry_changed=true;
                let cell = (i64::from(state.position.x).div_euclid(size),i64::from(state.position.y).div_euclid(size));
                self.entries.push(Entry { cell,state,previous:None,next:None });
                self.link(row,next_revision);
            }
        }
        while self.entries.len() > world.len() {
            self.layout_changed=true;
            geometry_changed=true;
            self.unlink(self.entries.len()-1,next_revision);
            self.entries.pop();
        }
        if geometry_changed{
            if self.geometry_revision==u64::MAX{
                // Zero denotes an absent cell. Rebase every live stamp when
                // rotating identity so old stamps cannot alias future values.
                self.geometry_source=Arc::new(());
                for bucket in self.buckets.values_mut(){bucket.revision=CellRevision{geometry:1,membership:1};}
            }
            self.geometry_revision=next_revision;
        }
        if !self.layout_changed{self.prepare_crossings();}
        else{self.crossings.clear();}
        self.tick = Some(world.tick());
        self.world_source = Some(world.world_identity.clone());
        self.structural_revision = world.structural_revision;
        self.motion_cursor = world.motion_journal_revision;
        Ok(())
    }

    /// Use the motion journal for sparse changes and a sequential pass for dense
    /// updates. Repeated writes count toward the threshold because each needs
    /// a row lookup before deduplication. Incremental capture handles gaps,
    /// world changes and dense row swaps by falling back to a full pass.
    pub fn capture_adaptive(&mut self, world: &World) -> Result<(), SyncError> {
        let writes = world.motion_journal_revision.saturating_sub(self.motion_cursor);
        if writes <= (world.len() / 8) as u64 {
            self.capture_incremental(world).map(|_| ())
        } else {
            self.capture(world)
        }
    }

    /// Incrementally synchronize only entities whose positions/statuses changed since the
    /// previous capture (`O(k)` over active movers, `O(1)` when stationary), avoiding
    /// repeated full-world `motion_states()` scans across sub-frame AoE/projectile cuts.
    pub fn capture_incremental(&mut self, world: &World) -> Result<usize, SyncError> {
        if world.len() > MAX_SYNC_ENTITIES { return Err(SyncError::LimitExceeded); }
        let same_world = self.world_source.as_ref().is_some_and(|s| Arc::ptr_eq(s, &world.world_identity));
        let journal_intact = world.motion_journal.front().is_none_or(|&(rev, _)| self.motion_cursor >= rev - 1);
        if !same_world
            || self.structural_revision != world.structural_revision
            || self.entries.len() != world.len()
            || !journal_intact
        {
            self.capture(world)?;
            return Ok(world.len());
        }
        if self.motion_cursor == world.motion_journal_revision {
            self.tick = Some(world.tick());
            return Ok(0);
        }
        self.crossing_base = self.geometry_revision;
        self.layout_changed = false;
        self.in_cell_moved = false;
        self.crossings.clear();
        self.crossing_blocks.clear();
        self.dirty_rows.clear();
        for &(rev, entity) in world.motion_journal.iter().rev() {
            if rev <= self.motion_cursor { break; }
            if let Ok(row) = world.dense_index(entity) {
                self.dirty_rows.push(row);
            }
        }
        self.dirty_rows.sort_unstable();
        self.dirty_rows.dedup();
        let size = i64::from(self.cell_size.get());
        let next_revision = self.geometry_revision.checked_add(1).unwrap_or(1);
        let mut geometry_changed = false;
        for idx in 0..self.dirty_rows.len() {
            let row = self.dirty_rows[idx];
            let state = world.motion_state_at(row);
            self.include_position(state.position);
            let old = self.entries[row];
            if old.state == state { continue; }
            geometry_changed |= old.state.entity != state.entity || old.state.position != state.position;
            let identity_changed = old.state.entity != state.entity;
            self.layout_changed |= identity_changed;
            let mut relinked = false;
            if old.state.position != state.position {
                let cell = (i64::from(state.position.x).div_euclid(size), i64::from(state.position.y).div_euclid(size));
                if old.cell != cell {
                    self.crossings.push(CellCrossing { row, old: old.cell, new: cell, old_position: old.state.position });
                    self.unlink(row, next_revision);
                    self.entries[row].cell = cell;
                    self.link(row, next_revision);
                    relinked = true;
                } else {
                    self.in_cell_moved = true;
                }
            }
            if !relinked && (identity_changed || self.entries[row].state.position != state.position) {
                let bucket = self.buckets.get_mut(&self.entries[row].cell).expect("indexed bucket");
                bucket.revision.geometry = next_revision;
                if identity_changed { bucket.revision.membership = next_revision; }
            }
            self.entries[row].state = state;
        }
        if geometry_changed {
            if self.geometry_revision == u64::MAX {
                self.geometry_source = Arc::new(());
                for bucket in self.buckets.values_mut() { bucket.revision = CellRevision { geometry: 1, membership: 1 }; }
            }
            self.geometry_revision = next_revision;
        }
        if !self.layout_changed { self.prepare_crossings(); } else { self.crossings.clear(); }
        self.tick = Some(world.tick());
        self.motion_cursor = world.motion_journal_revision;
        Ok(self.dirty_rows.len())
    }
    /// Sort at most once per capture, shared by all recipients. Ordered dense
    /// layouts need no sort. Blocks let recipients skip wholly internal/remote moves.
    fn prepare_crossings(&mut self){
        if !self.crossings.windows(2).all(|w|key(self.entries[w[0].row].state.entity)<key(self.entries[w[1].row].state.entity)){
            self.crossings.sort_unstable_by_key(|c|key(self.entries[c.row].state.entity));
        }
        for start in (0..self.crossings.len()).step_by(CROSSING_BLOCK_SIZE){
            let end=(start+CROSSING_BLOCK_SIZE).min(self.crossings.len());let first=&self.crossings[start];
            let mut bounds=CellRect{x0:first.old.0,x1:first.old.0,y0:first.old.1,y1:first.old.1};
            let mut positions=ViewRect{min:first.old_position,max:first.old_position};
            for crossing in &self.crossings[start..end]{for (x,y) in [crossing.old,crossing.new]{bounds.x0=bounds.x0.min(x);bounds.x1=bounds.x1.max(x);bounds.y0=bounds.y0.min(y);bounds.y1=bounds.y1.max(y);}}
            for crossing in &self.crossings[start..end]{for p in [crossing.old_position,self.entries[crossing.row].state.position]{
                positions.min.x=positions.min.x.min(p.x);positions.min.y=positions.min.y.min(p.y);
                positions.max.x=positions.max.x.max(p.x);positions.max.y=positions.max.y.max(p.y);
            }}
            self.crossing_blocks.push(CrossingBlock{start,end,bounds,positions});
        }
    }
    fn unlink(&mut self, row:usize, revision:u64) {
        let entry = self.entries[row];
        if let Some(previous) = entry.previous { self.entries[previous].next = entry.next; }
        if let Some(next) = entry.next { self.entries[next].previous = entry.previous; }
        if entry.previous.is_none()&&entry.next.is_none(){self.buckets.remove(&entry.cell);}
        else{
            let bucket=self.buckets.get_mut(&entry.cell).expect("indexed bucket");
            if entry.previous.is_none(){bucket.head=entry.next.expect("remaining head");}
            bucket.revision=CellRevision{geometry:revision,membership:revision};
        }
    }
    fn link(&mut self, row:usize, revision:u64) {
        let cell = self.entries[row].cell;
        let next = self.buckets.insert(cell,Bucket{head:row,revision:CellRevision{geometry:revision,membership:revision}}).map(|b|b.head);
        self.entries[row].previous = None;
        self.entries[row].next = next;
        if let Some(next) = next { self.entries[next].previous = Some(row); }
    }
    pub fn visible(&self, view: ViewRect) -> Result<Vec<MotionState>,SyncError> {
        let mut result = Vec::new(); self.collect(view,&mut result)?; Ok(result)
    }
    pub(crate) fn collect(&self, view: ViewRect, out: &mut Vec<MotionState>) -> Result<(),SyncError> {
        out.clear();
        self.visit_visible(view,|_,state|out.push(state))?;
        out.sort_unstable_by_key(|state| key(state.entity));
        Ok(())
    }
    /// Row indices refer to this capture's world iteration order, never entity
    /// slot numbers. Paired component frames can avoid per-recipient hash lookups.
    pub(crate) fn collect_rows(&self, view: ViewRect, out: &mut Vec<(EntityId,usize)>) -> Result<(),SyncError> {
        out.clear();
        self.visit_visible(view,|row,state|out.push((state.entity,row)))?;
        out.sort_unstable_by_key(|(entity,_)|key(*entity));
        Ok(())
    }
    /// Returns true only when the previous successful membership query is reused.
    pub(crate) fn collect_rows_cached(&self,view:ViewRect,cache:&mut VisibleRows)->Result<bool,SyncError>{
        if self.tick.is_none(){return Err(SyncError::NoFrame);}
        let same_source=cache.source.as_ref().is_some_and(|source|Arc::ptr_eq(source,&self.geometry_source));
        if same_source&&cache.revision==self.geometry_revision&&cache.view==Some(view){
            return Ok(true);
        }
        let cells=match self.view_cells(view){Ok(cells)=>cells,Err(error)=>{cache.source=None;return Err(error)}};
        // When the exact view contains everyone, sorted identities survive
        // any movement since the preceding geometry revision. Discard old
        // bucket stamps so a partial view always rebuilds before reusing them.
        if same_source && cache.rows.len() == self.entries.len()
            && (cache.revision == self.geometry_revision
                || (!self.layout_changed && cache.revision == self.crossing_base))
            && self.bounds.is_some_and(|b| view.contains(b.min) && view.contains(b.max))
        {
            cache.view = Some(view);
            cache.revision = self.geometry_revision;
            cache.cells = None;
            cache.cell_revisions.clear();
            return Ok(false);
        }
        if same_source&&cache.cells==Some(cells){
            // A complete, contiguous crossing-only journal can prove both the
            // cell union and exact visible membership unchanged. Keep the rows,
            // but always read their new positions/components from this frame.
            if cache.complete&&!self.layout_changed&&!self.in_cell_moved
                &&cache.revision==self.crossing_base&&cache.view==Some(view)
                &&self.crossings_preserve_rows(cells,view){
                let mut geometry_same=true;
                for (cell,stamp) in cells.cells().zip(&mut cache.cell_revisions){
                    let current=self.cell_revision(cell);geometry_same&=stamp.geometry==current.geometry;*stamp=current;
                }
                cache.revision=self.geometry_revision;
                // Remote-only changes still report reuse as before; local
                // journal validation keeps the existing false result.
                return Ok(geometry_same);
            }
            let(mut geometry_same,mut membership_same)=(true,true);
            if cache.revision!=self.geometry_revision{
                for (cell,old) in cells.cells().zip(&mut cache.cell_revisions){
                    let current=self.cell_revision(cell);
                    geometry_same&=old.geometry==current.geometry;membership_same&=old.membership==current.membership;
                    *old=current;
                    // Both incremental repair and full rebuild refresh all saved
                    // stamps. Do not query the remaining cells twice here.
                    if !membership_same{break;}
                }
            }
            if geometry_same&&cache.view==Some(view){cache.revision=self.geometry_revision;return Ok(true);}
            if membership_same&&cache.complete{
                // Positions or exact view bounds changed, but sorted cell
                // membership and dense row indices are still valid.
                self.filter_candidates(view,cache);
                cache.view=Some(view);cache.revision=self.geometry_revision;return Ok(false);
            }
            if cache.complete&&!self.layout_changed&&cache.revision==self.crossing_base&&self.patch_crossings(cells,cache){
                self.filter_candidates(view,cache);
                for (cell,stamp) in cells.cells().zip(&mut cache.cell_revisions){*stamp=self.cell_revision(cell);}
                cache.view=Some(view);cache.revision=self.geometry_revision;return Ok(false);
            }
        }
        if same_source&&cache.complete&&cache.cells.is_some_and(|old|old!=cells&&!old.disjoint(cells))
            &&(cache.revision==self.geometry_revision||(!self.layout_changed&&cache.revision==self.crossing_base))
            &&self.patch_view(cache.cells.unwrap(),cells,cache){
            self.filter_candidates(view,cache);
            cache.cell_revisions.clear();cache.cell_revisions.extend(cells.cells().map(|cell|self.cell_revision(cell)));
            cache.cells=Some(cells);cache.view=Some(view);cache.revision=self.geometry_revision;return Ok(false);
        }
        // A failed query may leave partial scratch rows. Never mark them valid,
        // including when the caller next retries its previously valid view.
        cache.source=None;
        cache.candidates.clear();cache.cell_revisions.clear();let mut complete=true;
        for cell in cells.cells(){
            let bucket=self.buckets.get(&cell);
            cache.cell_revisions.push(bucket.map_or(CellRevision::default(),|b|b.revision));
            if !complete{continue;}
            let mut cursor=bucket.map(|b|b.head);
            while let Some(row)=cursor{
                if cache.candidates.len()==MAX_VISIBLE_ENTITIES{complete=false;cache.candidates.clear();break;}
                let entry=&self.entries[row];cache.candidates.push((entry.state.entity,row));cursor=entry.next;
            }
        }
        if complete{
            cache.candidates.sort_unstable_by_key(|&(entity,_)|key(entity));self.filter_candidates(view,cache);
        }else{
            // Dense edge cells may hold more candidates than the visible limit.
            // Bound cache memory without rejecting an otherwise valid view.
            self.collect_rows(view,&mut cache.rows)?;
        }
        cache.cells=Some(cells);cache.complete=complete;
        cache.revision=self.geometry_revision;cache.view=Some(view);cache.source=Some(Arc::clone(&self.geometry_source));
        Ok(false)
    }
    /// A contiguous capture with unchanged dense layout can update the sorted
    /// union directly. Moves between two covered cells do not change that union.
    fn crossings_preserve_rows(&self,cells:CellRect,view:ViewRect)->bool{
        for block in &self.crossing_blocks{
            if cells.disjoint(block.bounds){continue;}
            if cells.contains_rect(block.bounds)&&view.contains(block.positions.min)&&view.contains(block.positions.max){continue;}
            for crossing in &self.crossings[block.start..block.end]{
                if cells.contains(crossing.old)!=cells.contains(crossing.new)
                    ||view.contains(crossing.old_position)!=view.contains(self.entries[crossing.row].state.position){return false;}
            }
        }
        true
    }
    fn patch_crossings(&self,cells:CellRect,cache:&mut VisibleRows)->bool{
        cache.entering.clear();let mut leaving=false;
        for block in &self.crossing_blocks{
            if cells.contains_rect(block.bounds)||cells.disjoint(block.bounds){continue;}
            for crossing in &self.crossings[block.start..block.end]{
                let old=cells.contains(crossing.old);let new=cells.contains(crossing.new);
                if new&&!old{
                    if cache.entering.len()==MAX_VISIBLE_ENTITIES{return false;}
                    cache.entering.push((self.entries[crossing.row].state.entity,crossing.row));
                }else if old&&!new{leaving=true;}
            }
        }
        if leaving{cache.candidates.retain(|&(_,row)|cells.contains(self.entries[row].cell));}
        Self::merge_entering(cache)
    }
    /// Preserve the old/new cell intersection. Query only newly covered strips;
    /// add journal arrivals into the intersection when movement happened as well.
    fn patch_view(&self,old:CellRect,cells:CellRect,cache:&mut VisibleRows)->bool{
        cache.entering.clear();
        for cell in cells.cells(){
            if old.contains(cell){continue;}
            let mut cursor=self.buckets.get(&cell).map(|b|b.head);
            while let Some(row)=cursor{
                if cache.entering.len()==MAX_VISIBLE_ENTITIES{return false;}
                let entry=&self.entries[row];cache.entering.push((entry.state.entity,row));cursor=entry.next;
            }
        }
        if cache.revision!=self.geometry_revision{
            for block in &self.crossing_blocks{
                if old.contains_rect(block.bounds)||cells.disjoint(block.bounds){continue;}
                for crossing in &self.crossings[block.start..block.end]{
                    if !old.contains(crossing.old)&&old.contains(crossing.new)&&cells.contains(crossing.new){
                        if cache.entering.len()==MAX_VISIBLE_ENTITIES{return false;}
                        cache.entering.push((self.entries[crossing.row].state.entity,crossing.row));
                    }
                }
            }
        }
        // Old members moving into a new strip were collected above. Retain only
        // the intersection, so each entity enters the merge exactly once.
        cache.candidates.retain(|&(_,row)|{let cell=self.entries[row].cell;old.contains(cell)&&cells.contains(cell)});
        cache.entering.sort_unstable_by_key(|&(id,_)|key(id));
        Self::merge_entering(cache)
    }
    fn merge_entering(cache:&mut VisibleRows)->bool{
        if cache.candidates.len()+cache.entering.len()>MAX_VISIBLE_ENTITIES{return false;}
        if !cache.entering.is_empty(){
            cache.rows.clear();let(mut a,mut b)=(0,0);
            while a<cache.candidates.len()&&b<cache.entering.len(){
                if key(cache.candidates[a].0)<key(cache.entering[b].0){cache.rows.push(cache.candidates[a]);a+=1;}
                else{cache.rows.push(cache.entering[b]);b+=1;}
            }
            cache.rows.extend_from_slice(&cache.candidates[a..]);cache.rows.extend_from_slice(&cache.entering[b..]);
            std::mem::swap(&mut cache.rows,&mut cache.candidates);
        }
        true
    }
    fn cell_revision(&self,cell:(i64,i64))->CellRevision{self.buckets.get(&cell).map_or(CellRevision::default(),|b|b.revision)}
    fn filter_candidates(&self,view:ViewRect,cache:&mut VisibleRows){
        cache.rows.clear();cache.rows.extend(cache.candidates.iter().copied().filter(|&(_,row)|view.contains(self.entries[row].state.position)));
    }
    fn collect_cached(&self,view:ViewRect,cache:&mut VisibleRows,out:&mut Vec<MotionState>)->Result<(),SyncError>{
        self.collect_rows_cached(view,cache)?;
        out.clear();out.extend(cache.rows.iter().map(|&(_,row)|self.entries[row].state));Ok(())
    }
    pub(crate) fn positions(&self) -> impl Iterator<Item = GridPosition> + '_ {
        self.entries.iter().map(|row| row.state.position)
    }

    pub(crate) fn validate_view(&self, view: ViewRect) -> Result<(),SyncError> {
        self.view_cells(view).map(|_| ())
    }

    fn view_cells(&self,view:ViewRect)->Result<CellRect,SyncError>{
        if self.tick.is_none() { return Err(SyncError::NoFrame); }
        if view.min.x > view.max.x || view.min.y > view.max.y { return Err(SyncError::InvalidView); }
        let size = i64::from(self.cell_size.get());
        let (x0,x1,y0,y1) = (i64::from(view.min.x).div_euclid(size),i64::from(view.max.x).div_euclid(size),
            i64::from(view.min.y).div_euclid(size),i64::from(view.max.y).div_euclid(size));
        if (x1-x0+1).saturating_mul(y1-y0+1) > MAX_VIEW_CELLS { return Err(SyncError::LimitExceeded); }
        Ok(CellRect{x0,x1,y0,y1})
    }
    fn visit_visible(&self, view: ViewRect, mut push:impl FnMut(usize,MotionState)) -> Result<(),SyncError> {
        let cells=self.view_cells(view)?;
        let mut count=0;
        for cell in cells.cells(){
            let mut cursor = self.buckets.get(&cell).map(|b|b.head);
            while let Some(row) = cursor {
                let e = &self.entries[row];
                cursor = e.next;
                if view.contains(e.state.position) {
                    if count == MAX_VISIBLE_ENTITIES { return Err(SyncError::LimitExceeded); }
                    count+=1;push(row,e.state);
                }
            }
        }
        Ok(())
    }

    /// Combat queries share the buckets but not the replication hit cap. Charge
    /// every visited bucket/entry, even entries outside the precise rectangle,
    /// so a dense boundary cell cannot hide unbounded candidate work.
    pub(crate) fn visit_combat_candidates(
        &self, view: ViewRect, budget: &mut crate::CombatQueryBudget,
        mut visit: impl FnMut(MotionState, &mut crate::CombatQueryBudget) -> Result<(), crate::CombatQueryError>,
    ) -> Result<(), crate::CombatQueryError> {
        let cells = self.view_cells(view).map_err(crate::CombatQueryError::Spatial)?;
        for cell in cells.cells() {
            budget.cell()?;
            let mut cursor = self.buckets.get(&cell).map(|b| b.head);
            while let Some(row) = cursor {
                budget.candidate()?;
                let entry = &self.entries[row];
                cursor = entry.next;
                if view.contains(entry.state.position) { visit(entry.state, budget)?; }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxisChange { pub value: i32, pub delta: Option<i16> }
impl AxisChange {
    fn between(old: i32, value: i32) -> Option<Self> {
        (old != value).then(|| Self { value, delta: i16::try_from(i64::from(value)-i64::from(old)).ok() })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncChange {
    Enter(MotionState),
    Leave(EntityId),
    Update { entity: EntityId, x: Option<AxisChange>, y: Option<AxisChange>, movement: Option<MovementStatus>, motion_revision: Option<u32> },
}
impl SyncChange {
    pub fn entity(self) -> EntityId { match self {Self::Enter(s)=>s.entity,Self::Leave(e)=>e,Self::Update{entity,..}=>entity} }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncHeader { pub stream: u64, pub sequence: u64, pub base: u64, pub tick: Tick, pub reset: bool }

/// Distance-tiered two-ring motion frequency policy (`内圈满频 20Hz + 外圈降频预加载`):
/// - Entities inside the inner combat screen (`±inner_half_width`, `±inner_half_height` around `view` center)
///   replicate every tick (`20 Hz`);
/// - Entities in the outer preload ring skip pure coordinate-only micro-updates until at least
///   `outer_stride_ticks` simulation ticks have elapsed since the connection's last outer-ring update
///   (e.g. `4` = `5 Hz`), while `Enter`, `Leave`, `MovementStatus`
///   transitions, and `motion_revision` teleports ALWAYS replicate immediately with zero delay and zero drift!
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionLodPolicy {
    pub inner_half_width: i32,
    pub inner_half_height: i32,
    pub outer_stride_ticks: u8,
}

impl Default for MotionLodPolicy {
    fn default() -> Self {
        Self {
            inner_half_width: 16_384,  // ±1024 px inner combat viewport
            inner_half_height: 10_240, // ±640 px inner combat viewport
            outer_stride_ticks: 4,     // 5 Hz outer radar/preload ring
        }
    }
}

#[cfg(test)]
mod radial_motion_tests {
    use super::*;
    #[test]
    fn edge_observers_keep_the_same_inclusive_circle_on_axes_and_diagonals() {
        let rule = MotionLodPolicy { inner_half_width: 1800, inner_half_height: 1800, outer_stride_ticks: 20 };
        for (x,y) in [(48,360),(4356,3300),(2200,1680)] {
            let observer=GridPosition{x,y};
            let world_view=ViewRect{min:GridPosition{x:x-4500,y:y-3400},max:GridPosition{x:x+4500,y:y+3400}};
            let bounds=rule.inner_rect(world_view);
            for sign in [-1,1] {
                for (dx,dy,eligible) in [(1800,0,true),(0,1800,true),(1080,1440,true),(1440,1080,true),
                    (1801,0,false),(1081,1440,false),(1440,1081,false),(1600,1600,false)] {
                    let target=GridPosition{x:x+dx*sign,y:y+dy*sign};
                    assert_eq!(MotionLodPolicy::near_point(bounds,observer,Some(1800),target),eligible);
                }
            }
        }
    }
}

impl MotionLodPolicy {
    fn near_point(bounds: ViewRect, center: GridPosition, radius: Option<u32>, point: GridPosition) -> bool {
        if !bounds.contains(point) { return false; }
        radius.is_none_or(|radius| {
            let radius = u64::from(radius);
            let dx = u64::from(point.x.abs_diff(center.x));
            let dy = u64::from(point.y.abs_diff(center.y));
            dx <= radius && dy <= radius && dx * dx <= radius * radius - dy * dy
        })
    }
    #[inline]
    fn inner_rect(self, view: ViewRect) -> ViewRect {
        let cx = ((i64::from(view.min.x) + i64::from(view.max.x)) / 2) as i32;
        let cy = ((i64::from(view.min.y) + i64::from(view.max.y)) / 2) as i32;
        let hw = self.inner_half_width.max(0);
        let hh = self.inner_half_height.max(0);
        ViewRect {
            min: GridPosition {
                x: cx.saturating_sub(hw).max(view.min.x),
                y: cy.saturating_sub(hh).max(view.min.y),
            },
            max: GridPosition {
                x: cx.saturating_add(hw).min(view.max.x),
                y: cy.saturating_add(hh).min(view.max.y),
            },
        }
    }
}

struct DatagramBaseline {
    sequence: u64,
    outer_tick: Option<Tick>,
    states: Vec<MotionState>,
    sent_ms: Option<u64>,
}

/// One sender per recipient/world subscription. stream must identify that
/// subscription uniquely. Acknowledgements come from the bound recipient only.
/// Supports both 1-packet Stop-and-Wait (`window_capacity == 1`, default) and
/// bounded sliding-window delta pipelining (`2..=MAX_MOTION_WINDOW_PACKETS`).
pub struct SyncSender {
    stream: u64, issued: u64, confirmed: u64, last_tick: Tick, initialized: bool,
    baseline: Vec<MotionState>, staged: Vec<MotionState>,
    changes: Vec<SyncChange>, packet: Vec<u8>, pending: Option<SyncHeader>,
    visible:VisibleRows,
    compact_v3: bool,
    coordinate_stride: u8,
    pub(crate) pace_crowd: bool,
    pub(crate) conserve_crowd: bool,
    pub(crate) combat_waiting: bool,
    crowd: Option<(EntityId,Option<EntityId>,u8)>,
    opponents: opponents::Opponents,
    lod: Option<MotionLodPolicy>,
    pub(crate) near_radius: Option<u32>,
    last_outer_tick: Option<Tick>,
    pending_outer_tick: Option<Tick>,
    window_capacity: usize,
    in_flight: VecDeque<(SyncHeader, Vec<u8>)>,
    datagram_mode: bool,
    datagram_base_seq: u64,
    last_issued_staged: Vec<MotionState>,
    sent_states: VecDeque<DatagramBaseline>,
}
impl SyncSender {
    /// Maximum encoded size and cadence of optional opponent-only deltas.
    /// Ordinary samples and mandatory visibility changes use the normal limits.
    pub const OPPONENT_BYTES: usize = 512;
    pub const OPPONENT_STRIDE: u64 = 2;

    /// Sender baselines, change buffers and spatial membership cache payload.
    /// This is capacity accounting, not total process/allocator memory.
    pub fn retained_payload_capacity_bytes(&self)->usize{
        let v=&self.visible;
        (self.baseline.capacity()+self.staged.capacity()+self.last_issued_staged.capacity())*std::mem::size_of::<MotionState>()
        +self.changes.capacity()*std::mem::size_of::<SyncChange>()+self.packet.capacity()
        +(v.rows.capacity()+v.candidates.capacity()+v.entering.capacity())*std::mem::size_of::<(EntityId,usize)>()
        +v.cell_revisions.capacity()*std::mem::size_of::<CellRevision>()
        +self.in_flight.capacity()*std::mem::size_of::<(SyncHeader, Vec<u8>)>()
        +self.in_flight.iter().map(|(_,b)|b.capacity()).sum::<usize>()
        +self.sent_states.capacity()*std::mem::size_of::<DatagramBaseline>()
        +self.sent_states.iter().map(|s|s.states.capacity()*std::mem::size_of::<MotionState>()).sum::<usize>()
    }
    pub fn new(stream: u64) -> Self {
        Self { stream,issued:0,confirmed:0,last_tick:Tick(0),initialized:false,
            baseline:Vec::new(),staged:Vec::new(),changes:Vec::new(),packet:Vec::new(),pending:None,visible:VisibleRows::default(),
            compact_v3:false,coordinate_stride:1,pace_crowd:false,conserve_crowd:false,combat_waiting:false,crowd:None,opponents:Default::default(),lod:None,near_radius:None,last_outer_tick:None,pending_outer_tick:None,
            window_capacity:1,in_flight:VecDeque::new(),
            datagram_mode:false,datagram_base_seq:0,last_issued_staged:Vec::new(),sent_states:VecDeque::new() }
    }
    pub fn new_compact_v3(stream: u64, lod: Option<MotionLodPolicy>) -> Self {
        let mut s = Self::new(stream);
        s.compact_v3 = true;
        s.lod = lod;
        s
    }
    pub fn set_window_capacity(&mut self, packets: usize) {
        let cap = packets.clamp(if self.datagram_mode { 2 } else { 1 }, MAX_MOTION_WINDOW_PACKETS);
        if cap == self.window_capacity {
            return;
        }
        if self.pending.is_none() && self.in_flight.is_empty() {
            self.window_capacity = cap;
        }
    }
    pub fn window_capacity(&self) -> usize { self.window_capacity }
    pub fn set_datagram_mode(&mut self, enabled: bool) {
        if self.issued == 0 && self.pending.is_none() && self.in_flight.is_empty() {
            self.datagram_mode = enabled;
            if enabled && self.window_capacity < 2 {
                self.window_capacity = MAX_MOTION_WINDOW_PACKETS;
            }
        }
    }
    pub fn is_datagram_mode(&self) -> bool { self.datagram_mode }
    pub fn is_initialized(&self) -> bool { self.initialized }
    // Only the newest datagram and the last reset are kept for retries.
    // Use the bounded baseline history to time superseded packets too.
    pub(crate) fn mark_datagram_sent(&mut self, sequence: u64, now_ms: u64) {
        if let Some(state) = self.sent_states.iter_mut().rev().find(|s| s.sequence == sequence) {
            state.sent_ms.get_or_insert(now_ms);
        }
    }

    pub(crate) fn resume_datagram_clock(&mut self) {
        for state in &mut self.sent_states {
            state.sent_ms = None;
        }
    }

    pub(crate) fn datagram_age_ms(&self, now_ms: u64) -> u64 {
        self.sent_states.iter().find_map(|s| s.sent_ms)
            .map_or(0, |sent| now_ms.saturating_sub(sent))
    }

    pub(crate) fn in_flight_is_reset(&self, sequence: u64) -> bool {
        self.in_flight.iter().any(|(h, _)| h.sequence == sequence && h.reset)
    }
    pub fn in_flight_count(&self) -> usize {
        if self.datagram_mode || self.window_capacity > 1 { self.in_flight.len() } else { usize::from(self.pending.is_some()) }
    }
    pub fn window_full(&self) -> bool {
        if self.datagram_mode {
            false
        } else {
            self.in_flight_count() >= self.window_capacity
        }
    }
    pub fn stream(&self) -> u64 { self.stream }
    pub fn last_issued_sequence(&self) -> u64 { self.issued }
    pub(crate) fn in_flight_packet(&self, sequence: u64) -> Option<&[u8]> {
        self.in_flight.iter().find(|(h, _)| h.sequence == sequence).map(|(_, b)| b.as_slice())
    }
    pub fn configure_bandwidth_v2(&mut self, compact_v3: bool, lod: Option<MotionLodPolicy>) {
        // Changing only cadence must not force a full outer-ring refresh on
        // every connection in the same turn that the uplink lost capacity.
        let geometry = |p: MotionLodPolicy| (p.inner_half_width, p.inner_half_height);
        if self.lod.map(geometry) != lod.map(geometry) {
            self.last_outer_tick = None;
            self.pending_outer_tick = None;
        }
        self.compact_v3 = compact_v3;
        self.lod = lod;
    }
    pub(crate) fn observe_opponents(&mut self, owner: Option<EntityId>, target: Option<EntityId>,
        serial: u64, incoming: impl Iterator<Item = EntityId>)
    {
        self.opponents.observe(owner, target, serial, incoming);
    }
    pub(crate) fn crowd_focus(&mut self, owner:Option<EntityId>, focus:Option<EntityId>) {
        self.crowd=owner.map(|id|match (focus,self.crowd) {
            (Some(target),_) => (id,Some(target),8),
            (None,Some((prior,target,n))) if prior==id && n>0 => (id,target,n-1),
            _ => (id,None,0),
        });
    }

    /// Spread replaceable position updates across streams under node egress pressure.
    /// Lifecycle, motion state, revision changes and already issued packets are unaffected.
    pub fn set_coordinate_stride(&mut self, ticks: u8) {
        self.coordinate_stride = ticks.max(1);
    }

    pub(crate) fn pacing_datagrams(&self) -> bool {
        self.pace_crowd && self.datagram_mode && self.crowd.is_some() && self.coordinate_stride >= 6
    }
    pub fn is_compact_v3(&self) -> bool { self.compact_v3 }
    pub fn lod_policy(&self) -> Option<MotionLodPolicy> { self.lod }
    pub fn prepare(&mut self, frame: &SpatialFrame, view: ViewRect) -> Result<Option<&[u8]>,SyncError> {
        self.prepare_with_pressure(frame, view, false)
    }
    /// Freeze only optional coordinates before advancing an ordered baseline.
    /// An overdue window must still carry enters, exits, stops and relocations.
    pub(crate) fn prepare_with_pressure(
        &mut self, frame: &SpatialFrame, view: ViewRect, congested: bool,
    ) -> Result<Option<&[u8]>, SyncError> {
        let datagram = self.datagram_mode;
        let pipelined = datagram || self.window_capacity > 1;
        if !datagram {
            if pipelined {
                if self.in_flight.len() >= self.window_capacity {
                    return Err(SyncError::WaitingForAck);
                }
            } else if self.pending.is_some() {
                return Err(SyncError::WaitingForAck);
            }
        }
        let tick = frame.tick.ok_or(SyncError::NoFrame)?;
        if tick.0 < self.last_tick.0 { return Err(SyncError::StaleTick); }
        let sequence = self.issued.checked_add(1).ok_or(SyncError::LimitExceeded)?;
        frame.collect_cached(view,&mut self.visible,&mut self.staged)?;
        self.changes.clear();
        let has_baseline = if datagram {
            self.datagram_base_seq > 0
        } else if pipelined {
            self.initialized || !self.in_flight.is_empty()
        } else {
            self.initialized
        };
        // Continue sampling under persistent ACK delay. Unrelated enters
        // and stops must not reset the interval for moving entities.
        // Avoid paying for both an 8/10-turn queue schedule and a separate
        // 12-turn refresh. Keep the existing upper bound on the sample gap.
        // A reliable window can also interleave old movement with the
        // fallback slot. Suppress only unissued crowd samples, never ACKs,
        // retransmissions, a full snapshot or a positional discontinuity.
        let paced = pipelined && self.crowd.is_some() && self.pace_crowd;
        let conserve = paced && self.conserve_crowd && self.coordinate_stride >= 6;
        let stride = if conserve {
            self.coordinate_stride.max(12)
        } else if datagram && congested {
            self.coordinate_stride.max(DELAYED_DATAGRAM_STRIDE)
        } else {
            self.coordinate_stride
        };
        let stride = u64::from(stride);
        let defer_inner = has_baseline && stride > 1 && tick.0.wrapping_add(self.stream) % stride != 0;
        // In a crowded fight, different players start or stop moving on
        // almost every turn. Datagrams repeat changes since the last ACK,
        // while a reliable stream accumulates non-replaceable old snapshots.
        // Pace before issuing a sequence. Never postpone AOI or relocations.
        let priority = paced && has_baseline && self.opponents.enabled() && (!congested || datagram);
        let mut priority_only = false;
        if defer_inner && paced {
            // The fixed phase is independent of the changing stride. Always
            // offer a sample at least once per 12 turns. Use the halfway
            // slot too unless movement or combat confirmations are late.
            let phase = tick.0.wrapping_add(self.stream);
            let interval = if conserve || congested || self.combat_waiting { 12 } else { 6 };
            let issued = if datagram { &self.last_issued_staged } else { &self.baseline };
            if phase % interval != 0
                && self.staged.len() == issued.len()
                && self.staged.iter().zip(issued).all(|(a, b)| {
                    a.entity == b.entity && a.motion_revision == b.motion_revision
                }) {
                // Extra slots are optional. An unconfirmed datagram base
                // would repeat the entire unacknowledged crowd delta.
                if !priority || phase % Self::OPPONENT_STRIDE != 0
                    || !self.opponents.select(&mut self.staged, issued)
                {
                    self.last_tick = tick;
                    return Ok(None);
                }
                priority_only = true;
            }
        }
        // Under node-wide pressure, the confirmed base can still predate
        // a transition even before this individual receiver's ACK is late.
        let congested = if datagram {
            defer_inner && (congested || stride >= u64::from(DELAYED_DATAGRAM_STRIDE))
        } else {
            congested
        };
        // When prioritizing opponents, don't refresh the outer preload
        // ring more often than the bystanders in the inner view.
        let lod = self.lod.map(|mut policy| {
            if priority { policy.outer_stride_ticks = policy.outer_stride_ticks.max(12); }
            policy
        });
        let allow_outer = !priority_only && !congested && lod.is_none_or(|lod| {
            let stride = u64::from(lod.outer_stride_ticks);
            !has_baseline
                || stride < 2
                || self.last_outer_tick.is_none_or(|last| tick.0.saturating_sub(last.0) >= stride)
        });
        // Use one cadence per entity. Intersecting two schedules could postpone
        // a coordinate until the least common multiple of their periods.
        let separate_outer = lod.filter(|lod| u64::from(lod.outer_stride_ticks) > stride);
        let inner = separate_outer.filter(|_| self.crowd.is_some() || defer_inner || !allow_outer).map(|lod| lod.inner_rect(view));
        // During a datagram backlog the confirmed base may predate an
        // enter or a movement transition. Thin against the last issued
        // state, then encode against the confirmed base as usual.
        if datagram && congested {
            // Both views are sorted by entity. An enter or exit may shift
            // an entire suffix, so advance by ID rather than by row.
            let mut previous = self.last_issued_staged.iter().peekable();
            for current in &mut self.staged {
                while previous.peek().is_some_and(|s| key(s.entity) < key(current.entity)) {
                    previous.next();
                }
                let Some(last) = previous.next_if(|s| s.entity == current.entity) else {
                    continue;
                };
                if priority && self.opponents.contains(current.entity) { continue; }
                if current.movement == last.movement && current.motion_revision == last.motion_revision {
                    current.position = last.position;
                }
            }
        }
        let near = self.crowd.filter(|_|has_baseline && stride<6).map(|(id,target,_)| {
                let rect=MotionLodPolicy{inner_half_width:128,inner_half_height:128,outer_stride_ticks:4}.inner_rect(view);
                (id,target,rect)
            });
        let center=GridPosition{x:((i64::from(view.min.x)+i64::from(view.max.x))/2) as i32,
            y:((i64::from(view.min.y)+i64::from(view.max.y))/2) as i32};
        let in_radius=|bounds:ViewRect,p:GridPosition| MotionLodPolicy::near_point(bounds,center,self.near_radius,p);
        let mut old = 0; let mut new = 0;
        let mut replaced_slot = false;
        while old < self.baseline.len() || new < self.staged.len() {
            let a = self.baseline.get(old); let b = self.staged.get(new);
            match (a,b) {
                (Some(a),Some(b)) if key(a.entity) == key(b.entity) => {
                    let outer = inner.is_some_and(|rect| !in_radius(rect,a.position) && !in_radius(rect,b.position));
                    let distant=near.is_some_and(|(owner,target,r)|owner!=a.entity && target!=Some(a.entity)
                        && !r.contains(a.position) && !r.contains(b.position));
                    let defer = if priority_only || (priority && self.opponents.contains(b.entity)) {
                        false
                    } else if congested { true } else if outer { !allow_outer }
                        else if distant { tick.0.wrapping_add(self.stream)%6!=0 }
                        else if priority && stride == 1 && near.is_some_and(|(owner,focus,_)| {
                            a.entity != owner && focus != Some(a.entity)
                        }) { tick.0.wrapping_add(self.stream) % 2 != 0 }
                        else { defer_inner };
                    if defer && !(datagram && congested)
                        && a.movement == b.movement && a.motion_revision == b.motion_revision
                    {
                        // Datagram deltas reference the last ACK. Reuse the last *issued*
                        // position on a skipped tick to avoid reversing an unacked move.
                        let held = if datagram {
                            self.last_issued_staged.get(new).filter(|last| {
                                last.entity == b.entity && last.movement == b.movement
                                    && last.motion_revision == b.motion_revision
                            }).map(|last| last.position)
                        } else {
                            Some(a.position)
                        };
                        if let Some(position) = held {
                            self.staged[new].position = position;
                        }
                    }
                    let b = &self.staged[new];
                    let x = AxisChange::between(a.position.x,b.position.x);
                    let y = AxisChange::between(a.position.y,b.position.y);
                    let movement = (a.movement != b.movement).then_some(b.movement);
                    let motion_revision = (a.motion_revision != b.motion_revision).then_some(b.motion_revision);
                    if x.is_some() || y.is_some() || movement.is_some() || motion_revision.is_some() {
                        self.changes.push(SyncChange::Update {entity:b.entity,x,y,movement,motion_revision});
                    }
                    old+=1;new+=1;
                },
                (Some(a),Some(b)) if a.entity.index == b.entity.index => {
                    // Both lifetimes must reach the edge with explicit keys. Its per-session
                    // generation mapping can reverse their order, while IS3 only names Enter.
                    replaced_slot = true;
                    if a.entity.generation < b.entity.generation {
                        self.changes.push(SyncChange::Leave(a.entity));
                        self.changes.push(SyncChange::Enter(*b));
                    } else {
                        self.changes.push(SyncChange::Enter(*b));
                        self.changes.push(SyncChange::Leave(a.entity));
                    }
                    old += 1;
                    new += 1;
                },
                (Some(a),Some(b)) if key(a.entity)<key(b.entity) => { self.changes.push(SyncChange::Leave(a.entity));old+=1; },
                (Some(a),None) => { self.changes.push(SyncChange::Leave(a.entity));old+=1; },
                (_,Some(b)) => { self.changes.push(SyncChange::Enter(*b));new+=1; },
                _ => unreachable!(),
            }
        }
        // A return to the confirmed position may still undo a delivered, unacked
        // excursion. In that case even a zero-change delta is meaningful.
        let unchanged = if datagram {
            self.staged == self.last_issued_staged
        } else {
            self.changes.is_empty()
        };
        if has_baseline && unchanged {
            self.last_tick = tick;
            if allow_outer && !datagram {
                self.last_outer_tick = Some(tick);
            }
            return Ok(None);
        }
        // Once the ACK path has been silent for a full history window, the
        // receiver may evict the base. Re-anchor with one reliable snapshot.
        let refresh = datagram && has_baseline
            && sequence - self.datagram_base_seq >= MAX_DATAGRAM_BASELINES as u64;
        if refresh {
            self.changes.clear();
            self.changes.extend(self.staged.iter().copied().map(SyncChange::Enter));
        }
        let base_seq = if has_baseline && !refresh {
            if datagram {
                self.datagram_base_seq
            } else if pipelined {
                self.issued
            } else {
                self.confirmed
            }
        } else {
            0
        };
        let header = SyncHeader {stream:self.stream,sequence,base:base_seq,tick,reset:!has_baseline || refresh};
        if self.compact_v3 && !replaced_slot {
            crate::sync_wire::encode_v3(header,&self.baseline,&self.changes,&mut self.packet);
        } else {
            crate::sync_wire::encode(header,&self.changes,&mut self.packet);
        }
        // Even a single changed coordinate can re-encode an unacknowledged
        // crowd-sized delta. Check its real cost before issuing a sequence.
        if priority_only && (refresh || self.packet.len() > Self::OPPONENT_BYTES) {
            self.last_tick = tick;
            return Ok(None);
        }
        self.issued=sequence;self.last_tick=tick;
        if datagram {
            self.last_issued_staged.clone_from(&self.staged);
            if header.reset {
                self.in_flight.clear();
                self.sent_states.clear();
                self.baseline.clone_from(&self.staged);
                self.datagram_base_seq = sequence;
            }
            debug_assert!(self.sent_states.len() < MAX_DATAGRAM_BASELINES);
            self.sent_states.push_back(DatagramBaseline {
                sequence, outer_tick: allow_outer.then_some(tick),
                states: self.staged.clone(), sent_ms: None,
            });
            self.in_flight.retain(|(h, _)| h.reset);
            self.in_flight.push_back((header, self.packet.clone()));
        } else if pipelined {
            std::mem::swap(&mut self.baseline, &mut self.staged);
            if allow_outer {
                self.last_outer_tick = Some(tick);
            }
            self.in_flight.push_back((header, self.packet.clone()));
        } else {
            self.pending=Some(header);
            self.pending_outer_tick = allow_outer.then_some(tick);
        }
        Ok(Some(&self.packet))
    }
    pub fn pending_packet(&self) -> Option<&[u8]> {
        if self.window_capacity > 1 {
            self.in_flight.front().map(|(_, pkt)| pkt.as_slice())
        } else {
            self.pending.map(|_| self.packet.as_slice())
        }
    }
    pub fn pending_header(&self) -> Option<SyncHeader> {
        if self.window_capacity > 1 {
            self.in_flight.front().map(|(h, _)| *h)
        } else {
            self.pending
        }
    }
    pub fn pending_changes(&self) -> &[SyncChange] { if self.pending.is_some() { &self.changes } else { &[] } }
    /// Copy the exact pending frame, including its chosen wire format.
    pub fn encode_pending_into(&self, out: &mut Vec<u8>) -> Result<(),SyncError> {
        let packet = self.pending_packet().ok_or(SyncError::NoFrame)?;
        out.clear();
        out.extend_from_slice(packet);
        Ok(())
    }
    pub fn acknowledge(&mut self, stream:u64, sequence:u64) -> Result<(),SyncError> {
        if stream!=self.stream {return Err(SyncError::WrongStream);}
        if self.datagram_mode {
            if sequence != 0 && sequence <= self.confirmed && self.initialized {
                return Ok(());
            }
            if sequence == 0 || sequence > self.issued {
                return Err(SyncError::OutOfOrder);
            }
            // Delayed ACKs from before a refresh cannot select an obsolete base.
            if sequence < self.datagram_base_seq {
                return Ok(());
            }
            if self.sent_states.iter().any(|s| s.sequence == sequence) {
                while let Some(DatagramBaseline {sequence: seq, outer_tick, states, ..}) = self.sent_states.pop_front() {
                    if let Some(ot) = outer_tick {
                        self.last_outer_tick = Some(ot);
                    }
                    if seq == sequence {
                        self.baseline = states;
                        self.datagram_base_seq = sequence;
                        break;
                    }
                }
            }
            while self.in_flight.front().is_some_and(|(h, _)| h.sequence <= sequence) {
                self.in_flight.pop_front();
            }
            if sequence == self.issued {
                self.last_issued_staged.clone_from(&self.baseline);
            }
            self.confirmed = sequence;
            self.initialized = true;
            return Ok(());
        }
        if self.window_capacity > 1 {
            if sequence != 0 && sequence <= self.confirmed && self.initialized {
                return Ok(());
            }
            if sequence == 0 || sequence > self.issued || self.in_flight.is_empty() {
                return Err(SyncError::OutOfOrder);
            }
            while self.in_flight.front().is_some_and(|(h, _)| h.sequence <= sequence) {
                self.in_flight.pop_front();
            }
            self.confirmed = sequence;
            self.initialized = true;
            return Ok(());
        }
        if sequence==self.confirmed && self.initialized {return Ok(());}
        let pending=self.pending.ok_or(SyncError::OutOfOrder)?;
        if sequence!=pending.sequence {return Err(SyncError::OutOfOrder);}
        std::mem::swap(&mut self.baseline,&mut self.staged);
        if let Some(outer_tick) = self.pending_outer_tick.take() {
            self.last_outer_tick = Some(outer_tick);
        }
        self.confirmed=sequence;self.initialized=true;self.pending=None;Ok(())
    }
    pub fn acknowledge_packet(&mut self, bytes:&[u8]) -> Result<(),SyncError> {
        let (stream,sequence)=crate::sync_wire::decode_ack(bytes)?;self.acknowledge(stream,sequence)
    }
    /// Keep sequence monotonic so an old delayed packet cannot undo a resync.
    /// If an ACK is missing, this can replace the outstanding delta with a reset.
    pub fn request_full(&mut self) {
        self.pending=None;self.in_flight.clear();self.sent_states.clear();self.last_issued_staged.clear();self.datagram_base_seq=0;self.pending_outer_tick=None;self.last_outer_tick=None;self.initialized=false;self.confirmed=0;self.baseline.clear();
    }
}

#[cfg(test)]
mod visibility_cache_tests {
    use super::*;
    use std::num::NonZeroU16;
    fn p(x:i32)->GridPosition{GridPosition{x,y:0}}
    fn rect(a:i32,b:i32)->ViewRect{ViewRect{min:p(a),max:p(b)}}
    fn check(w:&World,f:&SpatialFrame,c:&mut VisibleRows,v:ViewRect,reused:bool){
        assert_eq!(f.collect_rows_cached(v,c).unwrap(),reused);
        let mut expected:Vec<_>=w.motion_states().filter(|s|v.contains(s.position)).collect();expected.sort_unstable_by_key(|s|key(s.entity));
        let mut actual=Vec::new();f.collect_cached(v,c,&mut actual).unwrap();assert_eq!(actual,expected);
    }
    #[test]
    fn full_view_reuse_survives_camera_changes_but_never_hides_a_departure_or_slot_reuse() {
        let mut world = World::default();
        let ids: Vec<_> = (0..64).map(|x| world.spawn(p(x)).unwrap()).collect();
        let mut frame = SpatialFrame::new(NonZeroU32::new(8).unwrap());
        let mut cache = VisibleRows::default();
        frame.capture(&world).unwrap();
        check(&world, &frame, &mut cache, rect(-16, 70), false);
        world.set_position(ids[0], p(69)).unwrap();
        frame.capture_incremental(&world).unwrap();
        check(&world, &frame, &mut cache, rect(-8, 72), false);
        assert!(cache.cells.is_none());
        check(&world, &frame, &mut cache, rect(8, 60), false);
        check(&world, &frame, &mut cache, rect(-8, 72), false);
        world.set_position(ids[2], p(73)).unwrap();
        frame.capture_incremental(&world).unwrap();
        check(&world, &frame, &mut cache, rect(-8, 72), false);
        assert_eq!(cache.rows.len(), 63);
        check(&world, &frame, &mut cache, rect(-8, 80), false);
        world.despawn(ids[7]).unwrap();
        let replacement = world.spawn(p(7)).unwrap();
        frame.capture_incremental(&world).unwrap();
        check(&world, &frame, &mut cache, rect(-8, 80), false);
        assert!(cache.rows.iter().any(|&(id, _)| id == replacement));
        assert!(!cache.rows.iter().any(|&(id, _)| id == ids[7]));
    }

    #[test]
    fn crossing_proof_retains_rows_and_reads_current_positions(){
        let mut w=World::default();let ids:Vec<_>=(0..96).map(|i|w.spawn(p(i*2)).unwrap()).collect();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();
        let v=ViewRect{min:p(0),max:GridPosition{x:128,y:64}};f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);let original=c.rows.clone();
        for y in [64,0,64]{for &id in &ids{let mut position=w.position(id).unwrap();position.y=y;w.set_position(id,position).unwrap();}
            f.capture(&w).unwrap();assert!(!f.in_cell_moved&&!f.layout_changed);assert!(f.crossings_preserve_rows(f.view_cells(v).unwrap(),v));
            check(&w,&f,&mut c,v,false);assert_eq!(c.rows,original);
        }
    }
    #[test]
    fn crossing_proof_checks_exact_edges_and_same_cell_motion(){
        let mut w=World::default();let a=w.spawn(p(1)).unwrap();let b=w.spawn(p(10)).unwrap();let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();
        let v=ViewRect{min:p(0),max:GridPosition{x:20,y:70}};f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);
        w.set_position(a,GridPosition{x:1,y:71}).unwrap();f.capture(&w).unwrap();
        // Both grid cells remain covered, but y71 is outside the exact view.
        assert!(!f.crossings_preserve_rows(f.view_cells(v).unwrap(),v));check(&w,&f,&mut c,v,false);assert_eq!(c.rows.len(),1);
        w.set_position(a,p(1)).unwrap();w.set_position(b,p(21)).unwrap();f.capture(&w).unwrap();
        assert!(f.in_cell_moved);check(&w,&f,&mut c,v,false);assert_eq!(c.rows[0].0,a);
        // Positions may swap membership at an edge; journal row identity matters.
        w.set_position(a,GridPosition{x:1,y:71}).unwrap();w.set_position(b,GridPosition{x:10,y:64}).unwrap();f.capture(&w).unwrap();
        assert!(!f.crossings_preserve_rows(f.view_cells(v).unwrap(),v));check(&w,&f,&mut c,v,false);assert_eq!(c.rows[0].0,b);
    }
    #[test]
    fn crossing_proof_rejects_cell_union_changes_and_refreshes_stamps(){
        let mut w=World::default();let a=w.spawn(p(-1)).unwrap();let b=w.spawn(p(128)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=ViewRect{min:p(-64),max:GridPosition{x:63,y:64}};
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);w.set_position(a,GridPosition{x:-1,y:64}).unwrap();w.set_position(b,p(192)).unwrap();f.capture(&w).unwrap();
        assert!(f.crossings_preserve_rows(f.view_cells(v).unwrap(),v));check(&w,&f,&mut c,v,false);
        assert!(c.cells.unwrap().cells().zip(&c.cell_revisions).all(|(cell,stamp)|*stamp==f.cell_revision(cell)));
        w.set_position(b,p(63)).unwrap();f.capture(&w).unwrap();assert!(!f.crossings_preserve_rows(f.view_cells(v).unwrap(),v));check(&w,&f,&mut c,v,false);assert_eq!(c.rows.len(),2);
        // Losing one captured journal must use the existing full-query fallback.
        w.set_position(a,p(128)).unwrap();f.capture(&w).unwrap();w.set_position(b,p(0)).unwrap();f.capture(&w).unwrap();
        assert_ne!(c.revision,f.crossing_base);check(&w,&f,&mut c,v,false);assert_eq!(c.rows[0].0,b);
    }
    #[test]
    fn reuses_membership_but_reads_fresh_status_and_invalidates_same_cell_moves(){
        let mut w=World::default();let id=w.spawn(p(9)).unwrap();let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(0,10);
        assert_eq!(f.collect_rows_cached(v,&mut c),Err(SyncError::NoFrame));
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);w.advance_tick().unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,true);
        w.move_to(id,p(30),NonZeroU16::new(1).unwrap()).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,true);
        assert_eq!(f.entries[c.rows[0].1].state.movement,MovementStatus::Moving);
        w.stop_moving(id).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,true);
        for (x,reused) in [(11,false),(10,false),(-1,false),(0,false),(65,false),(i32::MIN,true),(i32::MAX,true),(9,false)]{w.set_position(id,p(x)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,reused);}
        check(&w,&f,&mut c,rect(0,9),false);check(&w,&f,&mut c,rect(0,9),true);
    }
    #[test]
    fn source_identity_dense_swaps_reuse_and_revision_wrap_invalidate(){
        let mut a=World::default();let first=a.spawn(p(-1)).unwrap();a.spawn(p(1)).unwrap();
        let mut b=World::default();b.spawn(p(1)).unwrap();b.spawn(p(-1)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut g=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(-10,0);
        f.capture(&a).unwrap();g.capture(&b).unwrap();assert_eq!(f.geometry_revision,g.geometry_revision);
        check(&a,&f,&mut c,v,false);check(&b,&g,&mut c,v,false);check(&a,&f,&mut c,v,false);
        a.despawn(first).unwrap();let replacement=a.spawn(p(-1)).unwrap();assert_eq!(first.index,replacement.index);assert_ne!(first.generation,replacement.generation);
        f.capture(&a).unwrap();check(&a,&f,&mut c,v,false);
        let source=Arc::clone(&f.geometry_source);f.geometry_revision=u64::MAX;a.set_position(replacement,p(-2)).unwrap();f.capture(&a).unwrap();
        assert_eq!(f.geometry_revision,1);assert!(!Arc::ptr_eq(&source,&f.geometry_source));check(&a,&f,&mut c,v,false);
        drop(f);let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());f.capture(&a).unwrap();check(&a,&f,&mut c,v,false);
    }
    #[test]
    fn failed_queries_cannot_reuse_partial_rows_or_bypass_limits(){
        let mut w=World::default();for _ in 0..MAX_VISIBLE_ENTITIES{w.spawn(p(0)).unwrap();}w.spawn(p(64)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());f.capture(&w).unwrap();let mut c=VisibleRows::default();let good=rect(0,0);
        check(&w,&f,&mut c,good,false);
        for (bad,error) in [(rect(0,64),SyncError::LimitExceeded),(rect(1,0),SyncError::InvalidView),(rect(i32::MIN,i32::MAX),SyncError::LimitExceeded)]{
            assert_eq!(f.collect_rows_cached(bad,&mut c),Err(error));check(&w,&f,&mut c,good,false);
        }
        check(&w,&f,&mut c,good,true);
    }
    #[test]
    fn unrelated_cells_reuse_rows_and_empty_cell_recreation_has_a_new_stamp(){
        let mut w=World::default();let near=w.spawn(p(1)).unwrap();let far=w.spawn(p(640)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(0,2);
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);
        for x in [641,704,4096,-4096]{w.set_position(far,p(x)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,true);}
        // Both changes occur without observing the temporarily empty cell.
        w.set_position(near,p(64)).unwrap();f.capture(&w).unwrap();w.set_position(near,p(10)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(c.rows.is_empty());
        w.set_position(near,p(2)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert_eq!(c.rows[0].0,near);
        // Empty cells are removed, not retained as an unbounded revision history.
        for i in 1..=200{w.set_position(far,p(i*128)).unwrap();f.capture(&w).unwrap();assert_eq!(f.buckets.len(),2);check(&w,&f,&mut c,v,true);}
    }
    #[test]
    fn sorted_cell_candidates_follow_exact_view_bounds_and_dense_row_changes(){
        let mut w=World::default();let a=w.spawn(p(1)).unwrap();let b=w.spawn(p(20)).unwrap();let outside=w.spawn(p(1000)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(0,10),false);
        let candidates=c.candidates.clone();assert_eq!(candidates.len(),2);
        check(&w,&f,&mut c,rect(10,30),false);assert_eq!(c.candidates,candidates);assert_eq!(c.rows[0].0,b);
        w.set_position(a,p(15)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(10,30),false);assert_eq!(c.candidates,candidates);assert_eq!(c.rows.len(),2);
        w.despawn(outside).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(10,30),true);
        let tail=w.spawn(p(25)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(10,30),false);
        w.despawn(a).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(10,30),false);assert!(c.rows.iter().any(|&(id,row)|id==tail&&row==0));
    }
    #[test]
    fn crossings_merge_sorted_members_after_dense_reordering_and_missed_captures(){
        let mut w=World::default();let first=w.spawn(p(0)).unwrap();let ids:Vec<_>=(0..95).map(|i|w.spawn(p((i%5)*64)).unwrap()).collect();
        w.despawn(first).unwrap(); // A high ID now precedes lower IDs in dense order.
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(0,127);
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);
        for (i,&id)in ids.iter().enumerate(){w.set_position(id,p(if i%3==0{-64}else{64})).unwrap();}
        f.capture(&w).unwrap();assert!(!f.layout_changed);assert!(f.crossings.windows(2).all(|a|key(f.entries[a[0].row].state.entity)<key(f.entries[a[1].row].state.entity)));
        check(&w,&f,&mut c,v,false);assert!(c.complete);assert!(!c.entering.is_empty());
        let retained=c.candidates.clone();for &id in &ids{if w.position(id).unwrap().x==64{w.set_position(id,p(0)).unwrap();}}
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert_eq!(c.candidates,retained);
        // A missed crossing cannot be repaired using only the latest capture.
        w.set_position(ids[0],p(0)).unwrap();f.capture(&w).unwrap();w.set_position(ids[1],p(1)).unwrap();f.capture(&w).unwrap();
        assert_ne!(c.revision,f.crossing_base);check(&w,&f,&mut c,v,false);assert!(c.rows.iter().any(|&(id,_)|id==ids[0]));
    }
    #[test]
    fn crossing_patch_overflow_falls_back_and_failed_query_can_recover(){
        let mut w=World::default();w.spawn(p(0)).unwrap();for _ in 1..MAX_VISIBLE_ENTITIES{w.spawn(p(32)).unwrap();}let entrant=w.spawn(p(64)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(0,0);
        f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(c.complete);
        w.set_position(entrant,p(32)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(!c.complete);assert_eq!(c.rows.len(),1);
        assert_eq!(f.collect_rows_cached(rect(0,63),&mut c),Err(SyncError::LimitExceeded));check(&w,&f,&mut c,v,false);
        w.set_position(entrant,p(64)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(c.complete);
    }
    #[test]
    fn crossing_caches_match_direct_world_with_delayed_observers_and_churn(){
        let mut w=World::default();let mut ids:Vec<_>=(0..160).map(|i|w.spawn(p(i*13-1000)).unwrap()).collect();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut caches:Vec<_>=(0..3).map(|_|VisibleRows::default()).collect();
        let mut seed=12345u32;
        for tick in 0..120{
            if tick%17==0{let old=ids.remove(0);w.despawn(old).unwrap();ids.push(w.spawn(p(0)).unwrap());}
            for _ in 0..48{seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);let id=ids[seed as usize%ids.len()];seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);w.set_position(id,p((seed%4096)as i32-2048)).unwrap();}
            f.capture(&w).unwrap();
            for (r,c)in caches.iter_mut().enumerate(){if tick%(r+1)!=0{continue;}let v=rect(-1000+(tick/8)as i32*13+r as i32*100,300+r as i32*500);let mut actual=Vec::new();f.collect_cached(v,c,&mut actual).unwrap();
                let mut expected:Vec<_>=w.motion_states().filter(|s|v.contains(s.position)).collect();expected.sort_unstable_by_key(|s|key(s.entity));assert_eq!(actual,expected);
                let cells=f.view_cells(v).unwrap();let mut union:Vec<_>=f.entries.iter().enumerate().filter(|(_,e)|cells.contains(e.cell)).map(|(row,e)|(e.state.entity,row)).collect();union.sort_unstable_by_key(|&(id,_)|key(id));assert!(c.complete);assert_eq!(c.candidates,union);
            }
        }
    }
    #[test]
    fn view_strips_and_simultaneous_crossings_merge_without_duplicate_members(){
        let mut w=World::default();let ids:Vec<_>=[-64,0,64,128,192,256].into_iter().map(|x|w.spawn(p(x)).unwrap()).collect();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(0,127),false);
        for (i,x)in [(0,64),(1,128),(2,256),(3,64),(4,128)]{w.set_position(ids[i],p(x)).unwrap();}
        f.capture(&w).unwrap();check(&w,&f,&mut c,rect(64,191),false);assert_eq!(c.candidates.iter().map(|&(id,_)|id).collect::<Vec<_>>(),vec![ids[0],ids[1],ids[3],ids[4]]);
        for v in [rect(-64,191),rect(0,127),rect(-1000,-900),rect(0,191),rect(64,256)]{check(&w,&f,&mut c,v,false);}
        w.set_position(ids[0],p(-64)).unwrap();f.capture(&w).unwrap();w.set_position(ids[1],p(1)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(-64,128),false);
    }
    #[test]
    fn view_strip_overflow_falls_back_without_rejecting_valid_exact_bounds(){
        let mut w=World::default();w.spawn(p(0)).unwrap();for _ in 0..MAX_VISIBLE_ENTITIES{w.spawn(p(96)).unwrap();}
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();f.capture(&w).unwrap();check(&w,&f,&mut c,rect(0,0),false);
        check(&w,&f,&mut c,rect(0,64),false);assert!(!c.complete);assert_eq!(c.rows.len(),1);
        check(&w,&f,&mut c,rect(0,0),false);assert_eq!(f.collect_rows_cached(rect(0,127),&mut c),Err(SyncError::LimitExceeded));check(&w,&f,&mut c,rect(0,0),false);
    }
    #[test]
    fn dense_edge_cells_fall_back_without_rejecting_a_small_valid_view(){
        let mut w=World::default();w.spawn(p(0)).unwrap();let mut extra=Vec::new();for _ in 0..MAX_VISIBLE_ENTITIES{extra.push(w.spawn(p(32)).unwrap());}let far=w.spawn(p(128)).unwrap();
        let mut f=SpatialFrame::new(NonZeroU32::new(64).unwrap());let mut c=VisibleRows::default();let v=rect(0,0);f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(!c.complete);assert!(c.candidates.is_empty());assert_eq!(c.rows.len(),1);
        w.set_position(far,p(256)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,true);
        w.set_position(extra[0],p(33)).unwrap();f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);
        assert_eq!(f.collect_rows_cached(rect(0,33),&mut c),Err(SyncError::LimitExceeded));check(&w,&f,&mut c,v,false);
        for id in extra{w.despawn(id).unwrap();}f.capture(&w).unwrap();check(&w,&f,&mut c,v,false);assert!(c.complete);assert_eq!(c.candidates.len(),1);
    }
}

#[cfg(test)]
mod crowd_motion {
    use super::*;
    use crate::sync_wire::Replica;

    struct View {
        world: World,
        sender: SyncSender,
        client: Replica,
        frame: SpatialFrame,
        rect: ViewRect,
        actor: EntityId,
    }

    impl View {
        fn new() -> Self {
            let mut world = World::default();
            let owner = world.spawn(GridPosition::default()).unwrap();
            let actor = world.spawn(GridPosition { x: 1, y: 0 }).unwrap();
            let mut sender = SyncSender::new_compact_v3(12, None);
            sender.set_datagram_mode(true);
            sender.set_coordinate_stride(12);
            sender.pace_crowd = true;
            sender.crowd_focus(Some(owner), None);
            let mut client = Replica::new(12);
            client.set_datagram_mode(true);
            let mut v = Self {
                world, sender, client, actor,
                rect: ViewRect { min: GridPosition::default(), max: GridPosition { x: 10, y: 10 } },
                frame: SpatialFrame::new(NonZeroU32::new(8).unwrap()),
            };
            v.deliver();
            v
        }
        fn step(&mut self) -> Option<Vec<u8>> {
            self.world.advance_tick().unwrap();
            self.frame.capture(&self.world).unwrap();
            self.sender.prepare(&self.frame, self.rect).unwrap().map(<[u8]>::to_vec)
        }
        fn deliver(&mut self) {
            let packet = self.step().unwrap();
            let ack = self.client.apply(&packet).unwrap().acknowledgement();
            self.sender.acknowledge_packet(&ack).unwrap();
        }
        fn move_to(&mut self, x: i32, status: MovementStatus) {
            self.world.set_directional_position(self.actor, GridPosition { x, y: 0 }, status).unwrap();
        }
    }

    #[test]
    fn pacing_keeps_membership_revision_and_return_to_acknowledged_position() {
        let mut v = View::new();
        v.move_to(2, MovementStatus::Moving);
        assert!(v.step().is_none());
        v.world.relocate(v.actor, GridPosition { x: 3, y: 0 }).unwrap();
        v.deliver();
        assert_eq!(v.client.states()[1].motion_revision, 1);
        v.rect.max.x = 0;
        v.deliver();
        assert_eq!(v.client.states().len(), 1);
        v.rect.max.x = 10;
        v.deliver();
        let base = v.client.states().to_vec();
        // Deliver tick six but lose its ACK. A return to the confirmed
        // state must still undo the excursion on this client.
        v.move_to(4, MovementStatus::Stopped);
        let packet = v.step().unwrap();
        v.client.apply(&packet).unwrap();
        assert_ne!(v.client.states(), base);
        v.move_to(3, base[1].movement);
        assert!(v.step().is_none());
        v.sender.set_coordinate_stride(1);
        v.deliver();
        assert_eq!(v.client.states(), base);
        assert!(v.client.apply(&packet).unwrap().duplicate);
    }

    #[test]
    fn ordered_samples_chain_to_the_last_issued_frame_and_keep_it_until_ack() {
        let mut v = View::new();
        v.sender = SyncSender::new_compact_v3(12, None);
        v.sender.set_window_capacity(4);
        v.sender.set_coordinate_stride(6);
        v.sender.pace_crowd = true;
        v.sender.crowd_focus(Some(v.actor), None);
        let mut client = Replica::new_windowed(12);
        let first = v.step().unwrap();
        v.move_to(4, MovementStatus::Moving);
        assert!(v.step().is_none());
        v.world.relocate(v.actor, GridPosition { x: 6, y: 0 }).unwrap();
        let second = v.step().unwrap();
        assert_eq!(v.sender.in_flight_count(), 2);
        v.move_to(7, MovementStatus::Stopped);
        assert!(v.step().is_none());
        let third = v.step().unwrap();
        assert_eq!(v.sender.in_flight_count(), 3);
        assert_eq!(v.sender.pending_packet().unwrap(), first);
        client.apply(&first).unwrap();
        client.apply(&second).unwrap();
        let ack = client.apply(&third).unwrap().acknowledgement();
        v.sender.acknowledge_packet(&ack).unwrap();
        assert_eq!(v.sender.in_flight_count(), 0);
        assert_eq!(client.states()[1].position.x, 7);
    }

    #[test]
    fn ordered_pressure_keeps_inflight_and_immediately_restores_normal_pacing() {
        let mut v=View::new();
        v.sender=SyncSender::new_compact_v3(12,None);
        v.sender.set_window_capacity(4);
        v.sender.set_coordinate_stride(6);
        v.sender.pace_crowd=true;
        v.sender.conserve_crowd=true;
        v.sender.crowd_focus(Some(v.actor),None);
        let mut client=Replica::new_windowed(12);
        let first=v.step().unwrap();
        v.move_to(4,MovementStatus::Moving);
        for _ in 3..=6 {assert!(v.step().is_none());}
        v.world.relocate(v.actor,GridPosition{x:6,y:0}).unwrap();
        let reset=v.step().unwrap();
        assert_eq!(v.sender.pending_packet().unwrap(),first);
        v.sender.conserve_crowd=false;
        v.sender.set_coordinate_stride(1);
        v.move_to(7,MovementStatus::Stopped);
        let latest=v.step().unwrap();
        for packet in [first,reset,latest] {
            let ack=client.apply(&packet).unwrap().acknowledgement();
            v.sender.acknowledge_packet(&ack).unwrap();
        }
        assert_eq!(client.states()[1].position.x,7);
        assert_eq!(v.sender.in_flight_count(),0);
    }

    #[test]
    fn limited_crowd_aligns_overlapping_slots_without_holding_relocations() {
        let mut v = View::new();
        v.sender.conserve_crowd = true;
        v.move_to(2, MovementStatus::Moving);
        for tick in 2..12 {
            v.sender.set_coordinate_stride(if tick == 8 { 8 } else { 10 });
            assert!(v.step().is_none());
        }
        v.deliver();
        assert_eq!(v.client.states()[1].position.x, 2);
        v.world.relocate(v.actor, GridPosition { x: 6, y: 0 }).unwrap();
        v.deliver();
        assert_eq!(v.client.states()[1].position.x, 6);
        v.sender.conserve_crowd = false;
        v.sender.set_coordinate_stride(6);
        v.move_to(7, MovementStatus::Stopped);
        for _ in 14..18 { assert!(v.step().is_none()); }
        v.deliver();
        assert_eq!(v.client.states()[1].position.x, 7);
    }

    #[test]
    fn changing_stride_cannot_starve_a_stop_or_hold_it_after_leaving_combat() {
        let mut v = View::new();
        v.sender.combat_waiting = true;
        v.move_to(2, MovementStatus::Stopped);
        for tick in 2..12 {
            v.sender.set_coordinate_stride(if tick == 8 { 12 } else { 10 });
            assert!(v.step().is_none());
        }
        v.deliver();
        assert_eq!(v.client.states()[1].position.x, 2);
        v.move_to(3, MovementStatus::Moving);
        v.sender.crowd_focus(None, None);
        v.deliver();
        assert_eq!(v.client.states()[1].position.x, 3);
    }
}
