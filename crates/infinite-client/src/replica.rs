use std::{collections::VecDeque,num::NonZeroU16};
use infinite_core::{World,WorldError,EntityId,GridPosition,DirectionRemainder,DEFAULT_TICK_MS,NavigationStatus,MovementStatus,slide_integer};
use infinite_runtime::{Input,Phase};
use infinite_protocol::{asset::MapAsset,wire::{self,Authority,ServerFrame}};
use crate::display::DisplayTrack;
use crate::playback::DeliveryWindow;
use infinite_protocol::state_delta::StateHistory;

pub const PREDICTION_US:u64=200_000;
pub const CATCHUP_PREDICTION_US:u64=1_150_000;
const MANUAL_DISPLAY_EXTRA_US:u64=400_000;
pub const INPUT_HISTORY:usize=64;
#[derive(Debug)]
pub enum Error{Protocol(&'static str),World(WorldError),Session,Sequence,Capacity,Clock}
impl From<WorldError> for Error{fn from(e:WorldError)->Self{Self::World(e)}}
impl From<&'static str> for Error{fn from(e:&'static str)->Self{Self::Protocol(e)}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Receipt{Welcome,Applied,PreservedPending,Ignored,Clock,VisibilityWelcome,Visibility,Relocated}
#[derive(Clone,Copy,Debug)]
pub struct Sample{
    pub authoritative:GridPosition,pub logical:GridPosition,pub presentation:GridPosition,
    pub tick:u64,pub intent_seq:u64,pub phase:Phase,pub authority_phase:Phase,pub pending:usize,pub frozen:bool,
    pub navigation_work:u32,pub raw_error_squared:u128,pub replay_error_squared:u128,
    pub predicted_presentation:GridPosition,pub display_work:u32,pub display_waiting:bool,pub display_failures:u32,
    pub motion_from:GridPosition,pub motion_to:GridPosition,pub moving:bool,
}
#[derive(Clone,Copy)]
struct Sent{seq:u64,input:Input,at:u64}
const CLOCK_WINDOW:usize=8;
const CLOCK_MAX_AGE_US:u64=15_000_000;
const CLOCK_STEP_REANCHOR_US:i128=100_000;
#[derive(Clone,Copy)]
struct ClockSample{at:u64,rtt:u64,offset:i128}
#[derive(Default)]
struct Clock{pings:VecDeque<u64>,samples:VecDeque<ClockSample>,best_rtt:Option<u64>,offset:i128}
impl Clock{
    fn refresh_best(&mut self){
        self.best_rtt=None;
        for s in &self.samples{
            if self.best_rtt.is_none_or(|best|s.rtt<=best){
                self.best_rtt=Some(s.rtt);
                self.offset=s.offset;
            }
        }
    }
    fn pong(&mut self,sent:u64,server:u64,now:u64)->Result<(),Error>{
        let Some(i)=self.pings.iter().position(|&t|t==sent)else{return Err(Error::Clock);};
        if now<sent{return Err(Error::Clock);}
        self.pings.remove(i);let rtt=now-sent;
        // A genuine delayed echo after browser suspension is unusable for
        // calibration, not a broken session. Keep the previous clock estimate.
        if rtt>10_000_000{return Ok(());}
        while self.samples.front().is_some_and(|s|now.saturating_sub(s.at)>CLOCK_MAX_AGE_US){
            self.samples.pop_front();
        }
        let sample_offset=i128::from(server)-(i128::from(sent)+i128::from(now))/2;
        // If two consecutive fresh pongs diverge sharply from older pre-sleep/pre-skew
        // samples (e.g. OS suspend/resume or crystal step), drop pre-step history.
        if self.samples.back().is_some_and(|prev|(sample_offset-prev.offset).abs()<=25_000)
            && self.best_rtt.is_some_and(|_|(sample_offset-self.offset).abs()>CLOCK_STEP_REANCHOR_US)
        {
            let prev=self.samples.pop_back().unwrap();
            self.samples.clear();
            self.samples.push_back(prev);
        }
        if self.samples.len()==CLOCK_WINDOW{self.samples.pop_front();}
        self.samples.push_back(ClockSample{at:now,rtt,offset:sample_offset});
        self.refresh_best();
        Ok(())
    }
    fn calibrated(&self,now:u64)->bool{
        self.best_rtt.is_some() && self.samples.back().is_some_and(|s|now.saturating_sub(s.at)<=CLOCK_MAX_AGE_US)
    }
    fn age(&self,sample:u64,now:u64)->u64{
        if !self.calibrated(now){return 0;}
        (i128::from(now)+self.offset-i128::from(sample)).clamp(0,i128::from(u64::MAX))as u64
    }
}

/// Display-only continuation after the replay horizon, measured in microseconds.
/// Zero disables the corresponding continuation. The authority clock is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPredictionV1 {
    pub direction_us: u64,
    pub route_us: u64,
}
impl Default for DisplayPredictionV1 {
    fn default() -> Self {
        Self { direction_us: MANUAL_DISPLAY_EXTRA_US, route_us: PREDICTION_US }
    }
}

/// Two explicitly different client copies: confirmed replica and predicted
/// replica. Neither can supply positions/checkpoints to the server input API.
pub struct Client{
    display_prediction: DisplayPredictionV1,
    world:World,map_hash:[u8;32],initial_blocked_bitset:Vec<u8>,local_geometry_epoch:u64,confirmed:Option<EntityId>,predicted:Option<EntityId>,
    epoch:u64,actor:u64,instance:u64,connected:bool,auth:Option<Authority>,
    sent_seq:u64,history:VecDeque<Sent>,clock:Clock,last_now:u64,
    retired_seq:u64,
    auth_received:u64,auth_age:u64,anchor:u64,anchor_age:u64,advanced:u64,
    waiting_for_walkable_owner:bool,
    input:Input,phase:Phase,speed:u16,carry:DirectionRemainder,
    budget_slot:Option<u64>,work_in_slot:u32,total_work:u64,
    raw_error:u128,replay_error:u128,
    display:DisplayTrack,
    delivery:DeliveryWindow,
    catchup_mode:bool,
    datagram_mode:bool,
    state_history:StateHistory,
    remotes:Option<crate::visibility::RemoteSet>,remote_ack:Option<[u8;20]>,
}
fn squared(a:GridPosition,b:GridPosition)->u128{let x=i128::from(a.x)-i128::from(b.x);let y=i128::from(a.y)-i128::from(b.y);(x*x+y*y)as u128}
impl Client{
    pub fn new(mut map:MapAsset)->Self{let initial_blocked_bitset=map.map.blocked_bitset().to_vec();map.map.prepare_target_selection();Self{display_prediction:DisplayPredictionV1::default(),world:World::with_motion_map(DEFAULT_TICK_MS,map.map),map_hash:map.hash,initial_blocked_bitset,local_geometry_epoch:1,confirmed:None,predicted:None,
        epoch:0,actor:0,instance:0,connected:false,auth:None,sent_seq:0,retired_seq:0,history:VecDeque::new(),clock:Clock::default(),last_now:0,
        auth_received:0,auth_age:0,anchor:0,anchor_age:0,advanced:0,waiting_for_walkable_owner:false,input:Input::Stop,phase:Phase::Idle,speed:0,carry:DirectionRemainder::default(),
        budget_slot:None,work_in_slot:0,total_work:0,raw_error:0,replay_error:0,display:DisplayTrack::default(),delivery:DeliveryWindow::default(),catchup_mode:false,datagram_mode:false,state_history:StateHistory::default(),remotes:None,remote_ack:None}}
    /// Clamp lookahead to the available collision and navigation budgets.
    pub fn set_display_prediction(&mut self, limits: DisplayPredictionV1) {
        self.display_prediction = DisplayPredictionV1 {
            direction_us: limits.direction_us.min(MANUAL_DISPLAY_EXTRA_US),
            route_us: limits.route_us.min(PREDICTION_US),
        };
    }

    pub fn display_prediction(&self) -> DisplayPredictionV1 { self.display_prediction }

    pub fn set_catchup_mode(&mut self,enabled:bool){
        self.catchup_mode=enabled;
        self.display.set_damped_mode(enabled);
    }
    pub fn catchup_mode(&self)->bool{self.catchup_mode}
    pub fn set_datagram_mode(&mut self,enabled:bool){
        self.datagram_mode=enabled;
        if let Some(r)=&mut self.remotes{r.set_datagram_mode(enabled);}
    }
    pub fn datagram_mode(&self)->bool{self.datagram_mode}
    pub fn prediction_horizon_us(&self)->u64{if self.catchup_mode{CATCHUP_PREDICTION_US}else{PREDICTION_US}}
    pub fn catchup_backlog_us(&self)->u32{self.auth.as_ref().map_or(0,|a|a.catchup_backlog_us)}
    pub fn last_now_us(&self)->u64{self.last_now}
    pub fn movement_stamp16(&self,now:u64)->u16{
        if !self.catchup_mode||!self.connected{return 0;}
        let Some(a)=&self.auth else{return 0;};
        let ref_now=now.max(self.auth_received);
        // Idle owners may not get a fresh snapshot for several seconds. Use
        // clock samples received since that snapshot, including the first pong.
        let elapsed = ref_now.saturating_sub(self.auth_received);
        let local_elapsed_us = self.clock.age(a.sample_us, ref_now).max(elapsed);
        let est_server_ms=a.tick.saturating_mul(50).saturating_add(local_elapsed_us/1_000);
        ((est_server_ms%60_000)as u16)+1
    }
    pub fn local_geometry_epoch(&self)->u64{self.local_geometry_epoch}
    pub fn is_map_cell_blocked(&self,cell_x:u32,cell_y:u32)->Option<bool>{self.world.collision_map()?.is_cell_blocked(cell_x,cell_y).ok()}
    pub fn epoch(&self)->u64{self.epoch}
    pub fn sent_sequence(&self)->u64{self.sent_seq}
    pub fn received_sequence(&self)->u64{self.auth.as_ref().map_or(0,|a|a.received_seq)}
    /// A non-movement intent was accepted by the local transport. No damage or
    /// route is predicted here; server retirement will supersede old movement.
    pub fn commit_control(&mut self,seq:u64,now:u64)->Result<(),Error>{self.time(now)?;if !self.connected||self.auth.is_none(){return Err(Error::Session);}if seq<=self.sent_seq{return Err(Error::Sequence);}self.sent_seq=seq;Ok(())}
    pub fn receive_owned(&mut self,bytes:&[u8],retired:u64,received:u64,now:u64)->Result<Receipt,Error>{
        self.time(now)?;
        let full=match self.state_history.expand(bytes){
            Ok(f)=>f,
            Err(_) if self.datagram_mode => return Ok(Receipt::Ignored),
            Err(e)=>return Err(Error::Protocol(e)),
        };
        let ServerFrame::State(state)=wire::decode_server(&full)?else{return Err(Error::Protocol("owned state"));};
        if state.received_seq>received{return Err(Error::Sequence);}
        if self.datagram_mode&&self.auth.as_ref().is_some_and(|a|state.tick<=a.tick){
            return Ok(Receipt::Ignored);
        }
        let receipt=self.accept_scoped(state,now,Some(retired))?;if receipt!=Receipt::Ignored{self.state_history.commit(full)?;}Ok(receipt)
    }
    pub fn motion_revision(&self)->u32{self.auth.as_ref().map_or(0,|s|s.motion_revision)}
    pub fn authority(&self)->Option<&Authority>{self.auth.as_ref()}
    pub fn map_hash(&self)->&[u8;32]{&self.map_hash}
    pub fn simulation_witness(&self)->u32{
        let Some(a)=&self.auth else{return 0;};
        infinite_protocol::security::compute_authority_witness(
            &self.map_hash,self.epoch,a.tick,a.position,a.intent_seq,a.motion_revision,
        )
    }
    pub fn total_navigation_work(&self)->u64{self.total_work}
    pub fn domain_entity_column_capacity_bytes(&self)->usize{self.world.domain_entity_column_capacity_bytes()}
    pub fn can_send(&self)->bool{self.connected&&self.auth.is_some()&&self.history.len()<INPUT_HISTORY}
    fn time(&mut self,now:u64)->Result<(),Error>{if now<self.last_now{return Err(Error::Clock);}self.last_now=now;Ok(())}
    pub fn disconnect(&mut self)->Result<(),Error>{
        self.connected=false;self.history.clear();self.input=Input::Stop;self.phase=Phase::Cancelled;self.remotes=None;self.remote_ack=None;
        if let Some(id)=self.predicted{self.world.stop_moving(id)?;}Ok(())
    }
    pub fn ping(&mut self,now:u64)->Result<Vec<u8>,Error>{self.time(now)?;if !self.connected{return Err(Error::Session);}
        if self.clock.pings.len()==8{self.clock.pings.pop_front();}if self.clock.pings.back()==Some(&now){return Err(Error::Clock);}self.clock.pings.push_back(now);Ok(wire::ping(now))}
    /// Call only AFTER the transport accepted this exact serialized input.
    /// Creating a packet / moving a pointer must not move the predicted actor.
    pub fn commit_sent(&mut self,seq:u64,input:Input,now:u64)->Result<(),Error>{
        self.time(now)?;if !self.connected||self.auth.is_none(){return Err(Error::Session);}
        if seq<=self.sent_seq{return Err(Error::Sequence);}wire::command(self.epoch,seq,input)?;
        if input!=Input::KeepAlive&&self.history.len()==INPUT_HISTORY{return Err(Error::Capacity);}
        self.advance(now)?;self.sent_seq=seq;
        if input==Input::KeepAlive{return Ok(());}
        let fraction=self.elapsed(now).saturating_sub(self.advanced).min(49_999)as u32;
        self.history.push_back(Sent{seq,input,at:now});
        let changed=!self.input.same_motion(input)||matches!(self.phase,Phase::Failed|Phase::Blocked|Phase::Cancelled)||input==Input::Stop;
        if changed && !self.waiting_for_walkable_owner{
            let id=self.predicted.ok_or(Error::Session)?;
            // Commit the old intent's already elapsed fraction before replacing
            // its clock anchor. Dropping it rewinds every sub-tick goal/turn.
            // Use the same integer route/slide rules and existing time horizon;
            // this does not grant another world tick or navigation allowance.
            if fraction>0{self.advance_motion(id,fraction)?;}
            let prev_input=self.input;
            self.world.stop_moving(id)?;self.input=input;
            if self.catchup_mode{
                if let (Input::Direction{x:ox,y:oy},Input::Direction{x:nx,y:ny})=(prev_input,input){
                    if (ox!=0||oy!=0)&&(nx!=0||ny!=0){
                        self.carry.rotate_towards(nx,ny);
                    }else{
                        self.carry=DirectionRemainder::default();
                    }
                }else{
                    self.carry=DirectionRemainder::default();
                }
            }else{
                self.carry=DirectionRemainder::default();
            }
            self.anchor=now;self.anchor_age=0;self.advanced=0;
            self.phase=match input{Input::Stop=>Phase::Cancelled,Input::Direction{x:0,y:0}=>Phase::Idle,Input::Direction{..}=>Phase::Running,Input::Goal(_)|Input::RouteGoal(_)=>Phase::Waiting,Input::KeepAlive=>unreachable!()};
            if let(Some(goal),Some(speed))=(input.goal(),NonZeroU16::new(self.speed)){
                if self.world.queue_controlled_navigation(id,goal,speed,self.auth.as_ref().unwrap().arrival_radius).is_err(){self.phase=Phase::Failed;}
            }
        }self.input=input;Ok(())
    }
    pub fn receive(&mut self,bytes:&[u8],now:u64)->Result<Receipt,Error>{
        self.time(now)?;
        if bytes.starts_with(b"IS"){
            if !self.connected{return Err(Error::Session);}let r=self.remotes.as_mut().ok_or(Error::Session)?;
            let ack=r.apply(bytes,self.world.collision_map().unwrap(),now).map_err(|_|Error::Protocol("visible state"))?;
            let ack_seq=u64::from_le_bytes(ack[12..20].try_into().unwrap());
            if ack_seq>0{self.remote_ack=Some(ack);}
            return Ok(Receipt::Visibility);
        }
        if bytes.get(4)==Some(&132){
            if !self.connected||self.remotes.is_some(){return Err(Error::Session);}let(stream,owner)=infinite_protocol::visibility::decode_welcome(bytes)?;
            self.remotes=Some(crate::visibility::RemoteSet::new_with_mode(stream,owner,self.datagram_mode));return Ok(Receipt::VisibilityWelcome);
        }
        if bytes.get(4).is_some_and(|&kind|matches!(kind,129|131|133)){
            let full=self.state_history.expand(bytes)?;
            let ServerFrame::State(state)=wire::decode_server(&full)? else{return Err(Error::Protocol("expanded state"));};
            let receipt=self.accept(state,now)?;
            if receipt!=Receipt::Ignored{self.state_history.commit(full)?;}
            return Ok(receipt);
        }
        match wire::decode_server(bytes)?{
            ServerFrame::Welcome{epoch,actor,instance,map}=>{
                if map!=self.map_hash{return Err(Error::Protocol("map identity"));}
                if self.connected{return Err(Error::Session);}
                if let Some(id)=self.confirmed.take(){self.world.despawn(id)?;}if let Some(id)=self.predicted.take(){self.world.despawn(id)?;}
                self.world.reset_dynamic_obstacles_to_bitset(&self.initial_blocked_bitset);
                self.local_geometry_epoch=1;self.waiting_for_walkable_owner=false;
                self.epoch=epoch;self.actor=actor;self.instance=instance;self.connected=true;self.auth=None;self.history.clear();self.sent_seq=0;self.retired_seq=0;
                self.clock=Clock::default();self.input=Input::Stop;self.phase=Phase::Idle;self.carry=DirectionRemainder::default();self.raw_error=0;self.replay_error=0;self.display.reset();self.state_history.clear();self.remotes=None;self.remote_ack=None;Ok(Receipt::Welcome)
            },
            ServerFrame::Pong{sent_us,server_us}=>{if !self.connected{return Err(Error::Session);}self.clock.pong(sent_us,server_us,now)?;Ok(Receipt::Clock)},
            ServerFrame::State(state)=>self.accept(state,now),
        }
    }
    fn restore(&mut self,id:EntityId,s:&Authority)->Result<(),Error>{
        if let Some(c)=&s.cursor{self.world.restore_route_checkpoint(id,c.clone())?;}
        else{if !self.world.collision_map().unwrap().is_walkable(s.position){return Err(Error::Protocol("authority blocked"));}
            self.world.stop_moving(id)?;self.world.set_position(id,s.position)?;}
        Ok(())
    }
    fn accept(&mut self,state:Authority,now:u64)->Result<Receipt,Error>{
        self.accept_scoped(state,now,None)
    }
    fn accept_scoped(&mut self,state:Authority,now:u64,retirement:Option<u64>)->Result<Receipt,Error>{
        if !self.connected||state.epoch!=self.epoch{return Err(Error::Session);}
        if state.received_seq>self.sent_seq{return Err(Error::Sequence);}
        if let Some(a)=&self.auth{
            if state.tick<=a.tick{return Ok(Receipt::Ignored);}
            if state.motion_revision<a.motion_revision{return Err(Error::Sequence);}
            if state.sample_us<a.sample_us||state.received_seq<a.received_seq||state.processed_seq<a.processed_seq||state.intent_seq<a.intent_seq{return Err(Error::Sequence);}
        }
        let retired=retirement.unwrap_or(self.retired_seq);if retired<self.retired_seq||retired>self.sent_seq{return Err(Error::Sequence);}
        let relocated=self.auth.as_ref().is_some_and(|a|state.motion_revision>a.motion_revision);
        if let Some(last)=self.history.iter().rev().find(|v|!relocated&&v.seq>retired&&v.seq<=state.processed_seq){
            let authority_cancelled=state.input==Input::Stop&&state.phase==Phase::Cancelled;
            if state.intent_seq<last.seq||(state.intent_seq==last.seq&&state.input!=last.input&&!authority_cancelled){return Err(Error::Protocol("intent acknowledgement"));}
        }
        let (previous, previous_target) = if self.predicted.is_some() && !relocated {
            let mut sample = self.prediction_sample(now)?;
            (sample.presentation, self.visual_target(&mut sample, now)?)
        } else {
            (state.position, state.position)
        };
        let pre_accept_rem_us=self.elapsed(now).saturating_sub(self.advanced);
        let confirmed=match self.confirmed{Some(id)=>id,None=>{let id=self.world.spawn(state.position)?;self.confirmed=Some(id);id}};
        self.restore(confirmed,&state)?; // Full geometric/cursor validation before authority commit.
        // Only an explicit, validated server discontinuity retires all pending
        // old-location input and display debt. Ordinary corrections stay soft.
        if relocated{self.history.clear();self.display.reset();}
        let id=match self.predicted{Some(id)=>id,None=>{let id=self.world.spawn(state.position)?;self.predicted=Some(id);id}};
        self.retired_seq=retired;
        while self.history.front().is_some_and(|s|s.seq<=state.processed_seq.max(retired)){self.history.pop_front();}
        // During clock warm-up, compensate variable delivery only within one
        // continuous confirmed run. Do not count a server stall as network age
        // or stack this estimate on top of clock or server catch-up replay.
        let continuous = !relocated && self.history.is_empty()
            && state.phase == Phase::Running && state.catchup_backlog_us == 0
            && now.saturating_sub(self.auth_received) <= 1_000_000
            && self.auth.as_ref().is_some_and(|old| {
                old.phase == Phase::Running && old.catchup_backlog_us == 0
                    && old.input.same_motion(state.input) && old.speed == state.speed
                    && state.sample_us > old.sample_us && state.sample_us - old.sample_us <= 1_000_000
            });
        let excess = self.delivery.observe(now, state.sample_us, continuous);
        self.auth_received=now;self.auth_age=self.clock.age(state.sample_us,now);self.raw_error=squared(previous,state.position);self.speed=state.speed;
        let preserve=!self.history.is_empty();
        if self.waiting_for_walkable_owner && preserve {
            self.restart_prediction(id, state.position, state.arrival_radius)?;
        }
        self.waiting_for_walkable_owner=false;
        let mut held_catchup_prediction=false;
        if !preserve&&self.catchup_mode&&!relocated&&state.catchup_backlog_us>0&&state.speed>0&&state.phase!=Phase::Paused{
            let age_for_lead=if self.clock.best_rtt.is_some(){self.auth_age}else{250_000};
            let lead_budget_us=u64::from(state.catchup_backlog_us)
                .saturating_add(age_for_lead)
                .saturating_add(95_000);
            let allowable_lead=((u64::from(state.speed.max(160))*lead_budget_us)/1_000_000)+64;
            let dist_sq=squared(previous,state.position);
            let walkable=self.world.collision_map().unwrap().is_walkable(previous);
            let input_compatible=self.input.same_motion(state.input)
                ||(state.input==Input::Stop&&matches!(self.input,Input::Stop|Input::Direction{x:0,y:0}));
            if walkable&&input_compatible&&dist_sq<=u128::from(allowable_lead).pow(2){
                self.anchor=now;
                self.anchor_age=pre_accept_rem_us;
                self.advanced=0;
                held_catchup_prediction=true;
            }
        }
        if !preserve&&!held_catchup_prediction{
            if state.cursor.is_some(){self.world.copy_route_checkpoint(confirmed,id)?;}else{self.restore(id,&state)?;}
            self.input=state.input;self.phase=state.phase;self.carry=state.direction_remainder;
            self.anchor=now;
            self.anchor_age=if self.clock.calibrated(now){self.auth_age}else{excess};
            self.advanced=0;
            if self.catchup_mode&&!relocated&&state.catchup_backlog_us>0&&state.speed>0&&state.phase!=Phase::Paused{
                let mut left=state.catchup_backlog_us;
                while left>0{
                    let slice=left.min(50_000);
                    self.advance_motion(id,slice)?;
                    left-=slice;
                }
            }
        }
        self.auth=Some(state);
        let mut replayed = self.prediction_sample(now)?;
        self.replay_error = squared(previous, replayed.presentation);
        // The display tracks the visual target, including its bounded continuation.
        // An acknowledgement rebases that reference without taking a backward step.
        let target = self.visual_target(&mut replayed, now)?;
        self.display.rebase_prediction(previous_target, target);
        Ok(if relocated{Receipt::Relocated}else if preserve{Receipt::PreservedPending}else{Receipt::Applied})
    }
    fn restart_prediction(&mut self, id: EntityId, position: GridPosition, radius: u32) -> Result<(), Error> {
        self.world.set_position(id, position)?;
        self.anchor = self.last_now;
        self.anchor_age = 0;
        self.advanced = 0;
        self.carry = DirectionRemainder::default();
        if let (Some(goal), Some(speed)) = (self.input.goal(), NonZeroU16::new(self.speed)) {
            self.phase = if self.world.queue_controlled_navigation(id, goal, speed, radius).is_ok() {
                Phase::Waiting
            } else { Phase::Failed };
        } else if matches!(self.input, Input::Direction { x, y } if x != 0 || y != 0) {
            self.phase = Phase::Running;
        } else { self.phase = Phase::Idle; }
        Ok(())
    }
    fn elapsed(&self,now:u64)->u64{
        if !self.connected{return self.advanced;}
        let horizon=self.prediction_horizon_us();
        let mut target=self.anchor_age.saturating_add(now.saturating_sub(self.anchor)).min(horizon);
        if !self.history.is_empty(){
            // A stream of new inputs cannot renew the unconfirmed time budget,
            // while positive clock drift on a newly received snapshot must still
            // leave at least one simulation tick of responsive local prediction.
            if self.catchup_mode{
                // ShardOwnerGate elides stationary heartbeats for up to 20 ticks (1,000ms),
                // so `auth_received` may legitimately be up to 1s old when the first key is pressed;
                // `history.front().at + horizon` still enforces the same unconfirmed budget.
                let auth_silence_cap=1_100_000u64.saturating_add(horizon);
                let deadline=self.history.front().unwrap().at.saturating_add(horizon)
                    .min(self.auth_received.saturating_add(auth_silence_cap));
                target=target.min(deadline.saturating_sub(self.anchor));
            }else{
                let bounded_age=self.auth_age.min(horizon/2);
                let deadline=self.history.front().unwrap().at.saturating_add(horizon)
                    .min(self.auth_received.saturating_add(horizon.saturating_sub(bounded_age)));
                target=target.min(deadline.saturating_sub(self.anchor));
            }
        }else if let Some(a)=&self.auth{target=target.min(u64::from(a.lease_left)*50_000);}
        target
    }
    fn advance(&mut self,now:u64)->Result<(),Error>{
        if self.waiting_for_walkable_owner{return Ok(());}let Some(id)=self.predicted else{return Ok(());};let target=self.elapsed(now);let horizon=self.prediction_horizon_us();
        if self.budget_slot!=Some(now/50_000){self.budget_slot=Some(now/50_000);self.work_in_slot=0;}
        while self.advanced.saturating_add(50_000)<=target{
            let prepaid=self.world.navigation_budget().used();
            self.world.restrict_navigation_work(8192-self.work_in_slot);self.world.advance_tick()?;
            let used=self.world.last_navigation_budget().used()-prepaid;self.work_in_slot+=used;self.total_work+=u64::from(used);
            self.advance_motion(id,50_000)?;
            self.advanced+=50_000;
        }
        // Planning does not consume simulated movement time. Start it in the
        // input/render slot instead of waiting for the first full 50ms step.
        // The same allowance is shared with replay, display and remote tracks;
        // polling or replacing an input cannot replenish it.
        if self.connected&&self.phase==Phase::Waiting&&self.speed>0&&target<horizon{
            let prepaid=self.world.navigation_budget().used();
            self.world.restrict_navigation_work(8192-self.work_in_slot);
            self.world.plan_pending_navigation();
            let used=self.world.navigation_budget().used()-prepaid;
            self.work_in_slot+=used;self.total_work+=u64::from(used);
            match self.world.entity_state(id)?.navigation{
                NavigationStatus::Ready{..}=>self.phase=if self.world.entity_state(id)?.movement==MovementStatus::Arrived{Phase::Arrived}else{Phase::Running},
                NavigationStatus::Failed{..}=>self.phase=Phase::Failed,
                _=>{},
            }
        }Ok(())
    }
    fn advance_motion(&mut self,id:EntityId,micros:u32)->Result<(),Error>{
        if let Some(speed)=NonZeroU16::new(self.speed){match self.input{
                Input::Direction{x,y} if x!=0||y!=0=>{
                    let before=self.world.position(id)?;let delta=self.carry.displacement(i32::from(x),i32::from(y),self.speed,micros).map_err(|_|Error::Protocol("prediction direction"))?;
                    let map=self.world.collision_map().unwrap();let slide=slide_integer(before,delta,|a,b|map.segment_is_clear(a,b)).map_err(|_|Error::Protocol("prediction slide"))?;
                    self.world.set_position(id,slide.position)?;self.phase=if before==slide.position&&delta!=(GridPosition{x:0,y:0}){Phase::Blocked}else{Phase::Running};
                },
                Input::Goal(_)|Input::RouteGoal(_) if !matches!(self.phase,Phase::Failed|Phase::Cancelled|Phase::Arrived)=>{
                    match self.world.entity_state(id)?.navigation{
                        NavigationStatus::Pending{..}=>self.phase=Phase::Waiting,
                        NavigationStatus::Failed{..}=>self.phase=Phase::Failed,
                        NavigationStatus::Ready{..}=>{self.world.controlled_route_lite(id,micros,speed)?;self.phase=match self.world.entity_state(id)?.movement{MovementStatus::Arrived=>Phase::Arrived,MovementStatus::Blocked=>Phase::Blocked,_=>Phase::Running};},
                        _=>{},
                    }
                },_=>{},
        }}Ok(())
    }
    fn prediction_sample(&mut self,now:u64)->Result<Sample,Error>{
        self.time(now)?;self.advance(now)?;let id=self.predicted.ok_or(Error::Session)?;let a=self.auth.as_ref().ok_or(Error::Session)?;
        let logical=self.world.position(id)?;let mut presentation=logical;let elapsed=self.elapsed(now);let fraction=elapsed.saturating_sub(self.advanced).min(49_999)as u32;
        let mut motion_from=logical;let mut motion_to=logical;let mut moving=false;
        if self.connected&&!self.waiting_for_walkable_owner&&self.speed>0{match self.input{
            Input::Direction{x,y}=>{let mut carry=self.carry;let delta=carry.displacement(i32::from(x),i32::from(y),self.speed,fraction).map_err(|_|Error::Protocol("preview direction"))?;
                let map=self.world.collision_map().unwrap();presentation=slide_integer(logical,delta,|a,b|map.segment_is_clear(a,b)).map_err(|_|Error::Protocol("preview slide"))?.position;
                motion_from=GridPosition{x:0,y:0};motion_to=GridPosition{x:i32::from(x),y:i32::from(y)};moving=self.phase==Phase::Running&&(x!=0||y!=0);},
            Input::Goal(_)|Input::RouteGoal(_) if self.phase==Phase::Running=>{
                match self.world.controlled_presentation(id,fraction,NonZeroU16::new(self.speed).unwrap()){
                    Ok(p)=>{presentation=p.position;motion_from=p.heading_from;motion_to=p.heading_to;moving=!p.arrived;},
                    // Integer projection can make a subsegment clip a corner
                    // even when the complete route is certified. As with an
                    // actual blocked step, keep the last legal position. A
                    // read-only preview must not break rendering or prevent
                    // the next authority update; other errors still propagate.
                    Err(WorldError::BlockedPosition)=>{},
                    Err(e)=>return Err(e.into()),
                }
            },
            _=>{},
        }}
        Ok(Sample{authoritative:a.position,logical,presentation,tick:a.tick,intent_seq:self.history.back().map_or(a.intent_seq,|s|s.seq),
            phase:if self.speed==0{Phase::Paused}else{self.phase},authority_phase:a.phase,pending:self.history.len(),frozen:!self.connected||self.anchor_age.saturating_add(now.saturating_sub(self.anchor))>elapsed,
            navigation_work:self.work_in_slot,raw_error_squared:self.raw_error,replay_error_squared:self.replay_error,
            predicted_presentation:presentation,display_work:0,display_waiting:false,display_failures:0,
            motion_from,motion_to,moving:moving&&self.anchor_age.saturating_add(now.saturating_sub(self.anchor))<=elapsed})
    }
    fn visual_target(&self, sample:&mut Sample, now:u64) -> Result<GridPosition,Error> {
        let start = sample.presentation;
        if !self.connected || !sample.frozen || sample.phase != Phase::Running
            || self.waiting_for_walkable_owner || self.history.is_empty()
            || !self.history.iter().all(|sent| sent.input == self.input) {
            return Ok(start);
        }
        let extra = self.anchor_age.saturating_add(now.saturating_sub(self.anchor))
            .saturating_sub(self.elapsed(now));
        match self.input {
            Input::Direction{x,y} if x != 0 || y != 0 => {
                let map = self.world.collision_map().unwrap();
                let mut target = start;
                let mut remaining = extra.min(self.display_prediction.direction_us) as u32;
                let mut carry = DirectionRemainder::default();
                while remaining > 0 {
                    let step = remaining.min(infinite_core::MAX_DIRECTION_MICROS);
                    let delta = carry.displacement(i32::from(x),i32::from(y),self.speed,step)
                        .map_err(|_|Error::Protocol("manual display direction"))?;
                    target = slide_integer(target,delta,|a,b|map.segment_is_clear(a,b))
                        .map_err(|_|Error::Protocol("manual display collision"))?.position;
                    remaining -= step;
                }
                sample.moving = extra < self.display_prediction.direction_us && target != start;
                Ok(target)
            }
            Input::Goal(_) | Input::RouteGoal(_) => {
                // Sample the existing collision-checked path. This read-only forecast
                // consumes neither simulation ticks nor the navigation cursor.
                let Some(id) = self.predicted else { return Ok(start) };
                let Some(speed) = NonZeroU16::new(self.speed) else { return Ok(start) };
                let fraction = self.elapsed(now).saturating_sub(self.advanced).min(49_999);
                let limit = self.display_prediction.route_us;
                if limit <= fraction { return Ok(start); }
                let ahead = fraction.saturating_add(extra).min(limit) as u32;
                match self.world.controlled_presentation(id,ahead,speed) {
                    Ok(p) => {
                        sample.motion_from = p.heading_from;
                        sample.motion_to = p.heading_to;
                        sample.moving = !p.arrived && fraction.saturating_add(extra) < limit;
                        Ok(p.position)
                    }
                    Err(WorldError::BlockedPosition) => Ok(start),
                    Err(e) => Err(e.into()),
                }
            }
            _ => Ok(start),
        }
    }
    pub fn sample(&mut self,now:u64)->Result<Sample,Error>{
        let mut sample=self.prediction_sample(now)?;
        let visual_target=self.visual_target(&mut sample,now)?;
        let continuation=self.connected&&self.history.is_empty()&&sample.frozen&&sample.phase==Phase::Running&&sample.authority_phase==Phase::Running;
        let heading=continuation.then_some((i64::from(sample.motion_to.x)-i64::from(sample.motion_from.x),i64::from(sample.motion_to.y)-i64::from(sample.motion_from.y)));
        // A newer movement acknowledgement may place the server at a waiting
        // point after our local stop. Do not chase the older predicted endpoint
        // while waiting for that stop to be acknowledged. Only use this point
        // when every outstanding input is a stop: an old movement receipt must
        // never override a newer unacknowledged goal/direction.
        let waiting_stop=self.connected&&!self.history.is_empty()
            &&matches!(self.input,Input::Stop|Input::Direction{x:0,y:0})
            &&matches!(sample.authority_phase,Phase::Waiting|Phase::Blocked|Phase::Arrived|Phase::Cancelled|Phase::Idle)
            &&self.history.iter().all(|s|matches!(s.input,Input::Stop|Input::Direction{x:0,y:0}));
        // Hold small, unobstructed stop-timing prediction offsets while the
        // local actor is confirmed stationary so stopping mid-stride never
        // glides a standing/attacking actor backward; any residual offset
        // blends smoothly into the next movement.
        let stationary_hold_radius=if self.connected&&self.history.is_empty()&&!self.waiting_for_walkable_owner
            &&!sample.moving&&self.speed>0
            &&matches!(self.input,Input::Stop|Input::Direction{x:0,y:0})
            &&matches!(sample.phase,Phase::Cancelled|Phase::Idle|Phase::Arrived)
        {
            (u64::from(self.speed)*PREDICTION_US)/1_000_000
        }else{0};
        let shown=if waiting_stop{
            self.display.settle_stationary(self.world.collision_map().unwrap(),sample.presentation,sample.authoritative,now,self.speed,8192-self.work_in_slot)
        }else{self.display.update_local_with_hold(self.world.collision_map().unwrap(),visual_target,now,self.speed,8192-self.work_in_slot,heading,stationary_hold_radius)};
        if continuation&&shown.normal_motion{sample.moving=sample.motion_from!=sample.motion_to;}
        self.work_in_slot+=shown.work;self.total_work+=u64::from(shown.work);sample.presentation=shown.position;sample.navigation_work=self.work_in_slot;
        sample.display_work=shown.work;sample.display_waiting=shown.waiting;sample.display_failures=shown.failures;Ok(sample)
    }
    pub fn display_segment_is_clear(&self,from:GridPosition,to:GridPosition)->bool{self.world.collision_map().unwrap().segment_is_clear(from,to)}
    pub fn visibility_ack(&self)->Option<[u8;20]>{self.remote_ack}
    pub fn sample_remotes(&mut self,now:u64)->Result<Vec<crate::visibility::RemoteSample>,Error>{
        self.time(now)?;self.advance(now)?;let Some(r)=&mut self.remotes else{return Ok(Vec::new());};let(out,used)=r.sample(self.world.collision_map().unwrap(),now,8192-self.work_in_slot).map_err(|_|Error::Protocol("visible sample"))?;self.work_in_slot+=used;self.total_work+=u64::from(used);Ok(out)
    }
    pub fn select_goal(&self,target:GridPosition,radius:u8)->Option<GridPosition>{
        self.select_route_goal(target, radius, false)
    }
    pub fn select_route_goal(&self, target: GridPosition, radius: u8, shoreline: bool) -> Option<GridPosition> {
        self.world.collision_map()?.select_reachable_target(self.auth.as_ref()?.position, target, radius, shoreline)
    }
    /// Synchronize a dynamic obstacle change (such as a TD tower placement/sale or destructible gate)
    /// onto the local client prediction/display world, re-queuing active predicted goal navigation if cut.
    pub fn set_map_cell_blocked(
        &mut self,
        cell_x: u32,
        cell_y: u32,
        blocked: bool,
    ) -> Result<infinite_core::DynamicObstacleMutationReport, Error> {
        let report = self
            .world
            .mutate_dynamic_obstacle(cell_x, cell_y, blocked, &[], &[], 1, false)
            .map_err(|_| Error::Protocol("dynamic map obstacle"))?;
        if report.changed && report.invalidated_controlled_movers > 0 {
            if let (Some(id), Some(goal), Some(speed), Some(auth)) = (
                self.predicted,
                self.input.goal(),
                NonZeroU16::new(self.speed),
                self.auth.as_ref(),
            ) {
                if self.world.entity_state(id)?.movement == MovementStatus::Blocked {
                    if self
                        .world
                        .queue_controlled_navigation(id, goal, speed, auth.arrival_radius)
                        .is_ok()
                    {
                        self.phase = Phase::Waiting;
                    } else {
                        self.phase = Phase::Failed;
                    }
                }
            }
        }
        Ok(report)
    }

    /// Apply an authoritative `IM\x01` `DynamicMapDeltaWire` onto the client's local prediction
    /// and display `CollisionMap`, automatically re-queuing predicted navigation if cut by a new obstacle!
    pub fn apply_dynamic_map_delta(
        &mut self,
        delta: &infinite_protocol::map_delta::DynamicMapDeltaWire,
    ) -> Result<usize, Error> {
        if !self.connected {
            return Err(Error::Session);
        }
        // One geometry revision can span several chunks on a crowded map.
        if delta.geometry_epoch < self.local_geometry_epoch {
            return Ok(0);
        }
        let (width, height) = self.world.collision_map().unwrap().dimensions();
        if delta.map_width != width || delta.changes.iter().any(|c| c.cell_x >= width || c.cell_y >= height) {
            return Err(Error::Protocol("dynamic map bounds"));
        }
        let mut to_block = Vec::new();
        let mut to_unblock = Vec::new();
        // The normal server bitset diff is already in row order. Keep the last
        // write per cell before splitting by polarity, just like the JS scene.
        let key = |c: &infinite_protocol::map_delta::MapCellDelta| (c.cell_y, c.cell_x);
        let mut sorted;
        let changes = if delta.changes.is_sorted_by_key(key) {
            &delta.changes
        } else {
            sorted = delta.changes.clone();
            sorted.sort_by_key(key);
            &sorted
        };
        for writes in changes.chunk_by(|a, b| key(a) == key(b)) {
            let c = writes.last().unwrap();
            if c.blocked {
                to_block.push((c.cell_x, c.cell_y));
            } else {
                to_unblock.push((c.cell_x, c.cell_y));
            }
        }
        let mut invalidated_ctrl = 0usize;
        if !to_unblock.is_empty() {
            let rep = self
                .world
                .apply_replica_obstacles(&to_unblock, false)
                .map_err(|_| Error::Protocol("dynamic map unblock"))?;
            invalidated_ctrl += rep.invalidated_controlled_movers;
        }
        if !to_block.is_empty() {
            let rep = self
                .world
                .apply_replica_obstacles(&to_block, true)
                .map_err(|_| Error::Protocol("dynamic map block"))?;
            invalidated_ctrl += rep.invalidated_controlled_movers;
        }
        self.local_geometry_epoch = delta.geometry_epoch;
        if let (Some(id), Some(auth)) = (self.predicted, self.auth.as_ref()) {
            let map = self.world.collision_map().unwrap();
            if !map.is_walkable(self.world.position(id)?) {
                self.display.reset();
                if map.is_walkable(auth.position) {
                    self.restart_prediction(id, auth.position, auth.arrival_radius)?;
                    self.waiting_for_walkable_owner = false;
                } else {
                    self.world.stop_moving(id)?;
                    self.phase = Phase::Blocked;
                    self.waiting_for_walkable_owner = true;
                }
                return Ok(delta.changes.len());
            }
        }
        if invalidated_ctrl > 0 {
            if let (Some(id), Some(goal), Some(speed), Some(auth)) = (
                self.predicted,
                self.input.goal(),
                NonZeroU16::new(self.speed),
                self.auth.as_ref(),
            ) {
                if self.world.entity_state(id)?.movement == MovementStatus::Blocked {
                    if self
                        .world
                        .queue_controlled_navigation(id, goal, speed, auth.arrival_radius)
                        .is_ok()
                    {
                        self.phase = Phase::Waiting;
                    } else {
                        self.phase = Phase::Failed;
                    }
                }
            }
        }
        Ok(delta.changes.len())
    }
}
