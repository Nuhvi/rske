//! Executable specification for the `bitcoin-header-chain` capability.
//!
//! This file holds the deterministic `btc_*` scenarios. The generated
//! state-machine model and the Bitcoin property live in
//! `state_machine/`, so the structural invariants have one home.
//!
//! Each test seeds only the state the scenario needs, applies the named
//! transition(s), and asserts the exact rows, forks, work, canonical chain or
//! error. Assertions that prove a spec scenario are marked `// Scenario: ...`.
//!
//! The per-header consensus rules live in `bitcoin_header_validation.rs`. This
//! file owns the store's tree, fork, best-chain and checkpoint rules.
//!
//! Run just this capability's spec:
//!
//! ```text
//! cargo test -p rsk-core --lib specs::bitcoin_header_chain
//! cargo test -p rsk-core --lib specs::state_machine
//! ```

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::{BlockHash, Header as BitcoinHeader};
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;

use super::support::{
    CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, History, NOW, canonical_chain, chain_config,
    core_from_history, core_from_history_without_canonical, expect_accepted, expect_err, mine,
    mine_bad, mine_with_bits, submit, synthetic_core,
};
use crate::{Config, Core, DIFFICULTY_PERIOD, Error, Outcome, SubmitBitcoinOutcome, header_work};

// ══════════════════════════════════════════════════════════════════════════════
// Scenario tests (BTC-00 to BTC-12)
//
// Each test seeds only the history it needs and asserts the concrete contract.
// The `// Scenario:` comments name the spec scenario each block proves. The
// generated model and its invariants live in `state_machine/`.
// ══════════════════════════════════════════════════════════════════════════════

// ── Checkpoints and store identity (BTC-00 to BTC-03) ──────────────────

/// BTC-00: opening an empty store initializes it with the trusted
/// checkpoints.
///
/// Seeds a two-entry set and asserts the base trunk, the stored rows, the
/// initial cumulative work and the canonical chain. Malformed sets are refused.
#[test]
fn btc_00_trusted_checkpoints() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 1);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let core = Core::try_new(
        Config::in_memory(Network::Bitcoin)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (high, second)]),
    )
    .expect("in-memory store");

    let state = core.state().expect("state");

    // Scenario: Fresh store
    assert_eq!(state.best_fork, Some(0));
    assert_eq!(state.forks.len(), 1);
    let trunk = &state.forks[0];
    assert_eq!(trunk.id, 0);
    assert_eq!(trunk.parent, None);
    assert_eq!(trunk.forkpoint, CHECKPOINT_HEIGHT);
    assert_eq!(trunk.tip_height, high);
    assert_eq!(trunk.tip_hash, second.block_hash().to_byte_array());

    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    assert_eq!(stored.len(), 2);
    assert_eq!(
        (stored[0].fork, stored[0].height, stored[0].hash),
        (0, CHECKPOINT_HEIGHT, first.block_hash())
    );
    assert_eq!(
        (stored[1].fork, stored[1].height, stored[1].hash),
        (0, high, second.block_hash())
    );

    // Scenario: Initial cumulative work
    // One full period at the first checkpoint's bits, plus the second
    // checkpoint's own work.
    let expected_work = U256::from(2016u64)
        * U256::from_be_slice(&header_work(&first).to_be_bytes())
        + U256::from_be_slice(&header_work(&second).to_be_bytes());
    assert_eq!(trunk.tip_work, expected_work.to_be_bytes());

    assert_eq!(canonical_chain(&core), vec![first, second]);

    // Scenario: Malformed checkpoint set
    // A start that is not a period boundary and a gap that is not one period
    // are both refused before a store is initialized.
    let not_a_boundary = Core::try_new(
        Config::in_memory(Network::Bitcoin).with_checkpoints(&[(CHECKPOINT_HEIGHT + 1, first)]),
    );
    assert!(
        matches!(not_a_boundary, Err(Error::Internal(_))),
        "a non-boundary start must be refused"
    );
    let uneven = Core::try_new(
        Config::in_memory(Network::Bitcoin)
            .with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (high + 1, second)]),
    );
    assert!(
        matches!(uneven, Err(Error::Internal(_))),
        "a non-period-spaced set must be refused"
    );
}

/// BTC-01: the trusted set starts at the network genesis and holds a header.
///
/// A genesis-only set opens; a non-genesis first entry and an empty set fail
/// with `CheckpointFormat`.
#[test]
fn btc_01_checkpoint_validity() {
    let genesis = bitcoin::blockdata::constants::genesis_block(Network::Bitcoin).header;

    // Scenario: A genesis-only set opens
    // The public positional path accepts the real genesis and sets the floor.
    let core =
        Core::try_new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[genesis]))
            .expect("a genesis-only set opens");
    assert_eq!(core.state().expect("state").checkpoint_floor, Some(0));

    // Scenario: First entry is not genesis
    let bad = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let err =
        match Core::try_new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[bad])) {
            Ok(_) => panic!("a non-genesis first entry must be refused"),
            Err(err) => err,
        };
    assert!(
        matches!(err, Error::CheckpointFormat { line: 0, .. }),
        "got {err:?}"
    );

    // Scenario: Empty set
    let err = match Core::try_new(Config::in_memory(Network::Bitcoin).with_trusted_checkpoints(&[]))
    {
        Ok(_) => panic!("an empty set must be refused"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::CheckpointFormat { .. }), "got {err:?}");
}

/// BTC-02: reopening compares the network and every stored checkpoint, and
/// changes nothing.
///
/// Covers the same set, a longer set above the tip, a different network, a
/// different entry at the first and the highest height, a matching higher entry
/// that is adopted and prunes, and a conflicting higher entry that is refused.
#[test]
fn btc_02_store_identity() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 1);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;

    // A history with two checkpoints, one transient trunk step and a winning
    // fork that reaches the next period boundary. The 2016 fork rows are state,
    // not submissions, so they are not mined.
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first), (high, second)]);
    let trunk_step = mine(second.block_hash(), second.time + 1, 10);
    history.push_trunk(&[trunk_step]);
    let boundary_run = seeded_contiguous(second, DIFFICULTY_PERIOD as usize, 100);
    let boundary = *boundary_run.last().expect("a boundary");
    let fork_id = history.add_fork(0, high, &boundary_run);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, fork_id, "the boundary fork is heavier");
    let checkpoints = [(CHECKPOINT_HEIGHT, first), (high, second)];

    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let before = core.state().expect("state");
    let before_rows = core.stored_headers().expect("read").count();
    let (core, result) = reopen_in_place(core, Network::Bitcoin, &checkpoints);
    assert!(result.is_ok(), "the same checkpoint set reopens");
    // Scenario: Reopen
    // The same set: the open succeeds and adds no header.
    assert_eq!(core.state().expect("state"), before);
    assert_eq!(core.stored_headers().expect("read").count(), before_rows);
    drop(core);

    // Scenario: Longer checkpoint set above the tip
    // A third entry above the tip is ignored and not adopted.
    let tip_history = History::new(checkpoints.to_vec());
    let core = core_from_history(chain_config(), &tip_history).expect("seeded core");
    let tip = core.state().expect("state");
    let third = mine(second.block_hash(), second.time + 2, 2);
    let longer = [
        (CHECKPOINT_HEIGHT, first),
        (high, second),
        (high + DIFFICULTY_PERIOD, third),
    ];
    let core = reopen(core, Network::Bitcoin, &longer).expect("longer checkpoint set");
    assert_eq!(core.tip_height().expect("read"), Some(high));
    assert_eq!(core.state().expect("state"), tip);
    assert_eq!(
        core.header_at(high + DIFFICULTY_PERIOD).expect("read"),
        None
    );
    drop(core);

    // Scenario: Different network
    // A different network is refused before the checkpoint comparison.
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let (core, result) = reopen_in_place(core, Network::Testnet, &checkpoints);
    match result {
        Err(Error::NetworkMismatch {
            stored: Network::Bitcoin,
            opened: Network::Testnet,
        }) => {}
        other => panic!("expected NetworkMismatch, got {other:?}"),
    }
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // Scenario: Different checkpoint
    // A different header at a checkpoint height is refused; the store is
    // unchanged.
    let other = mine(BlockHash::all_zeros(), CHECKPOINT_TIME + 3, 3);
    let wrong = [(CHECKPOINT_HEIGHT, other), (high, second)];
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let (core, result) = reopen_in_place(core, Network::Bitcoin, &wrong);
    assert!(matches!(
        result,
        Err(Error::CheckpointMismatch { height, .. }) if height == CHECKPOINT_HEIGHT
    ));
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // The comparison visits every configured checkpoint, not only the first.
    let other_high = mine(second.block_hash(), CHECKPOINT_TIME + 4, 4);
    let wrong_high = [(CHECKPOINT_HEIGHT, first), (high, other_high)];
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let (core, result) = reopen_in_place(core, Network::Bitcoin, &wrong_high);
    assert!(matches!(
        result,
        Err(Error::CheckpointMismatch { height, .. }) if height == high
    ));
    assert_eq!(core.state().expect("state"), before);
    drop(core);

    // Scenario: Matching higher checkpoint
    // The synced boundary matches the fork's tip, so the open adopts it, raises
    // the floor and prunes the transient trunk row.
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let synced_state = core.state().expect("state");
    let matching_longer = [
        (CHECKPOINT_HEIGHT, first),
        (high, second),
        (high + DIFFICULTY_PERIOD, boundary),
    ];
    let core =
        reopen(core, Network::Bitcoin, &matching_longer).expect("reopen with a matching boundary");
    let adopted = core.state().expect("state");
    assert_eq!(adopted.checkpoint_floor, Some(high + DIFFICULTY_PERIOD));
    assert_eq!(adopted.best_fork, synced_state.best_fork);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(high + DIFFICULTY_PERIOD)
    );
    let trunk = adopted
        .forks
        .iter()
        .find(|fork| fork.id == 0)
        .expect("the base trunk");
    assert_eq!(trunk.tip_height, high);
    let stored: std::collections::HashSet<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("row").hash)
        .collect();
    assert!(
        !stored.contains(&trunk_step.block_hash()),
        "the transient trunk row is pruned"
    );

    // Scenario: Shorter set
    // Reopening with the original shorter set adopts nothing, keeps the high
    // floor and leaves the tip alone.
    let core = reopen(core, Network::Bitcoin, &checkpoints).expect("shorter checkpoint set");
    assert_eq!(core.state().expect("state"), adopted);
    drop(core);

    // Scenario: Conflicting higher checkpoint
    // A different header at the synced boundary is refused; the store is
    // unchanged.
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    let (core, result) = reopen_in_place(
        core,
        Network::Bitcoin,
        &[
            (CHECKPOINT_HEIGHT, first),
            (high, second),
            (high + DIFFICULTY_PERIOD, third),
        ],
    );
    assert!(matches!(
        result,
        Err(Error::CheckpointMismatch { height, .. }) if height == high + DIFFICULTY_PERIOD
    ));
    assert_eq!(core.state().expect("state"), synced_state);
}

/// BTC-03: the checkpoint floor decides which forks a submission may start.
///
/// Covers the first header above the floor, a fork below the floor, the first
/// fork above the floor, extension, a deep reorg, a genesis floor and testnet's
/// long-gap first header.
#[test]
fn btc_03_checkpoint_floor() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let second = mine(first.block_hash(), CHECKPOINT_TIME + 1, 0);
    let core = core_from_history(
        chain_config(),
        &History::new(vec![(CHECKPOINT_HEIGHT, first), (high, second)]),
    )
    .expect("seeded core");

    // Extend the highest entry so it stops being the tip: only then can a
    // submission fork from it.
    // Scenario: First header above the floor
    let above = mine(second.block_hash(), CHECKPOINT_TIME + 2, 100);
    assert_eq!(expect_accepted(&core, &[above], None), 1);

    // Scenario: Fork below the floor
    let below = mine(first.block_hash(), CHECKPOINT_TIME + 3, 101);
    let err = expect_err(&core, &[below], None);
    assert!(
        matches!(
            err,
            Error::ForkBelowCheckpoint { fork, checkpoint }
                if fork == CHECKPOINT_HEIGHT + 1 && checkpoint == high
        ),
        "got {err:?}"
    );

    // Scenario: First fork above the floor
    // The highest entry is not a tip, so a different first header forks it.
    let sibling = mine(second.block_hash(), CHECKPOINT_TIME + 4, 102);
    assert_eq!(expect_accepted(&core, &[sibling], None), 1);

    // Scenario: Extension skips the floor
    let next = mine(sibling.block_hash(), CHECKPOINT_TIME + 5, 103);
    assert_eq!(expect_accepted(&core, &[next], None), 1);

    // Scenario: Deep reorg above the floor
    // The fork from the floor plus one is now strictly heavier.
    assert_ne!(
        core.state().expect("state").best_fork,
        Some(0),
        "the fork above the floor is best"
    );

    // Scenario: Floor at genesis
    let genesis = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 200);
    let core =
        core_from_history(chain_config(), &History::new(vec![(0, genesis)])).expect("seeded core");
    assert_eq!(
        core.state().expect("state").checkpoint_floor,
        Some(0),
        "the set holds genesis only"
    );
    let child = mine(genesis.block_hash(), CHECKPOINT_TIME + 1, 201);
    assert_eq!(expect_accepted(&core, &[child], None), 1);

    // Scenario: Testnet first header after a long gap
    // A normal parent at the floor; the long gap expects the limit bits.
    let normal = 0x200c_cccc;
    let parent = mine_with_bits(BlockHash::all_zeros(), CHECKPOINT_TIME, 300, normal);
    let core = synthetic_core(Network::Testnet, &[(CHECKPOINT_HEIGHT, parent)]);
    let slow = mine_with_bits(parent.block_hash(), parent.time + 1_201, 301, EASY_BITS);
    assert_eq!(expect_accepted(&core, &[slow], None), 1);
}

// ── Batch contract (BTC-04 to BTC-06) ──────────────────────────────────

/// The initial checkpoint every chain test starts from.
fn initial_checkpoint() -> BitcoinHeader {
    mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0)
}

/// `count` contiguous headers above `parent`.
fn contiguous(parent: BitcoinHeader, count: usize, tag: u32) -> Vec<BitcoinHeader> {
    let mut out = Vec::with_capacity(count);
    let mut prev = parent;
    for offset in 0..count {
        let next = mine(prev.block_hash(), prev.time + 1, tag + offset as u32);
        out.push(next);
        prev = next;
    }
    out
}

/// `count` contiguous headers above `parent`, not mined.
///
/// Seeded history rows are never submitted, so they do not need proof of work.
/// Use this for the setup of a scenario; use [`contiguous`] for headers that
/// the test actually submits.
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

/// An initialized core with a stored trunk of `count` headers above the
/// initial checkpoint.
fn store_with_trunk(count: usize) -> (Core, BitcoinHeader, Vec<BitcoinHeader>) {
    let checkpoint = initial_checkpoint();
    let trunk = contiguous(checkpoint, count, 0);
    let core = core_from_history(
        chain_config(),
        &History::trunk(CHECKPOINT_HEIGHT, checkpoint, &trunk),
    )
    .expect("seeded core");
    (core, checkpoint, trunk)
}

/// Reopen a seeded store with a checkpoint set, keeping the handle even when
/// the open is refused.
fn reopen_in_place(
    core: Core,
    network: Network,
    checkpoints: &[(u64, BitcoinHeader)],
) -> (Core, Result<(), Error>) {
    let config = Config::in_memory(network).with_checkpoints(checkpoints);
    core.reopen_with(config)
}

/// Reopen a seeded store with a checkpoint set.
fn reopen(
    core: Core,
    network: Network,
    checkpoints: &[(u64, BitcoinHeader)],
) -> Result<Core, Error> {
    let (next, result) = reopen_in_place(core, network, checkpoints);
    result.map(|()| next)
}

/// BTC-04: a refused submission changes nothing, and a failed fork leaves no
/// fork.
///
/// Covers a fork followed by a broken link and a batch with bad proof of work;
/// both compare the full store before and after.
#[test]
fn btc_04_atomicity() {
    let (core, _, trunk) = store_with_trunk(5);
    let before = core.state().expect("state");
    let stored = || {
        core.stored_headers()
            .expect("read")
            .map(|row| row.expect("read"))
            .collect::<Vec<_>>()
    };
    let stored_before = stored();

    // Scenario: Fork then failure
    // A new fork from a non-tip parent, then a broken link.
    let first = mine(trunk[1].block_hash(), trunk[1].time + 1, 10);
    let rogue = mine(trunk[3].block_hash(), trunk[3].time + 1, 11);
    let err = expect_err(&core, &[first, rogue], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 4
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a failed fork changed the tree"
    );
    assert_eq!(stored(), stored_before, "a failed fork stored a header");

    // Scenario: Refused batch
    // A refused batch on the best fork.
    let bad = mine_bad(trunk[4].block_hash(), trunk[4].time + 1, EASY_BITS);
    let err = expect_err(&core, &[bad], None);
    assert!(matches!(err, Error::BadPow { .. }));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a refused batch changed the tree"
    );
    assert_eq!(stored(), stored_before, "a refused batch stored a header");
}

/// BTC-05: the store skips the stored prefix, and a no-op changes nothing.
///
/// Covers a repeated prefix plus one new header, an all-stored batch, an empty
/// batch and a prefix on a losing fork.
#[test]
fn btc_05_idempotency() {
    let (core, _, trunk) = store_with_trunk(6);

    // Scenario: Repeated prefix
    // A repeated prefix plus one new header.
    let next = mine(trunk[5].block_hash(), trunk[5].time + 1, 20);
    let mut batch = trunk[3..].to_vec();
    batch.push(next);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    assert!(
        core.stored_headers()
            .expect("read")
            .map(|row| row.expect("read").hash)
            .any(|hash| hash == next.block_hash()),
        "the new header is not stored"
    );

    // Scenario: All stored
    // The whole trunk is stored: a no-op.
    let before = core.state().expect("state");
    assert_eq!(expect_accepted(&core, &trunk, None), 0);
    assert_eq!(
        core.state().expect("state"),
        before,
        "an all-stored batch changed the store"
    );

    // Scenario: Empty
    // An empty batch is a no-op too.
    let before = core.state().expect("state");
    assert_eq!(expect_accepted(&core, &[], Some(NOW)), 0);
    assert_eq!(
        core.state().expect("state"),
        before,
        "an empty batch changed the store"
    );

    // Scenario: Prefix on a losing fork
    // A prefix on a losing fork extends that fork.
    let (core, _, trunk) = store_with_trunk(5);
    let branch = contiguous(trunk[1], 2, 30);
    assert_eq!(expect_accepted(&core, &branch, None), 2);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0), "the light branch became best");
    let branch_id = state
        .forks
        .iter()
        .find(|fork| fork.forkpoint == CHECKPOINT_HEIGHT + 3 && fork.parent == Some(0))
        .expect("the branch fork is listed")
        .id;

    let new = mine(branch[1].block_hash(), branch[1].time + 1, 40);
    let mut batch = branch.clone();
    batch.push(new);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0), "the tying branch became best");
    let branch_tip = state
        .forks
        .iter()
        .find(|fork| fork.id == branch_id)
        .expect("the branch fork is listed");
    assert_eq!(branch_tip.tip_height, CHECKPOINT_HEIGHT + 5);
    assert_eq!(branch_tip.tip_hash, new.block_hash().to_byte_array());
}

/// BTC-06: every new header names the header before it.
///
/// Covers a gap inside the new run, a bad prefix link and a stored header after
/// a new header; each fails with `LinkBreak` at the exact height.
#[test]
fn btc_06_contiguity() {
    let (core, _, trunk) = store_with_trunk(8);
    let before = core.state().expect("state");

    // Scenario: Gap in the new run
    // A gap in the new run.
    let h1 = mine(trunk[7].block_hash(), trunk[7].time + 1, 50);
    let h3 = mine(trunk[6].block_hash(), trunk[6].time + 1, 51);
    let err = expect_err(&core, &[h1, h3], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 10
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a gap changed the store"
    );

    // Scenario: Prefix link
    // The first new header does not name the last skipped header.
    let rogue = mine(trunk[5].block_hash(), trunk[5].time + 1, 52);
    let mut batch = trunk[0..2].to_vec();
    batch.push(rogue);
    let err = expect_err(&core, &batch, None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 3
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a bad prefix link changed the store"
    );

    // Scenario: Stored header after a new header
    // A stored header after a new header is not skipped.
    let first = mine(trunk[2].block_hash(), trunk[2].time + 1, 53);
    let err = expect_err(&core, &[first, trunk[4]], None);
    assert!(matches!(
        err,
        Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 5
    ));
    assert_eq!(
        core.state().expect("state"),
        before,
        "a stored header after a new header changed the store"
    );
}

/// BTC-06: the skip is a *linked* run, not any leading stored headers.
///
/// Two stored headers with a missing ancestor between them are not a prefix:
/// the second one has to be checked as the first new header and fail the link.
#[test]
fn btc_06_a_stored_batch_with_a_gap_is_not_a_noop() {
    let (core, _, trunk) = store_with_trunk(8);
    let before = core.state().expect("state");

    // Both headers are stored, but trunk[4] does not name trunk[1].
    let err = expect_err(&core, &[trunk[1], trunk[4]], None);
    assert!(
        matches!(
            err,
            Error::LinkBreak { height, .. } if height == CHECKPOINT_HEIGHT + 3
        ),
        "got {err:?}"
    );
    assert_eq!(
        core.state().expect("state"),
        before,
        "a gapped stored batch changed the store"
    );
}

// ── Tree (BTC-07, BTC-08) ──────────────────────────────────────────────

/// BTC-07: the parent block, not the tip, chooses the fork.
///
/// Covers tip extension, a fork from a non-tip, siblings, a contiguous fork, a
/// fork of a fork, a run below the best tip, and distinct first hashes.
#[test]
fn btc_07_forks() {
    let (core, _, trunk) = store_with_trunk(6);
    let trunk_tip = *trunk.last().expect("trunk");

    // Scenario: Extend the tip
    // Extend the tip: no fork is created.
    let next = mine(trunk_tip.block_hash(), trunk_tip.time + 1, 60);
    assert_eq!(expect_accepted(&core, &[next], None), 1);
    assert_eq!(core.state().expect("state").forks.len(), 1);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 7),
        "the tip did not extend"
    );

    // Scenario: Fork from a non-tip
    // Fork from a non-tip: a new fork at the parent's height plus one.
    let f1 = mine(trunk[3].block_hash(), trunk[3].time + 1, 61);
    assert_eq!(expect_accepted(&core, &[f1], None), 1);
    let (fork_a, height_a) = core
        .locate(&f1.block_hash())
        .expect("read")
        .expect("the first header is stored");
    assert_eq!(height_a, CHECKPOINT_HEIGHT + 5);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("the fork is listed");
    assert_eq!(a.forkpoint, CHECKPOINT_HEIGHT + 5);
    assert_eq!(a.parent, Some(0));
    assert_eq!(a.tip_height, CHECKPOINT_HEIGHT + 5);

    // Scenario: Siblings
    // Siblings: the same parent, different first headers.
    let b1 = mine(trunk[3].block_hash(), trunk[3].time + 2, 62);
    assert_eq!(expect_accepted(&core, &[b1], None), 1);
    let (fork_b, height_b) = core
        .locate(&b1.block_hash())
        .expect("read")
        .expect("the sibling header is stored");
    assert_eq!(height_b, CHECKPOINT_HEIGHT + 5);
    assert_ne!(fork_a, fork_b);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("fork A is listed");
    let b = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_b)
        .expect("fork B is listed");
    assert_eq!(a.forkpoint, b.forkpoint);
    assert_ne!(a.tip_hash, b.tip_hash);

    // Scenario: Contiguous fork
    // A second submission at a fork tip: the fork fills contiguous heights.
    let f2 = mine(f1.block_hash(), f1.time + 1, 63);
    assert_eq!(expect_accepted(&core, &[f2], None), 1);
    let state = core.state().expect("state");
    let a = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_a)
        .expect("fork A is listed");
    assert_eq!(a.tip_height, CHECKPOINT_HEIGHT + 6);
    let heights: Vec<u64> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .filter(|row| row.fork == fork_a)
        .map(|row| row.height)
        .collect();
    assert_eq!(heights, vec![CHECKPOINT_HEIGHT + 5, CHECKPOINT_HEIGHT + 6]);

    // Scenario: Fork of a fork
    // Fork of a fork: the parent is the fork that stores the parent block.
    // Scenario: Distinct first hash
    // Starting the batch with fork A's first header (`f1`) skips `f1` and
    // creates the new fork at `CHECKPOINT_HEIGHT + 6` with first header `c`,
    // so no two forks share a first hash.
    let c = mine(f1.block_hash(), f1.time + 2, 64);
    assert_eq!(expect_accepted(&core, &[f1, c], None), 1);
    let (fork_c, height_c) = core
        .locate(&c.block_hash())
        .expect("read")
        .expect("the fork-of-a-fork header is stored");
    assert_eq!(height_c, CHECKPOINT_HEIGHT + 6);
    let state = core.state().expect("state");
    let c_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_c)
        .expect("the fork of a fork is listed");
    assert_eq!(c_meta.parent, Some(fork_a));
    assert_eq!(c_meta.forkpoint, CHECKPOINT_HEIGHT + 6);

    // Scenario: Below the best tip
    // Below the best tip: the run attaches to the fork that stores the parent.
    let below = mine(trunk[2].block_hash(), trunk[2].time + 1, 65);
    let mut batch = vec![trunk[2]];
    batch.push(below);
    assert_eq!(expect_accepted(&core, &batch, None), 1);
    let (fork_d, height_d) = core
        .locate(&below.block_hash())
        .expect("read")
        .expect("the below-tip header is stored");
    assert_eq!(height_d, CHECKPOINT_HEIGHT + 4);
    let state = core.state().expect("state");
    let d = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_d)
        .expect("the below-tip fork is listed");
    assert_eq!(d.parent, Some(0));
    assert_eq!(d.forkpoint, CHECKPOINT_HEIGHT + 4);

    // Every fork in the store has a distinct first header hash.
    let stored_rows: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    let first_hashes: std::collections::HashSet<BlockHash> = state
        .forks
        .iter()
        .map(|fork| {
            stored_rows
                .iter()
                .find(|row| row.fork == fork.id && row.height == fork.forkpoint)
                .expect("every fork stores its first header")
                .hash
        })
        .collect();
    assert_eq!(
        first_hashes.len(),
        state.forks.len(),
        "two forks shared a first hash"
    );

    // Scenario: Below the best tip
    // With fork A best, a run from a block below its forkpoint attaches to the
    // base trunk, and a run at the base trunk's own tip extends it without
    // creating a fork.
    let extend = contiguous(f2, 10, 66);
    assert_eq!(expect_accepted(&core, &extend, None), 10);
    let state = core.state().expect("state");
    assert_eq!(
        state.best_fork,
        Some(fork_a),
        "fork A must be best before the below-tip runs"
    );
    let below_trunk = mine(trunk[2].block_hash(), trunk[2].time + 3, 67);
    assert_eq!(expect_accepted(&core, &[below_trunk], None), 1);
    let (fork_e, height_e) = core
        .locate(&below_trunk.block_hash())
        .expect("read")
        .expect("the below-tip header is stored");
    assert_eq!(height_e, CHECKPOINT_HEIGHT + 4);
    let state = core.state().expect("state");
    let e = state
        .forks
        .iter()
        .find(|fork| fork.id == fork_e)
        .expect("the below-tip fork is listed");
    assert_eq!(e.parent, Some(0));
    assert_eq!(e.forkpoint, CHECKPOINT_HEIGHT + 4);
    let forks_before = state.forks.len();
    let trunk_next = mine(next.block_hash(), next.time + 1, 68);
    assert_eq!(expect_accepted(&core, &[trunk_next], None), 1);
    let state = core.state().expect("state");
    assert_eq!(
        state.forks.len(),
        forks_before,
        "extending a tip created a fork"
    );
    assert_eq!(
        state.best_fork,
        Some(fork_a),
        "the heavier fork must stay best"
    );
}

/// BTC-08: the store keeps every header and every fork, and the tip work is
/// the parent work plus the run's work.
///
/// Covers a losing fork, no removal when the best fork changes, and cumulative
/// work over a run.
#[test]
fn btc_08_stored_set() {
    let (core, _, trunk) = store_with_trunk(6);

    // Scenario: Losing fork
    // A losing fork keeps its headers and its metadata.
    let branch = contiguous(trunk[3], 2, 70);
    assert_eq!(expect_accepted(&core, &branch, None), 2);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0));
    let branch_id = core
        .locate(&branch[0].block_hash())
        .expect("read")
        .expect("the branch is stored")
        .0;
    let branch_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == branch_id)
        .expect("the branch fork is listed");
    assert_eq!(branch_meta.forkpoint, CHECKPOINT_HEIGHT + 5);
    assert_eq!(branch_meta.tip_height, CHECKPOINT_HEIGHT + 6);
    assert_eq!(
        branch_meta.tip_hash,
        branch[1].block_hash().to_byte_array(),
        "the losing fork tip hash is wrong"
    );
    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    for header in &branch {
        assert!(
            stored
                .iter()
                .any(|row| row.fork == branch_id && row.hash == header.block_hash()),
            "a losing fork's header is missing"
        );
    }

    // Scenario: No removal
    // A heavier fork becomes best; the old best fork's headers stay stored.
    let heavy = contiguous(trunk[0], 7, 80);
    assert_eq!(expect_accepted(&core, &heavy, None), 7);
    let state = core.state().expect("state");
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(state.best_fork, Some(heavy_id));
    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("read"))
        .collect();
    for height in 1..=6u64 {
        assert!(
            stored
                .iter()
                .any(|row| row.fork == 0 && row.height == CHECKPOINT_HEIGHT + height),
            "the old best fork lost a header"
        );
    }

    // Scenario: Cumulative work
    // Cumulative work: the tip work is the parent work plus the run's work.
    let (core, _, trunk) = store_with_trunk(6);
    let run = contiguous(trunk[5], 3, 90);
    assert_eq!(expect_accepted(&core, &run, None), 3);
    let parent_work = core
        .chainwork_at(CHECKPOINT_HEIGHT + 6)
        .expect("read")
        .expect("the parent has work");
    let tip_work = core
        .chainwork_at(CHECKPOINT_HEIGHT + 9)
        .expect("read")
        .expect("the tip has work");
    let run_work = run
        .iter()
        .map(header_work)
        .fold(Work::from_be_bytes([0; 32]), |acc, work| acc + work);
    assert_eq!(tip_work - parent_work, run_work);
    let trunk = core
        .state()
        .expect("state")
        .forks
        .into_iter()
        .find(|fork| fork.id == 0)
        .expect("the base trunk is listed");
    assert_eq!(trunk.tip_work, tip_work.to_be_bytes());
}

// ── Best fork and outcome (BTC-09, BTC-10) ─────────────────────────────

/// Submit `headers` and return the outcome, or panic.
fn submitted(core: &Core, headers: &[BitcoinHeader], now: Option<u64>) -> SubmitBitcoinOutcome {
    match submit(core, headers, now) {
        Outcome::BitcoinSubmitted(out) => out,
        other => panic!("expected a submitted outcome, got {other:?}"),
    }
}

/// BTC-09: strict work decides, ties keep the incumbent, and the base trunk can
/// win back.
///
/// Covers lighter, equal, heavier, equal against the non-trunk incumbent, the
/// canonical chain, a later win, a trunk win-back and a shorter but heavier fork.
#[test]
fn btc_09_best_fork() {
    let (core, initial, trunk) = store_with_trunk(4);

    // Scenario: Lighter stays
    // Lighter stays.
    let lighter = contiguous(trunk[1], 1, 100);
    assert_eq!(expect_accepted(&core, &lighter, None), 1);
    assert_eq!(core.state().expect("state").best_fork, Some(0));

    // Scenario: Equal keeps
    // Equal keeps.
    let equal = contiguous(trunk[2], 1, 101);
    assert_eq!(expect_accepted(&core, &equal, None), 1);
    assert_eq!(core.state().expect("state").best_fork, Some(0));

    // Scenario: Heavier wins
    // Heavier wins.
    let heavy = contiguous(trunk[0], 5, 102);
    assert_eq!(expect_accepted(&core, &heavy, None), 5);
    let state = core.state().expect("state");
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(state.best_fork, Some(heavy_id));
    let heavy_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == heavy_id)
        .expect("the heavy fork is listed");
    assert_eq!(heavy_meta.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: Equal keeps
    // Extend the base trunk to exactly the heavy fork's cumulative work: the
    // tie keeps the non-trunk incumbent.
    let tie = contiguous(trunk[3], 2, 105);
    assert_eq!(expect_accepted(&core, &tie, None), 2);
    assert_eq!(
        core.state().expect("state").best_fork,
        Some(heavy_id),
        "equal work must keep the incumbent, not the base trunk"
    );

    // Scenario: Canonical
    // Canonical: the best fork's chain from the checkpoint height is canonical.
    let chain = canonical_chain(&core);
    assert_eq!(chain.len() as u64, 7);
    assert_eq!(chain[0].block_hash(), initial.block_hash());
    assert_eq!(chain[6].block_hash(), heavy[4].block_hash());
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 6)
    );

    // Scenario: Later win
    // Later win: the stored, lighter fork becomes strictly heavier.
    let lighter_id = core
        .locate(&lighter[0].block_hash())
        .expect("read")
        .expect("the lighter fork is stored")
        .0;
    let mut later = lighter.clone();
    later.extend(contiguous(lighter[0], 4, 103));
    assert_eq!(expect_accepted(&core, &later, None), 4);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(lighter_id));
    let lighter_meta = state
        .forks
        .iter()
        .find(|fork| fork.id == lighter_id)
        .expect("the lighter fork is listed");
    assert_eq!(lighter_meta.tip_height, CHECKPOINT_HEIGHT + 7);

    // Scenario: Root wins back
    // Root wins back from its tied tip, so it is strictly heavier than the
    // lighter fork.
    let more = contiguous(tie[1], 5, 104);
    assert_eq!(expect_accepted(&core, &more, None), 5);
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(0));
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 11)
    );

    // Scenario: Shorter but heavier fork wins
    // On testnet3, a 2-block normal-difficulty fork (per-block work 16, total
    // branch work 32) outweighs a 3-block minimum-difficulty trunk (per-block
    // work 2, total branch work 6) and becomes best despite a lower tip height.
    const NORMAL_BITS: u32 = 0x200f_ffff;
    let tnet_genesis = mine_with_bits(BlockHash::all_zeros(), CHECKPOINT_TIME, 0, NORMAL_BITS);
    let tnet_core = synthetic_core(Network::Testnet, &[(0, tnet_genesis)]);

    let min1 = mine_with_bits(
        tnet_genesis.block_hash(),
        CHECKPOINT_TIME + 1_201,
        1,
        EASY_BITS,
    );
    let min2 = mine_with_bits(min1.block_hash(), min1.time + 1_201, 2, EASY_BITS);
    let min3 = mine_with_bits(min2.block_hash(), min2.time + 1_201, 3, EASY_BITS);
    assert_eq!(expect_accepted(&tnet_core, &[min1, min2, min3], None), 3);
    assert_eq!(tnet_core.state().expect("state").best_fork, Some(0));
    assert_eq!(tnet_core.tip_height().expect("read"), Some(3));

    let norm1 = mine_with_bits(
        tnet_genesis.block_hash(),
        CHECKPOINT_TIME + 600,
        10,
        NORMAL_BITS,
    );
    let norm2 = mine_with_bits(norm1.block_hash(), norm1.time + 600, 11, NORMAL_BITS);
    assert_eq!(expect_accepted(&tnet_core, &[norm1, norm2], None), 2);
    let (shorter_fork_id, _) = tnet_core
        .locate(&norm1.block_hash())
        .expect("read")
        .expect("the shorter heavier fork is stored");
    assert_eq!(
        tnet_core.state().expect("state").best_fork,
        Some(shorter_fork_id),
        "a shorter fork with more cumulative work must become best"
    );
    assert_eq!(
        tnet_core.tip_height().expect("read"),
        Some(2),
        "canonical tip height must follow the shorter heavier fork"
    );
}

/// BTC-09: the canonical chain resolves through two ancestor forks.
///
/// The best fork's rows start at its own forkpoint. Below it, the chain comes
/// from its parent fork, and below that from the base trunk. This is the walk
/// that `header_at` performs through `ForkMeta::parent`. The history is seeded
/// directly; only the canonical read is under test.
#[test]
fn btc_09_two_ancestor_forks() {
    let checkpoint = initial_checkpoint();
    let trunk = seeded_contiguous(checkpoint, 5, 0);
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, checkpoint)]);
    history.push_trunk(&trunk);

    // Fork A from trunk[1] (+2): headers at +3..+7, heavier than the trunk.
    let a = seeded_contiguous(trunk[1], 5, 300);
    let a_id = history.add_fork(0, CHECKPOINT_HEIGHT + 2, &a);

    // Fork B from A[1] (+4): headers at +5..+10, heavier than A.
    let b = seeded_contiguous(a[1], 6, 400);
    let b_id = history.add_fork(a_id, CHECKPOINT_HEIGHT + 4, &b);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, b_id);

    let core = core_from_history(chain_config(), &history).expect("seeded core");
    assert_eq!(core.state().expect("state").best_fork, Some(b_id));

    // Scenario: Two ancestor forks
    // The canonical chain walks B, then A, then the base trunk.
    let expected: Vec<BitcoinHeader> = std::iter::once(checkpoint)
        .chain(trunk[..2].iter().copied())
        .chain(a[..2].iter().copied())
        .chain(b.iter().copied())
        .collect();
    assert_eq!(canonical_chain(&core), expected);
    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 10)
    );
    assert_eq!(
        core.header_at(CHECKPOINT_HEIGHT + 5)
            .expect("read")
            .expect("the canonical header"),
        b[0]
    );
}

/// BTC-08/BTC-09: a row on the old branch above the winning child's forkpoint
/// is not canonical.
///
/// A heavier child fork makes the base trunk a dead branch. The trunk keeps its
/// rows above the child's forkpoint until an advance trims them. `height_of`
/// must not report those stale rows as canonical: the RSK checkpoint anchor
/// rule uses it to decide whether a Bitcoin block is canonical.
#[test]
fn btc_09_height_of_rejects_a_stale_ancestor_row() {
    let checkpoint = initial_checkpoint();
    let trunk = seeded_contiguous(checkpoint, 10, 0);
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, checkpoint)]);
    history.push_trunk(&trunk);

    // Fork from trunk[4] (+5) with six rows. The trunk has five rows above that
    // point, so the fork is strictly heavier and becomes best.
    let fork = seeded_contiguous(trunk[4], 6, 20);
    let fork_id = history.add_fork(0, CHECKPOINT_HEIGHT + 5, &fork);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, fork_id);

    let stale_height = CHECKPOINT_HEIGHT + 7;
    let stale = history
        .chain_block(0, stale_height)
        .expect("the stale trunk row");
    let canonical = history
        .chain_block(fork_id, stale_height)
        .expect("the canonical child row");
    assert_ne!(stale, canonical, "the child must diverge from the trunk");

    let core = core_from_history(chain_config(), &history).expect("seeded core");
    assert_eq!(
        core.height_of(&canonical).expect("read"),
        Some(stale_height),
        "the winning child's row is canonical"
    );
    assert_eq!(
        core.height_of(&stale).expect("read"),
        None,
        "a stale ancestor row above the child's forkpoint is not canonical"
    );
}

/// BTC-09: an open rebuilds a store written before the canonical index.
///
/// The legacy store has the same rows, best fork and mark, but no canonical
/// index. The open must materialize it from the kept chain before any reader
/// uses it.
#[test]
fn btc_09_an_open_rebuilds_a_missing_canonical_index() {
    let checkpoint = initial_checkpoint();
    let trunk = seeded_contiguous(checkpoint, 10, 0);
    let history = History::trunk(CHECKPOINT_HEIGHT, checkpoint, &trunk);
    let core =
        core_from_history_without_canonical(chain_config(), &history).expect("legacy seeded core");

    assert!(
        core.store
            .read()
            .expect("read")
            .canonical_tip()
            .expect("read")
            .is_none(),
        "the legacy store has no canonical index"
    );
    // The read that depends on the index has nothing to name yet.
    assert_eq!(core.header_at(CHECKPOINT_HEIGHT + 10).expect("read"), None);

    let config = chain_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, checkpoint)]);
    let (core, result) = core.reopen_with(config);
    result.expect("the open rebuilds the canonical index");

    assert_eq!(
        core.tip_height().expect("read"),
        Some(CHECKPOINT_HEIGHT + 10)
    );
    assert_eq!(
        core.header_at(CHECKPOINT_HEIGHT + 10)
            .expect("read")
            .map(|header| header.block_hash()),
        Some(trunk[9].block_hash())
    );
    let canonical_tip = core
        .store
        .read()
        .expect("read")
        .canonical_tip()
        .expect("read")
        .expect("the index is built");
    assert_eq!(canonical_tip.0, CHECKPOINT_HEIGHT + 10);
}

/// BTC-10: the four chain outcome fields.
///
/// Covers an extension, a best-fork switch, a no-op and a losing fork, checking
/// accepted, prev_best_fork, best_fork and tip_height each time.
#[test]
fn btc_10_outcome() {
    let (core, _, trunk) = store_with_trunk(4);

    // Scenario: Extend
    // Extend: same best fork, new tip.
    let next = mine(trunk[3].block_hash(), trunk[3].time + 1, 110);
    let out = submitted(&core, &[next], None);
    assert_eq!(out.accepted, 1);
    assert_eq!(out.prev_best_fork, Some(0));
    assert_eq!(out.best_fork, Some(0));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 5);

    // Scenario: Switch
    // Switch: previous best, new best, the new fork's tip.
    let heavy = contiguous(trunk[0], 5, 111);
    let out = submitted(&core, &heavy, None);
    let heavy_id = core
        .locate(&heavy[0].block_hash())
        .expect("read")
        .expect("the heavy fork is stored")
        .0;
    assert_eq!(out.accepted, 5);
    assert_eq!(out.prev_best_fork, Some(0));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: No-op
    // No-op: zero accepted, the same best fork, the current canonical tip.
    let out = submitted(&core, &trunk, None);
    assert_eq!(out.accepted, 0);
    assert_eq!(out.prev_best_fork, Some(heavy_id));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);

    // Scenario: Losing fork
    // Losing fork: the accepted count, the same best fork, the canonical tip.
    let light = mine(trunk[3].block_hash(), trunk[3].time + 1, 112);
    let out = submitted(&core, &[light], None);
    assert_eq!(out.accepted, 1);
    assert_eq!(out.prev_best_fork, Some(heavy_id));
    assert_eq!(out.best_fork, Some(heavy_id));
    assert_eq!(out.tip_height, CHECKPOINT_HEIGHT + 6);
}

// ── Prune to the floor (BTC-11) ────────────────────────────────────────

/// BTC-11: a higher entry prunes the forks and initial-chain rows below it.
///
/// Seeds a dense base-trunk run and a lighter fork, then opens with a matching higher
/// entry. Asserts the floor, the surviving tip, the pruned fork and rows.
#[test]
fn btc_11_prune_to_the_floor() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;

    // The synced base-trunk chain reaches the next boundary and three rows above it.
    // The 2016 rows are seeded, not synced.
    let run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 3, 0);
    let entry = run[(DIFFICULTY_PERIOD - 1) as usize];
    let tip = *run.last().expect("the trunk tip");

    // A lighter fork from the first entry. Its tip is below the new entry.
    let fork = seeded_contiguous(first, 3, 900);

    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    history.push_trunk(&run);
    history.add_fork(0, CHECKPOINT_HEIGHT, &fork);
    history.set_best_heaviest();
    let core = core_from_history(chain_config(), &history).expect("seeded core");
    assert_eq!(
        core.state().expect("state").checkpoint_floor,
        Some(CHECKPOINT_HEIGHT)
    );
    assert_eq!(core.state().expect("state").forks.len(), 2);

    // Scenario: Higher checkpoint
    // Scenario: Matching header pruned
    // Scenario: Tip stays
    let core = reopen(
        core,
        Network::Bitcoin,
        &[(CHECKPOINT_HEIGHT, first), (high, entry)],
    )
    .expect("open with the higher checkpoint");
    let state = core.state().expect("state");

    assert_eq!(state.checkpoint_floor, Some(high));
    assert_eq!(core.tip_height().expect("read"), Some(high + 3));
    assert_eq!(state.forks.len(), 1, "the lighter fork is pruned");
    assert_eq!(state.forks[0].id, 0);
    assert_eq!(state.best_fork, Some(0));

    let stored: Vec<_> = core
        .stored_headers()
        .expect("read")
        .map(|row| row.expect("row"))
        .collect();
    // The two entries and the three canonical headers above the new entry.
    assert_eq!(stored.len(), 5);
    assert!(
        stored
            .iter()
            .all(|row| row.height == CHECKPOINT_HEIGHT || row.height == high || row.height > high),
        "an initial-chain header below the entry survived"
    );
    assert!(
        core.header_at(CHECKPOINT_HEIGHT + 1)
            .expect("read")
            .is_none(),
        "the matching header below the entry is pruned"
    );
    assert_eq!(
        core.header_at(high + 3)
            .expect("read")
            .map(|h| h.block_hash()),
        Some(tip.block_hash())
    );
}

/// The open prunes a legacy runtime-ladder entry even when the configuration
/// does not add a higher one.
///
/// The stored history carries the boundary as a trusted row; a later open with
/// only the lower configured set must still trust that stored floor.
#[test]
fn btc_11_legacy_ladder_is_pruned() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 3, 0);
    let entry = run[(DIFFICULTY_PERIOD - 1) as usize];

    // The stored history already carries the boundary as a trusted row, as the
    // old runtime ladder left it. The configuration below names only the first
    // entry; the open must trust the stored floor.
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first), (high, entry)]);
    history.push_trunk(&run[DIFFICULTY_PERIOD as usize..]);
    let core = core_from_history(chain_config(), &history).expect("seeded core");

    let core = reopen(core, Network::Bitcoin, &[(CHECKPOINT_HEIGHT, first)])
        .expect("reopen with the lower configured set");
    let state = core.state().expect("state");
    assert_eq!(state.checkpoint_floor, Some(high), "the stored floor wins");
    assert_eq!(
        state.forks.len(),
        1,
        "the fork below the stored floor is pruned"
    );
    assert_eq!(core.tip_height().expect("read"), Some(high + 3));
}

/// BTC-11/FIN-01: a stored runtime checkpoint above the finality mark raises
/// the mark on open, even when the configuration no longer names it.
///
/// The old runtime ladder appended a root-chain period boundary to the
/// checkpoint table and kept the depth-based mark below it. Reopening with the
/// shorter configured set must trust the stored floor for the finality mark,
/// not only for the prune.
#[test]
fn btc_11_a_stored_floor_above_the_mark_raises_the_mark() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 10, 0);
    let entry = run[(DIFFICULTY_PERIOD - 1) as usize];
    let tip = *run.last().expect("the trunk tip");

    // The old mark is the depth target below the runtime boundary, on a row
    // that the open is about to prune.
    let old_mark_height = CHECKPOINT_HEIGHT + 50;
    let old_mark = run[(old_mark_height - CHECKPOINT_HEIGHT - 1) as usize].block_hash();
    let mut history = History::trunk(CHECKPOINT_HEIGHT, first, &run);
    history.set_final(old_mark_height, old_mark);
    let core = core_from_history(chain_config(), &history).expect("seeded core");

    // The old `put_headers` added the boundary to the checkpoint table when
    // the root chain crossed it. Reproduce that table entry; the row is
    // already stored by the seeded trunk.
    {
        let txn = core.store.write().expect("write");
        txn.put_checkpoint_rows(&[(high, entry)])
            .expect("runtime checkpoint");
        txn.commit().expect("commit");
    }

    // The configuration names only the first entry; the stored floor wins.
    // Reopen with the fixture config so the relaxed proof-of-work limit is
    // kept and the extension below can be mined.
    let config = chain_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, first)]);
    let (core, result) = core.reopen_with(config);
    result.expect("reopen with the lower configured set");
    let state = core.state().expect("state");
    assert_eq!(state.checkpoint_floor, Some(high), "the stored floor wins");

    let mark = core.btc_final_block().expect("read").expect("a mark");
    assert_eq!(
        mark.height, high,
        "the stored checkpoint raises the finality mark"
    );
    assert_ne!(mark.time, 0, "the finality mark is a stored header");
    assert_eq!(
        core.header_at(high).expect("read").map(|h| h.block_hash()),
        Some(mark.hash)
    );

    // A normal extension must be accepted again.
    let next = mine(tip.block_hash(), tip.time + 1, 500);
    assert_eq!(
        expect_accepted(&core, &[next], Some(u64::from(next.time) + 1)),
        1
    );
}

/// BTC-11/FIN-01: the open refuses a legacy floor that would delete the mark.
///
/// The old runtime ladder recorded a root-chain period boundary in the
/// checkpoint table. A heavier child fork can branch below that boundary, win,
/// and carry the mark above it. On the new open the stored floor is the root
/// boundary, so `prune_to_floor` removes the child fork and, with it, the
/// mark's row. The open must fail closed instead of committing a mark that
/// names a block no longer in the store.
#[test]
fn btc_11_legacy_floor_below_the_mark_on_a_dead_branch() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let high = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;

    // The root chain crosses `high`; the old ladder recorded that root header.
    let run = seeded_contiguous(first, DIFFICULTY_PERIOD as usize + 10, 0);
    let root_at_high = run[(DIFFICULTY_PERIOD - 1) as usize];

    // A heavier fork branches below `high` and carries the mark above it.
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    history.push_trunk(&run);
    let fork = seeded_contiguous(run[99], DIFFICULTY_PERIOD as usize + 100, 900);
    let fork_id = history.add_fork(0, CHECKPOINT_HEIGHT + 100, &fork);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, fork_id, "the branch is heavier");
    let mark_height = high + 10;
    let mark = history
        .chain_block(fork_id, mark_height)
        .expect("the mark is on the branch");
    history.set_final(mark_height, mark);

    let core = core_from_history(chain_config(), &history).expect("seeded core");
    // Reproduce the old runtime ladder row directly, as the old `put_headers`
    // did when fork 0 crossed the boundary.
    {
        let txn = core.store.write().expect("write");
        txn.put_checkpoint_rows(&[(high, root_at_high)])
            .expect("ladder row");
        txn.commit().expect("commit");
    }

    let config = chain_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, first)]);
    let (core, result) = core.reopen_with(config);
    assert!(result.is_err(), "the open must fail closed: {result:?}");

    // A refused open changes nothing: the branch is still best, and the mark
    // still names a stored header with its real time.
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(fork_id));
    let block = core.btc_final_block().expect("read").expect("a mark");
    assert_eq!(block.height, mark_height);
    assert_eq!(block.hash, mark);
    assert_ne!(block.time, 0, "the mark block is still stored");
    assert_eq!(core.height_of(&mark).expect("read"), Some(mark_height));
}

/// BTC-02/BTC-11/FIN-01: a stored legacy floor cannot make the open delete a
/// configured checkpoint's block.
///
/// The configured entries are valid on the pre-prune best `B`. The stored
/// legacy floor `F` is the root chain's header, so `prune_to_floor` would keep
/// the root and remove `B`; `B` carries the configured `L` block. The open
/// validates one chain and keeps another, deleting the trusted block. It must
/// refuse before deleting anything.
#[test]
fn btc_11_a_legacy_floor_cannot_prune_a_configured_checkpoint() {
    let first = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let l_height = CHECKPOINT_HEIGHT + DIFFICULTY_PERIOD;
    let f_height = CHECKPOINT_HEIGHT + 2 * DIFFICULTY_PERIOD;

    // The root chain crosses `F`; the old runtime ladder recorded root_at_F.
    let root_run = seeded_contiguous(first, 2 * DIFFICULTY_PERIOD as usize + 10, 0);
    let root_at_l = root_run[(DIFFICULTY_PERIOD - 1) as usize];
    let root_at_f = root_run[(2 * DIFFICULTY_PERIOD - 1) as usize];

    // `B` forks below `L`, carries the configured `L` block, and is longer
    // than the root, so it is the stored best.
    let mut history = History::new(vec![(CHECKPOINT_HEIGHT, first)]);
    history.push_trunk(&root_run);
    let b = seeded_contiguous(root_run[99], 2 * DIFFICULTY_PERIOD as usize + 40, 900);
    let b_id = history.add_fork(0, CHECKPOINT_HEIGHT + 100, &b);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, b_id, "B is the heavier chain");

    let l_block = b[(l_height - (CHECKPOINT_HEIGHT + 101)) as usize];
    assert_ne!(
        l_block.block_hash(),
        root_at_l.block_hash(),
        "the two chains disagree at the configured checkpoint"
    );

    let core = core_from_history(chain_config(), &history).expect("seeded core");
    // The old runtime ladder wrote the root-chain boundary into the checkpoint
    // table even when the root was not the best chain.
    {
        let txn = core.store.write().expect("write");
        txn.put_checkpoint_rows(&[(f_height, root_at_f)])
            .expect("ladder row");
        txn.commit().expect("commit");
    }

    let config =
        chain_config().with_checkpoints(&[(CHECKPOINT_HEIGHT, first), (l_height, l_block)]);
    let (core, result) = core.reopen_with(config);
    assert!(
        result.is_err(),
        "the open must not delete the configured checkpoint: {result:?}"
    );

    // A refused open changes nothing. In particular the best chain still
    // carries the configured L block and the mark is still on the best chain.
    let state = core.state().expect("state");
    assert_eq!(state.best_fork, Some(b_id), "the best fork changed");
    assert_eq!(state.checkpoint_floor, Some(f_height), "the floor changed");
    let mark = core.btc_final_block().expect("read").expect("a mark");
    assert_eq!(mark.height, CHECKPOINT_HEIGHT);
    assert_eq!(mark.hash, first.block_hash());
    assert_eq!(
        core.header_at(l_height)
            .expect("read")
            .map(|header| header.block_hash()),
        Some(l_block.block_hash()),
        "the canonical block at L changed"
    );
    assert!(
        core.locate(&l_block.block_hash()).expect("read").is_some(),
        "the configured checkpoint block was pruned"
    );
}
