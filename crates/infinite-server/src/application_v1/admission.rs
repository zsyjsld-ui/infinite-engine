//! Per-account checks and the lifetime of one authenticated connection.
use crate::UnifiedEdgeConfig;
use std::net::IpAddr;
use std::sync::Arc;
use crate::multi_room_daemon::{AccountInboundPolicy, AccountInboundSession};

pub trait AdmissionV1: Send + Sync + 'static {
    type Session: SessionV1;
    fn allow_login(&self, account: u64) -> bool;
    fn allow_login_from(&self, account: u64, peer: IpAddr) -> bool;
    fn connection(self: Arc<Self>, account: u64) -> Self::Session;
}

pub trait SessionV1: Send + 'static {
    fn authenticated_peer(&mut self, peer: IpAddr);
    fn budget_exceeded(&mut self);
    fn accept(&mut self, frame: &[u8]) -> bool;
}

struct Policy<P>(Arc<P>);
struct Session<S>(S);

pub fn install_admission<P: AdmissionV1>(edge: &mut UnifiedEdgeConfig, policy: Arc<P>) {
    edge.account_inbound_policy = Some(Arc::new(Policy(policy)));
}

impl<P: AdmissionV1> AccountInboundPolicy for Policy<P> {
    fn allow_login(&self, account: u64) -> bool {
        self.0.allow_login(account)
    }
    fn allow_login_from(&self, account: u64, peer: IpAddr) -> bool {
        self.0.allow_login_from(account, peer)
    }
    fn connection(self: Arc<Self>, account: u64) -> Box<dyn AccountInboundSession> {
        Box::new(Session(Arc::clone(&self.0).connection(account)))
    }
}

impl<S: SessionV1> AccountInboundSession for Session<S> {
    fn authenticated_peer(&mut self, peer: IpAddr) {
        self.0.authenticated_peer(peer);
    }
    fn budget_exceeded(&mut self) {
        self.0.budget_exceeded();
    }
    fn accept(&mut self, frame: &[u8]) -> bool {
        self.0.accept(frame)
    }
}
