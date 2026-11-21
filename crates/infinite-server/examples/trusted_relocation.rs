//! Local application integration example. Uses the real reference service.
//! Parent-process stdin is trusted; nothing adds teleport permission to players.
//! Arguments: map.bin accounts.txt run-directory origin
//! Input lines: request-id controller-id control-epoch x y (all integers).
use std::{io::{BufRead,Read,Write},path::PathBuf};
use infinite_core::GridPosition;
use infinite_runtime::ControlToken;
use infinite_server::{asset::MapAsset,application::application_channel,service::{self,Options}};
#[tokio::main(flavor="current_thread")]
async fn main(){if let Err(e)=start().await{eprintln!("trusted_relocation: {e}");std::process::exit(1);}}
async fn start()->Result<(),String>{
 let args:Vec<_>=std::env::args().skip(1).collect();if args.len()!=4{return Err("expected map accounts run-directory origin".into());}
 let read=|file:&str,max:u64|->Result<Vec<u8>,String>{if std::fs::metadata(file).map_err(|e|e.to_string())?.len()>max{return Err("fixture size".into());}std::fs::read(file).map_err(|e|e.to_string())};
 let map=MapAsset::decode(&read(&args[0],131104)?).map_err(str::to_string)?;
 let accounts=service::accounts(std::str::from_utf8(&read(&args[1],32768)?).map_err(|e|e.to_string())?)?;let dir=PathBuf::from(&args[2]);
 let(handle,inbox)=application_channel();
 // This example serializes application requests/replies. The production API
 // supports bounded concurrent callers; queue/fairness tests cover its limits.
 std::thread::Builder::new().name("trusted-example-input".into()).spawn(move||{
  let mut input=std::io::stdin().lock();loop{let mut line=Vec::new();match input.by_ref().take(257).read_until(b'\n',&mut line){Ok(0)=>break,Ok(_)=>{},Err(_)=>break,}if line.len()>256{eprintln!("application line too long");break;}
   let parse=||->Option<(u64,ControlToken,GridPosition)>{let text=std::str::from_utf8(&line).ok()?;let p:Vec<_>=text.split_whitespace().collect();if p.len()!=5{return None;}Some((p[0].parse().ok()?,ControlToken{id:p[1].parse().ok()?,epoch:p[2].parse().ok()?},GridPosition{x:p[3].parse().ok()?,y:p[4].parse().ok()?}))};
   let Some((id,token,position))=parse()else{eprintln!("invalid application line");break;};
   match handle.try_relocate(token,position){
    Ok(rx)=>match rx.blocking_recv(){Ok(Ok(r))=>println!("{{\"request\":{id},\"applied\":true,\"revision\":{},\"tick\":{}}}",r.revision,r.tick.0),Ok(Err(e))=>println!("{{\"request\":{id},\"applied\":false,\"error\":\"{e:?}\"}}"),Err(_)=>break,},
    Err(e)=>println!("{{\"request\":{id},\"applied\":false,\"error\":\"{e:?}\"}}"),
   }let _=std::io::stdout().flush();
  }
 }).map_err(|e|e.to_string())?;
 service::run_with_application(Options{map,accounts,origin:args[3].clone(),port:0,instance:760150001,ready:dir.join("ready.json"),stop:dir.join("stop"),metrics:dir.join("metrics.json")},inbox).await
}
