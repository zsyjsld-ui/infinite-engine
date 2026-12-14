//! Bounded, integer component projections. These are replaceable presentation
//! states, never a replacement for ordered combat or durable economy events.
use std::{collections::{BTreeMap, VecDeque}, num::NonZeroU32, sync::{Arc, Mutex}};
use crate::{EntityId, SpatialFrame, SyncError, Tick, ViewRect, World};
use crate::sync::{key, VisibleRows};

pub const COMPONENT_FIELDS: usize = 16;
pub const MAX_COMPONENTS_PER_ENTITY: usize = 128;
pub const MAX_COMPONENT_RECORDS: usize = 262_144;
pub const MAX_COMPONENT_VIEW_RECORDS: usize = 16_384;
pub const COMPONENT_JOURNAL_CAPACITY: usize = 4096;
/// Synthetic `EntityId.index` base (`> MAX_SYNC_ENTITIES` and `< 16_777_216` guard decoy floor)
/// for lightweight spatial `IP` projections (such as projectiles) that occupy zero `World` entity slots.
pub const SPATIAL_PROJECTION_BASE: u32 = 1_048_576;
pub const MAX_SPATIAL_PROJECTIONS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ComponentKind { Appearance = 1, Effect = 2, Skill = 3, GroundItem = 4, Attributes = 5, GroundMembers = 6, Shield = 7, Projectile = 8, Actor = 9, Application = 10 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ComponentScope { Owner = 1, Nearby = 2, Map = 3 }
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ComponentKey { pub kind: ComponentKind, pub instance: u32 }

/// Missing fields and fields whose value is zero are distinct. u64 deadlines
/// use two adjacent u32 words; field names/types belong to the component schema.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComponentFields { pub(crate) present: u16, pub(crate) references: u16, pub(crate) words: [u32; COMPONENT_FIELDS] }
impl ComponentFields {
    pub fn from_words(words: &[u32]) -> Result<Self, ComponentError> {
        if words.len() > COMPONENT_FIELDS { return Err(ComponentError::InvalidField); }
        let mut value = Self::default();
        for (i, &word) in words.iter().enumerate() { value.set(i, word)?; }
        Ok(value)
    }
    pub fn mask(&self) -> u16 { self.present }
    pub fn reference_mask(&self) -> u16 { self.references }
    pub fn get(&self, field: usize) -> Option<u32> {
        (field < COMPONENT_FIELDS && self.present & (1 << field) != 0).then(|| self.words[field])
    }
    pub fn set(&mut self, field: usize, value: u32) -> Result<(), ComponentError> {
        if field >= COMPONENT_FIELDS { return Err(ComponentError::InvalidField); }
        self.words[field] = value; self.present |= 1 << field; self.references &= !(1 << field); Ok(())
    }
    pub fn set_reference(&mut self, field:usize, definition:u32)->Result<(),ComponentError>{self.set(field,definition)?;self.references|=1<<field;Ok(())}
    pub fn remove(&mut self, field: usize) -> Result<(), ComponentError> {
        if field >= COMPONENT_FIELDS { return Err(ComponentError::InvalidField); }
        self.present &= !(1 << field); self.references &= !(1 << field); self.words[field] = 0; Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComponentRecord { pub key: ComponentKey, pub scope: ComponentScope, pub fields: ComponentFields }
impl ComponentRecord {
    pub fn validate(self) -> Result<(), ComponentError> {
        let valid = match self.key.kind {
            ComponentKind::Actor => self.scope == ComponentScope::Nearby,
            ComponentKind::Skill | ComponentKind::Attributes | ComponentKind::Application => self.scope == ComponentScope::Owner,
            ComponentKind::Effect | ComponentKind::Shield => self.scope != ComponentScope::Map,
            ComponentKind::Projectile | ComponentKind::Appearance | ComponentKind::GroundItem | ComponentKind::GroundMembers => self.scope != ComponentScope::Owner,
        };
        if valid { Ok(()) } else { Err(ComponentError::InvalidScope) }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentError { InvalidEntity, InvalidField, InvalidScope, EntityLimit, RecordLimit,
    ViewLimit, WrongWorld, DuplicateKey, InvalidKind, DefinitionLimit, MissingDefinition, DefinitionInUse, UnsupportedReferences, State(SyncError),
    Skill(crate::SkillError), Effect(crate::EffectError), Attribute(crate::AttributeError) }
impl From<SyncError> for ComponentError { fn from(e: SyncError) -> Self { Self::State(e) } }

#[derive(Clone, Copy)]
pub(crate) struct SpatialProjectionSlot {
    pub generation: u32,
    pub live: Option<(crate::GridPosition, ComponentRecord)>,
}

pub(crate) struct ComponentColumns {
    rows: Vec<Vec<ComponentRecord>>, count: usize, revision: u64,
    source: Arc<()>, journal: VecDeque<(u64, EntityId)>,
    pub(crate) definitions:BTreeMap<u32,crate::component_catalog::DefinitionEntry>,
    pub(crate) definition_versions:BTreeMap<u32,u32>, pub(crate) catalog_revision:u64,
    pub(crate) spatial_slots: Vec<SpatialProjectionSlot>,
    pub(crate) free_spatial_slots: Vec<u32>,
    pub(crate) spatial_active: usize,
    pub(crate) spatial_position_revision: u64,
}
impl Default for ComponentColumns {
    fn default() -> Self { Self { rows: Vec::new(), count: 0, revision: 0,
        source: Arc::new(()), journal: VecDeque::new(),definitions:BTreeMap::new(),definition_versions:BTreeMap::new(),catalog_revision:0,
        spatial_slots: Vec::new(), free_spatial_slots: Vec::new(), spatial_active: 0, spatial_position_revision: 0 } }
}
impl ComponentColumns {
    fn check_references(&self,record:ComponentRecord)->Result<(),ComponentError>{
        for i in 0..COMPONENT_FIELDS{if record.fields.references&(1<<i)!=0&&!self.definitions.contains_key(&record.fields.words[i]){return Err(ComponentError::MissingDefinition);}}Ok(())
    }
    fn references(&mut self,record:ComponentRecord,add:bool){
        for i in 0..COMPONENT_FIELDS{if record.fields.references&(1<<i)!=0{let entry=self.definitions.get_mut(&record.fields.words[i]).expect("validated definition retained");if add{entry.users+=1;}else{entry.users-=1;}}}
    }
    pub(crate) fn spawn(&mut self) { self.rows.push(Vec::new()); }
    fn changed(&mut self, entity: EntityId) {
        // Never wrap into a formerly valid observation baseline.
        if self.revision == u64::MAX { self.source = Arc::new(()); self.revision = 0; self.journal.clear(); }
        self.revision += 1;
        if self.journal.len() == COMPONENT_JOURNAL_CAPACITY { self.journal.pop_front(); }
        self.journal.push_back((self.revision, entity));
    }
    pub(crate) fn despawn(&mut self, row: usize, entity: EntityId) {
        let records = self.rows.swap_remove(row); self.count -= records.len();
        for &record in &records{self.references(record,false);}
        if !records.is_empty() { self.changed(entity); }
    }
}
impl World {
    /// Application-owned projection write. Identical values are a true no-op.
    /// It does not apply an item, grant a buff, spend mana, or alter cooldowns.
    pub fn set_component(&mut self, entity: EntityId, record: ComponentRecord) -> Result<bool, ComponentError> {
        record.validate()?;
        let row = self.dense_index(entity).map_err(|_| ComponentError::InvalidEntity)?;
        self.ensure_domain_columns();
        let store = &mut self.components;
        store.check_references(record)?;
        let records = &mut store.rows[row];
        let mut previous=None;
        match records.binary_search_by_key(&record.key, |r| r.key) {
            Ok(at) => { if records[at] == record { return Ok(false); } previous=Some(records[at]); records[at] = record; }
            Err(at) => {
                if records.len() == MAX_COMPONENTS_PER_ENTITY { return Err(ComponentError::EntityLimit); }
                if store.count == MAX_COMPONENT_RECORDS { return Err(ComponentError::RecordLimit); }
                records.insert(at, record); store.count += 1;
            }
        }
        if let Some(old)=previous{store.references(old,false);}store.references(record,true);
        store.changed(entity); Ok(true)
    }
    pub fn remove_component(&mut self, entity: EntityId, component: ComponentKey) -> Result<bool, ComponentError> {
        let row = self.dense_index(entity).map_err(|_| ComponentError::InvalidEntity)?;
        let store = &mut self.components;
        let Some(records) = store.rows.get_mut(row) else { return Ok(false); };
        let Ok(at) = records.binary_search_by_key(&component, |r| r.key) else { return Ok(false); };
        let old=records.remove(at); store.references(old,false);store.count -= 1; store.changed(entity); Ok(true)
    }
    pub fn components(&self, entity: EntityId) -> Result<&[ComponentRecord], ComponentError> {
        let row = self.dense_index(entity).map_err(|_| ComponentError::InvalidEntity)?;
        Ok(self.components.rows.get(row).map_or(&[], Vec::as_slice))
    }
    /// Dynamic record payload only; excludes allocator/Arc headers and static definitions.
    pub fn component_payload_capacity_bytes(&self)->usize{self.components.rows.capacity()*std::mem::size_of::<Vec<ComponentRecord>>()+self.components.rows.iter().map(|r|r.capacity()*std::mem::size_of::<ComponentRecord>()).sum::<usize>()+self.components.journal.capacity()*std::mem::size_of::<(u64,EntityId)>()}
    pub fn component_count(&self) -> usize { self.components.count }

    /// Atomically replace one component family, including removals. Used by
    /// core projections so an over-capacity refresh cannot publish half a buff list.
    pub fn replace_component_kind(&mut self, entity: EntityId, kind: ComponentKind,
        next: &[ComponentRecord]) -> Result<bool, ComponentError> {
        let row = self.dense_index(entity).map_err(|_| ComponentError::InvalidEntity)?;
        if next.len() > MAX_COMPONENTS_PER_ENTITY { return Err(ComponentError::EntityLimit); }
        for &record in next { if record.key.kind != kind { return Err(ComponentError::InvalidKind); } record.validate()?; }
        if next.is_empty() {
            if !self.domain_columns_allocated() { return Ok(false); }
            let store = &mut self.components;
            if !store.rows[row].iter().any(|r| r.key.kind == kind) { return Ok(false); }
            let mut removed = 0usize;
            let mut idx = 0;
            while idx < store.rows[row].len() {
                if store.rows[row][idx].key.kind == kind {
                    let record = store.rows[row].remove(idx);
                    store.references(record, false);
                    removed += 1;
                } else {
                    idx += 1;
                }
            }
            store.count -= removed;
            store.changed(entity);
            return Ok(true);
        }
        self.ensure_domain_columns();
        let pre_sorted = next.windows(2).all(|r| r[0].key < r[1].key);
        if pre_sorted {
            let store = &mut self.components;
            for &record in next { store.check_references(record)?; }
            let old = &store.rows[row];
            let removed = old.iter().filter(|r| r.key.kind == kind).count();
            if old.len() - removed + next.len() > MAX_COMPONENTS_PER_ENTITY { return Err(ComponentError::EntityLimit); }
            if store.count - removed + next.len() > MAX_COMPONENT_RECORDS { return Err(ComponentError::RecordLimit); }
            if old.iter().filter(|r| r.key.kind == kind).eq(next.iter()) { return Ok(false); }
            let new_count = store.count - removed + next.len();
            let mut replacement = Vec::with_capacity(old.len() - removed + next.len());
            replacement.extend_from_slice(next);
            replacement.extend(old.iter().filter(|r| r.key.kind != kind).copied());
            replacement.sort_unstable_by_key(|r| r.key);
            let previous = std::mem::replace(&mut store.rows[row], replacement);
            for record in previous.into_iter().filter(|r| r.key.kind == kind) { store.references(record, false); }
            for &record in next { store.references(record, true); }
            store.count = new_count; store.changed(entity); return Ok(true);
        }
        let mut replacement = next.to_vec(); replacement.sort_unstable_by_key(|r| r.key);
        if replacement.windows(2).any(|r| r[0].key == r[1].key) { return Err(ComponentError::DuplicateKey); }
        let store = &mut self.components; let old = &store.rows[row];
        for &record in next{store.check_references(record)?;}
        let removed = old.iter().filter(|r| r.key.kind == kind).count();
        if old.len() - removed + replacement.len() > MAX_COMPONENTS_PER_ENTITY { return Err(ComponentError::EntityLimit); }
        if store.count - removed + replacement.len() > MAX_COMPONENT_RECORDS { return Err(ComponentError::RecordLimit); }
        if old.iter().filter(|r| r.key.kind == kind).eq(replacement.iter()) { return Ok(false); }
        let new_count = store.count - removed + replacement.len();
        replacement.extend(old.iter().filter(|r| r.key.kind != kind).copied());
        replacement.sort_unstable_by_key(|r| r.key);
        let previous=std::mem::replace(&mut store.rows[row],replacement);
        for record in previous.into_iter().filter(|r|r.key.kind==kind){store.references(record,false);}
        for &record in next{store.references(record,true);}
        store.count = new_count; store.changed(entity); Ok(true)
    }

    /// Allocate a lightweight `IP`-only spatial component projection without spawning a `World` entity.
    pub fn spawn_spatial_component(&mut self, position: crate::GridPosition, record: ComponentRecord) -> Result<EntityId, ComponentError> {
        if record.scope == ComponentScope::Owner { return Err(ComponentError::InvalidScope); }
        record.validate()?;
        let store = &mut self.components;
        if store.spatial_active >= MAX_SPATIAL_PROJECTIONS || store.count >= MAX_COMPONENT_RECORDS {
            return Err(ComponentError::RecordLimit);
        }
        store.check_references(record)?;
        let raw_slot = match store.free_spatial_slots.pop() {
            Some(slot) => slot,
            None => {
                let slot = u32::try_from(store.spatial_slots.len()).map_err(|_| ComponentError::RecordLimit)?;
                if slot as usize >= MAX_SPATIAL_PROJECTIONS { return Err(ComponentError::RecordLimit); }
                store.spatial_slots.push(SpatialProjectionSlot { generation: 1, live: None });
                slot
            }
        };
        let generation = store.spatial_slots[raw_slot as usize].generation;
        let id = EntityId { index: SPATIAL_PROJECTION_BASE + raw_slot, generation };
        store.spatial_slots[raw_slot as usize].live = Some((position, record));
        store.references(record, true);
        store.spatial_active += 1;
        store.count += 1;
        store.spatial_position_revision = store.spatial_position_revision.wrapping_add(1);
        store.changed(id);
        Ok(id)
    }

    /// Update only the spatial culling position of an `IP`-only projection (zero `World`/`IS`/`IC` traffic).
    pub fn set_spatial_component_position(&mut self, id: EntityId, position: crate::GridPosition) -> Result<(), ComponentError> {
        let Some(raw_slot) = id.index.checked_sub(SPATIAL_PROJECTION_BASE) else { return Err(ComponentError::InvalidEntity); };
        let store = &mut self.components;
        let slot = store.spatial_slots.get_mut(raw_slot as usize).ok_or(ComponentError::InvalidEntity)?;
        if slot.generation != id.generation || slot.live.is_none() { return Err(ComponentError::InvalidEntity); }
        if slot.live.as_ref().unwrap().0 != position {
            slot.live.as_mut().unwrap().0 = position;
            store.spatial_position_revision = store.spatial_position_revision.wrapping_add(1);
        }
        Ok(())
    }

    /// Update both position and record of an `IP`-only spatial projection (e.g. explosion transition).
    pub fn set_spatial_component(&mut self, id: EntityId, position: crate::GridPosition, record: ComponentRecord) -> Result<bool, ComponentError> {
        if record.scope == ComponentScope::Owner { return Err(ComponentError::InvalidScope); }
        record.validate()?;
        let Some(raw_slot) = id.index.checked_sub(SPATIAL_PROJECTION_BASE) else { return Err(ComponentError::InvalidEntity); };
        let store = &mut self.components;
        store.check_references(record)?;
        let slot = store.spatial_slots.get_mut(raw_slot as usize).ok_or(ComponentError::InvalidEntity)?;
        if slot.generation != id.generation { return Err(ComponentError::InvalidEntity); }
        let Some((old_pos, old_rec)) = slot.live else { return Err(ComponentError::InvalidEntity); };
        if old_pos != position {
            store.spatial_position_revision = store.spatial_position_revision.wrapping_add(1);
        }
        if old_rec == record {
            store.spatial_slots[raw_slot as usize].live = Some((position, old_rec));
            return Ok(false);
        }
        store.spatial_slots[raw_slot as usize].live = Some((position, record));
        store.references(old_rec, false);
        store.references(record, true);
        store.changed(id);
        Ok(true)
    }

    /// Retire an `IP`-only spatial projection and bump its slot generation.
    pub fn despawn_spatial_component(&mut self, id: EntityId) -> Result<bool, ComponentError> {
        let Some(raw_slot) = id.index.checked_sub(SPATIAL_PROJECTION_BASE) else { return Err(ComponentError::InvalidEntity); };
        let store = &mut self.components;
        let slot = store.spatial_slots.get_mut(raw_slot as usize).ok_or(ComponentError::InvalidEntity)?;
        if slot.generation != id.generation { return Err(ComponentError::InvalidEntity); }
        let Some((_, old_rec)) = slot.live.take() else { return Ok(false); };
        let next_gen = slot.generation.checked_add(1);
        if let Some(g) = next_gen {
            slot.generation = g;
            store.free_spatial_slots.push(raw_slot);
        }
        store.references(old_rec, false);
        store.spatial_active -= 1;
        store.count -= 1;
        store.spatial_position_revision = store.spatial_position_revision.wrapping_add(1);
        store.changed(id);
        Ok(true)
    }

    pub fn spatial_component_count(&self) -> usize {
        self.components.spatial_active
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleComponent { pub entity: EntityId, pub record: ComponentRecord }
impl VisibleComponent {
    pub(crate) fn order(&self) -> ((u32,u32), ComponentKey) { (key(self.entity), self.record.key) }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComponentCaptureReport { pub rebuilt: bool, pub changed_entities: usize, pub records: usize }

/// One immutable capture shared across connections. Only changed component rows
/// are cloned; the existing spatial capture still discovers position changes.
pub struct ComponentFrame {
    spatial: SpatialFrame, source: Option<Arc<()>>, revision: u64,
    entries: Vec<Option<(EntityId, Arc<[ComponentRecord]>)>>, incremental_base: Option<u64>,
    map_rows: Vec<VisibleComponent>, dirty: Vec<EntityId>, count: usize,
    definitions:BTreeMap<u32,crate::StaticDefinition>,catalog_revision:u64,
    captured_tick: Option<Tick>,
    pub(crate) effect_units: u32,
    spatial_projections: Vec<(EntityId, crate::GridPosition, ComponentRecord)>,
    spatial_position_revision: u64,
    // Exact-view public projections belong to this capture, never to an owner
    // or an ACK baseline. Bound retention when every connection has its own view.
    public_views: Mutex<Vec<(ViewRect, Arc<[VisibleComponent]>)>>,
}
impl ComponentFrame {
    pub fn new(cell_size: NonZeroU32) -> Self {
        Self { spatial: SpatialFrame::new(cell_size), source: None, revision: 0,
            entries: Vec::new(), incremental_base: None, map_rows: Vec::new(), dirty: Vec::new(), count: 0,definitions:BTreeMap::new(),catalog_revision:0,
            captured_tick: None, effect_units: 1,
            spatial_projections: Vec::new(),
            spatial_position_revision: 0,
            public_views: Mutex::new(Vec::new()) }
    }
    pub fn tick(&self) -> Option<Tick> { self.captured_tick.or_else(|| self.spatial.tick()) }
    pub(crate) fn source(&self) -> Option<&Arc<()>> { self.source.as_ref() }
    pub fn motion_frame(&self) -> &SpatialFrame { &self.spatial }
    pub fn retained_payload_capacity_bytes(&self)->usize{self.spatial.retained_payload_capacity_bytes()+self.entries.capacity()*std::mem::size_of::<Option<(EntityId,Arc<[ComponentRecord]>)>>()+self.entries.iter().flatten().map(|(_,r)|std::mem::size_of_val(r.as_ref())).sum::<usize>()+self.map_rows.capacity()*std::mem::size_of::<VisibleComponent>()+self.dirty.capacity()*std::mem::size_of::<EntityId>()+self.spatial_projections.capacity()*std::mem::size_of::<(EntityId,crate::GridPosition,ComponentRecord)>()+self.public_view_cache_bytes()}
    pub fn record_count(&self) -> usize { self.count }
    /// Retained public projection storage, excluding allocator and Arc headers.
    pub fn public_view_cache_bytes(&self) -> usize {
        let cache = self.public_views.lock().unwrap();
        cache.capacity() * std::mem::size_of::<(ViewRect, Arc<[VisibleComponent]>)>()
            + cache.iter().map(|(_, rows)| std::mem::size_of_val(rows.as_ref())).sum::<usize>()
    }
    pub fn definition(&self,id:u32)->Option<&crate::StaticDefinition>{self.definitions.get(&id)}
    pub(crate) fn catalog_revision(&self) -> u64 { self.catalog_revision }
    pub fn entity_records(&self, entity: EntityId) -> &[ComponentRecord] {
        if entity.index >= SPATIAL_PROJECTION_BASE {
            return self.spatial_projections
                .binary_search_by_key(&key(entity), |&(id, _, _)| key(id))
                .ok()
                .map_or(&[], |at| std::slice::from_ref(&self.spatial_projections[at].2));
        }
        self.entries.get(entity.index as usize).and_then(Option::as_ref)
            .filter(|(id,_)| *id == entity).map_or(&[], |(_,r)| r.as_ref())
    }
    pub fn capture(&mut self, world: &World) -> Result<ComponentCaptureReport, ComponentError> {
        let store = &world.components;
        if self.source.as_ref().is_some_and(|s| !Arc::ptr_eq(s, &store.source)) { return Err(ComponentError::WrongWorld); }
        if self.tick().is_some_and(|tick| world.tick() <= tick) { return Err(ComponentError::State(SyncError::StaleTick)); }
        self.spatial.capture(world)?;
        self.capture_components_only(world)
    }
    /// Capture component definitions, dirty rows and map projections without
    /// duplicating `SpatialFrame::capture` when the host already captured a
    /// `SpatialFrame` (e.g. inside `CombatFrame`) for the exact same world tick.
    pub fn capture_components_only(&mut self, world: &World) -> Result<ComponentCaptureReport, ComponentError> {
        let store = &world.components;
        if self.source.as_ref().is_some_and(|s| !Arc::ptr_eq(s, &store.source)) { return Err(ComponentError::WrongWorld); }
        if self.captured_tick.is_some_and(|tick| world.tick() <= tick) { return Err(ComponentError::State(SyncError::StaleTick)); }
        self.public_views.get_mut().unwrap().clear();
        if self.source.is_none()||self.catalog_revision!=store.catalog_revision{
            self.definitions=store.definitions.iter().map(|(&id,e)|(id,e.state.clone())).collect();self.catalog_revision=store.catalog_revision;
        }
        let rebuilt = self.source.is_none() || store.journal.front().is_some_and(|&(revision,_)| self.revision < revision - 1);
        self.incremental_base = (!rebuilt).then_some(self.revision);
        let mut map_changed = rebuilt;
        self.dirty.clear();
        if rebuilt {
            self.entries.clear();
            for (row, motion) in world.motion_states().enumerate() {
                if let Some(records) = store.rows.get(row).filter(|r| !r.is_empty()) {
                    self.put_entry(motion.entity, records);
                    self.dirty.push(motion.entity);
                }
            }
        } else {
            self.dirty.extend(store.journal.iter().filter(|(revision,_)| *revision > self.revision).map(|&(_,e)|e));
            self.dirty.sort_unstable_by_key(|&id| key(id)); self.dirty.dedup();
            for at in 0..self.dirty.len() {
                let entity = self.dirty[at];
                if entity.index >= SPATIAL_PROJECTION_BASE {
                    map_changed = true;
                    continue;
                }
                map_changed |= self.entity_records(entity).iter().any(|r| r.scope == ComponentScope::Map);
                if let Ok(row) = world.dense_index(entity) {
                    if let Some(records) = store.rows.get(row).filter(|r| !r.is_empty()) {
                        map_changed |= records.iter().any(|r| r.scope == ComponentScope::Map);
                        self.put_entry(entity, records); continue;
                    }
                }
                if let Some(entry) = self.entries.get_mut(entity.index as usize) {
                    // The journal can contain both generations of a reused slot.
                    if entry.as_ref().is_some_and(|(id,_)| *id == entity) { *entry = None; }
                }
            }
        }
        if store.spatial_active > 0 || !self.spatial_projections.is_empty() {
            self.spatial_projections.clear();
            for (raw_slot, slot) in store.spatial_slots.iter().enumerate() {
                if let Some((pos, record)) = slot.live {
                    let id = EntityId { index: SPATIAL_PROJECTION_BASE + raw_slot as u32, generation: slot.generation };
                    if rebuilt { self.dirty.push(id); }
                    self.spatial_projections.push((id, pos, record));
                }
            }
        }
        self.spatial_position_revision = store.spatial_position_revision;
        // Map scope is indexed once per changed capture, never by each peer.
        if map_changed {
            self.map_rows.clear();
            for (entity, records) in self.entries.iter().flatten() {
                for &record in records.iter().filter(|r| r.scope == ComponentScope::Map) {
                    self.map_rows.push(VisibleComponent { entity: *entity, record });
                }
            }
            for &(entity, _, record) in &self.spatial_projections {
                if record.scope == ComponentScope::Map {
                    self.map_rows.push(VisibleComponent { entity, record });
                }
            }
        }
        self.effect_units = world.effects.units_per_step(world.tick_ms().get());
        self.count = store.count; self.revision = store.revision; self.captured_tick = Some(world.tick()); self.source = Some(store.source.clone());
        Ok(ComponentCaptureReport { rebuilt, changed_entities: self.dirty.len(), records: self.count })
    }
    fn put_entry(&mut self, entity: EntityId, records: &[ComponentRecord]) {
        let at = entity.index as usize;
        if self.entries.len() <= at { self.entries.resize_with(at + 1, || None); }
        self.entries[at] = Some((entity, Arc::from(records)));
    }
    fn public_projection_cached(&self, view: ViewRect, visible: &VisibleRows) -> Result<Option<Arc<[VisibleComponent]>>, ComponentError> {
        {
            let cache = self.public_views.lock().unwrap();
            if let Some((_, rows)) = cache.iter().find(|(v,_)| *v == view) {
                return Ok(Some(rows.clone()));
            }
            if cache.len() >= 8 {
                return Ok(None);
            }
        }
        let mut rows = Vec::new();
        let mut map = self.map_rows.iter().copied().peekable();
        let nearby_world = visible.rows.iter().flat_map(|&(entity,_)| self.entity_records(entity).iter()
            .filter(|r| r.scope == ComponentScope::Nearby).map(move |&record| VisibleComponent { entity, record }));
        let nearby_spatial = self.spatial_projections.iter()
            .filter(|&&(_, pos, record)| record.scope == ComponentScope::Nearby && view.contains(pos))
            .map(|&(entity, _, record)| VisibleComponent { entity, record });
        for value in nearby_world.chain(nearby_spatial) {
            while map.peek().is_some_and(|m| m.order() < value.order()) { rows.push(map.next().unwrap()); }
            rows.push(value);
            if rows.len() > MAX_COMPONENT_VIEW_RECORDS { return Err(ComponentError::ViewLimit); }
        }
        rows.extend(map);
        if rows.len() > MAX_COMPONENT_VIEW_RECORDS { return Err(ComponentError::ViewLimit); }
        let rows: Arc<[VisibleComponent]> = rows.into();
        let mut cache = self.public_views.lock().unwrap();
        if cache.len() < 8 && !cache.iter().any(|(v,_)| *v == view) { cache.push((view, rows.clone())); }
        Ok(Some(rows))
    }
    fn merge_direct_into(
        &self,
        view: ViewRect,
        visible: &VisibleRows,
        owner: Option<EntityId>,
        out: &mut Vec<VisibleComponent>,
    ) -> Result<(), ComponentError> {
        out.clear();
        let mut map = self.map_rows.iter().copied().peekable();
        let mut own = owner
            .into_iter()
            .flat_map(|entity| {
                self.entity_records(entity)
                    .iter()
                    .filter(|r| r.scope == ComponentScope::Owner)
                    .map(move |&record| VisibleComponent { entity, record })
            })
            .peekable();
        let nearby_world = visible.rows.iter().flat_map(|&(entity, _)| {
            self.entity_records(entity)
                .iter()
                .filter(|r| r.scope == ComponentScope::Nearby)
                .map(move |&record| VisibleComponent { entity, record })
        });
        let nearby_spatial = self.spatial_projections.iter()
            .filter(|&&(_, pos, record)| record.scope == ComponentScope::Nearby && view.contains(pos))
            .map(|&(entity, _, record)| VisibleComponent { entity, record });
        for value in nearby_world.chain(nearby_spatial) {
            loop {
                let take_map = match (map.peek(), own.peek()) {
                    (Some(m), Some(o)) if m.order() < value.order() || o.order() < value.order() => {
                        m.order() < o.order()
                    }
                    (Some(m), None) if m.order() < value.order() => true,
                    (None, Some(o)) if o.order() < value.order() => false,
                    _ => break,
                };
                let item = if take_map { map.next().unwrap() } else { own.next().unwrap() };
                out.push(item);
                if out.len() > MAX_COMPONENT_VIEW_RECORDS {
                    out.clear();
                    return Err(ComponentError::ViewLimit);
                }
            }
            out.push(value);
            if out.len() > MAX_COMPONENT_VIEW_RECORDS {
                out.clear();
                return Err(ComponentError::ViewLimit);
            }
        }
        loop {
            let item = match (map.peek(), own.peek()) {
                (Some(m), Some(o)) => {
                    if m.order() < o.order() {
                        map.next().unwrap()
                    } else {
                        own.next().unwrap()
                    }
                }
                (Some(_), None) => map.next().unwrap(),
                (None, Some(_)) => own.next().unwrap(),
                (None, None) => break,
            };
            out.push(item);
            if out.len() > MAX_COMPONENT_VIEW_RECORDS {
                out.clear();
                return Err(ComponentError::ViewLimit);
            }
        }
        Ok(())
    }
}

/// Reusable per-connection spatial membership. Owner identity is fixed for the
/// subscription; changing characters requires a fresh selector/sender/stream.
pub struct ComponentSelector { owner: Option<EntityId>, visible: VisibleRows, last_entities: Vec<EntityId>,
    scratch: Vec<VisibleComponent>, source: Option<Arc<()>>, revision: Option<u64>, merged: Vec<VisibleComponent>,
    spatial_pos_rev: Option<u64>, last_view: Option<ViewRect>, had_spatial: bool }
impl ComponentSelector {
    pub fn new(owner: Option<EntityId>) -> Self { Self { owner, visible: VisibleRows::default(), last_entities: Vec::new(), scratch: Vec::new(), source: None, revision: None, merged: Vec::new(), spatial_pos_rev: None, last_view: None, had_spatial: false } }
    pub fn retained_payload_capacity_bytes(&self)->usize{self.visible.retained_payload_capacity_bytes()+self.last_entities.capacity()*std::mem::size_of::<EntityId>()+(self.scratch.capacity()+self.merged.capacity())*std::mem::size_of::<VisibleComponent>()}
    pub fn owner(&self) -> Option<EntityId> { self.owner }
    pub fn select<'a>(&'a mut self, frame: &ComponentFrame, view: ViewRect) -> Result<&'a [VisibleComponent], ComponentError> {
        self.select_cached(frame, view).map(|(rows, _)| rows)
    }
    pub(crate) fn select_cached<'a>(&'a mut self, frame: &ComponentFrame, view: ViewRect) -> Result<(&'a [VisibleComponent], bool), ComponentError> {
        self.select_cached_with_spatial(frame, frame.motion_frame(), view)
    }
    pub(crate) fn select_cached_with_spatial<'a>(&'a mut self, frame: &ComponentFrame, spatial: &SpatialFrame, view: ViewRect) -> Result<(&'a [VisibleComponent], bool), ComponentError> {
        let Some(ftick) = frame.tick() else {
            self.revision = None;
            self.last_entities.clear();
            return Err(ComponentError::State(SyncError::NoFrame));
        };
        let Some(stick) = spatial.tick() else {
            self.revision = None;
            self.last_entities.clear();
            return Err(ComponentError::State(SyncError::NoFrame));
        };
        if ftick != stick {
            self.revision = None;
            self.last_entities.clear();
            return Err(ComponentError::State(SyncError::StaleTick));
        }
        // Either spatial cell stamps or exact visible EntityId slice equivalence
        // proves exact component membership (including full entity generations),
        // even when subpixel movement shifts `view` or sets `in_cell_moved`.
        let spatial_reused = match spatial.collect_rows_cached(view, &mut self.visible) {
            Ok(reused) => reused,
            Err(error) => { self.revision = None; self.last_entities.clear(); return Err(error.into()); }
        };
        let same_source = self.source.as_ref().zip(frame.source()).is_some_and(|(a,b)| Arc::ptr_eq(a,b));
        let entities_reused = same_source && self.revision.is_some() && (
            spatial_reused || (
                self.last_entities.len() == self.visible.rows.len()
                && self.last_entities.iter().zip(&self.visible.rows).all(|(&a, &(b, _))| a == b)
            )
        );
        let spatial_projections_active = !frame.spatial_projections.is_empty() || self.had_spatial;
        let spatial_projections_reused = !spatial_projections_active || (
            self.spatial_pos_rev == Some(frame.spatial_position_revision) && self.last_view == Some(view)
        );
        if entities_reused && spatial_projections_reused && self.revision == Some(frame.revision) {
            return Ok((&self.scratch, true));
        }
        if entities_reused && !spatial_projections_active && self.revision == frame.incremental_base {
            self.revision = None;
            self.merged.clear();
            let mut old = 0;
            for &entity in &frame.dirty {
                // Dirty identities are sorted and deduplicated at capture.
                // Remote changes still remove an old Map projection if needed.
                while old < self.scratch.len() && key(self.scratch[old].entity) < key(entity) {
                    self.merged.push(self.scratch[old]); old += 1;
                }
                while old < self.scratch.len() && self.scratch[old].entity == entity { old += 1; }
                let nearby = self.visible.rows.binary_search_by_key(&key(entity), |&(id,_)| key(id)).is_ok();
                for &record in frame.entity_records(entity) {
                    if record.scope == ComponentScope::Map || (record.scope == ComponentScope::Owner && self.owner == Some(entity))
                        || (record.scope == ComponentScope::Nearby && nearby) {
                        self.merged.push(VisibleComponent { entity, record });
                    }
                }
                if self.merged.len() > MAX_COMPONENT_VIEW_RECORDS { self.last_entities.clear(); return Err(ComponentError::ViewLimit); }
            }
            if self.merged.len() + self.scratch.len() - old > MAX_COMPONENT_VIEW_RECORDS { self.last_entities.clear(); return Err(ComponentError::ViewLimit); }
            self.merged.extend_from_slice(&self.scratch[old..]);
            let unchanged = self.merged == self.scratch;
            std::mem::swap(&mut self.scratch, &mut self.merged);
            self.revision = Some(frame.revision);
            self.spatial_pos_rev = Some(frame.spatial_position_revision);
            self.last_view = Some(view);
            self.had_spatial = !frame.spatial_projections.is_empty();
            return Ok((&self.scratch, unchanged));
        }
        self.revision = None;
        self.scratch.clear();
        if let Some(public) = frame.public_projection_cached(view, &self.visible).inspect_err(|_| self.last_entities.clear())? {
            let own = self.owner.into_iter().flat_map(|entity| frame.entity_records(entity).iter()
                .filter(|r| r.scope == ComponentScope::Owner).map(move |&record| VisibleComponent { entity, record }));
            let mut at = 0;
            for value in own {
                let end = at + public[at..].partition_point(|row| row.order() < value.order());
                if self.scratch.len() + end - at + 1 > MAX_COMPONENT_VIEW_RECORDS { self.scratch.clear(); self.last_entities.clear(); return Err(ComponentError::ViewLimit); }
                self.scratch.extend_from_slice(&public[at..end]); self.scratch.push(value); at = end;
            }
            if self.scratch.len() + public.len() - at > MAX_COMPONENT_VIEW_RECORDS { self.scratch.clear(); self.last_entities.clear(); return Err(ComponentError::ViewLimit); }
            self.scratch.extend_from_slice(&public[at..]);
        } else {
            frame.merge_direct_into(view, &self.visible, self.owner, &mut self.scratch).inspect_err(|_| self.last_entities.clear())?;
        }
        if !entities_reused {
            self.last_entities.clear();
            self.last_entities.extend(self.visible.rows.iter().map(|&(id, _)| id));
        }
        self.source = frame.source.clone(); self.revision = Some(frame.revision);
        self.spatial_pos_rev = Some(frame.spatial_position_revision);
        self.last_view = Some(view);
        self.had_spatial = !frame.spatial_projections.is_empty();
        Ok((&self.scratch, false))
    }
}
