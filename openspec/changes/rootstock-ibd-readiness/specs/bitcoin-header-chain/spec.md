# Spec Delta

## MODIFIED Requirements

### Requirement: [BTC-03] Checkpoint floor
The checkpoint floor SHALL be the height of the highest trusted entry that the
store holds. A submission SHALL refuse a new fork whose forkpoint is at or
below the floor with `ForkBelowCheckpoint`. A submission SHALL extend a stored
fork without this test. A fork above the floor SHALL pass this rule, except
that the finality gate in `rootstock-ibd-readiness` SHALL refuse a submission
whose chain does not contain the finality mark.

#### Scenario: Fork below the floor
- **WHEN** a submission names a non-tip block on an entry below the highest
  entry, and the new header starts at that entry's height plus one
- **THEN** the submission fails with `ForkBelowCheckpoint` and names the
  forkpoint and the floor
- **AND** the store is unchanged

#### Scenario: First fork above the floor
- **WHEN** the highest entry is not a tip, the finality mark is at the floor,
  and a submission names the entry with a different first header, so the
  forkpoint is the floor plus one
- **THEN** the submission creates the fork and accepts the header

#### Scenario: Extension skips the floor
- **WHEN** a submission names the tip of a stored fork
- **THEN** the submission extends that fork and creates no fork, whatever the
  floor is

#### Scenario: Floor at genesis
- **WHEN** the set holds genesis only and a submission starts at height 1
- **THEN** the submission extends the stored fork and accepts the header

#### Scenario: First header above the floor
- **WHEN** the header at the first height above the floor carries the floor
  entry's bits on a network without minimum-difficulty blocks and valid proof
  of work
- **THEN** the submission accepts the header

#### Scenario: Testnet first header after a long gap
- **WHEN** the finality mark is at the floor, and the first header above a
  testnet floor comes more than twice the target spacing after the floor entry
  and carries the limit bits
- **THEN** the submission accepts the header
