# Spec Delta

## Purpose

The Core decides which Bitcoin block it treats as final: the block it will not
reorg. The fork gate refuses a chain that excludes that block. A caller builds
on the block: the Rootstock scan starts from it, and the finalized period
boundaries come from it.

The rule needs one work comparison against a fitted-hashrate bar, one margin on
that bar, and one confirmation depth. The Core has no clock. A caller supplies one
with a header submission. A caller that has no clock uses `trust_best_chain()`.

## ADDED Requirements

### Requirement: [FIN-00] The final block
The Core SHALL expose `btc_final_block()`. The read SHALL name the stored
block: its height, its hash and its header's time. The height SHALL be
monotone. After open, a submission that carries a clock and
`trust_best_chain()` SHALL be the only writers. A move SHALL NOT delete a
canonical header row or a coinbase row.

#### Scenario: Read
- **WHEN** the Core returns the final block
- **THEN** the result holds the height, the hash and the header time

#### Scenario: Fresh store
- **WHEN** the Core opens an empty store with a trusted checkpoint set
- **THEN** the final block is the highest entry
- **AND** the block at that height is stored

#### Scenario: Reopen
- **WHEN** the Core reopens the store with the same trusted checkpoint set
- **THEN** the final block is the same block

#### Scenario: Lower target
- **WHEN** an advance would name a block at or below the stored block
- **THEN** the final block does not move

#### Scenario: Canonical rows stay
- **WHEN** the final block moves
- **THEN** every canonical header row stays
- **AND** every canonical coinbase row stays

#### Scenario: The block is stored
- **WHEN** the final block moves
- **THEN** its block is stored at its height on the best fork

#### Scenario: Block time
- **WHEN** the Core returns the final block
- **THEN** the time is the stored header's time

### Requirement: [FIN-01] Open
On open, the final block SHALL be the greater of the stored block and the
highest trusted checkpoint at or below the best-fork tip. A checkpoint above
the stored block and at or below the best-fork tip SHALL lie on its chain, or
the open SHALL fail with `CheckpointMismatch`. A checkpoint above the
best-fork tip SHALL NOT move or be adopted. A checkpoint below the block SHALL
NOT move it. A clocked mainnet open with a final block before 2014 SHALL fail
with `FinalBlockBeforeHashrateFit`.

#### Scenario: Higher trusted checkpoint
- **WHEN** the Core reopens with a trusted checkpoint above the stored block,
  at or below the best-fork tip, on the block's fork
- **THEN** the final block is that checkpoint

#### Scenario: Checkpoint above the best-fork tip
- **WHEN** a trusted checkpoint is above the best-fork tip
- **THEN** the open ignores it for the final block
- **AND** it is never adopted

#### Scenario: Lower trusted checkpoint
- **WHEN** the Core reopens with a trusted checkpoint below the stored block
- **THEN** the final block is unchanged

#### Scenario: Conflicting checkpoint
- **WHEN** a trusted checkpoint above the stored block and at or below the
  best-fork tip is not on the block's chain
- **THEN** the open fails with `CheckpointMismatch`
- **AND** the store is unchanged

#### Scenario: Pre-2014 checkpoint
- **WHEN** a clocked mainnet open would set the final block before 2014
- **THEN** the open fails with `FinalBlockBeforeHashrateFit` and changes nothing

#### Scenario: Clockless pre-2014 checkpoint
- **WHEN** a clockless mainnet open sets a final block before 2014
- **THEN** the open succeeds
- **AND** the final block advances only on `trust_best_chain()`

### Requirement: [FIN-02] Fork gate
A submission SHALL refuse a header whose chain does not contain the final
block with `ForkBelowFinalized`, after the checkpoint floor test. A chain
contains the block when its block at the block's height, found by a parent
walk, is the final block. The best chain SHALL contain the final block after
every accepted submission. A fork at or below the checkpoint floor SHALL fail
with `ForkBelowCheckpoint` first.

#### Scenario: New fork at the block
- **WHEN** a submission starts a new fork at the block's height
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: New fork below the block
- **WHEN** a submission starts a new fork below the block's height, above the
  checkpoint floor
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: New fork one above the block
- **WHEN** a submission starts a new fork at the block's height plus one, with
  the block on its parent chain
- **THEN** the submission accepts the fork
- **AND** the store holds it

#### Scenario: Canonical chain extends
- **WHEN** a submission extends the canonical chain, whose forkpoint is below
  the block
- **THEN** the submission accepts the header
- **AND** the store holds it

#### Scenario: Stored fork contains the block
- **WHEN** a stored fork's chain contains the block and a submission extends it
- **THEN** the submission accepts the header
- **AND** the best chain still contains the block

#### Scenario: Trimmed prefix extends below the block
- **WHEN** a stored fork is canonical up to its first divergence, its tip is
  below the block, and a submission extends it
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: Fork of a fork above the block
- **WHEN** a stored fork's chain contains the block and a submission extends a
  fork of that fork above the block
- **THEN** the submission accepts the header

#### Scenario: Checkpoint floor precedence
- **WHEN** a fork is at or below the checkpoint floor
- **THEN** the submission fails with `ForkBelowCheckpoint`
- **AND** not with `ForkBelowFinalized`

### Requirement: [FIN-03] Confirmation depth
**Source**: Bitcoin Core v29.0 [`COINBASE_MATURITY`](https://github.com/bitcoin/bitcoin/blob/v29.0/src/consensus/consensus.h);
a coinbase is spendable 100 blocks after its block.
The target SHALL be the highest stored best-chain block at or below the tip
height minus the confirmation depth. The depth SHALL default to
`COINBASE_MATURITY`, which is 100, and SHALL be a config input. A depth of 0
SHALL name the tip. The target SHALL saturate at the first stored height. An
advance SHALL occur only when the target is above the final block.

#### Scenario: At the depth
- **WHEN** the depth is 100 and the tip is 101 blocks above the final block
- **THEN** the target is the block at the tip height minus 100

#### Scenario: Depth zero
- **WHEN** the depth is 0
- **THEN** the target is the tip

#### Scenario: Depth below the coinbase maturity
- **WHEN** the depth is 50 and the tip is 100 blocks above the final block
- **THEN** the target is the block at the tip height minus 50

#### Scenario: Target at the block
- **WHEN** the depth is 100 and the tip is 100 blocks above the final block
- **THEN** the target is the final block
- **AND** the final block does not move

#### Scenario: Target below the block
- **WHEN** the depth is 100 and the tip is 99 blocks above the final block
- **THEN** the target is below the final block
- **AND** the final block does not move

#### Scenario: Saturation
- **WHEN** the depth is above the tip height
- **THEN** the target is the first stored best-chain block
- **AND** the final block does not move

### Requirement: [FIN-04] Trust best chain
The Core SHALL expose `trust_best_chain()`. The call SHALL take no clock. The
call IS the caller's assertion that it is not partitioned and that it trusts
the stored view. The call SHALL skip the bar. It SHALL return the final block,
and SHALL advance it to the target when the target is above it.

#### Scenario: Advance
- **WHEN** the depth is 100 and the tip is 200 blocks above the final block
- **THEN** the call advances to the block at height `tip - 100`
- **AND** the call returns that block

#### Scenario: Target at or below the block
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
clock, in work. A block at or before genesis SHALL fail closed at `U256::MAX`
before the zero-window rule. A zero window SHALL give zero work. A very large
window SHALL saturate at `U256::MAX`.

#### Scenario: Zero window
- **WHEN** the clock equals the final block's time
- **THEN** the estimate is zero

#### Scenario: One second from the block
- **WHEN** the clock is one second after the final block's time
- **THEN** the estimate is above zero

#### Scenario: Genesis block
- **WHEN** the final block is at or before genesis
- **THEN** the estimate is `U256::MAX`

#### Scenario: Saturation
- **WHEN** the window is absurdly large
- **THEN** the estimate is `U256::MAX`

### Requirement: [FIN-08] The margin
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd); the median hashrate law and the 2.6-year decay of the anchor distance.
The bar SHALL be the estimate multiplied by `d^omega(T)`. `d` SHALL be the
stored block header's target work divided by 600 seconds, over the median-law
hashrate at that header's time. `T` SHALL be the window from that header's
time to the effective clock. `omega(T)` SHALL be `exp(-(T / 2.6 y)^2)`.

#### Scenario: Distance above one
- **WHEN** the stored block implies more hashrate than the median law and the
  window is positive
- **THEN** the bar is above the estimate

#### Scenario: Distance below one
- **WHEN** the stored block implies less hashrate than the median law and the
  window is positive
- **THEN** the bar is below the estimate

#### Scenario: Distance of one
- **WHEN** the stored block implies the median-law hashrate
- **THEN** the bar equals the estimate

#### Scenario: Weight at the decay constant
- **WHEN** the window is 2.6 years
- **THEN** the weight is `1/e`

#### Scenario: Weight at five years
- **WHEN** the window is 5 years
- **THEN** the weight is below 0.03

#### Scenario: The distance comes from the final block
- **WHEN** the best chain extends past the final block with other bits
- **THEN** the distance still comes from the final block's stored header

### Requirement: [FIN-09] Effective clock
The advance SHALL use the greatest of the caller's clock, the caller-clock
mark and the chain time at the tip. The chain time SHALL be the median of the
11 best-chain rows ending at the tip, or the tip's time when a row is missing. 
A clocked submission that stores a new header SHALL set the mark to the caller's 
clock when greater, even on a bar failure or a target at or below the block.
The chain time SHALL NOT be stored. A no-op, a refusal and `trust_best_chain()`
SHALL NOT change the mark.

#### Scenario: Fresh store
- **WHEN** no clocked submission has stored a header
- **THEN** the caller-clock mark is absent

#### Scenario: Forward clock
- **WHEN** the caller's clock is greater than the stored caller-clock mark
- **THEN** the submission stores it as the caller-clock mark

#### Scenario: Later forward clock
- **WHEN** a later submission has a caller clock above the stored mark
- **THEN** the mark rises to that clock

#### Scenario: Backward clock
- **WHEN** the caller's clock is below the stored caller-clock mark
- **THEN** the advance uses the caller-clock mark

#### Scenario: Chain time floor
- **WHEN** the caller's clock is below the chain time at the tip
- **THEN** the advance uses the chain time
- **AND** the chain time is not stored as the mark

#### Scenario: Missing row in the window
- **WHEN** any of the 11 best-chain rows ending at the tip is not stored
- **THEN** the chain time is the tip header's time

#### Scenario: Bar failure
- **WHEN** a clocked submission stores a new header but the bar fails
- **THEN** the caller-clock mark is the caller's clock

#### Scenario: Target at or below the block
- **WHEN** a clocked submission stores a new header and the target is at or
  below the final block
- **THEN** the caller-clock mark is the caller's clock

#### Scenario: No-op
- **WHEN** a clocked submission adds no header
- **THEN** the caller-clock mark does not change

#### Scenario: Trusted call
- **WHEN** `trust_best_chain()` runs
- **THEN** the caller-clock mark does not change

### Requirement: [FIN-10] The automatic advance
A submission that carries a clock and stores at least one new header SHALL try
the advance after it stores its headers and picks the best fork. The advance
SHALL move the block when the target is above it and the received work meets
the bar. A submission with no clock SHALL NOT move the block. A submission
that fails the bar SHALL keep its headers and leave the block unchanged.

#### Scenario: Advance
- **WHEN** the tip is 200 blocks above the final block, the depth is 100 and
  the received work meets the bar
- **THEN** the final block is the block at height `tip - 100`

#### Scenario: One above the depth
- **WHEN** the tip is 101 blocks above the final block and the bar passes
- **THEN** the final block is the block at height `tip - 100`

#### Scenario: At the depth
- **WHEN** the tip is 100 blocks above the final block
- **THEN** the final block does not move

#### Scenario: Work short
- **WHEN** the received work is one unit below the bar
- **THEN** the final block does not move
- **AND** the submission stores its headers

#### Scenario: No clock
- **WHEN** the submission carries no clock
- **THEN** the final block does not move

#### Scenario: Zero bar
- **WHEN** the bar is zero and the tip is above the block by more than the
  depth
- **THEN** the final block is the block at height `tip - 100`

#### Scenario: Failure keeps the rows
- **WHEN** the final block does not move
- **THEN** every stored header row is unchanged
- **AND** every stored coinbase row is unchanged
