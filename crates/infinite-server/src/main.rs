use std::{collections::BTreeMap,path::PathBuf};
use infinite_server::{asset::MapAsset,service::{self,Options}};
#[tokio::main(flavor="current_thread")]
async fn main(){if let Err(error)=start().await{eprintln!("infinite-server: {error}");std::process::exit(1);}}
async fn start()->Result<(),String>{
    let mut args=std::env::args().skip(1);let mut flags=BTreeMap::new();
    while let Some(k)=args.next(){let v=args.next().ok_or("missing flag value")?;if !["--map","--accounts","--origin","--port","--instance","--ready","--stop","--metrics","--battle-targets","--battle-demo"].contains(&k.as_str())||flags.insert(k,v).is_some(){return Err("unknown/duplicate flag".into());}}
    if flags.get("--battle-demo").is_some_and(|v|v!="area"&&v!="abilities"&&v!="ordnance"&&v!="patterns"&&v!="statuses"&&v!="monsters"&&v!="lifecycle"&&v!="controls"&&v!="counter-control")||flags.contains_key("--battle-demo")&&!flags.contains_key("--battle-targets"){return Err("battle demo requires area and battle targets".into());}
    let get=|k:&str|flags.get(k).cloned().ok_or_else(||format!("missing {k}"));
    let map_path=get("--map")?;if std::fs::metadata(&map_path).map_err(|e|e.to_string())?.len()>131104{return Err("map size".into());}
    let bytes=std::fs::read(map_path).map_err(|e|e.to_string())?;
    let account_path=get("--accounts")?;if std::fs::metadata(&account_path).map_err(|e|e.to_string())?.len()>32768{return Err("accounts size".into());}
    let accounts=service::accounts(&std::fs::read_to_string(account_path).map_err(|e|e.to_string())?)?;
    let options=Options{map:MapAsset::decode(&bytes).map_err(str::to_string)?,accounts,origin:get("--origin")?,port:get("--port")?.parse().map_err(|_|"port")?,instance:get("--instance")?.parse().map_err(|_|"instance")?,ready:PathBuf::from(get("--ready")?),stop:PathBuf::from(get("--stop")?),metrics:PathBuf::from(get("--metrics")?)};
    if let Some(path)=flags.get("--battle-targets"){
        if std::fs::metadata(path).map_err(|e|e.to_string())?.len()>4096{return Err("targets size".into());}
        let targets=infinite_server::battle_service::targets(&std::fs::read_to_string(path).map_err(|e|e.to_string())?)?;
        if flags.contains_key("--battle-demo"){
            use infinite_core::{CadenceTiming,GridPosition};use infinite_runtime::{AreaRule,AreaShape,TargetedAttack};use std::num::NonZeroU32;
            // Deliberately paced synthetic training fixture, not profession balance.
            let area=AreaRule{shape:AreaShape::ForwardHalf,target_mask:1,scale_per_mille:[1000,750,500,250],overlap_direction:GridPosition{x:1,y:0}};
            let attack=TargetedAttack{skill:0,timing_ms:CadenceTiming{cooldown:1000,recovery:None},windup_ms:600,range:1536,damage:NonZeroU32::new(10).unwrap(),require_sight:true};
            if flags.get("--battle-demo").is_some_and(|s|s=="counter-control"){infinite_server::battle_service::run_counter_control(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="controls"){infinite_server::battle_service::run_controls(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="lifecycle"){infinite_server::battle_service::run_lifecycle(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="monsters"){infinite_server::battle_service::run_monsters(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="statuses"){infinite_server::battle_service::run_statuses(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="patterns"){infinite_server::battle_service::run_patterns(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="ordnance"){infinite_server::battle_service::run_ordnance(options,targets,Some(area),attack).await}else if flags.get("--battle-demo").is_some_and(|s|s=="abilities"){infinite_server::battle_service::run_abilities(options,targets,Some(area),attack).await}else{infinite_server::battle_service::run_configured(options,targets,Some(area),attack).await}
        }else{infinite_server::battle_service::run(options,targets).await}
    }else{service::run(options).await}
}
