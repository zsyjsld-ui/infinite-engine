//! Single-owner simulation. Transport supplies authenticated identities, never
//! client elapsed time, speed, position corrections or authoritative checkpoints.
#![forbid(unsafe_code)]

use std::{collections::{BTreeMap, VecDeque}, num::NonZeroU16};
use infinite_core::{CollisionMap, DEFAULT_TICK_MS, DirectionRemainder, EntityId,
    GridPosition, MovementStatus, NavigationStatus, RouteCheckpoint, Tick, World,
    WorldError, slide_integer};
mod frame;
pub use frame::{MovementFrame,INTERVAL_MICROS,MAX_FRAME_CUTS,MAX_FRAME_QUERIES};
mod impact;
pub use impact::{Impact,ImpactError,ImpactLog,TimedImpact,ImpactDamage,MAX_IMPACT_EVENTS};
mod attack_actions;
mod area_attack;
mod ability;
mod flights;
pub use flights::{ProjectileRule,ProjectileMode,ProjectileVolley,Pellet,MAX_VOLLEY_PELLETS,MAX_RUNTIME_PROJECTILES};
pub use ability::{AttackSkill,PhysicalSkill,BuffSkill,ShieldSkill,BattleSkill,TreatmentSkill,TimedTreatment};
#[cfg(test)]
mod area_bench;
pub use area_attack::{AreaRule,AreaShape,AreaError};
pub use attack_actions::{AttackActions,AttackActionError,AttackAdmission,AttackReceipt,AttackResolution,TargetedAttack};
mod battle;
pub use battle::{OfflinePlayer,BattleRuntime,BattleError,BattleInput,BattleReceipt,BattlePhase,BattleView,ChasePolicy,CastWaitPolicy,
    CastCommand,ChargeStage,ChargeRule,ChargeState};

pub type ControllerId = u64;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlToken { pub id: ControllerId, pub epoch: u64 }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input { Stop, Direction { x: i16, y: i16 }, Goal(GridPosition), KeepAlive,
    /// A committed destination, independent of the held-input lease. Session
    /// revocation, Stop and relocation still retire this movement normally.
    RouteGoal(GridPosition) }
impl Input {
    pub fn goal(self)->Option<GridPosition>{match self{Self::Goal(p)|Self::RouteGoal(p)=>Some(p),_=>None}}
    /// Changing only a route's lease policy must retain its cursor and work.
    pub fn same_motion(self,other:Self)->bool{self==other||self.goal().is_some_and(|p|Some(p)==other.goal())}
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase { Idle, Waiting, Running, Arrived, Blocked, Failed, Cancelled, Paused }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission { Queued, Duplicate, RetiredMotion }
#[derive(Debug)]
pub enum RuntimeError { Configuration, Capacity, UnknownController, Epoch, Sequence, Direction, MotionRevision, IntervalTime, IntervalBudget, World(WorldError), Health(infinite_core::HealthError) }
impl From<WorldError> for RuntimeError { fn from(e:WorldError)->Self { Self::World(e) } }

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub max_controllers: usize,
    pub commands_per_tick: usize,
    pub navigation_work: u32,
    /// Held-input expiration is checked at the beginning of an interval.
    pub lease_ticks: u32,
    pub arrival_radius: u32,
}
impl Default for Config {
    fn default()->Self { Self { max_controllers:1024, commands_per_tick:1024,
        navigation_work:8192, lease_ticks:20, arrival_radius:80 } }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActorView {
    pub controller:ControllerId, pub entity:EntityId, pub epoch:u64,
    pub received_seq:u64, pub processed_seq:u64, pub intent_seq:u64,
    pub tick:Tick, pub position:GridPosition, pub phase:Phase, pub speed:u16, pub input:Input,
    pub direction_remainder:DirectionRemainder, pub arrival_radius:u32, pub lease_left:u32,
    pub motion_revision:u32,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct StepReport { pub commands:usize, pub pending:usize, pub moved:usize,
    pub waiting:usize, pub expired:usize, pub navigation_work:u32, pub slide_queries:u64,
    pub interval_cuts:u16,pub interval_queries:u32 }

struct Controller {
    entity:EntityId, epoch:u64, speed:u16, enabled:bool,control_bps:u16,charge_bps:u16,
    received:u64, processed:u64, intent_seq:u64, last_input:Option<Input>,
    last_tick:u64, queued:bool, nav_queued:bool, pending:Option<(u64,Input)>,
    intent:Input, phase:Phase, remainder:DirectionRemainder,
    // Per-interval accounting only; World remains the sole live position store.
    integrated_tick:u64,integrated_micros:u32,interval_moved:bool,
    moving_slot:Option<usize>,
    route_radius:u32,
}
#[derive(Clone,Copy)]
pub(crate) struct EntityControl{generation:u32,token:ControlToken}
pub(crate) fn control_in_table(controls:&[Option<EntityControl>],entity:EntityId)->Option<ControlToken>{
    let binding=controls.get(entity.index as usize)?.as_ref()?;
    if binding.generation!=entity.generation{return None;}
    Some(binding.token)
}
impl Controller{
    fn effective_speed(&self)->u16{
        let controlled=(u64::from(self.speed)*u64::from(self.control_bps))/10_000;
        ((controlled*u64::from(self.charge_bps))/10_000).min(u64::from(u16::MAX)) as u16
    }
}

/// World is the only position store. The controller holds intention/lease data,
/// not a second actor state to copy into World each frame. No socket or disk IO.
pub struct MovementRuntime {
    config:Config, world:World, actors:BTreeMap<ControllerId,Controller>,
    commands:VecDeque<ControllerId>, navigation:VecDeque<ControllerId>,
    entity_controls:Vec<Option<EntityControl>>,
    pub(crate) moving_controllers:Vec<ControllerId>,
}
impl MovementRuntime {
    pub fn new(map:CollisionMap,config:Config)->Result<Self,RuntimeError> {
        if config.max_controllers==0||config.max_controllers>65536||config.commands_per_tick==0
            ||config.commands_per_tick>config.max_controllers||config.navigation_work<8192
            ||config.navigation_work>65536||config.lease_ticks==0 { return Err(RuntimeError::Configuration); }
        Ok(Self {config,world:World::with_map(DEFAULT_TICK_MS,map),actors:BTreeMap::new(),commands:VecDeque::new(),navigation:VecDeque::new(),entity_controls:Vec::new(),moving_controllers:Vec::new()})
    }
    pub fn new_with_navigation_config(
        map: CollisionMap,
        config: Config,
        nav_config: infinite_core::NavigationConfig,
    ) -> Result<Self, RuntimeError> {
        if config.max_controllers == 0
            || config.max_controllers > 65536
            || config.commands_per_tick == 0
            || config.commands_per_tick > config.max_controllers
            || config.navigation_work < 8192
            || config.navigation_work > 524_288
            || config.lease_ticks == 0
        {
            return Err(RuntimeError::Configuration);
        }
        let world = World::with_map_and_navigation_config(DEFAULT_TICK_MS, map, nav_config)
            .map_err(|_| RuntimeError::Configuration)?;
        Ok(Self {
            config,
            world,
            actors: BTreeMap::new(),
            commands: VecDeque::new(),
            navigation: VecDeque::new(),
            entity_controls: Vec::new(),
            moving_controllers: Vec::new(),
        })
    }
    pub fn active_moving_controllers(&self) -> usize {
        self.moving_controllers.len()
    }
    pub(crate) fn ensure_moving_controller(&mut self, id: ControllerId) {
        if let Some(a) = self.actors.get_mut(&id) {
            if a.moving_slot.is_none() {
                a.moving_slot = Some(self.moving_controllers.len());
                self.moving_controllers.push(id);
            }
        }
    }
    pub(crate) fn remove_moving_controller(&mut self, id: ControllerId) {
        if let Some(slot) = self.actors.get_mut(&id).and_then(|a| a.moving_slot.take()) {
            self.moving_controllers.swap_remove(slot);
            if let Some(&swapped_id) = self.moving_controllers.get(slot) {
                if let Some(swapped) = self.actors.get_mut(&swapped_id) {
                    swapped.moving_slot = Some(slot);
                }
            }
        }
    }
    pub fn world(&self)->&World { &self.world }
    pub fn collision_geometry_epoch(&self) -> u64 {
        self.world.collision_geometry_epoch()
    }
    pub fn register_shared_goal(&mut self, goal: GridPosition) -> Result<bool, RuntimeError> {
        Ok(self.world.register_shared_goal(goal)?)
    }
    pub fn unregister_shared_goal(&mut self, goal: GridPosition) -> bool {
        self.world.unregister_shared_goal(goal)
    }
    pub fn clear_shared_goals(&mut self) {
        self.world.clear_shared_goals();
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
        self.mutate_dynamic_obstacles_batch(
            &[(cell_x, cell_y)],
            blocked,
            origins,
            goals,
            max_visited_cells,
            replan_all_on_open,
        )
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
        let report = self.world.mutate_dynamic_obstacles_with_paths(
            cells,
            blocked,
            paths,
            max_visited_cells,
            replan_all_on_open,
        )?;
        if report.changed && (report.invalidated_controlled_movers > 0 || (!blocked && replan_all_on_open)) {
            let mut wake_ids = Vec::new();
            for (&id, a) in &mut self.actors {
                if a.intent.goal().is_some()
                    && !matches!(a.phase, Phase::Failed | Phase::Cancelled | Phase::Arrived)
                {
                    let state = self.world.entity_state(a.entity).ok();
                    let needs_replan = if blocked {
                        state.is_some_and(|s| s.movement == MovementStatus::Blocked)
                    } else {
                        replan_all_on_open
                    };
                    if needs_replan {
                        if !blocked {
                            let _ = self.world.stop_moving(a.entity);
                        }
                        a.phase = Phase::Waiting;
                        if !a.nav_queued {
                            self.navigation.push_back(id);
                            a.nav_queued = true;
                        }
                        wake_ids.push(id);
                    }
                }
            }
            for id in wake_ids {
                self.ensure_moving_controller(id);
            }
        }
        Ok(report)
    }
    pub fn tick(&self)->Tick { self.world.tick() }
    /// Generation-checked reverse binding; no scan of all controlled actors.
    pub fn control_for(&self,entity:EntityId)->Option<ControlToken>{
        let binding=self.entity_controls.get(entity.index as usize)?.as_ref()?;
        if binding.generation!=entity.generation{return None;}
        Some(binding.token)
    }
    /// Retained reverse-binding storage; maintained only on lifecycle changes.
    pub fn control_binding_capacity_bytes(&self)->usize{self.entity_controls.capacity()*std::mem::size_of::<Option<EntityControl>>()}
    /// Trusted application setup only; movement-only actors may omit health.
    pub fn configure_health(&mut self,token:ControlToken,current:u32,maximum:std::num::NonZeroU32)->Result<(),RuntimeError>{
        let actor=self.actors.get(&token.id).ok_or(RuntimeError::UnknownController)?;
        if actor.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        self.world.configure_health(actor.entity,current,maximum).map_err(RuntimeError::Health)?;
        if current==0{self.revoke(token)?;}
        Ok(())
    }
    /// Only the trusted application assigns an identity, epoch and speed.
    pub fn attach(&mut self,token:ControlToken,position:GridPosition,speed:u16)->Result<EntityId,RuntimeError> {
        if token.epoch==0||self.actors.contains_key(&token.id) { return Err(RuntimeError::Epoch); }
        if self.actors.len()>=self.config.max_controllers { return Err(RuntimeError::Capacity); }
        let entity=self.world.spawn(position)?;
        self.bind_existing(token,entity,speed)?;Ok(entity)
    }
    /// Internal binding after an atomic, fully preflighted core group birth.
    pub(crate) fn bind_existing(&mut self,token:ControlToken,entity:EntityId,speed:u16)->Result<(),RuntimeError>{
        if token.epoch==0||self.actors.contains_key(&token.id)||self.control_for(entity).is_some(){return Err(RuntimeError::Epoch);}
        if self.actors.len()>=self.config.max_controllers{return Err(RuntimeError::Capacity);}
        self.world.position(entity)?;
        if self.entity_controls.len()<=entity.index as usize{self.entity_controls.resize(entity.index as usize+1,None);}
        self.entity_controls[entity.index as usize]=Some(EntityControl{generation:entity.generation,token});
        self.actors.insert(token.id,Controller {entity,epoch:token.epoch,speed,enabled:true,control_bps:10_000,charge_bps:10_000,
            received:0,processed:0,intent_seq:0,last_input:None,last_tick:self.world.tick().0,
            queued:false,nav_queued:false,pending:None,intent:Input::Stop,phase:Phase::Idle,remainder:DirectionRemainder::default(),integrated_tick:0,integrated_micros:0,interval_moved:false,moving_slot:None,route_radius:self.config.arrival_radius});
        Ok(())
    }
    pub(crate) fn forget_despawned(&mut self,token:ControlToken,entity:EntityId)->Result<(),RuntimeError>{
        if self.control_for(entity)!=Some(token)||self.world.position(entity).is_ok(){return Err(RuntimeError::Epoch);}
        self.remove_moving_controller(token.id);
        self.entity_controls[entity.index as usize]=None;self.actors.remove(&token.id);
        self.commands.retain(|&id|id!=token.id);self.navigation.retain(|&id|id!=token.id);Ok(())
    }
    pub fn detach(&mut self,id:ControllerId)->Result<(),RuntimeError> {
        let a=self.actors.get(&id).ok_or(RuntimeError::UnknownController)?;
        let entity=a.entity;self.world.despawn(entity)?;
        self.remove_moving_controller(id);
        self.entity_controls[entity.index as usize]=None;self.actors.remove(&id);
        // Lifecycle operations are cold; remove the old queue slot so a reused
        // application ID cannot inherit a former controller's scheduling entry.
        self.commands.retain(|&v|v!=id);self.navigation.retain(|&v|v!=id);Ok(())
    }
    pub fn renew(&mut self,token:ControlToken)->Result<(),RuntimeError> {
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if token.epoch<=a.epoch {return Err(RuntimeError::Epoch);}
        self.world.stop_moving(a.entity)?;
        a.epoch=token.epoch;a.received=0;a.processed=0;a.intent_seq=0;a.last_input=None;
        self.entity_controls[a.entity.index as usize]=Some(EntityControl{generation:a.entity.generation,token});
        a.pending=None;a.intent=Input::Stop;a.phase=Phase::Cancelled;
        a.remainder=DirectionRemainder::default();a.last_tick=self.world.tick().0;
        // Existing queued membership is retained, preventing duplicate slots.
        Ok(())
    }
    pub fn set_motion_policy(&mut self,id:ControllerId,speed:u16,enabled:bool)->Result<(),RuntimeError> {
        let a=self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
        a.speed=speed;a.enabled=enabled;Ok(())
    }
    /// Trusted application action before this tick's snapshot is captured.
    /// Retires queued input/navigation; the client must observe the new revision
    /// before another network movement command may control the relocated actor.
    pub fn relocate(&mut self,token:ControlToken,position:GridPosition)->Result<u32,RuntimeError>{
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        let revision=self.world.relocate(a.entity,position)?;
        a.pending=None;a.intent=Input::Stop;a.phase=Phase::Cancelled;
        // Processing retires the admitted queue; do not label a discarded
        // pending command (or heartbeat) as the last executed movement intent.
        a.processed=a.received;a.remainder=DirectionRemainder::default();
        Ok(revision)
    }
    /// Network admission includes the last observed authoritative discontinuity.
    /// Old in-flight input is harmless and cannot renew the lease. A future
    /// revision is invalid; only the simulation can issue relocation markers.
    pub fn submit_at_revision(&mut self,token:ControlToken,revision:u32,seq:u64,input:Input)->Result<Admission,RuntimeError>{
        let a=self.actors.get(&token.id).ok_or(RuntimeError::UnknownController)?;
        if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        let current=self.world.motion_revision(a.entity)?;
        if revision<current{return Ok(Admission::RetiredMotion);}
        if revision>current{return Err(RuntimeError::MotionRevision);}
        self.submit(token,seq,input)
    }
    /// Disconnect is scoped to the exact control epoch. Late close callbacks
    /// cannot cancel a newly connected owner of the same persistent actor.
    pub fn revoke(&mut self,token:ControlToken)->Result<(),RuntimeError> {
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if a.epoch!=token.epoch {return Err(RuntimeError::Epoch);}
        self.world.stop_moving(a.entity)?;a.intent=Input::Stop;a.pending=None;a.phase=Phase::Cancelled;
        a.remainder=DirectionRemainder::default();Ok(())
    }
    pub fn submit(&mut self,token:ControlToken,seq:u64,input:Input)->Result<Admission,RuntimeError> {
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if token.epoch!=a.epoch { return Err(RuntimeError::Epoch); }
        if seq==0||seq<a.received {return Err(RuntimeError::Sequence);}
        if seq==a.received {return if a.last_input==Some(input){Ok(Admission::Duplicate)}else{Err(RuntimeError::Sequence)};}
        if !matches!(input,Input::Stop|Input::KeepAlive)&&self.world.health(a.entity).is_ok_and(|h|h.is_depleted()){
            return Err(RuntimeError::Health(infinite_core::HealthError::Depleted));
        }
        if let Input::Direction{x,y}=input {
            if i64::from(x)*i64::from(x)+i64::from(y)*i64::from(y)>32767_i64.pow(2) {return Err(RuntimeError::Direction);}
        }
        a.received=seq;a.last_input=Some(input);a.last_tick=self.world.tick().0;
        // Heartbeats must not overwrite a not-yet-consumed goal/stop. Only
        // replaceable movement intentions share this bounded latest slot.
        if input!=Input::KeepAlive {a.pending=Some((seq,input));}
        if !a.queued {self.commands.push_back(token.id);a.queued=true;}
        Ok(Admission::Queued)
    }
    pub fn view(&self,id:ControllerId)->Result<ActorView,RuntimeError> {
        let a=self.actors.get(&id).ok_or(RuntimeError::UnknownController)?;
        Ok(ActorView {controller:id,entity:a.entity,epoch:a.epoch,received_seq:a.received,
            processed_seq:a.processed,intent_seq:a.intent_seq,tick:self.world.tick(),
            position:self.world.position(a.entity)?,phase:if !a.enabled||a.effective_speed()==0 {Phase::Paused}else{a.phase},speed:if a.enabled{a.effective_speed()}else{0},input:a.intent,
            direction_remainder:a.remainder,arrival_radius:a.route_radius,
            motion_revision:self.world.motion_revision(a.entity)?,
            lease_left:if matches!(a.intent,Input::RouteGoal(_)){u32::MAX}else{self.config.lease_ticks.saturating_sub(self.world.tick().0.saturating_sub(a.last_tick).min(u64::from(u32::MAX))as u32)}})
    }
    pub fn checkpoint(&self,id:ControllerId)->Result<Option<RouteCheckpoint>,RuntimeError> {
        let a=self.actors.get(&id).ok_or(RuntimeError::UnknownController)?;
        Ok(self.world.route_checkpoint(a.entity)?)
    }
    /// Exactly one server-owned 50ms interval. Input floods cannot create extra
    /// intervals or replenish planning work; the owner controls wall-clock pace.
    pub fn step(&mut self)->Result<StepReport,RuntimeError> {
        self.step_with(|_|()).map(|(report,())|report)
    }
    /// Server-owned action timeline. The callback cannot advance the World
    /// clock, replan, replenish a budget or publish a partially sealed World.
    pub fn step_with<R>(&mut self,events:impl FnOnce(&mut MovementFrame<'_>)->R)->Result<(StepReport,R),RuntimeError>{
        let report=self.prepare_interval()?;
        let mut frame=MovementFrame::new(self,report);
        let result=events(&mut frame);
        Ok((frame.finish()?,result))
    }
    fn prepare_interval(&mut self)->Result<StepReport,RuntimeError>{
        let mut report=StepReport::default();let now=self.world.tick().0;
        self.world.restrict_navigation_work(self.config.navigation_work);
        for _ in 0..self.config.commands_per_tick {
            let Some(id)=self.commands.pop_front() else {break};
            let a=self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;a.queued=false;
            let mut became_active=false;
            if let Some((seq,input))=a.pending.take() {
                let changed=!a.intent.same_motion(input)||a.route_radius!=self.config.arrival_radius||matches!(a.phase,Phase::Failed|Phase::Blocked|Phase::Cancelled)||input==Input::Stop;
                a.route_radius=self.config.arrival_radius;
                a.intent=input;
                a.intent_seq=seq;
                became_active=input!=Input::Stop;
                if changed {
                self.world.stop_moving(a.entity)?;a.remainder=DirectionRemainder::default();
                a.intent=input;a.phase=match input {
                    Input::Stop=>Phase::Cancelled,
                    Input::Direction{x:0,y:0}=>Phase::Idle,
                    Input::Direction{..}=>Phase::Running,
                    Input::Goal(_)|Input::RouteGoal(_)=>Phase::Waiting,
                    Input::KeepAlive=>unreachable!(),
                };
                if input.goal().is_some()&&!a.nav_queued {
                    self.navigation.push_back(id);a.nav_queued=true;
                }
                }
            }
            a.processed=a.received;report.commands+=1;
            if became_active { self.ensure_moving_controller(id); }
        }
        // Scan only active moving controllers; stationary monsters take zero work.
        let target_tick=now+1;
        let mut cursor=0;
        while cursor<self.moving_controllers.len() {
            let id=self.moving_controllers[cursor];
            let settle={
                let a=self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
                a.integrated_tick=target_tick;
                a.integrated_micros=0;
                a.interval_moved=false;
                if now.saturating_sub(a.last_tick)>=u64::from(self.config.lease_ticks)&&!matches!(a.intent,Input::Stop|Input::RouteGoal(_)) {
                    self.world.stop_moving(a.entity)?;a.intent=Input::Stop;a.phase=Phase::Cancelled;
                    a.remainder=DirectionRemainder::default();report.expired+=1;
                }
                a.intent==Input::Stop&&self.world.movement_status(a.entity)?!=MovementStatus::Moving
            };
            if settle {
                self.remove_moving_controller(id);
            } else {
                cursor+=1;
            }
        }
        // Core search slots are bounded. Keep excess requests in a bounded FIFO
        // (one per attached actor), rather than letting new low IDs jump ahead.
        for _ in 0..self.navigation.len() {
            let id=self.navigation.pop_front().unwrap();let a=self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
            let Some(goal)=a.intent.goal() else {a.nav_queued=false;continue;};
            let Some(speed)=NonZeroU16::new(a.effective_speed()).filter(|_|a.enabled) else {self.navigation.push_back(id);continue;};
            match self.world.queue_controlled_navigation(a.entity,goal,speed,a.route_radius) {
                Ok(())=>a.nav_queued=false,
                Err(WorldError::NavigationQueueFull)=>{self.navigation.push_front(id);break;},
                Err(WorldError::BlockedPosition|WorldError::Navigation(_))=>{a.phase=Phase::Failed;a.nav_queued=false;},
                Err(e)=>return Err(e.into()),
            }
        }
        // Controlled entities are not moved by World::advance_tick. Planning
        // happens here, then each actor consumes this interval exactly once.
        self.world.advance_tick()?;report.navigation_work=self.world.last_navigation_budget().used();
        Ok(report)
    }
    fn integrate_actor(world:&mut World,current_tick:u64,a:&mut Controller,offset:u32,report:&mut StepReport)->Result<(),RuntimeError>{
            if a.integrated_tick!=current_tick{
                a.integrated_tick=current_tick;
                a.integrated_micros=0;
                a.interval_moved=false;
            }
            let micros=offset.checked_sub(a.integrated_micros).ok_or(RuntimeError::IntervalTime)?;
            if micros==0{return Ok(());}
            a.integrated_micros=offset;
            let speed=a.effective_speed();
            if !a.enabled||speed==0{
                if matches!(a.intent,Input::Direction{..}) && world.movement_status(a.entity)?==MovementStatus::Moving{
                    world.stop_moving(a.entity)?;
                }
                return Ok(());
            }
            let before=world.position(a.entity)?;
            match a.intent {
                Input::Direction{x,y} if x!=0||y!=0=>{
                    let _=world.set_entity_facing_from_delta(a.entity,i32::from(x),i32::from(y));
                    let delta=a.remainder.displacement(i32::from(x),i32::from(y),speed,micros).map_err(|_|RuntimeError::Direction)?;
                    let map=world.collision_map().expect("runtime map");
                    let sample=slide_integer(before,delta,|from,to|map.segment_is_clear(from,to)).map_err(|_|RuntimeError::Direction)?;
                    let blocked=sample.position==before&&delta!=(GridPosition{x:0,y:0});
                    let status=if blocked{MovementStatus::Blocked}else{MovementStatus::Moving};
                    world.set_directional_position(a.entity,sample.position,status)?;report.slide_queries+=u64::from(sample.queries);
                    a.phase=if blocked{Phase::Blocked}else{Phase::Running};
                }
                Input::Goal(_)|Input::RouteGoal(_) if a.phase!=Phase::Failed=>{
                    let state=world.entity_state(a.entity)?;
                    match state.navigation {
                        NavigationStatus::Pending{..}=>{a.phase=Phase::Waiting;},
                        NavigationStatus::Failed{..}=>a.phase=Phase::Failed,
                        NavigationStatus::Ready{..}=>{
                            world.controlled_route_lite(a.entity,micros,NonZeroU16::new(speed).unwrap())?;
                            a.phase=match world.entity_state(a.entity)?.movement {
                                MovementStatus::Arrived=>Phase::Arrived,MovementStatus::Blocked=>Phase::Blocked,_=>Phase::Running,
                            };
                        }
                        _=>{},
                    }
                    let after=world.position(a.entity)?;
                    if after!=before{
                        let _=world.set_entity_facing_from_delta(a.entity,after.x-before.x,after.y-before.y);
                    }
                }
                _=>{},
            }
            a.interval_moved|=world.position(a.entity)?!=before;
            Ok(())
    }
}

pub use battle::hit_status::HitStatusFeedback;

pub use battle::autonomy::{AutonomyConfig,ThreatRejection};

pub use battle::npc_lifecycle::{NpcGroupProfile,TemporaryNpcProfile,NpcAppearanceReservation};

pub use battle::dormancy::{RuntimeActivity,RuntimeSleepError};
pub use battle::control::{ControlInterruption,HitControl,ControlFailure,HitControlFeedback};
