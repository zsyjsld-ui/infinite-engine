//! Trusted movement/target-intent owner. Transport maps authenticated commands
//! onto this API; profiles/factions/formulas are application-owned, never wire
//! fields. Area and single-target attacks share one action and lifetime owner.
use std::collections::BTreeMap;
use infinite_core::{CadenceGrace,EntityId,GridPosition,within_attack_range,Tick,
    CombatFeedback,CombatFeedbackKind,CombatEndReason,CombatFrame,WindupView};
use crate::{MovementRuntime,RuntimeError,ControlToken,Input,Admission,Phase,StepReport,
    AttackActions,AttackActionError,AttackAdmission,AttackReceipt,AttackResolution,
    TargetedAttack,ImpactLog,ImpactError,TimedImpact,MAX_FRAME_CUTS,AreaRule,AttackSkill};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum BattleInput{Move(Input),Attack(EntityId),CancelAttack,Skill(u16),CancelBuff(infinite_core::EffectId)}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ChargeStage{Start,Cancel,Fire}

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct ChargeTiming {
    pub release_windup_ms:u32,
    /// Permit preparation during an earlier attack's cooldown. Fire always checks cadence.
    pub check_cadence_on_fire_only:bool,
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ChargeRule{
    pub min_hold_ms:u32,
    pub full_charge_ms:std::num::NonZeroU32,
    pub max_hold_ms:std::num::NonZeroU32,
    pub move_speed_bps:u16,
    pub min_damage_bps:u16,
    pub max_damage_bps:u16,
    pub min_range_bps:u16,
    pub max_range_bps:u16,
}
impl Default for ChargeRule{
    fn default()->Self{
        Self{
            min_hold_ms:0,
            full_charge_ms:std::num::NonZeroU32::new(1000).unwrap(),
            max_hold_ms:std::num::NonZeroU32::new(3000).unwrap(),
            move_speed_bps:6000,
            min_damage_bps:10_000,
            max_damage_bps:20_000,
            min_range_bps:10_000,
            max_range_bps:15_000,
        }
    }
}
impl ChargeRule{
    pub fn valid(self)->bool{
        self.full_charge_ms<=self.max_hold_ms
            && self.min_hold_ms<=self.max_hold_ms.get()
            && self.move_speed_bps<=10_000
            && self.min_damage_bps>=1
            && self.max_damage_bps>=self.min_damage_bps
            && self.min_range_bps>=1
            && self.max_range_bps>=self.min_range_bps
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ChargeState{
    pub skill_id:u16,
    pub flags:u8,
    pub started_ms:u64,
    pub aim:GridPosition,
    pub rule:ChargeRule,
    pub release_windup_ms:u32,
    pub buffered_move:Option<Input>,
}

/// 40B `NB01` extended combat command supporting legacy `BattleInput` plus non-interrupting
/// interleaved casts (`CastEntity`, `CastPoint`, `CastDirection`) and 3-stage hunter `Charge`.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CastCommand{
    Legacy(BattleInput),
    /// Cast the currently bound normal attack once, without installing a chase target.
    AttackOnce{target:EntityId},
    AttackOnceWithFlags{target:EntityId,flags:u8},
    CastPoint{skill_id:u16,flags:u8,aim:GridPosition},
    CastDirection{skill_id:u16,flags:u8,dx:i16,dy:i16},
    CastEntity{skill_id:u16,flags:u8,target:EntityId},
    Charge{skill_id:u16,flags:u8,stage:ChargeStage,aim:GridPosition},
    Turn{dx:i16,dy:i16},
}
impl From<BattleInput> for CastCommand{
    fn from(v:BattleInput)->Self{Self::Legacy(v)}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct BattleReceipt{pub sequence:u64,pub duplicate:bool,pub cancelled_cast:Option<AttackReceipt>}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum BattlePhase{Idle,Chasing,WaitingRoute,Windup,Cooling,Unreachable,TargetLost,Cancelled,Dead,WaitingCapacity,CapacityExpired}
/// Bound unaccepted cast retries in simulation ticks. Waiting never pays cost
/// or starts cadence. The deadline survives temporary range/control changes.
#[derive(Clone,Copy,Debug)]
pub struct CastWaitPolicy{pub maximum_wait_ticks:u32,pub attempts_per_step:usize}
#[derive(Clone,Copy,Debug)]
pub struct BattleView{
    pub token:ControlToken,pub target:Option<EntityId>,pub phase:BattlePhase,
    pub received_sequence:u64,pub intent_sequence:u64,pub cast_command_sequence:u64,
    pub windup:Option<AttackReceipt>,
    /// Explicit intent supersession, not a movement execution acknowledgement.
    pub retired_sequence:u64,
}
#[derive(Clone,Copy,Debug)]
pub struct ChasePolicy{pub route_updates_per_step:usize,pub repath_ticks:u32,pub retarget_distance:u32}
impl Default for ChasePolicy{fn default()->Self{
    let existing=infinite_core::ChaseConfig::default();
    Self{route_updates_per_step:infinite_core::MAX_CHASE_REQUESTS_PER_TICK,repath_ticks:u32::from(existing.repath_ticks.get()),retarget_distance:existing.retarget_distance.get()}
}}
#[derive(Debug)]
pub enum BattleError{Controlled,Dead,PolicyDenied,Lifecycle(infinite_core::LifecycleError),Population(infinite_core::PopulationError),Ai(infinite_core::AiError),Configuration,Unknown,Identity,Sequence,TimelineFull,Runtime(RuntimeError),Action(AttackActionError),Impact(ImpactError),Effect(infinite_core::EffectError),Component(infinite_core::ComponentError),Shield(infinite_core::ShieldError)}
impl From<infinite_core::AiError> for BattleError{fn from(e:infinite_core::AiError)->Self{Self::Ai(e)}}
impl From<infinite_core::ShieldError> for BattleError{fn from(e:infinite_core::ShieldError)->Self{Self::Shield(e)}}
impl From<infinite_core::EffectError> for BattleError{fn from(e:infinite_core::EffectError)->Self{Self::Effect(e)}}
impl From<infinite_core::ComponentError> for BattleError{fn from(e:infinite_core::ComponentError)->Self{Self::Component(e)}}
impl From<RuntimeError> for BattleError{fn from(e:RuntimeError)->Self{Self::Runtime(e)}}
impl From<infinite_core::WorldError> for BattleError{fn from(e:infinite_core::WorldError)->Self{Self::Runtime(e.into())}}
impl From<AttackActionError> for BattleError{fn from(e:AttackActionError)->Self{Self::Action(e)}}
impl From<ImpactError> for BattleError{fn from(e:ImpactError)->Self{Self::Impact(e)}}
impl From<infinite_core::TreatmentError> for BattleError{fn from(e:infinite_core::TreatmentError)->Self{match e{infinite_core::TreatmentError::Health(e)=>ImpactError::from(e).into(),infinite_core::TreatmentError::Resource(e)=>AttackActionError::from(e).into(),infinite_core::TreatmentError::Shield(e)=>e.into()}}}
#[derive(Clone,Copy)]
enum CommandDenial{Controlled,Dead,PolicyDenied}
impl CommandDenial{fn error(self)->BattleError{match self{Self::Controlled=>BattleError::Controlled,Self::Dead=>BattleError::Dead,Self::PolicyDenied=>BattleError::PolicyDenied}}}
#[path = "offline.rs"]
mod offline;

/// Room-local reconnect state after a player releases their live entity slot.
pub struct OfflinePlayer {
    pub position: GridPosition,
    pub health: infinite_core::HealthState,
    resource: Option<infinite_core::ResourceState>,
    cadence: infinite_core::ActionCadence,
    skills: Vec<crate::BattleSkill>,
    status_rules: Box<[(u16, infinite_core::HitStatus)]>,
    control_rules: Box<[(u16, crate::HitControl)]>,
    charge_rules: Box<[(u16, (ChargeRule, ChargeTiming))]>,
    flight_rule: Option<crate::ProjectileRule>,
    active_skill: Option<AttackSkill>,
    active_area: Option<AreaRule>,
    attributes: Option<(infinite_core::CombatAttributes, infinite_core::AttributeModifiers)>,
    component_scope: Option<infinite_core::ComponentScope>,
    shield_break_survival_floor: infinite_core::ShieldBreakFloor,
    debuff_duration_bps: u16,
}
impl OfflinePlayer {
    /// The old clock affects restart only up to the last cadence deadline.
    /// After that, an unchanged image can safely reuse its committed origin.
    pub fn recovery_clock_ms(&self, clock_ms: u64) -> u64 {
        let latest = self.cadence.cooldowns().iter().chain(self.cadence.recoveries())
            .fold(self.cadence.last_accepted().0, |last, row| last.max(row.ready.0));
        clock_ms.min(latest)
    }

    /// Includes the inline value and variable-sized skill/cooldown payloads.
    pub fn retained_bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};
        size_of::<Self>()
            + self.skills.capacity() * size_of::<crate::BattleSkill>()
            + size_of_val(&*self.status_rules)
            + size_of_val(&*self.control_rules)
            + size_of_val(&*self.charge_rules)
            + size_of_val(self.cadence.cooldowns()) + size_of_val(self.cadence.recoveries())
            + size_of_val(self.cadence.original_deadlines())
    }
}

struct Fighter{
    token:ControlToken,entity:EntityId,profile:TargetedAttack,target:Option<EntityId>,phase:BattlePhase,
    last:Option<(CastCommand,BattleReceipt)>,denial:Option<CommandDenial>,intent_sequence:u64,cast_sequence:u64,cast_command:u64,
    reaction_ready:u64,listed:bool,route:Option<(GridPosition,u32,u64)>,route_request:Option<(GridPosition,u32)>,
    retired_sequence:u64,area:Option<AreaRule>,skill:Option<AttackSkill>,capacity_wait_since:Option<u64>,
    charge:Option<ChargeState>,buffered_move:Option<(u64,Input)>,
    selected_from_book: bool,
    allow_depleted_movement: bool,
}
type TargetKey=(u32,u32);
fn key(e:EntityId)->TargetKey{(e.index,e.generation)}
fn clear_target(fighters:&mut BTreeMap<u64,Fighter>,followers:&mut BTreeMap<TargetKey,Vec<u64>>,id:u64,phase:BattlePhase){
    let Some(f)=fighters.get_mut(&id)else{return;};
    if matches!(phase,BattlePhase::Dead|BattlePhase::TargetLost|BattlePhase::CapacityExpired){f.retired_sequence=f.last.map_or(0,|(_,r)|r.sequence);}
    if let Some(target)=f.target.take(){let k=key(target);if let Some(list)=followers.get_mut(&k){list.retain(|&other|other!=id);if list.is_empty(){followers.remove(&k);}}}
    // Cancelling intent during teardown or a stop must preserve death
    // until the fighter is revived.
    if phase != BattlePhase::Cancelled || f.phase != BattlePhase::Dead {
        f.phase = phase;
    }
    f.route=None;f.route_request=None;f.capacity_wait_since=None;
}
fn cancel_action(actions:&mut AttackActions,fighters:&BTreeMap<u64,Fighter>,events:&mut Vec<CombatFeedback>,token:ControlToken,at:Tick)->Result<Option<AttackReceipt>,AttackActionError>{
    let cancelled=actions.cancel_with_aim(token)?;
    if let Some((r,crate::attack_actions::CastAim::Entity(target)))=cancelled{
        let f=&fighters[&token.id];
        if target!=f.entity{
            events.push(CombatFeedback{tick:at,attacker:f.entity,target,kind:CombatFeedbackKind::WindupCancelled{started_at:Tick(r.accepted_ms)}});
        }
    }
    Ok(cancelled.map(|(r,_)|r))
}
pub struct BattleRuntime{
    player_controller_ids: std::collections::BTreeSet<u64>,
    treatments:Vec<crate::TimedTreatment>,
    life:Option<npc_lifecycle::NpcLifecycle>,
    appearances:BTreeMap<u64,npc_lifecycle::NpcAppearance>,
    pending_appearances:BTreeMap<u64,npc_lifecycle::PendingAppearance>,appearance_serial:u64,
    autonomy:Option<autonomy::Autonomy>,
    movement:MovementRuntime,actions:AttackActions,impacts:ImpactLog,
    fighters:BTreeMap<u64,Fighter>,active:Vec<u64>,followers:BTreeMap<TargetKey,Vec<u64>>,
    policy:ChasePolicy,capacity:usize,route_cursor:usize,cast_wait_policy:Option<CastWaitPolicy>,cast_cursor:usize,
    timeline:Vec<CombatFeedback>,windups:Vec<(EntityId,WindupView)>,timeline_capacity:usize,
    attribute_scratch:Vec<infinite_core::AttributeChange>,shield_expired:Vec<infinite_core::ShieldExpired>,
    books:BTreeMap<u64,Vec<crate::BattleSkill>>,charge_rules:BTreeMap<(u64,u16),(ChargeRule,ChargeTiming)>,component_scopes:BTreeMap<u64,infinite_core::ComponentScope>,component_dirty:std::collections::BTreeSet<u64>,component_work:Vec<u64>,
}
impl BattleRuntime{
    pub fn new(movement:MovementRuntime,capacity:usize,grace:CadenceGrace,policy:ChasePolicy)->Result<Self,BattleError>{
        Self::with_hit_capacity(movement,capacity,grace,policy,capacity)
    }
    /// Reserve maximum per-interval hit fan-out separately from actor capacity.
    pub fn with_hit_capacity(movement:MovementRuntime,capacity:usize,grace:CadenceGrace,policy:ChasePolicy,hit_capacity:usize)->Result<Self,BattleError>{
        Self::build(movement, capacity, grace, policy, hit_capacity, true)
    }

    /// Keep the same logical admission limits but allocate event and work vectors
    /// on first use. Intended for maps that can remain dormant for long periods.
    pub fn with_deferred_buffers(movement: MovementRuntime, capacity: usize, grace: CadenceGrace,
        policy: ChasePolicy, hit_capacity: usize) -> Result<Self, BattleError> {
        Self::build(movement, capacity, grace, policy, hit_capacity, false)
    }

    fn build(mut movement: MovementRuntime, capacity: usize, grace: CadenceGrace,
        policy: ChasePolicy, hit_capacity: usize, reserve: bool) -> Result<Self, BattleError> {
        if capacity==0||capacity>usize::from(MAX_FRAME_CUTS)||policy.route_updates_per_step==0||policy.route_updates_per_step>capacity||policy.repath_ticks==0{return Err(BattleError::Configuration);}
        movement.world.use_millisecond_shields(movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?)?;
        movement.world.use_millisecond_effects()?;
        let actions=AttackActions::build(capacity,grace,hit_capacity,reserve)?;
        let impacts=ImpactLog::build(hit_capacity,reserve)?;
        // Every retained timeline must remain capturable. Reaction fan-out
        // cannot create more history than the downstream frame accepts.
        let timeline_capacity=(capacity*5+hit_capacity*3+infinite_core::MAX_EFFECT_WORK).min(infinite_core::MAX_PENDING_COMBAT_EVENTS);
        let initial = if reserve { capacity } else { 0 };
        Ok(Self{player_controller_ids: Default::default(),treatments:Vec::with_capacity(initial),life:None,appearances:BTreeMap::new(),pending_appearances:BTreeMap::new(),appearance_serial:0,autonomy:None,movement,actions,impacts,fighters:BTreeMap::new(),active:Vec::with_capacity(initial),followers:BTreeMap::new(),policy,capacity,route_cursor:0,cast_wait_policy:None,cast_cursor:0,timeline:Vec::with_capacity(if reserve { timeline_capacity } else { 0 }),windups:Vec::with_capacity(initial),timeline_capacity,attribute_scratch:Vec::new(),shield_expired:Vec::new(),books:BTreeMap::new(),charge_rules:BTreeMap::new(),component_scopes:BTreeMap::new(),component_dirty:std::collections::BTreeSet::new(),component_work:Vec::new()})
    }
    /// Retained payload of the major battle buffers, excluding map geometry,
    /// allocator metadata and the host application's private state.
    pub fn retained_battle_bytes(&self) -> usize {
        use std::mem::size_of;
        self.timeline.capacity() * size_of::<CombatFeedback>()
            + self.windups.capacity() * size_of::<(EntityId, WindupView)>()
            + self.active.capacity() * size_of::<u64>()
            + self.attribute_scratch.capacity() * size_of::<infinite_core::AttributeChange>()
            + self.shield_expired.capacity() * size_of::<infinite_core::ShieldExpired>()
            + self.component_work.capacity() * size_of::<u64>()
            + self.player_controller_ids.len() * size_of::<u64>()
            + self.actions.retained_work_bytes()
            + self.actions.queue_capacity_bytes()
            + self.actions.area_capacity_bytes()
            + self.impacts.retained_payload_bytes()
            + self.treatment_retained_payload_bytes()
            + self.projectile_retained_bytes()
            + self.control_retained_payload_bytes()
            + self.npc_retained_payload_bytes()
            + self.autonomy_retained_payload_bytes()
                .saturating_sub(self.movement.world.ai_column_capacity_bytes())
            + self.movement.control_binding_capacity_bytes()
            + self.movement.world.domain_entity_column_capacity_bytes()
    }

    pub fn movement(&self)->&MovementRuntime{&self.movement}
    /// Measured by the transport from a newly acknowledged server state.
    pub fn observe_owner_rtt(&mut self, token: ControlToken, rtt_ms: u64) -> bool {
        self.movement.observe_owner_rtt(token, rtt_ms)
    }
    pub fn set_catchup_enabled(&mut self, enabled: bool) {
        self.movement.set_catchup_enabled(enabled);
    }
    pub fn catchup_enabled(&self) -> bool {
        self.movement.catchup_enabled()
    }
    pub fn controller_lag_penalized(&self, id: u64) -> bool {
        self.movement.controller_lag_penalized(id)
    }
    fn is_human_player_controller(&self, controller_id: u64) -> bool {
        if !self.player_controller_ids.is_empty() {
            self.player_controller_ids.contains(&controller_id)
        } else {
            !self.is_autonomous(controller_id)
        }
    }
    fn is_pvp_combat_context(&self, caller_id: u64, caller_entity: EntityId, target_opt: Option<EntityId>) -> bool {
        if let Some(target) = target_opt {
            if target != caller_entity {
                if let Some(t_tok) = self.movement.control_for(target) {
                    return self.is_human_player_controller(t_tok.id);
                }
            }
            return false;
        }
        let Ok(caller_pos) = self.movement.world.position(caller_entity) else {
            return false;
        };
        self.fighters.iter().any(|(&other_id, other_f)| {
            other_id != caller_id
                && self.is_human_player_controller(other_id)
                && self.movement.world.health(other_f.entity).is_ok_and(|h| !h.is_depleted())
                && self
                    .movement
                    .world
                    .position(other_f.entity)
                    .is_ok_and(|pos| within_attack_range(caller_pos, pos, 6_400))
        })
    }
    pub fn reduce_skill_cooldowns(&mut self,token:ControlToken,limits:impl FnMut(u16,u32,u64)->Option<(u64,u32)>)->Result<(),BattleError>{
        let now=Tick(self.movement.tick().0.saturating_mul(50));
        self.actions.player_cadence(token)?.reduce_pending(now,limits);
        self.component_dirty.insert(token.id);
        Ok(())
    }
    pub fn collision_geometry_epoch(&self) -> u64 {
        self.movement.collision_geometry_epoch()
    }
    pub fn register_shared_goal(&mut self, goal: GridPosition) -> Result<bool, BattleError> {
        Ok(self.movement.register_shared_goal(goal)?)
    }
    pub fn unregister_shared_goal(&mut self, goal: GridPosition) -> bool {
        self.movement.unregister_shared_goal(goal)
    }
    pub fn clear_shared_goals(&mut self) {
        self.movement.clear_shared_goals();
    }
    #[inline]
    pub fn drain_sawtooth_penalties(&mut self) -> Vec<crate::ControllerId> {
        self.movement.drain_sawtooth_penalties()
    }
    pub fn mutate_dynamic_obstacles_batch(
        &mut self,
        cells: &[(u32, u32)],
        blocked: bool,
        origins: &[(u32, u32)],
        goals: &[(u32, u32)],
        max_visited_cells: usize,
        replan_all_on_open: bool,
    ) -> Result<
        infinite_core::DynamicObstacleMutationReport,
        infinite_core::DynamicWorldObstacleError,
    > {
        self.mutate_dynamic_obstacles_with_paths(cells, blocked, infinite_core::ObstaclePaths::AnyGoal { origins, goals },
            max_visited_cells, replan_all_on_open)
    }

    pub fn mutate_dynamic_obstacles_with_paths(
        &mut self,
        cells: &[(u32, u32)],
        blocked: bool,
        paths: infinite_core::ObstaclePaths<'_>,
        max_visited_cells: usize,
        replan_all_on_open: bool,
    ) -> Result<
        infinite_core::DynamicObstacleMutationReport,
        infinite_core::DynamicWorldObstacleError,
    > {
        self.movement.mutate_dynamic_obstacles_with_paths(
            cells,
            blocked,
            paths,
            max_visited_cells,
            replan_all_on_open,
        )
    }
    pub fn mutate_dynamic_obstacle(
        &mut self,
        cell_x: u32,
        cell_y: u32,
        blocked: bool,
        origins: &[(u32, u32)],
        goals: &[(u32, u32)],
        max_visited_cells: usize,
        replan_all_on_open: bool,
    ) -> Result<
        infinite_core::DynamicObstacleMutationReport,
        infinite_core::DynamicWorldObstacleError,
    > {
        self.movement.mutate_dynamic_obstacle(
            cell_x,
            cell_y,
            blocked,
            origins,
            goals,
            max_visited_cells,
            replan_all_on_open,
        )
    }
    /// Opt in to effect work/target-slot admission. Complete host overload
    /// protection additionally requires the hit/query/output admission gates.
    pub fn configure_effect_work_limit(&mut self,limit:std::num::NonZeroU32)->Result<(),BattleError>{
        self.check_projection_admission()?;
        self.actions.configure_effect_work_limit(&mut self.movement,limit)?;
        if self.cast_wait_policy.is_none(){self.cast_wait_policy=Some(CastWaitPolicy{maximum_wait_ticks:100,attempts_per_step:self.capacity});}Ok(())
    }
    pub fn configure_cast_wait_policy(&mut self,policy:CastWaitPolicy)->Result<(),BattleError>{
        if policy.maximum_wait_ticks==0||policy.attempts_per_step==0||policy.attempts_per_step>self.capacity||self.fighters.values().any(|f|f.capacity_wait_since.is_some()){return Err(BattleError::Configuration);}
        self.cast_wait_policy=Some(policy);Ok(())
    }
    /// Immediate application setup under exclusive runtime ownership. The
    /// quote cannot be retained across commands or used for deferred effects.
    pub fn check_effect_work_capacity(&mut self,amount:std::num::NonZeroU32)->Result<(),BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        if self.actions.bounded_admission(){self.movement.world.check_effect_work_capacity(amount)?;}
        Ok(())
    }
    pub fn impacts(&self)->&[TimedImpact]{self.impacts.events()}
    /// Bounded treatment outcomes, drained at the same boundary as combat
    /// feedback. Transport must explicitly encode these before clearing them.
    pub fn treatment_feedback(&self)->&[crate::TimedTreatment]{&self.treatments}
    pub fn treatment_retained_payload_bytes(&self)->usize{self.treatments.capacity()*std::mem::size_of::<crate::TimedTreatment>()}
    pub fn resolutions(&self)->&[AttackResolution]{self.actions.resolutions()}
    /// The caller must capture outputs before reusing these bounded journals.
    pub fn clear_feedback(&mut self){self.treatments.clear();if let Some(life)=&mut self.life{life.events.clear();}if let Some(ai)=&mut self.autonomy{ai.threat_rejections.clear();}self.mark_component_events();self.impacts.clear();self.actions.clear_resolutions();self.timeline.clear();}
    /// IC v6 milliseconds, ordered by authoritative execution, including
    /// automatic death cancellation. Capture before clearing the journal.
    pub fn timeline(&self)->&[CombatFeedback]{&self.timeline}
    /// Maximum retained reliable feedback between captures. A subscription
    /// must fit at least this whole batch before accepting its first event.
    pub fn feedback_capacity(&self)->usize{self.timeline_capacity}
    pub fn capture_combat(&mut self,frame:&mut CombatFrame)->Result<(),infinite_core::SyncError>{
        self.windups.clear();
        for &id in &self.active{
            let f=&self.fighters[&id];
            if let Some((target,r))=self.actions.pending_entity_windup(f.token){
                if target!=f.entity&&self.movement.world().position(target).is_ok(){
                    self.windups.push((f.entity,WindupView{target,started_at:Tick(r.accepted_ms),hit_at:Tick(r.due_ms)}));
                }
            }
        }
        self.windups.sort_unstable_by_key(|&(entity,_)|key(entity));
        frame.capture_milliseconds(self.movement.world(),&self.windups,&self.timeline)?;
        if !self.windups.is_empty() {
            frame.classify_basic_windups(|id| self.movement.control_for(id)
                .is_some_and(|token|self.actions.basic_windup(token)));
        }
        Ok(())
    }
    fn timeline_room(&self,count:usize)->Result<(),BattleError>{if self.timeline.len()+count>self.timeline_capacity{Err(BattleError::TimelineFull)}else{Ok(())}}
    /// Trusted application configuration; pending casts retain their admitted rule.
    pub fn set_area_rule(&mut self,token:ControlToken,rule:Option<AreaRule>)->Result<(),BattleError>{
        if let Some(rule)=rule{rule.validate().map_err(AttackActionError::from)?;}
        let f=self.fighters.get_mut(&token.id).ok_or(BattleError::Unknown)?;
        if f.token!=token{return Err(BattleError::Identity);}f.area=rule;Ok(())
    }
    pub fn set_area_target(&mut self,entity:EntityId,mask:u32,order:u64)->Result<(),BattleError>{
        self.actions.set_area_target(&mut self.movement,entity,mask,order)?;Ok(())
    }
    pub fn set_area_targets(&mut self,targets:&[(EntityId,u32,u64)])->Result<(),BattleError>{
        self.actions.set_area_targets(&mut self.movement,targets)?;Ok(())
    }
    /// Application selects a trusted attack skill; it uses the existing attack
    /// intent/auto-repeat policy, not a second cast queue or cooldown ledger.
    pub fn bind_skill(&mut self,token:ControlToken,skill:AttackSkill)->Result<(),BattleError>{
        self.component_dirty.insert(token.id);
        if let Some(rule)=skill.area{rule.validate().map_err(AttackActionError::from)?;}
        if skill.physical.is_some_and(|p|p.ignore_defense_bps>10000){return Err(ImpactError::Attribute(infinite_core::AttributeError::InvalidIgnoreRate).into());}
        self.actions.set_flight(token,None);self.bind(token,skill.profile)?;let f=self.fighters.get_mut(&token.id).unwrap();f.skill=Some(skill);f.area=skill.area;Ok(())
    }
    pub fn bind_projectile_skill(&mut self,token:ControlToken,attack:AttackSkill,flight:crate::ProjectileRule)->Result<(),BattleError>{
        if !flight.valid()||attack.area.is_some()||attack.profile.range>infinite_core::MAX_SEGMENT_AXIS{return Err(BattleError::Configuration);}
        self.bind_skill(token,attack)?;self.actions.set_flight(token,Some(flight));Ok(())
    }
    /// Trusted application grant, using the same clock and damage owner.
    pub fn grant_shield(&mut self,token:ControlToken,profile:infinite_core::ShieldProfile,duration:Option<std::num::NonZeroU32>)->Result<infinite_core::ShieldState,BattleError>{let entity=self.bound_entity(token)?;Ok(self.movement.world.grant_shield_milliseconds(infinite_core::ShieldSpec{source:entity,target:entity,duration:None,profile},duration)?)}
    pub fn grant_or_refresh_shield(&mut self,token:ControlToken,profile:infinite_core::ShieldProfile,duration:Option<std::num::NonZeroU32>)->Result<infinite_core::ShieldState,BattleError>{let entity=self.bound_entity(token)?;Ok(self.movement.world.grant_or_refresh_shield_milliseconds(infinite_core::ShieldSpec{source:entity,target:entity,duration:None,profile},duration)?)}
    pub fn set_shield_break_survival_floor(&mut self,token:ControlToken,survive_at_one_hp:bool)->Result<(),BattleError>{let entity=self.bound_entity(token)?;Ok(self.movement.world.set_shield_break_survival_floor(entity,survive_at_one_hp)?)}
    pub fn set_shield_break_floor_mode(&mut self,token:ControlToken,mode:infinite_core::ShieldBreakFloor)->Result<(),BattleError>{let entity=self.bound_entity(token)?;Ok(self.movement.world.set_shield_break_floor_mode(entity,mode)?)}
    pub fn active_projectiles(&self)->usize{self.actions.flights.len()}
    pub fn projectile_retained_bytes(&self)->usize{self.actions.flights.retained_bytes()}
    fn bound_entity(&mut self,token:ControlToken)->Result<EntityId,BattleError>{let view=self.movement.view(token.id)?;if view.epoch!=token.epoch{return Err(BattleError::Identity);}self.component_dirty.insert(token.id);Ok(view.entity)}
    pub fn configure_attributes(&mut self,token:ControlToken,base:infinite_core::CombatAttributes)->Result<(),BattleError>{let entity=self.bound_entity(token)?;self.movement.world.configure_attributes(entity,base).map_err(ImpactError::from)?;Ok(())}
    pub fn set_base_attributes(&mut self,token:ControlToken,base:infinite_core::CombatAttributes)->Result<(),BattleError>{let entity=self.bound_entity(token)?;self.movement.world.set_base_attributes(entity,base).map_err(ImpactError::from)?;Ok(())}
    pub fn set_attribute_modifiers(&mut self,token:ControlToken,modifiers:infinite_core::AttributeModifiers)->Result<(),BattleError>{let entity=self.bound_entity(token)?;self.movement.world.set_attribute_modifiers(entity,modifiers).map_err(ImpactError::from)?;Ok(())}
    pub fn resolve_attributes(&mut self)->infinite_core::AttributeReport{let report=self.movement.world.resolve_attributes(&mut self.attribute_scratch);for change in &self.attribute_scratch{if let Some(token)=self.movement.control_for(change.entity){self.component_dirty.insert(token.id);}}report}
    pub fn configure_resource(&mut self,token:ControlToken,current:u32,maximum:u32)->Result<(),BattleError>{let entity=self.bound_entity(token)?;self.movement.world.configure_resource(entity,current,maximum).map_err(AttackActionError::from)?;Ok(())}
    pub fn restore_resource(&mut self,token:ControlToken,amount:u32)->Result<infinite_core::ResourceOutcome,BattleError>{let entity=self.bound_entity(token)?;Ok(self.movement.world.apply_resource(entity,infinite_core::ResourceCommand::Restore(amount)).map_err(AttackActionError::from)?)}
    /// Debit an application-owned upkeep cost and publish the resulting owner resource component.
    pub fn spend_resource(&mut self, token: ControlToken, amount: u32) -> Result<infinite_core::ResourceOutcome, BattleError> {
        let entity = self.bound_entity(token)?;
        let outcome = self.movement.world.apply_resource(entity, infinite_core::ResourceCommand::Spend(amount))
            .map_err(AttackActionError::from)?;
        self.component_dirty.insert(token.id);
        Ok(outcome)
    }
    /// Install a living actor's trusted values on arrival after its current attributes are resolved.
    pub fn restore_travel_vitals(&mut self, token: ControlToken, hp: std::num::NonZeroU32, mp: u32) -> Result<(), BattleError> {
        let entity = self.bound_entity(token)?;
        let health = self.movement.world.health(entity).map_err(RuntimeError::Health)?;
        let resource = self.movement.world.resource(entity).map_err(AttackActionError::from)?;
        let current = hp.min(health.maximum);
        if health.is_depleted() {
            self.revive(token, current)?;
        } else {
            self.restore_existing_health(entity, health, current.get())?;
        }
        let mana = mp.min(resource.maximum);
        let command = if mana >= resource.current {
            infinite_core::ResourceCommand::Restore(mana - resource.current)
        } else {
            infinite_core::ResourceCommand::Spend(resource.current - mana)
        };
        self.movement.world.apply_resource(entity, command).map_err(AttackActionError::from)?;
        Ok(())
    }
    fn restore_existing_health(&mut self, entity: EntityId, before: infinite_core::HealthState, current: u32) -> Result<(), BattleError> {
        if before.current == current { return Ok(()); }
        let command = if current > before.current {
            infinite_core::HealthCommand::Heal { entity, amount: current - before.current }
        } else {
            infinite_core::HealthCommand::Damage { entity, amount: before.current - current }
        };
        // Apply the numeric state without a combat impact, shield consumption or kill attribution.
        let mut outcome = [Err(infinite_core::HealthError::Unconfigured)];
        let mut change = [infinite_core::HealthChange { entity, before, after: before }];
        self.movement.world.apply_health_commands(&[command], &mut outcome, &mut change)
            .expect("one result and change slot for one command");
        outcome[0].map_err(RuntimeError::Health)?;
        Ok(())
    }
    /// Effect durations/delays/intervals are milliseconds in this owner. Only
    /// trusted application code applies effects; network commands carry no stats.
    pub fn apply_periodic(&mut self,spec:infinite_core::PeriodicEffect)->Result<infinite_core::EffectApplication,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        self.check_effect_entities(spec.source,spec.target)?;self.movement.world.use_millisecond_effects()?;
        let now=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        Ok(self.movement.world.apply_periodic_milliseconds(spec,now)?)
    }
    pub fn apply_buff(&mut self,spec:infinite_core::AttributeBuff)->Result<infinite_core::EffectApplication,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        self.check_effect_entities(spec.source,spec.target)?;self.movement.world.use_millisecond_effects()?;
        let now=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        Ok(self.movement.world.apply_buff_milliseconds(spec,now)?)
    }
    fn check_effect_entities(&mut self,source:EntityId,target:EntityId)->Result<(),BattleError>{
        if self.movement.control_for(source).is_none()||self.movement.control_for(target).is_none(){return Err(ImpactError::TargetUnavailable.into());}self.component_dirty.insert(self.movement.control_for(target).unwrap().id);Ok(())
    }
    pub fn cancel_effect(&mut self,id:infinite_core::EffectId)->Result<infinite_core::EffectEvent,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        self.actions.check_effect_room(1)?;let now=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        let was_control=matches!(self.movement.world.effect_state(id)?.kind,infinite_core::EffectStateKind::Control{..});
        if was_control{self.control_timeline_room(1)?;}
        let event=self.movement.world.cancel_effect_milliseconds(id,now)?;
        control::record_end(&mut self.timeline,&event);
        if was_control{control::sync_speed(&mut self.movement,event.target,now);if self.movement.world.ai_state(event.target).is_ok(){let until=self.movement.world.control_state_milliseconds(event.target,now)?.hard_until.map_or(self.movement.tick(),|t|Tick(t.0.div_ceil(50)));self.movement.world.set_ai_control_until(event.target,until)?;}}
        if let Some(token)=self.movement.control_for(event.target){self.component_dirty.insert(token.id);}self.actions.record_effect(event);self.resolve_attributes();Ok(event)
    }
    pub fn effect_events(&self)->&[infinite_core::EffectEvent]{self.actions.effect_events()}
    /// Refresh the base values on a renewed admission while preserving control effects and equipped skills.
    pub fn update_base_movement_and_damage(&mut self, token: ControlToken, speed: u16, damage: std::num::NonZeroU32) -> Result<(), BattleError> {
        self.bound_entity(token)?;
        self.movement.actors.get_mut(&token.id).ok_or(BattleError::Unknown)?.speed = speed;
        self.fighters.get_mut(&token.id).ok_or(BattleError::Unknown)?.profile.damage = damage;
        Ok(())
    }

    pub fn bind(&mut self,token:ControlToken,profile:TargetedAttack)->Result<(),BattleError>{
        let view=self.movement.view(token.id)?;if view.epoch!=token.epoch{return Err(BattleError::Identity);}
        let health = self.movement.world().health(view.entity).map_err(ImpactError::from)?;
        let phase = if health.is_depleted() { BattlePhase::Dead } else { BattlePhase::Idle };
        if let Some(f)=self.fighters.get_mut(&token.id){if f.token!=token||f.entity!=view.entity{return Err(BattleError::Identity);}f.profile=profile;f.skill=None;f.selected_from_book=false;return Ok(());}
        if self.appearances.contains_key(&token.id)||self.pending_appearances.contains_key(&token.id)||self.fighters.len()+self.appearances.len()+self.pending_appearances.len()>=self.capacity{return Err(BattleError::Configuration);}
        self.actions.bind(&self.movement,token)?;
        self.fighters.insert(token.id,Fighter{token,entity:view.entity,profile,target:None,phase,last:None,denial:None,intent_sequence:0,cast_sequence:0,cast_command:0,reaction_ready:0,listed:false,route:None,route_request:None,retired_sequence:0,area:None,skill:None,selected_from_book:false,capacity_wait_since:None,charge:None,buffered_move:None,allow_depleted_movement:false});Ok(())
    }
    pub fn charge_state(&self,id:u64)->Result<Option<ChargeState>,BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        Ok(f.charge)
    }
    pub fn actor_facing(&self,id:u64)->Result<(i16,i16),BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        Ok(self.movement.world.entity_facing(f.entity)?)
    }
    pub fn actor_facing_octant(&self,id:u64)->Result<u8,BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        Ok(self.movement.world.entity_facing_octant(f.entity)?)
    }
    /// Authoritative facing write that enforces active hard-control locks (`Petrify`, `Freeze`, `Stun`, `Paralysis`).
    pub fn set_actor_facing(&mut self,token:ControlToken,dx:i16,dy:i16)->Result<bool,BattleError>{
        let entity=self.bound_entity(token)?;
        let at_ms=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        if self.movement.world.health(entity).map_err(ImpactError::from)?.is_depleted(){
            return Err(BattleError::Dead);
        }
        if self.movement.world.control_state_milliseconds(entity,at_ms)?.hard_until.is_some(){
            return Err(BattleError::Controlled);
        }
        Ok(self.movement.world.set_entity_facing_from_delta(entity,i32::from(dx),i32::from(dy))?)
    }
    pub fn active_hard_control(&self,id:u64)->Result<Option<(infinite_core::ControlKind,Tick)>,BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        let at_ms=self.movement.tick().0.checked_mul(50).ok_or(BattleError::Configuration)?;
        Ok(self.movement.world.active_hard_control_milliseconds(f.entity,at_ms)?)
    }
    pub fn set_debuff_duration_bps(&mut self,token:ControlToken,bps:u16)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;
        Ok(self.movement.world.set_debuff_duration_bps(entity,bps)?)
    }
    pub fn debuff_duration_bps(&self,id:u64)->Result<u16,BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        Ok(self.movement.world.debuff_duration_bps(f.entity)?)
    }
    fn face_entity_towards_point(&mut self,entity:EntityId,to:GridPosition){
        if let Ok(from)=self.movement.world.position(entity){
            let dx=to.x.saturating_sub(from.x);
            let dy=to.y.saturating_sub(from.y);
            if dx!=0||dy!=0{
                let _=self.movement.world.set_entity_facing_from_delta(entity,dx,dy);
            }
        }
    }
    pub fn configure_charge_rule(&mut self,token:ControlToken,skill_id:u16,rule:ChargeRule)->Result<(),BattleError>{
        self.configure_charge_rule_with_windup(token,skill_id,rule,0)
    }
    /// Optionally delay launch after the server accepts release and captures charge.
    /// With a nonzero windup a charged projectile spends its cost on successful launch.
    pub fn configure_charge_rule_with_windup(&mut self,token:ControlToken,skill_id:u16,rule:ChargeRule,release_windup_ms:u32)->Result<(),BattleError>{
        self.configure_charge_timing(token,skill_id,rule,ChargeTiming{release_windup_ms,..Default::default()})
    }
    pub fn configure_charge_timing(&mut self,token:ControlToken,skill_id:u16,rule:ChargeRule,timing:ChargeTiming)->Result<(),BattleError>{
        self.bound_entity(token)?;
        if !rule.valid()||!self.books.get(&token.id).is_some_and(|book|book.iter().any(|s|s.id()==skill_id&&matches!(s,crate::BattleSkill::Attack(_)|crate::BattleSkill::Projectile{..}))){
            return Err(BattleError::Configuration);
        }
        self.charge_rules.insert((token.id,skill_id),(rule,timing));
        Ok(())
    }
    pub(super) fn abort_charge_state(&mut self,id:u64){
        if let Some(f)=self.fighters.get_mut(&id){
            if f.charge.take().is_some(){self.component_dirty.insert(id);}
            f.buffered_move=None;
        }
        if let Some(a)=self.movement.actors.get_mut(&id){
            a.charge_bps=10_000;
        }
    }
    fn release_charge_state(&mut self,id:u64){
        let buffered=self.fighters.get_mut(&id).and_then(|f|{
            f.charge=None;
            f.buffered_move.take()
        });
        if let Some(a)=self.movement.actors.get_mut(&id){
            a.charge_bps=10_000;
            if let Some((seq,motion))=buffered{
                if motion!=Input::KeepAlive&&self.movement.world.health(a.entity).is_ok_and(|h|!h.is_depleted()){
                    a.last_tick=self.movement.world.tick().0;
                    a.pending=Some((seq,motion));
                    if !a.queued{
                        self.movement.commands.push_back(id);
                        a.queued=true;
                    }
                }
            }
        }
    }
    fn execute_explicit_cast<P:infinite_core::InteractionPolicy+?Sized>(
        &mut self,
        token:ControlToken,
        command_seq:u64,
        flags:u8,
        aim:crate::attack_actions::CastAim,
        skill:AttackSkill,
        flight:Option<crate::ProjectileRule>,
        charge_bps:Option<u16>,
        at:Tick,
        policy:&mut P,
    )->Result<Option<AttackReceipt>,BattleError>{
        if self.actions.pending_receipt(token).is_some() && !self.actions.pending_is_auto_attack(token) {
            return Err(AttackActionError::Busy.into());
        }
        if !self.actions.cadence_ready(token,skill.profile,at.0,policy) {
            return Err(AttackActionError::Cooldown.into());
        }
        let extra=flight.map_or(if skill.area.is_some(){self.actions.area_reservation()}else{1},|f|f.hit_budget(self.actions.area_reservation()));
        let extra_cuts=usize::from(skill.area.is_some() || flight.is_some_and(|f|f.mode==crate::ProjectileMode::Homing));
        let (effects, hits) = self.actions.quote_replacing_auto(token, |actions| {
            let effects = actions.check_step(&self.movement, &self.impacts, extra, extra_cuts, policy.may_reflect())?;
            Ok::<_, AttackActionError>((effects, actions.pending_hit_reservation() + extra + actions.flight_hit_reservation()))
        })?;
        self.timeline_room(self.capacity*3+(2+usize::from(policy.may_reflect()))*hits+effects)?;
        self.resolve_attributes();
        self.drain_boundary_effects(at.0,policy)?;
        let next_cast_seq=self.fighters[&token.id].cast_sequence.checked_add(1).ok_or(BattleError::Sequence)?;
        let previous = self.actions.pending_entity_windup(token);
        let admission = self.actions.admit_replacing_auto(&mut self.movement, token, |actions, movement| {
            if actions.bounded_admission() {
                let work = actions.cast_work(movement, skill.area, flight)?;
                if work.hits > self.impacts.remaining() || self.timeline.len() + work.timeline > self.timeline_capacity {
                    return Err(AttackActionError::OutputFull);
                }
            }
            actions.submit_aimed_with_policy(movement, token, next_cast_seq, aim,
                skill.profile, skill.area, Some(skill), flight, false, flags, charge_bps, policy)
        })?;
        let (AttackAdmission::Accepted(receipt)|AttackAdmission::Duplicate(receipt))=admission;
        if let Some((target, old)) = previous {
            self.timeline.push(CombatFeedback {
                tick: at, attacker: self.fighters[&token.id].entity, target,
                kind: CombatFeedbackKind::WindupCancelled { started_at: Tick(old.accepted_ms) },
            });
        }
        let f=self.fighters.get_mut(&token.id).unwrap();
        f.cast_sequence=next_cast_seq;
        f.cast_command=command_seq;
        f.phase=BattlePhase::Windup;
        if !f.listed{self.active.push(token.id);f.listed=true;}
        if let crate::attack_actions::CastAim::Entity(target)=aim{
            if target!=f.entity{
                self.timeline.push(CombatFeedback{
                    tick:Tick(receipt.accepted_ms),
                    attacker:f.entity,
                    target,
                    kind:CombatFeedbackKind::WindupStarted{started_at:Tick(receipt.accepted_ms),hit_at:Tick(receipt.due_ms)},
                });
            }
        }
        self.component_dirty.insert(token.id);
        Ok(previous.map(|(_, receipt)| receipt))
    }
    pub fn view(&self,id:u64)->Result<BattleView,BattleError>{
        let f=self.fighters.get(&id).ok_or(BattleError::Unknown)?;
        Ok(BattleView{token:f.token,target:f.target,phase:f.phase,received_sequence:f.last.map_or(0,|(_,r)|r.sequence),intent_sequence:f.intent_sequence,cast_command_sequence:f.cast_command,windup:self.actions.pending_receipt(f.token),retired_sequence:f.retired_sequence})
    }
    /// Shared command sequence across attack, cancellation and manual movement.
    /// Receipt means accepted intent, not a legacy movement execution ACK.
    /// Controlled/dead commands are terminal refusals: their received/retired
    /// sequence advances without executing the input. Retrying that command
    /// after expiry or revival cannot resurrect a previously rejected movement intent.
    pub fn submit(&mut self,token:ControlToken,sequence:u64,input:BattleInput)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,CastCommand::Legacy(input),0,&mut infinite_core::OpenInteractions)
    }
    pub fn submit_stamped(&mut self,token:ControlToken,sequence:u64,input:BattleInput,stamp16:u16)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,CastCommand::Legacy(input),stamp16,&mut infinite_core::OpenInteractions)
    }
    /// Use the same trusted policy here and in step_with_policy: instant skills
    /// drain boundary effects before paying their cost.
    pub fn submit_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,sequence:u64,input:BattleInput,policy:&mut P)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,CastCommand::Legacy(input),0,policy)
    }
    pub fn submit_with_policy_stamped<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,sequence:u64,input:BattleInput,stamp16:u16,policy:&mut P)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,CastCommand::Legacy(input),stamp16,policy)
    }
    pub fn submit_cast(&mut self,token:ControlToken,sequence:u64,command:CastCommand)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,command,0,&mut infinite_core::OpenInteractions)
    }
    pub fn submit_cast_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,sequence:u64,command:CastCommand,policy:&mut P)->Result<BattleReceipt,BattleError>{
        self.submit_cast_with_policy_stamped(token,sequence,command,0,policy)
    }
    pub fn submit_cast_with_policy_stamped<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,sequence:u64,command:CastCommand,stamp16:u16,policy:&mut P)->Result<BattleReceipt,BattleError>{
        let (f_entity,f_target,f_area,f_charge,f_profile_skill)={
            let f=self.fighters.get(&token.id).ok_or(BattleError::Unknown)?;
            if f.token!=token||self.movement.control_for(f.entity)!=Some(token){return Err(BattleError::Identity);}
            if let Some((last,receipt))=f.last{
                if sequence==receipt.sequence&&last==command{return if let Some(reason)=f.denial{Err(reason.error())}else{Ok(BattleReceipt{duplicate:true,..receipt})};}
                if sequence<=receipt.sequence{return Err(BattleError::Sequence);}
            }
            if sequence==0{return Err(BattleError::Sequence);}
            (f.entity,f.target,f.area,f.charge,f.profile.skill)
        };
        let cast_flags=match command {
            CastCommand::AttackOnceWithFlags{flags,..}|CastCommand::CastEntity{flags,..}|CastCommand::CastPoint{flags,..}
                |CastCommand::CastDirection{flags,..}|CastCommand::Charge{flags,..}=>flags,
            _=>0,
        };
        let is_keepalive=matches!(command,CastCommand::Legacy(BattleInput::Move(Input::KeepAlive)));
        if !is_keepalive{self.timeline_room(2)?;}
        let at=Tick(self.movement.tick().0*50);
        let exempt_denial=matches!(
            command,
            CastCommand::Legacy(BattleInput::CancelAttack|BattleInput::CancelBuff(_)|BattleInput::Move(Input::Stop|Input::KeepAlive))
            | CastCommand::Charge{stage:ChargeStage::Cancel,..}
        );
        let depleted_move = self.fighters[&token.id].allow_depleted_movement
            && matches!(command, CastCommand::Legacy(BattleInput::Move(_)));
        let denial=if exempt_denial || depleted_move{None}
            else if self.movement.world.health(f_entity).map_err(ImpactError::from)?.is_depleted(){Some(CommandDenial::Dead)}
            else if self.movement.world.control_state_milliseconds(f_entity,at.0)?.hard_until.is_some(){Some(CommandDenial::Controlled)}
            else if policy.blocks_action_input(f_entity,at.0){Some(CommandDenial::PolicyDenied)}
            else if let CastCommand::Legacy(BattleInput::Attack(target))|CastCommand::AttackOnce{target}|CastCommand::AttackOnceWithFlags{target,..}=command{
                let kind=if self.actions.flight_requirement(token).is_some(){infinite_core::InteractionKind::Projectile{skill:f_profile_skill}}else{infinite_core::InteractionKind::Direct{skill:f_profile_skill}};
                (!policy.permits_cast(self.movement.world(),infinite_core::Interaction{source:f_entity,target,time:infinite_core::InteractionTime::Milliseconds(at.0),kind},cast_flags)).then_some(CommandDenial::PolicyDenied)
            }else if let CastCommand::CastEntity{skill_id,target,..}=command{
                let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==skill_id)).copied();
                match selected{
                    Some(crate::BattleSkill::Attack(_))=>{
                        (!policy.permits_cast(self.movement.world(),infinite_core::Interaction{source:f_entity,target,time:infinite_core::InteractionTime::Milliseconds(at.0),kind:infinite_core::InteractionKind::Direct{skill:skill_id}},cast_flags)).then_some(CommandDenial::PolicyDenied)
                    }
                    Some(crate::BattleSkill::Projectile{..})=>{
                        (!policy.permits_cast(self.movement.world(),infinite_core::Interaction{source:f_entity,target,time:infinite_core::InteractionTime::Milliseconds(at.0),kind:infinite_core::InteractionKind::Projectile{skill:skill_id}},cast_flags)).then_some(CommandDenial::PolicyDenied)
                    }
                    _=>None,
                }
            }else{None};
        if let Some(reason)=denial{
            let f=self.fighters.get_mut(&token.id).unwrap();f.last=Some((command,BattleReceipt{sequence,duplicate:false,cancelled_cast:None}));f.denial=Some(reason);f.retired_sequence=sequence;return Err(reason.error());
        }
        if let CastCommand::Legacy(BattleInput::Attack(target))|CastCommand::AttackOnce{target}|CastCommand::AttackOnceWithFlags{target,..}=command{
            if target==f_entity{return Err(ImpactError::SelfTarget.into());}
            if f_area.is_some_and(|rule|!self.actions.area_eligible(target,rule)){return Err(ImpactError::TargetUnavailable.into());}
            if self.movement.world().health(f_entity).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::AttackerUnavailable.into());}
            if self.movement.control_for(target).is_none()||self.movement.world().health(target).map_err(ImpactError::from)?.is_depleted(){return Err(ImpactError::TargetUnavailable.into());}
        }
        if self.movement.catchup_enabled(){
            let combat_flush_target=match command{
                CastCommand::Legacy(BattleInput::Attack(target)) | CastCommand::AttackOnce{target} | CastCommand::AttackOnceWithFlags{target,..}=>Some(Some(target)),
                CastCommand::Legacy(BattleInput::Skill(_))=>Some(f_target),
                CastCommand::CastEntity{target,..}=>Some(Some(target)),
                CastCommand::CastPoint{..}|CastCommand::CastDirection{..}|CastCommand::Charge{stage:ChargeStage::Start|ChargeStage::Fire,..}=>Some(None),
                _=>None,
            };
            if let Some(target_opt)=combat_flush_target{
                let is_pvp=self.is_pvp_combat_context(token.id,f_entity,target_opt);
                let cap=if is_pvp{crate::CATCHUP_PVP_FLUSH_CAP_US}else{crate::CATCHUP_PVE_FLUSH_CAP_US};
                let _=self.movement.flush_catchup_budget(token,cap)?;
            }
        }
        let mut cancelled_cast=None;
        match command{
            CastCommand::Legacy(input)=>match input{
                BattleInput::Skill(id)=>{
                    self.abort_charge_state(token.id);
                    self.component_dirty.insert(token.id);
                    cancelled_cast=self.activate_skill(token,sequence,id,None,false,at,policy)?;
                }
                BattleInput::CancelBuff(id)=>{
                    let state=self.movement.world.effect_state(id)?;
                    if state.source!=f_entity||state.target!=f_entity||!matches!(state.kind,infinite_core::EffectStateKind::Buff(_)){return Err(BattleError::Identity);}
                    self.cancel_effect(id)?;
                }
                BattleInput::Move(motion)=>{
                    if let Some(charge)=f_charge{
                        if motion==Input::KeepAlive{
                            let _=self.movement.submit(token,sequence,motion)?;
                        }else if charge.rule.move_speed_bps==0{
                            if let Input::Direction{x,y}=motion{
                                if i64::from(x)*i64::from(x)+i64::from(y)*i64::from(y)>32767_i64.pow(2){return Err(RuntimeError::Direction.into());}
                            }
                            let a=self.movement.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
                            a.received=sequence;
                            a.last_input=Some(motion);
                            a.last_tick=self.movement.world.tick().0;
                            a.processed=sequence;
                            clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
                            let f_mut=self.fighters.get_mut(&token.id).unwrap();
                            if let Some(c)=&mut f_mut.charge{c.buffered_move=Some(motion);}
                            f_mut.buffered_move=Some((sequence,motion));
                        }else{
                            if f_target.is_some(){
                                self.movement.stop_server_motion(token)?;
                            }
                            let result=self.movement.submit_stamped(token,sequence,motion,stamp16)?;
                            if result==Admission::Queued{
                                if !self.movement.catchup_enabled(){
                                    self.movement.stop_server_motion(token)?;
                                }
                                clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
                                if let Some(c)=&mut self.fighters.get_mut(&token.id).unwrap().charge{c.buffered_move=Some(motion);}
                            }
                        }
                    }else{
                        if f_target.is_some(){
                            self.movement.stop_server_motion(token)?;
                        }
                        let result=self.movement.submit_motion(token,sequence,motion,stamp16,depleted_move)?;
                        if motion!=Input::KeepAlive&&result==Admission::Queued{
                            cancelled_cast=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?;
                            if cancelled_cast.is_some(){self.component_dirty.insert(token.id);}
                            if !self.movement.catchup_enabled(){
                                self.movement.stop_server_motion(token)?;
                            }
                            clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
                        }
                    }
                }
                BattleInput::Attack(target)=>{
                    self.abort_charge_state(token.id);
                    if f_target!=Some(target){
                        cancelled_cast=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?;self.movement.revoke(token)?;
                        clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::WaitingRoute);
                        let f=self.fighters.get_mut(&token.id).unwrap();f.target=Some(target);
                        if !f.listed{self.active.push(token.id);f.listed=true;}
                        self.followers.entry(key(target)).or_default().push(token.id);
                    }
                    if let Ok(tp)=self.movement.world.position(target){
                        self.face_entity_towards_point(f_entity,tp);
                    }
                    let f_mut=self.fighters.get_mut(&token.id).unwrap();
                    f_mut.intent_sequence=sequence;
                    f_mut.capacity_wait_since=None;
                    f_mut.retired_sequence=sequence;
                    self.component_dirty.insert(token.id);
                }
                BattleInput::CancelAttack=>{
                    let owned=f_target.is_some()||f_charge.is_some();
                    self.release_charge_state(token.id);
                    cancelled_cast=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?;
                    if owned{self.movement.revoke(token)?;self.fighters.get_mut(&token.id).unwrap().retired_sequence=sequence;}
                    clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
                    self.component_dirty.insert(token.id);
                }
            },
            CastCommand::AttackOnce{target}|CastCommand::AttackOnceWithFlags{target,..}|CastCommand::CastEntity{target,..}=>{
                let selected = if let CastCommand::CastEntity{skill_id,..}=command {
                    self.books.get(&token.id).and_then(|book|book.iter().find(|s|s.id()==skill_id)).copied().ok_or(BattleError::Configuration)?
                } else {
                    let fighter=&self.fighters[&token.id];
                    let attack=fighter.skill.unwrap_or(AttackSkill{profile:fighter.profile,area:fighter.area,resource_cost:0,physical:None});
                    match self.actions.cast_rule(token) {
                        Some(flight)=>crate::BattleSkill::Projectile{attack,flight},
                        None=>crate::BattleSkill::Attack(attack),
                    }
                };
                let skill_id=selected.id();
                match selected{
                    crate::BattleSkill::Treatment(_)|crate::BattleSkill::Shield(_)|crate::BattleSkill::Buff(_)=>{
                        cancelled_cast=self.activate_skill(token,sequence,skill_id,Some(target),true,at,policy)?;
                        if target!=f_entity{if let Ok(tp)=self.movement.world.position(target){self.face_entity_towards_point(f_entity,tp);}}
                        self.release_charge_state(token.id);
                    }
                    crate::BattleSkill::Attack(atk)=>{
                        cancelled_cast = self.execute_explicit_cast(token,sequence,cast_flags,crate::attack_actions::CastAim::Entity(target),atk,None,None,at,policy)?;
                        if let Ok(tp)=self.movement.world.position(target){self.face_entity_towards_point(f_entity,tp);}
                        self.release_charge_state(token.id);
                    }
                    crate::BattleSkill::Projectile{attack,flight}=>{
                        cancelled_cast = self.execute_explicit_cast(token,sequence,cast_flags,crate::attack_actions::CastAim::Entity(target),attack,Some(flight),None,at,policy)?;
                        if let Ok(tp)=self.movement.world.position(target){self.face_entity_towards_point(f_entity,tp);}
                        self.release_charge_state(token.id);
                    }
                }
                if matches!(command,CastCommand::AttackOnce{..}|CastCommand::AttackOnceWithFlags{..}) && f_target.is_some(){
                    self.movement.stop_server_motion(token)?;
                    clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Windup);
                }
            }
            CastCommand::CastPoint{skill_id,flags:_,aim}=>{
                let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==skill_id)).copied().ok_or(BattleError::Configuration)?;
                let (atk,flight_opt)=match selected{
                    crate::BattleSkill::Attack(atk)=>(atk,None),
                    crate::BattleSkill::Projectile{attack,flight}=>(attack,Some(flight)),
                    _=>return Err(BattleError::Configuration),
                };
                cancelled_cast = self.execute_explicit_cast(token,sequence,cast_flags,crate::attack_actions::CastAim::Point(aim),atk,flight_opt,None,at,policy)?;
                self.face_entity_towards_point(f_entity,aim);
                self.release_charge_state(token.id);
            }
            CastCommand::CastDirection{skill_id,flags:_,dx,dy}=>{
                if dx==0&&dy==0{return Err(RuntimeError::Direction.into());}
                let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==skill_id)).copied().ok_or(BattleError::Configuration)?;
                let (atk,flight_opt)=match selected{
                    crate::BattleSkill::Attack(atk)=>(atk,None),
                    crate::BattleSkill::Projectile{attack,flight}=>(attack,Some(flight)),
                    _=>return Err(BattleError::Configuration),
                };
                cancelled_cast = self.execute_explicit_cast(token,sequence,cast_flags,crate::attack_actions::CastAim::Direction{dx,dy},atk,flight_opt,None,at,policy)?;
                let _=self.movement.world.set_entity_facing_from_delta(f_entity,i32::from(dx),i32::from(dy));
                self.release_charge_state(token.id);
            }
            CastCommand::Charge{skill_id,flags,stage,aim}=>match stage{
                ChargeStage::Start=>{
                    let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==skill_id)).copied().ok_or(BattleError::Configuration)?;
                    let atk=match selected{
                        crate::BattleSkill::Attack(a)|crate::BattleSkill::Projectile{attack:a,..}=>a,
                        _=>return Err(BattleError::Configuration),
                    };
                    if self.actions.pending_receipt(token).is_some()&&!self.actions.pending_is_auto_attack(token){
                        return Err(AttackActionError::Busy.into());
                    }
                    let (rule,timing)=self.charge_rules.get(&(token.id,skill_id)).copied().unwrap_or_default();
                    if !timing.check_cadence_on_fire_only && !self.actions.cadence_ready(token,atk.profile,at.0,policy){
                        return Err(AttackActionError::Cooldown.into());
                    }
                    if atk.resource_cost>0&&self.movement.world.resource(f_entity).map_err(AttackActionError::from)?.current<atk.resource_cost{
                        return Err(AttackActionError::Resource(infinite_core::ResourceError::Insufficient).into());
                    }
                    if self.actions.pending_is_auto_attack(token){
                        cancelled_cast=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,at)?;
                    }
                    let release_windup_ms=timing.release_windup_ms;
                    if f_target.is_some(){
                        self.movement.stop_server_motion(token)?;
                        let f_mut=self.fighters.get_mut(&token.id).unwrap();
                        f_mut.route=None;
                        f_mut.route_request=None;
                    }else if rule.move_speed_bps==0{
                        self.movement.stop_server_motion(token)?;
                    }
                    if let Some(a)=self.movement.actors.get_mut(&token.id){
                        a.charge_bps=rule.move_speed_bps;
                    }
                    self.face_entity_towards_point(f_entity,aim);
                    let f_mut=self.fighters.get_mut(&token.id).unwrap();
                    f_mut.charge=Some(ChargeState{skill_id,flags,started_ms:at.0,aim,rule,release_windup_ms,buffered_move:None});
                    f_mut.buffered_move=None;
                    if !f_mut.listed{self.active.push(token.id);f_mut.listed=true;}
                    self.component_dirty.insert(token.id);
                }
                ChargeStage::Cancel=>{
                    let Some(active_charge)=f_charge else{return Err(BattleError::Configuration);};
                    if skill_id!=0&&active_charge.skill_id!=skill_id{return Err(BattleError::Configuration);}
                    self.release_charge_state(token.id);
                    self.component_dirty.insert(token.id);
                }
                ChargeStage::Fire=>{
                    let Some(active_charge)=f_charge else{return Err(BattleError::Configuration);};
                    if active_charge.skill_id!=skill_id{return Err(BattleError::Configuration);}
                    let held_ms=at.0.saturating_sub(active_charge.started_ms);
                    if held_ms<u64::from(active_charge.rule.min_hold_ms){
                        return Err(AttackActionError::Cooldown.into());
                    }
                    let selected=self.books.get(&token.id).and_then(|b|b.iter().find(|s|s.id()==skill_id)).copied().ok_or(BattleError::Configuration)?;
                    let (mut atk,flight_opt)=match selected{
                        crate::BattleSkill::Attack(a)=>(a,None),
                        crate::BattleSkill::Projectile{attack,flight}=>(attack,Some(flight)),
                        _=>return Err(BattleError::Configuration),
                    };
                    let full_ms=u64::from(active_charge.rule.full_charge_ms.get());
                    let clamped_ms=held_ms.min(full_ms);
                    let lerp_bps=|lo:u16,hi:u16|->u64{
                        u64::from(lo)+(u64::from(hi-lo)*clamped_ms+full_ms/2)/full_ms
                    };
                    let dmg_bps=lerp_bps(active_charge.rule.min_damage_bps,active_charge.rule.max_damage_bps);
                    let rng_bps=lerp_bps(active_charge.rule.min_range_bps,active_charge.rule.max_range_bps);
                    let scaled_dmg=((u64::from(atk.profile.damage.get())*dmg_bps+5_000)/10_000).max(1).min(u64::from(u32::MAX)) as u32;
                    let max_axis=if flight_opt.is_some(){infinite_core::MAX_SEGMENT_AXIS}else{u32::MAX};
                    let scaled_rng=((u64::from(atk.profile.range)*rng_bps+5_000)/10_000).max(1).min(u64::from(max_axis)) as u32;
                    atk.profile.damage=std::num::NonZeroU32::new(scaled_dmg).unwrap();
                    atk.profile.range=scaled_rng;
                    atk.profile.windup_ms=active_charge.release_windup_ms;
                    if let Some(mut phys)=atk.physical{
                        phys.multiplier_bps=((u64::from(phys.multiplier_bps)*dmg_bps+5_000)/10_000).min(u64::from(u16::MAX)) as u16;
                        phys.flat_damage=((u64::from(phys.flat_damage)*dmg_bps+5_000)/10_000).min(u64::from(u32::MAX)) as u32;
                        atk.physical=Some(phys);
                    }
                    let charge_bps=lerp_bps(0,10_000) as u16;
                    let flight_opt=flight_opt.map(|flight| flight.for_charge(clamped_ms,full_ms));
                    cancelled_cast = self.execute_explicit_cast(token,sequence,cast_flags,crate::attack_actions::CastAim::Point(aim),atk,flight_opt,Some(charge_bps),at,policy)?;
                    self.face_entity_towards_point(f_entity,aim);
                    self.release_charge_state(token.id);
                }
            },
            CastCommand::Turn{dx,dy}=>{
                if dx==0&&dy==0{return Err(RuntimeError::Direction.into());}
                let _=self.movement.world.set_entity_facing_from_delta(f_entity,i32::from(dx),i32::from(dy))?;
            }
        }
        let receipt=BattleReceipt{sequence,duplicate:false,cancelled_cast};let f=self.fighters.get_mut(&token.id).unwrap();f.last=Some((command,receipt));f.denial=None;Ok(receipt)
    }
    /// New session retires old intent while keeping the same entity's cooldown.
    pub fn renew(&mut self,token:ControlToken)->Result<Option<AttackReceipt>,BattleError>{
        if self.is_autonomous(token.id){return Err(BattleError::Configuration);}
        self.timeline_room(1)?;
        let old=self.fighters.get(&token.id).ok_or(BattleError::Unknown)?.token;
        if token.epoch<=old.epoch{return Err(RuntimeError::Epoch.into());}
        self.cancel_owned_hit_statuses(old)?;
        self.abort_charge_state(token.id);
        self.actions.flights.cancel_owner(&mut self.movement.world,old);
        self.movement.renew(token)?;let cancelled=cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,old,Tick(self.movement.tick().0*50))?;self.actions.bind(&self.movement,token)?;
        clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
        let f=self.fighters.get_mut(&token.id).unwrap();f.token=token;f.last=None;f.denial=None;f.cast_sequence=0;f.intent_sequence=0;f.cast_command=0;f.retired_sequence=0;Ok(cancelled)
    }
    pub fn can_reserve_player_controller_id(&self, id: u64) -> bool {
        !self.player_controller_ids.contains(&id) && !self.pending_appearances.contains_key(&id)
            && self.movement.view(id).is_err()
    }

    /// Reserve a stable session handle for this shard, including while its player is offline.
    pub fn reserve_player_controller_id(&mut self, id: u64) -> bool {
        if !self.can_reserve_player_controller_id(id) { return false; }
        self.player_controller_ids.insert(id)
    }

    pub fn player_controller_id_reserved(&self, id: u64) -> bool {
        self.player_controller_ids.contains(&id)
    }

    /// Record an explicitly supplied player handle after its initial attachment.
    pub fn retain_player_controller_id(&mut self, id: u64) {
        self.player_controller_ids.insert(id);
    }

    /// Trusted reference-host setup. A rejected configuration cannot leave a
    /// half-attached entity. Reconnection should use renew to retain HP/cooldown.
    pub fn attach(&mut self,token:ControlToken,position:GridPosition,speed:u16,health:u32,maximum:std::num::NonZeroU32,profile:TargetedAttack)->Result<EntityId,BattleError>{
        if health>maximum.get()||self.pending_appearances.contains_key(&token.id)||self.npc_birth_room()==0{return Err(BattleError::Configuration);}
        let entity=self.movement.attach(token,position,speed)?;
        self.movement.configure_health(token,health,maximum)?;self.bind(token,profile)?;Ok(entity)
    }
    /// Retains the entity, vital state and cadence for a later authenticated
    /// renewal. The application controls offline target eligibility/visibility.
    pub fn stop_disconnected_motion(&mut self,token:ControlToken)->Result<(),BattleError>{
        self.disable_autonomy_identity(token)?;
        self.movement.revoke(token)?;
        clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);
        Ok(())
    }
    pub fn revoke(&mut self,token:ControlToken)->Result<(),BattleError>{
        self.disable_autonomy_identity(token)?;
        self.cancel_owned_hit_statuses(token)?;
        self.abort_charge_state(token.id);
        self.actions.flights.cancel_owner(&mut self.movement.world,token);
        self.timeline_room(1)?;cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,Tick(self.movement.tick().0*50))?;self.movement.revoke(token)?;
        clear_target(&mut self.fighters,&mut self.followers,token.id,BattlePhase::Cancelled);let f=self.fighters.get_mut(&token.id).ok_or(BattleError::Unknown)?;f.retired_sequence=f.last.map_or(0,|(_,r)|r.sequence);Ok(())
    }
    /// Capture reconnect state without revoking control, invalidating visibility
    /// or touching the component change set. Transient actions stay in the simulation.
    pub fn snapshot_player(&self, token: ControlToken) -> Result<OfflinePlayer, BattleError> {
        let (mut image, _) = self.player_image(token)?;
        image.skills = self.books.get(&token.id).cloned().unwrap_or_default();
        Ok(image)
    }

    /// Called after this exact controller was revoked; remove the live simulation state.
    pub fn retire_player(&mut self,token:ControlToken)->Result<OfflinePlayer,BattleError>{
        let (mut image, entity) = self.player_image(token)?;
        image.skills = self.remove_attached_actor(token, entity)?;
        Ok(image)
    }

    fn player_image(&self, token: ControlToken) -> Result<(OfflinePlayer, EntityId), BattleError> {
        let view = self.movement.view(token.id)?;
        if view.epoch != token.epoch { return Err(BattleError::Identity); }
        let entity = view.entity;
        let position = view.position;
        let health=self.movement.world.health(entity).map_err(ImpactError::from)?;
        let resource=self.movement.world.resource(entity).ok();
        let attributes=self.movement.world.base_attributes_and_modifiers(entity).ok().flatten();
        let shield_break_survival_floor=self.movement.world.shield_break_floor_mode(entity).unwrap_or_default();
        let debuff_duration_bps=self.movement.world.debuff_duration_bps(entity).unwrap_or(10_000);
        let status_rules = crate::attack_actions::snapshot_rules(&self.actions.status_rules, token.id);
        let control_rules = crate::attack_actions::snapshot_rules(&self.actions.control_rules, token.id);
        let charge_rules = crate::attack_actions::snapshot_rules(&self.charge_rules, token.id);
        let flight_rule=self.actions.cast_rule(token);
        let (active_skill,active_area)=self.fighters.get(&token.id).map_or((None,None),|f|(f.skill,f.area));
        let component_scope=self.component_scopes.get(&token.id).copied();
        let cadence = self.actions.snapshot_cadence(token)?;
        Ok((OfflinePlayer{
            position,
            health,
            resource,
            cadence,
            skills: Vec::new(),
            status_rules,
            control_rules,
            charge_rules,
            flight_rule,
            active_skill,
            active_area,
            attributes,
            component_scope,
            shield_break_survival_floor,
            debuff_duration_bps,
        }, entity))
    }

    /// Permanently retire an actor created with attach, including its current actions and followers.
    pub fn despawn_attached(&mut self, token: ControlToken) -> Result<(), BattleError> {
        let entity = self.bound_entity(token)?;
        self.revoke(token)?;
        self.remove_attached_actor(token, entity)?;
        Ok(())
    }

    fn remove_attached_actor(&mut self, token: ControlToken, entity: EntityId) -> Result<Vec<crate::BattleSkill>, BattleError> {
        let at = Tick(self.movement.tick().0 * 50);
        self.control_timeline_room(self.target_loss_feedback(entity))?;
        self.movement.detach(token.id)?;
        // Revoke only disables perception during reconnect grace. At permanent
        // retirement the old entity generation can never be a target again.
        self.forget_monster(token, entity);
        self.actions.remove_despawned(&self.movement,token.id)?;
        let mut stops = Vec::new();
        lose_target(&mut self.fighters, &mut self.followers, &mut self.timeline, &mut self.actions,
            entity, at, CombatEndReason::TargetGone, Some(&mut self.movement.world), &mut |t| stops.push(t));
        for follower in stops {
            self.component_dirty.insert(follower.id);
            self.movement.revoke(follower).expect("bound follower");
        }
        self.fighters.remove(&token.id);
        self.active.retain(|&id|id!=token.id);
        crate::attack_actions::remove_rules(&mut self.charge_rules, token.id);
        self.component_scopes.remove(&token.id);
        self.component_dirty.remove(&token.id);
        Ok(self.books.remove(&token.id).unwrap_or_default())
    }

    pub fn restore_player(&mut self,token:ControlToken,saved:&OfflinePlayer)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;
        *self.actions.player_cadence(token)?=saved.cadence.clone();
        if !saved.skills.is_empty(){self.books.insert(token.id,saved.skills.clone());}
        if let Some((base,modifiers))=saved.attributes{
            if self.movement.world.base_attributes_and_modifiers(entity).map_err(ImpactError::from)?.is_some(){
                self.set_base_attributes(token,base)?;
            }else{
                self.configure_attributes(token,base)?;
            }
            self.set_attribute_modifiers(token,modifiers)?;
            self.resolve_attributes();
        }
        if let Some(r)=saved.resource {self.configure_resource(token,r.current,r.maximum)?;}
        if let Some(skill)=saved.active_skill{
            if let Some(flight)=saved.flight_rule{
                self.bind_projectile_skill(token,skill,flight)?;
            }else{
                self.bind_skill(token,skill)?;
            }
        }else if let Some(flight)=saved.flight_rule{
            self.actions.set_flight(token,Some(flight));
        }
        if saved.active_area.is_some(){
            self.set_area_rule(token,saved.active_area)?;
        }
        for &(skill_id,status) in &saved.status_rules{
            self.actions.status_rules.insert((token.id,skill_id),status);
        }
        for &(skill_id,rule) in &saved.control_rules{
            self.actions.control_rules.insert((token.id,skill_id),rule);
        }
        for &(skill_id,rule) in &saved.charge_rules{
            self.charge_rules.insert((token.id,skill_id),rule);
        }
        if let Some(scope)=saved.component_scope{
            self.enable_components(token,scope)?;
        }
        if saved.shield_break_survival_floor != infinite_core::ShieldBreakFloor::Disabled {
            self.movement.world.set_shield_break_floor_mode(entity,saved.shield_break_survival_floor)?;
        }
        if saved.debuff_duration_bps!=10_000{
            self.movement.world.set_debuff_duration_bps(entity,saved.debuff_duration_bps)?;
        }
        self.component_dirty.insert(token.id);
        Ok(())
    }

    /// Restore an admitted actor's durable death without issuing a second combat kill.
    pub fn restore_depleted(&mut self, token: ControlToken) -> Result<(), BattleError> {
        let entity = self.bound_entity(token)?;
        let health = self.movement.world.health(entity).map_err(RuntimeError::Health)?;
        self.control_timeline_room(2 + self.target_loss_feedback(entity))?;
        self.restore_existing_health(entity, health, 0)?;
        self.finish_trusted_death(token, entity, Tick(self.movement.tick().0 * 50));
        self.component_dirty.insert(token.id);
        Ok(())
    }

    /// Permit movement while depleted until revival. Combat stays disabled.
    pub fn allow_depleted_movement(&mut self, token: ControlToken) -> Result<(), BattleError> {
        let fighter = self.fighters.get_mut(&token.id).ok_or(BattleError::Unknown)?;
        if fighter.token != token { return Err(BattleError::Identity); }
        if !self.movement.world.health(fighter.entity).map_err(RuntimeError::Health)?.is_depleted() {
            return Err(BattleError::Configuration);
        }
        fighter.allow_depleted_movement = true;
        Ok(())
    }

    /// Trusted lifecycle action. Preserves identity and cooldown; existing
    /// attack intents were retired by death and are not restarted by revival.
    pub fn revive(&mut self,token:ControlToken,current:std::num::NonZeroU32)->Result<infinite_core::HealthOutcome,BattleError>{
        let f=self.fighters.get_mut(&token.id).ok_or(BattleError::Unknown)?;if f.token!=token{return Err(BattleError::Identity);}
        let entity=f.entity;let before=self.movement.world.health(entity).map_err(RuntimeError::Health)?;
        let mut result=[Err(infinite_core::HealthError::Unconfigured)];let mut change=[infinite_core::HealthChange{entity,before,after:before}];
        self.movement.world.apply_health_commands(&[infinite_core::HealthCommand::Revive{entity,current}],&mut result,&mut change).expect("fixed one-command buffers");
        let outcome=result[0].map_err(RuntimeError::Health)?;
        f.charge=None;f.buffered_move=None;
        f.allow_depleted_movement = false;
        if f.phase==BattlePhase::Dead{f.phase=BattlePhase::Idle;}
        self.component_dirty.insert(token.id);
        if let Some(a)=self.movement.actors.get_mut(&token.id){a.charge_bps=10_000;}
        Ok(outcome)
    }
    /// Trusted application/tower/hazard damage settlement on a bound actor, consuming
    /// active shields, emitting timeline feedback, notifying policy, and cleaning up death state.
    pub fn apply_trusted_damage(&mut self, token: ControlToken, amount: u32) -> Result<infinite_core::HealthOutcome, BattleError> {
        self.apply_trusted_damage_with_policy(None, token, 0, amount, &mut infinite_core::OpenInteractions)
            .map(|d| d.health)
    }
    pub fn apply_trusted_damage_with_policy<P: infinite_core::InteractionPolicy + ?Sized>(
        &mut self,
        source: Option<EntityId>,
        token: ControlToken,
        skill: u16,
        amount: u32,
        policy: &mut P,
    ) -> Result<infinite_core::DamageOutcome, BattleError> {
        self.settle_trusted_damage(source,token,skill,amount,false,policy)
    }

    /// Settles the trusted primary and its optional, nonrecursive policy reaction atomically.
    pub fn apply_trusted_damage_exchange_with_policy<P: infinite_core::InteractionPolicy + ?Sized>(
        &mut self, source: EntityId, token: ControlToken, skill:u16, amount:u32, policy:&mut P,
    )->Result<infinite_core::DamageOutcome,BattleError>{
        self.settle_trusted_damage(Some(source),token,skill,amount,true,policy)
    }

    fn settle_trusted_damage<P: infinite_core::InteractionPolicy + ?Sized>(
        &mut self, source:Option<EntityId>, token:ControlToken, skill:u16, amount:u32, allow_reaction:bool, policy:&mut P,
    )->Result<infinite_core::DamageOutcome,BattleError>{
        let f = self.fighters.get(&token.id).ok_or(BattleError::Unknown)?;
        if f.token != token {
            return Err(BattleError::Identity);
        }
        let entity = f.entity;
        if let Some(src) = source {
            self.movement.world.position(src).map_err(RuntimeError::from)?;
        }
        let at = Tick(self.movement.tick().0 * 50);
        let attacker = source.unwrap_or(entity);
        let interaction = infinite_core::Interaction {
            source: attacker,
            target: entity,
            time: infinite_core::InteractionTime::Milliseconds(at.0),
            kind: infinite_core::InteractionKind::Direct { skill },
        };
        let react=allow_reaction && attacker!=entity && amount>0 && policy.may_reflect();
        let source_token=source.and_then(|e|self.movement.control_for(e));
        let extra=if react {3+self.target_loss_feedback(attacker)} else {0};
        self.control_timeline_room(3+self.target_loss_feedback(entity)+extra)?;
        let (outcome,reflected)=if react {
            let exchanged=self.movement.world.apply_damage_exchange(attacker,entity,std::num::NonZeroU32::new(amount).unwrap(),
                |world,primary|policy.reflected_damage(world,interaction,primary))
                .map_err(|e|BattleError::Impact(ImpactError::Exchange(e)))?;
            (exchanged.primary,exchanged.reflected)
        } else {
            (self.movement.world.apply_damage(entity,amount).map_err(RuntimeError::Health)?,None)
        };
        policy.committed(&self.movement.world,interaction,infinite_core::InteractionOutcome::Damage(outcome));
        let hit=CombatFeedback{tick:at,attacker,target:entity,kind:CombatFeedbackKind::Hit{
            damage:outcome.health.before.current.saturating_sub(outcome.health.after.current),remaining:outcome.health.after.current}};
        self.timeline.push(hit);
        if let Some(reverse)=reflected {
            let returned=infinite_core::Interaction{source:entity,target:attacker,..interaction};
            policy.committed(&self.movement.world,returned,infinite_core::InteractionOutcome::Damage(reverse));
            self.timeline.push(CombatFeedback{tick:at,attacker:entity,target:attacker,kind:CombatFeedbackKind::ReflectedHit{
                damage:reverse.health.before.current.saturating_sub(reverse.health.after.current),remaining:reverse.health.after.current}});
        }
        if source.is_some() && attacker != entity {
            if let Some(revoked) = autonomy::react(
                &mut self.autonomy, &mut self.movement.world, &self.movement.entity_controls,
                policy, Some(hit), Some(token), &mut self.fighters, &mut self.active,
                &mut self.followers, &mut self.timeline, &mut self.actions,
            ) {
                self.movement.revoke(revoked)?;
            }
        }
        self.component_dirty.insert(token.id);
        if let Some(src_tok) = source.and_then(|s| self.movement.control_for(s)) {
            self.component_dirty.insert(src_tok.id);
        }
        if outcome.health.depleted() {self.finish_trusted_death(token,entity,at);}
        if let Some(source_token)=source_token.filter(|_|reflected.is_some_and(|r|r.health.depleted())){
            self.finish_trusted_death(source_token,attacker,at);
        }
        Ok(outcome)
    }

    fn target_loss_feedback(&self, target: EntityId) -> usize {
        2 * self.followers.get(&key(target)).map_or(0, Vec::len)
            + self.actions.locked_casters(target).count()
    }

    fn finish_trusted_death(&mut self,token:ControlToken,entity:EntityId,at:Tick){
        let followers_len=self.followers.get(&key(entity)).map_or(0,Vec::len);
        self.abort_charge_state(token.id);
        let _ = self.movement.world.clear_depleted_hit_statuses(entity);
        control::sync_speed(&mut self.movement, entity, at.0);
        let mut revoke_list = Vec::with_capacity(followers_len);
        finish_death(
            &mut self.fighters,
            &mut self.followers,
            &mut self.timeline,
            &mut self.actions,
            Some(token),
            entity,
            at,
            Some(&mut self.movement.world),
            &mut |tok| revoke_list.push(tok),
        );
        for ft in revoke_list {
            self.component_dirty.insert(ft.id);
            let _ = self.movement.revoke(ft);
        }
        let _ = self.movement.revoke(token);
    }
    fn drain_boundary_effects<P:infinite_core::InteractionPolicy+?Sized>(&mut self,start:u64,policy:&mut P)->Result<(),BattleError>{
        // Zero-delay work at a sealed boundary precedes new cast snapshots/cost.
        if self.movement.world().next_effect_milliseconds()?.is_some_and(|e|e.next_due.0==start){
            let count=self.actions.resolve_effect_batch(&mut self.movement,start,infinite_core::MAX_EFFECT_WORK,policy);
            for index in 0..count{let event=self.actions.batch_event(index);AttackActions::stop_effect_target(&mut self.movement,&event);
                let owner=self.movement.control_for(event.target);
                let first=self.timeline.len();
                let mut revoke_list=Vec::new();
                observe_action(&mut self.fighters,&mut self.followers,&mut self.timeline,&mut self.actions,crate::attack_actions::ActionObservation::Effect(&event),owner,None,Some(&mut self.movement.world),|token|revoke_list.push(token));
                for tok in revoke_list{self.movement.revoke(tok).expect("bound follower");}
                control::sync_speed(&mut self.movement,event.target,start);
                let hit=self.timeline.get(first).copied();
                if let Some(token)=autonomy::react(&mut self.autonomy,&mut self.movement.world,&self.movement.entity_controls,policy,hit,owner,&mut self.fighters,&mut self.active,&mut self.followers,&mut self.timeline,&mut self.actions){self.movement.revoke(token)?;}
            }
        }
        Ok(())
    }
    pub fn step(&mut self)->Result<StepReport,BattleError>{self.step_with_policy(&mut infinite_core::OpenInteractions)}
    pub fn step_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,policy:&mut P)->Result<StepReport,BattleError>{
        self.actions.prepare_effect_interval(&mut self.movement)?;
        self.step_autonomy_with_policy(policy)?;
        // Legacy path preflights all intents. Bounded admission reserves only
        // committed work here, then considers new casts individually below.
        let mut extra=0;let mut extra_cuts=0;let mut deadlines=[0u32;MAX_FRAME_CUTS as usize];
        let bounded=self.actions.bounded_admission();
        let mut flight_allow=[0u64;MAX_FRAME_CUTS as usize];let mut flight_count=0;
        if !bounded{
        for &id in &self.active{let f=&self.fighters[&id];if f.charge.is_none()&&f.target.is_some()&&self.actions.pending_receipt(f.token).is_none()&&self.actions.flight_requirement(f.token).is_none(){if f.area.is_some(){extra+=self.actions.area_reservation();if !deadlines[..extra_cuts].contains(&f.profile.windup_ms){deadlines[extra_cuts]=f.profile.windup_ms;extra_cuts+=1;}}else{extra+=self.actions.rule_hit_reservation(f.token);}}}
        // Reserve complete casts before charging. Congestion delays new flight
        // groups; already committed work keeps its time and output reservation.
        let(mut slots,mut flight_hits)=self.actions.flight_admission_budget(&self.movement,&self.impacts,extra,extra_cuts,policy.may_reflect())?;
        let cast_count=self.active.len();let cast_first=if self.cast_wait_policy.is_some()&&cast_count>0{self.cast_cursor%cast_count}else{0};
        for offset in 0..cast_count{let id=self.active[(cast_first+offset)%cast_count];let f=&self.fighters[&id];if f.charge.is_some()||f.target.is_none()||self.actions.pending_receipt(f.token).is_some(){continue;}
            if let Some((need_slots,need_hits))=self.actions.flight_requirement(f.token){if !self.actions.cadence_ready(f.token,f.profile,self.movement.tick().0*50,policy){continue;}
                if need_slots<=slots&&need_hits<=flight_hits{slots-=need_slots;flight_hits-=need_hits;extra+=need_hits;flight_allow[flight_count]=id;flight_count+=1;}}
        }
        flight_allow[..flight_count].sort_unstable();
        }
        let effects=self.actions.check_step(&self.movement,&self.impacts,extra,extra_cuts,policy.may_reflect())?;
        let start=self.movement.tick().0*50;
        self.timeline_room(self.capacity*3+(2+usize::from(policy.may_reflect()))*(self.actions.pending_hit_reservation()+extra+self.actions.flight_hit_reservation())+effects)?;
        self.resolve_attributes();
        self.drain_boundary_effects(start,policy)?;
        for idx in 0..self.active.len(){
            let id=self.active[idx];
            let expire=self.fighters[&id].charge.is_some_and(|c|start>=c.started_ms.saturating_add(u64::from(c.rule.max_hold_ms.get())));
            if expire{
                self.release_charge_state(id);
                self.component_dirty.insert(id);
            }
        }
        let now=self.movement.tick().0;let mut route_requests=0;
        let count=self.active.len();let first=if self.cast_wait_policy.is_some()&&count>0{self.cast_cursor%count}else{0};
        let mut attempts=0;let mut next_cast=first;let mut last_accepted=None;
        for offset in 0..count{
            let index=(first+offset)%count;let id=self.active[index];
            let f=self.fighters.get_mut(&id).unwrap();
            if f.charge.is_some(){
                if self.movement.world().health(f.entity).map_err(ImpactError::from)?.is_depleted(){
                    self.abort_charge_state(id);
                }else{
                    continue;
                }
            }
            let f=self.fighters.get_mut(&id).unwrap();let Some(target)=f.target else{continue;};let token=f.token;
            let alive=self.movement.world().health(f.entity).map_err(ImpactError::from)?.is_depleted()==false;
            let target_alive=self.movement.control_for(target).is_some()&&self.movement.world().health(target).is_ok_and(|h|!h.is_depleted());
            if !alive||!target_alive{
                let entity=f.entity;
                cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,Tick(now*50))?;self.movement.revoke(token)?;
                self.timeline.push(CombatFeedback{tick:Tick(now*50),attacker:entity,target,kind:CombatFeedbackKind::Ended(if alive{CombatEndReason::TargetGone}else{CombatEndReason::AttackerDepleted})});
                clear_target(&mut self.fighters,&mut self.followers,id,if alive{BattlePhase::TargetLost}else{BattlePhase::Dead});
                if alive&&self.is_autonomous(id){let _=self.movement.world.reset_ai_actor_target(entity);}
                continue;
            }
            if self.cast_wait_policy.is_some_and(|p|f.capacity_wait_since.is_some_and(|since|now.saturating_sub(since)>=u64::from(p.maximum_wait_ticks))){
                let entity=f.entity;
                self.movement.revoke(token)?;
                clear_target(&mut self.fighters,&mut self.followers,id,BattlePhase::CapacityExpired);
                if self.is_autonomous(id){let _=self.movement.world.reset_ai_actor_target(entity);}
                continue;
            }
            if now<f.reaction_ready{continue;}
            if self.movement.world.control_state_milliseconds(f.entity,start)?.hard_until.is_some(){continue;}
            // Recheck before chasing, admitting another cast or paying a cost.
            // A changed application rule terminates this intent; it does not
            // wait for permission to return and silently restart an old attack.
            let kind=if self.actions.flight_requirement(token).is_some(){infinite_core::InteractionKind::Projectile{skill:f.profile.skill}}else{infinite_core::InteractionKind::Direct{skill:f.profile.skill}};
            if !policy.permits(self.movement.world(),infinite_core::Interaction{source:f.entity,target,time:infinite_core::InteractionTime::Milliseconds(start),kind}){
                let entity=f.entity;
                // This check describes the chase intent, not a woven skill.
                // The explicit cast revalidates its own skill and aim on release.
                if self.actions.pending_is_auto_attack(token) {
                    cancel_action(&mut self.actions,&self.fighters,&mut self.timeline,token,Tick(start))?;
                }
                self.movement.revoke(token)?;
                let phase = if self.actions.pending_receipt(token).is_some() {
                    BattlePhase::Windup
                } else {
                    BattlePhase::Cancelled
                };
                clear_target(&mut self.fighters,&mut self.followers,id,phase);
                if self.is_autonomous(id){let _=self.movement.world.reset_ai_actor_target(entity);}
                continue;
            }
            // Only this owner mutates actions; the post-step pass clears this
            // phase as soon as its pending cast resolves or is cancelled.
            if f.phase==BattlePhase::Windup{continue;}
            let profile=f.profile;let from=self.movement.world().position(f.entity).map_err(RuntimeError::from)?;let to=self.movement.world().position(target).map_err(RuntimeError::from)?;
            let map=self.movement.world().collision_map().expect("runtime map");
            let direct_windup = if f.area.is_none() && matches!(kind, infinite_core::InteractionKind::Direct { .. }) {
                profile.windup_ms
            } else { 0 };
            let (retreat_speed, contact) = autonomy::pursuit_aim(&self.autonomy, id, &self.movement, target, from, to, direct_windup, profile.range);
            // Direct hits still validate the authored reach at impact. Close
            // enough to finish the windup before a running target leaves it.
            let windup_travel = (u64::from(retreat_speed) * u64::from(direct_windup)).div_ceil(1000);
            let start_range = if contact.is_some() { profile.range }
                else { profile.range - windup_travel.min(u64::from(profile.range / 2)) as u32 };
            let aim = contact.unwrap_or(to);
            let in_range=within_attack_range(from,to,start_range) && contact.is_none_or(|point|within_attack_range(from,point,profile.range));
            let sight=!profile.require_sight||map.segment_is_clear(from,to);
            let rewound_hit=retreat_speed==0&&contact.is_none()&&!in_range&&sight&&self.movement.historical_target_matches(token.id,target,start,|hist_pos|{
                within_attack_range(from,hist_pos,profile.range)&&(!profile.require_sight||map.segment_is_clear(from,hist_pos))
            }).is_some();
            if (in_range&&sight)||rewound_hit{
                self.movement.revoke(token)?;f.route=None;f.route_request=None;
                if let Some(wait)=self.cast_wait_policy{
                    if !self.actions.cadence_ready(token,profile,start,policy){f.phase=BattlePhase::Cooling;continue;}
                    if attempts>=wait.attempts_per_step||(!bounded&&self.actions.flight_requirement(token).is_some()&&flight_allow[..flight_count].binary_search(&id).is_err()){
                        f.capacity_wait_since.get_or_insert(now);f.phase=BattlePhase::WaitingCapacity;continue;
                    }
                    attempts+=1;next_cast=(index+1)%count;
                }else if !bounded&&self.actions.flight_requirement(token).is_some()&&flight_allow[..flight_count].binary_search(&id).is_err(){f.phase=BattlePhase::Cooling;continue;}

                if bounded{
                    let work=self.actions.cast_work(&self.movement,f.area,self.actions.cast_rule(token))?;
                    if work.hits>self.impacts.remaining()||self.timeline.len()+work.timeline>self.timeline_capacity{
                        f.capacity_wait_since.get_or_insert(now);f.phase=BattlePhase::WaitingCapacity;continue;
                    }
                }

                let entity=f.entity;
                let sequence=f.cast_sequence.checked_add(1).ok_or(BattleError::Sequence)?;
                let skill=f.skill.map(|mut skill|{skill.area=f.area;skill});
                let result=self.actions.submit_with_policy(&mut self.movement,token,sequence,target,profile,f.area,skill,policy);
                f.route=None;f.route_request=None;
                match result{
                    Ok(AttackAdmission::Accepted(r))=>{f.capacity_wait_since=None;last_accepted=Some((index+1)%count);f.cast_sequence=sequence;f.cast_command=f.intent_sequence;f.phase=BattlePhase::Windup;self.timeline.push(CombatFeedback{tick:Tick(r.accepted_ms),attacker:entity,target,kind:CombatFeedbackKind::WindupStarted{started_at:Tick(r.accepted_ms),hit_at:Tick(r.due_ms)}});},
                    Err(AttackActionError::FlightFull) if self.cast_wait_policy.is_some()=>{f.capacity_wait_since.get_or_insert(now);f.phase=BattlePhase::WaitingCapacity;},
                    Err(AttackActionError::OutputFull) if bounded=>{f.capacity_wait_since.get_or_insert(now);f.phase=BattlePhase::WaitingCapacity;},
                    Err(AttackActionError::FlightFull|AttackActionError::Cooldown|AttackActionError::Resource(infinite_core::ResourceError::Insufficient)|AttackActionError::Impact(ImpactError::ZeroDamage|ImpactError::OutOfRange|ImpactError::Occluded))=>f.phase=BattlePhase::Cooling,
                    Err(AttackActionError::Impact(ImpactError::TargetUnavailable|ImpactError::SelfTarget|ImpactError::DamageRejected|ImpactError::PolicyDenied|ImpactError::AttackerUnavailable))=>{
                        let phase=if matches!(result,Err(AttackActionError::Impact(ImpactError::AttackerUnavailable))){BattlePhase::Dead}else if matches!(result,Err(AttackActionError::Impact(ImpactError::DamageRejected|ImpactError::PolicyDenied))){BattlePhase::Cancelled}else{BattlePhase::TargetLost};
                        clear_target(&mut self.fighters,&mut self.followers,id,phase);
                        if self.is_autonomous(id){let _=self.movement.world.reset_ai_actor_target(entity);}
                    },
                    Err(AttackActionError::Effect(infinite_core::EffectError::WorkCapacity|infinite_core::EffectError::PerEntityLimit))=>{f.capacity_wait_since.get_or_insert(now);f.phase=BattlePhase::WaitingCapacity;},
                    other=>{other?;unreachable!("new internal cast sequence");}
                }
            }else{
                let motion=self.movement.actors.get(&id).expect("registered mover").phase;
                if retreat_speed != 0 || contact.is_some() {
                // A route ends at a sampled position. Aim inside its perimeter
                // by the distance the target can cover before the next repath.
                let route_travel = u64::from(retreat_speed) * u64::from(self.policy.repath_ticks) * u64::from(infinite_core::DEFAULT_TICK_MS.get()) / 1000;
                let radius = if sight { u64::from(start_range).saturating_sub(route_travel) as u32 } else { 0 };
                let changed=f.route.is_none_or(|(old,radius_before,issued)|radius_before!=radius||(now.saturating_sub(issued)>=u64::from(self.policy.repath_ticks)&&(!within_attack_range(old,aim,self.policy.retarget_distance)||motion==Phase::Arrived)));
                if changed { f.route_request=Some((aim,radius)); }
                } else {
                let target_vel=self.movement.entity_velocity_per_s(target).filter(|&(vx,vy)|vx!=0||vy!=0);
                let radius=if sight{
                    if target_vel.is_some(){((u64::from(profile.range)*3)/4) as u32}else{profile.range}
                }else{0};
                let chase_goal=if let Some((vx,vy))=target_vel{
                    let lx=to.x.saturating_add(((i64::from(vx)*120)/1_000)as i32);
                    let ly=to.y.saturating_add(((i64::from(vy)*120)/1_000)as i32);
                    let cand=GridPosition{x:lx,y:ly};
                    if map.is_walkable(cand)&&map.segment_is_clear(to,cand){cand}else{to}
                }else{
                    to
                };
                let changed=f.route.is_none_or(|(old,radius_before,issued)|{
                    // Loss of sight or an exhausted chase needs immediate action.
                    // Velocity changes alone must respect the shared replan budget.
                    (radius_before != 0 && !sight)
                        || (target_vel.is_some() && motion == Phase::Arrived)
                        || (now.saturating_sub(issued) >= u64::from(self.policy.repath_ticks)
                            && (radius_before != radius || motion == Phase::Arrived
                                || !within_attack_range(old, chase_goal, self.policy.retarget_distance)))
                });
                if changed{f.route_request=Some((chase_goal,radius));f.phase=BattlePhase::WaitingRoute;}
                }
                if f.route_request.is_some() { f.phase=BattlePhase::WaitingRoute; }
                else{f.phase=match motion{Phase::Failed|Phase::Blocked=>BattlePhase::Unreachable,Phase::Waiting=>BattlePhase::WaitingRoute,_=>BattlePhase::Chasing};}
                route_requests+=usize::from(f.route_request.is_some());
            }
        }
        self.cast_cursor=last_accepted.unwrap_or(next_cast);
        // Round-robin route updates share the existing bounded navigation FIFO.
        let len=self.active.len();let mut issued=0;let mut next=self.route_cursor;
        for offset in 0..if route_requests==0{0}else{len}{let index=(self.route_cursor+offset)%len;let id=self.active[index];let f=self.fighters.get_mut(&id).unwrap();
            if let Some((goal,radius))=f.route_request.take(){self.movement.server_route(f.token,goal,radius)?;f.route=Some((goal,radius,now));f.phase=BattlePhase::Chasing;issued+=1;next=(index+1)%len;if issued==self.policy.route_updates_per_step{break;}}
        }
        self.route_cursor=next;
        let fighters=&mut self.fighters;let followers=&mut self.followers;let timeline=&mut self.timeline;
        let autonomy=&mut self.autonomy;let active=&mut self.active;
        let report=self.actions.step_observed(&mut self.movement,&mut self.impacts,policy,|frame,observation,actions,obs_policy|{
            if let crate::attack_actions::ActionObservation::Control(notice)=&observation{control::react(frame,actions,fighters,followers,timeline,notice);return;}
            let target=match &observation{crate::attack_actions::ActionObservation::Attack(r)=>r.target,crate::attack_actions::ActionObservation::Effect(e)=>e.target,crate::attack_actions::ActionObservation::Flight(e)=>e.target,crate::attack_actions::ActionObservation::Control(_)=>unreachable!()};
            let owner=frame.runtime.control_for(target);
            let hit_impact=match &observation{
                crate::attack_actions::ActionObservation::Attack(r)=>r.result.as_ref().ok().copied(),
                crate::attack_actions::ActionObservation::Flight(h)=>Some(**h),
                _=>None,
            };
            let reaction=hit_impact.filter(|h|h.reflected.is_some());
            let reaction_owner=reaction.and_then(|h|frame.runtime.control_for(h.attacker));
            let first=timeline.len();
            let mut deferred_stops=Vec::new();
            observe_action(fighters,followers,timeline,actions,observation,owner,reaction_owner,Some(&mut frame.runtime.world),|token|deferred_stops.push(token));
            if let Some(impact)=hit_impact{
                if impact.displaced.is_some_and(|d|d.after!=d.before)&&!impact.outcome.health.depleted(){
                    if let Some(tok)=owner{
                        if let Some(f)=fighters.get_mut(&tok.id){
                            f.route=None;
                            f.route_request=None;
                            f.buffered_move=None;
                            if let Some(c)=&mut f.charge{
                                c.buffered_move=None;
                            }
                        }
                        if impact.displaced_interrupt{
                            let at_ms=(frame.tick().0-1)*50+u64::from(frame.offset_micros()/1000);
                            cancel_action(actions,fighters,timeline,tok,Tick(at_ms)).expect("bound displaced target");
                            if let Some(f)=fighters.get_mut(&tok.id){
                                f.charge=None;
                            }
                            if let Some(a)=frame.runtime.actors.get_mut(&tok.id){
                                a.charge_bps=10_000;
                            }
                        }
                    }
                }
            }
            if let Some(tok)=owner{
                if fighters.get(&tok.id).is_some_and(|f|f.phase==BattlePhase::Dead){
                    if let Some(a)=frame.runtime.actors.get_mut(&tok.id){a.charge_bps=10_000;}
                }
            }
            if let Some(tok)=reaction_owner{
                if fighters.get(&tok.id).is_some_and(|f|f.phase==BattlePhase::Dead){
                    if let Some(a)=frame.runtime.actors.get_mut(&tok.id){a.charge_bps=10_000;}
                }
            }
            for tok in deferred_stops{frame.stop(tok).expect("reserved follower cohort");}
            let at=(frame.tick().0-1)*50+u64::from(frame.offset_micros()/1000);
            control::sync_speed(frame.runtime,target,at);
            let hit=timeline.get(first).copied();
            if let Some(token)=autonomy::react(autonomy,&mut frame.runtime.world,&frame.runtime.entity_controls,obs_policy,hit,owner,fighters,active,followers,timeline,actions){frame.stop(token).expect("reserved injury reaction");}
            if let Some(reaction)=reaction{
                control::sync_speed(frame.runtime,reaction.attacker,at);
                let hit=timeline.get(first+1).copied();
                if let Some(token)=autonomy::react(autonomy,&mut frame.runtime.world,&frame.runtime.entity_controls,obs_policy,hit,reaction_owner,fighters,active,followers,timeline,actions){frame.stop(token).expect("reserved reflected injury reaction");}
            }
        })?;
        self.movement.world.resolve_shields_milliseconds(infinite_core::MAX_SHIELD_WORK,&mut self.shield_expired)?;
        for expired in &self.shield_expired{if let Some(token)=self.movement.control_for(expired.target){self.component_dirty.insert(token.id);}}
        let mut compact=false;
        for &id in &self.active{
            let f=self.fighters.get_mut(&id).unwrap();
            if f.target.is_none()&&f.charge.is_none()&&self.actions.pending_receipt(f.token).is_none(){
                self.actions.cancel(f.token)?;
                if f.phase==BattlePhase::Windup{f.phase=BattlePhase::Cooling;self.component_dirty.insert(id);}
                f.listed=false;compact=true;
            }else if f.phase==BattlePhase::Windup&&self.actions.pending_receipt(f.token).is_none(){
                f.phase=BattlePhase::Cooling;self.component_dirty.insert(id);
            }
        }
        if compact{
            let next_id=(0..self.active.len()).map(|offset|self.active[(self.cast_cursor+offset)%self.active.len()]).find(|id|self.fighters[id].listed);
            self.active.retain(|id|self.fighters[id].listed);
            self.cast_cursor=next_id.and_then(|id|self.active.iter().position(|other|*other==id)).unwrap_or(0);
        }
        self.step_npc_lifecycle()?;
        Ok(report)
    }
}
impl MovementRuntime{
    fn stop_server_motion(&mut self,token:ControlToken)->Result<(),RuntimeError>{
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        self.world.stop_moving(a.entity)?;a.intent=Input::Stop;a.phase=Phase::Cancelled;a.remainder=Default::default();a.prefix_legs.clear();a.catchup_backlog_us=0;Ok(())
    }
    fn server_route(&mut self,token:ControlToken,goal:GridPosition,radius:u32)->Result<(),RuntimeError>{
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        if a.intent==Input::RouteGoal(goal)&&a.route_radius==radius&&!matches!(a.phase,Phase::Cancelled|Phase::Failed|Phase::Blocked){return Ok(());}
        let preserve_route_carry=matches!(a.intent,Input::RouteGoal(_)|Input::Goal(_))
            &&matches!(a.phase,Phase::Running|Phase::Waiting);
        if !preserve_route_carry{
            self.world.stop_moving(a.entity)?;
        }
        a.pending=None;a.pending_burst.clear();a.prefix_legs.clear();a.catchup_backlog_us=0;
        a.intent=Input::RouteGoal(goal);a.route_radius=radius;
        if !preserve_route_carry{a.phase=Phase::Waiting;}
        a.remainder=Default::default();
        if !a.nav_queued{self.navigation.push_back(token.id);a.nav_queued=true;}
        self.ensure_moving_controller(token.id);
        Ok(())
    }
}

fn observe_action(fighters:&mut BTreeMap<u64,Fighter>,followers:&mut BTreeMap<TargetKey,Vec<u64>>,timeline:&mut Vec<CombatFeedback>,actions:&mut AttackActions,observation:crate::attack_actions::ActionObservation<'_>,owner:Option<ControlToken>,reaction_owner:Option<ControlToken>,mut world:Option<&mut infinite_core::World>,mut stop:impl FnMut(ControlToken)){
    use crate::attack_actions::ActionObservation;
    let (at,attacker,target,health,reflected)=match observation{
        ActionObservation::Control(_)=>return,
        ActionObservation::Attack(resolution)=>{
            let at=Tick(resolution.request.due_ms);
            let Ok(hit)=&resolution.result else{
                let f=&fighters[&resolution.attacker.id];
                if resolution.target!=f.entity{
                    timeline.push(CombatFeedback{tick:at,attacker:f.entity,target:resolution.target,kind:CombatFeedbackKind::WindupCancelled{started_at:Tick(resolution.request.accepted_ms)}});
                }
                return;
            };
            (at,hit.attacker,hit.target,hit.outcome.health,hit.reflected.map(|r|r.health))
        },
        ActionObservation::Flight(hit)=>(Tick((hit.tick.0-1)*50+u64::from(hit.offset_micros/1000)),hit.attacker,hit.target,hit.outcome.health,hit.reflected.map(|r|r.health)),
        ActionObservation::Effect(event)=>{
            if control::record_end(timeline,event){return;}
            let infinite_core::EffectEventKind::Health{kind:infinite_core::PeriodicKind::Damage,outcome}=event.kind else{return;};
            (event.scheduled_at,event.source,event.target,outcome,None)
        }
    };
    timeline.push(CombatFeedback{tick:at,attacker,target,kind:CombatFeedbackKind::Hit{damage:health.before.current.saturating_sub(health.after.current),remaining:health.after.current}});
    if let Some(reflected)=reflected{timeline.push(CombatFeedback{tick:at,attacker:target,target:attacker,kind:CombatFeedbackKind::ReflectedHit{damage:reflected.before.current.saturating_sub(reflected.after.current),remaining:reflected.after.current}});}
    if health.depleted(){finish_death(fighters,followers,timeline,actions,owner,target,at,world.as_deref_mut(),&mut stop);}
    if reflected.is_some_and(|h|h.depleted()){finish_death(fighters,followers,timeline,actions,reaction_owner,attacker,at,world,&mut stop);}
}
fn finish_death(fighters:&mut BTreeMap<u64,Fighter>,followers:&mut BTreeMap<TargetKey,Vec<u64>>,timeline:&mut Vec<CombatFeedback>,actions:&mut AttackActions,owner:Option<ControlToken>,target:EntityId,at:Tick,world:Option<&mut infinite_core::World>,stop:&mut impl FnMut(ControlToken)){
    if let Some(owner)=owner{
        if let Some(f)=fighters.get_mut(&owner.id){
            f.allow_depleted_movement = false;
            f.charge=None;
            f.buffered_move=None;
        }
        if let Some(f) = fighters.get(&owner.id) {
            // The actor can be casting without an auto-attack lock.
            cancel_action(actions, fighters, timeline, owner, at).expect("bound action owner");
            if let Some(target) = f.target {
                timeline.push(CombatFeedback { tick: at, attacker: f.entity, target,
                    kind: CombatFeedbackKind::Ended(CombatEndReason::AttackerDepleted) });
            }
        }
        clear_target(fighters,followers,owner.id,BattlePhase::Dead);
    }
    lose_target(fighters, followers, timeline, actions, target, at,
        CombatEndReason::TargetDepleted, world, stop);
}

fn lose_target(
    fighters: &mut BTreeMap<u64, Fighter>, followers: &mut BTreeMap<TargetKey, Vec<u64>>,
    timeline: &mut Vec<CombatFeedback>, actions: &mut AttackActions, target: EntityId,
    at: Tick, reason: CombatEndReason, mut world: Option<&mut infinite_core::World>,
    stop: &mut impl FnMut(ControlToken),
) {
    // Cancel only windups that actually locked this entity. Released flights
    // have already left the queue and keep their own settlement rules.
    loop {
        let Some(id) = actions.locked_casters(target).next() else { break; };
        let token = fighters[&id].token;
        cancel_action(actions, fighters, timeline, token, at)
            .expect("bound explicit caster").expect("indexed pending cast");
        let f = fighters.get_mut(&id).unwrap();
        f.phase = if f.target.is_some() { BattlePhase::Cooling } else { BattlePhase::TargetLost };
    }
    for id in followers.remove(&key(target)).unwrap_or_default() {
        let token = fighters[&id].token;
        if actions.pending_is_auto_attack(token) {
            cancel_action(actions, fighters, timeline, token, at).expect("bound follower");
        }
        // An unrelated paid cast may still be in its windup.
        let phase = if actions.pending_receipt(token).is_some() {
            BattlePhase::Windup
        } else {
            BattlePhase::TargetLost
        };
        clear_target(fighters, followers, id, phase);
        let entity = fighters[&id].entity;
        if let Some(w) = world.as_deref_mut() { let _ = w.reset_ai_actor_target(entity); }
        timeline.push(CombatFeedback { tick: at, attacker: entity, target,
            kind: CombatFeedbackKind::Ended(reason) });
        stop(token);
    }
}

#[path="battle_components.rs"] mod components;

#[path="hit_status.rs"] pub(crate) mod hit_status;

#[path="autonomy.rs"] pub(crate) mod autonomy;

#[path="npc_lifecycle.rs"] pub(crate) mod npc_lifecycle;

#[path="dormancy.rs"] pub(crate) mod dormancy;
#[path="control.rs"] pub(crate) mod control;

