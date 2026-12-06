//! The system-under-test harness for the Bitcoin phase,
//! exact outcome checks and invariants.

use alloy_primitives::U256;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest};

use super::super::support::{
    BAR_SCALE, CHECKPOINT_HEIGHT, CHECKPOINT_TIME, History, canonical_chain, core_from_history,
    mine, stored_work, work,
};
use super::actions::{RskeAction, extend_best_tip, transition_strategy};
use super::history::history_strategy;
use super::machine::RskeMachine;
use super::model::{BitcoinChainModel, BitcoinPrediction, Case, Prediction};
use crate::{Action, Core, CoreState, Error, Outcome, RskState, StoredHeader};

/// The SUT plus the best-chain work at the start of the current action.
///
/// `StateMachineTest::apply` runs before `check_invariants`, so this must be
/// captured before the store changes. Refreshing it after the action makes I11
/// compare the chainwork to itself.
pub(super) struct BitcoinSut {
    pub(super) core: Core,
    pub(super) work_before_action: U256,
}

/// Run the store against the model for one generated history and each action in
/// its transition sequence.
///
/// `apply` checks the exact outcome and the no-op/refusal snapshot;
/// `check_invariants` then checks I1–I14.
impl StateMachineTest for RskeMachine {
    type SystemUnderTest = BitcoinSut;
    type Reference = RskeMachine;

    fn init_test(case: &Case) -> BitcoinSut {
        let core = core_from_history(case.config.clone(), &case.history).expect("seeded core");
        let work_before_action = work(&core);
        BitcoinSut {
            core,
            work_before_action,
        }
    }

    fn apply(mut sut: BitcoinSut, case: &Case, transition: RskeAction) -> BitcoinSut {
        // Capture before the store changes: I11 compares the post-action work
        // with this value. Do not refresh it in an epilogue.
        sut.work_before_action = work(&sut.core);
        match transition {
            RskeAction::BtcSubmit(transition) => {
                return apply_submission(sut, case, transition.header, transition.now);
            }
            RskeAction::BtcTrustBestChain => {
                let outcome = sut.core.apply(Action::TrustBestChain);
                match &case.last {
                    Prediction::Trusted(expected) => match outcome {
                        Ok(Outcome::FinalBlockTrusted(got)) => {
                            assert_eq!(got, *expected, "the trusted advance diverged")
                        }
                        other => panic!("expected FinalBlockTrusted, got {other:?}"),
                    },
                    Prediction::Chain(_) => {
                        panic!("a trusted advance cannot expect a chain outcome")
                    }
                }
            }
        }
        sut
    }

    fn check_invariants(sut: &BitcoinSut, case: &Case) {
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
    sut: BitcoinSut,
    case: &Case,
    header: BitcoinHeader,
    now: Option<u64>,
) -> BitcoinSut {
    let before = snapshot(&sut.core);
    let outcome = sut.core.apply(Action::SubmitBitcoinHeaders {
        headers: std::slice::from_ref(&header),
        now,
    });
    let after = snapshot(&sut.core);
    let prediction = &case.last_submission;
    assert_outcome(prediction, &outcome, &before.state, &after.state);
    if !matches!(prediction, BitcoinPrediction::Connected { .. }) {
        assert_eq!(after, before, "a no-op or refusal changed the stored rows");
    }
    sut
}

/// Compare one outcome against the model prediction.
pub(super) fn assert_outcome(
    prediction: &BitcoinPrediction,
    outcome: &Result<Outcome, Error>,
    before: &CoreState,
    after: &CoreState,
) {
    match (prediction, outcome) {
        (
            BitcoinPrediction::Noop {
                best_fork,
                tip_height,
            },
            Ok(Outcome::BitcoinSubmitted(result)),
        ) => {
            assert_eq!(result.accepted, 0, "model expected a no-op");
            assert_eq!(
                after.best_fork,
                Some(*best_fork),
                "a no-op changed best_fork"
            );
            assert_eq!(
                result.tip_height, *tip_height,
                "a no-op changed the tip height"
            );
            assert_eq!(before, after, "a no-op changed the store");
        }
        (
            BitcoinPrediction::Connected {
                accepted,
                prev_best_fork,
                best_fork,
                tip_height,
            },
            Ok(Outcome::BitcoinSubmitted(result)),
        ) => {
            assert_eq!(result.accepted, *accepted, "accepted count diverged");
            assert_eq!(
                before.best_fork,
                Some(*prev_best_fork),
                "prev_best_fork diverged"
            );
            assert_eq!(
                after.best_fork,
                Some(*best_fork),
                "outcome best_fork diverged"
            );
            assert_eq!(
                result.tip_height, *tip_height,
                "outcome tip_height diverged"
            );
        }
        (BitcoinPrediction::UnknownAncestor, Err(Error::UnknownAncestor(_))) => {
            assert_eq!(before, after, "a rejected header changed the store");
        }
        (
            BitcoinPrediction::ForkBelowCheckpoint { fork, checkpoint },
            Err(Error::ForkBelowCheckpoint {
                fork: got_fork,
                checkpoint: got_checkpoint,
            }),
        ) => {
            assert_eq!(
                (*fork, *checkpoint),
                (*got_fork, *got_checkpoint),
                "the fork/checkpoint pair in the refusal diverged"
            );
            assert_eq!(before, after, "a rejected fork changed the store");
        }
        (
            BitcoinPrediction::ForkBelowFinalized { fork, finalized },
            Err(Error::ForkBelowFinalized {
                fork: got_fork,
                finalized: got_finalized,
            }),
        ) => {
            assert_eq!(
                (*fork, *finalized),
                (*got_fork, *got_finalized),
                "the fork/finalized pair in the refusal diverged"
            );
            assert_eq!(before, after, "a rejected fork changed the store");
        }
        (expected, other) => panic!("model expected {expected:?}, core returned {other:?}"),
    }
}

// ── I.6 Invariants ──────────────────────────────────────────────────────────

/// The fifteen invariants checked after every generated step.
///
/// I1  the latest checkpoint and network never move (BTC-00, BTC-02, BTC-03)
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
/// I13 `height_of` names a stored block as canonical exactly when it is on the
///     best chain (BTC-09); the RSK anchor rule reads this
/// I14 the final block is at or above the latest checkpoint (FIN-00, FIN-01)
/// I15 the store's own structural invariants pass: contiguous reachable rows,
///     exact hash locations, increasing work, and the latest checkpoint/final block on the best
///     chain (BTC-08, BTC-09)
/// I16 no fork reaches the final block height without containing the final
///     block; the advance prunes those forks (FIN-05)
///
/// The per-step outcome check (`assert_outcome`) is separate: it pins the exact
/// `Outcome` fields or error variant, and for a no-op or refusal it compares
/// full store snapshots before and after. I8, I11, I13, I14, I15 and I16 have
/// negative controls below; add one for every new invariant. An invariant that
/// cannot be made to fail is a tautology, not evidence.
pub(super) fn check_chain_invariants(sut: &BitcoinSut, model: &BitcoinChainModel) {
    let state = sut.core.state().expect("state");

    // I1, BTC-00/BTC-02/BTC-03: the configured latest and network never move.
    assert_eq!(
        state.latest_checkpoint,
        Some(model.latest_checkpoint),
        "the latest checkpoint moved"
    );
    assert_eq!(state.network, Some(model.network), "the network changed");

    // I14, FIN-00/FIN-01: the final block is the greater of the stored final block
    // and the highest trusted checkpoint at or below the tip.
    check_final_block_invariant(&state);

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

    // I16, FIN-05: a fork that reaches the final block must contain it. A
    // fork that excludes it may only survive as a canonical prefix entirely
    // below the block.
    for fork in model.forks.iter().flatten() {
        if fork.tip_height() >= model.final_height {
            assert!(
                model.contains(fork.id, model.final_height, model.final_hash),
                "a fork reaches the final block without containing it"
            );
        }
    }

    // I10, FIN-09: only the caller clock raises the stored final block.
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

    // I13, BTC-09: `height_of` is the canonicality read the RSK anchor rule
    // uses. A stale row on an ancestor fork is stored but not canonical.
    check_height_of_invariant(sut, model);

    // I15, BTC-08/BTC-09: the store's own structural invariants pass on
    // the same snapshot the model checks. This is the safety net for the fork
    // tree itself, not just for the public reads.
    sut.core
        .validate_chain_state()
        .expect("the store's structural invariants");
}

/// I13: every stored row's `height_of` result agrees with the model's best
/// chain. Split out so the negative control can corrupt the expected side
/// without tripping an earlier invariant.
fn check_height_of_invariant(sut: &BitcoinSut, model: &BitcoinChainModel) {
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            let hash = header.block_hash();
            let canonical = model.contains(model.best_fork, *height, hash);
            assert_eq!(
                sut.core.height_of(&hash).expect("read"),
                canonical.then_some(*height),
                "height_of diverged at fork {} height {height}",
                fork.id,
            );
        }
    }
}

/// I14: the final block is at or above the stored latest checkpoint.
///
/// Split out so the negative control can lower the SUT's final block without tripping
/// an earlier invariant. FIN-01 makes the final block the greater of the stored block
/// and the highest trusted checkpoint at or below the tip; a final block below the
/// latest would also mean the open skipped a trusted entry.
fn check_final_block_invariant(state: &CoreState) {
    let final_block = state
        .btc_final
        .expect("an initialized store has a final block");
    let latest = state
        .latest_checkpoint
        .expect("an initialized store has a latest checkpoint");
    assert!(
        final_block.height >= latest,
        "the final block is below the latest checkpoint"
    );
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
    let mut sut = <RskeMachine as StateMachineTest>::init_test(&case);

    // Move the final block first. The submission that follows must still use
    // the fresh submission prediction, not the trusted one.
    let trust = RskeAction::BtcTrustBestChain;
    case = <RskeMachine as ReferenceStateMachine>::apply(case, &trust);
    sut = <RskeMachine as StateMachineTest>::apply(sut, &case, trust);

    let action = RskeAction::BtcSubmit(
        transition_strategy(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <RskeMachine as ReferenceStateMachine>::apply(case, &action);
    let sut = <RskeMachine as StateMachineTest>::apply(sut, &case, action);
    <RskeMachine as StateMachineTest>::check_invariants(&sut, &case);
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
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    check_chain_invariants(&sut, &case.model);
}

/// I11 must reject work that falls below the pre-action observation.
#[test]
#[should_panic(expected = "chainwork regressed")]
fn i11_rejects_a_work_regression() {
    let case = sample_chain_case();
    let mut sut = <RskeMachine as StateMachineTest>::init_test(&case);
    sut.work_before_action = work(&sut.core) + U256::from(1u8);
    check_chain_invariants(&sut, &case.model);
}

/// I13 must reject a row the model marks canonical when the store does not.
///
/// The winning child is the store's best fork; the corrupted model calls the
/// base trunk best instead, so it expects a trunk row above the child's
/// forkpoint to be canonical. `height_of` correctly says it is not.
#[test]
#[should_panic(expected = "height_of diverged")]
fn i13_rejects_a_stale_row_marked_canonical() {
    let checkpoint = mine(BlockHash::from_byte_array([0u8; 32]), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut cur = checkpoint;
    for i in 0..10u32 {
        cur = mine(cur.block_hash(), cur.time + 1, 1 + i);
        trunk.push(cur);
    }
    let mut history = History::trunk(CHECKPOINT_HEIGHT, checkpoint, &trunk);
    let mut fork = Vec::new();
    let mut cur = trunk[4];
    for i in 0..6u32 {
        cur = mine(cur.block_hash(), cur.time + 1, 20 + i);
        fork.push(cur);
    }
    history.add_fork(0, CHECKPOINT_HEIGHT + 5, &fork);
    history.set_best_heaviest();

    let case = Case::chain(history);
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    let mut corrupted = case.model.clone();
    corrupted.best_fork = 0;
    check_height_of_invariant(&sut, &corrupted);
}

/// I14 must reject a final block left below the stored latest checkpoint.
///
/// The valid history has two checkpoints; the SUT's final block is then moved down to
/// the first one directly, as a legacy store or a broken open would leave it.
#[test]
#[should_panic(expected = "the final block is below the latest checkpoint")]
fn i14_rejects_a_mark_below_the_latest_checkpoint() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + crate::DIFFICULTY_PERIOD;
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 1);
    let case = Case::chain(History::new(vec![
        (CHECKPOINT_HEIGHT, first),
        (high, second),
    ]));
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    {
        let txn = sut.core.store.write().expect("write");
        txn.set_final_block(CHECKPOINT_HEIGHT, first.block_hash())
            .expect("lower the final block");
        txn.commit().expect("commit");
    }
    check_final_block_invariant(&sut.core.state().expect("state"));
}

/// I15 must reject a row whose cumulative work does not increase.
///
/// The extra root row carries the previous tip's work, so the row itself is
/// reachable and its tip metadata matches; only the full structural scan sees
/// the broken work ladder.
#[test]
#[should_panic(expected = "work does not increase")]
fn i15_rejects_a_non_increasing_row_work() {
    let case = sample_chain_case();
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    let (root_tip, root_hash) = sut
        .core
        .store
        .read()
        .expect("read")
        .fork_tip(0)
        .expect("read")
        .expect("root tip");
    let root_work = stored_work(&sut.core, 0, root_tip).expect("root work");
    let child = mine(root_hash, CHECKPOINT_TIME + 1_000, 7_000);
    {
        let txn = sut.core.store.write().expect("write");
        txn.put_headers(0, &[(root_tip + 1, &child, root_work)])
            .expect("row");
        txn.commit().expect("commit");
    }
    sut.core
        .validate_chain_state()
        .expect("a non-increasing row work must be refused");
}

/// I15 must reject a hole in a fork's own height range.
#[test]
#[should_panic(expected = "has a hole at height")]
fn i15_rejects_a_hole_in_a_fork() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut previous = first;
    for offset in 0..5u32 {
        previous = mine(previous.block_hash(), previous.time + 1, 200 + offset);
        trunk.push(previous);
    }
    let case = Case::chain(History::trunk(CHECKPOINT_HEIGHT, first, &trunk));
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    let (root_tip, root_hash) = sut
        .core
        .store
        .read()
        .expect("read")
        .fork_tip(0)
        .expect("read")
        .expect("root tip");
    let root_work = stored_work(&sut.core, 0, root_tip).expect("root work");
    let skipped = mine(root_hash, CHECKPOINT_TIME + 1_000, 7_001);
    {
        let txn = sut.core.store.write().expect("write");
        txn.put_headers(0, &[(root_tip + 2, &skipped, root_work)])
            .expect("row");
        txn.commit().expect("commit");
    }
    sut.core
        .validate_chain_state()
        .expect("a hole must be refused");
}

/// I15 must reject a header whose location map points at another row.
#[test]
#[should_panic(expected = "but locate says")]
fn i15_rejects_a_mismatched_hash_location() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut previous = first;
    for offset in 0..5u32 {
        previous = mine(previous.block_hash(), previous.time + 1, 300 + offset);
        trunk.push(previous);
    }
    let case = Case::chain(History::trunk(CHECKPOINT_HEIGHT, first, &trunk));
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    let (root_tip, _) = sut
        .core
        .store
        .read()
        .expect("read")
        .fork_tip(0)
        .expect("read")
        .expect("root tip");
    let root_work = stored_work(&sut.core, 0, root_tip).expect("root work");
    let tip_header = sut
        .core
        .store
        .read()
        .expect("read")
        .header_at(0, root_tip)
        .expect("read")
        .expect("tip row");
    {
        let txn = sut.core.store.write().expect("write");
        txn.put_headers(0, &[(root_tip + 1, &tip_header, root_work + root_work)])
            .expect("row");
        txn.commit().expect("commit");
    }
    sut.core
        .validate_chain_state()
        .expect("a mismatched hash location must be refused");
}

/// I15 must reject a canonical index that names a different block.
#[test]
#[should_panic(expected = "canonical index diverges")]
fn i15_rejects_a_canonical_index_divergence() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut previous = first;
    for offset in 0..5u32 {
        previous = mine(previous.block_hash(), previous.time + 1, 400 + offset);
        trunk.push(previous);
    }
    let case = Case::chain(History::trunk(CHECKPOINT_HEIGHT, first, &trunk));
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);
    let (root_tip, _) = sut
        .core
        .store
        .read()
        .expect("read")
        .fork_tip(0)
        .expect("read")
        .expect("root tip");
    let wrong = mine(BlockHash::all_zeros(), CHECKPOINT_TIME + 1_000, 9_001);
    {
        let txn = sut.core.store.write().expect("write");
        txn.force_canonical(root_tip, wrong.block_hash())
            .expect("canonical");
        txn.commit().expect("commit");
    }
    sut.core
        .validate_chain_state()
        .expect("a diverged canonical index must be refused");
}

/// I16 must reject a fork that reaches the final block height without
/// containing the final block.
///
/// The fork is written directly to the store at the final height, as an older
/// store or a corrupted transaction could leave it. Its rows are reachable,
/// its work is below the best fork and its tip metadata matches, so only the
/// final fork gate catches it.
#[test]
#[should_panic(expected = "does not contain the final block")]
fn i16_rejects_a_fork_that_reaches_the_final_block_without_it() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut previous = first;
    for offset in 0..10u32 {
        previous = mine(previous.block_hash(), previous.time + 1, 500 + offset);
        trunk.push(previous);
    }
    let mut history = History::trunk(CHECKPOINT_HEIGHT, first, &trunk);
    // trunk[0] is the first row above the checkpoint, so trunk[4] is at +5.
    let final_height = CHECKPOINT_HEIGHT + 5;
    let final_hash = trunk[4].block_hash();
    history.set_final(final_height, final_hash);
    let case = Case::chain(history);
    let sut = <RskeMachine as StateMachineTest>::init_test(&case);

    let bad = mine(first.block_hash(), CHECKPOINT_TIME + 1_000, 7_100);
    let work = stored_work(&sut.core, 0, final_height).expect("the final row work");
    {
        let txn = sut.core.store.write().expect("write");
        let fork = txn
            .create_fork(0, final_height, bad.block_hash())
            .expect("fork");
        txn.put_headers(fork, &[(final_height, &bad, work)])
            .expect("row");
        txn.commit().expect("commit");
    }
    sut.core
        .validate_chain_state()
        .expect("a fork that reaches the final block must contain it");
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
    let mut sut = <RskeMachine as StateMachineTest>::init_test(&case);

    let before = work(&sut.core);
    let action = RskeAction::BtcSubmit(
        extend_best_tip(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <RskeMachine as ReferenceStateMachine>::apply(case, &action);
    assert!(
        matches!(case.last_submission, BitcoinPrediction::Connected { .. }),
        "the fixture extension must connect"
    );
    sut = <RskeMachine as StateMachineTest>::apply(sut, &case, action);
    assert_eq!(
        sut.work_before_action, before,
        "the pre-action work was overwritten"
    );
    assert!(
        work(&sut.core) > sut.work_before_action,
        "the extension added no work"
    );

    let after_one = work(&sut.core);
    let action = RskeAction::BtcSubmit(
        extend_best_tip(&case.model)
            .new_tree(&mut runner)
            .expect("transition")
            .current(),
    );
    case = <RskeMachine as ReferenceStateMachine>::apply(case, &action);
    sut = <RskeMachine as StateMachineTest>::apply(sut, &case, action);
    assert_eq!(
        sut.work_before_action, after_one,
        "the pre-action work went stale across steps"
    );
}
