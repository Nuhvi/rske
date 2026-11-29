//! Remaining executable specifications for the legacy `specs/bitcoin-headers.md`.
//!
//! The chain delivery machine moved to `bitcoin_header_chain.rs` with the
//! `bitcoin-header-chain` capability, and the finality mark moved to
//! `rootstock_ibd_readiness.rs`. This file keeps the clauses that do not have an
//! OpenSpec capability yet:
//!
//! - `difficulty_matches_the_spec` checks HDR-04 with the mainnet expected-bits
//!   rule.
//! - `future_time_matches_the_spec` checks HDR-08 against the caller clock.
//!
//! The rule scenarios live in `bitcoin_header_validation.rs`; the chain
//! scenarios live in `bitcoin_header_chain.rs`.
//!
//! The synthetic chain starts at a recent mainnet height and relaxes the
//! proof-of-work limit, so it mines in no time.
//!
//! Run just this document's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::bitcoin_headers
//! PROPTEST_VERBOSE=1 cargo test -p rsk-core --lib specs::bitcoin_headers
//! ```

use std::collections::HashSet;

use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::support::{
    CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, NOW, canonical_chain, mainnet_core, mine,
    mine_with_bits,
};
use crate::{Action, Core, Error, Outcome, RskState};

// ── 3. Expected difficulty: a network that enforces the retarget ────────────

#[derive(Clone, Debug)]
struct DifficultyUniverse {
    genesis: BitcoinHeader,
    good: BitcoinHeader,
    wrong: BitcoinHeader,
}

fn difficulty_universe() -> DifficultyUniverse {
    let genesis = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let good = mine(genesis.block_hash(), CHECKPOINT_TIME + 1, 0);
    // A valid header at a slightly different target. HDR-04 rejects it for the
    // bits, before HDR-02 or PoW.
    let wrong = mine_with_bits(genesis.block_hash(), CHECKPOINT_TIME + 1, 1, EASY_BITS - 1);
    DifficultyUniverse {
        genesis,
        good,
        wrong,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DifficultyPrediction {
    Noop,
    Connected,
    BadDifficulty,
}

#[derive(Clone, Debug)]
struct DifficultyModel {
    universe: DifficultyUniverse,
    stored: HashSet<BlockHash>,
    last: DifficultyPrediction,
}

#[derive(Clone, Debug)]
enum DifficultyTransition {
    Good,
    Wrong,
}

struct DifficultyMachine;

impl ReferenceStateMachine for DifficultyMachine {
    type State = DifficultyModel;
    type Transition = DifficultyTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let universe = difficulty_universe();
        let mut stored = HashSet::new();
        stored.insert(universe.genesis.block_hash());
        Just(DifficultyModel {
            universe,
            stored,
            last: DifficultyPrediction::Noop,
        })
        .boxed()
    }

    fn transitions(_state: &Self::State) -> BoxedStrategy<Self::Transition> {
        prop_oneof![
            Just(DifficultyTransition::Good),
            Just(DifficultyTransition::Wrong),
        ]
        .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            DifficultyTransition::Good => {
                if state.stored.contains(&state.universe.good.block_hash()) {
                    state.last = DifficultyPrediction::Noop;
                } else {
                    state.stored.insert(state.universe.good.block_hash());
                    state.last = DifficultyPrediction::Connected;
                }
            }
            DifficultyTransition::Wrong => {
                state.last = if state.stored.contains(&state.universe.wrong.block_hash()) {
                    DifficultyPrediction::Noop
                } else {
                    // HDR-04: mainnet enforces the retarget schedule. Off a period
                    // boundary, the child must carry the parent's bits.
                    DifficultyPrediction::BadDifficulty
                };
            }
        }
        state
    }
}

struct DifficultySut {
    core: Core,
}

impl StateMachineTest for DifficultyMachine {
    type SystemUnderTest = DifficultySut;
    type Reference = DifficultyMachine;

    fn init_test(model: &DifficultyModel) -> DifficultySut {
        // Mainnet enforces the expected-bits rule. Only the proof-of-work limit
        // is relaxed, so the test can mine without mainnet work.
        let core = mainnet_core(&[(CHECKPOINT_HEIGHT, model.universe.genesis)]);
        DifficultySut { core }
    }

    fn apply(
        sut: DifficultySut,
        model: &DifficultyModel,
        transition: DifficultyTransition,
    ) -> DifficultySut {
        let header = match transition {
            DifficultyTransition::Good => model.universe.good,
            DifficultyTransition::Wrong => model.universe.wrong,
        };
        let before = sut.core.state().expect("state");
        let outcome = sut.core.apply(Action::SubmitBitcoinHeaders {
            headers: std::slice::from_ref(&header),
            now: None,
        });
        let after = sut.core.state().expect("state");

        match (&model.last, &outcome) {
            (DifficultyPrediction::Noop, Ok(Outcome::BitcoinSubmitted(result))) => {
                assert_eq!(result.accepted, 0, "model expected a no-op");
                assert_eq!(before, after, "a no-op changed the store");
            }
            (DifficultyPrediction::Connected, Ok(Outcome::BitcoinSubmitted(result))) => {
                assert_eq!(result.accepted, 1);
                assert_eq!(after.best_fork, Some(0));
            }
            (
                DifficultyPrediction::BadDifficulty,
                Err(Error::BadDifficulty {
                    height,
                    expected,
                    got,
                }),
            ) => {
                assert_eq!(*height, CHECKPOINT_HEIGHT + 1);
                assert_eq!(*expected, EASY_BITS);
                assert_eq!(*got, EASY_BITS - 1);
                assert_eq!(before, after, "a bad header changed the store");
            }
            (expected, other) => panic!("model expected {expected:?}, core returned {other:?}"),
        }
        sut
    }

    fn check_invariants(sut: &DifficultySut, model: &DifficultyModel) {
        let state = sut.core.state().expect("state");
        let stored: HashSet<BlockHash> = sut
            .core
            .stored_headers()
            .expect("read")
            .map(|header| header.expect("read").hash)
            .collect();
        assert_eq!(stored, model.stored, "the stored header set diverged");
        assert_eq!(state.best_fork, Some(0));
        assert_eq!(
            state.finalized.map(|mark| mark.height),
            Some(CHECKPOINT_HEIGHT)
        );

        let chain = canonical_chain(&sut.core);
        assert_eq!(chain[0].block_hash(), model.universe.genesis.block_hash());
        for pair in chain.windows(2) {
            assert_eq!(pair[1].prev_blockhash, pair[0].block_hash());
        }
        assert_eq!(state.rootstock, RskState::default());
    }
}

// ── 4. Future time: a header beyond the caller clock ────────────────────────

#[derive(Clone, Debug)]
pub(super) struct FutureUniverse {
    pub(super) genesis: BitcoinHeader,
    good: BitcoinHeader,
    future: BitcoinHeader,
}

pub(super) fn future_universe() -> FutureUniverse {
    let genesis = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let good = mine(genesis.block_hash(), CHECKPOINT_TIME + 1, 0);
    // One second beyond the two-hour window in `submit_bitcoin_headers`.
    let future = mine(
        genesis.block_hash(),
        (NOW + crate::btc::validation::MAX_FUTURE_BLOCK_TIME + 1) as u32,
        1,
    );
    FutureUniverse {
        genesis,
        good,
        future,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FuturePrediction {
    Noop,
    Connected,
    TimestampTooNew,
}

#[derive(Clone, Debug)]
struct FutureModel {
    universe: FutureUniverse,
    stored: HashSet<BlockHash>,
    last: FuturePrediction,
}

#[derive(Clone, Debug)]
enum FutureTransition {
    Good,
    Future,
}

struct FutureMachine;

impl ReferenceStateMachine for FutureMachine {
    type State = FutureModel;
    type Transition = FutureTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let universe = future_universe();
        let mut stored = HashSet::new();
        stored.insert(universe.genesis.block_hash());
        Just(FutureModel {
            universe,
            stored,
            last: FuturePrediction::Noop,
        })
        .boxed()
    }

    fn transitions(_state: &Self::State) -> BoxedStrategy<Self::Transition> {
        prop_oneof![Just(FutureTransition::Good), Just(FutureTransition::Future),].boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            FutureTransition::Good => {
                if state.stored.contains(&state.universe.good.block_hash()) {
                    state.last = FuturePrediction::Noop;
                } else {
                    state.stored.insert(state.universe.good.block_hash());
                    state.last = FuturePrediction::Connected;
                }
            }
            FutureTransition::Future => {
                state.last = if state.stored.contains(&state.universe.future.block_hash()) {
                    FuturePrediction::Noop
                } else {
                    // HDR-08: the timestamp is more than two hours after `now`.
                    FuturePrediction::TimestampTooNew
                };
            }
        }
        state
    }
}

struct FutureSut {
    core: Core,
}

impl StateMachineTest for FutureMachine {
    type SystemUnderTest = FutureSut;
    type Reference = FutureMachine;

    fn init_test(model: &FutureModel) -> FutureSut {
        let core = mainnet_core(&[(CHECKPOINT_HEIGHT, model.universe.genesis)]);
        FutureSut { core }
    }

    fn apply(sut: FutureSut, model: &FutureModel, transition: FutureTransition) -> FutureSut {
        let header = match transition {
            FutureTransition::Good => model.universe.good,
            FutureTransition::Future => model.universe.future,
        };
        let before = sut.core.state().expect("state");
        let outcome = sut.core.apply(Action::SubmitBitcoinHeaders {
            headers: std::slice::from_ref(&header),
            now: Some(NOW),
        });
        let after = sut.core.state().expect("state");

        match (&model.last, &outcome) {
            (FuturePrediction::Noop, Ok(Outcome::BitcoinSubmitted(result))) => {
                assert_eq!(result.accepted, 0, "model expected a no-op");
                assert_eq!(before, after, "a no-op changed the store");
            }
            (FuturePrediction::Connected, Ok(Outcome::BitcoinSubmitted(result))) => {
                assert_eq!(result.accepted, 1);
                assert_eq!(after.best_fork, Some(0));
            }
            (
                FuturePrediction::TimestampTooNew,
                Err(Error::TimestampTooNew {
                    height,
                    now,
                    got,
                    max_ahead,
                }),
            ) => {
                assert_eq!(*height, CHECKPOINT_HEIGHT + 1);
                assert_eq!(*now, NOW);
                assert_eq!(*got, header.time);
                assert_eq!(*max_ahead, crate::btc::validation::MAX_FUTURE_BLOCK_TIME);
                assert_eq!(before, after, "a future header changed the store");
            }
            (expected, other) => panic!("model expected {expected:?}, core returned {other:?}"),
        }
        sut
    }

    fn check_invariants(sut: &FutureSut, model: &FutureModel) {
        let state = sut.core.state().expect("state");
        let stored: HashSet<BlockHash> = sut
            .core
            .stored_headers()
            .expect("read")
            .map(|header| header.expect("read").hash)
            .collect();
        assert_eq!(stored, model.stored, "the stored header set diverged");
        assert_eq!(state.best_fork, Some(0));
        assert_eq!(
            state.finalized.map(|mark| mark.height),
            Some(CHECKPOINT_HEIGHT)
        );

        let chain = canonical_chain(&sut.core);
        assert_eq!(chain[0].block_hash(), model.universe.genesis.block_hash());
        for pair in chain.windows(2) {
            assert_eq!(pair[1].prev_blockhash, pair[0].block_hash());
        }
        assert_eq!(state.rootstock, RskState::default());
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        .. ProptestConfig::default()
    })]

    /// HDR-04: on mainnet a child must carry the parent's expected bits.
    #[test]
    fn difficulty_matches_the_spec(sequential 1..8 => DifficultyMachine);
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        .. ProptestConfig::default()
    })]

    /// HDR-08: a header more than two hours ahead of `now` is rejected.
    #[test]
    fn future_time_matches_the_spec(sequential 1..8 => FutureMachine);
}
