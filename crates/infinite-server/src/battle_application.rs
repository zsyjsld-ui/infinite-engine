//! Trusted application boundary for the isolated training host. Private game
//! policy is supplied by a separate binary, not compiled into engine fixtures.
use infinite_core::{ComponentFields,EntityId};
use infinite_runtime::BattleRuntime;
#[derive(Clone,Copy)]pub struct OwnerProjection{pub entity:EntityId,pub instance:u32,pub fields:ComponentFields}

/// Reliable private business delta (`IB01`) staged by `BattleApplication` for a specific account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateDeltaEnvelope {
    pub channel: u8,
    pub flags: u8,
    pub payload: Vec<u8>,
}
/// Final world units used for the initial actor and its combat components.
#[derive(Clone, Copy)]
pub struct GuestProfile { pub hp: u32, pub attack: u32, pub defense: u32, pub speed: u16 }

impl GuestProfile {
    pub fn from_approved(stats: infinite_cluster::NormalizedGuestStats, base_speed: u16) -> Self {
        let speed = u32::from(base_speed) * u32::from(stats.effective_move_speed_bps) / 10_000;
        Self { hp: stats.effective_max_hp, attack: stats.effective_attack, defense: stats.effective_defense,
            speed: speed.min(u32::from(u16::MAX)) as u16 }
    }
}
/// A private-use WebSocket close code with a bounded, developer-supplied public reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplicationClose {
    pub(crate) code: u16,
    pub(crate) reason: &'static str,
}
impl ApplicationClose {
    pub const fn new(code: u16, reason: &'static str) -> Option<Self> {
        if code >= 4000 && code <= 4999 && reason.len() <= 123 {
            Some(Self { code, reason })
        } else { None }
    }
}

pub trait BattleApplication:Send{
    /// Opt in at mount time for dynamic worlds that require an image on
    /// every capture. An unchanged complete image can be returned again.
    fn requires_world_checkpoint(&self) -> bool { false }
    /// Capture a complete, versioned application image for a replicated
    /// world. None retains the previous image. Do no I/O under the shard lock.
    fn world_checkpoint(&mut self, _runtime: &BattleRuntime) -> Result<Option<Vec<u8>>,String> {
        Ok(None)
    }
    /// Opt in by current entity generation. List only non-player targets
    /// whose public damage numbers may be replaced by periodic HP loss.
    fn boss_damage_rates(&self) -> &[(EntityId, crate::visibility::BossDamageRate)] { &[] }
    /// Visible party members, protection objectives or other high-priority
    /// actors for this player. The current target is included automatically.
    /// More than 16 IDs disables bystander sampling for this viewer.
    fn combat_priorities(&self, _account:u64) -> &[EntityId] { &[] }
    /// Return true only when this session's client and relays can read
    /// packed ITB2 records. Legacy deployments keep the original format.
    fn supports_packed_records(&self, _account: u64, _token: infinite_runtime::ControlToken) -> bool {
        false
    }
    /// Override only for forced worker packing with a known end-to-end version.
    /// Leave this at its default for automatic negotiation on the public edge.
    fn record_packing(&self, account: u64, token: infinite_runtime::ControlToken) -> infinite_protocol::bundle::RecordPacking {
        self.supports_packed_records(account, token).into()
    }
    fn guest_profile(&self, stats: infinite_cluster::NormalizedGuestStats) -> GuestProfile {
        GuestProfile::from_approved(stats, 3200)
    }
    fn admit_with_guest_profile(&mut self, runtime: &mut BattleRuntime, account: u64,
        token: infinite_runtime::ControlToken, entity: EntityId, _guest: Option<GuestProfile>) -> Result<bool, String> {
        self.admit_session(runtime, account, token, entity)
    }
    /// Trusted startup ownership for the synthetic host's damage formulas.
    /// Timings/costs/effects stay in the catalog; no two formulas run for a hit.
    fn uses_application_damage(&self,_skill:u16)->bool{false}
    /// Trusted status template for the synthetic host's existing skill slot.
    /// Installed once before admission; ordinary runtime validation/reservation
    /// applies. Damage can be replaced by the accepted per-target quote.
    fn application_hit_status(&self,_skill:u16)->Option<infinite_core::HitStatus>{None}
    /// Immutable, account-specific trusted grants; never supplied on the wire.
    /// The training host validates reserved IDs and total book capacity before
    /// listening, and installs these only for a fresh entity, not on reconnect.
    fn treatment_skills(&self,_account:u64)->&[infinite_runtime::TreatmentSkill]{&[]}
    /// Optional starting resource. The host uses the same maximum
    /// in the authoritative base attributes and resource component.
    fn initial_resource(&self,_account:u64)->Option<infinite_core::ResourceState>{None}
    /// Restore application-owned state after admission has resolved the character's attributes.
    /// Called only for a newly constructed local player with no retained or offline runtime body.
    fn restore_cold_player(&self, _runtime: &mut BattleRuntime, _account: u64,
        _token: infinite_runtime::ControlToken) -> Result<(), String> { Ok(()) }
    /// Optional authoritative spawn override for applications (such as declarative `.toml` packs)
    /// that own their map's walkable `player_spawns` coordinates.
    fn preferred_spawn_position(&self,_account:u64)->Option<infinite_core::GridPosition>{None}
    /// A supplied policy owns target eligibility in place of the fixed training
    /// target list. Return the same policy for every command and frame, including
    /// instant skills that drain boundary effects. Unknown identities must fail
    /// closed; applications explicitly distinguish their players and NPCs.
    fn interaction_policy(&mut self)->Option<&mut dyn infinite_core::InteractionPolicy>{None}
    /// A trusted application may own natural population instead of the host's
    /// fixed training layout. It must register every admitted life via its own
    /// born implementation before simulation can emit effects for that life.
    fn manages_population(&self)->bool{false}
    /// Called after generic runtime facilities exist, before accepting clients.
    fn initialize(&mut self,_runtime:&mut BattleRuntime)->Result<(),String>{Ok(())}
    /// Allow basic attack selection and cancellation between world steps.
    /// Opt in only when these commands may run before the next before_commands
    /// hook, including the normal policy check. Damage still uses world steps.
    fn allow_early_attack_input(&self)->bool{false}
    /// Apply bounded application deadlines at the current simulation boundary,
    /// after joins but before validating queued commands. This permits a visible
    /// actor becoming solid exactly now to be targeted by that boundary's input.
    /// Do not perform IO or duplicate world stepping from this hook.
    fn before_commands(&mut self,_runtime:&mut BattleRuntime)->Result<(),String>{Ok(())}
    /// Each request closes only the current connection matching this token's epoch.
    fn take_session_close(&mut self)->Option<infinite_runtime::ControlToken>{None}
    fn take_session_close_with_reason(&mut self) -> Option<(infinite_runtime::ControlToken, Option<ApplicationClose>)> {
        self.take_session_close().map(|token| (token, None))
    }
    fn observe_battle_input(&mut self,_runtime:&BattleRuntime,_account:u64,_sequence:u64,_input:infinite_protocol::battle::ExtendedBattleInput){}
    /// Optional circular full-frequency area inside the native movement LOD bounds.
    fn near_motion_radius(&self)->Option<u32>{None}
    /// Simulation-thread admission/adoption only. Expensive searches and IO
    /// belong to bounded workers; this callback must never await their results.
    fn before_step(&mut self,_runtime:&mut BattleRuntime,_players:&[EntityId])->Result<(),String>{Ok(())}
    /// Applications with an empty-room simulation can suspend it once their match is final.
    fn match_finished(&self)->bool{false}
    /// Include external jobs/retry deadlines in the same conservative sleep
    /// decision as combat, effects and lifecycle work.
    fn map_work(&self)->infinite_core::MapWork{infinite_core::MapWork::default()}
    /// Checked before world admission, including initial and replacement groups.
    fn can_spawn(&self,count:usize)->bool;
    fn born(&mut self,entities:&[EntityId])->Result<(),String>;
    fn joined(&mut self,account:u64,entity:EntityId)->Result<(),String>;
    /// A successful authenticated join/renewal supplies its new epoch. Defaults
    /// to the existing entity hook; applications may update their replay scope.
    fn session_opened(&mut self,account:u64,_token:infinite_runtime::ControlToken,entity:EntityId)->Result<(),String>{self.joined(account,entity)}
    /// Provisional authenticated join, before subscription or welcome. Return
    /// false for ordinary admission pressure; host calls session_closed and
    /// revokes this epoch without stopping simulation. Err is an invariant error.
    /// A true result must already permit this session's application interactions.
    fn admit_session(&mut self,_runtime:&mut BattleRuntime,account:u64,token:infinite_runtime::ControlToken,entity:EntityId)->Result<bool,String>{self.session_opened(account,token,entity)?;Ok(true)}
    /// Retire this exact authenticated epoch before another can open. Also
    /// called if visibility admission fails after session_opened. Applications
    /// remove/freeze the corresponding policy identity; this is not a death.
    /// Allows applications to mark a retained body offline before its controller is revoked.
    fn session_detaching(&mut self, _runtime: &mut BattleRuntime, token: infinite_runtime::ControlToken, entity: EntityId) -> Result<(),String> {
        self.session_closed(token, entity)
    }
    fn session_closed(&mut self,_token:infinite_runtime::ControlToken,_entity:EntityId)->Result<(),String>{Ok(())}
    /// Optionally keep a disconnected actor in the simulation with its transport removed.
    fn retain_disconnected(&mut self,_runtime:&mut BattleRuntime,_token:infinite_runtime::ControlToken,_entity:EntityId)->Option<std::time::Instant>{None}
    fn disconnected_deadline(&self,_token:infinite_runtime::ControlToken,_entity:EntityId)->Option<std::time::Instant>{None}
    fn has_disconnected_simulation(&self)->bool{false}
    fn expire_disconnected(&mut self,_runtime:&mut BattleRuntime,_token:infinite_runtime::ControlToken,_entity:EntityId)->Result<(),String>{Ok(())}
    /// Dispatch any `NA01` request (`kind = 1 | 2` fixed `Request` OR `kind = 3` variable `PayloadRequest`).
    fn account_any_request(
        &mut self,
        runtime: &mut BattleRuntime,
        account: u64,
        token: infinite_runtime::ControlToken,
        request: infinite_protocol::application::AnyRequest,
    ) -> Result<infinite_protocol::application::Reply, String> {
        match request {
            infinite_protocol::application::AnyRequest::Fixed(req) => {
                self.account_request(runtime, account, token, req)
            }
            infinite_protocol::application::AnyRequest::Variable(req) => {
                self.account_payload_request(runtime, account, token, req)
            }
        }
    }

    /// Dispatch a variable-length `NA01 (kind = 3)` `PayloadRequest` (whose optional `target` has
    /// already been unscrambled and honeypot-verified at the `ISG1` edge).
    fn account_payload_request(
        &mut self,
        runtime: &mut BattleRuntime,
        _account: u64,
        token: infinite_runtime::ControlToken,
        request: infinite_protocol::application::PayloadRequest,
    ) -> Result<infinite_protocol::application::Reply, String> {
        self.payload_request(runtime, token, request)
    }

    fn payload_request(
        &mut self,
        _runtime: &mut BattleRuntime,
        _token: infinite_runtime::ControlToken,
        request: infinite_protocol::application::PayloadRequest,
    ) -> Result<infinite_protocol::application::Reply, String> {
        infinite_protocol::application::Reply::for_sequence(
            request.epoch,
            request.sequence,
            infinite_protocol::application::UNSUPPORTED,
            &[],
        )
        .map_err(str::to_owned)
    }

    /// Default hook for extended 40B `NB01` battle inputs (`CastPoint`, `CastDirection`, `CastEntity`, `Charge`),
    /// forwarding directly into `BattleRuntime::submit_cast[_with_policy]`.
    /// Returns `Ok(())` when accepted, or `Err(rejection_reason_code)` (`>= 1`) for `NB01` `Rejected`.
    fn handle_extended_battle_input(
        &mut self,
        runtime: &mut BattleRuntime,
        _account: u64,
        token: infinite_runtime::ControlToken,
        sequence: u64,
        input: infinite_protocol::battle::ExtendedBattleInput,
    ) -> Result<(), u8> {
        use infinite_core::GridPosition;
        use infinite_protocol::battle::{ChargeAction, ExtendedBattleInput};
        use infinite_runtime::{BattleError, CastCommand, ChargeStage};
        let cast_cmd = match input {
            ExtendedBattleInput::Runtime(legacy) => CastCommand::Legacy(legacy),
            ExtendedBattleInput::CastPoint {
                skill_id,
                flags,
                aim_x,
                aim_y,
            } => CastCommand::CastPoint {
                skill_id,
                flags,
                aim: GridPosition { x: aim_x, y: aim_y },
            },
            ExtendedBattleInput::CastDirection {
                skill_id,
                flags,
                dx,
                dy,
            } => CastCommand::CastDirection {
                skill_id,
                flags,
                dx,
                dy,
            },
            ExtendedBattleInput::CastEntity {
                skill_id,
                flags,
                target,
            } => CastCommand::CastEntity {
                skill_id,
                flags,
                target,
            },
            ExtendedBattleInput::Charge {
                skill_id,
                flags,
                action,
                aim_x,
                aim_y,
            } => CastCommand::Charge {
                skill_id,
                flags,
                stage: match action {
                    ChargeAction::Start => ChargeStage::Start,
                    ChargeAction::Cancel => ChargeStage::Cancel,
                    ChargeAction::Fire => ChargeStage::Fire,
                },
                aim: GridPosition { x: aim_x, y: aim_y },
            },
        };
        let res = if let Some(policy) = self.interaction_policy() {
            runtime.submit_cast_with_policy(token, sequence, cast_cmd, policy)
        } else {
            runtime.submit_cast(token, sequence, cast_cmd)
        };
        res.map(|_| ()).map_err(|err| {
            if matches!(err, BattleError::Controlled) {
                2
            } else {
                1
            }
        })
    }

    /// Drain newly committed private business deltas (`IB01` inventory/bank/stall/trade/chat) for `account`.
    /// `BattleWorldShard` automatically assigns monotonic `(epoch, stream_id, seq)`, coalesces into `ITB2`,
    /// and reliably retransmits unacknowledged frames until `CombinedAck::private_ib01_seq` arrives.
    fn drain_private_deltas(&mut self, _account: u64, _out: &mut Vec<PrivateDeltaEnvelope>) {}
    /// Opt in to short, bounded pacing of large non-urgent updates when
    /// many receivers are backed up. The default preserves immediate delivery.
    /// Eligibility is advisory. Snapshots are exempt and FIFO is preserved.
    fn private_bulk(&self, _delta: &PrivateDeltaEnvelope) -> bool { false }

    /// Dispatch a request for the account admitted with this controller. Custom hosts may allocate different IDs.
    fn account_request(&mut self, runtime: &mut BattleRuntime, _account: u64, token: infinite_runtime::ControlToken,
        request: infinite_protocol::application::Request) -> Result<infinite_protocol::application::Reply, String> {
        self.application_request(runtime, token, request)
    }
    /// Called with output-channel capacity reserved and connection-local replay
    /// checked. Return terminal user refusals as status replies; Err denotes an
    /// internal invariant failure and stops the host, never an ordinary retry.
    fn application_request(&mut self, runtime: &mut BattleRuntime, token: infinite_runtime::ControlToken,
        request: infinite_protocol::application::Request) -> Result<infinite_protocol::application::Reply, String> {
        use infinite_protocol::application::{Reply, UNSUPPORTED};
        if request.extra.is_some() { return Reply::new(request.command, UNSUPPORTED, &[]).map_err(str::to_owned); }
        self.command(runtime, token, request.command)
    }

    fn command(&mut self,_runtime:&mut BattleRuntime,_token:infinite_runtime::ControlToken,command:infinite_protocol::application::Command)->Result<infinite_protocol::application::Reply,String>{infinite_protocol::application::Reply::new(command,infinite_protocol::application::UNSUPPORTED,&[]).map_err(str::to_string)}
    /// Exactly once per simulated frame, after combat and before capture/clear.
    /// Implementations retain accepted proposals themselves; no async IO here.
    fn observe(&mut self,runtime:&BattleRuntime)->Result<(),String>;
    /// Changed replaceable owner displays only; bounded by host account limit.
    fn projections(&self)->&[OwnerProjection];
}
pub(crate) struct NoApplication;
impl BattleApplication for NoApplication{
 fn allow_early_attack_input(&self)->bool{true}
 fn can_spawn(&self,_:usize)->bool{true}fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}fn projections(&self)->&[OwnerProjection]{&[]}
}
