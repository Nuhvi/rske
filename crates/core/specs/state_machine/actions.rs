//! Bitcoin-phase transition kinds and their generators.

use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use proptest::prelude::*;

use super::super::support::{EASY_BITS, header_with, mine_with_bits};
use super::history::history_header;
use super::model::BitcoinChainModel;
use crate::DIFFICULTY_PERIOD;

// ── I.3 Transition: one submitted header ────────────────────────────────────
//
// The transition kinds name what the header does to the tree: extend the best
// tip, extend a losing tip, extend a tie or near-best tip, fork from a best or
// losing ancestor, or attempt a structural gate. The two gate kinds are
// negative submissions and fall back to an extension when the history has no
// qualifying parent.

/// The generated transition kind, for coverage and failure diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum BitcoinTransitionKind {
    ExtendBestTip,
    ExtendLosingTip,
    ExtendTiedTip,
    ExtendNearBestTip,
    ForkFromBestAncestor,
    ForkFromLosingAncestor,
    Noop,
    UnknownParent,
    ForkBelowLatest,
    ForkBelowFinal,
    ExtendBelowFinalTip,
}

impl BitcoinTransitionKind {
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
            Self::ForkBelowLatest => "fork below latest checkpoint",
            Self::ForkBelowFinal => "fork below final",
            Self::ExtendBelowFinalTip => "extend below final tip",
        }
    }
}

/// One generated submission.
#[derive(Clone, Debug)]
pub(super) struct BitcoinTransition {
    pub(super) header: BitcoinHeader,
    pub(super) now: Option<u64>,
    pub(super) kind: BitcoinTransitionKind,
}

type Parent = (u64, u64, BitcoinHeader);

fn all_stored_headers(model: &BitcoinChainModel) -> Vec<BitcoinHeader> {
    model
        .forks
        .iter()
        .flatten()
        .flat_map(|fork| fork.rows.iter().map(|(_, header, _)| *header))
        .collect()
}

fn valid_parents(model: &BitcoinChainModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            let new_fork = *height != fork.tip_height();
            if new_fork && *height < model.latest_checkpoint {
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

fn below_latest_parents(model: &BitcoinChainModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            if *height < model.latest_checkpoint && *height != fork.tip_height() {
                out.push((fork.id, *height, *header));
            }
        }
    }
    out
}

fn below_final_parents(model: &BitcoinChainModel) -> Vec<Parent> {
    let mut out = Vec::new();
    for fork in model.forks.iter().flatten() {
        for (height, header, _) in &fork.rows {
            let new_fork = *height != fork.tip_height();
            if !new_fork || *height < model.latest_checkpoint {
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
fn below_final_tips(model: &BitcoinChainModel) -> Vec<Parent> {
    let mut out: Vec<Parent> = model
        .forks
        .iter()
        .flatten()
        .filter(|fork| fork.id != model.best_fork)
        .filter(|fork| !model.contains(fork.id, model.final_height, model.final_hash))
        .filter(|fork| fork.tip_height() >= model.latest_checkpoint)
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

fn parent_sets(model: &BitcoinChainModel) -> ParentSets {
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
    model: &BitcoinChainModel,
    parents: Vec<Parent>,
    kind: BitcoinTransitionKind,
) -> BoxedStrategy<BitcoinTransition> {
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
                    BitcoinTransition {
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

pub(super) fn extend_best_tip(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).best_tip;
    if parents.is_empty() {
        return extend_from_parents(
            model,
            valid_parents(model),
            BitcoinTransitionKind::ExtendBestTip,
        );
    }
    extend_from_parents(model, parents, BitcoinTransitionKind::ExtendBestTip)
}

fn extend_losing_tip(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).losing_tips;
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    extend_from_parents(model, parents, BitcoinTransitionKind::ExtendLosingTip)
}

fn extend_tied_tip(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).tied_tips;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(model, parents, BitcoinTransitionKind::ExtendTiedTip)
}

fn extend_near_best_tip(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).near_best_tips;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(model, parents, BitcoinTransitionKind::ExtendNearBestTip)
}

fn fork_from_best_ancestor(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).best_ancestors;
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    extend_from_parents(model, parents, BitcoinTransitionKind::ForkFromBestAncestor)
}

fn fork_from_losing_ancestor(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = parent_sets(model).losing_ancestors;
    if parents.is_empty() {
        return extend_losing_tip(model);
    }
    extend_from_parents(
        model,
        parents,
        BitcoinTransitionKind::ForkFromLosingAncestor,
    )
}

fn noop_transition(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let headers = all_stored_headers(model);
    (
        prop::sample::select(headers),
        prop::option::of(0u64..=86_400),
    )
        .prop_map(|(header, offset)| BitcoinTransition {
            header,
            now: offset.map(|offset| u64::from(header.time).saturating_add(offset)),
            kind: BitcoinTransitionKind::Noop,
        })
        .boxed()
}

fn unknown_transition() -> BoxedStrategy<BitcoinTransition> {
    (any::<[u8; 32]>(), any::<u32>(), any::<u32>())
        .prop_map(|(prev, time, tag)| {
            let mut header = header_with(BlockHash::from_byte_array(prev), time, EASY_BITS);
            header.nonce = tag;
            BitcoinTransition {
                header,
                now: None,
                kind: BitcoinTransitionKind::UnknownParent,
            }
        })
        .boxed()
}

fn fork_below_final_transition(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = below_final_parents(model);
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| BitcoinTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(2),
                parent.bits.to_consensus(),
                height as u32 ^ 0x5eed,
            ),
            now: None,
            kind: BitcoinTransitionKind::ForkBelowFinal,
        })
        .boxed()
}

/// Extend a losing tip whose chain misses the final block.
///
/// The header is unmined: the finality gate runs before validation, so the
/// test proves the gate refuses the extension even when its work would win.
fn extend_below_final_tip_transition(
    model: &BitcoinChainModel,
) -> BoxedStrategy<BitcoinTransition> {
    let parents = below_final_tips(model);
    if parents.is_empty() {
        return fork_below_final_transition(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| BitcoinTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(2),
                parent.bits.to_consensus(),
                height as u32 ^ 0xbeef,
            ),
            now: None,
            kind: BitcoinTransitionKind::ExtendBelowFinalTip,
        })
        .boxed()
}

fn fork_below_latest_transition(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    let parents = below_latest_parents(model);
    if parents.is_empty() {
        return extend_best_tip(model);
    }
    prop::sample::select(parents)
        .prop_map(|(_, height, parent)| BitcoinTransition {
            header: history_header(
                parent.block_hash(),
                parent.time.saturating_add(1),
                parent.bits.to_consensus(),
                height as u32,
            ),
            now: None,
            kind: BitcoinTransitionKind::ForkBelowLatest,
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
/// fork below the latest checkpoint, a fork below the final block and an
/// extension of a losing tip that misses the final block.
///
/// A valid extension mines at the parent's bits with a time above both the
/// parent and the chain's median, and chooses the caller clock: absent, up to
/// two hours behind the header, or up to 24 hours ahead. A no-op picks any
/// stored header and an optional clock. A gate transition builds an unmined
/// header, because the structural gate rejects it before proof of work.
pub(super) fn transition_strategy(model: &BitcoinChainModel) -> BoxedStrategy<BitcoinTransition> {
    prop_oneof![
        3 => extend_best_tip(model),
        1 => extend_losing_tip(model),
        1 => extend_tied_tip(model),
        1 => extend_near_best_tip(model),
        1 => fork_from_best_ancestor(model),
        1 => fork_from_losing_ancestor(model),
        1 => noop_transition(model),
        1 => unknown_transition(),
        1 => fork_below_latest_transition(model),
        1 => fork_below_final_transition(model),
        1 => extend_below_final_tip_transition(model),
    ]
    .boxed()
}

/// One generated action: a header submission or the trusted advance.
#[derive(Clone, Debug)]
pub(super) enum RskeAction {
    BtcSubmit(BitcoinTransition),
    BtcTrustBestChain,
}
