# rsk-p2p

Rootstock P2P wire protocol: RLPx framing and handshake, devp2p discovery
messages, and the `rsk`, `eth`, `snap`, and `p2p` subprotocol messages. Wire
mechanics only; peer selection and chain state live with the caller.

## Where it comes from

This crate is a trimmed copy of the `crates/networking` crate of **Rustock**, a
Rust Rootstock node. It is **vendored**, not imported as a dependency, so it
can be kept small.

- **Upstream project:** Rustock.
- **Upstream repository:** <https://github.com/Rustock-dev/Rustock>
  (the website <https://rustock.dev> points here).
- **Old repository:** `SergioDemianLerner/rustock` was archived and is now
  `SergioDemianLerner/rustock-deprecated`. Do not follow it.
- **License:** MIT.

## Revision history

| What | Upstream rev | Date |
|---|---|---|
| Originally vendored (commit `77cc19e`) | `b35f713` | 2026-10-07 |
| Upstream HEAD observed when this file was written | `a9b3b4f` | 2026-11-29 |

`b35f713` is the last upstream commit on `main` at or before the vendoring
date. Reproduce the snapshot with:

```sh
git clone https://github.com/Rustock-dev/Rustock
git -C Rustock checkout b35f713
```

## What was ported from `a9b3b4f`

Two hardening fixes in code that parses untrusted peer input, from the
upstream commit "nothing a stranger sends can panic the node":

- `rlpx/frame.rs`: a long-form list length in a frame's header-data is added
  with `saturating_add`, so an 8-byte length a peer chooses cannot overflow and
  panic the read loop.
- `rlpx/ecies.rs`: the initiator's auth signature is held to 65 bytes before
  its `r, s, v` parts are read, so a wrong-length signature is an error rather
  than a slice panic.

The rest of `rsk-p2p` is at the snapshot revision. Upstream's newer work here
is mostly server-side (announcing, relaying, serving blocks, new `rsk`
messages), which a header-only client does not run.

## Local deviations from upstream

These are deliberate. Re-apply them after any re-vendor.

| File | Deviation | Why |
|---|---|---|
| `protocol/rsk.rs` | `BlockHeadersResponse` carries `raw: Vec<Bytes>`, the exact wire bytes of each header, positionally aligned with `headers` | Java's RLP is non-canonical (leading-zero `BigInteger` bytes), so a consensus hash must be taken over the peer's bytes, not a re-encode. |
| `config.rs` (upstream `node.rs`) | Module renamed `node` → `config` | The light client's `NodeConfig` is configuration, not a node. |
| `protocol/snap.rs`, `protocol/rsk.rs` | Two tests assert transaction-byte fidelity instead of a trie root | They used `ordered_tx_trie_root` from `rustock-trie`, which is not vendored. |
| all files | `rustock_core::…` → `rsk_consensus::…`; formatting and `expect` fixes | Crate rename and workspace lint policy. |

## Deliberately not taken

`crates/networking` also contains a peer store, discovery table, outbound
connector, peer-exchange handler, scoring, and a session state machine. None of
that is vendored: this crate stops at wire encode/decode and the handshake.

## How to update

1. Pick an upstream revision. Prefer a commit on `main`, not a moving branch.
2. Check out that revision and diff against the recorded rev.
3. Copy `crates/networking/src` → `crates/rsk-p2p/src`.
4. Re-apply the deviations above.
5. Update the revision table.
6. Build and test: `cargo test -p rsk-p2p -p rsk`.
