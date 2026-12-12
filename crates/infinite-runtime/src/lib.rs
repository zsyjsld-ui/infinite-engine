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
pub const CATCHUP_MAX_BANK_US: u32 = 950_000;
pub const CATCHUP_IDLE_SLACK_US: u32 = 95_000;
pub const CATCHUP_JITTER_DEADBAND_MS: i32 = 35;
pub const CATCHUP_EXTRA_BPS: u32 = 3_500;
pub const CATCHUP_CORNER_EXTRA_BPS: u32 = 7_500;
pub const CATCHUP_MAX_PREFIX_LEGS: usize = 16;
pub const CATCHUP_PVP_FLUSH_CAP_US: u32 = 150_000;
pub const CATCHUP_PVE_FLUSH_CAP_US: u32 = 480_000;
pub const CATCHUP_PENALTY_FLUSH_CAP_US: u32 = 60_000;
pub const LAG_COMP_HISTORY_SLOTS: usize = 24;
pub const LAG_COMP_PVE_REWIND_MS: u64 = 180;
pub const LAG_COMP_PVP_REWIND_MS: u64 = 150;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HistorySample {
    pub at_ms: u64,
    pub motion_revision: u32,
    pub pos: GridPosition,
}

fn mod_diff_ms(later_mod: i32, earlier_mod: i32) -> i32 {
    let mut d = later_mod - earlier_mod;
    if d <= -30_000 {
        d += 60_000;
    } else if d > 30_000 {
        d -= 60_000;
    }
    d
}

#[derive(Clone, Copy, Debug)]
struct QueuedMove {
    seq: u64,
    input: Input,
    stamp16: u16,
}

#[derive(Clone, Copy, Debug)]
struct PrefixLeg {
    input: Input,
    remaining_us: u32,
    undo_overshoot: bool,
}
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
    pub motion_revision:u32, pub catchup_backlog_us:u32,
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
    pending_burst:VecDeque<QueuedMove>,
    prefix_legs:VecDeque<PrefixLeg>,
    bank_us:u32,
    bank_loaned_us:u32,
    catchup_backlog_us:u32,
    leg_integrated_us:u32,
    active_stamp16:u16,
    idle_since_tick:Option<u64>,
    last_packet_tick:u64,
    last_stall_tick:u64,
    sawtooth_strikes:u8,
    sawtooth_window_tick:u64,
    lag_penalty_until_tick:u64,
    pub(crate) history:[HistorySample;LAG_COMP_HISTORY_SLOTS],
    pub(crate) history_head:u8,
    pub(crate) history_len:u8,
    pub(crate) vel_x_per_s:i32,
    pub(crate) vel_y_per_s:i32,
    pub(crate) observed_lag_ms:u16,
    pub(crate) is_autonomous:bool,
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
    fn reset_catchup(&mut self,bank_us:u32,idle_tick:Option<u64>){
        self.pending_burst.clear();
        self.prefix_legs.clear();
        self.bank_us=bank_us;
        self.bank_loaned_us=0;
        self.catchup_backlog_us=0;
        self.leg_integrated_us=0;
        self.active_stamp16=0;
        self.idle_since_tick=idle_tick;
    }
    fn refund_unwalked_backlog(&mut self,max_bank:u32){
        if self.catchup_backlog_us>0{
            let refundable=self.catchup_backlog_us.min(self.bank_loaned_us);
            if refundable>0{
                self.bank_us=self.bank_us.saturating_add(refundable).min(max_bank);
            }
            self.catchup_backlog_us=0;
        }
        self.bank_loaned_us=0;
    }
    fn max_bank_us(&self,_now_tick:u64)->u32{
        // Penalties limit combat flushes and rewind. Walking keeps its idle credit.
        CATCHUP_MAX_BANK_US
    }
    fn refresh_idle_bank(&mut self,now_tick:u64){
        let max_bank=self.max_bank_us(now_tick);
        if !self.enabled||self.effective_speed()==0{
            self.bank_us=0;
            self.bank_loaned_us=0;
            self.idle_since_tick=Some(now_tick);
            return;
        }
        if let Some(since)=self.idle_since_tick{
            let idle_ticks=now_tick.saturating_sub(since).min(32)as u32;
            self.bank_us=self.bank_us.saturating_add(idle_ticks.saturating_mul(50_000)).min(max_bank);
            self.idle_since_tick=Some(now_tick);
        }else{
            self.bank_us=self.bank_us.min(max_bank);
        }
    }
    fn record_sawtooth_strike(&mut self,now_tick:u64)->bool{
        if now_tick.saturating_sub(self.sawtooth_window_tick)>300{
            self.sawtooth_window_tick=now_tick;
            self.sawtooth_strikes=1;
        }else{
            self.sawtooth_strikes=self.sawtooth_strikes.saturating_add(1);
        }
        if self.sawtooth_strikes>=3{
            self.lag_penalty_until_tick=now_tick.saturating_add(600);
            self.sawtooth_strikes=0;
            return true;
        }
        false
    }
    fn rewind_history_pos(
        &self,
        map:&CollisionMap,
        now_ms:u64,
        current_rev:u32,
        reclaim_us:u32,
    )->Option<(GridPosition,u32)>{
        if self.history_len==0||reclaim_us==0{
            return None;
        }
        let target_ms=now_ms.saturating_sub(u64::from(reclaim_us/1_000));
        let len=self.history_len as usize;
        let head=self.history_head as usize;
        let mut newer:Option<HistorySample>=None;
        let mut oldest_valid:Option<HistorySample>=None;
        for step in 0..len{
            let idx=(head+LAG_COMP_HISTORY_SLOTS-step)%LAG_COMP_HISTORY_SLOTS;
            let s=self.history[idx];
            if s.motion_revision!=current_rev{
                break;
            }
            if s.at_ms>now_ms{
                continue;
            }
            oldest_valid=Some(s);
            if s.at_ms<=target_ms{
                if let Some(n)=newer{
                    let span=n.at_ms.saturating_sub(s.at_ms);
                    if span>0{
                        let num=target_ms.saturating_sub(s.at_ms)as i64;
                        let den=span as i64;
                        let interp=GridPosition{
                            x:(i64::from(s.pos.x)+((i64::from(n.pos.x)-i64::from(s.pos.x))*num)/den)as i32,
                            y:(i64::from(s.pos.y)+((i64::from(n.pos.y)-i64::from(s.pos.y))*num)/den)as i32,
                        };
                        if map.is_walkable(interp)&&map.segment_is_clear(s.pos,interp){
                            let rewound_us=((now_ms.saturating_sub(target_ms))*1_000).min(u64::from(reclaim_us))as u32;
                            return Some((interp,rewound_us));
                        }
                    }
                }
                if map.is_walkable(s.pos){
                    let rewound_us=((now_ms.saturating_sub(s.at_ms))*1_000).min(u64::from(u32::MAX))as u32;
                    return Some((s.pos,rewound_us.min(reclaim_us)));
                }
                break;
            }
            newer=Some(s);
        }
        if let Some(oldest)=oldest_valid{
            if oldest.at_ms<now_ms&&map.is_walkable(oldest.pos){
                let rewound_us=((now_ms.saturating_sub(oldest.at_ms))*1_000).min(u64::from(reclaim_us))as u32;
                if rewound_us>0{
                    return Some((oldest.pos,rewound_us));
                }
            }
        }
        None
    }
    pub(crate) fn reset_history(&mut self,at_ms:u64,motion_revision:u32,pos:GridPosition){
        self.history[0]=HistorySample{at_ms,motion_revision,pos};
        self.history_head=0;
        self.history_len=1;
        self.vel_x_per_s=0;
        self.vel_y_per_s=0;
    }
    pub(crate) fn anchor_history_if_stale(&mut self,at_ms:u64,motion_revision:u32,pos:GridPosition){
        if self.history_len==0{
            self.reset_history(at_ms,motion_revision,pos);
            return;
        }
        let prev=self.history[self.history_head as usize];
        if prev.motion_revision!=motion_revision{
            self.reset_history(at_ms,motion_revision,pos);
            return;
        }
        if at_ms.saturating_sub(prev.at_ms)>50&&prev.pos==pos{
            self.record_history_sample(at_ms,motion_revision,pos,false);
        }
    }
    pub(crate) fn record_history_sample(&mut self,at_ms:u64,motion_revision:u32,pos:GridPosition,moved:bool){
        if self.history_len>0{
            let prev=self.history[self.history_head as usize];
            if prev.motion_revision!=motion_revision{
                self.reset_history(at_ms,motion_revision,pos);
                return;
            }
            let dt_ms=at_ms.saturating_sub(prev.at_ms);
            if moved&&dt_ms>0&&dt_ms<=250{
                self.vel_x_per_s=(((i64::from(pos.x)-i64::from(prev.pos.x))*1_000)/dt_ms as i64).clamp(-65_535,65_535)as i32;
                self.vel_y_per_s=(((i64::from(pos.y)-i64::from(prev.pos.y))*1_000)/dt_ms as i64).clamp(-65_535,65_535)as i32;
            }else if !moved{
                self.vel_x_per_s=0;
                self.vel_y_per_s=0;
            }
            if prev.at_ms==at_ms{
                self.history[self.history_head as usize].pos=pos;
                return;
            }
        }
        let next=if self.history_len==0{0}else{(self.history_head+1)%(LAG_COMP_HISTORY_SLOTS as u8)};
        self.history[next as usize]=HistorySample{at_ms,motion_revision,pos};
        self.history_head=next;
        if (self.history_len as usize)<LAG_COMP_HISTORY_SLOTS{
            self.history_len+=1;
        }
    }
}

/// World is the only position store. The controller holds intention/lease data,
/// not a second actor state to copy into World each frame. No socket or disk IO.
pub struct MovementRuntime {
    config:Config, world:World, actors:BTreeMap<ControllerId,Controller>,
    commands:VecDeque<ControllerId>, navigation:VecDeque<ControllerId>,
    entity_controls:Vec<Option<EntityControl>>,
    pub(crate) moving_controllers:Vec<ControllerId>,
    pub(crate) catchup_enabled:bool,
    pub(crate) pending_sawtooth_penalties:Vec<ControllerId>,
}
impl MovementRuntime {
    pub fn new(map:CollisionMap,config:Config)->Result<Self,RuntimeError> {
        if config.max_controllers==0||config.max_controllers>65536||config.commands_per_tick==0
            ||config.commands_per_tick>config.max_controllers||config.navigation_work<8192
            ||config.navigation_work>65536||config.lease_ticks==0 { return Err(RuntimeError::Configuration); }
        Ok(Self {config,world:World::with_map(DEFAULT_TICK_MS,map),actors:BTreeMap::new(),commands:VecDeque::new(),navigation:VecDeque::new(),entity_controls:Vec::new(),moving_controllers:Vec::new(),catchup_enabled:false,pending_sawtooth_penalties:Vec::new()})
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
            catchup_enabled: false,
            pending_sawtooth_penalties: Vec::new(),
        })
    }
    pub fn set_catchup_enabled(&mut self, enabled: bool) {
        self.catchup_enabled = enabled;
        if !enabled {
            let now = self.world.tick().0;
            for a in self.actors.values_mut() {
                a.reset_catchup(0, Some(now));
            }
        }
    }
    pub fn catchup_enabled(&self) -> bool {
        self.catchup_enabled
    }
    pub fn controller_lag_penalized(&self, id: ControllerId) -> bool {
        let now = self.world.tick().0;
        self.actors.get(&id).is_some_and(|a| now < a.lag_penalty_until_tick)
    }
    /// O(1) drain of controllers that newly tripped the sawtooth lag-switch penalty threshold.
    /// Zero allocation when empty (`std::mem::take`).
    #[inline]
    pub fn drain_sawtooth_penalties(&mut self) -> Vec<ControllerId> {
        std::mem::take(&mut self.pending_sawtooth_penalties)
    }
    #[inline]
    fn note_sawtooth_penalty(&mut self, id: ControllerId) {
        if self.pending_sawtooth_penalties.len() < 256 && !self.pending_sawtooth_penalties.contains(&id) {
            self.pending_sawtooth_penalties.push(id);
        }
    }
    /// Latest measured server velocity in `1/16 world-pixel units / second` for a controlled actor.
    pub fn entity_velocity_per_s(&self, entity: EntityId) -> Option<(i32, i32)> {
        let tok = self.control_for(entity)?;
        let a = self.actors.get(&tok.id)?;
        Some((a.vel_x_per_s, a.vel_y_per_s))
    }
    pub(crate) fn rewind_budget_ms(&self, attacker_id: ControllerId, target_id: Option<ControllerId>, now_ms: u64) -> u64 {
        if !self.catchup_enabled {
            return 0;
        }
        let Some(att) = self.actors.get(&attacker_id) else {
            return 0;
        };
        if att.is_autonomous || (now_ms / 50) < att.lag_penalty_until_tick {
            return 0;
        }
        let is_pvp = target_id
            .and_then(|tid| self.actors.get(&tid))
            .is_some_and(|t| !t.is_autonomous);
        let cap = if is_pvp { LAG_COMP_PVP_REWIND_MS } else { LAG_COMP_PVE_REWIND_MS };
        if att.observed_lag_ms > 0 {
            (u64::from(att.observed_lag_ms) + 95).min(cap)
        } else {
            cap
        }
    }
    /// Bounded historical target trajectory lookup within `[now_ms - rewind_budget, now_ms]`.
    /// Strictly enforces `sample.motion_revision == current_motion_revision` so teleported/blinked
    /// targets can never be hit at their pre-discontinuity coordinates.
    pub(crate) fn historical_target_matches(
        &self,
        attacker_id: ControllerId,
        target_entity: EntityId,
        now_ms: u64,
        mut predicate: impl FnMut(GridPosition) -> bool,
    ) -> Option<GridPosition> {
        let target_tok = self.control_for(target_entity)?;
        let target_actor = self.actors.get(&target_tok.id)?;
        if target_actor.history_len == 0 {
            return None;
        }
        let budget_ms = self.rewind_budget_ms(attacker_id, Some(target_tok.id), now_ms);
        if budget_ms == 0 {
            return None;
        }
        let current_rev = self.world.motion_revision(target_entity).ok()?;
        let min_ms = now_ms.saturating_sub(budget_ms);
        let len = target_actor.history_len as usize;
        let head = target_actor.history_head as usize;
        let mut prev_valid: Option<HistorySample> = None;
        for step in 0..len {
            let idx = (head + LAG_COMP_HISTORY_SLOTS - step) % LAG_COMP_HISTORY_SLOTS;
            let s = target_actor.history[idx];
            if s.motion_revision != current_rev {
                break;
            }
            if s.at_ms > now_ms {
                continue;
            }
            if let Some(newer) = prev_valid {
                if s.at_ms >= min_ms || newer.at_ms >= min_ms {
                    let mid = GridPosition {
                        x: ((i64::from(newer.pos.x) + i64::from(s.pos.x)) / 2) as i32,
                        y: ((i64::from(newer.pos.y) + i64::from(s.pos.y)) / 2) as i32,
                    };
                    if s.at_ms >= min_ms && predicate(mid) {
                        return Some(mid);
                    }
                }
            }
            if s.at_ms < min_ms {
                break;
            }
            if predicate(s.pos) {
                return Some(s.pos);
            }
            prev_valid = Some(s);
        }
        None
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
        let init_pos=self.world.position(entity)?;
        let init_rev=self.world.motion_revision(entity)?;
        if self.entity_controls.len()<=entity.index as usize{self.entity_controls.resize(entity.index as usize+1,None);}
        self.entity_controls[entity.index as usize]=Some(EntityControl{generation:entity.generation,token});
        let now_tick=self.world.tick().0;
        let mut ctrl=Controller {entity,epoch:token.epoch,speed,enabled:true,control_bps:10_000,charge_bps:10_000,
            received:0,processed:0,intent_seq:0,last_input:None,last_tick:now_tick,
            queued:false,nav_queued:false,pending:None,intent:Input::Stop,phase:Phase::Idle,remainder:DirectionRemainder::default(),integrated_tick:0,integrated_micros:0,interval_moved:false,moving_slot:None,route_radius:self.config.arrival_radius,
            pending_burst:VecDeque::new(),prefix_legs:VecDeque::new(),bank_us:CATCHUP_IDLE_SLACK_US,bank_loaned_us:0,catchup_backlog_us:0,leg_integrated_us:0,active_stamp16:0,idle_since_tick:Some(now_tick),last_packet_tick:now_tick,last_stall_tick:0,sawtooth_strikes:0,sawtooth_window_tick:0,lag_penalty_until_tick:0,
            history:[HistorySample::default();LAG_COMP_HISTORY_SLOTS],history_head:0,history_len:0,vel_x_per_s:0,vel_y_per_s:0,observed_lag_ms:0,is_autonomous:false};
        ctrl.reset_history(now_tick*50,init_rev,init_pos);
        self.actors.insert(token.id,ctrl);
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
        let now_tick=self.world.tick().0;
        a.epoch=token.epoch;a.received=0;a.processed=0;a.intent_seq=0;a.last_input=None;
        self.entity_controls[a.entity.index as usize]=Some(EntityControl{generation:a.entity.generation,token});
        a.pending=None;a.intent=Input::Stop;a.phase=Phase::Cancelled;
        a.remainder=DirectionRemainder::default();a.last_tick=now_tick;
        // Changing the control epoch must not mint a fresh movement allowance.
        a.refresh_idle_bank(now_tick);
        a.refund_unwalked_backlog(CATCHUP_MAX_BANK_US);
        a.reset_catchup(a.bank_us,Some(now_tick));
        a.last_packet_tick=now_tick;
        // Existing queued membership is retained, preventing duplicate slots.
        Ok(())
    }
    pub fn set_motion_policy(&mut self,id:ControllerId,speed:u16,enabled:bool)->Result<(),RuntimeError> {
        let a=self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
        a.speed=speed;a.enabled=enabled;
        if !enabled||speed==0{a.reset_catchup(0,Some(self.world.tick().0));}
        Ok(())
    }
    /// Trusted application action before this tick's snapshot is captured.
    /// Retires queued input/navigation; the client must observe the new revision
    /// before another network movement command may control the relocated actor.
    pub fn relocate(&mut self,token:ControlToken,position:GridPosition)->Result<u32,RuntimeError>{
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        let revision=self.world.relocate(a.entity,position)?;
        let now_tick=self.world.tick().0;
        a.pending=None;a.intent=Input::Stop;a.phase=Phase::Cancelled;
        // Processing retires the admitted queue; do not label a discarded
        // pending command (or heartbeat) as the last executed movement intent.
        a.processed=a.received;a.remainder=DirectionRemainder::default();
        a.reset_catchup(0,Some(now_tick));
        a.reset_history(now_tick*50,revision,position);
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
        let now_tick=self.world.tick().0;
        self.world.stop_moving(a.entity)?;a.intent=Input::Stop;a.pending=None;a.phase=Phase::Cancelled;
        a.remainder=DirectionRemainder::default();
        a.reset_catchup(0,Some(now_tick));
        Ok(())
    }
    pub fn submit(&mut self,token:ControlToken,seq:u64,input:Input)->Result<Admission,RuntimeError> {
        self.submit_stamped(token,seq,input,0)
    }
    pub fn submit_stamped(&mut self,token:ControlToken,seq:u64,input:Input,stamp16:u16)->Result<Admission,RuntimeError> {
        let now_tick=self.world.tick().0;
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
        let silence_ticks=now_tick.saturating_sub(a.last_packet_tick);
        if silence_ticks>=7{
            a.last_stall_tick=now_tick;
        }
        a.last_packet_tick=now_tick;
        a.received=seq;a.last_input=Some(input);a.last_tick=now_tick;
        // Heartbeats must not overwrite a not-yet-consumed goal/stop. Only
        // replaceable movement intentions share this bounded latest slot.
        if input!=Input::KeepAlive {
            a.pending=Some((seq,input));
            if self.catchup_enabled{
                if a.pending_burst.len()>=CATCHUP_MAX_PREFIX_LEGS+1{
                    a.pending_burst.pop_front();
                }
                a.pending_burst.push_back(QueuedMove{seq,input,stamp16});
            }
        }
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
            catchup_backlog_us:if self.catchup_enabled{a.catchup_backlog_us}else{0},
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
    fn promote_catchup_commands(&mut self,id:ControllerId,now:u64)->Result<bool,RuntimeError>{
        let Self{world,actors,config,navigation,..}=self;
        let a=actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?;
        a.refresh_idle_bank(now);
        let burst_len=a.pending_burst.len();
        if burst_len==0{
            a.pending=None;
            a.processed=a.received;
            return Ok(a.intent!=Input::Stop||a.catchup_backlog_us>0||!a.prefix_legs.is_empty());
        }
        let max_bank=a.max_bank_us(now);
        let server_mod_ms=((now*50)%60_000)as i32;
        let prev_intent=a.intent;
        let prev_phase=a.phase;
        let prev_radius=a.route_radius;
        let mut force_replan=false;
        while let Some(qm)=a.pending_burst.pop_front(){
            let sum_prefix_us=a.prefix_legs.iter().map(|l|l.remaining_us).fold(0u32,u32::saturating_add);
            let tail_backlog_us=a.catchup_backlog_us.saturating_sub(sum_prefix_us);
            let settled_goal=a.intent.goal().is_some()
                &&matches!(a.phase,Phase::Arrived|Phase::Failed|Phase::Blocked|Phase::Cancelled)
                &&!a.nav_queued;
            let cur_moving=!matches!(a.intent,Input::Stop|Input::Direction{x:0,y:0})&&!settled_goal;
            let qm_moving=!matches!(qm.input,Input::Stop|Input::Direction{x:0,y:0});
            if !cur_moving&&tail_backlog_us==0{
                if qm_moving&&qm.stamp16>0&&a.enabled&&a.effective_speed()>0{
                    let lag_ms=mod_diff_ms(server_mod_ms,i32::from(qm.stamp16-1));
                    if lag_ms>=0{
                        let sample_lag=lag_ms.min(250)as u16;
                        a.observed_lag_ms=if a.observed_lag_ms==0{sample_lag}else{((u32::from(a.observed_lag_ms)*3+u32::from(sample_lag))/4)as u16};
                    }
                    if lag_ms>CATCHUP_JITTER_DEADBAND_MS{
                        let req_us=(lag_ms.max(0)as u32).saturating_mul(1_000);
                        let credit_us=req_us.min(a.bank_us);
                        a.bank_us-=credit_us;
                        a.bank_loaned_us=a.bank_loaned_us.saturating_add(credit_us);
                        a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(credit_us);
                    }
                }
            }else if cur_moving&&!a.intent.same_motion(qm.input){
                let raw_after_ms=if qm.stamp16>0{mod_diff_ms(server_mod_ms,i32::from(qm.stamp16-1)).max(0)as u32}else{0};
                let raw_after_us=raw_after_ms.saturating_mul(1_000);
                if qm.stamp16>0{
                    let lag_ms=mod_diff_ms(server_mod_ms,i32::from(qm.stamp16-1));
                    if lag_ms>=0{
                        let sample_lag=lag_ms.min(250)as u16;
                        a.observed_lag_ms=if a.observed_lag_ms==0{sample_lag}else{((u32::from(a.observed_lag_ms)*3+u32::from(sample_lag))/4)as u16};
                    }
                }
                if tail_backlog_us>=raw_after_us{
                    let after_qm_us=raw_after_us;
                    let prev_leg_us=tail_backlog_us-after_qm_us;
                    if prev_leg_us>0{
                        if matches!(a.intent,Input::Direction{x,y} if x!=0||y!=0){
                            if a.prefix_legs.len()<CATCHUP_MAX_PREFIX_LEGS{
                                a.prefix_legs.push_back(PrefixLeg{input:a.intent,remaining_us:prev_leg_us,undo_overshoot:false});
                            }else if let Some(last)=a.prefix_legs.back_mut(){
                                last.remaining_us=last.remaining_us.saturating_add(prev_leg_us);
                            }
                        }else if !qm_moving{
                            let refundable=prev_leg_us.min(a.bank_loaned_us);
                            a.bank_us=(a.bank_us+refundable).min(max_bank);
                            a.bank_loaned_us=a.bank_loaned_us.saturating_sub(refundable);
                            a.catchup_backlog_us=a.catchup_backlog_us.saturating_sub(prev_leg_us);
                        }
                    }
                    if !qm_moving{
                        let refundable=after_qm_us.min(a.bank_loaned_us);
                        a.bank_us=(a.bank_us+refundable).min(max_bank);
                        a.bank_loaned_us=a.bank_loaned_us.saturating_sub(refundable);
                        a.catchup_backlog_us=a.catchup_backlog_us.saturating_sub(after_qm_us);
                    }
                }else if a.enabled&&a.effective_speed()>0{
                    // The server already integrated `a.intent` past the client's turn/stop timestamp
                    // while the turn/stop packet was stalled in flight! Retract the exact mistaken
                    // server overshoot (`<= a.leg_integrated_us`) back to the turn/stop corner.
                    let raw_overshoot_us=raw_after_us-tail_backlog_us;
                    let deadband_us=(CATCHUP_JITTER_DEADBAND_MS.max(0)as u32)*1_000;
                    if !qm_moving&&tail_backlog_us>0{
                        // Any unwalked tail backlog belonged to the post-stop window where the client
                        // was already stationary; retire & refund it before applying any real overshoot undo.
                        let refundable=tail_backlog_us.min(a.bank_loaned_us);
                        a.bank_us=(a.bank_us+refundable).min(max_bank);
                        a.bank_loaned_us=a.bank_loaned_us.saturating_sub(refundable);
                        a.catchup_backlog_us=a.catchup_backlog_us.saturating_sub(tail_backlog_us);
                    }
                    if raw_overshoot_us>deadband_us{
                        let overshoot_us=raw_overshoot_us.min(a.leg_integrated_us).min(max_bank);
                        if let Input::Direction{x,y}=a.intent{
                            if (x!=0||y!=0)&&overshoot_us>0{
                                let undo_dir=Input::Direction{x:x.saturating_neg(),y:y.saturating_neg()};
                                if qm_moving&&qm.input==undo_dir{
                                    // 180-degree reversal: retracting `-prev_dir` IS moving along `qm.input`!
                                    a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(overshoot_us.saturating_mul(2)).min(2_400_000);
                                }else{
                                    if a.prefix_legs.len()<CATCHUP_MAX_PREFIX_LEGS{
                                        a.prefix_legs.push_back(PrefixLeg{input:undo_dir,remaining_us:overshoot_us,undo_overshoot:true});
                                    }
                                    if qm_moving{
                                        a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(overshoot_us.saturating_mul(2)).min(2_400_000);
                                    }else{
                                        a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(overshoot_us).min(2_400_000);
                                    }
                                }
                            }
                        }else if a.intent.goal().is_some(){
                            // Mid-walk `RouteGoal(A) -> RouteGoal(B) / Direction / Stop` retargeting during packet delay:
                            // first reclaim the server's already-walked overshoot along `A` (`<= a.leg_integrated_us`)
                            // back to the historical turn/stop coordinate (1:1 distance-conserving, 0 `bank_us` spent!),
                            // drawing from `a.bank_us` only for any residual lag beyond `a.leg_integrated_us`.
                            let mut covered_us=0u32;
                            if overshoot_us>0{
                                let current_rev=world.motion_revision(a.entity)?;
                                let now_ms=now*50;
                                let rewound=world
                                    .collision_map()
                                    .and_then(|map|a.rewind_history_pos(map,now_ms,current_rev,overshoot_us));
                                if let Some((rewind_pos,rewound_us))=rewound{
                                    if rewound_us>0{
                                        world.stop_moving(a.entity)?;
                                        world.set_position(a.entity,rewind_pos)?;
                                        a.reset_history(now_ms,current_rev,rewind_pos);
                                        force_replan=true;
                                        covered_us=rewound_us;
                                        if qm_moving{
                                            a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(rewound_us).min(2_400_000);
                                        }
                                    }
                                }
                            }
                            if qm_moving{
                                let rem_us=raw_overshoot_us.saturating_sub(covered_us);
                                let credit_us=rem_us.min(a.bank_us);
                                if credit_us>0{
                                    a.bank_us-=credit_us;
                                    a.bank_loaned_us=a.bank_loaned_us.saturating_add(credit_us);
                                    a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(credit_us).min(2_400_000);
                                }
                            }
                        }
                    }
                }
            }
            if !a.intent.same_motion(qm.input){
                a.leg_integrated_us=0;
            }
            a.intent=qm.input;
            a.intent_seq=qm.seq;
            a.active_stamp16=qm.stamp16;
        }
        a.pending=None;
        a.processed=a.received;
        let final_input=a.intent;
        let changed=force_replan||!prev_intent.same_motion(final_input)||prev_radius!=config.arrival_radius||matches!(prev_phase,Phase::Failed|Phase::Blocked|Phase::Cancelled)||final_input==Input::Stop;
        a.route_radius=config.arrival_radius;
        if changed{
            if a.prefix_legs.is_empty(){
                world.stop_moving(a.entity)?;
                if let (Input::Direction{x:ox,y:oy},Input::Direction{x:nx,y:ny})=(prev_intent,final_input){
                    if (ox!=0||oy!=0)&&(nx!=0||ny!=0){
                        a.remainder.rotate_towards(nx,ny);
                    }else{
                        a.remainder=DirectionRemainder::default();
                    }
                }else{
                    a.remainder=DirectionRemainder::default();
                }
            }else if prev_intent.goal().is_some(){
                world.stop_moving(a.entity)?;
            }
            a.phase=match final_input{
                Input::Stop=>Phase::Cancelled,
                Input::Direction{x:0,y:0}=>Phase::Idle,
                Input::Direction{..}=>Phase::Running,
                Input::Goal(_)|Input::RouteGoal(_)=>Phase::Waiting,
                Input::KeepAlive=>unreachable!(),
            };
            if final_input.goal().is_some()&&!a.nav_queued{
                navigation.push_back(id);
                a.nav_queued=true;
            }
        }
        let became_active=!matches!(a.intent,Input::Stop|Input::Direction{x:0,y:0})||a.catchup_backlog_us>0||!a.prefix_legs.is_empty();
        if became_active{
            a.idle_since_tick=None;
        }else if a.idle_since_tick.is_none(){
            a.idle_since_tick=Some(now);
        }
        Ok(became_active)
    }
    pub(crate) fn flush_catchup_budget(&mut self,token:ControlToken,max_flush_us:u32)->Result<u32,RuntimeError>{
        if !self.catchup_enabled||max_flush_us==0{return Ok(0);}
        let now=self.world.tick().0;
        {
            let a=self.actors.get(&token.id).ok_or(RuntimeError::UnknownController)?;
            if a.epoch!=token.epoch{return Err(RuntimeError::Epoch);}
        }
        let has_burst=self.actors[&token.id].queued&&!self.actors[&token.id].pending_burst.is_empty();
        if has_burst{
            self.actors.get_mut(&token.id).unwrap().queued=false;
            self.commands.retain(|&cid|cid!=token.id);
            let active=self.promote_catchup_commands(token.id,now)?;
            if active{self.ensure_moving_controller(token.id);}
        }
        let a=self.actors.get_mut(&token.id).ok_or(RuntimeError::UnknownController)?;
        let speed=a.effective_speed();
        if !a.enabled||speed==0||a.catchup_backlog_us==0{return Ok(0);}
        let pre_backlog_us=a.catchup_backlog_us;
        let cap=if now<a.lag_penalty_until_tick{max_flush_us.min(CATCHUP_PENALTY_FLUSH_CAP_US)}else{max_flush_us};
        let flush_us=pre_backlog_us.min(cap);
        if flush_us==0{return Ok(0);}
        let mut dummy_report=StepReport::default();
        let consumed=Self::advance_catchup_trajectory(&mut self.world,a,speed,flush_us,&mut dummy_report)?;
        a.catchup_backlog_us=a.catchup_backlog_us.saturating_sub(consumed);
        a.bank_loaned_us=a.bank_loaned_us.min(a.catchup_backlog_us);
        let sawtooth_tripped=pre_backlog_us>=220_000&&consumed>=120_000&&now.saturating_sub(a.last_stall_tick)<=5&&a.record_sawtooth_strike(now);
        if sawtooth_tripped{
            self.note_sawtooth_penalty(token.id);
        }
        Ok(consumed)
    }
    fn prepare_interval(&mut self)->Result<StepReport,RuntimeError>{
        let mut report=StepReport::default();let now=self.world.tick().0;
        self.world.restrict_navigation_work(self.config.navigation_work);
        for _ in 0..self.config.commands_per_tick {
            let Some(id)=self.commands.pop_front() else {break};
            if self.catchup_enabled{
                self.actors.get_mut(&id).ok_or(RuntimeError::UnknownController)?.queued=false;
                let became_active=self.promote_catchup_commands(id,now)?;
                report.commands+=1;
                if became_active{self.ensure_moving_controller(id);}
                continue;
            }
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
                let start_pos=self.world.position(a.entity)?;
                let start_rev=self.world.motion_revision(a.entity)?;
                a.anchor_history_if_stale(now*50,start_rev,start_pos);
                a.integrated_tick=target_tick;
                a.integrated_micros=0;
                a.interval_moved=false;
                if now.saturating_sub(a.last_tick)>=u64::from(self.config.lease_ticks)&&!matches!(a.intent,Input::Stop|Input::RouteGoal(_)) {
                    let max_bank=a.max_bank_us(now);
                    self.world.stop_moving(a.entity)?;a.intent=Input::Stop;a.phase=Phase::Cancelled;
                    a.remainder=DirectionRemainder::default();a.prefix_legs.clear();a.refund_unwalked_backlog(max_bank);a.idle_since_tick=Some(target_tick);report.expired+=1;
                }
                let settled_goal=a.intent.goal().is_some()
                    &&matches!(a.phase,Phase::Arrived|Phase::Failed|Phase::Blocked|Phase::Cancelled)
                    &&!a.nav_queued;
                (matches!(a.intent,Input::Stop|Input::Direction{x:0,y:0})||settled_goal)
                    &&a.catchup_backlog_us==0
                    &&a.prefix_legs.is_empty()
                    &&self.world.movement_status(a.entity)?!=MovementStatus::Moving
            };
            if settle {
                if let Some(a)=self.actors.get_mut(&id){
                    if a.idle_since_tick.is_none(){a.idle_since_tick=Some(now);}
                }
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
                Err(WorldError::BlockedPosition|WorldError::Navigation(_))=>{let max_bank=a.max_bank_us(now);a.phase=Phase::Failed;a.nav_queued=false;a.refund_unwalked_backlog(max_bank);},
                Err(e)=>return Err(e.into()),
            }
        }
        // Controlled entities are not moved by World::advance_tick. Planning
        // happens here, then each actor consumes this interval exactly once.
        self.world.advance_tick()?;report.navigation_work=self.world.last_navigation_budget().used();
        Ok(report)
    }
    fn advance_catchup_trajectory(world:&mut World,a:&mut Controller,speed:u16,mut budget_us:u32,report:&mut StepReport)->Result<u32,RuntimeError>{
        let mut consumed=0u32;
        while budget_us>0{
            if let Some(mut leg)=a.prefix_legs.pop_front(){
                let take=budget_us.min(leg.remaining_us);
                if let Input::Direction{x,y}=leg.input{
                    if x!=0||y!=0{
                        let _=world.set_entity_facing_from_delta(a.entity,i32::from(x),i32::from(y));
                        let mut left=take;
                        while left>0{
                            let slice=left.min(INTERVAL_MICROS);
                            let before=world.position(a.entity)?;
                            let delta=a.remainder.displacement(i32::from(x),i32::from(y),speed,slice).map_err(|_|RuntimeError::Direction)?;
                            let map=world.collision_map().expect("runtime map");
                            let sample=slide_integer(before,delta,|from,to|map.segment_is_clear(from,to)).map_err(|_|RuntimeError::Direction)?;
                            let blocked=sample.position==before&&delta!=(GridPosition{x:0,y:0});
                            let status=if blocked{MovementStatus::Blocked}else{MovementStatus::Moving};
                            world.set_directional_position(a.entity,sample.position,status)?;
                            report.slide_queries+=u64::from(sample.queries);
                            left-=slice;
                            if blocked{break;}
                        }
                    }
                }
                leg.remaining_us-=take;
                budget_us-=take;
                consumed+=take;
                if leg.remaining_us>0{
                    a.prefix_legs.push_front(leg);
                    break;
                }else{
                    a.remainder=DirectionRemainder::default();
                }
                continue;
            }
            match a.intent{
                Input::Direction{x,y} if x!=0||y!=0=>{
                    let _=world.set_entity_facing_from_delta(a.entity,i32::from(x),i32::from(y));
                    let mut left=budget_us;
                    let mut blocked=false;
                    while left>0{
                        let slice=left.min(INTERVAL_MICROS);
                        let before=world.position(a.entity)?;
                        let delta=a.remainder.displacement(i32::from(x),i32::from(y),speed,slice).map_err(|_|RuntimeError::Direction)?;
                        let map=world.collision_map().expect("runtime map");
                        let sample=slide_integer(before,delta,|from,to|map.segment_is_clear(from,to)).map_err(|_|RuntimeError::Direction)?;
                        blocked=sample.position==before&&delta!=(GridPosition{x:0,y:0});
                        let status=if blocked{MovementStatus::Blocked}else{MovementStatus::Moving};
                        world.set_directional_position(a.entity,sample.position,status)?;
                        report.slide_queries+=u64::from(sample.queries);
                        left-=slice;
                        if blocked{break;}
                    }
                    a.phase=if blocked{Phase::Blocked}else{Phase::Running};
                    a.leg_integrated_us=a.leg_integrated_us.saturating_add(budget_us);
                    consumed+=budget_us;
                    if blocked{a.refund_unwalked_backlog(CATCHUP_MAX_BANK_US);}
                }
                Input::Goal(_)|Input::RouteGoal(_) if a.phase!=Phase::Failed=>{
                    let before=world.position(a.entity)?;
                    let state=world.entity_state(a.entity)?;
                    match state.navigation{
                        NavigationStatus::Pending{..}=>{a.phase=Phase::Waiting;}
                        NavigationStatus::Failed{..}=>{a.phase=Phase::Failed;a.refund_unwalked_backlog(CATCHUP_MAX_BANK_US);}
                        NavigationStatus::Ready{..}=>{
                            let mut left=budget_us;
                            while left>0{
                                let slice=left.min(INTERVAL_MICROS);
                                world.controlled_route_lite(a.entity,slice,NonZeroU16::new(speed).unwrap())?;
                                left-=slice;
                                if matches!(world.entity_state(a.entity)?.movement,MovementStatus::Arrived|MovementStatus::Blocked){
                                    break;
                                }
                            }
                            let used_us=budget_us.saturating_sub(left);
                            a.phase=match world.entity_state(a.entity)?.movement{
                                MovementStatus::Arrived=>Phase::Arrived,MovementStatus::Blocked=>Phase::Blocked,_=>Phase::Running,
                            };
                            a.leg_integrated_us=a.leg_integrated_us.saturating_add(used_us);
                            consumed+=used_us;
                            if matches!(a.phase,Phase::Arrived|Phase::Blocked){
                                // `integrate_actor` pre-deducted `extra_us` before calling `advance_catchup_trajectory`;
                                // if arrival/block ended early (`left > 0`), return the unspent portion of `extra_us` before refunding!
                                a.catchup_backlog_us=a.catchup_backlog_us.saturating_add(left);
                                a.refund_unwalked_backlog(CATCHUP_MAX_BANK_US);
                            }
                        }
                        _=>{}
                    }
                    let after=world.position(a.entity)?;
                    if after!=before{
                        let _=world.set_entity_facing_from_delta(a.entity,after.x-before.x,after.y-before.y);
                    }
                }
                _=>{}
            }
            break;
        }
        if a.intent==Input::Stop&&a.prefix_legs.is_empty(){
            if world.movement_status(a.entity)?==MovementStatus::Moving{
                world.stop_moving(a.entity)?;
            }
            a.phase=Phase::Cancelled;
            a.remainder=DirectionRemainder::default();
            a.refund_unwalked_backlog(CATCHUP_MAX_BANK_US);
        }
        Ok(consumed)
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
                a.reset_catchup(0,Some(current_tick));
                if matches!(a.intent,Input::Direction{..}) && world.movement_status(a.entity)?==MovementStatus::Moving{
                    world.stop_moving(a.entity)?;
                }
                return Ok(());
            }
            let before=world.position(a.entity)?;
            if a.catchup_backlog_us>0||!a.prefix_legs.is_empty(){
                let tail_moving=!matches!(a.intent,Input::Stop|Input::Direction{x:0,y:0});
                let has_prefix=!a.prefix_legs.is_empty();
                let has_undo=a.prefix_legs.front().is_some_and(|l|l.undo_overshoot);
                let budget_us=if tail_moving{
                    let extra_bps=if has_prefix{CATCHUP_CORNER_EXTRA_BPS}else{CATCHUP_EXTRA_BPS};
                    let extra_us=a.catchup_backlog_us.min(((u64::from(micros)*u64::from(extra_bps))/10_000)as u32);
                    let wait_route=a.prefix_legs.is_empty()&&a.intent.goal().is_some()&&!matches!(world.entity_state(a.entity)?.navigation,NavigationStatus::Ready{..});
                    if wait_route{
                        micros
                    }else{
                        a.catchup_backlog_us-=extra_us;
                        a.bank_loaned_us=a.bank_loaned_us.min(a.catchup_backlog_us.saturating_add(extra_us));
                        micros.saturating_add(extra_us)
                    }
                }else{
                    let glide_cap=if has_undo{(micros*3)/2}else{micros};
                    let glide_us=a.catchup_backlog_us.min(glide_cap);
                    a.catchup_backlog_us-=glide_us;
                    glide_us
                };
                Self::advance_catchup_trajectory(world,a,speed,budget_us,report)?;
                a.bank_loaned_us=a.bank_loaned_us.min(a.catchup_backlog_us);
                a.interval_moved|=world.position(a.entity)?!=before;
                return Ok(());
            }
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
                    a.leg_integrated_us=a.leg_integrated_us.saturating_add(micros);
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
                            a.leg_integrated_us=a.leg_integrated_us.saturating_add(micros);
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
