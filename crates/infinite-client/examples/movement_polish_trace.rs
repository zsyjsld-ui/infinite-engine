//! Application-supplied map/queries; deterministic input changes between ticks.
//! Emits real runtime packets. Render gaps do not delay transport callbacks.
use std::{env,fs,collections::VecDeque};
use infinite_core::GridPosition as P;
use infinite_protocol::{asset::MapAsset,wire};
use infinite_runtime::{Config,ControlToken,Input,MovementRuntime,Phase};
fn hex(b:&[u8])->String{let mut s=String::with_capacity(b.len()*2);for x in b{use std::fmt::Write;write!(s,"{x:02x}").unwrap();}s}
fn main(){let args:Vec<_>=env::args().collect();assert_eq!(args.len(),4,"map.bin fixture.txt new-output-directory");
 let bytes=fs::read(&args[1]).unwrap();let fixture=fs::read_to_string(&args[2]).unwrap();let queries:Vec<[i32;4]>=fixture.lines().skip(2).filter(|l|!l.is_empty()).map(|l|l.split_whitespace().map(|v|v.parse().unwrap()).collect::<Vec<_>>().try_into().unwrap()).collect();fs::create_dir(&args[3]).unwrap();
 for latency in [20_000u64,200_000,400_000]{for scenario in 0..4{for case in [1usize,6]{
  let q=queries[case*16];let mut map=MapAsset::decode(&bytes).unwrap();map.map.prepare_target_selection();let hash=map.hash;let goal=P{x:q[2],y:q[3]};
  let alternate=map.map.select_nearby_target(goal,P{x:goal.x+32,y:goal.y},8).unwrap();
  let mut r=MovementRuntime::new(map.map,Config{navigation_work:65536,..Config::default()}).unwrap();let token=ControlToken{id:1,epoch:17};r.attach(token,P{x:q[0],y:q[1]},3200).unwrap();
  let mut changes=vec![(0,Input::Goal(goal))];
  match scenario{
   1=>{for n in 1..=12{changes.push((n*16_000,Input::Goal(if n%2==1{alternate}else{goal})));}},
   2=>{changes=vec![(0,Input::Direction{x:32767,y:0}),(16_000,Input::Direction{x:0,y:32767}),(32_000,Input::Stop),(80_000,Input::Goal(goal))];},
   3=>{changes.push((123_000,Input::Stop));changes.push((171_000,Input::Goal(goal)));},_=>{},
  }
  let last_input=changes.last().unwrap().0;
  let mut events=vec![(0,0,format!("F {}",hex(&wire::welcome(17,1,42,&hash)))),(0,0,format!("F {}",hex(&wire::state(r.view(1).unwrap(),None,0))))];
  let mut delivery=VecDeque::new();let mut seq=0;let mut arrived=None;let mut end=0;
  for time in (0u64..60_000_000).step_by(1000){
   if time%500_000==0{events.push((time,1,"P".into()));events.push((time+latency,0,format!("F {}",hex(&wire::pong(time,time+latency/2)))));}
   let change=changes.iter().find(|v|v.0==time).map(|v|v.1);
   if let Some(input)=change.or_else(||(time>0&&time%250_000==0).then_some(Input::KeepAlive)){
    seq+=1;events.push((time,2,format!("I {}",hex(&wire::command(17,seq,input).unwrap()))));delivery.push_back((time+latency/2,seq,input));
   }
   if time==0||time%50_000!=0{continue;}
   while delivery.front().is_some_and(|v|v.0<=time){let(_,seq,input)=delivery.pop_front().unwrap();r.submit(token,seq,input).unwrap();}
   r.step().unwrap();let view=r.view(1).unwrap();assert_ne!(view.phase,Phase::Failed,"scenario {scenario} case {case}");
   let jitter=r.tick().0%5*4000;events.push((time+latency/2+jitter,0,format!("F {}",hex(&wire::state(view,r.checkpoint(1).unwrap().as_ref(),time)))));
   if time>last_input+latency&&view.phase==Phase::Arrived{arrived.get_or_insert(time);}
   if arrived.is_some_and(|at|time>=at+400_000){end=time+latency+500_000;break;}
  }
  assert!(arrived.is_some(),"scenario {scenario} case {case} failed to arrive");
  for t in (0..=end).step_by(16_000){if scenario!=3||!(1_000_000..1_350_000).contains(&t){events.push((t,3,"R".into()));}}
  events.sort_by_key(|e|(e.0,e.1));let mut output=format!("# latency={latency} case={case} scenario={scenario} arrived={} end_x={} end_y={}\n",arrived.unwrap(),r.view(1).unwrap().position.x,r.view(1).unwrap().position.y);
  for(t,_,event)in events{output.push_str(&format!("{t} {event}\n"));}fs::write(format!("{}/{}-{}-{}.txt",args[3],latency,scenario,case),output).unwrap();
 }}}println!("24 traces: subtick drag/turn/stop,20/200/400ms RTT,350ms render gap; transport callbacks continue");
}
