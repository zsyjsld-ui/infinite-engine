//! A temporary WebTransport input path for an already admitted WebSocket.
//! No second player, ticket redemption, simulation, or outbound replica.
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::{mpsc, oneshot, Semaphore, SemaphorePermit};
use infinite_protocol::battle::{decode_command_stamped, decode_extended_command_stamped};

type Secret = [u8; 32];
type Link = mpsc::Sender<Vec<u8>>;

pub(super) struct Offers {
    pending: Mutex<HashMap<Secret, oneshot::Sender<Link>>>,
    slots: Semaphore,
    reserve: usize,
}

// Dropping a pending WT handshake (including cancellation) removes its secret.
pub(super) struct Offer<'a> {
    table: &'a Offers,
    pub(super) key: Secret,
    pub(super) bound: oneshot::Receiver<Link>,
}

impl Drop for Offer<'_> {
    fn drop(&mut self) {
        self.table.pending.lock().expect("assist offers").remove(&self.key);
    }
}

impl Offers {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            pending: Mutex::default(),
            slots: Semaphore::new((limit / 4).clamp(1, 128)),
            reserve: (limit / 8).max(1),
        }
    }

    // Handshake and active side paths also consume normal admission permits.
    // Keep headroom for real logins even during a simultaneous TCP incident.
    pub(super) fn admit(&self, free: usize) -> Result<SemaphorePermit<'_>, &'static str> {
        if free < self.reserve {
            return Err("assist login reserve");
        }
        self.slots.try_acquire().map_err(|_| "assist busy")
    }

    pub(super) fn create(&self) -> Result<Offer<'_>, &'static str> {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| "assist entropy")?;
        let mut table = self.pending.lock().expect("assist offers");
        if table.len() >= 64 || table.contains_key(&key) { return Err("assist busy"); }
        let (tx, bound) = oneshot::channel();
        table.insert(key, tx);
        Ok(Offer { table:self, key, bound })
    }
}

#[derive(Default)]
pub(crate) struct Session {
    inbound: Option<mpsc::Receiver<Vec<u8>>>,
    through: u64,
    assisted: u64,
}

impl Session {
    // Only the validated, ordered WS stream may claim an offer. No data ACK.
    pub(super) fn bind(&mut self, table: &Offers, bytes: &[u8]) -> bool {
        let Some(raw) = bytes.strip_prefix(b"IACK\x40") else { return false };
        let Ok(key) = Secret::try_from(raw) else { return true };
        if self.inbound.as_ref().is_some_and(|rx| !rx.is_closed()) { return true; }
        let Some(offer) = table.pending.lock().expect("assist offers").remove(&key) else { return true };
        let (tx,rx) = mpsc::channel(4);
        if offer.send(tx).is_ok() { self.inbound = Some(rx); }
        true
    }

    pub(super) async fn next(&mut self) -> Option<Vec<u8>> {
        match self.inbound.as_mut() {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn detach(&mut self) { self.inbound = None; }

    // Charge the application once per accepted logical input, after transport
    // filtering and before enqueueing. A policy denial must not advance either watermark.
    pub(super) fn admit(&mut self, epoch: u64, bytes: Vec<u8>, auxiliary: bool,
        policy: &mut Option<Box<dyn super::AccountInboundSession>>,
        deliver: impl FnOnce(Vec<u8>) -> bool) -> Result<bool, ()> {
        let mut denied = false;
        let queued = self.forward(epoch, bytes, auxiliary, |packet| {
            if policy.as_mut().is_some_and(|p| !p.accept(&packet)) {
                denied = true;
                return false;
            }
            deliver(packet)
        });
        if denied { Err(()) } else { Ok(queued) }
    }

    // Admit only the next contiguous command on the auxiliary path. Keeping
    // this watermark across auxiliary reconnects also rejects late movement
    // after a stop. Advance only when the normal authority queue accepted it.
    pub(crate) fn forward(&mut self, epoch:u64, bytes:Vec<u8>, auxiliary:bool,
        deliver:impl FnOnce(Vec<u8>)->bool) -> bool {
        let seq = if auxiliary {
            let Ok((cmd,_)) = decode_command_stamped(&bytes) else { return false };
            if cmd.epoch != epoch || !matches!(bytes[24], 0..=2 | 4..=6)
                || self.through.checked_add(1) != Some(cmd.sequence) {
                return false;
            }
            cmd.sequence
        } else {
            if !bytes.starts_with(b"NB01\x02") { return deliver(bytes); }
            let Ok((cmd,_)) = decode_extended_command_stamped(&bytes) else { return deliver(bytes) };
            if cmd.epoch != epoch { return deliver(bytes); }
            if cmd.sequence <= self.assisted { return true; }
            cmd.sequence
        };
        if !deliver(bytes) { return false; }
        if self.through.checked_add(1) == Some(seq) {
            self.through = seq;
            if auxiliary { self.assisted = seq; }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_channels_leave_capacity_for_new_players() {
        let offers = Offers::new(16);
        assert!(offers.admit(1).is_err());
        let active: Vec<_> = (0..4).map(|_| offers.admit(10).unwrap()).collect();
        assert!(offers.admit(10).is_err());
        drop(active);
        assert!(offers.admit(2).is_ok());
    }

    #[tokio::test]
    async fn challenge_is_one_use_and_session_bound() {
        let offers=Offers::new(16);
        let mut offer=offers.create().unwrap();
        let mut first=Session::default();
        let mut other=Session::default();
        let msg=[b"IACK\x40".as_slice(),&offer.key].concat();
        assert!(first.bind(&offers,&msg[..36]));
        assert!(first.inbound.is_none());
        assert!(first.bind(&offers,&msg));
        let link=(&mut offer.bound).await.unwrap();
        assert!(other.bind(&offers,&msg));
        assert!(other.inbound.is_none());
        link.try_send(vec![1]).unwrap();
        assert_eq!(first.next().await,Some(vec![1]));
        first.detach();
        assert!(link.is_closed());
        let stale=offers.create().unwrap();
        let msg=[b"IACK\x40".as_slice(),&stale.key].concat();
        drop(stale);
        assert!(other.bind(&offers,&msg));
        assert!(other.inbound.is_none());
    }

    #[test]
    fn one_ordered_input_history_survives_loss_and_late_copies() {
        fn packet(n:u64,kind:u8)->Vec<u8>{
            let mut b=vec![0;40];
            b[..5].copy_from_slice(b"NB01\x02");
            b[8]=9; b[16..24].copy_from_slice(&n.to_le_bytes()); b[24]=kind;
            if kind==5 {b[28]=1; b[32]=1;}
            assert!(decode_command_stamped(&b).is_ok());
            b
        }
        let mut s=Session::default();
        let mut seen=vec![];
        let mut submit=|b:Vec<u8>|{seen.push((b[16],b[24]));true};
        assert!(!s.forward(8,packet(1,5),true,&mut submit));
        assert!(!s.forward(9,packet(2,5),true,&mut submit));
        assert!(!s.forward(9,packet(1,7),true,&mut submit));
        assert!(!s.forward(9,packet(1,5),true,|_|false));
        assert!(s.forward(9,packet(1,5),false,&mut submit));
        assert!(!s.forward(9,packet(1,5),true,&mut submit));
        for (n,k) in [(2,5),(3,6),(4,2),(5,0)] {
            assert!(s.forward(9,packet(n,k),true,&mut submit));
        }
        s.detach();
        for (n,k) in [(2,5),(3,6),(4,2),(5,0)] {
            assert!(s.forward(9,packet(n,k),false,&mut submit));
            assert!(!s.forward(9,packet(n,k),true,&mut submit));
        }
        assert!(s.forward(9,packet(6,5),false,&mut submit));
        assert_eq!(seen,[(1,5),(2,5),(3,6),(4,2),(5,0),(6,5)]);
    }

    #[test]
    fn account_policy_checks_the_first_copy_and_cannot_advance_on_denial() {
        use super::super::AccountInboundSession;
        use std::sync::Arc;
        struct Policy(Arc<Mutex<Vec<u8>>>);
        impl AccountInboundSession for Policy {
            fn budget_exceeded(&mut self) {}
            fn accept(&mut self, packet: &[u8]) -> bool {
                self.0.lock().unwrap().push(packet[16]);
                packet[16] != 3
            }
        }
        fn packet(n:u64,kind:u8)->Vec<u8>{
            let mut b=vec![0;40];
            b[..5].copy_from_slice(b"NB01\x02");
            b[8]=9; b[16..24].copy_from_slice(&n.to_le_bytes()); b[24]=kind;
            if kind==5 {b[28]=1; b[32]=1;}
            assert!(decode_command_stamped(&b).is_ok());
            b
        }
        let log=Arc::new(Mutex::new(Vec::new()));
        let mut policy:Option<Box<dyn AccountInboundSession>>=Some(Box::new(Policy(log.clone())));
        let mut s=Session::default();
        let mut seen=vec![];
        let mut send=|p:Vec<u8>| { seen.push(p[16]);true };
        assert_eq!(s.admit(9,packet(1,5),true,&mut policy,&mut send),Ok(true));
        assert_eq!(s.admit(9,packet(1,5),false,&mut policy,&mut send),Ok(true));
        assert_eq!(s.admit(9,packet(2,0),false,&mut policy,&mut send),Ok(true));
        assert_eq!(s.admit(9,packet(2,0),true,&mut policy,&mut send),Ok(false));
        assert_eq!(s.admit(9,packet(3,5),true,&mut policy,&mut send),Err(()));
        assert_eq!(s.admit(9,packet(3,5),false,&mut policy,&mut send),Err(()));
        assert_eq!(*log.lock().unwrap(), vec![1,2,3,3]);
        assert_eq!(seen,vec![1,2]);
        assert_eq!(s.through,2);
    }

    // Exercise the live socket loop on both sides of a reconnect. Inject
    // the auxiliary bytes at the same bounded receiver used by WebTransport.
    #[tokio::test]
    async fn one_account_guard_per_login_closes_the_ordered_socket_on_either_denial() {
        use super::super::*;
        use infinite_cluster::GameArchetype;
        use infinite_protocol::battle;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        #[derive(Default)]
        struct Policy(Mutex<Vec<Vec<u8>>>);
        struct Guard(Arc<Policy>, usize);
        impl AccountInboundPolicy for Policy {
            fn allow_login(&self, _: u64) -> bool { true }
            fn connection(self: Arc<Self>, account: u64) -> Box<dyn AccountInboundSession> {
                assert_eq!(account, 8);
                let mut logs = self.0.lock().unwrap();
                let index = logs.len();
                logs.push(Vec::new());
                drop(logs);
                Box::new(Guard(self, index))
            }
        }
        impl AccountInboundSession for Guard {
            fn budget_exceeded(&mut self) { panic!("unexpected transport limit"); }
            fn accept(&mut self, frame: &[u8]) -> bool {
                if !frame.starts_with(b"NB01\x02") { return true; }
                let seq = frame[16];
                self.0.0.lock().unwrap()[self.1].push(seq);
                seq < 2
            }
        }

        let secret = [9; 32];
        let node = NodeId(1);
        let policy = Arc::new(Policy::default());
        let mut config = UnifiedEdgeConfig::loopback_2c_5m(node, secret);
        config.account_inbound_policy = Some(policy.clone());
        let host = UnifiedEdgeHost::start(config).await.unwrap();
        host.register_pack_toml("review", include_str!("../../tests/fixtures/lifecycle_map.toml")).unwrap();
        let kind = GameArchetype::HeroDefense;
        host.install_pack_room_lease(WorkloadLeaseWire {
            lease_id: 9, target_node_id: 1, archetype_code: kind.to_code(), expected_players: 1,
            cpu_millicores: 1, egress_kbps: 1, memory_mib: 1, migratable: false, lease_epoch: 1,
        }, "review", 0).unwrap();
        timeout(Duration::from_secs(6), async {
            for (index, auxiliary) in [true, false].into_iter().enumerate() {
                let tcp = TcpStream::connect(host.local_addr()).await.unwrap();
                let (mut ws, _) = tokio_tungstenite::client_async(host.ws_endpoint(), tcp).await.unwrap();
                let ticket = ClusterPlacementTicket::issue(&secret, 9, node, 8, kind, 1, 0, 60_000 + index as u64);
                ws.send(Message::Binary(ticket.to_wire().encode().to_vec().into())).await.unwrap();
                let Message::Binary(raw) = ws.next().await.unwrap().unwrap() else { panic!("welcome") };
                let battle::ServerFrame::Welcome(w) = battle::decode_server(&raw).unwrap() else { panic!("welcome") };
                let mut offer = host.shared.assist_offers.create().unwrap();
                let bind = [b"IACK\x40".as_slice(), &offer.key].concat();
                ws.send(Message::Binary(bind.into())).await.unwrap();
                let tx = (&mut offer.bound).await.unwrap();
                let packet = |seq: u8| {
                    let mut bytes = vec![0; 40];
                    bytes[..5].copy_from_slice(b"NB01\x02");
                    bytes[8..16].copy_from_slice(&w.epoch.to_le_bytes());
                    bytes[16] = seq;
                    assert!(decode_command_stamped(&bytes).is_ok());
                    bytes
                };
                tx.send(packet(1)).await.unwrap();
                while policy.0.lock().unwrap()[index].is_empty() {
                    tokio::task::yield_now().await;
                }
                ws.send(Message::Binary(packet(1).into())).await.unwrap();
                if auxiliary {
                    tx.send(packet(2)).await.unwrap();
                } else {
                    ws.send(Message::Binary(packet(2).into())).await.unwrap();
                }
                loop {
                    if let Message::Close(Some(close)) = ws.next().await.unwrap().unwrap() {
                        assert_eq!(close.code, CloseCode::Policy);
                        break;
                    }
                }
                while host.online_sessions() != 0 { tokio::task::yield_now().await; }
                assert_eq!(policy.0.lock().unwrap()[index], [1, 2]);
            }
        }).await.unwrap();
        host.shutdown().await;
    }
}
