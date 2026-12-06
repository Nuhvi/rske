//! Executable specification for the `bitcoin-finality` capability.
//!
//! One test group per requirement, `fin_00_...` to `fin_10_...`. Every test
//! carries its requirement ID and the spec scenario names it proves. Every
//! state change goes through [`Core::apply`] with the production validation
//! flags. The test seams are the confirmation depth, the bar scale, and the
//! relaxed proof-of-work limit: a synthetic chain does almost no work, so a
//! scenario that needs the bar to pass scales the real bar down to a chosen
//! work. The law, the anchor and the decay stay real.
//!
//! **The trigger.** A submission that carries a clock advances the final block. Each
//! scenario builds its chain in one clocked batch, so the advance runs exactly
//! once, at the batch tip. `grow_clockless` is the control: the same batch with
//! no clock moves nothing.
//!
//! Boundaries covered here: the depth at, below and above the final block, and the
//! depth 0 and 50; the received work at the bar and one unit below, and a zero
//! bar; the estimate at a zero window, at one second, at genesis and at
//! saturation; the open refusing a pre-2014 final block; the margin above, at
//! and below a distance of one, at the
//! 2.6-year weight and at five years, and from the final block's own header across a
//! difficulty boundary; the effective clock with 10 rows and with 11, the bar
//! on the caller-clock mark and on the chain time; the fork gate at the final block,
//! above it, on a stored fork and on a fork of a fork; the pruning of a dead
//! fork and the retention of a fork above the final block; and coinbase
//! retention across a move.
//!
//! The generated history model and the Bitcoin state machine live in
//! `state_machine/`; this file owns the deterministic FIN scenarios.
//!
//! Run just this capability's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::bitcoin_finality
//! cargo test -p rsk-core --lib specs::state_machine
//! ```

use alloy_primitives::U256;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;

use super::support::{
    BAR_SCALE, CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, History, chain_config,
    coinbase_fixture, core_from_history, expect_accepted, expect_err, genesis_time, mainnet_params,
    mainnet_spec_config, mainnet_zero_bar_core, mine, mine_with_bits, testnet_spec_config,
};
use crate::btc::finality::{
    HASHRATE_FIT_START, bar, estimated_work, margin_factor, median_hashrate,
};
use crate::store::CoinbaseRow;
use crate::{
    Action, BtcFinalBlock, COINBASE_MATURITY, Clockless, CoinbaseTag, Core, DIFFICULTY_PERIOD,
    Error, Outcome,
};

// ══════════════════════════════════════════════════════════════════════════════
// Scenario tests (FIN-00 to FIN-10)
//
// Each test seeds only the chain it needs and asserts the concrete contract.
// The `Scenarios:` lines in the docstrings name the spec scenarios each test
// proves; multi-scenario tests carry `// Scenario:` markers. The shared
// generated model and the Bitcoin machine live in `state_machine/`.
// ══════════════════════════════════════════════════════════════════════════════

// ── fixtures ────────────────────────────────────────────────────────────────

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

/// `count` contiguous headers above `parent`, not mined.
///
/// Seeded history rows are never submitted, so they do not need proof of work.
/// Use this for the setup of a scenario; use [`extend`] for headers that the
/// test actually submits.
fn seeded_contiguous(parent: BitcoinHeader, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let mut out = Vec::with_capacity(count);
    let mut prev = parent;
    for offset in 0..count {
        let mut header =
            super::support::header_with(prev.block_hash(), prev.time.saturating_add(1), EASY_BITS);
        header.nonce = tag.wrapping_add(offset as u32);
        out.push(header);
        prev = header;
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

/// A mainnet core at the given confirmation depth, with the fixture bar scale.
fn core_at_depth(depth: u64) -> Core {
    core_at_depth_with(depth, BAR_SCALE)
}

/// A mainnet core with an explicit bar scale.
fn core_at_depth_with(depth: u64, scale: f64) -> Core {
    Core::try_new(
        mainnet_spec_config()
            .with_bar_scale(scale)
            .with_final_confirmations(depth)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store")
}

/// A mainnet core with the bar forced to zero, so the depth alone decides.
fn zero_bar_core(depth: u64) -> Core {
    mainnet_zero_bar_core(&[(CHECKPOINT_HEIGHT, checkpoint())], depth)
}

/// A testnet core for the two network-specific scenarios.
fn testnet_core(depth: u64) -> Core {
    Core::try_new(
        testnet_spec_config()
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

/// Submit `count` headers above the tip with no clock: the final block never moves.
///
/// This drives the low-level action from a clocked core so a scenario can build
/// a chain before an explicit advance. The public clockless path is the
/// separate [`Core<Clockless>`](crate::Core) type; a clocked core cannot be
/// handed a clockless submission through the public API.
fn grow_clockless(core: &Core, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let tip = canonical(core, core.tip_height().expect("read").expect("tip"));
    let run = extend(&tip, count, tag);
    expect_accepted(core, &run, None);
    run
}

/// Apply the trusted advance.
fn trust(core: &Core) -> BtcFinalBlock {
    match core.apply(Action::TrustBestChain).expect("apply") {
        Outcome::FinalBlockTrusted(block) => block,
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

/// Reopen the stored state with a checkpoint set, keeping the handle even when
/// the open is refused.
fn reopened_in_place(
    core: Core,
    checkpoints: &[(u64, BitcoinHeader)],
) -> (Core, Result<(), Error>) {
    let config = mainnet_spec_config().with_checkpoints(checkpoints);
    core.reopen_with(config)
}

/// Reopen the stored state with a checkpoint set. The open must already hold
/// every entry at or below the tip.
fn reopened(core: Core, checkpoints: &[(u64, BitcoinHeader)]) -> Result<Core, Error> {
    let (next, result) = reopened_in_place(core, checkpoints);
    result.map(|()| next)
}

// ── FIN-00: the final block ────────────────────────────────────────────────

/// FIN-00: the final block is a stored identity.
///
/// Scenarios: Read, Fresh store, Block time. The height, hash and header time
/// agree with the trusted checkpoint, and the convenience readers agree with
/// the final block.
#[test]
fn fin_00_the_block_is_a_stored_identity() {
    let core = core_at_depth(100);
    let block = final_block(&core);
    let header = canonical(&core, CHECKPOINT_HEIGHT);

    // Scenario: Fresh store
    assert_eq!(block.height, CHECKPOINT_HEIGHT);
    assert_eq!(block.hash, header.block_hash());
    // Scenario: Block time
    assert_eq!(block.time, u64::from(header.time));
    // The read agrees.
    assert_eq!(
        block,
        core.btc_final_block().expect("read").expect("a block")
    );
    // The height reader agrees.
    assert_eq!(
        core.btc_final_block().expect("read").map(|b| b.height),
        Some(block.height)
    );
}

/// FIN-00: a reopen with the same checkpoint set keeps the final block.
///
/// Scenario: Reopen. The open compares the set but writes no new block.
#[test]
fn fin_00_a_reopen_keeps_the_block() {
    let core = core_at_depth(100);
    let block = final_block(&core);
    let again = reopened(core, &[(CHECKPOINT_HEIGHT, checkpoint())]).expect("reopen");
    assert_eq!(final_block(&again), block);
}

/// FIN-00: a target at the final block does not move it.
///
/// Scenario: Target at the final block (FIN-03). The FIN-00 lower-target case is
/// covered by `fin_03_a_target_below_the_block_does_not_move_it`.
#[test]
fn fin_00_a_target_at_the_block_does_not_move_the_block() {
    // A zero bar, so only the target can hold the final block. The tip is exactly the
    // depth above the final block: the target is the final block itself.
    let core = zero_bar_core(100);
    grow_at(&core, 100, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

/// FIN-00: a move keeps every canonical header row.
///
/// Scenarios: Canonical rows stay, The final block is stored (FIN-00). The coinbase
/// half of the row-retention rule is in `fin_05_a_coinbase_survives_the_move`.
#[test]
fn fin_00_a_move_keeps_the_canonical_rows() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 8);
    // Scenario: The final block is stored
    assert_eq!(
        core.header_at(block.height)
            .expect("read")
            .expect("the final block is stored")
            .block_hash(),
        block.hash
    );
    // Scenario: Canonical rows stay
    for height in CHECKPOINT_HEIGHT..=CHECKPOINT_HEIGHT + 10 {
        assert!(
            core.header_at(height).expect("read").is_some(),
            "height {height} was dropped"
        );
    }
}

// ── FIN-01: open ───────────────────────────────────────────────────────────

/// FIN-01: adoption raises the final block to the new trusted checkpoint.
///
/// Scenario: Adopted checkpoint. The configured suffix is already on the best
/// chain, so the open adopts it and the final block becomes the adopted checkpoint.
#[test]
fn fin_01_an_adopted_checkpoint_raises_the_final_block() {
    let anchor = checkpoint();
    let trunk = extend(&anchor, DIFFICULTY_PERIOD as usize, 1);
    let boundary = *trunk.last().expect("a boundary");
    let boundary_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let history = History::trunk(CHECKPOINT_HEIGHT, anchor, &trunk);
    let core = core_from_history(mainnet_spec_config(), &history).expect("seeded core");
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);

    let core = reopened(
        core,
        &[(CHECKPOINT_HEIGHT, anchor), (boundary_height, boundary)],
    )
    .expect("adopt the boundary");
    let block = final_block(&core);
    assert_eq!(block.height, boundary_height);
    assert_eq!(block.hash, boundary.block_hash());
    assert_eq!(block.time, u64::from(boundary.time));
    assert_eq!(
        core.state().expect("state").latest_checkpoint,
        Some(boundary_height)
    );
}

/// FIN-01: a checkpoint at or below the final block is adopted without moving it.
///
/// Scenario: Checkpoint below the final block. The checkpoint is on the best
/// chain below the stored final block, so the open adds it and leaves the final
/// block where it is.
#[test]
fn fin_01_a_checkpoint_below_the_final_block_is_adopted() {
    let anchor = checkpoint();
    let trunk = extend(&anchor, DIFFICULTY_PERIOD as usize + 200, 1);
    let checkpoint_header = trunk[DIFFICULTY_PERIOD as usize - 1];
    let final_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD + 100;
    let final_hash = trunk[DIFFICULTY_PERIOD as usize + 99].block_hash();
    let mut history = History::trunk(CHECKPOINT_HEIGHT, anchor, &trunk);
    history.set_final(final_height, final_hash);
    let core = core_from_history(mainnet_spec_config(), &history).expect("seeded core");
    let before = final_block(&core);
    assert_eq!(before.height, final_height);

    let core = reopened(
        core,
        &[
            (CHECKPOINT_HEIGHT, anchor),
            (CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD, checkpoint_header),
        ],
    )
    .expect("adopt the checkpoint below the final block");
    assert_eq!(final_block(&core), before, "the final block stays");
    assert_eq!(
        core.state().expect("state").latest_checkpoint,
        Some(CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD)
    );
}

/// FIN-01: a checkpoint stored on another chain selects that chain.
///
/// The old best fork is one block longer, but the checkpoint sits on a sibling
/// fork at a period boundary. The open adopts it, switches the best fork to the
/// selected chain, and makes the final block the checkpoint. The old best stays
/// stored and heavier, but it is ineligible.
#[test]
fn fin_01_a_checkpoint_on_another_chain_selects_it() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let boundary_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let best_run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 1, 10);
    let other_run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize, 20);
    let checkpoint = *other_run.last().expect("a checkpoint");

    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    let best_id = history.add_fork(0, CHECKPOINT_HEIGHT, &best_run);
    let other_id = history.add_fork(0, CHECKPOINT_HEIGHT, &other_run);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, best_id, "the longer fork is best");

    let base = mainnet_spec_config()
        .with_final_confirmations(0)
        .with_bar_scale(0.0);
    let checkpoints = [(CHECKPOINT_HEIGHT, first), (boundary_height, checkpoint)];
    let core = core_from_history(base.clone(), &history).expect("seeded core");
    let (core, result) = core.reopen_with(base.clone().with_checkpoints(&checkpoints));
    result.expect("adopt the checkpoint on the sibling chain");

    let state = core.state().expect("state");
    assert_eq!(state.latest_checkpoint, Some(boundary_height));
    assert_eq!(
        state.best_fork,
        Some(other_id),
        "the checkpoint selects its chain"
    );
    assert_eq!(
        core.btc_final_block()
            .expect("read")
            .map(|block| block.height),
        Some(boundary_height),
        "the final block becomes the checkpoint"
    );
    assert_eq!(
        core.header_at(boundary_height)
            .expect("read")
            .map(|header| header.block_hash()),
        Some(checkpoint.block_hash()),
        "the selected chain is canonical at the checkpoint"
    );
    assert_eq!(
        core.locate(&checkpoint.block_hash()).expect("read"),
        Some((other_id, boundary_height))
    );
    // The old best fork diverged at its first height and the new final block
    // excludes it, so the open pruned every one of its rows and the fork.
    let old_tip = *best_run.last().expect("the old best tip");
    assert_eq!(
        core.locate(&old_tip.block_hash()).expect("read"),
        None,
        "the fork excluded by the adopted checkpoint was not pruned"
    );
    assert!(
        !core
            .state()
            .expect("state")
            .forks
            .iter()
            .any(|fork| fork.id == best_id),
        "the pruned fork stayed in the tree"
    );

    // A clocked extension of the selected chain advances the final block.
    let next = mine(checkpoint.block_hash(), checkpoint.time + 1, 9_000);
    assert_eq!(
        expect_accepted(&core, &[next], Some(u64::from(next.time))),
        1
    );
    assert_eq!(
        core.btc_final_block()
            .expect("read")
            .map(|block| block.height),
        Some(boundary_height + 1)
    );

    // The adopted checkpoint reopens: the selected chain is still best.
    let (core, result) = core.reopen_with(base.with_checkpoints(&checkpoints));
    result.expect("the adopted checkpoint reopens");
    assert_eq!(
        core.state().expect("state").latest_checkpoint,
        Some(boundary_height)
    );
    assert_eq!(core.state().expect("state").best_fork, Some(other_id));
}

/// A checkpoint switch must not expose the old chain's cached coinbase tags.
///
/// The open may prune the old chain's header rows, but it keeps coinbase rows
/// and the reads must not surface a stale one. The bulk tag read is the fast
/// path for the coinbase scan and must agree with `coinbase_tag_at`: a row whose
/// block is not canonical is missing, not a tag, so the scanner refetches it
/// instead of using the old chain's tag.
#[test]
fn fin_01_a_checkpoint_switch_does_not_report_stale_coinbase_tags() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let best = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 10, 10);
    let other = seeded_contiguous(first, DIFFICULTY_PERIOD as usize, 20);
    let checkpoint = *other.last().expect("a checkpoint");
    let stale_height = CHECKPOINT_HEIGHT + 5;
    let stale_hash = best[4].block_hash();

    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    let best_id = history.add_fork(0, CHECKPOINT_HEIGHT, &best);
    let other_id = history.add_fork(0, CHECKPOINT_HEIGHT, &other);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, best_id, "the longer fork is best");

    let base = chain_config();
    let core = core_from_history(base.clone(), &history).expect("seeded core");
    // Written through the store seam: the tag read checks the canonical hash,
    // not the proof, so the row only needs the right block hash and tag.
    {
        let txn = core.store.write().expect("write");
        txn.put_coinbase(
            stale_height,
            CoinbaseRow {
                block_hash: stale_hash.to_byte_array(),
                merkle_block: Vec::new(),
                coinbase: Vec::new(),
                tag: Some([7; 32]),
            },
        )
        .expect("a tag row for the old best chain");
        txn.commit().expect("commit");
    }

    let (core, result) = core.reopen_with(base.with_checkpoints(&[
        (CHECKPOINT_HEIGHT, first),
        (CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD, checkpoint),
    ]));
    result.expect("adopt the checkpoint on the other chain");
    assert_eq!(core.state().expect("state").best_fork, Some(other_id));
    assert!(
        core.store
            .read()
            .expect("read")
            .coinbase_at(stale_height)
            .expect("read")
            .is_some(),
        "the open keeps the row; the reads filter it"
    );

    assert_eq!(
        core.coinbase_tag_at(stale_height).expect("read"),
        CoinbaseTag::Missing,
        "the single read ignores a stale row"
    );
    let bulk: Vec<(u64, CoinbaseTag)> = core
        .coinbase_tags(stale_height, stale_height)
        .expect("read")
        .collect::<Result<_, _>>()
        .expect("read");
    assert_eq!(
        bulk,
        vec![(stale_height, CoinbaseTag::Missing)],
        "the bulk read ignores a stale row"
    );
}

/// FIN-01: a checkpoint whose chain does not contain the final block is
/// refused.
///
/// The checkpoint sits on a sibling fork that diverged below the final block,
/// so adopting it would contradict the block. The open names both heights and
/// changes nothing.
#[test]
fn fin_01_a_checkpoint_that_contradicts_the_final_block_is_refused() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let boundary_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let best_run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 1, 30);
    let other_run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize, 40);
    let checkpoint = *other_run.last().expect("a checkpoint");

    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    let best_id = history.add_fork(0, CHECKPOINT_HEIGHT, &best_run);
    history.add_fork(0, CHECKPOINT_HEIGHT, &other_run);
    history.set_best_heaviest();
    let final_height = CHECKPOINT_HEIGHT + 100;
    let final_hash = history
        .chain_block(best_id, final_height)
        .expect("the final block");

    let base = mainnet_spec_config()
        .with_final_confirmations(0)
        .with_bar_scale(0.0);
    let core = core_from_history(base.clone(), &history).expect("seeded core");
    // A store from before the prune could hold a dead fork below a final block
    // written by a previous advance. Write that legacy state directly so the
    // reopen still has the fork whose checkpoint contradicts the block.
    {
        let txn = core.store.write().expect("write");
        txn.set_final_block(final_height, final_hash)
            .expect("block");
        txn.commit().expect("commit");
    }
    let before = core.state().expect("state");
    let (core, result) = core.reopen_with(
        base.with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (boundary_height, checkpoint)]),
    );
    assert!(
        matches!(
            result,
            Err(Error::CheckpointContradictsFinal { height, finalized })
                if height == boundary_height && finalized == final_height
        ),
        "got {result:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused open changed the store"
    );
}

/// A checkpoint adoption selects the chain, not one fork of that chain.
///
/// `middle` holds the adopted checkpoint, `tip` is a heavier fork of `middle`
/// above the checkpoint, and `best` is the heaviest fork overall but does not
/// contain the checkpoint. Once the checkpoint is adopted, `tip` is the
/// heaviest fork that contains it, so it must become best. Selecting only
/// `middle` leaves a heavier eligible fork and breaks the best-fork invariant.
#[test]
fn fin_01_an_adopted_checkpoint_selects_the_heaviest_fork_that_holds_it() {
    let anchor = checkpoint();
    let middle_length = DIFFICULTY_PERIOD as usize + 20;
    let middle = seeded_contiguous(anchor, middle_length, 10);
    let checkpoint_header = middle[DIFFICULTY_PERIOD as usize - 1];
    let checkpoint_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let best = seeded_contiguous(anchor, DIFFICULTY_PERIOD as usize + 40, 20);
    let middle_tip = *middle.last().expect("a middle tip");
    let middle_tip_height = CHECKPOINT_HEIGHT + middle_length as u64;
    let tail = seeded_contiguous(middle_tip, 10, 30);

    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, anchor)]);
    let best_id = history.add_fork(0, CHECKPOINT_HEIGHT, &best);
    let middle_id = history.add_fork(0, CHECKPOINT_HEIGHT, &middle);
    let tail_id = history.add_fork(middle_id, middle_tip_height, &tail);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, best_id, "the unrelated fork is heaviest");

    let base = chain_config();
    let core = core_from_history(base.clone(), &history).expect("seeded core");
    let (core, result) = core.reopen_with(base.with_checkpoints(&[
        (CHECKPOINT_HEIGHT, anchor),
        (checkpoint_height, checkpoint_header),
    ]));
    result.expect("the adopted checkpoint selects a chain the store holds");

    let state = core.state().expect("state");
    assert_eq!(state.latest_checkpoint, Some(checkpoint_height));
    assert_eq!(
        state.best_fork,
        Some(tail_id),
        "the heaviest fork that holds the checkpoint is best"
    );
    let block = core.btc_final_block().expect("read").expect("a block");
    assert_eq!(block.height, checkpoint_height);
    assert_eq!(block.hash, checkpoint_header.block_hash());
    assert_eq!(
        core.header_at(checkpoint_height)
            .expect("read")
            .map(|header| header.block_hash()),
        Some(checkpoint_header.block_hash()),
        "the checkpoint is canonical"
    );
}

/// FIN-01: a clocked mainnet open refuses a pre-2014 final block.
///
/// Scenario: Pre-2014 checkpoint. The final block is the highest checkpoint on
/// a fresh store, so a 2013 checkpoint would become the anchor. The open refuses
/// it before writing anything.
#[test]
fn fin_01_a_pre_2014_checkpoint_is_refused() {
    let time = (HASHRATE_FIT_START - 86_400) as u32;
    let anchor = mine(BlockHash::all_zeros(), time, 0);
    let err =
        match Core::try_new(mainnet_spec_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, anchor)]))
        {
            Ok(_) => panic!("a pre-2014 mainnet checkpoint must be refused"),
            Err(err) => err,
        };
    assert!(
        matches!(
            err,
            Error::FinalBlockBeforeHashrateFit { height, time: got }
                if height == CHECKPOINT_HEIGHT && got == u64::from(time)
        ),
        "got {err:?}"
    );
}

/// FIN-01: an existing store with a pre-2014 final block is refused at open.
///
/// The invariant covers a legacy or seeded store, not only a fresh one. The
/// final block is already 2013 before the reopen, and the reopen refuses it
/// without moving the block.
#[test]
fn fin_01_an_existing_pre_2014_mark_is_refused() {
    let time = (HASHRATE_FIT_START - 86_400) as u32;
    let anchor = mine(BlockHash::all_zeros(), time, 0);
    let history = History::trunk(CHECKPOINT_HEIGHT, anchor, &[]);
    let core = core_from_history(mainnet_spec_config(), &history).expect("seeded core");

    let (core, result) = reopened_in_place(core, &[(CHECKPOINT_HEIGHT, anchor)]);
    assert!(
        matches!(
            result,
            Err(Error::FinalBlockBeforeHashrateFit { height, time: got })
                if height == CHECKPOINT_HEIGHT && got == u64::from(time)
        ),
        "got {result:?}"
    );
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

/// FIN-01: a clockless mainnet core accepts a pre-2014 final block.
///
/// Scenario: Clockless pre-2014 checkpoint. A clockless core never runs the bar
/// and cannot advance automatically, so the hashrate-fit start does not apply.
#[test]
fn fin_01_a_clockless_pre_2014_checkpoint_is_accepted() {
    let time = (HASHRATE_FIT_START - 86_400) as u32;
    let anchor = mine(BlockHash::all_zeros(), time, 0);
    let core = Core::<Clockless>::try_new_clockless(
        mainnet_spec_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, anchor)]),
    )
    .expect("a clockless core is exempt from the hashrate-fit start");
    assert_eq!(
        core.btc_final_block()
            .expect("read")
            .expect("a final block")
            .height,
        CHECKPOINT_HEIGHT
    );
}

// ── FIN-02: the fork gate ──────────────────────────────────────────────────

/// FIN-02: a new fork at the final block's height is refused.
///
/// Scenario: New fork at the final block. The sibling is checked before storage, so
/// the tree and rows are unchanged.
#[test]
fn fin_02_a_new_fork_at_the_block_is_refused() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A sibling of the final block, at the final block's height.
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

/// FIN-02: a new fork below the final block is refused.
///
/// Scenario: New fork below the final block, above the latest checkpoint. The error
/// names the forkpoint and the final block.
#[test]
fn fin_02_a_new_fork_below_the_block_is_refused() {
    let core = zero_bar_core(2);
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

/// FIN-02: a fork at the final block's height plus one is accepted.
///
/// Scenario: New fork one above the final block. Its parent chain carries the final block,
/// so the gate passes.
#[test]
fn fin_02_a_fork_one_above_the_block_is_accepted() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A sibling of the final block, with the final block on its parent chain.
    let sibling = mine(
        canonical(&core, block.height).block_hash(),
        CHECKPOINT_TIME + 100,
        72,
    );
    let accepted = expect_accepted(&core, &[sibling], Some(clock_after(10)));
    assert_eq!(accepted, 1);
    assert!(core.locate(&sibling.block_hash()).expect("read").is_some());
}

/// FIN-02: an equal-work tip that misses the final block is refused.
///
/// This strengthens the new-fork cases: extending the tie would make it
/// strictly heavier than the best fork, but its chain does not contain the
/// block. The gate must override chainwork. The store is unchanged.
#[test]
fn fin_02_a_tied_tip_below_the_block_is_refused() {
    let anchor = checkpoint();
    let trunk = extend(&anchor, 10, 1);
    let mut history = History::trunk(CHECKPOINT_HEIGHT, anchor, &trunk);

    // A fork from the trunk's fifth row runs to the same tip height. Its work
    // equals the trunk's, so the trunk stays best.
    let fork = extend(&trunk[4], 5, 20);
    let fork_id = history.add_fork(0, CHECKPOINT_HEIGHT + 5, &fork);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, 0);
    assert_eq!(
        history.fork(fork_id).tip_work(),
        history.fork(0).tip_work(),
        "the branch must tie the best fork"
    );

    // The final block sits on the trunk, not on the equal-work fork. Seed the
    // latest checkpoint and then write the higher block directly: this is a
    // store from before the prune, where a dead fork can still sit below the
    // final block and the fork gate must still refuse it.
    let block_height = CHECKPOINT_HEIGHT + 8;
    let block_hash = history
        .chain_block(0, block_height)
        .expect("the trunk block");

    let core = core_from_history(mainnet_spec_config().with_final_confirmations(2), &history)
        .expect("seeded core");
    {
        let txn = core.store.write().expect("write");
        txn.set_final_block(block_height, block_hash)
            .expect("block");
        txn.commit().expect("commit");
    }
    assert_eq!(final_block(&core).height, block_height);
    let before = stored_rows(&core);

    // Extending the fork's tip would be strictly heavier than the trunk, but
    // the fork's chain does not contain the final block.
    let tip = *fork.last().expect("a fork row");
    let extension = mine(tip.block_hash(), tip.time + 1, 40);
    let err = expect_err(&core, &[extension], None);
    assert!(
        matches!(err, Error::ForkBelowFinalized { fork, finalized }
            if fork == CHECKPOINT_HEIGHT + 11 && finalized == block_height),
        "got {err:?}"
    );
    assert_eq!(
        stored_rows(&core),
        before,
        "the refused extension changed the store"
    );
    assert_eq!(core.state().expect("state").best_fork, Some(0));
}

/// FIN-02: the canonical chain extends past the final block.
///
/// Scenario: Canonical chain extends. The canonical forkpoint is below the
/// block, so an ordinary extension of its tip passes the gate and creates no
/// fork.
#[test]
fn fin_02_the_canonical_chain_extends() {
    let core = zero_bar_core(2);
    grow_at(&core, 5, clock_after(5), 1);
    let tip = canonical(&core, CHECKPOINT_HEIGHT + 5);
    let child = mine(tip.block_hash(), tip.time + 1, 2);
    assert_eq!(expect_accepted(&core, &[child], None), 1);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 6)
    );
    assert_eq!(core.state().expect("state").forks.len(), 1);
}

/// FIN-02: a stored fork that contains the final block extends normally.
///
/// Scenario: Stored fork contains the final block. Both the first run and a later
/// extension pass the gate.
#[test]
fn fin_02_a_stored_fork_that_contains_the_block_extends() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // Fork from a height above the final block: the fork contains it.
    let fork = extend(&canonical(&core, block.height + 1), 3, 80);
    let accepted = expect_accepted(&core, &fork, None);
    assert_eq!(accepted, 3);
    // The fork extends without the gate.
    let more = extend(&fork[2], 2, 90);
    let accepted = expect_accepted(&core, &more, None);
    assert_eq!(accepted, 2);
}

/// FIN-02: a fork of a fork above the final block extends.
///
/// Scenario: Fork of a fork above the final block. The gate walks the parent chain,
/// so the grandchild still sees the final block.
#[test]
fn fin_02_a_fork_of_a_fork_above_the_block_extends() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A fork from the canonical tip, then a sibling of the fork's second row:
    // a fork of a fork. The gate walks the parent chain, so both forks contain
    // the final block at the final block's height.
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

/// FIN-02: extending a dead fork below the final block is refused.
///
/// Scenario: Stored fork below the final block. The advance prunes the dead
/// fork's divergent rows and keeps the canonical prefix. A sibling of a kept
/// prefix row is below the final block at its forkpoint and is refused.
#[test]
fn fin_02_a_stored_fork_below_the_block_is_refused() {
    let core = zero_bar_core(2);
    // The root chain: five rows above the checkpoint.
    let root = grow_clockless(&core, 5, 1);
    // A heavier fork from root[2] (height +3): six rows. It wins on work, so
    // the root chain above the divergence becomes a dead fork.
    let fork = extend(&root[2], 6, 20);
    expect_accepted(&core, &fork, None);
    assert_ne!(core.best_fork().expect("read"), Some(0));

    // A clocked submission advances along the new best chain and prunes the
    // dead fork above its canonical prefix.
    let more = extend(&fork[5], 1, 1);
    expect_accepted(&core, &more, Some(clock_after(10)));
    let block = final_block(&core);
    assert!(
        block.height > CHECKPOINT_HEIGHT + 3,
        "the final block is above the dead fork's tip"
    );

    assert!(
        core.locate(&root[2].block_hash()).expect("read").is_some(),
        "the canonical prefix stays"
    );
    assert_eq!(
        core.locate(&root[4].block_hash()).expect("read"),
        None,
        "the dead fork above the prefix was pruned"
    );

    // A sibling of a kept prefix row: its parent is below the final block.
    let sibling = mine(root[2].block_hash(), root[2].time + 1, 55);
    let err = expect_err(&core, &[sibling], None);
    assert!(
        matches!(err, Error::ForkBelowFinalized { .. }),
        "got {err:?}"
    );
}

/// FIN-02: the latest checkpoint is checked before the finality gate.
///
/// Scenario: Checkpoint latest precedence. The forkpoint is below the latest checkpoint,
/// so the error is `ForkBelowCheckpoint`, not `ForkBelowFinalized`.
#[test]
fn fin_02_the_latest_checkpoint_wins() {
    // Two entries: the first is a stored row below the latest checkpoint.
    let core = mainnet_zero_bar_core(
        &[
            (CHECKPOINT_HEIGHT, checkpoint()),
            (
                CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD,
                mine(checkpoint().block_hash(), CHECKPOINT_TIME + 1, 1),
            ),
        ],
        2,
    );
    // A sibling of the lower entry: its forkpoint is below the latest checkpoint.
    let below = mine(checkpoint().block_hash(), CHECKPOINT_TIME + 500, 99);
    let err = expect_err(&core, &[below], None);
    assert!(
        matches!(err, Error::ForkBelowCheckpoint { checkpoint, .. }
            if checkpoint == CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD),
        "got {err:?}"
    );
}

// ── FIN-03: the confirmation depth ─────────────────────────────────────────
//
// The at-the-depth target is observable through the automatic advance:
// `fin_10_one_above_the_depth_advances` uses depth 100 with a tip 101 above
// the final block, so the target is the final block one above the old final block.

/// FIN-03: depth zero names the tip.
///
/// Scenario: Depth zero. The automatic advance targets the tip itself.
#[test]
fn fin_03_the_depth_names_the_target() {
    let core = zero_bar_core(0);
    grow_at(&core, 10, clock_after(10), 1);
    // Depth 0 names the tip.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 10);
}

/// FIN-03: depth 50 names the final block 50 below the tip.
///
/// Scenario: Depth below the coinbase maturity. The configured depth is used
/// even when it is below `COINBASE_MATURITY`.
#[test]
fn fin_03_a_depth_below_the_coinbase_maturity() {
    let core = zero_bar_core(50);
    grow_at(&core, 100, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 50);
}

/// FIN-03: a depth above the chain saturates at the first stored height.
///
/// Scenario: Saturation. Fewer blocks than the depth leaves the final block at the
/// checkpoint.
#[test]
fn fin_03_the_target_saturates_at_the_first_stored_height() {
    let core = zero_bar_core(COINBASE_MATURITY);
    // Fewer blocks than the depth: the target is the first stored height,
    // which is the final block itself.
    grow_at(&core, 5, clock_after(5), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

/// FIN-03: a target below the final block does not move it.
///
/// Scenario: Lower target (FIN-00), Target below the final block (FIN-03). A tip 99
/// above the final block with depth 100 names a height below the final block. The
/// at-the-block case is in
/// `fin_00_a_target_at_the_block_does_not_move_the_block`.
#[test]
fn fin_03_a_target_below_the_block_does_not_move_it() {
    let core = zero_bar_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize - 1, clock_after(99), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

// ── FIN-04: trust best chain ───────────────────────────────────────────────

/// FIN-04: the trusted call advances without the bar.
///
/// Scenarios: Advance (FIN-04), Idempotent (FIN-05). The fixture's bar is far
/// above the synthetic chain, so only the trusted call can move the final block; a
/// second call at the same tip is a no-op.
#[test]
fn fin_04_the_trusted_call_advances_without_the_bar() {
    // `BAR_SCALE` puts the bar far above a synthetic chain, so a submission
    // never advances here. The trusted call ignores the bar.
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

/// FIN-04: the trusted call needs no clock and does nothing below the depth.
///
/// Scenarios: Target at or below the final block, No clock. A depth larger than the
/// chain saturates at the checkpoint and returns it.
#[test]
fn fin_04_the_trusted_call_takes_no_clock() {
    let core = core_at_depth(100);
    // Nothing but the call: no clock, and the depth is larger than the chain.
    let returned = trust(&core);
    assert_eq!(returned.height, CHECKPOINT_HEIGHT);
}

/// FIN-04: the trusted call keeps a block when the tip is below the depth.
///
/// Scenario: Target at or below the final block. A 90-block tip with depth 100
/// saturates at the checkpoint, so the call returns the final block.
#[test]
fn fin_04_the_trusted_call_keeps_a_block_below_the_depth() {
    let core = zero_bar_core(100);
    grow_clockless(&core, 90, 1);
    let block = final_block(&core);
    assert_eq!(trust(&core), block);
    assert_eq!(final_block(&core), block);
}

/// FIN-04: the trusted call advances on testnet.
///
/// Scenario: Testnet. The zero bar does not affect the trusted path.
#[test]
fn fin_04_the_trusted_call_works_on_testnet() {
    let core = testnet_core(2);
    grow_clockless(&core, 10, 1);
    assert_eq!(trust(&core).height, CHECKPOINT_HEIGHT + 8);
}

// ── FIN-05: the advance ────────────────────────────────────────────────────

/// FIN-05: a move prunes a dead fork at its first divergence.
///
/// Scenarios: Advance, Forks pruned at the divergence. The dead fork loses
/// every row and is removed; canonical rows stay.
#[test]
fn fin_05_a_move_prunes_a_dead_fork() {
    let core = zero_bar_core(2);
    grow_clockless(&core, 10, 1);
    // A dead fork from height +5, five rows to +9.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 4), 5, 30);
    expect_accepted(&core, &fork, None);
    assert!(core.locate(&fork[0].block_hash()).expect("read").is_some());

    // One more canonical block at a clock: the tip is +11 and the final block +9.
    let more = extend(&canonical(&core, CHECKPOINT_HEIGHT + 10), 1, 1);
    expect_accepted(&core, &more, Some(clock_after(11)));
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    // Every row of the fork is gone: it diverged at its first height.
    assert_eq!(
        core.locate(&fork[0].block_hash()).expect("read"),
        None,
        "the dead fork survived the move"
    );
    assert_eq!(core.locate(&fork[4].block_hash()).expect("read"), None);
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

    // A header of the pruned fork is no longer a known ancestor.
    let dead_child = mine(fork[4].block_hash(), fork[4].time + 1, 31);
    let err = core
        .submit_bitcoin_headers(&[dead_child], clock_after(12))
        .expect_err("a pruned fork cannot be extended");
    assert!(
        matches!(err, Error::UnknownAncestor(hash) if hash == fork[4].block_hash()),
        "got {err:?}"
    );
}

/// FIN-05: the trusted call prunes a dead fork too.
///
/// The automatic and trusted advances share the prune, so a clockless core
/// cannot keep a fork the block excluded.
#[test]
fn fin_05_the_trusted_call_prunes_a_dead_fork() {
    let core = zero_bar_core(0);
    grow_clockless(&core, 10, 1);
    // A dead fork from height +5 to +9, below the new block at +10.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 4), 5, 30);
    expect_accepted(&core, &fork, None);
    assert!(core.locate(&fork[0].block_hash()).expect("read").is_some());

    let block = trust(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 10);
    assert_eq!(
        core.locate(&fork[0].block_hash()).expect("read"),
        None,
        "the trusted advance kept the dead fork"
    );
    assert_eq!(core.locate(&fork[4].block_hash()).expect("read"), None);
    assert_eq!(core.state().expect("state").forks.len(), 1);
}

/// FIN-05: an open prunes a dead fork left by a store that predates the prune.
///
/// The block is written directly after seeding, so the store starts in the
/// shape an older session could leave. The open must remove the excluded fork
/// before it validates and commits, but keep every canonical row.
#[test]
fn fin_05_an_open_prunes_a_legacy_dead_fork() {
    let anchor = checkpoint();
    let trunk = seeded_contiguous(anchor, 10, 10);
    let mut history = History::trunk(CHECKPOINT_HEIGHT, anchor, &trunk);
    // A dead fork from trunk[4] (height +5), three rows to +8. It stays
    // lighter than the trunk but reaches the final block's height.
    let fork = seeded_contiguous(trunk[4], 3, 20);
    let fork_id = history.add_fork(0, CHECKPOINT_HEIGHT + 5, &fork);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, 0, "the trunk is still best");

    let config = mainnet_spec_config()
        .with_final_confirmations(2)
        .with_checkpoints(&[(CHECKPOINT_HEIGHT, anchor)]);
    let core = core_from_history(config.clone(), &history).expect("seeded core");
    let final_height = CHECKPOINT_HEIGHT + 8;
    let final_hash = trunk[7].block_hash();
    {
        let txn = core.store.write().expect("write");
        txn.set_final_block(final_height, final_hash)
            .expect("block");
        txn.commit().expect("commit");
    }
    assert!(
        core.locate(&fork[0].block_hash()).expect("read").is_some(),
        "the legacy fork is seeded"
    );

    let (core, result) = core.reopen_with(config);
    result.expect("the open repairs the legacy state");
    assert_eq!(
        core.locate(&fork[0].block_hash()).expect("read"),
        None,
        "the open kept the dead fork"
    );
    assert!(
        !core
            .state()
            .expect("state")
            .forks
            .iter()
            .any(|stored| stored.id == fork_id)
    );
    for height in CHECKPOINT_HEIGHT..=CHECKPOINT_HEIGHT + 10 {
        assert!(core.header_at(height).expect("read").is_some());
    }
    core.validate_chain_state()
        .expect("the repaired store is structurally valid");
}

/// FIN-05: an advance may prune the fork the same submission extended.
///
/// The submission extends a losing fork while the clocked advance moves the
/// block past that fork's divergence on the best chain. The new rows are
/// accepted at the old block, then pruned by the new block in the same
/// transaction. The commit must still validate: the touched fork is gone, not
/// missing.
#[test]
fn fin_05_an_advance_can_prune_the_submitted_losing_fork() {
    let core = zero_bar_core(0);
    grow_clockless(&core, 10, 1);
    // A losing fork from height +5, two rows to +6.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 4), 2, 30);
    expect_accepted(&core, &fork, None);
    let child = mine(fork[1].block_hash(), fork[1].time + 1, 31);

    // The depth is zero, so the clocked submission moves the block to the best
    // tip (+10), above the losing fork's divergence, while extending the fork.
    let outcome = core
        .submit_bitcoin_headers(&[child], clock_after(10))
        .expect("the submission and advance commit");
    assert_eq!(outcome.accepted, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 10);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 10)
    );

    for header in fork.iter().chain(std::iter::once(&child)) {
        assert_eq!(
            core.locate(&header.block_hash()).expect("read"),
            None,
            "the submission's dead fork was not pruned"
        );
    }
    assert_eq!(core.state().expect("state").forks.len(), 1);
    core.validate_chain_state()
        .expect("write-then-prune is a valid committed state");
}

/// FIN-05: pruning removes a fork of a dead fork with its parent.
///
/// Both forks exclude the final block, so neither survives. The descending
/// prune order removes the child before the parent and cannot leave an orphan
/// child or a dangling parent reference.
#[test]
fn fin_05_a_move_prunes_a_fork_of_a_dead_fork() {
    let core = zero_bar_core(2);
    grow_clockless(&core, 10, 1);
    // Fork A from canonical height +4, five rows to +9.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 4), 5, 30);
    expect_accepted(&core, &fork, None);
    let fork_id = core
        .locate(&fork[0].block_hash())
        .expect("read")
        .expect("the fork is stored")
        .0;
    // Fork B of A from A's second row, three rows.
    let of_fork = extend(&fork[1], 3, 40);
    expect_accepted(&core, &of_fork, None);
    let of_fork_id = core
        .locate(&of_fork[0].block_hash())
        .expect("read")
        .expect("the fork of a fork is stored")
        .0;
    assert_ne!(fork_id, of_fork_id);

    // The clocked advance prunes both forks.
    let more = extend(&canonical(&core, CHECKPOINT_HEIGHT + 10), 1, 1);
    expect_accepted(&core, &more, Some(clock_after(11)));
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    for header in fork.iter().chain(of_fork.iter()) {
        assert_eq!(
            core.locate(&header.block_hash()).expect("read"),
            None,
            "a dead fork row survived"
        );
    }
    let state = core.state().expect("state");
    assert!(state.forks.iter().all(|stored| stored.id != fork_id));
    assert!(state.forks.iter().all(|stored| stored.id != of_fork_id));
    assert_eq!(state.forks.len(), 1);
    // The store still passes its structural invariant.
    core.validate_chain_state()
        .expect("the pruned tree is structurally valid");
}

/// FIN-05: a fork above the final block survives the move.
///
/// Scenario: Fork above the final block stays. The fork's chain contains the final block.
#[test]
fn fin_05_a_fork_above_the_block_survives() {
    let core = zero_bar_core(2);
    grow_clockless(&core, 10, 1);
    // A fork above the final block: it starts at height +10, so its parent chain
    // runs through the canonical height +9.
    let fork = extend(&canonical(&core, CHECKPOINT_HEIGHT + 9), 2, 50);
    expect_accepted(&core, &fork, None);

    // One more canonical block at a clock moves the final block from +8 to +9, which
    // is still below the fork. Its chain contains the final block, so it stays.
    let more = extend(&canonical(&core, CHECKPOINT_HEIGHT + 10), 1, 1);
    expect_accepted(&core, &more, Some(clock_after(11)));
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 9);
    assert!(
        core.locate(&fork[0].block_hash()).expect("read").is_some(),
        "the fork above the final block was removed"
    );
    assert!(core.locate(&fork[1].block_hash()).expect("read").is_some());
}

/// FIN-05: a move keeps the canonical coinbase row.
///
/// Scenarios: Stored rows stay (FIN-05), Canonical rows stay (FIN-00). The
/// separate coinbase store is not pruned by a header advance.
#[test]
fn fin_05_a_coinbase_survives_the_move() {
    // The checkpoint is a block whose merkle root commits to a coinbase, so the
    // store can hold a canonical coinbase row.
    let (genesis, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), CHECKPOINT_TIME);
    let core = mainnet_zero_bar_core(&[(CHECKPOINT_HEIGHT, genesis)], 2);
    core.store_coinbase(CHECKPOINT_HEIGHT, genesis.block_hash(), &coinbase, &proof)
        .expect("store the canonical coinbase");

    grow_at(&core, 10, clock_after(10), 1);
    assert!(final_block(&core).height > CHECKPOINT_HEIGHT);
    assert!(
        core.coinbase_at(CHECKPOINT_HEIGHT).expect("read").is_some(),
        "the final block move dropped the coinbase row"
    );
}

/// FIN-05: a second advance at the same tip is a no-op.
///
/// Scenario: Idempotent. A losing child of the final block is accepted, but it does
/// not move the best tip, so the target is unchanged and the final block stays.
#[test]
fn fin_05_a_second_advance_at_the_same_tip_is_a_no_op() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let block = final_block(&core);

    // A child of the final block at height +9: it contains the final block, but the best
    // tip is +10, so the fork stays lighter.
    let parent = canonical(&core, CHECKPOINT_HEIGHT + 8);
    let fork = mine(parent.block_hash(), parent.time + 1, 2);
    assert_eq!(
        expect_accepted(&core, &[fork], Some(clock_after(10) + 1_000)),
        1
    );
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 10)
    );
    assert_eq!(final_block(&core), block);
}

/// FIN-05: a bar failure keeps the canonical coinbase row.
///
/// Scenarios: Failure keeps the final block and the rows (FIN-05, FIN-10), Bar
/// failure (FIN-09). The fixture scales the mainnet bar to `BAR_SCALE`, far
/// above a synthetic chain, so the final block stays; the submission still stores
/// its headers and raises the final block.
#[test]
fn fin_05_a_bar_failure_keeps_the_coinbase_row() {
    let (genesis, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), CHECKPOINT_TIME);
    let core = Core::try_new(
        mainnet_spec_config()
            .with_bar_scale(BAR_SCALE)
            .with_final_confirmations(2)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, genesis)]),
    )
    .expect("in-memory store");
    core.store_coinbase(CHECKPOINT_HEIGHT, genesis.block_hash(), &coinbase, &proof)
        .expect("store the canonical coinbase");
    let before = final_block(&core);
    let rows_before = stored_rows(&core).len();

    grow_at(&core, 10, clock_after(10), 1);

    // Scenario: Failure keeps the final block and the rows
    assert_eq!(final_block(&core), before);
    assert!(
        core.coinbase_at(CHECKPOINT_HEIGHT).expect("read").is_some(),
        "the failed bar dropped the coinbase row"
    );
    assert_eq!(stored_rows(&core).len(), rows_before + 10);
    // Scenario: Bar failure
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(clock_after(10))
    );
}

// ── FIN-06: work evidence ─────────────────────────────────────────────────

/// FIN-06: received work equal to the bar passes.
///
/// Scenario: Received equals the bar. The bar uses the work from the old block
/// to the tip; the final block's own work is excluded.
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

/// FIN-06: received work one unit below the bar fails.
///
/// Scenario: Received one below the bar. The final block stays; the headers that
/// were submitted stay stored.
#[test]
fn fin_06_received_one_below_the_bar_fails() {
    let count = 10u64;
    let now = clock_after(count as usize);
    let wanted = count * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for(now, wanted));
    grow_at(&core, count as usize, now, 1);
    // One unit above the received work: the final block stays.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

/// FIN-06: received work above the bar passes.
///
/// Scenario: Received above the bar. A bar of one work unit is cleared by the
/// chain.
#[test]
fn fin_06_received_above_the_bar_passes() {
    let count = 10u64;
    let now = clock_after(count as usize);
    // A bar of one work unit: every chain clears it.
    let core = core_at_depth_with(2, scale_for(now, 1));
    grow_at(&core, count as usize, now, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + count - 2);
}

/// FIN-06: a zero bar passes and the depth alone decides.
///
/// Scenario: Zero bar. The mainnet bar is scaled to zero; the 10-row run
/// advances to the depth target.
#[test]
fn fin_06_a_zero_bar_passes() {
    let core = zero_bar_core(2);
    // Scenario: Zero bar
    grow_at(&core, 10, clock_after(10), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 8);
}

/// FIN-06: the testnet bar is zero and the depth alone decides.
///
/// Scenario: Testnet. The network rule returns a zero bar; the 10-row run
/// advances to the depth target.
#[test]
fn fin_06_the_testnet_bar_is_zero() {
    let core = testnet_core(2);
    // Scenario: Testnet
    grow_at(&core, 10, clock_after(10), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 8);
}

/// FIN-06/FIN-07: a clockless far-future timestamp on the final block that becomes
/// the final block must not zero the next bar.
///
/// A clockless submission skips HDR-08, so it can put a far-future timestamp on
/// the final block at the depth target. The first advance is anchored at the real
/// checkpoint and passes the bar; the next advance must not treat the future
/// final block as a zero window. A clock before the final block fails closed.
#[test]
fn fin_06_a_future_mark_does_not_zero_the_bar() {
    let anchor = checkpoint();
    let first_now = u64::from(anchor.time) + 301;
    let received_first = 301 * block_work_u64();
    let scale = scale_for_header(&anchor, first_now, received_first);
    let core = Core::try_new(
        mainnet_spec_config()
            .with_bar_scale(scale)
            .with_final_confirmations(100)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, anchor)]),
    )
    .expect("in-memory store");

    // H+202 is the first advance's depth target (tip H+302 - 100).
    let future = CHECKPOINT_TIME + 10 * 365 * 86_400;
    let mut chain = Vec::new();
    let mut prev = anchor;
    for i in 1..=301u32 {
        let time = if i == 202 {
            future
        } else {
            CHECKPOINT_TIME + i
        };
        prev = mine(prev.block_hash(), time, 1_000 + i);
        chain.push(prev);
    }
    expect_accepted(&core, &chain, None);

    let trigger = mine(prev.block_hash(), CHECKPOINT_TIME + 302, 9_000);
    expect_accepted(&core, &[trigger], Some(first_now));
    let block = final_block(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 202);
    assert_eq!(block.time, u64::from(future));

    // The attacker takes 1_700 s to mine 100 more blocks. The real-time bar
    // (from the final block's intended time to now) is far above the 400 work units
    // the chain carries. The future final block must not turn that into a zero bar.
    let second_now = u64::from(anchor.time) + 2_001;
    let mut second = Vec::new();
    let mut prev = trigger;
    for i in 0..100u32 {
        prev = mine(prev.block_hash(), CHECKPOINT_TIME + 302 + i, 20_000 + i);
        second.push(prev);
    }
    let received = 200 * block_work_u64();
    let real_anchor = u64::from(anchor.time) + 202;
    assert!(
        bar(real_anchor, block_work(), genesis_time(), second_now, scale) > U256::from(received),
        "the real-time bar must exceed the received work"
    );
    expect_accepted(&core, &second, Some(second_now));
    assert_eq!(
        final_block(&core).height,
        CHECKPOINT_HEIGHT + 202,
        "a future final block must not zero the next bar"
    );
}

// ── FIN-07: the estimate ──────────────────────────────────────────────────

/// FIN-07: the estimate's zero, one-second, genesis and saturation edges.
///
/// Scenarios: Zero window, One second from the final block, Genesis block,
/// Saturation. The genesis guard runs before the zero-window rule, so a genesis
/// block fails closed even at a zero window.
#[test]
fn fin_07_the_estimate_edges() {
    let t0 = CHECKPOINT_TIME as u64;
    let genesis = genesis_time();

    // Scenario: Zero window
    assert_eq!(estimated_work(t0, genesis, t0), U256::ZERO);
    // Scenario: One second from the final block
    assert!(estimated_work(t0, genesis, t0 + 1) > U256::ZERO);
    // Scenario: Saturation
    assert_eq!(estimated_work(t0, genesis, u64::MAX), U256::MAX);
    // Scenario: Genesis block
    // The guard runs before the zero-window rule: a genesis block fails closed
    // even when the window is zero, and at any scale.
    assert_eq!(bar(genesis, block_work(), genesis, genesis, 1.0), U256::MAX);
    assert_eq!(
        bar(genesis, block_work(), genesis, genesis + 86_400, 1.0),
        U256::MAX
    );
    assert_eq!(
        bar(genesis, block_work(), genesis, genesis + 86_400, 0.0),
        U256::MAX
    );
    assert_eq!(
        bar(genesis - 1, block_work(), genesis, genesis, 1.0),
        U256::MAX
    );
}

// ── FIN-08: the margin ────────────────────────────────────────────────────

/// FIN-08: the distance factor corrects the bar level.
///
/// Scenarios: Distance above one, Distance below one, Distance of one. The
/// factor is the stored block's implied hashrate over the median law.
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

/// FIN-08: the distance weight falls with the window's age.
///
/// Scenarios: Weight at the decay constant, Weight at five years. With a
/// distance of two the factor is `2^omega`; at the decay constant
/// `omega = 1/e`, and at five years the factor is back within 2% of one.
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
    let tau = (2.6 * crate::btc::finality::SECONDS_PER_YEAR) as u64;
    let at_tau = margin_factor(work, t0, genesis, t0 + tau);
    assert!(
        (at_tau - 2f64.powf(1.0 / std::f64::consts::E)).abs() < 1e-3,
        "tau factor {at_tau}"
    );
    // Scenario: Weight at five years
    // At five years the weight is below 0.03. With a distance of two the factor
    // is `2^omega`, so it must be below `2^0.03`.
    let five = margin_factor(
        work,
        t0,
        genesis,
        t0 + (5.0 * crate::btc::finality::SECONDS_PER_YEAR) as u64,
    );
    let bound = 2f64.powf(0.03);
    assert!(
        five > 1.0 && five < bound,
        "five-year factor {five}, bound {bound}"
    );
}

/// FIN-08: the distance comes from the final block's stored header.
///
/// Scenario: The distance comes from the final block. The best chain crosses a
/// difficulty boundary above the final block; a bar built from the tip's harder
/// target would sit higher and hold the final block.
#[test]
fn fin_08_the_distance_comes_from_the_final_block() {
    // The best chain crosses a difficulty boundary above the final block, so
    // the tip's target is four times harder than the final block's. The bar must
    // still read the final block's stored header: a bar built from the tip would sit
    // about three times higher and would hold the final block.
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
    // The tip is four times harder, and the bar is the final block's, so it passes.
    assert_eq!(
        final_block(&core).height,
        CHECKPOINT_HEIGHT + count as u64 - 100
    );
}

// ── FIN-09: the effective clock ───────────────────────────────────────────

/// FIN-09: a fresh store has no caller-clock mark.
///
/// Scenario: Fresh store. No clocked submission has stored a header yet.
#[test]
fn fin_09_a_fresh_store_has_no_mark() {
    let core = zero_bar_core(2);
    assert_eq!(core.state().expect("state").caller_clock_mark, None);
}

/// FIN-09: a no-op and a refusal leave the caller-clock mark alone.
///
/// Scenario: No-op. A clocked duplicate returns zero accepted; a clocked
/// refusal below the final block returns `ForkBelowFinalized`. Neither changes the
/// stored final block.
#[test]
fn fin_09_a_noop_or_refusal_does_not_move_the_final_block() {
    let core = zero_bar_core(2);
    let now = clock_after(10);
    let run = grow_at(&core, 10, now, 1);
    let clock_mark = core.state().expect("state").caller_clock_mark;
    assert_eq!(clock_mark, Some(now));

    // Scenario: No-op
    let last = *run.last().expect("a header");
    assert_eq!(expect_accepted(&core, &[last], Some(now + 1_000)), 0);
    assert_eq!(core.state().expect("state").caller_clock_mark, clock_mark);

    // A sibling of the final block misses the final block and is refused before the
    // clock can be stored.
    let block = final_block(&core);
    let sibling = mine(
        canonical(&core, block.height - 1).block_hash(),
        CHECKPOINT_TIME + 500,
        99,
    );
    let err = expect_err(&core, &[sibling], Some(now + 2_000));
    assert!(
        matches!(err, Error::ForkBelowFinalized { .. }),
        "got {err:?}"
    );
    assert_eq!(core.state().expect("state").caller_clock_mark, clock_mark);
}

/// FIN-09: a forward caller clock raises the final block.
///
/// Scenarios: Forward clock, Target at or below the final block. The depth is larger
/// than the chain, so the final block does not move, but the final block still rises.
#[test]
fn fin_09_a_forward_clock_raises_the_caller_clock_mark() {
    let core = zero_bar_core(100);
    let now = clock_after(5);
    grow_at(&core, 5, now, 1);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(now));
}

/// FIN-09: a later forward clock raises the final block again.
///
/// Scenario: Later forward clock. A guard that keeps only the first clock, or
/// only an equal one, fails here.
#[test]
fn fin_09_a_later_forward_clock_raises_the_caller_clock_mark() {
    let core = zero_bar_core(100);
    let first = clock_after(5);
    grow_at(&core, 5, first, 1);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(first));

    // A second clock, later than the first, must raise the final block again. A guard
    // that only accepts the first clock, or only an equal one, fails here.
    let second = first + 1_000;
    grow_at(&core, 1, second, 2);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(second));
}

/// FIN-09: a backward clock does not lower the final block.
///
/// Scenario: Backward clock. The stored high-water value holds.
#[test]
fn fin_09_a_backward_clock_does_not_lower_it() {
    let core = zero_bar_core(100);
    let now = clock_after(5);
    grow_at(&core, 5, now, 1);
    let high = core
        .state()
        .expect("state")
        .caller_clock_mark
        .expect("a clock");
    // A clock far below the stored final block: the final block holds.
    grow_at(&core, 1, CHECKPOINT_TIME as u64, 2);
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(high));
}

/// FIN-09: the chain time is the median of the 11-row window.
///
/// Scenario: Chain time lower bound. The bar is exact at the median and too high at
/// the tip time, so only the median can pass; the median is not stored as the
/// caller-clock value.
#[test]
fn fin_09_the_chain_time_is_the_median_of_the_window() {
    // Eleven rows make the chain time the sixth smallest of the last eleven
    // header times. The bar sits exactly at the received work when read at
    // that median, so the final block advances only if the median is used. It is
    // also above the received work when read at the tip time, so a bar built
    // from the tip would hold the final block.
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
    // The chain time latests the bar; it does not become the stored final block.
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(CHECKPOINT_TIME as u64)
    );
}

/// FIN-09: a backward clock keeps the bar on the stored final block.
///
/// Scenario: Backward clock. The raw clock would pass, but the advance uses
/// the greater stored final block, so the final block stays.
#[test]
fn fin_09_a_backward_clock_keeps_the_bar_on_the_caller_clock_mark() {
    // Step one raises the caller-clock mark without moving the final block: the bar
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
    // the raw clock. The stored final block must decide, so the final block stays.
    grow_at(&core, 1, CHECKPOINT_TIME as u64 + 10, 3);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(first_now)
    );
}

/// FIN-09: a short chain uses the tip time for the chain time.
///
/// Scenario: Missing row in the window. Five rows are fewer than 11, so the
/// chain time is the tip's own time; it latests the bar but is not stored.
#[test]
fn fin_09_the_chain_time_latests_the_bar_on_a_short_chain() {
    // The caller's clock is the final block's own time, so a bar built from it would
    // be zero. Five rows are fewer than the 11-row window, so the chain time
    // is the tip's own time, five seconds later, and the bar must use it.
    let anchor = checkpoint();
    let tip_time = CHECKPOINT_TIME as u64 + 5;
    let wanted = 5 * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for_header(&anchor, tip_time, wanted));
    grow_at(&core, 5, CHECKPOINT_TIME as u64, 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    // The chain time latested the bar, but only the caller's clock is stored.
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(CHECKPOINT_TIME as u64)
    );
}

/// FIN-09: the trusted call does not change the caller-clock mark.
///
/// Scenario: Trusted call. The call advances the final block but leaves the final block.
#[test]
fn fin_09_the_trusted_call_leaves_the_clock_alone() {
    let core = zero_bar_core(2);
    grow_at(&core, 10, clock_after(10), 1);
    let high = core.state().expect("state").caller_clock_mark;
    trust(&core);
    assert_eq!(
        core.state().expect("state").caller_clock_mark,
        Some(high.expect("a clock"))
    );
}

// ── FIN-10: the automatic advance ─────────────────────────────────────────

/// FIN-10: a tip one above the depth advances by one.
///
/// Scenarios: One above the depth (FIN-10), At the depth (FIN-03). The target
/// is `tip - depth`.
#[test]
fn fin_10_one_above_the_depth_advances() {
    let core = zero_bar_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize + 1, clock_after(101), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 1);
}

/// FIN-10: a tip exactly at the depth does not advance.
///
/// Scenario: At the depth. The target is the final block itself.
#[test]
fn fin_10_at_the_depth_does_not_advance() {
    let core = zero_bar_core(COINBASE_MATURITY);
    grow_at(&core, COINBASE_MATURITY as usize, clock_after(100), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
}

/// FIN-10: a 200-block tip advances to `tip - 100`.
///
/// Scenarios: Advance (FIN-10), Zero bar. The mainnet bar is scaled to zero, so
/// the depth alone decides.
#[test]
fn fin_10_a_long_chain_advances_to_the_depth_target() {
    let core = zero_bar_core(COINBASE_MATURITY);
    grow_at(&core, 200, clock_after(200), 1);
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT + 100);
}

/// FIN-10: a clockless submission does not advance the final block.
///
/// Scenario: No clock. The clockless type has no clock to give, so a batch
/// above the depth target leaves the final block alone. The explicit trusted call can
/// still advance it.
#[test]
fn fin_10_no_clock_does_not_advance() {
    let core = Core::<Clockless>::try_new_clockless(
        mainnet_spec_config()
            .with_bar_scale(0.0)
            .with_final_confirmations(2)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory clockless store");

    let run = extend(&checkpoint(), 10, 1);
    let outcome = core
        .submit_bitcoin_headers(&run)
        .expect("clockless submission");
    assert_eq!(outcome.accepted, 10);
    assert_eq!(
        core.btc_final_block().expect("read").map(|b| b.height),
        Some(CHECKPOINT_HEIGHT),
        "a clockless core must not advance the final block"
    );

    // The trusted advance is available in both modes: a clockless caller can
    // still mark a stored block final explicitly.
    let advanced = core.trust_best_chain().expect("trusted advance");
    assert_eq!(advanced.height, CHECKPOINT_HEIGHT + 8);
}

/// FIN-10: a bar failure keeps the final block and the submitted rows.
///
/// Scenarios: Work short, Failure keeps the rows (FIN-10), Bar failure
/// (FIN-09). The received work is one unit below the bar; every header stays
/// and the caller's clock still becomes the final block.
#[test]
fn fin_10_a_short_chain_keeps_its_block() {
    let count = 10usize;
    let now = clock_after(count);
    let wanted = count as u64 * block_work_u64() + 1;
    let core = core_at_depth_with(2, scale_for(now, wanted));
    let before = stored_rows(&core);
    grow_at(&core, count, now, 1);

    // The final block stays, and the submission kept every header it stored.
    assert_eq!(final_block(&core).height, CHECKPOINT_HEIGHT);
    let after = stored_rows(&core);
    assert_eq!(after.len(), before.len() + count);
    // The clock rose even though the bar failed.
    assert_eq!(core.state().expect("state").caller_clock_mark, Some(now));
}
