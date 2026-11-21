//! Versioned presentation ABI, shared by native tests and the WASM export.
//! BE02/BE03: eight-byte header and 64-byte records. BE03 permits treatment kind8,
//! with skill at offset44; old-only batches retain BE02. This is not game state.
use infinite_core::{CombatFeedback,CombatFeedbackKind as K};
pub const RECORD_BYTES:usize=64;
fn u32_at(out:&mut[u8],at:usize,n:u32){out[at..at+4].copy_from_slice(&n.to_le_bytes());}
fn u64_at(out:&mut[u8],at:usize,n:u64){out[at..at+8].copy_from_slice(&n.to_le_bytes());}
pub fn encode(events:&[CombatFeedback],out:&mut Vec<u8>){
    out.clear();out.resize(8+events.len()*RECORD_BYTES,0);out[..4].copy_from_slice(b"BE\x02\0");u32_at(out,4,events.len()as u32);
    if events.iter().any(|e|matches!(e.kind,K::Treatment{..})){out[2]=3;}
    for(i,e)in events.iter().enumerate(){
        let at=8+i*RECORD_BYTES;u64_at(out,at,e.tick.0);
        for(offset,id)in [(8,e.attacker),(16,e.target)]{u32_at(out,at+offset,id.index);u32_at(out,at+offset+4,id.generation);}
        let(kind,a,b)=match e.kind{
            K::WindupStarted{started_at,hit_at}=>(1,started_at.0,hit_at.0),
            K::WindupCancelled{started_at}=>(2,started_at.0,0),
            K::Hit{damage,remaining}=>(3,u64::from(damage),u64::from(remaining)),
            K::Ended(reason)=>(4,reason as u64,0),
            K::ReflectedHit{damage,remaining}=>(5,u64::from(damage),u64::from(remaining)),
            K::Treatment{amount,remaining,..}=>(8,u64::from(amount),u64::from(remaining)),
            K::ControlApplied{move_bps,expires_at,..}=>(6,u64::from(move_bps),expires_at.0),
            K::ControlEnded{reason,..}=>(7,match reason{infinite_core::EffectEnd::Completed=>0,infinite_core::EffectEnd::Expired=>1,infinite_core::EffectEnd::Manual=>2,infinite_core::EffectEnd::SourceGone=>3,infinite_core::EffectEnd::TargetDepleted=>4,infinite_core::EffectEnd::ResourceDepleted=>5,infinite_core::EffectEnd::StateUnavailable=>6,infinite_core::EffectEnd::PolicyDenied=>7},0),
        };
        u32_at(out,at+24,kind);u64_at(out,at+28,a);u64_at(out,at+36,b);
        if let K::ControlApplied{effect,kind,..}|K::ControlEnded{effect,kind,..}=e.kind{
            u32_at(out,at+44,effect.0.index);u32_at(out,at+48,effect.0.generation);u32_at(out,at+52,kind as u32);
        }
        if let K::Treatment{skill,..}=e.kind{u32_at(out,at+44,u32::from(skill));}
    }
}
