
# CombatV1
Implement [CombatV1] and invoke [bind_combat_v1!](crate::bind_combat_v1) once for a local type.
The resulting [InteractionPolicy](crate::InteractionPolicy) borrows the same object. The lower-level
trait remains available to policies which only need a few callbacks.

* Admission checks the actor, command sequence, control, cast intent and timing. Flags are
  untrusted input. Recheck permissions at contact. An equal-distance tie must have a stable order.
* Quote cost without side effects. A quote may be requested more than once. Use the commit
  callback for a paid cast. An interrupted launch can drop a quote without paying it.
* Capture cadence and release charge (0 to 10,000 basis points) at acceptance. Use the
  immutable snapshot and contact ordinal for delayed damage, recovery and post-hit events.
  A retained presentation has no further impact authority.
* A cooldown reduction is limited relative to the original admission. Supply the cut and
  minimum duration from the application. Keep the original deadline when persisting a timer.
* The shield owner chooses a resource reserve and break policy. A split shield carries the
  fractional part across hits. Treatment checks eligibility after the cost is taken into account.
* [World::spawn_membership] returns both the slot and its current group. Re-read before attributing
  a kill. Slots are reusable.

v1 is a Rust source interface. Build the application and engine with the same crate versions.
