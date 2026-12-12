use std::collections::{BTreeMap, VecDeque};
use infinite_core::{CollisionMap,EntityId,GridPosition,MovementStatus,Replica,SyncError,slide_integer};
use crate::display::DisplayTrack;

const MAX_TIMELINE_KEYFRAMES: usize = 6;
const MIN_INTERP_DELAY_US: u64 = 75_000;
const MAX_INTERP_DELAY_US: u64 = 220_000;
const MAX_DEAD_RECKONING_US: u64 = 120_000;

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

#[derive(Clone, Copy, Debug)]
struct RemoteKeyframe {
 sim_us: u64,
 recv_us: u64,
 pos: GridPosition,
 moving: bool,
}

struct Track{
 motion_revision:u32,
 display:DisplayTrack,
 raw_target:GridPosition,
 target:GridPosition,
 speed:u16,
 span_us:u64,
 jitter_us:u64,
 interp_delay_us:u64,
 play_sim_us:u64,
 last_sample_us:Option<u64>,
 vel_x_per_s:i32,
 vel_y_per_s:i32,
 timeline:VecDeque<RemoteKeyframe>,
 last_move_us:u64,
 last_move_tick:u64,
 was_moving:bool,
 motion_from:GridPosition,
 motion_to:GridPosition,
}

impl Track {
 fn new_at(rev: u32, raw: GridPosition, safe: GridPosition, tick: u64, now: u64, moving: bool) -> Self {
  let sim_us = tick.saturating_mul(50_000);
  let mut timeline = VecDeque::with_capacity(MAX_TIMELINE_KEYFRAMES);
  timeline.push_back(RemoteKeyframe { sim_us, recv_us: now, pos: safe, moving });
  Self {
   motion_revision: rev,
   display: DisplayTrack::default(),
   raw_target: raw,
   target: safe,
   speed: 3200,
   span_us: 50_000,
   jitter_us: 0,
   interp_delay_us: MIN_INTERP_DELAY_US,
   play_sim_us: sim_us,
   last_sample_us: None,
   vel_x_per_s: 0,
   vel_y_per_s: 0,
   timeline,
   last_move_us: now,
   last_move_tick: tick,
   was_moving: moving,
   motion_from: safe,
   motion_to: safe,
  }
 }

 fn reset_relocated(&mut self, rev: u32, raw: GridPosition, safe: GridPosition, tick: u64, now: u64, moving: bool) {
  let sim_us = tick.saturating_mul(50_000);
  self.display.reset();
  self.motion_revision = rev;
  self.raw_target = raw;
  self.target = safe;
  self.span_us = 50_000;
  self.jitter_us = 0;
  self.interp_delay_us = MIN_INTERP_DELAY_US;
  self.play_sim_us = sim_us;
  self.last_sample_us = None;
  self.vel_x_per_s = 0;
  self.vel_y_per_s = 0;
  self.timeline.clear();
  self.timeline.push_back(RemoteKeyframe { sim_us, recv_us: now, pos: safe, moving });
  self.last_move_us = now;
  self.last_move_tick = tick;
  self.was_moving = moving;
  self.motion_from = safe;
  self.motion_to = safe;
 }

 fn push_keyframe(&mut self, kf: RemoteKeyframe) {
  if let Some(back) = self.timeline.back_mut() {
   if kf.sim_us <= back.sim_us {
    *back = RemoteKeyframe { sim_us: back.sim_us, ..kf };
    return;
   }
  }
  if self.timeline.len() >= MAX_TIMELINE_KEYFRAMES {
   self.timeline.pop_front();
  }
  self.timeline.push_back(kf);
 }

 fn compute_desired_target(&mut self, map: &CollisionMap, now: u64) -> GridPosition {
  let dt_us = self.last_sample_us.map_or(0, |last| now.saturating_sub(last).min(50_000));
  self.last_sample_us = Some(now);
  if self.timeline.len() < 2 {
   return self.target;
  }
  let latest = *self.timeline.back().unwrap();
  let since_latest_us = now.saturating_sub(latest.recv_us);
  let live_sim_us = latest.sim_us.saturating_add(since_latest_us);
  let target_sim_us = if latest.moving {
   live_sim_us.saturating_sub(self.interp_delay_us)
  } else {
   live_sim_us.saturating_sub(self.interp_delay_us).min(latest.sim_us)
  };

  if dt_us > 0 {
   let drift = i128::from(target_sim_us) - i128::from(self.play_sim_us);
   if drift.abs() > 350_000 {
    self.play_sim_us = target_sim_us;
   } else {
    let max_slow = (dt_us / 10) as i128;
    let max_fast = (dt_us / 6) as i128;
    let adj = (drift / 6).clamp(-max_slow, max_fast);
    let step = (i128::from(dt_us) + adj).max(0) as u64;
    self.play_sim_us = self.play_sim_us.saturating_add(step);
   }
  }
  if !latest.moving && self.play_sim_us > latest.sim_us {
   self.play_sim_us = latest.sim_us;
  }

  let t = self.play_sim_us;
  while self.timeline.len() > 2 && self.timeline[1].sim_us <= t {
   self.timeline.pop_front();
  }

  if t <= self.timeline[0].sim_us {
   return self.timeline[0].pos;
  }
  if t <= latest.sim_us {
   for pair in self.timeline.make_contiguous().windows(2) {
    let (a, b) = (pair[0], pair[1]);
    if t >= a.sim_us && t <= b.sim_us {
     let seg_dt = b.sim_us.saturating_sub(a.sim_us);
     if seg_dt == 0 || !map.segment_is_clear(a.pos, b.pos) {
      return b.pos;
     }
     let elapsed = t - a.sim_us;
     let nx = i128::from(a.pos.x)
      + ((i128::from(b.pos.x) - i128::from(a.pos.x)) * i128::from(elapsed)) / i128::from(seg_dt);
     let ny = i128::from(a.pos.y)
      + ((i128::from(b.pos.y) - i128::from(a.pos.y)) * i128::from(elapsed)) / i128::from(seg_dt);
     let cand = GridPosition { x: nx as i32, y: ny as i32 };
     return if map.is_walkable(cand) { cand } else { b.pos };
    }
   }
   return latest.pos;
  }

  // `t > latest.sim_us`: packet delayed or lost in flight.
  // Extrapolate up to `MAX_DEAD_RECKONING_US` (120ms) with collision-safe `slide_integer`.
  if !latest.moving || (self.vel_x_per_s == 0 && self.vel_y_per_s == 0) {
   return latest.pos;
  }
  let over_us = (t - latest.sim_us).min(MAX_DEAD_RECKONING_US);
  let dx = ((i64::from(self.vel_x_per_s) * over_us as i64) / 1_000_000).clamp(-16_384, 16_384) as i32;
  let dy = ((i64::from(self.vel_y_per_s) * over_us as i64) / 1_000_000).clamp(-16_384, 16_384) as i32;
  if dx == 0 && dy == 0 {
   return latest.pos;
  }
  match slide_integer(latest.pos, GridPosition { x: dx, y: dy }, |from, to| {
   map.is_walkable(to) && map.segment_is_clear(from, to)
  }) {
   Ok(slide) => slide.position,
   Err(_) => latest.pos,
  }
 }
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
 pub fn new(stream:u64,owner:EntityId)->Self{Self::new_with_mode(stream,owner,false)}
 pub fn new_with_mode(stream:u64,owner:EntityId,datagram_mode:bool)->Self{
  let mut replica=Replica::new_windowed(stream);
  replica.set_datagram_mode(datagram_mode);
  Self{replica,owner,tracks:BTreeMap::new()}
 }
 pub fn set_datagram_mode(&mut self,enabled:bool){self.replica.set_datagram_mode(enabled);}
 fn owner_walkable_hint(&self,map:&CollisionMap)->Option<GridPosition>{
  self.replica.states().binary_search_by_key(&(self.owner.index,self.owner.generation),|s|(s.entity.index,s.entity.generation))
   .ok().map(|i|self.replica.states()[i].position).filter(|&p|map.is_walkable(p))
 }
 pub fn apply(&mut self,bytes:&[u8],map:&CollisionMap,now:u64)->Result<[u8;20],SyncError>{
  let r=self.replica.apply(bytes)?;if r.duplicate{return Ok(r.acknowledgement());}
  let owner_hint=self.owner_walkable_hint(map);
  let sim_us=r.tick.0.saturating_mul(50_000);
  self.tracks.retain(|&(index,generation),_|self.replica.states().binary_search_by_key(&(index,generation),|s|(s.entity.index,s.entity.generation)).is_ok());
  for s in self.replica.states(){
   if s.entity==self.owner{continue;}
   let key=(s.entity.index,s.entity.generation);
   let is_moving=s.movement==MovementStatus::Moving;
   let Some(track)=self.tracks.get_mut(&key)else{
    let safe=clamp_walkable(map,s.position,owner_hint);
    self.tracks.insert(key,Track::new_at(s.motion_revision,s.position,safe,r.tick.0,now,is_moving));
    continue;
   };
   let prev_walkable=map.is_walkable(track.target).then_some(track.target).or(owner_hint);
   let safe=if map.is_walkable(s.position){s.position}else if s.position==track.raw_target&&map.is_walkable(track.target){track.target}else{clamp_walkable(map,s.position,prev_walkable)};
   if track.motion_revision!=s.motion_revision{
    track.reset_relocated(s.motion_revision,s.position,safe,r.tick.0,now,is_moving);
    continue;
   }
   track.display.ensure_walkable(map,safe);
   let dx=i128::from(safe.x)-i128::from(track.target.x);let dy=i128::from(safe.y)-i128::from(track.target.y);
   let distance=((dx*dx+dy*dy)as u128).isqrt();
   if distance>0{
    let prev_target=track.target;
    let tick_dt_us=r.tick.0.saturating_sub(track.last_move_tick).max(1).saturating_mul(50_000);
    let wall_dt_us=now.saturating_sub(track.last_move_us).max(50_000);
    let dt_us=if track.was_moving{if r.tick.0>track.last_move_tick{tick_dt_us}else{wall_dt_us}}else{50_000};
    if track.was_moving && r.tick.0 > track.last_move_tick {
     let sample_jitter = wall_dt_us.abs_diff(tick_dt_us).min(60_000);
     track.jitter_us = (track.jitter_us * 3 + sample_jitter) / 4;
    }
    track.span_us=dt_us;
    track.interp_delay_us=(dt_us.max(50_000) + track.jitter_us + 25_000).clamp(MIN_INTERP_DELAY_US, MAX_INTERP_DELAY_US);
    track.speed=(distance*1_000_000/u128::from(dt_us)).clamp(160,u128::from(u16::MAX))as u16;
    if !track.was_moving {
     let depart_sim = sim_us.saturating_sub(50_000);
     track.push_keyframe(RemoteKeyframe {
      sim_us: depart_sim,
      recv_us: now.saturating_sub(50_000),
      pos: prev_target,
      moving: true,
     });
     if track.play_sim_us < depart_sim {
      track.play_sim_us = depart_sim;
     }
    }
    track.push_keyframe(RemoteKeyframe { sim_us, recv_us: now, pos: safe, moving: is_moving });
    if is_moving {
     track.vel_x_per_s = ((dx * 1_000_000) / i128::from(dt_us)).clamp(-65_535, 65_535) as i32;
     track.vel_y_per_s = ((dy * 1_000_000) / i128::from(dt_us)).clamp(-65_535, 65_535) as i32;
     track.motion_from=prev_target;track.motion_to=safe;
    } else {
     track.vel_x_per_s = 0;
     track.vel_y_per_s = 0;
    }
    track.target=safe;track.raw_target=s.position;
    track.last_move_us=now;track.last_move_tick=r.tick.0;track.was_moving=is_moving;
   }else{
    track.raw_target=s.position;
    if !is_moving{
     track.was_moving=false;track.last_move_us=now;track.last_move_tick=r.tick.0;track.span_us=50_000;
     track.vel_x_per_s=0;track.vel_y_per_s=0;
     if let Some(back)=track.timeline.back_mut(){back.moving=false;}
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
    if let Some(back)=track.timeline.back_mut(){back.pos=safe;}
   }
   let desired=track.compute_desired_target(map,now);
   track.display.ensure_walkable(map,track.target);
   let shown=track.display.update_timeline(map,desired,now,track.speed,allowance-used);
   used+=shown.work;
   out.push(RemoteSample{entity:s.entity,position:shown.position,movement:s.movement,failures:shown.failures,motion_from:track.motion_from,motion_to:track.motion_to});
  }
  Ok((out,used))
 }
}
