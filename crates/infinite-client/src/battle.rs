//! Shared native/WASM battle receiver. IC feedback is returned exactly once to
//! the caller; render frames never infer hits or change health.
use infinite_core::{EntityId,VitalState};
use infinite_runtime::{BattleInput,BattlePhase};
use infinite_protocol::{
 asset::MapAsset,
 application::{self, AnyRequest, PayloadRequest, Request},
 battle::{self, Command, ExtendedBattleInput, ExtendedCommand, Owner, ServerFrame},
 private_delta::{self, PrivateDeltaFrame},
 wire,
};
use crate::{replica::{Client,Error,Receipt},visibility::{CombatSet,CombatUpdate}};

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum RedirectNotice{
 Gateway(infinite_protocol::cluster::GatewayRedirectWire),
 MapCutover(infinite_protocol::cluster::MapCutoverRedirectWire),
}
impl RedirectNotice{
 pub fn ws_endpoint(&self)->&str{match self{Self::Gateway(w)=>&w.ws_endpoint,Self::MapCutover(w)=>&w.ws_endpoint}}
 pub fn target_node_id(&self)->u32{match self{Self::Gateway(w)=>w.target_node_id,Self::MapCutover(w)=>w.ingress_gateway_node_id}}
 pub fn epoch(&self)->u64{match self{Self::Gateway(w)=>w.lease_epoch,Self::MapCutover(w)=>w.new_map_epoch}}
 pub fn encode_raw(&self)->Vec<u8>{match self{Self::Gateway(w)=>w.encode().unwrap_or_default(),Self::MapCutover(w)=>w.encode().unwrap_or_default()}}
 pub fn build_resume_hello(&self,account_id:u64,current_lease_id:u64)->infinite_protocol::cluster::ClientRedirectResumeWire{
  match self{
   Self::Gateway(w)=>infinite_protocol::cluster::ClientRedirectResumeWire{
    is_map_cutover:false,channel_id:0,account_id,lease_id:current_lease_id,epoch:w.lease_epoch,
    target_node_id:w.target_node_id,authority_node_id:w.target_node_id,aux_u32:w.grace_deadline_ms,
    resume_ticket_mac:w.resume_ticket_mac, guest_stats:w.guest_stats,
   },
   Self::MapCutover(w)=>infinite_protocol::cluster::ClientRedirectResumeWire{
    is_map_cutover:true,channel_id:w.channel_id,account_id,lease_id:w.transfer_lease_id,epoch:w.new_map_epoch,
    target_node_id:w.ingress_gateway_node_id,authority_node_id:w.authority_node_id,aux_u32:w.map_id,
    resume_ticket_mac:w.resume_ticket_mac, guest_stats:w.guest_stats,
   },
  }
 }
}

pub enum Update{
 Application{reply:application::Reply,duplicate:bool},
 Components(infinite_core::ComponentApplyReport),
 Movement(Receipt),
 Combat(CombatUpdate),
 Rejected{sequence:u64,reason:u8},
 Redirect(RedirectNotice),
 MapDelta(infinite_protocol::map_delta::DynamicMapDeltaWire),
 PrivateDelta{frame:PrivateDeltaFrame,duplicate:bool},
}

pub struct BattleClient{
 movement:Client,
 combat:Option<CombatSet>,
 owner:Option<EntityId>,
 stream_id:u64,
 targets:Vec<EntityId>,
 dynamic_targets:bool,
 actors:Vec<(EntityId,infinite_core::ActorState)>,
 application_sent:u64,
 application_pending:Option<AnyRequest>,
 application_last:Option<application::Reply>,
 private_seq:u64,
 private_ack:Option<[u8;20]>,
 metadata:Option<Owner>,
 ack:Option<Vec<u8>>,
 components:Option<infinite_core::ComponentReplica>,
 component_ms:u64,
 pending_redirect:Option<RedirectNotice>,
}

impl BattleClient{
 pub fn new(map:MapAsset)->Self{
  let mut movement=Client::new(map);
  movement.set_catchup_mode(true);
  Self{
   application_sent:0,
   application_pending:None,
   application_last:None,
   private_seq:0,
   private_ack:None,
   movement,
   combat:None,
   owner:None,
   stream_id:0,
   targets:Vec::new(),
   dynamic_targets:false,
   actors:Vec::new(),
   metadata:None,
   ack:None,
   components:None,
   component_ms:0,
   pending_redirect:None,
  }
 }
 pub fn set_catchup_mode(&mut self,enabled:bool){self.movement.set_catchup_mode(enabled);}
 pub fn catchup_mode(&self)->bool{self.movement.catchup_mode()}
 pub fn set_datagram_mode(&mut self,enabled:bool){self.movement.set_datagram_mode(enabled);}
 pub fn datagram_mode(&self)->bool{self.movement.datagram_mode()}
 pub fn pending_redirect(&self)->Option<&RedirectNotice>{self.pending_redirect.as_ref()}
 /// Extract any queued `RedirectNotice` and cleanly detach old session state while keeping
 /// the preloaded `CollisionMap` and `World` allocations ready for the new node's `Welcome`.
 pub fn prepare_seamless_handover(&mut self)->Result<Option<RedirectNotice>,Error>{
  let notice=self.pending_redirect.take();
  if notice.is_some(){self.disconnect()?;}
  Ok(notice)
 }
 pub fn movement(&self)->&Client{&self.movement}
 /// Prediction/display operations are shared with the accepted movement client.
 /// Network reception and input commitment must use this battle boundary.
 pub fn movement_mut(&mut self)->&mut Client{&mut self.movement}
 pub fn owner(&self)->Option<EntityId>{self.owner}
 pub fn stream_id(&self)->u64{self.stream_id}
 /// Send once on the reliable multi-room edge stream after Welcome.
 /// Standalone battle and world hosts do not use this extension.
 pub fn edge_packed_records_ack(&self)->Option<[u8;22]>{
  infinite_protocol::bundle::packed_records_v2_ack(self.movement.epoch(),self.stream_id)
 }
 pub fn private_sequence(&self)->u64{self.private_seq}
 pub fn private_acknowledgement(&self)->Option<[u8;20]>{self.private_ack}
 pub fn targets(&self)->&[EntityId]{&self.targets}
 pub fn actors(&self)->&[(EntityId,infinite_core::ActorState)]{&self.actors}
 pub fn metadata(&self)->Option<Owner>{self.metadata}
 pub fn vital(&self,id:EntityId)->Option<&VitalState>{self.combat.as_ref()?.vital(id)}
 pub fn vitals(&self)->&[VitalState]{self.combat.as_ref().map_or(&[],|c|c.states())}
 pub fn component_sample_ms(&self)->u64{self.component_ms}
 pub fn components(&self)->&[infinite_core::VisibleComponent]{self.components.as_ref().map_or(&[],|c|c.states())}
 pub fn acknowledgement(&self)->Option<&[u8]>{self.ack.as_deref()}

 /// Independent, single-outstanding application request. Preparation does not
 /// advance either sequence; commit only after transport accepts the bytes.
 pub fn application_command(&self,sequence:u64,kind:u16,argument:u32)->Result<Vec<u8>,Error>{
  self.application_request(sequence,kind,argument,None)
 }
 pub fn application_request(&self,sequence:u64,kind:u16,argument:u32,extra:Option<u16>)->Result<Vec<u8>,Error>{
  if self.owner.is_none()||self.movement.authority().is_none(){return Err(Error::Session);}
  if self.application_pending.is_some()||Some(sequence)!=self.application_sent.checked_add(1){return Err(Error::Sequence);}
  Ok(Request { command: application::Command{epoch:self.movement.epoch(),sequence,kind,argument}, extra }.encode()?)
 }
 pub fn variable_application_request(
  &self,
  sequence:u64,
  kind:u16,
  flags:u8,
  target:Option<EntityId>,
  payload:&[u8],
 )->Result<Vec<u8>,Error>{
  if self.owner.is_none()||self.movement.authority().is_none(){return Err(Error::Session);}
  if self.application_pending.is_some()||Some(sequence)!=self.application_sent.checked_add(1){return Err(Error::Sequence);}
  Ok(PayloadRequest{
   epoch:self.movement.epoch(),
   sequence,
   kind,
   flags,
   target,
   payload:payload.to_vec(),
  }.encode()?)
 }
 pub fn commit_application(&mut self,bytes:&[u8])->Result<(),Error>{
  if self.owner.is_none()||self.movement.authority().is_none(){return Err(Error::Session);}
  let request=AnyRequest::decode(bytes)?;
  if request.epoch()!=self.movement.epoch(){return Err(Error::Session);}
  if self.application_pending.is_some()||Some(request.sequence())!=self.application_sent.checked_add(1){
   return Err(Error::Sequence);
  }
  self.application_sent=request.sequence();
  self.application_pending=Some(request);
  Ok(())
 }
 pub fn retry_application(&self)->Result<Option<Vec<u8>>,Error>{
  self.application_pending.as_ref().map(AnyRequest::encode).transpose().map_err(Error::from)
 }

 pub fn command(&self,sequence:u64,input:BattleInput)->Result<Vec<u8>,Error>{
  if !self.movement.can_send(){return Err(Error::Session);}
  Ok(battle::command(Command{epoch:self.movement.epoch(),sequence,revision:self.movement.motion_revision(),input})?)
 }
 pub fn command_at(&self,sequence:u64,input:BattleInput,now_us:u64)->Result<Vec<u8>,Error>{
  if !self.movement.can_send(){return Err(Error::Session);}
  let stamp16=match input{
   BattleInput::Move(mv) if mv!=infinite_runtime::Input::KeepAlive=>self.movement.movement_stamp16(now_us),
   _=>0,
  };
  Ok(battle::command_stamped(Command{epoch:self.movement.epoch(),sequence,revision:self.movement.motion_revision(),input},stamp16)?)
 }
 pub fn extended_command(&self,sequence:u64,input:ExtendedBattleInput)->Result<Vec<u8>,Error>{
  if !self.movement.can_send(){return Err(Error::Session);}
  Ok(battle::extended_command(ExtendedCommand{
   epoch:self.movement.epoch(),
   sequence,
   revision:self.movement.motion_revision(),
   input,
  })?)
 }
 /// Invoke only after the socket accepted these exact bytes.
 pub fn commit(&mut self,bytes:&[u8],now:u64)->Result<(),Error>{
  let c=battle::decode_extended_command(bytes)?;
  if c.epoch!=self.movement.epoch()||c.revision!=self.movement.motion_revision(){return Err(Error::Session);}
  match c.input{
   ExtendedBattleInput::Runtime(BattleInput::Move(input))=>self.movement.commit_sent(c.sequence,input,now),
   _=>self.movement.commit_control(c.sequence,now),
  }
 }

 pub fn disconnect(&mut self)->Result<(),Error>{
  self.movement.disconnect()?;
  self.combat=None;
  self.components=None;
  self.component_ms=0;
  self.owner=None;
  self.stream_id=0;
  self.targets.clear();
  self.actors.clear();
  self.dynamic_targets=false;
  self.metadata=None;
  self.ack=None;
  self.application_sent=0;
  self.application_pending=None;
  self.application_last=None;
  self.private_seq=0;
  self.private_ack=None;
  Ok(())
 }

 pub fn receive(&mut self,bytes:&[u8],now:u64)->Result<Update,Error>{
  if bytes.starts_with(b"NC01"){
   let notice=match infinite_protocol::cluster::decode_cluster_frame(bytes).map_err(|_|Error::Protocol("cluster redirect"))?{
    infinite_protocol::cluster::ClusterWireFrame::GatewayRedirect(w)=>RedirectNotice::Gateway(w),
    infinite_protocol::cluster::ClusterWireFrame::MapCutoverRedirect(w)=>RedirectNotice::MapCutover(w),
    _=>return Err(Error::Protocol("unexpected cluster frame")),
   };
   self.pending_redirect=Some(notice.clone());
   return Ok(Update::Redirect(notice));
  }
  if bytes.starts_with(&infinite_protocol::map_delta::MAP_DELTA_MAGIC){
   let mut delta=infinite_protocol::map_delta::decode_map_delta(bytes)?;
   self.movement.apply_dynamic_map_delta(&delta)?;
   // The presentation replica must see the same no-op as prediction.
   if delta.geometry_epoch < self.movement.local_geometry_epoch() {
    delta.changes.clear();
    delta.geometry_epoch = self.movement.local_geometry_epoch();
   }
   return Ok(Update::MapDelta(delta));
  }
  if bytes.starts_with(&private_delta::PRIVATE_DELTA_MAGIC){
   let frame=PrivateDeltaFrame::decode(bytes)?;
   if self.owner.is_none()||frame.epoch!=self.movement.epoch()||frame.stream_id!=self.stream_id||frame.seq==0{
    return Err(Error::Session);
   }
   if frame.seq<=self.private_seq{
    self.private_ack=Some(private_delta::encode_private_ack(self.stream_id,self.private_seq));
    return Ok(Update::PrivateDelta{frame,duplicate:true});
   }
   let is_snapshot=(frame.flags&private_delta::PRIVATE_FLAG_SNAPSHOT)!=0;
   if !is_snapshot&&Some(frame.seq)!=self.private_seq.checked_add(1){
    return Err(Error::Sequence);
   }
   self.private_seq=frame.seq;
   self.private_ack=Some(frame.acknowledgement());
   return Ok(Update::PrivateDelta{frame,duplicate:false});
  }
  if bytes.starts_with(b"NA01"){
   let reply=application::decode_reply(bytes)?;
   if self.owner.is_none()||reply.epoch!=self.movement.epoch(){return Err(Error::Session);}
   if self.application_last.as_ref()==Some(&reply){return Ok(Update::Application{reply,duplicate:true});}
   if !self.application_pending.as_ref().is_some_and(|r|r.sequence()==reply.sequence){return Err(Error::Sequence);}
   self.application_pending=None;self.application_last=Some(reply.clone());return Ok(Update::Application{reply,duplicate:false});
  }
  if bytes.starts_with(b"IP"){let u=self.components.as_mut().ok_or(Error::Session)?.apply(bytes).map_err(|_|Error::Protocol("component state"))?;if !u.duplicate{self.component_ms=u.tick.0.saturating_mul(50);
   let records=self.components.as_ref().unwrap().states();self.actors.clear();
   self.actors.extend(records.iter().filter_map(|c|infinite_core::ActorState::decode(&c.record).ok().map(|a|(c.entity,a))));
   self.dynamic_targets|=records.iter().any(|c|c.record.key.kind==infinite_core::ComponentKind::Actor&&c.record.key.instance==0);if self.dynamic_targets{self.targets.clear();self.targets.extend(self.actors.iter().filter(|(id,a)|Some(*id)!=self.owner&&a.selectable()).map(|(id,_)|*id));}
  }return Ok(Update::Components(u));}
  if bytes.starts_with(b"IC"){
   let update=self.combat.as_mut().ok_or(Error::Session)?.apply(bytes).map_err(|_|Error::Protocol("combat state"))?;
   return Ok(Update::Combat(update));
  }
  if bytes.starts_with(b"IS")||bytes.starts_with(b"NM04")&&bytes.get(4)==Some(&130){return Ok(Update::Movement(self.movement.receive(bytes,now)?));}
  match battle::decode_server(bytes)?{
   ServerFrame::Welcome(w)=>{
    let result=self.movement.receive(&wire::welcome(w.epoch,w.actor,w.instance,&w.map),now)?;
    self.movement.receive(&infinite_protocol::visibility::welcome(w.stream,w.owner),now)?;
    // A previously queued handoff cannot belong to the newly accepted session.
    self.pending_redirect=None;
    self.combat=Some(CombatSet::new(w.stream));
    self.components=Some(infinite_core::ComponentReplica::new_with_definitions(w.stream));
    self.component_ms=0;
    self.owner=Some(w.owner);
    self.stream_id=w.stream;
    self.targets=w.targets;
    self.actors.clear();
    self.dynamic_targets=false;
    self.application_sent=0;
    self.application_pending=None;
    self.application_last=None;
    self.private_seq=0;
    self.private_ack=None;
    self.metadata=Some(Owner{retired:0,received:0,intent:0,target:None,phase:BattlePhase::Idle});
    self.ack=None;
    Ok(Update::Movement(result))
   },
   ServerFrame::Owner(meta,inner)=>{
    if meta.received>self.movement.sent_sequence(){return Err(Error::Sequence);}
    let old=self.metadata.ok_or(Error::Session)?;
    if meta.received < old.received || meta.retired < old.retired || meta.intent < old.intent {
     // Reordered metadata must not advance the movement replica independently.
     if self.movement.datagram_mode() { return Ok(Update::Movement(Receipt::Ignored)); }
     return Err(Error::Sequence);
    }
    let result=self.movement.receive_owned(inner,meta.retired,meta.received,now)?;
    if result!=Receipt::Ignored{
     let state=self.movement.authority().ok_or(Error::Session)?;
     self.ack=Some(battle::acknowledge(state.epoch,state.tick,meta.received));
     self.metadata=Some(meta);
    }
    Ok(Update::Movement(result))
   },
   ServerFrame::Rejected{epoch,sequence,reason}=>{
    if epoch!=self.movement.epoch()||sequence>self.movement.sent_sequence()||self.owner.is_none(){return Err(Error::Session);}
    Ok(Update::Rejected{sequence,reason})
   },
  }
 }

 /// Receive either a single frame OR a `Bandwidth 2.0` `ITB1`/`ITB2` coalesced tick bundle,
 /// returning all decoded `Update`s in order plus an optional single `IACK` combined ACK frame
 /// consolidating `IA` + `CA` + `IQ` + `NB01 Owner ACK` + `IB01 Private ACK` (`0x10`) into one outbound packet!
 pub fn receive_coalesced(&mut self,bytes:&[u8],now:u64)->Result<(Vec<Update>,Option<Vec<u8>>),Error>{
  let mut updates=Vec::with_capacity(4);
  let mut cack=infinite_protocol::bundle::CombinedAck::default();
  let prev_vis_ack=self.movement.visibility_ack();
  let prev_owner_ack=self.ack.clone();

  infinite_protocol::bundle::visit_coalesced_subframes::<Error,_>(bytes,|sub|{
   let u=self.receive(sub,now)?;
   match &u{
    Update::Movement(_)=>{
     if sub.starts_with(b"IS"){
      if let Some(ia)=self.movement.visibility_ack(){
       if Some(ia)!=prev_vis_ack||sub.len()>=20{
        cack.stream_id=u64::from_le_bytes(ia[4..12].try_into().unwrap());
        cack.motion_ia_seq=Some(u64::from_le_bytes(ia[12..20].try_into().unwrap()));
       }
      }
     }
    }
    Update::Combat(cu)=>{
     cack.stream_id=u64::from_le_bytes(cu.acknowledgement[4..12].try_into().unwrap());
     cack.combat_ca_seq=Some(u64::from_le_bytes(cu.acknowledgement[12..20].try_into().unwrap()));
    }
    Update::Components(rep)=>{
     let iq=rep.acknowledgement();
     cack.stream_id=u64::from_le_bytes(iq[4..12].try_into().unwrap());
     cack.component_iq_seq=Some(u64::from_le_bytes(iq[12..20].try_into().unwrap()));
    }
    Update::PrivateDelta{frame,..}=>{
     cack.stream_id=frame.stream_id;
     cack.private_ib01_seq=Some(self.private_seq);
    }
    _=>{}
   }
   updates.push(u);
   Ok(())
  })?;

  if self.ack!=prev_owner_ack{
   if let (Some(auth),Some(meta))=(self.movement.authority(),self.metadata){
    cack.owner_ack=Some((auth.epoch,auth.tick,meta.received));
   }
  }

  let ack_bytes=if cack.is_empty(){
   None
  }else{
   Some(cack.encode().map_err(|_|Error::Protocol("combined ack"))?)
  };
  Ok((updates,ack_bytes))
 }
}

impl From<infinite_protocol::bundle::BundleError> for Error{
 fn from(_:infinite_protocol::bundle::BundleError)->Self{Self::Protocol("tick bundle")}
}
