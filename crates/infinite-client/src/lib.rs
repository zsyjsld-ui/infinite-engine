//! Integer client replica and bounded prediction, shared by native validation
//! and the browser. Rendering never writes back into authoritative state.
#[cfg(not(target_arch="wasm32"))]
pub use infinite_runtime::diagnostics;

#[cfg(not(target_arch="wasm32"))]
pub mod asset_pack;
mod playback;
pub mod replica;
pub mod battle;
pub mod battle_events;
pub mod actor_view;
pub mod visibility;
pub mod display;
#[cfg(target_arch="wasm32")]
mod wasm;
