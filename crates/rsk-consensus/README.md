# rsk-consensus

Rootstock consensus types and header validation: the RSK header and block
types, RLP compatibility helpers, chain configuration, checkpoints, and the
header/block validation rules.

## Where it comes from

This crate is a trimmed copy of the `crates/core` crate of **Rustock**, a Rust
Rootstock node. It is **vendored**, not imported as a dependency, so it can be
kept small.

- **Upstream project:** Rustock.
- **Upstream repository:** <https://github.com/Rustock-dev/Rustock>
  (the website <https://rustock.dev> points here).
- **Old repository:** `SergioDemianLerner/rustock` was archived and is now
  `SergioDemianLerner/rustock-deprecated`. Do not follow it.
- **License:** MIT.

## Revision history

The crate is a mix of two upstream revisions: the types are the original
snapshot, while the consensus **rule** layer has been brought up to a newer
revision so header validation matches rskj.

| Part | Upstream rev | Date |
|---|---|---|
| Originally vendored (commit `77cc19e`) | `b35f713` | 2026-10-07 |
| `validation/*`, `partial_merkle_tree.rs`, `btc_block.rs`, and the parts of `config.rs`/`types/header.rs` they need | `a9b3b4f` | 2026-11-29 |

`b35f713` is the last upstream commit on `main` at or before the original
vendoring date. Reproduce either snapshot with:

```sh
git clone https://github.com/Rustock-dev/Rustock
git -C Rustock checkout b35f713   # or a9b3b4f
```

## What was ported from `a9b3b4f`

The consensus rules that changed between the two revisions, so a header this
client accepts is one rskj accepts:

- `validation/difficulty.rs`: RSKIP97 gated on its own height (not orchid),
  `min_difficulty_at` (RSKIP290 on testnet), Java `int` arithmetic for the
  uncle-count product, regtest's divisor exception, and the floor clamp.
- `validation/header_rules.rs`: `TimestampRule` zero-offset semantics and the
  version rule; gas used and gas limit read as rskj's `BigInteger`.
- `validation/block_rules.rs`: `PrevMinGasPriceRule` read whole.
- `validation/uncles.rs`, `validation/fork_detection.rs`: rskj's uncle rules
  and fork-detection check.
- `validation/merged_mining.rs`: `difficulty_to_target` = `2^256 /
  max(difficulty, 3)` (the old inline `U256::MAX / difficulty` was wrong by
  one for power-of-two difficulties), the fallback/merged-mining split,
  RSKIP92 merkle validation, UMM root and coinbase-length checks.
- `partial_merkle_tree.rs`, `btc_block.rs`: the decoders those rules use.
- `config.rs` / `types/header.rs`: the fields and accessors the rules read
  (`rskip97`, `rskip290`, `rskip351`, `rskip535`, `hop400`,
  `min_difficulty_at`, `header_version`, `gas_limit_value`,
  `minimum_gas_price_value`, `gas_limit_low_long`), plus corrected mainnet
  values (`max_future_block_time` 60, `min_gas_limit` 3,000,000).

## Local deviations from upstream

These are deliberate. Re-apply them after any re-vendor.

| File | Deviation | Why |
|---|---|---|
| `validation/block_rules.rs` | Only `ExtraDataRule` and `PrevMinGasPriceRule` are kept | The body-dependent rules (`TxsMinGasPriceRule`, `BlockTxsMaxGasPriceRule`, `RemascValidationRule`) need a block body this header-only client never holds. |
| `validation/merged_mining.rs` | `fallback_signature_is_valid` returns `false` | Faithful check needs rskj's lenient RLP and libsecp256k1 recovery, outside this crate's trimmed deps. Fallback mining ended at RSKIP98 (orchid), below every height this client syncs. See "Known gaps". |
| `validation/header_rules.rs` | `HeaderVersionRule` reads `Header::header_version()`, which is always 0 | The trimmed header models no RSKIP-351 version field. Mainnet never activates RSKIP-351. |
| `validation/difficulty.rs`, `validation/fork_detection.rs` | `legacy_census` monitoring counters removed | `legacy_census` is a full-node metrics module, not vendored. |
| `validation/mod.rs` | `ValidationError` derives `Clone` (not `Copy`) and is `#[non_exhaustive]` | It now carries `BigUint`, which is not `Copy`. |
| `types/transaction.rs` | `#[derive(Default)]` instead of a hand-written `impl Default` | Equivalent, shorter. |
| `config.rs` | Not a copy: our trimmed config extended with the fields the rules need; one trie-dependent test removed | Avoids pulling in `rskj_genesis`/`rustock-trie`. |
| `types/header.rs` | Not a copy: our trimmed header extended with the four accessors above | Avoids pulling in `rskj_rlp`, `header_extension`, and the `KeptFields` machinery. |
| all files | `unwrap()` → `expect("...")`; formatting | Workspace lint policy. |

The coinbase-tag parser (`Tag`) used to live here. It was never upstream code,
so it moved to `crates/core/src/coinbase_tag.rs`.

## Deliberately not taken

- Execution, state (Unitrie), receipts, EVM precompiles.
- `rskj_rlp`, `rskj_genesis`, `types/header_extension.rs`, and the RSKIP-351
  versioned-header wire types.
- Block-body validation (see above).
- Snapshot serving, peer scoring, node/session state machines.

## Known gaps

- **Fallback mining below RSKIP98 (orchid) is not verified.** A header that
  claims fallback mining is reported invalid rather than checked. Unreachable
  for this client, which starts from checkpoints near the tip; on mainnet that
  is block 729,000.
- **Testnet RSKIP-351 headers (height ≥ 7,139,600).** The trimmed decoder does
  not model versioned headers. Mainnet is unaffected (`rskip351` never
  activates). The version rule will reject such headers rather than accept a
  version it cannot hash.
- **No block-body validation.** Only header rules run.
- **Gas limit and minimum gas price are stored as `U256`.** rskj reads them as
  arbitrary-size integers; a canonical header's values fit 256 bits, and a
  header that does not is not representable here.

## Verification note

The workspace excludes `crates/rsk-consensus/**` from `cargo-mutants`
(`.cargo/mutants.toml`): it carries its own upstream test suite, and a mutant
here does not change a Rust implementation we own. Code **we** own must not
live in this crate; that is why `Tag` moved to `rsk-core`.

## How to update

1. Pick an upstream revision. Prefer a commit on `main`, not a moving branch.
2. Check out that revision and diff against the recorded rev.
3. Copy `crates/core/src/validation/*`, `partial_merkle_tree.rs`, and
   `btc_block.rs` over ours.
4. Re-apply the deviations above (trim body rules, stub fallback, strip
   metrics, `expect` fixes).
5. Copy any new `config.rs`/`types/header.rs` field the rules read, adapting
   to the trimmed types.
6. Update the revision table.
7. Build and test: `cargo test -p rsk-consensus -p rsk-core`.
