# rootstock-ibd-readiness Specification

## Purpose

Decide when the node may start a Rootstock sync, and name the Bitcoin block it
trusts. A caller can use that block to read RSKBLOCK tags backwards and find a
trusted Rootstock checkpoint.

The Core stores a finality mark: the Bitcoin block it will not reorg. The
automatic call checks the three conditions and advances the mark when they
pass. A ready answer names the mark, so the caller builds the sync on a final
block. A header whose chain excludes the mark is refused. The canonical chain
is the chain that contains the mark.

The automatic call needs three conditions. The node must be confident that it
is not partitioned. Its Bitcoin tip must be recent. The target block must sit
at the confirmation depth below the tip. The trusted call skips them.

Partition confidence has two forms. The trusted call is the caller's
assertion, after its own check: connections to trusted peers, a Bitcoin Core
style peer table with eclipse countermeasures, or an external proof such as
Binohash, a watchtower quorum or a signed checkpoint. The automatic call uses
the cumulative work since the mark, which SHALL be at least what the model
expects for the elapsed time. When no work is expected, the depth alone
decides, measured from the latest block at or before the effective clock.

The Core has no clock. The automatic call takes the time. The trusted call
takes none.

## Requirements

### Requirement: [RIB-01] Finality mark
The Core SHALL store the mark as a height and hash. The header time SHALL come
from the stored header. On open, the mark SHALL be the greater of the stored
mark and the highest checkpoint at or below the tip. A checkpoint above the
mark SHALL be on the mark's chain, or the open SHALL fail with
`CheckpointMismatch`. The mark's block SHALL remain on the best chain after the
open; when the prune to the highest stored checkpoint would remove its fork,
the open SHALL fail and change nothing. The mark SHALL be monotone in height.
After open, only the readiness calls SHALL move it. A move SHALL NOT delete the
canonical headers or coinbases.

#### Scenario: Fresh store
- **WHEN** the Core opens an empty store with a trusted checkpoint set
- **THEN** the mark is the highest entry
- **AND** the mark height and hash name the block stored at that height

#### Scenario: Reopen
- **WHEN** the Core reopens the store with the same trusted checkpoint set
- **THEN** the mark is the same block

#### Scenario: Higher trusted checkpoint
- **WHEN** the Core reopens with a trusted checkpoint above the stored mark,
  at or below the tip, on the mark's fork
- **THEN** the mark is that checkpoint

#### Scenario: Checkpoint above the tip
- **WHEN** a trusted checkpoint is above the tip
- **THEN** the open ignores it for the mark

#### Scenario: Lower trusted checkpoint
- **WHEN** the Core reopens with a trusted checkpoint below the stored mark
- **THEN** the mark is unchanged

#### Scenario: Conflicting checkpoint
- **WHEN** a trusted checkpoint above the stored mark is not on the mark's
  chain
- **THEN** the open fails with `CheckpointMismatch`
- **AND** the store is unchanged

#### Scenario: Mark block on a pruned fork
- **WHEN** the highest stored checkpoint is below the mark but not on the
  mark's chain, so the prune would remove the mark's fork
- **THEN** the open fails
- **AND** the store is unchanged

#### Scenario: Canonical headers and coinbases stay
- **WHEN** the mark moves
- **THEN** every canonical header row stays
- **AND** every canonical coinbase row stays

#### Scenario: Mark block is stored
- **WHEN** the mark moves
- **THEN** its block is stored at its height on the best fork

#### Scenario: Mark time
- **WHEN** the Core returns the mark
- **THEN** the mark time is the stored header's time

### Requirement: [RIB-02] Fork gate
A submission SHALL refuse a header whose chain does not contain the mark with
`ForkBelowFinalized`, after the checkpoint floor test. A chain contains the
mark when its block at the mark's height, found by walking parent forks, is the
mark block. The best chain SHALL contain the mark after every accepted
submission. A fork at or below the checkpoint floor SHALL fail with
`ForkBelowCheckpoint` first.

#### Scenario: New fork at the mark
- **WHEN** a submission starts a new fork at the mark's height
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: New fork below the mark
- **WHEN** a submission starts a new fork below the mark's height, above the
  checkpoint floor
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: New fork one above the mark
- **WHEN** a submission starts a new fork at the mark's height plus one, with
  the mark on its parent chain
- **THEN** the submission accepts the fork
- **AND** the store holds it

#### Scenario: Canonical chain extends
- **WHEN** a submission extends the canonical chain, whose forkpoint is below
  the mark
- **THEN** the submission accepts the header
- **AND** the store holds it

#### Scenario: Stored fork contains the mark
- **WHEN** a stored fork's chain contains the mark and a submission extends it
- **THEN** the submission accepts the header
- **AND** the best chain still contains the mark

#### Scenario: Trimmed prefix extends below the mark
- **WHEN** a stored fork is canonical up to its first divergence, its tip is
  below the mark, and a submission extends it
- **THEN** the submission fails with `ForkBelowFinalized`
- **AND** the store is unchanged

#### Scenario: Fork of a fork above the mark
- **WHEN** a stored fork's chain contains the mark and a submission extends a
  fork of that fork above the mark
- **THEN** the submission accepts the header

#### Scenario: Checkpoint floor precedence
- **WHEN** a fork is at or below the checkpoint floor
- **THEN** the submission fails with `ForkBelowCheckpoint`
- **AND** not with `ForkBelowFinalized`

### Requirement: [RIB-03] Target block
**Source**: Bitcoin Core v29.0 [`COINBASE_MATURITY`](https://github.com/bitcoin/bitcoin/blob/v29.0/src/consensus/consensus.h); a coinbase is spendable 100 blocks after its block.
The target block SHALL be the highest stored best-chain block at or below the
tip's height minus the confirmation depth, except when RIB-12 applies. The
depth SHALL default to `COINBASE_MATURITY`, which is 100, and SHALL be a config
input; 0 SHALL name the tip. The target SHALL saturate at the first stored
height. The call SHALL advance the mark only when the target is above the mark
and the conditions pass, and SHALL return the mark otherwise. The result SHALL
name the returned block.

#### Scenario: At the depth
- **WHEN** the depth is 100 and the tip is 101 blocks above the mark
- **THEN** the target is the block at the tip height minus 100
- **AND** the call advances the mark to it

#### Scenario: Depth zero
- **WHEN** the depth is 0
- **THEN** the target is the tip

#### Scenario: Depth below the coinbase maturity
- **WHEN** the depth is 50 and the tip is 100 blocks above the mark
- **THEN** the target is the block at the tip height minus 50

#### Scenario: Target at the mark
- **WHEN** the depth is 100 and the tip is 100 blocks above the mark
- **THEN** the target is the mark
- **AND** the call returns the mark

#### Scenario: Target below the mark
- **WHEN** the depth is 100 and the tip is 99 blocks above the mark
- **THEN** the target is below the mark
- **AND** the call returns the mark

#### Scenario: Saturation
- **WHEN** the depth is above the tip height
- **THEN** the target is the first stored best-chain block
- **AND** the call returns the mark

#### Scenario: Block identity
- **WHEN** the call returns
- **THEN** the result holds the height, hash and header time of the returned
  block

### Requirement: [RIB-04] Trusted call
The Core SHALL expose one call, `check_rootstock_ibd_readiness_trusted()`,
with no clock. The call IS the caller's assertion that it is not partitioned
and that it trusts the stored view. It SHALL skip recency and the estimate. It
SHALL return the mark or advance the mark to the target.

#### Scenario: Target at or below the mark
- **WHEN** the depth is 100 and the tip is 90 blocks above the mark
- **THEN** the call returns the mark

#### Scenario: Advance
- **WHEN** the depth is 100 and the tip is 200 blocks above the mark
- **THEN** the call advances the mark to the block at height `tip - 100`

#### Scenario: No clock
- **WHEN** the caller has no clock
- **THEN** the call still returns or advances the mark

#### Scenario: Testnet trusted
- **WHEN** the network is testnet
- **THEN** the trusted call advances the mark

### Requirement: [RIB-05] The advance
The readiness calls SHALL write the mark in one transaction. A call SHALL NOT
change the mark, a header or coinbase row when the target is at or below the
mark or a condition fails; the automatic call MAY raise the high-water mark. A
successful advance SHALL trim every fork whose chain does not contain the mark
at its first divergence from the canonical chain, and remove a fork with no row
left. It SHALL keep a fork whose chain contains the mark, and the canonical
chain's headers and coinbases.

#### Scenario: Advance
- **WHEN** the conditions pass and the target is above the mark
- **THEN** the mark is the target

#### Scenario: Failure keeps the mark and the rows
- **WHEN** any condition fails
- **THEN** the mark is unchanged
- **AND** every header row is unchanged
- **AND** every coinbase row is unchanged

#### Scenario: Idempotent
- **WHEN** a call advances the mark and a second call runs at the same tip
  with the same clock
- **THEN** the second call returns the mark

#### Scenario: Forks trimmed at the divergence
- **WHEN** the call advances the mark past a fork whose chain does not contain
  the mark
- **THEN** the fork keeps its rows before its first divergence from the
  canonical chain
- **AND** every row from the divergence to the fork tip is gone
- **AND** every canonical header and coinbase row stays

#### Scenario: Fork above the mark stays
- **WHEN** a stored fork's chain contains the mark and diverges above it
- **THEN** the call keeps every one of its rows

### Requirement: [RIB-06] Work evidence
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd)
The received work SHALL be the cumulative work from the finality mark to the
best tip. The expected work SHALL be the cumulative work the model gives from
the mark's time to the effective clock. The automatic evidence SHALL pass when
the received work is at least the expected work, including a zero expected
work. The comparison SHALL be in work, not blocks. The automatic evidence
SHALL apply to mainnet only.

#### Scenario: Received equals expected
- **WHEN** the received work equals the expected work
- **THEN** the automatic evidence passes

#### Scenario: Received one below expected
- **WHEN** the received work is one unit below the expected work
- **THEN** the automatic evidence fails

#### Scenario: Received above expected
- **WHEN** the received work is above the expected work
- **THEN** the automatic evidence passes

#### Scenario: Testnet automatic
- **WHEN** the network is testnet and the target is above the mark
- **THEN** the call returns not ready with `PartitionUnchecked`

### Requirement: [RIB-07] The estimate
**Source**: [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd); the bottom price law and the frozen dbtc relation.
The estimate SHALL convert price to difficulty with the frozen dbtc relation,
and difficulty to hashrate. It SHALL sum the hashrate from the mark's time to
the clock, in work. It SHALL use the bottom price law. A mark at genesis SHALL
give `U256::MAX` before the zero-window rule runs, so the automatic evidence
never passes. A zero window SHALL give zero expected work. A very large window
SHALL saturate at `U256::MAX`.

#### Scenario: Zero window
- **WHEN** the clock equals the mark's time
- **THEN** `estimated_work` is zero

#### Scenario: One second from the mark
- **WHEN** the clock is one second after the mark's time
- **THEN** `estimated_work` is above zero

#### Scenario: Genesis mark
- **WHEN** the mark is genesis
- **THEN** `estimated_work` is `U256::MAX`

#### Scenario: Saturation
- **WHEN** the window is absurdly large
- **THEN** `estimated_work` is `U256::MAX`

### Requirement: [RIB-08] Estimate switch
The estimate SHALL be enabled by default. The config SHALL allow the caller to
disable it. With the estimate disabled, a call that tests the estimate SHALL
return `PartitionUnchecked` after the recency test. A target at or below the
mark SHALL return the mark first. The switch SHALL exist because a hashrate
boom can make the estimate too low to be evidence, and a hashrate bust can make
it too high to pass.

#### Scenario: Default
- **WHEN** the Core opens without an estimate setting
- **THEN** the estimate is enabled

#### Scenario: Disabled
- **WHEN** the config disables the estimate, the target is above the mark
  and the tip is recent
- **THEN** the call returns not ready with `PartitionUnchecked`

#### Scenario: Disabled still needs a recent tip
- **WHEN** the config disables the estimate and the tip is stale
- **THEN** the call returns not ready with `StaleTip`

#### Scenario: Disabled inside the depth
- **WHEN** the config disables the estimate and the target is at or below
  the mark
- **THEN** the call returns the mark

### Requirement: [RIB-09] Recent tip
The automatic advance SHALL require a recent tip. The automatic call SHALL
compare the tip header's time with the caller's clock, in either direction. The
tip header's time SHALL be within the freshness window. The window SHALL
default to one hour. A tip at the boundary SHALL pass. The call SHALL return
not ready with `StaleTip` outside the window.

#### Scenario: Behind by the window
- **WHEN** the tip time is exactly one hour behind the caller's clock
- **THEN** the recency condition passes

#### Scenario: Behind by one second more
- **WHEN** the tip time is one hour and one second behind the caller's clock
- **THEN** the call returns not ready with `StaleTip`

#### Scenario: Ahead by the window
- **WHEN** the tip time is exactly one hour ahead of the caller's clock
- **THEN** the recency condition passes

#### Scenario: Ahead by one second more
- **WHEN** the tip time is one hour and one second ahead of the caller's clock
- **THEN** the call returns not ready with `StaleTip`

#### Scenario: Configured window
- **WHEN** the window is two hours and the tip time is 119 minutes behind the
  caller's clock
- **THEN** the recency condition passes

### Requirement: [RIB-10] Effective clock
The automatic call SHALL use the greatest of the caller's clock, the stored
high-water mark and the chain time at the tip. The chain time SHALL be the
median of the last 11 header times, or the tip header's time when fewer rows
are stored. A call that tests recency or the estimate SHALL store the
high-water mark when it sees a greater value, even when a condition fails. A
standard-target return SHALL write no clock value. The trusted call SHALL NOT
change the high-water mark.

#### Scenario: Forward clock
- **WHEN** the caller's clock is greater than the stored high-water mark
- **THEN** the automatic call stores it as the high-water mark

#### Scenario: Forward clock on a failed call
- **WHEN** the caller's clock is greater than the stored high-water mark and
  the tip is stale
- **THEN** the call returns `StaleTip`
- **AND** the high-water mark is the caller's clock
- **AND** the mark and the rows are unchanged

#### Scenario: Backward clock
- **WHEN** the caller's clock is below the stored high-water mark
- **THEN** the estimate uses the high-water mark

#### Scenario: Chain time floor
- **WHEN** the caller's clock is below the chain time at the tip
- **THEN** the estimate uses the chain time

#### Scenario: Short chain
- **WHEN** fewer than 11 best-chain rows are stored
- **THEN** the chain time is the tip header's time

### Requirement: [RIB-11] Automatic call
The Core SHALL expose one call, `check_rootstock_ibd_readiness(now)`. It SHALL
test, in order: the standard target, the effective clock and the high-water
mark write, recency, estimate eligibility, the expected work, the zero-estimate
target, and the work evidence. A target at or below the mark SHALL return the
mark. A failed test SHALL return not ready. When the tests pass, it SHALL
advance the mark. It SHALL return `PartitionUnchecked` when the network or the
config has no automatic estimate.

#### Scenario: Mark at the depth
- **WHEN** the depth is 100 and the tip is 100 blocks above the mark
- **THEN** the call returns the mark
- **AND** the mark and the rows are unchanged

#### Scenario: Mark inside the depth
- **WHEN** the depth is 100 and the tip is 90 blocks above the mark
- **THEN** the call returns the mark
- **AND** the mark and the rows are unchanged

#### Scenario: Genesis tip
- **WHEN** the trusted checkpoint set is genesis only and the best tip is
  genesis
- **THEN** the call returns the genesis mark

#### Scenario: Advance
- **WHEN** the tip is recent, the depth is 100 and the tip is 200 blocks above
  the mark
- **THEN** the call returns ready with the block at height `tip - 100`
- **AND** the mark is that block

#### Scenario: Stale tip
- **WHEN** the tip is outside the freshness window
- **THEN** the call returns not ready with `StaleTip`
- **AND** the mark is unchanged

#### Scenario: Testnet inside the depth
- **WHEN** the network is testnet and the target is at or below the mark
- **THEN** the call returns the mark

#### Scenario: Not ready keeps the mark and the rows
- **WHEN** the call returns not ready
- **THEN** every stored header row is unchanged
- **AND** every stored coinbase row is unchanged
- **AND** the finality mark is unchanged

### Requirement: [RIB-12] Zero-estimate target
When the automatic call's expected work is zero, the target SHALL be the
highest stored best-chain block at or below the clock-anchored block minus the
confirmation depth. The clock-anchored block SHALL be the latest best-chain
block at or before the effective clock. The call SHALL advance to the
zero-estimate target when it is above the mark, and SHALL return the mark
otherwise. The recency condition SHALL still apply.

#### Scenario: Zero estimate advances
- **WHEN** the expected work is zero and the clock-anchored block is more than
  the depth above the mark
- **THEN** the call advances the mark to the clock-anchored block minus the
  depth

#### Scenario: Zero estimate returns the mark
- **WHEN** the expected work is zero and the clock-anchored block is at or
  below the mark plus the depth
- **THEN** the call returns the mark
- **AND** the mark is unchanged
