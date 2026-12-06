//! Errors from the side-effect-free core.

use bitcoin::Network;
use bitcoin::block::BlockHash;
use thiserror::Error;

use crate::clock::ClockModeKind;

/// Errors from the side-effect-free core.
///
/// Everything here is deterministic given the store contents and the inputs:
/// there is no network, no internal clock, no concurrency and no hidden I/O behind any
/// of these.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("database error: {0}")]
    Database(#[from] redb::DatabaseError),

    #[error("transaction error: {0}")]
    Transaction(#[from] redb::TransactionError),

    #[error("storage error: {0}")]
    Storage(#[from] redb::StorageError),

    #[error("table error: {0}")]
    Table(#[from] redb::TableError),

    #[error("commit error: {0}")]
    Commit(#[from] redb::CommitError),

    #[error("no chain: the store has no trusted checkpoints and the configuration supplied none")]
    NoChain,

    #[error(
        "stored checkpoint at height {height} is {stored}; the configuration supplies {configured}"
    )]
    CheckpointMismatch {
        height: u64,
        stored: BlockHash,
        configured: BlockHash,
    },

    #[error(
        "the configured checkpoint at height {height} has no stored header below a later checkpoint"
    )]
    CheckpointHole { height: u64 },

    #[error("malformed trusted checkpoint line {line}: {detail}")]
    CheckpointFormat { line: usize, detail: String },

    #[error("checkpoint at height {height} contradicts the final block at height {finalized}")]
    CheckpointContradictsFinal { height: u64, finalized: u64 },

    #[error(
        "final block at height {height} has time {time}, before the hashrate fit starts in 2014"
    )]
    FinalBlockBeforeHashrateFit { height: u64, time: u64 },

    #[error("unknown ancestor {0}: the batch does not link to any stored header")]
    UnknownAncestor(BlockHash),

    #[error("bad proof of work at height {height}: {detail}")]
    BadPow { height: u64, detail: String },

    #[error("wrong difficulty at height {height}: expected bits {expected:#010x}, got {got:#010x}")]
    BadDifficulty {
        height: u64,
        expected: u32,
        got: u32,
    },

    #[error("timestamp {got} at height {height} is not above the median-time-past {median}")]
    BadTimestamp { height: u64, median: u32, got: u32 },

    #[error("timestamp {got} at height {height} is more than {max_ahead} s after the clock {now}")]
    TimestampTooNew {
        height: u64,
        now: u64,
        got: u32,
        max_ahead: u64,
    },

    #[error("header at height {height} does not link to {expected}")]
    LinkBreak { height: u64, expected: BlockHash },

    #[error("store was initialized for {stored}, not {opened}")]
    NetworkMismatch { stored: Network, opened: Network },

    #[error("store was initialized in {stored:?} clock mode, not {opened:?}")]
    ClockModeMismatch {
        stored: ClockModeKind,
        opened: ClockModeKind,
    },

    #[error("network {0} is not supported; use mainnet, testnet3, or regtest")]
    UnsupportedNetwork(Network),

    #[error("fork at height {fork} is at or below the final block {finalized}")]
    ForkBelowFinalized { fork: u64, finalized: u64 },

    #[error("fork at height {fork} is at or below the latest checkpoint {checkpoint}")]
    ForkBelowCheckpoint { fork: u64, checkpoint: u64 },

    #[error("rootstock: {0}")]
    Rootstock(String),

    #[error("coinbase at height {height} is not for the canonical block {block_hash}")]
    CoinbaseNotCanonical { height: u64, block_hash: BlockHash },

    #[error("invalid coinbase/proof at height {height}: {detail}")]
    CoinbaseInvalid { height: u64, detail: String },

    #[error("stored coinbase at height {height} does not decode: {detail}")]
    CoinbaseDecode { height: u64, detail: String },

    #[error("internal: {0}")]
    Internal(String),
}
