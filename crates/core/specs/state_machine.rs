//! Shared executable state-machine model for the Bitcoin chain and finality.
//!
//! `HeaderModel` is the one structural reference model: rows, forks, cumulative
//! work, the best fork, the final block and the caller-clock mark. It is
//! deliberately not a consensus reimplementation; per-header validation lives
//! in `bitcoin_header_validation.rs`.
//!
//! One driver uses the model: `BitcoinMachine` seeds a history with either an
//! inert or a live confirmation depth, then submits a header or applies the
//! trusted advance. The inert regime keeps the final block fixed so the chain
//! tree is the subject; the live regime moves the final block, trims dead forks
//! and gates submissions below it. The init distribution covers both.
//!
//! The deterministic scenarios stay in `bitcoin_header_chain.rs` and
//! `bitcoin_finality.rs`; this file owns the generated cases and the
//! invariants that both capabilities share.
//!
//! Run the generated properties:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::state_machine
//! ```

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{FileFailurePersistence, RngAlgorithm, TestRng, TestRunner};
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::support::{
    BAR_SCALE, CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, History, canonical_chain,
    chain_config, core_from_history, genesis_time, mainnet_spec_config, mine_with_bits, model_work,
    proptest_cases, stored_work, work,
};
use crate::btc::finality::bar;
use crate::{
    Action, BtcFinalBlock, Config, Core, CoreState, DIFFICULTY_PERIOD, Error, ForkState, Outcome,
    RskState, StoredHeader,
};

// ══════════════════════════════════════════════════════════════════════════════
// The shared state-machine model
//
// The reference model, the history and one-header generators, the machine, the
// outcome check and the invariants. The deterministic scenarios stay in
// `bitcoin_header_chain.rs` and `bitcoin_finality.rs`.
// ══════════════════════════════════════════════════════════════════════════════

// ── I.1 Reference model: rows, forks, work and best fork ────────────────────
//
// A small structural mirror of the store. It applies the store's structural
// rules only; consensus validation is not reimplemented here.

/// What the model expects one submission to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HeaderPrediction {
    Noop {
        best_fork: u64,
        tip_height: u64,
    },
    Connected {
        accepted: usize,
        prev_best_fork: u64,
        best_fork: u64,
        tip_height: u64,
    },
    UnknownAncestor,
    ForkBelowCheckpoint {
        fork: u64,
        checkpoint: u64,
    },
    ForkBelowFinalized {
        fork: u64,
        finalized: u64,
    },
}

/// One fork in the abstract reference model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelFork {
    id: u64,
    forkpoint: u64,
    parent: Option<u64>,
    /// `(height, header, cumulative_work)` rows, ascending. Below the highest
    /// checkpoint the base-trunk rows are the sparse checkpoint spine.
    rows: Vec<(u64, BitcoinHeader, Work)>,
}

impl ModelFork {
    fn tip_height(&self) -> u64 {
        self.rows.last().expect("fork has at least one row").0
    }

    fn tip_hash(&self) -> BlockHash {
        self.rows
            .last()
            .expect("fork has at least one row")
            .1
            .block_hash()
    }

    fn tip_work(&self) -> Work {
        self.rows.last().expect("fork has at least one row").2
    }

    fn to_fork_state(&self) -> ForkState {
        ForkState {
            id: self.id,
            forkpoint: self.forkpoint,
            parent: self.parent,
            tip_height: self.tip_height(),
            tip_hash: self.tip_hash().to_byte_array(),
            tip_work: self.tip_work().to_be_bytes(),
        }
    }
}

/// The reference model of the Bitcoin chain store.
///
/// It is deliberately only a structural model: rows, forks, cumulative work,
/// best-fork choice, the final block and the caller-clock mark. Header
/// consensus rules belong to `bitcoin_header_validation.rs`; a submission here
/// is either a valid structural extension, a duplicate, or a structural gate
/// failure.
#[derive(Clone, Debug)]
pub(super) struct HeaderModel {
    pub(super) network: Network,
    /// The highest trusted checkpoint.
    pub(super) checkpoint_floor: u64,
    checkpoint_heights: Vec<u64>,
    /// Slots indexed by fork id. A pruned fork becomes `None`, so the surviving
    /// ids stay stable, as they do in the store.
    forks: Vec<Option<ModelFork>>,
    pub(super) best_fork: u64,
    pub(super) final_height: u64,
    pub(super) final_hash: BlockHash,
    pub(super) caller_clock_mark: Option<u64>,
    pub(super) last: HeaderPrediction,
}

impl HeaderModel {
    /// Build the reference model from the same history the store is seeded
    /// with. This is not a replay: the history is the initial state.
    pub(super) fn from_history(history: &History, network: Network) -> Self {
        history.assert_valid();
        let forks = history
            .forks
            .iter()
            .map(|fork| {
                Some(ModelFork {
                    id: fork.id,
                    forkpoint: fork.forkpoint,
                    parent: fork.parent,
                    rows: fork.rows.clone(),
                })
            })
            .collect();
        let best_fork = history.best_fork;
        let tip_height = history.fork(best_fork).tip_height();
        Self {
            network,
            checkpoint_floor: history
                .checkpoints
                .last()
                .expect("a history has a checkpoint")
                .0,
            checkpoint_heights: history.checkpoints.iter().map(|(h, _)| *h).collect(),
            forks,
            best_fork,
            final_height: history.final_height,
            final_hash: history.final_hash,
            caller_clock_mark: history.caller_clock,
            last: HeaderPrediction::Noop {
                best_fork,
                tip_height,
            },
        }
    }

    /// The live fork with `id`.
    fn fork(&self, id: u64) -> &ModelFork {
        self.forks[id as usize].as_ref().expect("live fork")
    }

    /// The base trunk's first stored height. Production networks start at
    /// genesis (0); an explicit trusted checkpoint set, including a seeded test
    /// history, may start at a later period boundary.
    pub(super) fn first_stored_height(&self) -> u64 {
        self.checkpoint_heights[0]
    }

    /// The best chain's tip height.
    pub(super) fn tip(&self) -> u64 {
        self.fork(self.best_fork).tip_height()
    }

    /// The number of rows stored across every live fork.
    fn stored_rows(&self) -> usize {
        self.forks
            .iter()
            .flatten()
            .map(|fork| fork.rows.len())
            .sum()
    }

    fn checkpoint_at(&self, height: u64) -> bool {
        self.checkpoint_heights.binary_search(&height).is_ok()
    }

    /// Locate a stored header by hash across all live forks: `(fork_id, height)`.
    pub(super) fn locate(&self, hash: BlockHash) -> Option<(u64, u64)> {
        for fork in self.forks.iter().flatten() {
            for (height, header, _) in &fork.rows {
                if header.block_hash() == hash {
                    return Some((fork.id, *height));
                }
            }
        }
        None
    }

    /// The stored row at `height` on `fork_id`'s chain, or `None` when no row
    /// exists there (a gap in the sparse checkpoint spine).
    pub(super) fn chain_row_opt(&self, fork_id: u64, height: u64) -> Option<(BitcoinHeader, Work)> {
        let fork = self.forks.get(fork_id as usize)?.as_ref()?;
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

    /// The stored row at `height`, panicking when it must exist.
    pub(super) fn chain_row(&self, fork_id: u64, height: u64) -> (BitcoinHeader, Work) {
        self.chain_row_opt(fork_id, height)
            .unwrap_or_else(|| panic!("no stored row at ({fork_id}, {height})"))
    }

    /// The block at `height` on `fork_id`'s chain.
    pub(super) fn chain_block(&self, fork_id: u64, height: u64) -> Option<BlockHash> {
        self.chain_row_opt(fork_id, height)
            .map(|(header, _)| header.block_hash())
    }

    /// Whether `fork_id`'s chain has `hash` at `height`.
    pub(super) fn contains(&self, fork_id: u64, height: u64, hash: BlockHash) -> bool {
        self.chain_block(fork_id, height) == Some(hash)
    }

    /// The median of the previous eleven timestamps on a chain, or `None` when
    /// the window is not fully stored.
    pub(super) fn median_time_past(&self, fork_id: u64, height: u64) -> Option<u32> {
        let mut times = [0u32; crate::MEDIAN_TIME_PAST];
        for (offset, slot) in times.iter_mut().enumerate() {
            let at = height.checked_sub(1 + offset as u64)?;
            *slot = self.chain_row_opt(fork_id, at)?.0.time;
        }
        times.sort_unstable();
        Some(times[crate::MEDIAN_TIME_PAST / 2])
    }

    fn expected_forks(&self) -> Vec<ForkState> {
        self.forks
            .iter()
            .flatten()
            .map(ModelFork::to_fork_state)
            .collect()
    }

    fn expected_stored_headers(&self) -> Vec<StoredHeader> {
        let mut rows = Vec::new();
        for fork in self.forks.iter().flatten() {
            for (height, header, _) in &fork.rows {
                rows.push(StoredHeader {
                    fork: fork.id,
                    height: *height,
                    hash: header.block_hash(),
                });
            }
        }
        rows
    }

    /// The canonical rows, oldest first. A gap in the sparse checkpoint spine
    /// skips to the next period boundary, as `Core::canonical_headers` does.
    fn expected_canonical_chain(&self) -> Vec<BitcoinHeader> {
        let tip = self.fork(self.best_fork).tip_height();
        let mut chain = Vec::new();
        let mut height = self.first_stored_height();
        while height <= tip {
            match self.chain_row_opt(self.best_fork, height) {
                Some((header, _)) => {
                    chain.push(header);
                    height = if height.is_multiple_of(DIFFICULTY_PERIOD)
                        && self.chain_row_opt(self.best_fork, height + 1).is_none()
                        && self.checkpoint_at(height + DIFFICULTY_PERIOD)
                    {
                        height + DIFFICULTY_PERIOD
                    } else {
                        height + 1
                    };
                }
                None => height += 1,
            }
        }
        chain
    }

    /// Trim every fork whose chain does not contain `(height, hash)` at its
    /// first divergence from the canonical chain. A fork with no row left goes.
    pub(super) fn trim_forks(&mut self, height: u64, hash: BlockHash) {
        let best = self.best_fork;
        for id in 0..self.forks.len() as u64 {
            let Some(fork) = self.forks[id as usize].as_ref() else {
                continue;
            };
            if id == best || self.contains(id, height, hash) {
                continue;
            }
            let tip = fork.tip_height();
            let forkpoint = fork.forkpoint;
            let mut divergence = None;
            for at in self.first_stored_height()..=tip {
                if self.chain_block(id, at) != self.chain_block(best, at) {
                    divergence = Some(at);
                    break;
                }
            }
            let Some(first) = divergence else {
                continue;
            };
            let from = first.max(forkpoint);
            let fork = self.forks[id as usize].as_mut().expect("live fork");
            fork.rows.retain(|(row, _, _)| *row < from);
            if from <= forkpoint || fork.rows.is_empty() {
                self.forks[id as usize] = None;
            }
        }
    }

    /// Apply one submission to the model.
    ///
    /// The caller constructs a header whose consensus validity is the point of
    /// the scenario. The model applies the structural rules: prefix skip,
    /// parent lookup, checkpoint and finality gates, fork creation, work and
    /// best-fork choice. It also records the caller-clock mark for an accepted
    /// clocked submission.
    pub(super) fn apply(&mut self, header: BitcoinHeader, now: Option<u64>) {
        let prev_best_fork = self.best_fork;
        let current_tip = self.fork(prev_best_fork).tip_height();

        // BTC-03: a stored header is a no-op.
        if self.locate(header.block_hash()).is_some() {
            self.last = HeaderPrediction::Noop {
                best_fork: prev_best_fork,
                tip_height: current_tip,
            };
            return;
        }

        // HDR-01 / BTC-04: the first new header must name a stored parent.
        let Some((parent_fork, parent_height)) = self.locate(header.prev_blockhash) else {
            self.last = HeaderPrediction::UnknownAncestor;
            return;
        };

        let parent_tip = self.fork(parent_fork).tip_height();
        let forkpoint = parent_height + 1;
        let new_fork = parent_height != parent_tip;

        // BTC-03: a new fork at or below the checkpoint floor is refused.
        if new_fork && forkpoint <= self.checkpoint_floor {
            self.last = HeaderPrediction::ForkBelowCheckpoint {
                fork: forkpoint,
                checkpoint: self.checkpoint_floor,
            };
            return;
        }

        // FIN-02: the parent is at or above the final block, and its chain
        // contains that block.
        if parent_height < self.final_height
            || !self.contains(parent_fork, self.final_height, self.final_hash)
        {
            self.last = HeaderPrediction::ForkBelowFinalized {
                fork: forkpoint,
                finalized: self.final_height,
            };
            return;
        }

        let mut new_rows = Vec::with_capacity(1);
        let cumulative = self.chain_row(parent_fork, parent_height).1 + model_work(&header);
        new_rows.push((forkpoint, header, cumulative));

        let target_fork = if !new_fork {
            let fork = self.forks[parent_fork as usize]
                .as_mut()
                .expect("live fork");
            fork.rows.extend(new_rows);
            parent_fork
        } else {
            let id = self.forks.len() as u64;
            self.forks.push(Some(ModelFork {
                id,
                forkpoint,
                parent: Some(parent_fork),
                rows: new_rows,
            }));
            id
        };

        // BTC-07: switch best_fork only when strictly heavier.
        let best_work = self.fork(self.best_fork).tip_work();
        let target_work = self.fork(target_fork).tip_work();
        if target_fork != self.best_fork && target_work > best_work {
            self.best_fork = target_fork;
        }

        // FIN-09: a clocked submission that stored a header raises the mark.
        if let Some(now) = now
            && self.caller_clock_mark.is_none_or(|seen| now > seen)
        {
            self.caller_clock_mark = Some(now);
        }

        let tip_height = self.fork(self.best_fork).tip_height();
        self.last = HeaderPrediction::Connected {
            accepted: 1,
            prev_best_fork,
            best_fork: self.best_fork,
            tip_height,
        };
    }
}

// ── I.2 Initial state: seeded store histories ───────────────────────────────
//
// The generator draws a recipe, then builds a consistent history from it. Every
// generated case starts from a state a previous session could have left.

/// What the model expects one action to do.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Prediction {
    Chain(HeaderPrediction),
    Trusted(BtcFinalBlock),
}

/// What the automatic advance did after a clocked submission.
///
/// The bar is computed on the post-submission best chain, so the guard cannot
/// recompute it from the pre-action state. Recording the expected side lets the
/// coverage check distinguish a zero-scale pass from a real bar pass.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AdvanceOutcome {
    expected: U256,
    advanced: bool,
}

/// One generated initial state, its reference model and its configuration.
///
/// The init distribution spans both finality regimes. Depth `u64::MAX` keeps
/// the final block fixed, so chain state changes are the subject; a live depth
/// of `0..=100` lets the automatic advance move the block. `Case::chain` pins
/// the inert regime for the single-header property.
#[derive(Clone, Debug)]
struct Case {
    history: History,
    config: Config,
    model: HeaderModel,
    /// The prediction for the action just applied.
    last: Prediction,
    /// The prediction for the most recent submission. A trusted advance leaves
    /// it alone, so a submission after a trust still has an oracle.
    last_submission: HeaderPrediction,
    /// The bar the last clocked submission evaluated, if its target was above
    /// the final block. Reset at the start of every action.
    last_advance: Option<AdvanceOutcome>,
}

impl Case {
    /// A chain case: mainnet parameters, no finality advance.
    fn chain(history: History) -> Self {
        Self::build(chain_config(), history)
    }

    /// A case with the chosen confirmation depth and bar scale.
    fn new(history: History, depth: u64, scale: f64) -> Self {
        let config = mainnet_spec_config()
            .with_final_confirmations(depth)
            .with_bar_scale(scale);
        Self::build(config, history)
    }

    fn build(config: Config, history: History) -> Self {
        let model = HeaderModel::from_history(&history, config.params.network);
        let last_submission = model.last.clone();
        Self {
            history,
            config,
            model,
            last: Prediction::Chain(last_submission.clone()),
            last_submission,
            last_advance: None,
        }
    }

    /// The chain time at the best tip: the median of the last 11 header times,
    /// or the tip's own time when the window is not fully stored.
    fn chain_time(&self) -> u64 {
        let tip = self.model.tip();
        let mut times = [0u32; crate::MEDIAN_TIME_PAST];
        for (offset, slot) in times.iter_mut().enumerate() {
            let Some(height) = tip.checked_sub(offset as u64) else {
                return u64::from(self.model.chain_row(self.model.best_fork, tip).0.time);
            };
            let Some((header, _)) = self.model.chain_row_opt(self.model.best_fork, height) else {
                return u64::from(self.model.chain_row(self.model.best_fork, tip).0.time);
            };
            *slot = header.time;
        }
        times.sort_unstable();
        u64::from(times[times.len() / 2])
    }

    /// The stored block at `height` on the best chain.
    fn stored_block(&self, height: u64) -> BtcFinalBlock {
        let (header, _) = self.model.chain_row(self.model.best_fork, height);
        BtcFinalBlock {
            height,
            hash: header.block_hash(),
            time: u64::from(header.time),
        }
    }

    /// The target at the confirmation depth, saturated at the first stored
    /// height.
    fn target(&self) -> u64 {
        self.model
            .tip()
            .saturating_sub(self.config.final_confirmations)
            .max(self.model.first_stored_height())
    }

    /// Move the block and trim every fork that excludes it.
    fn advance_block(&mut self, height: u64) {
        let hash = self
            .model
            .chain_block(self.model.best_fork, height)
            .expect("the target is on the best chain");
        self.model.final_height = height;
        self.model.final_hash = hash;
        self.model.trim_forks(height, hash);
    }

    /// The automatic advance: the clock, then the target, then the bar.
    fn advance(&mut self, now: u64) {
        let target = self.target();
        if target <= self.model.final_height {
            return;
        }
        let effective = now
            .max(self.model.caller_clock_mark.unwrap_or(0))
            .max(self.chain_time());
        let (anchor, _) = self
            .model
            .chain_row(self.model.best_fork, self.model.final_height);
        let (_, tip_work) = self.model.chain_row(self.model.best_fork, self.model.tip());
        let (_, block_work) = self
            .model
            .chain_row(self.model.best_fork, self.model.final_height);
        let received = tip_work - block_work;
        let expected = if self.model.network == Network::Bitcoin {
            bar(
                u64::from(anchor.time),
                model_work(&anchor),
                genesis_time(),
                effective,
                self.config.bar_scale,
            )
        } else {
            U256::ZERO
        };
        let advanced = U256::from_be_bytes(received.to_be_bytes()) >= expected;
        self.last_advance = Some(AdvanceOutcome { expected, advanced });
        if !advanced {
            return;
        }
        self.advance_block(target);
    }

    /// Apply one submission, with the fork gate and the advance.
    fn submit(&mut self, header: BitcoinHeader, now: Option<u64>) {
        self.last_advance = None;
        self.model.apply(header, now);
        let connected = matches!(self.model.last, HeaderPrediction::Connected { .. });
        self.last_submission = self.model.last.clone();
        self.last = Prediction::Chain(self.model.last.clone());
        if connected && let Some(now) = now {
            self.advance(now);
        }
    }

    /// Apply the trusted advance.
    fn trust(&mut self) {
        self.last_advance = None;
        let target = self.target();
        if target > self.model.final_height {
            self.advance_block(target);
        }
        self.last = Prediction::Trusted(self.stored_block(self.model.final_height));
    }
}

/// The target choices used while building a history. They are all easy enough
/// that the one submitted header mines in a few hashes on mainnet with the
/// relaxed proof-of-work limit.
const HISTORY_BITS: [u32; 3] = [EASY_BITS, 0x203f_ffff, 0x201f_ffff];

/// The period index of [`CHECKPOINT_HEIGHT`]: 2016 * 481.
const TIP_PERIOD: u64 = CHECKPOINT_HEIGHT / DIFFICULTY_PERIOD;

/// One difficulty period at the target block spacing: about 14 days.
const PERIOD_SECONDS: u64 = DIFFICULTY_PERIOD * 600;

/// The recent part of the floor distribution: about the last year.
const RECENT_PERIODS: u64 = 26;

/// The historical part of the floor distribution: about the last ten years.
const LOOKBACK_PERIODS: u64 = 260;

/// A header for a seeded history. It is deliberately not mined: history rows
/// are state, not submissions, so proof of work is not required.
fn history_header(prev: BlockHash, time: u32, bits: u32, tag: u32) -> BitcoinHeader {
    let mut header = super::support::header_with(prev, time, bits);
    header.nonce = tag;
    header
}

#[derive(Clone, Debug)]
struct ForkRecipe {
    parent: usize,
    divergence: usize,
    len: usize,
    bits: usize,
    step: u32,
}

fn fork_recipe_strategy() -> impl Strategy<Value = ForkRecipe> {
    (
        0usize..=3,
        0usize..=40,
        1usize..=12,
        0usize..HISTORY_BITS.len(),
        600u32..=1_200,
    )
        .prop_map(|(parent, divergence, len, bits, step)| ForkRecipe {
            parent,
            divergence,
            len,
            bits,
            step,
        })
}

#[derive(Clone, Debug)]
struct HistoryRecipe {
    floor_period: u64,
    time_skew_days: i8,
    checkpoint_count: usize,
    trunk_len: usize,
    forks: Vec<ForkRecipe>,
    final_fraction: u8,
    clock_offset: Option<u64>,
}

/// The generated floor period: mostly the last year, with a small tail back to
/// ten years ago.
fn floor_period_strategy() -> impl Strategy<Value = u64> {
    prop_oneof![
        3 => (TIP_PERIOD - RECENT_PERIODS)..=TIP_PERIOD,
        1 => (TIP_PERIOD - LOOKBACK_PERIODS)..=(TIP_PERIOD - RECENT_PERIODS - 1),
    ]
}

/// `0` = floor, `100` = best tip, `1..99` = inside the best chain.
fn final_fraction_strategy() -> impl Strategy<Value = u8> {
    prop_oneof![
        1 => Just(0u8),
        1 => Just(100u8),
        8 => 1u8..100,
    ]
}

/// The timestamp of a checkpoint period, relative to the mainnet tip anchor.
///
/// The real chain is not exactly 600 seconds per block; this is the requested
/// approximation. One skew per history keeps the checkpoints coherent.
fn checkpoint_time(period: u64, skew_days: i8) -> u32 {
    let base = i64::from(CHECKPOINT_TIME) - (TIP_PERIOD - period) as i64 * PERIOD_SECONDS as i64
        + i64::from(skew_days) * 86_400;
    base.clamp(0, i64::from(u32::MAX)) as u32
}

/// Generate a complete initial store history.
///
/// The recipe varies:
///
/// - floor period: 3/4 in the last year, 1/4 back to about ten years ago;
/// - the start period is the floor minus `checkpoint_count - 1`, so the
///   highest checkpoint stays near the sampled floor;
/// - checkpoint entries: `1..=3`;
/// - dense base-trunk rows above the floor: `0..=20`;
/// - forks: `0..=4`, each with parent `0..=3`, divergence `0..=40`, length
///   `1..=12`, one of three targets and a 600–1200 second timestamp step;
/// - a tie rival and a near-best rival copied from the best-chain suffix when
///   there is room, so a one-header extension can exercise the best-fork switch;
/// - final block: `0..=100` of the best-chain span, with endpoints biased;
/// - caller clock: absent, up to 7199 seconds behind the tip, or up to 86_400
///   seconds ahead.
///
/// Checkpoint timestamps are derived from their heights: one period is about
/// 14 days, with one small skew per history.
pub(super) fn history_strategy() -> impl Strategy<Value = History> {
    (
        floor_period_strategy(),
        -14i8..=14,
        1usize..=3,
        0usize..=20,
        prop::collection::vec(fork_recipe_strategy(), 0..=4),
        final_fraction_strategy(),
        prop::option::of(0u64..=86_400),
    )
        .prop_map(
            |(
                floor_period,
                time_skew_days,
                checkpoint_count,
                trunk_len,
                forks,
                final_fraction,
                clock_offset,
            )| HistoryRecipe {
                floor_period,
                time_skew_days,
                checkpoint_count,
                trunk_len,
                forks,
                final_fraction,
                clock_offset,
            },
        )
        .prop_map(|recipe| build_history(&recipe))
}

/// Copy a best-chain suffix into a fresh rival run.
///
/// The bits and timestamps come from the best chain, so the run's work matches
/// the copied suffix exactly. Fresh nonces keep the rival headers distinct.
fn rival_run(
    history: &History,
    best: u64,
    parent_height: u64,
    len: u64,
    next_tag: &mut impl FnMut() -> u32,
) -> Vec<BitcoinHeader> {
    let mut run = Vec::with_capacity(len as usize);
    let mut previous = history
        .chain_block(best, parent_height)
        .expect("the rival parent is on the best chain");
    for height in parent_height + 1..=parent_height + len {
        let source = history
            .chain_row(best, height)
            .expect("the best suffix is stored")
            .0;
        let header = history_header(
            previous,
            source.time,
            source.bits.to_consensus(),
            next_tag(),
        );
        previous = header.block_hash();
        run.push(header);
    }
    run
}

/// Build the history a recipe describes.
///
/// Seeded rows are not submissions: they need no proof of work and no link to a
/// real network. The builder only keeps the shape the store and the model both
/// rely on. When the best chain is long enough, it also seeds a tie rival and a
/// near rival so a one-header extension can exercise the best-fork switch.
fn build_history(recipe: &HistoryRecipe) -> History {
    let floor_period = recipe.floor_period;
    let time_skew_days = recipe.time_skew_days;
    let checkpoint_count = recipe.checkpoint_count;
    let trunk_len = recipe.trunk_len;
    let final_fraction = recipe.final_fraction;
    let clock_offset = recipe.clock_offset;
    let start_period = floor_period - (checkpoint_count as u64 - 1);
    let mut tag = 0u32;
    let mut next_tag = || {
        let current = tag;
        tag = tag.wrapping_add(1);
        current
    };

    let mut checkpoints = Vec::with_capacity(checkpoint_count);
    let mut previous = BlockHash::all_zeros();
    for index in 0..checkpoint_count {
        let period = start_period + index as u64;
        let header = history_header(
            previous,
            checkpoint_time(period, time_skew_days),
            EASY_BITS,
            next_tag(),
        );
        previous = header.block_hash();
        checkpoints.push((period * DIFFICULTY_PERIOD, header));
    }
    let mut history = History::new(checkpoints);
    let floor = history.checkpoints.last().expect("a checkpoint").0;

    let mut trunk = Vec::with_capacity(trunk_len);
    let mut previous = history.forks[0].tip_hash();
    let mut time = history.forks[0].rows.last().expect("a row").1.time;
    for index in 0..trunk_len {
        let header = history_header(
            previous,
            time.saturating_add(600 + (index as u32 % 7)),
            HISTORY_BITS[(index + 1) % HISTORY_BITS.len()],
            next_tag(),
        );
        previous = header.block_hash();
        time = header.time;
        trunk.push(header);
    }
    history.push_trunk(&trunk);

    let mut branches = vec![0u64];
    for recipe in &recipe.forks {
        let parent = branches[recipe.parent % branches.len()];
        let heights: Vec<u64> = history
            .stored_heights(parent)
            .into_iter()
            .filter(|height| *height >= floor)
            .collect();
        if heights.is_empty() {
            break;
        }
        let parent_height = heights[recipe.divergence % heights.len()];
        let parent_header = history
            .chain_row(parent, parent_height)
            .expect("the parent row")
            .0;
        let bits = HISTORY_BITS[recipe.bits % HISTORY_BITS.len()];
        let mut run = Vec::with_capacity(recipe.len);
        let mut previous = parent_header.block_hash();
        let mut time = parent_header.time;
        for _ in 0..recipe.len {
            time = time.saturating_add(recipe.step);
            let header = history_header(previous, time, bits, next_tag());
            previous = header.block_hash();
            run.push(header);
        }
        let id = history.add_fork(parent, parent_height, &run);
        branches.push(id);
    }

    history.set_best_heaviest();

    // Seed a tie rival and a near rival from the best chain's dense tip. The
    // tie copies the suffix bits and length exactly; the near rival drops the
    // last one or two rows. Both are state, not submissions.
    let best = history.best_fork;
    let best_tip = history.fork(best).tip_height();
    let available = best_tip.saturating_sub(floor);
    if available > 0 {
        let suffix = available.min(4);
        let parent_height = best_tip - suffix;
        // The parent block may sit below the best fork's forkpoint; a
        // submission would attach the rival to the fork that owns that block.
        let parent = history.owner_fork(best, parent_height);
        let tie = rival_run(&history, best, parent_height, suffix, &mut next_tag);
        history.add_fork(parent, parent_height, &tie);
        let gap = 2.min(suffix.saturating_sub(1));
        if gap > 0 {
            let near = rival_run(&history, best, parent_height, suffix - gap, &mut next_tag);
            history.add_fork(parent, parent_height, &near);
        }
        history.set_best_heaviest();
    }

    let (tip_height, tip_time) = {
        let best = history.fork(history.best_fork);
        let row = best.rows.last().expect("a fork has a row");
        (best.tip_height(), u64::from(row.1.time))
    };
    let span = tip_height - floor;
    let final_height = floor + span * u64::from(final_fraction) / 100;
    let final_hash = history
        .chain_block(history.best_fork, final_height)
        .expect("the final block is on the best chain");
    history.set_final(final_height, final_hash);
    history.set_clock(clock_offset.map(|offset| {
        if offset.is_multiple_of(2) {
            tip_time.saturating_sub(offset % 7_200)
        } else {
            tip_time.saturating_add(offset)
        }
    }));
    history
}

// ── I.3 Transition: one submitted header ────────────────────────────────────
//
// The transition kinds name what the header does to the tree: extend the best
// tip, extend a losing tip, extend a tie or near-best tip, fork from a best or
// losing ancestor, or attempt a structural gate. The two gate kinds are
// negative submissions and fall back to an extension when the history has no
// qualifying parent.

/// The generated transition kind, for coverage and failure diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HeaderTransitionKind {
    ExtendBestTip,
    ExtendLosingTip,
    ExtendTiedTip,
    ExtendNearBestTip,
    ForkFromBestAncestor,
    ForkFromLosingAncestor,
    Noop,
    UnknownParent,
    ForkBelowFloor,
    ForkBelowFinal,
    ExtendBelowFinalTip,
}

impl HeaderTransitionKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::ExtendBestTip => "extend best tip",
            Self::ExtendLosingTip => "extend losing tip",
            Self::ExtendTiedTip => "extend tied tip",
            Self::ExtendNearBestTip => "extend near-best tip",
            Self::ForkFromBestAncestor => "fork from best ancestor",
            Self::ForkFromLosingAncestor => "fork from losing ancestor",
            Self::Noop => "noop",
            Self::UnknownParent => "unknown parent",
            Self::ForkBelowFloor => "fork below floor",
            Self::ForkBelowFinal => "fork below final",
            Self::ExtendBelowFinalTip => "extend below final tip",
        }
    }
}

/// One generated submission.
#[derive(Clone, Debug)]
pub(super) struct HeaderTransition {
    pub(super) header: BitcoinHeader,
    pub(super) now: Option<u64>,
    pub(super) kind: HeaderTransitionKind,
}

type Parent = (u64, u64, BitcoinHeader);

fn all_stored_headers(model: &HeaderModel) -> Vec<BitcoinHeader> {
    model
        .forks
        .iter()
        .flatten()
        .flat_map(|fork| fork.rows.iter().map(|(_, header, _)| *header))
        .collect()
}

fn valid_parents(model: &HeaderModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            let new_fork = *height != fork.tip_height();
            if new_fork && *height < model.checkpoint_floor {
                continue;
            }
            // Mainnet retargets at a period boundary. The machine submits
            // inside a period; HDR-04 owns the boundary rule.
            if (*height + 1).is_multiple_of(DIFFICULTY_PERIOD) {
                continue;
            }
            if *height < model.final_height
                || !model.contains(fork.id, model.final_height, model.final_hash)
            {
                continue;
            }
            out.push((fork.id, *height, *header));
        }
    }
    if out.is_empty() {
        let header = model
            .chain_row_opt(model.best_fork, model.tip())
            .expect("the best tip is stored")
            .0;
        out.push((model.best_fork, model.tip(), header));
    }
    out
}

fn below_floor_parents(model: &HeaderModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            if *height < model.checkpoint_floor && *height != fork.tip_height() {
                out.push((fork.id, *height, *header));
            }
        }
    }
    out
}

fn below_final_parents(model: &HeaderModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            let new_fork = *height != fork.tip_height();
            if !new_fork || *height < model.checkpoint_floor {
                continue;
            }
            if *height < model.final_height
                || !model.contains(fork.id, model.final_height, model.final_hash)
            {
                out.push((fork.id, *height, *header));
            }
        }
    }
    out
}

/// Losing tips whose chain does not contain the final block.
///
/// Extending one of these would be refused by the finality gate even when the
/// extension would be strictly heavier than the best fork. Prefer the heaviest
/// such tip: that is the case where the gate has to override chainwork.
fn below_final_tips(model: &HeaderModel) -> Vec<Parent> {
    let mut out: Vec<Parent> = model
        .forks
        .iter()
        .flatten()
        .filter(|fork| fork.id != model.best_fork)
        .filter(|fork| !model.contains(fork.id, model.final_height, model.final_hash))
        .filter(|fork| fork.tip_height() >= model.checkpoint_floor)
        .map(|fork| {
            let (height, header, _) = fork.rows.last().expect("a fork has a row");
            (fork.id, *height, *header)
        })
        .collect();
    if let Some(max_work) = out
        .iter()
        .map(|(fork, _, _)| model.fork(*fork).tip_work())
        .max()
    {
        out.retain(|(fork, _, _)| model.fork(*fork).tip_work() == max_work);
    }
    out
}

/// The valid parents grouped by what a one-header submission would do.
#[derive(Default)]
struct ParentSets {
    best_tip: Vec<Parent>,
    losing_tips: Vec<Parent>,
    best_ancestors: Vec<Parent>,
    losing_ancestors: Vec<Parent>,
    /// Losing tips with exactly the best fork's work.
    tied_tips: Vec<Parent>,
    /// The heaviest losing tips strictly below the best work.
    near_best_tips: Vec<Parent>,
}

fn parent_sets(model: &HeaderModel) -> ParentSets {
    let best = model.best_fork;
    let best_tip = model.fork(best).tip_height();
    let best_work = model.fork(best).tip_work();
    let mut sets = ParentSets::default();

    for parent in valid_parents(model) {
        let (fork, height, _) = parent;
        let tip = model.fork(fork).tip_height();
        if fork == best {
            if height == best_tip {
                sets.best_tip.push(parent);
            } else {
                sets.best_ancestors.push(parent);
            }
        } else if height == tip {
            sets.losing_tips.push(parent);
            let work = model.fork(fork).tip_work();
            if work == best_work {
                sets.tied_tips.push(parent);
            } else if work < best_work {
                sets.near_best_tips.push(parent);
            }
        } else {
            sets.losing_ancestors.push(parent);
        }
    }

    if let Some(max_work) = sets
        .near_best_tips
        .iter()
        .map(|(fork, _, _)| model.fork(*fork).tip_work())
        .max()
    {
        sets.near_best_tips
            .retain(|(fork, _, _)| model.fork(*fork).tip_work() == max_work);
    }
    sets
}

fn extend_from_parents(
    model: &HeaderModel,
    parents: Vec<Parent>,
    kind: HeaderTransitionKind,
) -> BoxedStrategy<HeaderTransition> {
    assert!(!parents.is_empty(), "a valid extension needs a parent");
    let model = model.clone();
    prop::sample::select(parents)
        .prop_flat_map(move |(fork, height, parent)| {
            let model = model.clone();
            debug_assert!(
                !(height + 1).is_multiple_of(DIFFICULTY_PERIOD),
                "the chain machine must not submit at a mainnet retarget boundary"
            );
            (
                1u32..=600,
                0u64..=7_200,
                0u64..=86_400,
                0u8..3,
                any::<u32>(),
            )
                .prop_map(move |(delta, backoff, ahead, clock_mode, tag)| {
                    let median = model.median_time_past(fork, height).unwrap_or(parent.time);
                    let time = parent.time.max(median).saturating_add(1 + delta);
                    let now = match clock_mode {
                        0 => None,
                        1 => Some(u64::from(time).saturating_sub(backoff)),
                        _ => Some(u64::from(time).saturating_add(ahead)),
                    };
                    HeaderTransition {
                        header: mine_with_bits(
                            parent.block_hash(),
                            time,
                            tag,
                            parent.bits.to_consensus(),
                        ),
                        now,
                        kind,
                    }
                })
        })
        .boxed()
}

fn extend_best_tip(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).best_tip;
    if parents.is_empty() {
        return extend_from_parents(
            model,
            valid_parents(model),
            HeaderTransitionKind::ExtendBestTip,
        );
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ExtendBestTip)
}

fn extend_losing_tip(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).losing_tips;
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ExtendLosingTip)
}

fn extend_tied_tip(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).tied_tips;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ExtendTiedTip)
}

fn extend_near_best_tip(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).near_best_tips;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ExtendNearBestTip)
}

fn fork_from_best_ancestor(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).best_ancestors;
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ForkFromBestAncestor)
}

fn fork_from_losing_ancestor(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = parent_sets(model).losing_ancestors;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(model, parents, HeaderTransitionKind::ForkFromLosingAncestor)
}

fn noop_transition(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let headers = all_stored_headers(model);
    (
        prop::sample::select(headers),
        prop::option::of(0u64..=86_400),
    )
        .prop_map(|(header, offset)| HeaderTransition {
            header,
            now: offset.map(|offset| u64::from(header.time).saturating_add(offset)),
            kind: HeaderTransitionKind::Noop,
        })
        .boxed()
}

fn unknown_transition() -> BoxedStrategy<HeaderTransition> {
    (any::<[u8; 32]>(), any::<u32>(), any::<u32>())
        .prop_map(|(prev, time, tag)| {
            let mut header =
                super::support::header_with(BlockHash::from_byte_array(prev), time, EASY_BITS);
            header.nonce = tag;
            HeaderTransition {
                header,
                now: None,
                kind: HeaderTransitionKind::UnknownParent,
            }
        })
        .boxed()
}

fn fork_below_final_transition(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = below_final_parents(model);
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| HeaderTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(2),
                parent.bits.to_consensus(),
                height as u32 ^ 0x5eed,
            ),
            now: None,
            kind: HeaderTransitionKind::ForkBelowFinal,
        })
        .boxed()
}

/// Extend a losing tip whose chain misses the final block.
///
/// The header is unmined: the finality gate runs before validation, so the
/// test proves the gate refuses the extension even when its work would win.
fn extend_below_final_tip_transition(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = below_final_tips(model);
    if parents.is_empty() {
        return fork_below_final_transition(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| HeaderTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(2),
                parent.bits.to_consensus(),
                height as u32 ^ 0xbeef,
            ),
            now: None,
            kind: HeaderTransitionKind::ExtendBelowFinalTip,
        })
        .boxed()
}

fn fork_below_floor_transition(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    let parents = below_floor_parents(model);
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| HeaderTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(1),
                parent.bits.to_consensus(),
                height as u32,
            ),
            now: None,
            kind: HeaderTransitionKind::ForkBelowFloor,
        })
        .boxed()
}

/// Generate the one-header transition for a state.
///
/// Valid kinds, weight 8:
///
/// - extend the best tip;
/// - extend a losing tip;
/// - extend an exact tie;
/// - extend the heaviest near-best losing tip;
/// - fork from a non-tip block on the best chain;
/// - fork from a non-tip block on a losing fork.
///
/// Negative kinds, weight 1 each: a stored duplicate, an unknown parent, a
/// fork below the checkpoint floor, a fork below the final block and an
/// extension of a losing tip that misses the final block.
///
/// A valid extension mines at the parent's bits with a time above both the
/// parent and the chain's median, and chooses the caller clock: absent, up to
/// two hours behind the header, or up to 24 hours ahead. A no-op picks any
/// stored header and an optional clock. A gate transition builds an unmined
/// header, because the structural gate rejects it before proof of work.
pub(super) fn transition_strategy(model: &HeaderModel) -> BoxedStrategy<HeaderTransition> {
    prop_oneof![
        3 => extend_best_tip(model),
        1 => extend_losing_tip(model),
        1 => extend_tied_tip(model),
        1 => extend_near_best_tip(model),
        1 => fork_from_best_ancestor(model),
        1 => fork_from_losing_ancestor(model),
        1 => noop_transition(model),
        1 => unknown_transition(),
        1 => fork_below_floor_transition(model),
        1 => fork_below_final_transition(model),
        1 => extend_below_final_tip_transition(model),
    ]
    .boxed()
}

// ── I.4 Machine wiring ──────────────────────────────────────────────────────

/// One generated action: a header submission or the trusted advance.
#[derive(Clone, Debug)]
enum BitcoinAction {
    Submit(HeaderTransition),
    TrustBestChain,
}

/// A test-only scale factor for the bar.
///
/// The bar product lives across many orders of magnitude, so a linear
/// `0..=1e9` scale almost never reaches the pass side. The logarithm covers
/// both sides, and the exact zero is the guaranteed pass.
fn bar_scale_strategy() -> impl Strategy<Value = f64> {
    prop_oneof![
        1 => Just(0.0),
        9 => (-18i32..=12).prop_map(|exponent| 10f64.powi(exponent)),
    ]
}

/// The reference machine: a seeded history, then one or more actions.
///
/// `init_state` draws the history and the finality regime; `transitions` draws
/// one submission or the trusted advance from the current state; `apply`
/// advances the structural model.
struct BitcoinMachine;

impl ReferenceStateMachine for BitcoinMachine {
    type State = Case;
    type Transition = BitcoinAction;

    fn init_state() -> BoxedStrategy<Self::State> {
        (
            history_strategy(),
            prop_oneof![
                1 => Just(u64::MAX),
                1 => 0u64..=100,
            ],
            bar_scale_strategy(),
        )
            .prop_map(|(history, depth, scale)| Case::new(history, depth, scale))
            .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        prop_oneof![
            5 => transition_strategy(&state.model).prop_map(BitcoinAction::Submit),
            2 => Just(BitcoinAction::TrustBestChain),
        ]
        .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            BitcoinAction::Submit(transition) => state.submit(transition.header, transition.now),
            BitcoinAction::TrustBestChain => state.trust(),
        }
        state
    }
}

/// The bounded interaction property: two to six actions.
const SEQUENCE_MIN: usize = 2;
const SEQUENCE_MAX: usize = 6;

/// How many sequences the generator-coverage check walks.
const SEQUENCE_COVERAGE_SAMPLES: usize = 160;

// ── I.5 Generated-case checks: coverage, SUT and exact outcome ─────────────

/// A stable name for one prediction, for the generator-coverage check.
fn prediction_name(prediction: &HeaderPrediction) -> &'static str {
    match prediction {
        HeaderPrediction::Noop { .. } => "noop",
        HeaderPrediction::Connected { .. } => "connected",
        HeaderPrediction::UnknownAncestor => "unknown ancestor",
        HeaderPrediction::ForkBelowCheckpoint { .. } => "fork below checkpoint",
        HeaderPrediction::ForkBelowFinalized { .. } => "fork below finalized",
    }
}

/// The fork a connected submission writes to, before the model applies it.
///
/// A non-tip parent creates a new fork at the next id; a tip parent extends its
/// own fork.
fn target_fork(model: &HeaderModel, header: &BitcoinHeader) -> Option<u64> {
    let (fork, height) = model.locate(header.prev_blockhash)?;
    if height == model.fork(fork).tip_height() {
        Some(fork)
    } else {
        Some(model.forks.len() as u64)
    }
}

/// What the generator-coverage check has seen.
#[derive(Default)]
struct GeneratorCoverage {
    kinds: std::collections::HashSet<&'static str>,
    transition_kinds: std::collections::HashSet<&'static str>,
    multiple_checkpoints: bool,
    multiple_forks: bool,
    final_above_floor: bool,
    final_at_floor: bool,
    final_at_best_tip: bool,
    clock_present: bool,
    recent_floor: bool,
    historical_floor: bool,
    trunk_above_floor: bool,
    tied_rival: bool,
    near_rival: bool,
    below_final_tip: bool,
    below_final_tip_would_win: bool,
    max_depth: usize,
    extension_then_fork: bool,
    one_step_best_switch: bool,
    tied_one_step_switch: bool,
    near_tip_switch: bool,
    best_switch_then_extend_old_best: bool,
    gate_after_connected: bool,
    inert_depth: bool,
    live_depth: bool,
    trusted_advance: bool,
    trusted_moved: bool,
}

impl GeneratorCoverage {
    fn record_initial(&mut self, state: &Case) {
        let history = &state.history;
        let floor = history.checkpoints.last().expect("a checkpoint").0;
        let floor_period = floor / DIFFICULTY_PERIOD;
        let tip = history.fork(history.best_fork).tip_height();

        self.multiple_checkpoints |= history.checkpoints.len() > 1;
        self.multiple_forks |= history.forks.len() > 1;
        self.inert_depth |= state.config.final_confirmations == u64::MAX;
        self.live_depth |= state.config.final_confirmations != u64::MAX;
        self.final_above_floor |= history.final_height > floor;
        self.final_at_floor |= history.final_height == floor;
        self.final_at_best_tip |= history.final_height == tip;
        self.clock_present |= history.caller_clock.is_some();
        self.recent_floor |= floor_period >= TIP_PERIOD - RECENT_PERIODS;
        self.historical_floor |= (TIP_PERIOD - LOOKBACK_PERIODS..=TIP_PERIOD - RECENT_PERIODS - 1)
            .contains(&floor_period);
        self.trunk_above_floor |= history.forks[0].rows.len() > history.checkpoints.len();

        let best_work = history.fork(history.best_fork).tip_work();
        for fork in history
            .forks
            .iter()
            .filter(|fork| fork.id != history.best_fork)
        {
            if fork.tip_work() == best_work {
                self.tied_rival = true;
            } else if fork.tip_work() < best_work {
                let gap = tip.saturating_sub(fork.tip_height());
                self.near_rival |= (1..=2).contains(&gap);
            }
        }

        for window in history.checkpoints.windows(2) {
            assert_eq!(
                u64::from(window[1].1.time) - u64::from(window[0].1.time),
                PERIOD_SECONDS,
                "checkpoint timestamps must follow their period spacing"
            );
        }
        let expected_floor_time =
            i64::from(CHECKPOINT_TIME) - (TIP_PERIOD - floor_period) as i64 * PERIOD_SECONDS as i64;
        assert!(
            (i64::from(history.checkpoints.last().expect("a checkpoint").1.time)
                - expected_floor_time)
                .abs()
                <= 14 * 86_400,
            "the floor timestamp must track its height"
        );
    }

    fn assert_complete(&self) {
        for kind in [
            "connected",
            "noop",
            "unknown ancestor",
            "fork below checkpoint",
            "fork below finalized",
        ] {
            assert!(
                self.kinds.contains(kind),
                "the generator never produced {kind}"
            );
        }
        assert!(
            self.multiple_checkpoints,
            "the generator never produced two checkpoints"
        );
        assert!(
            self.multiple_forks,
            "the generator never produced two forks"
        );
        assert!(
            self.final_above_floor,
            "the final block never sat above the floor"
        );
        assert!(
            self.final_at_floor,
            "the final block never sat at the floor"
        );
        assert!(
            self.final_at_best_tip,
            "the final block never sat at the best tip"
        );
        assert!(
            self.clock_present,
            "the generator never produced a caller clock"
        );
        assert!(
            self.recent_floor,
            "the generator never produced a recent checkpoint floor"
        );
        assert!(
            self.historical_floor,
            "the generator never produced a historical checkpoint floor"
        );
        assert!(
            self.trunk_above_floor,
            "the base trunk never had a row above the floor"
        );
        assert!(self.tied_rival, "the generator never seeded a tied rival");
        assert!(
            self.near_rival,
            "the generator never seeded a near-best rival"
        );
        for kind in [
            "extend best tip",
            "extend losing tip",
            "extend tied tip",
            "extend near-best tip",
            "fork from best ancestor",
            "fork from losing ancestor",
            "noop",
            "unknown parent",
            "fork below floor",
            "fork below final",
            "extend below final tip",
        ] {
            assert!(
                self.transition_kinds.contains(kind),
                "the generator never produced the {kind} transition"
            );
        }
        assert!(
            self.below_final_tip,
            "the generator never extended a tip that misses the final block"
        );
        assert!(
            self.below_final_tip_would_win,
            "no below-final tip extension would have won on work"
        );
        assert!(
            self.one_step_best_switch,
            "no first transition switched the best fork"
        );
        assert!(
            self.tied_one_step_switch,
            "no first transition on a tied rival switched the best fork"
        );
        assert!(
            self.near_tip_switch,
            "no sequence switched best by extending the near-best rival"
        );
        assert!(
            self.max_depth >= SEQUENCE_MAX,
            "the generator never walked a sequence of {SEQUENCE_MAX} steps"
        );
        assert!(
            self.extension_then_fork,
            "no sequence extended a fork and then forked from it"
        );
        assert!(
            self.best_switch_then_extend_old_best,
            "no sequence switched best and then extended the old best fork"
        );
        assert!(
            self.gate_after_connected,
            "no sequence applied a structural gate after an accepted header"
        );
        assert!(self.inert_depth, "the machine never pinned the final block");
        assert!(
            self.live_depth,
            "the machine never drew a live confirmation depth"
        );
        assert!(self.trusted_advance, "no sequence drew the trusted advance");
        assert!(
            self.trusted_moved,
            "the trusted advance never moved the final block"
        );
    }
}

/// Walk the machine's init and transition distributions and record what the
/// generated cases reached.
///
/// `actions` is a parameter so a negative control can walk a narrowed machine
/// and prove `assert_complete` rejects it. The real guard passes
/// `BitcoinMachine::transitions`, so it cannot drift from the property.
fn walk_generator(
    actions: impl Fn(&Case) -> BoxedStrategy<BitcoinAction>,
    samples: usize,
) -> GeneratorCoverage {
    let config = ProptestConfig {
        cases: 128,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let mut coverage = GeneratorCoverage::default();

    for sample in 0..samples {
        let depth = SEQUENCE_MIN + sample % (SEQUENCE_MAX - SEQUENCE_MIN + 1);
        coverage.max_depth = coverage.max_depth.max(depth);

        let mut state = BitcoinMachine::init_state()
            .new_tree(&mut runner)
            .expect("state")
            .current();
        coverage.record_initial(&state);

        let mut previous_connected = false;
        let mut previous_created_fork = false;
        let mut switch_from_best = None;

        for step in 0..depth {
            let action = actions(&state)
                .new_tree(&mut runner)
                .expect("transition")
                .current();

            let transition = match &action {
                BitcoinAction::TrustBestChain => {
                    let final_before = state.model.final_height;
                    state = <BitcoinMachine as ReferenceStateMachine>::apply(state, &action);
                    coverage.trusted_advance = true;
                    coverage.trusted_moved |= state.model.final_height > final_before;
                    continue;
                }
                BitcoinAction::Submit(transition) => transition,
            };
            let kind = transition.kind;
            coverage.transition_kinds.insert(kind.name());
            if kind == HeaderTransitionKind::ExtendBelowFinalTip {
                let (parent_fork, _) = state
                    .model
                    .locate(transition.header.prev_blockhash)
                    .expect("the below-final tip is stored");
                let parent_work = state.model.fork(parent_fork).tip_work();
                let new_work = parent_work + model_work(&transition.header);
                let best_work = state.model.fork(state.model.best_fork).tip_work();
                coverage.below_final_tip = true;
                coverage.below_final_tip_would_win |= new_work > best_work;
            }
            let forks_before = state.model.forks.len();
            let best_before = state.model.best_fork;
            let target = target_fork(&state.model, &transition.header);
            state = <BitcoinMachine as ReferenceStateMachine>::apply(state, &action);
            coverage.kinds.insert(prediction_name(&state.model.last));

            let connected = matches!(state.model.last, HeaderPrediction::Connected { .. });
            let created_fork = connected && state.model.forks.len() > forks_before;
            let switched = connected && state.model.best_fork != best_before;
            if connected {
                if previous_connected && !previous_created_fork && created_fork {
                    coverage.extension_then_fork = true;
                }
                if switched {
                    switch_from_best = Some(best_before);
                }
                if let (Some(target), Some(old_best)) = (target, switch_from_best)
                    && target == old_best
                    && !created_fork
                {
                    coverage.best_switch_then_extend_old_best = true;
                }
            } else if previous_connected {
                coverage.gate_after_connected = true;
            }
            if step == 0 {
                coverage.one_step_best_switch |= switched;
                if kind == HeaderTransitionKind::ExtendTiedTip {
                    coverage.tied_one_step_switch |= switched;
                }
            }
            if kind == HeaderTransitionKind::ExtendNearBestTip && switched {
                coverage.near_tip_switch = true;
            }
            previous_connected = connected;
            previous_created_fork = created_fork;
        }
    }

    coverage
}

/// The generator must reach every transition kind and initial-state shape, and
/// the sequence generator must compose them.
///
/// This walks `BitcoinMachine::init_state` and `BitcoinMachine::transitions`,
/// the same distributions the one-step and sequence properties use. Walking
/// `history_strategy` and `transition_strategy` directly would let a change to
/// the machine's action weights silently collapse the property to a subset
/// while this guard stayed green. A passing property test otherwise hides a
/// generator that stopped drawing forks, multiple checkpoints, recent or
/// historical floors, final endpoints, a clock, or multi-step sequences.
#[test]
fn chain_generator_reaches_every_transition_kind() {
    walk_generator(
        <BitcoinMachine as ReferenceStateMachine>::transitions,
        SEQUENCE_COVERAGE_SAMPLES,
    )
    .assert_complete();
}

/// The coverage guard must reject a machine that stopped drawing most actions.
///
/// Without this control, a guard whose `assert_complete` no longer checks the
/// transition kinds could stay green over a best-tip-only machine.
#[test]
#[should_panic(expected = "the generator never produced")]
fn chain_coverage_guard_rejects_a_narrowed_machine() {
    let coverage = walk_generator(
        |state| {
            prop_oneof![
                5 => extend_best_tip(&state.model).prop_map(BitcoinAction::Submit),
                2 => Just(BitcoinAction::TrustBestChain),
            ]
            .boxed()
        },
        8,
    );
    coverage.assert_complete();
}

/// The SUT plus the best-chain work at the start of the current action.
///
/// `StateMachineTest::apply` runs before `check_invariants`, so this must be
/// captured before the store changes. Refreshing it after the action makes I11
/// compare the chainwork to itself.
pub(super) struct HeaderSut {
    pub(super) core: Core,
    pub(super) work_before_action: U256,
}

/// Run the store against the model for one generated history and each action in
/// its transition sequence.
///
/// `apply` checks the exact outcome and the no-op/refusal snapshot;
/// `check_invariants` then checks I1–I12.
impl StateMachineTest for BitcoinMachine {
    type SystemUnderTest = HeaderSut;
    type Reference = BitcoinMachine;

    fn init_test(case: &Case) -> HeaderSut {
        let core = core_from_history(case.config.clone(), &case.history).expect("seeded core");
        let work_before_action = work(&core);
        HeaderSut {
            core,
            work_before_action,
        }
    }

    fn apply(mut sut: HeaderSut, case: &Case, transition: BitcoinAction) -> HeaderSut {
        // Capture before the store changes: I11 compares the post-action work
        // with this value. Do not refresh it in an epilogue.
        sut.work_before_action = work(&sut.core);
        match transition {
            BitcoinAction::Submit(transition) => {
                return apply_submission(sut, case, transition.header, transition.now);
            }
            BitcoinAction::TrustBestChain => {
                let outcome = sut.core.apply(Action::TrustBestChain);
                match &case.last {
                    Prediction::Trusted(expected) => match outcome {
                        Ok(Outcome::FinalMarkTrusted(got)) => {
                            assert_eq!(got, *expected, "the trusted advance diverged")
                        }
                        other => panic!("expected FinalMarkTrusted, got {other:?}"),
                    },
                    Prediction::Chain(_) => {
                        panic!("a trusted advance cannot expect a chain outcome")
                    }
                }
            }
        }
        sut
    }

    fn check_invariants(sut: &HeaderSut, case: &Case) {
        check_chain_invariants(sut, &case.model);
    }
}

/// A store snapshot used for the exact no-op / refusal check.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    state: CoreState,
    rows: Vec<StoredHeader>,
}

fn snapshot(core: &Core) -> Snapshot {
    Snapshot {
        state: core.state().expect("state"),
        rows: core
            .stored_headers()
            .expect("read")
            .map(|row| row.expect("row"))
            .collect(),
    }
}

/// Apply one generated header, check the exact outcome and require a no-op or
/// refusal to leave both the state and the stored rows unchanged.
fn apply_submission(
    sut: HeaderSut,
    case: &Case,
    header: BitcoinHeader,
    now: Option<u64>,
) -> HeaderSut {
    let before = snapshot(&sut.core);
    let outcome = sut.core.apply(Action::SubmitBitcoinHeaders {
        headers: std::slice::from_ref(&header),
        now,
    });
    let after = snapshot(&sut.core);
    let prediction = &case.last_submission;
    assert_outcome(prediction, &outcome, &before.state, &after.state);
    if !matches!(prediction, HeaderPrediction::Connected { .. }) {
        assert_eq!(after, before, "a no-op or refusal changed the stored rows");
    }
    sut
}

/// Compare one outcome against the model prediction.
pub(super) fn assert_outcome(
    prediction: &HeaderPrediction,
    outcome: &Result<Outcome, Error>,
    before: &CoreState,
    after: &CoreState,
) {
    match (prediction, outcome) {
        (
            HeaderPrediction::Noop {
                best_fork,
                tip_height,
            },
            Ok(Outcome::BitcoinSubmitted(result)),
        ) => {
            assert_eq!(result.accepted, 0, "model expected a no-op");
            assert_eq!(result.prev_best_fork, Some(*best_fork));
            assert_eq!(result.best_fork, Some(*best_fork));
            assert_eq!(result.tip_height, *tip_height);
            assert_eq!(before, after, "a no-op changed the store");
        }
        (
            HeaderPrediction::Connected {
                accepted,
                prev_best_fork,
                best_fork,
                tip_height,
            },
            Ok(Outcome::BitcoinSubmitted(result)),
        ) => {
            assert_eq!(result.accepted, *accepted, "accepted count diverged");
            assert_eq!(
                result.prev_best_fork,
                Some(*prev_best_fork),
                "prev_best_fork diverged"
            );
            assert_eq!(
                result.best_fork,
                Some(*best_fork),
                "outcome best_fork diverged"
            );
            assert_eq!(
                result.tip_height, *tip_height,
                "outcome tip_height diverged"
            );
        }
        (HeaderPrediction::UnknownAncestor, Err(Error::UnknownAncestor(_))) => {
            assert_eq!(before, after, "a rejected header changed the store");
        }
        (
            HeaderPrediction::ForkBelowCheckpoint { fork, checkpoint },
            Err(Error::ForkBelowCheckpoint {
                fork: got_fork,
                checkpoint: got_checkpoint,
            }),
        ) => {
            assert_eq!((*fork, *checkpoint), (*got_fork, *got_checkpoint));
            assert_eq!(before, after, "a rejected fork changed the store");
        }
        (
            HeaderPrediction::ForkBelowFinalized { fork, finalized },
            Err(Error::ForkBelowFinalized {
                fork: got_fork,
                finalized: got_finalized,
            }),
        ) => {
            assert_eq!((*fork, *finalized), (*got_fork, *got_finalized));
            assert_eq!(before, after, "a rejected fork changed the store");
        }
        (expected, other) => panic!("model expected {expected:?}, core returned {other:?}"),
    }
}

// ── I.6 Invariants ──────────────────────────────────────────────────────────

/// The twelve invariants checked after every generated step.
///
/// I1  the checkpoint floor and network never move (BTC-00, BTC-11)
/// I2  fork metadata (id, parent, forkpoint, tip height, hash, work) is exact
/// I3  every stored (fork, height, hash) row is exact and unique (BTC-06)
/// I4  the best fork is exact (BTC-07)
/// I5  the canonical chain is exact (BTC-07)
/// I6  chainwork and `height_of(tip)` expose the best fork's tip
/// I7  no fork is strictly heavier than the best fork (BTC-09)
/// I8  every stored row's cumulative work is exact (BTC-08)
/// I9  the final block is exact and still on the best chain (FIN-00/FIN-02)
/// I10 the caller-clock mark is exact (FIN-09)
/// I11 chainwork never regresses from one step to the next (BTC-08)
/// I12 the Rootstock state is untouched (capability isolation)
///
/// The per-step outcome check (`assert_outcome`) is separate: it pins the exact
/// `Outcome` fields or error variant, and for a no-op or refusal it compares
/// full store snapshots before and after. I8 and I11 have negative controls
/// below; add one for every new invariant. An invariant that cannot be made to
/// fail is a tautology, not evidence.
pub(super) fn check_chain_invariants(sut: &HeaderSut, model: &HeaderModel) {
    let state = sut.core.state().expect("state");

    // I1, BTC-00/BTC-11: the configured floor and network never move.
    assert_eq!(
        state.checkpoint_floor,
        Some(model.checkpoint_floor),
        "the checkpoint floor moved"
    );
    assert_eq!(state.network, Some(model.network), "the network changed");

    // I2, BTC-05/BTC-06: every surviving fork's id, parent, forkpoint, tip
    // height, tip hash and cumulative work must match the model.
    assert_eq!(
        state.forks,
        model.expected_forks(),
        "fork tree metadata diverged"
    );

    // I3, BTC-06: every stored (fork, height, hash) row must match the model.
    let stored_rows: Vec<StoredHeader> = sut
        .core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    assert_eq!(
        stored_rows,
        model.expected_stored_headers(),
        "stored (fork, height, hash) rows diverged"
    );
    let mut seen = std::collections::HashSet::new();
    for row in &stored_rows {
        assert!(seen.insert(row.hash), "a header hash is stored twice");
    }

    // I4, BTC-07: best_fork must match the model.
    assert_eq!(state.best_fork, Some(model.best_fork), "best_fork diverged");

    // I5, BTC-07: the canonical chain must match the model.
    let chain = canonical_chain(&sut.core);
    assert_eq!(
        chain,
        model.expected_canonical_chain(),
        "canonical chain diverged"
    );

    // I6, BTC-08: chainwork and height_of(tip) expose the best fork's tip.
    let best_fork = &state.forks[model
        .expected_forks()
        .iter()
        .position(|fork| fork.id == model.best_fork)
        .expect("the best fork is live")];
    assert_eq!(
        sut.core
            .chainwork()
            .expect("read")
            .expect("initialized")
            .to_be_bytes(),
        best_fork.tip_work
    );
    assert_eq!(
        sut.core
            .height_of(&chain.last().expect("an initial checkpoint").block_hash())
            .expect("read"),
        Some(best_fork.tip_height)
    );

    // I7, BTC-09: no fork is strictly heavier than the best fork.
    let best_work = U256::from_be_slice(&best_fork.tip_work);
    for fork in &state.forks {
        let fork_work = U256::from_be_slice(&fork.tip_work);
        assert!(fork_work <= best_work, "the best fork is not the heaviest");
    }

    // I8, BTC-08: every stored row carries its own cumulative work.
    for fork in model.forks.iter().flatten() {
        for (height, _, expected) in &fork.rows {
            assert_eq!(
                stored_work(&sut.core, fork.id, *height),
                Some(*expected),
                "row work diverged at fork {} height {height}",
                fork.id
            );
        }
    }

    // I9, FIN-00/FIN-02: the final block is a stored identity on the best
    // chain.
    let (final_header, _) = model.chain_row(model.best_fork, model.final_height);
    assert_eq!(
        state.btc_final,
        Some(crate::BtcFinalBlock {
            height: model.final_height,
            hash: model.final_hash,
            time: u64::from(final_header.time),
        }),
        "the Bitcoin final block diverged"
    );
    assert!(
        model.contains(model.best_fork, model.final_height, model.final_hash),
        "the best chain lost the final block"
    );

    // I10, FIN-09: only the caller clock raises the stored mark.
    assert_eq!(
        state.caller_clock_mark, model.caller_clock_mark,
        "the caller-clock mark diverged"
    );

    // I11, BTC-08: chainwork never regresses from one step to the next.
    // `work_before_action` is captured before `apply` mutates the store.
    assert!(
        work(&sut.core) >= sut.work_before_action,
        "chainwork regressed"
    );

    // I12: this capability does not touch the Rootstock state.
    assert_eq!(
        state.rootstock,
        RskState::default(),
        "RSK state was touched"
    );
}

// ── I.7 Machine entry points and regression seeds ───────────────────────────

/// The failure seeds for the one-step property.
///
/// `proptest` cannot derive the path here. It looks for `lib.rs` next to the
/// test source, and `specs/` is outside `src/`. The default then writes into
/// the test folder. This constant keeps the seeds in `proptest-regressions/`.
const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/bitcoin_machine.txt"
);

/// The failure seeds for the bounded sequence property.
///
/// A separate file keeps sequence failures from mixing with the one-step seeds:
/// both are proptest state-machine cases, but they are generated from different
/// transition-count ranges.
const SEQUENCE_REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/bitcoin_machine_sequences.txt"
);

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(128),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(REGRESSION_FILE))),
        .. ProptestConfig::default()
    })]

    /// BTC-02–BTC-10 and FIN-00–FIN-10: one generated history plus one action.
    ///
    /// The history is seeded, not replayed; `sequential 1..=1` means exactly
    /// one transition. Half the histories pin the depth at `u64::MAX`, so the
    /// final block cannot move; half draw a live depth and a log-uniform bar
    /// scale. Each case checks the exact outcome, the no-op/refusal snapshot
    /// and every invariant in `check_chain_invariants`.
    #[test]
    fn bitcoin_machine_matches_the_spec(sequential 1..=1 => BitcoinMachine);
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(32),
        failure_persistence: Some(Box::new(
            FileFailurePersistence::Direct(SEQUENCE_REGRESSION_FILE)
        )),
        .. ProptestConfig::default()
    })]

    /// BTC-02–BTC-10 and FIN-00–FIN-10: two to six actions from a seeded
    /// history.
    ///
    /// This is the composition property: the same model and invariants, but a
    /// short sequence instead of one transition. A live depth can advance and
    /// trim forks between steps, so extension, forking, best-fork switching,
    /// structural gates, trims and clock updates must compose without
    /// violating I1–I12 at any intermediate step.
    #[test]
    fn bitcoin_machine_sequences(sequential SEQUENCE_MIN..=SEQUENCE_MAX => BitcoinMachine);
}

/// The init distribution must span both finality regimes.
///
/// A passing property test otherwise hides a generator that always pins the
/// final block, so the finality gate and the trim never run, or that always
/// draws a live depth, so the fixed-tree chain cases disappear.
#[test]
fn machine_init_covers_both_finality_regimes() {
    let config = ProptestConfig {
        cases: 64,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let mut inert_depth = false;
    let mut live_depth = false;

    for _ in 0..64 {
        let state = BitcoinMachine::init_state()
            .new_tree(&mut runner)
            .expect("state")
            .current();
        inert_depth |= state.config.final_confirmations == u64::MAX;
        live_depth |= state.config.final_confirmations != u64::MAX;
    }

    assert!(inert_depth, "the machine never pinned the final block");
    assert!(
        live_depth,
        "the machine never drew a live confirmation depth"
    );
}

/// A live finality case must exercise both sides of the mainnet bar and the
/// trusted advance.
///
/// The test draws the live regime directly instead of through the mixed init,
/// so the bar guard stays independent of the 50/50 regime split. A passing
/// property test otherwise hides a scale distribution that always passes the
/// bar, always fails it, or never draws a trusted advance.
#[test]
fn machine_generator_exercises_the_bar() {
    let config = ProptestConfig {
        cases: 128,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let mut bar_advanced = false;
    let mut bar_refused = false;
    let mut positive_expected_advance = false;
    let mut trusted = false;
    let mut trusted_moved = false;
    let mut trimmed = false;

    for _ in 0..128 {
        let history = history_strategy()
            .new_tree(&mut runner)
            .expect("history")
            .current();
        let span = history
            .fork(history.best_fork)
            .tip_height()
            .saturating_sub(history.final_height);
        if span == 0 {
            continue;
        }
        // A depth below the final-block gap keeps the advance target above the
        // block, so a clocked connected submission evaluates the bar.
        let depth = (0u64..span).new_tree(&mut runner).expect("depth").current();
        let scale = bar_scale_strategy()
            .new_tree(&mut runner)
            .expect("scale")
            .current();
        let mut state = Case::new(history, depth, scale);
        for _ in 0..4 {
            let transition = BitcoinMachine::transitions(&state)
                .new_tree(&mut runner)
                .expect("transition")
                .current();
            let before_final = state.model.final_height;
            let rows_before = state.model.stored_rows();
            let clocked_submit = match &transition {
                BitcoinAction::Submit(transition) => transition.now.is_some(),
                BitcoinAction::TrustBestChain => false,
            };
            let trusted_action = matches!(&transition, BitcoinAction::TrustBestChain);
            state = <BitcoinMachine as ReferenceStateMachine>::apply(state, &transition);
            trimmed |= state.model.stored_rows() < rows_before;

            let connected = matches!(
                state.last,
                Prediction::Chain(HeaderPrediction::Connected { .. })
            );
            if trusted_action {
                trusted = true;
                trusted_moved |= state.model.final_height > before_final;
            } else if clocked_submit
                && connected
                && let Some(outcome) = &state.last_advance
            {
                if outcome.advanced {
                    bar_advanced = true;
                    positive_expected_advance |= outcome.expected > U256::ZERO;
                    assert!(
                        state.model.final_height > before_final,
                        "an advance did not move the final block"
                    );
                } else {
                    bar_refused = true;
                    assert_eq!(
                        state.model.final_height, before_final,
                        "a refused bar moved the final block"
                    );
                }
            }
        }
    }

    assert!(bar_advanced, "the machine never advanced on the bar");
    assert!(
        positive_expected_advance,
        "every bar advance came from a zero expected bar"
    );
    assert!(bar_refused, "the machine never refused the bar");
    assert!(trusted, "the machine never applied a trusted advance");
    assert!(
        trusted_moved,
        "the trusted advance never moved the final block"
    );
    assert!(trimmed, "no advance trimmed rows from a dead fork");
}

/// A submission after a trusted advance still has a submission oracle.
///
/// The trusted action replaces `Case::last`; the machine keeps the most recent
/// submission prediction separately. The one-step property cannot reach this
/// seam, because each case applies one action.
#[test]
fn a_submission_after_a_trust_is_oracled() {
    let config = ProptestConfig {
        cases: 1,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let history = history_strategy()
        .new_tree(&mut runner)
        .expect("history")
        .current();
    let mut case = Case::new(history, 2, BAR_SCALE);
    let mut sut = <BitcoinMachine as StateMachineTest>::init_test(&case);

    // Move the final block first. The submission that follows must still use
    // the fresh submission prediction, not the trusted one.
    let trust = BitcoinAction::TrustBestChain;
    case = <BitcoinMachine as ReferenceStateMachine>::apply(case, &trust);
    sut = <BitcoinMachine as StateMachineTest>::apply(sut, &case, trust);

    let action = BitcoinAction::Submit(
        transition_strategy(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <BitcoinMachine as ReferenceStateMachine>::apply(case, &action);
    let sut = <BitcoinMachine as StateMachineTest>::apply(sut, &case, action);
    <BitcoinMachine as StateMachineTest>::check_invariants(&sut, &case);
}

// ── I.8 Invariant negative controls ─────────────────────────────────────────
//
// An invariant that cannot be made to fail is not evidence. Each of these
// tests corrupts one observation and expects the invariant's message.

/// A deterministic chain case for the invariant negative controls.
fn sample_chain_case() -> Case {
    let config = ProptestConfig {
        cases: 1,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let history = history_strategy()
        .new_tree(&mut runner)
        .expect("history")
        .current();
    Case::chain(history)
}

/// I8 must reject a row whose stored work differs from the model.
#[test]
#[should_panic(expected = "row work diverged")]
fn i8_rejects_a_wrong_row_work() {
    let mut case = sample_chain_case();
    let fork = case
        .model
        .forks
        .iter_mut()
        .flatten()
        .find(|fork| fork.rows.len() > 1)
        .expect("a fork with an intermediate row");
    fork.rows[0].2 = fork.rows[1].2;
    let sut = <BitcoinMachine as StateMachineTest>::init_test(&case);
    check_chain_invariants(&sut, &case.model);
}

/// I11 must reject work that falls below the pre-action observation.
#[test]
#[should_panic(expected = "chainwork regressed")]
fn i11_rejects_a_work_regression() {
    let case = sample_chain_case();
    let mut sut = <BitcoinMachine as StateMachineTest>::init_test(&case);
    sut.work_before_action = work(&sut.core) + U256::from(1u8);
    check_chain_invariants(&sut, &case.model);
}

/// The pre-action work must be captured before each action, not in the
/// epilogue. Two extensions distinguish a stale value from the right one.
#[test]
fn work_before_action_is_captured_before_the_action() {
    let config = ProptestConfig {
        cases: 1,
        max_shrink_iters: 0,
        ..ProptestConfig::default()
    };
    let mut runner =
        TestRunner::new_with_rng(config, TestRng::deterministic_rng(RngAlgorithm::ChaCha));
    let history = history_strategy()
        .new_tree(&mut runner)
        .expect("history")
        .current();
    let mut case = Case::chain(history);
    let mut sut = <BitcoinMachine as StateMachineTest>::init_test(&case);

    let before = work(&sut.core);
    let action = BitcoinAction::Submit(
        extend_best_tip(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <BitcoinMachine as ReferenceStateMachine>::apply(case, &action);
    assert!(
        matches!(case.last_submission, HeaderPrediction::Connected { .. }),
        "the fixture extension must connect"
    );
    sut = <BitcoinMachine as StateMachineTest>::apply(sut, &case, action);
    assert_eq!(
        sut.work_before_action, before,
        "the pre-action work was overwritten"
    );
    assert!(
        work(&sut.core) > sut.work_before_action,
        "the extension added no work"
    );

    let after_one = work(&sut.core);
    let action = BitcoinAction::Submit(
        extend_best_tip(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <BitcoinMachine as ReferenceStateMachine>::apply(case, &action);
    sut = <BitcoinMachine as StateMachineTest>::apply(sut, &case, action);
    assert_eq!(
        sut.work_before_action, after_one,
        "the pre-action work went stale across steps"
    );
}
