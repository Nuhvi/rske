# Rske

Rske (Rootstock Edge client) is a persistent Rootstock (RSK) light client for
fast sync and local verification. Like an SPV wallet, it syncs Bitcoin and RSK
headers to disk and verifies only what it needs, aiming to be faster than rskj
or rustock while keeping storage and initial block download small enough for an
edge device.

## Project Structure

```
crates/
  rsk-core/      — side-effect-free Bitcoin + Rootstock chain state (redb): trusted checkpoints, fork tree, RSK header forest, checkpoint rules
  rsk/           — the Rske node as a library: Bitcoin header sync, coinbase tag scan, IBD scoring, checkpoint export
  cli/           — rsk-cli: a thin command-line wrapper over the `rsk` library
  btc-p2p/       — Bitcoin P2P protocol client: framed transport, version/verack handshake, headers
  rsk-consensus/ — vendored rustock consensus: Header, HeaderVerifier, ChainConfig, checkpoint, tag parser (96 tests)
  rsk-p2p/       — vendored rustock RLPx networking + rsk subprotocol + discovery (80 tests)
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
the node must first decide which Bitcoin block it can treat as practically
impossible to reorg. It stores that block as the **finality mark**: a height and
a hash. A **checkpoint** is the newest difficulty-period start at or below the
mark.

The readiness call answers one question: is the Bitcoin view final enough, and
from which block may the Rootstock scan start? The automatic call tests three
conditions:

1. the tip is recent relative to the caller's clock;
2. the cumulative work since the mark is at least the work a price-law model
   expects for the elapsed time;
3. the target block sits at the confirmation depth below the tip.

The call advances the mark to the target in the same transaction and refuses
any header whose chain does not contain the mark. A caller with no clock, or a
caller that has already checked for a partition, uses the trusted call, which
skips the first two conditions. The estimate is a config switch: a hashrate
boom can make it too low to be evidence, and a hashrate bust can make it too
high to pass.

See [Partition-safe IBD](https://github.com/Nuhvi/partition-safe-ibd) for the
derivation and backtest of the estimate.

## Acknowledgment

Reuses consensus and P2P code from
[rustock](https://github.com/SergioDemianLerner/rustock) (MIT).
