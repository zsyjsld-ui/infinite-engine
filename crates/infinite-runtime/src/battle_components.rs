//! Runtime projections use the same cadence/effect owners as simulation.
use super::*;
use crate::BattleSkill;
use crate::application_v1::DisplayChannel;
use infinite_core::{ComponentKind as K,ComponentScope as S,ComponentKey,ComponentRecord,ComponentFields};
fn record(kind:K,instance:u32,scope:S,words:&[u32])->ComponentRecord{ComponentRecord{key:ComponentKey{kind,instance},scope,fields:ComponentFields::from_words(words).expect("schema bounds")}}
impl BattleRuntime{
    /// Owner-only application rows after reserving all supported combat columns:
    /// effects, granted skills, two attribute rows, one shield and one Actor.
    /// This is enforced by bounded admission even before projections are enabled.
    pub const APPLICATION_PROJECTION_LIMIT:usize=infinite_core::MAX_COMPONENTS_PER_ENTITY
        -(infinite_core::MAX_EFFECTS_PER_ENTITY+infinite_core::MAX_CADENCE_SKILLS+4);
    pub(super) fn check_projection_admission(&self)->Result<(),BattleError>{
        for actor in self.movement.actors.values(){
            if self.movement.world.components(actor.entity)?.iter().filter(|r|r.key.kind==K::Application).count()>Self::APPLICATION_PROJECTION_LIMIT{
                return Err(infinite_core::ComponentError::EntityLimit.into());
            }
        }
        Ok(())
    }
    /// Trusted actor classification and presence for nearby presentation only.
    /// It neither authorizes attacks nor registers area or perception targets.
    /// No account identifier or private permission metadata is disclosed.
    pub fn set_player_presence(&mut self,token:ControlToken,online:bool)->Result<bool,BattleError>{
        let entity=self.bound_entity(token)?;
        if self.movement.world.ai_state(entity).is_ok(){return Err(BattleError::Configuration);}
        Ok(self.movement.world.set_component(entity,infinite_core::ActorState::Player{online}.record())?)
    }
    /// Publish committed equipment/model appearance to nearby observers. Never
    /// call for uncommitted inventory drafts.
    pub fn set_player_appearance(&mut self,token:ControlToken,appearance:infinite_core::AppearanceComponent)->Result<bool,BattleError>{
        let entity=self.bound_entity(token)?;
        if self.movement.world.ai_state(entity).is_ok(){return Err(BattleError::Configuration);}
        Ok(self.movement.world.set_component(entity,appearance.record())?)
    }
    /// Optional application-defined nearby display fields, independent of the base sprite row.
    pub fn set_player_display_fields(&mut self, token: ControlToken, fields: ComponentFields) -> Result<bool, BattleError> {
        self.set_display_channel(token,DisplayChannel::Nearby,Some(fields))
    }
    /// A second nearby row for optional fields when the main application display row is full.
    pub fn set_player_display_extension(&mut self, token: ControlToken, fields: Option<ComponentFields>) -> Result<bool, BattleError> {
        self.set_display_channel(token,DisplayChannel::NearbyExtension,fields)
    }
    /// An application may relay its accepted visual preparation independently of a paid attack.
    pub fn set_player_chant_fields(&mut self,token:ControlToken,fields:Option<ComponentFields>)->Result<bool,BattleError>{
        self.set_display_channel(token,DisplayChannel::Preparation,fields)
    }
    /// Optional nearby locomotion and animation settings. Presence enables the public charge pose.
    pub fn set_player_motion_profile(&mut self,token:ControlToken,walking:bool,speed_per_mille:u16)->Result<bool,BattleError>{
        let fields=ComponentFields::from_words(&[u32::from(walking),u32::from(speed_per_mille)]).expect("motion profile");
        self.set_optional_player_appearance(token,6,S::Nearby,Some(fields))
    }
    /// Nearby appearance timing on the simulation clock, also delivered to a late viewer.
    pub fn set_npc_appearance_window(&mut self,entity:EntityId,start_ms:u64,solid_ms:u64)->Result<bool,BattleError>{
        if solid_ms<=start_ms || !self.is_npc_appearance(entity){return Err(BattleError::Configuration);}
        let timing=record(K::Appearance,5,S::Nearby,&[start_ms as u32,(start_ms>>32) as u32,solid_ms as u32,(solid_ms>>32) as u32]);
        Ok(self.movement.world.set_component(entity,timing)?)
    }
    /// Application-assigned presentation key for the current actor lifetime.
    /// The nearby row binds an application event to the entity as seen by each viewer.
    pub fn set_actor_presentation_key(&mut self, token: ControlToken, value: u64) -> Result<bool, BattleError> {
        let entity = self.bound_entity(token)?;
        let row = record(K::Appearance, 3, S::Nearby, &[value as u32, (value >> 32) as u32]);
        Ok(self.movement.world.set_component(entity, row)?)
    }

    /// A transient map marker attached to a player. Its entity reference travels through
    /// the normal component stream and is translated for each viewer by the edge.
    pub fn set_player_map_marker(&mut self, token: ControlToken, fields: Option<ComponentFields>) -> Result<bool, BattleError> {
        self.set_display_channel(token,DisplayChannel::MapMarker,fields)
    }
    /// Publish or clear a display row. An absent row removes the previous value.
    pub fn set_display_channel(&mut self, token: ControlToken, channel: DisplayChannel,
        fields: Option<ComponentFields>) -> Result<bool, BattleError> {
        let scope = match channel {
            DisplayChannel::MapMarker => S::Map,
            _ => S::Nearby,
        };
        self.set_optional_player_appearance(token, channel as u32, scope, fields)
    }

    fn set_optional_player_appearance(&mut self, token: ControlToken, instance:u32, scope:S, fields: Option<ComponentFields>) -> Result<bool, BattleError> {
        let entity = self.bound_entity(token)?;
        if self.movement.world.ai_state(entity).is_ok() { return Err(BattleError::Configuration); }
        let key = ComponentKey { kind: K::Appearance, instance };
        Ok(match fields {
            Some(fields) => self.movement.world.set_component(entity, ComponentRecord { key, scope, fields })?,
            None => self.movement.world.remove_component(entity, key)?,
        })
    }

    /// Apply durably committed consumable health/resource restoration to a live actor.
    pub fn apply_committed_consumable(&mut self,token:ControlToken,restore_hp:u32,restore_mp:u32)->Result<(Option<infinite_core::HealthOutcome>,Option<infinite_core::ResourceOutcome>),BattleError>{
        let entity=self.bound_entity(token)?;
        let current=self.movement.world.health(entity).map_err(ImpactError::from)?;
        if current.is_depleted(){return Err(BattleError::Dead);}
        let hp_out=if restore_hp>0{
            let mut res=[Err(infinite_core::HealthError::Unconfigured)];
            let mut chg=[infinite_core::HealthChange{entity,before:current,after:current}];
            self.movement.world.apply_health_commands(&[infinite_core::HealthCommand::Heal{entity,amount:restore_hp}],&mut res,&mut chg).expect("one-item buffer");
            Some(res[0].map_err(RuntimeError::Health)?)
        }else{None};
        let mp_out=if restore_mp>0{Some(self.restore_resource(token,restore_mp)?)}else{None};
        Ok((hp_out,mp_out))
    }
    /// Trusted portal / cross-map return relocation on an authenticated token.
    /// Cancels active windups/targets and increments `motion_revision`.
    pub fn relocate(&mut self,token:ControlToken,position:GridPosition)->Result<u32,BattleError>{
        let _=self.bound_entity(token)?;
        let _=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,Tick(self.movement.tick().0*50))?;
        self.abort_charge_state(token.id);
        clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
        Ok(self.movement.relocate(token,position)?)
    }
    /// Atomically replace map-scoped committed ground-object projections on an anchor entity.
    pub fn replace_map_ground_projections(
        &mut self,
        anchor: EntityId,
        items: &[ComponentRecord],
        members: &[ComponentRecord],
    ) -> Result<(), BattleError> {
        self.movement.world.replace_component_kind(anchor, K::GroundItem, items)?;
        self.movement.world.replace_component_kind(anchor, K::GroundMembers, members)?;
        Ok(())
    }
    /// Trusted replaceable application display, always private to this owner.
    /// Schema/instance are application-defined; never an ordered reward journal
    /// or durable acknowledgement. This API cannot modify simulation values.
    pub fn set_application_projection(&mut self,entity:EntityId,instance:u32,fields:ComponentFields)->Result<bool,BattleError>{
        if self.movement.control_for(entity).is_none(){return Err(BattleError::Unknown);}
        if self.actions.bounded_admission(){
            let rows=self.movement.world.components(entity)?;
            let existing=rows.iter().any(|r|r.key.kind==K::Application&&r.key.instance==instance);
            if !existing&&rows.iter().filter(|r|r.key.kind==K::Application).count()>=Self::APPLICATION_PROJECTION_LIMIT{
                return Err(infinite_core::ComponentError::EntityLimit.into());
            }
        }
        Ok(self.movement.world.set_component(entity,ComponentRecord{key:ComponentKey{kind:K::Application,instance},scope:S::Owner,fields})?)
    }
    pub fn grant_skill(&mut self,token:ControlToken,skill:BattleSkill)->Result<(),BattleError>{
        self.install_skill(token, skill, false)
    }
    /// Replace a learned skill after a progression change. In-flight actions retain their snapshots.
    pub fn set_learned_skill(&mut self, token: ControlToken, skill: BattleSkill) -> Result<(), BattleError> {
        self.install_skill(token, skill, true)
    }
    fn install_skill(&mut self,token:ControlToken,skill:BattleSkill,replace:bool)->Result<(),BattleError>{
        let f=self.fighters.get(&token.id).ok_or(BattleError::Unknown)?;if f.token!=token{return Err(BattleError::Identity);}
        if let BattleSkill::Attack(s)=skill{if let Some(a)=s.area{a.validate().map_err(AttackActionError::from)?;}if s.physical.is_some_and(|p|p.ignore_defense_bps>10000){return Err(BattleError::Configuration);}}
        if let BattleSkill::Projectile{attack,flight}=skill{if !flight.valid()||attack.area.is_some()||attack.profile.range>infinite_core::MAX_SEGMENT_AXIS||attack.physical.is_some_and(|p|p.ignore_defense_bps>10000){return Err(BattleError::Configuration);}}
        let book = self.books.entry(token.id).or_default();
        if let Some(entry) = book.iter_mut().find(|entry| entry.id() == skill.id()) {
            if !replace { return Err(BattleError::Configuration); }
            if *entry == skill { return Ok(()); }
            *entry = skill;
            let fighter = self.fighters.get_mut(&token.id).unwrap();
            if fighter.selected_from_book && fighter.profile.skill == skill.id() {
                let binding = match skill {
                    BattleSkill::Attack(attack) => Some((attack,None)),
                    BattleSkill::Projectile{attack,flight} => Some((attack,Some(flight))),
                    _ => None,
                };
                if let Some((attack,flight)) = binding {
                    // Future admissions read this binding. Already admitted windups
                    // and projectiles own their original costs and damage snapshots.
                    fighter.profile=attack.profile;
                    fighter.skill=Some(attack);
                    fighter.area=attack.area;
                    self.actions.set_flight(token,flight);
                } else {
                    fighter.selected_from_book=false;
                }
            }
        } else {
            if book.len() == infinite_core::MAX_CADENCE_SKILLS { return Err(BattleError::Configuration); }
            book.push(skill);
        }
        self.component_dirty.insert(token.id);
        Ok(())
    }
    /// Scope is an explicit application disclosure choice, never a client field.
    pub fn enable_components(&mut self,token:ControlToken,effects:S)->Result<(),BattleError>{
        self.bound_entity(token)?;if !self.fighters.contains_key(&token.id){return Err(BattleError::Unknown);}if effects==S::Map{return Err(BattleError::Configuration);}self.component_scopes.insert(token.id,effects);Ok(())
    }
    pub(super) fn activate_skill<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,sequence:u64,id:u16,requested_target:Option<EntityId>,allow_auto_interrupt:bool,at:Tick,policy:&mut P)->Result<Option<AttackReceipt>,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==id)).copied().ok_or(BattleError::Configuration)?;
        let entity=self.fighters[&token.id].entity;
        if self.movement.world.health(entity).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::AttackerUnavailable.into());}
        match selected{
            BattleSkill::Attack(skill)|BattleSkill::Projectile{attack:skill,..}=>{
                let cancelled=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?;
                let owned=self.fighters[&token.id].target.is_some();if owned{self.movement.revoke(token)?;}
                clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
                if let BattleSkill::Projectile{flight,..}=selected{self.bind_projectile_skill(token,skill,flight)?;}else{self.bind_skill(token,skill)?;}
                let f=self.fighters.get_mut(&token.id).unwrap();f.selected_from_book=true;if owned{f.retired_sequence=f.last.map_or(0,|(_,r)|r.sequence);}Ok(cancelled)
            },
            BattleSkill::Treatment(skill)=>{
                if self.actions.pending_receipt(token).is_some()&&(!allow_auto_interrupt||!self.actions.pending_is_auto_attack(token)){return Err(AttackActionError::Busy.into());}
                if self.treatments.len()>=self.capacity{return Err(BattleError::TimelineFull);}
                let cancel_room=usize::from(allow_auto_interrupt&&self.actions.pending_is_auto_attack(token));
                let work=self.actions.check_step(&self.movement,&self.impacts,0,0,policy.may_reflect())?;self.timeline_room(self.capacity*3+work+cancel_room)?;self.resolve_attributes();self.drain_boundary_effects(at.0,policy)?;
                let quote=policy.treatment(&self.movement.world,infinite_core::ApplicationTreatmentRequest{source:entity,skill:id,at_ms:at.0,resource_cost:skill.resource_cost,requested_target}).map_err(|_|BattleError::PolicyDenied)?;
                let recipient=self.movement.control_for(quote.target).ok_or(BattleError::Unknown)?;
                let cast=infinite_core::ApplicationCastRequest{source:entity,target:quote.target,skill:id,sequence,accepted_ms:at.0};
                let cost=policy.cast_resource_cost(cast,skill.resource_cost);
                let spec=infinite_core::Treatment{source:entity,target:quote.target,amount:quote.amount,resource_cost:cost,shield:quote.shield};
                self.movement.world.check_treatment(spec)?;
                let will_cancel=allow_auto_interrupt&&self.actions.pending_is_auto_attack(token);
                let cancel_events=usize::from(will_cancel&&self.actions.pending_entity_windup(token).is_some_and(|(wt,_)|wt!=entity));
                // Preserve output already reserved by accepted effects/flights.
                self.control_timeline_room(1+cancel_events)?;
                let before=self.movement.world.health(quote.target).map_err(ImpactError::from)?;
                let amount=spec.amount.min(before.maximum.get()-before.current);
                let commit=infinite_core::TreatmentCommit{source:entity,target:quote.target,skill:id,command_sequence:sequence,at_ms:at.0,timeline_index:self.timeline.len()+cancel_events,amount,remaining:before.current+amount};
                if !policy.prepare_treatment_feedback(&self.movement.world,commit){return Err(BattleError::TimelineFull);}
                self.actions.check_instant(&self.movement,token,id,skill.timing_ms,0,allow_auto_interrupt)?;
                let cancelled=if will_cancel{cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?}else{None};
                // Resource/HP/shield are one preflighted transaction below;
                // cadence shares the existing action owner and charges no second cost.
                self.actions.accept_instant(&mut self.movement,token,id,skill.timing_ms,0)?;
                let outcome=self.movement.world.apply_treatment(spec).expect("exclusive treatment admission");
                policy.committed_treatment(&self.movement.world,commit);
                policy.cast_resource_committed(cast,skill.resource_cost,cost);
                self.treatments.push(crate::TimedTreatment{at_ms:at.0,command_sequence:sequence,source:entity,target:quote.target,skill:id,outcome});
                debug_assert_eq!(self.timeline.len(),commit.timeline_index);
                self.timeline.push(infinite_core::CombatFeedback{tick:at,attacker:entity,target:quote.target,kind:infinite_core::CombatFeedbackKind::Treatment{skill:id,amount:outcome.health.after.current-outcome.health.before.current,remaining:outcome.health.after.current}});
                self.component_dirty.insert(token.id);self.component_dirty.insert(recipient.id);Ok(cancelled)
            },
            BattleSkill::Shield(skill)=>{
                if self.actions.pending_receipt(token).is_some()&&(!allow_auto_interrupt||!self.actions.pending_is_auto_attack(token)){return Err(AttackActionError::Busy.into());}
                let cancel_room=usize::from(allow_auto_interrupt&&self.actions.pending_is_auto_attack(token));
                let work=self.actions.check_step(&self.movement,&self.impacts,0,0,policy.may_reflect())?;self.timeline_room(self.capacity*3+work+cancel_room)?;self.resolve_attributes();self.drain_boundary_effects(at.0,policy)?;
                let spec=infinite_core::ShieldSpec{source:entity,target:entity,duration:None,profile:skill.profile};
                self.movement.world.check_shield_refresh_milliseconds(spec,skill.duration_ms)?;
                if !matches!(skill.profile,infinite_core::ShieldProfile::Absorb{..}) && !skill.profile.accepts_resource(self.movement.world.resource(entity).map_err(AttackActionError::from)?.current.saturating_sub(skill.resource_cost)){return Err(infinite_core::ShieldError::InsufficientResource.into());}
                let will_cancel=allow_auto_interrupt&&self.actions.pending_is_auto_attack(token);
                if will_cancel{self.control_timeline_room(1)?;}
                self.actions.check_instant(&self.movement,token,id,skill.timing_ms,skill.resource_cost,allow_auto_interrupt)?;
                let cancelled=if will_cancel{cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?}else{None};
                self.actions.accept_instant(&mut self.movement,token,id,skill.timing_ms,skill.resource_cost)?;
                self.movement.world.grant_or_refresh_shield_milliseconds(spec,skill.duration_ms).expect("exclusive shield admission");
                self.component_dirty.insert(token.id);Ok(cancelled)
            },
            BattleSkill::Buff(skill)=>{
                if self.actions.pending_receipt(token).is_some()&&(!allow_auto_interrupt||!self.actions.pending_is_auto_attack(token)){return Err(AttackActionError::Busy.into());}
                let cancel_room=usize::from(allow_auto_interrupt&&self.actions.pending_is_auto_attack(token));
                let work=self.actions.check_step(&self.movement,&self.impacts,0,0,policy.may_reflect())?;self.timeline_room(self.capacity*3+work+cancel_room)?;self.resolve_attributes();self.drain_boundary_effects(at.0,policy)?;
                let spec=infinite_core::AttributeBuff{source:entity,target:entity,key:id,duration:std::num::NonZeroU16::new(1).unwrap(),modifiers:skill.modifiers};
                self.movement.world.use_millisecond_effects()?;self.movement.world.check_buff_milliseconds(spec,at.0,skill.duration_ms)?;
                let will_cancel=allow_auto_interrupt&&self.actions.pending_is_auto_attack(token);
                if will_cancel{self.control_timeline_room(1)?;}
                self.actions.check_instant(&self.movement,token,id,skill.timing_ms,skill.resource_cost,allow_auto_interrupt)?;
                let cancelled=if will_cancel{cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?}else{None};
                self.actions.accept_instant(&mut self.movement,token,id,skill.timing_ms,skill.resource_cost)?;
                self.movement.world.apply_long_buff_milliseconds(spec,at.0,skill.duration_ms).expect("exclusive buff admission preflight");self.resolve_attributes();
                self.component_dirty.insert(token.id);Ok(cancelled)
            }
        }
    }
    pub(super) fn mark_component_events(&mut self){
        for event in &self.timeline{for entity in [event.attacker,event.target]{if let Some(token)=self.movement.control_for(entity){self.component_dirty.insert(token.id);}}}
        for event in self.actions.effect_events(){if let Some(token)=self.movement.control_for(event.target){self.component_dirty.insert(token.id);}}
    }
    /// Call after sealing simulation, before capturing components. Absolute ms
    /// deadlines are stable between changes; countdowns are presentation-only.
    pub fn publish_components(&mut self)->Result<usize,BattleError>{
        self.mark_component_events();self.component_work.clear();self.component_work.extend(self.component_dirty.iter().copied());let mut changed=0;
        for &id in &self.component_work{let Some(&scope)=self.component_scopes.get(&id)else{continue;};
            let f=&self.fighters[&id];let entity=f.entity;
            if self.movement.world.components(entity)?.iter().any(|r|r.key.kind==K::Appearance && r.key.instance==6){
                let key=ComponentKey{kind:K::Appearance,instance:7};
                let updated=if let Some(c)=f.charge{
                    self.movement.world.set_component(entity,record(K::Appearance,7,S::Nearby,&[
                        u32::from(c.skill_id),c.started_ms as u32,(c.started_ms>>32) as u32,c.aim.x as u32,c.aim.y as u32]))?
                }else{self.movement.world.remove_component(entity,key)?};
                changed+=usize::from(updated);
            }
            if let Ok(resource)=self.movement.world.resource(entity){changed+=usize::from(self.movement.world.set_component(entity,record(K::Attributes,1,S::Owner,&[1,resource.current,resource.maximum]))?);}
            if self.movement.world.combat_attributes(entity).is_ok(){changed+=usize::from(self.movement.world.publish_attribute_component(entity)?);}
            if let Some(book)=self.books.get(&id){for &skill in book{
                let (kind,cost,timing,windup)=match skill{BattleSkill::Attack(s)=>(0,s.resource_cost,s.profile.timing_ms,s.profile.windup_ms),BattleSkill::Buff(s)=>(1,s.resource_cost,s.timing_ms,0),BattleSkill::Shield(s)=>(2,s.resource_cost,s.timing_ms,0),BattleSkill::Projectile{attack:s,..}=>(3,s.resource_cost,s.profile.timing_ms,s.profile.windup_ms),BattleSkill::Treatment(s)=>(4,s.resource_cost,s.timing_ms,0)};
                let (ready,recovery,pending)=self.actions.skill_deadlines(f.token,skill.id(),timing);let start=pending.map_or(0,|p|p.accepted_ms);let due=pending.map_or(0,|p|p.due_ms);
                changed+=usize::from(self.movement.world.set_component(entity,record(K::Skill,u32::from(skill.id()),S::Owner,&[1,u32::from(skill.id()),kind,u32::from((kind==0||kind==3)&&f.profile.skill==skill.id()),cost,timing.cooldown,windup,ready as u32,(ready>>32)as u32,recovery as u32,(recovery>>32)as u32,start as u32,(start>>32)as u32,due as u32,(due>>32)as u32,u32::from(pending.is_some())]))?);
            }}
            let shield=self.movement.world.shield(entity)?;
            let mut shield_buf=[record(K::Shield,0,scope,&[0]);1];
            let shield_slice:&[ComponentRecord]=if let Some(s)=shield{
                let (kind,a,b,c)=match s.profile{infinite_core::ShieldProfile::Absorb{capacity}=>(0,capacity.get(),0,0),
                    infinite_core::ShieldProfile::Mana{numerator,denominator,minimum_resource} |
                    infinite_core::ShieldProfile::SplitMana{numerator,denominator,minimum_resource}=>(1,u32::from(numerator.get()),u32::from(denominator.get()),minimum_resource.get())};
                let due=s.expires_at.map_or(0,|t|t.0);
                shield_buf[0]=record(K::Shield,0,scope,&[1,kind,a,b,c,due as u32,(due>>32)as u32,u32::from(s.expires_at.is_some()),
                    u32::from(s.prepaid_units),u32::from(s.source==entity),s.initial_capacity.map_or(0,|v|v.get())]);
                &shield_buf
            }else{
                &[]
            };
            changed+=usize::from(self.movement.world.replace_component_kind(entity,K::Shield,shield_slice)?);
            changed+=usize::from(self.movement.world.publish_effect_components(entity,scope)?);
        }self.component_dirty.clear();Ok(changed)
    }
}

