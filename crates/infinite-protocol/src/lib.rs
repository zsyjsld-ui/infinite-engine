//! Shared native/WASM movement contract. No sockets, application data or clocks.
#![forbid(unsafe_code)]
pub mod asset;
pub mod wire;
pub mod state_delta;
pub mod visibility;
pub mod battle;
pub mod application;
pub mod security;
pub mod cluster;
pub mod federation;
pub mod bundle;
pub mod map_delta;
pub mod vpc_trunk;
pub mod private_delta {
    pub use crate::bundle::{
        ACK_MASK_PRIVATE_IB01, MAX_PRIVATE_DELTA_FRAME_BYTES, MAX_PRIVATE_DELTA_PAYLOAD_BYTES,
        PRIVATE_ACK_MAGIC, PRIVATE_DELTA_HEADER_BYTES, PRIVATE_DELTA_MAGIC, PRIVATE_FLAG_SNAPSHOT,
        PrivateDeltaFrame, decode_private_ack, decode_private_delta, encode_private_ack,
        encode_private_delta,
    };
}
