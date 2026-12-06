# Rske

Rske (Rootstock Edge client) is a persistent Rootstock (RSK) light client for
fast sync and local verification. Like an SPV wallet, it syncs Bitcoin and RSK
headers to disk and verifies only what it needs, aiming to be faster than rskj
or rustock while keeping storage and initial block download small enough for an
edge device.

## Project Structure

```
crates/
  core/          — rsk-core: side-effect-free Bitcoin + Rootstock chain state (redb): trusted checkpoints, fork tree, RSK header forest, checkpoint rules
  rsk/           — the Rske node as a library: Bitcoin header sync, coinbase tag scan, IBD scoring, checkpoint export
  cli/           — rsk-cli: a thin command-line wrapper over the `rsk` library
  btc-p2p/       — Bitcoin P2P protocol client: framed transport, version/verack handshake, headers
  rsk-consensus/ — vendored Rustock consensus: Header, HeaderVerifier, ChainConfig, checkpoint
  rsk-p2p/       — vendored Rustock RLPx networking + rsk subprotocol + discovery
```

## Usage

```bash
# sync Bitcoin headers, scan tags, and run IBD into ./data/rske/chain.redb
# (RSK peers default to the shipped bootnodes; override with --rsk-peer)
cargo run -p rsk-cli -- sync

# write the store's finalized period boundaries as a checkpoints.txt
cargo run -p rsk-cli -- export-checkpoints > checkpoints.txt
```

See `cargo run -p rsk-cli -- <command> --help` for the flags of each command.

## How it works

![finality-scan](./docs/finality-scan.gif)

### Syncing Bitcoin headers first

First, we sync Bitcoin headers like any SPV wallet.

Second, because our Rootstock checkpoints are derived from evidence on Bitcoin,
the node must decide which Bitcoin block it can treat as practically impossible
to reorg. It stores that block as the **Bitcoin final block**: a height and a
hash. A **checkpoint** is the newest difficulty-period start at or below that
block.

A header submission that carries a clock advances the block, in the same
transaction that stores the headers. The advance moves the block to the
confirmation depth below the tip, which defaults to `COINBASE_MATURITY`, when
the chain meets the bar. The bar is the cumulative work the bottom hashrate
power law expects for the elapsed time, times a margin. The law is fitted
directly to the 2014-2024 difficulty periods; the bottom is the median line
divided by 4.05. The margin is the distance from the hashrate that the stored
block implies to the median law, and a weight with a 2.6-year time constant
decays that distance as the block ages. A hashrate boom raises the bar and a
bust lowers it, so the rule answers with the network's own level. The fit starts
in 2014; a clocked mainnet open refuses a spine whose final block is before
2014, so it must reach a post-2014 checkpoint. A clockless core is exempt: it
never runs the bar and advances only on explicit trust.

A submission whose chain does not contain the final block is refused. An
advance prunes a fork the new block excludes, up to its first divergence from
the canonical chain; a fork above the block, or a canonical prefix, stays. A
caller with no clock, such as one that proves the chain inside a ZK prover,
opens a `Core<Clockless>`: its header submissions skip the future-time check
and the automatic advance. It can call `trust_best_chain()` to advance the
block to the same depth explicitly, without the bar. That call is also
available to a clocked core. The bar is a mainnet rule: a test network gets a
zero bar, so the depth alone decides there.

See [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd) for the
derivation and the backtest of the bar and the margin.

## Acknowledgment

Reuses consensus and P2P code from
[Rustock](https://github.com/Rustock-dev/Rustock) (MIT). It is vendored rather
than imported; the old `SergioDemianLerner/rustock` repository is archived. The
vendored revision and the local deviations are recorded in the crate READMEs:
[`rsk-consensus`](./crates/rsk-consensus/README.md) and
[`rsk-p2p`](./crates/rsk-p2p/README.md).
