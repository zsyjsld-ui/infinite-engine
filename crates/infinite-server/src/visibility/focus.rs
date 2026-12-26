//! Prevent simultaneous attacks on one non-player from becoming a quadratic
//! burst of identical spectator hit messages. No timers or stale entity IDs.
use infinite_core::{CombatFeedbackKind, EntityId};
use infinite_runtime::BattleRuntime;

const MIN_ATTACKERS: usize = 8;
const MAX_EVENTS: usize = 2048;

#[derive(Default)]
pub(super) struct Focus {
    pairs: Vec<(EntityId, EntityId)>,
}

impl Focus {
    pub(super) fn collect(&mut self, battle: &BattleRuntime, samples: &mut Vec<(EntityId, bool)>) {
        self.pairs.clear();
        if battle.timeline().len() < MIN_ATTACKERS {
            return;
        }
        for event in battle.timeline().iter().take(MAX_EVENTS) {
            if event.attacker == event.target
                || !matches!(
                    event.kind,
                    CombatFeedbackKind::WindupStarted { .. }
                        | CombatFeedbackKind::Hit {
                            damage: 1..,
                            remaining: 1..
                        }
                )
            {
                continue;
            }
            let Some(from) = battle.movement().control_for(event.attacker) else {
                continue;
            };
            if battle.player_controller_id_reserved(from.id) {
                self.pairs.push((event.target, event.attacker));
            }
        }
        self.select(samples, |id| {
            battle
                .movement()
                .control_for(id)
                .is_some_and(|token| !battle.player_controller_id_reserved(token.id))
        });
    }

    fn select(&mut self, samples: &mut Vec<(EntityId, bool)>, eligible: impl Fn(EntityId) -> bool) {
        if self.pairs.len() < MIN_ATTACKERS {
            return;
        }
        self.pairs
            .sort_unstable_by_key(|(a, b)| (a.index, a.generation, b.index, b.generation));
        self.pairs.dedup();
        for group in self.pairs.chunk_by(|a, b| a.0 == b.0) {
            if samples.len() >= super::raid::MAX_BOSSES {
                break;
            }
            let target = group[0].0;
            if group.len() >= MIN_ATTACKERS
                && eligible(target)
                && !samples.iter().any(|s| s.0 == target)
            {
                // Always release current HP. Only unrelated ordinary events
                // use the raid projection. Explicit application rates win.
                samples.push((target, true));
            }
        }
    }
}

#[test]
fn requires_distinct_players_and_preserves_explicit_rates() {
    let id = |index| EntityId {
        index,
        generation: 1,
    };
    let mut focus = Focus::default();
    let mut samples = vec![(id(100), false)];
    for target in 100..104 {
        for attacker in 0..MIN_ATTACKERS as u32 {
            focus.pairs.push((id(target), id(attacker)));
        }
    }
    focus.pairs.pop();
    focus.pairs.extend([(id(103), id(0)); 10]);
    focus.select(&mut samples, |t| t != id(101));
    assert_eq!(samples, vec![(id(100), false), (id(102), true)]);
    focus.pairs.clear();
    samples.clear();
    focus.select(&mut samples, |_| true);
    assert!(samples.is_empty());
}
