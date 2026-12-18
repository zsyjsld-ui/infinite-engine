use infinite_cluster::NodeId;
use infinite_server::UnifiedEdgeConfig;
use infinite_server::application_v1::*;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
#[derive(Default)]
struct Policy(Mutex<Vec<&'static str>>);
struct Session(Arc<Policy>);
impl AdmissionV1 for Policy {
    type Session = Session;
    fn allow_login(&self, id: u64) -> bool {
        id == 1
    }
    fn allow_login_from(&self, id: u64, peer: IpAddr) -> bool {
        self.allow_login(id) && peer.is_loopback()
    }
    fn connection(self: Arc<Self>, id: u64) -> Session {
        assert_eq!(id, 1);
        Session(self)
    }
}
impl SessionV1 for Session {
    fn authenticated_peer(&mut self, peer: IpAddr) {
        assert!(peer.is_loopback());
        self.0.0.lock().unwrap().push("connected");
    }
    fn budget_exceeded(&mut self) {
        self.0.0.lock().unwrap().push("limited");
    }
    fn accept(&mut self, frame: &[u8]) -> bool {
        frame == b"ok"
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().push("closed");
    }
}
#[test]
fn admission_forwards_identity_limits_frames_and_exactly_one_disconnect() {
    let mut edge = UnifiedEdgeConfig::loopback_2c_5m(NodeId(1), [9; 32]);
    let policy = Arc::new(Policy::default());
    install_admission(&mut edge, policy.clone());
    let native = edge.account_inbound_policy.unwrap();
    let local = "127.0.0.1".parse().unwrap();
    assert!(!native.allow_login(2));
    assert!(!native.allow_login_from(1, "192.0.2.1".parse().unwrap()));
    assert!(native.allow_login_from(1, local));
    let mut session = native.connection(1);
    session.authenticated_peer(local);
    assert!(session.accept(b"ok"));
    assert!(!session.accept(b"drop"));
    session.budget_exceeded();
    drop(session);
    assert_eq!(
        *policy.0.lock().unwrap(),
        ["connected", "limited", "closed"]
    );
}

struct PolicyV1 {
    close: Option<ControlToken>,
}
impl RealmV1 for PolicyV1 {
    fn retain_disconnected(
        &mut self,
        _rt: &mut BattleRuntime,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Option<std::time::Instant> {
        None
    }
    fn has_disconnected_simulation(&self) -> bool {
        false
    }
    fn disconnected_deadline(
        &self,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Option<std::time::Instant> {
        None
    }
    fn expire_disconnected(
        &mut self,
        _rt: &mut BattleRuntime,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Result<(), String> {
        Ok(())
    }
    fn take_session_close(&mut self) -> Option<ControlToken> {
        self.close.take()
    }
    fn take_session_close_with_reason(
        &mut self,
    ) -> Option<(ControlToken, Option<ApplicationClose>)> {
        self.close
            .take()
            .map(|token| (token, ApplicationClose::new(4001, "closed")))
    }
    fn observe_battle_input(
        &mut self,
        _rt: &BattleRuntime,
        _account: u64,
        _sequence: u64,
        _input: ExtendedBattleInput,
    ) {
    }
    fn near_motion_radius(&self) -> Option<u32> {
        Some(123)
    }
    fn initialize(&mut self, _runtime: &mut BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn preferred_spawn_position(&self, _account: u64) -> Option<GridPosition> {
        None
    }
    fn initial_resource(&self, _account: u64) -> Option<ResourceState> {
        None
    }
    fn interaction_policy(&mut self) -> Option<&mut dyn InteractionPolicy> {
        None
    }
    fn map_work(&self) -> MapWork {
        MapWork::default()
    }
    fn before_step(
        &mut self,
        _runtime: &mut BattleRuntime,
        _players: &[EntityId],
    ) -> Result<(), String> {
        Ok(())
    }
    fn can_spawn(&self, _count: usize) -> bool {
        false
    }
    fn born(&mut self, _entities: &[EntityId]) -> Result<(), String> {
        Ok(())
    }
    fn joined(&mut self, _account: u64, _entity: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn admit_session(
        &mut self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Result<bool, String> {
        Ok(true)
    }
    fn session_detaching(
        &mut self,
        _runtime: &mut BattleRuntime,
        _token: ControlToken,
        _entity: EntityId,
    ) -> Result<(), String> {
        Ok(())
    }
    fn restore_cold_player(
        &self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
    ) -> Result<(), String> {
        Ok(())
    }
    fn session_closed(&mut self, _token: ControlToken, _entity: EntityId) -> Result<(), String> {
        Ok(())
    }
    fn before_commands(&mut self, _runtime: &mut BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn account_request(
        &mut self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
        _request: Request,
    ) -> Result<AppReply, String> {
        Err("no route".into())
    }
    fn account_payload_request(
        &mut self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
        _request: PayloadRequest,
    ) -> Result<AppReply, String> {
        Err("no route".into())
    }
    fn handle_extended_battle_input(
        &mut self,
        _runtime: &mut BattleRuntime,
        _account: u64,
        _token: ControlToken,
        _sequence: u64,
        _input: ExtendedBattleInput,
    ) -> Result<(), u8> {
        Err(1)
    }
    fn observe(&mut self, _runtime: &BattleRuntime) -> Result<(), String> {
        Ok(())
    }
    fn drain_private_deltas(&mut self, _account: u64, _out: &mut Vec<PrivateDeltaEnvelope>) {}
    fn projections(&self) -> &[OwnerProjection] {
        &[]
    }
}
infinite_server::bind_realm_v1!(PolicyV1);

#[test]
fn forwarding_consumes_one_close_with_the_exact_epoch() {
    use infinite_server::battle_application::BattleApplication;
    let token = ControlToken { id: 7, epoch: 123 };
    let mut policy = PolicyV1 { close: Some(token) };
    let native: &mut dyn BattleApplication = &mut policy;
    assert_eq!(native.near_motion_radius(), Some(123));
    assert_eq!(
        native.take_session_close_with_reason(),
        Some((token, ApplicationClose::new(4001, "closed")))
    );
    assert!(native.take_session_close_with_reason().is_none());
    assert!(policy.close.is_none());
}
