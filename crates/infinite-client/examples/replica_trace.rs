//! Deterministic application-supplied full-route trace, including real authority
//! packets and scheduled client inputs. No artwork or game fixture is bundled.
use std::{env,fs,collections::VecDeque};
use infinite_core::GridPosition as P;
use infinite_protocol::{asset::MapAsset,wire};
use infinite_runtime::{Config,ControlToken,Input,MovementRuntime,Phase};
fn hex(b:&[u8])->String{const D:&[u8]=b"0123456789abcdef";let mut s=String::with_capacity(b.len()*2);for v in b{s.push(D[(v>>4)as usize]as char);s.push(D[(v&15)as usize]as char);}s}
fn main(){let args:Vec<_>=env::args().collect();assert_eq!(args.len(),4,"map.bin fixture.txt output-directory");let bytes=fs::read(&args[1]).unwrap();let fixture=fs::read_to_string(&args[2]).unwrap();let queries:Vec<[i32;4]>=fixture.lines().skip(2).filter(|l|!l.is_empty()).map(|l|l.split_whitespace().map(|n|n.parse().unwrap()).collect::<Vec<_>>().try_into().unwrap()).collect();fs::create_dir(&args[3]).unwrap();
 for latency in [20_000u64,80_000,200_000]{for (case,q)in queries.iter().step_by(16).take(8).enumerate(){
    let map=MapAsset::decode(&bytes).unwrap();let hash=map.hash;let mut r=MovementRuntime::new(map.map,Config{navigation_work:65536,..Config::default()}).unwrap();let token=ControlToken{id:1,epoch:17};r.attach(token,P{x:q[0],y:q[1]},3200).unwrap();
    let mut events=vec![(0,0,format!("F {}",hex(&wire::welcome(17,1,42,&hash)))),(0,0,format!("F {}",hex(&wire::state(r.view(1).unwrap(),None,0)))),(0,1,"P".into()),(latency,0,format!("F {}",hex(&wire::pong(0,latency/2))))];
    let mut inputs=VecDeque::new();let mut seq=0;let goal=P{x:q[2],y:q[3]};let mut arrived=None;let mut final_time=0;
    for time in (0u64..=60_000_000).step_by(50_000){
        let input=if time==0||case==0&&time==600_000{Some(Input::Goal(goal))}else if case==0&&time==400_000{Some(Input::Stop)}else if time>0&&time%250_000==0{Some(Input::KeepAlive)}else{None};
        if let Some(input)=input{seq+=1;events.push((time,2,format!("I {}",hex(&wire::command(17,seq,input).unwrap()))));inputs.push_back((time+latency/2,seq,input));}
        if time==0{continue;}while inputs.front().is_some_and(|v|v.0<=time){let(_,seq,input)=inputs.pop_front().unwrap();r.submit(token,seq,input).unwrap();}
        r.step().unwrap();let view=r.view(1).unwrap();assert!(!matches!(view.phase,Phase::Failed|Phase::Blocked));
        // Deterministic ±8ms receive jitter. TCP ordering is retained by sorting
        // and this jitter is smaller than a full state interval.
        let jitter=(r.tick().0%5)*4_000;
        events.push((time+latency/2+jitter,0,format!("F {}",hex(&wire::state(view,r.checkpoint(1).unwrap().as_ref(),time)))));
        if view.phase==Phase::Arrived{arrived.get_or_insert(time);}
        if arrived.is_some_and(|at|time>=at+300_000){final_time=time+latency+400_000;break;}
    }
    assert!(arrived.is_some(),"case {case} did not finish");for time in (0..=final_time).step_by(16_000){events.push((time,3,"R".into()));}events.sort_by_key(|v|(v.0,v.1));
    let mut output=format!("# latency={latency} case={case} arrived={} end_x={} end_y={}\n",arrived.unwrap(),r.view(1).unwrap().position.x,r.view(1).unwrap().position.y);for(t,_,event)in events{output.push_str(&format!("{t} {event}\n"));}fs::write(format!("{}/{}-{}.txt",args[3],latency,case),output).unwrap();
 }}println!("24 full-route traces generated");
}
