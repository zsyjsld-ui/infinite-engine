//! Simulation-owned spatial capture and existing fair movement scheduler.
//! The socket boundary is a bounded queue of complete messages, never World.
use std::{borrow::Cow, collections::VecDeque, num::NonZeroU32};
use infinite_core::{CombatConnections,ConnectionId,NetworkConfig,NetworkBudget,NetworkError,NetworkNotice,NetworkReport,SpatialFrame,ViewRect,World,WriteProgress,MAX_SYNC_PACKET_BYTES};
use infinite_protocol::{
 battle::{self, Owner},
 bundle::{MAX_BUNDLE_SUBFRAMES, MAX_BUNDLE_TOTAL_BYTES, RecordPacking, encode_with_packing},
};
use tokio::sync::mpsc;

const MAX_WRITER_RECYCLE_LEN: usize = 8;
const MAX_WRITER_RECYCLE_CAP: usize = 16_384;
const OVERSIZE_SINGLE_SPARE: usize = 512;
const SAFE_BUNDLE_PAYLOAD_BYTES: usize = MAX_BUNDLE_TOTAL_BYTES - 1024;

struct Writer{
 tx:mpsc::Sender<Vec<u8>>,
 prefix:Vec<u8>,
 body:Vec<u8>,
 length:Option<usize>,
 dirty_queued:bool,
 map_pending:bool,
 packed_records:RecordPacking,
 faulted:bool,
 staged:VecDeque<Vec<u8>>,
 encode_batch:Vec<Vec<u8>>,
 recycle:Vec<Vec<u8>>,
 unsent_bundle:Option<Vec<u8>>,
}
impl Writer{
 fn new(tx:mpsc::Sender<Vec<u8>>,coalesce:bool)->Self{
  Self{
   tx,
   prefix:Vec::with_capacity(4),
   body:Vec::new(),
   length:None,
   dirty_queued:false,
   map_pending:false,
   packed_records:RecordPacking::Off,
   faulted:false,
   staged:if coalesce{VecDeque::with_capacity(8)}else{VecDeque::new()},
   encode_batch:if coalesce{Vec::with_capacity(6)}else{Vec::new()},
   recycle:if coalesce{Vec::with_capacity(MAX_WRITER_RECYCLE_LEN)}else{Vec::new()},
   unsent_bundle:None,
  }
 }
 #[inline]
 fn take_recycle_buf(&mut self)->Vec<u8>{
  if let Some(mut b)=self.recycle.pop(){b.clear();b}else{Vec::new()}
 }
 #[inline]
 fn return_recycle_buf(&mut self,mut buf:Vec<u8>){
  if self.recycle.len()<MAX_WRITER_RECYCLE_LEN&&buf.capacity()>0&&buf.capacity()<=MAX_WRITER_RECYCLE_CAP{
   buf.clear();
   self.recycle.push(buf);
  }
 }
 #[inline]
 fn try_drain_unsent(&mut self)->WriteProgress{
  if let Some(pkt)=self.unsent_bundle.take(){
   match self.tx.try_send(pkt){
    Ok(())=>WriteProgress::Written(0),
    Err(mpsc::error::TrySendError::Full(pkt))=>{self.unsent_bundle=Some(pkt);WriteProgress::WouldBlock}
    Err(mpsc::error::TrySendError::Closed(_))=>WriteProgress::Disconnected,
   }
  }else{
   WriteProgress::Written(0)
  }
 }
 /// Split `staged` into one or more `<= MAX_BUNDLE_TOTAL_BYTES` bundles in strict FIFO order.
 /// Never calls `staged.clear()` to drop committed reliable stream frames on oversize bundles!
 fn flush_staged(&mut self)->usize{
  if self.faulted{
   return 0;
  }
  let mut sent=usize::from(self.unsent_bundle.is_some());
  if matches!(self.try_drain_unsent(),WriteProgress::WouldBlock|WriteProgress::Disconnected){
   return 0;
  }
  while !self.staged.is_empty(){
   let front_len=self.staged[0].len();
   if front_len==0||front_len>MAX_BUNDLE_TOTAL_BYTES{
    self.faulted=true;
    self.staged.clear();
    break;
   }
   self.encode_batch.clear();
   let mut bundle_bytes=16usize;
   while self.encode_batch.len()<MAX_BUNDLE_SUBFRAMES{
    let Some(next)=self.staged.front()else{break;};
    let next_cost=next.len()+5;
    if !self.encode_batch.is_empty()&&bundle_bytes+next_cost>SAFE_BUNDLE_PAYLOAD_BYTES{
     break;
    }
    bundle_bytes+=next_cost;
    self.encode_batch.push(self.staged.pop_front().unwrap());
   }
   let Ok(out_pkt)=encode_with_packing(
    &mut self.encode_batch,
    &mut self.recycle,
    MAX_WRITER_RECYCLE_LEN,
    MAX_WRITER_RECYCLE_CAP,
    self.packed_records,
   )else{
    self.faulted=true;
    self.staged.clear();
    break;
   };
   match self.tx.try_send(out_pkt){
    Ok(())=>sent+=1,
    Err(mpsc::error::TrySendError::Full(pkt))=>{self.unsent_bundle=Some(pkt);break;}
    Err(mpsc::error::TrySendError::Closed(_))=>{self.staged.clear();break;}
   }
  }
  sent
 }
 fn has_pending(&self) -> bool {
  self.unsent_bundle.is_some() || !self.staged.is_empty()
 }
 // An older bundle gets the next free channel slot before new direct traffic.
 fn ready_for_direct(&mut self) -> bool {
  if !self.dirty_queued { return true; }
  self.flush_staged();
  !self.has_pending()
 }
 #[inline]
 fn can_stage(&mut self)->bool{
  if self.tx.is_closed()||self.faulted{return false;}
  if matches!(self.try_drain_unsent(),WriteProgress::WouldBlock|WriteProgress::Disconnected){return false;}
  if self.staged.len()>=MAX_BUNDLE_SUBFRAMES{
   let _=self.flush_staged();
   if self.staged.len()>=MAX_BUNDLE_SUBFRAMES||self.unsent_bundle.is_some(){
    return false;
   }
  }
  self.tx.capacity()>0
 }
 #[inline]
 fn can_fit(&mut self, len:usize)->bool {
  if len==0||len>MAX_BUNDLE_TOTAL_BYTES { return false; }
  if !self.can_stage() { return false; }
  let total = self.staged.iter().fold(16 + len, |sum, pkt| sum + pkt.len() + 5);
  if !self.staged.is_empty() && total > SAFE_BUNDLE_PAYLOAD_BYTES {
   self.flush_staged();
   return !self.tx.is_closed() && !self.faulted && self.staged.len() < MAX_BUNDLE_SUBFRAMES;
  }
  true
 }
 fn stage_frame(&mut self,frame:Cow<'_,[u8]>,idx:u32,dirty:&mut Vec<u32>)->bool{
  if !self.can_fit(frame.len()){return false;}
  self.staged.push_back(frame.into_owned());
  if !self.dirty_queued{
   self.dirty_queued=true;
   dirty.push(idx);
  }
  true
 }
 #[inline]
 fn retained_capacity(&self)->usize{
  self.prefix.capacity()
   +self.body.capacity()
   +self.staged.iter().map(Vec::capacity).sum::<usize>()
   +self.encode_batch.capacity()*std::mem::size_of::<Vec<u8>>()
   +self.recycle.iter().map(Vec::capacity).sum::<usize>()
   +self.unsent_bundle.as_ref().map_or(0,Vec::capacity)
 }
 fn write(&mut self,part:&[u8],idx:u32,dirty:&mut Vec<u32>,coalesce:bool)->WriteProgress{
  if self.tx.is_closed()||self.faulted{return WriteProgress::Disconnected;}
  if self.length.is_none(){
   if self.prefix.len()+part.len()>4{return WriteProgress::Disconnected;}
   self.prefix.extend_from_slice(part);
   if self.prefix.len()==4{
    let len=u32::from_le_bytes(self.prefix.as_slice().try_into().unwrap())as usize;
    let max_frame=if coalesce{
     MAX_BUNDLE_TOTAL_BYTES
    }else{
     MAX_SYNC_PACKET_BYTES.max(infinite_core::MAX_COMBAT_SYNC_PACKET_BYTES).max(infinite_core::MAX_COMPONENT_PACKET_BYTES)
    };
    if len>max_frame||len<infinite_core::MIN_SYNC_V3_PACKET_BYTES{
     self.faulted=true;
     return WriteProgress::Disconnected;
    }
    self.length=Some(len);
    if coalesce&&!self.staged.is_empty()&&self.body.capacity()==0{
     self.body=self.take_recycle_buf();
    }else{
     self.body.clear();
    }
    if self.body.capacity()<len{
     self.body.reserve(len-self.body.capacity());
    }
   }
   return WriteProgress::Written(part.len());
  }
  let len=self.length.unwrap();
  if self.body.len()+part.len()>len{return WriteProgress::Disconnected;}
  if self.body.len()+part.len()==len{
   if coalesce{
    if self.tx.is_closed()||self.faulted{return WriteProgress::Disconnected;}
    if !self.can_fit(len){
     return if self.faulted||self.tx.is_closed(){WriteProgress::Disconnected}else{WriteProgress::WouldBlock};
    }
    self.body.extend_from_slice(part);
    let finished=std::mem::take(&mut self.body);
    self.staged.push_back(finished);
    if !self.dirty_queued{
     self.dirty_queued=true;
     dirty.push(idx);
    }
    self.prefix.clear();
    self.length=None;
   }else{
    // Reserve before accepting the final chunk: a full queue cannot falsely
    // advance the scheduler, commit a packet or interleave the next frame.
    if !self.ready_for_direct(){return WriteProgress::WouldBlock;}
    let permit=match self.tx.try_reserve(){Ok(p)=>p,Err(mpsc::error::TrySendError::Full(_))=>return WriteProgress::WouldBlock,Err(_)=>return WriteProgress::Disconnected};
    self.body.extend_from_slice(part);permit.send(std::mem::take(&mut self.body));self.prefix.clear();self.length=None;
   }
  }else{self.body.extend_from_slice(part);}
  WriteProgress::Written(part.len())
 }
}

struct BattleWriterSlot {
 id: ConnectionId,
 writer: Writer,
 view: ViewRect,
 owner: Option<infinite_core::EntityId>,
 target: Option<infinite_core::EntityId>,
 priorities: Vec<infinite_core::EntityId>,
 full_detail: bool,
 protect_owner: bool,
}

mod raid;
mod focus;
pub use raid::BossDamageRate;

/// Explicit IC v9 + IS subscription. Capture once from a sealed battle world;
/// a slow connection's failed observation is reported individually for recovery.
pub struct BattleVisibility{
 raid:raid::Samples,
 focus:focus::Focus,
 crowd:Option<bool>,
 sample_observers:bool,
 share_views:bool,
 motion_priority:bool,
 motion_headroom:bool,
 motion_quality:crate::MotionQuality,
 recent_combat:u8,
 pressure_combat:bool,
 link_busy:bool,
 coordinate_stride:u8,private_stride:u8,
 fanout:(usize,usize),
 frame:Option<infinite_core::CombatFrame>,net:CombatConnections,
 slots:Vec<Option<BattleWriterSlot>>,active_indices:Vec<u32>,dirty_staged:Vec<u32>,
 notices:Vec<NetworkNotice>,
 faults:Vec<(ConnectionId,NetworkError)>,components:Option<infinite_core::ComponentFrame>,
 worker_coalesce:bool,
 motion_config:(bool,Option<infinite_core::MotionLodPolicy>),
 under_pressure:bool,
}
impl BattleVisibility{
 /// Legacy fixed network limits. Hosts with admitted combat work should use
 /// for_battle so a single legal batch cannot overflow an empty subscription.
 pub fn new(first_stream:u64,connections:usize)->Result<Self,NetworkError>{Self::configured(first_stream,connections,infinite_core::CombatSyncConfig::default())}
 pub fn for_battle(first_stream:u64,connections:usize,battle:&infinite_runtime::BattleRuntime)->Result<Self,NetworkError>{
  Self::configured(first_stream,connections,infinite_core::CombatSyncConfig{pending_events:battle.feedback_capacity(),..infinite_core::CombatSyncConfig::default()})
 }
 fn configured(first_stream:u64,connections:usize,combat:infinite_core::CombatSyncConfig)->Result<Self,NetworkError>{
  let net=CombatConnections::new_treatments_milliseconds(first_stream,NetworkConfig{connections,combat,quantum_bytes:16384,retry_backoff:true,..NetworkConfig::default()})?;
  Ok(Self{
   raid:raid::Samples::default(),focus:focus::Focus::default(),crowd:None,sample_observers:true,share_views:true,motion_priority:false,motion_headroom:true,motion_quality:crate::MotionQuality::Balanced,recent_combat:0,pressure_combat:false,link_busy:false,coordinate_stride:1,private_stride:1,
   fanout:(0,0),
   frame:None,
   net,
   slots:Vec::new(),
   active_indices:Vec::new(),
   dirty_staged:Vec::new(),
   notices:Vec::new(),
   faults:Vec::new(),
   components:None,
   worker_coalesce:false,
   motion_config:(false,None),
   under_pressure:false,
  })
 }
 #[inline]
 fn slot_mut(&mut self,id:ConnectionId)->Option<&mut BattleWriterSlot>{
  let s=self.slots.get_mut(id.index as usize)?.as_mut()?;
  (s.id.generation==id.generation).then_some(s)
 }
 pub fn configure_bandwidth_v2(&mut self, compact_v3:bool, lod:Option<infinite_core::MotionLodPolicy>) {
  self.motion_config = (compact_v3, lod);
  self.net.configure_motion_bandwidth_v2(compact_v3, self.effective_lod());
 }
 fn effective_lod(&self) -> Option<infinite_core::MotionLodPolicy> {
  self.motion_config.1.map(|mut policy| {
   if self.under_pressure {
    policy.outer_stride_ticks = policy.outer_stride_ticks.max(1).saturating_mul(2);
   } else if policy == infinite_core::MotionLodPolicy::default() {
    policy.outer_stride_ticks = match self.motion_quality {
     crate::MotionQuality::Economy => 8,
     crate::MotionQuality::Balanced => 4,
     crate::MotionQuality::Detail => 2,
    };
   }
   policy
  })
 }
 pub(crate) fn configure_ordered_delivery(&mut self){
  self.net.configure_ordered_delivery(true);
  self.net.configure_datagram_feedback(true);
  self.set_crowd_motion_pacing(true);
  self.set_combat_motion_priority(true);
 }
 /// Pace shared movement snapshots under pressure. The separate owner
 /// channel, reliable combat events and visibility changes remain eligible.
 pub fn set_crowd_motion_pacing(&mut self, enabled: bool) {
  self.net.configure_crowd_motion_pacing(enabled);
 }
 /// Retain crowd pacing but allow independent A/B checks of opponent updates.
 pub fn set_combat_motion_priority(&mut self, enabled: bool) {
  self.motion_priority=enabled;
  self.net.configure_combat_motion(enabled && self.motion_headroom);
 }
 pub(crate) fn set_motion_quality(&mut self, quality:crate::MotionQuality) {
  if self.motion_quality != quality {
   self.motion_quality=quality;
   self.net.set_crowd_bandwidth_pressure(quality==crate::MotionQuality::Economy && !self.motion_headroom);
   self.net.configure_motion_bandwidth_v2(self.motion_config.0, self.effective_lod());
  }
 }
 pub(crate) fn set_motion_headroom(&mut self, allowed:bool) {
  self.motion_headroom=allowed;
  self.net.set_crowd_bandwidth_pressure(self.motion_quality==crate::MotionQuality::Economy && !allowed);
  self.net.configure_combat_motion(self.motion_priority && allowed);
 }
 pub(crate) fn motion_delayed(&self,id:ConnectionId,now:u64)->bool{self.net.motion_delayed(id,now)}
 pub(crate) fn set_coordinate_stride(&mut self, ticks:u8) {
  self.link_busy=ticks>1;
  self.coordinate_stride=ticks.max(1);
  self.net.set_coordinate_stride(self.coordinate_stride.max(self.private_stride));
 }
 // Keep a short-lived private queue separate from the host pressure latch.
 // This does not disable early owner replies or change combat sampling.
 pub(crate) fn set_private_stride(&mut self,ticks:u8) {
  self.private_stride=ticks.max(1);
  self.net.set_coordinate_stride(self.coordinate_stride.max(self.private_stride));
 }
 /// None enables crowd presentation in combat under pressure or with a visible sampled boss.
 /// The density threshold always applies to reduced motion detail.
 pub fn set_crowd_mode(&mut self, enabled:Option<bool>) {self.crowd=enabled;}
 /// Disable for clients requiring every ordinary bystander hit and start.
 /// Explicit boss damage settings remain independent.
 pub fn set_observer_sampling(&mut self, enabled:bool) {self.sample_observers=enabled;}
 /// Reuse identical public combat views without changing per-player priorities.
 pub fn set_shared_views(&mut self, enabled:bool) {self.share_views=enabled;}
 pub(crate) fn priorities(&mut self,id:ConnectionId,target:Option<infinite_core::EntityId>,pins:&[infinite_core::EntityId],protect_owner:bool) {
  if let Some(s)=self.slot_mut(id) {
   s.protect_owner=protect_owner;
   s.target=target;
   s.priorities.clear();
   s.full_detail=pins.len()>16;
   if !s.full_detail {
    s.priorities.extend(target);
    s.priorities.extend_from_slice(pins);
   }
  }
 }
 pub(crate) fn full_combat_tour(&self)->bool {
  self.crowd==Some(true) || self.pressure_combat || (self.recent_combat>0 && !self.raid.is_empty())
 }
 pub(crate) fn set_tick_pressure(&mut self, pressured:bool) {
  if self.under_pressure != pressured {
   self.under_pressure = pressured;
   self.net.configure_motion_bandwidth_v2(self.motion_config.0, self.effective_lod());
  }
 }
 pub fn configure_motion_window(&mut self,packets:usize){self.net.configure_motion_window(packets);}
 pub fn set_near_radius(&mut self,id:ConnectionId,radius:u32){let _=self.net.set_motion_near_radius(id,radius);}
 /// On disable, flush accepted frames and let subsequent polls retry full queues.
 pub fn set_worker_coalesce(&mut self, enabled: bool) {
  if self.worker_coalesce && !enabled { self.flush_coalesced(); }
  self.worker_coalesce = enabled;
 }
 pub fn worker_coalesce(&self)->bool{self.worker_coalesce}
 #[inline]
 pub fn can_stage(&mut self,id:ConnectionId)->bool{
  self.slot_mut(id).is_some_and(|s|s.writer.can_stage())
 }
 #[inline]
 pub(crate) fn set_packed_records(&mut self,id:ConnectionId,enabled:RecordPacking){
  if let Some(slot)=self.slot_mut(id){slot.writer.packed_records=enabled;}
 }
 pub fn set_map_pending(&mut self,id:ConnectionId,pending:bool){
  if let Some(slot)=self.slot_mut(id){slot.writer.map_pending=pending;}
 }
 pub fn stage_frame(&mut self, id: ConnectionId, frame: Vec<u8>) -> bool {
  self.queue_frame(id, frame.into(), true)
 }
 pub(crate) fn send_frame<'a>(&mut self, id: ConnectionId, frame: impl Into<Cow<'a, [u8]>>) -> bool {
  self.queue_frame(id, frame.into(), self.worker_coalesce)
 }
 fn queue_frame(&mut self, id: ConnectionId, frame: Cow<'_, [u8]>, coalesce: bool) -> bool {
  let Some(slot) = self.slots.get_mut(id.index as usize).and_then(Option::as_mut) else { return false; };
  if slot.id != id { return false; }
  let writer = &mut slot.writer;
  if coalesce { return writer.stage_frame(frame, id.index, &mut self.dirty_staged); }
  if !writer.ready_for_direct() { return false; }
  let Ok(permit) = writer.tx.try_reserve() else { return false; };
  permit.send(frame.into_owned());
  true
 }
 /// Single `O(1)` slot lookup fused helper: encodes `NB01\x83` into a worker-recycled buffer and stages it.
 #[inline]
 pub fn stage_owner_compact(&mut self,id:ConnectionId,meta:Owner,inner:&[u8])->bool{
  let idx=id.index;
  let Some(slot)=self.slots.get_mut(idx as usize).and_then(Option::as_mut)else{return false;};
  if slot.id.generation!=id.generation||!slot.writer.can_fit(inner.len()+48){return false;}
  let mut buf=slot.writer.take_recycle_buf();
  if battle::owner_compact_into(meta,inner,&mut buf).is_err(){
   slot.writer.return_recycle_buf(buf);
   return false;
  }
  let _ = OVERSIZE_SINGLE_SPARE;
  slot.writer.staged.push_back(buf);
  if !slot.writer.dirty_queued{
   slot.writer.dirty_queued=true;
   self.dirty_staged.push(idx);
  }
  true
 }
 /// Try a single freshly staged owner reply before building the public view.
 /// The ordinary end-of-step flush still owns the dirty list entry. Do not
 /// consume the last slot, split older frames, or bypass a blocked stream.
 pub(crate) fn flush_attack_reply(&mut self,id:ConnectionId)->bool{
  if !self.worker_coalesce || self.under_pressure || self.link_busy || !self.motion_headroom {
   return false;
  }
  let Some(Some(slot))=self.slots.get_mut(id.index as usize) else{return false;};
  if slot.id!=id {return false;}
  // Use the last validated raid view, not an untrusted target alone. On a
  // constrained link, coalesce the owner's reply in this same turn. Do not
  // delay it to the boss sample interval or affect PvP in the same room.
  if self.motion_quality!=crate::MotionQuality::Detail && self.raid.sampled(slot.target) {
   return false;
  }
  let w=&mut slot.writer;
  let available=w.tx.capacity();
  if w.map_pending || w.faulted || w.unsent_bundle.is_some() || w.staged.len()!=1
   || available<2 || available!=w.tx.max_capacity(){
   return false;
  }
  w.flush_staged()==1
 }
 /// Flush connections with newly staged or previously blocked bundles.
 pub fn flush_coalesced(&mut self)->usize{
  let mut sent=0usize;
  self.dirty_staged.retain(|&idx|{
   let Some(slot)=self.slots[idx as usize].as_mut() else{return false;};
   let writer=&mut slot.writer;
   sent+=writer.flush_staged();
   writer.dirty_queued=!writer.tx.is_closed()&&writer.has_pending();
   writer.dirty_queued
  });
  sent
 }
 pub fn attach(&mut self,view:ViewRect,tx:mpsc::Sender<Vec<u8>>)->Result<(ConnectionId,u64),NetworkError>{
  if view.min.x>view.max.x||view.min.y>view.max.y{return Err(NetworkError::InvalidConfig);}
  self.frame.get_or_insert_with(||infinite_core::CombatFrame::new_milliseconds(NonZeroU32::new(4096).unwrap()));
  let id=self.net.connect()?;
  self.net.set_motion_view(id,view)?;
  let stream=self.net.status(id)?.stream;
  let idx=id.index as usize;
  if idx>=self.slots.len(){self.slots.resize_with(idx+1,||None);}
  self.slots[idx]=Some(BattleWriterSlot{id,writer:Writer::new(tx,self.worker_coalesce),view,owner:None,target:None,priorities:Vec::new(),full_detail:false,protect_owner:false});
  if !self.active_indices.contains(&id.index){self.active_indices.push(id.index);}
  Ok((id,stream))
 }
 pub fn attach_owner(&mut self,view:ViewRect,owner:infinite_core::EntityId,tx:mpsc::Sender<Vec<u8>>)->Result<(ConnectionId,u64),NetworkError>{
  let (id,stream)=self.attach(view,tx)?;
  self.net.set_component_view(id,Some(owner),view)?;
  if let Some(s)=self.slot_mut(id){s.owner=Some(owner);}
  self.components.get_or_insert_with(||infinite_core::ComponentFrame::new(NonZeroU32::new(4096).unwrap()));
  Ok((id,stream))
 }
 pub fn set_motion_datagram_mode(&mut self,id:ConnectionId,enabled:bool)->Result<(),NetworkError>{
  self.net.set_motion_datagram_mode(id,enabled)
 }
 /// Host explicitly owns undelivered events after removal. A fresh stream must
 /// recover from current state rather than pretending these events were ACKed.
 pub fn remove(&mut self,id:ConnectionId)->Result<infinite_core::RetainedCombatSender,NetworkError>{
  let retained=self.net.remove(id)?;
  if self.slot_mut(id).is_some_and(|slot|slot.writer.dirty_queued){
   self.dirty_staged.retain(|&idx|idx!=id.index);
  }
  if let Some(slot)=self.slots.get_mut(id.index as usize){*slot=None;}
  if let Some(pos)=self.active_indices.iter().position(|&x|x==id.index){self.active_indices.swap_remove(pos);}
  Ok(retained)
 }
 pub fn view(&mut self,id:ConnectionId,view:ViewRect)->Result<(),NetworkError>{
  let owner=self.slot_mut(id).ok_or(NetworkError::InvalidConnection)?.owner;
  self.net.set_motion_view(id,view)?;
  if let Some(owner)=owner{self.net.set_component_view(id,Some(owner),view)?;}
  self.slot_mut(id).ok_or(NetworkError::InvalidConnection)?.view=view;
  Ok(())
 }
 pub fn acknowledge(&mut self,id:ConnectionId,ack:&[u8])->Result<(),NetworkError>{self.net.acknowledge(id,ack).map(|_|())}
 /// Drop reconstructible snapshots only after the final peer has retired.
 /// Preserve connection generations, stream numbering and transport settings.
 pub(crate) fn release_idle_frames(&mut self) {
  if !self.active_indices.is_empty() { return; }
  self.frame = None;
  self.components = None;
  self.fanout = (0, 0);
  self.recent_combat=0;
  self.pressure_combat=false;
  self.notices = Vec::new();
  self.faults = Vec::new();
  self.dirty_staged = Vec::new();
  self.active_indices = Vec::new();
 }
 pub(crate) fn fanout(&self)->(usize,usize){self.fanout}
 pub fn capture(&mut self,battle:&mut infinite_runtime::BattleRuntime)->Result<(),NetworkError>{
  self.capture_battle(battle,&[])
 }
 pub(crate) fn capture_battle(&mut self,battle:&mut infinite_runtime::BattleRuntime,
    rates:&[(infinite_core::EntityId,BossDamageRate)])->Result<(),NetworkError>{
  self.fanout=(0,0);
  let combat_frame=self.frame.get_or_insert_with(||infinite_core::CombatFrame::new_milliseconds(NonZeroU32::new(4096).unwrap()));
  combat_frame.set_shared_views(self.share_views && self.active_indices.len() >= 8);
  battle.capture_combat(combat_frame).map_err(infinite_core::CombatSyncError::from)?;self.faults.clear();
  // Avoid adding a second cadence during movement-only bursts and
  // re-entry. Hold the mode across short gaps between attack cycles.
  self.recent_combat=if battle.timeline().iter().any(|event| matches!(event.kind,
    infinite_core::CombatFeedbackKind::WindupStarted{..} | infinite_core::CombatFeedbackKind::Hit{..}
    | infinite_core::CombatFeedbackKind::ReflectedHit{..})) {
   20
  } else {self.recent_combat.saturating_sub(1)};
  // Keep the pressure latch through brief dips. A sustained detail upgrade
  // may release it during the fight. Explicit crowd and raid settings still win.
  self.pressure_combat=self.recent_combat>0 &&
   (self.under_pressure || self.link_busy || self.motion_quality==crate::MotionQuality::Economy
    || (self.pressure_combat && self.motion_quality!=crate::MotionQuality::Detail));
  let busy=self.pressure_combat;
  let explicit=self.raid.advance(battle,rates).len();
  if self.sample_observers && self.crowd!=Some(false) && self.active_indices.len()>=48 {
   self.focus.collect(battle,&mut self.raid.samples);
  }
  if let Some(frame)=&mut self.components{battle.publish_components().map_err(|_|NetworkError::InvalidConfig)?;frame.capture_components_only(battle.movement().world())?;}
  for &idx in &self.active_indices{
   if let Some(s)=self.slots[idx as usize].as_ref(){
    let samples=if s.full_detail { &self.raid.samples[..explicit] } else { &self.raid.samples[..] };
    let protect=s.protect_owner && self.crowd!=Some(false);
    let crowd=self.crowd.unwrap_or_else(||protect || self.recent_combat>0 && (busy ||
     samples.iter().any(|&(id,_)|battle.movement().world().position(id).is_ok_and(|p|s.view.contains(p)))));
    let pins=(self.sample_observers && !s.full_detail).then_some(s.priorities.as_slice());
    match self.net.observe_targeted_with_pressure(s.id,combat_frame,s.view,s.owner,samples,crowd,pins,s.target,protect){
     Ok((visible,events))=>{
      self.fanout.0=self.fanout.0.saturating_add(visible);
      self.fanout.1=self.fanout.1.saturating_add(events);
     }
     Err(error)=>self.faults.push((s.id,error)),
    }
   }
  }
  Ok(())
 }
 /// Remove/recover faulted connections before the next capture. Their error
 /// cannot be treated as success or force other connections to stop simulating.
 pub fn faults(&self)->&[(ConnectionId,NetworkError)]{&self.faults}
 /// Payload capacity only. Complete socket-channel packets and owner-state
 /// delta histories are separate; call off the per-packet encoding path.
 pub fn retained_payload_capacity_bytes(&self)->usize{
  self.components.as_ref().map_or(0,|f|f.retained_payload_capacity_bytes())
   +self.net.component_retained_payload_capacity_bytes()
   +self.frame.as_ref().map_or(0,|f|f.retained_payload_capacity_bytes())
   +self.net.combat_retained_payload_capacity_bytes()
   +self.net.motion_retained_payload_capacity_bytes()
   +self.active_indices.iter().filter_map(|&i|self.slots[i as usize].as_ref()).map(|s|s.writer.retained_capacity()).sum::<usize>()
 }
 pub fn poll(&mut self,now_ms:u64,budget:&mut NetworkBudget)->Result<NetworkReport,NetworkError>{
  self.poll_inner(now_ms,budget,false)
 }
 pub(crate) fn continue_ordered_frames(&mut self,now_ms:u64,budget:&mut NetworkBudget)->Result<NetworkReport,NetworkError>{
  self.poll_inner(now_ms,budget,true)
 }
 fn poll_inner(&mut self,now_ms:u64,budget:&mut NetworkBudget,finish_only:bool)->Result<NetworkReport,NetworkError>{
  let coalesce = self.worker_coalesce;
  if !coalesce && !self.dirty_staged.is_empty() { self.flush_coalesced(); }
  let combat_frame=self.frame.get_or_insert_with(||infinite_core::CombatFrame::new_milliseconds(NonZeroU32::new(4096).unwrap()));
  let slots=&mut self.slots;
  let dirty=&mut self.dirty_staged;
  let write=|id:ConnectionId,part:&[u8]|{
   let Some(s)=slots.get_mut(id.index as usize).and_then(Option::as_mut)else{return WriteProgress::Disconnected;};
   if s.id.generation!=id.generation{return WriteProgress::Disconnected;}
   if s.writer.map_pending{return WriteProgress::WouldBlock;}
   s.writer.write(part,id.index,dirty,coalesce)
  };
  if finish_only {
   self.net.continue_ordered_frames(now_ms,budget,&mut self.notices,write)
  }else if let Some(frame)=&self.components{
   self.net.poll_with_shared_spatial_components(now_ms,combat_frame.motion_frame(),frame,budget,&mut self.notices,write)
  }else{
   self.net.poll_with_motion(now_ms,combat_frame.motion_frame(),budget,&mut self.notices,write)
  }
 }
 pub fn notices(&self)->&[NetworkNotice]{&self.notices}
}

struct MotionWriterSlot {
 id: ConnectionId,
 writer: Writer,
}

pub struct Visibility{
 frame:SpatialFrame,net:CombatConnections,
 slots:Vec<Option<MotionWriterSlot>>,active_indices:Vec<u32>,dirty_unused:Vec<u32>,
 notices:Vec<NetworkNotice>,
}
impl Visibility{
 pub fn new(first_stream:u64,connections:usize)->Result<Self,NetworkError>{
  let net=CombatConnections::new(first_stream,NetworkConfig{connections,quantum_bytes:16384,..NetworkConfig::default()})?;
  let mut slots=Vec::with_capacity(connections);
  slots.resize_with(connections,||None);
  Ok(Self{frame:SpatialFrame::new(NonZeroU32::new(4096).unwrap()),net,slots,active_indices:Vec::with_capacity(connections),dirty_unused:Vec::new(),notices:Vec::new()})
 }
 pub fn configure_bandwidth_v2(&mut self,compact_v3:bool,lod:Option<infinite_core::MotionLodPolicy>){self.net.configure_motion_bandwidth_v2(compact_v3,lod);}
 pub fn configure_motion_window(&mut self,packets:usize){self.net.configure_motion_window(packets);}
 pub fn attach(&mut self,view:ViewRect,tx:mpsc::Sender<Vec<u8>>)->Result<(ConnectionId,u64),NetworkError>{
  let id=self.net.connect()?;self.net.set_motion_view(id,view)?;let stream=self.net.status(id)?.stream;
  let idx=id.index as usize;
  if idx>=self.slots.len(){self.slots.resize_with(idx+1,||None);}
  self.slots[idx]=Some(MotionWriterSlot{id,writer:Writer::new(tx,false)});
  if !self.active_indices.contains(&id.index){self.active_indices.push(id.index);}
  Ok((id,stream))
 }
 pub fn remove(&mut self,id:ConnectionId)->Result<(),NetworkError>{
  self.net.remove(id)?;
  if let Some(slot)=self.slots.get_mut(id.index as usize){*slot=None;}
  if let Some(pos)=self.active_indices.iter().position(|&x|x==id.index){self.active_indices.swap_remove(pos);}
  Ok(())
 }
 pub fn view(&mut self,id:ConnectionId,view:ViewRect)->Result<(),NetworkError>{self.net.set_motion_view(id,view)}
 pub fn acknowledge(&mut self,id:ConnectionId,ack:&[u8])->Result<(),NetworkError>{self.net.acknowledge(id,ack).map(|_|())}
 pub fn capture(&mut self,world:&World)->Result<(),infinite_core::SyncError>{self.frame.capture_adaptive(world)}
 pub fn poll(&mut self,now_ms:u64,budget:&mut NetworkBudget)->Result<NetworkReport,NetworkError>{
  let slots=&mut self.slots;
  let dirty=&mut self.dirty_unused;
  self.net.poll_with_motion(now_ms,&self.frame,budget,&mut self.notices,|id,part|{
   let Some(s)=slots.get_mut(id.index as usize).and_then(Option::as_mut)else{return WriteProgress::Disconnected;};
   if s.id.generation!=id.generation{return WriteProgress::Disconnected;}
   s.writer.write(part,id.index,dirty,false)
  })
 }
 pub fn notices(&self)->&[NetworkNotice]{&self.notices}
 /// Spatial and sender cache capacity plus in-progress writer buffers. Queued
 /// complete packets, receiver replicas and allocator overhead are separate.
 pub fn retained_payload_capacity_bytes(&self)->usize{
  self.frame.retained_payload_capacity_bytes()
   +self.net.motion_retained_payload_capacity_bytes()
   +self.active_indices.iter().filter_map(|&i|self.slots[i as usize].as_ref()).map(|s|s.writer.retained_capacity()).sum::<usize>()
 }
}

#[cfg(test)]
mod split_tests {
 use super::*;
 use infinite_protocol::bundle::{BundleError, visit_coalesced_subframes};

 #[test]
 fn priority_flush_respects_backlog_and_keeps_the_slot_registered() {
  let mut v=BattleVisibility::new(1,2).unwrap();
  v.set_worker_coalesce(true);
  let (tx,mut rx)=mpsc::channel(3);
  let rect=ViewRect{min:Default::default(),max:Default::default()};
  let (id,_)=v.attach(rect,tx.clone()).unwrap();
  tx.try_send(vec![0]).unwrap();
  assert!(v.stage_frame(id,vec![1]));
  assert!(!v.flush_attack_reply(id));
  assert_eq!(rx.try_recv().unwrap(),[0]);
  v.set_motion_headroom(false);
  assert!(!v.flush_attack_reply(id));
  v.set_motion_headroom(true);
  v.set_coordinate_stride(2);
  assert!(!v.flush_attack_reply(id));
  v.set_private_stride(4);
  assert!(!v.flush_attack_reply(id)); // Private pressure never loosens a host limit.
  v.set_coordinate_stride(1);
  assert_eq!(v.private_stride,4);
  assert!(!v.link_busy); // Private pressure alone still permits immediate attack ACKs.
  v.set_map_pending(id,true);
  assert!(!v.flush_attack_reply(id));
  v.set_map_pending(id,false);
  assert!(v.flush_attack_reply(id));
  assert_eq!(rx.try_recv().unwrap(),[1]);
  assert!(v.stage_frame(id,vec![2]));
  assert!(v.stage_frame(id,vec![3]));
  assert!(!v.flush_attack_reply(id));
  assert_eq!(v.dirty_staged.len(),1);
  assert_eq!(v.flush_coalesced(),1);
  let mut seen=Vec::new();
  visit_coalesced_subframes::<BundleError,_>(&rx.try_recv().unwrap(),|s|{
   seen.extend_from_slice(s);
   Ok(())
  }).unwrap();
  assert_eq!(seen,[2,3]);
  assert!(v.dirty_staged.is_empty());
  assert!(rx.try_recv().is_err());
 }

 #[test]
 fn priority_never_takes_the_last_channel_slot() {
  let mut v=BattleVisibility::new(1,2).unwrap();
  v.set_worker_coalesce(true);
  let (tx,mut rx)=mpsc::channel(1);
  let (id,_)=v.attach(ViewRect{min:Default::default(),max:Default::default()},tx).unwrap();
  assert!(v.stage_frame(id,vec![1]));
  assert!(!v.flush_attack_reply(id));
  assert_eq!(v.flush_coalesced(),1);
  assert_eq!(rx.try_recv().unwrap(),[1]);
 }

 #[test]
 fn adaptive_quality_changes_encoded_outer_traffic_without_thinning_inner_motion() {
  use crate::{EgressReplay, MotionQuality::*};
  use infinite_core::{GridPosition, MovementStatus, Replica, SpatialFrame, SyncSender, ViewRect, World};
  let pos = |x| GridPosition { x, y: 1000 };
  let view = ViewRect { min: pos(0), max: pos(50_000) };
  let mut visibility = BattleVisibility::new(1, 4).unwrap();
  visibility.configure_bandwidth_v2(true, Some(Default::default()));
  let mut world = World::default();
  let mut ids = Vec::new();
  for x in std::iter::once(25_000).chain(4000..4064) {
   let id = world.spawn(pos(x)).unwrap();
   world.set_directional_position(id, pos(x), MovementStatus::Moving).unwrap();
   ids.push(id);
  }
  let mut frame = SpatialFrame::new(std::num::NonZeroU32::new(2048).unwrap());
  let mut sender = SyncSender::new_compact_v3(12, visibility.effective_lod());
  let mut replica = Replica::new_windowed(12);
  frame.capture(&world).unwrap();
  let packet = sender.prepare(&frame, view).unwrap().unwrap();
  let ack = replica.apply(packet).unwrap().acknowledgement();
  sender.acknowledge_packet(&ack).unwrap();
  let mut sizes = Vec::new();
  for (kbps, players, mode, expected) in [(4400, 50, Detail, 40), (1800, 100, Economy, 10), (4400, 100, Balanced, 20)] {
   let mut meter = EgressReplay::new(kbps);
   for w in 1..=4 { meter.sample_motion(w*500, w*62_500, players, 0); }
   assert_eq!(meter.motion_quality(), mode);
   visibility.set_motion_quality(meter.motion_quality());
   sender.configure_bandwidth_v2(true, visibility.effective_lod());
   let (mut bytes, mut outer_updates) = (0, 0);
   let mut last = replica.states()[1].position;
   for tick in 1..=80 {
    world.advance_tick().unwrap();
    for &id in &ids {
     let x = world.position(id).unwrap().x;
     world.set_directional_position(id, pos(x+1), MovementStatus::Moving).unwrap();
    }
    frame.capture(&world).unwrap();
    let packet = sender.prepare(&frame, view).unwrap().unwrap();
    bytes += packet.len();
    let ack = replica.apply(packet).unwrap().acknowledgement();
    sender.acknowledge_packet(&ack).unwrap();
    assert_eq!(replica.states()[0].position, world.position(ids[0]).unwrap());
    let next = replica.states()[1].position;
    if next != last {
     assert_eq!(tick % (80 / expected), 0);
     outer_updates += 1;
     last = next;
    }
   }
   assert_eq!(outer_updates, expected);
   assert_eq!(last, world.position(ids[1]).unwrap());
   eprintln!("quality={mode:?} bytes={bytes} inner=80 outer={outer_updates}");
   sizes.push(bytes);
  }
  assert!(sizes[1] < sizes[2] && sizes[2] < sizes[0]);
 }

 #[test]
 fn pressure_only_decimates_optional_outer_motion_and_restores_custom_lod() {
  let mut visibility = BattleVisibility::new(1, 4).unwrap();
  let custom = infinite_core::MotionLodPolicy { outer_stride_ticks: 6, ..Default::default() };
  visibility.configure_bandwidth_v2(true, Some(custom));
  visibility.set_motion_quality(crate::MotionQuality::Detail);
  assert_eq!(visibility.effective_lod(), Some(custom));
  visibility.set_tick_pressure(true);
  visibility.set_tick_pressure(true);
  assert_eq!(visibility.effective_lod(), Some(infinite_core::MotionLodPolicy {
   outer_stride_ticks: 12, ..custom
  }));
  visibility.set_tick_pressure(false);
  assert_eq!(visibility.effective_lod(), Some(custom));
  visibility.configure_bandwidth_v2(true, None);
  visibility.set_tick_pressure(true);
  assert_eq!(visibility.effective_lod(), None);
 }

 #[test]
 fn oversize_multi_frame_staging_splits_into_multiple_bundles_without_dropping_frames() {
  let (tx, mut rx) = mpsc::channel(8);
  let mut w = Writer::new(tx, true);
  let mut dirty = Vec::new();
  let mut f1 = vec![0x11u8; 150 * 1024];
  f1[..4].copy_from_slice(b"NA01");
  let mut f2 = vec![0x22u8; 150 * 1024];
  f2[..4].copy_from_slice(b"NA01");
  let mut f3 = vec![0x33u8; 150 * 1024];
  f3[..4].copy_from_slice(b"NA01");

  assert!(w.stage_frame(Cow::Borrowed(&f1), 0, &mut dirty));
  assert!(w.stage_frame(Cow::Borrowed(&f2), 0, &mut dirty));
  assert!(w.stage_frame(Cow::Borrowed(&f3), 0, &mut dirty));
  w.flush_staged();

  let mut received = Vec::new();
  while let Ok(pkt) = rx.try_recv() {
   assert!(pkt.len() <= MAX_BUNDLE_TOTAL_BYTES);
   visit_coalesced_subframes::<BundleError, _>(&pkt, |sub| {
    received.push(sub.to_vec());
    Ok(())
   })
   .unwrap();
  }
  assert_eq!(received.len(), 3, "all 3 frames (~450 KiB total) must arrive without silent drop");
  assert_eq!(received[0], f1);
  assert_eq!(received[1], f2);
  assert_eq!(received[2], f3);
 }
}
