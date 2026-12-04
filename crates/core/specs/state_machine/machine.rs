//! The top-level Rske reference machine. It currently implements the Bitcoin
//! phase; Rootstock transitions will be added here, not in a second machine.

use proptest::prelude::*;
use proptest_state_machine::ReferenceStateMachine;

use super::actions::{RskeAction, transition_strategy};
use super::history::history_strategy;
use super::model::Case;

/// A test-only scale factor for the bar.
///
/// The bar product lives across many orders of magnitude, so a linear
/// `0..=1e9` scale almost never reaches the pass side. The logarithm covers
/// both sides, and the exact zero is the guaranteed pass.
pub(super) fn bar_scale_strategy() -> impl Strategy<Value = f64> {
    prop_oneof![
        1 => Just(0.0),
        9 => (-18i32..=12).prop_map(|exponent| 10f64.powi(exponent)),
    ]
}

/// The Rske reference machine: a seeded history, then one or more Bitcoin
/// actions.
///
/// `init_state` draws the history and the finality regime; `transitions` draws
/// one submission or the trusted advance from the current state; `apply`
/// advances the structural model.
pub(super) struct RskeMachine;

impl ReferenceStateMachine for RskeMachine {
    type State = Case;
    type Transition = RskeAction;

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
            5 => transition_strategy(&state.model).prop_map(RskeAction::BtcSubmit),
            2 => Just(RskeAction::BtcTrustBestChain),
        ]
        .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            RskeAction::BtcSubmit(transition) => state.submit(transition.header, transition.now),
            RskeAction::BtcTrustBestChain => state.trust(),
        }
        state
    }
}
