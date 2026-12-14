//! Bounded ACK-based lossless movement-state compression. This transports the
//! exact NM04 state; it does not quantize positions or omit route progress.
use std::{collections::VecDeque,sync::Arc};
use crate::wire::{MAX_STATE,STATE_HEADER};
pub const HISTORY:usize=128;
const HEADER:usize=40;
const COMPACT_HEADER:usize=8;
fn q(b:&[u8],at:usize)->u64{u64::from_le_bytes(b[at..at+8].try_into().unwrap())}
fn d(b:&[u8],at:usize)->u32{u32::from_le_bytes(b[at..at+4].try_into().unwrap())}
#[inline]
fn put_var_u64(out:&mut Vec<u8>,mut n:u64){
    while n>=128{out.push(((n as u8)&127)|128);n>>=7;}
    out.push(n as u8);
}
#[inline]
fn read_var_u64(b:&[u8],at:&mut usize)->Result<u64,&'static str>{
    let mut v=0u64;
    for i in 0..10{
        let byte=*b.get(*at).ok_or("compact delta eof")?;
        *at+=1;
        if i==9&&byte>1{return Err("compact delta varint");}
        v|=u64::from(byte&127)<<(i*7);
        if byte<128{
            if i>0&&byte==0{return Err("compact delta non-canonical");}
            return Ok(v);
        }
    }
    Err("compact delta varint")
}
#[inline]
fn read_var_u32(b:&[u8],at:&mut usize)->Result<u32,&'static str>{
    u32::try_from(read_var_u64(b,at)?).map_err(|_|"compact delta u32")
}
fn identity(b:&[u8])->Result<(u64,u64),&'static str>{
    if b.len()<STATE_HEADER||b.len()>MAX_STATE||b.len()%4!=0||&b[..8]!=b"NM04\x81\0\0\0"||q(b,8)==0{return Err("full state shape");}Ok((q(b,8),q(b,16)))
}
#[derive(Default)]
pub struct StateHistory{states:VecDeque<Arc<[u8]>>}
impl StateHistory{
    pub fn clear(&mut self){self.states.clear();}
    pub fn retained_bytes(&self)->usize{self.states.iter().map(|s|s.len()).sum()}
    pub fn len(&self)->usize{self.states.len()}
    pub fn is_empty(&self)->bool{self.states.is_empty()}
    fn find(&self,epoch:u64,tick:u64)->Option<&Arc<[u8]>>{self.states.iter().rev().find(|s|q(s,8)==epoch&&q(s,16)==tick)}
    /// Commit only after a successful send or validated replica application.
    pub fn commit(&mut self,state:Arc<[u8]>)->Result<(),&'static str>{
        let(epoch,tick)=identity(&state)?;
        if let Some(last)=self.states.back(){if epoch!=q(last,8)||tick<q(last,16){return Err("state history order");}if tick==q(last,16){return if last.as_ref()==state.as_ref(){Ok(())}else{Err("state history conflict")};}}
        if self.states.len()==HISTORY{self.states.pop_front();}self.states.push_back(state);Ok(())
    }
    pub fn expand(&self,packet:&[u8])->Result<Arc<[u8]>,&'static str>{
        if packet.get(4)==Some(&129){identity(packet)?;return Ok(packet.into());}
        if packet.get(4)==Some(&133){
            if packet.len()<COMPACT_HEADER||packet.len()>MAX_STATE||&packet[..6]!=b"NM04\x85\0"{return Err("compact delta header");}
            let mask_len=u16::from_le_bytes(packet[6..8].try_into().unwrap())as usize;
            let mut at=COMPACT_HEADER;
            let epoch=read_var_u64(packet,&mut at)?;
            let base_tick=read_var_u64(packet,&mut at)?;
            let dt_tick=read_var_u64(packet,&mut at)?;
            if epoch==0||dt_tick==0{return Err("compact delta identity");}
            let tick=base_tick.checked_add(dt_tick).ok_or("compact delta tick")?;
            let len=read_var_u32(packet,&mut at)?as usize;
            if len<STATE_HEADER||len>MAX_STATE||len%4!=0{return Err("compact delta shape");}
            let words=len/4;
            if mask_len!=(words+7)/8||packet.len()<at+mask_len{return Err("compact delta mask");}
            let mask=&packet[at..at+mask_len];
            at+=mask_len;
            if words%8!=0&&mask[mask_len-1]>>(words%8)!=0{return Err("compact delta mask padding");}
            let base=self.find(epoch,base_tick).ok_or("delta baseline missing")?;
            let mut full=vec![0;len];
            let copy=len.min(base.len());
            full[..copy].copy_from_slice(&base[..copy]);
            for i in 0..words{
                if mask[i/8]&(1<<(i%8))!=0{
                    if let Some(bw)=base.get(i*4..i*4+4){
                        let old_u=u32::from_le_bytes(bw.try_into().unwrap());
                        let zz=read_var_u32(packet,&mut at)?;
                        let diff=((zz>>1)as i32)^-((zz&1)as i32);
                        let new_u=old_u.wrapping_add(diff as u32);
                        full[i*4..i*4+4].copy_from_slice(&new_u.to_le_bytes());
                    }else{
                        let ext=packet.get(at..at+4).ok_or("compact delta extension eof")?;
                        full[i*4..i*4+4].copy_from_slice(ext);
                        at+=4;
                    }
                }else if i*4>=base.len(){
                    return Err("delta extension missing");
                }
            }
            if at!=packet.len(){return Err("compact delta trailing");}
            if identity(&full)?!=(epoch,tick){return Err("delta identity");}
            return Ok(full.into());
        }
        if packet.len()<HEADER||packet.len()>MAX_STATE||&packet[..8]!=b"NM04\x83\0\0\0"{return Err("delta header");}
        let(epoch,base_tick,tick)=(q(packet,8),q(packet,16),q(packet,24));
        let len=d(packet,32)as usize;let words=u16::from_le_bytes(packet[36..38].try_into().unwrap())as usize;
        let mask_len=u16::from_le_bytes(packet[38..40].try_into().unwrap())as usize;
        if len<STATE_HEADER||len>MAX_STATE||len%4!=0||words!=len/4||mask_len!=(words+7)/8||packet.len()<HEADER+mask_len||tick<=base_tick{return Err("delta shape");}
        let mask=&packet[HEADER..HEADER+mask_len];if words%8!=0&&mask[mask_len-1]>>(words%8)!=0{return Err("delta mask padding");}
        let changed:usize=mask.iter().map(|v|v.count_ones()as usize).sum();if packet.len()!=HEADER+mask_len+changed*4{return Err("delta body length");}
        let base=self.find(epoch,base_tick).ok_or("delta baseline missing")?;let mut full=vec![0;len];let copy=len.min(base.len());full[..copy].copy_from_slice(&base[..copy]);let mut at=HEADER+mask_len;
        for i in 0..words{if mask[i/8]&(1<<(i%8))!=0{full[i*4..i*4+4].copy_from_slice(&packet[at..at+4]);at+=4;}else if i*4>=base.len(){return Err("delta extension missing");}}
        if identity(&full)?!=(epoch,tick){return Err("delta identity");}Ok(full.into())
    }
}
/// Read the ACK identity of an already encoded server state without
/// expanding a delta. Header inspection only, not a client packet validator.
pub fn sent_identity(packet: &[u8]) -> Option<(u64, u64)> {
    if packet.len() < COMPACT_HEADER || !packet.starts_with(b"NM04") { return None; }
    match packet[4] {
        129 => identity(packet).ok(),
        131 if packet.len() >= HEADER => Some((q(packet, 8), q(packet, 24))),
        133 => {
            let mut at = COMPACT_HEADER;
            let epoch = read_var_u64(packet, &mut at).ok()?;
            let base = read_var_u64(packet, &mut at).ok()?;
            let delta = read_var_u64(packet, &mut at).ok()?;
            Some((epoch, base.checked_add(delta)?))
        }
        _ => None,
    }
}

#[derive(Default)]
pub struct StateEncoder{history:StateHistory,ack:Option<(u64,u64)>}
impl StateEncoder{
    pub fn retained_bytes(&self)->usize{self.history.retained_bytes()}
    pub fn acknowledge(&mut self,epoch:u64,tick:u64)->Result<(),&'static str>{
        self.acknowledge_sample_us(epoch,tick).map(|_| ())
    }
    /// Only a newly confirmed, retained NM04 baseline yields its server clock.
    /// Delayed duplicates can still acknowledge a baseline, but never resample it.
    pub fn acknowledge_sample_us(&mut self,epoch:u64,tick:u64)->Result<Option<u64>,&'static str>{
        if self.ack==Some((epoch,tick)){return Ok(None);}
        if self.ack.is_some_and(|(e,t)|e!=epoch||tick<t){return Err("delta ACK not retained/sent");}
        let state=self.history.find(epoch,tick).ok_or("delta ACK not retained/sent")?;
        let sample_us=q(state,76);
        self.ack=Some((epoch,tick));Ok(Some(sample_us))
    }
    pub fn commit_sent(&mut self,state:Arc<[u8]>)->Result<(),&'static str>{self.history.commit(state)}
    /// An evicted/unconfirmed baseline always falls back to a standalone state.
    pub fn encode(&self,full:&[u8])->Result<Vec<u8>,&'static str>{
        let(epoch,tick)=identity(full)?;
        let Some((ack_epoch,base_tick))=self.ack else{return Ok(full.to_vec());};
        let Some(base)=self.history.find(ack_epoch,base_tick)else{return Ok(full.to_vec());};
        if ack_epoch!=epoch||base_tick>=tick{return Ok(full.to_vec());}
        let words=full.len()/4;let mask_len=(words+7)/8;let mut out=vec![0;HEADER+mask_len];out[..8].copy_from_slice(b"NM04\x83\0\0\0");
        out[8..16].copy_from_slice(&epoch.to_le_bytes());out[16..24].copy_from_slice(&base_tick.to_le_bytes());out[24..32].copy_from_slice(&tick.to_le_bytes());out[32..36].copy_from_slice(&(full.len()as u32).to_le_bytes());out[36..38].copy_from_slice(&(words as u16).to_le_bytes());out[38..40].copy_from_slice(&(mask_len as u16).to_le_bytes());
        for (i,word)in full.chunks_exact(4).enumerate(){if base.get(i*4..i*4+4)!=Some(word){out[HEADER+i/8]|=1<<(i%8);out.extend_from_slice(word);}}
        Ok(if out.len()<full.len(){out}else{full.to_vec()})
    }
    /// Bandwidth 2.0 compact lossless word-diff delta (`NM04\x85`): varint header +
    /// ZigZag u32 word differences against the acknowledged baseline.
    pub fn encode_compact(&self,full:&[u8])->Result<Vec<u8>,&'static str>{
        let mut out=Vec::new();
        self.encode_compact_into(full,&mut out)?;
        Ok(out)
    }

    /// Zero-allocation variant of [`Self::encode_compact`] reusing `out`'s buffer capacity.
    pub fn encode_compact_into(&self,full:&[u8],out:&mut Vec<u8>)->Result<(),&'static str>{
        out.clear();
        let(epoch,tick)=identity(full)?;
        let Some((ack_epoch,base_tick))=self.ack else{out.extend_from_slice(full);return Ok(());};
        let Some(base)=self.history.find(ack_epoch,base_tick)else{out.extend_from_slice(full);return Ok(());};
        if ack_epoch!=epoch||base_tick>=tick{out.extend_from_slice(full);return Ok(());}
        let words=full.len()/4;
        let mask_len=(words+7)/8;
        let est=COMPACT_HEADER+12+mask_len+24;
        if out.capacity()<est{out.reserve(est-out.capacity());}
        out.extend_from_slice(b"NM04\x85\0");
        out.extend_from_slice(&(mask_len as u16).to_le_bytes());
        put_var_u64(out,epoch);
        put_var_u64(out,base_tick);
        put_var_u64(out,tick-base_tick);
        put_var_u64(out,full.len()as u64);
        let mask_at=out.len();
        out.resize(mask_at+mask_len,0);
        for(i,word)in full.chunks_exact(4).enumerate(){
            if let Some(bw)=base.get(i*4..i*4+4){
                if bw!=word{
                    out[mask_at+i/8]|=1<<(i%8);
                    let old_u=u32::from_le_bytes(bw.try_into().unwrap());
                    let new_u=u32::from_le_bytes(word.try_into().unwrap());
                    let diff=(new_u.wrapping_sub(old_u))as i32;
                    let zz=((diff<<1)^(diff>>31))as u32;
                    put_var_u64(out,u64::from(zz));
                }
            }else{
                out[mask_at+i/8]|=1<<(i%8);
                out.extend_from_slice(word);
            }
        }
        if out.len()>=full.len(){
            out.clear();
            out.extend_from_slice(full);
        }
        Ok(())
    }
}

#[test]
fn timing_only_for_advancing_retained_ack() {
    let mut encoder = StateEncoder::default();
    for tick in 1u64..=3 {
        let mut state = vec![0; STATE_HEADER];
        state[..8].copy_from_slice(b"NM04\x81\0\0\0");
        state[8..16].copy_from_slice(&7u64.to_le_bytes());
        state[16..24].copy_from_slice(&tick.to_le_bytes());
        state[76..84].copy_from_slice(&(tick * 50_000).to_le_bytes());
        encoder.commit_sent(state.into()).unwrap();
    }
    assert!(encoder.acknowledge_sample_us(8, 2).is_err());
    assert!(encoder.acknowledge_sample_us(7, 4).is_err());
    assert_eq!(encoder.acknowledge_sample_us(7, 2), Ok(Some(100_000)));
    assert_eq!(encoder.acknowledge_sample_us(7, 2), Ok(None));
    assert!(encoder.acknowledge_sample_us(7, 1).is_err());
    assert_eq!(encoder.acknowledge_sample_us(7, 3), Ok(Some(150_000)));
}

#[test]
fn ack_identity_is_consistent_across_the_three_state_encodings() {
    let mut sender = StateEncoder::default();
    let mut state = vec![0; STATE_HEADER];
    state[..8].copy_from_slice(b"NM04\x81\0\0\0");
    state[8..16].copy_from_slice(&257u64.to_le_bytes());
    state[16..24].copy_from_slice(&301u64.to_le_bytes());
    sender.commit_sent(state.clone().into()).unwrap();
    sender.acknowledge(257, 301).unwrap();
    state[16..24].copy_from_slice(&600u64.to_le_bytes());
    let delta = sender.encode(&state).unwrap();
    let compact = sender.encode_compact(&state).unwrap();
    assert_eq!((delta[4], compact[4]), (131, 133));
    for packet in [state, delta, compact] {
        assert_eq!(sent_identity(&packet), Some((257, 600)));
        assert_eq!(sent_identity(&packet[..8]), None);
    }
}
