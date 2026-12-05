# Verification guide

This is the verification playbook for the workspace: what to test, how to test
it, and how to read the result. The OpenSpec capability specifications under
`openspec/specs/` are the source for the HDR and BTC capabilities;
`bitcoin-finality` is currently an OpenSpec change, not yet archived. The
Rootstock trust policy's human source is `specs/rootstock-checkpoints.md`. The
executable form of each lives in `crates/core/specs/`.

## The gate

Run the gate before you finish a change. It is one command:

```bash
scripts/verify.sh          # format, lints, tests, specification structure
scripts/verify.sh --full   # adds the Kani proofs
```

The individual steps:

| Command | Scope |
|---|---|
| `cargo test -p rsk-core --lib specs::` | every capability scenario and every state machine |
| `cargo test -p rsk-core` | the `rsk-core` unit tests too |
| `cargo test -p rsk` | the node driver |
| `cargo clippy --workspace --all-targets` | the whole workspace |
| `openspec validate --all --strict` | the specification structure |
| `cargo mutants -p rsk-core -f FILE -- --lib` | one source file, on demand |

CI runs the workspace suite with `cargo nextest` and the documentation tests
with `cargo test --workspace --doc` in `.github/workflows/ci.yml`. The proofs,
mutation and fuzz jobs live in `.github/workflows/verify.yml`.

Add `PROPTEST_VERBOSE=1` to a state machine command to see the generated
sequences. Run one capability:

```bash
cargo test -p rsk-core --lib specs::bitcoin_header_validation
cargo test -p rsk-core --lib specs::bitcoin_header_chain
cargo test -p rsk-core --lib specs::bitcoin_finality
cargo test -p rsk-core --lib specs::state_machine
cargo test -p rsk-core --lib specs::rootstock_checkpoints
```

## The five layers

Use the lowest layer that can prove the property. Add tests at the layer of the
rule they touch, not above it.

| Layer | Tool | Proves |
|---|---|---|
| 1. Scenario | `#[test]` and the typed `Core` methods | one requirement, at its boundaries |
| 2. State machine | `proptest-state-machine` | sequences, against a reference model |
| 3. Exhaustive search | a breadth-first driver | every reachable state in a small space |
| 4. Mutation | `cargo-mutants` | that the tests constrain the code |
| 5. Symbolic | Kani, fuzzing | all inputs, or untrusted bytes |

## Layer 1: capability scenarios

At least one `#[test]` per requirement. The test name carries the requirement
ID, so a rename is a visible break. Every scenario calls the typed `Core`
mutators, which build one `Action` and use the crate-visible `Core::apply`.
Do not call a private helper, and do not disable a production validation flag.

The permitted configuration seams are `Config::with_checkpoints`,
`Config::with_max_attainable_target`, `Config::with_params` (only `hdr_06`) and
`Config::with_bar_scale`, plus the public `Config::with_final_confirmations`.
Each narrows a fixture or arranges a boundary; none turns off a production
rule.

Rules:

1. **Test both sides of every boundary.** For every `<`, `<=`, `>`, `>=`,
   window size `N`, clamp factor and ratio, write one case at the boundary and
   one case one step past it.
2. **Change one field from a valid baseline.** Start from a header the core
   accepts. Change one field. Re-mine when the change alters the hash.
3. **Assert the exact `Error` variant and its fields.** Do not assert that "an
   error happened" when the spec names the error.
4. **Assert atomicity.** Read `Core::state()` before and after a refusal, and
   compare them. A refused action must change nothing.
5. **Do not shadow a rule.** If an earlier rule necessarily fails first, repair
   the fixture. Do not assert a later rule through a fixture the earlier rule
   already rejected.
6. **Do not pin log text.** A log line is not behaviour. If a function only
   formats output, exclude it from mutation testing instead of testing it.

## Layer 2: state machine tests

`crates/core/specs/` holds one file per capability for its deterministic
scenarios. `state_machine/` owns the layer-1 reference model, the generated
transitions and the invariants; `support.rs` holds the shared fixtures.

The model rules:

- Derive the model from the capability specification and the public `Core`
  types. Do not copy an implementation branch into the model, and do not call
  the same helper the system under test uses. A model that mirrors the code
  proves only that the code equals itself.
- Predict the full `CoreState`, the `StoredHeader` rows and the owned `Outcome`
  or `Error` fields. A hash set of headers is not enough.
- Compare the store after every step, not only at the end.
- Give every new invariant a negative control. A test must corrupt the SUT or
  the expected side and assert the invariant fails with its message. An
  invariant that cannot be made to fail is a tautology, not evidence. The I8,
  I11, I13 and I14 controls are the pattern.
- State invariants compare the SUT to the model. Transition invariants compare
  a value captured before the action with the value after it; capture it before
  the store changes, never in the action's epilogue.
- Seed the state; do not replay a path to it. A machine opens `Core` from a
  config and a `History` (trusted checkpoints, fork rows, cumulative work, the
  best fork, the final block and the caller-clock mark), then applies one
  transition. This samples rare states directly instead of hoping a random walk
  reaches them.
- Shrink on failure. `proptest-state-machine` re-runs a minimal sequence from a
  fresh system under test.

The Rske machine opens in the Bitcoin phase with mainnet parameters and only
the proof-of-work limit relaxed to `EASY_BITS`. Its history varies the checkpoint floor, the base
trunk, zero to four forks, the best fork, the final block and the caller clock.
Half the cases pin the confirmation depth at `u64::MAX`, so the final block
cannot move and the chain tree is the subject; half draw a live depth and a
log-uniform bar scale.

The transitions are:

- extend the best tip, a losing tip, an exact tie or the heaviest near-best
  tip, or fork from a best or losing ancestor;
- refusals: a duplicate, an unknown parent, a fork below the checkpoint floor,
  a fork below the final block, and an extension of a losing tip whose chain
  misses the final block;
- the trusted advance.

The coverage guard walks these same `init_state` and `transitions`
distributions, so a change to the machine's action weights cannot silently
narrow the property while the guard stays green. Its negative control walks a
best-tip-only machine and requires the guard to fail.

`check_chain_invariants` checks I1-I14 on the seeded history and after every
transition: the floor and network, fork metadata, stored rows, the best fork,
the canonical chain, chainwork, the final block, the caller-clock mark, an
untouched Rootstock state and `height_of`'s canonicality answer for every stored
row.

The regression files are
`crates/core/proptest-regressions/specs/rske_machine.txt` and
`rske_machine_sequences.txt`. The machine config sets these paths with
`FileFailurePersistence::Direct`, because the default path does not resolve for
sources outside `src/`. Keep the files in version control.

A mutation run replays the whole suite for every mutant. Lower the sample for
speed, then confirm each survivor at the full count: a rare path, such as an
equal-work tie, can need all cases.

```bash
RSK_PROPTEST_CASES=16 cargo mutants -p rsk-core -f FILE -- --lib
```

## Layer 3: exhaustive search (currently unused)

No capability currently uses this layer; the changes so far record it as
skipped in their design. Keep it for a future rule whose state space is small
enough to search completely.

Random walks sample the state space. When the space is small, search it
completely, using the `Hash` derive that `CoreState` already has.

```rust
use std::collections::{HashSet, VecDeque};

use bitcoin::Network;
use rsk_core::{Core, CoreState};

const DEPTH: usize = 6;

fn explore() {
    let mut queue = VecDeque::from([Vec::new()]);
    let mut seen = HashSet::<CoreState>::new();

    while let Some(path) = queue.pop_front() {
        // Replay the path on a fresh store and on the model.
        let core = Core::in_memory(Network::Bitcoin).expect("open");
        let mut model = Model::init();
        for step in &path {
            assert_eq!(model.step(*step), apply(&core, *step), "{path:?}");
        }

        if !seen.insert(core.state().expect("state")) || path.len() == DEPTH {
            continue;
        }
        for step in model.steps() {
            let mut next = path.clone();
            next.push(step);
            queue.push_back(next);
        }
    }
}
```

The typed mutators map one step to one `Action` and call `Core::apply`. Replay
from a fresh store costs one open and `path.len()` steps per node. Use this
layer for a universe below about 10,000 states: fork choice and the sync tip.

Why not TLA+? The Rust reference model already is the transition relation, and
it runs against the real store. A separate `.tla` file would model the model,
not the code, and it cannot see a `redb` row, a 512-bit overflow or an
incorrect height by one. Keep TLA+ for a new concurrent or distributed
protocol, not for this deterministic core.

## Layer 4: mutation testing

`cargo-mutants` changes the code and runs the tests. A mutant that survives
shows code no test constrains. A mutant that hangs is a kill: the suite
constrains the code by not terminating. `cargo-mutants` reports a hang as a
timeout and exits with code 3. The workflow accepts a run whose only problem is
a timeout.

Run one file at a time. Do not mutate the whole workspace; it takes hours and
most survivors are untestable I/O.

```bash
cargo mutants -p rsk-core -f crates/core/src/btc/validation.rs -- --lib
```

For a change, run only the touched lines:

```bash
git diff origin/master...HEAD > pr.diff
cargo mutants --in-diff pr.diff -p rsk-core -- --lib
```

Three dots compare against the merge base. Two dots also report the commits
that landed on `master` after the branch point.

`scripts/mutants.sh` runs the same check from the repository root:

```bash
scripts/mutants.sh                    # list the mutants in the diff
scripts/mutants.sh --run              # run them, about one minute for each
scripts/mutants.sh --run --shard 0/4  # run one quarter
```

The `verify` workflow runs the same check on a pull request, and on demand. For
a dispatch, select the branch, and set `base` to the branch that the change
forks from. A dispatch needs the workflow on the default branch. Four shards
bound the wall clock; the nightly audit uses eight.

Preview without running:

```bash
cargo mutants --list -p rsk-core -f crates/core/src/btc/finality.rs
```

Read the result:

- `mutants.out/missed.txt` — the survivors, one line each;
- `mutants.out/diff/<file>_line_<n>.diff` — the change that survived;
- `mutants.out/log/<file>_line_<n>.log` — the test output for that mutant;
- `cargo mutants --iterate` — skip the mutants an earlier run caught.

Every run replaces `mutants.out/`. Move a run you want to keep before you start
the next one. The output directories are ignored by Git.

Always pass `--lib`, so the unit tests in the same crate run. A narrower filter
such as `--lib specs::state_machine` is a fast loop, but it can hide a survivor
that only a unit test kills. Confirm a survivor with `--lib` before you record
it.

### Triage a missed mutant

Decide the class first. Do not write a test to make a survivor disappear.

| Class | Test | Action |
|---|---|---|
| Spec violation | The mutant breaks a clause in `spec.md` | Add or tighten the scenario. |
| Unspecified behaviour | The mutant changes behaviour `spec.md` does not state | Stop. Update the specification first, in its own change. |
| Equivalent mutant | No input can reach the change, or an earlier guard already blocks it | Delete the redundant branch, or exclude it in the config with a reason. |

An exclusion needs a stated reason. Put it in `.cargo/mutants.toml`, next to the
pattern. Do not exclude a function that computes a value.

## Layer 5: Kani and fuzzing

**Kani** proves a property for all inputs. Use it for the pure arithmetic that a
random test samples poorly:

- compact-target range, the inside-period bits and the boundary retarget in
  `btc/validation.rs`, including the 512-bit multiply and division;
- the genesis guard, work comparison, depth subtraction, zero-depth target,
  strict mark comparison, stored-height lookup and effective clock in
  `btc/finality.rs`;
- the CPV sample reach in `rsk/score.rs`.

A proof lives next to the function it proves, in a `#[cfg(kani)] mod proofs`
block in the same file. A block in the same module reaches the private helpers
that a sibling module cannot. Run one:

```bash
cargo kani --harness a_mainnet_header_inside_a_period_keeps_the_parent_bits
```

Run one proof at a time. A proof that reasons about a symbolic sort or about
floating point is slow in CBMC. Keep a harness to integer arithmetic and
concrete network parameters.

**Fuzzing** finds a crash in a byte parser. Two layers cover the untrusted
bytes:

- `crates/core/tests/robustness.rs` runs under `cargo test` with the `bolero`
  proptest engine. It feeds arbitrary bytes to the trusted-checkpoint text
  parser, RSK header RLP decoding and Bitcoin header decoding. It is the fast
  check on every commit.
- `fuzz/` holds the `cargo-fuzz` targets: `checkpoints_text`, `rsk_header_rlp`
  and `btc_message`. Run one:

```bash
cargo fuzz run checkpoints_text
```

The `cargo-fuzz` targets need a C++ toolchain for `libfuzzer-sys`. A host
without one keeps the bolero layer and skips this one.

## Coverage

### `bitcoin-header-validation` (HDR-00, HDR-02 to HDR-10, plus BTC-04)

`crates/core/specs/bitcoin_header_validation.rs` holds one test per
requirement, plus the retained `btc_04_unknown_parent` scenario, each with
`// Scenario:` markers. It covers the zero target both as a zero mantissa and as
a nonzero mantissa that truncates to zero, both retarget clamps at their exact
bounds, and the network parameter table.

### `bitcoin-header-chain` (BTC-00 to BTC-11)

`crates/core/specs/bitcoin_header_chain.rs` holds the deterministic scenarios,
from `btc_00_trusted_checkpoints` to `btc_11_prune_to_the_floor`. The shared
machine lives in `state_machine/` as `rske_machine_matches_the_spec` (one
action, 128 cases) and `rske_machine_sequences` (two to sixteen actions, 32
cases); it covers the BTC and FIN properties together.

Open-time adopt and prune are separate scenarios: `btc_02_store_identity`,
`btc_03_checkpoint_floor` and `btc_11_prune_to_the_floor`. Those histories seed
the synced rows directly; only the reopen transition is under test.
`btc_11_legacy_ladder_is_pruned` covers a store the old runtime ladder filled,
and `btc_11_a_stored_floor_above_the_mark_raises_the_mark` covers the same
store shape when the depth-based mark sits below the stored floor: the open
must raise the mark to the stored floor, not only to a configured entry.
`btc_11_legacy_floor_below_the_mark_on_a_dead_branch` covers the complement: a
stored floor below the mark on a dead root branch, where the prune would delete
the mark's block, so the open must fail closed and change nothing.
`btc_06_a_stored_batch_with_a_gap_is_not_a_noop` pins the prefix skip to the
longest *linked* stored run; two stored headers with a missing ancestor fail
`LinkBreak` instead of passing as a no-op.
`btc_09_two_ancestor_forks` checks the canonical walk.

### `bitcoin-finality` (FIN-00 to FIN-10; OpenSpec change, not yet archived)

`crates/core/specs/bitcoin_finality.rs` holds the deterministic FIN scenarios,
one group per requirement from `fin_00` to `fin_10`, plus the bar, depth,
estimate, margin, clock, gate, trim and coinbase boundaries. Every test carries
its FIN ID and the spec scenario names it proves.

The trigger is a submission that carries a clock, so each scenario builds its
chain in one clocked batch and the advance runs once, at the batch tip.
`grow_clockless` is the low-level control the clocked scenarios use to build a
chain without an advance; `fin_10_no_clock_does_not_advance` also covers the
typed `Core<Clockless>` submission, which skips the automatic advance. The
advance runs in the submission's transaction, so a failed bar keeps the block
and every stored header.

The core is generic over its clock mode. A `Core<Clocked>` requires `now` on
every Bitcoin header submission; a `Core<Clockless>` has no clock and skips the
automatic advance on a submission. The explicit `trust_best_chain` call can
still advance the block in either mode. The store records the mode, so a
clockless store cannot be reopened as clocked.

The fixture's anchor is an easy-target header, so the production bar scale of
1.0 truncates to zero. `Config::with_bar_scale` moves the unrounded product
instead: a test computes the scale from the crate-visible estimate and margin,
so the law, the anchor and the decay stay real. `scale_for(now, wanted)` puts
the bar at exactly `wanted` work units, which makes the equality and
one-unit-below boundaries reachable with the production difficulty checks on.

The same machine's live cases seed a history with a chosen final block,
confirmation depth, clock and fork tree, then apply a header or a trusted
advance. It varies the depth boundary, the final block, the clock mark, the
fork gate, the dead-fork trim, an advance on the bar and a refusal below the
bar. A sequence can advance and trim forks between steps, which the inert-depth
chain cases never do. The deterministic scenarios own the exact bar and
estimate boundaries. `machine_init_covers_both_finality_regimes` guards the
split between inert and live depths, and `machine_generator_exercises_the_bar`
guards that a live case sees both sides of the bar, a positive expected bar, a
trusted advance that moves the block, and a trim.

### Rootstock checkpoints

`crates/core/specs/rootstock_checkpoints.rs` runs
`rsk_checkpoint_policy_matches_the_spec` over a synthetic mainnet-parameter
Bitcoin tail. The machine proposes Rootstock roots and sets the sync tip; the
invariants check the exact forest, root set, sync-tip resolution and GHOST
work.

### Shared fixture

`crates/core/specs/support.rs` (test-only, like the rest of `specs/`) holds
`History`, the description of a prior session's rows, work, best fork, final
block and caller clock. `core_from_history` owns the database write; the spec
files themselves never touch `Store`. The same file holds the test-only
`impl Core` methods `reopen_with` and `reconfigure`; an inherent impl may live
in any module of the defining crate. It also holds `mainnet_spec_config`,
`chain_config`, `mine`, `mine_with_bits`, `mine_bad` and the submit helpers.
`state_machine/` holds the generated histories, the reference model, the
machine driver, the oracle and the coverage guard; `crates/core/specs/mod.rs`
is wired into the crate at `crates/core/src/lib.rs` as a test-only module.

## Known gaps

A requirement added to a capability specification needs a matching scenario, a
state machine transition, or an entry in this list.

- The production estimate at a passing boundary. A synthetic chain cannot do
  real mainnet work, so the bar boundaries use `with_bar_scale`; the production
  estimate is exercised only through its pure-function edges.
- Median-time-past at a height where an ancestor header is missing from the
  store.
- The coinbase actions and the Rootstock actions inside the chain machine. They
  are covered outside this machine only. The coinbase prune on a best-fork
  switch has no test.
- One machine that interleaves Bitcoin and Rootstock actions. The Rootstock
  fixture opens its own Bitcoin tail, so the cross-capability seam is not
  covered.
- The node driver in `crates/rsk` has no state machine. `sync`, `ibd`,
  `coinbase` and `peers` are covered by unit tests and by mutation testing
  only.
- The `prev_best_fork` is `Option` but always present after initialization, so
  the submit path's `None` branch is dead. A mutant there survives as an
  equivalent.

## Anti-patterns

- Do not test a log string.
- Do not assert an internal branch that `spec.md` does not state.
- Do not disable the difficulty check in a capability scenario.
- Do not mutate the whole workspace.
- Do not add a test only to kill a mutant. Decide the class first.
- Do not write a reference model that copies the implementation.
