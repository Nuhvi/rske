//! The [`Core`] handle: one redb-backed store, opened once and shared by the
//! Bitcoin and Rootstock trees.
//!
//! This module owns the handle, how it is built, and the two things that make
//! the core a state machine rather than a bag of methods:
//!
//! * [`Action`] — every state-changing operation the node can ask for. The I/O
//!   driver turns a network event into one of these and calls [`Core::apply`];
//!   the public mutators are thin wrappers around the same call.
//! * [`CoreState`] — the whole stored state, read in one transaction. Tests use
//!   it to deduplicate explored states; a reader uses it to see the tree.
//!
//! The behaviour lives with the domain: [`crate::btc`] and [`crate::rsk`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use alloy_primitives::B256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::consensus::Params;
use bitcoin::hashes::Hash as _;
use bitcoin::merkle_tree::MerkleBlock;
use bitcoin::transaction::Transaction;
use rsk_consensus::config::ChainConfig;

use crate::error::Error;
use crate::rsk;
use crate::store::{ForkMeta, ReadTxn, Store};
use crate::{RskEntry, RskSubmitOutcome, SubmitBitcoinOutcome, Tag};

/// The storage backend a [`Core`] opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreConfig {
    /// A file-backed redb store at this path.
    File(PathBuf),
    /// A volatile in-memory store.
    Memory,
}

/// The automatic partition evidence the readiness call may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Estimate {
    /// The bottom price-law work estimate. The default on every network; only
    /// mainnet uses it, because test networks permit minimum-difficulty
    /// blocks.
    PowerLaw,
    /// No automatic estimate. A call that tests the estimate returns
    /// `PartitionUnchecked`; the caller uses the trusted call.
    Disabled,
}

/// Everything a [`Core`] is built from.
///
/// [`Config::open`] and [`Config::in_memory`] fill the fields from the
/// network defaults. The public fields let a test change a consensus parameter
/// or tune the readiness policy.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where the store lives.
    pub store: StoreConfig,
    /// Bitcoin consensus parameters used for header validation. The network
    /// they name also selects the readiness policy, so there is no second copy
    /// of the network on the handle. Change them through
    /// [`Config::with_params`] so the Rootstock configuration follows.
    pub params: Params,
    /// Rootstock consensus parameters the RSK tree validates against.
    /// [`Config::with_params`] keeps this in step with `params.network`.
    pub rsk_chain: Arc<ChainConfig>,
    /// The automatic partition evidence. The default is
    /// [`Estimate::PowerLaw`].
    pub estimate: Estimate,
    /// The freshness window of the automatic call, in seconds. The tip header's
    /// own time must be within this window of the caller's clock. The default
    /// is one hour.
    pub freshness: u64,
    /// The confirmation depth of the readiness target, in blocks. The default
    /// is [`crate::COINBASE_MATURITY`], which is 100; zero names the tip.
    pub final_confirmations: u64,
    /// The trusted checkpoints fixed at each open.
    ///
    /// The embedded set on mainnet, genesis on every other network, or a
    /// caller list. Entry `k` sits at `k * DIFFICULTY_PERIOD`. The store
    /// adopts the entries a shorter set left behind; a submission never
    /// extends the set.
    checkpoints: CheckpointSource,
    /// A test-only expected-work override. Production never sets it.
    #[cfg(test)]
    pub(crate) estimate_override: Option<alloy_primitives::U256>,
}

/// Where the trusted checkpoints come from.
#[derive(Debug, Clone)]
pub(crate) enum CheckpointSource {
    /// The trusted checkpoints compiled into the crate: the embedded set on
    /// mainnet, genesis on every other network.
    Embedded,
    /// A caller list, with heights resolved from the position.
    List(Vec<(u64, BitcoinHeader)>),
    /// An explicit list at explicit heights. Test-only: the synthetic fixtures
    /// start at a recent height instead of genesis.
    #[cfg(test)]
    Explicit(Vec<(u64, BitcoinHeader)>),
}

impl Config {
    /// A file-backed store at `path`, with the network defaults.
    pub fn open(path: impl Into<PathBuf>, network: Network) -> Self {
        Self {
            store: StoreConfig::File(path.into()),
            params: Params::new(network),
            rsk_chain: rsk::chain_config(network),
            estimate: Estimate::PowerLaw,
            freshness: 3_600,
            final_confirmations: crate::COINBASE_MATURITY,
            checkpoints: CheckpointSource::Embedded,
            #[cfg(test)]
            estimate_override: None,
        }
    }

    /// An in-memory store, with the network defaults.
    pub fn in_memory(network: Network) -> Self {
        Self {
            store: StoreConfig::Memory,
            params: Params::new(network),
            rsk_chain: rsk::chain_config(network),
            estimate: Estimate::PowerLaw,
            freshness: 3_600,
            final_confirmations: crate::COINBASE_MATURITY,
            checkpoints: CheckpointSource::Embedded,
            #[cfg(test)]
            estimate_override: None,
        }
    }

    /// The trusted checkpoints for this configuration, resolved for its network.
    pub(crate) fn resolve_checkpoints(&self) -> Result<Vec<(u64, BitcoinHeader)>, Error> {
        let entries = match &self.checkpoints {
            #[cfg(test)]
            CheckpointSource::Explicit(entries) => return Ok(entries.clone()),
            CheckpointSource::List(entries) => entries.clone(),
            CheckpointSource::Embedded => match self.params.network {
                Network::Bitcoin => crate::btc::checkpoints::parse()?,
                network => vec![(0, genesis_block(network).header)],
            },
        };
        Self::validate_trusted(&entries, self.params.network)?;
        Ok(entries)
    }

    /// Check the set shape that the public paths must satisfy: one header per
    /// difficulty period from the network genesis.
    fn validate_trusted(entries: &[(u64, BitcoinHeader)], network: Network) -> Result<(), Error> {
        let Some((height, first)) = entries.first() else {
            return Err(Error::CheckpointFormat {
                line: 0,
                detail: "empty checkpoint set".into(),
            });
        };
        if *height != 0 || first.block_hash() != genesis_block(network).header.block_hash() {
            return Err(Error::CheckpointFormat {
                line: 0,
                detail: "entry zero is not the network genesis".into(),
            });
        }
        Ok(())
    }

    /// Fix the trusted checkpoints to a list of period-start headers.
    ///
    /// Entry `k` sits at height `k * DIFFICULTY_PERIOD`; entry zero must be the
    /// network genesis. The open adopts the entries that a shorter set left
    /// behind, and a submission never extends the set.
    pub fn with_trusted_checkpoints(mut self, headers: &[BitcoinHeader]) -> Self {
        let period = crate::DIFFICULTY_PERIOD;
        self.checkpoints = CheckpointSource::List(
            headers
                .iter()
                .enumerate()
                .map(|(k, header)| (k as u64 * period, *header))
                .collect(),
        );
        self
    }

    /// Replace the embedded trusted checkpoints with an explicit list.
    ///
    /// Test-only: the synthetic fixtures start at a recent height instead of
    /// genesis, so they keep explicit heights and skip the genesis check.
    #[cfg(test)]
    pub(crate) fn with_checkpoints(mut self, entries: &[(u64, BitcoinHeader)]) -> Self {
        self.checkpoints = CheckpointSource::Explicit(entries.to_vec());
        self
    }

    /// Replace the Bitcoin consensus parameters.
    ///
    /// The Rootstock configuration follows the network the parameters name.
    pub fn with_params(mut self, params: Params) -> Self {
        self.rsk_chain = rsk::chain_config(params.network);
        self.params = params;
        self
    }

    /// Set the automatic partition evidence.
    pub fn with_estimate(mut self, estimate: Estimate) -> Self {
        self.estimate = estimate;
        self
    }

    /// Set the freshness window of the automatic call, in seconds.
    pub fn with_freshness(mut self, seconds: u64) -> Self {
        self.freshness = seconds;
        self
    }

    /// Set the confirmation depth of the readiness target, in blocks.
    pub fn with_final_confirmations(mut self, depth: u64) -> Self {
        self.final_confirmations = depth;
        self
    }

    /// Override the expected work with a fixed value.
    ///
    /// Test-only: a scenario names the exact expected work, so the equal and
    /// one-unit-below boundaries are reachable with the production difficulty
    /// checks on. This is a test seam, not a production switch.
    #[cfg(test)]
    pub(crate) fn with_estimate_override(mut self, expected: alloy_primitives::U256) -> Self {
        self.estimate_override = Some(expected);
        self
    }
}

/// The side-effect-free core: a thin, deterministic layer over a redb-backed
/// store.
///
/// No concurrency, no network, no internal clock, no hidden I/O — the caller
/// supplies data, time and reads back outcomes.
pub struct Core {
    pub(crate) store: Store,
    pub(crate) config: Config,
}

impl Core {
    /// Open a core with the given configuration.
    ///
    /// The store is initialized before the handle is returned: a fresh store
    /// gets the configured trusted checkpoints, and an existing store must
    /// agree with them.
    pub fn new(config: Config) -> Result<Self, Error> {
        if matches!(config.params.network, Network::Testnet4 | Network::Signet) {
            return Err(Error::UnsupportedNetwork(config.params.network));
        }
        let store = match &config.store {
            StoreConfig::File(path) => Store::open(path)?,
            StoreConfig::Memory => Store::in_memory()?,
        };
        let core = Self { store, config };
        core.initialize_with_checkpoints()?;
        Ok(core)
    }

    /// Open a file-backed store for the given network.
    ///
    /// The readiness policy is selected by the network: mainnet can use the
    /// automatic work estimate, every other network needs the trusted call.
    pub fn open(path: &Path, network: Network) -> Result<Self, Error> {
        Self::new(Config::open(path, network))
    }

    /// Open an in-memory store (no disk I/O) for the given network.
    pub fn in_memory(network: Network) -> Result<Self, Error> {
        Self::new(Config::in_memory(network))
    }

    /// Open an in-memory store with explicit consensus parameters. The network
    /// they name selects the readiness policy and the Rootstock configuration.
    pub fn in_memory_with_params(params: Params) -> Result<Self, Error> {
        Self::new(Config::in_memory(params.network).with_params(params))
    }

    /// Drop every Bitcoin table and initialize again from the configuration
    /// (destructive: replay from an empty store).
    pub fn reset(&self) -> Result<(), Error> {
        self.store.reset_btc()?;
        self.initialize_with_checkpoints()
    }

    /// Drop every Rootstock table, keeping the Bitcoin side intact.
    pub fn reset_rsk(&self) -> Result<(), Error> {
        self.store.reset_rsk()
    }

    /// The single entry point for every state change.
    ///
    /// The node's I/O driver maps a network event to one [`Action`]; the public
    /// mutators on [`Core`] do the same and unwrap the expected [`Outcome`].
    /// Every action runs in its own transaction, so it is all-or-nothing.
    pub fn apply(&self, action: Action<'_>) -> Result<Outcome, Error> {
        Ok(match action {
            Action::SubmitBitcoinHeaders { headers, now } => {
                Outcome::BitcoinSubmitted(self.submit_bitcoin_headers_impl(headers, now)?)
            }
            Action::StoreCoinbase {
                height,
                block_hash,
                coinbase,
                merkle_block,
            } => {
                self.store_coinbase_impl(height, block_hash, coinbase, merkle_block)?;
                Outcome::CoinbaseStored
            }
            Action::SetCoinbaseTag { height, tag } => {
                Outcome::CoinbaseTagUpdated(self.set_coinbase_tag_impl(height, tag)?)
            }
            Action::PruneCoinbases => Outcome::CoinbasesPruned(self.prune_coinbases_impl()?),
            Action::ProposeCheckpoint { entry } => {
                Outcome::CheckpointProposed(self.propose_checkpoint_impl(entry)?)
            }
            Action::SubmitRskHeaders { entries } => {
                Outcome::RskSubmitted(self.submit_rsk_headers_impl(entries)?)
            }
            Action::SubmitRskHeadersWithoutUncles { entries } => {
                Outcome::RskSubmitted(self.submit_rsk_headers_without_uncles_impl(entries)?)
            }
            Action::SetRskSyncTip { hash } => {
                self.set_rsk_sync_tip_impl(hash)?;
                Outcome::SyncTipSet
            }
            Action::CheckRootstockIbdReadiness { now } => {
                Outcome::ReadinessChecked(self.check_rootstock_ibd_readiness_impl(now)?)
            }
            Action::CheckRootstockIbdReadinessTrusted => Outcome::ReadinessChecked(
                crate::Readiness::Ready(self.check_rootstock_ibd_readiness_trusted_impl()?),
            ),
        })
    }

    /// The whole stored state, read in one transaction.
    ///
    /// This is what a reader wants and what a test uses to deduplicate explored
    /// states: the canonical chain alone is not enough, because a store holding
    /// a blocked fork looks identical to one without it.
    ///
    /// This is a point-in-time snapshot, not a streaming read. For the row
    /// collections that can grow without bound, use the iterators
    /// ([`Core::stored_headers`], [`Core::canonical_headers`],
    /// [`Core::finalized_checkpoints`], [`Core::coinbase_tags`],
    /// [`Core::rsk_headers_back`]).
    pub fn state(&self) -> Result<CoreState, Error> {
        let txn = self.store.read()?;
        let mut forks: Vec<ForkState> = txn
            .all_forks()?
            .into_iter()
            .map(|(id, meta)| ForkState {
                id,
                forkpoint: meta.forkpoint,
                parent: meta.parent,
                tip_height: meta.tip_height,
                tip_hash: meta.tip_hash.to_byte_array(),
                tip_work: meta.tip_work.to_be_bytes(),
            })
            .collect();
        forks.sort_by_key(|fork| fork.id);

        let mut roots = txn.rsk_roots()?;
        roots.sort_unstable();

        let finalized = match txn.finalized_mark()? {
            None => None,
            Some((height, hash)) => {
                let time = match txn.locate(&hash)? {
                    Some((fork, stored_height)) => txn
                        .header_at(fork, stored_height)?
                        .map_or(0, |header| u64::from(header.time)),
                    None => 0,
                };
                Some(crate::FinalizedMark { height, hash, time })
            }
        };

        Ok(CoreState {
            network: txn.network()?,
            best_fork: txn.best_fork()?,
            finalized,
            checkpoint_floor: txn.checkpoint_floor()?,
            now_hwm: txn.now_hwm()?,
            forks,
            rootstock: RskState {
                forest: txn.rsk_all_hashes()?,
                roots,
                sync_tip: txn.rsk_sync_meta()?,
                sync_tip_header: txn.rsk_sync_tip()?,
            },
        })
    }

    /// Every stored Bitcoin header and the fork/height it occupies.
    ///
    /// [`CoreState`] reports fork metadata, not the rows themselves: a header
    /// on a blocked fork is invisible through the canonical readers. This is
    /// the observability view a model-based test needs to compare its predicted
    /// stored set with the real one.
    ///
    /// The rows are streamed from the read snapshot: a caller that only needs
    /// the first few does not pay for the whole tree.
    pub fn stored_headers(&self) -> Result<StoredHeaders, Error> {
        let txn = self.store.read()?;
        let forks = txn.all_forks()?;
        Ok(StoredHeaders {
            txn,
            forks: forks.into_iter(),
            current: None,
        })
    }

    /// The canonical chain, oldest first, streamed from one read snapshot.
    ///
    /// The first row is the first trusted checkpoint of the root fork, which
    /// may be above height 0. Between the first and highest trusted
    /// checkpoints the iterator yields each period-boundary checkpoint; above
    /// the highest trusted checkpoint it yields every contiguous height
    /// through the tip. Yields an [`Error::Internal`] once if a canonical
    /// height has no stored row.
    pub fn canonical_headers(&self) -> Result<CanonicalHeaders, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(CanonicalHeaders::empty());
        };
        let Some((tip, _)) = txn.fork_tip(best)? else {
            return Ok(CanonicalHeaders::empty());
        };
        // The root fork may start above height 0 (the embedded checkpoints or
        // a test checkpoint). The canonical read starts at the first trusted
        // checkpoint, not at the virtual block below it.
        let start = txn.fork_meta(0)?.map_or(0, |meta| meta.forkpoint);
        Ok(CanonicalHeaders {
            txn: Some(txn),
            best,
            next: start,
            tip,
        })
    }

    /// Where a stored block lives, canonical or not.
    pub fn locate(&self, hash: &BlockHash) -> Result<Option<(u64, u64)>, Error> {
        self.store.read()?.locate(hash)
    }
}

/// Every state-changing operation the node can ask the core to perform.
#[derive(Debug)]
pub enum Action<'a> {
    /// Submit a run of Bitcoin headers at the caller's clock.
    SubmitBitcoinHeaders {
        headers: &'a [BitcoinHeader],
        /// The caller's clock, when it has one. `None` skips the future-time
        /// check and runs the requirement on the stored high-water mark and
        /// the chain time at the best tip.
        now: Option<u64>,
    },
    /// Store a canonical coinbase and its inclusion proof.
    StoreCoinbase {
        height: u64,
        block_hash: BlockHash,
        coinbase: &'a Transaction,
        merkle_block: &'a MerkleBlock,
    },
    /// Backfill the cached tag on a coinbase row.
    SetCoinbaseTag { height: u64, tag: Option<Tag> },
    /// Drop coinbases below the retention floor.
    PruneCoinbases,
    /// Propose an RSK checkpoint block and make it a forest root.
    ProposeCheckpoint { entry: &'a RskEntry },
    /// Validate and store a contiguous RSK run with its uncle lists.
    SubmitRskHeaders { entries: &'a [RskEntry] },
    /// Validate and store a contiguous RSK run without uncle bodies.
    SubmitRskHeadersWithoutUncles { entries: &'a [RskEntry] },
    /// Record the newest committed RSK header.
    SetRskSyncTip { hash: B256 },
    /// Test the automatic readiness conditions and advance the mark when they
    /// pass. `now` is the caller's clock.
    CheckRootstockIbdReadiness { now: u64 },
    /// Advance the mark on the caller's assertion that it is not partitioned.
    CheckRootstockIbdReadinessTrusted,
}

/// What [`Core::apply`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    BitcoinSubmitted(SubmitBitcoinOutcome),
    CoinbaseStored,
    CoinbaseTagUpdated(bool),
    CoinbasesPruned(usize),
    CheckpointProposed(B256),
    RskSubmitted(RskSubmitOutcome),
    SyncTipSet,
    ReadinessChecked(crate::Readiness),
}

/// The whole stored state, as [`Core::state`] reports it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoreState {
    pub network: Option<Network>,
    pub best_fork: Option<u64>,
    /// The finality mark as a stored block identity.
    pub finalized: Option<crate::FinalizedMark>,
    /// The height of the highest stored trusted checkpoint.
    pub checkpoint_floor: Option<u64>,
    pub now_hwm: Option<u64>,
    pub forks: Vec<ForkState>,
    pub rootstock: RskState,
}

/// One stored Bitcoin header, with the fork and height it occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StoredHeader {
    pub fork: u64,
    pub height: u64,
    pub hash: BlockHash,
}

/// Streams every stored Bitcoin header, one row at a time.
///
/// Created by [`Core::stored_headers`]. Rows are grouped by fork and ascending
/// height. The underlying read snapshot is held for the life of the iterator.
pub struct StoredHeaders {
    txn: ReadTxn,
    forks: std::vec::IntoIter<(u64, ForkMeta)>,
    current: Option<(u64, u64, u64)>, // (fork, next height, tip height)
}

impl Iterator for StoredHeaders {
    type Item = Result<StoredHeader, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((fork, height, tip)) = self.current {
                if height <= tip {
                    match self.txn.next_stored_header(fork, height, tip) {
                        Ok(Some((stored_height, header))) => {
                            self.current = Some((fork, stored_height + 1, tip));
                            return Some(Ok(StoredHeader {
                                fork,
                                height: stored_height,
                                hash: header.block_hash(),
                            }));
                        }
                        Ok(None) => self.current = None,
                        Err(error) => {
                            self.current = None;
                            self.forks = Vec::new().into_iter();
                            return Some(Err(error));
                        }
                    }
                } else {
                    self.current = None;
                }
            }

            let (fork, meta) = self.forks.next()?;
            if meta.tip_height >= meta.forkpoint {
                self.current = Some((fork, meta.forkpoint, meta.tip_height));
            }
        }
    }
}

/// Streams the canonical Bitcoin chain, oldest first, starting at the first
/// trusted checkpoint.
///
/// Created by [`Core::canonical_headers`]. Holds one read snapshot while it
/// yields rows.
pub struct CanonicalHeaders {
    txn: Option<ReadTxn>,
    best: u64,
    next: u64,
    tip: u64,
}

impl CanonicalHeaders {
    fn empty() -> Self {
        Self {
            txn: None,
            best: 0,
            next: 0,
            tip: 0,
        }
    }
}

impl Iterator for CanonicalHeaders {
    type Item = Result<BitcoinHeader, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let txn = self.txn.as_ref()?;
        if self.next > self.tip {
            self.txn = None;
            return None;
        }
        let height = self.next;
        self.next = match txn.header_at(self.best, height + 1) {
            Ok(None)
                if height.is_multiple_of(crate::DIFFICULTY_PERIOD)
                    && txn
                        .checkpoint_at(height + crate::DIFFICULTY_PERIOD)
                        .ok()
                        .flatten()
                        .is_some() =>
            {
                height + crate::DIFFICULTY_PERIOD
            }
            _ => height + 1,
        };
        match txn.header_at(self.best, height) {
            Ok(Some(header)) => Some(Ok(header)),
            Ok(None) => {
                self.txn = None;
                Some(Err(Error::Internal(format!(
                    "missing canonical header at height {height}"
                ))))
            }
            Err(error) => {
                self.txn = None;
                Some(Err(error))
            }
        }
    }
}

/// One Bitcoin fork: its identity, parent and tip.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ForkState {
    pub id: u64,
    pub forkpoint: u64,
    pub parent: Option<u64>,
    pub tip_height: u64,
    pub tip_hash: [u8; 32],
    pub tip_work: [u8; 32],
}

/// The Rootstock forest: stored headers, proposed roots and the sync tip.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct RskState {
    /// Every stored header hash, sorted.
    pub forest: Vec<[u8; 32]>,
    /// Every proposed RSK checkpoint root, sorted.
    pub roots: Vec<[u8; 32]>,
    /// The recorded sync tip exactly as stored (may name an unstored header).
    pub sync_tip: Option<[u8; 32]>,
    /// What `rsk_sync_tip` resolves to: a stored header, or nothing.
    pub sync_tip_header: Option<([u8; 32], u64)>,
}
