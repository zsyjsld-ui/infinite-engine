//! NB01 authenticated battle intent and owner supersession. IC v6 carries
//! vitals/events; IS carries remote motion. No client-authoritative values.
use infinite_core::EntityId;
use infinite_runtime::{BattleInput,BattlePhase,BattleView};
use crate::wire;
pub const OWNER_HEADER:usize=48;
pub const MAX_OWNER:usize=OWNER_HEADER+wire::MAX_STATE;
pub const MAX_TARGETS:usize=32;
pub const COMMAND_BYTES:usize=40;
/// Optional 1-based modular client movement timestamp (`1 + (est_server_ms % 60_000)`)
/// carried in `b[25..27]` of `NB01` movement commands (`b[24] in 0, 1, 2, 4`).
/// `0` denotes unstamped/legacy input. Server Time Bank strictly enforces speed conservation.
pub const MAX_CLIENT_STAMP_MOD_MS:u16=60_000;
pub const CMD_KIND_ATTACK:u8=5;
pub const CMD_KIND_CANCEL_ATTACK:u8=6;
pub const CMD_KIND_SKILL:u8=7;
pub const CMD_KIND_CANCEL_BUFF:u8=8;
pub const CMD_KIND_CAST_POINT:u8=9;
pub const CMD_KIND_CAST_DIRECTION:u8=10;
pub const CMD_KIND_CAST_ENTITY:u8=11;
pub const CMD_KIND_CHARGE_START:u8=12;
pub const CMD_KIND_CHARGE_CANCEL:u8=13;
pub const CMD_KIND_CHARGE_FIRE:u8=14;

#[repr(u8)]
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ChargeAction{Start=CMD_KIND_CHARGE_START,Cancel=CMD_KIND_CHARGE_CANCEL,Fire=CMD_KIND_CHARGE_FIRE}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ExtendedBattleInput{
 Runtime(BattleInput),
 CastPoint{skill_id:u16,flags:u8,aim_x:i32,aim_y:i32},
 CastDirection{skill_id:u16,flags:u8,dx:i16,dy:i16},
 CastEntity{skill_id:u16,flags:u8,target:EntityId},
 Charge{skill_id:u16,flags:u8,action:ChargeAction,aim_x:i32,aim_y:i32},
}
impl From<BattleInput> for ExtendedBattleInput{fn from(v:BattleInput)->Self{Self::Runtime(v)}}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ExtendedCommand{pub epoch:u64,pub sequence:u64,pub revision:u32,pub input:ExtendedBattleInput}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Command{pub epoch:u64,pub sequence:u64,pub revision:u32,pub input:BattleInput}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Owner{pub retired:u64,pub received:u64,pub intent:u64,pub target:Option<EntityId>,pub phase:BattlePhase}
impl From<BattleView> for Owner{fn from(v:BattleView)->Self{Self{retired:v.retired_sequence,received:v.received_sequence,intent:v.intent_sequence,target:v.target,phase:v.phase}}}
pub struct Welcome{pub epoch:u64,pub actor:u64,pub instance:u64,pub map:[u8;32],pub stream:u64,pub owner:EntityId,pub targets:Vec<EntityId>}
pub enum ServerFrame<'a>{Welcome(Welcome),Owner(Owner,&'a[u8]),Rejected{epoch:u64,sequence:u64,reason:u8}}
fn base(kind:u8,len:usize)->Vec<u8>{let mut b=vec![0;len];b[..4].copy_from_slice(b"NB01");b[4]=kind;b}
fn base_cap(kind:u8,len:usize,cap:usize)->Vec<u8>{let mut b=Vec::with_capacity(cap.max(len));b.resize(len,0);b[..4].copy_from_slice(b"NB01");b[4]=kind;b}
fn q(b:&[u8],at:usize)->u64{u64::from_le_bytes(b[at..at+8].try_into().unwrap())}
fn d(b:&[u8],at:usize)->u32{u32::from_le_bytes(b[at..at+4].try_into().unwrap())}
fn putq(b:&mut[u8],at:usize,v:u64){b[at..at+8].copy_from_slice(&v.to_le_bytes());}
fn putd(b:&mut[u8],at:usize,v:u32){b[at..at+4].copy_from_slice(&v.to_le_bytes());}
fn header(b:&[u8])->Result<u8,&'static str>{if b.len()<8||&b[..4]!=b"NB01"||b[5..8]!=[0;3]{Err("battle header")}else{Ok(b[4])}}
fn entity(b:&[u8],at:usize)->EntityId{EntityId{index:d(b,at),generation:d(b,at+4)}}
pub fn hello(secret:[u8;32])->Vec<u8>{let mut b=base(1,40);b[8..].copy_from_slice(&secret);b}
pub fn decode_hello(b:&[u8])->Result<[u8;32],&'static str>{if header(b)?!=1||b.len()!=40{return Err("battle hello");}Ok(b[8..].try_into().unwrap())}
/// Receipt of the whole owner snapshot, including intent admission. This is
/// deliberately NB01, not the movement execution ACK.
pub fn acknowledge(epoch:u64,tick:u64,received:u64)->Vec<u8>{let mut b=base(3,32);putq(&mut b,8,epoch);putq(&mut b,16,tick);putq(&mut b,24,received);b}
pub fn decode_ack(b:&[u8])->Result<(u64,u64,u64),&'static str>{if header(b)?!=3||b.len()!=32||q(b,8)==0{return Err("battle ACK");}Ok((q(b,8),q(b,16),q(b,24)))}
pub fn command(c:Command)->Result<Vec<u8>,&'static str>{
 command_stamped(c,0)
}
pub fn command_stamped(c:Command,stamp16:u16)->Result<Vec<u8>,&'static str>{
 if stamp16>MAX_CLIENT_STAMP_MOD_MS{return Err("battle command stamp");}
 let mut b=match c.input{
  BattleInput::Move(input)=>{
   if input==infinite_runtime::Input::KeepAlive&&stamp16!=0{return Err("battle command stamp");}
   let mut b=wire::command_at_revision(c.epoch,c.revision,c.sequence,input)?;
   b[25..27].copy_from_slice(&stamp16.to_le_bytes());
   b[27]=0;
   b
  }
  BattleInput::Attack(target)=>{if stamp16!=0||c.epoch==0||c.sequence==0{return Err("battle command");}let mut b=base(2,40);b[24]=5;putd(&mut b,28,target.index);putd(&mut b,32,target.generation);b}
  BattleInput::Skill(id)=>{if stamp16!=0||c.epoch==0||c.sequence==0{return Err("battle command");}let mut b=base(2,40);b[24]=7;putd(&mut b,28,u32::from(id));b}
  BattleInput::CancelBuff(id)=>{if stamp16!=0||c.epoch==0||c.sequence==0{return Err("battle command");}let mut b=base(2,40);b[24]=8;putd(&mut b,28,id.0.index);putd(&mut b,32,id.0.generation);b}
  BattleInput::CancelAttack=>{if stamp16!=0||c.epoch==0||c.sequence==0{return Err("battle command");}let mut b=base(2,40);b[24]=6;b}
 };
 b[..4].copy_from_slice(b"NB01");putq(&mut b,8,c.epoch);putq(&mut b,16,c.sequence);putd(&mut b,36,c.revision);
 #[cfg(debug_assertions)]
 { decode_command_stamped(&b)?; }
 Ok(b)
}
pub fn decode_command(b:&[u8])->Result<Command,&'static str>{
 decode_command_stamped(b).map(|(c,_)|c)
}
pub fn decode_command_stamped(b:&[u8])->Result<(Command,u16),&'static str>{
 if header(b)?!=2||b.len()!=40||q(b,8)==0||q(b,16)==0{return Err("battle command");}
 if b[24]<=4{
  let stamp16=u16::from_le_bytes([b[25],b[26]]);
  if b[27]!=0||stamp16>MAX_CLIENT_STAMP_MOD_MS||(b[24]==3&&stamp16!=0){return Err("battle command");}
  let mv=wire::decode_input_payload(b)?.2;
  return Ok((Command{epoch:q(b,8),sequence:q(b,16),revision:d(b,36),input:BattleInput::Move(mv)},stamp16));
 }
 if b[25..28]!=[0;3]{return Err("battle command");}
 let input=match b[24]{5=>BattleInput::Attack(entity(b,28)),6 if b[28..36]==[0;8]=>BattleInput::CancelAttack,7 if d(b,28)<=u16::MAX as u32&&d(b,32)==0=>BattleInput::Skill(d(b,28)as u16),8=>BattleInput::CancelBuff(infinite_core::EffectId(infinite_core::TickTaskId{index:d(b,28),generation:d(b,32)})),_=>return Err("battle command kind")};
 Ok((Command{epoch:q(b,8),sequence:q(b,16),revision:d(b,36),input},0))
}
/// Zero-bloat 40-byte `NB01` command encoder supporting both legacy `BattleInput` (`0..=8`)
/// and extended cast/charge subcommands (`9..=14`) via the `b[25..28]` header extension slot.
pub fn extended_command(c:ExtendedCommand)->Result<Vec<u8>,&'static str>{
 if let ExtendedBattleInput::Runtime(input)=c.input{
  return command(Command{epoch:c.epoch,sequence:c.sequence,revision:c.revision,input});
 }
 if c.epoch==0||c.sequence==0{return Err("battle command");}
 let mut b=base(2,COMMAND_BYTES);
 putq(&mut b,8,c.epoch);
 putq(&mut b,16,c.sequence);
 putd(&mut b,36,c.revision);
 match c.input{
  ExtendedBattleInput::Runtime(_)=>unreachable!(),
  ExtendedBattleInput::CastPoint{skill_id,flags,aim_x,aim_y}=>{
   b[24]=CMD_KIND_CAST_POINT;
   b[25..27].copy_from_slice(&skill_id.to_le_bytes());
   b[27]=flags;
   putd(&mut b,28,aim_x as u32);
   putd(&mut b,32,aim_y as u32);
  }
  ExtendedBattleInput::CastDirection{skill_id,flags,dx,dy}=>{
   if dx==0&&dy==0{return Err("battle cast direction");}
   b[24]=CMD_KIND_CAST_DIRECTION;
   b[25..27].copy_from_slice(&skill_id.to_le_bytes());
   b[27]=flags;
   b[28..30].copy_from_slice(&dx.to_le_bytes());
   b[30..32].copy_from_slice(&dy.to_le_bytes());
  }
  ExtendedBattleInput::CastEntity{skill_id,flags,target}=>{
   b[24]=CMD_KIND_CAST_ENTITY;
   b[25..27].copy_from_slice(&skill_id.to_le_bytes());
   b[27]=flags;
   putd(&mut b,28,target.index);
   putd(&mut b,32,target.generation);
  }
  ExtendedBattleInput::Charge{skill_id,flags,action,aim_x,aim_y}=>{
   b[24]=action as u8;
   b[25..27].copy_from_slice(&skill_id.to_le_bytes());
   b[27]=flags;
   putd(&mut b,28,aim_x as u32);
   putd(&mut b,32,aim_y as u32);
  }
 }
 #[cfg(debug_assertions)]
 { decode_extended_command(&b)?; }
 Ok(b)
}
pub fn decode_extended_command(b:&[u8])->Result<ExtendedCommand,&'static str>{
 decode_extended_command_stamped(b).map(|(c,_)|c)
}
pub fn decode_extended_command_stamped(b:&[u8])->Result<(ExtendedCommand,u16),&'static str>{
 if header(b)?!=2||b.len()!=COMMAND_BYTES||q(b,8)==0||q(b,16)==0{return Err("battle command");}
 if b[24]<=8{
  let (legacy,stamp16)=decode_command_stamped(b)?;
  return Ok((ExtendedCommand{epoch:legacy.epoch,sequence:legacy.sequence,revision:legacy.revision,input:ExtendedBattleInput::Runtime(legacy.input)},stamp16));
 }
 let skill_id=u16::from_le_bytes([b[25],b[26]]);
 let flags=b[27];
 let input=match b[24]{
  CMD_KIND_CAST_POINT=>ExtendedBattleInput::CastPoint{skill_id,flags,aim_x:d(b,28)as i32,aim_y:d(b,32)as i32},
  CMD_KIND_CAST_DIRECTION=>{
   if b[32..36]!=[0;4]{return Err("battle cast direction");}
   let dx=i16::from_le_bytes([b[28],b[29]]);
   let dy=i16::from_le_bytes([b[30],b[31]]);
   if dx==0&&dy==0{return Err("battle cast direction");}
   ExtendedBattleInput::CastDirection{skill_id,flags,dx,dy}
  }
  CMD_KIND_CAST_ENTITY=>ExtendedBattleInput::CastEntity{skill_id,flags,target:entity(b,28)},
  CMD_KIND_CHARGE_START=>ExtendedBattleInput::Charge{skill_id,flags,action:ChargeAction::Start,aim_x:d(b,28)as i32,aim_y:d(b,32)as i32},
  CMD_KIND_CHARGE_CANCEL=>ExtendedBattleInput::Charge{skill_id,flags,action:ChargeAction::Cancel,aim_x:d(b,28)as i32,aim_y:d(b,32)as i32},
  CMD_KIND_CHARGE_FIRE=>ExtendedBattleInput::Charge{skill_id,flags,action:ChargeAction::Fire,aim_x:d(b,28)as i32,aim_y:d(b,32)as i32},
  _=>return Err("battle command kind"),
 };
 Ok((ExtendedCommand{epoch:q(b,8),sequence:q(b,16),revision:d(b,36),input},0))
}
pub fn welcome(w:&Welcome)->Result<Vec<u8>,&'static str>{
 if w.epoch==0||w.actor==0||w.instance==0||w.stream==0||w.targets.len()>MAX_TARGETS{return Err("battle welcome identity");}
 let mut b=wire::welcome(w.epoch,w.actor,w.instance,&w.map);b[..4].copy_from_slice(b"NB01");b.resize(96+w.targets.len()*8,0);putq(&mut b,72,w.stream);putd(&mut b,80,w.owner.index);putd(&mut b,84,w.owner.generation);putd(&mut b,88,w.targets.len()as u32);for(i,t)in w.targets.iter().enumerate(){putd(&mut b,96+i*8,t.index);putd(&mut b,100+i*8,t.generation);}Ok(b)
}
fn phase(p:BattlePhase)->u8{match p{BattlePhase::Idle=>0,BattlePhase::Chasing=>1,BattlePhase::WaitingRoute=>2,BattlePhase::Windup=>3,BattlePhase::Cooling=>4,BattlePhase::Unreachable=>5,BattlePhase::TargetLost=>6,BattlePhase::Cancelled=>7,BattlePhase::Dead=>8,BattlePhase::WaitingCapacity=>9,BattlePhase::CapacityExpired=>10}}
fn decode_phase(code:u8)->Result<BattlePhase,&'static str>{match code{0=>Ok(BattlePhase::Idle),1=>Ok(BattlePhase::Chasing),2=>Ok(BattlePhase::WaitingRoute),3=>Ok(BattlePhase::Windup),4=>Ok(BattlePhase::Cooling),5=>Ok(BattlePhase::Unreachable),6=>Ok(BattlePhase::TargetLost),7=>Ok(BattlePhase::Cancelled),8=>Ok(BattlePhase::Dead),9=>Ok(BattlePhase::WaitingCapacity),10=>Ok(BattlePhase::CapacityExpired),_=>Err("battle phase")}}
fn valid_inner_movement(inner:&[u8])->bool{
 inner.len()>=8&&&inner[..4]==b"NM04"&&((matches!(inner[4],129|131)&&inner[5..8]==[0;3])||(inner[4]==133&&inner[5]==0))
}
fn put_var_u64(out:&mut Vec<u8>,mut n:u64){while n>=128{out.push(((n as u8)&127)|128);n>>=7;}out.push(n as u8);}
fn read_var_u64(b:&[u8],at:&mut usize)->Result<u64,&'static str>{
 let mut v=0u64;
 for i in 0..10{
  let byte=*b.get(*at).ok_or("battle compact owner eof")?;*at+=1;
  if i==9&&byte>1{return Err("battle compact owner varint");}
  v|=u64::from(byte&127)<<(i*7);
  if byte<128{if i>0&&byte==0{return Err("battle compact owner canonical");}return Ok(v);}
 }
 Err("battle compact owner varint")
}
pub fn owner(meta:Owner,inner:&[u8])->Result<Vec<u8>,&'static str>{
 if meta.retired>meta.received||meta.intent>meta.received||inner.len()>wire::MAX_STATE{return Err("battle owner bounds");}
 if !valid_inner_movement(inner){return Err("battle movement payload");}
 let mut b=base_cap(129,OWNER_HEADER,OWNER_HEADER+inner.len());putq(&mut b,8,meta.retired);putq(&mut b,16,meta.received);if let Some(t)=meta.target{putd(&mut b,24,t.index);putd(&mut b,28,t.generation);b[33]=1;}b[32]=phase(meta.phase);putq(&mut b,36,meta.intent);putd(&mut b,44,inner.len()as u32);b.extend_from_slice(inner);
 #[cfg(debug_assertions)]
 { decode_server(&b)?; }
 Ok(b)
}
/// Bandwidth 2.0 compact `NB01` Owner (`kind = 131`): shrinks the 48B fixed header to `11..19B`.
pub fn owner_compact(meta:Owner,inner:&[u8])->Result<Vec<u8>,&'static str>{
 let mut b=Vec::new();
 owner_compact_into(meta,inner,&mut b)?;
 Ok(b)
}
/// Zero-allocation variant of [`owner_compact`] reusing `b`'s capacity.
pub fn owner_compact_into(meta:Owner,inner:&[u8],b:&mut Vec<u8>)->Result<(),&'static str>{
 if meta.retired>meta.received||meta.intent>meta.received||inner.len()>wire::MAX_STATE{return Err("battle owner bounds");}
 if !valid_inner_movement(inner){return Err("battle movement payload");}
 let flags=u8::from(meta.target.is_some())|(u8::from(meta.retired==meta.received)<<1)|(u8::from(meta.intent==meta.received)<<2);
 b.clear();
 let need=24+inner.len();
 if b.capacity()<need{b.reserve(need-b.capacity());}
 b.extend_from_slice(b"NB01\x83\0\0\0");
 b.push(phase(meta.phase)|(flags<<4));
 if let Some(t)=meta.target{
  b.extend_from_slice(&t.index.to_le_bytes());
  b.extend_from_slice(&t.generation.to_le_bytes());
 }
 put_var_u64(b,meta.received);
 if meta.retired!=meta.received{put_var_u64(b,meta.received-meta.retired);}
 if meta.intent!=meta.received{put_var_u64(b,meta.received-meta.intent);}
 put_var_u64(b,inner.len()as u64);
 b.extend_from_slice(inner);
 #[cfg(debug_assertions)]
 { decode_server(b)?; }
 Ok(())
}
pub fn rejected(epoch:u64,sequence:u64,reason:u8)->Vec<u8>{let mut b=base(130,32);putq(&mut b,8,epoch);putq(&mut b,16,sequence);b[24]=reason;b}
pub fn decode_server(b:&[u8])->Result<ServerFrame<'_>,&'static str>{match header(b)?{
 128 if b.len()>=96=>{let count=d(b,88)as usize;if count>MAX_TARGETS||b.len()!=96+count*8||b[92..96]!=[0;4]||q(b,72)==0{return Err("battle welcome bounds");}let (epoch,actor,instance,map)=wire::decode_welcome_fields(&b[..72])?;let targets=(0..count).map(|i|entity(b,96+i*8)).collect::<Vec<_>>();for(i,t)in targets.iter().enumerate(){if targets[..i].contains(t){return Err("duplicate target");}}Ok(ServerFrame::Welcome(Welcome{epoch,actor,instance,map,stream:q(b,72),owner:entity(b,80),targets}))},
 129 if b.len()>=OWNER_HEADER&&b.len()<=MAX_OWNER=>{if b[34..36]!=[0;2]||d(b,44)as usize!=b.len()-OWNER_HEADER||q(b,8)>q(b,16)||q(b,36)>q(b,16){return Err("battle owner metadata");}let phase=decode_phase(b[32])?;let target=match b[33]{0 if b[24..32]==[0;8]=>None,1=>Some(entity(b,24)),_=>return Err("battle target")};let inner=&b[OWNER_HEADER..];if !valid_inner_movement(inner){return Err("battle movement payload");}Ok(ServerFrame::Owner(Owner{retired:q(b,8),received:q(b,16),intent:q(b,36),target,phase},inner))},
 131 if b.len()>=11&&b.len()<=MAX_OWNER=>{
  let meta_byte=b[8];
  let phase=decode_phase(meta_byte&0x0F)?;
  let flags=meta_byte>>4;
  if flags>0b111{return Err("battle compact owner flags");}
  let mut at=9usize;
  let target=if flags&1!=0{
   if b.len()<19{return Err("battle compact owner target");}
   let t=entity(b,at);at+=8;Some(t)
  }else{None};
  let received=read_var_u64(b,&mut at)?;
  let retired=if flags&2!=0{received}else{let gap=read_var_u64(b,&mut at)?;if gap==0{return Err("battle compact retired");}received.checked_sub(gap).ok_or("battle compact retired")?};
  let intent=if flags&4!=0{received}else{let gap=read_var_u64(b,&mut at)?;if gap==0{return Err("battle compact intent");}received.checked_sub(gap).ok_or("battle compact intent")?};
  let inner_len=usize::try_from(read_var_u64(b,&mut at)?).map_err(|_|"battle compact inner")?;
  if inner_len>wire::MAX_STATE||b.len()!=at+inner_len{return Err("battle compact owner bounds");}
  let inner=&b[at..];
  if !valid_inner_movement(inner){return Err("battle movement payload");}
  Ok(ServerFrame::Owner(Owner{retired,received,intent,target,phase},inner))
 },
 130 if b.len()==32&&q(b,8)!=0&&q(b,16)!=0&&b[24]>0&&b[25..32]==[0;7]=>Ok(ServerFrame::Rejected{epoch:q(b,8),sequence:q(b,16),reason:b[24]}),
 _=>Err("battle server frame"),
}}

#[cfg(test)]
mod tests{
 use super::*;
 use infinite_runtime::Input;

 #[test]
 fn extended_40b_commands_roundtrip_zero_bloat_and_preserve_legacy_compatibility(){
  let cases=[
   ExtendedBattleInput::Runtime(BattleInput::Move(Input::Direction{x:-16000,y:24000})),
   ExtendedBattleInput::Runtime(BattleInput::Attack(EntityId{index:42,generation:7})),
   ExtendedBattleInput::Runtime(BattleInput::Skill(305)),
   ExtendedBattleInput::CastPoint{skill_id:1024,flags:0x03,aim_x:-1104,aim_y:8192},
   ExtendedBattleInput::CastDirection{skill_id:512,flags:0x81,dx:-32000,dy:12345},
   ExtendedBattleInput::CastEntity{skill_id:777,flags:0x05,target:EntityId{index:900_001,generation:99}},
   ExtendedBattleInput::Charge{skill_id:888,flags:0x10,action:ChargeAction::Start,aim_x:4096,aim_y:-2048},
   ExtendedBattleInput::Charge{skill_id:888,flags:0x00,action:ChargeAction::Cancel,aim_x:0,aim_y:0},
   ExtendedBattleInput::Charge{skill_id:888,flags:0x11,action:ChargeAction::Fire,aim_x:5555,aim_y:6666},
  ];
  for (i,input) in cases.into_iter().enumerate(){
   let cmd=ExtendedCommand{epoch:9,sequence:(i as u64)+1,revision:3,input};
   let wire=extended_command(cmd).unwrap();
   assert_eq!(wire.len(),COMMAND_BYTES,"all NB01 commands must stay exact 40B");
   assert_eq!(decode_extended_command(&wire).unwrap(),cmd);
   if let ExtendedBattleInput::Runtime(rt)=input{
    let leg=decode_command(&wire).unwrap();
    assert_eq!(leg,Command{epoch:cmd.epoch,sequence:cmd.sequence,revision:cmd.revision,input:rt});
   }else{
    assert!(decode_command(&wire).is_err(),"legacy decoder must reject extended kinds cleanly");
   }
  }
  assert!(extended_command(ExtendedCommand{
   epoch:1,sequence:1,revision:0,
   input:ExtendedBattleInput::CastDirection{skill_id:1,flags:0,dx:0,dy:0},
  }).is_err());
  let mut bad_dir=extended_command(ExtendedCommand{
   epoch:1,sequence:1,revision:0,
   input:ExtendedBattleInput::CastDirection{skill_id:1,flags:0,dx:100,dy:0},
  }).unwrap();
  bad_dir[32]=1;
  assert!(decode_extended_command(&bad_dir).is_err());
 }
}
