# Proposal

## Why

The Bitcoin finality rule uses only the bottom hashrate law. That rule has two
failure modes.

- A hashrate boom makes the bar too low to be evidence. At the weakest sampled
  anchor the work shows that a 7.9% fork clears the base bar.
- A hashrate bust makes the bar too high to pass. The honest chain then waits
  for work that the model does not expect.

The config switch `Estimate::Disabled` escapes both modes. It also removes the
only automatic evidence. The operator must then choose between a rule that can
deny and a rule that checks nothing.

The upstream study adds a margin to the bar. The margin is the distance from
the actual hashrate to the median hashrate law at the Bitcoin final block. A
weight scales that distance, and the weight falls with the age of the block.
The backtest reports no 5% false positive and keeps the cumulative liveness
test under the honest limit for anchor ages from two weeks to five years. The
margin covers both failure modes. The switch, the
recency test and the readiness outcome therefore have no work left.

See [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd).

## What Changes

- Scale the bar with the margin: `bar(T) = d^omega(T) * h_hat(T)`, where `d`
  is the actual-to-median distance at the final block, `h_hat(T)` the
  cumulative bottom-law work, and `omega(T) = exp(-(T / 2.6 y)^2)`. Add the
  median hashrate-law constants and the bottom divisor.
- Advance the Bitcoin final block inside a header submission. A submission
  that carries a clock advances the block to `tip - depth` when the chainwork
  from the stored block to the new tip meets the bar. A submission with no
  clock does not advance it. No automatic call is public.
- Rename the capability to `bitcoin-finality`. The project has two chains, so
  the Bitcoin reads take a `btc_` prefix.
- Keep one clockless call, `trust_best_chain()`. Its body is the current
  trusted call.
- Replace the test-only estimate override with a test-only bar scale.
  Production uses exactly 1.0.
- Delete the recency test and the zero-estimate target. A bar of zero means
  that the depth alone decides. The decayed margin is the staleness policy.
- **BREAKING**: delete `check_rootstock_ibd_readiness()`,
  `check_rootstock_ibd_readiness_trusted()`, `Readiness`, `Reason`,
  `Estimate`, `Config::estimate`, `Config::with_estimate`,
  `Config::freshness`, `Config::with_freshness`,
  `Action::CheckRootstockIbdReadiness`,
  `Action::CheckRootstockIbdReadinessTrusted` and
  `Outcome::ReadinessChecked`.
- **BREAKING**: `Core::finality_mark()` becomes `Core::btc_final_block()`,
  `FinalizedMark` becomes `BtcFinalBlock`, `CoreState::finalized` becomes
  `CoreState::btc_final`, and `Core::finalized_height()` becomes
  `Core::btc_final_height()`.
- **BREAKING**: `SyncReport::readiness` becomes `SyncReport::final_block`. The
  node starts the Rootstock scan from the final block and skips nothing.

## Capabilities

### New Capabilities

- `bitcoin-finality`: the Bitcoin final block, the fork gate, the confirmation
  depth, the decayed margin bar, the automatic advance on a submission and the
  clockless trusted advance.

### Modified Capabilities

- `bitcoin-header-chain`: BTC-03 names the capability that owns the finality
  gate.
- `rootstock-ibd-readiness`: removed. Its requirements move to
  `bitcoin-finality` with the naming and rule changes above.

## Impact

- `crates/core/src/btc.rs`: the submission advance and the trusted call.
- `crates/core/src/btc/finality.rs`: the median law, the margin and the bar.
- `crates/core/src/btc/readiness.rs`: removed. The target and clock helpers
  move to `finality.rs`.
- `crates/core/src/core.rs`: the config, the action and the outcome.
- `crates/core/specs/rootstock_ibd_readiness.rs` becomes `bitcoin_finality.rs`.
  `support.rs` and `rootstock_checkpoints.rs` follow the new names.
- `crates/rsk/src/sync.rs`, `crates/rsk/src/node.rs`: the Rootstock scan
  starts from the final block and no longer waits.
- `README.md`, `docs/core-verification.md`, `.cargo/mutants.toml`.
- No consensus change. The bar is a local rule. Two nodes agree when they
  share the trusted checkpoint set.
