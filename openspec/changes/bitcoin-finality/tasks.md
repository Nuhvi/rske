# Tasks

Layers: 1 scenario (group 3), 2 state machine (group 4), 3 exhaustive search
skipped, 4 mutation (group 7), 5 Kani (group 1). Fuzzing is skipped: the
change adds no byte parser. The skip reasons are in `design.md`.

## 1. The bar

- [x] 1.1 Add `HASH_A`, `HASH_N`, `HASH_BOTTOM_DIV` and `MARGIN_TAU_YEARS` to
  `crates/core/src/btc/finality.rs`, with a `margin_factor` function.
  Verify: unit tests pin the weight at 0, 1, 2.6 and 5 years, and pin the
  distance from a header of known target work. Read the expected values from
  `research/margin_lookback.py` of the upstream study, not from the Rust code.
- [x] 1.2 Replace `estimated_work` with `bar(anchor_time, anchor_work,
  genesis_time, now)`. Keep the genesis guard and the zero-window guard before
  the product, and keep one conversion to `U256`.
  Verify: a unit test shows `U256::MAX` at a genesis block for several
  distances, and the closed form still matches a numeric integration of the
  same law. `cargo test -p rsk-core --lib btc::finality`.
- [x] 1.3 Add the work predicate `work_meets(received, expected)`.
  Verify: a unit test at equality and one unit below.
- [x] 1.4 Add a `#[kani::proof]` for the predicate in the `#[cfg(kani)] mod
  proofs` block of `finality.rs`, and keep the genesis proof.
  Verify: `cargo kani -p rsk-core`, or `scripts/verify.sh --full`.
- [x] 1.5 Move the target and clock helpers from `btc/readiness.rs` into
  `btc/finality.rs`, and delete `readiness.rs`.
  Verify: `cargo test -p rsk-core` and `cargo check --workspace`.
- [x] 1.6 Update the bar section of `README.md`: the decayed margin, the
  median law, and the link to the study.
  Verify: every formula in the section matches `finality.rs` and the study.

## 2. The core surface

- [x] 2.1 Rename the reads: `Core::btc_final_block()`,
  `Core::btc_final_height()`, `BtcFinalBlock` and `CoreState::btc_final`.
  Verify: `cargo check --workspace`, then `cargo test -p rsk-core`.
- [x] 2.2 Delete `Readiness`, `Reason`, `Estimate`, `Config::estimate`,
  `Config::freshness`, `Config::with_estimate()` and
  `Config::with_freshness()`. Add `Action::TrustBestChain`,
  `Outcome::FinalMarkTrusted` and `Core::trust_best_chain()`.
  Verify: the FIN-03 scenarios pass, and the fork gate still refuses a chain
  that excludes the final block.
- [x] 2.3 Run the advance in `submit_bitcoin_headers_impl` after the best fork
  is chosen and before `commit`, when `now` is `Some`. A `None` clock skips it.
  Verify: a submission with a clock moves the final block to `tip - 100`, and
  a submission with `None` does not move it.
- [x] 2.4 Replace `Config::estimate_override` with the `#[cfg(test)]
  Config::bar_scale` field and `with_bar_scale`.
  Verify: a scenario at scale 1.0 does not advance on a synthetic chain, and a
  scenario at scale 0.0 advances with the depth alone.
- [x] 2.5 Update the module docs and the call descriptions in `btc.rs` and
  `core.rs`, and the call description in `README.md`.
  Verify: `cargo doc -p rsk-core --no-deps` has no broken link, and the README
  names no deleted call.

## 3. The scenarios

- [x] 3.1 Write `crates/core/specs/bitcoin_finality.rs` with one test per
  requirement, `fin_00_...` to `fin_10_...`. Build each chain with
  `now = None`, then submit the trigger header with a clock. Call
  `Core::apply` with the production mainnet parameters, so difficulty checks
  stay on.
  Verify: `cargo test -p rsk-core --lib specs::bitcoin_finality`.
- [x] 3.2 Cover the boundaries that `design.md` lists: the depth 99, 100 and
  101; the received work at the bar and one unit below; the window at zero and
  one second; the distance above, equal to and below one; the clock present
  and absent; 10 rows and 11 rows for the chain time.
  Verify: the same command, and the `fin_` test names state the boundary.
- [x] 3.3 Move `support.rs` and `rootstock_checkpoints.rs` to the new names,
  and delete `specs/rootstock_ibd_readiness.rs`.
  Verify: `cargo test -p rsk-core --lib specs::`.
- [x] 3.4 Update the capability section of `docs/core-verification.md` to
  FIN-00 to FIN-10, with the fixture rule. Keep the audit record of the
  previous change.
  Verify: the section names every test in the file.

## 4. The state machine

- [x] 4.1 Rework the machine to the transitions `submit(headers, now)` and
  `trust()`. Predict the final block, the caller-clock mark, the fork rows, the
  canonical chain, `CoreState` and the exact `Error`.
  Verify: `cargo test -p rsk-core --lib specs::bitcoin_finality` with
  `PROPTEST_VERBOSE=1` shows the three transitions.
- [x] 4.2 Keep the negative control and confirm that a change to the model's
  target rule fails the machine.
  Verify: the shard fails, then passes again after the revert.
- [x] 4.3 Update the machine paragraph of `docs/core-verification.md`.
  Verify: the guide names the two transitions and the predicted fields.

## 5. The node

- [x] 5.1 Replace `SyncReport::readiness` with `final_block`. Log the block's
  height and its age. Start the Rootstock scan with no gate.
  Verify: `cargo test -p rsk`, and a sync log line that names the block.
- [x] 5.2 Delete the `NotReady` skip in `crates/rsk/src/node.rs`.
  Verify: a testnet sync runs the scan.
- [x] 5.3 Update the "How it works" section of `README.md`.
  Verify: the section names the submission advance and no readiness call.

## 6. The audit and the gate

- [x] 6.1 Run `cargo mutants -p rsk-core -f crates/core/src/btc/finality.rs --
  --lib` and triage every survivor. Triage order: a spec violation gets a
  test, an unspecified behaviour gets a specification change, an equivalent
  mutant gets the branch deleted or one line in `.cargo/mutants.toml` with the
  location and the reason.
  Verify: every survivor has a test or an exclusion.
- [x] 6.2 Write `git diff origin/master...HEAD > pr.diff` and run
  `cargo mutants --in-diff pr.diff -p rsk-core -- --lib`.
  Verify: the run ends with no untriaged mutant.
- [x] 6.3 Run `cargo test -p rsk-core --lib specs::`, `cargo test -p rsk`,
  `openspec validate --all --strict` and `scripts/verify.sh --full`.
  Verify: four clean exits.

- [x] 6.4 Add the audit record for this change to
  `docs/core-verification.md`: the scope, the mutation counts, the survivors
  and the layer notes.
  Verify: the record names the layer that the change skipped and the reason.

## Workflow follow-up

- Archive the change after the review requirements are met.
- After the archive, check `openspec/specs/rootstock-ibd-readiness/`. Delete
  the directory in a separate commit if the archive leaves an empty spec.
