//! # rsk-consensus — Rootstock consensus types and header validation
//!
//! Vendored from [rustock-core](https://github.com/SergioDemianLerner/rustock)
//! (MIT): the RSK header and block types, RLP compatibility helpers, chain
//! configuration, checkpoints, and the header/block validation rules.
//!
//! The types decode the wire format; the validation module applies the rules a
//! header or block must satisfy. Nothing here touches the network, the clock,
//! or local storage.

// Tests conventionally assert with `unwrap`; keep the strict lint for
// production code only.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod checkpoint;
pub mod config;
pub mod rlp_compat;
pub mod types;
pub mod validation;

pub use types::block::Block;
pub use types::header::Header;
pub use types::transaction::Transaction;
