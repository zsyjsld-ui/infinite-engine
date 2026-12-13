//! Natural group births and corpse removal share the battle runtime's identity
//! owner. Placement/species selection are trusted application policy.
use super::{BattleRuntime,BattleError,ControlToken,TargetedAttack};
use std::num::NonZeroU32;
use infinite_core::{AiSenses,EntityId,GridPosition,LifecycleEvent,LifecycleEventKind,LifecycleReport,
    SpawnBudget,SpawnGroupId,SpawnReservation,SpawnTemplate,PopulationState};

#[derive(Clone,Copy,Debug)]
pub struct NpcGroupProfile{
    pub life:SpawnTemplate,pub senses:AiSenses,pub attack:TargetedAttack,pub speed:u16,
}
/// A visible, noncombat presentation can become a temporary autonomous actor.
/// It owns no natural population slot and never respawns after corpse removal.
#[derive(Clone,Copy,Debug)]
pub struct TemporaryNpcProfile{
    pub maximum_health:std::num::NonZeroU32,pub corpse_ticks:u32,
    pub senses:AiSenses,pub attack:TargetedAttack,pub speed:u16,
}
/// Opaque, single-use ticket for a delayed visible birth.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct NpcAppearanceReservation{token:ControlToken,serial:u64}
pub(super) struct PendingAppearance{ticket:NpcAppearanceReservation,position:GridPosition,species:u32,profile:TemporaryNpcProfile,target:Option<(u32,u64)>}
pub(super) struct NpcAppearance{token:ControlToken,entity:EntityId,species:u32,profile:TemporaryNpcProfile}
pub(super) struct NpcLifecycle{work:usize,pub(super) events:Vec<LifecycleEvent>,report:Option<LifecycleReport>}
impl From<infinite_core::LifecycleError> for BattleError{fn from(e:infinite_core::LifecycleError)->Self{Self::Lifecycle(e)}}
impl From<infinite_core::PopulationError> for BattleError{fn from(e:infinite_core::PopulationError)->Self{Self::Population(e)}}
impl BattleRuntime{
    /// Reserve controller, fighter and presentation capacity without creating
    /// an entity. Intended for a trusted application before accepting payment.
    /// This conservative configuration bound guarantees room even if every
    /// other actor fills its per-entity component allowance. Larger hosts need
    /// a separate component-capacity policy before using delayed births.
    pub fn reserve_npc_appearance(&mut self,token:ControlToken,position:GridPosition,species:u32,profile:TemporaryNpcProfile)->Result<NpcAppearanceReservation,BattleError>{
        if self.life.is_none()||self.autonomy.is_none()||species==0||profile.corpse_ticks==0
            ||profile.senses.leash_radius<profile.senses.aggro_radius||profile.senses.attack_break_range<profile.senses.attack_range||profile.attack.range!=profile.senses.attack_range
            ||self.npc_birth_room()==0
            ||self.movement.config.max_controllers>infinite_core::MAX_COMPONENT_RECORDS/infinite_core::MAX_COMPONENTS_PER_ENTITY
            ||!self.movement.world.collision_map().is_some_and(|m|m.is_walkable(position)){return Err(BattleError::Configuration);}
        if token.epoch==0||self.movement.actors.contains_key(&token.id)||self.pending_appearances.contains_key(&token.id){return Err(BattleError::Identity);}
        let serial=self.appearance_serial.checked_add(1).ok_or(BattleError::Configuration)?;
        let ticket=NpcAppearanceReservation{token,serial};
        self.pending_appearances.insert(token.id,PendingAppearance{ticket,position,species,profile,target:None});self.appearance_serial=serial;Ok(ticket)
    }
    /// Reserve future eligibility before application payment. Subsequent casts
    /// must preserve its target-slot allowance until materialization transfers
    /// the promise to the actual, initially noncombat entity generation.
    pub fn reserve_npc_appearance_with_target(&mut self,token:ControlToken,position:GridPosition,species:u32,profile:TemporaryNpcProfile,mask:u32,order:u64)->Result<NpcAppearanceReservation,BattleError>{
        let ticket=self.reserve_npc_appearance(token,position,species,profile)?;
        if mask!=0{
            if let Err(error)=self.actions.reserve_future_target(&mut self.movement){self.release_npc_appearance(ticket).expect("fresh appearance reservation");return Err(error.into());}
            self.pending_appearances.get_mut(&token.id).unwrap().target=Some((mask,order));
        }
        Ok(ticket)
    }
    /// Only for rollback before application acceptance; not a paid cancellation
    /// rule. Releasing twice or using a stale ticket cannot free a newer birth.
    pub fn release_npc_appearance(&mut self,ticket:NpcAppearanceReservation)->Result<(),BattleError>{
        if self.pending_appearances.get(&ticket.token.id).is_none_or(|p|p.ticket!=ticket){return Err(BattleError::Identity);}
        let pending=self.pending_appearances.remove(&ticket.token.id).unwrap();
        if pending.target.is_some(){self.actions.release_future_target();}Ok(())
    }
    pub fn pending_npc_appearances(&self)->usize{self.pending_appearances.len()}
    /// Positions remain available to application occupancy queries while the
    /// corresponding entity is absent from combat and replication snapshots.
    pub fn pending_npc_positions(&self)->impl Iterator<Item=GridPosition>+'_ {self.pending_appearances.values().map(|p|p.position)}
    pub fn realize_npc_appearance(&mut self,ticket:NpcAppearanceReservation)->Result<EntityId,BattleError>{
        if self.pending_appearances.get(&ticket.token.id).is_none_or(|p|p.ticket!=ticket){return Err(BattleError::Identity);}
        let pending=self.pending_appearances.remove(&ticket.token.id).unwrap();
        if pending.target.is_some(){self.actions.release_future_target();}
        match self.spawn_npc_appearance(ticket.token,pending.position,pending.species,pending.profile){
            Ok(entity)=>{
                if let Some((mask,order))=pending.target{self.set_area_target(entity,mask,order).expect("reserved future target materialization");}
                Ok(entity)
            },
            Err(error)=>{if pending.target.is_some(){self.actions.restore_future_target();}self.pending_appearances.insert(ticket.token.id,pending);Err(error)},
        }
    }
    /// Reserve a future fighter/controller now and create a visible placeholder
    /// without health, AI, target mask or action state. Unconfigured health is
    /// rejected by the existing direct-hit, area and projectile rules.
    /// A hidden pre-appearance delay remains application-owned: it must reserve
    /// its own bounded share before payment, not defer that promise to this call.
    pub fn spawn_npc_appearance(&mut self,token:ControlToken,position:GridPosition,species:u32,profile:TemporaryNpcProfile)->Result<EntityId,BattleError>{
        if self.life.is_none()||self.autonomy.is_none()||species==0||profile.corpse_ticks==0
            ||profile.senses.leash_radius<profile.senses.aggro_radius||profile.senses.attack_break_range<profile.senses.attack_range||profile.attack.range!=profile.senses.attack_range
            ||self.npc_birth_room()==0{return Err(BattleError::Configuration);}
        if token.epoch==0||self.pending_appearances.contains_key(&token.id)||self.fighters.contains_key(&token.id)||self.appearances.contains_key(&token.id)||self.movement.actors.contains_key(&token.id){return Err(BattleError::Identity);}
        let entity=self.movement.attach(token,position,0)?;
        self.movement.world.set_component(entity,infinite_core::ActorState::Summon{species:NonZeroU32::new(species).expect("validated species"),phase:infinite_core::ActorPhase::Appearing}.record()).expect("fresh appearance record capacity");
        self.appearances.insert(token.id,NpcAppearance{token,entity,species,profile});Ok(entity)
    }
    pub fn is_npc_appearance(&self,entity:EntityId)->bool{self.movement.control_for(entity).is_some_and(|t|self.appearances.get(&t.id).is_some_and(|a|a.entity==entity&&a.token==t))}
    /// Used only before activation, e.g. to roll back trusted fixture setup.
    /// Paid summon cancellation policy is application-owned, not implied here.
    pub fn remove_npc_appearance(&mut self,token:ControlToken)->Result<(),BattleError>{
        let a=self.appearances.get(&token.id).ok_or(BattleError::Unknown)?;if a.token!=token||self.movement.control_for(a.entity)!=Some(token){return Err(BattleError::Identity);}
        let entity=a.entity;self.movement.detach(token.id)?;self.appearances.remove(&token.id);self.set_area_target(entity,0,0)?;Ok(())
    }
    /// Converts the same identity in place. Capacity was retained by appearance;
    /// no intervening player/group attach can consume its future fighter slot.
    pub fn activate_npc_appearance(&mut self,token:ControlToken)->Result<EntityId,BattleError>{
        let a=self.appearances.get(&token.id).ok_or(BattleError::Unknown)?;
        if a.token!=token||self.movement.control_for(a.entity)!=Some(token){return Err(BattleError::Identity);}
        let a=self.appearances.remove(&token.id).unwrap();let profile=a.profile;
        self.movement.configure_health(token,profile.maximum_health.get(),profile.maximum_health).expect("fresh unconfigured appearance");
        self.bind(token,profile.attack).expect("reserved appearance fighter slot");
        self.movement.actors.get_mut(&token.id).unwrap().speed=profile.speed;
        self.movement.world.register_lifecycle(a.entity,infinite_core::LifecycleProfile{corpse_ticks:profile.corpse_ticks,respawn_after:None}).expect("bounded fresh actor lifecycle");
        self.register_monster(token,profile.senses).expect("validated fresh appearance senses");
        self.movement.world.set_component(a.entity,infinite_core::ActorState::Summon{species:NonZeroU32::new(a.species).expect("validated species"),phase:infinite_core::ActorPhase::Active}.record()).expect("replace existing appearance record");
        Ok(a.entity)
    }
    pub fn npc_retained_payload_bytes(&self)->usize{
        self.life.as_ref().map_or(0,|l|l.events.capacity()*std::mem::size_of::<LifecycleEvent>())
            +self.movement.world.lifecycle_retained_payload_bytes()+self.movement.world.population_retained_payload_bytes()
    }
    pub fn enable_npc_lifecycle(&mut self,work_per_step:usize)->Result<(),BattleError>{
        if self.life.is_some()||work_per_step==0||work_per_step>infinite_core::MAX_LIFECYCLE_WORK{return Err(BattleError::Configuration);}
        self.life=Some(NpcLifecycle{work:work_per_step,events:Vec::with_capacity(work_per_step),report:None});Ok(())
    }
    pub fn resize_npc_population(&mut self,groups:usize)->Result<(),BattleError>{self.movement.world.resize_population(groups)?;Ok(())}
    pub fn npc_population(&self)->PopulationState{self.movement.world.population_state()}
    /// Immediate room for a bound birth, including corpses whose controllers
    /// have not yet been reclaimed. Applications may wait without losing their
    /// placement result; spawn_npc_group still performs authoritative preflight.
    pub fn npc_birth_room(&self)->usize{
        self.capacity.saturating_sub(self.fighters.len()+self.appearances.len()+self.pending_appearances.len())
            .min(self.capacity.saturating_sub(self.movement.actors.len()+self.pending_appearances.len()))
            .min(self.movement.config.max_controllers.saturating_sub(self.movement.actors.len()+self.pending_appearances.len()))
            .min(infinite_core::MAX_SYNC_ENTITIES.saturating_sub(self.movement.world.len()+self.pending_appearances.len()))
            .min(infinite_core::MAX_COMPONENT_RECORDS.saturating_sub(self.movement.world.component_count()))
    }
    pub fn reserve_npc_species(&mut self,species:u32)->Result<SpawnReservation,BattleError>{Ok(self.movement.world.reserve_spawn(species)?)}
    pub fn cancel_npc_reservation(&mut self,reservation:SpawnReservation)->Result<(),BattleError>{self.movement.world.cancel_spawn_reservation(reservation)?;Ok(())}
    pub fn defer_npc_species(&mut self,species:u32,delay:std::num::NonZeroU32)->Result<infinite_core::Tick,BattleError>{Ok(self.movement.world.defer_spawn_species(species,delay)?)}
    /// Whole-group admission is atomic for identities, core population and work
    /// allowance. The application validates player separation before this call.
    /// Corpses last at least one interval so final HP/events can be captured.
    pub fn spawn_npc_group(&mut self,species:u32,reservation:Option<SpawnReservation>,profile:NpcGroupProfile,tokens:&[ControlToken],positions:&[GridPosition],budget:&mut SpawnBudget,output:&mut Vec<EntityId>)->Result<SpawnGroupId,BattleError>{
        let count=tokens.len();
        if self.life.is_none()||self.autonomy.is_none()||count!=positions.len()||count==0||count>infinite_core::MAX_SPAWN_GROUP_MEMBERS||profile.life.corpse_ticks==0||profile.attack.range!=profile.senses.attack_range||count>self.npc_birth_room(){return Err(BattleError::Configuration);}
        if self.movement.world.component_count()+count>infinite_core::MAX_COMPONENT_RECORDS{return Err(infinite_core::ComponentError::RecordLimit.into());}
        for (i,token) in tokens.iter().enumerate(){if token.epoch==0||tokens[..i].iter().any(|old|old.id==token.id)||self.pending_appearances.contains_key(&token.id)||self.fighters.contains_key(&token.id)||self.movement.actors.contains_key(&token.id){return Err(BattleError::Identity);}}
        let group=self.movement.world.spawn_decision_group(species,reservation,profile.life,profile.senses,positions,budget,output)?;
        for (ordinal,(&token,&entity)) in tokens.iter().zip(output.iter()).enumerate(){
            self.movement.bind_existing(token,entity,profile.speed).expect("group controller preflight");
            self.bind(token,profile.attack).expect("group action capacity preflight");self.adopt_monster(token,profile.senses);
            // Actor schema: class(1=NPC), species, group ordinal, group u64.
            self.movement.world.set_component(entity,infinite_core::ActorState::Npc{species:NonZeroU32::new(species).expect("validated species"),ordinal:ordinal as u32,group:group.0}.record()).expect("fresh entity and whole-group record preflight");
        }
        Ok(group)
    }
    /// Birth and target eligibility are one synchronous admission. A failed
    /// quote creates no entities and consumes no group/member allowance.
    /// Newly born members have no effects, so the empty-target quote remains
    /// valid through the existing atomic population birth.
    pub fn spawn_npc_group_with_targets(&mut self,species:u32,reservation:Option<SpawnReservation>,profile:NpcGroupProfile,tokens:&[ControlToken],positions:&[GridPosition],budget:&mut SpawnBudget,output:&mut Vec<EntityId>,mask:u32,order_base:u64)->Result<SpawnGroupId,BattleError>{
        if mask!=0{
            order_base.checked_add(tokens.len().saturating_sub(1)as u64).ok_or(BattleError::Configuration)?;
            self.actions.check_new_area_targets(&mut self.movement,tokens.len())?;
        }
        let group=self.spawn_npc_group(species,reservation,profile,tokens,positions,budget,output)?;
        if mask!=0{
            let targets:Vec<_>=output.iter().enumerate().map(|(i,&entity)|(entity,mask,order_base+i as u64)).collect();
            self.set_area_targets(&targets).expect("quoted empty group target slots");
        }
        Ok(group)
    }
    /// Read before the next step; these are bounded lifecycle observations, not
    /// durable reward acknowledgements or a replacement for ordered HP events.
    pub fn npc_lifecycle_events(&self)->&[LifecycleEvent]{self.life.as_ref().map_or(&[],|l|l.events.as_slice())}
    pub fn npc_lifecycle_report(&self)->Option<LifecycleReport>{self.life.as_ref().and_then(|l|l.report)}
    pub(super) fn step_npc_lifecycle(&mut self)->Result<(),BattleError>{
        let Some(life)=&mut self.life else{return Ok(());};
        life.report=Some(self.movement.world.resolve_lifecycle(life.work,&mut life.events)?);
        let count=life.events.len();let mut removed=false;
        for i in 0..count{
            let event=self.life.as_ref().unwrap().events[i];
            if event.kind!=LifecycleEventKind::Removed{continue;}
            let Some(token)=self.movement.control_for(event.entity)else{continue;};
            self.actions.flights.cancel_owner(&mut self.movement.world,token);
            self.movement.forget_despawned(token,event.entity)?;
            self.actions.remove_despawned(&self.movement,token.id)?;
            crate::attack_actions::remove_rules(&mut self.charge_rules, token.id);
            self.forget_monster(token,event.entity);
            self.fighters.remove(&token.id);self.followers.remove(&super::key(event.entity));
            self.books.remove(&token.id);self.component_scopes.remove(&token.id);self.component_dirty.remove(&token.id);removed=true;
        }
        if removed{self.active.retain(|id|self.fighters.contains_key(id));}
        Ok(())
    }
}
