# Proposal

## Why

To start a Rootstock sync from a trusted checkpoint, the node reads RSKBLOCK
tags backwards from a Bitcoin block that it trusts is final. A reorg below
that block invalidates the scan. The node needs one answer: is its Bitcoin view
final enough, and from which block may the scan start?

No capability answers that question today. The Core keeps a finality mark, a
stored height that the submit path advances. The mark has no teeth: a fork that
excludes it is accepted, so a reorg can orphan the scan. The advance also
deletes coinbases, so a finality decision changes retention.

## What Changes

- Create the `rootstock-ibd-readiness` capability with two calls. The trusted
  call, `check_rootstock_ibd_readiness_trusted()`, takes no clock. The
  automatic call,
  `check_rootstock_ibd_readiness(now)`, takes a clock. Both return the finality
  mark or advance it.
- The mark becomes a stored block identity: height and hash. The header time
  comes from the stored header. It starts at the highest trusted checkpoint
  at or below the tip and is monotone. The store holds the height and the hash
  together.
- The call is the only writer after open. When the target block is above
  the mark and the checks pass, it advances the mark to the target. When
  the target is at or below the mark, it returns the mark and writes
  nothing.
- Add the fork gate. A submission whose chain does not contain the mark fails
  with `ForkBelowFinalized`. A stored fork that contains the mark still
  extends. Every stored fork is canonical up to its first divergence.
- The mark move trims every fork whose chain does not contain the mark at its
  first divergence from the canonical chain. It keeps the canonical chain's
  headers and coinbases. The separate coinbase prune keeps its own policy.
- The automatic advance needs three conditions:
  1. Partition confidence. The cumulative work from the mark to the tip is at
     least the cumulative work the model expects for the elapsed time.
  2. A recent tip, within the freshness window of the caller's clock.
  3. The target block at the confirmation depth, default 100.
- When no work is expected, the depth alone decides. The target is the
  confirmation depth below the latest block at or before the effective clock.
- The trusted call skips those three conditions. It is the caller's assertion
  that it is not partitioned and trusts the stored view.
- When the target is at or below the mark, the mark is already final. The
  call returns it without a clock or evidence.
- The estimate is a config input, enabled by default. A config switch
  disables it. A hashrate boom can make the estimate too low to be evidence;
  a hashrate bust can make it too high to pass.
- The clock is an input. The Core has no clock. The automatic call takes it;
  the trusted call does not. The estimate uses the greatest of the caller's
  clock, the stored high-water mark and the chain time at the tip. A clock at
  or before the mark's time gives zero expected work; the depth target decides.
- **BREAKING**: the submit path no longer advances the mark, and a mark move
  no longer deletes coinbases. The readiness call does the advance.
- **BREAKING**: `Config::partition_safety` and
  `Config::without_partition_safety` go.
- **BREAKING**: `finality_status`, the automatic advance and
  `SubmitBitcoinOutcome::finalized` and `SubmitBitcoinOutcome::finality` go.
  The readiness call replaces them.
- **BREAKING**: `CoreState::finalized` becomes the block identity. The
  `Action` and `Outcome` enums gain the two readiness actions.
- Non-mainnet networks have no automatic evidence. They need the trusted call.
- The node calls the automatic call on mainnet and the trusted call on
  non-mainnet. It starts the RSK scan only when the call is ready.
- Out of scope: the RSKBLOCK scan, Binohash, watchtowers, a per-call work
  anchor, a SAFE level and coinbase pruning changes.

## Capabilities

### New Capabilities

- `rootstock-ibd-readiness`: the readiness call and its mark advance, the
  finality mark, the fork gate, the three conditions, the work estimate and
  the estimate switch.

### Modified Capabilities

- `bitcoin-header-chain`: BTC-03 admits the finality gate. A submission above
  the checkpoint floor can be refused when its chain does not contain the
  mark.

## Impact

- `crates/core/src/btc/readiness.rs` (new): the result types and the condition
  checks.
- `crates/core/src/btc.rs`: the readiness call, the mark advance, the fork gate
  and the mark readers. The automatic advance and the coinbase delete go.
- `crates/core/src/btc/finality.rs`: the estimate keeps its law and loses the
  100-block floor. `FinalityStatus` goes.
- `crates/core/src/store/btc.rs`: the mark hash key and the mark reads.
- `crates/core/src/core.rs`: the estimate switch, the freshness window, the
  confirmation depth, the mark in `CoreState`, the actions and the outcome;
  `partition_safety` goes.
- `crates/core/src/lib.rs`: the readiness types replace `FinalityStatus`.
- `crates/core/src/error.rs`: `ForkBelowFinalized` gains its use. No new error
  variant is needed; the call returns the readiness reason.
- `crates/core/specs/rootstock_ibd_readiness.rs` (new): the scenarios.
- `crates/core/specs/bitcoin_header_chain.rs`: the mark, clock and gate
  transitions.
- `crates/core/specs/bitcoin_headers.rs`: remove the legacy finality machine.
- `crates/core/specs/support.rs`: the mainnet fixture, the clock and the
  estimate override.
- `crates/rsk/src/sync.rs`, `node.rs`: use the returned mark, drop the
  finality log, and gate the RSK scan.
- `docs/core-verification.md`, `README.md`, `.cargo/mutants.toml`: the new
  capability, the test switch and the removed log helpers.
