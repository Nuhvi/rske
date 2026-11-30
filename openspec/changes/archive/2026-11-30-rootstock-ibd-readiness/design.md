# Design

## Context

The Rootstock IBD reads RSKBLOCK tags backwards from a Bitcoin block and stops
at the first Rootstock checkpoint that the merge-mining endorsements support
(`crates/rsk/src/coinbase.rs`, `crates/rsk/src/ibd.rs`). The scan is only as
sound as its start block. A reorg below that block orphans the tags.

The Core keeps a finality mark, a stored height that the submit path advances.
It moves when the work above it clears `max(100 * w0, estimate)`, and it
deletes the coinbases below the new finalized checkpoint. No submission path
enforces the mark: `ForkBelowFinalized` exists, but no code uses it. There is
no call that answers the readiness question.

Constraints: the Core has no clock, network or I/O. All state changes go
through `Core::apply`. `Core::state()` returns the full state. Requirement IDs
are append-only.

## Goals / Non-Goals

**Goals:**

- One call that answers the readiness question and advances the mark.
- A stored finality mark with teeth: a fork that excludes it is refused.
- A mark move that trims forks that exclude the mark.
- Three explicit conditions: partition confidence, a recent tip, the
  confirmation depth.
- Two forms of partition evidence: a caller check or a work estimate.
- A config switch for the estimate.
- No clock inside the Core.

**Non-Goals:**

- The RSKBLOCK scan itself.
- Binohash, watchtowers and a certificate type.
- Coinbase pruning changes. The separate prune keeps its own action.
- A SAFE confirmation level.
- A per-call work anchor.

## Decisions

### D1. Two calls: trusted and automatic

`Core::check_rootstock_ibd_readiness_trusted()` takes no clock. The caller
asserts that it is not partitioned and that it trusts the stored view. The call
skips recency and the estimate, and advances the mark to the target when the
target is above it.

`Core::check_rootstock_ibd_readiness(now: u64)` takes a clock. It tests recency
and the work estimate, and advances the mark when they pass.

Both calls are the only writers of the mark after open. The test and the write
are one transaction. The caller must not build on a block that is not final. A
read-only query plus a separate commit left a gap: the caller could commit a
block the checks did not name, or a reorg could move the tip between the two
calls. The write closes the gap.

On a ready path a call is idempotent. When the target block is at or below
the mark, the mark is already final, so the call returns it and writes nothing.
A retry after a crash is safe.

Why two calls: a caller with no clock cannot test recency or the estimate. If
the caller already trusts the stored view, it does not need a time source. If
it is worried about a partition, it needs the time, and the automatic call
tests it.

Alternative: one call with `now: Option<u64>` and a flag. Rejected. The trusted
case then passes `None` to a parameter it does not use, and the reason split
leaks into the result.

### D2. The result

```text
TrustedBlock { height, hash, time }

Readiness::Ready(TrustedBlock { height, hash, time })
Readiness::NotReady(Reason)

Reason = StaleTip
       | WorkShort { received: Work, expected: U256 }
       | PartitionUnchecked
```

The trusted call returns `TrustedBlock`. The automatic call returns
`Readiness`.

The automatic call checks the target. When it is at or below the mark, it
returns the mark and writes nothing; no evidence is needed. Otherwise it tests
recency and the work estimate. The first failure sets the reason. The trusted
call skips those tests.

Every open with a checkpoint creates a best fork, and the checkpoint set
contains genesis (BTC-00). A store with no best fork is an internal error, not
a readiness reason. Equal work keeps the best fork (BTC-09), so a genesis or
checkpoint tip is a tip.

`WorkShort` carries the received and expected values. `PartitionUnchecked`
means the network or the config has no automatic estimate.

### D3. The mark is the anchor

The mark is a stored block identity: height and hash. The header time comes
from the stored header at that height. It is the greater of the stored mark
and the highest trusted checkpoint at or below the tip, including a higher
set at reopen. The store always holds the height and the hash together, so the
open reads the pair and never derives a missing value. The work
evidence compares two cumulative values. The received work is the chainwork
from the mark to the best tip. The expected work is the model's cumulative
work from the mark's time to the clock:

```text
received = chainwork(tip) - chainwork(mark)
expected = model_work(mark.time, now)
```

The evidence passes when `received >= expected`. The interval is the whole
time since the latest final mark, not one block or one difficulty period.

The mark moves, so the next call measures from the block the node just
trusted. The call re-anchors the window and makes the next expected work value
cheap.

Alternative: a fork id plus a height. Rejected. The fork id is a storage
handle. The open prunes forks, and a reorg above the mark changes the best
fork while the block stays the same. The hash names the block across both.
The header time is read from the stored header.

Alternative: the anchor is the highest trusted checkpoint on every call.
Rejected. It ignores the blocks the node already finalized, and the window
grows without bound.

Alternative: the anchor is genesis. Rejected. The price law is undefined at
the chain's birth, so a genesis mark fails closed and never passes.

### D4. The estimate

```text
price(days)   = 10^(-17.432 + 5.834 * log10(days))            USD/BTC
difficulty    = 54_621_616_002 * (price / 455.910_174)^(1/0.673_473)
hashrate      = difficulty * 2^32 / 600                       hashes/s
work(t0, now) = hashrate(t0) * a0 / (p + 1) * ((1 + T/a0)^(p + 1) - 1)
```

`p = 5.834 / 0.673_473 = 8.6626`. `a0` is the chain's age at the mark, in
seconds, from the network genesis time. `T` is the window, in seconds:
`now - t0`. The result is the expected cumulative work over that window.

The four steps:

1. Price at the mark, from the chain's age in days.
2. Price to difficulty, with the frozen dbtc relation.
3. Difficulty to a hashrate. One block needs `difficulty * 2^32` hashes on
   average, and the target spacing is 600 seconds.
4. Sum the hashrate over the window. The power law makes the hashrate grow
   with the chain's age, so the sum is closed-form.

The law is the **bottom** variant. It sits below the realised hashrate for
2015 and later, so the honest chain clears the threshold. The expected work
is a cost, not a proof. With `Phi = expected / honest_work`, a fork with
network share `s` passes when `s >= Phi / (1 + Phi)`. The paper's 2016+
sample gives `Phi = 0.0546` at its minimum, so the line is a 5.2% share. The
2026 mark gives `Phi ~= 0.62`, so the line is about 38%.

The threshold is the expected work alone. The depth is condition 3. The
[partition-safe IBD paper](https://github.com/Nuhvi/partition-safe-ibd) folds
the 100-block floor into the threshold; here the depth is the separate
minimum, and the expected work keeps the price-law meaning.

Edges: a mark at genesis fails closed at `U256::MAX`, before the zero-window
test. `now <= mark.time` gives zero expected work. A zero estimate does not
fail. The call uses the target from the latest best-chain block at or before
the effective clock (RIB-12). A very large window saturates at `U256::MAX`. Non-mainnet does not
use the estimate: minimum-difficulty blocks break the link between time and
work.

The work boundary tests use a `#[cfg(test)]` estimate override. A test names
the exact expected work, so the equal and one-unit-below cases are reachable
with production difficulty checks. The override is a test seam, not a
production switch. `docs/core-verification.md` lists it as a permitted test
switch.

### D5. The switch and the two failure modes

The estimate is enabled by default. With it disabled, the automatic evidence
never passes, so the caller uses the trusted call.

- A **boom**: the hashrate grows faster than the model. `Phi` falls, and the
  share line `Phi / (1 + Phi)` falls with it. A miner with a small share can
  produce the expected work and make a partitioned node accept a fake fork.
  This is unlikely, and the switch is the answer.
- A **bust**: the hashrate grows slower than the model, or falls. `Phi` rises,
  and the honest chain stalls when `Phi > 1`. The automatic path fails and the
  caller uses the trusted call. No switch is needed.

The switch disables only the automatic evidence. The clock, recency and depth
still apply.

Alternative: a tolerance multiplier on the estimate. Rejected. It adds a
second knob, and the bottom law already sets the margin.

### D6. The freshness window

An advance needs a recent tip: `|tip_time - now| <= freshness`, where
`tip_time` is the tip header's own time. The default is one hour, which is 6
blocks. The check is absolute. A tip far in the future is a clock or timestamp
fault, not a fresh view. The median-time-past is the separate `chain_time` that
D11 uses.

The recency check uses the caller's clock, not the effective clock. The
estimate uses the effective clock (D11). This keeps a caller clock fault
visible: a tip far ahead of the caller is a fault, not a fresh view.

A false negative is cheap. The caller waits for the next block, raises the
window or checks the clock. The alternative, a relative window, hides a tip
that is far ahead.

### D7. The target block

The target block is the highest stored best-chain block at or below
`tip_height - depth`, saturated at the first stored height. The call advances
only when the target is above the mark and the conditions pass. When the
standard target is at or below the mark, the mark is already final: the call
returns the mark and writes nothing. That case needs no clock and no evidence;
it only reports the promise.

When the expected work is zero, the target is the highest stored best-chain
block at or below the clock-anchored block minus the depth (RIB-12). The
clock-anchored block is the latest best-chain block at or before the effective
clock. The zero estimate is not a failure. The depth is the only evidence in
that case, so the target is never higher than the standard target. The recency
condition still applies.

The depth is the rule for new finality, not a re-check of an existing mark. A
shorter reorg above the mark can leave fewer than `depth` blocks above it. The
gate keeps the mark canonical, so it stays final.

The depth defaults to `COINBASE_MATURITY`, which is 100. The block's coinbase
is spendable when the chain reaches that block plus 100. A reorg below the
target would also reorg a spendable coinbase, so the depth matches the
coinbase rule. The depth is a config input. Zero names the tip. A value below
100 weakens the coinbase protection.

### D8. The fork gate

A submission stores a header only on a chain that contains the mark. The chain
a header extends is the parent fork's chain. It contains the mark when its
block at the mark's height, found by walking parent forks, is the mark block.

| Case | Result |
|---|---|
| A chain whose block at the mark's height is not the mark | `ForkBelowFinalized` |
| A new fork above the mark, with the mark on its parent chain | allowed |
| A stored fork whose chain contains the mark | allowed |
| A trimmed prefix fork extended below the mark | `ForkBelowFinalized` |
| A fork at or below the checkpoint floor | `ForkBelowCheckpoint`, checked first |

The gate is one test, not two: a new fork and an extension both extend a parent
chain. A fork whose divergence is at or below the mark stops below the mark,
so the gate refuses an extension. A fork that diverges above the mark contains
the mark, keeps its rows, and its extension is allowed. A store that violates
this is an internal error, not a user path.

Why the gate: a caller may scan from the mark. A reorg below it orphans the
scan, and the node would pay for the scan twice. The gate refuses the reorg at
the header, before the work.

Each refusal changes nothing: no header, no fork, no mark move. The caller
halts and reacts. The Core does not re-anchor, retry or roll back.

Alternative: no gate; detect the reorg later. Rejected. It wastes the scan and
gives the mark no teeth.

### D9. The advance is one transaction

The calls test the conditions and write the mark in one `Core::apply`
transaction. The automatic call tests recency and partition; the trusted call
skips them. When a condition fails, the call does not change the mark, a
header row or a coinbase row, and it returns the reason. The automatic call
may raise the high-water mark (D11). When the standard target is at or below
the mark, the call writes nothing and returns the mark.

No separate commit exists. The call cannot store a block the checks did not
name, and a reorg between the test and the write cannot slip in. The call is
the decision.

Alternative: a commit that takes `(height, hash)`. Rejected. It trusts the
caller to repeat the readiness decision, and it can store a block the checks
did not name.

### D10. The mark move trims dead forks at their divergence

The canonical chain is the chain that contains the new mark. For every stored
fork whose chain does not contain the mark, the mark move finds the first
height where the fork's own row differs from the canonical block at that
height. It deletes the rows from that height to the fork tip, and removes the
fork when no row is left. A fork whose chain contains the mark keeps every row,
so a branch above the mark stays extendable. The move does not delete the
canonical chain's headers or coinbases. The separate `prune_coinbases` action
keeps its own policy and reads the mark as the retention floor.

Why: the rows above the divergence of a fork that excludes the mark can never
be extended, because the gate refuses such a chain. The rows below it are the
canonical history the caller may read, so they stay. A fork that contains the
mark keeps its branch above the mark, so a reorg above the mark stays possible.

Alternative: delete every fork that does not contain the mark. Rejected. It
deletes the spine and the shared prefixes, which are the canonical chain's own
rows.

### D11. The clock is an input

The Core has no clock. The automatic call takes `now: u64`. The trusted call
takes none.

The automatic call's estimate uses the greatest of the caller's clock, the
stored high-water mark and the chain time at the best tip. The chain time is
the median of the last 11 header times, or the tip header's time when fewer
rows are stored. The call stores the high-water mark on every call that tests
recency or the estimate, even when a condition fails. A standard-target return
writes no clock value. A clock at or before the mark's time gives zero expected
work; the depth target decides (D4, RIB-12).
The trusted call writes no clock value and skips recency and the estimate, so
it needs no time source.

Returning an existing mark needs no clock at all. The target at or below the
mark is already final, so either call reports it without a time source.

The chain time at the tip is not a clock. It is a header timestamp, so a
pre-mined chain can carry any time it wants. It is a floor for the estimate,
not a substitute for the caller's clock.

### D12. The caller's workflow

1. In a clockless environment, call `check_rootstock_ibd_readiness_trusted`.
2. With a clock, call `check_rootstock_ibd_readiness(now)`.
3. On ready, the mark is final. The caller may scan RSKBLOCK tags backwards
   from it.
4. On `PartitionUnchecked` or `WorkShort`, use the trusted call.
5. On `StaleTip`, sync or raise the window, then call again.

The node follows this workflow. `Node::sync` uses the automatic call on
mainnet with `unix_now()`. It uses the trusted call on non-mainnet, where no
automatic evidence exists. On `Ready` it starts the RSK scan. On `NotReady` it
logs the reason and does not start the scan. There is no silent mainnet
fallback to the trusted call.

The call is idempotent, so a retry is safe. The trusted call is the caller's
assertion; the Core cannot verify it.

### D13. The trusted call

The Core cannot verify the assertion. It is the caller's claim. The sound
evidence behind it, strongest first:

1. A recent trusted checkpoint. A signed `(height, hash)` from a release. This
   is the `assumevalid` model.
2. A watchtower quorum. k-of-n independent services sign `(height, hash)`.
   Trust: one signer is honest. This suits BitVM.
3. An on-chain proof. [Binohash](https://robinlinus.com/papers/binohash.pdf)
   commits to a block hash in a transaction; a covenant or a BitVM challenge
   verifies it.
4. Trusted peers. The node holds connections to peers it trusts and they are
   at the same tip.
5. A Bitcoin Core style peer table with eclipse countermeasures. This raises
   the cost of an eclipse. Peer evidence alone is not sound.

A caller without one of these makes a judgement, not a proof. The call's
documentation names items 1 to 3 as the sound ones.

## Deviation table

| # | Deviation | Bitcoin Core or rskj | Here | Why |
|---|---|---|---|---|
| D1 | The mark is local | Core has no finality mark; it has `assumevalid` and checkpoints | a local weak-subjectivity mark | the node needs a stable prefix for the scan |
| D2 | Partition evidence uses a work estimate | Core relies on peer diversity | bottom price-law work | a partition hides the best chain |
| D3 | The mark gates forks | Core reorgs to the most work | `ForkBelowFinalized` | a caller scans from the mark |
| D4 | The mark move trims forks that exclude the mark | Core prunes block data on its own schedule | a dead branch is trimmed at its divergence | it can never be extended |
| D5 | The depth is configurable | coinbase maturity is a consensus constant | default 100, config | the caller sets the margin |
| D6 | The estimate is mainnet-only | not applicable | testnet and regtest need the check | minimum-difficulty blocks break the time-work link |
| D7 | The estimate has a switch | not applicable | config off | a boom weakens the estimate |
| D8 | Readiness and the mark move are one call | Core has no finality | the call writes, not the submit path | the caller starts from a final block |
| D9 | A zero estimate falls back to the depth | Core has no equivalent | the depth below the clock-anchored block | no work elapsed means no work evidence |

## Risks / Trade-offs

- A reorg below the mark is refused, so the node cannot follow a chain that
  excludes it. Mitigation: the mark is local, and a caller that needs a
  different chain starts with a different checkpoint set.
- A boom weakens the estimate. Mitigation: disable it, use the trusted call,
  raise the depth.
- A bust stalls the automatic path. Mitigation: the caller uses the trusted
  call.
- The mark is weak subjectivity. Mitigation: the caller's evidence, and the
  documentation names the sound sources.
- The canonical coinbase table grows. Mitigation: the node calls
  `prune_coinbases` after the call.
- A caller makes the assertion when it is wrong. Mitigation: the
  documentation names the sound sources, and the Core cannot verify it.
- A clockless node cannot advance the mark. Mitigation: it gets a time source.
- The call writes, so a poll can move the mark. Mitigation: the call is
  idempotent and the mark only moves up, to a block at the depth.
- A zero estimate makes the depth the only evidence. Mitigation: the recency
  test still applies, and the estimate carries the evidence when it is positive.
- A bad forward clock raises the high-water mark on a failed call, so it can
  stall the automatic path. Mitigation: the caller fixes the clock; the
  trusted call is the escape; the high-water mark is monotone.

## Verification plan

**Layer 1, scenario.** One test per requirement, `rib_01_...` to `rib_12_...`.
Boundaries: the tip at depth 99, 100 and 101 above the mark; the depth 0 and
50; the work at the expected work and one unit below, and at zero; freshness at
one hour and one hour plus one second, in both directions; the estimate at
zero and saturation; testnet with and without the check and inside the depth;
the clock present and absent; the estimate on and off; the gate at the mark,
above it, on a trimmed prefix and on a fork of a fork; the clock-anchored
zero-estimate target; the production estimate without the override; the trim
with a prefix fork, a fork of a fork and a fork above the mark.

The fixture clock is the tip header's time plus a small delta, so the recency
window has its production scale. The work boundaries set the expected value
with the test-only estimate override. The production estimate runs once without
it and must return `WorkShort`. The fixture keeps the production difficulty
checks.

**Layer 2, state machine.** Used. Extend the header-chain machine with the
mark, the high-water mark, the readiness call and the gate. The model predicts
the mark, the best fork, every stored header row, the canonical chain, the
`SubmitBitcoinOutcome` fields, the `CoreState` fields, the readiness and the
exact `Error` variant.

**Layer 3, exhaustive search.** Skipped. The rule is a small function of the
tip, the mark, the clock and the check. The state machine covers the
transitions, and the scenarios cover the constants.

**Layer 4, mutation.** Scope the audit to the change. Generate `pr.diff` from
`git diff origin/master` plus the new files, then run `cargo mutants --in-diff
pr.diff -p rsk-core -- --lib`. Triage every survivor with the rule in
`docs/core-verification.md`. Do not mutate a whole file: the change is the
scope, and a whole-file run repeats unchanged code.

Excluded targets:

| Location | Target | Reason |
|---|---|---|
| `crates/rsk/src/sync.rs` | `fmt_age`, `partition_note`, log strings | display text only; no caller reads it as a decision |
| `crates/core/src/core.rs` | `Config::with_estimate_override` | a `#[cfg(test)]` seam; no production branch |
| `crates/core/src/btc.rs` | the checkpoint filter in `initialize_with_checkpoints` | a checkpoint at the stored mark's height is the same validated block; rewriting the pair is a no-op |
| `crates/core/src/btc.rs` | the high-water mark comparison in the automatic call | writing an equal high-water mark stores the same value |
| `crates/core/src/btc.rs` | the underflow guard in `received_work` | unreachable: the call advances only above the mark |
| `crates/core/src/btc/readiness.rs` | the terminal guards in `clock_anchored_block` and `highest_stored_at_or_below` | unreachable: the first stored row always satisfies the predicate |

**Layer 5, symbolic.** Kani proofs for the depth subtraction, the
clock-anchored zero-estimate target, the mark height comparison and the
estimate's genesis guard. The arithmetic saturates at zero or at `U256::MAX`,
so it is total. The estimate's `f64` body is covered by the closed-form test,
not by CBMC.

**Fuzzing.** Skipped. The change adds no byte parser. The existing
`checkpoints_text` target still covers the spine text.

## Rollout

There are no existing stores. The change adds one meta key, and the mark
readers change shape. The change needs no migration code and no compatibility
branch. A development store from an earlier build is deleted before the first
run.

## Open Questions

None.
