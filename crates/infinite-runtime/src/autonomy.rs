//! Autonomous NPC decisions feed the same command/cadence/navigation owner as
//! player actions. No World combat phase or second movement integrator runs.
use std::{collections::{BTreeMap,BTreeSet},num::NonZeroU32};
use infinite_core::{AiEvent,AiMode,AiReport,AiSenses,AiSystem,AiError,CombatFeedbackKind,CombatQueryBudget,EntityId,Tick};
use super::{BattleRuntime,BattleError,BattleInput,ControlToken};

#[derive(Clone,Copy,Debug)]
pub struct AutonomyConfig{pub visits_per_step:usize,pub query_work_per_step:u32,pub cell_size:NonZeroU32}
impl Default for AutonomyConfig{fn default()->Self{Self{visits_per_step:256,query_work_per_step:65536,cell_size:NonZeroU32::new(4096).unwrap()}}}
#[derive(Clone,Copy,Debug)]
pub struct ThreatRejection{pub actor:EntityId,pub source:EntityId,pub damage:u32,pub error:AiError}
#[derive(Clone,Copy)]
struct Monster{token:ControlToken,senses:AiSenses,pursue_moving_targets:bool}
pub(super) struct Autonomy{
    system:AiSystem,config:AutonomyConfig,monsters:BTreeMap<u64,Monster>,targets:BTreeSet<(u32,u32)>,
    events:Vec<AiEvent>,report:Option<AiReport>,
    pub(super) threat_rejections:Vec<ThreatRejection>,
}
fn key(e:EntityId)->(u32,u32){(e.index,e.generation)}

/// A running target can cover most of a melee monster's reach during a long
/// swing. Predict a navigation goal only; damage still uses both real positions.
pub(super) fn pursuit_aim(ai: &Option<Autonomy>, actor: u64, movement: &crate::MovementRuntime,
    target: EntityId, from: infinite_core::GridPosition, to: infinite_core::GridPosition,
    windup_ms: u32, range: u32) -> (u32, Option<infinite_core::GridPosition>) {
    if !ai.as_ref().and_then(|ai| ai.monsters.get(&actor)).is_some_and(|npc| npc.pursue_moving_targets) { return (0, None); }
    let Some(controller) = movement.control_for(target).and_then(|token| movement.actors.get(&token.id)) else { return (0, None); };
    if controller.phase != crate::Phase::Running { return (0, None); }
    let pursuer = &movement.actors[&actor];
    if !pursuer.enabled || pursuer.effective_speed() == 0 { return (0, None); }
    let (dx, dy) = match controller.intent {
        crate::Input::Direction {x, y} => (i64::from(x), i64::from(y)),
        crate::Input::Goal(goal) | crate::Input::RouteGoal(goal) =>
            (i64::from(goal.x) - i64::from(to.x), i64::from(goal.y) - i64::from(to.y)),
        _ => return (0, None),
    };
    let outward = i128::from(i64::from(to.x) - i64::from(from.x)) * i128::from(dx)
        + i128::from(i64::from(to.y) - i64::from(from.y)) * i128::from(dy);
    let speed = u32::from(controller.effective_speed());
    let retreat = if outward > 0 { speed } else { 0 };
    let travel = (u64::from(speed) * u64::from(windup_ms)).div_ceil(1000);
    if pursuer.effective_speed() <= controller.effective_speed() || travel <= u64::from(range / 2)
        || travel > 2 * u64::from(range) || (dx == 0 && dy == 0)
        || !infinite_core::within_attack_range(from, to, range.saturating_mul(2)) {
        return (retreat, None);
    }
    let length = (dx as f64).hypot(dy as f64);
    let mut fraction = travel as f64 / length;
    if !matches!(controller.intent, crate::Input::Direction { .. }) { fraction = fraction.min(1.0); }
    let lead = infinite_core::GridPosition {
        x: (f64::from(to.x) + dx as f64 * fraction).round() as i32,
        y: (f64::from(to.y) + dy as f64 * fraction).round() as i32,
    };
    if movement.world.collision_map().expect("runtime map").segment_is_clear(to, lead) {
        (speed, Some(lead))
    } else { (retreat, None) }
}
/// Called exactly once at the shared hit observation point, after the HP event
/// is journaled. Intent changes are trusted reactions, not client command ACKs.
pub(super) fn react<P:infinite_core::InteractionPolicy+?Sized>(
    ai:&mut Option<Autonomy>,world:&mut infinite_core::World,controls:&[Option<crate::EntityControl>],policy:&P,
    event:Option<infinite_core::CombatFeedback>,owner:Option<ControlToken>,
    fighters:&mut BTreeMap<u64,super::Fighter>,active:&mut Vec<u64>,followers:&mut BTreeMap<super::TargetKey,Vec<u64>>,
    timeline:&mut Vec<infinite_core::CombatFeedback>,actions:&mut crate::AttackActions,
)->Option<ControlToken>{
    let (Some(ai),Some(event),Some(owner))=(ai,event,owner)else{return None;};
    let (CombatFeedbackKind::Hit{damage,remaining}|CombatFeedbackKind::ReflectedHit{damage,remaining})=event.kind else{return None;};
    if damage==0||remaining==0||!ai.targets.contains(&key(event.attacker)){return None;}
    let monster=ai.monsters.get(&owner.id)?;if monster.token!=owner{return None;}
    let f_meta=fighters.get(&owner.id)?;
    let area_rule=f_meta.area;
    let skill_id=f_meta.profile.skill;
    let is_flight=actions.flight_requirement(owner).is_some();
    let kind=if is_flight{infinite_core::InteractionKind::Projectile{skill:skill_id}}else{infinite_core::InteractionKind::Direct{skill:skill_id}};
    let at_ms=event.tick.0;
    let decision=match world.react_ai_damage_filtered(event.target,event.attacker,damage,Tick(event.tick.0/50),|w,actor,candidate|{
        if crate::control_in_table(controls,candidate).is_none(){return false;}
        if area_rule.is_some_and(|rule|!actions.area_eligible(candidate,rule)){return false;}
        policy.permits(w,infinite_core::Interaction{source:actor,target:candidate,time:infinite_core::InteractionTime::Milliseconds(at_ms),kind})
    }){
        Ok(event)=>event,
        Err(error)=>{ai.threat_rejections.push(ThreatRejection{actor:event.target,source:event.attacker,damage,error});return None;}
    }?;
    let target=if decision.after.controlled{None}else{decision.after.target};
    if fighters[&owner.id].target==target{return None;}
    super::cancel_action(actions,fighters,timeline,owner,event.tick).expect("registered autonomous action");
    super::clear_target(fighters,followers,owner.id,super::BattlePhase::WaitingRoute);
    let f=fighters.get_mut(&owner.id).unwrap();f.profile.range=monster.senses.attack_range;
    if let Some(skill)=&mut f.skill{skill.profile.range=f.profile.range;}
    // Retarget now; the ordinary next interval owns new casts/navigation.
    f.reaction_ready=event.tick.0/50+1;f.target=target;
    if let Some(target)=target{
        if !f.listed{active.push(owner.id);f.listed=true;}
        followers.entry(key(target)).or_default().push(owner.id);
    }else{f.phase=super::BattlePhase::Cancelled;}
    Some(owner)
}
impl BattleRuntime{
    pub(super) fn adopt_monster(&mut self,token:ControlToken,senses:AiSenses){
        if let Some(a)=self.movement.actors.get_mut(&token.id){a.is_autonomous=true;}
        self.autonomy.as_mut().expect("autonomy preflight").monsters.insert(token.id,Monster{token,senses,pursue_moving_targets:false});
    }
    pub(super) fn forget_monster(&mut self,token:ControlToken,entity:EntityId){
        if let Some(a)=self.movement.actors.get_mut(&token.id){a.is_autonomous=false;}
        if let Some(ai)=&mut self.autonomy{ai.monsters.remove(&token.id);ai.targets.remove(&key(entity));}
    }
    pub fn enable_autonomy(&mut self,config:AutonomyConfig)->Result<(),BattleError>{
        if self.autonomy.is_some()||config.visits_per_step==0||config.visits_per_step>infinite_core::MAX_AI_WORK||config.query_work_per_step==0{return Err(BattleError::Configuration);}
        self.actions.reaction_queries=true;
        self.autonomy=Some(Autonomy{system:AiSystem::new(config.cell_size),config,monsters:BTreeMap::new(),targets:BTreeSet::new(),events:Vec::new(),report:None,threat_rejections:Vec::new()});Ok(())
    }
    /// For freshly activated autonomous actors, the application can choose whether their
    /// locally generated commands share the grace granted to remote player inputs.
    pub fn set_initial_npc_cadence_grace(&mut self, token:ControlToken, grace:infinite_core::CadenceGrace)->Result<(),BattleError>{
        if !self.autonomy.as_ref().is_some_and(|a|a.monsters.get(&token.id).is_some_and(|m|m.token==token)){
            return Err(BattleError::Identity);
        }
        let cadence=self.actions.player_cadence(token)?;
        if cadence.last_skill().is_some(){return Err(BattleError::Configuration);}
        *cadence=infinite_core::ActionCadence::new(grace);
        Ok(())
    }
    pub fn register_monster(&mut self,token:ControlToken,senses:AiSenses)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;let f=self.fighters.get(&token.id).ok_or(BattleError::Unknown)?;
        if f.target.is_some()||f.profile.range!=senses.attack_range||self.autonomy.is_none(){return Err(BattleError::Configuration);}
        self.movement.world.register_ai_decision_actor(entity,senses)?;
        if let Some(a)=self.movement.actors.get_mut(&token.id){a.is_autonomous=true;}
        self.autonomy.as_mut().unwrap().monsters.insert(token.id,Monster{token,senses,pursue_moving_targets:false});Ok(())
    }
    /// Mobile attackers may approach inside the sampled range perimeter while
    /// their target is running away. Scripted or stationary actors can retain
    /// their authored stand-off behavior.
    pub fn enable_moving_target_pursuit(&mut self, token: ControlToken) -> Result<(), BattleError> {
        let npc = self.autonomy.as_mut().and_then(|ai| ai.monsters.get_mut(&token.id))
            .filter(|npc| npc.token == token).ok_or(BattleError::Identity)?;
        npc.pursue_moving_targets = true;
        Ok(())
    }
    /// Trusted application seed, accepted only before this actor's first AI
    /// decision. Target validity and leash are resolved before any action runs.
    pub fn seed_monster_target(&mut self,token:ControlToken,target:EntityId,entered_aggro:bool)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;
        if !self.is_autonomous(token.id)||self.fighters[&token.id].target.is_some(){return Err(BattleError::Configuration);}
        self.movement.world.seed_ai_initial_target(entity,target,entered_aggro)?;Ok(())
    }
    /// Application supplies same-map alive/loading/ghost/faction eligibility.
    /// Health and generation are revalidated by both perception and execution.
    pub fn set_perception_target(&mut self,token:ControlToken,eligible:bool)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;let ai=self.autonomy.as_mut().ok_or(BattleError::Configuration)?;
        if ai.targets.contains(&key(entity)){self.movement.world.set_ai_target_eligible(entity,eligible)?;}
        else{self.movement.world.register_ai_target(entity,eligible)?;ai.targets.insert(key(entity));}
        if !eligible{
            let affected:Vec<_>=self.followers.get(&key(entity)).into_iter().flatten().filter_map(|id|ai.monsters.get(id).copied()).collect();
            for actor in affected{self.submit_monster(actor.token,BattleInput::CancelAttack)?;}
        }
        Ok(())
    }
    /// The aura owner supplies its already accumulated bonus and absolute tick
    /// deadline; querying never manufactures additional threat.
    pub fn set_monster_bonus(&mut self,actor:ControlToken,target:ControlToken,amount:u64,until:Tick)->Result<(),BattleError>{
        let entity=self.bound_entity(actor)?;let target=self.bound_entity(target)?;
        self.movement.world.set_ai_bonus_threat(entity,target,amount,until)?;Ok(())
    }
    pub fn autonomy_report(&self)->Option<AiReport>{self.autonomy.as_ref().and_then(|a|a.report)}
    pub fn autonomy_events(&self)->&[AiEvent]{self.autonomy.as_ref().map_or(&[],|a|a.events.as_slice())}
    pub fn threat_rejections(&self)->&[ThreatRejection]{self.autonomy.as_ref().map_or(&[],|a|a.threat_rejections.as_slice())}
    fn submit_monster_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,token:ControlToken,input:BattleInput,policy:&mut P)->Result<(),BattleError>{
        let next=self.fighters[&token.id].last.map_or(Some(1),|(_,r)|r.sequence.checked_add(1)).ok_or(BattleError::Sequence)?;
        self.submit_with_policy(token,next,input,policy)?;Ok(())
    }
    fn submit_monster(&mut self,token:ControlToken,input:BattleInput)->Result<(),BattleError>{
        self.submit_monster_with_policy(token,input,&mut infinite_core::OpenInteractions)
    }
    #[allow(dead_code)]
    pub(super) fn step_autonomy(&mut self)->Result<(),BattleError>{
        self.step_autonomy_with_policy(&mut infinite_core::OpenInteractions)
    }
    pub(super) fn step_autonomy_with_policy<P:infinite_core::InteractionPolicy+?Sized>(&mut self,policy:&mut P)->Result<(),BattleError>{
        if self.autonomy.is_none(){return Ok(());}
        self.timeline_room(self.capacity*2)?;
        let now_ms=self.movement.tick().0.saturating_mul(50);
        {
            let ai=self.autonomy.as_mut().unwrap();
            let controls=&self.movement.entity_controls;
            let fighters=&self.fighters;
            let actions=&self.actions;
            let policy_ref=&*policy;
            ai.report=Some(ai.system.resolve_filtered(
                &mut self.movement.world,
                ai.config.visits_per_step,
                &mut CombatQueryBudget::new(ai.config.query_work_per_step),
                &mut ai.events,
                |world,actor,candidate|{
                    if crate::control_in_table(controls,candidate).is_none(){return false;}
                    let Some(actor_token)=crate::control_in_table(controls,actor)else{return false;};
                    let Some(f)=fighters.get(&actor_token.id)else{return false;};
                    if f.area.is_some_and(|rule|!actions.area_eligible(candidate,rule)){return false;}
                    let kind=if actions.flight_requirement(actor_token).is_some(){
                        infinite_core::InteractionKind::Projectile{skill:f.profile.skill}
                    }else{
                        infinite_core::InteractionKind::Direct{skill:f.profile.skill}
                    };
                    policy_ref.permits(world,infinite_core::Interaction{
                        source:actor,
                        target:candidate,
                        time:infinite_core::InteractionTime::Milliseconds(now_ms),
                        kind,
                    })
                },
            )?);
        }
        let event_count=self.autonomy.as_ref().unwrap().events.len();
        for index in 0..event_count{
            let event=self.autonomy.as_ref().unwrap().events[index];
            let Some(token)=self.movement.control_for(event.actor)else{continue;};
            let Some(monster)=self.autonomy.as_ref().unwrap().monsters.get(&token.id).copied()else{continue;};
            if monster.token!=token{continue;}
            let stop=event.after.controlled||event.after.target.is_none()||event.after.mode==AiMode::Dead;
            if stop{
                if self.fighters[&token.id].target.is_some(){self.submit_monster_with_policy(token,BattleInput::CancelAttack,policy)?;}
                continue;
            }
            if event.before.mode==AiMode::Attacking&&event.after.mode==AiMode::Chasing&&self.fighters[&token.id].target.is_some(){
                self.submit_monster_with_policy(token,BattleInput::CancelAttack,policy)?;
            }
            let range=if event.after.mode==AiMode::Attacking{monster.senses.attack_break_range}else{monster.senses.attack_range};
            let f=self.fighters.get_mut(&token.id).unwrap();f.profile.range=range;if let Some(skill)=&mut f.skill{skill.profile.range=range;}
            if f.target!=event.after.target{
                match self.submit_monster_with_policy(token,BattleInput::Attack(event.after.target.unwrap()),policy){
                    Ok(())=>{}
                    Err(
                        BattleError::PolicyDenied
                        | BattleError::Controlled
                        | BattleError::Dead
                        | BattleError::Impact(crate::ImpactError::TargetUnavailable|crate::ImpactError::AttackerUnavailable|crate::ImpactError::SelfTarget),
                    )=>{
                        if self.fighters[&token.id].target.is_some(){
                            let _=self.submit_monster_with_policy(token,BattleInput::CancelAttack,policy);
                        }
                        let _=self.movement.world.reset_ai_actor_target(event.actor);
                    }
                    Err(e)=>return Err(e),
                }
            }
        }
        Ok(())
    }

}
impl BattleRuntime{
    pub(super) fn is_autonomous(&self,id:u64)->bool{self.autonomy.as_ref().is_some_and(|a|a.monsters.contains_key(&id))}
    pub fn unregister_monster(&mut self,token:ControlToken)->Result<(),BattleError>{
        let entity=self.bound_entity(token)?;
        if !self.is_autonomous(token.id){return Err(BattleError::Configuration);}
        if self.fighters[&token.id].target.is_some(){self.submit_monster(token,BattleInput::CancelAttack)?;}
        self.movement.world.unregister_ai_actor(entity)?;
        if let Some(a)=self.movement.actors.get_mut(&token.id){a.is_autonomous=false;}
        self.autonomy.as_mut().unwrap().monsters.remove(&token.id);Ok(())
    }
    pub(super) fn disable_autonomy_identity(&mut self,token:ControlToken)->Result<(),BattleError>{
        if self.autonomy.is_none(){return Ok(());}
        let entity=self.bound_entity(token)?;
        if self.autonomy.as_ref().unwrap().targets.contains(&key(entity)){self.set_perception_target(token,false)?;}
        if self.is_autonomous(token.id){self.unregister_monster(token)?;}
        Ok(())
    }
    pub fn autonomy_retained_payload_bytes(&self)->usize{
        self.autonomy.as_ref().map_or(0,|a|a.system.retained_payload_bytes()+self.movement.world.ai_retained_payload_bytes()
            +a.monsters.len()*std::mem::size_of::<(u64,Monster)>()+a.targets.len()*std::mem::size_of::<(u32,u32)>()
            +a.events.capacity()*std::mem::size_of::<AiEvent>()+a.threat_rejections.capacity()*std::mem::size_of::<ThreatRejection>())
    }
}
