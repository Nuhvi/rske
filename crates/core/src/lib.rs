//! # rsk-core — the side-effect-free core
//!
//! The deterministic heart of Rske's fast-IBD plan: keep the Bitcoin
//! canonical chain, decide when its view is final enough to start a Rootstock
//! sync, and carry Rootstock header trees rooted at trusted anchors in the
//! same store.
//!
//! No concurrency, no network, no internal clock, no hidden I/O. Time is an
//! input, never a hidden dependency. The only state is a
//! redb-backed store, reached only through a transaction: [`Core`] opens a read
//! snapshot or the writer at the start of each method.
//!

// Tests read/write a deterministic in-memory store and conventionally use
// `unwrap`; keep the strict lint for production code only.
#![cfg_attr(test, allow(clippy::unwrap_used))]
// The error enum deliberately mirrors redb's error types (`thiserror`), which
// makes `Result<_, Error>` larger than clippy's default threshold. That shape
// is intentional; every fallible method returns it.
#![allow(clippy::result_large_err)]

mod btc;
mod clock;
mod coinbase_tag;
mod core;
mod error;
mod rsk;
mod store;

#[cfg(test)]
#[path = "../specs/mod.rs"]
mod specs;

pub use btc::checkpoints::parse as embedded_checkpoints;
pub use btc::finality::COINBASE_MATURITY;
#[cfg(test)]
pub(crate) use btc::validation::MEDIAN_TIME_PAST;
pub use btc::{
    BtcFinalBlock, Coinbase, CoinbaseTag, CoinbaseTags, FinalizedCheckpoints, SubmitBitcoinOutcome,
    bip34_height,
};
pub use clock::{ClockMode, ClockModeKind, Clocked, Clockless};
pub use coinbase_tag::Tag;
pub(crate) use core::{Action, Outcome};
pub use core::{Config, Core};
#[cfg(test)]
pub(crate) use core::{CoreState, ForkState, RskState, StoredHeader};
pub use error::Error;
pub use rsk::{
    FIVE_SIGMA_ALPHA, HeaderRef, RootScore, RskEntry, RskHeadersBack, RskSubmitOutcome, RskUncle,
    Scoreboard, Share, min_tags_for_fraud_proof, oldest_checkpoint, required_endorsements, score,
};
#[cfg(test)]
pub(crate) use store::DIFFICULTY_PERIOD;
