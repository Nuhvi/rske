# Design

## Context

See `proposal.md` for the motivation. This section states only the constraints
that shape the approach.

`rsk-core` is a deterministic state machine. Every write goes through
`Core::apply(Action)` in one `redb` transaction. The crate has no clock, no
network and no I/O. `Core::state()` returns the whole stored state.

The Bitcoin tree stores one header row per block, with each row's cumulative
work. Two reads answer the whole rule in constant time: `work_at(fork,
height)` and `header_at(fork, height)`. The rule therefore needs no scan and no
new column.

The Rootstock tree is separate. The Bitcoin final block is the only block that
the Rootstock scan trusts, so the rule lives in the Bitcoin tree.

## Goals / Non-Goals

**Goals:**

- One rule: the bar is the bottom hashrate law scaled by a decayed margin.
- One trigger: a header submission that carries a clock. No decision to
  interpret, and no reason type.
- The margin in work units, with no stored rate and no new column.
- Tests that move the real bar instead of a fictional constant.
- A name that says "Bitcoin" in a crate that holds two chains.

**Non-Goals:**

- No consensus change. The bar is a local rule.
- No change to the fork gate, the checkpoint floor or the trim rule.
- No manual staleness threshold. The decayed margin is the whole policy.
- No rename of `finalized_checkpoints()`. It lives in the Bitcoin tree and its
  module doc names a checkpoint as a difficulty-period boundary.
- No stored schema change.

## Decisions

### D1. The advance runs inside a submission

The rule needs a clock, and `Action::SubmitBitcoinHeaders` already carries one
as `now: Option<u64>`. The advance runs after the batch is stored and the best
fork is chosen, before `commit`. A `None` clock skips it.

The trigger is complete. Two facts make it so.

1. The target is `tip - depth`. A move needs a tip above the stored block, and
   only a submission produces a new tip.
2. The bar increases with the window, so a later clock cannot turn a failed
   advance into a pass.

```text
bar(T) = d^w(T) * h_hat(T)
d ln bar / dT = (p+1)/T - ln(d) * (2T/tau^2) * exp[-(T/tau)^2]

with u = T/tau, the decay term over the growth term is
    ln(d) * 2u^2 * exp[-u^2] / (p+1)
and the maximum of 2u^2 * exp[-u^2] is 2/e = 0.736

so the bar increases while ln(d) < (p+1) * e / 2
                                 = 9.859 * 1.359
                                 = 13.4
and therefore while d < 650 000
```

The observed distance between the actual hashrate and the median law stays
inside 0.31 to 2.24. A failure of monotonicity needs a distance of 650 000.

Alternatives considered:

- A public `advance_final_mark(now)`. A caller can forget it, and it repeats
  the submission path. It also invites a poll that cannot help, by fact 2.
- A background task. The crate has no clock and no I/O, and the house rule
  keeps it that way.
- The current readiness call. It returns a decision that the node must
  interpret, and it can deny a chain that is safe.

**Consequence for the tests.** A test that wants an advance submits a header.
The fixture builds the chain with `now = None`, then submits the last header
with a clock. That keeps every earlier state stable and gives exact control of
the trigger height. FIN-10 owns the trigger, and the other requirements assume
that the trigger ran.

### D2. The margin in work units

The study states the bar in target blocks at the anchor's hashrate:

```text
bar_blocks = d^w * r * law_bar
r          = H_bottom(anchor) / H_actual(anchor)
law_bar    = integral H_bottom / (H_bottom(anchor) * TARGET)
```

The received work is in hashes, so the comparison multiplies both sides by the
work of one block at the anchor, `w = H_actual * TARGET`:

```text
bar_hashes = d^w * r * law_bar * w
           = d^w * (H_bottom/H_actual)
                 * integral H_bottom / (H_bottom * TARGET)
                 * H_actual * TARGET
           = d^w * integral H_bottom
```

The ratio `r` cancels. The bar in work is the estimate times the decayed
distance, and the Core stores no rate. The estimate function already returns
`integral H_bottom`, so the change is one multiplication.

Alternative considered: keep the block form and divide the received work by
`w`. That adds a division and a second rounding for no gain, and the block form
must still compute `w` from the stored header.

### D3. The distance comes from the stored block

`d` is the stored block's header target work divided by 600, over the
median-law hashrate at that header's time.

The tip's difficulty would let the candidate lower its own bar: a fork is free
to carry the difficulty of its own history. The stored block is the last block
that the rule already trusted, so its difficulty is fixed.

The header target work is exact. The study's model uses the realized hashrate
over the period, which differs by the block count of that period, about 1%.
The target work needs no history scan, and the model's honest-work denominator
uses the same quantity, so the two stay consistent.

### D4. No recency test

RIB-09 compared the tip's time with the caller's clock. The decay makes that
test redundant. A stale tip advances the window, the weight falls, and the bar
reverts to the bottom law. The comparison then bounds the chain with the
conservative level.

The caller-clock mark stays. It is the only defence against a backward clock,
which would lower the bar.

Alternative considered: keep the test and report "not ready". That report is
the variant outcome that this change deletes, and it can deny a chain that the
bar already accepts.

### D5. Non-mainnet gives a zero bar

Test networks permit minimum-difficulty blocks, so elapsed time does not
measure work. The bar is zero, the evidence passes, and the depth target
decides. One rule serves every network, and the caller has no branch.

Alternative considered: an error on non-mainnet. The caller would then need the
trusted call, which exists for a caller without a clock, not for a network.

### D6. A test-only bar scale replaces the estimate override

The old `Config::estimate_override` replaced the whole bar with a constant.
A units error, a missing factor or a wrong law still passed, because the test
fed the number that the assertion expected.

`Config::bar_scale` multiplies the real bar. Every other term stays real: the
law, the stored header, the window, the decay. A units error shows up as a
factor of about 10^9 and fails the test.

Exact boundaries stay reachable. Let `W` be the chainwork from the block to the
tip, and `B` the bar at scale 1.0, both from the crate-visible `finality::bar`.
A scale of `(W + 0.5) / B` truncates to `W`, which is the equality boundary. A
scale of `(W + 1.5) / B` truncates to `W + 1`, which is one past it. The
truncation absorbs the float error because `B` is far above `W` on a synthetic
chain, so the error term stays below one unit.

The scale is `#[cfg(test)]` and production passes exactly 1.0. A mutant in
its default changes only a test input, and the scenario that does not set the
scale catches it.

### D7. The guards run before the product

The genesis guard returns `U256::MAX` before the margin and before the scale.
A zero window returns zero before both. No distance and no scale can turn a
fail-closed result into a pass.

The fit starts in 2014; before it, the law is a backward extrapolation that can
fall below a small fork's work. A clocked mainnet open therefore refuses a final
block before `HASHRATE_FIT_START`, in the same transaction and before commit.
The final block only moves forward, so an open-time check covers every later
state; production does not re-check the start on every advance. A clockless core
never runs the bar and advances only on explicit trust, so it is exempt.

The conversion still saturates, so an absurd product fails closed.

### D8. The naming sweep

The crate holds two chains, so the Bitcoin reads take a `btc_` prefix:

| before | after |
|---|---|
| `Core::finality_mark()` | `Core::btc_final_block()` |
| `FinalizedMark` | `BtcFinalBlock` |
| `Core::finalized_height()` | `Core::btc_final_height()` |
| `CoreState::finalized` | `CoreState::btc_final` |
| `check_rootstock_ibd_readiness_trusted()` | `trust_best_chain()` |
| `check_rootstock_ibd_readiness(now)` | removed; a submission does it |

`btc/finality.rs` already owns the bar, so it also absorbs the target and clock
helpers. `btc/readiness.rs` goes.

### D9. The advance writes, then trims

The order inside the transaction is: compare, write the block, trim the forks,
commit. A failure at the comparison returns before any write. The caller-clock
mark may still rise, because it is the clock's evidence and not the block's.

### D10. The reference model

The machine predicts the full `CoreState` and `Outcome`, not a hash of them:
the final block, the caller-clock mark, the forks and their rows, the canonical
chain, and the exact `Error`.

The transition is `submit(headers, now)` and `trust()`. `ReadinessPrediction`,
`estimate_enabled` and the `expected` field go. The model computes the bar with
the crate-visible `finality::bar`. That is an API call, not a copied branch, so
the margin rule has one source.

### D11. The node

`sync.rs` reads the final block after the sync, logs its height and its age,
and starts the Rootstock scan with no gate. `node.rs` drops the `NotReady`
skip. `SyncReport::final_block` replaces `readiness`.

## Deviation table

| # | Deviation | Bitcoin Core or rskj | Here | Why |
|---|---|---|---|---|
| D1 | A local final block | Core has no finality; it uses `assumevalid` and checkpoints | a weak-subjectivity block | the Rootstock scan needs a stable prefix |
| D2 | Work evidence from a hashrate model | Core relies on peer diversity | a bottom-law bar with a decayed margin | a partition hides the best chain |
| D3 | The block gates forks | Core reorganises to the most work | `ForkBelowFinalized` | a caller builds on the block |
| D4 | A block move trims dead forks | Core prunes block data on its own schedule | a trim at the first divergence | the branch can never extend |
| D5 | The depth is config | coinbase maturity is a consensus constant | 100 by default | the caller sets the margin; the default matches the spend window |
| D6 | The bar is mainnet-only | not applicable | zero on other networks | minimum-difficulty blocks break the time-to-work link |
| D7 | The margin uses a second law | not applicable | the median law and a 2.6-year decay | one fixed law cannot track a boom or a bust |
| D8 | The advance runs in the submission | Core has no finality | the submit path writes, with a clock | the target depends only on the tip |
| D9 | No recency test | Core keeps its own tip-age rules | none | the decay bounds a stale view |
| D10 | f64 arithmetic | Core uses integer arithmetic | f64 and one conversion | the law is a fitted float, and the rule is local |

## Risks / Trade-offs

- **The margin is in-sample.** The decay constant and the law constants come
  from the same history as the backtest. Mitigation: the study reports every
  decay between one and six years clean, and the margin moves the bar in the
  liveness direction when the network is below the median law. On the sampled
  2016+ checkpoints the bound is a range, 8.94% to 19.8% of the network, never
  a guarantee.
- **A stale block gives a weaker bound.** At five years the bar keeps out
  11.3% of the network, not 19.8%. Mitigation: the whole history stays above
  the 5% line, and the node logs the block's age. The rule does not stop.
- **A forward clock spike raises the caller-clock mark for good.** Mitigation:
  the caller fixes the clock, and `trust_best_chain()` is the escape. The mark
  stays monotone, which is the safety property.
- **A reorg below the block is refused.** Mitigation: the block is local. A
  caller that needs a different chain starts with a different checkpoint set.
- **The block path depends on the submit history.** A bulk submit advances
  once; a slow submit advances in steps. Mitigation: both end at `tip - 100`
  for the same tip, and the node submits in fixed batches.
- **f64 differs across platforms at a boundary.** Mitigation: the rule is
  local, so no fork follows. The mainnet bar sits near 0.37 of the honest
  work, which is far from every boundary.
- **The conversion truncates the bar by up to one unit.** Mitigation: the bar
  is about 10^20 hashes, so one unit is noise.
- **The distance uses target work, not realized work.** The study's model uses
  the realized rate. Mitigation: the difference is the block count of one
  period, about 1%, and the model's own denominator uses the target work.

## Verification plan

**Layer 1, scenario.** One test per requirement, `fin_00_...` to `fin_10_...`.
Boundaries: the tip at depth 99, 100 and 101 above the block; the depth 0 and
50; the received work at the bar and one unit below, and a zero bar; the
window at zero and at one second; a pre-2014 checkpoint refused at open; the
weight at 2.6 years and at 5 years; the
distance above, equal to and below one; the clock present and absent; the
chain time with 10 rows and with 11; the gate at the block, above it, on a
trimmed prefix and on a fork of a fork; the trim with a prefix fork, a fork of
a fork and a fork above the block.

**Layer 2, state machine.** The transition becomes `submit(headers, now)` and
`trust()`. The model predicts the final block, the caller-clock mark, the fork
rows, the canonical chain, `CoreState` and the exact `Error`. The negative
control changes the model's target rule and confirms a failure. The model
reads the bar from `finality::bar` at the configured scale.

**Layer 3, exhaustive search: skipped.** The reachable space has the same
shape as the current one, and Layer 2 explores it with generated sequences. The
new term is a pure function of the stored header and the clock, and Layer 1
pins its boundaries.

**Layer 4, mutation.** The run is diff-scoped, one file at a time:

```text
cargo mutants --in-diff pr.diff -p rsk-core -- --lib
cargo mutants -p rsk-core -f crates/core/src/btc/finality.rs -- --lib
```

Exclusions, each one confirmed by the run before it went into
`.cargo/mutants.toml`:

| Location | Mutant | Reason |
|---|---|---|
| `btc.rs` caller-clock write guard | `>` to `>=` | a write of an equal value stores the same bytes |
| `received_work` underflow guard | `<` to `==` or `<=` | unreachable: the advance runs only above the block |
| `finality::highest_stored_at_or_below` | `-=` to `+=` or `/=` | the mutated walk does not terminate, and a timeout is not a caught mutant; the unit test pins the step |
| `core.rs` `with_bar_scale` | the `debug_assert` operators | a `#[cfg(test)]` seam: no production branch exists to mutate |

The run killed the genesis-guard and zero-window mutants of `bar`, so they need
no exclusion. The stored-height unit test kills the `==` mutant of the walk, so
that one needs no exclusion either. The first run also found two branches with
no test: the margin's defensive guard and the dead `work_to_u256`. The guard
went, and the conversion went, so neither needs an exclusion or a test.

**Layer 5, symbolic.** Kani keeps the genesis proof in `finality.rs` and adds
one proof for the work comparison: a received work at or above the bar passes,
one below fails, for every input. Fuzzing is skipped: the change adds no byte
parser.

## Rollout

1. Land the spec change and archive it. The archive removes the old capability.
2. Land the core change: the module, the calls, the config and the scenarios.
3. Land the node change: the report, the log line, the scan.
4. Land the docs: `README.md`, `docs/core-verification.md`, the mutants config.
5. After the archive, check `openspec/specs/rootstock-ibd-readiness/`. If the
   archive leaves an empty spec, delete the directory in a separate commit.
