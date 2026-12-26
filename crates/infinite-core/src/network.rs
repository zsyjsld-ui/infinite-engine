//! Bounded, nonblocking multi-recipient combat transmission. No socket ownership.
use crate::{CombatFrame,CombatSyncConfig,CombatSyncError,CombatSyncSender,ViewRect};
use crate::network_window::{SendWindow,RetainedCombatSender,MAX_COMBAT_WINDOW_PACKETS};
use crate::network_motion::MotionPeer;
use crate::network_component::ComponentPeer;

pub const MAX_NETWORK_CONNECTIONS:usize=4096;
pub const MAX_NETWORK_WORK:usize=65_536;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct ConnectionId {pub index:u32,pub generation:u32}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct NetworkConfig {
    pub connections:usize,pub quantum_bytes:usize,pub retry_ms:u64,
    pub ack_timeout_ms:u64,pub blocked_timeout_ms:u64,pub combat:CombatSyncConfig,
    /// Opt-in bounded retry spacing; never extends the original ACK deadline.
    pub retry_backoff:bool,
}
impl Default for NetworkConfig {fn default()->Self{Self{connections:256,quantum_bytes:16*1024,retry_ms:200,ack_timeout_ms:5000,blocked_timeout_ms:5000,combat:CombatSyncConfig::default(),retry_backoff:false}}}
impl NetworkConfig {
    pub(crate) fn ordered_retry_ms(self) -> u64 {
        self.retry_ms.max(self.ack_timeout_ms / 4)
    }
    pub(crate) fn retry_interval(self,first:Option<u64>,last:Option<u64>)->u64{
        if !self.retry_backoff{return self.retry_ms;}
        let elapsed=first.zip(last).map_or(0,|(first,last)|last.saturating_sub(first));
        self.retry_ms.saturating_add(elapsed).min(self.retry_ms.max(self.ack_timeout_ms/4))
    }
}
/// Share this object across polls/channels in a host service interval. A visit
/// includes at most one encode and one nonblocking write; bytes count prefix too.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct NetworkBudget {pub work:usize,pub bytes:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum NetworkError {InvalidConfig,InvalidBudget,Full,InvalidConnection,TimeReversed,StreamExhausted,StillAttached,Unacknowledged,Sync(CombatSyncError),Component(crate::ComponentError)}
impl From<CombatSyncError> for NetworkError {fn from(e:CombatSyncError)->Self{Self::Sync(e)}}
impl From<crate::ComponentError> for NetworkError {fn from(e:crate::ComponentError)->Self{Self::Component(e)}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum WriteProgress {Written(usize),WouldBlock,Disconnected}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum NetworkNoticeKind {Disconnected,AckTimeout,BlockedTimeout,InvalidWriter,EncodeFailed(CombatSyncError),MotionEncodeFailed(crate::SyncError),ComponentEncodeFailed(crate::ComponentError)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct NetworkNotice {pub connection:ConnectionId,pub kind:NetworkNoticeKind}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct NetworkReport {pub visited:usize,pub prepared:usize,pub writes:usize,pub bytes:usize,pub packets:usize,pub retries:usize,pub waiting:usize,pub blocked:usize,pub detached:usize}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum AckDisposition {Committed,DeferredUntilFrameEnd,Duplicate}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ConnectionStatus {pub stream:u64,pub attached:bool,pub queued_events:usize,pub pending_bytes:usize,pub written_bytes:usize,pub waiting_ack:bool,pub blocked_since:Option<u64>,pub inflight_packets:usize}
struct Peer {
    stream:u64,sender:CombatSyncSender,attached:bool,observed:bool,dirty:bool,
    offset:usize,sent_once:bool,first_sent:Option<u64>,last_sent:Option<u64>,
    blocked_since:Option<u64>,confirmed:u64,deferred_ack:Option<[u8;20]>,
    window:Option<SendWindow>,
    motion:Option<MotionPeer>,motion_datagram:bool,prefer_motion:bool,
    components:Option<ComponentPeer>,next_channel:u8,protect_owner:bool,
}
impl Peer {
    fn total(&self)->usize{self.sender.pending_packet().map_or(0,|p|p.len()+4)}
    fn reset_write(&mut self){self.offset=0;self.sent_once=false;self.first_sent=None;self.last_sent=None;self.blocked_since=None;self.deferred_ack=None;}
    fn commit_ack(&mut self,bytes:&[u8;20]){
        self.sender.acknowledge_packet(bytes).expect("validated pending ACK");
        self.confirmed=u64::from_le_bytes(bytes[12..20].try_into().unwrap());self.reset_write();self.dirty=true;
    }
    fn detach(&mut self){
        if let Some(motion)=&mut self.motion{motion.detach();}
        if let Some(components)=&mut self.components{components.detach();}
        if let Some(window)=&mut self.window{window.detach();}
        self.attached=false;self.offset=0;self.blocked_since=None;
        // A partial retry belonged to the old transport and is discarded by
        // that transport's decoder. Its already-valid ACK can now be committed.
        if let Some(ack)=self.deferred_ack{self.commit_ack(&ack);}
    }
}
struct Slot {generation:u32,peer:Option<Peer>}
/// Streams are monotonically issued from first_stream. The host supplies a new
/// namespace after process restart and authenticates every connection/ACK.
/// observe must admit every CombatFrame in order, including during disconnect;
/// on backpressure the host retains/retries that frame or starts explicit recovery.
pub struct CombatConnections {config:NetworkConfig,ordered:bool,datagram_feedback:bool,pace_crowd:bool,conserve_crowd:bool,prioritize_motion:bool,slots:Vec<Slot>,free:Vec<u32>,cursor:usize,next_stream:Option<u64>,now:u64,len:usize,window_packets:usize,motion_window_packets:usize,milliseconds:bool,reactions:bool,controls:bool,treatments:bool,motion_v3:bool,coordinate_stride:u8,motion_lod:Option<crate::MotionLodPolicy>}
impl CombatConnections {
    pub fn new(first_stream:u64,config:NetworkConfig)->Result<Self,NetworkError>{
        if config.connections==0||config.connections>MAX_NETWORK_CONNECTIONS||config.quantum_bytes==0||config.quantum_bytes>crate::MAX_COMBAT_SYNC_PACKET_BYTES+4||config.retry_ms==0||config.ack_timeout_ms<config.retry_ms||config.blocked_timeout_ms==0{return Err(NetworkError::InvalidConfig);}
        if config.combat.pending_events==0||config.combat.pending_events>crate::MAX_PENDING_COMBAT_EVENTS||config.combat.events_per_packet==0||config.combat.events_per_packet>crate::MAX_COMBAT_EVENTS_PER_PACKET||config.combat.events_per_packet>config.combat.pending_events{return Err(NetworkError::InvalidConfig);}
        Ok(Self{config,ordered:false,datagram_feedback:false,pace_crowd:false,conserve_crowd:false,prioritize_motion:false,slots:Vec::new(),free:Vec::new(),cursor:0,next_stream:Some(first_stream),now:0,len:0,window_packets:1,motion_window_packets:1,milliseconds:false,reactions:false,controls:false,treatments:false,motion_v3:false,coordinate_stride:1,motion_lod:None})
    }
    /// Applied at the next motion poll, including connections opened after the change.
    pub fn set_coordinate_stride(&mut self, ticks: u8) {
        self.coordinate_stride = ticks.max(1);
    }
    pub fn configure_motion_bandwidth_v2(&mut self,compact_v3:bool,lod:Option<crate::MotionLodPolicy>){
        self.motion_v3=compact_v3;self.motion_lod=lod;
        for slot in &mut self.slots{if let Some(peer)=&mut slot.peer{if let Some(m)=&mut peer.motion{m.configure_bandwidth_v2(compact_v3,lod);}}}
    }
    /// Opt in for a reliable, ordered transport with cumulative motion ACKs.
    /// Delays combat and component retries to at least a quarter of the ACK
    /// deadline. Pipelined motion probes only the oldest outstanding frame.
    /// Datagram feedback is enabled independently with `configure_datagram_feedback`.
    pub fn configure_ordered_delivery(&mut self, enabled:bool) {
        self.ordered=enabled;
        for m in self.slots.iter_mut().filter_map(|slot|slot.peer.as_mut()?.motion.as_mut()) {
            m.ordered=enabled;
        }
    }
    /// Enable acknowledgement feedback for mixed transports that deliver
    /// motion resets reliably and send replaceable deltas as datagrams.
    pub fn configure_datagram_feedback(&mut self, enabled: bool) {
        self.datagram_feedback = enabled;
        for motion in self.slots.iter_mut().filter_map(|s| s.peer.as_mut()?.motion.as_mut()) {
            motion.datagram_feedback = enabled;
        }
    }
    /// Pace new public motion snapshots in dense combat. Only
    /// enable when the owner also receives an independent authority stream.
    pub fn configure_crowd_motion_pacing(&mut self, enabled: bool) {
        self.pace_crowd = enabled;
    }
    /// Align optional crowd motion and reduce unrelated health refreshes
    /// when the node cannot afford opponent updates. Explicit pins still win.
    pub fn set_crowd_bandwidth_pressure(&mut self, limited: bool) {
        self.conserve_crowd = limited;
    }
    /// Allow extra movement opportunities for opponents in paced crowd views.
    pub fn configure_combat_motion(&mut self, enabled: bool) {
        self.prioritize_motion = enabled;
    }
    pub fn configure_motion_window(&mut self,packets:usize){
        let cap=packets.clamp(1,crate::MAX_MOTION_WINDOW_PACKETS);
        self.motion_window_packets=cap;
        for slot in &mut self.slots{if let Some(peer)=&mut slot.peer{if let Some(m)=&mut peer.motion{m.configure_window(cap);}}}
    }
    pub fn set_motion_near_radius(&mut self,id:ConnectionId,radius:u32)->Result<(),NetworkError>{
        if let Some(m)=self.peer_mut(id)?.motion.as_mut(){m.sender.near_radius=Some(radius);}
        Ok(())
    }
    /// Explicit IC v6 elapsed-millisecond combat channel. Motion retains IS
    /// ticks; ACKs, fairness, retry and bounded backpressure are unchanged.
    pub fn new_milliseconds(first_stream:u64,config:NetworkConfig)->Result<Self,NetworkError>{let mut net=Self::new(first_stream,config)?;net.milliseconds=true;Ok(net)}
    pub fn new_reactions_milliseconds(first_stream:u64,config:NetworkConfig)->Result<Self,NetworkError>{let mut net=Self::new_milliseconds(first_stream,config)?;net.reactions=true;Ok(net)}
    /// IC v8 reliable controls; reconnect/reset retains the selected format.
    pub fn new_controls_milliseconds(first_stream:u64,config:NetworkConfig)->Result<Self,NetworkError>{let mut net=Self::new_reactions_milliseconds(first_stream,config)?;net.controls=true;Ok(net)}
    /// IC v9 ordered treatment, with the same bounded queues and ACK recovery.
    pub fn new_treatments_milliseconds(first_stream:u64,config:NetworkConfig)->Result<Self,NetworkError>{let mut net=Self::new_controls_milliseconds(first_stream,config)?;net.treatments=true;Ok(net)}
    fn sender(&self,stream:u64)->Result<CombatSyncSender,CombatSyncError>{
        if self.treatments{CombatSyncSender::new_treatments_milliseconds(stream,self.config.combat)}
        else if self.controls{CombatSyncSender::new_controls_milliseconds(stream,self.config.combat)}
        else if self.reactions{CombatSyncSender::new_reactions_milliseconds(stream,self.config.combat)}
        else if self.milliseconds{CombatSyncSender::new_milliseconds(stream,self.config.combat)}
        else{CombatSyncSender::new_shielded(stream,self.config.combat)}
    }
    /// Explicit IC v5 opt-in when packets > 1. Requires new_windowed replicas;
    /// new() and a one-packet window retain IC v4 behavior.
    pub fn with_window(first_stream:u64,config:NetworkConfig,packets:usize)->Result<Self,NetworkError>{if packets==0||packets>MAX_COMBAT_WINDOW_PACKETS{return Err(NetworkError::InvalidConfig);}let mut net=Self::new(first_stream,config)?;net.window_packets=packets;Ok(net)}
    pub fn len(&self)->usize{self.len}
    pub fn is_empty(&self)->bool{self.len==0}
    /// Movement-channel retained buffer/cache payload; excludes combat and IO.
    pub fn motion_retained_payload_capacity_bytes(&self)->usize{self.slots.iter().filter_map(|s|s.peer.as_ref()).filter_map(|p|p.motion.as_ref()).map(|m|m.sender.retained_payload_capacity_bytes()).sum()}
    /// Combat sender/event caches and optional send-window payload. Excludes
    /// movement, component channels, socket queues and allocator metadata.
    pub fn combat_retained_payload_capacity_bytes(&self)->usize{self.slots.iter().filter_map(|s|s.peer.as_ref()).map(|p|p.sender.retained_payload_capacity_bytes()+p.window.as_ref().map_or(0,SendWindow::capacity_bytes)).sum()}
    pub fn retained_packet_capacity_bytes(&self,id:ConnectionId)->Result<usize,NetworkError>{Ok(self.peer(id)?.window.as_ref().map_or(0,SendWindow::capacity_bytes))}
    fn peer(&self,id:ConnectionId)->Result<&Peer,NetworkError>{self.slots.get(id.index as usize).filter(|s|s.generation==id.generation).and_then(|s|s.peer.as_ref()).ok_or(NetworkError::InvalidConnection)}
    fn peer_mut(&mut self,id:ConnectionId)->Result<&mut Peer,NetworkError>{self.slots.get_mut(id.index as usize).filter(|s|s.generation==id.generation).and_then(|s|s.peer.as_mut()).ok_or(NetworkError::InvalidConnection)}
    pub fn connect(&mut self)->Result<ConnectionId,NetworkError>{
        if self.len==self.config.connections||(self.free.is_empty()&&self.slots.len()==self.config.connections){return Err(NetworkError::Full);}
        let stream=self.next_stream.ok_or(NetworkError::StreamExhausted)?;
        let sender=self.sender(stream)?;
        let index=if let Some(i)=self.free.pop(){i}else{let i=self.slots.len()as u32;self.slots.push(Slot{generation:0,peer:None});i};
        self.slots[index as usize].peer=Some(Peer{stream,sender,attached:true,observed:false,dirty:false,offset:0,sent_once:false,first_sent:None,last_sent:None,blocked_since:None,confirmed:0,deferred_ack:None,window:(self.window_packets>1).then(||SendWindow::new(self.window_packets)),motion:None,motion_datagram:false,prefer_motion:false,components:None,next_channel:0,protect_owner:false});
        self.next_stream=stream.checked_add(1);self.len+=1;Ok(ConnectionId{index,generation:self.slots[index as usize].generation})
    }
    /// Hand ownership of undelivered events to the host; never silently discard.
    pub fn remove(&mut self,id:ConnectionId)->Result<RetainedCombatSender,NetworkError>{
        self.peer(id)?;let slot=&mut self.slots[id.index as usize];let peer=slot.peer.take().unwrap();
        if let Some(generation)=slot.generation.checked_add(1){slot.generation=generation;self.free.push(id.index);}self.len-=1;Ok(RetainedCombatSender{sender:peer.sender,packets:peer.window.map_or_else(Vec::new,SendWindow::into_packets),motion:peer.motion.map(|m|m.sender),components:peer.components.map(|c|c.sender)})
    }
    pub fn status(&self,id:ConnectionId)->Result<ConnectionStatus,NetworkError>{let p=self.peer(id)?;Ok(ConnectionStatus{stream:p.stream,attached:p.attached,queued_events:p.sender.queued_events()+p.window.as_ref().map_or(0,SendWindow::events),pending_bytes:p.window.as_ref().map_or_else(||p.total(),SendWindow::bytes),written_bytes:p.window.as_ref().map_or(p.offset,SendWindow::offset),waiting_ack:p.window.as_ref().map_or(p.sent_once,SendWindow::waiting),blocked_since:p.blocked_since,inflight_packets:p.window.as_ref().map_or(usize::from(p.sender.pending_packet().is_some()),SendWindow::len)})}
    pub fn observe(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect)->Result<(),NetworkError>{
        self.observe_counts(id,frame,view).map(|_|())
    }
    /// Visible entities and newly queued events for this recipient. Neither
    /// pending retransmits nor observations rejected by backpressure count.
    pub fn observe_counts(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect)->Result<(usize,usize),NetworkError>{
        self.observe_battle(id,frame,view,None,&[],false)
    }
    pub(crate) const CROWD_THRESHOLD:usize=48;

    /// An application can sample damage to explicitly selected non-player
    /// entities. The flag on each target releases its current HP this step.
    /// Existing observe callers retain the full ordinary event stream.
    pub fn observe_battle(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect,
        owner:Option<crate::EntityId>,samples:&[(crate::EntityId,bool)],crowd:bool)->Result<(usize,usize),NetworkError>{
        self.observe_prioritized(id,frame,view,owner,samples,crowd,None)
    }
    /// Some(pins) enables per-view sampling in dense combat. IDs are
    /// additional priorities, never visibility grants. None keeps full events.
    pub fn observe_prioritized(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect,
        owner:Option<crate::EntityId>,samples:&[(crate::EntityId,bool)],crowd:bool,
        pins:Option<&[crate::EntityId]>)->Result<(usize,usize),NetworkError>{
        self.observe_targeted(id, frame, view, owner, samples, crowd, pins, None)
    }

    /// As observe_prioritized, with a separate server-selected movement target.
    /// Party pins and damage sampling never grant movement priority by themselves.
    pub fn observe_targeted(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect,
        owner:Option<crate::EntityId>,samples:&[(crate::EntityId,bool)],crowd:bool,
        pins:Option<&[crate::EntityId]>,target:Option<crate::EntityId>)->Result<(usize,usize),NetworkError>{
        self.observe_targeted_with_pressure(id,frame,view,owner,samples,crowd,pins,target,false)
    }

    /// Reduce only unissued bystander detail on this connection. The caller
    /// must provide an independent owner feed. Explicit sampling opt-outs,
    /// visible opponents, reliable events and issued baselines still apply.
    pub fn observe_targeted_with_pressure(&mut self,id:ConnectionId,frame:&CombatFrame,view:ViewRect,
        owner:Option<crate::EntityId>,samples:&[(crate::EntityId,bool)],crowd:bool,
        pins:Option<&[crate::EntityId]>,target:Option<crate::EntityId>,protect_owner:bool)->Result<(usize,usize),NetworkError>{
        let prioritize=self.prioritize_motion;
        let limited=self.conserve_crowd || (protect_owner && crowd && owner.is_some());
        let p=self.peer_mut(id)?;
        p.sender.conserve_observers=limited;
        p.sender.spread_observers=protect_owner && crowd;
        let waiting=p.observed && p.dirty && p.sender.has_unpublished_changes();
        let report=p.sender.observe_interested(frame,view,p.window.as_ref().map_or(0,SendWindow::events),
            owner,samples,pins.filter(|ids|crowd && ids.len()<=17))?;
        // Small parties attacking an explicitly sampled boss can batch
        // public feedback without sacrificing nearby motion detail.
        let dense=owner.filter(|_|crowd && p.sender.observed_entities()>=Self::CROWD_THRESHOLD);
        p.protect_owner=protect_owner && dense.is_some();
        let grouped=dense.or_else(||owner.filter(|_|crowd &&
            samples.iter().any(|&(id,_)|p.sender.in_view(id))));
        let mut focus=None;
        let mut group_buffs=false;
        p.observed=true;
        if let Some(entity)=grouped {
            let (urgent,target,changed_view)=p.sender.crowd_priority(entity,samples);
            group_buffs=!changed_view;
            focus=target;
            // An already due packet remains eligible under backpressure.
            p.observed=urgent || waiting || frame.serial()%3==0;
        } else if (!p.motion_datagram || (prioritize && !limited))
            && p.components.is_some() && p.next_channel==1
            && owner.is_some_and(|id|p.sender.personal_feedback(id)) {
            // With datagrams, promote only when the motion budget allows
            // opponent priority. Keep normal rotation on a constrained link.
            // Before crowd pacing engages, IS + IP may consume all four
            // writes. Start with personal IC, then motion. Leave a due IP
            // turn intact, and never interrupt partial writes or retries.
            p.next_channel=0;
        }
        if let Some(m)=&mut p.motion {
            m.sender.crowd_focus(dense,focus);
            m.sender.observe_opponents(dense.filter(|_| prioritize), target,
                frame.serial(), p.sender.incoming_sources(dense));
        }
        if let Some(c)=&mut p.components {
            c.sender.group_buffs=group_buffs;
            c.sender.conserve_buffs=limited && dense.is_some() && pins.is_some_and(|p|p.len()<=17);
            let hot=&mut c.sender.priorities;
            hot.clear();
            if let (Some(id),Some(extra))=(dense,pins.filter(|ids|ids.len()<=17)) {
                hot.push(id);
                hot.extend_from_slice(extra);
                p.sender.copy_priorities(hot);
            }
        }
        p.dirty=true;
        Ok((p.sender.observed_entities(),report.queued_events))
    }
    /// Enable/update the replaceable movement channel on the same transport.
    /// It uses the existing IS/IA wire format and this connection's stream ID.
    pub fn set_motion_datagram_mode(&mut self,id:ConnectionId,enabled:bool)->Result<(),NetworkError>{
        let p=self.peer_mut(id)?;
        if let Some(m)=&mut p.motion{m.set_datagram_mode(enabled)?;}
        p.motion_datagram=enabled;
        Ok(())
    }
    pub fn set_motion_view(&mut self,id:ConnectionId,view:ViewRect)->Result<(),NetworkError>{
        if view.min.x>view.max.x||view.min.y>view.max.y{return Err(CombatSyncError::from(crate::SyncError::InvalidView).into());}let v3=self.motion_v3;let lod=self.motion_lod;let mwin=self.motion_window_packets;let ordered=self.ordered;let feedback=self.datagram_feedback;let p=self.peer_mut(id)?;if let Some(m)=&mut p.motion{m.set_view(view);}else{let mut mp=MotionPeer::new_configured(p.stream,view,v3,lod,mwin);mp.ordered=ordered;mp.datagram_feedback=feedback;mp.set_datagram_mode(p.motion_datagram)?;p.motion=Some(mp);}Ok(())
    }
    /// An outstanding reliable window or opted-in datagram history is delayed.
    pub fn motion_delayed(&self,id:ConnectionId,now:u64)->bool {
        self.peer(id).ok().and_then(|p|p.motion.as_ref()).is_some_and(|m|m.delayed(now,self.config))
    }
    pub fn motion_status(&self,id:ConnectionId)->Result<Option<crate::MotionConnectionStatus>,NetworkError>{Ok(self.peer(id)?.motion.as_ref().map(MotionPeer::status))}
    /// Explicit IP/IQ v2 opt-in. The authenticated owner is immutable for this
    /// subscription; a new character needs a new connection/stream identity.
    pub fn set_component_view(&mut self,id:ConnectionId,owner:Option<crate::EntityId>,view:ViewRect)->Result<(),NetworkError>{
        if view.min.x>view.max.x||view.min.y>view.max.y{return Err(crate::ComponentError::State(crate::SyncError::InvalidView).into());}
        let p=self.peer_mut(id)?;if let Some(c)=&mut p.components{if c.owner!=owner{return Err(NetworkError::InvalidConfig);}c.set_view(view);}else{p.components=Some(ComponentPeer::new(p.stream,owner,view));}Ok(())
    }
    pub fn component_retained_payload_capacity_bytes(&self)->usize{self.slots.iter().filter_map(|s|s.peer.as_ref()).filter_map(|p|p.components.as_ref()).map(|c|c.sender.retained_payload_capacity_bytes()).sum()}
    pub fn component_status(&self,id:ConnectionId)->Result<Option<crate::ComponentConnectionStatus>,NetworkError>{Ok(self.peer(id)?.components.as_ref().map(ComponentPeer::status))}
    pub fn detach(&mut self,id:ConnectionId)->Result<(),NetworkError>{self.peer_mut(id)?.detach();Ok(())}
    /// Resume with the SAME replica/baseline. Reset the old transport's partial
    /// frame decoder first. The outstanding packet restarts from its prefix.
    pub fn resume(&mut self,id:ConnectionId)->Result<(),NetworkError>{
        let p=self.peer_mut(id)?;if p.attached{return Err(NetworkError::StillAttached);}p.attached=true;p.offset=0;p.first_sent=None;p.last_sent=None;p.blocked_since=None;if let Some(window)=&mut p.window{window.resume();}if let Some(m)=&mut p.motion{m.resume();}if let Some(c)=&mut p.components{c.resume();}Ok(())
    }
    /// New replica only after all events/packets are acknowledged. Otherwise
    /// preserve the sender via remove and use an application recovery policy.
    pub fn reset_replica(&mut self,id:ConnectionId)->Result<u64,NetworkError>{
        let p=self.peer(id)?;if p.sender.pending_packet().is_some()||p.sender.queued_events()>0||p.window.as_ref().is_some_and(|w|w.len()>0){return Err(NetworkError::Unacknowledged);}if p.attached{return Err(NetworkError::StillAttached);}
        let stream=self.next_stream.ok_or(NetworkError::StreamExhausted)?;let sender=self.sender(stream)?;
        let capacity=self.window_packets;let v3=self.motion_v3;let lod=self.motion_lod;let mwin=self.motion_window_packets;let ordered=self.ordered;let feedback=self.datagram_feedback;let p=self.peer_mut(id)?;p.sender=sender;p.stream=stream;p.confirmed=0;p.observed=false;p.dirty=false;p.reset_write();p.window=(capacity>1).then(||SendWindow::new(capacity));let dgram=p.motion_datagram;p.motion=p.motion.take().map(|m|{let mut mp=MotionPeer::new_configured(stream,m.view,v3,lod,mwin);mp.ordered=ordered;mp.datagram_feedback=feedback;mp.set_datagram_mode(dgram).expect("fresh motion stream");mp});p.prefer_motion=false;p.components=p.components.take().map(|c|ComponentPeer::new(stream,c.owner,c.view));p.next_channel=0;self.next_stream=stream.checked_add(1);Ok(stream)
    }
    pub fn acknowledge(&mut self,id:ConnectionId,bytes:&[u8])->Result<AckDisposition,NetworkError>{
        if bytes.starts_with(b"IQ"){let(_,stream,_)=crate::component_wire::decode_component_ack(bytes)?;let p=self.peer_mut(id)?;if stream!=p.stream{return Err(crate::ComponentError::State(crate::SyncError::WrongStream).into());}return p.components.as_mut().ok_or(NetworkError::InvalidConfig)?.acknowledge(bytes);}
        if bytes.starts_with(b"IA"){let(stream,_)=crate::sync_wire::decode_ack(bytes).map_err(CombatSyncError::from)?;let p=self.peer_mut(id)?;if stream!=p.stream{return Err(CombatSyncError::from(crate::SyncError::WrongStream).into());}return p.motion.as_mut().ok_or(NetworkError::InvalidConfig)?.acknowledge(bytes);}
        let(stream,sequence)=crate::combat_sync_wire::decode_ack(bytes).map_err(CombatSyncError::from)?;let p=self.peer_mut(id)?;
        if stream!=p.stream{return Err(CombatSyncError::from(crate::SyncError::WrongStream).into());}
        if let Some(window)=&mut p.window{let result=window.acknowledge(sequence)?;if result==AckDisposition::Committed{p.dirty=true;}return Ok(result);}
        if sequence==p.confirmed&&p.confirmed!=0{return Ok(AckDisposition::Duplicate);}
        if !p.sent_once||p.sender.pending_header().is_none_or(|h|h.sequence!=sequence){return Err(CombatSyncError::from(crate::SyncError::OutOfOrder).into());}
        let ack:[u8;20]=bytes.try_into().unwrap();
        if p.offset>0&&p.offset<p.total(){p.deferred_ack=Some(ack);Ok(AckDisposition::DeferredUntilFrameEnd)}
        else{p.commit_ack(&ack);Ok(AckDisposition::Committed)}
    }
    /// Callback must be nonblocking and report exactly the accepted byte count.
    /// Payload is framed by a four-byte LE length. No assumption that a write is
    /// a packet. A partial retry must finish even if its ACK arrives midway.
    pub fn poll(&mut self,now:u64,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,mut write:impl FnMut(ConnectionId,&[u8])->WriteProgress)->Result<NetworkReport,NetworkError>{
        self.poll_channels(now,None,None,budget,notices,&mut write,false)
    }
    /// Supply the latest shared movement frame. Movement state may coalesce
    /// while ACK is pending; ordered combat events remain on their own channel.
    /// Channel turns alternate at complete frame boundaries, never within one.
    pub fn poll_with_motion(&mut self,now:u64,frame:&crate::SpatialFrame,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,mut write:impl FnMut(ConnectionId,&[u8])->WriteProgress)->Result<NetworkReport,NetworkError>{
        self.poll_channels(now,Some(frame),None,budget,notices,&mut write,false)
    }
    /// Shares the same byte/work budget and writer across IC, IS and IP. A
    /// started frame keeps exclusive ownership until its final byte, including
    /// when an ACK arrives during a retransmission. Unstarted ready channels
    /// rotate, including an encode that discovers no changed snapshot.
    pub fn poll_with_components(&mut self,now:u64,frame:&crate::ComponentFrame,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,mut write:impl FnMut(ConnectionId,&[u8])->WriteProgress)->Result<NetworkReport,NetworkError>{
        self.poll_channels(now,Some(frame.motion_frame()),Some(frame),budget,notices,&mut write,false)
    }
    /// Poll IC, IS and IP while reusing an externally captured `SpatialFrame`
    /// (such as `CombatFrame::motion_frame()`) for both IS and IP visibility.
    pub fn poll_with_shared_spatial_components(&mut self,now:u64,spatial:&crate::SpatialFrame,frame:&crate::ComponentFrame,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,mut write:impl FnMut(ConnectionId,&[u8])->WriteProgress)->Result<NetworkReport,NetworkError>{
        self.poll_channels(now,Some(spatial),Some(frame),budget,notices,&mut write,false)
    }
    /// Write at most one more fragment of each started frame on stream-only
    /// peers. Datagram pacing, unstarted frames and outstanding ACKs are
    /// unaffected. Use the same remaining visit and byte budget as poll.
    pub fn continue_ordered_frames(&mut self,now:u64,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,mut write:impl FnMut(ConnectionId,&[u8])->WriteProgress)->Result<NetworkReport,NetworkError>{
        self.poll_channels(now,None,None,budget,notices,&mut write,true)
    }
    fn poll_channels(&mut self,now:u64,frame:Option<&crate::SpatialFrame>,components:Option<&crate::ComponentFrame>,budget:&mut NetworkBudget,notices:&mut Vec<NetworkNotice>,write:&mut impl FnMut(ConnectionId,&[u8])->WriteProgress,finish_only:bool)->Result<NetworkReport,NetworkError>{
        if now<self.now{return Err(NetworkError::TimeReversed);}if budget.work>MAX_NETWORK_WORK{return Err(NetworkError::InvalidBudget);}self.now=now;notices.clear();let mut r=NetworkReport::default();
        let mut reliable = self.config;
        if self.ordered {
            reliable.retry_ms = self.config.ordered_retry_ms();
        }
        // One tour at most: repeated host polls share the same budget. The
        // persistent cursor prevents small budgets from restarting at slot zero.
        let visits=budget.work.min(self.slots.len());
        for _ in 0..visits{
            if r.bytes>0&&budget.bytes==0{break;}
            let index=self.cursor%self.slots.len();self.cursor=(index+1)%self.slots.len();budget.work-=1;r.visited+=1;
            let slot=&mut self.slots[index];let id=ConnectionId{index:index as u32,generation:slot.generation};let Some(p)=slot.peer.as_mut()else{continue;};if !p.attached{continue;}
            let combat_partial=p.window.as_ref().map_or_else(||p.offset>0&&p.offset<p.total(),|w|w.offset()>0);
            if finish_only && (p.motion_datagram || (!combat_partial && !p.motion.as_ref().is_some_and(MotionPeer::partial)
                && !p.components.as_ref().is_some_and(ComponentPeer::partial))) { continue; }
            let motion_timeout=p.motion.as_ref().and_then(|m|m.timeout(now,self.config));
            let combat_timeout=p.window.as_ref().map_or_else(||p.first_sent.is_some_and(|t|now.saturating_sub(t)>=self.config.ack_timeout_ms),|w|w.timed_out(now,self.config.ack_timeout_ms));
            let component_timeout=p.components.as_ref().and_then(|c|c.timeout(now,self.config));
            let channel_timeout=component_timeout.or(motion_timeout).or_else(||combat_timeout.then_some(NetworkNoticeKind::AckTimeout)).or_else(||p.blocked_since.is_some_and(|t|now.saturating_sub(t)>=self.config.blocked_timeout_ms).then_some(NetworkNoticeKind::BlockedTimeout));
            if let Some(kind)=channel_timeout{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind});continue;}
            let combat_ready=p.window.as_ref().map_or_else(||if p.sender.pending_packet().is_some(){p.offset<p.total()||p.last_sent.is_none_or(|t|now.saturating_sub(t)>=reliable.retry_interval(p.first_sent,p.last_sent))}else{p.observed&&p.dirty},|w|w.ready(now,reliable)||(!w.is_full()&&p.observed&&(p.dirty||p.sender.queued_events()>0)));
            let selected=if p.components.is_some(){
                let motion_partial=p.motion.as_ref().is_some_and(MotionPeer::partial);let component_partial=p.components.as_ref().is_some_and(ComponentPeer::partial);
                let ready=[combat_ready,p.motion.as_ref().is_some_and(|m|m.ready(frame,now,self.config)),p.components.as_ref().is_some_and(|c|c.ready(components,now,reliable))];
                if combat_partial{Some(0)}else if motion_partial{Some(1)}else if component_partial{Some(2)}else{(0..3).map(|n|(p.next_channel+n)%3).find(|&channel|ready[channel as usize])}
            }else{None};
            if p.components.is_some()&&selected.is_none(){continue;}
            if selected==Some(2){if let Some(kind)=p.components.as_mut().unwrap().poll(components,frame,now,reliable,budget,&mut r,|part|write(id,part)){p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind});}if !p.components.as_ref().unwrap().partial(){p.next_channel=0;}continue;}
            let motion_turn=if p.components.is_some(){selected==Some(1)}else{!combat_partial&&p.motion.as_ref().is_some_and(|m|m.partial()||(m.ready(frame,now,self.config)&&(p.prefer_motion||!combat_ready)))};
            if motion_turn{
                let sender = &mut p.motion.as_mut().unwrap().sender;
                let stride = if p.protect_owner { self.coordinate_stride.max(6) } else { self.coordinate_stride };
                sender.set_coordinate_stride(stride);
                sender.pace_crowd = self.pace_crowd;
                sender.conserve_crowd = self.conserve_crowd || p.protect_owner;
                sender.combat_waiting = p.first_sent.is_some_and(|at| now.saturating_sub(at) >= self.config.retry_ms / 2);
                let before=r.packets;if let Some(kind)=p.motion.as_mut().unwrap().poll(frame,now,self.config,budget,&mut r,|part|write(id,part)){p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind});}if r.packets>before{p.prefer_motion=false;}if !p.motion.as_ref().unwrap().partial(){p.next_channel=2;}continue;}
            p.next_channel=1;
            if p.window.is_some(){let before=r.packets;poll_window(p,id,now,reliable,budget,&mut r,notices,write,!finish_only);if r.packets>before{p.prefer_motion=true;}continue;}
            let reason=if p.first_sent.is_some_and(|t|now.saturating_sub(t)>=self.config.ack_timeout_ms){Some(NetworkNoticeKind::AckTimeout)}
                else if p.blocked_since.is_some_and(|t|now.saturating_sub(t)>=self.config.blocked_timeout_ms){Some(NetworkNoticeKind::BlockedTimeout)}else{None};
            if let Some(kind)=reason{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind});continue;}
            if budget.bytes==0{continue;}
            if p.sender.pending_packet().is_none(){
                if !p.observed||!p.dirty{continue;}r.prepared+=1;
                match p.sender.prepare(){Ok(Some(_))=>{p.dirty=false;p.reset_write();},Ok(None)=>{p.dirty=false;continue;},Err(error)=>{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind:NetworkNoticeKind::EncodeFailed(error)});continue;}}
            }
            let total=p.total();if p.offset==total{
                if p.last_sent.is_some_and(|t|now.saturating_sub(t)<reliable.retry_interval(p.first_sent,p.last_sent)){r.waiting+=1;continue;}
                p.offset=0;r.retries+=1;
            }
            let packet=p.sender.pending_packet().unwrap();let prefix=(packet.len()as u32).to_le_bytes();
            let part=if p.offset<4{&prefix[p.offset..]}else{&packet[p.offset-4..]};let part=&part[..part.len().min(self.config.quantum_bytes).min(budget.bytes)];
            match write(id,part){
                WriteProgress::Written(n)if n>0&&n<=part.len()=>{
                    budget.bytes-=n;r.bytes+=n;r.writes+=1;p.offset+=n;p.blocked_since=None;
                    if p.offset==total{r.packets+=1;p.prefer_motion=true;p.sent_once=true;p.first_sent.get_or_insert(now);p.last_sent=Some(now);if let Some(ack)=p.deferred_ack{p.commit_ack(&ack);}}
                },
                WriteProgress::WouldBlock|WriteProgress::Written(0)=>{r.blocked+=1;p.blocked_since.get_or_insert(now);},
                result=>{p.detach();r.detached+=1;let kind=if result==WriteProgress::Disconnected{NetworkNoticeKind::Disconnected}else{NetworkNoticeKind::InvalidWriter};notices.push(NetworkNotice{connection:id,kind});},
            }
        }Ok(r)
    }
}

fn poll_window(p:&mut Peer,id:ConnectionId,now:u64,config:NetworkConfig,budget:&mut NetworkBudget,r:&mut NetworkReport,notices:&mut Vec<NetworkNotice>,write:&mut impl FnMut(ConnectionId,&[u8])->WriteProgress,allow_stage:bool){
    let window=p.window.as_mut().unwrap();let reason=if window.timed_out(now,config.ack_timeout_ms){Some(NetworkNoticeKind::AckTimeout)}else if p.blocked_since.is_some_and(|t|now.saturating_sub(t)>=config.blocked_timeout_ms){Some(NetworkNoticeKind::BlockedTimeout)}else{None};
    if let Some(kind)=reason{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind});return;}if budget.bytes==0{return;}
    if allow_stage&&p.observed&&(p.dirty||p.sender.queued_events()>0)&&!window.is_full(){r.prepared+=1;match window.stage(&mut p.sender){Ok(_)=>p.dirty=false,Err(error)=>{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind:NetworkNoticeKind::EncodeFailed(error)});return;}}}
    r.retries+=usize::from(window.select(now,config));let Some(packet)=window.packet()else{r.waiting+=usize::from(window.len()>0);return;};let offset=window.offset();let prefix=(packet.len()as u32).to_le_bytes();let part=if offset<4{&prefix[offset..]}else{&packet[offset-4..]};let part=&part[..part.len().min(config.quantum_bytes).min(budget.bytes)];
    match write(id,part){WriteProgress::Written(n)if n>0&&n<=part.len()=>{budget.bytes-=n;r.bytes+=n;r.writes+=1;p.blocked_since=None;r.packets+=usize::from(window.advance(n,now));},WriteProgress::WouldBlock|WriteProgress::Written(0)=>{r.blocked+=1;p.blocked_since.get_or_insert(now);},result=>{p.detach();r.detached+=1;notices.push(NetworkNotice{connection:id,kind:if result==WriteProgress::Disconnected{NetworkNoticeKind::Disconnected}else{NetworkNoticeKind::InvalidWriter}});}}
}

#[test]
fn owner_protection_is_dense_only_and_does_not_follow_a_reused_slot() {
    use crate::{GridPosition, World};
    let mut world = World::default();
    let owner = world.spawn(GridPosition::default()).unwrap();
    for x in 1..52 { world.spawn(GridPosition { x, y: 0 }).unwrap(); }
    let mut frame = CombatFrame::new_milliseconds(std::num::NonZeroU32::new(16).unwrap());
    let mut net = CombatConnections::new_treatments_milliseconds(1, NetworkConfig::default()).unwrap();
    let a = net.connect().unwrap();
    let b = net.connect().unwrap();
    for (limit, protect) in [(4, true), (52, true), (52, false), (52, true)] {
        world.advance_tick().unwrap();
        frame.capture_milliseconds(&world, &[], &[]).unwrap();
        let view = ViewRect { min: GridPosition::default(), max: GridPosition { x: limit, y: 1 } };
        net.observe_targeted_with_pressure(a, &frame, view, Some(owner), &[], true, Some(&[]), None, protect).unwrap();
        net.observe_targeted(b, &frame, view, Some(owner), &[], true, Some(&[]), None).unwrap();
        assert_eq!(net.peer(a).unwrap().protect_owner, protect && limit == 52);
        assert!(!net.peer(b).unwrap().protect_owner);
        assert!(!net.peer(b).unwrap().sender.conserve_observers);
    }
    net.remove(a).unwrap();
    let replacement = net.connect().unwrap();
    assert!(!net.peer(replacement).unwrap().protect_owner);
    assert!(net.status(a).is_err());
}

#[test]
fn feedback_continuation_respects_cursor_framing_budget_and_transport() {
    use crate::{GridPosition, World};
    for depth in [1, 4] {
        let mut net = CombatConnections::with_window(1, NetworkConfig::default(), depth).unwrap();
        let a = net.connect().unwrap();
        let b = net.connect().unwrap();
        net.set_motion_datagram_mode(b, true).unwrap();
        let mut world = World::default();
        world.spawn(GridPosition::default()).unwrap();
        let view = ViewRect { min: GridPosition::default(), max: GridPosition { x: 8, y: 8 } };
        let mut frame = CombatFrame::new(std::num::NonZeroU32::new(16).unwrap());
        world.advance_tick().unwrap();
        frame.capture(&world, &[]).unwrap();
        for id in [a, b] { net.observe(id, &frame, view).unwrap(); }
        let mut notices = Vec::new();
        let mut wire = Vec::new();
        let first = net.poll(0, &mut NetworkBudget { work: 2, bytes: 4096 }, &mut notices, |id, data| {
            assert_eq!(data.len(), 4);
            if id == a { wire.extend_from_slice(&data[..2]); }
            WriteProgress::Written(2)
        }).unwrap();
        assert_eq!((first.writes, first.packets), (2, 0));
        let fresh = net.connect().unwrap();
        world.advance_tick().unwrap();
        frame.capture(&world, &[]).unwrap();
        // A new observation must not stage another packet during continuation.
        for id in [a, fresh] { net.observe(id, &frame, view).unwrap(); }
        let mut budget = NetworkBudget { work: 1, bytes: 2 };
        let prefix = net.continue_ordered_frames(1, &mut budget, &mut notices, |id, data| {
            assert_eq!(id, a);
            wire.extend_from_slice(data);
            WriteProgress::Written(data.len())
        }).unwrap();
        assert_eq!((budget.work, budget.bytes, wire.len()), (0, 0, 4));
        assert_eq!((prefix.writes, prefix.packets, prefix.prepared), (1, 0, 0));
        let mut budget = NetworkBudget { work: 2, bytes: 4096 };
        let skipped = net.continue_ordered_frames(2, &mut budget, &mut notices, |_, _| {
            panic!("continued a datagram peer or started a fresh frame")
        }).unwrap();
        assert_eq!((skipped.visited, skipped.writes, budget.bytes), (2, 0, 4096));
        let mut budget = NetworkBudget { work: 3, bytes: 4096 };
        let blocked = net.continue_ordered_frames(3, &mut budget, &mut notices, |id, _| {
            assert_eq!(id, a);
            WriteProgress::WouldBlock
        }).unwrap();
        assert_eq!((blocked.blocked, blocked.prepared, budget.bytes), (1, 0, 4096));
        let mut budget = NetworkBudget { work: 3, bytes: 4096 };
        let body = net.continue_ordered_frames(4, &mut budget, &mut notices, |id, data| {
            assert_eq!(id, a);
            wire.extend_from_slice(data);
            WriteProgress::Written(data.len())
        }).unwrap();
        assert_eq!((body.writes, body.packets, body.prepared), (1, 1, 0));
        assert_eq!(u32::from_le_bytes(wire[..4].try_into().unwrap()) as usize, wire.len() - 4);
        assert_eq!(budget.bytes, 4096 - body.bytes);
        let mut budget = NetworkBudget { work: 3, bytes: 4096 };
        let idle = net.continue_ordered_frames(500, &mut budget, &mut notices, |_, _| {
            panic!("started or retried a frame outside the regular tour")
        }).unwrap();
        assert_eq!((idle.retries, idle.prepared, idle.writes, notices.len()), (0, 0, 0, 0));
    }
}
