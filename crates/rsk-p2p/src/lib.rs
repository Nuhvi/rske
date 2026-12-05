//! # rsk-p2p — Rootstock RLPx and devp2p networking
//!
//! Vendored from [rustock-networking](https://github.com/SergioDemianLerner/rustock)
//! (MIT) and trimmed to the pieces a light client needs: RLPx framing and
//! handshake, devp2p discovery messages, and the `rsk`, `eth`, `snap`, and
//! `p2p` subprotocol messages.
//!
//! The crate is wire-format mechanics only. Peer selection, retries, and chain
//! state live with the caller.

// Tests conventionally assert with `unwrap`; keep the strict lint for
// production code only.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod codec;
pub mod config;
pub mod discovery;
pub mod handshake;
pub mod protocol;
pub mod rlpx;
pub mod utils;

pub use config::NodeConfig;
pub use handshake::{Handshake, HandshakeCodec, PeerCapabilities};
pub use protocol::{
    Capability, EthStatus, HelloMessage, P2pMessage, PeerInfo, RskMessage, RskStatus,
    RskSubMessage, P2P_VERSION,
};
