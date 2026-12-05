//! Shared executable state-machine model for the Rske client's Bitcoin layer
//! and finality.
//!
//! `BitcoinChainModel` is the layer-1 structural reference model: rows, forks,
//! cumulative work, the best fork, the final block and the caller-clock mark.
//! It is deliberately not a consensus reimplementation; per-header validation
//! lives in `bitcoin_header_validation.rs`. The top-level `Case` state composes
//! the model with the generated history and the finality regime.
//!
//! One driver uses the model: `RskeMachine` seeds a history with either an
//! inert or a live confirmation depth, then submits a header or applies the
//! trusted advance. The inert regime keeps the final block fixed so the chain
//! tree is the subject; the live regime moves the final block and gates
//! submissions below it. Stored forks are kept in place. The init distribution
//! covers both.
//!
//! The deterministic scenarios stay in `bitcoin_header_chain.rs` and
//! `bitcoin_finality.rs`; this module owns the generated cases and the
//! invariants that both capabilities share.
//!
//! `model.rs` is the layer-1 reference model, `history.rs` builds the seeded store,
//! `actions.rs` generates one submission, `machine.rs` wires the reference
//! machine, `oracle.rs` runs the SUT and checks I1–I15, and `coverage.rs`
//! guards the generator distribution.
//!
//! Run the generated properties:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::state_machine
//! ```

mod actions;
mod coverage;
mod history;
mod machine;
mod model;
mod oracle;

/// The bounded interaction property: two to sixteen actions.
pub(super) const SEQUENCE_MIN: usize = 2;
pub(super) const SEQUENCE_MAX: usize = 16;

/// How many sequences the generator-coverage check walks.
pub(super) const SEQUENCE_COVERAGE_SAMPLES: usize = 160;

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use proptest_state_machine::prop_state_machine;

use super::support::proptest_cases;
use machine::RskeMachine;

// ── I.7 Machine entry points and regression seeds ───────────────────────────

/// The failure seeds for the one-step property.
///
/// `proptest` cannot derive the path here. It looks for `lib.rs` next to the
/// test source, and `specs/` is outside `src/`. The default then writes into
/// the test folder. This constant keeps the seeds in `proptest-regressions/`.
const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/rske_machine.txt"
);

/// The failure seeds for the bounded sequence property.
///
/// A separate file keeps sequence failures from mixing with the one-step seeds:
/// both are proptest state-machine cases, but they are generated from different
/// transition-count ranges.
const SEQUENCE_REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/rske_machine_sequences.txt"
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
    fn rske_machine_matches_the_spec(sequential 1..=1 => RskeMachine);
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(32),
        failure_persistence: Some(Box::new(
            FileFailurePersistence::Direct(SEQUENCE_REGRESSION_FILE)
        )),
        .. ProptestConfig::default()
    })]

    /// BTC-02–BTC-10 and FIN-00–FIN-10: two to sixteen actions from a seeded
    /// history.
    ///
    /// This is the composition property: the same model and invariants, but a
    /// short sequence instead of one transition. A live depth can advance the
    /// final block between steps, so extension, forking, best-fork switching,
    /// structural gates and clock updates must compose without violating
    /// I1–I15 at any intermediate step.
    #[test]
    fn rske_machine_sequences(sequential SEQUENCE_MIN..=SEQUENCE_MAX => RskeMachine);
}
