//! Executable specification for the `bitcoin-finality` capability.
//!
//! One test group per requirement, `fin_00_...` to `fin_10_...`. Every state
//! change goes through [`Core::apply`] with the production validation flags.
//! The only test seams are the confirmation depth and the bar scale: a
//! synthetic chain does almost no work, so a scenario that needs the bar to
//! pass scales the real bar down to a chosen work. The law, the anchor and the
//! decay stay real.
//!
//! **The trigger.** A submission that carries a clock advances the block. Each
//! scenario builds its chain in one clocked batch, so the advance runs exactly
//! once, at the batch tip. `grow_clockless` is the control: the same batch with
//! no clock moves nothing.
//!
//! Boundaries covered here: the depth at, below and above the block, and the
//! depth 0 and 50; the received work at the bar and one unit below, and a zero
//! bar; the estimate at a zero window, at one second, at genesis and at
//! saturation; the margin above, at and below a distance of one, at the
//! 2.3-year weight and at five years, and from the block's own header across a
//! difficulty boundary; the effective clock with 10 rows and with 11, the bar
//! on the caller-clock mark and on the chain time; the fork gate at the block,
//! above it, on a trimmed prefix and on a fork of a fork; the trim of a dead
//! fork and the retention of a fork above the block; and coinbase retention
//! across a move.
//!
//! Run just this capability's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::bitcoin_finality
//! ```

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::bitcoin_header_chain::{
    HeaderModel, HeaderPrediction, HeaderSut, assert_outcome, check_chain_invariants,
};
use super::support::{
    BAR_SCALE, CHECKPOINT_HEIGHT, CHECKPOINT_TIME, coinbase_fixture, expect_accepted, expect_err,
    header_universe, mainnet_params, mine, mine_with_bits, proptest_cases, testnet_params, work,
};
use crate::btc::finality::{bar, estimated_work, margin_factor, median_hashrate};
use crate::{
    Action, BtcFinalBlock, COINBASE_MATURITY, Config, Core, CoreState, DIFFICULTY_PERIOD, Error,
    Outcome,
};

// ── fixtures ────────────────────────────────────────────────────────────────

/// Mainnet's genesis time: the price law is defined on it.
fn genesis_time() -> u64 {
    u64::from(genesis_block(Network::Bitcoin).header.time)
}

/// The trusted checkpoint every scenario starts from.
fn checkpoint() -> BitcoinHeader {
    mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0)
}

/// `count` contiguous headers above `parent`, one second apart.
fn extend(parent: &BitcoinHeader, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let mut out = Vec::with_capacity(count);
    let mut prev = *parent;
    for offset in 0..count {
        prev = mine(prev.block_hash(), prev.time + 1, tag + offset as u32);
        out.push(prev);
    }
    out
}

/// The work of one fixture block.
fn block_work() -> Work {
    checkpoint().target().to_work()
}

/// The work of one fixture block, as a small integer.
fn block_work_u64() -> u64 {
    low_u64(U256::from_be_bytes(block_work().to_be_bytes()))
}

/// The low 64 bits of a `U256`. The fixtures stay far below that.
fn low_u64(value: U256) -> u64 {
    let bytes = value.to_be_bytes::<32>();
    let mut out = 0u64;
    for byte in &bytes[bytes.len() - 8..] {
        out = (out << 8) | u64::from(*byte);
    }
    out
}

/// A `U256` as an `f64`.
fn to_f64(value: U256) -> f64 {
    let mut out = 0.0f64;
    for byte in value.to_be_bytes::<32>() {
        out = out * 256.0 + f64::from(byte);
    }
    out
}

/// The bar factor of `header` at `now`, before the conversion.
///
/// The estimate and the margin are both public to the crate, so the scale
/// maths stays on the same two values that the Core multiplies. The fixture's
/// anchor is an easy-target header, so the bar at scale 1.0 truncates to zero:
/// the scale must come from these factors, not from the rounded bar.
fn anchor_factor(header: &BitcoinHeader, now: u64) -> f64 {
    let t0 = u64::from(header.time);
    let estimate = to_f64(estimated_work(t0, genesis_time(), now));
    estimate * margin_factor(header.target().to_work(), t0, genesis_time(), now)
}

/// The bar scale that puts the checkpoint's bar at `wanted` work units at
/// `now`.
fn scale_for(now: u64, wanted: u64) -> f64 {
    scale_for_header(&checkpoint(), now, wanted)
}

/// The bar scale that puts `header`'s bar at `wanted` work units at `now`.
///
/// The `+ 0.5` lands the product in the middle of the truncation, so the bar
/// the Core computes is exactly `wanted`.
fn scale_for_header(header: &BitcoinHeader, now: u64, wanted: u64) -> f64 {
    (wanted as f64 + 0.5) / anchor_factor(header, now)
}

/// The clock a scenario uses for a tip `count` blocks above the checkpoint.
fn clock_after(count: usize) -> u64 {
    CHECKPOINT_TIME as u64 + count as u64 + 60
}

/// A mainnet core at the given confirmation depth, with the production bar.
fn core_at_depth(depth: u64) -> Core {
    core_at_depth_with(depth, BAR_SCALE)
}

/// A mainnet core with an explicit bar scale.
fn core_at_depth_with(depth: u64, scale: f64) -> Core {
    Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_bar_scale(scale)
            .with_final_confirmations(depth)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store")
}

/// A regtest core with an explicit checkpoint set.
///
/// Regtest keeps the proof-of-work limit across a period boundary, so a fixture
/// that needs two checkpoints connects. The bar is zero there, so the depth
/// alone decides.
fn regtest_core(checkpoints: &[(u64, BitcoinHeader)], depth: u64) -> Core {
    Core::new(
        Config::in_memory(Network::Regtest)
            .with_final_confirmations(depth)
            .with_checkpoints(checkpoints),
    )
    .expect("in-memory store")
}

/// A testnet core. The bar is zero there, so the depth alone decides.
fn testnet_core(depth: u64) -> Core {
    Core::new(
        Config::in_memory(Network::Testnet)
            .with_params(testnet_params())
            .with_final_confirmations(depth)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store")
}

/// Submit `count` headers above the tip at `now`. The advance runs once, at the
/// batch tip.
fn grow_at(core: &Core, count: usize, now: u64, tag: u32) -> Vec<BitcoinHeader> {
    let tip = canonical(core, core.tip_height().expect("read").expect("tip"));
    let run = extend(&tip, count, tag);
    expect_accepted(core, &run, Some(now));
    run
}

/// Submit `count` headers above the tip with no clock: the block never moves.
fn grow_clockless(core: &Core, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let tip = canonical(core, core.tip_height().expect("read").expect("tip"));
    let run = extend(&tip, count, tag);
    expect_accepted(core, &run, None);
    run
}

/// Apply the trusted advance.
fn trust(core: &Core) -> BtcFinalBlock {
    match core.apply(Action::TrustBestChain).expect("apply") {
        Outcome::FinalMarkTrusted(block) => block,
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// The stored block.
fn final_block(core: &Core) -> BtcFinalBlock {
    core.btc_final_block()
        .expect("read")
        .expect("an initialized store has a block")
}

/// Every stored `(fork, height, hash)` row.
fn stored_rows(core: &Core) -> Vec<(u64, u64, BlockHash)> {
    core.stored_headers()
        .expect("read")
        .map(|row| {
            let row = row.expect("read");
            (row.fork, row.height, row.hash)
        })
        .collect()
}

/// The canonical header at `height`, or a clear panic.
fn canonical(core: &Core, height: u64) -> BitcoinHeader {
    core.header_at(height)
        .expect("read")
        .unwrap_or_else(|| panic!("no canonical header at {height}"))
}

/// Reopen the stored state with a checkpoint set. The open adopts the entries.
fn reopened(core: Core, checkpoints: &[(u64, BitcoinHeader)]) -> Result<Core, Error> {
    let config = Config::in_memory(Network::Bitcoin)
        .with_params(mainnet_params())
        .with_checkpoints(checkpoints);
    let next = Core {
        store: core.store,
        config,
    };
    next.initialize_with_checkpoints()?;
    Ok(next)
}

// ── FIN-00: the final block ────────────────────────────────────────────────

#[test]
fn fin_00_the_block_is_a_stored_identity() {
    let core = core_at_depth(100);
    let block = final_block(&core);
    let header = canonical(&core, CHECKPOINT_HEIGHT);

    // The fresh store names the highest trusted checkpoint.
    assert_eq!(block.height, CHECKPOINT_HEIGHT);
    assert_eq!(block.hash, header.block_hash());
    assert_eq!(block.time, u64::from(header.time));
    // The read agrees.
    assert_eq!(
        block,
        core.btc_final_block().expect("read").expect("a block")
    );
    // The height reader agrees.
    assert_eq!(core.btc_final_height().expect("read"), Some(block.height));
}

#[test]
fn fin_00_a_reopen_keeps_the_block() {
    let core = core_at_depth(100);
    let block = final_block(&core);
    let again = reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint())]).expect("reopen");
    assert_eq!(final_block(&again), block);
}

#[test]
fn fin_00_a_lower_target_does_not_move_the_block() {
    // A zero bar, so only the target can hold the block. The tip is exactly the
    // depth above the block: the target is the block itself.
    let core = testnet_core(100);
    grow_at(&core, 100, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_00_a_move_keeps_the_canonical_rows() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 8);
    for height in CHECKPOINT_HEIGHT..=CHECKPOINT_HEIGHT + 10 {
        assert!(
            core.header_at(height).expect("read").is_some(),
            "height {height} was dropped"
        );
    }
}

// ── FIN-01: open ───────────────────────────────────────────────────────────

#[test]
fn fin_01_a_higher_checkpoint_raises_the_block() {
    let core = core_at_depth(100);
    grow_clockless(&core, 10, 1);
    let higher = CHECKPOINT_HEIGHT + 5;
    let header = canonical(&core, higher);

    let again =
        reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint()), (higher, header)]).expect("reopen");
    assert_eq!(final_block(&again).height, higher);
    assert_eq!(final_block(&again).hash, header.block_hash());
}

#[test]
fn fin_01_a_checkpoint_above_the_tip_is_ignored() {
    let core = core_at_depth(100);
    grow_clockless(&core, 5, 1);
    let above = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    // The checkpoint header is not stored, and its height is above the tip.
    let header = mine(
        canonical(&core, CHECKPOINT_HEIGHT + 5).block_hash(),
        CHECKPOINT_TIME,
        9,
    );
    let again =
        reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint()), (above, header)]).expect("reopen");
    assert_eq!(final_block(&again).height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_01_a_lower_checkpoint_does_not_move_the_block() {
    let core = core_at_depth(2);
    grow_clockless(&core, 10, 1);
    // The trusted advance puts the block above the checkpoint.
    trust(&core);
    let block = final_block(&core);
    assert!(block.height > CHECKPOINT_HEIGHT);

    // A set that names only the lower entry leaves the block alone.
    let again = reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint())]).expect("reopen");
    assert_eq!(final_block(&again), block);
}

#[test]
fn fin_01_a_conflicting_checkpoint_is_refused() {
    let core = core_at_depth(100);
    grow_clockless(&core, 10, 1);
    let higher = CHECKPOINT_HEIGHT + 5;
    let other = mine(
        canonical(&core, higher - 1).block_hash(),
        CHECKPOINT_TIME + 5_000,
        77,
    );
    let rows = stored_rows(&core);
    let err = match reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint()), (higher, other)]) {
        Ok(_) => panic!("a checkpoint off the block's chain must be refused"),
        Err(err) => err,
    };
    assert!(
        matches!(err, Error::CheckpointMismatch { height, .. } if height == higher),
        "got {err:?}"
    );
    assert_eq!(rows.len(), 11);
}

// ── FIN-02: the fork gate ──────────────────────────────────────────────────

#[test]
fn fin_02_a_new_fork_at_the_block_is_refused() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A sibling of the block, at the block's height.
    let sibling = mine(
        canonical(&core, block.height - 1).block_hash(),
        CHECKPOINT_TIME + 100,
        70,
    );
    let before = stored_rows(&core);
    let err = expect_err(&core, &[sibling], Some(clock_after(10)));
    match err {
        Error::ForkBelowFinalized { fork, finalized } => {
            assert_eq!(fork, block.height);
            assert_eq!(finalized, block.height);
        }
        other => panic!("expected ForkBelowFinalized, got {other:?}"),
    }
    assert_eq!(
        stored_rows(&core),
        before,
        "a refused fork changed the store"
    );
}

#[test]
fn fin_02_a_new_fork_below_the_block_is_refused() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    let below = mine(
        canonical(&core, block.height - 2).block_hash(),
        CHECKPOINT_TIME + 100,
        71,
    );
    let err = expect_err(&core, &[below], Some(clock_after(10)));
    assert!(
        matches!(err, Error::ForkBelowFinalized { fork, finalized }
            if fork == block.height - 1 && finalized == block.height),
        "got {err:?}"
    );
}

#[test]
fn fin_02_a_fork_one_above_the_block_is_accepted() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A sibling of the block, with the block on its parent chain.
    let sibling = mine(
        canonical(&core, block.height).block_hash(),
        CHECKPOINT_TIME + 100,
        72,
    );
    let accepted = expect_accepted(&core, &[sibling], Some(clock_after(10)));
    assert_eq!(accepted, 1);
    assert!(core.locate(&sibling.block_hash()).expect("read").is_some());
}

#[test]
fn fin_02_a_stored_fork_that_contains_the_block_extends() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // Fork from a height above the block: the fork contains it.
    let fork = extend(&canonical(&core, block.height + 1), 3, 80);
    let accepted = expect_accepted(&core, &fork, None);
    assert_eq!(accepted, 3);
    // The fork extends without the gate.
    let more = extend(&fork[2], 2, 90);
    let accepted = expect_accepted(&core, &more, None);
    assert_eq!(accepted, 2);
}

#[test]
fn fin_02_a_fork_of_a_fork_above_the_block_extends() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A fork from the canonical tip, then a sibling of the fork's second row:
    // a fork of a fork. The gate walks the parent chain, so both forks contain
    // the block at the block's height.
    let fork = extend(&canonical(&core, block.height + 2), 2, 60);
    expect_accepted(&core, &fork, None);
    let of_fork = mine(fork[0].block_hash(), fork[0].time + 2, 71);
    let accepted = expect_accepted(&core, &[of_fork], None);
    assert_eq!(accepted, 1);
    assert!(
        core.locate(&of_fork.block_hash()).expect("read").is_some(),
        "the fork of a fork was not stored"
    );
}

#[test]
fn fin_02_a_trimmed_prefix_below_the_block_is_refused() {
    let core = testnet_core(2);
    // The root chain: five rows above the checkpoint.
    let root = grow_clockless(&core, 5, 1);
    // A heavier fork from root[2] (height +3): six rows. It wins on work, so
    // the root chain becomes a dead fork.
    let fork = extend(&root[2], 6, 20);
    expect_accepted(&core, &fork, None);
    assert_ne!(core.best_fork().expect("read"), Some(0));

    // A clocked submission advances along the new best chain, which trims the
    // dead fork to its divergence from the canonical chain.
    let more = extend(&fork[5], 1, 1);
    expect_accepted(&core, &more, Some(clock_after(10)));
    let block = final_block(&core);
    assert!(
        block.height > CHECKPOINT_HEIGHT + 3,
        "the block is above the dead fork's trimmed tip"
    );

    // A sibling of the fork root: its parent is the dead fork's tip, below the
    // block.
    let sibling = mine(root[2].block_hash(), root[2].time + 1, 55);
    let err = expect_err(&core, &[sibling], None);
    assert!(
        matches!(err, Error::ForkBelowFinalized { .. }),
        "got {err:?}"
    );
}

#[test]
fn fin_02_the_checkpoint_floor_wins() {
    // Two entries: the first is a stored row below the floor.
    let core = regtest_core(
        &[
            (CHECKPOINT_HEIGHT, checkpoint()),
            (
                CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD,
                mine(checkpoint().block_hash(), CHECKPOINT_TIME + 1, 1),
            ),
        ],
        2,
    );
    // A sibling of the lower entry: its forkpoint is below the floor.
    let below = mine(checkpoint().block_hash(), CHECKPOINT_TIME + 500, 99);
    let err = expect_err(&core, &[below], None);
    assert!(
        matches!(err, Error::ForkBelowCheckpoint { checkpoint, .. }
            if checkpoint == CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD),
        "got {err:?}"
    );
}

// ── FIN-03: the confirmation depth ─────────────────────────────────────────

#[test]
fn fin_03_the_depth_names_the_target() {
    let core = testnet_core(0);
    grow_at(&core, 10, clock_after(10), 1);
    // Depth 0 names the tip.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 10);
}

#[test]
fn fin_03_a_depth_below_the_coinbase_maturity() {
    let core = testnet_core(50);
    grow_at(&core, 100, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 50);
}

#[test]
fn fin_03_the_target_saturates_at_the_first_stored_height() {
    let core = testnet_core(COINBASE_MATURITY);
    // Fewer blocks than the depth: the target is the first stored height,
    // which is the block itself.
    grow_at(&core, 5, clock_after(5), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_03_a_target_at_or_below_the_block_does_not_move_it() {
    let core = testnet_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize - 1, clock_after(99), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

// ── FIN-04: trust best chain ───────────────────────────────────────────────

#[test]
fn fin_04_the_trusted_call_advances_without_the_bar() {
    // The production bar is far above a synthetic chain, so a submission never
    // advances here. The trusted call ignores the bar.
    let core = core_at_depth(2);
    grow_clockless(&core, 10, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);

    let advanced = trust(&core);
    assert_eq!(advanced.height, CHECKPOINT_HEIGHT + 8);
    assert_eq!(
        advanced.hash,
        canonical(&core, CHECKPOINT_HEIGHT + 8).block_hash()
    );
    // The call is a no-op at the same tip.
    assert_eq!(trust(&core), advanced);
}

#[test]
fn fin_04_the_trusted_call_takes_no_clock() {
    let core = core_at_depth(100);
    // Nothing but the call: no clock, and the depth is larger than the chain.
    let returned = trust(&core);
    assert_eq!(returned.height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_04_the_trusted_call_works_on_testnet() {
    let core = testnet_core(2);
    grow_clockless(&core, 10, 1);
    assert_eq!(trust(&core).height, CHECKPOINT_HEIGHT + 8);
}

// ── FIN-05: the advance ────────────────────────────────────────────────────

#[test]
fn fin_05_a_move_trims_a_dead_fork() {
    let core = testnet_core(2);
    grow_clockless(&core, 10, 1);
    // A dead fork from height +5, five rows to +9.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 4), 5, 30);
    expect_accepted(&core, &fork, None);
    assert!(core.locate(&fork[0].block_hash()).expect("read").is_some());

    // One more canonical block at a clock: the tip is +11 and the block +9.
    let more = extend(&canonical(&core, CHECKPOINT_HEIGHT + 10), 1, 1);
    expect_accepted(&core, &more, Some(clock_after(11)));
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    // Every row of the fork is gone: it diverged at its first height.
    assert!(
        core.locate(&fork[0].block_hash()).expect("read").is_none(),
        "the dead fork survived the move"
    );
    // With no row left, the fork itself is gone.
    assert_eq!(
        core.state().expect("state").forks.len(),
        1,
        "the empty fork stayed in the tree"
    );
    // The canonical rows stay.
    for height in CHECKPOINT_HEIGHT..=CHECKPOINT_HEIGHT + 11 {
        assert!(core.header_at(height).expect("read").is_some());
    }
}

#[test]
fn fin_05_a_fork_above_the_block_survives() {
    let core = testnet_core(2);
    grow_clockless(&core, 10, 1);
    // A fork above the block: it starts at height +10, so its parent chain
    // runs through the canonical height +9.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 9), 2, 50);
    expect_accepted(&core, &fork, None);

    // One more canonical block at a clock moves the block from +8 to +9, which
    // is still below the fork. Its chain contains the block, so it stays.
    let more = extend(&canonical(&core, CHECKPOINT_HEIGHT + 10), 1, 1);
    expect_accepted(&core, &more, Some(clock_after(11)));
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    assert!(
        core.locate(&fork[0].block_hash()).expect("read").is_some(),
        "the fork above the block was trimmed"
    );
    assert!(core.locate(&fork[1].block_hash()).expect("read").is_some());
}

#[test]
fn fin_05_a_coinbase_survives_the_move() {
    // The checkpoint is a block whose merkle root commits to a coinbase, so the
    // store can hold a canonical coinbase row.
    let (genesis, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), CHECKPOINT_TIME);
    let core = Core::new(
        Config::in_memory(Network::Testnet)
            .with_params(testnet_params())
            .with_final_confirmations(2)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, genesis)]),
    )
    .expect("in-memory store");
    core.store_coinbase(CHECKPOINT_HEIGHT, genesis.block_hash(), &coinbase, &proof)
        .expect("store the canonical coinbase");

    grow_at(&core, 10, clock_after(10), 1);
    assert!(final_block(&core).height > CHECKPOINT_HEIGHT);
    assert!(
        core.coinbase_at(CHECKPOINT_HEIGHT).expect("read").is_some(),
        "the block move dropped the coinbase row"
    );
}

// ── FIN-06: work evidence ─────────────────────────────────────────────────

#[test]
fn fin_06_received_at_the_bar_passes() {
    let count = 10u64;
    let now = clock_after(count as usize);
    let wanted = count * block_work_u64();
    let core = core_at_depth_with(2, scale_for(now, wanted));
    grow_at(&core, count as usize, now, 1);
    // The bar equals the received work, so the comparison passes.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + count - 2);
}

#[test]
fn fin_06_received_one_below_the_bar_fails() {
    let count = 10u64;
    let now = clock_after(count as usize);
    let wanted = count * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for(now, wanted));
    grow_at(&core, count as usize, now, 1);
    // One unit above the received work: the block stays.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_06_received_above_the_bar_passes() {
    let count = 10u64;
    let now = clock_after(count as usize);
    // A bar of one work unit: every chain clears it.
    let core = core_at_depth_with(2, scale_for(now, 1));
    grow_at(&core, count as usize, now, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + count - 2);
}

#[test]
fn fin_06_a_zero_bar_passes() {
    let core = testnet_core(2);
    // Testnet gives a zero bar, so the depth alone decides.
    grow_at(&core, 10, clock_after(10), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 8);
}

// ── FIN-07: the estimate ──────────────────────────────────────────────────

#[test]
fn fin_07_the_estimate_edges() {
    let t0 = CHECKPOINT_TIME as u64;
    let genesis = genesis_time();

    // A zero window expects no work.
    assert_eq!(estimated_work(t0, genesis, t0), U256::ZERO);
    // One second expects some.
    assert!(estimated_work(t0, genesis, t0 + 1) > U256::ZERO);
    // An absurd window saturates.
    assert_eq!(estimated_work(t0, genesis, u64::MAX), U256::MAX);
    // A block at genesis cannot be priced, at any scale.
    assert_eq!(
        bar(genesis, block_work(), genesis, genesis + 86_400, 1.0),
        U256::MAX
    );
    assert_eq!(
        bar(genesis, block_work(), genesis, genesis + 86_400, 0.0),
        U256::MAX
    );
    assert_eq!(
        bar(genesis - 1, block_work(), genesis, genesis + 86_400, 1.0),
        U256::MAX
    );
}

// ── FIN-08: the margin ────────────────────────────────────────────────────

#[test]
fn fin_08_the_distance_corrects_the_level() {
    let t0 = CHECKPOINT_TIME as u64;
    let genesis = genesis_time();
    let median = median_hashrate(t0, genesis);
    // One block of work at the median-law hashrate: the distance is one.
    let at_one = U256::from((600.0 * median) as u128);
    let as_work = |value: U256| Work::from_be_bytes(value.to_be_bytes::<32>());

    // A distance of one leaves the factor at one.
    let factor = margin_factor(as_work(at_one), t0, genesis, t0);
    assert!((factor - 1.0).abs() < 1e-9, "factor at one is {factor}");
    // Above one: the factor rises, and the bar rises over the estimate.
    let twice = as_work(at_one * U256::from(2u64));
    assert!(margin_factor(twice, t0, genesis, t0) > 1.0);
    // Below one: the factor falls, and the bar falls under the estimate.
    let half = as_work(at_one / U256::from(2u64));
    assert!(margin_factor(half, t0, genesis, t0) < 1.0);

    // The bar is the estimate times the margin: above it at a boom, below it
    // at a bust.
    let now = t0 + 86_400;
    let estimate = estimated_work(t0, genesis, now);
    assert!(bar(t0, twice, genesis, now, 1.0) > estimate);
    assert!(bar(t0, half, genesis, now, 1.0) < estimate);
}

#[test]
fn fin_08_the_weight_falls_with_the_age() {
    let t0 = CHECKPOINT_TIME as u64;
    let genesis = genesis_time();
    let median = median_hashrate(t0, genesis);
    let work = Work::from_be_bytes((U256::from((1_200.0 * median) as u128)).to_be_bytes::<32>());

    // Two times the median at the anchor: the factor at a zero age is two.
    let fresh = margin_factor(work, t0, genesis, t0);
    assert!((fresh - 2.0).abs() < 1e-6, "fresh factor {fresh}");
    // At the decay constant the weight is 1/e.
    let tau = (2.3 * crate::btc::finality::SECONDS_PER_YEAR) as u64;
    let at_tau = margin_factor(work, t0, genesis, t0 + tau);
    assert!(
        (at_tau - 2f64.powf(1.0 / std::f64::consts::E)).abs() < 1e-3,
        "tau factor {at_tau}"
    );
    // At five years the factor is within 2% of one: the bar reverts to the law.
    let five = margin_factor(
        work,
        t0,
        genesis,
        t0 + (5.0 * crate::btc::finality::SECONDS_PER_YEAR) as u64,
    );
    assert!((five - 1.0).abs() < 0.02, "five-year factor {five}");
}

#[test]
fn fin_08_the_distance_comes_from_the_final_block() {
    // The best chain crosses a difficulty boundary above the final block, so
    // the tip's target is four times harder than the block's. The bar must
    // still read the block's stored header: a bar built from the tip would sit
    // about three times higher and would hold the block.
    let count = DIFFICULTY_PERIOD as usize;
    let now = CHECKPOINT_TIME as u64 + 366 * 86_400;
    let mut run = extend(&checkpoint(), count - 1, 1);
    let last = *run.last().expect("headers");
    let params = mainnet_params();
    let bits = crate::btc::validation::expected_bits(
        CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD,
        last.time + 1,
        &last,
        Some(&checkpoint()),
        last.bits,
        &params,
    )
    .expect("the boundary has its period start");
    // One clamped quarter timespan makes the relaxed target exactly four times
    // harder. The library would wrap it modulo 2^256.
    assert_eq!(bits.to_consensus(), 0x201f_ffff);
    let boundary = mine_with_bits(last.block_hash(), last.time + 1, 2, bits.to_consensus());
    run.push(boundary);
    let received = (count as u64 - 1) * block_work_u64()
        + low_u64(U256::from_be_bytes(
            boundary.target().to_work().to_be_bytes(),
        ));

    let core = core_at_depth_with(100, scale_for(now, received));
    let accepted = expect_accepted(&core, &run, Some(now));
    assert_eq!(accepted, count);
    // The tip is four times harder, and the bar is the block's, so it passes.
    assert_eq!(
        final_block(&core).height,
        CHECKPOINT_HEIGHT + count as u64 - 100
    );
}

// ── FIN-09: the effective clock ───────────────────────────────────────────

#[test]
fn fin_09_a_forward_clock_raises_the_caller_clock_mark() {
    let core = testnet_core(100);
    let now = clock_after(5);
    grow_at(&core, 5, now, 1);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(now));
}

#[test]
fn fin_09_a_later_forward_clock_raises_the_caller_clock_mark() {
    let core = testnet_core(100);
    let first = clock_after(5);
    grow_at(&core, 5, first, 1);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(first));

    // A second clock, later than the first, must raise the mark again. A guard
    // that only accepts the first clock, or only an equal one, fails here.
    let second = first + 1_000;
    grow_at(&core, 1, second, 2);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(second));
}

#[test]
fn fin_09_a_backward_clock_does_not_lower_it() {
    let core = testnet_core(100);
    let now = clock_after(5);
    grow_at(&core, 5, now, 1);
    let high = core
        .state()
        .expect("state")
        .caller_clock_mark
        .expect("a clock");
    // A clock far below the stored mark: the mark holds.
    grow_at(&core, 1, CHECKPOINT_TIME as u64, 2);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(high));
}

#[test]
fn fin_09_the_chain_time_is_the_median_of_the_window() {
    // Eleven rows make the chain time the sixth smallest of the last eleven
    // header times. The bar sits exactly at the received work when read at
    // that median, so the block advances only if the median is used. It is
    // also above the received work when read at the tip time, so a bar built
    // from the tip would hold the block.
    let anchor = checkpoint();
    let count = crate::MEDIAN_TIME_PAST;
    let median_time = CHECKPOINT_TIME as u64 + count as u64 / 2 + 1;
    let tip_time = CHECKPOINT_TIME as u64 + count as u64;
    let received = count as u64 * block_work_u64();
    let scale = scale_for_header(&anchor, median_time, received);

    // The tip-time bar is strictly above the received work, so it would fail.
    assert!(
        bar(
            u64::from(anchor.time),
            anchor.target().to_work(),
            genesis_time(),
            tip_time,
            scale,
        ) > U256::from(received)
    );

    let core = core_at_depth_with(2, scale);
    grow_at(&core, count, CHECKPOINT_TIME as u64, 1);

    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    // The chain time floors the bar; it does not become the stored mark.
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(CHECKPOINT_TIME as u64)
    );
}

#[test]
fn fin_09_a_backward_clock_keeps_the_bar_on_the_caller_clock_mark() {
    // Step one raises the caller-clock mark without moving the block: the bar
    // sits one unit above the five blocks that arrive.
    let anchor = checkpoint();
    let first_now = CHECKPOINT_TIME as u64 + 1_000;
    let wanted = 6 * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for_header(&anchor, first_now, wanted));
    grow_clockless(&core, 4, 1);
    grow_at(&core, 1, first_now, 2);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(first_now)
    );

    // A backward clock: the six blocks that arrive would clear a bar read at
    // the raw clock. The stored mark must decide, so the block stays.
    grow_at(&core, 1, CHECKPOINT_TIME as u64 + 10, 3);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(first_now)
    );
}

#[test]
fn fin_09_the_chain_time_floors_the_bar_on_a_short_chain() {
    // The caller's clock is the block's own time, so a bar built from it would
    // be zero. Five rows are fewer than the 11-row window, so the chain time
    // is the tip's own time, five seconds later, and the bar must use it.
    let anchor = checkpoint();
    let tip_time = CHECKPOINT_TIME as u64 + 5;
    let wanted = 5 * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for_header(&anchor, tip_time, wanted));
    grow_at(&core, 5, CHECKPOINT_TIME as u64, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    // The chain time floored the bar, but only the caller's clock is stored.
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(CHECKPOINT_TIME as u64)
    );
}

#[test]
fn fin_09_the_trusted_call_leaves_the_clock_alone() {
    let core = testnet_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let high = core.state().expect("state").caller_clock_mark;
    trust(&core);
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(high.expect("a clock"))
    );
}

// ── FIN-10: the automatic advance ─────────────────────────────────────────

#[test]
fn fin_10_one_above_the_depth_advances() {
    let core = testnet_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize + 1, clock_after(101), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 1);
}

#[test]
fn fin_10_at_the_depth_does_not_advance() {
    let core = testnet_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

#[test]
fn fin_10_no_clock_does_not_advance() {
    let core = testnet_core(2);
    grow_clockless(&core, 10, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    // A clockless submission after a clocked one does not move it either.
    grow_at(&core, 10, clock_after(10), 1);
    let moved = final_block(&core).height;
    grow_clockless(&core, 5, 2);
    assert_eq!(final_block(&core).height, moved);
}

#[test]
fn fin_10_a_short_chain_keeps_its_block() {
    let count = 10usize;
    let now = clock_after(count);
    let wanted = count as u64 * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for(now, wanted));
    let before = stored_rows(&core);
    grow_at(&core, count, now, 1);

    // The block stays, and the submission kept every header it stored.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    let after = stored_rows(&core);
    assert_eq!(after.len(), before.len() + count);
    // The clock rose even though the bar failed.
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(now));
}

// ── the machine ────────────────────────────────────────────────────────────

const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/bitcoin_finality.txt"
);

/// The confirmation depth of the machine: small, so the 12-row fixture can
/// reach the target.
const MACHINE_DEPTH: u64 = 2;

/// The fixed clock the machine's submissions can carry. It sits above the
/// fixture's tip times, so the chain time does not decide alone.
fn machine_now() -> u64 {
    CHECKPOINT_TIME as u64 + 120
}

/// The bar scale of the machine: three blocks of fixture work at the machine's
/// clock. A batch of three blocks or more clears it at that clock, a shorter
/// one does not, and a clock several minutes later lifts it out of reach, so
/// both branches of the comparison are reachable.
fn machine_scale() -> f64 {
    scale_for_header(&checkpoint(), machine_now(), 3 * block_work_u64())
}

/// The chain model plus the Bitcoin finality dimensions.
#[derive(Clone, Debug)]
struct FinalityModel {
    chain: HeaderModel,
    mark_height: u64,
    mark_hash: BlockHash,
    caller_clock_mark: Option<u64>,
    /// The bar scale of the system under test.
    scale: f64,
    last: FinalityPrediction,
}

impl FinalityModel {
    fn new(chain: HeaderModel) -> Self {
        let last = FinalityPrediction::Chain(chain.last.clone());
        let mark_hash = chain.universe.genesis.block_hash();
        Self {
            chain,
            mark_height: CHECKPOINT_HEIGHT,
            mark_hash,
            caller_clock_mark: None,
            scale: machine_scale(),
            last,
        }
    }

    /// The chain time at the best tip: the median of the last 11 header times,
    /// or the tip's own time when the window is not fully stored.
    fn chain_time(&self) -> u64 {
        let tip = self.chain.tip();
        if tip < CHECKPOINT_HEIGHT + 10 {
            return u64::from(self.chain.chain_row(self.chain.best_fork, tip).0.time);
        }
        let mut times = [0u32; crate::MEDIAN_TIME_PAST];
        for (offset, slot) in times.iter_mut().enumerate() {
            *slot = self
                .chain
                .chain_row(self.chain.best_fork, tip - offset as u64)
                .0
                .time;
        }
        times.sort_unstable();
        u64::from(times[times.len() / 2])
    }

    /// The stored block at `height`.
    fn stored_block(&self, height: u64) -> BtcFinalBlock {
        let (header, _) = self.chain.chain_row(self.chain.best_fork, height);
        BtcFinalBlock {
            height,
            hash: header.block_hash(),
            time: u64::from(header.time),
        }
    }

    /// The cumulative work from the block to the best tip.
    fn received_work(&self) -> Work {
        let tip = self.chain.tip();
        let (_, from) = self.chain.chain_row(self.chain.best_fork, self.mark_height);
        let (_, to) = self.chain.chain_row(self.chain.best_fork, tip);
        to - from
    }

    /// Move the block and trim every fork that excludes it.
    fn advance_block(&mut self, height: u64) {
        self.mark_height = height;
        self.mark_hash = self
            .chain
            .chain_block(self.chain.best_fork, height)
            .expect("the target is on the best chain");
        self.chain.trim_forks(height, self.mark_hash);
    }

    /// The automatic advance: the clock, then the target, then the bar.
    fn advance(&mut self, now: u64) {
        let tip = self.chain.tip();
        let effective = now
            .max(self.caller_clock_mark.unwrap_or(0))
            .max(self.chain_time());
        if self.caller_clock_mark.is_none_or(|seen| now > seen) {
            self.caller_clock_mark = Some(now);
        }

        let target = tip.saturating_sub(MACHINE_DEPTH).max(CHECKPOINT_HEIGHT);
        if target <= self.mark_height {
            return;
        }
        let (anchor, _) = self.chain.chain_row(self.chain.best_fork, self.mark_height);
        let expected = bar(
            u64::from(anchor.time),
            anchor.target().to_work(),
            genesis_time(),
            effective,
            self.scale,
        );
        let received = self.received_work();
        if U256::from_be_bytes(received.to_be_bytes()) < expected {
            return;
        }
        self.advance_block(target);
    }

    /// Apply one submission, with the fork gate and the advance.
    fn submit(mut self, batch: &[usize], now: Option<u64>) -> Self {
        if let Some((fork, height)) = self.first_new_parent(batch)
            && (height < self.mark_height
                || !self.chain.contains(fork, self.mark_height, self.mark_hash))
        {
            self.last = FinalityPrediction::ForkBelowFinalized {
                fork: height + 1,
                finalized: self.mark_height,
            };
            return self;
        }
        self.chain.submit(batch);
        let connected = matches!(self.chain.last, HeaderPrediction::Connected { .. });
        self.last = FinalityPrediction::Chain(self.chain.last.clone());
        if connected && let Some(now) = now {
            self.advance(now);
        }
        self
    }

    /// Apply the trusted advance.
    fn trust(mut self) -> Self {
        let target = self
            .chain
            .tip()
            .saturating_sub(MACHINE_DEPTH)
            .max(CHECKPOINT_HEIGHT);
        if target > self.mark_height {
            self.advance_block(target);
        }
        self.last = FinalityPrediction::Trusted(self.stored_block(self.mark_height));
        self
    }

    /// The `(fork, height)` of the parent of the first new header in a batch.
    fn first_new_parent(&self, batch: &[usize]) -> Option<(u64, u64)> {
        let headers: Vec<BitcoinHeader> = batch
            .iter()
            .map(|&i| self.chain.universe.headers[i])
            .collect();
        let start = headers
            .iter()
            .position(|header| self.chain.locate(header.block_hash()).is_none())?;
        let parent_hash = if start == 0 {
            headers[0].prev_blockhash
        } else {
            headers[start - 1].block_hash()
        };
        self.chain.locate(parent_hash)
    }
}

/// What the model expects one action to do.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FinalityPrediction {
    Chain(HeaderPrediction),
    ForkBelowFinalized { fork: u64, finalized: u64 },
    Trusted(BtcFinalBlock),
}

#[derive(Clone, Debug)]
enum FinalityAction {
    Submit { batch: Vec<usize>, now: Option<u64> },
    Trust,
}

#[derive(Clone, Debug)]
struct FinalityTransition {
    action: FinalityAction,
}

struct FinalityMachine;

impl ReferenceStateMachine for FinalityMachine {
    type State = FinalityModel;
    type Transition = FinalityTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let universe = header_universe();
        Just(FinalityModel::new(HeaderModel::new(universe))).boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let batches = state.chain.universe.batches.clone();
        // The clock varies over the fixture's times. A draw can be ahead of the
        // chain, behind its own tip time (the chain floor), or behind the
        // stored caller-clock mark (the backward clock).
        let clock = prop_oneof![
            2 => Just(None),
            3 => Just(Some(machine_now())),
            3 => (CHECKPOINT_TIME as u64..CHECKPOINT_TIME as u64 + 900).prop_map(Some),
        ];
        let submit = (0..batches.len(), clock).prop_map(move |(i, now)| FinalityTransition {
            action: FinalityAction::Submit {
                batch: batches[i].clone(),
                now,
            },
        });
        prop_oneof![5 => submit, 2 => Just(FinalityTransition { action: FinalityAction::Trust })]
            .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match &transition.action {
            FinalityAction::Submit { batch, now } => state = state.submit(batch, *now),
            FinalityAction::Trust => state = state.trust(),
        }
        state
    }
}

impl StateMachineTest for FinalityMachine {
    type SystemUnderTest = HeaderSut;
    type Reference = FinalityMachine;

    fn init_test(model: &FinalityModel) -> HeaderSut {
        let config = Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_bar_scale(model.scale)
            .with_final_confirmations(MACHINE_DEPTH)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, model.chain.universe.genesis)]);
        let core = Core::new(config).expect("in-memory store");
        core.store_coinbase(
            CHECKPOINT_HEIGHT,
            model.chain.universe.genesis.block_hash(),
            &model.chain.universe.coinbase,
            &model.chain.universe.coinbase_proof,
        )
        .expect("store the canonical coinbase");
        let last_work = work(&core);
        HeaderSut { core, last_work }
    }

    fn apply(
        mut sut: HeaderSut,
        model: &FinalityModel,
        transition: FinalityTransition,
    ) -> HeaderSut {
        let headers: Vec<BitcoinHeader> = match &transition.action {
            FinalityAction::Submit { batch, .. } => batch
                .iter()
                .map(|&i| model.chain.universe.headers[i])
                .collect(),
            FinalityAction::Trust => Vec::new(),
        };
        let before = sut.core.state().expect("state");
        let outcome = match &transition.action {
            FinalityAction::Submit { now, .. } => sut.core.apply(Action::SubmitBitcoinHeaders {
                headers: &headers,
                now: *now,
            }),
            FinalityAction::Trust => sut.core.apply(Action::TrustBestChain),
        };
        let after = sut.core.state().expect("state");
        assert_finality_outcome(&model.last, &outcome, &before, &after);
        sut.last_work = work(&sut.core);
        sut
    }

    fn check_invariants(sut: &HeaderSut, model: &FinalityModel) {
        check_chain_invariants(sut, &model.chain);

        let state = sut.core.state().expect("state");
        let (block_header, _) = model
            .chain
            .chain_row(model.chain.best_fork, model.mark_height);
        assert_eq!(
            state.btc_final,
            Some(BtcFinalBlock {
                height: model.mark_height,
                hash: model.mark_hash,
                time: u64::from(block_header.time),
            }),
            "the Bitcoin final block diverged"
        );
        assert!(
            model
                .chain
                .contains(model.chain.best_fork, model.mark_height, model.mark_hash),
            "the best chain lost the Bitcoin final block"
        );
        assert_eq!(
            state.caller_clock_mark, model.caller_clock_mark,
            "the caller-clock mark diverged"
        );
        assert!(
            sut.core
                .coinbase_at(CHECKPOINT_HEIGHT)
                .expect("read")
                .is_some(),
            "a step dropped the canonical coinbase"
        );
    }
}

fn assert_finality_outcome(
    prediction: &FinalityPrediction,
    outcome: &Result<Outcome, Error>,
    before: &CoreState,
    after: &CoreState,
) {
    match prediction {
        FinalityPrediction::Chain(chain) => assert_outcome(chain, outcome, before, after),
        FinalityPrediction::ForkBelowFinalized { fork, finalized } => match outcome {
            Err(Error::ForkBelowFinalized {
                fork: got_fork,
                finalized: got_block,
            }) => {
                assert_eq!((*got_fork, *got_block), (*fork, *finalized));
                assert_eq!(before, after, "a refused fork changed the store");
            }
            other => panic!("expected ForkBelowFinalized, got {other:?}"),
        },
        FinalityPrediction::Trusted(expected) => match outcome {
            Ok(Outcome::FinalMarkTrusted(got)) => {
                assert_eq!(got, expected, "the trusted advance diverged");
            }
            other => panic!("expected FinalMarkTrusted, got {other:?}"),
        },
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(64),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(REGRESSION_FILE))),
        .. ProptestConfig::default()
    })]

    /// FIN-00 to FIN-10 over delivery sequences: submissions with and without a
    /// clock, and trusted advances. The model predicts the block, the
    /// caller-clock mark, the surviving rows, the canonical chain, `CoreState`
    /// and the exact error.
    #[test]
    fn bitcoin_finality_machine_matches_the_spec(sequential 1..24 => FinalityMachine);
}
