# bitcoin-finality Specification

## Purpose

The Core decides which Bitcoin block it treats as final: the final block it will not
reorg. The fork gate refuses a chain that excludes that block. A caller builds
on the final block: the Rootstock scan starts from it, and the finalized period
boundaries come from it.

The rule needs one work comparison against a fitted-hashrate bar, one margin on
that bar, and one confirmation depth. The Core has no clock. A caller supplies one
with a header submission. A caller that has no clock uses `trust_best_chain()`.

## Requirements

### Requirement: [FIN-00] The final block
The Core SHALL expose `btc_final_block()`. The read SHALL name the
block: its height, its hash and its header's time. The height SHALL be
monotone. After open, a submission that carries a clock and
`trust_best_chain()` SHALL be the only writers. A move SHALL NOT delete a
canonical header or a coinbase.

#### Scenario: Read
- **WHEN** the Core returns the final block
- **THEN** the result holds the height, the hash and the header time

#### Scenario: Empty state
- **WHEN** the Core opens with no chain and a trusted checkpoint set
- **THEN** the final block is the highest checkpoint
- **AND** the final block at that height is present

#### Scenario: Reopen
- **WHEN** the Core reopens with the same trusted checkpoint set
- **THEN** the final block is the same block

#### Scenario: Lower target
- **WHEN** an advance would name a block at or below the final block
- **THEN** the final block does not move

#### Scenario: Canonical headers stay
- **WHEN** the final block moves
- **THEN** every canonical header stays
- **AND** every canonical coinbase stays

#### Scenario: The final block is present
- **WHEN** the final block moves
- **THEN** its block is at its height on the best fork

#### Scenario: Block time
- **WHEN** the Core returns the final block
- **THEN** the time is the header's time

### Requirement: [FIN-01] Open
On open, the Core SHALL reconcile the configured checkpoints with the store. A
stored checkpoint SHALL be held or adopted when it agrees with the final block.
A missing one SHALL be skipped; a stored checkpoint below a missing one SHALL
fail with `CheckpointHole`. A checkpoint above the final block SHALL select its
chain, whose highest held checkpoint is final. A contradictory checkpoint SHALL
fail. A clocked mainnet open SHALL refuse a pre-2014 final block with
`FinalBlockBeforeHashrateFit`.

#### Scenario: Checkpoint below the final block
- **WHEN** the open adopts a checkpoint on the best chain at or below the final
  block
- **THEN** the checkpoint is added
- **AND** the final block does not move

#### Scenario: Checkpoint above the final block on the best chain
- **WHEN** the open adopts a checkpoint on the best chain above the final block
- **THEN** the checkpoint is added
- **AND** the final block becomes the checkpoint

#### Scenario: Checkpoint above the final block on another chain
- **WHEN** the open adopts a checkpoint above the final block on another stored
  chain that forked after the final block
- **THEN** the checkpoint is added
- **AND** the best chain switches to that chain
- **AND** the final block becomes the checkpoint

#### Scenario: Missing checkpoint below a stored checkpoint
- **WHEN** the open would add a checkpoint while an earlier configured checkpoint
  at a difficulty-period boundary has no stored header
- **THEN** the open fails with `CheckpointHole` and changes nothing

#### Scenario: Checkpoint contradicts the final block
- **WHEN** a checkpoint at or below the final block is not on the final block's
  chain, or a checkpoint above it is on a stored chain that does not contain
  the final block
- **THEN** the open fails with `CheckpointContradictsFinal` and changes nothing

#### Scenario: Pre-2014 checkpoint
- **WHEN** a clocked mainnet open would set the final block before 2014
- **THEN** the open fails with `FinalBlockBeforeHashrateFit` and changes nothing

#### Scenario: Clockless pre-2014 checkpoint
- **WHEN** a clockless mainnet open sets a final block before 2014
- **THEN** the open succeeds
- **AND** the final block advances only on `trust_best_chain()`

### Requirement: [FIN-02] Fork gate
A submission SHALL refuse a header whose chain does not contain the final
block with `ForkBelowFinalized`, after the latest checkpoint test. A chain
contains the final block when its block at the final block's height, found by a parent
walk, is the final block. The best chain SHALL contain the final block after
every accepted submission. A new fork at or below the latest checkpoint SHALL
fail with `ForkBelowCheckpoint` first.

#### Scenario: New fork at the final block
- **WHEN** a submission starts a new fork at the final block's height
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the state is unchanged

#### Scenario: New fork below the final block
- **WHEN** a submission starts a new fork below the final block's height, above the
  latest checkpoint
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the state is unchanged

#### Scenario: New fork one above the final block
- **WHEN** a submission starts a new fork at the final block's height plus one, with
  the final block on its parent chain
- **THEN** the submission accepts the fork
- **AND** the core holds it

#### Scenario: Canonical chain extends
- **WHEN** a submission extends the canonical chain, whose first height is below
  the final block
- **THEN** the submission accepts the header
- **AND** the core holds it

#### Scenario: Fork contains the final block
- **WHEN** a fork's chain contains the final block and a submission extends it
- **THEN** the submission accepts the header
- **AND** the best chain still contains the final block

#### Scenario: Fork below the final block
- **WHEN** a fork's tip is below the final block and a submission extends it
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the state is unchanged

#### Scenario: Fork of a fork above the final block
- **WHEN** a fork's chain contains the final block and a submission extends a
  fork of that fork above the final block
- **THEN** the submission accepts the header

#### Scenario: Latest checkpoint precedence
- **WHEN** a submission starts a new fork at or below the latest checkpoint
- **THEN** the submission fails with `ForkBelowCheckpoint`
- **AND** not with `ForkBelowFinalized`

### Requirement: [FIN-03] Confirmation depth
**Source**: Bitcoin Core v29.0 [`COINBASE_MATURITY`](https://github.com/bitcoin/bitcoin/blob/v29.0/src/consensus/consensus.h);
a coinbase is spendable 100 blocks after its block.
The target SHALL be the highest best-chain block at or below the tip
height minus the confirmation depth. The depth SHALL default to
`COINBASE_MATURITY`, which is 100, and SHALL be a config input. A depth of 0
SHALL name the tip. The target SHALL saturate at the first best-chain height. An
advance SHALL occur only when the target is above the final block.

#### Scenario: At the depth
- **WHEN** the depth is 100 and the tip is 101 blocks above the final block
- **THEN** the target is the final block at the tip height minus 100

#### Scenario: Depth zero
- **WHEN** the depth is 0
- **THEN** the target is the tip

#### Scenario: Depth below the coinbase maturity
- **WHEN** the depth is 50 and the tip is 100 blocks above the final block
- **THEN** the target is the final block at the tip height minus 50

#### Scenario: Target at the final block
- **WHEN** the depth is 100 and the tip is 100 blocks above the final block
- **THEN** the target is the final block
- **AND** the final block does not move

#### Scenario: Target below the final block
- **WHEN** the depth is 100 and the tip is 99 blocks above the final block
- **THEN** the target is below the final block
- **AND** the final block does not move

#### Scenario: Saturation
- **WHEN** the depth is above the tip height
- **THEN** the target is the first best-chain block
- **AND** the final block does not move

### Requirement: [FIN-04] Trust best chain
The Core SHALL expose `trust_best_chain()`. The call SHALL take no clock. The
call IS the caller's assertion that it is not partitioned and that it trusts
the current view. The call SHALL skip the bar. It SHALL return the final block,
and SHALL advance it to the target when the target is above it.

#### Scenario: Advance
- **WHEN** the depth is 100 and the tip is 200 blocks above the final block
- **THEN** the call advances to the final block at height `tip - 100`
- **AND** the call returns that block

#### Scenario: Target at or below the final block
- **WHEN** the depth is 100 and the tip is 90 blocks above the final block
- **THEN** the call returns the final block
- **AND** the final block does not move

#### Scenario: No clock
- **WHEN** the caller has no clock
- **THEN** the call still returns or advances the final block

#### Scenario: Testnet
- **WHEN** the network is testnet
- **THEN** the call advances the final block

### Requirement: [FIN-05] The advance and the prune
An advance SHALL write the final block atomically. The advance SHALL NOT
change the final block when the target is at or below it or the bar fails. A
successful advance SHALL prune every fork that excludes the block: keep rows
before the first divergence from the canonical chain, remove rows from the
divergence to the tip, and remove a fork with no row left. A fork that contains
the block SHALL keep every row. No fork SHALL reach the block's height without
containing it.

#### Scenario: Advance
- **WHEN** the target is above the final block and the bar passes
- **THEN** the final block is the target

#### Scenario: Failure keeps the final block and the headers
- **WHEN** the bar fails
- **THEN** the final block is unchanged
- **AND** every header the submission added stays
- **AND** every canonical coinbase is unchanged

#### Scenario: Idempotent
- **WHEN** an advance runs and a second advance runs at the same tip with the
  same clock
- **THEN** the second advance does not move the final block

#### Scenario: Forks pruned at the divergence
- **WHEN** the advance moves the block past a fork whose chain excludes it
- **THEN** the fork keeps its rows before its first divergence from the
  canonical chain
- **AND** every row from the divergence to the fork tip is gone
- **AND** a fork that diverged at its first row is gone

#### Scenario: Fork above the block stays
- **WHEN** a stored fork's chain contains the block and diverges above it
- **THEN** every one of its rows stays

#### Scenario: Canonical prefix stays
- **WHEN** a non-best fork's rows are all canonical and its tip is below the
  block
- **THEN** the fork and its rows stay
- **AND** the best chain still resolves through it

#### Scenario: Invariant after the advance
- **WHEN** an advance, a trusted advance, or an open finishes
- **THEN** no stored fork reaches the final block's height without containing
  the final block
- **AND** the canonical headers and coinbase rows are unchanged

### Requirement: [FIN-06] Work evidence
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd)
The received work SHALL be the cumulative work at the best tip minus the
cumulative work at the final block. The final block's own work is excluded. The
bar SHALL be the estimate scaled by the margin. The comparison SHALL be in
work, not blocks. A received work at or above the bar SHALL pass. A bar of zero
SHALL pass. The bar SHALL apply to mainnet only; on every other network the bar
SHALL be zero.

#### Scenario: Received equals the bar
- **WHEN** the received work equals the bar
- **THEN** the evidence passes

#### Scenario: Received one below the bar
- **WHEN** the received work is one unit below the bar
- **THEN** the evidence fails

#### Scenario: Received above the bar
- **WHEN** the received work is above the bar
- **THEN** the evidence passes

#### Scenario: Zero bar
- **WHEN** the bar is zero
- **THEN** the evidence passes

#### Scenario: Testnet
- **WHEN** the network is testnet
- **THEN** the bar is zero
- **AND** the depth alone decides

### Requirement: [FIN-07] The estimate
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd); the bottom hashrate power law fitted to the 2014-2024 difficulty periods.
The Core SHALL use the fitted hashrate law `H(d) = 10^(-30.185 + 8.859 log10 d)`
EH/s and its bottom variant `H / 4.05`, with `d` days since genesis. It SHALL
sum the bottom-law hashrate from the final block's time to the effective
clock, in work. A block at or before genesis SHALL fail closed before the
zero-window rule. A zero window SHALL give zero work. A very large window SHALL
fail closed.

#### Scenario: Zero window
- **WHEN** the clock equals the final block's time
- **THEN** the estimate is zero

#### Scenario: One second from the final block
- **WHEN** the clock is one second after the final block's time
- **THEN** the estimate is above zero

#### Scenario: Genesis block
- **WHEN** the final block is at or before genesis
- **THEN** the estimate fails closed

#### Scenario: Saturation
- **WHEN** the window is absurdly large
- **THEN** the estimate fails closed

### Requirement: [FIN-08] The margin
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd); the median hashrate law and the 2.6-year decay of the anchor distance.
The bar SHALL be the estimate multiplied by `d^omega(T)`. `d` SHALL be the
block header's target work divided by 600 seconds, over the median-law
hashrate at that header's time. `T` SHALL be the window from that header's
time to the effective clock. `omega(T)` SHALL be `exp(-(T / 2.6 y)^2)`.

#### Scenario: Distance above one
- **WHEN** the final block implies more hashrate than the median law and the
  window is positive
- **THEN** the bar is above the estimate

#### Scenario: Distance below one
- **WHEN** the final block implies less hashrate than the median law and the
  window is positive
- **THEN** the bar is below the estimate

#### Scenario: Distance of one
- **WHEN** the final block implies the median-law hashrate
- **THEN** the bar equals the estimate

#### Scenario: Weight at the decay constant
- **WHEN** the window is 2.6 years
- **THEN** the weight is `1/e`

#### Scenario: Weight at five years
- **WHEN** the window is 5 years
- **THEN** the weight is below 0.03

#### Scenario: The distance comes from the final block
- **WHEN** the best chain extends past the final block with other bits
- **THEN** the distance still comes from the final block's header

### Requirement: [FIN-09] Effective clock
The advance SHALL use the greatest of the caller's clock, the last recorded caller
clock and the chain time at the tip. The chain time SHALL be the median of the
11 headers ending at the tip, or the tip's time when one is missing. A clocked
submission that adds a header SHALL record the caller's clock when greater,
even on a bar failure or a target at or below the final block. The chain time SHALL
NOT be recorded. A no-op, a refusal and `trust_best_chain()` SHALL NOT change the
recorded clock.

#### Scenario: Empty state
- **WHEN** no clocked submission has added a header
- **THEN** no caller clock is recorded

#### Scenario: Forward clock
- **WHEN** the caller's clock is greater than the recorded caller clock
- **THEN** the submission records it as the caller clock

#### Scenario: Later forward clock
- **WHEN** a later submission has a caller clock above the recorded clock
- **THEN** the recorded clock rises

#### Scenario: Backward clock
- **WHEN** the caller's clock is below the recorded caller clock
- **THEN** the advance uses the recorded clock

#### Scenario: Chain time lower bound
- **WHEN** the caller's clock is below the chain time at the tip
- **THEN** the advance uses the chain time
- **AND** the chain time is not recorded

#### Scenario: Missing header in the window
- **WHEN** any of the 11 best-chain headers ending at the tip is not available
- **THEN** the chain time is the tip header's time

#### Scenario: Bar failure
- **WHEN** a clocked submission adds a new header but the bar fails
- **THEN** the recorded clock is the caller's clock

#### Scenario: Target at or below the final block
- **WHEN** a clocked submission adds a new header and the target is at or
  below the final block
- **THEN** the recorded clock is the caller's clock

#### Scenario: No-op
- **WHEN** a clocked submission adds no header
- **THEN** the recorded clock does not change

#### Scenario: Trusted call
- **WHEN** `trust_best_chain()` runs
- **THEN** the recorded clock does not change

### Requirement: [FIN-10] The automatic advance
A submission that carries a clock and adds at least one new header SHALL try
the advance after it adds its headers and picks the best fork. The advance
SHALL move the final block when the target is above it and the received work meets
the bar. A submission with no clock SHALL NOT move the final block. A submission
that fails the bar SHALL keep its headers and leave the final block unchanged.

#### Scenario: Advance
- **WHEN** the tip is 200 blocks above the final block, the depth is 100 and
  the received work meets the bar
- **THEN** the final block is the final block at height `tip - 100`

#### Scenario: One above the depth
- **WHEN** the tip is 101 blocks above the final block and the bar passes
- **THEN** the final block is the final block at height `tip - 100`

#### Scenario: At the depth
- **WHEN** the tip is 100 blocks above the final block
- **THEN** the final block does not move

#### Scenario: Work short
- **WHEN** the received work is one unit below the bar
- **THEN** the final block does not move
- **AND** the submission adds its headers

#### Scenario: No clock
- **WHEN** the submission carries no clock
- **THEN** the final block does not move

#### Scenario: Zero bar
- **WHEN** the bar is zero and the tip is above the final block by more than the
  depth
- **THEN** the final block is the final block at height `tip - 100`

#### Scenario: Failure keeps the headers
- **WHEN** the final block does not move
- **THEN** every header is unchanged
- **AND** every canonical coinbase is unchanged
