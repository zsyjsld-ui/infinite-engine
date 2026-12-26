//! Sampling is a presentation decision. Do not mutate the world, timeline,
//! threat, loot, or the authoritative application observer.
use infinite_core::{CombatFeedbackKind, EntityId, HealthState};
use infinite_runtime::BattleRuntime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BossDamageRate { TwicePerSecond, OncePerSecond }

impl BossDamageRate {
    fn interval(self) -> u64 {
        match self { Self::TwicePerSecond => 500, Self::OncePerSecond => 1000 }
    }
}

pub(super) const MAX_BOSSES: usize = 32;
struct Entry {
    target: EntityId,
    last: HealthState,
    next: u64,
    rate: BossDamageRate,
}

#[derive(Default)]
pub(super) struct Samples {
    entries: Vec<Entry>,
    pub(super) samples: Vec<(EntityId, bool)>,
}

impl Samples {
    pub(super) fn is_empty(&self) -> bool { self.samples.is_empty() }

    pub(super) fn sampled(&self, target: Option<EntityId>) -> bool {
        target.is_some_and(|id| self.samples.iter().any(|&(entity, _)| entity == id))
    }

    pub fn advance(&mut self, battle: &BattleRuntime, rates: &[(EntityId, BossDamageRate)])
        -> &[(EntityId,bool)] {
        self.samples.clear();
        let rates = &rates[..rates.len().min(MAX_BOSSES)];
        self.entries.retain(|e| rates.contains(&(e.target,e.rate)));
        let world = battle.movement().world();
        let now = world.tick().0.saturating_mul(u64::from(world.tick_ms().get()));
        for &(target,rate) in rates {
            if self.samples.iter().any(|s| s.0 == target) { continue; }
            let Some(token) = battle.movement().control_for(target) else { continue; };
            if battle.player_controller_id_reserved(token.id) { continue; }
            let Ok(hp) = world.health(target) else { continue; };
            let due = if let Some(e) = self.entries.iter_mut().find(|e| e.target==target) {
                let urgent = (hp.current == 0 && e.last.current != 0) || hp.current > e.last.current || hp.maximum != e.last.maximum
                    || battle.timeline().iter().any(|event| event.target == target && match event.kind {
                        CombatFeedbackKind::Hit{damage,remaining} => damage==0 || remaining==0 || event.attacker==target,
                        CombatFeedbackKind::ReflectedHit{..} | CombatFeedbackKind::Treatment{..} => true,
                        _ => false,
                    });
                e.last=hp;
                let due = urgent || now >= e.next || rate != e.rate;
                if due { e.rate=rate; e.next=now.saturating_add(rate.interval()); }
                due
            } else {
                self.entries.push(Entry{target,last:hp,next:(now / rate.interval()).saturating_add(1).saturating_mul(rate.interval()),rate});
                true
            };
            self.samples.push((target,due));
        }
        &self.samples
    }
}

#[test]
fn sampling_uses_the_current_non_player_generation_only() {
    use infinite_core::{CadenceGrace, CollisionMap, GridPosition};
    use infinite_runtime::{ChasePolicy, Config, ControlToken, MovementRuntime};
    use BossDamageRate::*;
    let n = |v| std::num::NonZeroU32::new(v).unwrap();
    let map = || CollisionMap::new(GridPosition::default(), n(64), n(64), n(256)).unwrap();
    let movement = MovementRuntime::new(map(), Config::default()).unwrap();
    let mut battle = BattleRuntime::new(movement, 2, CadenceGrace { maximum: 0, divisor: n(10) },
        ChasePolicy { route_updates_per_step: 2, ..Default::default() }).unwrap();
    let attack = crate::WorldShardSpec::new(infinite_protocol::asset::MapAsset {
        map: map(), hash: [0;32],
    }).default_attack;
    let token = ControlToken { id: 7, epoch: 1 };
    let id = battle.attach(token, GridPosition { x: 1000, y: 1000 }, 100, 100, n(100), attack).unwrap();
    let stale = EntityId { generation: id.generation + 1, ..id };
    let mut samples = Samples::default();
    let list = [(stale, TwicePerSecond), (id, OncePerSecond), (id, TwicePerSecond)];
    assert_eq!(samples.advance(&battle, &list), &[(id,true)]);
    assert_eq!(samples.advance(&battle, &list), &[(id,false)]);
    assert!(samples.sampled(Some(id)));
    assert_eq!(samples.advance(&battle, &[(id,TwicePerSecond)]), &[(id,true)]);
    battle.retain_player_controller_id(token.id);
    assert!(samples.advance(&battle, &list).is_empty());
    assert!(samples.advance(&battle, &[]).is_empty());
    assert!(!samples.sampled(Some(id)));
    assert!(samples.entries.is_empty());
}
