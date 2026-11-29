//! The Bitcoin header sync: download, validate and store the tail above the
//! trusted checkpoints, overlapping the fetch with validation.
//!
//! Headers come from a small pool of peers, round-robining across all of them
//! with the next batch prefetched while the current one validates. The store is
//! durable, so a re-run resumes from the tip. Every header is validated by
//! [`rsk_core::Core::submit_bitcoin_headers`]; this module only moves bytes.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use bitcoin::Network;
use bitcoin::block::BlockHash;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::Hash as _;
use bitcoin::pow::Work;
use rsk_core::{Core, Readiness};
use tracing::{info, warn};

use crate::config::Config;
use crate::peers::{Peer, Pool};

/// The caller's clock, in unix seconds. The core keeps no internal clock of its
/// own; this is where the header check and the readiness call get one.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An age in seconds, in the largest readable unit.
fn fmt_age(seconds: u64) -> String {
    const HOUR: u64 = 3_600;
    const DAY: u64 = 86_400;
    if seconds >= DAY {
        format!("{:.1} d", seconds as f64 / DAY as f64)
    } else if seconds >= HOUR {
        format!("{:.1} h", seconds as f64 / HOUR as f64)
    } else {
        format!("{seconds} s")
    }
}

/// One mark advance, with the requirement that cleared it and when it happened.
/// Whether this run looks partitioned, from what the node can see: its tip
/// against the peers' best advertised height, and how old the tip is.
///
/// This is evidence, not proof — a partition that leaves the node on a fresh
/// fork at the peers' height would pass it. It is here so a timing run can say
/// whether it was talking to the network at all.
fn partition_note(
    core: &Core,
    now: u64,
    peer_height: u64,
    peers: usize,
    finished: bool,
) -> Result<String> {
    let Some(tip) = core.tip_height()? else {
        return Ok("no tip yet, so a partition cannot be ruled out".to_string());
    };
    let Some(header) = core.header_at(tip)? else {
        return Ok("no header at the tip, so a partition cannot be ruled out".to_string());
    };
    let age = now.saturating_sub(header.time as u64);
    let behind = peer_height.saturating_sub(tip);
    // Fresh: within two hours (a block is expected every ten minutes).
    let fresh = age <= 2 * 3_600;
    let at_peers = peer_height > 0 && behind <= 2;

    Ok(if peers < 2 {
        format!("only {peers} peer connected, so a partition cannot be ruled out")
    } else if peer_height == 0 {
        "peers advertised no height, so a partition cannot be ruled out".to_string()
    } else if at_peers && fresh {
        format!(
            "no sign of a partition: tip #{tip} is at the peers' best height ({peer_height}) \
             and {} old, across {peers} peers",
            fmt_age(age)
        )
    } else if !at_peers && !finished {
        // Mid-sync this is the expected state, not evidence of a partition.
        format!("still syncing: {behind} block(s) below the peers' best height ({peer_height})")
    } else if !at_peers {
        format!(
            "the sync ended {behind} block(s) below the peers' best height ({peer_height}) \
             — possibly partitioned"
        )
    } else {
        format!("tip #{tip} is {} old — could be a partition", fmt_age(age))
    })
}

/// What a completed sync did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// Headers newly stored.
    pub headers: usize,
    /// Batches downloaded and validated.
    pub batches: usize,
    /// Canonical tip height after the sync.
    pub tip: u64,
    /// Finality mark height after the sync.
    pub finalized: u64,
    /// The readiness decision after the header sync. A not-ready decision
    /// means the RSK scan must not start.
    pub readiness: Readiness,
    /// Cumulative chain work at the tip.
    pub chainwork: Work,
    /// The greatest height advertised by the peers that drove the sync.
    pub peer_height: u64,
    /// Coinbase scan for the IBD tag window.
    pub coinbase: crate::CoinbaseReport,
    /// The IBD scoring pass, when one ran.
    pub ibd: Option<crate::IbdReport>,
}

/// A locator for our canonical tip: the last few headers (newest first), then
/// genesis as the universal fallback. A peer walks it to find the fork point
/// and serves headers after the first hash it knows.
pub(crate) fn locator(core: &Core) -> Result<Vec<BlockHash>> {
    let Some(tip) = core.tip_height()? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for height in (tip.saturating_sub(9)..=tip).rev() {
        if let Some(header) = core.header_at(height)? {
            out.push(header.block_hash());
        }
    }
    if let Some(genesis) = core.header_at(0)? {
        let hash = genesis.block_hash();
        if out.last() != Some(&hash) {
            out.push(hash);
        }
    }
    Ok(out)
}

fn start_height(core: &Core) -> Result<i32> {
    Ok(core.tip_height()?.unwrap_or(0).min(i32::MAX as u64) as i32)
}

/// Running totals for the sync report.
struct Stats {
    started: Instant,
    total: usize,
    batches: usize,
    works: Vec<Work>,
    /// The greatest advertised height across the peers driving the sync.
    peer_height: u64,
    /// Peers the run connected to (used for the partition note).
    peers: usize,
}

/// Download and validate the tail above the current tip, driving the pool of
/// `candidates`. Returns the [`SyncReport`] once every peer is caught up.
pub(crate) fn run(
    core: &Core,
    config: &Config,
    candidates: &mut VecDeque<SocketAddr>,
    cache: Option<&crate::peers::PeerCache>,
) -> Result<SyncReport> {
    let want = config.peers.max(1);
    let mut pool = Pool::new(config.user_agent.clone(), cache);
    pool.fill(candidates, want, config.limit, start_height(core)?);
    if pool.is_empty() {
        bail!("could not connect to any peer");
    }
    let summary = pool.summary();
    let mut peers = pool.into_peers();
    let n = peers.len();
    info!("{n} peer(s) connected: {summary}");

    let mut stats = Stats {
        started: Instant::now(),
        total: 0,
        batches: 0,
        works: Vec::new(),
        peer_height: peers
            .iter()
            .map(|p| p.handshake.start_height.max(0) as u64)
            .max()
            .unwrap_or(0),
        peers: n,
    };

    // Every peer is a worker; `alive[i]` marks those still usable. The sync
    // round-robins across them and prefetches the next batch while the current
    // one validates, so download overlaps the (CPU-bound) validation.
    let mut alive = vec![true; n];
    let mut cur = 0usize;
    peers[cur]
        .session
        .request_headers(&locator(core)?, BlockHash::all_zeros())?;

    loop {
        let server = peers[cur].addr;
        let headers = match peers[cur].session.read_headers() {
            Ok(headers) => headers,
            Err(e) => {
                warn!("  peer {server} dropped: {e:#}");
                alive[cur] = false;
                let Some(next) = next_alive(&alive, cur) else {
                    bail!("all peers dropped");
                };
                cur = next;
                peers[cur]
                    .session
                    .request_headers(&locator(core)?, BlockHash::all_zeros())?;
                continue;
            }
        };
        if headers.is_empty() {
            return report(core, config, &stats);
        }

        // Prefetch the next batch on another peer *before* validating this one.
        let last = headers.last().context("non-empty headers")?.block_hash();
        cur = prefetch(&mut peers, &mut alive, cur, last)?;

        let first = core.tip_height()?.unwrap_or(0) + 1;
        let now = unix_now();
        let out = core.submit_bitcoin_headers(&headers, now)?;
        stats.batches += 1;
        stats.total += out.accepted;
        stats
            .works
            .push(core.chainwork()?.context("chainwork after submission")?);
        let tip = core.tip_height()?.context("tip after submission")?;
        let seen = first + out.accepted as u64 - 1;

        // Print the first handful, then every 20th batch, so a long run stays
        // readable. Until the first advance, show how far along the requirement is.
        if stats.batches <= 10 || stats.batches.is_multiple_of(20) {
            let percent = if stats.peer_height > 0 {
                format!(" {:>5.1}%", 100.0 * seen as f64 / stats.peer_height as f64)
            } else {
                String::new()
            };
            let rate = stats.total as f64 / stats.started.elapsed().as_secs_f64().max(0.001);
            let live = alive.iter().filter(|a| **a).count();
            info!(
                "[{:>4}] headers {first}..={seen}  tip {tip}{percent}  {rate:.0} h/s  peer {server} ({live}/{n} up)",
                stats.batches
            );
        }
    }
}

/// The next alive peer after `from`, round-robin.
fn next_alive(alive: &[bool], from: usize) -> Option<usize> {
    let n = alive.len();
    (1..=n).map(|step| (from + step) % n).find(|&p| alive[p])
}

/// Send the next `getheaders` (for the batch after `last`) to an alive peer,
/// round-robin, returning whichever peer now holds the outstanding request. A
/// peer whose send fails is marked dead; if every other peer is gone, the peer
/// we just read from is reused (single-peer fallback).
fn prefetch(peers: &mut [Peer], alive: &mut [bool], from: usize, last: BlockHash) -> Result<usize> {
    let n = peers.len();
    for step in 1..=n {
        let p = (from + step) % n;
        if !alive[p] {
            continue;
        }
        match peers[p]
            .session
            .request_headers(&[last], BlockHash::all_zeros())
        {
            Ok(()) => return Ok(p),
            Err(e) => {
                warn!("  peer {} dropped (request): {e:#}", peers[p].addr);
                alive[p] = false;
            }
        }
    }
    peers[from]
        .session
        .request_headers(&[last], BlockHash::all_zeros())?;
    Ok(from)
}

/// The end-of-run summary and the invariants that say the sync was real.
fn report(core: &Core, config: &Config, stats: &Stats) -> Result<SyncReport> {
    let tip = core.tip_height()?.context("no tip after sync")?;
    let elapsed = stats.started.elapsed().as_secs_f64();
    info!(
        "\nsynced {} headers in {} batches over {elapsed:.1}s ({:.0} headers/s); tip {tip}",
        stats.total,
        stats.batches,
        stats.total as f64 / elapsed.max(0.001)
    );

    // 1. We reached the peer's advertised height.
    if stats.peer_height > 0 {
        anyhow::ensure!(
            tip >= stats.peer_height,
            "tip {tip} is below the peer's advertised height {}",
            stats.peer_height
        );
        info!(
            "peer advertised height {}; our tip is {tip}",
            stats.peer_height
        );
    }

    // 2. Cumulative work grew monotonically with the tip.
    for window in stats.works.windows(2) {
        anyhow::ensure!(
            window[1] > window[0],
            "cumulative work did not increase across a batch"
        );
    }
    let chainwork = core.chainwork()?.context("chainwork after sync")?;
    info!("chainwork: {chainwork} (log2 {:.1})", chainwork.log2());

    // 3. Genesis survived and the best chain contains the finality mark.
    let genesis = core.header_at(0)?.context("genesis pruned")?;
    anyhow::ensure!(
        genesis.block_hash() == genesis_block(config.network).header.block_hash(),
        "genesis hash changed"
    );
    let mark = core
        .finality_mark()?
        .context("no finality mark after sync")?;
    anyhow::ensure!(
        core.header_at(mark.height)?
            .is_some_and(|header| header.block_hash() == mark.hash),
        "the best chain does not contain the finality mark"
    );

    // 4. Readiness. The mark is the block the RSK scan may start from. The
    //    automatic call runs on mainnet; every other network has no automatic
    //    evidence and needs the trusted call.
    let now = unix_now();
    let readiness = if config.network == Network::Bitcoin {
        core.check_rootstock_ibd_readiness(now)?
    } else {
        Readiness::Ready(core.check_rootstock_ibd_readiness_trusted()?)
    };
    match &readiness {
        Readiness::Ready(block) => info!(
            "readiness: ready at mark #{} ({}){}",
            block.height,
            block.hash,
            match now.checked_sub(block.time) {
                Some(age) => format!(", {} old", fmt_age(age)),
                None => String::new(),
            }
        ),
        Readiness::NotReady(reason) => {
            warn!("readiness: not ready ({reason:?}); the RSK scan is skipped");
        }
    }

    // 5. Whether this run looked partitioned. Evidence, not proof: a fork served
    // at the peers' height would pass it, but a stale or lagging tip will not.
    match partition_note(core, now, stats.peer_height, stats.peers, true) {
        Ok(note) => info!("partition: {note}"),
        Err(e) => warn!("partition: could not judge partitioning: {e}"),
    }

    let finalized = core.finalized_height()?.unwrap_or(0);
    Ok(SyncReport {
        headers: stats.total,
        batches: stats.batches,
        tip,
        finalized,
        readiness,
        chainwork,
        peer_height: stats.peer_height,
        coinbase: crate::CoinbaseReport::default(),
        ibd: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Network;

    /// A temp store initialized with the embedded trusted checkpoints. The temp
    /// dir must outlive the store.
    fn initialized() -> (tempfile::TempDir, Core) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::open(&dir.path().join("chain.redb"), Network::Bitcoin).unwrap();
        (dir, core)
    }

    #[test]
    fn locator_is_the_tip_then_genesis() {
        let (_dir, core) = initialized();
        let checkpoints = rsk_core::btc::checkpoints::parse().unwrap();

        // Only the tip boundary is within the last ten heights; genesis is
        // always appended as the fallback.
        let loc = locator(&core).unwrap();
        assert_eq!(
            loc.first(),
            Some(&checkpoints.last().unwrap().1.block_hash())
        );
        assert_eq!(loc.last(), Some(&checkpoints[0].1.block_hash()));
        assert_eq!(loc.len(), 2);
    }
}
