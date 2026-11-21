//! Target-wide controls use the existing ordered millisecond effect queue.
//! Two direct slots avoid scanning all buffs during movement or admission.
use super::*;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u8)]
pub enum ControlKind{Slow=0,Freeze=1,Stun=2,Paralysis=3,Petrify=4}
impl ControlKind{
    fn slot(self)->usize{usize::from(self!=Self::Slow)}
    pub const fn is_hard(self)->bool{!matches!(self,Self::Slow)}
    pub const fn locks_facing(self)->bool{matches!(self,Self::Freeze|Self::Petrify)}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ControlSpec{
    pub kind:ControlKind,pub duration_ms:NonZeroU32,
    /// Remaining movement speed, in basis points. Hard controls require zero.
    /// Application policy supplies its own minimum and duration limits.
    pub move_bps:u16,
}
impl ControlSpec{pub fn valid(self)->bool{if self.kind==ControlKind::Slow{self.move_bps>0&&self.move_bps<=10_000}else{self.move_bps==0}}}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct ControlState{pub hard_until:Option<Tick>,pub slow_until:Option<Tick>,pub move_bps:u16}
impl Default for ControlState{fn default()->Self{Self{hard_until:None,slow_until:None,move_bps:10_000}}}
impl World{
    /// Only overlapping controls merge. An expired effect cannot contribute its
    /// old strength, even if its expiration observation has not been drained.
    /// This layer has no PvP/faction rules and does not execute movement/cancel.
    pub fn apply_control_milliseconds(&mut self,source:EntityId,target:EntityId,spec:ControlSpec,now_ms:u64)->Result<EffectApplication,EffectError>{
        self.apply_control_milliseconds_with_bps(source,target,spec,now_ms,None)
    }
    pub fn apply_control_milliseconds_with_bps(&mut self,source:EntityId,target:EntityId,spec:ControlSpec,now_ms:u64,override_bps:Option<u16>)->Result<EffectApplication,EffectError>{
        if !spec.valid(){return Err(EffectError::InvalidEffect);}
        let now=self.effect_time(Some(now_ms))?;let row=self.effect_target(source,target)?;
        let scaled_duration=match override_bps{
            Some(bps)=>Self::scale_debuff_duration_with_bps(bps,spec.duration_ms)?,
            None=>self.scale_debuff_duration_at(row,spec.duration_ms)?,
        }.ok_or(EffectError::Immune)?;
        let candidate_expires=Tick(now_ms.checked_add(u64::from(scaled_duration.get())).ok_or(EffectError::TimeOverflow)?);
        let mut expires=candidate_expires;
        let slot=spec.kind.slot();let mut move_bps=spec.move_bps;
        let mut chosen_source=source;let mut chosen_kind=spec.kind;
        let old=self.effects.controls[row][slot];
        if let Some(id)=old{let task=self.effects.queue.get(id).expect("control slot");if task.value.expires>now{
            if let Payload::Control{kind:previous_kind,move_bps:previous}=task.value.payload{
                move_bps=move_bps.min(previous);
                if task.value.expires>candidate_expires
                    ||(task.value.expires==candidate_expires&&previous_kind.locks_facing()&&!spec.kind.locks_facing())
                {
                    chosen_source=task.value.source;
                    chosen_kind=previous_kind;
                }
            }
            expires=expires.max(task.value.expires);
        }}
        let value=Effect{target_status:true,source:chosen_source,target,key:0,expires,payload:Payload::Control{kind:chosen_kind,move_bps}};
        let (id,disposition)=if let Some(id)=old{
            let task=*self.effects.queue.get(id).unwrap();self.effects.check_work(Some((task.value,task.due)),value,expires)?;
            self.effects.queue.replace_value(id,value).unwrap();self.effects.queue.reschedule(id,expires).unwrap();(id,EffectDisposition::Extended)
        }else{
            self.effects.preflight_new(row,value)?;self.effects.check_work(None,value,expires)?;let id=self.effects.queue.schedule(expires,value).map_err(EffectError::Queue)?;
            self.effects.commit_work(None,Some(value));
            self.effects.targets[row].push(id);self.effects.controls[row][slot]=Some(id);(id,EffectDisposition::Added)
        };
        Ok(EffectApplication{id:EffectId(id),expires_at:expires,disposition})
    }
    pub fn control_state_milliseconds(&self,target:EntityId,now_ms:u64)->Result<ControlState,EffectError>{
        let now=self.effect_time(Some(now_ms))?;let row=self.dense_index(target).map_err(|_|EffectError::InvalidEntity)?;let mut state=ControlState::default();
        if let Some(controls)=self.effects.controls.get(row){
            for id in controls.iter().flatten(){let task=self.effects.queue.get(*id).expect("control slot");if task.value.expires<=now{continue;}
                if let Payload::Control{kind,move_bps}=task.value.payload{if kind==ControlKind::Slow{state.slow_until=Some(task.value.expires);if state.hard_until.is_none(){state.move_bps=move_bps;}}
                else{state.hard_until=Some(task.value.expires);state.move_bps=0;}}
            }
        }Ok(state)
    }
    pub fn active_hard_control_milliseconds(&self,target:EntityId,now_ms:u64)->Result<Option<(ControlKind,Tick)>,EffectError>{
        let now=self.effect_time(Some(now_ms))?;
        let row=self.dense_index(target).map_err(|_|EffectError::InvalidEntity)?;
        let Some(Some(id))=self.effects.controls.get(row).map(|c|c[1])else{return Ok(None);};
        let task=self.effects.queue.get(id).expect("hard control slot");
        if task.value.expires<=now{return Ok(None);}
        let Payload::Control{kind,..}=task.value.payload else{return Ok(None);};
        Ok(Some((kind,task.value.expires)))
    }
    pub fn is_facing_locked_milliseconds(&self,target:EntityId,now_ms:u64)->Result<bool,EffectError>{
        Ok(self.active_hard_control_milliseconds(target,now_ms)?.is_some_and(|(kind,_)|kind.locks_facing()))
    }
}
