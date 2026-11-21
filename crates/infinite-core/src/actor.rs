//! Shared nearby Actor schema. Presentation identity is never an account ID,
//! permission grant, or substitute for authoritative life/health checks.
use std::num::NonZeroU32;
use crate::{ComponentError,ComponentFields,ComponentKey,ComponentKind,ComponentRecord,ComponentScope};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u32)]
pub enum ActorKind { Npc=1, Player=2, Summon=3 }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u32)]
pub enum ActorPhase { Appearing=1, Active=2 }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ActorState {
    Player{online:bool},
    Npc{species:NonZeroU32,ordinal:u32,group:u64},
    Summon{species:NonZeroU32,phase:ActorPhase},
}
impl ActorState {
    pub fn kind(self)->ActorKind{match self{Self::Player{..}=>ActorKind::Player,Self::Npc{..}=>ActorKind::Npc,Self::Summon{..}=>ActorKind::Summon}}
    /// A local selection candidate only. Health/visibility and the server's
    /// current policy still decide whether an attack can actually happen.
    pub fn selectable(self)->bool{!matches!(self,Self::Player{online:false}|Self::Summon{phase:ActorPhase::Appearing,..})}
    pub fn record(self)->ComponentRecord{
        let fields=match self{
            Self::Player{online}=>ComponentFields::from_words(&[2,0,0,0,0,2,u32::from(online)]),
            Self::Npc{species,ordinal,group}=>ComponentFields::from_words(&[1,species.get(),ordinal,group as u32,(group>>32)as u32]),
            Self::Summon{species,phase}=>ComponentFields::from_words(&[3,species.get(),0,0,0,phase as u32]),
        }.expect("fixed Actor schema");
        ComponentRecord{key:ComponentKey{kind:ComponentKind::Actor,instance:0},scope:ComponentScope::Nearby,fields}
    }
    /// Fail closed on unknown classes, truncated or mixed schemas. The generic
    /// component transport can retain unknown data without classifying it.
    pub fn decode(record:&ComponentRecord)->Result<Self,ComponentError>{
        if record.key!= (ComponentKey{kind:ComponentKind::Actor,instance:0})||record.scope!=ComponentScope::Nearby{return Err(ComponentError::InvalidKind);}
        let f=record.fields;
        if f.reference_mask()!=0{return Err(ComponentError::InvalidField);}
        let word=|i|f.get(i).ok_or(ComponentError::InvalidField);
        Ok(match word(0)?{
            1 if f.mask()==0x1f=>Self::Npc{species:NonZeroU32::new(word(1)?).ok_or(ComponentError::InvalidField)?,ordinal:word(2)?,group:u64::from(word(3)?)|(u64::from(word(4)?)<<32)},
            2 if f.mask()==0x7f&&[1,2,3,4].into_iter().all(|i|f.get(i)==Some(0))&&word(5)?==2=>Self::Player{online:match word(6)?{0=>false,1=>true,_=>return Err(ComponentError::InvalidField)}},
            3 if f.mask()==0x3f&&[2,3,4].into_iter().all(|i|f.get(i)==Some(0))=>Self::Summon{species:NonZeroU32::new(word(1)?).ok_or(ComponentError::InvalidField)?,phase:match word(5)?{1=>ActorPhase::Appearing,2=>ActorPhase::Active,_=>return Err(ComponentError::InvalidField)}},
            _=>return Err(ComponentError::InvalidField),
        })
    }
}
