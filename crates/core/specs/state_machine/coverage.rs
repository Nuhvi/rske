//! Bitcoin-phase generator coverage, its negative control and the bar/trust
//! guards.

use alloy_primitives::U256;
use bitcoin::block::Header as BitcoinHeader;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use proptest_state_machine::ReferenceStateMachine;

use super::super::support::CHECKPOINT_TIME;
use super::actions::{BitcoinTransitionKind, RskeAction, extend_best_tip};
use super::history::{
    LOOKBACK_PERIODS, PERIOD_SECONDS, RECENT_PERIODS, TIP_PERIOD, history_strategy,
};
use super::machine::{RskeMachine, bar_scale_strategy};
use super::model::{BitcoinChainModel, BitcoinPrediction, Case, Prediction};
use super::{SEQUENCE_COVERAGE_SAMPLES, SEQUENCE_MAX, SEQUENCE_MIN};
use crate::DIFFICULTY_PERIOD;

// ── I.5 Generated-case checks: coverage, SUT and exact outcome ─────────────

/// A stable name for one prediction, for the generator-coverage check.
fn prediction_name(prediction: &BitcoinPrediction) -> &'static str {
    match prediction {
        BitcoinPrediction::Noop { .. } => "noop",
        BitcoinPrediction::Connected { .. } => "connected",
        BitcoinPrediction::UnknownAncestor => "unknown ancestor",
        BitcoinPrediction::ForkBelowCheckpoint { .. } => "fork below checkpoint",
        BitcoinPrediction::ForkBelowFinalized { .. } => "fork below finalized",
    }
}

/// The fork a connected submission writes to, before the model applies it.
///
/// A non-tip parent creates a new fork at the next id; a tip parent extends its
/// own fork.
fn target_fork(model: &BitcoinChainModel, header: &BitcoinHeader) -> Option<u64> {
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
    final_above_latest: bool,
    final_at_latest: bool,
    final_at_best_tip: bool,
    clock_present: bool,
    recent_latest: bool,
    historical_latest: bool,
    trunk_above_latest: bool,
    tied_rival: bool,
    near_rival: bool,
    below_final_tip: bool,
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
        let latest = history.checkpoints.last().expect("a checkpoint").0;
        let latest_period = latest / DIFFICULTY_PERIOD;
        let tip = history.fork(history.best_fork).tip_height();

        self.multiple_checkpoints |= history.checkpoints.len() > 1;
        self.multiple_forks |= history.forks.len() > 1;
        self.inert_depth |= state.config.final_confirmations == u64::MAX;
        self.live_depth |= state.config.final_confirmations != u64::MAX;
        self.final_above_latest |= history.final_height > latest;
        self.final_at_latest |= history.final_height == latest;
        self.final_at_best_tip |= history.final_height == tip;
        self.clock_present |= history.caller_clock.is_some();
        self.recent_latest |= latest_period >= TIP_PERIOD - RECENT_PERIODS;
        self.historical_latest |= (TIP_PERIOD - LOOKBACK_PERIODS..=TIP_PERIOD - RECENT_PERIODS - 1)
            .contains(&latest_period);
        self.trunk_above_latest |= history.forks[0].rows.len() > history.checkpoints.len();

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
        let expected_latest_time = i64::from(CHECKPOINT_TIME)
            - (TIP_PERIOD - latest_period) as i64 * PERIOD_SECONDS as i64;
        assert!(
            (i64::from(history.checkpoints.last().expect("a checkpoint").1.time)
                - expected_latest_time)
                .abs()
                <= 14 * 86_400,
            "the latest checkpoint timestamp must track its height"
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
            self.final_above_latest,
            "the final block never sat above the latest checkpoint"
        );
        assert!(
            self.final_at_latest,
            "the final block never sat at the latest checkpoint"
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
            self.recent_latest,
            "the generator never produced a recent latest checkpoint"
        );
        assert!(
            self.historical_latest,
            "the generator never produced a historical latest checkpoint"
        );
        assert!(
            self.trunk_above_latest,
            "the base trunk never had a row above the latest checkpoint"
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
            "fork below latest checkpoint",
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
/// `RskeMachine::transitions`, so it cannot drift from the property.
fn walk_generator(
    actions: impl Fn(&Case) -> BoxedStrategy<RskeAction>,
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

        let mut state = RskeMachine::init_state()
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
                RskeAction::BtcTrustBestChain => {
                    let final_before = state.model.final_height;
                    state = <RskeMachine as ReferenceStateMachine>::apply(state, &action);
                    coverage.trusted_advance = true;
                    coverage.trusted_moved |= state.model.final_height > final_before;
                    continue;
                }
                RskeAction::BtcSubmit(transition) => transition,
            };
            let kind = transition.kind;
            coverage.transition_kinds.insert(kind.name());
            if kind == BitcoinTransitionKind::ExtendBelowFinalTip {
                coverage.below_final_tip = true;
            }
            let forks_before = state.model.forks.len();
            let best_before = state.model.best_fork;
            let target = target_fork(&state.model, &transition.header);
            state = <RskeMachine as ReferenceStateMachine>::apply(state, &action);
            coverage.kinds.insert(prediction_name(&state.model.last));

            let connected = matches!(state.model.last, BitcoinPrediction::Connected { .. });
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
                if kind == BitcoinTransitionKind::ExtendTiedTip {
                    coverage.tied_one_step_switch |= switched;
                }
            }
            if kind == BitcoinTransitionKind::ExtendNearBestTip && switched {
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
/// This walks `RskeMachine::init_state` and `RskeMachine::transitions`,
/// the same distributions the one-step and sequence properties use. Walking
/// `history_strategy` and `transition_strategy` directly would let a change to
/// the machine's action weights silently collapse the property to a subset
/// while this guard stayed green. A passing property test otherwise hides a
/// generator that stopped drawing forks, multiple checkpoints, recent or
/// historical latests, final endpoints, a clock, or multi-step sequences.
#[test]
fn chain_generator_reaches_every_transition_kind() {
    walk_generator(
        <RskeMachine as ReferenceStateMachine>::transitions,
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
                5 => extend_best_tip(&state.model).prop_map(RskeAction::BtcSubmit),
                2 => Just(RskeAction::BtcTrustBestChain),
            ]
            .boxed()
        },
        8,
    );
    coverage.assert_complete();
}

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
        let state = RskeMachine::init_state()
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
    let mut dead_fork_pruned = false;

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
            let transition = RskeMachine::transitions(&state)
                .new_tree(&mut runner)
                .expect("transition")
                .current();
            let before_final = state.model.final_height;
            let clocked_submit = match &transition {
                RskeAction::BtcSubmit(transition) => transition.now.is_some(),
                RskeAction::BtcTrustBestChain => false,
            };
            let trusted_action = matches!(&transition, RskeAction::BtcTrustBestChain);
            let before_rows: Vec<(u64, usize)> = state
                .model
                .forks
                .iter()
                .flatten()
                .map(|fork| (fork.id, fork.rows.len()))
                .collect();
            state = <RskeMachine as ReferenceStateMachine>::apply(state, &transition);

            let connected = matches!(
                state.last,
                Prediction::Chain(BitcoinPrediction::Connected { .. })
            );
            if state.model.final_height > before_final {
                // The advance must leave no fork that reaches the final block
                // without containing it, and at least one move must actually
                // remove rows or a whole fork.
                let dead = state.model.forks.iter().flatten().any(|fork| {
                    fork.id != state.model.best_fork
                        && fork.tip_height() >= state.model.final_height
                        && !state.model.contains(
                            fork.id,
                            state.model.final_height,
                            state.model.final_hash,
                        )
                });
                assert!(!dead, "an advance kept a fork below the final block");
                let pruned = before_rows.iter().any(|(id, len)| {
                    match state.model.forks.get(*id as usize).and_then(Option::as_ref) {
                        None => true,
                        Some(fork) => fork.rows.len() < *len,
                    }
                });
                dead_fork_pruned |= pruned;
            }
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
    assert!(
        dead_fork_pruned,
        "no advance pruned a fork below the final block"
    );
}
