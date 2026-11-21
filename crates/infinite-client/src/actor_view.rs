//! BA01 presentation ABI from the shared Rust Actor decoder, not raw word
//! positions reinterpreted independently in JavaScript. No account IDs.
use infinite_core::{ActorState,EntityId};
pub const RECORD_BYTES:usize=36;
pub fn encode(actors:&[(EntityId,ActorState)],out:&mut Vec<u8>){
    out.clear();out.resize(8+actors.len()*RECORD_BYTES,0);out[..4].copy_from_slice(b"BA\x01\0");
    out[4..8].copy_from_slice(&(actors.len()as u32).to_le_bytes());
    for (i,&(id,actor)) in actors.iter().enumerate(){
        let at=8+i*RECORD_BYTES;
        let (phase,online,species,ordinal,group)=match actor{
            ActorState::Player{online}=>(2,u32::from(online),0,0,0),
            ActorState::Npc{species,ordinal,group}=>(2,1,species.get(),ordinal,group),
            ActorState::Summon{species,phase}=>(phase as u32,1,species.get(),0,0),
        };
        let words=[id.index,id.generation,actor.kind()as u32,phase,online,species,ordinal,group as u32,(group>>32)as u32];
        for(j,word)in words.into_iter().enumerate(){out[at+j*4..at+j*4+4].copy_from_slice(&word.to_le_bytes());}
    }
}
