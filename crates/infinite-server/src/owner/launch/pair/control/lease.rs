//! A vote is exclusive for HOLD. The winner only uses a shorter interval
//! measured from *before* it sent the ballot. No wall clocks are compared.
//! On restart, refuse ALL votes for HOLD to cover the old process's grants.
use super::*;
pub(super) const HOLD:Duration=Duration::from_secs(4);
const USE:Duration=Duration::from_secs(2);
const RPC:Duration=Duration::from_millis(550);

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub(super) struct Term {pub id:u32,pub nonce:u64}

pub(super) struct Lease {
    quarantine:Instant,
    vote:Option<(Term,Instant)>,
    primary:Option<(Term,Instant)>,
    delay:Duration,
}

impl Lease {
    pub fn new(now:Instant,rank:u32,restart:bool)->Self {
        Self {quarantine:if restart {now+HOLD} else {now},vote:None,primary:None,
            delay:Duration::from_millis(700*u64::from(rank))}
    }
    pub fn holds(&self,t:Term,now:Instant)->bool {
        self.vote.is_some_and(|(owner,end)|owner==t && now<end)
    }
    pub fn leader(&self,now:Instant)->Option<Term> {
        let (t,end)=self.primary?;
        (now<end && self.holds(t,now)).then_some(t)
    }
    pub fn grant(&mut self,t:Term,now:Instant)->bool {
        if now<self.quarantine || self.vote.is_some_and(|(owner,end)|owner!=t && now<end) {return false}
        self.vote=Some((t,now+HOLD));
        true
    }
    pub fn publish(&mut self,t:Term,start:Instant,now:Instant)->bool {
        if !self.holds(t,now) || now>=start+USE {return false}
        self.primary=Some((t,start+USE));
        true
    }
    pub fn start(&mut self,now:Instant) {
        self.quarantine=self.quarantine.max(now);
    }

    fn campaign(&self,id:u32,now:Instant)->Option<Term> {
        let t=if let Some(t)=self.leader(now) {
            if t.id!=id {return None}
            t
        } else {
            let earliest=self.vote.map_or(self.quarantine,|(_,e)|e);
            if now<earliest+self.delay {return None}
            Term {id,nonce:getrandom::u64().ok()?}
        };
        Some(t)
    }
}

impl Control {
    pub(super) fn primary(&self)->Option<Term> {
        self.lease.lock().unwrap().leader(Instant::now())
    }

    async fn ask(&self,p:&Peer,action:&str,t:Term)->bool {
        matches!(tokio::time::timeout(RPC,p.control(self.id,action,&format!("{}/{}",t.id,t.nonce))).await,
            Ok(Ok(answer)) if answer=="yes")
    }

    async fn renew(&self,p:&Peer,t:Term,start:Instant) {
        if !self.ask(p,"vote",t).await {return}
        // Publish as soon as one other site votes. A slow third site must
        // neither delay this path nor cost a second connection timeout.
        {
            let mut lease=self.lease.lock().unwrap();
            let now=Instant::now();
            if now>=start+USE || !lease.grant(t,now) || !lease.publish(t,start,now) {return}
        }
        self.ask(p,"announce",t).await;
    }

    pub(super) async fn elect(&self) {
        let start=Instant::now();
        let Some(t)=self.lease.lock().unwrap().campaign(self.id,start) else {return};
        // Never keep renewing a self-vote in isolation. A returning former
        // leader must be able to vote for the incumbent.
        tokio::join!(self.renew(&self.peers[0],t,start),self.renew(&self.peers[1],t,start));
    }

    async fn witnessed(&self,t:Term)->bool {
        if t.id!=self.id {
            let Ok(leader)=self.peer(t.id) else {return false};
            return self.ask(leader,"witness",t).await
        }
        let a=self.ask(&self.peers[0],"witness",t);
        let b=self.ask(&self.peers[1],"witness",t);
        tokio::pin!(a,b);
        tokio::select! {
            yes=&mut a=>yes || b.await,
            yes=&mut b=>yes || a.await,
        }
    }

    // Check a second voter for each write. Recheck the original deadline
    // after file synchronization, immediately before publishing the rename.
    pub(super) async fn authorize(&self,t:Term)->Result<Instant,u16> {
        let deadline=Instant::now()+USE;
        if self.primary()!=Some(t) || !self.witnessed(t).await ||
            Instant::now()>=deadline || self.primary()!=Some(t) {return Err(503)}
        Ok(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grants_survive_stale_announcements_and_restart_quarantine() {
        let start=Instant::now();
        let a=Term {id:1,nonce:11};
        let b=Term {id:2,nonce:22};
        let mut vote=Lease::new(start,0,false);
        assert!(vote.grant(a,start));
        assert!(vote.publish(a,start,start));
        assert!(!vote.grant(b,start+USE));
        assert_eq!(vote.leader(start+USE),None);
        assert!(!vote.publish(a,start,start+USE));
        let mut restarted=Lease::new(start,0,true);
        assert!(!restarted.grant(b,start+USE));
        assert!(!restarted.grant(a,start+USE));
        assert!(restarted.grant(b,start+HOLD));
        assert!(!restarted.publish(a,start+HOLD,start+HOLD));
        assert!(vote.grant(b,start+HOLD));
        assert!(!vote.grant(a,start+HOLD));
    }
}
