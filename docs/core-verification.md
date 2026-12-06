# Verification guide

This is the verification playbook for the workspace: how we gain confidence in
the core, which layer answers which question, and how to use the tools we have
set up. It is not a test inventory. The capability specifications under
`openspec/specs/` are the source of truth; `specs/rootstock-checkpoints.md` is
the human source for the trust policy. The executable form of each lives in
`crates/core/specs/`. Read the code for the current list of scenarios.

## The gate

Run the gate before you finish a change. It is one command:

```bash
scripts/verify.sh          # format, lints, tests, specification structure
scripts/verify.sh --full   # adds the Kani proofs
```

The pieces, if you need to run one in isolation:

| Command | Scope |
|---|---|
| `cargo test -p rsk-core --lib specs::` | every capability scenario and every state machine |
| `cargo test -p rsk-core` | the `rsk-core` unit tests too |
| `cargo test -p rsk` | the node driver |
| `cargo clippy --workspace --all-targets` | the whole workspace |
| `openspec validate --all --strict` | the specification structure |
| `cargo mutants -p rsk-core -f FILE -- --lib` | one source file, on demand |

CI runs the workspace suite with `cargo nextest` and the documentation tests in
`.github/workflows/ci.yml`. The proof and mutation jobs live in
`.github/workflows/verify.yml`.

Useful environment variables and filters:

```bash
PROPTEST_VERBOSE=1 cargo test -p rsk-core --lib specs::   # show generated sequences
cargo test -p rsk-core --lib specs::bitcoin_header_chain  # one capability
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
| 5. Symbolic | Kani | all inputs |

## Layer 1: capability scenarios

At least one `#[test]` per requirement. The test name carries the requirement
ID, so a rename is a visible break. Every scenario calls the typed `Core`
mutators, which build one `Action` and use the crate-visible `Core::apply`. Do
not call a private helper, and do not disable a production validation flag.

The permitted configuration seam is the test-only `Config::with_checkpoints`,
plus `Config::with_max_attainable_target`, `Config::with_params` (only
`hdr_06`), `Config::with_bar_scale` and the public
`Config::with_final_confirmations`. The checkpoint seam starts a synthetic
history above genesis and therefore skips the genesis-identity check; the
test-only `Config::with_checkpoint_text` instead goes through the production
parser and the open-time validity check, and exists so BTC-01 can prove that
`Core::try_new` still validates the set. Neither seam relaxes a production
consensus rule. Production takes its trusted checkpoints from the binary,
never from a caller.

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
scenarios. `state_machine/` owns the reference model, the generated histories,
the transitions and the invariants; `support.rs` holds the shared fixtures.

The model rules:

- Derive the model from the capability specification and the public `Core`
  types. Do not copy an implementation branch into the model, and do not call
  the same helper the system under test uses. A model that mirrors the code
  proves only that the code equals itself.
- Predict the full `CoreState`, the stored rows and the owned `Outcome` or
  `Error` fields. A hash set of headers is not enough.
- Compare the store after every step, not only at the end.
- Give every invariant a negative control. A test must corrupt the SUT or the
  expected side and assert the invariant fails with its message. An invariant
  that cannot be made to fail is a tautology, not evidence.
- State invariants compare the SUT to the model. Transition invariants compare
  a value captured before the action with the value after it; capture it before
  the store changes, never in the action's epilogue.
- Seed the state; do not replay a path to it. A machine opens `Core` from a
  config and a `History` (trusted checkpoints, fork rows, cumulative work, the
  best fork, the final block and the caller clock), then applies one
  transition. This samples rare states directly instead of hoping a random walk
  reaches them.
- Shrink on failure. `proptest-state-machine` re-runs a minimal sequence from a
  fresh system under test.

A state-machine suite must also guard its own generator. Walk the same
`init_state` and `transitions` distributions and assert that the cases still
reach the interesting regimes: both sides of a boundary, a rare tie, a live
clock. Give the guard a negative control that it must reject. Otherwise a
change to the action weights can silently narrow the property while the suite
stays green.

A mutation run replays the whole suite for every mutant. Lower the sample for
speed, then confirm each survivor at the full count: a rare path, such as an
equal-work tie, can need all cases.

Proptest regression files live in `crates/core/proptest-regressions/`. The
machine sets `FileFailurePersistence::Direct`, because the default path does not
resolve for sources outside `src/`. Keep the files in version control.

## Layer 3: exhaustive search (currently unused)

No capability currently uses this layer; the changes so far record it as
skipped in their design. Keep it in mind for a future rule whose state space is
small enough to search completely, rather than sample.

The idea: when the reachable universe is small, replay every path on a fresh
store and on the model, deduplicate on the state, and stop at a depth that
covers the universe. This turns "the random walk probably reached it" into "we
enumerated it". It suits decisions with a tiny state, such as fork choice or
the sync tip, below roughly ten thousand states.

Why not TLA+? The Rust reference model already is the transition relation, and
it runs against the real store. A separate `.tla` file would model the model,
not the code, and it cannot see a `redb` row, a 512-bit overflow or an off-by-one
height. Keep TLA+ for a new concurrent or distributed protocol, not for this
deterministic core.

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

For a change, run only the touched lines. Three dots compare against the merge
base; two dots also report commits that landed on the base branch after the
branch point.

```bash
git diff origin/master...HEAD > pr.diff
cargo mutants --in-diff pr.diff -p rsk-core -- --lib
```

`scripts/mutants.sh` wraps the same check from the repository root:

```bash
scripts/mutants.sh                    # list the mutants in the diff
scripts/mutants.sh --run              # run them, about one minute each
scripts/mutants.sh --run --shard 0/4  # run one quarter
```

The `verify` workflow runs the same check on a pull request, and on demand. Four
shards bound the wall clock; the nightly audit uses eight. Preview without
running with `cargo mutants --list`.

Read the result from `mutants.out/`: `missed.txt` lists the survivors, `diff/`
shows the change that survived, and `log/` holds the test output for that
mutant. `--iterate` skips the mutants an earlier run caught. Every run replaces
`mutants.out/`, so move a run you want to keep.

Always pass `--lib`, so the unit tests in the same crate run. A narrower filter
is a fast loop, but it can hide a survivor that only a unit test kills. Confirm
a survivor with `--lib` before you record it.

### Triage a missed mutant

Decide the class first. Do not write a test to make a survivor disappear.

| Class | Test | Action |
|---|---|---|
| Spec violation | The mutant breaks a clause in `spec.md` | Add or tighten the scenario. |
| Unspecified behaviour | The mutant changes behaviour `spec.md` does not state | Stop. Update the specification first, in its own change. |
| Equivalent mutant | No input can reach the change, or an earlier guard already blocks it | Delete the redundant branch, or exclude it in the config with a reason. |

An exclusion needs a stated reason. Put it in `.cargo/mutants.toml`, next to the
pattern. Do not exclude a function that computes a value.

## Layer 5: Kani

**Kani** proves a property for all inputs. Use it for the pure arithmetic that a
random test samples poorly: target and retarget arithmetic, work comparison,
depth subtraction, clock comparisons, and reach calculations. A proof belongs
next to the function it proves, in a `#[cfg(kani)] mod proofs` block in the same
file, so it can reach private helpers. Run one proof at a time. A proof that
reasons about a symbolic sort or about floating point is slow in CBMC; keep a
harness to integer arithmetic and concrete network parameters.

Byte parsers are covered by ordinary unit tests rather than a dedicated fuzzing
layer. The parsers either sit on a trusted, compiled-in file or delegate the
decode to a library that is fuzzed upstream, so a local harness mostly retested
a dependency. Test the parser contract directly: a malformed input is rejected
with the named error, an oversized or truncated frame is rejected without
allocating or panicking, and the error names the failing line or field.

## Where confidence comes from

The executable specs are the inventory; this is the shape of the coverage.

| Capability | Executable form | Layers |
|---|---|---|
| Header validation | `specs/bitcoin_header_validation.rs` | scenarios, Kani on the arithmetic |
| Header chain | `specs/bitcoin_header_chain.rs`, `specs/state_machine/` | scenarios, state machine, mutation |
| Finality | `specs/bitcoin_finality.rs`, `specs/state_machine/` | scenarios, state machine, mutation |
| Rootstock checkpoints | `specs/rootstock_checkpoints.rs` | scenarios, state machine |
| Node driver | `crates/rsk` tests | unit tests, mutation |

The chain and finality capabilities share one machine. It opens in the Bitcoin
phase with mainnet parameters and only the proof-of-work limit relaxed, then
seeds a history and applies one transition. Half its cases pin the confirmation
depth so the final block cannot move and the chain tree is the subject; the
other half draw a live depth and a log-uniform bar scale. The chain cases own
the fork and checkpoint rules; the live cases own the finality bar and the fork
gate. The deterministic scenarios own the exact boundaries.

The chain machine also checks the store's own structural invariants after every
step (I15), with one negative control per observation, and the fork/final-block
invariant (I16): no fork may reach the final block height without containing
it. The same rule applies to the open and to canonical reads: decide which
chain is authoritative, validate against it before mutating or reading, and let
the validator prove the result instead of relying on a post-hoc guard. An open
and a finality advance prune only a fork the final block excludes: rows from
its first divergence to its tip go, and the fork goes with them when no row is
left. A fork above the block survives, and a canonical prefix survives because
the best chain still resolves through it. The latest checkpoint and finality
gates remain the rules that make a fork unwinnable; the prune only reclaims the
state those gates have already excluded.

Two fixture strategies are worth reusing. The finality fixture's anchor is an
easy target, so the production bar scale truncates to zero; `with_bar_scale`
moves the unrounded product instead, and a test computes the scale from the
crate-visible estimate so the law, anchor and decay stay real. `scale_for`
places the bar at an exact work value, which makes the equality and one-unit
boundaries reachable with the production difficulty checks on.

The core is generic over its clock. A `Core<Clocked>` requires `now` on every
Bitcoin header submission; a `Core<Clockless>` has no clock and skips the
automatic advance. The explicit `trust_best_chain` call can advance the block in
either mode, and the store records the mode so a clockless store cannot be
reopened as clocked. The advance runs in the submission's transaction, so a
failed bar keeps the block and every stored header.

The Rootstock machine proposes roots and sets the sync tip over a synthetic
mainnet-parameter Bitcoin tail. Its invariants check the exact forest, root set,
sync-tip resolution and GHOST work.

`specs/support.rs` is test-only, like the rest of `specs/`. It holds `History`,
the description of a prior session's rows, work, best fork, final block and
caller clock. `core_from_history` owns the database write; the spec files never
touch `Store`. The same file holds the test-only `reopen_with` and `reconfigure`
helpers on `Core`, plus the config and mining helpers. `specs/mod.rs` is wired
into the crate as a test-only module.

## Known gaps

A requirement added to a capability specification needs a matching scenario, a
state-machine transition, or a checkpoint in this list.

- The production estimate at a passing boundary. A synthetic chain cannot do
  real mainnet work, so the bar boundaries use `with_bar_scale`; the production
  estimate is exercised only through its pure-function edges.
- Median-time-past at a height where an ancestor header is missing from the
  store.
- The coinbase actions and the Rootstock actions inside the chain machine. They
  are covered outside this machine only.
- Off-best checkpoint adoption in the generated machine. The deterministic
  scenarios cover a checkpoint on another stored chain, a contradiction with
  the final block, and the advance that stops before it; the state machine's
  histories keep the latest checkpoint on the best chain.
- One machine that interleaves Bitcoin and Rootstock actions. The Rootstock
  fixture opens its own Bitcoin tail, so the cross-capability seam is not
  covered.
- The node driver in `crates/rsk` has no state machine. `sync`, `ibd`,
  `coinbase` and `peers` are covered by unit tests and by mutation testing
  only.
- The stored best fork is `Option` but always present after initialization, so
  the submit path's `None` branches are dead. A mutant there survives as an
  equivalent.

## Anti-patterns

- Do not test a log string.
- Do not assert an internal branch that `spec.md` does not state.
- Do not disable the difficulty check in a capability scenario.
- Do not mutate the whole workspace.
- Do not add a test only to kill a mutant. Decide the class first.
- Do not write a reference model that copies the implementation.
