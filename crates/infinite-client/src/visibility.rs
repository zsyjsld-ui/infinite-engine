use std::collections::BTreeMap;
use infinite_core::{CollisionMap,EntityId,GridPosition,MovementStatus,Replica,SyncError};
use crate::display::DisplayTrack;
/// IC v9 receiver shared by native and WASM clients. Event/windup timestamps
/// are elapsed simulation milliseconds; they are not multiplied by tick size.
pub struct CombatSet{replica:infinite_core::CombatReplica}
pub struct CombatUpdate{pub acknowledgement:[u8;20],pub sample_ms:u64,pub duplicate:bool,pub events:Vec<infinite_core::CombatFeedback>}
impl CombatSet{
 pub fn new(stream:u64)->Self{Self{replica:infinite_core::CombatReplica::new_treatments_milliseconds(stream)}}
 pub fn apply(&mut self,bytes:&[u8])->Result<CombatUpdate,infinite_core::CombatSyncError>{let report=self.replica.apply(bytes)?;let events=self.replica.drain_feedback().collect();Ok(CombatUpdate{acknowledgement:report.acknowledgement(),sample_ms:report.tick.0,duplicate:report.duplicate,events})}
 pub fn states(&self)->&[infinite_core::VitalState]{self.replica.states()}
 pub fn vital(&self,entity:EntityId)->Option<&infinite_core::VitalState>{self.states().binary_search_by_key(&(entity.index,entity.generation),|s|(s.entity.index,s.entity.generation)).ok().map(|i|&self.states()[i])}
}
struct Track{
 motion_revision:u32,
 display:DisplayTrack,
 raw_target:GridPosition,
 target:GridPosition,
 speed:u16,
 span_us:u64,
 last_move_us:u64,
 last_move_tick:u64,
 was_moving:bool,
 motion_from:GridPosition,
 motion_to:GridPosition,
}
pub struct RemoteSet{replica:Replica,owner:EntityId,tracks:BTreeMap<(u32,u32),Track>}
pub struct RemoteSample{pub entity:EntityId,pub position:GridPosition,pub movement:MovementStatus,pub failures:u32,pub motion_from:GridPosition,pub motion_to:GridPosition}

fn clamp_walkable(map:&CollisionMap,preferred:GridPosition,fallback:Option<GridPosition>)->GridPosition{
 if map.is_walkable(preferred){return preferred;}
 if let Some(fb)=fallback.filter(|&p|map.is_walkable(p)){
  if let Some(near)=map.select_nearby_target(fb,preferred,6){return near;}
 }
 for step in [64i64,192,384]{
  for ring in 1i64..=6{
   let mut best:Option<(u128,GridPosition)>=None;
   for dy in -ring..=ring{
    for dx in -ring..=ring{
     if dx.abs()!=ring&&dy.abs()!=ring{continue;}
     let(Ok(x),Ok(y))=(i32::try_from(i64::from(preferred.x)+dx*step),i32::try_from(i64::from(preferred.y)+dy*step))else{continue;};
     let cand=GridPosition{x,y};
     if map.is_walkable(cand){
      let dist=((dx*step).unsigned_abs()as u128).pow(2)+((dy*step).unsigned_abs()as u128).pow(2);
      if best.is_none_or(|b|dist<b.0){best=Some((dist,cand));}
     }
    }
   }
   if let Some((_,pos))=best{return pos;}
  }
 }
 fallback.filter(|&p|map.is_walkable(p)).unwrap_or(preferred)
}

impl RemoteSet{
 pub fn new(stream:u64,owner:EntityId)->Self{Self{replica:Replica::new(stream),owner,tracks:BTreeMap::new()}}
 fn owner_walkable_hint(&self,map:&CollisionMap)->Option<GridPosition>{
  self.replica.states().binary_search_by_key(&(self.owner.index,self.owner.generation),|s|(s.entity.index,s.entity.generation))
   .ok().map(|i|self.replica.states()[i].position).filter(|&p|map.is_walkable(p))
 }
 pub fn apply(&mut self,bytes:&[u8],map:&CollisionMap,now:u64)->Result<[u8;20],SyncError>{
  let r=self.replica.apply(bytes)?;if r.duplicate{return Ok(r.acknowledgement());}
  let owner_hint=self.owner_walkable_hint(map);
  self.tracks.retain(|&(index,generation),_|self.replica.states().binary_search_by_key(&(index,generation),|s|(s.entity.index,s.entity.generation)).is_ok());
  for s in self.replica.states(){
   if s.entity==self.owner{continue;}
   let key=(s.entity.index,s.entity.generation);
   let Some(track)=self.tracks.get_mut(&key)else{
    let safe=clamp_walkable(map,s.position,owner_hint);
    self.tracks.insert(key,Track{
     motion_revision:s.motion_revision,display:DisplayTrack::default(),raw_target:s.position,target:safe,
     speed:3200,span_us:50_000,last_move_us:now,last_move_tick:r.tick.0,
     was_moving:s.movement==MovementStatus::Moving,motion_from:safe,motion_to:safe,
    });
    continue;
   };
   let prev_walkable=map.is_walkable(track.target).then_some(track.target).or(owner_hint);
   let safe=if map.is_walkable(s.position){s.position}else if s.position==track.raw_target&&map.is_walkable(track.target){track.target}else{clamp_walkable(map,s.position,prev_walkable)};
   if track.motion_revision!=s.motion_revision{
    track.display.reset();track.motion_revision=s.motion_revision;track.raw_target=s.position;track.target=safe;
    track.span_us=50_000;track.last_move_us=now;track.last_move_tick=r.tick.0;
    track.was_moving=s.movement==MovementStatus::Moving;track.motion_from=safe;track.motion_to=safe;
    continue;
   }
   track.display.ensure_walkable(map,safe);
   let dx=i128::from(safe.x)-i128::from(track.target.x);let dy=i128::from(safe.y)-i128::from(track.target.y);
   let distance=((dx*dx+dy*dy)as u128).isqrt();
   if distance>0{
    let tick_dt_us=r.tick.0.saturating_sub(track.last_move_tick).max(1).saturating_mul(50_000);
    let wall_dt_us=now.saturating_sub(track.last_move_us).max(50_000);
    let dt_us=if track.was_moving{if r.tick.0>track.last_move_tick{tick_dt_us}else{wall_dt_us}}else{50_000};
    track.span_us=dt_us;
    track.speed=(distance*1_000_000/u128::from(dt_us)).clamp(160,u128::from(u16::MAX))as u16;
    if s.movement==MovementStatus::Moving{track.motion_from=track.target;track.motion_to=safe;}
    track.target=safe;track.raw_target=s.position;
    track.last_move_us=now;track.last_move_tick=r.tick.0;track.was_moving=s.movement==MovementStatus::Moving;
   }else{
    track.raw_target=s.position;
    if s.movement!=MovementStatus::Moving{
     track.was_moving=false;track.last_move_us=now;track.last_move_tick=r.tick.0;track.span_us=50_000;
    }
   }
  }
  Ok(r.acknowledgement())
 }
 pub fn sample(&mut self,map:&CollisionMap,now:u64,allowance:u32)->Result<(Vec<RemoteSample>,u32),SyncError>{
  let owner_hint=self.owner_walkable_hint(map);
  let mut used=0;let mut out=Vec::with_capacity(self.tracks.len());
  for s in self.replica.states(){
   if s.entity==self.owner{continue;}
   let track=self.tracks.get_mut(&(s.entity.index,s.entity.generation)).ok_or(SyncError::MissingEntity)?;
   if !map.is_walkable(track.target){
    let safe=clamp_walkable(map,track.target,owner_hint);
    track.target=safe;
   }
   track.display.ensure_walkable(map,track.target);
   let shown=track.display.update_paced(map,track.target,now,track.speed,track.span_us,allowance-used);
   used+=shown.work;
   out.push(RemoteSample{entity:s.entity,position:shown.position,movement:s.movement,failures:shown.failures,motion_from:track.motion_from,motion_to:track.motion_to});
  }
  Ok((out,used))
 }
}
