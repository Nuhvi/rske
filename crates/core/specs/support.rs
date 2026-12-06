//! Shared fixtures for the executable specifications.
//!
//! The machines and the rule scenarios both build synthetic Bitcoin chains.
//! They use the same relaxed proof-of-work limit and the same in-memory
//! [`Core`], so the fixtures live here instead of in either test file.
//!
//! The chain and finality specs seed a [`History`] directly: trusted
//! checkpoints, fork rows, cumulative work, the best fork, the final block and
//! the caller-clock mark. The state machine then varies that history and one or
//! more submitted headers, rather than mining a path to a state.
//!
//! The deterministic scenarios start at [`CHECKPOINT_HEIGHT`] with
//! [`EASY_BITS`], so headers mine in a few hashes. The generated histories
//! sample a latest checkpoint near the current tip, with a tail back to about
//! ten years ago.

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::TxMerkleNode;
use bitcoin::block::{Block, BlockHash, Header as BitcoinHeader, Version};
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::consensus::Params;
use bitcoin::hashes::Hash as _;
use bitcoin::merkle_tree::MerkleBlock;
use bitcoin::pow::{CompactTarget, Target, Work};
use bitcoin::transaction::Transaction;

use crate::store::Store;
use crate::{Action, Clocked, Config, Core, DIFFICULTY_PERIOD, Error, Outcome};

/// The work of one header, computed from its target.
///
/// The test model computes this itself rather than calling the production
/// helper, so a broken helper cannot agree with itself.
pub(super) fn model_work(header: &BitcoinHeader) -> Work {
    header.target().to_work()
}

/// `work` repeated `n` times as one 256-bit value.
fn scale_work(work: Work, n: u64) -> Work {
    let value = U256::from_be_slice(&work.to_be_bytes());
    Work::from_be_bytes(value.wrapping_mul(U256::from(n)).to_be_bytes())
}

/// One fork in a test history.
///
/// `rows` holds only the headers this fork owns. The base trunk (fork 0) owns
/// its checkpoint rows and the rows above them; a child fork owns its rows from
/// `forkpoint` upward. The block below `forkpoint` comes from the parent.
#[derive(Clone, Debug)]
pub(super) struct HistoryFork {
    pub(super) id: u64,
    pub(super) parent: Option<u64>,
    pub(super) forkpoint: u64,
    pub(super) forkpoint_hash: BlockHash,
    pub(super) rows: Vec<(u64, BitcoinHeader, Work)>,
}

impl HistoryFork {
    pub(super) fn tip_height(&self) -> u64 {
        self.rows.last().expect("a fork has a row").0
    }

    pub(super) fn tip_hash(&self) -> BlockHash {
        self.rows.last().expect("a fork has a row").1.block_hash()
    }

    pub(super) fn tip_work(&self) -> Work {
        self.rows.last().expect("a fork has a row").2
    }
}

/// A store history used to initialize a test `Core`.
///
/// This is the state a node would have reached through earlier transitions:
/// trusted checkpoints, every fork's rows, the best fork, the final block and
/// the caller-clock mark. `core_from_history` owns the database write, so a
/// test does not have to mine or validate a path to the state it wants.
#[derive(Clone, Debug)]
pub(super) struct History {
    pub(super) checkpoints: Vec<(u64, BitcoinHeader)>,
    pub(super) forks: Vec<HistoryFork>,
    pub(super) best_fork: u64,
    pub(super) final_height: u64,
    pub(super) final_hash: BlockHash,
    pub(super) caller_clock: Option<u64>,
}

impl History {
    /// A history with one base trunk and the given trusted checkpoints.
    pub(super) fn new(checkpoints: Vec<(u64, BitcoinHeader)>) -> Self {
        assert!(!checkpoints.is_empty(), "a history needs a checkpoint");
        let mut rows = Vec::with_capacity(checkpoints.len());
        let mut cumulative = Work::from_be_bytes([0; 32]);
        let mut previous_work = cumulative;
        for (index, (height, header)) in checkpoints.iter().enumerate() {
            let work = model_work(header);
            cumulative = if index == 0 {
                work
            } else {
                cumulative + scale_work(previous_work, DIFFICULTY_PERIOD - 1) + work
            };
            previous_work = work;
            rows.push((*height, *header, cumulative));
        }
        let latest = checkpoints.last().expect("checked non-empty").0;
        let latest_hash = checkpoints
            .last()
            .expect("checked non-empty")
            .1
            .block_hash();
        Self {
            checkpoints,
            forks: vec![HistoryFork {
                id: 0,
                parent: None,
                forkpoint: rows[0].0,
                forkpoint_hash: rows[0].1.block_hash(),
                rows,
            }],
            best_fork: 0,
            final_height: latest,
            final_hash: latest_hash,
            caller_clock: None,
        }
    }

    /// A one-checkpoint history with a contiguous trunk above it.
    pub(super) fn trunk(height: u64, checkpoint: BitcoinHeader, trunk: &[BitcoinHeader]) -> Self {
        let mut history = Self::new(vec![(height, checkpoint)]);
        history.push_trunk(trunk);
        history
    }

    /// Append a contiguous run above the base trunk's tip.
    pub(super) fn push_trunk(&mut self, headers: &[BitcoinHeader]) {
        let mut previous_hash = self.forks[0].tip_hash();
        let mut height = self.forks[0].tip_height();
        let mut cumulative = self.forks[0].tip_work();
        for header in headers {
            height += 1;
            assert_eq!(
                header.prev_blockhash, previous_hash,
                "a trunk run must link to the trunk tip"
            );
            cumulative = cumulative + model_work(header);
            previous_hash = header.block_hash();
            self.forks[0].rows.push((height, *header, cumulative));
        }
    }

    /// The fork on `fork_id`'s ancestor chain that owns `height`: the first
    /// fork whose forkpoint is at or below it.
    pub(super) fn owner_fork(&self, mut fork: u64, height: u64) -> u64 {
        loop {
            let current = self.fork(fork);
            if height >= current.forkpoint {
                return fork;
            }
            fork = current
                .parent
                .expect("the parent chain reaches the parent block");
        }
    }

    /// Add a child fork above `parent_height` on `parent`.
    ///
    /// `headers` are the rows the child owns: the first sits at
    /// `parent_height + 1` and names the parent block; every later header
    /// names the previous block. `parent` must be the fork that owns
    /// `parent_height`, as a submission would have found it.
    pub(super) fn add_fork(
        &mut self,
        parent: u64,
        parent_height: u64,
        headers: &[BitcoinHeader],
    ) -> u64 {
        assert!(!headers.is_empty(), "a fork needs a row");
        assert_eq!(
            self.owner_fork(parent, parent_height),
            parent,
            "a child fork must attach to the fork that owns the parent block"
        );
        let parent_hash = self
            .chain_block(parent, parent_height)
            .expect("the parent block is on the parent chain");
        let mut previous_hash = parent_hash;
        let mut cumulative = self
            .chain_row(parent, parent_height)
            .expect("the parent row")
            .1;
        let mut rows = Vec::with_capacity(headers.len());
        let forkpoint = parent_height + 1;
        for (offset, header) in headers.iter().enumerate() {
            assert_eq!(
                header.prev_blockhash, previous_hash,
                "a child run must link to its parent"
            );
            cumulative = cumulative + model_work(header);
            previous_hash = header.block_hash();
            rows.push((forkpoint + offset as u64, *header, cumulative));
        }
        let id = self.forks.len() as u64;
        self.forks.push(HistoryFork {
            id,
            parent: Some(parent),
            forkpoint,
            forkpoint_hash: headers[0].block_hash(),
            rows,
        });
        id
    }

    /// Make the heaviest fork best. Ties keep the lowest fork id.
    pub(super) fn set_best_heaviest(&mut self) {
        let mut best = self.forks[0].id;
        let mut best_work = self.forks[0].tip_work();
        for fork in &self.forks[1..] {
            if fork.tip_work() > best_work {
                best = fork.id;
                best_work = fork.tip_work();
            }
        }
        self.best_fork = best;
    }

    pub(super) fn set_final(&mut self, height: u64, hash: BlockHash) {
        self.final_height = height;
        self.final_hash = hash;
    }

    pub(super) fn set_clock(&mut self, now: Option<u64>) {
        self.caller_clock = now;
    }

    pub(super) fn fork(&self, id: u64) -> &HistoryFork {
        self.forks
            .iter()
            .find(|fork| fork.id == id)
            .expect("a live fork")
    }

    /// The row at `height` on `fork_id`'s chain, walking ancestors below its
    /// forkpoint. A gap in the checkpoint spine returns `None`.
    pub(super) fn chain_row_opt(&self, fork_id: u64, height: u64) -> Option<(BitcoinHeader, Work)> {
        let fork = self.forks.iter().find(|fork| fork.id == fork_id)?;
        if height > fork.tip_height() {
            return None;
        }
        if let Some((_, header, work)) = fork.rows.iter().find(|(h, _, _)| *h == height) {
            return Some((*header, *work));
        }
        if height < fork.forkpoint {
            return self.chain_row_opt(fork.parent?, height);
        }
        None
    }

    pub(super) fn chain_row(&self, fork_id: u64, height: u64) -> Option<(BitcoinHeader, Work)> {
        self.chain_row_opt(fork_id, height)
    }

    pub(super) fn chain_block(&self, fork_id: u64, height: u64) -> Option<BlockHash> {
        self.chain_row_opt(fork_id, height)
            .map(|(header, _)| header.block_hash())
    }

    /// The stored heights this fork owns, ascending.
    pub(super) fn stored_heights(&self, fork_id: u64) -> Vec<u64> {
        self.fork(fork_id).rows.iter().map(|(h, _, _)| *h).collect()
    }

    /// Check the structural invariants every history must satisfy.
    ///
    /// Consensus validity is deliberately not checked: a seeded header need
    /// not satisfy proof of work, difficulty or median-time-past. What must
    /// hold is the shape of the tree, the cumulative work, the best choice and
    /// the final block's placement.
    pub(super) fn assert_valid(&self) {
        assert!(!self.checkpoints.is_empty(), "a history needs a checkpoint");
        for window in self.checkpoints.windows(2) {
            assert_eq!(
                window[1].0,
                window[0].0 + DIFFICULTY_PERIOD,
                "checkpoints must be one period apart"
            );
        }
        assert!(
            self.checkpoints[0].0.is_multiple_of(DIFFICULTY_PERIOD),
            "the first checkpoint must start a period"
        );
        let latest = self.checkpoints.last().expect("checked non-empty").0;
        assert_eq!(self.forks[0].id, 0);
        assert_eq!(self.forks[0].parent, None);
        assert_eq!(self.forks[0].forkpoint, self.checkpoints[0].0);
        assert_eq!(
            self.forks[0].forkpoint_hash,
            self.checkpoints[0].1.block_hash()
        );

        let mut hashes = std::collections::HashSet::new();
        for (index, fork) in self.forks.iter().enumerate() {
            assert_eq!(fork.id, index as u64, "fork ids must be sequential");
            assert!(!fork.rows.is_empty(), "every fork has a row");
            let mut previous_work = None;
            let mut previous_height = None;
            for (height, header, work) in &fork.rows {
                if let Some(previous) = previous_height {
                    assert!(*height > previous, "fork rows must ascend");
                    if fork.parent.is_some() || *height > latest {
                        assert_eq!(*height, previous + 1, "rows must be contiguous");
                    }
                } else if fork.parent.is_some() {
                    assert_eq!(*height, fork.forkpoint, "a child starts at its forkpoint");
                }
                if let Some(previous) = previous_work {
                    assert!(*work > previous, "work must increase along a fork");
                }
                assert!(hashes.insert(header.block_hash()), "duplicate header hash");
                previous_height = Some(*height);
                previous_work = Some(*work);
            }
            if let Some(parent) = fork.parent {
                assert!(parent < fork.id, "a parent fork has a lower id");
                assert!(
                    fork.forkpoint > self.fork(parent).forkpoint,
                    "a child fork must start above its parent's forkpoint"
                );
                assert!(
                    fork.forkpoint > latest,
                    "a child fork must start above the latest checkpoint"
                );
                assert_eq!(
                    fork.forkpoint_hash,
                    fork.rows[0].1.block_hash(),
                    "the forkpoint hash is the first child header"
                );
                assert_eq!(
                    fork.rows[0].1.prev_blockhash,
                    self.chain_block(parent, fork.forkpoint - 1)
                        .expect("the parent block is on the parent chain"),
                    "the first child header names the parent block"
                );
            }
        }

        for (height, header) in &self.checkpoints {
            assert_eq!(
                self.forks[0]
                    .rows
                    .iter()
                    .find(|(h, _, _)| h == height)
                    .map(|(_, h, _)| h.block_hash()),
                Some(header.block_hash()),
                "every checkpoint is a base-trunk row"
            );
        }
        for (height, _, _) in &self.forks[0].rows {
            if *height < latest {
                assert!(
                    self.checkpoints.iter().any(|(h, _)| h == height),
                    "only checkpoints may sit below the latest checkpoint"
                );
            }
        }
        for height in latest + 1..=self.forks[0].tip_height() {
            assert!(
                self.forks[0].rows.iter().any(|(h, _, _)| *h == height),
                "trunk rows above the latest checkpoint must be contiguous"
            );
        }

        let best = self.fork(self.best_fork);
        for fork in &self.forks {
            assert!(
                fork.tip_work() <= best.tip_work(),
                "the best fork must be the heaviest"
            );
        }
        assert!(
            self.final_height >= latest,
            "the final block is at or above the latest checkpoint"
        );
        assert!(
            self.final_height <= best.tip_height(),
            "the final block is at or below the best tip"
        );
        assert_eq!(
            self.chain_block(self.best_fork, self.final_height),
            Some(self.final_hash),
            "the final block is on the best chain"
        );
    }
}

/// Build a test core from a seeded store history.
///
/// The specs describe the state a prior session would have reached
/// (checkpoints, fork rows, cumulative work, best fork, final block and
/// caller-clock mark) and this helper owns the database write. The history is
/// structural test data; it is not a submission and is not validated.
pub(super) fn core_from_history(config: Config, history: &History) -> Result<Core, Error> {
    core_from_history_with(config, history, true)
}

/// A store written before the canonical index existed.
pub(super) fn core_from_history_without_canonical(
    config: Config,
    history: &History,
) -> Result<Core, Error> {
    core_from_history_with(config, history, false)
}

fn core_from_history_with(
    config: Config,
    history: &History,
    canonical: bool,
) -> Result<Core, Error> {
    history.assert_valid();
    let store = Store::in_memory()?;
    {
        let txn = store.write()?;
        txn.put_checkpoints(&history.checkpoints)?;
        let trunk_entries: Vec<(u64, &BitcoinHeader, Work)> = history.forks[0]
            .rows
            .iter()
            .map(|(height, header, work)| (*height, header, *work))
            .collect();
        txn.put_headers(0, &trunk_entries)?;
        for fork in &history.forks[1..] {
            let parent = fork.parent.expect("a child fork has a parent");
            let id = txn.create_fork(parent, fork.forkpoint, fork.forkpoint_hash)?;
            assert_eq!(id, fork.id, "fork ids must be sequential");
            let entries: Vec<(u64, &BitcoinHeader, Work)> = fork
                .rows
                .iter()
                .map(|(height, header, work)| (*height, header, *work))
                .collect();
            txn.put_headers(id, &entries)?;
        }
        txn.rebuild_canonical(history.best_fork)?;
        txn.set_best_fork(history.best_fork)?;
        txn.set_final_block(history.final_height, history.final_hash)?;
        // The store would have pruned every fork the final block excludes
        // when it advanced. Seed the same post-prune tree the model expects.
        txn.prune_to_final_block(history.final_height, history.final_hash)?;
        if let Some(now) = history.caller_clock {
            txn.set_caller_clock_mark(now)?;
        }
        if !canonical {
            txn.clear_canonical()?;
        }
        txn.set_network(config.params.network)?;
        txn.commit()?;
    }
    Ok(Core {
        store,
        config,
        mode: Default::default(),
    })
}

/// Test-only operations that reopen or reconfigure a seeded core.
///
/// An inherent impl may live in any module of the crate that defines the type,
/// so these methods stay with the specs instead of putting `#[cfg(test)]`
/// methods on the production `Core`.
impl Core<Clocked> {
    /// Replace the open configuration and run the open path again.
    pub(super) fn reopen_with(self, config: Config) -> (Self, Result<(), Error>) {
        let next = Self {
            store: self.store,
            config,
            mode: Default::default(),
        };
        let result = next.initialize_with_checkpoints();
        (next, result)
    }

    /// Replace the consensus parameters and the recorded network.
    pub(super) fn reconfigure(mut self, params: Params) -> Result<Self, Error> {
        let txn = self.store.write()?;
        txn.set_network(params.network)?;
        txn.commit()?;
        self.config = self.config.with_params(params);
        Ok(self)
    }
}

/// The relaxed proof-of-work limit the synthetic fixtures use.
///
/// It is regtest's real limit and above mainnet's real limit, so the specs can
/// submit mainnet-rule headers without mining at production difficulty.
pub(super) const EASY_BITS: u32 = 0x207f_ffff;
/// A recent mainnet difficulty-period start (2016 × 481).
///
/// Each machine starts here, so synthetic headers have recent block numbers
/// without mining recent mainnet difficulty.
pub(super) const CHECKPOINT_HEIGHT: u64 = 969_696;
/// The initial checkpoint's timestamp: 2026-10-14, near the checkpoint
/// height in the real
/// chain, so the synthetic chain has recent times.
pub(super) const CHECKPOINT_TIME: u32 = 1_792_000_000;
/// The clock the future-time machine connects at. It is a week after the
/// initial checkpoint,
/// so every ordinary header is in the past.
pub(super) const NOW: u64 = CHECKPOINT_TIME as u64 + 7 * 86_400;

/// The target the easy proof-of-work limit names.
pub(super) fn easy_target() -> Target {
    Target::from_compact(CompactTarget::from_consensus(EASY_BITS))
}

/// Mainnet consensus parameters with the proof-of-work limit relaxed to
/// [`EASY_BITS`], so the specs keep the mainnet difficulty rule but mine with
/// almost no work.
///
/// Prefer [`mainnet_spec_config`] or [`synthetic_core`]; this is for the few
/// tests that call a consensus helper with a `Params` value directly.
pub(super) fn mainnet_params() -> Params {
    let mut params = Params::new(Network::Bitcoin);
    params.max_attainable_target = easy_target();
    params
}

/// Testnet3 consensus parameters with the same relaxed limit.
///
/// The minimum-difficulty rule stays on. HDR-06 builds its testnet3 retarget
/// cases from this through [`synthetic_core_from_params`].
pub(super) fn testnet_params() -> Params {
    let mut params = Params::new(Network::Testnet);
    params.max_attainable_target = easy_target();
    params
}

/// The bar scale a fixture names by default.
///
/// The fixture's anchor is an easy-target header, so the production scale of
/// 1.0 crushes the bar to zero and every advance would pass. This scale keeps
/// the bar far above a synthetic chain instead, so a fixture that does not opt
/// into a passing bar never advances. A scenario that needs the bar to pass
/// computes its own scale.
pub(super) const BAR_SCALE: f64 = 1e9;

/// An in-memory core for the specs.
///
/// It keeps the network's consensus rules and the bar law; only the
/// proof-of-work limit is relaxed to [`EASY_BITS`], and the bar carries the
/// fixture scale [`BAR_SCALE`]. A synthetic chain cannot clear that bar, so an
/// advance stays where it is. `checkpoints` is the trusted checkpoint set the
/// machine starts from; production code cannot replace the embedded set.
pub(super) fn synthetic_core(network: Network, checkpoints: &[(u64, BitcoinHeader)]) -> Core {
    let config = Config::in_memory(network)
        .with_max_attainable_target(easy_target())
        .with_bar_scale(BAR_SCALE)
        .with_checkpoints(checkpoints);
    Core::try_new(config).expect("in-memory store")
}

/// An in-memory core with explicit consensus parameters.
///
/// Test-only: the boundary-retarget scenario varies the retarget timespan and
/// the proof-of-work limit, so it is the one place that needs a full `Params`.
pub(super) fn synthetic_core_from_params(
    params: Params,
    checkpoints: &[(u64, BitcoinHeader)],
) -> Core {
    let config = Config::in_memory(params.network)
        .with_params(params)
        .with_bar_scale(BAR_SCALE)
        .with_checkpoints(checkpoints);
    Core::try_new(config).expect("in-memory store")
}

pub(super) fn mainnet_core(checkpoints: &[(u64, BitcoinHeader)]) -> Core {
    synthetic_core(Network::Bitcoin, checkpoints)
}

/// The config a mainnet spec opens with.
///
/// Mainnet parameters keep the real difficulty schedule and network identity;
/// only the proof-of-work limit is relaxed to [`EASY_BITS`] so synthetic headers
/// mine immediately. The caller sets the confirmation depth and bar scale.
pub(super) fn mainnet_spec_config() -> Config {
    Config::in_memory(Network::Bitcoin).with_max_attainable_target(easy_target())
}

/// The config a testnet3 spec opens with.
///
/// The two network-specific finality scenarios use this; everything else stays
/// on mainnet.
pub(super) fn testnet_spec_config() -> Config {
    Config::in_memory(Network::Testnet).with_max_attainable_target(easy_target())
}

/// A mainnet core with the bar forced to zero.
///
/// The bar is a mainnet rule. Scaling it to zero lets a network-neutral
/// scenario isolate the confirmation depth without switching networks.
pub(super) fn mainnet_zero_bar_core(checkpoints: &[(u64, BitcoinHeader)], depth: u64) -> Core {
    let config = mainnet_spec_config()
        .with_final_confirmations(depth)
        .with_bar_scale(0.0)
        .with_checkpoints(checkpoints);
    Core::try_new(config).expect("in-memory store")
}

/// The config the chain machine and its scenarios open with.
///
/// The confirmation depth is maximal, so the finality advance cannot move the
/// block; chain state changes are the subject.
pub(super) fn chain_config() -> Config {
    mainnet_spec_config().with_final_confirmations(u64::MAX)
}

/// Mainnet's genesis time: the hashrate model is defined on it.
pub(super) fn genesis_time() -> u64 {
    u64::from(genesis_block(Network::Bitcoin).header.time)
}

/// A header with a chosen compact target and no mining.
///
/// Use it when the rule under test runs before proof of work, so the hash does
/// not matter.
pub(super) fn header_with(prev: BlockHash, time: u32, bits: u32) -> BitcoinHeader {
    BitcoinHeader {
        version: Version::ONE,
        prev_blockhash: prev,
        merkle_root: TxMerkleNode::all_zeros(),
        time,
        bits: CompactTarget::from_consensus(bits),
        nonce: 0,
    }
}

pub(super) fn mine(prev: BlockHash, time: u32, tag: u32) -> BitcoinHeader {
    let target = CompactTarget::from_consensus(EASY_BITS);
    let mut nonce = tag;
    loop {
        let header = BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: prev,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: target,
            nonce,
        };
        if header.validate_pow(header.target()).is_ok() {
            return header;
        }
        nonce = nonce.wrapping_add(1);
        assert!(nonce != 0, "could not mine a header");
    }
}

pub(super) fn mine_bad(prev: BlockHash, time: u32, bits: u32) -> BitcoinHeader {
    let target = CompactTarget::from_consensus(bits);
    let mut nonce = 0u32;
    loop {
        let header = BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: prev,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: target,
            nonce,
        };
        if header.validate_pow(header.target()).is_err() {
            return header;
        }
        nonce = nonce.wrapping_add(1);
    }
}

pub(super) fn mine_with_bits(prev: BlockHash, time: u32, tag: u32, bits: u32) -> BitcoinHeader {
    let target = CompactTarget::from_consensus(bits);
    let mut nonce = tag;
    loop {
        let header = BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: prev,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: target,
            nonce,
        };
        if header.validate_pow(header.target()).is_ok() {
            return header;
        }
        nonce = nonce.wrapping_add(1);
    }
}

/// A mined header with a chosen version, so HDR-09 can prove that the version
/// is not checked.
pub(super) fn mine_with_version(
    prev: BlockHash,
    time: u32,
    tag: u32,
    version: Version,
) -> BitcoinHeader {
    let target = CompactTarget::from_consensus(EASY_BITS);
    let mut nonce = tag;
    loop {
        let header = BitcoinHeader {
            version,
            prev_blockhash: prev,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: target,
            nonce,
        };
        if header.validate_pow(header.target()).is_ok() {
            return header;
        }
        nonce = nonce.wrapping_add(1);
        assert!(nonce != 0, "could not mine a header");
    }
}

/// A one-transaction block (the real Bitcoin genesis coinbase) with a matching
/// header and a Merkle proof for that coinbase.
///
/// The finality rule names coinbase rows, so a scenario must be able to store
/// one. The header is mined at [`EASY_BITS`]; its Merkle root commits to the
/// coinbase, so `store_coinbase` accepts the proof.
pub(super) fn coinbase_fixture(
    prev: BlockHash,
    time: u32,
) -> (BitcoinHeader, Transaction, MerkleBlock) {
    let coinbase = genesis_block(Network::Bitcoin).txdata[0].clone();
    let mut header = BitcoinHeader {
        version: Version::ONE,
        prev_blockhash: prev,
        merkle_root: TxMerkleNode::all_zeros(),
        time,
        bits: CompactTarget::from_consensus(EASY_BITS),
        nonce: 0,
    };
    let block = Block {
        header,
        txdata: vec![coinbase.clone()],
    };
    header.merkle_root = block
        .compute_merkle_root()
        .expect("one transaction has a root");
    loop {
        if header.validate_pow(header.target()).is_ok() {
            break;
        }
        header.nonce = header.nonce.wrapping_add(1);
    }
    let block = Block {
        header,
        txdata: vec![coinbase.clone()],
    };
    let proof =
        MerkleBlock::from_block_with_predicate(&block, |txid| *txid == coinbase.compute_txid());
    (header, coinbase, proof)
}

pub(super) fn work(core: &Core) -> U256 {
    U256::from_be_slice(
        &core
            .chainwork()
            .expect("read")
            .expect("initialized")
            .to_be_bytes(),
    )
}

/// The cumulative work stored at `(fork, height)`, read from the store.
///
/// `StoredHeader` carries no work, so a row-work invariant needs this reader.
pub(super) fn stored_work(core: &Core, fork: u64, height: u64) -> Option<Work> {
    core.store.read().ok()?.work_at(fork, height).ok()?
}

/// The number of proptest cases for a machine.
///
/// The default is the machine's own count. A mutation run replays the whole
/// suite for every mutant, so it lowers the sample and confirms the survivors
/// at the full count:
///
/// ```text
/// RSK_PROPTEST_CASES=8 cargo mutants ...
/// ```
pub(super) fn proptest_cases(default: u32) -> u32 {
    std::env::var("RSK_PROPTEST_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The canonical headers from the first trusted checkpoint through the tip.
///
/// The first trusted checkpoint may start above height 0, so the canonical read
/// starts there.
pub(super) fn canonical_chain(core: &Core) -> Vec<BitcoinHeader> {
    core.canonical_headers()
        .expect("read")
        .collect::<Result<_, _>>()
        .expect("read")
}

/// Submit `headers` and return the outcome, or panic.
pub(super) fn submit(core: &Core, headers: &[BitcoinHeader], now: Option<u64>) -> Outcome {
    core.apply(Action::SubmitBitcoinHeaders { headers, now })
        .unwrap_or_else(|err| panic!("unexpected refusal: {err:?}"))
}

/// Submit `headers` and return the error, or panic.
pub(super) fn expect_err(core: &Core, headers: &[BitcoinHeader], now: Option<u64>) -> Error {
    match core.apply(Action::SubmitBitcoinHeaders { headers, now }) {
        Ok(_) => panic!("expected a refusal"),
        Err(err) => err,
    }
}

/// Submit `headers` and return the accepted count, or panic.
pub(super) fn expect_accepted(core: &Core, headers: &[BitcoinHeader], now: Option<u64>) -> usize {
    match submit(core, headers, now) {
        Outcome::BitcoinSubmitted(result) => result.accepted,
        other => panic!("expected a submitted outcome, got {other:?}"),
    }
}
