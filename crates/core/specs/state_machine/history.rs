//! Seeded store histories for the generated cases.

use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use proptest::prelude::*;

use super::super::support::{CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, History, header_with};
use crate::DIFFICULTY_PERIOD;

/// The target choices used while building a history. They are all easy enough
/// that the one submitted header mines in a few hashes on mainnet with the
/// relaxed proof-of-work limit.
const HISTORY_BITS: [u32; 3] = [EASY_BITS, 0x203f_ffff, 0x201f_ffff];

/// The period index of [`CHECKPOINT_HEIGHT`]: 2016 * 481.
pub(super) const TIP_PERIOD: u64 = CHECKPOINT_HEIGHT / DIFFICULTY_PERIOD;

/// One difficulty period at the target block spacing: about 14 days.
pub(super) const PERIOD_SECONDS: u64 = DIFFICULTY_PERIOD * 600;

/// The recent part of the latest checkpoint distribution: about the last year.
pub(super) const RECENT_PERIODS: u64 = 26;

/// The historical part of the latest checkpoint distribution: about the last ten years.
pub(super) const LOOKBACK_PERIODS: u64 = 260;

/// A header for a seeded history. It is deliberately not mined: history rows
/// are state, not submissions, so proof of work is not required.
pub(super) fn history_header(prev: BlockHash, time: u32, bits: u32, tag: u32) -> BitcoinHeader {
    let mut header = header_with(prev, time, bits);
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
    latest_period: u64,
    time_skew_days: i8,
    checkpoint_count: usize,
    trunk_len: usize,
    forks: Vec<ForkRecipe>,
    final_fraction: u8,
    clock_offset: Option<u64>,
}

/// The generated latest checkpoint period: mostly the last year, with a small tail back to
/// ten years ago.
fn latest_period_strategy() -> impl Strategy<Value = u64> {
    prop_oneof![
        3 => (TIP_PERIOD - RECENT_PERIODS)..=TIP_PERIOD,
        1 => (TIP_PERIOD - LOOKBACK_PERIODS)..=(TIP_PERIOD - RECENT_PERIODS - 1),
    ]
}

/// `0` = latest, `100` = best tip, `1..99` = inside the best chain.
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
/// - latest checkpoint period: 3/4 in the last year, 1/4 back to about ten years ago;
/// - the start period is the latest checkpoint minus `checkpoint_count - 1`, so the
///   highest checkpoint stays near the sampled latest checkpoint;
/// - checkpoint entries: `1..=3`;
/// - dense base-trunk rows above the latest checkpoint: `0..=20`;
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
        latest_period_strategy(),
        -14i8..=14,
        1usize..=3,
        0usize..=20,
        prop::collection::vec(fork_recipe_strategy(), 0..=4),
        final_fraction_strategy(),
        prop::option::of(0u64..=86_400),
    )
        .prop_map(
            |(
                latest_period,
                time_skew_days,
                checkpoint_count,
                trunk_len,
                forks,
                final_fraction,
                clock_offset,
            )| HistoryRecipe {
                latest_period,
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
    let latest_period = recipe.latest_period;
    let time_skew_days = recipe.time_skew_days;
    let checkpoint_count = recipe.checkpoint_count;
    let trunk_len = recipe.trunk_len;
    let final_fraction = recipe.final_fraction;
    let clock_offset = recipe.clock_offset;
    let start_period = latest_period - (checkpoint_count as u64 - 1);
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
    let latest = history.checkpoints.last().expect("a checkpoint").0;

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
            .filter(|height| *height >= latest)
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
    let available = best_tip.saturating_sub(latest);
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
    let span = tip_height - latest;
    let final_height = latest + span * u64::from(final_fraction) / 100;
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
