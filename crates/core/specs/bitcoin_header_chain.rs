//! Executable specification for the `bitcoin-header-chain` capability.
//!
//! The state machine checks BTC-04 to BTC-10 over a delivery universe with a
//! trunk, a competing fork, a fork of a fork, a bad-PoW header, a
//! stale-timestamp header, an out-of-range target header, duplicates and empty
//! batches. BTC-05 skips the stored prefix and BTC-06 links the new run.
//!
//! The per-header rules live in `bitcoin_header_validation.rs`: HDR-01, HDR-02,
//! HDR-03 and HDR-07. The synthetic chain starts at a recent mainnet height
//! and relaxes the proof-of-work limit, so it mines in no time. Each spec
//! scenario carries a `// Scenario:` comment at the assertion that proves it.
//!
//! Run just this capability's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::bitcoin_header_chain
//! PROPTEST_VERBOSE=1 cargo test -p rsk-core --lib specs::bitcoin_header_chain
//! ```

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::support::{
    CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, EXPECTED_WORK, HeaderKind, HeaderUniverse, NOW,
    canonical_chain, expect_accepted, expect_err, header_universe, mainnet_core, mainnet_params,
    mine, mine_bad, mine_with_bits, proptest_cases, submit, synthetic_mainnet_core, testnet_params,
    work,
};
use crate::{
    Action, Config, Core, DIFFICULTY_PERIOD, Error, ForkState, Outcome, Readiness, Reason,
    RskState, StoredHeader, SubmitBitcoinOutcome, TrustedBlock, header_work,
};

// ── 1. Bitcoin delivery: forks, duplicates, errors, readiness ───────────────

/// The confirmation depth the machine's readiness calls use. It is small so a
/// short delivery universe can move the mark and exercise the gate and the trim.
const MACHINE_DEPTH: u64 = 2;
/// The automatic call's default freshness window, in seconds.
const FRESHNESS: u64 = 3_600;

/// The work of one header, computed here from the target.
///
/// The reference model must not call `crate::header_work`: a model that shares
/// the helper it verifies agrees with a broken helper by construction.
fn model_work(header: &BitcoinHeader) -> Work {
    header.target().to_work()
}

/// What the model expects one action to do.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HeaderPrediction {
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
    LinkBreak,
    BadPow,
    BadTimestamp,
    BadTarget,
    BadDifficulty,
    ForkBelowFinalized {
        fork: u64,
        finalized: u64,
    },
    Readiness(Readiness),
}

/// One fork in the abstract reference model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelFork {
    id: u64,
    forkpoint: u64,
    parent: Option<u64>,
    /// Contiguous `(height, header, cumulative_work)` rows from `forkpoint`.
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

#[derive(Clone, Debug)]
struct HeaderModel {
    universe: HeaderUniverse,
    /// Slots indexed by fork id. A pruned fork becomes `None`, so the surviving
    /// ids stay stable, as they do in the store.
    forks: Vec<Option<ModelFork>>,
    best_fork: u64,
    mark_height: u64,
    mark_hash: BlockHash,
    high_water: Option<u64>,
    last: HeaderPrediction,
}

impl HeaderModel {
    /// The live fork with `id`.
    fn fork(&self, id: u64) -> &ModelFork {
        self.forks[id as usize].as_ref().expect("live fork")
    }

    /// Locate a stored header by hash across all live forks: `(fork_id, height)`.
    fn locate(&self, hash: BlockHash) -> Option<(u64, u64)> {
        for fork in self.forks.iter().flatten() {
            for (height, header, _) in &fork.rows {
                if header.block_hash() == hash {
                    return Some((fork.id, *height));
                }
            }
        }
        None
    }

    /// The block at `height` on `fork_id`'s chain, walking the ancestors below
    /// its forkpoint. `None` above the chain's tip or through a pruned ancestor.
    fn chain_block(&self, fork_id: u64, height: u64) -> Option<BlockHash> {
        let fork = self.forks.get(fork_id as usize)?.as_ref()?;
        if height > fork.tip_height() {
            return None;
        }
        if height >= fork.forkpoint {
            return fork
                .rows
                .iter()
                .find(|(h, _, _)| *h == height)
                .map(|(_, header, _)| header.block_hash());
        }
        self.chain_block(fork.parent?, height)
    }

    /// The `(header, cumulative work)` at `height` on `fork_id`'s chain.
    fn chain_row(&self, fork_id: u64, height: u64) -> (BitcoinHeader, Work) {
        let fork = self.fork(fork_id);
        if height >= fork.forkpoint {
            let (_, header, cum_work) = fork
                .rows
                .iter()
                .find(|(h, _, _)| *h == height)
                .expect("contiguous heights on fork");
            return (*header, *cum_work);
        }
        self.chain_row(fork.parent.expect("ancestor fork covers height"), height)
    }

    /// Whether `fork_id`'s chain has `hash` at `height`.
    fn contains(&self, fork_id: u64, height: u64, hash: BlockHash) -> bool {
        self.chain_block(fork_id, height) == Some(hash)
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

    fn expected_canonical_chain(&self) -> Vec<BitcoinHeader> {
        let tip = self.fork(self.best_fork).tip_height();
        (CHECKPOINT_HEIGHT..=tip)
            .map(|h| self.chain_row(self.best_fork, h).0)
            .collect()
    }

    /// The chain time at the best tip: the median of the last 11 header times,
    /// or the tip's own time when the window is not fully stored.
    fn chain_time(&self) -> u64 {
        let tip = self.fork(self.best_fork).tip_height();
        if tip < CHECKPOINT_HEIGHT + 10 {
            return u64::from(self.chain_row(self.best_fork, tip).0.time);
        }
        let mut times = [0u32; crate::MEDIAN_TIME_PAST];
        for (offset, slot) in times.iter_mut().enumerate() {
            *slot = self.chain_row(self.best_fork, tip - offset as u64).0.time;
        }
        u64::from(crate::btc::validation::median_time_past(times))
    }

    /// The trusted block the call would return for `height`.
    fn trusted_block(&self, height: u64) -> TrustedBlock {
        let (header, _) = self.chain_row(self.best_fork, height);
        TrustedBlock {
            height,
            hash: header.block_hash(),
            time: u64::from(header.time),
        }
    }

    /// The cumulative work from the mark to the best tip.
    fn received_work(&self) -> Work {
        let tip = self.fork(self.best_fork).tip_height();
        let (_, from) = self.chain_row(self.best_fork, self.mark_height);
        let (_, to) = self.chain_row(self.best_fork, tip);
        to - from
    }

    /// Move the mark and trim every fork that excludes it.
    fn advance_mark(&mut self, height: u64) {
        self.mark_height = height;
        self.mark_hash = self
            .chain_block(self.best_fork, height)
            .expect("the target is on the best chain");
        self.prune_to_mark();
    }

    /// Trim every fork whose chain does not contain the mark at its first
    /// divergence from the canonical chain. A fork with no row left goes.
    fn prune_to_mark(&mut self) {
        let best = self.best_fork;
        for id in 0..self.forks.len() as u64 {
            let Some(fork) = self.forks[id as usize].as_ref() else {
                continue;
            };
            if id == best || self.contains(id, self.mark_height, self.mark_hash) {
                continue;
            }
            let tip = fork.tip_height();
            let forkpoint = fork.forkpoint;
            let mut divergence = None;
            for height in CHECKPOINT_HEIGHT..=tip {
                if self.chain_block(id, height) != self.chain_block(best, height) {
                    divergence = Some(height);
                    break;
                }
            }
            let Some(first) = divergence else {
                continue;
            };
            let from = first.max(forkpoint);
            let fork = self.forks[id as usize].as_mut().expect("live fork");
            fork.rows.retain(|(height, _, _)| *height < from);
            if from <= forkpoint || fork.rows.is_empty() {
                self.forks[id as usize] = None;
            }
        }
    }

    /// Apply one readiness call to the model.
    fn readiness(mut self, trusted: bool, now: Option<u64>) -> Self {
        let best = self.best_fork;
        let tip = self.fork(best).tip_height();
        let tip_time = u64::from(self.chain_row(best, tip).0.time);
        let standard = tip.saturating_sub(MACHINE_DEPTH).max(CHECKPOINT_HEIGHT);

        // The standard target at or below the mark is already final.
        if standard <= self.mark_height {
            self.last =
                HeaderPrediction::Readiness(Readiness::Ready(self.trusted_block(self.mark_height)));
            return self;
        }

        if !trusted {
            let now = now.expect("the automatic call has a clock");
            let effective = now.max(self.high_water.unwrap_or(0)).max(self.chain_time());
            self.high_water = Some(
                self.high_water
                    .map_or(effective, |seen| seen.max(effective)),
            );
            if tip_time.abs_diff(now) > FRESHNESS {
                self.last = HeaderPrediction::Readiness(Readiness::NotReady(Reason::StaleTip));
                return self;
            }
            // Mainnet with the estimate enabled: the fixture's positive value.
            let expected = EXPECTED_WORK;
            let received = self.received_work();
            if U256::from_be_bytes(received.to_be_bytes()) < expected {
                self.last = HeaderPrediction::Readiness(Readiness::NotReady(Reason::WorkShort {
                    received,
                    expected,
                }));
                return self;
            }
        }

        let block = self.trusted_block(standard);
        self.advance_mark(standard);
        self.last = HeaderPrediction::Readiness(Readiness::Ready(block));
        self
    }
}

#[derive(Clone, Debug)]
enum HeaderAction {
    Submit {
        batch: Vec<usize>,
        /// The caller clock for this submission. `None` is the clockless path.
        now: Option<u64>,
    },
    Check {
        now: u64,
    },
    CheckTrusted,
}

#[derive(Clone, Debug)]
struct HeaderTransition {
    action: HeaderAction,
}

struct HeaderMachine;

impl ReferenceStateMachine for HeaderMachine {
    type State = HeaderModel;
    type Transition = HeaderTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let universe = header_universe();
        let genesis = universe.genesis;
        let root = ModelFork {
            id: 0,
            forkpoint: CHECKPOINT_HEIGHT,
            parent: None,
            rows: vec![(CHECKPOINT_HEIGHT, genesis, model_work(&genesis))],
        };
        Just(HeaderModel {
            universe,
            forks: vec![Some(root)],
            best_fork: 0,
            mark_height: CHECKPOINT_HEIGHT,
            mark_hash: genesis.block_hash(),
            high_water: None,
            last: HeaderPrediction::Noop {
                best_fork: 0,
                tip_height: CHECKPOINT_HEIGHT,
            },
        })
        .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let batches = state.universe.batches.clone();
        let best = state.best_fork;
        let tip_time = u64::from(state.chain_row(best, state.fork(best).tip_height()).0.time);
        let fresh = tip_time + 60;
        let stale = tip_time + 2 * FRESHNESS;
        let submit =
            (0..batches.len(), prop_oneof![Just(NOW), Just(fresh)]).prop_map(move |(i, now)| {
                HeaderTransition {
                    action: HeaderAction::Submit {
                        batch: batches[i].clone(),
                        now: Some(now),
                    },
                }
            });
        prop_oneof![
            4 => submit,
            2 => Just(HeaderTransition {
                action: HeaderAction::Check { now: fresh },
            }),
            1 => Just(HeaderTransition {
                action: HeaderAction::Check { now: stale },
            }),
            2 => Just(HeaderTransition {
                action: HeaderAction::CheckTrusted,
            }),
        ]
        .boxed()
    }

    /// Apply one transition to the reference model according to BTC-02..BTC-08,
    /// HDR-01..HDR-03, HDR-07, RIB-01, RIB-02, RIB-05 and RIB-11.
    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        let batch = match &transition.action {
            HeaderAction::Submit { batch, .. } => batch,
            HeaderAction::Check { now } => return state.readiness(false, Some(*now)),
            HeaderAction::CheckTrusted => return state.readiness(true, None),
        };
        let prev_best_fork = state.best_fork;
        let current_tip = state.fork(prev_best_fork).tip_height();
        let headers: Vec<BitcoinHeader> =
            batch.iter().map(|&i| state.universe.headers[i]).collect();

        // BTC-03: skip the longest leading run of stored headers.
        let Some(start) = headers
            .iter()
            .position(|header| state.locate(header.block_hash()).is_none())
        else {
            state.last = HeaderPrediction::Noop {
                best_fork: prev_best_fork,
                tip_height: current_tip,
            };
            return state;
        };

        // HDR-01 / BTC-04: find the parent of the first new header.
        let parent_hash = if start == 0 {
            headers[0].prev_blockhash
        } else {
            headers[start - 1].block_hash()
        };
        let Some((parent_fork, parent_height)) = state.locate(parent_hash) else {
            state.last = HeaderPrediction::UnknownAncestor;
            return state;
        };

        // BTC-03: a new fork at or below the checkpoint floor is refused. The
        // fixture's forkpoints are all above the floor, so this model keeps no
        // branch for it; `btc_03_checkpoint_floor` covers it directly.
        let parent_tip = state.fork(parent_fork).tip_height();
        let forkpoint = parent_height + 1;
        let new_fork = parent_height != parent_tip;

        // RIB-02: the chain this submission extends must contain the mark.
        let contains = parent_height >= state.mark_height
            && state.contains(parent_fork, state.mark_height, state.mark_hash);
        if !contains {
            state.last = HeaderPrediction::ForkBelowFinalized {
                fork: forkpoint,
                finalized: state.mark_height,
            };
            return state;
        }

        // BTC-04 and HDR-02, HDR-03, HDR-07 validation on the new run.
        let mut prev = parent_hash;
        for (offset, header) in headers[start..].iter().enumerate() {
            if header.prev_blockhash != prev {
                state.last = HeaderPrediction::LinkBreak;
                return state;
            }
            match state.universe.kinds[batch[start + offset]] {
                HeaderKind::Valid => {}
                HeaderKind::BadTarget => {
                    state.last = HeaderPrediction::BadTarget;
                    return state;
                }
                HeaderKind::BadTime => {
                    state.last = HeaderPrediction::BadTimestamp;
                    return state;
                }
                HeaderKind::BadPow => {
                    state.last = HeaderPrediction::BadPow;
                    return state;
                }
                HeaderKind::BadDifficulty => {
                    state.last = HeaderPrediction::BadDifficulty;
                    return state;
                }
            }
            prev = header.block_hash();
        }

        // BTC-05 / BTC-06: extend the parent fork if `parent` is its tip, else
        // create a new fork at `parent_height + 1`.
        let mut cumulative = state.chain_row(parent_fork, parent_height).1;
        let mut new_rows = Vec::with_capacity(headers.len() - start);
        for (offset, header) in headers[start..].iter().enumerate() {
            cumulative = cumulative + model_work(header);
            new_rows.push((forkpoint + offset as u64, *header, cumulative));
        }

        let target_fork = if !new_fork {
            let fork = state.forks[parent_fork as usize]
                .as_mut()
                .expect("live fork");
            fork.rows.extend(new_rows);
            parent_fork
        } else {
            let id = state.forks.len() as u64;
            state.forks.push(Some(ModelFork {
                id,
                forkpoint,
                parent: Some(parent_fork),
                rows: new_rows,
            }));
            id
        };

        // BTC-07: switch best_fork only when strictly heavier.
        let best_work = state.fork(state.best_fork).tip_work();
        let target_work = state.fork(target_fork).tip_work();
        if target_fork != state.best_fork && target_work > best_work {
            state.best_fork = target_fork;
        }

        let tip_height = state.fork(state.best_fork).tip_height();
        state.last = HeaderPrediction::Connected {
            accepted: headers.len() - start,
            prev_best_fork,
            best_fork: state.best_fork,
            tip_height,
        };
        state
    }
}

/// The SUT plus the chainwork of the previous step, for the monotonicity
/// invariant.
struct HeaderSut {
    core: Core,
    last_work: U256,
}

impl StateMachineTest for HeaderMachine {
    type SystemUnderTest = HeaderSut;
    type Reference = HeaderMachine;

    fn init_test(model: &HeaderModel) -> HeaderSut {
        let config = Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_estimate_override(EXPECTED_WORK)
            .with_final_confirmations(MACHINE_DEPTH)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, model.universe.genesis)]);
        let core = Core::new(config).expect("in-memory store");
        let last_work = work(&core);
        HeaderSut { core, last_work }
    }

    fn apply(mut sut: HeaderSut, model: &HeaderModel, transition: HeaderTransition) -> HeaderSut {
        let headers: Vec<BitcoinHeader> = match &transition.action {
            HeaderAction::Submit { batch, .. } => {
                batch.iter().map(|&i| model.universe.headers[i]).collect()
            }
            _ => Vec::new(),
        };
        let before = sut.core.state().expect("state");
        let outcome = match &transition.action {
            HeaderAction::Submit { now, .. } => sut.core.apply(Action::SubmitBitcoinHeaders {
                headers: &headers,
                now: *now,
            }),
            HeaderAction::Check { now } => sut
                .core
                .apply(Action::CheckRootstockIbdReadiness { now: *now }),
            HeaderAction::CheckTrusted => sut.core.apply(Action::CheckRootstockIbdReadinessTrusted),
        };
        let after = sut.core.state().expect("state");

        // Compare the outcome against the full model prediction.
        match (&model.last, &outcome) {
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
            (HeaderPrediction::UnknownAncestor, Err(Error::UnknownAncestor(_)))
            | (HeaderPrediction::LinkBreak, Err(Error::LinkBreak { .. }))
            | (HeaderPrediction::BadPow, Err(Error::BadPow { .. }))
            | (HeaderPrediction::BadTimestamp, Err(Error::BadTimestamp { .. }))
            | (HeaderPrediction::BadDifficulty, Err(Error::BadDifficulty { .. })) => {
                assert_eq!(before, after, "a rejected batch changed the store");
            }
            (HeaderPrediction::BadTarget, Err(Error::BadPow { detail, .. }))
                if detail == "target out of range" =>
            {
                assert_eq!(before, after, "a rejected target changed the store");
            }
            (
                HeaderPrediction::ForkBelowFinalized { fork, finalized },
                Err(Error::ForkBelowFinalized {
                    fork: got_fork,
                    finalized: got_mark,
                }),
            ) => {
                assert_eq!((got_fork, got_mark), (fork, finalized));
                assert_eq!(before, after, "a refused fork changed the store");
            }
            (HeaderPrediction::Readiness(expected), Ok(Outcome::ReadinessChecked(got))) => {
                assert_eq!(got, expected, "the readiness decision diverged");
            }
            (expected, other) => panic!("model expected {expected:?}, core returned {other:?}"),
        }
        sut.last_work = work(&sut.core);
        sut
    }

    fn check_invariants(sut: &HeaderSut, model: &HeaderModel) {
        let state = sut.core.state().expect("state");

        // BTC-00, BTC-11: the configured floor never moves on a submission.
        assert_eq!(
            state.checkpoint_floor,
            Some(CHECKPOINT_HEIGHT),
            "the checkpoint floor moved"
        );

        // BTC-05, BTC-06: every surviving fork's id, parent, forkpoint, tip
        // height, tip hash and cumulative work must match the model.
        assert_eq!(
            state.forks,
            model.expected_forks(),
            "fork tree metadata diverged"
        );

        // BTC-06: every stored (fork, height, hash) row must match the model.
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

        // BTC-07: best_fork and canonical chain must match the model.
        assert_eq!(state.best_fork, Some(model.best_fork), "best_fork diverged");
        let chain = canonical_chain(&sut.core);
        assert_eq!(
            chain,
            model.expected_canonical_chain(),
            "canonical chain diverged"
        );

        // RIB-01: the mark is the model's stored block identity, with the
        // stored header's time.
        let (mark_header, _) = model.chain_row(model.best_fork, model.mark_height);
        assert_eq!(
            state.finalized,
            Some(crate::FinalizedMark {
                height: model.mark_height,
                hash: model.mark_hash,
                time: u64::from(mark_header.time),
            }),
            "the finality mark diverged"
        );
        // RIB-02: the best chain contains the mark after every accepted
        // submission.
        assert!(
            model.contains(model.best_fork, model.mark_height, model.mark_hash),
            "the best chain lost the finality mark"
        );
        // RIB-10: the high-water mark follows the automatic calls.
        assert_eq!(
            state.now_hwm, model.high_water,
            "the high-water mark diverged"
        );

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

        // BTC-07: no fork is strictly heavier than the best fork.
        let best_work = U256::from_be_slice(&best_fork.tip_work);
        for fork in &state.forks {
            let fork_work = U256::from_be_slice(&fork.tip_work);
            assert!(fork_work <= best_work, "the best fork is not the heaviest");
        }

        assert!(work(&sut.core) >= sut.last_work, "chainwork regressed");
        assert_eq!(
            state.rootstock,
            RskState::default(),
            "RSK state was touched"
        );
    }
}

// ── 2. Checkpoints and store identity (BTC-00 to BTC-03) ───────────────────

/// BTC-00: opening an empty store initializes it with the trusted
/// checkpoints.
#[test]
fn btc_00_trusted_checkpoints() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 1);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let core = mainnet_core(&[(CHECKPOINT_HEIGHT, first), (high, second)]);

    let state = core.state().expect("state");

    // Scenario: Fresh store
    assert_eq!(state.best_fork, Some(0));
    assert_eq!(state.forks.len(), 1);
    let root = &state.forks[0];
    assert_eq!(root.id, 0);
    assert_eq!(root.parent, None);
    assert_eq!(root.forkpoint, CHECKPOINT_HEIGHT);
    assert_eq!(root.tip_height, high);
    assert_eq!(root.tip_hash, second.block_hash().to_byte_array());

    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    assert_eq!(stored.len(), 2);
    assert_eq!(
        (stored[0].fork, stored[0].height, stored[0].hash),
        (0, CHECKPOINT_HEIGHT, first.block_hash())
    );
    assert_eq!(
        (stored[1].fork, stored[1].height, stored[1].hash),
        (0, high, second.block_hash())
    );

    // Scenario: Initial cumulative work
    // One full period at the first checkpoint's bits, plus the second
    // checkpoint's own work.
    let expected_work = U256::from(2016u64)
        * U256::from_be_slice(&header_work(&first).to_be_bytes())
        + U256::from_be_slice(&header_work(&second).to_be_bytes());
    assert_eq!(root.tip_work, expected_work.to_be_bytes());

    assert_eq!(canonical_chain(&core), vec![first, second]);

    // Scenario: Malformed checkpoint set
    // A start that is not a period boundary and a gap that is not one period
    // are both refused before a store is initialized.
    let not_a_boundary = Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_checkpoints(&[(CHECKPOINT_HEIGHT + 1, first)]),
    );
    assert!(
        matches!(not_a_boundary, Err(Error::Internal(_))),
        "a non-boundary start must be refused"
    );
    let uneven = Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (high + 1, second)]),
    );
    assert!(
        matches!(uneven, Err(Error::Internal(_))),
        "a non-period-spaced set must be refused"
    );
}

/// BTC-01: the trusted set starts at the network genesis and holds a header.
#[test]
fn btc_01_checkpoint_validity() {
    let genesis = bitcoin::blockdata::constants::genesis_block(Network::Bitcoin).header;

    // Scenario: A genesis-only set opens
    // The public positional path accepts the real genesis and sets the floor.
    let core = Core::new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[genesis]))
        .expect("a genesis-only set opens");
    assert_eq!(core.state().expect("state").checkpoint_floor, Some(0));

    // Scenario: First entry is not genesis
    let bad = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let err = match Core::new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[bad]))
    {
        Ok(_) => panic!("a non-genesis first entry must be refused"),
        Err(err) => err,
    };
    assert!(
        matches!(err, Error::CheckpointFormat { line: 0, .. }),
        "got {err:?}"
    );

    // Scenario: Empty set
    let err = match Core::new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[])) {
        Ok(_) => panic!("an empty set must be refused"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::CheckpointFormat { .. }), "got {err:?}");
}

/// BTC-02: reopening compares the network and every stored checkpoint, and
/// changes nothing.
#[test]
fn btc_02_store_identity() {
    let path = std::env::temp_dir().join(format!(
        "rsk-core-btc-01-{}-identity.redb",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 1);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let checkpoints = [(CHECKPOINT_HEIGHT, first), (high, second)];

    let open = |checkpoints: &[(u64, BitcoinHeader)]| {
        let mut params = mainnet_params();
        params.no_pow_retargeting = true;
        Core::new(
            Config::open(&path, Network::Bitcoin)
                .with_params(params)
                .with_checkpoints(checkpoints),
        )
    };

    let before = {
        let core = open(&checkpoints).expect("first open");
        core.state().expect("state")
    };

    // Scenario: Reopen
    // The same set: the open succeeds and adds no header.
    let core = open(&checkpoints).expect("reopen");
    assert_eq!(core.state().expect("state"), before);
    assert_eq!(core.stored_headers().expect("read").count(), 2);
    drop(core);

    // Scenario: Longer checkpoint set
    // A longer set on the same chain: the open succeeds and keeps the tip.
    let third = mine(second.block_hash(), CHECKPOINT_TIME + 2, 2);
    let longer = [
        (CHECKPOINT_HEIGHT, first),
        (high, second),
        (high + DIFFICULTY_PERIOD, third),
    ];
    let core = open(&longer).expect("longer checkpoint set");
    assert_eq!(core.tip_height().expect("read"), Some(high));
    assert_eq!(core.state().expect("state"), before);
    assert_eq!(
        core.header_at(high + DIFFICULTY_PERIOD).expect("read"),
        None
    );
    drop(core);

    // Scenario: Different network
    // A different network: refused, and the store is unchanged.
    let err = match Core::new(
        Config::open(&path, Network::Testnet)
            .with_params(testnet_params())
            .with_checkpoints(&checkpoints),
    ) {
        Ok(_) => panic!("a different network must be refused"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        Error::NetworkMismatch {
            stored: Network::Bitcoin,
            opened: Network::Testnet,
        }
    ));
    let core = open(&checkpoints).expect("reopen after the network refusal");
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // Scenario: Different checkpoint
    // A different header at a checkpoint height: refused, and unchanged.
    let other = mine(BlockHash::all_zeros(), CHECKPOINT_TIME + 3, 3);
    let wrong = [(CHECKPOINT_HEIGHT, other), (high, second)];
    let err = match open(&wrong) {
        Ok(_) => panic!("a different checkpoint must be refused"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        Error::CheckpointMismatch { height, .. } if height == CHECKPOINT_HEIGHT
    ));
    let core = open(&checkpoints).expect("reopen after the checkpoint refusal");
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // The comparison visits every configured checkpoint, not only the first.
    let other_high = mine(second.block_hash(), CHECKPOINT_TIME + 4, 4);
    let wrong_high = [(CHECKPOINT_HEIGHT, first), (high, other_high)];
    let err = match open(&wrong_high) {
        Ok(_) => panic!("a different highest checkpoint must be refused"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        Error::CheckpointMismatch { height, .. } if height == high
    ));
    let core = open(&checkpoints).expect("reopen after the highest checkpoint refusal");
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // Sync the store past the next period boundary on a winning fork and verify
    // that reopening with a longer checkpoint set checks the canonical header
    // at `high + DIFFICULTY_PERIOD`.
    let (root_step, synced_boundary, synced_state) = {
        let core = open(&checkpoints).expect("open to sync");
        let root_step = mine(second.block_hash(), second.time + 1, 10);
        assert_eq!(expect_accepted(&core, &[root_step], None), 1);

        let mut fork_run = Vec::with_capacity(DIFFICULTY_PERIOD as usize);
        let mut prev = second;
        for i in 1..=DIFFICULTY_PERIOD as u32 {
            let next = mine(prev.block_hash(), second.time + i * 600, 100);
            fork_run.push(next);
            prev = next;
        }
        assert_eq!(
            expect_accepted(&core, &fork_run, None),
            DIFFICULTY_PERIOD as usize
        );
        let boundary = *fork_run.last().expect("period boundary");
        let state = core.state().expect("state");
        assert_ne!(state.best_fork, Some(0), "the winning fork must be best");
        (root_step, boundary, state)
    };

    let matching_longer = [
        (CHECKPOINT_HEIGHT, first),
        (high, second),
        (high + DIFFICULTY_PERIOD, synced_boundary),
    ];
    let core = open(&matching_longer).expect("reopen synced store with matching longer set");
    let adopted = core.state().expect("state");
    // The new entry is adopted and the floor rises with it.
    assert_eq!(adopted.checkpoint_floor, Some(high + DIFFICULTY_PERIOD));
    assert_eq!(adopted.best_fork, synced_state.best_fork);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(high + DIFFICULTY_PERIOD)
    );
    // The initial chain's transient header below the new entry is pruned, so
    // its tip falls back to the previous entry.
    let root = adopted
        .forks
        .iter()
        .find(|fork| fork.id == 0)
        .expect("the initial chain");
    assert_eq!(root.tip_height, high);
    let stored: std::collections::HashSet<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("row").hash)
        .collect();
    assert!(
        !stored.contains(&root_step.block_hash()),
        "the transient header is pruned"
    );
    drop(core);

    let mismatching_longer = [
        (CHECKPOINT_HEIGHT, first),
        (high, second),
        (high + DIFFICULTY_PERIOD, third),
    ];
    let err = match open(&mismatching_longer) {
        Ok(_) => panic!("a conflicting checkpoint at a synced boundary must be refused"),
        Err(err) => err,
    };
    assert!(matches!(
        err,
        Error::CheckpointMismatch { height, .. } if height == high + DIFFICULTY_PERIOD
    ));
    let core = open(&matching_longer).expect("reopen after the synced checkpoint refusal");
    assert_eq!(core.state().expect("state"), adopted);
    drop(core);

    let _ = std::fs::remove_file(&path);
}

/// BTC-03: the checkpoint floor decides which forks a submission may start.
#[test]
fn btc_03_checkpoint_floor() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 0);
    let core = mainnet_core(&[(CHECKPOINT_HEIGHT, first), (high, second)]);

    // Extend the highest entry so it stops being the tip: only then can a
    // submission fork from it.
    // Scenario: First header above the floor
    let above = mine(second.block_hash(), CHECKPOINT_TIME + 2, 100);
    assert_eq!(expect_accepted(&core, &[above], None), 1);

    // Scenario: Fork below the floor
    let below = mine(first.block_hash(), CHECKPOINT_TIME + 3, 101);
    let err = expect_err(&core, &[below], None);
    assert!(
        matches!(
            err,
            Error::ForkBelowCheckpoint { fork, checkpoint }
                if fork == CHECKPOINT_HEIGHT + 1 && checkpoint == high
        ),
        "got {err:?}"
    );

    // Scenario: First fork above the floor
    // The highest entry is not a tip, so a different first header forks it.
    let sibling = mine(second.block_hash(), CHECKPOINT_TIME + 4, 102);
    assert_eq!(expect_accepted(&core, &[sibling], None), 1);

    // Scenario: Extension skips the floor
    let next = mine(sibling.block_hash(), CHECKPOINT_TIME + 5, 103);
    assert_eq!(expect_accepted(&core, &[next], None), 1);

    // Scenario: Deep reorg above the floor
    // The fork from the floor plus one is now strictly heavier.
    assert_ne!(
        core.state().expect("state").best_fork,
        Some(0),
        "the fork above the floor is best"
    );

    // Scenario: Floor at genesis
    let genesis = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 200);
    let core = mainnet_core(&[(CHECKPOINT_HEIGHT, genesis)]);
    let child = mine(genesis.block_hash(), CHECKPOINT_TIME + 1, 201);
    assert_eq!(expect_accepted(&core, &[child], None), 1);

    // Scenario: Testnet first header after a long gap
    // A normal parent at the floor; the long gap expects the limit bits.
    let normal = 0x200c_cccc;
    let parent = mine_with_bits(BlockHash::all_zeros(), CHECKPOINT_TIME, 300, normal);
    let core = synthetic_mainnet_core(testnet_params(), &[(CHECKPOINT_HEIGHT, parent)]);
    let slow = mine_with_bits(parent.block_hash(), parent.time + 1_201, 301, EASY_BITS);
    assert_eq!(expect_accepted(&core, &[slow], None), 1);
}

// ── 3. Batch contract (BTC-04 to BTC-06) ───────────────────────────────────

/// The initial checkpoint every chain test starts from.
fn initial_checkpoint() -> BitcoinHeader {
    mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0)
}

/// `count` contiguous headers above `parent`.
fn contiguous(parent: BitcoinHeader, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let mut out = Vec::with_capacity(count);
    let mut prev = parent;
    for offset in 0..count {
        let next = mine(prev.block_hash(), prev.time + 1, tag + offset as u32);
        out.push(next);
        prev = next;
    }
    out
}

/// An initialized core with a stored trunk of `count` headers above the
/// initial checkpoint.
fn store_with_trunk(count: usize) -> (Core, BitcoinHeader, Vec<BitcoinHeader>) {
    let checkpoint = initial_checkpoint();
    let core = mainnet_core(&[(CHECKPOINT_HEIGHT, checkpoint)]);
    let trunk = contiguous(checkpoint, count, 0);
    assert_eq!(expect_accepted(&core, &trunk, None), count);
    (core, checkpoint, trunk)
}

/// BTC-04: a refused submission changes nothing, and a failed fork leaves no
/// fork.
#[test]
fn btc_04_atomicity() {
    let (core, _, trunk) = store_with_trunk(5);
    let before = core.state().expect("state");
    let stored = || {
        core.stored_headers()
            .expect("read")
            .map(|row| row.expect("read"))
            .collect::<Vec<_>>()
    };
    let stored_before = stored();

    // Scenario: Fork then failure
    // A new fork from a non-tip parent, then a broken link.
    let first = mine(trunk[1].block_hash(), trunk[1].time + 1, 10);
    let rogue = mine(trunk[3].block_hash(), trunk[3].time + 1, 11);
    let err = expect_err(&core, &[first, rogue], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 4
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a failed fork changed the tree"
    );
    assert_eq!(stored(), stored_before, "a failed fork stored a header");

    // Scenario: Refused batch
    // A refused batch on the best fork.
    let bad = mine_bad(trunk[4].block_hash(), trunk[4].time + 1, EASY_BITS);
    let err = expect_err(&core, &[bad], None);
    assert!(matches!(err, Error::BadPow { .. }));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused batch changed the tree"
    );
    assert_eq!(stored(), stored_before, "a refused batch stored a header");
}

/// BTC-05: the store skips the stored prefix, and a no-op changes nothing.
#[test]
fn btc_05_idempotency() {
    let (core, _, trunk) = store_with_trunk(6);

    // Scenario: Repeated prefix
    // A repeated prefix plus one new header.
    let next = mine(trunk[5].block_hash(), trunk[5].time + 1, 20);
    let mut batch = trunk[3..].to_vec();
    batch.push(next);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    assert!(
        core.stored_headers()
            .expect("read")
            .map(|row| row.expect("read").hash)
            .any(|hash| hash == next.block_hash()),
        "the new header is not stored"
    );

    // Scenario: All stored
    // The whole trunk is stored: a no-op.
    let before = core.state().expect("state");
    assert_eq!(expect_accepted(&core, &trunk, None), 0);
    assert_eq!(
        core.state().expect("state"),
        before,
        "an all-stored batch changed the store"
    );

    // Scenario: Empty
    // An empty batch is a no-op too.
    let before = core.state().expect("state");
    assert_eq!(expect_accepted(&core, &[], Some(NOW)), 0);
    assert_eq!(
        core.state().expect("state"),
        before,
        "an empty batch changed the store"
    );

    // Scenario: Prefix on a losing fork
    // A prefix on a losing fork extends that fork.
    let (core, _, trunk) = store_with_trunk(5);
    let branch = contiguous(trunk[1], 2, 30);
    assert_eq!(expect_accepted(&core, &branch, None), 2);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0), "the light branch became best");
    let branch_id = state
        .forks
        .iter()
        .find(|fork| fork.forkpoint == CHECKPOINT_HEIGHT + 3 && fork.parent == Some(0))
        .expect("the branch fork is listed")
        .id;

    let new = mine(branch[1].block_hash(), branch[1].time + 1, 40);
    let mut batch = branch.clone();
    batch.push(new);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0), "the tying branch became best");
    let branch_tip = state
        .forks
        .iter()
        .find(|fork| fork.id == branch_id)
        .expect("the branch fork is listed");
    assert_eq!(branch_tip.tip_height, CHECKPOINT_HEIGHT + 5);
    assert_eq!(branch_tip.tip_hash, new.block_hash().to_byte_array());
}

/// BTC-06: every new header names the header before it.
#[test]
fn btc_06_contiguity() {
    let (core, _, trunk) = store_with_trunk(8);
    let before = core.state().expect("state");

    // Scenario: Gap in the new run
    // A gap in the new run.
    let h1 = mine(trunk[7].block_hash(), trunk[7].time + 1, 50);
    let h3 = mine(trunk[6].block_hash(), trunk[6].time + 1, 51);
    let err = expect_err(&core, &[h1, h3], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 10
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a gap changed the store"
    );

    // Scenario: Prefix link
    // The first new header does not name the last skipped header.
    let rogue = mine(trunk[5].block_hash(), trunk[5].time + 1, 52);
    let mut batch = trunk[0..2].to_vec();
    batch.push(rogue);
    let err = expect_err(&core, &batch, None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 3
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a bad prefix link changed the store"
    );

    // Scenario: Stored header after a new header
    // A stored header after a new header is not skipped.
    let first = mine(trunk[2].block_hash(), trunk[2].time + 1, 53);
    let err = expect_err(&core, &[first, trunk[4]], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 5
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a stored header after a new header changed the store"
    );
}

// ── 4. Tree (BTC-07, BTC-08) ───────────────────────────────────────────────

/// BTC-07: the parent block, not the tip, chooses the fork.
#[test]
fn btc_07_forks() {
    let (core, _, trunk) = store_with_trunk(6);
    let root_tip = *trunk.last().expect("trunk");

    // Scenario: Extend the tip
    // Extend the tip: no fork is created.
    let next = mine(root_tip.block_hash(), root_tip.time + 1, 60);
    assert_eq!(expect_accepted(&core, &[next], None), 1);
    assert_eq!(core.state().expect("state").forks.len(), 1);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 7),
        "the tip did not extend"
    );

    // Scenario: Fork from a non-tip
    // Fork from a non-tip: a new fork at the parent's height plus one.
    let f1 = mine(trunk[3].block_hash(), trunk[3].time + 1, 61);
    assert_eq!(expect_accepted(&core, &[f1], None), 1);
    let (fork_a, height_a) = core
        .locate(&f1.block_hash())
        .expect("read")
        .expect("the first header is stored");
    assert_eq!(height_a, CHECKPOINT_HEIGHT + 5);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("the fork is listed");
    assert_eq!(a.forkpoint, CHECKPOINT_HEIGHT + 5);
    assert_eq!(a.parent, Some(0));
    assert_eq!(a.tip_height, CHECKPOINT_HEIGHT + 5);

    // Scenario: Siblings
    // Siblings: the same parent, different first headers.
    let b1 = mine(trunk[3].block_hash(), trunk[3].time + 2, 62);
    assert_eq!(expect_accepted(&core, &[b1], None), 1);
    let (fork_b, height_b) = core
        .locate(&b1.block_hash())
        .expect("read")
        .expect("the sibling header is stored");
    assert_eq!(height_b, CHECKPOINT_HEIGHT + 5);
    assert_ne!(fork_a, fork_b);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("fork A is listed");
    let b = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_b)
        .expect("fork B is listed");
    assert_eq!(a.forkpoint, b.forkpoint);
    assert_ne!(a.tip_hash, b.tip_hash);

    // Scenario: Contiguous fork
    // A second submission at a fork tip: the fork fills contiguous heights.
    let f2 = mine(f1.block_hash(), f1.time + 1, 63);
    assert_eq!(expect_accepted(&core, &[f2], None), 1);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("fork A is listed");
    assert_eq!(a.tip_height, CHECKPOINT_HEIGHT + 6);
    let heights: Vec<u64> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .filter(|row| row.fork == fork_a)
        .map(|row| row.height)
        .collect();
    assert_eq!(heights, vec![CHECKPOINT_HEIGHT + 5, CHECKPOINT_HEIGHT + 6]);

    // Scenario: Fork of a fork
    // Fork of a fork: the parent is the fork that stores the parent block.
    // Scenario: Distinct first hash
    // Starting the batch with fork A's first header (`f1`) skips `f1` and
    // creates the new fork at `CHECKPOINT_HEIGHT + 6` with first header `c`,
    // so no two forks share a first hash.
    let c = mine(f1.block_hash(), f1.time + 2, 64);
    assert_eq!(expect_accepted(&core, &[f1, c], None), 1);
    let (fork_c, height_c) = core
        .locate(&c.block_hash())
        .expect("read")
        .expect("the fork-of-a-fork header is stored");
    assert_eq!(height_c, CHECKPOINT_HEIGHT + 6);
    let state = core.state().expect("state");
    let c_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_c)
        .expect("the fork of a fork is listed");
    assert_eq!(c_meta.parent, Some(fork_a));
    assert_eq!(c_meta.forkpoint, CHECKPOINT_HEIGHT + 6);

    // Scenario: Below the best tip
    // Below the best tip: the run attaches to the fork that stores the parent.
    let below = mine(trunk[2].block_hash(), trunk[2].time + 1, 65);
    let mut batch = vec![trunk[2]];
    batch.push(below);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    let (fork_d, height_d) = core
        .locate(&below.block_hash())
        .expect("read")
        .expect("the below-tip header is stored");
    assert_eq!(height_d, CHECKPOINT_HEIGHT + 4);
    let state = core.state().expect("state");
    let d = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_d)
        .expect("the below-tip fork is listed");
    assert_eq!(d.parent, Some(0));
    assert_eq!(d.forkpoint, CHECKPOINT_HEIGHT + 4);

    // Every fork in the store has a distinct first header hash.
    let stored_rows: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    let first_hashes: std::collections::HashSet<BlockHash> = state
        .forks
        .iter()
        .map(|fork| {
            stored_rows
                .iter()
                .find(|row| row.fork == fork.id && row.height == fork.forkpoint)
                .expect("every fork stores its first header")
                .hash
        })
        .collect();
    assert_eq!(
        first_hashes.len(),
        state.forks.len(),
        "two forks shared a first hash"
    );

    // Scenario: Below the best tip
    // With fork A best, a run from a block below its forkpoint attaches to the
    // root fork, and a run at the root fork's own tip extends it without
    // creating a fork.
    let extend = contiguous(f2, 10, 66);
    assert_eq!(expect_accepted(&core, &extend, None), 10);
    let state = core.state().expect("state");
    assert_eq!(
        state.best_fork,
        Some(fork_a),
        "fork A must be best before the below-tip runs"
    );
    let below_non_root = mine(trunk[2].block_hash(), trunk[2].time + 3, 67);
    assert_eq!(expect_accepted(&core, &[below_non_root], None), 1);
    let (fork_e, height_e) = core
        .locate(&below_non_root.block_hash())
        .expect("read")
        .expect("the below-tip header is stored");
    assert_eq!(height_e, CHECKPOINT_HEIGHT + 4);
    let state = core.state().expect("state");
    let e = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_e)
        .expect("the below-tip fork is listed");
    assert_eq!(e.parent, Some(0));
    assert_eq!(e.forkpoint, CHECKPOINT_HEIGHT + 4);
    let forks_before = state.forks.len();
    let root_next = mine(next.block_hash(), next.time + 1, 68);
    assert_eq!(expect_accepted(&core, &[root_next], None), 1);
    let state = core.state().expect("state");
    assert_eq!(
        state.forks.len(),
        forks_before,
        "extending a tip created a fork"
    );
    assert_eq!(
        state.best_fork,
        Some(fork_a),
        "the heavier fork must stay best"
    );
}

/// BTC-08: the store keeps every header and every fork, and the tip work is
/// the parent work plus the run's work.
#[test]
fn btc_08_stored_set() {
    let (core, _, trunk) = store_with_trunk(6);

    // Scenario: Losing fork
    // A losing fork keeps its headers and its metadata.
    let branch = contiguous(trunk[3], 2, 70);
    assert_eq!(expect_accepted(&core, &branch, None), 2);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0));
    let branch_id = core
        .locate(&branch[0].block_hash())
        .expect("read")
        .expect("the branch is stored")
        .0;
    let branch_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == branch_id)
        .expect("the branch fork is listed");
    assert_eq!(branch_meta.forkpoint, CHECKPOINT_HEIGHT + 5);
    assert_eq!(branch_meta.tip_height, CHECKPOINT_HEIGHT + 6);
    assert_eq!(
        branch_meta.tip_hash,
        branch[1].block_hash().to_byte_array(),
        "the losing fork tip hash is wrong"
    );
    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    for header in &branch {
        assert!(
            stored
                .iter()
                .any(|row| row.fork == branch_id && row.hash == header.block_hash()),
            "a losing fork's header is missing"
        );
    }

    // Scenario: No removal
    // A heavier fork becomes best; the old best fork's headers stay stored.
    let heavy = contiguous(trunk[0], 7, 80);
    assert_eq!(expect_accepted(&core, &heavy, None), 7);
    let state = core.state().expect("state");
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(state.best_fork, Some(heavy_id));
    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    for height in 1..=6u64 {
        assert!(
            stored
                .iter()
                .any(|row| row.fork == 0 && row.height == CHECKPOINT_HEIGHT + height),
            "the old best fork lost a header"
        );
    }

    // Scenario: Cumulative work
    // Cumulative work: the tip work is the parent work plus the run's work.
    let (core, _, trunk) = store_with_trunk(6);
    let run = contiguous(trunk[5], 3, 90);
    assert_eq!(expect_accepted(&core, &run, None), 3);
    let parent_work = core
        .chainwork_at(CHECKPOINT_HEIGHT + 6)
        .expect("read")
        .expect("the parent has work");
    let tip_work = core
        .chainwork_at(CHECKPOINT_HEIGHT + 9)
        .expect("read")
        .expect("the tip has work");
    let run_work = run
        .iter()
        .map(header_work)
        .fold(Work::from_be_bytes([0; 32]), |acc, work| acc + work);
    assert_eq!(tip_work - parent_work, run_work);
    let root = core
        .state()
        .expect("state")
        .forks
        .into_iter()
        .find(|fork| fork.id == 0)
        .expect("the root fork is listed");
    assert_eq!(root.tip_work, tip_work.to_be_bytes());
}

// ── 5. Best fork and outcome (BTC-09, BTC-10) ──────────────────────────────

/// Submit `headers` and return the outcome, or panic.
fn submitted(core: &Core, headers: &[BitcoinHeader], now: Option<u64>) -> SubmitBitcoinOutcome {
    match submit(core, headers, now) {
        Outcome::BitcoinSubmitted(out) => out,
        other => panic!("expected a submitted outcome, got {other:?}"),
    }
}

/// BTC-09: strict work decides, ties keep the incumbent, and the root fork can
/// win back.
#[test]
fn btc_09_best_fork() {
    let (core, initial, trunk) = store_with_trunk(4);

    // Scenario: Lighter stays
    // Lighter stays.
    let lighter = contiguous(trunk[1], 1, 100);
    assert_eq!(expect_accepted(&core, &lighter, None), 1);
    assert_eq!(core.state().expect("state").best_fork, Some(0));

    // Scenario: Equal keeps
    // Equal keeps.
    let equal = contiguous(trunk[2], 1, 101);
    assert_eq!(expect_accepted(&core, &equal, None), 1);
    assert_eq!(core.state().expect("state").best_fork, Some(0));

    // Scenario: Heavier wins
    // Heavier wins.
    let heavy = contiguous(trunk[0], 5, 102);
    assert_eq!(expect_accepted(&core, &heavy, None), 5);
    let state = core.state().expect("state");
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(state.best_fork, Some(heavy_id));
    let heavy_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == heavy_id)
        .expect("the heavy fork is listed");
    assert_eq!(heavy_meta.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: Equal keeps
    // Extend the root fork to exactly the heavy fork's cumulative work: the
    // tie keeps the non-root incumbent.
    let tie = contiguous(trunk[3], 2, 105);
    assert_eq!(expect_accepted(&core, &tie, None), 2);
    assert_eq!(
        core.state().expect("state").best_fork,
        Some(heavy_id),
        "equal work must keep the incumbent, not the root fork"
    );

    // Scenario: Canonical
    // Canonical: the best fork's chain from the checkpoint height is canonical.
    let chain = canonical_chain(&core);
    assert_eq!(chain.len() as u64, 7);
    assert_eq!(chain[0].block_hash(), initial.block_hash());
    assert_eq!(chain[6].block_hash(), heavy[4].block_hash());
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 6)
    );

    // Scenario: Later win
    // Later win: the stored, lighter fork becomes strictly heavier.
    let lighter_id = core
        .locate(&lighter[0].block_hash())
        .expect("read")
        .expect("the lighter fork is stored")
        .0;
    let mut later = lighter.clone();
    later.extend(contiguous(lighter[0], 4, 103));
    assert_eq!(expect_accepted(&core, &later, None), 4);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(lighter_id));
    let lighter_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == lighter_id)
        .expect("the lighter fork is listed");
    assert_eq!(lighter_meta.tip_height, CHECKPOINT_HEIGHT + 7);

    // Scenario: Root wins back
    // Root wins back from its tied tip, so it is strictly heavier than the
    // lighter fork.
    let more = contiguous(tie[1], 5, 104);
    assert_eq!(expect_accepted(&core, &more, None), 5);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0));
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 11)
    );

    // Scenario: Shorter but heavier fork wins
    // On testnet3, a 2-block normal-difficulty fork (per-block work 16, total
    // branch work 32) outweighs a 3-block minimum-difficulty trunk (per-block
    // work 2, total branch work 6) and becomes best despite a lower tip height.
    const NORMAL_BITS: u32 = 0x200f_ffff;
    let tnet_genesis = mine_with_bits(BlockHash::all_zeros(), CHECKPOINT_TIME, 0, NORMAL_BITS);
    let tnet_core = synthetic_mainnet_core(testnet_params(), &[(0, tnet_genesis)]);

    let min1 = mine_with_bits(
        tnet_genesis.block_hash(),
        CHECKPOINT_TIME + 1_201,
        1,
        EASY_BITS,
    );
    let min2 = mine_with_bits(min1.block_hash(), min1.time + 1_201, 2, EASY_BITS);
    let min3 = mine_with_bits(min2.block_hash(), min2.time + 1_201, 3, EASY_BITS);
    assert_eq!(expect_accepted(&tnet_core, &[min1, min2, min3], None), 3);
    assert_eq!(tnet_core.state().expect("state").best_fork, Some(0));
    assert_eq!(tnet_core.tip_height().expect("read"), Some(3));

    let norm1 = mine_with_bits(
        tnet_genesis.block_hash(),
        CHECKPOINT_TIME + 600,
        10,
        NORMAL_BITS,
    );
    let norm2 = mine_with_bits(norm1.block_hash(), norm1.time + 600, 11, NORMAL_BITS);
    assert_eq!(expect_accepted(&tnet_core, &[norm1, norm2], None), 2);
    let (shorter_fork_id, _) = tnet_core
        .locate(&norm1.block_hash())
        .expect("read")
        .expect("the shorter heavier fork is stored");
    assert_eq!(
        tnet_core.state().expect("state").best_fork,
        Some(shorter_fork_id),
        "a shorter fork with more cumulative work must become best"
    );
    assert_eq!(
        tnet_core.tip_height().expect("read"),
        Some(2),
        "canonical tip height must follow the shorter heavier fork"
    );
}

/// BTC-09: the canonical chain resolves through two ancestor forks.
///
/// The best fork's rows start at its own forkpoint. Below it, the chain comes
/// from its parent fork, and below that from the root fork. This is the walk
/// that `header_at` performs through `ForkMeta::parent`.
#[test]
fn btc_09_two_ancestor_forks() {
    let checkpoint = initial_checkpoint();
    let core = mainnet_core(&[(CHECKPOINT_HEIGHT, checkpoint)]);

    let root = contiguous(checkpoint, 5, 0);
    assert_eq!(expect_accepted(&core, &root, None), 5);

    // Fork A from root[1] (+2): headers at +3..+7, heavier than the root.
    let a = contiguous(root[1], 5, 300);
    assert_eq!(expect_accepted(&core, &a, None), 5);
    let a_id = core
        .locate(&a[0].block_hash())
        .expect("read")
        .expect("stored")
        .0;
    assert_eq!(core.state().expect("state").best_fork, Some(a_id));

    // Fork B from A[1] (+4): headers at +5..+10, heavier than A.
    let b = contiguous(a[1], 6, 400);
    assert_eq!(expect_accepted(&core, &b, None), 6);
    let b_id = core
        .locate(&b[0].block_hash())
        .expect("read")
        .expect("stored")
        .0;
    assert_eq!(core.state().expect("state").best_fork, Some(b_id));

    // Scenario: Two ancestor forks
    // The canonical chain walks B, then A, then the root.
    let expected: Vec<BitcoinHeader> = std::iter::once(checkpoint)
        .chain(root[..2].iter().copied())
        .chain(a[..2].iter().copied())
        .chain(b.iter().copied())
        .collect();
    assert_eq!(canonical_chain(&core), expected);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 10)
    );
    assert_eq!(
        core.header_at(CHECKPOINT_HEIGHT + 5)
            .expect("read")
            .expect("the canonical header"),
        b[0]
    );
}

/// BTC-10: the four chain outcome fields.
#[test]
fn btc_10_outcome() {
    let (core, _, trunk) = store_with_trunk(4);

    // Scenario: Extend
    // Extend: same best fork, new tip.
    let next = mine(trunk[3].block_hash(), trunk[3].time + 1, 110);
    let out = submitted(&core, &[next], None);
    assert_eq!(out.accepted, 1);
    assert_eq!(out.prev_best_fork, Some(0));
    assert_eq!(out.best_fork, Some(0));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 5);

    // Scenario: Switch
    // Switch: previous best, new best, the new fork's tip.
    let heavy = contiguous(trunk[0], 5, 111);
    let out = submitted(&core, &heavy, None);
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(out.accepted, 5);
    assert_eq!(out.prev_best_fork, Some(0));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: No-op
    // No-op: zero accepted, the same best fork, the current canonical tip.
    let out = submitted(&core, &trunk, None);
    assert_eq!(out.accepted, 0);
    assert_eq!(out.prev_best_fork, Some(heavy_id));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: Losing fork
    // Losing fork: the accepted count, the same best fork, the canonical tip.
    let light = mine(trunk[3].block_hash(), trunk[3].time + 1, 112);
    let out = submitted(&core, &[light], None);
    assert_eq!(out.accepted, 1);
    assert_eq!(out.prev_best_fork, Some(heavy_id));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);
}

/// The failure seeds for the chain machine.
///
/// `proptest` cannot derive the path here. It looks for `lib.rs` next to the
/// test source, and `specs/` is outside `src/`. The default then writes into
/// the test folder. This constant keeps the seeds in `proptest-regressions/`.
const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/bitcoin_header_chain.txt"
);

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(64),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(REGRESSION_FILE))),
        .. ProptestConfig::default()
    })]

    /// BTC-02–BTC-07, HDR-01–HDR-03, HDR-07: acceptance, storage and fork
    /// choice on the delivery universe.
    #[test]
    fn bitcoin_header_chain_matches_the_spec(sequential 1..32 => HeaderMachine);
}

/// BTC-11: a higher entry prunes the forks and initial-chain rows below it.
#[test]
fn btc_11_prune_to_the_floor() {
    let path =
        std::env::temp_dir().join(format!("rsk-core-btc-11-{}-prune.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let open = |entries: &[(u64, BitcoinHeader)]| {
        let mut params = mainnet_params();
        params.no_pow_retargeting = true;
        Core::new(
            Config::open(&path, Network::Bitcoin)
                .with_params(params)
                .with_checkpoints(entries),
        )
        .expect("open")
    };

    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let core = open(&[(CHECKPOINT_HEIGHT, first)]);

    // Sync the initial chain past the next period start, plus three headers.
    let mut run = Vec::new();
    let mut prev = first;
    for i in 1..=DIFFICULTY_PERIOD as u32 + 3 {
        let next = mine(prev.block_hash(), CHECKPOINT_TIME + i, 0);
        run.push(next);
        prev = next;
    }
    // A lighter fork from the first entry. Its tip is below the new entry.
    let mut fork = Vec::new();
    let mut prev = first;
    for i in 1..=3u32 {
        let next = mine(prev.block_hash(), CHECKPOINT_TIME + 10_000 + i, 900);
        fork.push(next);
        prev = next;
    }
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(expect_accepted(&core, &fork, None), fork.len());
    // A synced boundary never extends the trusted set.
    assert_eq!(
        core.state().expect("state").checkpoint_floor,
        Some(CHECKPOINT_HEIGHT)
    );
    let entry = run[(DIFFICULTY_PERIOD - 1) as usize];
    let tip = *run.last().expect("tip");
    drop(core);

    // Scenario: Higher checkpoint
    // Scenario: Matching header pruned
    // Scenario: Tip stays
    let core = open(&[(CHECKPOINT_HEIGHT, first), (high, entry)]);
    let state = core.state().expect("state");

    assert_eq!(state.checkpoint_floor, Some(high));
    assert_eq!(core.tip_height().expect("read"), Some(high + 3));
    assert_eq!(state.forks.len(), 1, "the lighter fork is pruned");
    assert_eq!(state.forks[0].id, 0);
    assert_eq!(state.best_fork, Some(0));

    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("row"))
        .collect();
    // The two entries and the three canonical headers above the new entry.
    assert_eq!(stored.len(), 5);
    assert!(
        stored
            .iter()
            .all(|row| row.height == CHECKPOINT_HEIGHT || row.height == high || row.height > high),
        "an initial-chain header below the entry survived"
    );
    assert!(
        core.header_at(CHECKPOINT_HEIGHT + 1)
            .expect("read")
            .is_none(),
        "the matching header below the entry is pruned"
    );
    assert_eq!(
        core.header_at(high + 3)
            .expect("read")
            .map(|h| h.block_hash()),
        Some(tip.block_hash())
    );
    drop(core);
    let _ = std::fs::remove_file(&path);
}

/// The open prunes a legacy runtime-ladder entry even when the configuration
/// does not add a higher one.
#[test]
fn btc_11_legacy_ladder_is_pruned() {
    let path = std::env::temp_dir().join(format!(
        "rsk-core-btc-11-{}-legacy.redb",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let open = |entries: &[(u64, BitcoinHeader)]| {
        let mut params = mainnet_params();
        params.no_pow_retargeting = true;
        Core::new(
            Config::open(&path, Network::Bitcoin)
                .with_params(params)
                .with_checkpoints(entries),
        )
        .expect("open")
    };

    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let core = open(&[(CHECKPOINT_HEIGHT, first)]);
    let mut run = Vec::new();
    let mut prev = first;
    for i in 1..=DIFFICULTY_PERIOD as u32 + 3 {
        let next = mine(prev.block_hash(), CHECKPOINT_TIME + i, 0);
        run.push(next);
        prev = next;
    }
    let mut fork = Vec::new();
    let mut prev = first;
    for i in 1..=3u32 {
        let next = mine(prev.block_hash(), CHECKPOINT_TIME + 10_000 + i, 900);
        fork.push(next);
        prev = next;
    }
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(expect_accepted(&core, &fork, None), fork.len());
    let entry = run[(DIFFICULTY_PERIOD - 1) as usize];

    // Simulate the old runtime ladder: insert the boundary as a trusted row
    // without a higher configured entry.
    {
        let txn = core.store.write().expect("write");
        txn.put_checkpoint_rows(&[(high, entry)]).expect("insert");
        txn.commit().expect("commit");
    }
    drop(core);

    let core = open(&[(CHECKPOINT_HEIGHT, first)]);
    let state = core.state().expect("state");
    assert_eq!(state.checkpoint_floor, Some(high), "the stored floor wins");
    assert_eq!(
        state.forks.len(),
        1,
        "the fork below the stored floor is pruned"
    );
    assert_eq!(core.tip_height().expect("read"), Some(high + 3));
    drop(core);
    let _ = std::fs::remove_file(&path);
}
