//! Integer client replica and bounded prediction, shared by native validation
//! and the browser. Rendering never writes back into authoritative state.
mod playback;
pub mod replica;
pub mod battle;
pub mod battle_events;
pub mod actor_view;
pub mod visibility;
pub mod display;
#[cfg(target_arch="wasm32")]
mod wasm;
