//! Executable specification for `specs/rootstock-checkpoints.md`.
//!
//! Requirement IDs in comments (`R1`, `R2`, ...) point at clauses in that
//! document. The Markdown is the human source; this file is the executable
//! form that is expected to fail when a clause is broken.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use alloy_primitives::{B256, U256};
use alloy_rlp::Encodable as _;
use bitcoin::TxMerkleNode;
use bitcoin::block::{BlockHash, Header as BitcoinHeader, Version};
use bitcoin::consensus::Encodable as _;
use bitcoin::hashes::Hash as _;
use bitcoin::pow::CompactTarget;
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use rsk_consensus::types::header::Header as RskHeader;

use super::support::{
    CHECKPOINT_HEIGHT, CHECKPOINT_TIME, EASY_BITS, History, core_from_history, mainnet_spec_config,
    mainnet_zero_bar_core, mine,
};
use crate::{Action, Core, EphemeralChainCheckpoint, Error, Outcome, RskEntry};

const BASE_TIME: u32 = 1_600_000_000;

// ── 3. Rootstock trust policy over a finalized Bitcoin tail ─────────────────

const TAIL_START: u64 = 2016;

/// A mainnet-parameter chain with a finalized tail `[2016, 3932]`: trusted
/// checkpoints at 0 and 2016, then easy headers up to 4032.
///
/// The headers are 601 seconds apart. That makes the height-4032 retarget aim
/// easier than `EASY_BITS`, so it caps back at the relaxed mainnet limit. The
/// bar is scaled to zero, so the clock advance reaches the depth target.
fn btc_with_tail() -> Core {
    let g0 = mine(BlockHash::all_zeros(), BASE_TIME, 0);
    let g2016 = mine(g0.block_hash(), BASE_TIME + 601, 1);
    let core = mainnet_zero_bar_core(&[(0, g0), (2016, g2016)], crate::COINBASE_MATURITY);

    let mut cur = g2016;
    let mut run = Vec::new();
    for i in 1..=2016u32 {
        cur = mine(cur.block_hash(), BASE_TIME + 601 * i, 0);
        run.push(cur);
    }
    core.submit_bitcoin_headers(&run, u64::from(BASE_TIME) + 1_300_000)
        .expect("submit");
    // The trusted advance confirms the block that the submission advanced.
    core.trust_best_chain().expect("trusted advance");
    core
}

struct RskFixtureEntry {
    header: RskHeader,
    raw: Vec<u8>,
    anchor: BlockHash,
    difficulty: u64,
}

impl RskFixtureEntry {
    fn hash(&self) -> B256 {
        self.header.hash()
    }

    fn to_entry(&self) -> RskEntry {
        RskEntry {
            header: self.header.clone(),
            raw: self.raw.clone(),
            uncles: Vec::new(),
        }
    }
}

fn rsk_entry(
    number: u64,
    parent: B256,
    anchor: BlockHash,
    difficulty: u64,
    tag: u32,
) -> RskFixtureEntry {
    let solution = BitcoinHeader {
        version: Version::ONE,
        prev_blockhash: anchor,
        merkle_root: TxMerkleNode::all_zeros(),
        time: BASE_TIME,
        bits: CompactTarget::from_consensus(EASY_BITS),
        nonce: tag,
    };
    let mut mm = Vec::new();
    solution
        .consensus_encode(&mut mm)
        .expect("encode merge-mining solution");
    let header = RskHeader {
        parent_hash: parent,
        ommers_hash: B256::ZERO,
        beneficiary: Default::default(),
        state_root: B256::ZERO,
        transactions_root: B256::ZERO,
        receipts_root: B256::ZERO,
        logs_bloom: Default::default(),
        extension_data: None,
        difficulty: U256::from(difficulty),
        number,
        gas_limit: U256::from(10_000_000u64),
        gas_used: 0,
        timestamp: u64::from(BASE_TIME) + number + u64::from(tag),
        extra_data: Default::default(),
        paid_fees: U256::ZERO,
        minimum_gas_price: U256::from(1),
        uncle_count: 0,
        umm_root: None,
        bitcoin_merged_mining_header: Some(mm.into()),
        bitcoin_merged_mining_merkle_proof: None,
        bitcoin_merged_mining_coinbase_transaction: None,
        cached_hash: None,
        cached_hash_for_merged_mining: None,
    };
    let mut raw = Vec::new();
    header.encode(&mut raw);
    RskFixtureEntry {
        header,
        raw,
        anchor,
        difficulty,
    }
}

/// What the model needs to know about one proposable RSK header.
#[derive(Clone, Debug)]
struct RskEntryInfo {
    hash: [u8; 32],
    parent: [u8; 32],
    number: u64,
    difficulty: u64,
    /// Whether the merge-mining anchor is canonical and inside the finalized
    /// Bitcoin tail: exactly what `propose_checkpoint` accepts.
    anchor_ok: bool,
}

struct RskFixture {
    core: Core,
    entries: Vec<RskFixtureEntry>,
    info: Vec<RskEntryInfo>,
    tail_work: U256,
    tail_start: u64,
}

fn rsk_fixture() -> &'static RskFixture {
    static FIXTURE: OnceLock<RskFixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let core = btc_with_tail();
        let mark = core.btc_final_height().expect("read").expect("initialized");
        let tail_start = core
            .finalized_checkpoint()
            .expect("read")
            .expect("a finalized period");
        assert_eq!(tail_start, TAIL_START);

        let header = |height| {
            core.header_at(height)
                .expect("read")
                .unwrap_or_else(|| panic!("no canonical header at {height}"))
                .block_hash()
        };
        let h2016 = header(2016);
        let h2500 = header(2500);
        let h3000 = header(3000);
        let h_mark = header(mark);
        let h4000 = header(4000);

        let a = rsk_entry(0, B256::ZERO, h2016, 2_000, 0);
        let b = rsk_entry(1, a.hash(), h2500, 1_000, 1);
        let c = rsk_entry(2, b.hash(), h3000, 500, 2);
        let d = rsk_entry(0, B256::ZERO, h_mark, 3_000, 3);
        let e = rsk_entry(0, B256::ZERO, h4000, 10, 4);
        let f = rsk_entry(0, B256::ZERO, BlockHash::all_zeros(), 10, 5);
        let g = rsk_entry(0, B256::ZERO, BlockHash::from_byte_array([0x77; 32]), 10, 6);
        let entries = vec![a, b, c, d, e, f, g];

        let info = entries
            .iter()
            .map(|entry| {
                let anchor_height = core.height_of(&entry.anchor).expect("read");
                RskEntryInfo {
                    hash: entry.hash().0,
                    parent: entry.header.parent_hash.0,
                    number: entry.header.number,
                    difficulty: entry.difficulty,
                    anchor_ok: anchor_height
                        .is_some_and(|height| (tail_start..=mark).contains(&height)),
                }
            })
            .collect();

        let tail_work = U256::from_be_slice(
            &core
                .btc_tail_work(tail_start)
                .expect("read")
                .expect("a full tail period")
                .to_be_bytes(),
        );

        RskFixture {
            core,
            entries,
            info,
            tail_work,
            tail_start,
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RskCheckpoint {
    hash: [u8; 32],
    number: u64,
    work: U256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RskPrediction {
    Noop,
    Proposed,
    Refused,
    Attempt(Option<RskCheckpoint>),
    Synced,
}

#[derive(Clone, Debug)]
struct RskModel {
    info: Vec<RskEntryInfo>,
    stored: HashSet<[u8; 32]>,
    roots: HashSet<[u8; 32]>,
    /// Parent -> children, but only edges created while the parent was already
    /// stored. `rsk_put_entry` adds the edge at insert time, so proposing a
    /// child before its parent leaves it unlinked; the model must do the same.
    children: HashMap<[u8; 32], Vec<[u8; 32]>>,
    sync: Option<[u8; 32]>,
    tail_work: U256,
    last: RskPrediction,
}

impl RskModel {
    fn sorted_roots(&self) -> Vec<[u8; 32]> {
        let mut roots: Vec<_> = self.roots.iter().copied().collect();
        roots.sort_unstable();
        roots
    }

    // R6: subtree work is the root plus every stored descendant.
    fn subtree_work(&self, root: [u8; 32]) -> U256 {
        let mut total = U256::ZERO;
        let mut stack = vec![root];
        let mut seen = HashSet::new();
        while let Some(hash) = stack.pop() {
            if !seen.insert(hash) {
                continue;
            }
            if let Some(entry) = self.info.iter().find(|entry| entry.hash == hash) {
                total = total.saturating_add(U256::from(entry.difficulty));
            }
            if let Some(children) = self.children.get(&hash) {
                stack.extend(children.iter().copied());
            }
        }
        total
    }

    // R4/R5: strict 2/3, then the heaviest clearing root.
    fn clearing_root(&self) -> Option<RskCheckpoint> {
        let mut best: Option<RskCheckpoint> = None;
        for root in self.sorted_roots() {
            let work = self.subtree_work(root);
            if work * U256::from(3u64) <= self.tail_work * U256::from(2u64) {
                continue;
            }
            if best.as_ref().is_none_or(|best| work > best.work) {
                let entry = self
                    .info
                    .iter()
                    .find(|entry| entry.hash == root)
                    .expect("roots are known headers");
                best = Some(RskCheckpoint {
                    hash: root,
                    number: entry.number,
                    work,
                });
            }
        }
        best
    }

    fn heaviest_root(&self) -> Option<RskCheckpoint> {
        let mut best: Option<RskCheckpoint> = None;
        for root in self.sorted_roots() {
            let work = self.subtree_work(root);
            if best.as_ref().is_none_or(|best| work > best.work) {
                let entry = self
                    .info
                    .iter()
                    .find(|entry| entry.hash == root)
                    .expect("roots are known headers");
                best = Some(RskCheckpoint {
                    hash: root,
                    number: entry.number,
                    work,
                });
            }
        }
        best
    }

    fn resolve_sync(&self) -> Option<([u8; 32], u64)> {
        let hash = self.sync?;
        let entry = self
            .info
            .iter()
            .find(|entry| entry.hash == hash && self.stored.contains(&hash))?;
        Some((hash, entry.number))
    }
}

#[derive(Clone, Debug)]
enum RskTransition {
    Propose(usize),
    Attempt,
    Sync(usize),
}

struct RskMachine;

impl ReferenceStateMachine for RskMachine {
    type State = RskModel;
    type Transition = RskTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        let fixture = rsk_fixture();
        Just(RskModel {
            info: fixture.info.clone(),
            stored: HashSet::new(),
            roots: HashSet::new(),
            children: HashMap::new(),
            sync: None,
            tail_work: fixture.tail_work,
            last: RskPrediction::Noop,
        })
        .boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let count = state.info.len();
        prop_oneof![
            (0..count).prop_map(RskTransition::Propose),
            Just(RskTransition::Attempt),
            (0..count).prop_map(RskTransition::Sync),
        ]
        .boxed()
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            // R1/R3: anchor acceptance and storing the root.
            RskTransition::Propose(index) => {
                let entry = &state.info[*index];
                if entry.anchor_ok {
                    if state.stored.contains(&entry.parent) {
                        let children = state.children.entry(entry.parent).or_default();
                        if !children.contains(&entry.hash) {
                            children.push(entry.hash);
                        }
                    }
                    state.stored.insert(entry.hash);
                    state.roots.insert(entry.hash);
                    state.last = RskPrediction::Proposed;
                } else {
                    state.last = RskPrediction::Refused;
                }
            }
            // R4: predict the attempt from the model's forest.
            RskTransition::Attempt => {
                let checkpoint = state.clearing_root();
                state.last = RskPrediction::Attempt(checkpoint);
            }
            RskTransition::Sync(index) => {
                state.sync = Some(state.info[*index].hash);
                state.last = RskPrediction::Synced;
            }
        }
        state
    }
}

struct RskSut {
    core: &'static Core,
}

impl StateMachineTest for RskMachine {
    type SystemUnderTest = RskSut;
    type Reference = RskMachine;

    fn init_test(_model: &RskModel) -> RskSut {
        let fixture = rsk_fixture();
        // One expensive Bitcoin fixture per process; each generated case starts
        // from an empty Rootstock forest.
        fixture.core.reset_rsk().expect("reset rsk tables");
        RskSut {
            core: &fixture.core,
        }
    }

    fn apply(sut: RskSut, model: &RskModel, transition: RskTransition) -> RskSut {
        let fixture = rsk_fixture();
        let before = sut.core.state().expect("state");
        let outcome = match &transition {
            RskTransition::Propose(index) => {
                let entry = fixture.entries[*index].to_entry();
                sut.core.apply(Action::ProposeCheckpoint { entry: &entry })
            }
            RskTransition::Attempt => sut.core.apply(Action::SubmitRskHeaders { entries: &[] }),
            RskTransition::Sync(index) => sut.core.apply(Action::SetRskSyncTip {
                hash: B256::from(fixture.entries[*index].hash()),
            }),
        };
        let after = sut.core.state().expect("state");

        match (&model.last, &transition, &outcome) {
            (
                RskPrediction::Proposed,
                RskTransition::Propose(index),
                Ok(Outcome::CheckpointProposed(hash)),
            ) => {
                assert_eq!(hash.0, fixture.info[*index].hash, "proposed the wrong root");
                assert!(after.rootstock.forest.contains(&hash.0));
                assert!(after.rootstock.roots.contains(&hash.0));
            }
            // R2: refusal is atomic.
            (RskPrediction::Refused, RskTransition::Propose(_), Err(_)) => {
                assert_eq!(before, after, "a refused proposal changed the forest");
            }
            (
                RskPrediction::Attempt(None),
                RskTransition::Attempt,
                Ok(Outcome::RskSubmitted(outcome)),
            ) => {
                // R8: an attempt is read-only.
                assert_eq!(outcome.accepted, 0);
                assert!(outcome.checkpoint.is_none(), "model expected no checkpoint");
                assert_eq!(before, after, "an attempt mutated state");
            }
            (
                RskPrediction::Attempt(Some(expected)),
                RskTransition::Attempt,
                Ok(Outcome::RskSubmitted(outcome)),
            ) => {
                assert_eq!(outcome.accepted, 0);
                assert_eq!(
                    outcome.checkpoint,
                    Some(EphemeralChainCheckpoint {
                        hash: B256::from(expected.hash),
                        number: expected.number,
                        work: expected.work,
                        btc_tail_work: fixture.tail_work,
                        tail_start: fixture.tail_start,
                    })
                );
                assert_eq!(before, after, "an attempt mutated state");
            }
            (RskPrediction::Synced, RskTransition::Sync(index), Ok(Outcome::SyncTipSet)) => {
                assert_eq!(
                    after.rootstock.sync_tip,
                    Some(fixture.info[*index].hash),
                    "sync tip not written"
                );
            }
            (expected, transition, other) => {
                panic!("model expected {expected:?} for {transition:?}, core returned {other:?}")
            }
        }

        sut
    }

    fn check_invariants(sut: &RskSut, model: &RskModel) {
        let state = sut.core.state().expect("state");

        // R3: forest and root set are exact.
        let mut forest: Vec<_> = model.stored.iter().copied().collect();
        forest.sort_unstable();
        assert_eq!(state.rootstock.forest, forest, "stored forest diverged");

        let mut roots: Vec<_> = model.roots.iter().copied().collect();
        roots.sort_unstable();
        assert_eq!(state.rootstock.roots, roots, "root set diverged");

        // R7: the sync tip is recorded and resolves iff stored.
        assert_eq!(state.rootstock.sync_tip, model.sync);
        assert_eq!(state.rootstock.sync_tip_header, model.resolve_sync());

        // R6: GHOST work agrees with the store.
        for root in &state.rootstock.roots {
            let entry = model
                .info
                .iter()
                .find(|entry| entry.hash == *root)
                .expect("roots are known headers");
            assert!(entry.anchor_ok, "a root's anchor is outside the tail");
            assert_eq!(
                sut.core.rsk_subtree_work(&B256::from(*root)).expect("read"),
                model.subtree_work(*root),
                "GHOST work diverged for {root:?}"
            );
        }

        // GHOST: a parent's subtree strictly outweighs each child's.
        for (parent, children) in &model.children {
            for child in children {
                assert!(
                    model.subtree_work(*parent) > model.subtree_work(*child),
                    "parent weight does not exceed the child"
                );
            }
        }

        assert_eq!(
            sut.core
                .rsk_best_checkpoint()
                .expect("read")
                .map(|(hash, work)| (hash.0, work)),
            model.heaviest_root().map(|root| (root.hash, root.work)),
            "the heaviest root diverged"
        );
    }
}

/// R1 regression: a proposal anchored on a stale ancestor block is refused.
///
/// A heavier child fork makes the base trunk a dead branch. The trunk keeps its
/// rows above the child's forkpoint until an advance trims them. One of those
/// stale rows sits inside the finalized Bitcoin tail, but it is not canonical:
/// the anchor rule must refuse a checkpoint built on it.
#[test]
fn r1_a_stale_ancestor_anchor_is_refused() {
    let checkpoint = mine(BlockHash::all_zeros(), CHECKPOINT_TIME, 0);
    let mut trunk = Vec::new();
    let mut cur = checkpoint;
    for i in 0..10u32 {
        cur = mine(cur.block_hash(), cur.time + 1, 1 + i);
        trunk.push(cur);
    }
    let mut history = History::trunk(CHECKPOINT_HEIGHT, checkpoint, &trunk);

    // Fork from trunk[4] (+5) with six rows; the trunk has five rows above that
    // point, so the fork is strictly heavier and becomes best.
    let mut fork = Vec::new();
    let mut cur = trunk[4];
    for i in 0..6u32 {
        cur = mine(cur.block_hash(), cur.time + 1, 20 + i);
        fork.push(cur);
    }
    let fork_id = history.add_fork(0, CHECKPOINT_HEIGHT + 5, &fork);
    history.set_best_heaviest();
    assert_eq!(history.best_fork, fork_id);

    // The final block is on the winning child, above the stale trunk rows.
    let mark_height = CHECKPOINT_HEIGHT + 8;
    let mark_hash = history
        .chain_block(fork_id, mark_height)
        .expect("the canonical mark");
    history.set_final(mark_height, mark_hash);

    let stale_height = CHECKPOINT_HEIGHT + 7;
    let stale = history
        .chain_block(0, stale_height)
        .expect("the stale trunk block");
    let core = core_from_history(mainnet_spec_config(), &history).expect("seeded core");
    assert_eq!(
        core.height_of(&stale).expect("read"),
        None,
        "the stale trunk block is not canonical"
    );

    let entry = rsk_entry(5_000_000, B256::ZERO, stale, 10, 0);
    let err = core
        .propose_checkpoint(&entry.to_entry())
        .expect_err("a stale-anchor proposal must be refused");
    assert!(
        matches!(err, Error::Rootstock(_)),
        "expected a Rootstock refusal, got {err:?}"
    );
    assert!(
        core.state().expect("state").rootstock.roots.is_empty(),
        "a refused proposal added a root"
    );
}

/// R4 known gap: the root header's work is not validated.
///
/// `propose_checkpoint` checks the merge-mining anchor but stores the root's
/// `difficulty` as its work. The checkpoint attempt then trusts that number.
/// A root with an arbitrary difficulty and a canonical anchor therefore
/// establishes a checkpoint without any proof of work. This test pins the
/// current behaviour so the gap is visible; it is ignored until the root header
/// is validated (or its work is excluded until it is).
#[test]
#[ignore = "known gap: propose_checkpoint trusts the root header's difficulty"]
fn r4_a_root_with_unvalidated_work_establishes_a_checkpoint() {
    let core = btc_with_tail();
    let anchor = core
        .header_at(2500)
        .expect("read")
        .expect("a canonical tail block")
        .block_hash();
    let mut entry = rsk_entry(5_000_000, B256::ZERO, anchor, 10, 0);
    entry.header.difficulty = U256::MAX / U256::from(4u64);

    let root = core
        .propose_checkpoint(&entry.to_entry())
        .expect("the canonical anchor is accepted");
    let out = core.submit_rsk_headers(&[]).expect("checkpoint attempt");
    assert_eq!(
        out.checkpoint.map(|checkpoint| checkpoint.hash),
        Some(root),
        "a root with unvalidated work becomes a trusted checkpoint"
    );
}

/// The failure seeds for the Rootstock checkpoint machine.
///
/// `proptest` cannot derive the path here. It looks for `lib.rs` next to the
/// test source, and `specs/` is outside `src/`. The default then writes into
/// the test folder. This constant keeps the seeds in `proptest-regressions/`.
const REGRESSION_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proptest-regressions/specs/rootstock_checkpoints.txt"
);

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(REGRESSION_FILE))),
        .. ProptestConfig::default()
    })]

    /// Proposals, checkpoint attempts and sync-tip writes over a synthetic
    /// mainnet-parameter Bitcoin tail must leave the forest, roots and sync tip
    /// exactly as the model predicts.
    #[test]
    fn rsk_checkpoint_policy_matches_the_spec(sequential 1..24 => RskMachine);
}
