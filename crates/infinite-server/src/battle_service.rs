//! Isolated local NB01/IC v6 reference host. Synthetic, stationary targets and
//! server-owned profiles exercise the targeted executor, not profession rules.
//! Account entities persist in this bounded fixture while disconnected, stopped
//! and ineligible as attack targets. Production logout policy is application-owned.
use std::{collections::{BTreeMap,VecDeque},num::NonZeroU32,sync::{Arc,atomic::{AtomicBool,AtomicU64,Ordering}},time::{Duration,Instant}};
use futures_util::{SinkExt,StreamExt};
use infinite_core::{GridPosition,EntityId,RouteCheckpoint,ConnectionId,NetworkBudget,ViewRect,CadenceGrace,CadenceTiming,MAX_COMBAT_SYNC_PACKET_BYTES};
use infinite_runtime::{ActorView,Config,ControlToken,MovementRuntime,BattleRuntime,BattleInput,ChasePolicy,TargetedAttack,AreaRule};
use infinite_protocol::{battle::{self,Command,Owner},wire,state_delta::StateEncoder};
use tokio::{net::{TcpListener,TcpStream},sync::{mpsc,oneshot,watch,Semaphore},time::timeout};
use tokio_tungstenite::{accept_hdr_async_with_config,tungstenite::{Message,protocol::WebSocketConfig,handshake::server::{Request,Response,ErrorResponse}}};
use crate::{service::{Account,Options},visibility::BattleVisibility};

const CONNECTIONS:usize=64;
const CAPACITY:usize=288;
/// Admission limits for the isolated application-owned host. Effects reserve
/// worst-case work in every 50ms interval; waits do not charge resource/cooldown.
#[derive(Clone,Copy,Debug)]
pub struct AdmissionConfig{
 pub effect_work:NonZeroU32,
 pub maximum_wait_ticks:u32,
 pub cast_attempts_per_step:usize,
}
impl Default for AdmissionConfig{fn default()->Self{Self{effect_work:NonZeroU32::new(4096).unwrap(),maximum_wait_ticks:100,cast_attempts_per_step:CAPACITY}}}
impl AdmissionConfig{
 fn validate(self)->Result<(),String>{
  if self.effect_work.get()as usize>infinite_core::MAX_EFFECT_WORK||self.maximum_wait_ticks==0||self.cast_attempts_per_step==0||self.cast_attempts_per_step>CAPACITY{return Err("battle admission configuration".into());}Ok(())
 }
 fn install(self,runtime:&mut BattleRuntime)->Result<(),String>{
  self.validate()?;
  runtime.configure_effect_work_limit(self.effect_work).map_err(|e|format!("effect admission: {e:?}"))?;
  runtime.configure_cast_wait_policy(infinite_runtime::CastWaitPolicy{maximum_wait_ticks:self.maximum_wait_ticks,attempts_per_step:self.cast_attempts_per_step}).map_err(|e|format!("cast wait: {e:?}"))
 }
}
#[cfg(test)]mod admission_config_tests{
 use super::*;
 #[test]fn invalid_limits_are_rejected_before_application_work(){
  let base=AdmissionConfig::default();assert!(base.validate().is_ok());
  for bad in [AdmissionConfig{effect_work:NonZeroU32::new(4097).unwrap(),..base},AdmissionConfig{maximum_wait_ticks:0,..base},AdmissionConfig{cast_attempts_per_step:0,..base},AdmissionConfig{cast_attempts_per_step:CAPACITY+1,..base}]{assert!(bad.validate().is_err());}
 }
}
const SEND_TIMEOUT:Duration=Duration::from_millis(500);
#[derive(Clone,Copy,Debug)]
pub struct Target{pub position:GridPosition,pub health:NonZeroU32}
pub fn targets(text:&str)->Result<Vec<Target>,String>{
 let mut out=Vec::new();for line in text.lines().filter(|l|!l.trim().is_empty()){
  let p:Vec<_>=line.split_whitespace().collect();if p.len()!=3||out.len()==battle::MAX_TARGETS{return Err("target format/capacity".into());}
  out.push(Target{position:GridPosition{x:p[0].parse().map_err(|_|"target x")?,y:p[1].parse().map_err(|_|"target y")?},health:NonZeroU32::new(p[2].parse().map_err(|_|"target health")?).ok_or("target health zero")?});
 }if out.is_empty(){return Err("no targets".into());}Ok(out)
}
fn profile()->TargetedAttack{TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:500,recovery:None},windup_ms:150,range:1536,damage:NonZeroU32::new(10).unwrap(),require_sight:true}}
fn view_at(p:GridPosition)->ViewRect{ViewRect{min:GridPosition{x:p.x.saturating_sub(16384),y:p.y.saturating_sub(12288)},max:GridPosition{x:p.x.saturating_add(16384),y:p.y.saturating_add(12288)}}}
struct Snapshot{view:ActorView,cursor:Option<RouteCheckpoint>,sample_us:u64,owner:Owner}
/// Idle/arrived owner state needs a bounded heartbeat, not a fresh motion snapshot on
/// every world tick. Commands/phase/identity changes still publish immediately;
/// live routes retain the full cadence, including stationary planning steps.
#[derive(Default)]
struct OwnerGate{last:Option<(ActorView,Owner)>}
impl OwnerGate{
 fn due(&self,view:ActorView,owner:Owner)->bool{
  let Some((old,old_owner))=self.last else{return true;};
  let arrived=matches!(view.input,infinite_runtime::Input::Goal(_)|infinite_runtime::Input::RouteGoal(_))&&view.phase==infinite_runtime::Phase::Arrived;
  if (view.input!=infinite_runtime::Input::Stop&&!arrived)||view.tick.0.saturating_sub(old.tick.0)>=5{return true;}
  let mut comparable=view;comparable.tick=old.tick;comparable.lease_left=old.lease_left;
  comparable!=old||owner!=old_owner
 }
 fn published(&mut self,view:ActorView,owner:Owner){self.last=Some((view,owner));}
}
#[cfg(test)]mod owner_gate_tests{
 use super::*;
 fn sample()->(ActorView,Owner){let map=infinite_core::CollisionMap::new(GridPosition{x:0,y:0},NonZeroU32::new(8).unwrap(),NonZeroU32::new(8).unwrap(),NonZeroU32::new(256).unwrap()).unwrap();let mut r=MovementRuntime::new(map,Config::default()).unwrap();r.attach(ControlToken{id:1,epoch:1},GridPosition{x:256,y:256},3200).unwrap();(r.view(1).unwrap(),Owner{retired:0,received:0,intent:0,target:None,phase:infinite_runtime::BattlePhase::Idle})}
 #[test]fn idle_heartbeat_is_bounded_but_semantic_changes_are_immediate(){let(v,o)=sample();let mut g=OwnerGate::default();assert!(g.due(v,o));g.published(v,o);let mut next=v;next.tick.0+=4;next.lease_left=0;assert!(!g.due(next,o));next.tick.0+=1;assert!(g.due(next,o));next.tick.0=v.tick.0+1;
  assert!(g.due(next,Owner{received:1,retired:1,..o}));assert!(g.due(next,Owner{phase:infinite_runtime::BattlePhase::Windup,..o}));next.motion_revision+=1;assert!(g.due(next,o));next.motion_revision=v.motion_revision;next.position.x+=1;assert!(g.due(next,o));
 }
 #[test]fn route_and_direction_never_lose_a_snapshot_even_before_they_move(){let(v,o)=sample();for input in [infinite_runtime::Input::RouteGoal(GridPosition{x:512,y:256}),infinite_runtime::Input::Direction{x:1,y:0}]{let mut v=v;v.input=input;let mut g=OwnerGate::default();g.published(v,o);v.tick.0+=1;assert!(g.due(v,o));}}
 #[test]fn arrived_goal_uses_heartbeat_but_changes_publish_immediately(){
  let(mut v,o)=sample();v.input=infinite_runtime::Input::RouteGoal(GridPosition{x:512,y:256});v.phase=infinite_runtime::Phase::Arrived;let mut g=OwnerGate::default();g.published(v,o);v.tick.0+=1;assert!(!g.due(v,o));
  assert!(g.due(v,Owner{phase:infinite_runtime::BattlePhase::Dead,..o}));assert!(g.due(v,Owner{received:1,..o}));
  let mut next=v;next.input=infinite_runtime::Input::RouteGoal(GridPosition{x:768,y:256});assert!(g.due(next,o));next=v;next.speed=0;assert!(g.due(next,o));next=v;next.position.x+=1;assert!(g.due(next,o));next=v;next.motion_revision+=1;assert!(g.due(next,o));
  for phase in [infinite_runtime::Phase::Waiting,infinite_runtime::Phase::Running,infinite_runtime::Phase::Paused,infinite_runtime::Phase::Blocked,infinite_runtime::Phase::Failed]{next=v;next.phase=phase;g.published(next,o);next.tick.0+=1;assert!(g.due(next,o));}
  g.published(v,o);v.tick.0+=4;assert!(!g.due(v,o));v.tick.0+=1;assert!(g.due(v,o));
 }
 #[test]fn full_rate_and_gated_delta_streams_preserve_control_and_movement(){
  use infinite_client::battle::BattleClient;use infinite_protocol::asset::MapAsset;use infinite_runtime::Input;
  let map=||MapAsset{map:infinite_core::CollisionMap::new(GridPosition{x:0,y:0},NonZeroU32::new(64).unwrap(),NonZeroU32::new(64).unwrap(),NonZeroU32::new(256).unwrap()).unwrap(),hash:[9;32]};
  let movement=MovementRuntime::new(map().map,Config::default()).unwrap();let mut b=BattleRuntime::new(movement,2,CadenceGrace{maximum:80,divisor:NonZeroU32::new(10).unwrap()},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let token=ControlToken{id:1,epoch:19};let mut profile=profile();profile.range=256;profile.windup_ms=87;
  let owner=b.attach(token,GridPosition{x:1000,y:1000},3200,100,NonZeroU32::new(100).unwrap(),profile).unwrap();let target=b.attach(ControlToken{id:2,epoch:1},GridPosition{x:2500,y:1000},0,100,NonZeroU32::new(100).unwrap(),profile).unwrap();
  let mut clients=[BattleClient::new(map()),BattleClient::new(map())];let welcome=battle::welcome(&battle::Welcome{epoch:19,actor:1,instance:18,map:[9;32],stream:20,owner,targets:vec![target]}).unwrap();for c in &mut clients{c.receive(&welcome,0).unwrap();}
  let mut encoders=[StateEncoder::default(),StateEncoder::default()];let mut gate=OwnerGate::default();let mut packets=[0;2];let mut sequence=0;
  for tick in 0..=100{let now=tick*50_000;
   let view=b.movement().view(1).unwrap();let meta:Owner=b.view(1).unwrap().into();let full:Arc<[u8]>=wire::state(view,b.movement().checkpoint(1).unwrap().as_ref(),now).into();
   for i in 0..2{if i==1&&!gate.due(view,meta){continue;}let bytes=battle::owner(meta,&encoders[i].encode(&full).unwrap()).unwrap();clients[i].receive(&bytes,now).unwrap();encoders[i].commit_sent(full.clone()).unwrap();encoders[i].acknowledge(19,tick).unwrap();packets[i]+=1;if i==1{gate.published(view,meta);}}
   let a=clients[0].movement_mut().sample(now).unwrap();let c=clients[1].movement_mut().sample(now).unwrap();assert_eq!((a.authoritative,a.logical,a.phase,a.pending),(c.authoritative,c.logical,c.phase,c.pending));assert_eq!(clients[0].metadata(),clients[1].metadata());
   let input=match tick{2=>Some(BattleInput::Move(Input::RouteGoal(GridPosition{x:4000,y:1000}))),3=>Some(BattleInput::Attack(target)),12=>Some(BattleInput::CancelAttack),14=>Some(BattleInput::Move(Input::Direction{x:-32767,y:0})),16=>Some(BattleInput::Move(Input::Stop)),25=>Some(BattleInput::Attack(target)),70=>Some(BattleInput::CancelAttack),_=>None};
   if let Some(input)=input{sequence+=1;let packet=clients[0].command(sequence,input).unwrap();for c in &mut clients{c.commit(&packet,now).unwrap();}b.submit(token,sequence,input).unwrap();}b.step().unwrap();b.clear_feedback();
  }
  assert!(packets[1]<packets[0]/2,"stationary snapshots were actually elided");
 }
}
#[cfg(test)]mod arrived_replica_tests{
 use super::*;
 #[test]fn heartbeat_after_arrival_preserves_prediction_control_death_and_new_commands(){
  use infinite_client::battle::BattleClient;use infinite_protocol::asset::MapAsset;use infinite_runtime::{Input,ControlInterruption};use infinite_core::{ControlSpec,ControlKind};
  let n=|v|NonZeroU32::new(v).unwrap();let map=||MapAsset{map:infinite_core::CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),hash:[9;32]};
  let mut b=BattleRuntime::new(MovementRuntime::new(map().map,Config::default()).unwrap(),2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let token=ControlToken{id:1,epoch:19};let source=ControlToken{id:2,epoch:1};
  let owner=b.attach(token,GridPosition{x:1000,y:1000},3200,100,n(100),profile()).unwrap();let target=b.attach(source,GridPosition{x:2500,y:1000},0,100,n(100),TargetedAttack{damage:n(100),range:5000,windup_ms:0,..profile()}).unwrap();
  let mut clients=[BattleClient::new(map()),BattleClient::new(map())];let welcome=battle::welcome(&battle::Welcome{epoch:19,actor:1,instance:18,map:[9;32],stream:20,owner,targets:vec![target]}).unwrap();for c in &mut clients{c.receive(&welcome,0).unwrap();}
  let mut encoders=[StateEncoder::default(),StateEncoder::default()];let mut gate=OwnerGate::default();let(mut packets,mut sequence,mut arrived,mut paused,mut dead)=([0;2],0,0,0,0);
  for tick in 0..=220{let now=tick*50_000;let view=b.movement().view(1).unwrap();let meta:Owner=b.view(1).unwrap().into();arrived+=usize::from(view.phase==infinite_runtime::Phase::Arrived);paused+=usize::from(view.phase==infinite_runtime::Phase::Paused);dead+=usize::from(meta.phase==infinite_runtime::BattlePhase::Dead);
   let full:Arc<[u8]>=wire::state(view,b.movement().checkpoint(1).unwrap().as_ref(),now).into();
   for i in 0..2{if i==1&&!gate.due(view,meta){continue;}let packet=battle::owner(meta,&encoders[i].encode(&full).unwrap()).unwrap();clients[i].receive(&packet,now).unwrap();encoders[i].commit_sent(full.clone()).unwrap();encoders[i].acknowledge(19,tick).unwrap();packets[i]+=1;if i==1{gate.published(view,meta);}}
   let a=clients[0].movement_mut().sample(now).unwrap();let c=clients[1].movement_mut().sample(now).unwrap();assert_eq!((a.authoritative,a.logical,a.phase,a.pending),(c.authoritative,c.logical,c.phase,c.pending),"tick {tick}");assert_eq!(clients[0].metadata(),clients[1].metadata(),"tick {tick}");
   let goal=match tick{2=>Some(GridPosition{x:1407,y:1261}),50=>Some(GridPosition{x:1901,y:1067}),180=>Some(GridPosition{x:1207,y:1305}),_=>None};if let Some(goal)=goal{sequence+=1;let input=BattleInput::Move(Input::RouteGoal(goal));let packet=clients[0].command(sequence,input).unwrap();for c in &mut clients{c.commit(&packet,now).unwrap();}b.submit(token,sequence,input).unwrap();}
   if tick==35{b.apply_control(target,token,ControlSpec{kind:ControlKind::Stun,duration_ms:n(175),move_bps:0},ControlInterruption::Pending).unwrap();}
   if tick==150{b.submit(source,1,BattleInput::Attack(owner)).unwrap();}if tick==160{b.revive(token,n(100)).unwrap();}
   b.step().unwrap();b.clear_feedback();
  }
  assert!(arrived>100&&paused>0&&dead>0);assert!(packets[1]<packets[0]/2,"actual terminal route packets must be reduced: {packets:?}");
 }
}

enum Inbound{Command(Command),Application(infinite_protocol::application::Request),Ack([u8;20])}
struct Join{account:Account,token:ControlToken,inputs:mpsc::Receiver<Inbound>,states:watch::Sender<Option<Arc<Snapshot>>>,packets:mpsc::Sender<Vec<u8>>,reply:oneshot::Sender<Result<(u64,EntityId),String>>}
struct Peer{token:ControlToken,inputs:mpsc::Receiver<Inbound>,states:watch::Sender<Option<Arc<Snapshot>>>,packets:mpsc::Sender<Vec<u8>>,visibility:ConnectionId,owner_gate:OwnerGate,application:crate::application_requests::RequestWindow,deferred:Option<Inbound>}
#[derive(Default)]
struct Counters{accepted:AtomicU64,closed:AtomicU64,received_bytes:AtomicU64,sent_bytes:AtomicU64,states:AtomicU64,deltas:AtomicU64,encode_ns:AtomicU64,history_peak:AtomicU64,exit_counts:[AtomicU64;8]}
#[path="battle_tick_trace.rs"]
mod battle_tick_trace;
#[derive(Default)]
struct Metrics{trace:Option<battle_tick_trace::TickTrace>,idle_skipped:u64,idle_ns:u128,ticks:u64,commands:u64,rejected:u64,events:u64,work:u64,total_ns:u128,max_ns:u128,late:u64,histogram:Vec<u64>,acks:u64,input_depth:usize,budget_exhausted:u64,simulate_ns:u128,application_ns:u128,owner_ns:u128,capture_ns:u128,poll_ns:u128,cache_sample_peak:usize,queue_sample_peak:usize,retries:usize,blocked:usize,notice_counts:[u64;7],observe_failures:u64,input_retire_counts:[u64;11]}
impl Metrics{fn json(&self,c:&Counters)->String{let r=|a:&AtomicU64|a.load(Ordering::Relaxed);format!("{{\"ticks\":{},\"commands\":{},\"rejected_inputs\":{},\"combat_events\":{},\"navigation_work\":{},\"tick_mean_us\":{},\"tick_max_us\":{},\"late_over_50ms\":{},\"connections\":{},\"closed\":{},\"received_payload_bytes\":{},\"sent_payload_bytes\":{},\"owner_states\":{},\"owner_deltas\":{},\"owner_encode_ns\":{},\"owner_history_peak_bytes\":{}}}\n",self.ticks,self.commands,self.rejected,self.events,self.work,self.total_ns as f64/self.ticks.max(1)as f64/1000.0,self.max_ns as f64/1000.0,self.late,r(&c.accepted),r(&c.closed),r(&c.received_bytes),r(&c.sent_bytes),r(&c.states),r(&c.deltas),r(&c.encode_ns),r(&c.history_peak))}}
impl Metrics{
 fn percentile_us(&self,p:u64)->u64{self.percentile_permille(p*10)}
 fn percentile_permille(&self,p:u64)->u64{if self.ticks==0{return 0;}let target=(u128::from(self.ticks)*u128::from(p)+999)/1000;let mut sum=0u128;for(i,&n)in self.histogram.iter().enumerate(){sum+=u128::from(n);if sum>=target{return if i+1==self.histogram.len(){((self.max_ns+999)/1000)as u64}else{(i as u64+1)*50};}}0}
 fn phase_costs(&self)->[u128;5]{[self.simulate_ns,self.application_ns,self.owner_ns,self.capture_ns,self.poll_ns]}
 fn trace_tick(&mut self,start:Instant,begin:Instant,tick:u64,idle:bool,late_us:u64,total_ns:u128,before:[u128;5]){if self.trace.is_none(){return;}let after=self.phase_costs();let mut row=[begin.duration_since(start).as_micros()as u64,tick,u64::from(idle),total_ns as u64,0,0,0,0,0,late_us];for i in 0..5{row[4+i]=(after[i]-before[i])as u64;}self.trace.as_mut().unwrap().push(row);}
 fn extended_json(&self,c:&Counters)->String{let mut base=self.json(c);base.truncate(base.trim_end_matches("}\n").len());base.push_str(&format!(",\"connection_exit_counts\":{:?},\"network_notice_counts\":{:?},\"observe_failures\":{},\"input_retire_counts\":{:?}}}\n",c.exit_counts.each_ref().map(|v|v.load(Ordering::Relaxed)),self.notice_counts,self.observe_failures,self.input_retire_counts));let mut result=format!("{},\"tick_p50_us_upper\":{},\"tick_p95_us_upper\":{},\"tick_p99_us_upper\":{},\"tick_p999_us_upper\":{},\"inbound_acks\":{},\"max_input_depth\":{},\"input_budget_exhausted_ticks\":{},\"simulate_ns\":{},\"owner_snapshot_ns\":{},\"capture_observe_ns\":{},\"poll_ns\":{},\"sampled_sync_cache_peak_bytes\":{},\"sampled_packet_queue_peak\":{},\"retries\":{},\"blocked_writes\":{},\"idle_skipped_ticks\":{},\"idle_cpu_ns\":{},\"application_ns\":{}}}\n",base.trim_end_matches("}\n"),self.percentile_us(50),self.percentile_us(95),self.percentile_us(99),self.percentile_permille(999),self.acks,self.input_depth,self.budget_exhausted,self.simulate_ns,self.owner_ns,self.capture_ns,self.poll_ns,self.cache_sample_peak,self.queue_sample_peak,self.retries,self.blocked,self.idle_skipped,self.idle_ns,self.application_ns);if let Some(trace)=&self.trace{result.truncate(result.trim_end_matches("}\n").len());result.push_str(&trace.json_fields());result.push_str("}\n");}result}
}
// Fixed cardinality diagnostics: no credentials, packet payloads or per-peer history.
// Exit order: clean, owner ACK timeout, stream ended, owner ended, send timeout,
// rate limit, invalid ACK, other. Notices follow NetworkNoticeKind order below.
fn connection_exit(result:&Result<(),&str>)->usize{match *result{Ok(())=>0,Err("owner ACK timeout")=>1,Err("stream ended")=>2,Err("owner ended")=>3,Err("stream send timeout"|"owner send timeout"|"pong timeout"|"welcome timeout")=>4,Err("rate limit")=>5,Err("stream ACK identity"|"stream ACK not sent"|"ACK epoch"|"owner ACK not sent")=>6,Err(_)=>7}}
fn notice_index(kind:infinite_core::NetworkNoticeKind)->usize{use infinite_core::NetworkNoticeKind::*;match kind{Disconnected=>0,AckTimeout=>1,BlockedTimeout=>2,InvalidWriter=>3,EncodeFailed(_)=>4,MotionEncodeFailed(_)=>5,ComponentEncodeFailed(_)=>6}}
fn retire(id:u64,peers:&mut BTreeMap<u64,Peer>,b:&mut BattleRuntime,v:&mut BattleVisibility,application:&mut dyn crate::battle_application::BattleApplication)->Result<(),String>{
 if let Some(p)=peers.remove(&id){let entity=b.movement().view(id).map_err(|e|format!("retire identity: {e:?}"))?.entity;application.session_closed(p.token,entity)?;b.revoke(p.token).map_err(|e|format!("revoke: {e:?}"))?;
  // Closing loses the unacknowledged stream explicitly. Reconnect receives a
  // fresh stream/reset snapshot; it never resumes an ACK baseline it did not own.
  drop(v.remove(p.visibility).map_err(|e|format!("remove: {e:?}"))?);
 }Ok(())
}
#[cfg(test)]
fn simulate(b:BattleRuntime,joins:mpsc::Receiver<Join>,stop:Arc<AtomicBool>,start:Instant,stream:u64,dummies:Vec<(ControlToken,EntityId,NonZeroU32)>,layout:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,abilities:u8)->Result<Metrics,String>{simulate_observed(b,joins,stop,start,stream,dummies,layout,area,attack,abilities,Box::new(crate::battle_application::NoApplication))}
fn simulate_observed(mut b:BattleRuntime,mut joins:mpsc::Receiver<Join>,stop:Arc<AtomicBool>,start:Instant,stream:u64,mut dummies:Vec<(ControlToken,EntityId,NonZeroU32)>,layout:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,abilities:u8,mut application:Box<dyn crate::battle_application::BattleApplication>)->Result<Metrics,String>{
 let application_population=application.manages_population();let mut application_players=Vec::with_capacity(CONNECTIONS);
 let mut peers=BTreeMap::<u64,Peer>::new();let mut visibility=BattleVisibility::for_battle(stream,CONNECTIONS,&b).map_err(|e|format!("visibility: {e:?}"))?;
 let mut life_epoch=1u64;let mut respawn=vec![None;dummies.len()];let mut m=Metrics{trace:battle_tick_trace::TickTrace::from_env(start),histogram:vec![0;4001],..Metrics::default()};let mut next=start+Duration::from_millis(50);let mut input_cursor=0usize;let mut owner_cursor=0usize;
 while !stop.load(Ordering::Acquire){
  std::thread::sleep(next.saturating_duration_since(Instant::now()));let now=Instant::now();let wake_late_us=now.saturating_duration_since(next).as_micros()as u64;if now.duration_since(next)>Duration::from_millis(50){m.late+=1;}if now.duration_since(next)>Duration::from_millis(200){next=now;}next+=Duration::from_millis(50);let before=m.phase_costs();let begin=Instant::now();
  for _ in 0..16{let Ok(j)=joins.try_recv()else{break;};if j.reply.is_closed(){continue;}
   retire(j.token.id,&mut peers,&mut b,&mut visibility,application.as_mut())?;
   let fresh=b.view(j.token.id).is_err();
   // Training recovery effects are part of fresh-player admission, not work
   // that may fail after partially installing the player's loadout.
   if fresh&&abilities!=0{
    match b.check_effect_work_capacity(NonZeroU32::new(if abilities>=5{2}else{1}).unwrap()){
     Ok(())=>{},
     Err(infinite_runtime::BattleError::Effect(infinite_core::EffectError::WorkCapacity))=>{let _=j.reply.send(Err("player effect capacity".into()));continue;},
     Err(e)=>return Err(format!("player effect preflight: {e:?}")),
    }
   }
   let result=if !fresh{b.renew(j.token).map(|_|())}else{b.attach(j.token,j.account.position,j.account.speed,100,NonZeroU32::new(100).unwrap(),attack).map(|_|())};
   if let Err(e)=result{let _=j.reply.send(Err(format!("admission: {e:?}")));continue;}
   if abilities!=0{if fresh{training_owner(&mut b,j.token,j.account.id,area,attack,abilities,application.as_ref())?;}}else{b.set_area_rule(j.token,area).map_err(|e|format!("area: {e:?}"))?;}
   let actor=b.movement().view(j.token.id).map_err(|e|format!("joined: {e:?}"))?;
   if !application.admit_session(&mut b,j.account.id,j.token,actor.entity)?{
    application.session_closed(j.token,actor.entity)?;b.revoke(j.token).map_err(|e|format!("admission revoke: {e:?}"))?;
    let _=j.reply.send(Err("application capacity".into()));continue;
   }
   if abilities>=5{b.set_perception_target(j.token,true).map_err(|e|format!("perception join: {e:?}"))?;}
   match if abilities!=0{visibility.attach_owner(view_at(actor.position),actor.entity,j.packets.clone())}else{visibility.attach(view_at(actor.position),j.packets.clone())}{
    Ok((id,s))=>{peers.insert(j.token.id,Peer{token:j.token,inputs:j.inputs,states:j.states,packets:j.packets,visibility:id,owner_gate:OwnerGate::default(),application:crate::application_requests::RequestWindow::new(j.token.epoch),deferred:None});let _=j.reply.send(Ok((s,actor.entity)));},
    Err(e)=>{application.session_closed(j.token,actor.entity)?;b.revoke(j.token).map_err(|e|format!("admission revoke: {e:?}"))?;let _=j.reply.send(Err(format!("visibility: {e:?}")));},
   }
  }
  let application_start=Instant::now();application.before_commands(&mut b)?;m.application_ns+=application_start.elapsed().as_nanos();
  // Global and per-owner limits leave timeline capacity for step/death/lifecycle.
  let ids:Vec<_>=peers.keys().copied().collect();let mut allowance=128;let first=input_cursor;let mut remove=Vec::new();
  for offset in 0..ids.len(){let index=(first+offset)%ids.len();let id=ids[index];let p=peers.get_mut(&id).unwrap();m.input_depth=m.input_depth.max(p.inputs.len());let mut invalid=p.states.is_closed();let mut retire_reason=0;
   for _ in 0..16{if invalid||allowance==0{break;}match p.deferred.take().map_or_else(||p.inputs.try_recv(),Ok){
    Ok(Inbound::Ack(ack))=>{allowance-=1;m.acks+=1;if visibility.acknowledge(p.visibility,&ack).is_err(){invalid=true;retire_reason=1;}},
    Ok(Inbound::Application(c))=>{allowance-=1;
     if c.command.epoch!=p.token.epoch{invalid=true;retire_reason=2;break;}
     let permit=match p.packets.try_reserve(){Ok(permit)=>permit,Err(mpsc::error::TrySendError::Full(_))=>{p.deferred=Some(Inbound::Application(c));break;},Err(mpsc::error::TrySendError::Closed(_))=>{invalid=true;retire_reason=3;break;}};
     let at=Instant::now();let result=p.application.execute(c,||application.application_request(&mut b,p.token,c));m.application_ns+=at.elapsed().as_nanos();
     let reply=match result{Ok(reply)=>reply,Err(crate::application_requests::RequestError::Application(e))=>return Err(e),Err(_)=>{invalid=true;retire_reason=4;break;}};m.commands+=1;if reply.status!=0{m.rejected+=1;}
     permit.send(infinite_protocol::application::reply(&reply).map_err(str::to_string)?);
    },
    Ok(Inbound::Command(c))=>{allowance-=1;m.commands+=1;
     if c.epoch!=p.token.epoch{invalid=true;retire_reason=5;break;}let revision=b.movement().view(id).map_err(|e|format!("revision: {e:?}"))?.motion_revision;
     if c.revision<revision{m.rejected+=1;continue;}if c.revision>revision{invalid=true;retire_reason=6;break;}
     let eligible=match c.input{BattleInput::Attack(target)=>if abilities>=6{b.movement().control_for(target).is_some()&&b.movement().world().ai_state(target).is_ok()}else{dummies.iter().any(|d|d.1==target)},_=>true};
     let result=if let Some(policy)=application.interaction_policy(){b.submit_with_policy(p.token,c.sequence,c.input,policy)}else if eligible{b.submit(p.token,c.sequence,c.input)}else{Err(infinite_runtime::BattleError::Identity)};
     if let Err(error)=result{m.rejected+=1;
      let controlled=matches!(error,infinite_runtime::BattleError::Controlled);
      let terminal=controlled||matches!(error,infinite_runtime::BattleError::Dead|infinite_runtime::BattleError::PolicyDenied);
      if matches!(c.input,BattleInput::Move(_))&&!terminal{invalid=true;retire_reason=if matches!(error,infinite_runtime::BattleError::Runtime(infinite_runtime::RuntimeError::Health(infinite_core::HealthError::Depleted))){10}else{7};}else if p.packets.try_send(battle::rejected(p.token.epoch,c.sequence,if controlled{2}else{1})).is_err(){invalid=true;retire_reason=8;}
     }
    },
    Err(mpsc::error::TryRecvError::Empty)=>break,Err(mpsc::error::TryRecvError::Disconnected)=>{invalid=true;retire_reason=9;break;},
   }}if invalid{m.input_retire_counts[retire_reason]+=1;remove.push(id);}input_cursor=(index+1)%ids.len();if allowance==0{break;}
  }
  if allowance==0{m.budget_exhausted+=1;}for id in remove{retire(id,&mut peers,&mut b,&mut visibility,application.as_mut())?;}
  application_players.clear();for p in peers.values(){application_players.push(b.movement().view(p.token.id).map_err(|e|format!("application player: {e:?}"))?.entity);}
  let application_start=Instant::now();application.before_step(&mut b,&application_players)?;m.application_ns+=application_start.elapsed().as_nanos();
  if abilities>=6&&peers.is_empty()&&joins.is_empty(){
   let app=application.map_work();let activity=b.activity(app);let current=b.movement().tick();
   let wall=infinite_core::Tick((start.elapsed().as_millis()/50).min(u128::from(u64::MAX))as u64);
   let target=activity.wake_tick.map_or(wall,|due|due.min(wall));
   if !activity.continuous&&!activity.pending&&target>current{
    b.sleep_until(target,app).map_err(|e|format!("idle clock: {e:?}"))?;
    m.idle_skipped+=target.0-current.0;let idle_ns=begin.elapsed().as_nanos();m.idle_ns+=idle_ns;m.trace_tick(start,begin,b.movement().tick().0,true,wake_late_us,idle_ns,before);continue;
   }
  }
  if !application_population&&abilities>=6&&application.can_spawn(layout.len())&&b.npc_population().eligible_unreserved>0&&dummies.iter().all(|(token,_,_)|b.view(token.id).is_err()){
   life_epoch=life_epoch.checked_add(1).ok_or("life epoch exhausted")?;
   dummies=natural_training_group(&mut b,&layout,area,attack,life_epoch,abilities>=8)?;application.born(&dummies.iter().map(|d|d.1).collect::<Vec<_>>())?;
  }
  // Fixture-only target recovery, server-owned and bounded by MAX_TARGETS.
  for(i,&(token,entity,hp))in dummies.iter().enumerate(){if abilities>=6{continue;}let tick=b.movement().tick().0;
   if b.movement().world().health(entity).map_err(|e|format!("target health: {e:?}"))?.is_depleted(){
    if let Some(due)=respawn[i]{if tick>=due&&application.can_spawn(1){b.revive(token,hp).map_err(|e|format!("target reset: {e:?}"))?;application.born(&[entity])?;if abilities>=2&&i==0{b.grant_shield(token,infinite_core::ShieldProfile::Absorb{capacity:NonZeroU32::new(20).unwrap()},None).map_err(|e|format!("target shield: {e:?}"))?;}respawn[i]=None;}}
    else{respawn[i]=Some(tick+60);}
   }
  }
  let phase=Instant::now();let report=if let Some(policy)=application.interaction_policy(){b.step_with_policy(policy)}else{b.step()}.map_err(|e|format!("battle step: {e:?}"))?;m.simulate_ns+=phase.elapsed().as_nanos();m.ticks+=1;m.work+=u64::from(report.navigation_work);m.events+=b.timeline().len()as u64;
  application.observe(&b)?;if application.projections().len()>1024{return Err("application projection capacity".into());}for p in application.projections(){b.set_application_projection(p.entity,p.instance,p.fields).map_err(|e|format!("application projection: {e:?}"))?;}
  let sample_us=start.elapsed().as_micros()as u64;let mut budget=NetworkBudget{work:CONNECTIONS*4,bytes:256*1024};
  let phase=Instant::now();let ids:Vec<_>=peers.keys().copied().collect();let first=owner_cursor;
  for offset in 0..ids.len(){let index=(first+offset)%ids.len();let id=ids[index];let p=peers.get_mut(&id).unwrap();let view=b.movement().view(id).map_err(|e|format!("owner: {e:?}"))?;let owner=b.view(id).map_err(|e|format!("battle owner: {e:?}"))?.into();
   visibility.view(p.visibility,view_at(view.position)).map_err(|e|format!("camera: {e:?}"))?;
   if !p.owner_gate.due(view,owner){continue;}let cursor=b.movement().checkpoint(id).map_err(|e|format!("cursor: {e:?}"))?;
   let cost=battle::OWNER_HEADER+wire::STATE_HEADER+cursor.as_ref().map_or(0,|c|40+c.waypoints.len()*8);if cost<=budget.bytes{budget.bytes-=cost;p.states.send_replace(Some(Arc::new(Snapshot{view,cursor,sample_us,owner})));p.owner_gate.published(view,owner);owner_cursor=(index+1)%ids.len();}
  }
  m.owner_ns+=phase.elapsed().as_nanos();let phase=Instant::now();visibility.capture(&mut b).map_err(|e|format!("capture: {e:?}"))?;m.capture_ns+=phase.elapsed().as_nanos();
  let mut failed:Vec<_>=visibility.faults().iter().map(|f|f.0).collect();m.observe_failures+=failed.len()as u64;
  b.clear_feedback();
  // Observation failure closes only that stream. It cannot poison the shared
  // simulation or silently discard events while pretending the stream survived.
  for connection in failed.drain(..){if let Some(id)=peers.iter().find_map(|(&id,p)|(p.visibility==connection).then_some(id)){retire(id,&mut peers,&mut b,&mut visibility,application.as_mut())?;}}
  let phase=Instant::now();for _ in 0..4{if budget.work==0||budget.bytes==0{break;}let report=visibility.poll(sample_us/1000,&mut budget).map_err(|e|format!("send scheduling: {e:?}"))?;m.retries+=report.retries;m.blocked+=report.blocked;for n in visibility.notices(){m.notice_counts[notice_index(n.kind)]+=1;failed.push(n.connection);}}m.poll_ns+=phase.elapsed().as_nanos();
  for connection in failed{if let Some(id)=peers.iter().find_map(|(&id,p)|(p.visibility==connection).then_some(id)){retire(id,&mut peers,&mut b,&mut visibility,application.as_mut())?;}}
  if m.ticks%20==0{m.cache_sample_peak=m.cache_sample_peak.max(visibility.retained_payload_capacity_bytes());m.queue_sample_peak=m.queue_sample_peak.max(peers.values().map(|p|p.packets.max_capacity()-p.packets.capacity()).sum());}
  let ns=begin.elapsed().as_nanos();m.total_ns+=ns;m.max_ns=m.max_ns.max(ns);m.histogram[(ns/50_000).min(4000)as usize]+=1;m.trace_tick(start,begin,b.movement().tick().0,false,wake_late_us,ns,before);
 }Ok(m)
}

#[cfg(test)]
#[path="battle_output_tests.rs"]
mod output_capacity_tests;

#[cfg(test)]
mod application_population_tests {
 use super::*;
 use crate::battle_application::{BattleApplication,OwnerProjection};
 struct BoundaryAppearance{stop:Arc<AtomicBool>,token:ControlToken,entity:EntityId,applied:bool}
 impl BattleApplication for BoundaryAppearance{
  fn manages_population(&self)->bool{true}
  fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
  fn before_commands(&mut self,b:&mut BattleRuntime)->Result<(),String>{assert!(!self.applied);assert_eq!(b.activate_npc_appearance(self.token).unwrap(),self.entity);self.applied=true;Ok(())}
  fn before_step(&mut self,b:&mut BattleRuntime,_:&[EntityId])->Result<(),String>{assert!(self.applied);assert_eq!(b.view(1).unwrap().received_sequence,1);assert_eq!(b.view(1).unwrap().target,Some(self.entity));Ok(())}
  fn observe(&mut self,b:&BattleRuntime)->Result<(),String>{assert!(b.view(1).unwrap().windup.is_some());self.stop.store(true,Ordering::Release);Ok(())}
  fn projections(&self)->&[OwnerProjection]{&[]}
 }
 #[test]
 fn materialization_hook_runs_before_same_boundary_queued_attack_validation(){
  let n=|v|NonZeroU32::new(v).unwrap();let position=GridPosition{x:1000,y:1000};
  let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(16),n(16),n(256)).unwrap(),Config::default()).unwrap();
  let mut runtime=BattleRuntime::with_hit_capacity(movement,8,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},128).unwrap();runtime.enable_autonomy(infinite_runtime::AutonomyConfig::default()).unwrap();runtime.enable_npc_lifecycle(8).unwrap();
  let token=ControlToken{id:2,epoch:1};let entity=runtime.spawn_npc_appearance(token,GridPosition{x:1100,..position},7,infinite_runtime::TemporaryNpcProfile{maximum_health:n(20),corpse_ticks:3,senses:infinite_core::AiSenses{aggro_radius:1,leash_radius:3,bonus_radius:1,attack_range:1,attack_break_range:1},attack:TargetedAttack{range:1,..profile()},speed:0}).unwrap();
  let (join_tx,join_rx)=mpsc::channel(1);let(input_tx,input_rx)=mpsc::channel(1);let(states,_state_rx)=watch::channel(None);let(packets,_packet_rx)=mpsc::channel(16);let(reply,_reply_rx)=oneshot::channel();
  input_tx.try_send(Inbound::Command(Command{epoch:1,sequence:1,revision:0,input:BattleInput::Attack(entity)})).unwrap();
  join_tx.try_send(Join{account:Account{id:1,secret:[0;32],position,speed:0},token:ControlToken{id:1,epoch:1},inputs:input_rx,states,packets,reply}).unwrap();
  let stop=Arc::new(AtomicBool::new(false));let app=BoundaryAppearance{stop:stop.clone(),token,entity,applied:false};
  let metrics=simulate_observed(runtime,join_rx,stop,Instant::now(),1,vec![(token,entity,n(20))],vec![],None,profile(),0,Box::new(app)).unwrap();assert_eq!(metrics.commands,1);assert_eq!(metrics.rejected,0);assert_eq!(metrics.ticks,1);
 }
 struct Managed { stop:Arc<AtomicBool>,calls:Arc<AtomicU64> }
 struct BackpressuredApplication{stop:Arc<AtomicBool>,calls:Arc<AtomicU64>,packets:mpsc::Receiver<Vec<u8>>,boundaries:usize}
 impl BattleApplication for BackpressuredApplication{
  fn manages_population(&self)->bool{true}fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
  fn before_commands(&mut self,_:&mut BattleRuntime)->Result<(),String>{self.boundaries+=1;if self.boundaries>1{while self.packets.try_recv().is_ok(){}}Ok(())}
  fn command(&mut self,_:&mut BattleRuntime,token:ControlToken,c:infinite_protocol::application::Command)->Result<infinite_protocol::application::Reply,String>{assert_eq!(token.epoch,c.epoch);self.calls.fetch_add(1,Ordering::Relaxed);infinite_protocol::application::Reply::new(c,0,&[42]).map_err(str::to_string)}
  fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{if self.boundaries==1{assert_eq!(self.calls.load(Ordering::Relaxed),0);}else{assert_eq!(self.calls.load(Ordering::Relaxed),1);let a=self.packets.try_recv().unwrap();let b=self.packets.try_recv().unwrap();assert_eq!(a,b);assert_eq!(infinite_protocol::application::decode_reply(&a).unwrap().words,vec![42]);self.stop.store(true,Ordering::Release);}Ok(())}
  fn projections(&self)->&[OwnerProjection]{&[]}
 }
 #[test]
 fn full_reply_channel_defers_execution_and_retries_replay_one_terminal_result(){
  let n=|v|NonZeroU32::new(v).unwrap();let position=GridPosition{x:1000,y:1000};let movement=MovementRuntime::new(infinite_core::CollisionMap::new(GridPosition::default(),n(16),n(16),n(256)).unwrap(),Config::default()).unwrap();let runtime=BattleRuntime::with_hit_capacity(movement,8,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},128).unwrap();
  let(join_tx,join_rx)=mpsc::channel(1);let(input_tx,input_rx)=mpsc::channel(2);let(states,_state_rx)=watch::channel(None);let(packets,packet_rx)=mpsc::channel(2);let(reply,_reply_rx)=oneshot::channel();for _ in 0..2{packets.try_send(vec![0]).unwrap();input_tx.try_send(Inbound::Application(infinite_protocol::application::Command{epoch:1,sequence:1,kind:1,argument:7}.into())).unwrap();}
  join_tx.try_send(Join{account:Account{id:1,secret:[0;32],position,speed:0},token:ControlToken{id:1,epoch:1},inputs:input_rx,states,packets,reply}).unwrap();let stop=Arc::new(AtomicBool::new(false));let calls=Arc::new(AtomicU64::new(0));let app=BackpressuredApplication{stop:stop.clone(),calls:calls.clone(),packets:packet_rx,boundaries:0};let metrics=simulate_observed(runtime,join_rx,stop,Instant::now(),1,vec![],vec![],None,profile(),0,Box::new(app)).unwrap();assert_eq!(metrics.ticks,2);assert_eq!(metrics.commands,2);assert_eq!(calls.load(Ordering::Relaxed),1);
 }
 impl BattleApplication for Managed {
  fn manages_population(&self)->bool{true}
  fn can_spawn(&self,_:usize)->bool{true}
  fn born(&mut self,_:&[EntityId])->Result<(),String>{Err("fixed host birth must not run".into())}
  fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
  fn before_step(&mut self,_:&mut BattleRuntime,players:&[EntityId])->Result<(),String>{assert!(players.is_empty());if self.calls.fetch_add(1,Ordering::Relaxed)+1==2{self.stop.store(true,Ordering::Release);}Ok(())}
  fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
  fn projections(&self)->&[OwnerProjection]{&[]}
 }
 #[test]
 fn managed_population_runs_hooks_without_an_empty_training_group(){
  let n=|v|NonZeroU32::new(v).unwrap();
  let map=infinite_core::CollisionMap::new(GridPosition::default(),n(8),n(8),n(256)).unwrap();
  let movement=MovementRuntime::new(map,Config::default()).unwrap();
  let mut runtime=BattleRuntime::with_hit_capacity(movement,8,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:8,..ChasePolicy::default()},128).unwrap();
  runtime.enable_autonomy(infinite_runtime::AutonomyConfig::default()).unwrap();runtime.enable_npc_lifecycle(8).unwrap();runtime.resize_npc_population(1).unwrap();
  let stop=Arc::new(AtomicBool::new(false));let calls=Arc::new(AtomicU64::new(0));let (_tx,rx)=mpsc::channel(1);
  let app=Managed{stop:stop.clone(),calls:calls.clone()};
  let metrics=simulate_observed(runtime,rx,stop,Instant::now(),1,vec![],vec![],None,profile(),8,Box::new(app)).unwrap();
  assert_eq!(calls.load(Ordering::Relaxed),2);assert_eq!(metrics.ticks,2);assert!(metrics.extended_json(&Counters::default()).contains("application_ns"));
 }
}
struct Network{accounts:Vec<Account>,targets:Vec<EntityId>,origin:String,instance:u64,map:[u8;32],epoch:AtomicU64,joins:mpsc::Sender<Join>,counters:Arc<Counters>,start:Instant,guard:Option<Arc<crate::guard_session::ServerGuardConfig>>}
async fn refuse_join(ws:&mut tokio_tungstenite::WebSocketStream<TcpStream>)->Result<(),&'static str>{
 // No welcome or stream namespace has been exposed. Keep the reason fixed and
 // non-sensitive; 1013 explicitly requests a later retry, not a successful join.
 let frame=tokio_tungstenite::tungstenite::protocol::CloseFrame{code:1013.into(),reason:"battle admission unavailable; retry later".into()};
 let _=timeout(SEND_TIMEOUT,ws.send(Message::Close(Some(frame)))).await;
 Err("admission")
}
async fn connection(stream:TcpStream,n:Arc<Network>)->Result<(),&'static str>{
 stream.set_nodelay(true).map_err(|_|"tcp")?;let origin=n.origin.clone();
 let verify=move|req:&Request,response:Response|->Result<Response,ErrorResponse>{if req.uri().path()!="/ws"||req.uri().query().is_some()||req.headers().get("origin").and_then(|h|h.to_str().ok())!=Some(origin.as_str()){return Err(tokio_tungstenite::tungstenite::http::Response::builder().status(403).body(Some("origin/path".into())).unwrap());}Ok(response)};
 let config=WebSocketConfig::default().read_buffer_size(4096).write_buffer_size(0).max_write_buffer_size(MAX_COMBAT_SYNC_PACKET_BYTES.max(infinite_core::MAX_COMPONENT_PACKET_BYTES)*2).max_message_size(Some(256)).max_frame_size(Some(256));
 let mut ws=timeout(Duration::from_secs(3),accept_hdr_async_with_config(stream,verify,Some(config))).await.map_err(|_|"handshake timeout")?.map_err(|_|"handshake")?;
 let Message::Binary(hello_raw)=timeout(Duration::from_secs(3),ws.next()).await.map_err(|_|"hello timeout")?.ok_or("hello closed")?.map_err(|_|"hello socket")?else{return Err("hello binary");};
 n.counters.received_bytes.fetch_add(hello_raw.len()as u64,Ordering::Relaxed);
 let now_ms=n.start.elapsed().as_millis()as u64;
 let(account,mut session_guard)=crate::guard_session::SessionGuardContext::authenticate_hello(n.guard.as_ref(),&n.accounts,&hello_raw,now_ms)?;
 let owner_spawn=account.position;
 let epoch=n.epoch.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|v|v.checked_add(1)).map_err(|_|"epoch exhausted")?;let token=ControlToken{id:account.id,epoch};
 let(tx,inputs)=mpsc::channel(32);let(states,mut rx)=watch::channel(None);let(packets,mut packets_rx)=mpsc::channel(2);let(reply,result)=oneshot::channel();
 if n.joins.try_send(Join{account,token,inputs,states,packets,reply}).is_err(){return refuse_join(&mut ws).await;}
 let(stream,owner)=match timeout(Duration::from_secs(2),result).await.map_err(|_|"join timeout")?.map_err(|_|"simulation unavailable")?{Ok(join)=>join,Err(_)=>return refuse_join(&mut ws).await};
 let raw_welcome=battle::welcome(&battle::Welcome{epoch,actor:token.id,instance:n.instance,map:n.map,stream,owner,targets:n.targets.clone()})?;
 let welcome=session_guard.prepare_welcome(epoch,n.map,owner_spawn,raw_welcome,n.start.elapsed().as_millis()as u64)?;let len=welcome.len();
 timeout(SEND_TIMEOUT,ws.send(Message::Binary(welcome.into()))).await.map_err(|_|"welcome timeout")?.map_err(|_|"welcome socket")?;n.counters.sent_bytes.fetch_add(len as u64,Ordering::Relaxed);n.counters.accepted.fetch_add(1,Ordering::Relaxed);
 let mut rate_start=Instant::now();let mut rate=0;let mut ack_at=Instant::now();let mut last_ack=(0,0);let mut sent=VecDeque::with_capacity(128);let mut channel_sent=[0u64;3];let mut channel_ack=[0u64;3];let mut encoder=StateEncoder::default();let mut guard=tokio::time::interval(Duration::from_millis(250));
 loop{tokio::select!{
  _=guard.tick()=>{if ack_at.elapsed()>Duration::from_secs(5){return Err("owner ACK timeout");}},
  packet=packets_rx.recv()=>{let packet=packet.ok_or("stream ended")?;let channel=if packet.starts_with(b"IS"){Some(0)}else if packet.starts_with(b"IC"){Some(1)}else if packet.starts_with(b"IP"){Some(2)}else{None};if let Some(i)=channel{channel_sent[i]=u64::from_le_bytes(packet[12..20].try_into().unwrap());}let out_pkt=session_guard.prepare_stream(packet,n.start.elapsed().as_millis()as u64)?;let len=out_pkt.len();timeout(SEND_TIMEOUT,ws.send(Message::Binary(out_pkt.into()))).await.map_err(|_|"stream send timeout")?.map_err(|_|"stream socket")?;n.counters.sent_bytes.fetch_add(len as u64,Ordering::Relaxed);},
  changed=rx.changed()=>{changed.map_err(|_|"owner ended")?;let snapshot=rx.borrow_and_update().clone();let Some(s)=snapshot else{continue;};let begin=Instant::now();let full:Arc<[u8]>=wire::state(s.view,s.cursor.as_ref(),s.sample_us).into();let inner=encoder.encode(&full)?;let delta=inner[4]==131;let raw_owner=battle::owner(s.owner,&inner)?;let bytes=session_guard.prepare_owner(s.view.tick.0,s.view.position,s.view.intent_seq,s.view.motion_revision,raw_owner)?;let len=bytes.len();n.counters.encode_ns.fetch_add(begin.elapsed().as_nanos()as u64,Ordering::Relaxed);
   timeout(SEND_TIMEOUT,ws.send(Message::Binary(bytes.into()))).await.map_err(|_|"owner send timeout")?.map_err(|_|"owner socket")?;encoder.commit_sent(full)?;n.counters.history_peak.fetch_max(encoder.retained_bytes()as u64,Ordering::Relaxed);if delta{n.counters.deltas.fetch_add(1,Ordering::Relaxed);}n.counters.sent_bytes.fetch_add(len as u64,Ordering::Relaxed);n.counters.states.fetch_add(1,Ordering::Relaxed);if sent.len()==128{sent.pop_front();}sent.push_back((s.view.tick.0,s.owner.received));
  },
  message=ws.next()=>{let message=message.ok_or("closed")?.map_err(|_|"socket")?;if rate_start.elapsed()>=Duration::from_secs(1){rate_start=Instant::now();rate=0;}rate+=1;if rate>128{return Err("rate limit");}
   match message{
    Message::Binary(raw_in)=>{n.counters.received_bytes.fetch_add(raw_in.len()as u64,Ordering::Relaxed);
     let bytes=match session_guard.open_inbound(&raw_in,n.start.elapsed().as_millis()as u64)?{crate::guard_session::InboundFrameOutcome::Forward(b)=>b,crate::guard_session::InboundFrameOutcome::DroppedDecoyTrap=>continue};
     if bytes.starts_with(b"IA")||bytes.starts_with(b"CA")||bytes.starts_with(b"IQ"){
      let i=if bytes.starts_with(b"IQ"){2}else{usize::from(bytes.starts_with(b"CA"))};let prefix=match i{0=>b"IA\x01\x00",1=>b"CA\x01\x00",_=>b"IQ\x02\x00"};if bytes.len()!=20||&bytes[..4]!=prefix||u64::from_le_bytes(bytes[4..12].try_into().unwrap())!=stream{return Err("stream ACK identity");}
      let seq=u64::from_le_bytes(bytes[12..20].try_into().unwrap());if seq==channel_ack[i]&&seq!=0{continue;}if seq==0||seq!=channel_sent[i]{return Err("stream ACK not sent");}tx.try_send(Inbound::Ack(bytes.as_slice().try_into().unwrap())).map_err(|_|"stream ACK capacity")?;channel_ack[i]=seq;
     }else if bytes.starts_with(b"NA01"){let c=infinite_protocol::application::Request::decode(&bytes)?;if c.command.epoch!=epoch{return Err("application epoch");}tx.try_send(Inbound::Application(c)).map_err(|_|"application input capacity")?;
     }else if bytes.starts_with(b"NB01")&&bytes.get(4)==Some(&2){let c=battle::decode_command(&bytes)?;if c.epoch!=epoch{return Err("command epoch");}tx.try_send(Inbound::Command(c)).map_err(|_|"input capacity")?;
     }else if bytes.starts_with(b"NB01")&&bytes.get(4)==Some(&3){let(e,tick,received)=battle::decode_ack(&bytes)?;if e!=epoch{return Err("ACK epoch");}if(tick,received)==last_ack{continue;}if tick<=last_ack.0||!sent.contains(&(tick,received)){return Err("owner ACK not sent");}encoder.acknowledge(epoch,tick)?;session_guard.mark_owner_acknowledged();last_ack=(tick,received);ack_at=Instant::now();while sent.front().is_some_and(|v|v.0<=tick){sent.pop_front();}
     }else if let wire::ClientFrame::Ping{sent_us}=wire::decode(&bytes)?{let raw_pong=wire::pong(sent_us,n.start.elapsed().as_micros()as u64);let pong=session_guard.prepare_pong(raw_pong)?;n.counters.sent_bytes.fetch_add(pong.len()as u64,Ordering::Relaxed);timeout(SEND_TIMEOUT,ws.send(Message::Binary(pong.into()))).await.map_err(|_|"pong timeout")?.map_err(|_|"pong socket")?;
     }else{return Err("frame kind");}
    },Message::Close(_)=>return Ok(()),Message::Ping(_)=>{timeout(SEND_TIMEOUT,ws.flush()).await.map_err(|_|"ping timeout")?.map_err(|_|"ping socket")?;},Message::Pong(_)=>{},_=>return Err("binary required"),
   }
  },
 }}
}
pub async fn run(options:Options,targets:Vec<Target>)->Result<(),String>{
 run_with_area(options,targets,None).await
}
/// Local reference-host configuration, never supplied in a network command.
/// Existing default remains single-target. Area eligibility covers dummies only.
pub async fn run_with_area(options:Options,targets:Vec<Target>,area:Option<AreaRule>)->Result<(),String>{
 run_configured(options,targets,area,profile()).await
}
/// Trusted local fixture timing. Existing entry points retain their defaults.
pub async fn run_configured(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,0).await}
/// Synthetic training loadout; never formal profession balance.
pub async fn run_abilities(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,1).await}
/// Optional shield/projectile training fixture, separate from the accepted loadout.
pub async fn run_ordnance(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,2).await}
#[cfg(test)]
#[path="battle_policy_tests.rs"]
mod policy_tests;
#[cfg(test)]
#[path="battle_treatment_tests.rs"]
mod treatment_loadout_tests;
#[cfg(test)]
mod control_admission_tests{
 use super::*;
 struct Stop(Arc<AtomicBool>);impl Drop for Stop{fn drop(&mut self){self.0.store(true,Ordering::Release);}}
 #[tokio::test]async fn dead_move_keeps_peer_and_old_input_stays_denied_after_revive(){
  use infinite_core::{CollisionMap,PeriodicEffect,PeriodicKind,PeriodicRefresh};use infinite_runtime::Input;
  struct Reviver;
  impl crate::battle_application::BattleApplication for Reviver{
   fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
   fn before_commands(&mut self,b:&mut BattleRuntime)->Result<(),String>{let token=ControlToken{id:1,epoch:2};if b.movement().tick().0>=10&&b.movement().world().health(b.movement().view(1).unwrap().entity).unwrap().is_depleted(){b.revive(token,NonZeroU32::new(100).unwrap()).unwrap();}Ok(())}
   fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}fn projections(&self)->&[crate::battle_application::OwnerProjection]{&[]}
  }
  let n=|v|NonZeroU32::new(v).unwrap();let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
  let mut b=BattleRuntime::new(movement,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let attack=profile();let position=GridPosition{x:1000,y:1000};let entity=b.attach(ControlToken{id:1,epoch:1},position,3200,100,n(100),attack).unwrap();
  b.relocate(ControlToken{id:1,epoch:1},position).unwrap();
  b.apply_periodic(PeriodicEffect{source:entity,target:entity,key:7,kind:PeriodicKind::Damage,amount:n(100),first_delay:1,interval:std::num::NonZeroU16::new(1000).unwrap(),pulses:std::num::NonZeroU16::new(1).unwrap(),refresh:PeriodicRefresh::Replace}).unwrap();
  let(join_tx,join_rx)=mpsc::channel(2);let(input_tx,input_rx)=mpsc::channel(16);let(state_tx,mut state_rx)=watch::channel(None);let(packet_tx,mut packet_rx)=mpsc::channel(64);let(reply_tx,reply_rx)=oneshot::channel();
  join_tx.try_send(Join{account:Account{id:1,secret:[0;32],position,speed:3200},token:ControlToken{id:1,epoch:2},inputs:input_rx,states:state_tx,packets:packet_tx,reply:reply_tx}).unwrap();let stop=Arc::new(AtomicBool::new(false));let guard=Stop(stop.clone());let worker=std::thread::spawn(move||simulate_observed(b,join_rx,stop,Instant::now(),19,vec![],vec![],None,attack,0,Box::new(Reviver)));
  timeout(Duration::from_secs(3),reply_rx).await.unwrap().unwrap().unwrap();timeout(Duration::from_secs(3),state_rx.changed()).await.unwrap().unwrap();let revision=state_rx.borrow().as_ref().unwrap().view.motion_revision;
  let send=|sequence|input_tx.try_send(Inbound::Command(Command{epoch:2,sequence,revision,input:BattleInput::Move(Input::Direction{x:32767,y:0})}));
  async fn rejected(rx:&mut mpsc::Receiver<Vec<u8>>){timeout(Duration::from_secs(3),async{loop{let p=rx.recv().await.expect("dead peer must remain connected");if p.starts_with(b"NB01")&&p[4]==130{assert_eq!(p[24],1);break;}}}).await.unwrap();}
  input_tx.try_send(Inbound::Command(Command{epoch:2,sequence:1,revision:revision-1,input:BattleInput::Move(Input::Stop)})).unwrap();
  send(1).unwrap();rejected(&mut packet_rx).await;
  timeout(Duration::from_secs(3),async{loop{if state_rx.borrow().as_ref().is_some_and(|s|s.owner.retired==1&&s.owner.phase==infinite_runtime::BattlePhase::Idle){break;}state_rx.changed().await.unwrap();}}).await.unwrap();
  assert_eq!(state_rx.borrow().as_ref().unwrap().view.position,position);send(1).unwrap();rejected(&mut packet_rx).await;send(2).unwrap();
  timeout(Duration::from_secs(3),async{loop{if state_rx.borrow().as_ref().is_some_and(|s|s.view.position.x>position.x){break;}state_rx.changed().await.unwrap();}}).await.unwrap();
  drop(guard);let metrics=worker.join().unwrap().unwrap();assert_eq!(metrics.rejected,3);assert_eq!(metrics.commands,4);assert!(metrics.input_retire_counts.iter().all(|&n|n==0));
 }
 #[tokio::test]async fn controlled_move_keeps_peer_and_only_new_sequence_moves_after_expiry(){
  use infinite_core::{CollisionMap,ControlKind,ControlSpec};use infinite_runtime::{ControlInterruption,Input};
  let n=|v|NonZeroU32::new(v).unwrap();let movement=MovementRuntime::new(CollisionMap::new(GridPosition::default(),n(64),n(64),n(256)).unwrap(),Config::default()).unwrap();
  let mut b=BattleRuntime::new(movement,2,CadenceGrace{maximum:0,divisor:n(10)},ChasePolicy{route_updates_per_step:2,..ChasePolicy::default()}).unwrap();let attack=profile();let old=ControlToken{id:1,epoch:1};let fresh=ControlToken{id:1,epoch:2};let position=GridPosition{x:1000,y:1000};
  b.attach(old,position,3200,100,n(100),attack).unwrap();let source=b.attach(ControlToken{id:2,epoch:1},GridPosition{x:1200,y:1000},0,100,n(100),attack).unwrap();b.apply_control(source,old,ControlSpec{kind:ControlKind::Stun,duration_ms:n(500),move_bps:0},ControlInterruption::Pending).unwrap();
  let(join_tx,join_rx)=mpsc::channel(2);let(input_tx,input_rx)=mpsc::channel(16);let(state_tx,mut state_rx)=watch::channel(None);let(packet_tx,mut packet_rx)=mpsc::channel(64);let(reply_tx,reply_rx)=oneshot::channel();
  join_tx.try_send(Join{account:Account{id:1,secret:[0;32],position,speed:3200},token:fresh,inputs:input_rx,states:state_tx,packets:packet_tx,reply:reply_tx}).unwrap();let stop=Arc::new(AtomicBool::new(false));let guard=Stop(stop.clone());let worker=std::thread::spawn(move||simulate(b,join_rx,stop,Instant::now(),19,vec![],vec![],None,attack,0));
  timeout(Duration::from_secs(3),reply_rx).await.unwrap().unwrap().unwrap();
  let input=BattleInput::Move(Input::Direction{x:32767,y:0});
  // The initial revision is provided by the real host state, not assumed by a client.
  timeout(Duration::from_secs(3),state_rx.changed()).await.unwrap().unwrap();let revision=state_rx.borrow().as_ref().unwrap().view.motion_revision;
  let send=|sequence|input_tx.try_send(Inbound::Command(Command{epoch:2,sequence,revision,input}));
  send(1).unwrap();
  async fn rejected(rx:&mut mpsc::Receiver<Vec<u8>>){timeout(Duration::from_secs(3),async{loop{let p=rx.recv().await.expect("peer kept alive");if p.starts_with(b"NB01")&&p[4]==130{assert_eq!(p[24],2);break;}}}).await.unwrap();}
  rejected(&mut packet_rx).await;
  timeout(Duration::from_secs(3),async{loop{let done=state_rx.borrow().as_ref().is_some_and(|s|s.owner.retired==1&&s.view.speed==3200);if done{break;}state_rx.changed().await.unwrap();}}).await.unwrap();
  assert_eq!(state_rx.borrow().as_ref().unwrap().view.position,position);send(1).unwrap();rejected(&mut packet_rx).await;send(2).unwrap();
  timeout(Duration::from_secs(3),async{loop{let moved=state_rx.borrow().as_ref().is_some_and(|s|s.view.position.x>position.x);if moved{break;}state_rx.changed().await.unwrap();}}).await.unwrap();
  drop(guard);let metrics=worker.join().unwrap().unwrap();assert_eq!(metrics.rejected,2);assert_eq!(metrics.commands,3);
 }
}
pub async fn run_controls(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,7).await}
pub async fn run_counter_control(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,8).await}
pub async fn run_lifecycle(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,6).await}
pub async fn run_monsters(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,5).await}
pub async fn run_statuses(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,4).await}
pub async fn run_patterns(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack)->Result<(),String>{run_internal(options,targets,area,attack,3).await}
async fn run_internal(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,abilities:u8)->Result<(),String>{run_with_application(options,targets,area,attack,abilities,Box::new(crate::battle_application::NoApplication)).await}
/// Isolated synthetic training fixture with private application observations.
/// This is not the production account, world or persistence host.
pub async fn run_training_application(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{run_with_application(options,targets,area,attack,8,application).await}
/// Secured isolated training fixture with `ISG1` wire encryption, opcode shuffling,
/// per-session `EntityId` scrambling, phantom honeypots, and witness verification.
pub async fn run_secured_training_application(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,guard:crate::guard_session::ServerGuardConfig,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{run_with_admission(options,targets,area,attack,8,None,Some(Arc::new(guard)),application).await}
/// Isolated application-owned scene. Terrain, population and private gameplay
/// arrive through trusted application code; no dummy target layout is required.
pub async fn run_application_world(options:Options,area:Option<AreaRule>,attack:TargetedAttack,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{
 run_application_world_with_admission(options,area,attack,AdmissionConfig::default(),application).await
}
/// Configure bounded admission before application initialization or any birth.
pub async fn run_application_world_with_admission(options:Options,area:Option<AreaRule>,attack:TargetedAttack,admission:AdmissionConfig,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{
 if !application.manages_population(){return Err("application-owned population required".into());}
 admission.validate()?;
 run_with_admission(options,Vec::new(),area,attack,8,Some(admission),None,application).await
}
/// Secured application-owned world with `ISG1` wire encryption & `infinite-guard` gateway.
pub async fn run_secured_application_world_with_admission(options:Options,area:Option<AreaRule>,attack:TargetedAttack,admission:AdmissionConfig,guard:crate::guard_session::ServerGuardConfig,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{
 if !application.manages_population(){return Err("application-owned population required".into());}
 admission.validate()?;
 run_with_admission(options,Vec::new(),area,attack,8,Some(admission),Some(Arc::new(guard)),application).await
}
async fn run_with_application(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,abilities:u8,application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{run_with_admission(options,targets,area,attack,abilities,None,None,application).await}
async fn run_with_admission(options:Options,targets:Vec<Target>,area:Option<AreaRule>,attack:TargetedAttack,abilities:u8,admission:Option<AdmissionConfig>,guard:Option<Arc<crate::guard_session::ServerGuardConfig>>,mut application:Box<dyn crate::battle_application::BattleApplication>)->Result<(),String>{
 let application_population=application.manages_population();
 if !application.can_spawn(targets.len()){return Err("initial application birth capacity".into());}
 if options.instance==0||options.instance>u64::MAX-1_000_000||options.accounts.is_empty()||options.accounts.len()>256||(!application_population&&targets.is_empty())||targets.len()>battle::MAX_TARGETS||!options.origin.starts_with("http://127.0.0.1:")||options.accounts.iter().any(|a|a.id==0||a.id>=u64::MAX-32){return Err("local battle configuration".into());}
 for account in &options.accounts{validate_training_player_loadout(application.as_ref(),account.id,abilities)?;}
 let movement=MovementRuntime::new(options.map.map,Config{max_controllers:CAPACITY,commands_per_tick:256,navigation_work:65536,..Config::default()}).map_err(|e|format!("movement: {e:?}"))?;
 let hits=if abilities>=3{4096}else if area.is_some(){CAPACITY+CONNECTIONS*targets.len()}else{CAPACITY};
 let mut runtime=BattleRuntime::with_hit_capacity(movement,CAPACITY,CadenceGrace{maximum:80,divisor:NonZeroU32::new(10).unwrap()},ChasePolicy::default(),hits).map_err(|e|format!("battle: {e:?}"))?;let mut dummies=Vec::new();
 if let Some(config)=admission{config.install(&mut runtime)?;}
 if abilities>=5{runtime.enable_autonomy(infinite_runtime::AutonomyConfig::default()).map_err(|e|format!("autonomy: {e:?}"))?;}
 if abilities>=6{runtime.enable_npc_lifecycle(128).map_err(|e|format!("lifecycle: {e:?}"))?;if !application_population{runtime.resize_npc_population(1).map_err(|e|format!("population: {e:?}"))?;dummies=natural_training_group(&mut runtime,&targets,area,attack,1,abilities>=8)?;}}
 for(i,t)in targets.iter().enumerate(){if abilities>=6{break;}
  let token=ControlToken{id:u64::MAX-i as u64,epoch:1};
  let npc=if abilities==5{TargetedAttack{range:448,windup_ms:0,damage:NonZeroU32::new(2).unwrap(),timing_ms:infinite_core::CadenceTiming{cooldown:1500,recovery:None},..attack}}else{attack};
  let entity=runtime.attach(token,t.position,if abilities==5{1280}else{0},t.health.get(),t.health,npc).map_err(|e|format!("target: {e:?}"))?;
  if let Some(rule)=area{if abilities!=5{runtime.set_area_rule(token,Some(rule)).map_err(|e|format!("area: {e:?}"))?;}runtime.set_area_target(entity,rule.target_mask,i as u64).map_err(|e|format!("area target: {e:?}"))?;}
  if abilities!=0{runtime.configure_attributes(token,training_stats(t.health,0)).map_err(|e|format!("attributes: {e:?}"))?;runtime.enable_components(token,infinite_core::ComponentScope::Nearby).map_err(|e|format!("components: {e:?}"))?;}
  if abilities>=2&&i==0{runtime.grant_shield(token,infinite_core::ShieldProfile::Absorb{capacity:NonZeroU32::new(20).unwrap()},None).map_err(|e|format!("target shield: {e:?}"))?;}
  if abilities==5{runtime.register_monster(token,infinite_core::AiSenses{aggro_radius:4800,leash_radius:14400,bonus_radius:11200,attack_range:448,attack_break_range:768}).map_err(|e|format!("monster: {e:?}"))?;}
  dummies.push((token,entity,t.health));
 }
 application.born(&dummies.iter().map(|d|d.1).collect::<Vec<_>>())?;
 application.initialize(&mut runtime)?;
 let listener=TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,options.port)).await.map_err(|e|format!("bind: {e}"))?;let port=listener.local_addr().map_err(|e|e.to_string())?.port();let(tx,rx)=mpsc::channel(64);let stop=Arc::new(AtomicBool::new(false));let counters=Arc::new(Counters::default());let start=Instant::now();
 let network=Arc::new(Network{accounts:options.accounts,targets:if abilities>=6{Vec::new()}else{dummies.iter().map(|d|d.1).collect()},origin:options.origin,instance:options.instance,map:options.map.hash,epoch:AtomicU64::new(options.instance),joins:tx,counters:counters.clone(),start,guard});
 tokio::fs::write(&options.ready,format!("{{\"port\":{port},\"pid\":{},\"instance\":\"{}\",\"protocol\":\"NB01\",\"effect_work_limit\":{},\"cast_wait_ticks\":{},\"cast_attempts\":{}}}",std::process::id(),options.instance,admission.map_or(0,|a|a.effect_work.get()),admission.map_or(0,|a|a.maximum_wait_ticks),admission.map_or(0,|a|a.cast_attempts_per_step))).await.map_err(|e|format!("ready: {e}"))?;
 let flag=stop.clone();let simulation=std::thread::Builder::new().name("infinite-battle".into()).spawn(move||{let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||simulate_observed(runtime,rx,flag.clone(),start,options.instance,dummies,targets,area,attack,abilities,application))).unwrap_or_else(|_|Err("battle panic".into()));flag.store(true,Ordering::Release);result}).map_err(|e|e.to_string())?;
 let slots=Arc::new(Semaphore::new(CONNECTIONS));let mut tasks=tokio::task::JoinSet::new();let mut log=crate::service::TrafficLog::new(&options.metrics);
    let mut poll=tokio::time::interval(Duration::from_millis(250));let mut failure=None;
 loop{tokio::select!{_=poll.tick()=>{log.poll(&counters.accepted,&counters.closed,&counters.received_bytes,&counters.sent_bytes);if stop.load(Ordering::Acquire)||tokio::fs::try_exists(&options.stop).await.unwrap_or(false){break;}},result=listener.accept()=>{match result{Ok((stream,_))=>{if let Ok(permit)=slots.clone().try_acquire_owned(){let n=network.clone();tasks.spawn(async move{let _permit=permit;let result=connection(stream,n.clone()).await;n.counters.exit_counts[connection_exit(&result)].fetch_add(1,Ordering::Relaxed);n.counters.closed.fetch_add(1,Ordering::Relaxed);});}},Err(e)=>{failure=Some(format!("accept: {e}"));break;}}},_=tasks.join_next(),if !tasks.is_empty()=>{}}}
 stop.store(true,Ordering::Release);tasks.abort_all();while tasks.join_next().await.is_some(){}let metrics=simulation.join().map_err(|_|"battle join")??;tokio::fs::write(options.metrics,metrics.extended_json(&counters)).await.map_err(|e|format!("metrics: {e}"))?;log.finish(failure.is_some()).await;
    if let Some(e)=failure{return Err(e);}Ok(())
}

fn training_stats(maximum:NonZeroU32,attack:u32)->infinite_core::CombatAttributes{infinite_core::CombatAttributes{attack,defense:0,break_power:0,maximum_health:maximum,maximum_resource:100,level:std::num::NonZeroU16::new(10).unwrap()}}
fn validate_training_player_loadout(application:&dyn crate::battle_application::BattleApplication,account:u64,ordnance:u8)->Result<(),String>{
 let skills=application.treatment_skills(account);let resource=application.initial_resource(account);
 if ordnance==0&&(!skills.is_empty()||resource.is_some()){return Err("application abilities require a configured ability host".into());}
 if resource.is_some_and(|r|r.current>r.maximum){return Err("initial resource exceeds maximum".into());}
 let occupied=if ordnance>=7{15}else if ordnance>=4{12}else if ordnance>=3{10}else if ordnance>=2{6}else if ordnance>=1{3}else{0};
 if occupied+skills.len()>infinite_core::MAX_CADENCE_SKILLS{return Err("application treatment skill capacity".into());}
 let mut ids=std::collections::BTreeSet::new();
 for skill in skills{
  if skill.id<=15||!ids.insert(skill.id){return Err("application treatment collides with reserved or duplicate skill".into());}
  if skill.timing_ms.cooldown==0||skill.timing_ms.recovery.is_some_and(|(_,ms)|ms==0){return Err("application treatment timing".into());}
 }
 Ok(())
}
fn training_owner(b:&mut BattleRuntime,token:ControlToken,account:u64,area:Option<AreaRule>,profile:TargetedAttack,ordnance:u8,application:&dyn crate::battle_application::BattleApplication)->Result<(),String>{
 use infinite_core::*;use infinite_runtime::{AttackSkill,PhysicalSkill,BattleSkill,BuffSkill};use std::num::NonZeroU16;
 validate_training_player_loadout(application,account,ordnance)?;
 let configure=|b:&mut BattleRuntime|->Result<(),infinite_runtime::BattleError>{
  let resource=application.initial_resource(account).unwrap_or(ResourceState{current:100,maximum:100});
  b.configure_attributes(token,CombatAttributes{maximum_resource:resource.maximum,..training_stats(NonZeroU32::new(100).unwrap(),10)})?;b.resolve_attributes();b.configure_resource(token,resource.current,resource.maximum)?;
  let physical=|id|if application.uses_application_damage(id){None}else{Some(PhysicalSkill{multiplier_bps:10000,flat_damage:0,ignore_defense_bps:0,armor:ArmorCurve{base:NonZeroU32::new(50).unwrap(),per_level:2,armor_rate_bps:600}})};
  let single=AttackSkill{profile:TargetedAttack{skill:1,..profile},area:None,resource_cost:5,physical:physical(1)};let sweep=AttackSkill{profile:TargetedAttack{skill:2,..profile},area,resource_cost:20,physical:physical(2)};
  b.grant_skill(token,BattleSkill::Attack(single))?;b.grant_skill(token,BattleSkill::Attack(sweep))?;let mut modifiers=BuffModifiers::default();modifiers.flat[AttributeKind::Attack as usize]=10;
  b.grant_skill(token,BattleSkill::Buff(BuffSkill{id:3,timing_ms:CadenceTiming{cooldown:8000,recovery:None},resource_cost:15,duration_ms:NonZeroU32::new(12000).unwrap(),modifiers}))?;b.bind_skill(token,sweep)?;
  if ordnance>=2{
   use infinite_runtime::{ShieldSkill,ProjectileRule};
   for(id,shield)in [(4,ShieldProfile::Absorb{capacity:NonZeroU32::new(20).unwrap()}),(6,ShieldProfile::Mana{numerator:NonZeroU16::new(1).unwrap(),denominator:NonZeroU16::new(2).unwrap(),minimum_resource:NonZeroU32::new(1).unwrap()})]{b.grant_skill(token,BattleSkill::Shield(ShieldSkill{id,timing_ms:CadenceTiming{cooldown:8000,recovery:None},resource_cost:10,duration_ms:Some(NonZeroU32::new(6000).unwrap()),profile:shield}))?;}
   b.grant_skill(token,BattleSkill::Projectile{attack:AttackSkill{profile:TargetedAttack{skill:5,range:4800,..profile},resource_cost:5,physical:physical(5),..single},flight:ProjectileRule::single(NonZeroU32::new(1600).unwrap(),128,1)})?;
  }
  if ordnance>=3{
   use infinite_runtime::{ProjectileMode,ProjectileRule,ProjectileVolley};
   let base=ProjectileRule::single(NonZeroU32::new(1600).unwrap(),128,1);
   let mut fan=ProjectileVolley::burst(3,0,1).unwrap();fan.pellets[0].sine=-577;fan.pellets[2].sine=577;
   for(id,mode,volley,extend_to_range,cost)in [
    (7,ProjectileMode::Pierce,ProjectileVolley::default(),true,9),
    (8,ProjectileMode::First,ProjectileVolley::burst(3,100,3).unwrap(),true,9),
    (9,ProjectileMode::Explosion{radius:NonZeroU32::new(1152).unwrap()},ProjectileVolley::default(),false,12),
    (10,ProjectileMode::First,fan,true,9)]{
    b.grant_skill(token,BattleSkill::Projectile{attack:AttackSkill{profile:TargetedAttack{skill:id,range:4800,timing_ms:CadenceTiming{cooldown:1800,recovery:None},..profile},resource_cost:cost,physical:physical(id),..single},flight:ProjectileRule{mode,volley,extend_to_range,..base}})?;
   }
  }
  if ordnance>=4{
   for(id,damage)in [(11,3),(12,5)]{
    let attack=AttackSkill{profile:TargetedAttack{skill:id,range:4800,damage:NonZeroU32::new(3).unwrap(),timing_ms:CadenceTiming{cooldown:2500,recovery:None},..profile},area:if id==11{area}else{None},resource_cost:10,physical:None};
    let skill=if id==11{BattleSkill::Attack(attack)}else{BattleSkill::Projectile{attack,flight:infinite_runtime::ProjectileRule::single(NonZeroU32::new(1600).unwrap(),128,1)}};
    b.grant_skill(token,skill)?;
    b.bind_hit_status(token,id,application.application_hit_status(id).unwrap_or(HitStatus{key:id,damage:NonZeroU32::new(damage).unwrap(),interval_ms:NonZeroU16::new(1000).unwrap(),duration_ms:NonZeroU32::new(4000).unwrap()}))?;
   }
  }
  if ordnance>=7{
   for(id,kind)in [(13,ControlKind::Stun),(14,ControlKind::Freeze),(15,ControlKind::Paralysis)]{
    let attack=AttackSkill{profile:TargetedAttack{skill:id,range:4800,damage:NonZeroU32::new(2).unwrap(),windup_ms:350,timing_ms:CadenceTiming{cooldown:3000,recovery:None},..profile},area:if id==13{area}else{None},resource_cost:8,physical:None};
    let skill=if id==14{BattleSkill::Projectile{attack,flight:infinite_runtime::ProjectileRule::single(NonZeroU32::new(1600).unwrap(),128,1)}}else{BattleSkill::Attack(attack)};
    b.grant_skill(token,skill)?;
    b.bind_hit_control(token,id,infinite_runtime::HitControl{spec:ControlSpec{kind,duration_ms:NonZeroU32::new(1800).unwrap(),move_bps:0},interruption:infinite_runtime::ControlInterruption::Pending})?;
   }
  }
  for &skill in application.treatment_skills(account){b.grant_skill(token,BattleSkill::Treatment(skill))?;}
  b.enable_components(token,ComponentScope::Nearby)?;let entity=b.movement().view(token.id)?.entity;
  // Synthetic arena recovery, not a formal player resurrection rule.
  if ordnance>=5{b.apply_periodic(PeriodicEffect{source:entity,target:entity,key:60001,kind:PeriodicKind::Heal,amount:NonZeroU32::new(10).unwrap(),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(u16::MAX).unwrap(),refresh:PeriodicRefresh::Replace})?;}
  b.apply_periodic(PeriodicEffect{source:entity,target:entity,key:60000,kind:PeriodicKind::RestoreResource,amount:NonZeroU32::new(8).unwrap(),first_delay:1000,interval:NonZeroU16::new(1000).unwrap(),pulses:NonZeroU16::new(u16::MAX).unwrap(),refresh:PeriodicRefresh::Replace})?;Ok(())
 };configure(b).map_err(|e|format!("training loadout: {e:?}"))
}

/// Synthetic one-species arena: a group cools for five seconds after its final
/// member dies; corpses leave after three seconds. Formal weights/placement are
/// application configuration, not a per-monster forced respawn rule.
fn natural_training_group(b:&mut BattleRuntime,layout:&[Target],area:Option<AreaRule>,attack:TargetedAttack,epoch:u64,counter_control:bool)->Result<Vec<(ControlToken,EntityId,NonZeroU32)>,String>{
 use infinite_core::*;use infinite_runtime::{NpcGroupProfile,AttackSkill,BattleSkill,HitControl,ControlInterruption};
 let Some(first)=layout.first()else{return Err("empty natural layout".into());};
 if layout.iter().any(|v|v.health!=first.health){return Err("one-species fixture requires equal maximum health".into());}
 let tokens:Vec<_>=(0..layout.len()).map(|i|ControlToken{id:u64::MAX-i as u64,epoch}).collect();let positions:Vec<_>=layout.iter().map(|t|t.position).collect();
 let npc=TargetedAttack{range:448,windup_ms:if counter_control{350}else{0},damage:NonZeroU32::new(2).unwrap(),timing_ms:CadenceTiming{cooldown:if counter_control{4000}else{1500},recovery:None},..attack};
 let senses=AiSenses{aggro_radius:4800,leash_radius:14400,bonus_radius:11200,attack_range:448,attack_break_range:768};let mut entities=Vec::new();
 b.spawn_npc_group_with_targets(1,None,NpcGroupProfile{life:SpawnTemplate{maximum_health:first.health,corpse_ticks:60,respawn_ticks:100,ai:None},senses,attack:npc,speed:1280},&tokens,&positions,&mut SpawnBudget::new(32,1).unwrap(),&mut entities,area.map_or(0,|r|r.target_mask),0).map_err(|e|format!("group birth: {e:?}"))?;
 let mut result=Vec::new();for(i,(&token,&entity))in tokens.iter().zip(&entities).enumerate(){
  b.configure_attributes(token,training_stats(first.health,0)).map_err(|e|format!("npc attributes: {e:?}"))?;
  b.enable_components(token,ComponentScope::Nearby).map_err(|e|format!("npc components: {e:?}"))?;

  if i==0{b.grant_shield(token,ShieldProfile::Absorb{capacity:NonZeroU32::new(20).unwrap()},None).map_err(|e|format!("npc shield: {e:?}"))?;}
  if counter_control&&i==0{
   let skill=AttackSkill{profile:npc,area:None,resource_cost:0,physical:None};
   b.grant_skill(token,BattleSkill::Attack(skill)).map_err(|e|format!("npc control skill: {e:?}"))?;
   b.bind_skill(token,skill).map_err(|e|format!("npc control selection: {e:?}"))?;
   b.bind_hit_control(token,npc.skill,HitControl{spec:ControlSpec{kind:ControlKind::Stun,duration_ms:NonZeroU32::new(1000).unwrap(),move_bps:0},interruption:ControlInterruption::Pending}).map_err(|e|format!("npc hit control: {e:?}"))?;
  }
  result.push((token,entity,first.health));
 }Ok(result)
}



#[cfg(test)]
mod measurement_tests {
 use super::*;
 #[test] fn diagnostic_percentiles_include_empty_p999_and_saturated_tail(){
  let mut m=Metrics{histogram:vec![0;4001],..Metrics::default()};
  assert_eq!(m.percentile_permille(999),0);
  m.ticks=1000;m.histogram[0]=998;m.histogram[1]=1;m.histogram[4000]=1;m.max_ns=700_000_001;
  assert_eq!(m.percentile_us(99),50);assert_eq!(m.percentile_permille(999),100);assert_eq!(m.percentile_permille(1000),700001);
  assert!(m.extended_json(&Counters::default()).contains("\"tick_p999_us_upper\":100"));
 }
}
