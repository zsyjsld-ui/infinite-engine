//! Latest-state movement channel. Frames share the combat connection writer,
//! but a partially written frame always retains exclusive ownership.
use std::collections::VecDeque;
use crate::{AckDisposition,CombatSyncError,NetworkError,NetworkConfig,NetworkBudget,NetworkReport,NetworkNoticeKind,SpatialFrame,SyncSender,SyncError,Tick,ViewRect,WriteProgress};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct MotionConnectionStatus {pub pending_bytes:usize,pub written_bytes:usize,pub waiting_ack:bool,pub last_prepared_tick:Option<Tick>}

// Leave room for a normal WAN round trip plus the host's input tick.
const DATAGRAM_DELAY_MS: u64 = 250;

#[derive(Clone,Copy,Debug)]
struct MotionFlight {
 sequence:u64,
 ever_sent:bool,
 resend:bool,
 first_sent:Option<u64>,
 last_sent:Option<u64>,
}

pub(crate) struct MotionPeer {
 pub(crate) ordered:bool,pub(crate) datagram_feedback:bool,last_probe:Option<u64>,
 pub(crate) sender:SyncSender,pub(crate) view:ViewRect,view_dirty:bool,
 offset:usize,sent:bool,first:Option<u64>,last:Option<u64>,blocked:Option<u64>,
 confirmed:u64,deferred:Option<[u8;20]>,prepared:Option<Tick>,
 flights:VecDeque<MotionFlight>,writing_seq:Option<u64>,highest_sent:u64,deferred_seq:Option<u64>,
}
impl MotionPeer {
 pub(crate) fn new_configured(stream:u64,view:ViewRect,compact_v3:bool,lod:Option<crate::MotionLodPolicy>,window_packets:usize)->Self{
  let mut sender=SyncSender::new(stream);sender.configure_bandwidth_v2(compact_v3,lod);sender.set_window_capacity(window_packets);
  Self{ordered:false,datagram_feedback:false,last_probe:None,sender,view,view_dirty:true,offset:0,sent:false,first:None,last:None,blocked:None,confirmed:0,deferred:None,prepared:None,
   flights:VecDeque::new(),writing_seq:None,highest_sent:0,deferred_seq:None}
 }
 pub(crate) fn configure_bandwidth_v2(&mut self,compact_v3:bool,lod:Option<crate::MotionLodPolicy>){self.sender.configure_bandwidth_v2(compact_v3,lod);}
 pub(crate) fn configure_window(&mut self,window_packets:usize){
  if self.flights.is_empty()&&self.sender.pending_packet().is_none(){
   self.sender.set_window_capacity(window_packets);
  }
 }
 pub(crate) fn set_datagram_mode(&mut self,enabled:bool)->Result<(),NetworkError>{
  self.sender.set_datagram_mode(enabled);
  if self.sender.is_datagram_mode()!=enabled{return Err(NetworkError::InvalidConfig);}
  Ok(())
 }
 pub(crate) fn set_view(&mut self,view:ViewRect){self.view_dirty|=self.view!=view;self.view=view;}
 fn pipelined(&self)->bool{self.sender.is_datagram_mode()||self.sender.window_capacity()>1}
 fn total(&self)->usize{self.sender.pending_packet().map_or(0,|p|p.len()+4)}
 pub(crate) fn partial(&self)->bool{
  if self.pipelined(){
   if let Some(seq)=self.writing_seq{
    let total=self.sender.in_flight_packet(seq).map_or(0,|p|p.len()+4);
    self.offset>0&&self.offset<total
   }else{false}
  }else{
   self.offset>0&&self.offset<self.total()
  }
 }
 pub(crate) fn status(&self)->MotionConnectionStatus{
  if self.pipelined(){
   let pending_bytes=self.flights.iter().filter_map(|f|self.sender.in_flight_packet(f.sequence)).map(|p|p.len()+4).sum();
   let waiting_ack=self.flights.iter().any(|f|f.ever_sent);
   MotionConnectionStatus{pending_bytes,written_bytes:self.offset,waiting_ack,last_prepared_tick:self.prepared}
  }else{
   MotionConnectionStatus{pending_bytes:self.total(),written_bytes:self.offset,waiting_ack:self.sent,last_prepared_tick:self.prepared}
  }
 }
 pub(crate) fn delayed(&self,now:u64,c:NetworkConfig)->bool{
  if self.sender.is_datagram_mode(){
   return self.datagram_feedback && self.sender.datagram_age_ms(now)>=c.retry_ms.max(DATAGRAM_DELAY_MS);
  }
  self.ordered && self.flights.front().and_then(|f|f.first_sent).is_some_and(|t|now.saturating_sub(t)>=c.retry_ms)
 }
 fn retry_index(&self,now:u64,c:NetworkConfig)->Option<usize>{
  if self.ordered && !self.sender.is_datagram_mode(){
   // A single duplicate elicits a cumulative ACK. Replaying the entire
   // window on a reliable stream would amplify the queue that delayed it.
   let interval=c.ordered_retry_ms();
   let last=self.flights.front()?.last_sent?;
   let since=self.last_probe.map_or(last,|probe|probe.max(last));
   return (now.saturating_sub(since)>=interval).then_some(0);
  }
  self.flights.iter().position(|f| f.last_sent.is_some_and(|sent| {
   let mut interval = c.retry_interval(f.first_sent, f.last_sent);
   if self.datagram_feedback && self.sender.is_datagram_mode() {
    if self.sender.in_flight_is_reset(f.sequence) {
     // Mixed transports deliver reset snapshots over the reliable stream.
     interval = c.ordered_retry_ms();
    } else if self.delayed(now, c) || self.sender.pacing_datagrams() {
     // A paced crowd snapshot can replace this delta. Retrying on the
     // normal timer between slots would refill the queue with stale state.
     let floor = c.retry_ms.saturating_mul(3).min(c.ordered_retry_ms());
     interval = interval.max(floor);
    }
   }
   now.saturating_sub(sent) >= interval
  }))
 }
 pub(crate) fn ready(&self,frame:Option<&SpatialFrame>,now:u64,c:NetworkConfig)->bool{
  if self.pipelined(){
   if self.writing_seq.is_some(){return true;}
   if self.flights.iter().any(|f|!f.ever_sent||f.resend)||self.retry_index(now,c).is_some(){return true;}
   return !self.sender.window_full()&&frame.is_some_and(|f|f.tick().is_some_and(|tick|self.view_dirty||self.prepared.is_none_or(|old|tick!=old)));
  }
  if self.sender.pending_packet().is_some(){return self.offset<self.total()||self.last.is_none_or(|t|now.saturating_sub(t)>=c.retry_interval(self.first,self.last));}
  frame.is_some_and(|f|f.tick().is_some_and(|tick|self.view_dirty||self.prepared.is_none_or(|old|tick!=old)))
 }
 fn reset_write(&mut self){self.offset=0;self.sent=false;self.first=None;self.last=None;self.blocked=None;self.deferred=None;}
 fn commit(&mut self,ack:&[u8;20]){self.sender.acknowledge_packet(ack).expect("validated motion ACK");self.confirmed=u64::from_le_bytes(ack[12..].try_into().unwrap());self.reset_write();}
 fn commit_window(&mut self,stream:u64,sequence:u64){
  self.sender.acknowledge(stream,sequence).expect("validated windowed motion ACK");
  while self.flights.front().is_some_and(|f|f.sequence<=sequence){self.flights.pop_front();}
  self.confirmed=sequence;
 }
 pub(crate) fn acknowledge(&mut self,bytes:&[u8])->Result<AckDisposition,NetworkError>{
  let(stream,sequence)=crate::sync_wire::decode_ack(bytes).map_err(CombatSyncError::from)?;
  if self.pipelined(){
   if stream!=self.sender.stream(){return Err(CombatSyncError::from(SyncError::WrongStream).into());}
   if sequence!=0&&sequence<=self.confirmed{return Ok(AckDisposition::Duplicate);}
   if sequence==0||sequence>self.highest_sent{return Err(CombatSyncError::from(SyncError::OutOfOrder).into());}
   if self.writing_seq.is_some_and(|s|s<=sequence)&&self.offset>0{
    self.deferred_seq=Some(self.deferred_seq.map_or(sequence,|old|old.max(sequence)));
    return Ok(AckDisposition::DeferredUntilFrameEnd);
   }
   if self.writing_seq.is_some_and(|s|s<=sequence){self.writing_seq=None;self.offset=0;}
   self.commit_window(stream,sequence);
   return Ok(AckDisposition::Committed);
  }
  let expected=self.sender.pending_header().map(|h|h.stream);
  // The outer peer authenticates stream even when no packet is pending.
  if expected.is_some_and(|s|s!=stream){return Err(CombatSyncError::from(SyncError::WrongStream).into());}
  if sequence!=0&&sequence==self.confirmed{return Ok(AckDisposition::Duplicate);}
  if !self.sent||self.sender.pending_header().is_none_or(|h|h.sequence!=sequence){return Err(CombatSyncError::from(SyncError::OutOfOrder).into());}
  let ack=bytes.try_into().unwrap();if self.partial(){self.deferred=Some(ack);Ok(AckDisposition::DeferredUntilFrameEnd)}else{self.commit(&ack);Ok(AckDisposition::Committed)}
 }
 pub(crate) fn detach(&mut self){
  self.offset=0;self.blocked=None;
  if self.pipelined(){
   self.writing_seq=None;
   if let Some(seq)=self.deferred_seq.take(){self.commit_window(self.sender.stream(),seq);}
   for f in &mut self.flights{f.resend=f.ever_sent;}
   return;
  }
  if let Some(ack)=self.deferred{self.commit(&ack);}
 }
 pub(crate) fn resume(&mut self){
  self.last_probe=None;
  self.sender.resume_datagram_clock();
  self.offset=0;self.first=None;self.last=None;self.blocked=None;
  if self.pipelined(){
   self.writing_seq=None;
   for f in &mut self.flights{f.first_sent=None;f.last_sent=None;f.resend=f.ever_sent;}
  }
 }
 pub(crate) fn timeout(&self,now:u64,c:NetworkConfig)->Option<NetworkNoticeKind>{
  let ack_expired=if self.sender.is_datagram_mode(){
   !self.sender.is_initialized()&&self.flights.front().is_some_and(|f|f.first_sent.is_some_and(|t|now.saturating_sub(t)>=c.ack_timeout_ms))
  }else if self.pipelined(){
   self.flights.front().is_some_and(|f|f.first_sent.is_some_and(|t|now.saturating_sub(t)>=c.ack_timeout_ms))
  }else{
   self.first.is_some_and(|t|now.saturating_sub(t)>=c.ack_timeout_ms)
  };
  if ack_expired{Some(NetworkNoticeKind::AckTimeout)}else if self.blocked.is_some_and(|t|now.saturating_sub(t)>=c.blocked_timeout_ms){Some(NetworkNoticeKind::BlockedTimeout)}else{None}
 }
 pub(crate) fn poll(&mut self,frame:Option<&SpatialFrame>,now:u64,c:NetworkConfig,b:&mut NetworkBudget,r:&mut NetworkReport,mut write:impl FnMut(&[u8])->WriteProgress)->Option<NetworkNoticeKind>{
  if b.bytes==0{return None;}
  if self.pipelined(){
   if self.writing_seq.is_none()&&!self.sender.window_full(){
    if let Some(frame)=frame.filter(|f|f.tick().is_some_and(|tick|self.view_dirty||self.prepared.is_none_or(|old|tick!=old))){
     r.prepared+=1;
     let congested=self.delayed(now,c);
     match self.sender.prepare_with_pressure(frame,self.view,congested){
      Ok(Some(_))=>{
       let seq=self.sender.last_issued_sequence();
       self.prepared=frame.tick();self.view_dirty=false;
       if self.sender.is_datagram_mode(){
        self.flights.retain(|f|self.sender.in_flight_is_reset(f.sequence));
       }
       self.flights.push_back(MotionFlight{sequence:seq,ever_sent:false,resend:false,first_sent:None,last_sent:None});
      }
      Ok(None)=>{self.prepared=frame.tick();self.view_dirty=false;}
      Err(e)=>return Some(NetworkNoticeKind::MotionEncodeFailed(e)),
     }
    }
   }
   if self.writing_seq.is_none(){
    let idx=self.flights.iter().position(|f|f.resend)
     .or_else(||self.flights.iter().position(|f|!f.ever_sent))
     .or_else(||self.retry_index(now,c));
    let Some(idx)=idx else{
     if !self.flights.is_empty(){r.waiting+=1;}
     return None;
    };
    let f=&self.flights[idx];
    if f.ever_sent{r.retries+=1;}
    self.writing_seq=Some(f.sequence);
    self.offset=0;
   }
   let seq=self.writing_seq.unwrap();
   let packet=self.sender.in_flight_packet(seq).expect("selected in-flight motion packet");
   let total=packet.len()+4;
   let prefix=(packet.len()as u32).to_le_bytes();
   let part=if self.offset<4{&prefix[self.offset..]}else{&packet[self.offset-4..]};
   let part=&part[..part.len().min(c.quantum_bytes).min(b.bytes)];
   match write(part){
    WriteProgress::Written(n)if n>0&&n<=part.len()=>{
     b.bytes-=n;r.bytes+=n;r.writes+=1;self.offset+=n;self.blocked=None;
     if self.offset==total{
      r.packets+=1;
      if let Some(f)=self.flights.iter_mut().find(|f|f.sequence==seq){
       if self.ordered && f.ever_sent && !f.resend {self.last_probe=Some(now);}
       f.ever_sent=true;f.resend=false;f.first_sent.get_or_insert(now);f.last_sent=Some(now);
      }
      if self.sender.is_datagram_mode(){self.sender.mark_datagram_sent(seq,now);}
      self.highest_sent=self.highest_sent.max(seq);
      self.writing_seq=None;self.offset=0;
      if let Some(ack_seq)=self.deferred_seq.take(){self.commit_window(self.sender.stream(),ack_seq);}
     }
    }
    WriteProgress::WouldBlock|WriteProgress::Written(0)=>{r.blocked+=1;self.blocked.get_or_insert(now);}
    WriteProgress::Disconnected=>return Some(NetworkNoticeKind::Disconnected),
    _=>return Some(NetworkNoticeKind::InvalidWriter),
   }
   return None;
  }
  if self.sender.pending_packet().is_none(){let frame=frame?;r.prepared+=1;match self.sender.prepare(frame,self.view){Ok(packet)=>{self.prepared=frame.tick();self.view_dirty=false;if packet.is_none(){return None;}self.reset_write();},Err(e)=>return Some(NetworkNoticeKind::MotionEncodeFailed(e))}}
  let total=self.total();if self.offset==total{if self.last.is_some_and(|t|now.saturating_sub(t)<c.retry_interval(self.first,self.last)){r.waiting+=1;return None;}self.offset=0;r.retries+=1;}
  let packet=self.sender.pending_packet().unwrap();let prefix=(packet.len()as u32).to_le_bytes();let part=if self.offset<4{&prefix[self.offset..]}else{&packet[self.offset-4..]};let part=&part[..part.len().min(c.quantum_bytes).min(b.bytes)];
  match write(part){WriteProgress::Written(n)if n>0&&n<=part.len()=>{b.bytes-=n;r.bytes+=n;r.writes+=1;self.offset+=n;self.blocked=None;if self.offset==total{r.packets+=1;self.sent=true;self.first.get_or_insert(now);self.last=Some(now);if let Some(ack)=self.deferred{self.commit(&ack);}}},WriteProgress::WouldBlock|WriteProgress::Written(0)=>{r.blocked+=1;self.blocked.get_or_insert(now);},WriteProgress::Disconnected=>return Some(NetworkNoticeKind::Disconnected),_=>return Some(NetworkNoticeKind::InvalidWriter)}None
 }
}
