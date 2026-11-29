# Tasks

Verification layers: scenario (used, RIB-01 to RIB-12), state machine (used:
extend the header-chain machine), mutation (used), Kani (used for the depth,
clock-anchored target and mark arithmetic), fuzzing (skipped: the change adds
no byte parser).

Order: add the mark identity, then the readiness call, then the gate, then
remove the old advance. The old advance writes the pair and trims during the
transition, so the stored invariant holds at every step. There are no existing
stores, so no migration task exists.

## 1. The finality mark

- [x] 1.1 Add `META_FINALIZED_HASH` next to `META_FINALIZED` in
  `crates/core/src/store/btc.rs`, with a read/write pair for the
  `(height, hash)` mark. Verify a store round-trips the pair.
- [x] 1.2 Add `prune_to_mark(height, hash)` in `crates/core/src/store/btc.rs`.
  It trims every fork whose chain does not contain the mark at its first height
  whose row differs from the canonical block there, keeps the canonical rows
  below it, keeps a fork whose chain contains the mark, and removes a fork with
  no row left. Verify a competing fork, a trimmed prefix, a fork of a fork, a
  fork above the mark and a fork reduced to no row.
- [x] 1.3 Give the old `finalize_in_txn` the same pair write and
  `prune_to_mark`, so the invariant holds until task 4 removes it.
- [x] 1.4 Add `FinalizedMark { height, hash, time }`. Change
  `CoreState::finalized` to `Option<FinalizedMark>`. Add
  `Core::finality_mark()`. Keep `finalized_height`, `finalized_checkpoint`
  and `finalized_checkpoints`. Verify `Core::state()` returns the identity.
- [x] 1.5 On open, after the adopt and `prune_to_floor`, raise the mark to the
  highest adopted checkpoint above the stored mark, and write the pair. Verify
  a higher checkpoint, a lower checkpoint and a conflicting checkpoint.

## 2. Config, actions and result types

- [x] 2.1 Add `Readiness`, `TrustedBlock`, `Reason` and
  `WorkShort { received: Work, expected: U256 }` in
  `crates/core/src/btc/readiness.rs`. Add the module in `btc.rs` and the
  exports in `lib.rs`. Remove the `FinalityStatus` re-export.
- [x] 2.2 Add `Config::estimate` (`Estimate::PowerLaw` by default,
  `Estimate::Disabled`), `freshness` (default one hour) and
  `final_confirmations` (default 100). Remove `partition_safety` and
  `without_partition_safety`. Add the setters and the `#[cfg(test)]`
  `with_estimate_override(U256)`. Verify the defaults, the setters and the
  override.
- [x] 2.3 Add `Action::CheckRootstockIbdReadiness { now }`,
  `Action::CheckRootstockIbdReadinessTrusted` and
  `Outcome::ReadinessChecked(Readiness)`. Map both actions in `Core::apply`.
  Verify the trusted method maps `Ready` to `TrustedBlock`.
- [x] 2.4 Add the condition helpers in `readiness.rs`: the recency test with
  the caller's clock, the effective clock, the clock-anchored block and the
  zero-estimate target. Do not put I/O or a clock in them.
- [x] 2.5 Update `crates/core/specs/support.rs`: remove
  `without_partition_safety`, add the estimate override argument (positive
  default) and a clock near the tip (the tip header's time plus a small
  delta). Verify the existing chain scenarios still compile.

## 3. The call and the advance

- [x] 3.1 Add `Core::check_rootstock_ibd_readiness(now)` in one transaction.
  Its order: the standard target at or below the mark, the effective clock and
  the high-water mark write, recency, estimate eligibility, the expected work,
  the zero-estimate target, the work evidence, the advance. On pass, write the
  mark and trim the forks. On failure, write only the high-water mark. Verify
  each branch.
- [x] 3.2 Add the zero-estimate target: the highest stored best-chain block at
  or below the clock-anchored block minus the depth. A zero estimate does not
  fail. Verify the advance case and the return-mark case.
- [x] 3.3 Add `Core::check_rootstock_ibd_readiness_trusted()`. It takes no
  clock, skips recency and the estimate, advances above the mark and returns
  the mark otherwise. It does not change the high-water mark. Verify the
  advance, the at-or-below case, testnet and the absent clock.
- [x] 3.4 Verify the call is the only writer of the mark after open. It is
  idempotent at the same tip. A failed call leaves the mark, every header row
  and every coinbase row unchanged. A second call at the same tip returns the
  mark.

## 4. Remove the automatic advance

- [x] 4.1 Remove `measure_finality`, `Measurement`, `finalize_in_txn`,
  `Finality`, `Finality::not_yet`, `Core::finalize_period` and
  `Core::finality_status` from `crates/core/src/btc.rs`. Update the unit tests
  in that file that name them.
- [x] 4.2 Remove `SubmitBitcoinOutcome::finality` and
  `SubmitBitcoinOutcome::finalized`. Update every construction, the spec
  assertions and the doc comments.
- [x] 4.3 Remove the `delete_coinbases_below` call from the advance. The
  `prune_coinbases` action keeps the mark as its floor.
- [x] 4.4 Remove `FinalityStatus`, `partition_safety_required`, `u256_to_f64`,
  the non-mainnet fallback and the 100-block floor from
  `crates/core/src/btc/finality.rs`. Move the genesis fail-closed guard into
  `estimated_work`. Update the tests in that file.
- [x] 4.5 Remove the `FinalityStatus` import and the finality log from
  `crates/rsk/src/sync.rs`: `fmt_safety`, `log_finality_start`, `log_advance`,
  `Stats.advances`, `Stats.first_advance`, `Stats.last_status`, the
  per-batch finality block, the `expected = tip - COINBASE_MATURITY` gate and
  the report block. Keep `partition_note` and `fmt_age`.
- [x] 4.6 Delete the E6 finality machine and
  `the_finality_requirement_gates_the_mark` from
  `crates/core/specs/bitcoin_headers.rs`. Keep the difficulty and future-time
  machines. Update the module doc.
- [x] 4.7 Update the `Config`, `Core` and store doc comments that name the
  partition-safety switch or the automatic advance. Verify `cargo doc -p
  rsk-core --no-deps` has no stale link.

## 5. The fork gate

- [x] 5.1 Add the gate in the submit path. After the checkpoint floor test, a
  submission whose chain has no mark block at the mark's height fails with
  `ForkBelowFinalized`. The check covers a new fork, an extension and a fork of
  a fork. Verify a new fork below the mark, at the mark, one above it, the
  canonical chain, a stored fork that contains the mark and a trimmed prefix
  extension.
- [x] 5.2 Verify a fork at or below the checkpoint floor fails with
  `ForkBelowCheckpoint`, not `ForkBelowFinalized`.
- [x] 5.3 Verify the best chain contains the mark after every accepted
  submission, and every stored fork is canonical up to its first divergence
  after a mark move.

## 6. Estimate and Kani

- [x] 6.1 Verify `estimated_work`: zero for a clock at or before the mark,
  `U256::MAX` at genesis, saturation at `U256::MAX`, and the closed form
  against numeric integration. Retarget the old tests.
- [x] 6.2 Add `#[kani::proof]` targets in `readiness.rs` for the depth
  subtraction, the clock-anchored target, the mark comparison and the
  zero-estimate guard. Retarget the genesis proof in `estimated_work`.
- [x] 6.3 Rewrite the `finality.rs` module doc. Keep the file name. State that
  the mark rule lives in `btc.rs`, the depth is the minimum, and the estimate
  is mainnet-only. Remove the 100-block floor, the non-mainnet fallback and
  the "advance" language.

## 7. Scenario tests (layer 1)

- [x] 7.1 Add `crates/core/specs/rootstock_ibd_readiness.rs` with one test per
  requirement, `rib_01_finality_mark` to `rib_12_zero_estimate_target`. Each
  test
  calls `Core::apply` with the production flags. Verify the zero-estimate,
  freshness, work and gate boundaries with the estimate override. Add the
  trimmed-prefix gate and the divergence prune. Add one RIB-06 test with no
  override, so the production estimate returns `WorkShort`.
- [x] 7.2 Update `crates/core/specs/bitcoin_headers.rs` and
  `crates/core/specs/rootstock_checkpoints.rs` for the new mark identity and
  the removed outcome fields.
- [x] 7.3 Update `crates/core/specs/bitcoin_header_chain.rs` for the gate and
  the mark. Verify `cargo test -p rsk-core --lib specs::`.

## 8. State machine (layer 2)

- [x] 8.1 Extend the header-chain machine with the mark, the high-water mark,
  the automatic call, the trusted call and the gate. The model predicts the
  mark, the best fork, every stored header row, the canonical chain, the
  outcome fields, `CoreState`, the readiness and the exact `Error` variant.
  Use the positive override and the tip-relative clock in the fixture.
- [x] 8.2 Update the regression file and keep it in version control. Verify
  the shrinking run replays the minimal sequence.
- [x] 8.3 Add the negative control: change the model's mark rule and confirm
  the machine fails. Restore the model.
- [x] 8.4 Run `RSK_PROPTEST_CASES=64 cargo test -p rsk-core --lib specs::`.

## 9. Integration

- [x] 9.1 Update `crates/rsk/src/sync.rs` and `node.rs`. After the header
  sync, call the automatic readiness on mainnet with `unix_now()` and the
  trusted readiness on non-mainnet. On ready, run `ibd::run`; on not ready,
  log the reason and skip it. Report the mark in `SyncReport`. Change the
  report assertion from `best_fork == Some(0)` to "the best chain contains the
  mark". Verify `export_checkpoints` still reads the mark.
- [x] 9.2 Update `docs/core-verification.md` (the permitted test switches,
  including `with_estimate_override`, the readiness atomicity note and the
  positive-production-estimate limitation), `README.md` and
  `.cargo/mutants.toml`. Verify the documented commands run as written.
- [x] 9.3 Run `openspec validate --all --strict` and
  `cargo test -p rsk-core --lib specs::`. Verify both pass.

## 10. Mutation (layer 4)

- [x] 10.1 Run the diff-scoped audit and triage every survivor. Generate
  `pr.diff` from the working tree (`git diff origin/master` plus the new
  files), run `cargo mutants --in-diff pr.diff -p rsk-core -- --lib
  specs::rootstock_ibd_readiness`, and confirm each survivor at the full
  `--lib`. Do not run whole-file audits: the change is the scope. Triage with
  the rule in `docs/core-verification.md`.
- [x] 10.2 Run `cargo mutants --in-diff pr.diff -p rsk-core -- --lib` and
  verify every survivor is classified.

## Workflow follow-up

- Run `scripts/verify.sh --full` before review.
- Archive the change after the review requirements are satisfied.
