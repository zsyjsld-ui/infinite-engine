use infinite_core::*;
use infinite_runtime::*;
use std::num::{NonZeroU16, NonZeroU32};
fn n(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap()
}
fn t(id: u64) -> ControlToken {
    ControlToken { id, epoch: 1 }
}

fn setup() -> (BattleRuntime, EntityId, EntityId) {
    let r = MovementRuntime::new(
        CollisionMap::new(GridPosition { x: 0, y: 0 }, n(64), n(64), n(256)).unwrap(),
        Config::default(),
    )
    .unwrap();
    let mut b = BattleRuntime::new(
        r,
        2,
        CadenceGrace {
            maximum: 0,
            divisor: n(10),
        },
        ChasePolicy {
            route_updates_per_step: 2,
            ..ChasePolicy::default()
        },
    )
    .unwrap();
    let p = TargetedAttack {
        skill: 1,
        timing_ms: CadenceTiming {
            cooldown: 1000,
            recovery: None,
        },
        windup_ms: 600,
        range: 1000,
        damage: n(10),
        require_sight: false,
    };
    let mut ids = Vec::new();
    for id in 1..=2 {
        ids.push(
            b.attach(
                t(id),
                GridPosition {
                    x: 1000 + id as i32 * 100,
                    y: 1000,
                },
                0,
                100,
                n(100),
                p,
            )
            .unwrap(),
        );
        b.configure_attributes(
            t(id),
            CombatAttributes {
                attack: 10,
                defense: 0,
                break_power: 0,
                maximum_health: n(100),
                maximum_resource: 100,
                level: NonZeroU16::new(1).unwrap(),
            },
        )
        .unwrap();
        b.enable_components(t(id), ComponentScope::Nearby).unwrap();
    }
    b.resolve_attributes();
    b.configure_resource(t(1), 100, 100).unwrap();

    (b, ids[0], ids[1])
}
#[test]
fn display_scope_is_owned_by_the_channel_and_writes_are_epoch_checked() {
    use infinite_runtime::application_v1::DisplayChannel::*;
    let (mut b, owner, _) = setup();
    let fields = ComponentFields::from_words(&[7, 9]).unwrap();
    for (channel, scope) in [
        (Nearby, ComponentScope::Nearby),
        (NearbyExtension, ComponentScope::Nearby),
        (MapMarker, ComponentScope::Map),
        (Preparation, ComponentScope::Nearby),
    ] {
        assert!(b.set_display_channel(t(1), channel, Some(fields)).unwrap());
        assert!(
            b.set_display_channel(ControlToken { id: 1, epoch: 2 }, channel, None)
                .is_err()
        );
        let rows = b.movement().world().components(owner).unwrap();
        assert!(rows.iter().any(|r| r.key
            == ComponentKey {
                kind: ComponentKind::Appearance,
                instance: channel as u32
            }
            && r.scope == scope
            && r.fields == fields));
        assert!(b.set_display_channel(t(1), channel, None).unwrap());
        assert!(!b.set_display_channel(t(1), channel, None).unwrap());
    }
}
#[test]
fn read_legacy_actor_without_rule_overrides_and_preserve_the_image() {
    let (b, _, _) = setup();
    let bytes = b.snapshot_player(t(1)).unwrap().encode_snapshot();
    assert_eq!(&bytes[..4], b"IOP2");
    // With no weapons, charge rules or reduced timers the only new field is
    // the trailing empty list of original cooldown deadlines.
    let mut old = bytes.clone();
    old[..4].copy_from_slice(b"IOP1");
    assert_eq!(old.pop(), Some(0));
    assert_eq!(
        OfflinePlayer::decode_snapshot(&old, 0)
            .unwrap()
            .encode_snapshot(),
        bytes
    );
    assert!(OfflinePlayer::decode_snapshot(&bytes[..bytes.len() - 1], 0).is_none());
    old.push(1);
    assert!(OfflinePlayer::decode_snapshot(&old, 0).is_none());
}
