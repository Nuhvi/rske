# bitcoin-header-chain Specification

## Purpose

Defines the Bitcoin header contract: the trusted checkpoint set installed at
open, the latest checkpoint, the batch contract, the fork tree, the best chain
and the submission outcome.
Per-header rules belong to `bitcoin-header-validation`. The difficulty period
`P` is the value HDR-10 gives for the network: 2016 on this crate's mainnet,
testnet3 and regtest. Bitcoin Core uses 144 on regtest; HDR-10 records that
deviation.

## Requirements

### Requirement: [BTC-00] Trusted checkpoints
**Source**: Bitcoin Core v29.0 [`GetNextWorkRequired`](https://github.com/bitcoin/bitcoin/blob/v29.0/src/pow.cpp#L14-L38); the difficulty stays constant inside a difficulty period.

The checkpoint set SHALL be fixed at each open, and a submission SHALL never
extend it. The set SHALL hold exactly one header for each difficulty period,
from genesis: the period's first header. Checkpoint zero SHALL be the genesis
block, at height 0. Checkpoint `k` SHALL be at height `P * k`. A period SHALL
count one full period of work at its checkpoint's bits. Opening an empty core
SHALL install the headers with their work and make that fork best.

#### Scenario: Set shape
- **WHEN** the core opens with a well-formed set of three headers on a network
  with `P` = 2016
- **THEN** the core holds them at heights 0, 2016 and 4032
- **AND** the fork that holds them is the best fork

#### Scenario: Contiguous periods
- **WHEN** the core opens with a set of five headers on a network with
  `P` = 2016
- **THEN** the core holds exactly five headers, at heights 0, 2016, 4032,
  6048 and 8064

#### Scenario: Checkpoint work
- **WHEN** the set holds genesis and the first header of period one
- **THEN** the genesis checkpoint counts one block of work
- **AND** the second checkpoint counts one full period at the genesis bits plus its
  own work

#### Scenario: Period work
- **WHEN** the set holds four checkpoints
- **THEN** the fourth checkpoint counts one full period at the bits of period zero,
  period one and period two, plus its own work

#### Scenario: Sparse region
- **WHEN** the core opens empty with a set of two checkpoints or more
- **THEN** a height between two checkpoints holds no header

### Requirement: [BTC-01] Checkpoint validity
The set SHALL fail with `CheckpointFormat` before any write when checkpoint zero is
not the genesis block, or when the set holds no header. The checkpoints are
trusted: the core SHALL NOT apply the per-header rules to them.

#### Scenario: First checkpoint is not genesis
- **WHEN** the first checkpoint holds a header that is not the network genesis
- **THEN** the open fails with `CheckpointFormat` and the core holds no chain

#### Scenario: Empty set
- **WHEN** the set holds no header
- **THEN** the open fails with `CheckpointFormat` and the core holds no chain

### Requirement: [BTC-02] Chain identity
Opening a core that already holds a chain SHALL compare the network, failing
with `NetworkMismatch` on a difference. Every configured entry at or below the
best-fork tip SHALL already be held and match the header there, or the open
SHALL fail. An entry the store does not hold SHALL fail with
`CheckpointNotHeld`; a held entry that differs SHALL fail with
`CheckpointMismatch`. An entry above the tip SHALL be ignored. The highest held
entry SHALL be on the best-fork chain at or below the tip.

#### Scenario: Reopen
- **WHEN** the core reopens with the same network and the same set
- **THEN** the open succeeds and adds no header

#### Scenario: Entry not held
- **WHEN** the core opens with an entry at or below the tip that the store
  does not hold
- **THEN** the open fails with `CheckpointNotHeld` and adds nothing

#### Scenario: Best fork stays
- **WHEN** the open succeeds
- **THEN** the best fork is the same fork it was before the open

#### Scenario: Shorter set
- **WHEN** the core opens with a shorter set on the same chain
- **THEN** the open succeeds, the core keeps its floor and tip, and it adds
  and removes nothing

#### Scenario: Entry above the best-fork tip
- **WHEN** a configured entry sits above the best-fork tip
- **THEN** the open succeeds, the entry is ignored and never adopted, and the
  floor stays

#### Scenario: Different network
- **WHEN** the core opens with a different network
- **THEN** the open fails with `NetworkMismatch`
- **AND** the core is unchanged

#### Scenario: Different checkpoint
- **WHEN** a configured entry differs from the header at its height
- **THEN** the open fails with `CheckpointMismatch` and names the height, the
  held hash and the configured hash
- **AND** the core is unchanged

#### Scenario: Highest entry off the best chain
- **WHEN** the highest held entry is not on the best-fork chain
- **THEN** the open fails and changes nothing

#### Scenario: Highest entry above the tip
- **WHEN** the highest held entry is above the best-fork tip
- **THEN** the open fails and changes nothing

### Requirement: [BTC-03] Checkpoint floor
The checkpoint floor SHALL be the height of the highest trusted entry that the
core holds. A submission SHALL refuse a new fork whose first height is at or
below the floor with `ForkBelowCheckpoint`. A submission SHALL extend an existing
fork without this test. A fork above the floor SHALL pass this rule, except
that the finality gate in `bitcoin-finality` SHALL refuse a submission
whose chain does not contain the final block.

#### Scenario: Fork below the floor
- **WHEN** a submission names a non-tip block on an entry below the highest
  entry, and the new header starts at that entry's height plus one
- **THEN** the submission fails with `ForkBelowCheckpoint` and names the
  first height and the floor
- **AND** the core is unchanged

#### Scenario: First fork above the floor
- **WHEN** the highest entry is not a tip, the final block is at the floor,
  and a submission names the entry with a different first header, so the
  first height is the floor plus one
- **THEN** the submission creates the fork and accepts the header

#### Scenario: Extension skips the floor
- **WHEN** a submission names the tip of an existing fork
- **THEN** the submission extends that fork and creates no fork, whatever the
  floor is

#### Scenario: Floor at genesis
- **WHEN** the set holds genesis only and a submission starts at height 1
- **THEN** the submission extends the existing fork and accepts the header

#### Scenario: First header above the floor
- **WHEN** the header at the first height above the floor carries the floor
  entry's bits on a network without minimum-difficulty blocks and valid proof
  of work
- **THEN** the submission accepts the header

#### Scenario: Testnet first header after a long gap
- **WHEN** the final block is at the floor, and the first header above a
  testnet floor comes more than twice the target spacing after the floor entry
  and carries the limit bits
- **THEN** the submission accepts the header

### Requirement: [BTC-04] Atomicity
A submission SHALL be atomic. A refused submission SHALL add no header, create no fork, change no fork
and change no best fork. A
submission on a core initialized for another network SHALL fail with
`NetworkMismatch`. A submission SHALL apply the per-header rules to each new
header; a header that fails one SHALL stop it. The caller's clock SHALL feed
the future-time rule, the recorded caller clock and the automatic advance, and no
other per-header rule.

#### Scenario: First header fails
- **WHEN** the first new header fails a per-header rule
- **THEN** the submission fails and adds nothing

#### Scenario: Fork then failure
- **WHEN** a submission starts a new fork and a later header fails a rule
- **THEN** the submission fails and adds no header and no fork

#### Scenario: Refused batch
- **WHEN** a submission fails
- **THEN** the header tree, the best fork and the canonical tip are the same
  before and after

#### Scenario: Core of another network
- **WHEN** a submission runs on a core that the configuration disagrees with
- **THEN** it fails with `NetworkMismatch` and adds no header

### Requirement: [BTC-05] Idempotency
A submission SHALL skip the longest leading run of headers that the core
holds on any fork. A submission that adds no header SHALL succeed, change
nothing and report zero accepted headers. It SHALL NOT record the caller clock and SHALL NOT run the automatic
advance.

#### Scenario: Repeated prefix
- **WHEN** a submission repeats a known run and adds one header
- **THEN** the submission adds the new header and reports one accepted
  header

#### Scenario: All known
- **WHEN** a submission carries only known headers
- **THEN** the submission succeeds, adds nothing and reports zero accepted
  headers

#### Scenario: Empty
- **WHEN** the submission carries no header
- **THEN** the submission succeeds, adds nothing and reports zero accepted
  headers

#### Scenario: Prefix on a losing fork
- **WHEN** a submission starts with a header held on a fork that is not best
- **THEN** the core skips the known prefix and the new header attaches to the
  last skipped header

### Requirement: [BTC-06] Contiguity
The new headers SHALL form one contiguous run. The first new header SHALL name
the last skipped header, or the parent of the run when the submission skips
nothing. Each later new header SHALL name the header before it. A failed link
SHALL stop the submission with `LinkBreak` at that height.

#### Scenario: Gap in the new run
- **WHEN** a new header does not name the header before it
- **THEN** the submission fails with `LinkBreak` at that height

#### Scenario: Prefix link
- **WHEN** a submission skips a prefix and the first new header does not name
  the last skipped header
- **THEN** the submission fails with `LinkBreak`

#### Scenario: Existing header after a new header
- **WHEN** the submission carries a new header and then an existing header
- **THEN** the submission fails with `LinkBreak` at the existing header's height

### Requirement: [BTC-07] Forks
The first new header SHALL name an existing parent. A parent that no fork holds
SHALL stop the submission with `UnknownAncestor`. A submission SHALL extend a
fork when the parent is its tip. Otherwise it SHALL create a fork at the
parent's height plus one, with the fork that holds the parent as its parent.
A fork's headers SHALL fill contiguous heights from its first height, except for gaps
between trusted checkpoints. Two forks SHALL not share a first hash.

#### Scenario: Unknown parent
- **WHEN** the first new header names a block that no fork holds
- **THEN** the submission fails with `UnknownAncestor` and names the hash
- **AND** the core is unchanged

#### Scenario: Extend the tip
- **WHEN** the first new header names the tip of its fork
- **THEN** the submission extends that fork and creates no fork

#### Scenario: Fork from a non-tip
- **WHEN** the first new header names an existing block that is not its fork's
  tip
- **THEN** the submission creates a fork at the parent's height plus one
- **AND** the new fork's parent is the fork that holds the parent block

#### Scenario: Fork of a fork
- **WHEN** the first new header names a non-tip block on a fork that an
  earlier submission created
- **THEN** the new fork's parent is that fork

#### Scenario: Siblings
- **WHEN** two submissions name the same non-tip block with different first
  headers
- **THEN** the core holds two forks with the same first height and different
  first hashes

#### Scenario: Distinct first hash
- **WHEN** a submission starts with a fork's first header and diverges at the
  next height
- **THEN** the core skips the first header and starts a new fork at the next
  height
- **AND** no two forks share a first hash

#### Scenario: Below the best tip
- **WHEN** a submission starts at an existing block below the best tip
- **THEN** the submission attaches the new run to the fork that holds the
  parent block

#### Scenario: Contiguous fork
- **WHEN** a fork receives a second submission at its tip
- **THEN** its headers fill contiguous heights from its first height

### Requirement: [BTC-08] Headers and work
The submission SHALL add each new header at its height on the target fork,
with its cumulative work. The work SHALL be the parent's work plus the work of
the new headers. Adding the new headers SHALL remove no header. An open and an
advance SHALL remove no header or fork. A fork that does not become best SHALL
keep its headers and its fork.

#### Scenario: Cumulative work
- **WHEN** a submission adds a run above a parent
- **THEN** the fork tip's cumulative work is the parent's work plus the work
  of the run

#### Scenario: Losing fork
- **WHEN** a submission adds headers on a fork that does not become best
- **THEN** the core keeps those headers and the fork

#### Scenario: No removal
- **WHEN** a fork becomes best and no advance runs
- **THEN** the headers of the old best fork stay

### Requirement: [BTC-09] Best fork
After it adds the headers, a submission SHALL make the target fork best only
when it has strictly more cumulative work than the best fork. Equal work SHALL
keep the best fork. No fork SHALL have more work than the best fork.
The best fork's chain SHALL be the canonical chain. `header_at` SHALL return
the best chain's header at a height, so when a fork of a fork is best the
canonical header above the child's first height is the child's, not the
ancestor's.

#### Scenario: Heavier wins
- **WHEN** a submission adds headers on a fork with more cumulative work
  than the best fork
- **THEN** the core makes that fork best

#### Scenario: Shorter but heavier
- **WHEN** a submission adds headers on a fork with fewer blocks than the
  best fork but more cumulative work
- **THEN** the core makes that shorter fork best

#### Scenario: Lighter stays
- **WHEN** a submission adds headers on a fork with less cumulative work
  than the best fork
- **THEN** the best fork stays

#### Scenario: Equal keeps
- **WHEN** a submission adds headers on a fork with equal cumulative work
- **THEN** the best fork stays

#### Scenario: Later win
- **WHEN** a fork receives more headers and becomes strictly heavier
- **THEN** the core makes it best

#### Scenario: Reorg back
- **WHEN** the fork that lost best status becomes strictly heavier again
- **THEN** the core makes it best and its chain is canonical again

#### Scenario: Deep reorg above the latest checkpoint
- **WHEN** the final block is at the latest checkpoint, a fork extends the latest checkpoint block and
  becomes strictly heavier than the best fork
- **THEN** the core makes it best and its chain becomes canonical, although
  every canonical height above the latest checkpoint moved

#### Scenario: Canonical
- **WHEN** a fork is best
- **THEN** its headers from the first checkpoint height to its tip are the canonical
  chain

#### Scenario: Two ancestor forks
- **WHEN** a fork of a fork becomes best
- **THEN** the canonical chain resolves through both ancestor forks from the
  first checkpoint to its tip

#### Scenario: Stale ancestor header
- **WHEN** a fork of a fork is best and an ancestor fork still holds a
  different header above the child's first height
- **THEN** `header_at` at that height names the best chain's block
- **AND** not the ancestor's header

### Requirement: [BTC-10] Outcome
A successful submission SHALL report the number of new headers and the
canonical tip height after it. A submission that adds no header SHALL report
zero accepted headers and the current tip. A refused submission SHALL return an
error and no outcome. The outcome SHALL hold only those two values; the canonical
chain is how a caller tells an extension from a switch.

#### Scenario: Extend
- **WHEN** a submission extends the best fork
- **THEN** the outcome reports one accepted header and the new tip height
- **AND** the header at the previous tip height is still canonical

#### Scenario: Switch
- **WHEN** a submission makes a new fork best
- **THEN** the outcome reports the accepted count and the new fork's tip height
- **AND** `header_at` names the new fork's headers on the canonical chain

#### Scenario: No-op
- **WHEN** a submission adds no header
- **THEN** the outcome reports zero accepted headers and the current tip height
- **AND** the canonical tip is unchanged

#### Scenario: Losing fork
- **WHEN** a submission adds headers on a fork that does not become best
- **THEN** the outcome reports the accepted header count and the canonical tip
  height
- **AND** the canonical chain is unchanged
