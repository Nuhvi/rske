//! Layer-1 reference model: rows, forks, work, the final block and the caller
//! clock. The top-level `Case` state composes it with the history and the
//! finality regime.

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;

use super::super::support::{History, chain_config, genesis_time, mainnet_spec_config, model_work};
use crate::btc::finality::bar;
use crate::{BtcFinalBlock, Config, DIFFICULTY_PERIOD, ForkState, StoredHeader};

// ── I.1 Reference model: rows, forks, work and best fork ────────────────────
//
// A small structural mirror of the store. It applies the store's structural
// rules only; consensus validation is not reimplemented here.

/// What the model expects one submission to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BitcoinPrediction {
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
pub(super) struct ModelFork {
    pub(super) id: u64,
    pub(super) forkpoint: u64,
    pub(super) parent: Option<u64>,
    /// `(height, header, cumulative_work)` rows, ascending. Below the highest
    /// checkpoint the base-trunk rows are the sparse checkpoint spine.
    pub(super) rows: Vec<(u64, BitcoinHeader, Work)>,
}

impl ModelFork {
    pub(super) fn tip_height(&self) -> u64 {
        self.rows.last().expect("fork has at least one row").0
    }

    pub(super) fn tip_hash(&self) -> BlockHash {
        self.rows
            .last()
            .expect("fork has at least one row")
            .1
            .block_hash()
    }

    pub(super) fn tip_work(&self) -> Work {
        self.rows.last().expect("fork has at least one row").2
    }

    pub(super) fn to_fork_state(&self) -> ForkState {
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
pub(super) struct BitcoinChainModel {
    pub(super) network: Network,
    /// The highest trusted checkpoint.
    pub(super) latest_checkpoint: u64,
    checkpoint_heights: Vec<u64>,
    /// Slots indexed by fork id. A removed fork becomes `None`, so the
    /// surviving ids stay stable, as they do in the store. The current model
    /// never removes a fork; the slot shape keeps that option open.
    pub(super) forks: Vec<Option<ModelFork>>,
    pub(super) best_fork: u64,
    pub(super) final_height: u64,
    pub(super) final_hash: BlockHash,
    pub(super) caller_clock_mark: Option<u64>,
    pub(super) last: BitcoinPrediction,
}

impl BitcoinChainModel {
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
        let mut model = Self {
            network,
            latest_checkpoint: history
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
            last: BitcoinPrediction::Noop {
                best_fork,
                tip_height,
            },
        };
        // A seeded history is the state a previous session left. The store
        // prunes on open, so the model starts from the same post-prune tree.
        model.prune_to_final_block();
        model
    }

    /// The live fork with `id`.
    pub(super) fn fork(&self, id: u64) -> &ModelFork {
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

    pub(super) fn expected_forks(&self) -> Vec<ForkState> {
        self.forks
            .iter()
            .flatten()
            .map(ModelFork::to_fork_state)
            .collect()
    }

    pub(super) fn expected_stored_headers(&self) -> Vec<StoredHeader> {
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
    pub(super) fn expected_canonical_chain(&self) -> Vec<BitcoinHeader> {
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

    /// Drop every fork the final block leaves behind.
    ///
    /// Mirrors the store's prune: a fork that reaches the final block must
    /// contain it; one that excludes it loses the rows from its first
    /// divergence and disappears when no row remains. A canonical prefix is
    /// kept so the best chain still resolves through it.
    pub(super) fn prune_to_final_block(&mut self) {
        let first = self.first_stored_height();
        let best = self.best_fork;
        let final_height = self.final_height;
        let final_hash = self.final_hash;
        let ids: Vec<u64> = self.forks.iter().flatten().map(|fork| fork.id).collect();
        // Descending id: a dead child is removed before its parent, so a kept
        // parent is never deleted from under a surviving child.
        for id in ids.into_iter().rev() {
            if id == best || self.contains(id, final_height, final_hash) {
                continue;
            }
            let Some(fork) = self.forks[id as usize].as_ref() else {
                continue;
            };
            let mut divergence = None;
            // A divergence below the forkpoint forces the fork's own first row
            // to differ too, so the scan may start at the forkpoint.
            let start = first.max(fork.forkpoint);
            for height in start..=fork.tip_height() {
                if self.chain_block(id, height) != self.chain_block(best, height) {
                    divergence = Some(height);
                    break;
                }
            }
            let Some(first_diff) = divergence else {
                continue;
            };
            let from = first_diff.max(fork.forkpoint);
            if from == fork.forkpoint {
                self.forks[id as usize] = None;
            } else if let Some(fork) = self.forks[id as usize].as_mut() {
                fork.rows.retain(|(height, _, _)| *height < from);
                debug_assert!(!fork.rows.is_empty(), "a kept fork has a prefix");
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
            self.last = BitcoinPrediction::Noop {
                best_fork: prev_best_fork,
                tip_height: current_tip,
            };
            return;
        }

        // HDR-01 / BTC-04: the first new header must name a stored parent.
        let Some((parent_fork, parent_height)) = self.locate(header.prev_blockhash) else {
            self.last = BitcoinPrediction::UnknownAncestor;
            return;
        };

        let parent_tip = self.fork(parent_fork).tip_height();
        let forkpoint = parent_height + 1;
        let new_fork = parent_height != parent_tip;

        // BTC-03: a new fork at or below the latest checkpoint is refused.
        if new_fork && forkpoint <= self.latest_checkpoint {
            self.last = BitcoinPrediction::ForkBelowCheckpoint {
                fork: forkpoint,
                checkpoint: self.latest_checkpoint,
            };
            return;
        }

        // FIN-02: the parent is at or above the final block, and its chain
        // contains that block.
        if parent_height < self.final_height
            || !self.contains(parent_fork, self.final_height, self.final_hash)
        {
            self.last = BitcoinPrediction::ForkBelowFinalized {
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

        // FIN-09: a clocked submission that stored a header raises the final block.
        if let Some(now) = now
            && self.caller_clock_mark.is_none_or(|seen| now > seen)
        {
            self.caller_clock_mark = Some(now);
        }

        let tip_height = self.fork(self.best_fork).tip_height();
        self.last = BitcoinPrediction::Connected {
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
pub(super) enum Prediction {
    Chain(BitcoinPrediction),
    Trusted(BtcFinalBlock),
}

/// What the automatic advance did after a clocked submission.
///
/// The bar is computed on the post-submission best chain, so the guard cannot
/// recompute it from the pre-action state. Recording the expected side lets the
/// coverage check distinguish a zero-scale pass from a real bar pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AdvanceOutcome {
    pub(super) expected: U256,
    pub(super) advanced: bool,
}

/// One generated initial state, its reference model and its configuration.
///
/// The init distribution spans both finality regimes. Depth `u64::MAX` keeps
/// the final block fixed, so chain state changes are the subject; a live depth
/// of `0..=100` lets the automatic advance move the block. `Case::chain` pins
/// the inert regime for the single-header property.
#[derive(Clone, Debug)]
pub(super) struct Case {
    pub(super) history: History,
    pub(super) config: Config,
    pub(super) model: BitcoinChainModel,
    /// The prediction for the action just applied.
    pub(super) last: Prediction,
    /// The prediction for the most recent submission. A trusted advance leaves
    /// it alone, so a submission after a trust still has an oracle.
    pub(super) last_submission: BitcoinPrediction,
    /// The bar the last clocked submission evaluated, if its target was above
    /// the final block. Reset at the start of every action.
    pub(super) last_advance: Option<AdvanceOutcome>,
}

impl Case {
    /// A chain case: mainnet parameters, no finality advance.
    pub(super) fn chain(history: History) -> Self {
        Self::build(chain_config(), history)
    }

    /// A case with the chosen confirmation depth and bar scale.
    pub(super) fn new(history: History, depth: u64, scale: f64) -> Self {
        let config = mainnet_spec_config()
            .with_final_confirmations(depth)
            .with_bar_scale(scale);
        Self::build(config, history)
    }

    fn build(config: Config, history: History) -> Self {
        let model = BitcoinChainModel::from_history(&history, config.params.network);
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
    pub(super) fn target(&self) -> u64 {
        self.model
            .tip()
            .saturating_sub(self.config.final_confirmations)
            .max(self.model.first_stored_height())
    }

    /// Move the block and prune the forks it leaves behind.
    fn advance_block(&mut self, height: u64) {
        let hash = self
            .model
            .chain_block(self.model.best_fork, height)
            .expect("the target is on the best chain");
        self.model.final_height = height;
        self.model.final_hash = hash;
        self.model.prune_to_final_block();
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
    pub(super) fn submit(&mut self, header: BitcoinHeader, now: Option<u64>) {
        self.last_advance = None;
        self.model.apply(header, now);
        let connected = matches!(self.model.last, BitcoinPrediction::Connected { .. });
        self.last_submission = self.model.last.clone();
        self.last = Prediction::Chain(self.model.last.clone());
        if connected && let Some(now) = now {
            self.advance(now);
        }
    }

    /// Apply the trusted advance.
    pub(super) fn trust(&mut self) {
        self.last_advance = None;
        let target = self.target();
        if target > self.model.final_height {
            self.advance_block(target);
        }
        self.last = Prediction::Trusted(self.stored_block(self.model.final_height));
    }
}
