//! World serving deadlines start at the *send* instant of a successful
//! quorum round. A delayed response must never extend an expired proof.
use super::*;
use std::time::{Instant,SystemTime};

const WINDOW:Duration=Duration::from_millis(2700);
const _:()=assert!(WINDOW.as_millis()<replica::QUIET.as_millis());

#[derive(Clone,Copy)]
pub(super) struct Start(Instant,SystemTime);
impl Start {
    pub fn now()->Self { Self(Instant::now(),SystemTime::now()) }
    fn fresh(self)->bool {
        self.0.elapsed()<WINDOW && self.1.elapsed().is_ok_and(|elapsed| elapsed<WINDOW)
    }
}

pub(crate) struct Fence {
    live:AtomicBool,
    proof:Option<Mutex<Start>>,
    published:AtomicBool,
}
impl Fence {
    pub(super) fn new(layout:Layout,at:Start)->Self {
        Self { live:AtomicBool::new(true),proof:(layout==Layout::World).then(||Mutex::new(at)),
            published:AtomicBool::new(layout!=Layout::World) }
    }
    pub(super) fn renew(&self,at:Start)->bool {
        if let Some(clock)=&self.proof {
            let mut last=clock.lock().unwrap();
            if !last.fresh() || !at.fresh() { self.revoke(); }
            *last=at;
        }
        self.live.load(Ordering::Acquire)
    }
    pub(crate) fn valid(&self)->bool {
        if self.proof.as_ref().is_some_and(|clock|!clock.lock().unwrap().fresh()) { self.revoke(); }
        self.live.load(Ordering::Acquire)
    }
    pub(super) fn revoke(&self) { self.live.store(false,Ordering::Release); }
    pub(super) fn publish(&self) { self.published.store(true,Ordering::Release); }
    pub(crate) fn ready(&self)->bool { self.published.load(Ordering::Acquire) && self.valid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paused_world_cannot_be_revived_by_delayed_proof() {
        let fence=Fence::new(Layout::World,Start::now());
        assert!(!fence.ready());
        fence.publish();
        assert!(fence.ready());
        assert!(!fence.renew(Start(Instant::now()-replica::QUIET,SystemTime::now())));
        assert!(!fence.renew(Start::now()));
        assert!(!fence.ready());
    }
}
