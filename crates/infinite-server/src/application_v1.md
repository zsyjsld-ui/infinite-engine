
# RealmV1
Implement [RealmV1] and invoke [bind_realm_v1!](crate::bind_realm_v1) for an application type.
It implements the lower-level [BattleApplication](crate::battle_application::BattleApplication)
on the same object. The shard pool owns simulation state and invokes callbacks synchronously.

* Set [ClientAddressPolicy] on the edge to resolve a connection before admission. Trust and
  header validation belong to the application. [install_admission] accepts an [AdmissionV1]
  implementation. Each accepted local connection gets its own [SessionV1]. Drop releases it.
* Resolve the session before restoring a cold player. Retained actors and offline images skip
  cold restoration. Replacing a connection invalidates its epoch. A requested close must match
  the active control token before any queued commands are consumed.
* A retained actor can keep the shard active after its transport closes. Provide a monotonic
  deadline, update it when needed and finish expiration before admitting another session.
  The application defines its own grace and movement restrictions.
* Per-observer near radius is optional. Public presentation and private owner deltas are
  distinct streams. A frame may reuse an entity slot. Always compare the generation as well.
* Tick pressure and samples are diagnostics. Use committed tower snapshots for placement
  and include pending visas in destructive account checks.

v1 is a Rust source interface. Applications choose their own persistence, admission and game rules.
