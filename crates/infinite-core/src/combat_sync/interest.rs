//! Per-recipient display projection. This runs after spatial/source
//! filtering and before reliable admission. Never change an issued baseline.
use super::*;

const HISTORY: usize = 12;
const HOLD_STEPS: u64 = 12;
const PERIOD: u64 = 4;

#[derive(Clone, Copy, Default)]
pub(super) struct Contacts {
    owner: Option<EntityId>,
    rows: [Option<(EntityId,u64)>; HISTORY],
    len: usize,
    overflow_until: u64,
    pub(super) urgent: bool,
}

impl Contacts {
    fn advance(&mut self, owner:EntityId, step:u64) {
        if self.owner!=Some(owner) { *self=Self{owner:Some(owner),..Default::default()}; }
        self.urgent=false;
        let mut keep=0;
        for i in 0..self.len {
            if self.rows[i].is_some_and(|(_,end)|end>=step) {
                self.rows[keep]=self.rows[i];
                keep+=1;
            }
        }
        self.len=keep;
    }
    fn add(&mut self, id:EntityId, step:u64) {
        let end=step.saturating_add(HOLD_STEPS);
        let slot=self.rows[..self.len].iter().position(|r|r.unwrap().0==id).unwrap_or(self.len);
        if slot==HISTORY {
            // A large area attack is more important than saving bytes.
            self.overflow_until=end;
        } else {
            self.rows[slot]=Some((id,end));
            self.len=self.len.max(slot+1);
        }
    }
    fn recent(&self,id:EntityId)->bool {
        self.owner==Some(id) || self.rows[..self.len].iter().any(|r|r.unwrap().0==id)
    }
}

impl CombatSyncSender {
    pub(crate) fn copy_priorities(&self, into:&mut Vec<EntityId>) {
        for row in &self.contacts.rows[..self.contacts.len] {
            if let Some((id,_))=row {into.push(*id);}
        }
    }
    pub(super) fn project(&mut self, frame:&CombatFrame, owner:Option<EntityId>,
        priorities:Option<&[EntityId]>, samples:&[(EntityId,bool)], rows:Option<&[(EntityId,usize)]>) -> Contacts {
        let Some(owner)=owner else {return Contacts::default();};
        let step=frame.serial;
        let mut contacts=self.contacts;
        contacts.advance(owner,step);
        // Scan the entire visible batch first, including attacks in both
        // directions. A target switch later in the batch protects earlier hits.
        for e in &self.feedback {
            if e.attacker==owner {contacts.add(e.target,step);}
            if e.target==owner {contacts.add(e.attacker,step);}
        }
        let Some(pins)=priorities else {return contacts;};
        if self.candidate.len()<crate::CombatConnections::CROWD_THRESHOLD || contacts.overflow_until>=step {
            return contacts;
        }
        let sampled=|id|samples.iter().any(|s|s.0==id);
        let related=|id|contacts.recent(id) || pins.contains(&id);
        let important=|a,b|related(a) || b==owner || (!sampled(b) && related(b));
        let visible=rows.unwrap_or(&self.visible.rows);
        let ordinary=|e:&CombatFeedback,started_at,hit_at| {
            let Ok(i)=visible.binary_search_by_key(&key(e.attacker),|&(id,_)|key(id)) else {return false;};
            let c=frame.states[visible[i].1];
            c.basic && c.state.windup==Some(WindupView{target:e.target,started_at,hit_at})
        };
        // Stagger connections. Replace short-lived bystander changes with
        // the latest valid snapshot relative to this connection's own state.
        // Keep a common release slot across changes in the node budget.
        // Only unrelated, noncritical loss and basic starts reach this gate.
        let period = if self.conserve_observers { PERIOD * 3 } else { PERIOD };
        let phase=step.wrapping_add(self.stream);
        let shared_due=phase%period==0;
        let mut urgent=false;
        let mut immediate=[owner;16];
        let mut used=0;
        self.feedback.retain(|e| {
            use CombatFeedbackKind::*;
            let keep=match e.kind {
                Hit{damage:1..,remaining:1..} if e.attacker!=e.target => important(e.attacker,e.target),
                WindupStarted{started_at,hit_at} => important(e.attacker,e.target) || !ordinary(e,started_at,hit_at),
                _ => true,
            };
            if keep {
                if matches!(e.kind, Hit{..}|Treatment{..}|ReflectedHit{..}) && !related(e.target) {
                    if used<immediate.len() {immediate[used]=e.target;used+=1;}
                }
                if matches!(e.kind,WindupStarted{started_at,hit_at} if !ordinary(e,started_at,hit_at))
                    || pins.contains(&e.attacker) || (pins.contains(&e.target) && !sampled(e.target)
                        && !matches!(e.kind,WindupCancelled{..})) {urgent=true;}
            }
            keep
        });
        let mut old=0;
        for (i,v) in self.candidate.iter_mut().enumerate() {
            while old<self.latest.len() && key(self.latest[old].entity)<key(v.entity) {old+=1;}
            let Some(before)=self.latest.get(old).filter(|b|b.entity==v.entity) else {continue;};
            if *before==*v {continue;}
            if related(v.entity) { urgent=true; continue; }
            // A single slow connection cannot absorb a whole crowd's HP
            // delta at once. Give each group its own refresh slot. First
            // sightings, personal contacts and critical transitions bypass it.
            let due = if self.spread_observers {
                phase % 20 == 5 * u64::from(v.entity.index % 4)
            } else { shared_due };
            if let Some(w)=v.windup {
                if !frame.states[visible[i].1].basic || important(v.entity,w.target) {
                    urgent=true;
                } else if before.windup!=Some(w) && !due {
                    // Never carry forward a cleared/cancelled windup.
                    v.windup=None;
                }
            }
            if let (Some(a),Some(b))=(before.health,v.health) {
                if a.maximum==b.maximum && b.current>0 && b.current<a.current && !sampled(v.entity) {
                    let crosses=a.current>a.maximum.get()/5 && b.current<=b.maximum.get()/5;
                    if !due && !crosses && used<immediate.len() && !immediate[..used].contains(&v.entity) {v.health=Some(a);}
                    else {urgent=true;}
                }
            }
            if due && *before!=*v {urgent=true;}
        }
        contacts.urgent=urgent;
        contacts
    }
}

#[cfg(test)]
mod tests;
