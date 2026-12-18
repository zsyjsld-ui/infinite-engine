//! Integer action deadlines for applications with externally authorized casts.
//! The clock unit is chosen by the application (e.g. 1 ms ingress ticks); it is
//! independent of the movement step. No timer, automatic attack, or MP debit.
use crate::Tick;
use std::num::NonZeroU32;
pub const MAX_CADENCE_SKILLS:usize=32;
pub const MAX_CADENCE_GROUPS:usize=16;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CadenceGrace {pub maximum:u32,pub divisor:NonZeroU32}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CadenceTiming {pub cooldown:u32,pub recovery:Option<(u16,u32)>}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CadenceDeadline {pub key:u16,pub ready:Tick,pub duration:u32}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CadenceReadiness {pub cooldown:bool,pub recovery:bool}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CadenceError {SkillCapacity,GroupCapacity,TimeOverflow}
#[derive(Clone)]
pub struct ActionCadence {
    grace:CadenceGrace,last_skill:Option<u16>,last_accepted:Tick,
    cooldowns:Vec<CadenceDeadline>,recoveries:Vec<CadenceDeadline>,original_ready:Vec<(u16,Tick)>,
}
impl ActionCadence {
    pub fn new(grace:CadenceGrace)->Self {Self{grace,last_skill:None,last_accepted:Tick(0),cooldowns:Vec::new(),recoveries:Vec::new(),original_ready:Vec::new()}}
    /// Adjust only pending skill timers. Callers provide the permitted reduction and
    /// minimum duration relative to the original acceptance, even on repeated uses.
    pub fn reduce_pending(&mut self, now:Tick, mut limits:impl FnMut(u16,u32,u64)->Option<(u64,u32)>) {
        for slot in &mut self.cooldowns {
            if slot.ready<=now {continue;}
            let Some((cut,min_duration))=limits(slot.key,slot.duration,slot.ready.0-now.0) else {continue};
            if cut==0 || min_duration>=slot.duration {continue;}
            let original=match self.original_ready.iter().find(|r|r.0==slot.key) {
                Some(row)=>row.1,
                None=>{self.original_ready.push((slot.key,slot.ready));slot.ready}
            };
            let floor=original.0.saturating_sub(u64::from(slot.duration.saturating_sub(min_duration)));
            slot.ready=Tick(slot.ready.0.saturating_sub(cut).max(now.0).max(floor).min(slot.ready.0));
        }
    }
    /// Restore a trusted offline ledger. A new simulation clock subtracts
    /// the old origin from deadlines without granting extra casts.
    pub fn from_snapshot(
        grace: CadenceGrace, last_skill: Option<u16>, last_accepted: Tick,
        mut cooldowns: Vec<CadenceDeadline>, mut recoveries: Vec<CadenceDeadline>,
        origin: Tick,
    ) -> Option<Self> {
        fn unique(rows: &[CadenceDeadline]) -> bool {
            rows.iter().enumerate().all(|(i, row)| rows[..i].iter().all(|r| row.key != r.key))
        }
        if cooldowns.len() > MAX_CADENCE_SKILLS || recoveries.len() > MAX_CADENCE_GROUPS
            || !unique(&cooldowns) || !unique(&recoveries)
            || last_skill.is_some_and(|skill| !cooldowns.iter().any(|c| c.key == skill))
            || (last_skill.is_none() && (!cooldowns.is_empty() || !recoveries.is_empty()))
        {
            return None;
        }
        for row in cooldowns.iter_mut().chain(&mut recoveries) {
            row.ready.0 = row.ready.0.saturating_sub(origin.0);
        }
        Some(Self {
            grace, last_skill, last_accepted: Tick(last_accepted.0.saturating_sub(origin.0)),
            cooldowns, recoveries, original_ready: Vec::new(),
        })
    }
    pub fn grace(&self)->CadenceGrace{self.grace}
    pub fn last_skill(&self)->Option<u16>{self.last_skill}
    pub fn last_accepted(&self)->Tick{self.last_accepted}
    pub fn cooldowns(&self)->&[CadenceDeadline]{&self.cooldowns}
    pub fn recoveries(&self)->&[CadenceDeadline]{&self.recoveries}
    /// The minimum cooldown after a reduction still refers to the initial cast.
    pub fn original_deadlines(&self) -> &[(u16, Tick)] { &self.original_ready }
    pub fn with_original_deadlines(mut self, mut rows: Vec<(u16, Tick)>, origin: Tick) -> Option<Self> {
        if rows.len() > self.cooldowns.len() { return None; }
        for i in 0..rows.len() {
            let (key, original) = rows[i];
            let slot = self.cooldowns.iter().find(|s| s.key == key)?;
            let ready = original.0.saturating_sub(origin.0);
            if ready < slot.ready.0 || ready - slot.ready.0 > u64::from(slot.duration)
                || rows[..i].iter().any(|r| r.0 == key) { return None; }
            rows[i].1 = Tick(ready);
        }
        self.original_ready = rows;
        Some(self)
    }
    fn allowance(&self,duration:u32)->u64{u64::from(self.grace.maximum.min(duration/self.grace.divisor.get()))}
    fn ready(&self,slot:Option<&CadenceDeadline>,now:Tick)->bool {
        slot.is_none_or(|s|now>=s.ready||s.ready.0-now.0<=self.allowance(s.duration))
    }
    pub fn readiness(&self,skill:u16,timing:CadenceTiming,now:Tick)->CadenceReadiness {
        CadenceReadiness{cooldown:self.ready(self.cooldowns.iter().find(|s|s.key==skill),now),
            recovery:timing.recovery.is_none_or(|(key,_)|self.ready(self.recoveries.iter().find(|s|s.key==key),now))}
    }
    fn next(&self,old:Option<&CadenceDeadline>,duration:u32,now:Tick)->Result<Tick,CadenceError> {
        let anchor=old.filter(|s|s.ready>now&&s.ready.0-now.0<=self.allowance(s.duration)).map_or(now,|s|s.ready);
        anchor.0.checked_add(u64::from(duration)).map(Tick).ok_or(CadenceError::TimeOverflow)
    }
    /// The application has already authorized the action, including any explicit
    /// recovery-cancel policy. This method does not itself grant permission.
    /// All capacities/deadlines preflight before changing the ledger.
    pub fn accept_authorized(&mut self,skill:u16,timing:CadenceTiming,now:Tick)->Result<(),CadenceError> {
        let cd=self.cooldowns.iter().position(|s|s.key==skill);
        if cd.is_none()&&self.cooldowns.len()>=MAX_CADENCE_SKILLS{return Err(CadenceError::SkillCapacity)}
        let next=self.next(cd.map(|i|&self.cooldowns[i]),timing.cooldown,now)?;
        let recovery=if let Some((key,duration))=timing.recovery.filter(|(_,d)|*d>0){
            let index=self.recoveries.iter().position(|s|s.key==key);
            if index.is_none()&&self.recoveries.len()>=MAX_CADENCE_GROUPS{return Err(CadenceError::GroupCapacity)}
            let ready=self.next(index.map(|i|&self.recoveries[i]),duration,now)?;
            Some((index,CadenceDeadline{key,ready,duration}))
        }else{None};
        let value=CadenceDeadline{key:skill,ready:next,duration:timing.cooldown};
        if !self.original_ready.is_empty(){self.original_ready.retain(|r|r.0!=skill);}
        if let Some(i)=cd{self.cooldowns[i]=value}else{self.cooldowns.push(value)}
        if let Some((index,value))=recovery{if let Some(i)=index{self.recoveries[i]=value}else{self.recoveries.push(value)}}
        self.last_skill=Some(skill);self.last_accepted=now;Ok(())
    }
}
