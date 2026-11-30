//! Executable specification for the `rootstock-ibd-readiness` capability.
//!
//! One test per requirement, `rib_01_...` to `rib_12_...`. Every state change
//! goes through [`Core::apply`] with the production validation flags; the only
//! test seam is the expected-work override, which lets a synthetic chain reach
//! the exact work boundaries.
//!
//! Boundaries covered here: the confirmation depth at, below and above the
//! mark; the work at the expected value and one unit below it; the freshness
//! window at and one second past both directions; the estimate at zero and at
//! genesis; the estimate switch; the effective clock, including the 11-row
//! median and the high-water mark write; the zero-estimate target, both the
//! advance and the return-mark branch; the fork gate on a new fork, an
//! extension and a trimmed prefix; the divergence trim, including a fork of a
//! fork; and coinbase retention across a mark move and a failed call.
//!
//! The same file holds the readiness state machine. It composes the
//! `bitcoin-header-chain` model and adds the mark, the high-water mark, the
//! estimate switch, the zero-estimate target and coinbase retention.
//!
//! Run just this capability's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::rootstock_ibd_readiness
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
    CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EXPECTED_WORK, NOW, coinbase_fixture, expect_accepted,
    expect_err, header_universe, mainnet_params, mine, proptest_cases, received_work,
    testnet_params, tip_clock, work,
};
use crate::btc::finality::{estimated_work, is_checkpoint};
use crate::{
    Action, COINBASE_MATURITY, Config, Core, CoreState, DIFFICULTY_PERIOD, Error, Estimate,
    FinalizedMark, Outcome, Readiness, Reason, TrustedBlock,
};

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

/// A mainnet core with the given confirmation depth and the default positive
/// estimate override.
fn core_at_depth(depth: u64) -> Core {
    core_at_depth_with(depth, EXPECTED_WORK)
}

/// A mainnet core with an explicit expected work.
fn core_at_depth_with(depth: u64, expected: U256) -> Core {
    Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_estimate_override(expected)
            .with_final_confirmations(depth)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store")
}

/// A testnet core. The trusted call is the only path with evidence there.
fn testnet_core(depth: u64) -> Core {
    Core::new(
        Config::in_memory(Network::Testnet)
            .with_params(testnet_params())
            .with_estimate_override(EXPECTED_WORK)
            .with_final_confirmations(depth)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store")
}

/// Apply the automatic readiness action.
fn check(core: &Core, now: u64) -> Readiness {
    match core
        .apply(Action::CheckRootstockIbdReadiness { now })
        .expect("apply")
    {
        Outcome::ReadinessChecked(readiness) => readiness,
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// Apply the trusted readiness action.
fn trusted(core: &Core) -> TrustedBlock {
    match core
        .apply(Action::CheckRootstockIbdReadinessTrusted)
        .expect("apply")
    {
        Outcome::ReadinessChecked(Readiness::Ready(block)) => block,
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// Every stored `(fork, height, hash)` row.
fn stored(core: &Core) -> Vec<(u64, u64, BlockHash)> {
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

// ── RIB-01: the finality mark ───────────────────────────────────────────────

/// RIB-01: the mark is a stored block identity, monotone in height, and the
/// open raises it to the highest trusted checkpoint. A conflicting checkpoint
/// is refused.
#[test]
fn rib_01_finality_mark() {
    let path = std::env::temp_dir().join(format!("rsk-core-rib-01-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let mut params = mainnet_params();
    params.no_pow_retargeting = true;
    let open = |entries: &[(u64, BitcoinHeader)]| {
        Core::new(
            Config::open(&path, Network::Bitcoin)
                .with_params(params.clone())
                .with_estimate_override(EXPECTED_WORK)
                .with_checkpoints(entries),
        )
    };

    // Scenario: Fresh store. The mark is the highest entry, and the height and
    // hash name the block stored there.
    let core = open(&[(CHECKPOINT_HEIGHT, first)]).expect("first open");
    let mark = core.finality_mark().expect("read").expect("a mark");
    assert_eq!(mark.height, CHECKPOINT_HEIGHT);
    assert_eq!(mark.hash, first.block_hash());
    assert_eq!(mark.time, u64::from(first.time));
    assert_eq!(
        core.state().expect("state").finalized,
        Some(FinalizedMark {
            height: CHECKPOINT_HEIGHT,
            hash: first.block_hash(),
            time: u64::from(first.time),
        })
    );

    // Scenario: Reopen. The mark is the same block.
    drop(core);
    let core = open(&[(CHECKPOINT_HEIGHT, first)]).expect("reopen");
    assert_eq!(
        core.finality_mark().expect("read").unwrap().hash,
        first.block_hash()
    );
    drop(core);

    // Sync past the next period boundary so a higher checkpoint can exist.
    let core = open(&[(CHECKPOINT_HEIGHT, first)]).expect("open to sync");
    let run = extend(&first, DIFFICULTY_PERIOD as usize, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(core.tip_height().expect("read"), Some(high));
    let entry = canonical(&core, high);
    drop(core);

    // Scenario: Higher trusted checkpoint. The open raises the mark, and the
    // mark block is stored.
    let core = open(&[(CHECKPOINT_HEIGHT, first), (high, entry)]).expect("higher entry");
    let mark = core.finality_mark().expect("read").expect("a mark");
    assert_eq!(mark.height, high);
    assert_eq!(mark.hash, entry.block_hash());
    assert_eq!(
        core.locate(&mark.hash).expect("read").map(|(_, h)| h),
        Some(high)
    );
    // Scenario: Mark time. It is the stored header's time.
    assert_eq!(mark.time, u64::from(canonical(&core, high).time));

    // Scenario: Canonical headers stay. The mark move and the prune keep every
    // canonical block below it.
    for height in [CHECKPOINT_HEIGHT, high] {
        assert!(
            core.header_at(height).expect("read").is_some(),
            "canonical header {height} was lost"
        );
    }

    // Scenario: Lower trusted checkpoint. A set below the mark leaves it alone.
    let mark_before = mark;
    drop(core);
    let core = open(&[(CHECKPOINT_HEIGHT, first)]).expect("lower entry");
    assert_eq!(core.finality_mark().expect("read"), Some(mark_before));

    // Scenario: Checkpoint above the tip. An entry above the tip is ignored for
    // the mark.
    let above = mine(entry.block_hash(), entry.time + 1, 7);
    drop(core);
    let core = open(&[
        (CHECKPOINT_HEIGHT, first),
        (high, entry),
        (high + DIFFICULTY_PERIOD, above),
    ])
    .expect("entry above the tip");
    assert_eq!(core.finality_mark().expect("read"), Some(mark_before));

    // Scenario: Conflicting checkpoint. An entry not on the mark's chain fails
    // the open, and the store is unchanged.
    let other = mine(first.block_hash(), first.time + 1, 8);
    drop(core);
    let err = match open(&[(CHECKPOINT_HEIGHT, first), (high, other)]) {
        Ok(_) => panic!("a conflicting checkpoint must be refused"),
        Err(err) => err,
    };
    assert!(
        matches!(err, Error::CheckpointMismatch { height, .. } if height == high),
        "got {err:?}"
    );
    let core = open(&[(CHECKPOINT_HEIGHT, first), (high, entry)]).expect("reopen");
    assert_eq!(core.finality_mark().expect("read"), Some(mark_before));
    let _ = std::fs::remove_file(&path);
}

// ── RIB-02: the fork gate ───────────────────────────────────────────────────

/// RIB-02: a submission whose chain does not contain the mark is refused with
/// `ForkBelowFinalized`, after the checkpoint floor test.
#[test]
fn rib_02_fork_gate() {
    let core = core_at_depth(0);
    let base = checkpoint();
    let run = extend(&base, 10, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let mark = trusted(&core);
    assert_eq!(mark.height, CHECKPOINT_HEIGHT + 10);

    // Scenario: Canonical chain extends.
    let next = mine(run[9].block_hash(), run[9].time + 1, 40);
    assert_eq!(expect_accepted(&core, &[next], None), 1);

    // Scenario: New fork at the mark. Its parent stops below the mark.
    let at_mark = mine(run[8].block_hash(), run[8].time + 1, 41);
    let before = core.state().expect("state");
    let rows = stored(&core);
    let err = expect_err(&core, &[at_mark], None);
    assert!(
        matches!(
            err,
            Error::ForkBelowFinalized { fork, finalized }
                if fork == CHECKPOINT_HEIGHT + 10 && finalized == CHECKPOINT_HEIGHT + 10
        ),
        "got {err:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused fork changed the store"
    );
    assert_eq!(
        stored(&core),
        rows,
        "a refused fork changed the header rows"
    );

    // Scenario: New fork below the mark.
    let below = mine(run[7].block_hash(), run[7].time + 1, 42);
    let before = core.state().expect("state");
    let rows = stored(&core);
    let err = expect_err(&core, &[below], None);
    assert!(
        matches!(
            err,
            Error::ForkBelowFinalized { fork, finalized }
                if fork == CHECKPOINT_HEIGHT + 9 && finalized == CHECKPOINT_HEIGHT + 10
        ),
        "got {err:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused fork changed the store"
    );
    assert_eq!(
        stored(&core),
        rows,
        "a refused fork changed the header rows"
    );

    // Scenario: New fork one above the mark. The mark is on its parent chain.
    let above = mine(run[9].block_hash(), run[9].time + 2, 43);
    assert_eq!(expect_accepted(&core, &[above], None), 1);
    let (fork, _) = core
        .locate(&above.block_hash())
        .expect("read")
        .expect("stored");
    assert_ne!(fork, 0);

    // Scenario: Stored fork contains the mark. It still extends.
    let extend_fork = mine(above.block_hash(), above.time + 1, 44);
    assert_eq!(expect_accepted(&core, &[extend_fork], None), 1);
    // And its best chain still contains the mark.
    let state = core.state().expect("state");
    assert_eq!(
        state.finalized.map(|mark| mark.height),
        Some(CHECKPOINT_HEIGHT + 10)
    );

    // Scenario: Fork of a fork above the mark. Fork `above` is extended, then a
    // sibling of its first row starts a fork of that fork, and the new fork
    // extends. Both chains contain the mark.
    let deep = mine(above.block_hash(), above.time + 3, 45);
    assert_eq!(expect_accepted(&core, &[deep], None), 1);
    let (fork_of_fork, _) = core
        .locate(&deep.block_hash())
        .expect("read")
        .expect("stored");
    assert_ne!(fork_of_fork, fork);
    let deeper = mine(deep.block_hash(), deep.time + 1, 46);
    assert_eq!(expect_accepted(&core, &[deeper], None), 1);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 13)
    );
}

/// RIB-02: a fork at or below the checkpoint floor fails with
/// `ForkBelowCheckpoint`, not `ForkBelowFinalized`.
#[test]
fn rib_02_checkpoint_floor_precedence() {
    let first = checkpoint();
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let second = mine(first.block_hash(), first.time + 1, 0);
    let core = Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_final_confirmations(0)
            .with_estimate_override(EXPECTED_WORK)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (high, second)]),
    )
    .expect("in-memory store");
    // Make the highest entry stop being a tip, so a fork can start from it.
    let step = mine(second.block_hash(), second.time + 1, 1);
    assert_eq!(expect_accepted(&core, &[step], None), 1);

    // A fork from the first entry has forkpoint `CHECKPOINT_HEIGHT + 1`, at or
    // below the floor.
    let below_floor = mine(first.block_hash(), first.time + 5, 2);
    let before = core.state().expect("state");
    let rows = stored(&core);
    let err = expect_err(&core, &[below_floor], None);
    assert!(
        matches!(err, Error::ForkBelowCheckpoint { checkpoint, .. } if checkpoint == high),
        "got {err:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused fork changed the store"
    );
    assert_eq!(
        stored(&core),
        rows,
        "a refused fork changed the header rows"
    );
}

/// RIB-02: a fork trimmed to a canonical prefix below the mark cannot be
/// extended. This is the divergence trim's caller-visible consequence.
#[test]
fn rib_02_trimmed_prefix_extension() {
    let core = core_at_depth(2);
    let base = checkpoint();
    let root = extend(&base, 5, 1);
    assert_eq!(expect_accepted(&core, &root, None), root.len());

    // A heavier fork from root[2] (height +3).
    let fork = extend(&root[2], 6, 20);
    assert_eq!(expect_accepted(&core, &fork, None), fork.len());
    assert_ne!(core.best_fork().expect("read"), Some(0));

    let mark = trusted(&core);
    assert_eq!(mark.height, CHECKPOINT_HEIGHT + 7);

    // The root fork keeps its canonical prefix and loses its own branch.
    let root_rows: Vec<u64> = stored(&core)
        .into_iter()
        .filter(|(fork, _, _)| *fork == 0)
        .map(|(_, height, _)| height)
        .collect();
    assert_eq!(
        root_rows,
        vec![
            CHECKPOINT_HEIGHT,
            CHECKPOINT_HEIGHT + 1,
            CHECKPOINT_HEIGHT + 2,
            CHECKPOINT_HEIGHT + 3
        ]
    );
    // The surviving fork's tip is the last kept row, not the removed one.
    let trimmed = core
        .state()
        .expect("state")
        .forks
        .into_iter()
        .find(|fork| fork.id == 0)
        .expect("the root fork is live");
    assert_eq!(trimmed.tip_height, CHECKPOINT_HEIGHT + 3);
    assert_eq!(trimmed.tip_hash, root[2].block_hash().to_byte_array());

    // The prefix tip is still stored, so the submission reaches the gate.
    let extension = mine(root[2].block_hash(), root[2].time + 1, 60);
    let before = core.state().expect("state");
    let rows = stored(&core);
    let err = expect_err(&core, &[extension], None);
    assert!(
        matches!(
            err,
            Error::ForkBelowFinalized { fork, finalized }
                if fork == CHECKPOINT_HEIGHT + 4 && finalized == CHECKPOINT_HEIGHT + 7
        ),
        "got {err:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused fork changed the store"
    );
    assert_eq!(
        stored(&core),
        rows,
        "a refused fork changed the header rows"
    );
}

// ── RIB-03: the target block ────────────────────────────────────────────────

/// RIB-03: the target is the deepest block at the confirmation depth, saturated
/// at the first stored block, and the result names it.
#[test]
fn rib_03_target_block() {
    // Scenario: At the depth. A tip 101 blocks above the mark gives the block at
    // `tip - 100`.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&checkpoint(), 101, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 1);
    // Scenario: Block identity.
    assert_eq!(block.hash, run[0].block_hash());
    assert_eq!(block.time, u64::from(run[0].time));

    // Scenario: Depth zero. The target is the tip.
    let core = core_at_depth(0);
    let run = extend(&checkpoint(), 10, 2);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 10);
    assert_eq!(block.hash, run[9].block_hash());

    // Scenario: Depth below the coinbase maturity.
    let core = core_at_depth(50);
    let run = extend(&checkpoint(), 100, 3);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 50);

    // Scenario: Target at the mark. Nothing moves.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&checkpoint(), 100, 4);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT);
    assert_eq!(
        core.finalized_height().expect("read"),
        Some(CHECKPOINT_HEIGHT)
    );

    // Scenario: Target below the mark.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&checkpoint(), 99, 5);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(trusted(&core).height, CHECKPOINT_HEIGHT);

    // Scenario: Saturation. A depth above the tip names the first stored block.
    let core = core_at_depth(u64::MAX);
    let run = extend(&checkpoint(), 3, 6);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(trusted(&core).height, CHECKPOINT_HEIGHT);
}

// ── RIB-04: the trusted call ────────────────────────────────────────────────

/// RIB-04: the trusted call takes no clock, skips recency and the estimate, and
/// returns or advances the mark.
#[test]
fn rib_04_trusted_call() {
    // Scenario: Target at or below the mark.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&checkpoint(), 90, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(trusted(&core).height, CHECKPOINT_HEIGHT);

    // Scenario: Advance.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&checkpoint(), 200, 2);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 100);
    assert_eq!(block.hash, run[99].block_hash());

    // Scenario: Testnet trusted. Non-mainnet still advances.
    let core = testnet_core(0);
    let run = extend(&checkpoint(), 5, 3);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let block = trusted(&core);
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 5);
}

// ── RIB-05: the advance ─────────────────────────────────────────────────────

/// RIB-05: the advance trims forks that exclude the mark at their divergence,
/// keeps a fork that contains it, and is idempotent.
#[test]
fn rib_05_the_advance() {
    let core = core_at_depth(2);
    let base = checkpoint();
    let root = extend(&base, 5, 1);
    assert_eq!(expect_accepted(&core, &root, None), root.len());

    // A losing fork from root[1], below the new mark.
    let losing = extend(&root[1], 2, 10);
    assert_eq!(expect_accepted(&core, &losing, None), losing.len());

    // A heavier fork that contains the mark.
    let heavy = extend(&root[2], 6, 20);
    assert_eq!(expect_accepted(&core, &heavy, None), heavy.len());
    assert_ne!(core.best_fork().expect("read"), Some(0));

    // A fork above the eventual mark stays. It diverges above the mark at +7.
    let above = extend(&heavy[4], 1, 30);
    assert_eq!(expect_accepted(&core, &above, None), 1);
    let (above_fork, _) = core
        .locate(&above[0].block_hash())
        .expect("read")
        .expect("stored");

    // Scenario: Advance.
    let mark = trusted(&core);
    assert_eq!(mark.height, CHECKPOINT_HEIGHT + 7);

    // Scenario: Forks trimmed at the divergence. The losing fork is gone, and
    // the canonical rows stay.
    assert!(
        core.locate(&losing[0].block_hash())
            .expect("read")
            .is_none(),
        "a fork that excludes the mark must be trimmed"
    );
    for height in [
        CHECKPOINT_HEIGHT,
        CHECKPOINT_HEIGHT + 1,
        CHECKPOINT_HEIGHT + 2,
        CHECKPOINT_HEIGHT + 3,
    ] {
        assert!(
            core.header_at(height).expect("read").is_some(),
            "canonical row {height} was trimmed"
        );
    }

    // Scenario: Fork above the mark stays. Every row survives.
    assert!(
        core.locate(&above[0].block_hash()).expect("read").is_some(),
        "a fork above the mark must stay"
    );
    let rows: Vec<u64> = stored(&core)
        .into_iter()
        .filter(|(fork, _, _)| *fork == above_fork)
        .map(|(_, height, _)| height)
        .collect();
    assert_eq!(rows, vec![CHECKPOINT_HEIGHT + 9]);

    // Scenario: Idempotent. A second call at the same tip returns the mark.
    let rows_after = stored(&core);
    assert_eq!(trusted(&core), mark);
    assert_eq!(stored(&core), rows_after);
    assert_eq!(core.finalized_height().expect("read"), Some(mark.height));
}

/// RIB-05: a failed call leaves the mark and every header row unchanged.
/// Coinbase retention is covered by `rib_05_the_advance_keeps_coinbases`.
#[test]
fn rib_05_failure_keeps_the_mark_and_rows() {
    let core = core_at_depth(1);
    let run = extend(&checkpoint(), 10, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let before = stored(&core);
    let mark = core.finality_mark().expect("read").expect("a mark");
    let tip = canonical(&core, CHECKPOINT_HEIGHT + 10);

    // A stale tip fails the automatic call.
    let stale = u64::from(tip.time) + 2 * 3_600;
    assert_eq!(check(&core, stale), Readiness::NotReady(Reason::StaleTip));
    assert_eq!(core.finality_mark().expect("read"), Some(mark));
    assert_eq!(stored(&core), before);
}

/// RIB-01, RIB-05 and RIB-11: a mark move and a failed call keep every
/// coinbase row.
#[test]
fn rib_05_the_advance_keeps_coinbases() {
    let (header, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), CHECKPOINT_TIME);
    let core = Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_estimate_override(EXPECTED_WORK)
            .with_final_confirmations(1)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, header)]),
    )
    .expect("in-memory store");
    core.store_coinbase(CHECKPOINT_HEIGHT, header.block_hash(), &coinbase, &proof)
        .expect("store the canonical coinbase");
    let row = core
        .coinbase_at(CHECKPOINT_HEIGHT)
        .expect("read")
        .expect("a coinbase row");
    assert_eq!(row.height, CHECKPOINT_HEIGHT);
    assert_eq!(row.block_hash, header.block_hash());

    let run = extend(&header, 10, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());

    // Scenario: a failed call keeps the row.
    let tip = *run.last().expect("tip");
    let stale = u64::from(tip.time) + 2 * 3_600;
    assert_eq!(check(&core, stale), Readiness::NotReady(Reason::StaleTip));
    assert!(
        core.coinbase_at(CHECKPOINT_HEIGHT).expect("read").is_some(),
        "a failed call dropped a coinbase row"
    );

    // Scenario: a successful automatic advance past the row keeps it.
    let readiness = check(&core, u64::from(tip.time) + 60);
    let Readiness::Ready(block) = readiness else {
        panic!("expected ready, got {readiness:?}");
    };
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 9);
    assert_eq!(
        core.coinbase_at(CHECKPOINT_HEIGHT)
            .expect("read")
            .map(|row| row.block_hash),
        Some(header.block_hash()),
        "the automatic mark move dropped a canonical coinbase row"
    );

    // Scenario: the trusted call at the same target keeps it too.
    assert_eq!(trusted(&core), block);
    assert!(
        core.coinbase_at(CHECKPOINT_HEIGHT).expect("read").is_some(),
        "the trusted mark move dropped a canonical coinbase row"
    );
}

/// RIB-05: a fork of a fork that excludes the mark is trimmed with its parent,
/// and the canonical rows stay.
#[test]
fn rib_05_a_fork_of_a_fork_trims() {
    let core = core_at_depth(2);
    let base = checkpoint();
    let root = extend(&base, 10, 1);
    assert_eq!(expect_accepted(&core, &root, None), root.len());

    // Fork A from root[2] (H+3): rows H+4..H+8, lighter than root.
    let a = extend(&root[2], 5, 20);
    assert_eq!(expect_accepted(&core, &a, None), a.len());
    // Fork B of A from a[1] (H+5): rows H+6..H+7.
    let b = extend(&a[1], 2, 40);
    assert_eq!(expect_accepted(&core, &b, None), b.len());
    let (a_fork, _) = core
        .locate(&a[0].block_hash())
        .expect("read")
        .expect("stored");
    let (b_fork, _) = core
        .locate(&b[0].block_hash())
        .expect("read")
        .expect("stored");
    assert_ne!(a_fork, b_fork);
    assert_eq!(core.best_fork().expect("read"), Some(0));

    // The mark moves to H+8 on the canonical chain.
    let mark = trusted(&core);
    assert_eq!(mark.height, CHECKPOINT_HEIGHT + 8);

    // A's tip is at the mark height, but its block is not the mark, so A goes
    // with B.
    assert!(
        core.locate(&a[0].block_hash()).expect("read").is_none(),
        "a fork that excludes the mark must be trimmed"
    );
    assert!(
        core.locate(&b[0].block_hash()).expect("read").is_none(),
        "a fork of a trimmed fork must be trimmed with it"
    );
    for height in CHECKPOINT_HEIGHT..=CHECKPOINT_HEIGHT + 8 {
        assert!(
            core.header_at(height).expect("read").is_some(),
            "canonical row {height} was trimmed"
        );
    }
    assert_eq!(
        core.state().expect("state").forks.len(),
        1,
        "only the canonical fork is live"
    );
}

// ── RIB-06: the work evidence ───────────────────────────────────────────────

/// RIB-06: the evidence compares cumulative work, at and one unit below the
/// expected value.
#[test]
fn rib_06_work_evidence() {
    let base = checkpoint();
    let run = extend(&base, 10, 1);
    let tip = *run.last().expect("tip");
    let probe = core_at_depth(1);
    assert_eq!(expect_accepted(&probe, &run, None), run.len());
    let received = received_work(&probe);

    // Scenario: Received equals expected. The evidence passes.
    let core = core_at_depth_with(1, received);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = u64::from(tip.time) + 60;
    assert!(matches!(check(&core, now), Readiness::Ready(_)));

    // Scenario: Received one below expected. The evidence fails.
    let core = core_at_depth_with(1, received + U256::from(1u64));
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    match check(&core, now) {
        Readiness::NotReady(Reason::WorkShort {
            received: got,
            expected,
        }) => {
            assert_eq!(U256::from_be_slice(&got.to_be_bytes()), received);
            assert_eq!(expected, received + U256::from(1u64));
        }
        other => panic!("expected WorkShort, got {other:?}"),
    }

    // Scenario: Received above expected. The evidence passes.
    let core = core_at_depth_with(1, received - U256::from(1u64));
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert!(matches!(check(&core, now), Readiness::Ready(_)));

    // Scenario: Testnet automatic. No estimate exists there.
    let core = testnet_core(1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(
        check(&core, now),
        Readiness::NotReady(Reason::PartitionUnchecked)
    );
}

/// RIB-06: without the test override, the production estimate is far above a
/// synthetic chain's work, so the call returns `WorkShort`.
#[test]
fn rib_06_production_estimate_is_short() {
    let core = Core::new(
        Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_final_confirmations(1)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint())]),
    )
    .expect("in-memory store");
    let run = extend(&checkpoint(), 10, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = u64::from(run[9].time) + 60;
    match check(&core, now) {
        Readiness::NotReady(Reason::WorkShort { received, expected }) => {
            assert!(
                U256::from_be_slice(&received.to_be_bytes()) < expected,
                "the production estimate must exceed synthetic work"
            );
        }
        other => panic!("expected WorkShort, got {other:?}"),
    }
}

// ── RIB-07: the estimate ────────────────────────────────────────────────────

/// RIB-07: the estimate is zero at a zero window, `U256::MAX` at genesis, and
/// saturates at `U256::MAX`.
#[test]
fn rib_07_the_estimate() {
    const GENESIS: u64 = 1_231_006_505;
    let mark = 1_789_801_745;

    // Scenario: Zero window.
    assert_eq!(estimated_work(mark, GENESIS, mark), U256::ZERO);
    // Scenario: One second from the mark.
    assert!(estimated_work(mark, GENESIS, mark + 1) > U256::ZERO);
    // Scenario: Genesis mark.
    assert_eq!(estimated_work(GENESIS, GENESIS, GENESIS + 1_000), U256::MAX);
    // Scenario: Saturation.
    assert_eq!(estimated_work(mark, GENESIS, u64::MAX), U256::MAX);

    assert!(is_checkpoint(0));
    assert!(is_checkpoint(DIFFICULTY_PERIOD));
}

// ── RIB-08: the estimate switch ─────────────────────────────────────────────

/// RIB-08: the estimate is enabled by default, and disabling it returns
/// `PartitionUnchecked` after the recency test.
#[test]
fn rib_08_estimate_switch() {
    // Scenario: Default. The estimate is on, the freshness window is one hour
    // and the depth is the coinbase maturity.
    let defaults = Config::in_memory(Network::Bitcoin);
    assert_eq!(defaults.estimate, Estimate::PowerLaw);
    assert_eq!(defaults.freshness, 3_600);
    assert_eq!(defaults.final_confirmations, COINBASE_MATURITY);

    // The setters and the test override.
    let configured = Config::in_memory(Network::Bitcoin)
        .with_estimate(Estimate::Disabled)
        .with_freshness(7_200)
        .with_final_confirmations(50)
        .with_estimate_override(U256::from(9u64));
    assert_eq!(configured.estimate, Estimate::Disabled);
    assert_eq!(configured.freshness, 7_200);
    assert_eq!(configured.final_confirmations, 50);
    assert_eq!(configured.estimate_override, Some(U256::from(9u64)));

    let base = checkpoint();
    let run = extend(&base, 10, 1);
    let tip = *run.last().expect("tip");
    let disabled = |depth: u64| {
        Core::new(
            Config::in_memory(Network::Bitcoin)
                .with_params(mainnet_params())
                .with_estimate(Estimate::Disabled)
                .with_final_confirmations(depth)
                .with_checkpoints(&[(CHECKPOINT_HEIGHT, base)]),
        )
        .expect("in-memory store")
    };

    // Scenario: Disabled. The target is above the mark and the tip is recent.
    let core = disabled(1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = u64::from(tip.time) + 60;
    assert_eq!(
        check(&core, now),
        Readiness::NotReady(Reason::PartitionUnchecked)
    );

    // Scenario: Disabled still needs a recent tip.
    assert_eq!(
        check(&core, now + 2 * 3_600),
        Readiness::NotReady(Reason::StaleTip)
    );

    // Scenario: Disabled inside the depth. The mark is returned first.
    let core = disabled(COINBASE_MATURITY);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(
        check(&core, now),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );
}

// ── RIB-09: the recent tip ──────────────────────────────────────────────────

/// RIB-09: the tip header's time is within the freshness window of the caller's
/// clock, in either direction, at the boundary and one second past it.
#[test]
fn rib_09_recent_tip() {
    let base = checkpoint();
    let run = extend(&base, 10, 1);
    let tip = *run.last().expect("tip");
    let tip_time = u64::from(tip.time);

    // Each call starts from a fresh core: a ready call can advance the mark,
    // which would make the next call return the mark before the recency test.
    let fresh = |freshness: u64, now: u64| {
        let core = Core::new(
            Config::in_memory(Network::Bitcoin)
                .with_params(mainnet_params())
                .with_estimate_override(EXPECTED_WORK)
                .with_final_confirmations(1)
                .with_freshness(freshness)
                .with_checkpoints(&[(CHECKPOINT_HEIGHT, base)]),
        )
        .expect("in-memory store");
        assert_eq!(expect_accepted(&core, &run, None), run.len());
        check(&core, now)
    };

    // Scenario: Behind by the window.
    assert!(matches!(
        fresh(3_600, tip_time + 3_600),
        Readiness::Ready(_)
    ));
    // Scenario: Behind by one second more.
    assert_eq!(
        fresh(3_600, tip_time + 3_601),
        Readiness::NotReady(Reason::StaleTip)
    );
    // Scenario: Ahead by the window.
    assert!(matches!(
        fresh(3_600, tip_time - 3_600),
        Readiness::Ready(_)
    ));
    // Scenario: Ahead by one second more.
    assert_eq!(
        fresh(3_600, tip_time - 3_601),
        Readiness::NotReady(Reason::StaleTip)
    );
    // Scenario: Configured window. Two hours pass at 119 minutes behind.
    assert!(matches!(
        fresh(2 * 3_600, tip_time - 119 * 60),
        Readiness::Ready(_)
    ));
}

// ── RIB-10: the effective clock ─────────────────────────────────────────────

/// RIB-10: the estimate runs on the greatest of the caller's clock, the stored
/// high-water mark and the chain time at the tip.
#[test]
fn rib_10_effective_clock() {
    let base = checkpoint();
    let run = extend(&base, 10, 1);
    let tip = *run.last().expect("tip");
    let tip_time = u64::from(tip.time);
    let mark_time = u64::from(base.time);
    let genesis_time = u64::from(genesis_block(Network::Bitcoin).header.time);

    // A production-estimate core, so the expected value is observable.
    let production = |depth: u64, parent_count: usize| {
        let core = Core::new(
            Config::in_memory(Network::Bitcoin)
                .with_params(mainnet_params())
                .with_final_confirmations(depth)
                .with_checkpoints(&[(CHECKPOINT_HEIGHT, base)]),
        )
        .expect("in-memory store");
        let run = extend(&base, parent_count, 1);
        assert_eq!(expect_accepted(&core, &run, None), run.len());
        core
    };

    let core = production(1, 10);
    // Scenario: Forward clock on a failed call. The high-water mark is stored,
    // and the mark and rows are unchanged.
    let high = tip_time + 10_000_000;
    let mark_before = core.finality_mark().expect("read").expect("a mark");
    let rows_before = stored(&core);
    assert_eq!(check(&core, high), Readiness::NotReady(Reason::StaleTip));
    assert_eq!(core.state().expect("state").now_hwm, Some(high));
    assert_eq!(core.finality_mark().expect("read"), Some(mark_before));
    assert_eq!(stored(&core), rows_before);

    // A greater forward clock raises the stored high-water mark.
    let higher = high + 1_000;
    assert_eq!(check(&core, higher), Readiness::NotReady(Reason::StaleTip));
    assert_eq!(core.state().expect("state").now_hwm, Some(higher));

    // Scenario: Backward clock. A fresh caller clock below the high-water mark
    // still estimates from the high-water mark.
    match check(&core, tip_time + 60) {
        Readiness::NotReady(Reason::WorkShort { expected, .. }) => {
            assert_eq!(expected, estimated_work(mark_time, genesis_time, higher));
        }
        other => panic!("expected WorkShort, got {other:?}"),
    }

    // RIB-04 and RIB-10: the trusted call advances the mark but does not change
    // the high-water mark.
    let mark = trusted(&core);
    assert_eq!(mark.height, CHECKPOINT_HEIGHT + 9);
    assert_eq!(core.state().expect("state").now_hwm, Some(higher));

    // Scenario: Chain time floor and Short chain. Fewer than 11 rows are
    // stored, so the chain time is the tip's own time and it floors the clock.
    let short = production(1, 2);
    let short_tip = canonical(&short, CHECKPOINT_HEIGHT + 2);
    let short_time = u64::from(short_tip.time);
    match check(&short, short_time - 1_000) {
        Readiness::NotReady(Reason::WorkShort { expected, .. }) => {
            assert_eq!(
                expected,
                estimated_work(mark_time, genesis_time, short_time)
            );
        }
        other => panic!("expected WorkShort, got {other:?}"),
    }

    // Scenario: Chain time floor with a full window. The chain time is the
    // median of the last 11 header times, not the tip's own time.
    let long = production(1, 20);
    let long_tip = canonical(&long, CHECKPOINT_HEIGHT + 20);
    let mut times: Vec<u64> = (0..11)
        .map(|offset| u64::from(canonical(&long, CHECKPOINT_HEIGHT + 20 - offset).time))
        .collect();
    times.sort_unstable();
    let median = times[5];
    assert!(median < u64::from(long_tip.time));
    match check(&long, median - 1_000) {
        Readiness::NotReady(Reason::WorkShort { expected, .. }) => {
            assert_eq!(expected, estimated_work(mark_time, genesis_time, median));
        }
        other => panic!("expected WorkShort, got {other:?}"),
    }
    assert_eq!(long.state().expect("state").now_hwm, Some(median));
}

// ── RIB-11: the automatic call ──────────────────────────────────────────────

/// RIB-11: the automatic call tests the conditions in order and returns the
/// mark or advances it.
#[test]
fn rib_11_automatic_call() {
    // Scenario: Mark at the depth. The mark and the rows are unchanged.
    let base = checkpoint();
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&base, 100, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let rows = stored(&core);
    let now = tip_clock(&core);
    assert_eq!(
        check(&core, now),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );
    assert_eq!(stored(&core), rows);
    // A standard-target return writes no clock value (RIB-10).
    assert_eq!(core.state().expect("state").now_hwm, None);

    // Scenario: Mark inside the depth.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&base, 90, 2);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let rows = stored(&core);
    assert_eq!(
        check(&core, tip_clock(&core)),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );
    assert_eq!(stored(&core), rows);

    // Scenario: Genesis tip. A genesis-only set has nothing to advance.
    let core = core_at_depth(0);
    assert_eq!(
        check(&core, CHECKPOINT_TIME as u64),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );

    // Scenario: Advance.
    let core = core_at_depth(COINBASE_MATURITY);
    let run = extend(&base, 200, 3);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = tip_clock(&core);
    let readiness = check(&core, now);
    let Readiness::Ready(block) = readiness else {
        panic!("expected ready, got {readiness:?}");
    };
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 100);
    assert_eq!(block.hash, run[99].block_hash());
    assert_eq!(
        core.finality_mark().expect("read").map(|mark| mark.height),
        Some(block.height)
    );

    // Scenario: Stale tip. The mark is unchanged.
    let core = core_at_depth(1);
    let run = extend(&base, 10, 4);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let tip = canonical(&core, CHECKPOINT_HEIGHT + 10);
    assert_eq!(
        check(&core, u64::from(tip.time) + 2 * 3_600),
        Readiness::NotReady(Reason::StaleTip)
    );
    assert_eq!(
        core.finalized_height().expect("read"),
        Some(CHECKPOINT_HEIGHT)
    );

    // Scenario: Testnet inside the depth. The mark is returned before the
    // network test.
    let core = testnet_core(COINBASE_MATURITY);
    let run = extend(&base, 10, 5);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    assert_eq!(
        check(&core, tip_clock(&core)),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );
}

// ── RIB-12: the zero-estimate target ────────────────────────────────────────

/// RIB-12: with zero expected work, the target is the clock-anchored block
/// minus the depth.
#[test]
fn rib_12_zero_estimate_target() {
    let base = checkpoint();

    // Scenario: Zero estimate returns the mark. A 101-block tip keeps the
    // standard target above the mark, but the chain-time floor makes the
    // clock-anchored block `tip - 5`, so the zero-estimate target saturates at
    // the first stored block and the call returns the mark.
    let core = core_at_depth_with(COINBASE_MATURITY, U256::ZERO);
    let run = extend(&base, 101, 1);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let rows = stored(&core);
    let now = u64::from(run[4].time);
    assert_eq!(
        check(&core, now),
        Readiness::Ready(TrustedBlock {
            height: CHECKPOINT_HEIGHT,
            hash: base.block_hash(),
            time: u64::from(base.time),
        })
    );
    assert_eq!(
        core.finalized_height().expect("read"),
        Some(CHECKPOINT_HEIGHT)
    );
    assert_eq!(stored(&core), rows);
    assert_eq!(
        core.state().expect("state").now_hwm,
        Some(u64::from(base.time) + 96),
        "the chain time is the median of the last 11 header times"
    );

    // Scenario: Zero estimate returns an existing mark. The mark is already
    // above the zero-estimate target, so the call must not move it.
    let core = core_at_depth_with(2, U256::ZERO);
    let run = extend(&base, 10, 8);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let first = trusted(&core);
    assert_eq!(first.height, CHECKPOINT_HEIGHT + 8);
    let more = mine(run[9].block_hash(), run[9].time + 1, 80);
    assert_eq!(expect_accepted(&core, &[more], None), 1);
    // The chain time of the new tip is H+6, so the zero-estimate target is
    // H+4, below the mark.
    let now = u64::from(run[0].time);
    assert_eq!(check(&core, now), Readiness::Ready(first));
    assert_eq!(
        core.finalized_height().expect("read"),
        Some(first.height),
        "a zero-estimate target below the mark moved the mark"
    );

    // Scenario: Zero estimate advances. A ten-block tip with a depth of two
    // names the block at `tip - 2`.
    let core = core_at_depth_with(2, U256::ZERO);
    let run = extend(&base, 10, 2);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = tip_clock(&core);
    let readiness = check(&core, now);
    let Readiness::Ready(block) = readiness else {
        panic!("expected ready, got {readiness:?}");
    };
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 8);
    assert_eq!(block.hash, run[7].block_hash());
    assert_eq!(
        core.finality_mark().expect("read").map(|mark| mark.height),
        Some(block.height)
    );

    // The clock-anchored block includes a header at exactly the effective
    // clock: the latest block at or before the caller's time.
    let core = core_at_depth_with(1, U256::ZERO);
    let run = extend(&base, 10, 5);
    assert_eq!(expect_accepted(&core, &run, None), run.len());
    let now = u64::from(run[8].time);
    let readiness = check(&core, now);
    let Readiness::Ready(block) = readiness else {
        panic!("expected ready, got {readiness:?}");
    };
    assert_eq!(block.height, CHECKPOINT_HEIGHT + 8);
    assert_eq!(block.hash, run[7].block_hash());

    // The recency condition still applies with a zero estimate. A fresh core
    // keeps the target above the mark, so the recency test runs.
    let stale_core = core_at_depth_with(2, U256::ZERO);
    let stale_run = extend(&base, 10, 3);
    assert_eq!(
        expect_accepted(&stale_core, &stale_run, None),
        stale_run.len()
    );
    let stale = u64::from(stale_run[9].time) + 2 * 3_600;
    assert_eq!(
        check(&stale_core, stale),
        Readiness::NotReady(Reason::StaleTip)
    );
}

// ── the readiness state machine ─────────────────────────────────────────────

/// The confirmation depth the machine's readiness calls use. It is small so a
/// short delivery universe can move the mark and exercise the gate and the trim.
const READINESS_DEPTH: u64 = 2;
/// The automatic call's default freshness window, in seconds.
const FRESHNESS: u64 = 3_600;

/// The failure seeds for the readiness machine.
const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/rootstock_ibd_readiness.txt"
);

/// The header-chain model plus the readiness dimensions.
///
/// The chain model owns the delivery and fork state. This model owns the
/// policy: the mark, the high-water mark, the estimate switch and the
/// zero-estimate target. A later capability can embed this model in the same
/// way.
#[derive(Clone, Debug)]
struct ReadinessModel {
    chain: HeaderModel,
    mark_height: u64,
    mark_hash: BlockHash,
    high_water: Option<u64>,
    /// The expected work the automatic call compares against. Zero exercises
    /// the zero-estimate target; a value above the fixture's work exercises
    /// `WorkShort`.
    expected: U256,
    /// Whether the automatic estimate is enabled.
    estimate_enabled: bool,
    last: ReadinessPrediction,
}

impl ReadinessModel {
    fn new(chain: HeaderModel, expected: U256, estimate_enabled: bool) -> Self {
        let last = ReadinessPrediction::Chain(chain.last.clone());
        let mark_hash = chain.universe.genesis.block_hash();
        Self {
            chain,
            mark_height: CHECKPOINT_HEIGHT,
            mark_hash,
            high_water: None,
            expected,
            estimate_enabled,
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

    /// The trusted block the call would return for `height`.
    fn trusted_block(&self, height: u64) -> TrustedBlock {
        let (header, _) = self.chain.chain_row(self.chain.best_fork, height);
        TrustedBlock {
            height,
            hash: header.block_hash(),
            time: u64::from(header.time),
        }
    }

    /// The cumulative work from the mark to the best tip.
    fn received_work(&self) -> Work {
        let tip = self.chain.tip();
        let (_, from) = self.chain.chain_row(self.chain.best_fork, self.mark_height);
        let (_, to) = self.chain.chain_row(self.chain.best_fork, tip);
        to - from
    }

    /// Move the mark and trim every fork that excludes it.
    fn advance_mark(&mut self, height: u64) {
        self.mark_height = height;
        self.mark_hash = self
            .chain
            .chain_block(self.chain.best_fork, height)
            .expect("the target is on the best chain");
        self.chain.trim_forks(height, self.mark_hash);
    }

    /// The highest best-chain height at or before `clock`, from the spec.
    fn clock_anchored_block(&self, clock: u64) -> u64 {
        let mut height = self.chain.tip();
        loop {
            if u64::from(self.chain.chain_row(self.chain.best_fork, height).0.time) <= clock {
                return height;
            }
            assert!(
                height > CHECKPOINT_HEIGHT,
                "the checkpoint time is after the effective clock"
            );
            height -= 1;
        }
    }

    /// Apply one readiness call to the model.
    fn readiness(mut self, trusted: bool, now: Option<u64>) -> Self {
        let tip = self.chain.tip();
        let tip_time = self.chain.tip_time();
        let standard = tip.saturating_sub(READINESS_DEPTH).max(CHECKPOINT_HEIGHT);

        // The standard target at or below the mark is already final.
        if standard <= self.mark_height {
            self.last = ReadinessPrediction::Readiness(Readiness::Ready(
                self.trusted_block(self.mark_height),
            ));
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
                self.last = ReadinessPrediction::Readiness(Readiness::NotReady(Reason::StaleTip));
                return self;
            }
            if !self.estimate_enabled {
                self.last =
                    ReadinessPrediction::Readiness(Readiness::NotReady(Reason::PartitionUnchecked));
                return self;
            }
            let expected = self.expected;
            let received = self.received_work();
            if U256::from_be_bytes(received.to_be_bytes()) < expected {
                self.last =
                    ReadinessPrediction::Readiness(Readiness::NotReady(Reason::WorkShort {
                        received,
                        expected,
                    }));
                return self;
            }

            // A zero estimate does not fail: the depth alone decides, from the
            // latest block at or before the effective clock.
            let target = if expected.is_zero() {
                self.clock_anchored_block(effective)
                    .saturating_sub(READINESS_DEPTH)
                    .max(CHECKPOINT_HEIGHT)
            } else {
                standard
            };
            if target <= self.mark_height {
                self.last = ReadinessPrediction::Readiness(Readiness::Ready(
                    self.trusted_block(self.mark_height),
                ));
                return self;
            }
            let block = self.trusted_block(target);
            self.advance_mark(target);
            self.last = ReadinessPrediction::Readiness(Readiness::Ready(block));
            return self;
        }

        let block = self.trusted_block(standard);
        self.advance_mark(standard);
        self.last = ReadinessPrediction::Readiness(Readiness::Ready(block));
        self
    }

    /// Apply one submission, with the fork gate the chain capability delegates
    /// to readiness.
    fn submit(&mut self, batch: &[usize]) {
        if let Some((fork, height)) = self.first_new_parent(batch)
            && (height < self.mark_height
                || !self.chain.contains(fork, self.mark_height, self.mark_hash))
        {
            self.last = ReadinessPrediction::ForkBelowFinalized {
                fork: height + 1,
                finalized: self.mark_height,
            };
            return;
        }
        self.chain.submit(batch);
        self.last = ReadinessPrediction::Chain(self.chain.last.clone());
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
enum ReadinessPrediction {
    Chain(HeaderPrediction),
    ForkBelowFinalized { fork: u64, finalized: u64 },
    Readiness(Readiness),
}

#[derive(Clone, Debug)]
enum ReadinessAction {
    Submit { batch: Vec<usize>, now: Option<u64> },
    Check { now: u64 },
    CheckTrusted,
}

#[derive(Clone, Debug)]
struct ReadinessTransition {
    action: ReadinessAction,
}

struct ReadinessMachine;

impl ReferenceStateMachine for ReadinessMachine {
    type State = ReadinessModel;
    type Transition = ReadinessTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let universe = header_universe();
        (
            prop_oneof![
                Just(U256::ZERO),
                Just(EXPECTED_WORK),
                Just(U256::from(1_000u64)),
            ],
            any::<bool>(),
        )
            .prop_map(move |(expected, estimate_enabled)| {
                ReadinessModel::new(
                    HeaderModel::new(universe.clone()),
                    expected,
                    estimate_enabled,
                )
            })
            .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let batches = state.chain.universe.batches.clone();
        let tip_time = state.chain.tip_time();
        let fresh = tip_time + 60;
        let early = tip_time.saturating_sub(600);
        let stale = tip_time + 2 * FRESHNESS;
        let submit =
            (0..batches.len(), prop_oneof![Just(NOW), Just(fresh)]).prop_map(move |(i, now)| {
                ReadinessTransition {
                    action: ReadinessAction::Submit {
                        batch: batches[i].clone(),
                        now: Some(now),
                    },
                }
            });
        prop_oneof![
            4 => submit,
            2 => Just(ReadinessTransition {
                action: ReadinessAction::Check { now: fresh },
            }),
            1 => Just(ReadinessTransition {
                action: ReadinessAction::Check { now: early },
            }),
            1 => Just(ReadinessTransition {
                action: ReadinessAction::Check { now: stale },
            }),
            2 => Just(ReadinessTransition {
                action: ReadinessAction::CheckTrusted,
            }),
        ]
        .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match &transition.action {
            ReadinessAction::Submit { batch, .. } => state.submit(batch),
            ReadinessAction::Check { now } => state = state.readiness(false, Some(*now)),
            ReadinessAction::CheckTrusted => state = state.readiness(true, None),
        }
        state
    }
}

impl StateMachineTest for ReadinessMachine {
    type SystemUnderTest = HeaderSut;
    type Reference = ReadinessMachine;

    fn init_test(model: &ReadinessModel) -> HeaderSut {
        let config = Config::in_memory(Network::Bitcoin)
            .with_params(mainnet_params())
            .with_estimate_override(model.expected)
            .with_final_confirmations(READINESS_DEPTH)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, model.chain.universe.genesis)]);
        let config = if model.estimate_enabled {
            config
        } else {
            config.with_estimate(Estimate::Disabled)
        };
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
        model: &ReadinessModel,
        transition: ReadinessTransition,
    ) -> HeaderSut {
        let headers: Vec<BitcoinHeader> = match &transition.action {
            ReadinessAction::Submit { batch, .. } => batch
                .iter()
                .map(|&i| model.chain.universe.headers[i])
                .collect(),
            _ => Vec::new(),
        };
        let before = sut.core.state().expect("state");
        let outcome = match &transition.action {
            ReadinessAction::Submit { now, .. } => sut.core.apply(Action::SubmitBitcoinHeaders {
                headers: &headers,
                now: *now,
            }),
            ReadinessAction::Check { now } => sut
                .core
                .apply(Action::CheckRootstockIbdReadiness { now: *now }),
            ReadinessAction::CheckTrusted => {
                sut.core.apply(Action::CheckRootstockIbdReadinessTrusted)
            }
        };
        let after = sut.core.state().expect("state");
        assert_readiness_outcome(&model.last, &outcome, &before, &after);
        sut.last_work = work(&sut.core);
        sut
    }

    fn check_invariants(sut: &HeaderSut, model: &ReadinessModel) {
        check_chain_invariants(sut, &model.chain);

        let state = sut.core.state().expect("state");
        let (mark_header, _) = model
            .chain
            .chain_row(model.chain.best_fork, model.mark_height);
        assert_eq!(
            state.finalized,
            Some(FinalizedMark {
                height: model.mark_height,
                hash: model.mark_hash,
                time: u64::from(mark_header.time),
            }),
            "the finality mark diverged"
        );
        assert!(
            model
                .chain
                .contains(model.chain.best_fork, model.mark_height, model.mark_hash),
            "the best chain lost the finality mark"
        );
        assert_eq!(
            state.now_hwm, model.high_water,
            "the high-water mark diverged"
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

fn assert_readiness_outcome(
    prediction: &ReadinessPrediction,
    outcome: &Result<Outcome, Error>,
    before: &CoreState,
    after: &CoreState,
) {
    match prediction {
        ReadinessPrediction::Chain(chain) => assert_outcome(chain, outcome, before, after),
        ReadinessPrediction::ForkBelowFinalized { fork, finalized } => match outcome {
            Err(Error::ForkBelowFinalized {
                fork: got_fork,
                finalized: got_mark,
            }) => {
                assert_eq!((*got_fork, *got_mark), (*fork, *finalized));
                assert_eq!(before, after, "a refused fork changed the store");
            }
            other => panic!("expected ForkBelowFinalized, got {other:?}"),
        },
        ReadinessPrediction::Readiness(expected) => match outcome {
            Ok(Outcome::ReadinessChecked(got)) => {
                assert_eq!(got, expected, "the readiness decision diverged");
            }
            other => panic!("expected ReadinessChecked, got {other:?}"),
        },
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: proptest_cases(64),
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(REGRESSION_FILE))),
        .. ProptestConfig::default()
    })]

    /// RIB-01, RIB-02, RIB-05 and RIB-10 to RIB-12 over delivery sequences:
    /// submissions, automatic calls and trusted calls, with the estimate
    /// enabled or disabled and expected work at zero, at the fixture value and
    /// above the fixture's work.
    #[test]
    fn rootstock_ibd_readiness_machine_matches_the_spec(sequential 1..24 => ReadinessMachine);
}
