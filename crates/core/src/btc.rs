//! Finding the Bitcoin canonical chain — the Electrum SPV model.
//!
//! This is the side-effect-free core's chain logic. It mirrors Electrum's
//! `BlockchainManager`: a **tree of chains** (forks), each with a `forkpoint`
//! and a `parent`, and the **best chain** is the one with the most cumulative
//! work. Incoming headers are attached to whichever chain they extend; a header
//! whose parent is a known block but not a chain tip starts a **new fork**,
//! which is kept (not rejected) and can later win if it becomes heavier.
//!
//! The **trusted checkpoints** are one header per difficulty period, at the
//! period's first height (`P` blocks, 2016 on every network). They come from
//! this crate's embedded `checkpoints.txt`, from genesis on every other
//! network, or from a caller list. "Checkpoint" in this module always means
//! that Bitcoin period start — never an RSK checkpoint (a trusted RSK block)
//! and never a CPV sample. Because Bitcoin difficulty is constant within a
//! period, each trusted checkpoint pins the work of its whole period, so the
//! cumulative work of the *entire* chain is known without holding every block.
//!
//! The set is fixed at each open. An open adopts a configured entry above the
//! stored floor, then prunes every fork that does not carry the highest entry
//! and every initial-chain header below it that is not an entry. A submission
//! never extends the set. The **checkpoint floor** is the highest stored entry;
//! a new fork at or below it is refused.
//!
//! The **Bitcoin final block** is a stored block identity with teeth. A
//! submission that carries a clock advances it, and [`Core::trust_best_chain`]
//! advances it without one; those two are the only writers after open. A
//! submission whose chain does not contain the block is refused. A move trims
//! the forks that exclude the block, at their first divergence from the
//! canonical chain. The bar that a submission must meet is in
//! [`crate::btc::finality`].
//!
//! Deliberate simplifications, stated explicitly so they are easy to revisit:
//!
//! - The trusted checkpoints are trusted wholesale. Nothing below the first
//!   one is ever validated.
//! - Version and transaction/merkle checks are not made: the core has no
//!   internal clock (the caller supplies `now`), and those checks add no SPV
//!   value. See [`crate::btc::validation`] for the exact rule set.

use alloy_primitives::U256;
use bitcoin::Network;
use bitcoin::block::BlockHash;
use bitcoin::block::Header as BitcoinHeader;
use bitcoin::blockdata::constants::genesis_block;
use bitcoin::consensus::{Encodable, Params};
use bitcoin::hashes::Hash;
use bitcoin::merkle_tree::MerkleBlock;
use bitcoin::pow::{CompactTarget, Work};
use bitcoin::transaction::Transaction;

use crate::Core;
use crate::clock::{ClockMode, ClockModeKind, Clocked, Clockless};
use crate::error::Error;
use crate::store::{BtcReads, CoinbaseRow, DIFFICULTY_PERIOD, ReadTxn, WriteTxn};
use rsk_consensus::validation::merged_mining::Tag;

use self::finality::{
    bar, depth_target, effective_clock, highest_stored_at_or_below, is_above_mark, work_meets,
};

pub mod checkpoints;
pub mod finality;
pub mod validation;

/// A canonical coinbase transaction and the partial merkle tree that proves it
/// belongs to the block at `height`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coinbase {
    pub height: u64,
    pub block_hash: BlockHash,
    /// The full non-witness coinbase transaction.
    pub coinbase: Transaction,
    /// The BIP37 proof: the block header plus the partial merkle tree.
    pub merkle_block: MerkleBlock,
}

/// The cached tag state of one stored coinbase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoinbaseTag {
    /// No canonical coinbase row at this height.
    Missing,
    /// The coinbase is stored and carries no tag.
    Untagged,
    /// The coinbase is stored and carries this tag.
    Tagged(Tag),
    /// The row predates tag caching; the caller may parse and backfill it.
    Legacy,
}

/// The BIP34 height data element in a coinbase scriptSig, as BIP37 must insert
/// it into a bloom filter.
///
/// BIP34 makes the block height the first item of the coinbase scriptSig.
/// For every height in Rootstock's range (`> 227_836`) that is a minimally
/// encoded little-endian script number, so a filter containing these bytes
/// matches the coinbase's input-script data element.
///
/// Returns an empty vector for heights `0..=16`: BIP34 encodes those with the
/// `OP_0..OP_16` opcodes, which are not data pushes, so a bloom filter cannot
/// match the height. Callers in that range must fetch the full block; RSK never
/// asks for them.
pub fn bip34_height(height: u64) -> Vec<u8> {
    if height <= 16 {
        return Vec::new();
    }
    let mut bytes = height.to_le_bytes().to_vec();
    while bytes.len() > 1 && bytes.last() == Some(&0) {
        bytes.pop();
    }
    // Script numbers are sign-magnitude: a high bit needs a zero pad byte.
    if bytes.last().is_some_and(|byte| byte & 0x80 != 0) {
        bytes.push(0);
    }
    bytes
}

/// Streams the finalized period boundaries at or below the finality mark.
///
/// Created by [`Core::finalized_checkpoints`]. Holds one read snapshot while it
/// yields rows.
pub struct FinalizedCheckpoints {
    txn: Option<ReadTxn>,
    best: u64,
    next: u64,
    finalized: u64,
}

impl FinalizedCheckpoints {
    fn empty() -> Self {
        Self {
            txn: None,
            best: 0,
            next: 0,
            finalized: 0,
        }
    }
}

impl Iterator for FinalizedCheckpoints {
    type Item = Result<(u64, BitcoinHeader), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let txn = self.txn.as_ref()?;
        while self.next <= self.finalized {
            let height = self.next;
            self.next = self.next.saturating_add(DIFFICULTY_PERIOD);
            match txn.header_at(self.best, height) {
                Ok(Some(header)) => return Some(Ok((height, header))),
                Ok(None) => continue,
                Err(error) => {
                    self.txn = None;
                    return Some(Err(error));
                }
            }
        }
        self.txn = None;
        None
    }
}

/// Streams cached coinbase tag states for a height range.
///
/// Created by [`Core::coinbase_tags`]. Holds one read snapshot and fetches rows
/// in bounded chunks, so a caller can stop early without materialising the
/// whole range.
pub struct CoinbaseTags {
    txn: ReadTxn,
    next: Option<u64>,
    end: u64,
    buffer: std::vec::IntoIter<(u64, CoinbaseTag)>,
}

impl Iterator for CoinbaseTags {
    type Item = Result<(u64, CoinbaseTag), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        const CHUNK: u64 = 256;
        loop {
            if let Some(item) = self.buffer.next() {
                return Some(Ok(item));
            }
            let from = self.next?;
            if from > self.end {
                self.next = None;
                return None;
            }
            let chunk_end = from.saturating_add(CHUNK - 1).min(self.end);
            match self.txn.coinbase_tags(from, chunk_end) {
                Ok(rows) => {
                    self.next = (chunk_end < self.end).then_some(chunk_end + 1);
                    self.buffer = rows.into_iter();
                }
                Err(error) => {
                    self.next = None;
                    self.buffer = Vec::new().into_iter();
                    return Some(Err(error));
                }
            }
        }
    }
}

/// Outcome of a [`Core::submit_bitcoin_headers`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitBitcoinOutcome {
    /// Headers newly accepted and stored (across whatever fork they landed on).
    pub accepted: usize,
    /// The best fork before this batch. Always `Some` on a successful
    /// submission; the `Option` only mirrors a store that has no chain.
    pub prev_best_fork: Option<u64>,
    /// The chain that is best after this batch.
    pub best_fork: Option<u64>,
    /// Canonical tip height after this batch.
    pub tip_height: u64,
}

/// The Bitcoin final block as the caller sees it: the stored block identity
/// and the header's own time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BtcFinalBlock {
    pub height: u64,
    pub hash: BlockHash,
    /// The stored header's time, in unix seconds. Zero when the block is not
    /// stored.
    pub time: u64,
}

impl<M: ClockMode> Core<M> {
    /// Apply the configured trusted checkpoints to the store: initialize a
    /// fresh store, or refuse a stored checkpoint that the configuration
    /// disagrees with.
    ///
    /// The checkpoints are a crate decision, so a store always reopens against
    /// the same chain identity. An open never extends the chain: a configured
    /// entry above the stored tip is ignored, and an entry whose header the
    /// store does not hold is an error.
    ///
    /// The store also records this core's clock mode. A store written in the
    /// other mode is refused; a store from before the mode was recorded is
    /// treated as clocked.
    pub(crate) fn initialize_with_checkpoints(&self) -> Result<(), Error> {
        let mode = M::KIND;
        let entries = self.config.resolve_checkpoints()?;
        {
            let txn = self.store.read()?;
            // The network is recorded when the store is initialized. Refuse a
            // different one before any header is validated against the wrong
            // parameters.
            if let Some(stored) = txn.network()?
                && stored != self.config.params.network
            {
                return Err(Error::NetworkMismatch {
                    stored,
                    opened: self.config.params.network,
                });
            }
            let has_chain = txn.fork_meta(0)?.is_some();
            match txn.clock_mode()? {
                Some(stored) if stored != mode => {
                    return Err(Error::ClockModeMismatch {
                        stored,
                        opened: mode,
                    });
                }
                Some(_) => {}
                // A store from before the mode was recorded is treated as
                // clocked; a clockless open cannot claim it.
                None if has_chain && mode != ClockModeKind::Clocked => {
                    return Err(Error::ClockModeMismatch {
                        stored: ClockModeKind::Clocked,
                        opened: mode,
                    });
                }
                None => {}
            }
            if has_chain {
                let best = txn.best_fork()?.unwrap_or(0);
                let tip = txn.fork_tip(best)?.map_or(0, |(height, _)| height);
                for (height, header) in &entries {
                    if *height > tip {
                        continue;
                    }
                    let stored = match txn.header_at(best, *height)? {
                        Some(header) => Some(header),
                        None => txn.checkpoint_at(*height)?,
                    };
                    match stored {
                        Some(stored) if stored.block_hash() != header.block_hash() => {
                            return Err(Error::CheckpointMismatch {
                                height: *height,
                                stored: stored.block_hash(),
                                configured: header.block_hash(),
                            });
                        }
                        None => {
                            return Err(Error::Internal(format!(
                                "no stored header at checkpoint height {height}"
                            )));
                        }
                        Some(_) => {}
                    }
                }

                // Adopt every entry at or below the tip. The comparison above
                // proved each one matches the stored header, so rewriting an
                // entry the store already holds is a no-op. Then prune the
                // forks and headers that the highest entry leaves behind.
                let txn = self.store.write()?;
                let adopted: Vec<(u64, BitcoinHeader)> = entries
                    .iter()
                    .filter(|(height, _)| *height <= tip)
                    .copied()
                    .collect();
                if !adopted.is_empty() {
                    txn.put_checkpoint_rows(&adopted)?;
                }
                txn.prune_to_floor()?;
                // Raise the mark to the highest checkpoint the store holds at
                // or below the best tip. Use the stored floor, not only the
                // configured entries: a store from the old runtime ladder can
                // hold a checkpoint above the mark that the configuration no
                // longer names, and `prune_to_floor` just used it. The prune
                // keeps that entry on every surviving fork and makes one of
                // them best, so the floor is on the best chain.
                if let Some(best) = txn.best_fork()?
                    && let Some((tip, _)) = txn.fork_tip(best)?
                    && let Some(floor) = txn.checkpoint_floor()?
                    && floor <= tip
                {
                    let entry = txn.checkpoint_at(floor)?.ok_or_else(|| {
                        Error::Internal(format!("no stored checkpoint at the floor {floor}"))
                    })?;
                    let on_best = txn.header_at(best, floor)?;
                    if on_best.map(|header| header.block_hash()) != Some(entry.block_hash()) {
                        return Err(Error::Internal(format!(
                            "the checkpoint floor {floor} is not on the best chain"
                        )));
                    }
                    if txn.finalized_height()?.is_none_or(|mark| floor > mark) {
                        txn.set_finalized(floor, entry.block_hash())?;
                    }
                }
                txn.set_clock_mode(mode)?;
                txn.commit()?;
                return Ok(());
            }
        }

        if entries.is_empty() {
            let txn = self.store.write()?;
            txn.set_clock_mode(mode)?;
            txn.commit()?;
            return Ok(());
        }
        let txn = self.store.write()?;
        txn.put_checkpoints(&entries)?;
        txn.set_network(self.config.params.network)?;
        txn.set_clock_mode(mode)?;
        txn.commit()
    }

    /// The best (heaviest) chain id, if the store is initialized.
    pub fn best_fork(&self) -> Result<Option<u64>, Error> {
        self.store.read()?.best_fork()
    }

    /// The canonical tip height, if the store is initialized.
    pub fn tip_height(&self) -> Result<Option<u64>, Error> {
        let txn = self.store.read()?;
        match txn.best_fork()? {
            None => Ok(None),
            Some(f) => Ok(txn.fork_tip(f)?.map(|(h, _)| h)),
        }
    }

    /// Cumulative proof-of-work of the best chain through its tip — the number
    /// chain selection compares across forks, observable from outside the
    /// crate (drivers print it; nothing in the logic depends on it).
    pub fn chainwork(&self) -> Result<Option<Work>, Error> {
        let txn = self.store.read()?;
        match txn.best_fork()? {
            None => Ok(None),
            Some(best) => txn.fork_chainwork(best),
        }
    }

    /// Cumulative proof-of-work of the best chain at `height`.
    pub fn chainwork_at(&self, height: u64) -> Result<Option<Work>, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(None);
        };
        txn.work_at(best, height)
    }

    /// The **Bitcoin final block** as a stored block identity: height, hash and
    /// the stored header's time. It is monotone in height and `None` before the
    /// store is initialized. After open, only a submission that carries a clock
    /// and [`Core::trust_best_chain`] move it.
    pub fn btc_final_block(&self) -> Result<Option<BtcFinalBlock>, Error> {
        let txn = self.store.read()?;
        let Some((height, hash)) = txn.finalized_mark()? else {
            return Ok(None);
        };
        let time = match txn.locate(&hash)? {
            Some((fork, stored_height)) => txn
                .header_at(fork, stored_height)?
                .map_or(0, |header| u64::from(header.time)),
            None => 0,
        };
        Ok(Some(BtcFinalBlock { height, hash, time }))
    }

    /// The Bitcoin final block height. It may be any height, monotone, and
    /// `None` before the store is initialized.
    pub fn btc_final_height(&self) -> Result<Option<u64>, Error> {
        Ok(self.btc_final_block()?.map(|block| block.height))
    }

    /// The newest **Bitcoin period boundary** at or below the mark. This is
    /// what a Rootstock tail starts from: a boundary is a stable period start,
    /// while the mark itself is only a reorg depth.
    pub fn finalized_checkpoint(&self) -> Result<Option<u64>, Error> {
        Ok(self
            .btc_final_height()?
            .map(|mark| (mark / DIFFICULTY_PERIOD) * DIFFICULTY_PERIOD))
    }

    /// The work of the first difficulty period after `tail_start`:
    /// `work[tail_start .. tail_start + DIFFICULTY_PERIOD)`, or `None` if that
    /// period is not stored. Rootstock's tail work is measured against 2/3 of
    /// this. `tail_start` is a checkpoint ([`Core::finalized_checkpoint`]), then
    /// one period at a time back from it.
    pub fn btc_tail_work(&self, tail_start: u64) -> Result<Option<Work>, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(None);
        };
        let end_height = tail_start.saturating_add(DIFFICULTY_PERIOD);
        let (Some(begin), Some(end)) = (
            txn.work_at(best, tail_start)?,
            txn.work_at(best, end_height)?,
        ) else {
            return Ok(None);
        };
        Ok(Some(end - begin))
    }

    /// The **Bitcoin period boundaries** at or below the finality mark, in
    /// height order (height `0` first).
    ///
    /// A height is one exactly when it starts a difficulty period
    /// ([`finality::is_checkpoint`]) *and* the mark has reached it. These are
    /// the headers safe to treat as irreversible, e.g. to embed as trusted
    /// checkpoints. The tip's nearest boundary is deliberately **excluded**: the
    /// mark never reaches into the last [`finality::COINBASE_MATURITY`] blocks.
    pub fn finalized_checkpoints(&self) -> Result<FinalizedCheckpoints, Error> {
        let txn = self.store.read()?;
        let Some(finalized) = txn.finalized_height()? else {
            return Ok(FinalizedCheckpoints::empty());
        };
        let Some(best) = txn.best_fork()? else {
            return Ok(FinalizedCheckpoints::empty());
        };
        Ok(FinalizedCheckpoints {
            txn: Some(txn),
            best,
            next: 0,
            finalized,
        })
    }

    /// Height of a known block hash on the canonical chain, if it is canonical.
    pub fn height_of(&self, hash: &BlockHash) -> Result<Option<u64>, Error> {
        let txn = self.store.read()?;
        let Some((fork, height)) = txn.locate(hash)? else {
            return Ok(None);
        };
        Ok(is_canonical_at(&txn, fork, height)?.then_some(height))
    }

    /// The header at `height` on the canonical chain, if stored.
    pub fn header_at(&self, height: u64) -> Result<Option<BitcoinHeader>, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(None);
        };
        txn.header_at(best, height)
    }

    /// The stored canonical coinbase at `height`, if it is present and still
    /// matches the canonical header.
    ///
    /// The proof is re-verified on read, so a corrupted row is an error rather
    /// than a silently wrong coinbase. A row left over from a reorg (its block
    /// hash no longer canonical) reads as `None`; the sync refetches it.
    pub fn coinbase_at(&self, height: u64) -> Result<Option<Coinbase>, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(None);
        };
        let Some(header) = txn.header_at(best, height)? else {
            return Ok(None);
        };
        let Some(row) = txn.coinbase_at(height)? else {
            return Ok(None);
        };
        if row.block_hash != header.block_hash().to_byte_array() {
            return Ok(None);
        }

        let merkle_block: MerkleBlock = bitcoin::consensus::deserialize(&row.merkle_block)
            .map_err(|e| Error::CoinbaseDecode {
                height,
                detail: e.to_string(),
            })?;
        let coinbase: Transaction =
            bitcoin::consensus::deserialize(&row.coinbase).map_err(|e| Error::CoinbaseDecode {
                height,
                detail: e.to_string(),
            })?;
        verify_coinbase(height, header.block_hash(), &coinbase, &merkle_block)?;
        Ok(Some(Coinbase {
            height,
            block_hash: header.block_hash(),
            coinbase,
            merkle_block,
        }))
    }

    /// The cached tag state at `height`, without re-verifying the coinbase proof.
    ///
    /// The row was verified when it was written; this fast path exists so a
    /// repeat tag scan does not re-run merkle verification for every cached
    /// coinbase. A row written before tag caching returns
    /// [`CoinbaseTag::Legacy`], and the caller can parse/backfill it once.
    pub fn coinbase_tag_at(&self, height: u64) -> Result<CoinbaseTag, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(CoinbaseTag::Missing);
        };
        let Some(header) = txn.header_at(best, height)? else {
            return Ok(CoinbaseTag::Missing);
        };
        let Some(row) = txn.coinbase_at(height)? else {
            return Ok(CoinbaseTag::Missing);
        };
        if row.block_hash != header.block_hash().to_byte_array() {
            return Ok(CoinbaseTag::Missing);
        }
        Ok(match row.tag {
            Some(payload) => CoinbaseTag::Tagged(Tag::from_payload(&payload)),
            None => CoinbaseTag::Legacy,
        })
    }

    /// Cached tag states for every height in `from..=to`, in one read snapshot.
    ///
    /// This is the bulk form of [`Core::coinbase_tag_at`] for the backwards tag
    /// scan: opening one transaction for the whole range avoids paying redb's
    /// snapshot cost hundreds of times per run.
    pub fn coinbase_tags(&self, from: u64, to: u64) -> Result<CoinbaseTags, Error> {
        Ok(CoinbaseTags {
            txn: self.store.read()?,
            next: Some(from),
            end: to,
            buffer: Vec::new().into_iter(),
        })
    }

    /// Backfill the cached tag on an existing coinbase row.
    pub(crate) fn set_coinbase_tag_impl(
        &self,
        height: u64,
        tag: Option<Tag>,
    ) -> Result<bool, Error> {
        let txn = self.store.write()?;
        let updated = txn.update_coinbase_tag(height, tag.map(Tag::to_payload))?;
        if updated {
            txn.commit()?;
        }
        Ok(updated)
    }

    /// Store a canonical coinbase and its inclusion proof.
    ///
    /// The proof must be for the canonical header at `height`, and the coinbase
    /// must be the transaction at index 0 in that block. The write is rejected
    /// otherwise, so the table cannot be filled with a fork's coinbase or a
    /// proof for another block.
    pub(crate) fn store_coinbase_impl(
        &self,
        height: u64,
        block_hash: BlockHash,
        coinbase: &Transaction,
        merkle_block: &MerkleBlock,
    ) -> Result<(), Error> {
        let txn = self.store.write()?;
        let best = txn.best_fork()?.ok_or(Error::NoChain)?;
        let header = txn
            .header_at(best, height)?
            .ok_or(Error::CoinbaseNotCanonical { height, block_hash })?;
        if header.block_hash() != block_hash {
            return Err(Error::CoinbaseNotCanonical { height, block_hash });
        }
        verify_coinbase(height, block_hash, coinbase, merkle_block)?;

        let mut proof = Vec::new();
        merkle_block
            .consensus_encode(&mut proof)
            .expect("encoding to vec is infallible");
        let mut raw = Vec::new();
        coinbase
            .consensus_encode(&mut raw)
            .expect("encoding to vec is infallible");
        txn.put_coinbase(
            height,
            CoinbaseRow {
                block_hash: block_hash.to_byte_array(),
                merkle_block: proof,
                coinbase: raw,
                tag: Tag::parse(coinbase).map(Tag::to_payload),
            },
        )?;
        txn.commit()
    }

    /// The lowest height the coinbase table is allowed to hold: the newest
    /// finalized difficulty-period boundary. Before the first boundary has
    /// settled (a store initialized at genesis, or a very fresh store), this falls
    /// back to one
    /// period below the tip rather than allowing a scan to walk the whole chain.
    ///
    /// The table is **sparse**, not a complete window: the IBD scan fetches only
    /// the coinbases it reads. This is that scan's retention floor, and
    /// [`Core::submit_bitcoin_headers`] deletes rows below a newly reached boundary.
    pub fn coinbase_retention_floor(&self) -> Result<Option<u64>, Error> {
        let Some(tip) = self.tip_height()? else {
            return Ok(None);
        };
        Ok(Some(match self.finalized_checkpoint()? {
            Some(checkpoint) if checkpoint > 0 => checkpoint,
            _ => tip.saturating_sub(DIFFICULTY_PERIOD),
        }))
    }

    /// Apply the coinbase retention policy now: drop rows below the newest
    /// finalized checkpoint and any row whose block is no longer canonical.
    /// Returns the number of rows removed.
    ///
    /// A submission drops a row whose block stops being canonical when the
    /// best chain changes. The advance does not prune coinbase rows; this
    /// method is the maintenance pass that also applies the retention floor.
    pub(crate) fn prune_coinbases_impl(&self) -> Result<usize, Error> {
        let txn = self.store.write()?;
        let mut removed = txn.prune_non_canonical_coinbases()?;
        if let Some(checkpoint) = txn
            .finalized_height()?
            .map(|mark| (mark / DIFFICULTY_PERIOD) * DIFFICULTY_PERIOD)
        {
            removed += txn.delete_coinbases_below(checkpoint)?;
        }
        txn.commit()?;
        Ok(removed)
    }

    /// True if `hash` is the canonical block at `height`.
    ///
    /// Test-only: nothing outside the core reads it.
    #[cfg(test)]
    pub fn is_canonical(&self, height: u64, hash: &BlockHash) -> Result<bool, Error> {
        let txn = self.store.read()?;
        let Some(best) = txn.best_fork()? else {
            return Ok(false);
        };
        Ok(txn
            .header_at(best, height)?
            .is_some_and(|h| h.block_hash() == *hash))
    }

    /// Validate and store a contiguous ascending run of headers, attaching them
    /// to whichever chain they extend — Electrum's `can_connect` model.
    ///
    /// For each run:
    ///
    /// - The first header's parent must be a known block. If that block is a
    ///   chain tip, the run extends that chain; otherwise it starts a **new
    ///   fork** (kept, not rejected).
    /// - Every header is PoW-, target-range-, continuity-, difficulty-,
    ///   median-time-past- and future-time-checked
    ///   (see [`crate::btc::validation`]).
    /// - The best chain is re-selected by cumulative work; a fork only wins
    ///   when it is strictly heavier.
    /// - A fork whose `forkpoint` is at or below the checkpoint floor is
    ///   refused ([`Error::ForkBelowCheckpoint`]). A submission whose chain
    ///   does not contain the Bitcoin final block is refused
    ///   ([`Error::ForkBelowFinalized`]) after that test.
    ///
    /// `now` is the caller's clock (unix seconds), when the caller has one. The
    /// core keeps no internal clock. The future-time check (HDR-08) runs only on
    /// this value; without it, HDR-08 is skipped. A submission that carries a
    /// clock also advances the Bitcoin final block, in the same transaction:
    /// see [`Core::advance_mark_in`].
    ///
    /// Returns [`Error::NetworkMismatch`] if the store was initialized for a
    /// different network than this [`Core`] validates against.
    ///
    /// The whole operation — reads, validation and writes — runs inside one
    /// write transaction, so nothing can change the store between the reads a
    /// decision is based on and the writes that act on it.
    pub(crate) fn submit_bitcoin_headers_impl(
        &self,
        headers: &[BitcoinHeader],
        now: Option<u64>,
    ) -> Result<SubmitBitcoinOutcome, Error> {
        // One transaction for the entire read → validate → write → advance
        // sequence. Dropping it without committing (the early returns) aborts.
        let txn = self.store.write()?;

        // The store records the network it was initialized for; refuse to
        // validate real headers against the wrong consensus parameters.
        if let Some(stored) = txn.network()?
            && stored != self.config.params.network
        {
            return Err(Error::NetworkMismatch {
                stored,
                opened: self.config.params.network,
            });
        }

        let prev_best = txn.best_fork()?;

        // Nothing to submit: report the current tip (the transaction aborts).
        if headers.is_empty() {
            let tip = match prev_best {
                Some(f) => txn.fork_tip(f)?.unwrap_or((0, BlockHash::all_zeros())).0,
                None => 0,
            };
            return Ok(SubmitBitcoinOutcome {
                accepted: 0,
                prev_best_fork: prev_best,
                best_fork: prev_best,
                tip_height: tip,
            });
        }

        // Skip a leading prefix that is already stored anywhere (reconnects).
        let mut start = 0usize;
        while start < headers.len() && txn.locate(&headers[start].block_hash())?.is_some() {
            start += 1;
        }
        if start == headers.len() {
            let tip = match prev_best {
                Some(f) => txn.fork_tip(f)?.unwrap_or((0, BlockHash::all_zeros())).0,
                None => 0,
            };
            return Ok(SubmitBitcoinOutcome {
                accepted: 0,
                prev_best_fork: prev_best,
                best_fork: prev_best,
                tip_height: tip,
            });
        }

        // Parent of the first *new* header: must be a known block.
        let parent = if start == 0 {
            headers[0].prev_blockhash
        } else {
            headers[start - 1].block_hash()
        };
        let (parent_fork, parent_height) =
            txn.locate(&parent)?.ok_or(Error::UnknownAncestor(parent))?;

        // Decide the target chain: extend the chain whose tip is the parent, or
        // start a new fork from the parent block.
        let parent_tip = txn
            .fork_tip(parent_fork)?
            .unwrap_or((0, BlockHash::all_zeros()))
            .0;
        let forkpoint = parent_height + 1;
        let new_fork = parent_height != parent_tip;
        if new_fork
            && let Some(floor) = txn.checkpoint_floor()?
            && forkpoint <= floor
        {
            return Err(Error::ForkBelowCheckpoint {
                fork: forkpoint,
                checkpoint: floor,
            });
        }

        // The fork gate: the chain this submission extends must contain the
        // finality mark at the mark's height. A new fork and an extension both
        // extend a parent chain, so one test covers both.
        if let Some((mark_height, mark_hash)) = txn.finalized_mark()? {
            let contains = parent_height >= mark_height
                && txn
                    .header_at(parent_fork, mark_height)?
                    .is_some_and(|header| header.block_hash() == mark_hash);
            if !contains {
                return Err(Error::ForkBelowFinalized {
                    fork: forkpoint,
                    finalized: mark_height,
                });
            }
        }

        let target_fork = if new_fork {
            txn.create_fork(parent_fork, forkpoint, headers[start].block_hash())?
        } else {
            parent_fork
        };

        // Validate continuity, target range, expected difficulty,
        // median-time-past, future time and PoW for the new run. Earlier
        // headers of this batch are visible to later ones, so a long run
        // validates itself.
        let params = &self.config.params;
        let new_headers = &headers[start..];
        // Header at `height` on the chain being extended: a header already
        // accepted in this batch, or a stored ancestor (walking to ancestor
        // forks below the forkpoint).
        let at = |height: u64| -> Result<Option<BitcoinHeader>, Error> {
            if height >= forkpoint
                && let Some(header) = new_headers.get((height - forkpoint) as usize)
            {
                return Ok(Some(*header));
            }
            txn.header_at(target_fork, height)
        };

        let mut prev = parent;
        for (offset, header) in new_headers.iter().enumerate() {
            let height = forkpoint + offset as u64;
            if header.prev_blockhash != prev {
                return Err(Error::LinkBreak {
                    height,
                    expected: prev,
                });
            }

            if !validation::target_in_range(header.bits, params) {
                return Err(Error::BadPow {
                    height,
                    detail: "target out of range".into(),
                });
            }

            let parent_header = at(height - 1)?
                .ok_or_else(|| Error::Internal(format!("missing parent at {height}")))?;
            let period_start = match height.checked_sub(DIFFICULTY_PERIOD) {
                Some(h) => at(h)?,
                None => None,
            };
            let last_normal_bits = if params.allow_min_difficulty_blocks
                && !height.is_multiple_of(DIFFICULTY_PERIOD)
            {
                last_normal_bits(&at, height, &parent_header, params)?
            } else {
                parent_header.bits
            };
            let expected = validation::expected_bits(
                height,
                header.time,
                &parent_header,
                period_start.as_ref(),
                last_normal_bits,
                params,
            )
            .ok_or_else(|| Error::Internal(format!("missing period start at {height}")))?;
            if header.bits != expected {
                return Err(Error::BadDifficulty {
                    height,
                    expected: expected.to_consensus(),
                    got: header.bits.to_consensus(),
                });
            }

            if let Some(median) = median_time_past_at(&at, height)?
                && header.time <= median
            {
                return Err(Error::BadTimestamp {
                    height,
                    median,
                    got: header.time,
                });
            }

            // HDR-08: the timestamp may lead the caller clock by at most two hours.
            // Without an explicit clock there is no frame of reference for it,
            // so the check is skipped rather than fed a chain-derived value.
            if let Some(now) = now
                && u64::from(header.time) > now.saturating_add(validation::MAX_FUTURE_BLOCK_TIME)
            {
                return Err(Error::TimestampTooNew {
                    height,
                    now,
                    got: header.time,
                    max_ahead: validation::MAX_FUTURE_BLOCK_TIME,
                });
            }

            header
                .validate_pow(header.target())
                .map_err(|e| Error::BadPow {
                    height,
                    detail: e.to_string(),
                })?;
            prev = header.block_hash();
        }

        // Cumulative work of the run, starting from the parent's work.
        let base_work = txn.work_at(parent_fork, parent_height)?.ok_or_else(|| {
            Error::Internal(format!("no work at ({parent_fork}, {parent_height})"))
        })?;
        let mut entries: Vec<(u64, &BitcoinHeader, Work)> =
            Vec::with_capacity(headers.len() - start);
        let mut cumulative = base_work;
        for (offset, header) in headers[start..].iter().enumerate() {
            cumulative = cumulative + header.target().to_work();
            entries.push((forkpoint + offset as u64, header, cumulative));
        }
        txn.put_headers(target_fork, &entries)?;

        // Re-select the best chain by cumulative work (strictly heavier wins).
        let mut best = txn.best_fork()?.unwrap_or(0);
        let best_work = txn
            .fork_chainwork(best)?
            .unwrap_or(Work::from_be_bytes([0; 32]));
        let target_work = txn
            .fork_chainwork(target_fork)?
            .unwrap_or(Work::from_be_bytes([0; 32]));
        if target_fork != best && target_work > best_work {
            // The checkpoint floor is the only reorg limit. A fork above it
            // wins on work alone; the Bitcoin final block has no say here.
            txn.set_best_fork(target_fork)?;
            best = target_fork;
        }

        let tip_height = match prev_best {
            Some(_) => txn.fork_tip(best)?.unwrap_or((0, BlockHash::all_zeros())).0,
            None => forkpoint + (headers.len() - start) as u64 - 1,
        };

        // A fork that won makes the old chain's coinbases stale. Drop them now
        // rather than leaving rows the sync would have to distinguish later.
        if best != prev_best.unwrap_or(0) {
            txn.prune_non_canonical_coinbases()?;
        }

        // The advance: a submission that carries a clock may move the Bitcoin
        // final block, in this same transaction. A clockless submission keeps
        // the block where it is.
        if let Some(now) = now {
            self.advance_mark_in(&txn, now)?;
        }

        txn.commit()?;

        Ok(SubmitBitcoinOutcome {
            accepted: headers.len() - start,
            prev_best_fork: prev_best,
            best_fork: Some(best),
            tip_height,
        })
    }

    /// The trusted advance: the caller asserts that it is not partitioned
    /// and that it trusts the stored view. It is the explicit advance for a
    /// `Core<Clockless>`, and for any caller with no clock, such as one that
    /// proves the chain inside a ZK prover.
    ///
    /// The call takes no clock. It skips the bar, advances the Bitcoin final
    /// block to the confirmation-depth target when that target is above the
    /// current block, and returns the block. It does not change the
    /// caller-clock mark.
    pub fn trust_best_chain(&self) -> Result<BtcFinalBlock, Error> {
        match self.apply(crate::Action::TrustBestChain)? {
            crate::Outcome::FinalMarkTrusted(block) => Ok(block),
            other => Err(unexpected("trust_best_chain", other)),
        }
    }

    /// The trusted advance's transaction.
    pub(crate) fn trust_best_chain_impl(&self) -> Result<BtcFinalBlock, Error> {
        let txn = self.store.write()?;
        let (best, tip, first, block, _work) = open_mark(&txn)?;
        let target = standard_target(&txn, best, tip, first, self.config.final_confirmations)?;
        if !is_above_mark(target, block.height) {
            // No writes were staged; dropping the transaction aborts it.
            return Ok(block);
        }
        let block = stored_block(&txn, best, target)?
            .ok_or_else(|| Error::Internal(format!("the target {target} is not stored")))?;
        txn.set_finalized(block.height, block.hash)?;
        txn.prune_to_mark(block.height, block.hash)?;
        txn.commit()?;
        Ok(block)
    }

    /// The automatic advance, inside a header submission that carries a clock.
    ///
    /// It runs in the submission's transaction, after the batch is stored and
    /// the best fork is chosen. It records the caller's clock as the caller-clock
    /// mark when greater; the chain time floors the bar for this call but is not
    /// persisted.
    /// A target at or below the current block writes nothing more. Otherwise
    /// it compares the chainwork from the block to the new tip with the bar; a
    /// short chain keeps the block where it is.
    pub(crate) fn advance_mark_in(&self, txn: &WriteTxn, now: u64) -> Result<BtcFinalBlock, Error> {
        let (best, tip, first, block, block_work) = open_mark(txn)?;
        let caller_clock_mark = txn.caller_clock_mark()?;
        let effective = effective_clock(now, caller_clock_mark, chain_time_at(txn, best, tip)?);
        if caller_clock_mark.is_none_or(|seen| now > seen) {
            txn.set_caller_clock_mark(now)?;
        }

        let target = standard_target(txn, best, tip, first, self.config.final_confirmations)?;
        if !is_above_mark(target, block.height) {
            return Ok(block);
        }
        let received = received_work(txn, best, block.height, tip)?;
        if !work_meets(received, self.expected_bar(block, block_work, effective)) {
            return Ok(block);
        }
        let next = stored_block(txn, best, target)?
            .ok_or_else(|| Error::Internal(format!("the target {target} is not stored")))?;
        txn.set_finalized(next.height, next.hash)?;
        txn.prune_to_mark(next.height, next.hash)?;
        Ok(next)
    }

    /// The bar for a submission at `effective`, in hashes.
    ///
    /// Test networks give a zero bar: elapsed time does not measure work there,
    /// because the minimum-difficulty rule breaks the link between them.
    fn expected_bar(&self, block: BtcFinalBlock, block_work: Work, effective: u64) -> U256 {
        if self.config.params.network != Network::Bitcoin {
            return U256::ZERO;
        }
        let genesis_time = u64::from(genesis_block(Network::Bitcoin).header.time);
        bar(
            block.time,
            block_work,
            genesis_time,
            effective,
            self.bar_scale(),
        )
    }

    /// The scale on the bar. Production is exactly 1.0; a test moves the bar to
    /// arrange a boundary without replacing the law, the anchor or the decay.
    #[cfg(test)]
    fn bar_scale(&self) -> f64 {
        self.config.bar_scale
    }

    /// The scale on the bar. Production is exactly 1.0.
    #[cfg(not(test))]
    fn bar_scale(&self) -> f64 {
        1.0
    }
}

/// The chain's own clock at a fork tip: Bitcoin Core's `GetMedianTimePast`,
/// the median of the 11 header times that end at the tip.
///
/// A header time is one miner's claim; the median cannot move without a
/// majority of the window. The tip's own time is the fallback when the window
/// is not fully stored — a sparse checkpoint set, or a chain shorter than the
/// window. Returns 0 when the tip header itself is missing.
fn chain_time_at<R: BtcReads>(reads: &R, fork: u64, tip: u64) -> Result<u64, Error> {
    let Some(tip_header) = reads.header_at(fork, tip)? else {
        return Ok(0);
    };
    let mut times = [0u32; validation::MEDIAN_TIME_PAST];
    for (offset, slot) in times.iter_mut().enumerate() {
        let Some(height) = tip.checked_sub(offset as u64) else {
            return Ok(u64::from(tip_header.time));
        };
        match reads.header_at(fork, height)? {
            Some(header) => *slot = header.time,
            None => return Ok(u64::from(tip_header.time)),
        }
    }
    Ok(u64::from(validation::median_time_past(times)))
}

/// The open store's best fork, tip, first stored height and the mark block.
fn open_mark(txn: &WriteTxn) -> Result<(u64, u64, u64, BtcFinalBlock, Work), Error> {
    let Some((mark_height, mark_hash)) = txn.finalized_mark()? else {
        return Err(Error::NoChain);
    };
    let Some(best) = txn.best_fork()? else {
        return Err(Error::NoChain);
    };
    let Some((tip, _)) = txn.fork_tip(best)? else {
        return Err(Error::NoChain);
    };
    let Some(first) = txn.fork_meta(0)?.map(|meta| meta.forkpoint) else {
        return Err(Error::NoChain);
    };
    let header = txn.header_at(best, mark_height)?.ok_or_else(|| {
        Error::Internal(format!(
            "no header at the Bitcoin final block {mark_height}"
        ))
    })?;
    if header.block_hash() != mark_hash {
        return Err(Error::Internal(format!(
            "the best chain does not contain the Bitcoin final block at {mark_height}"
        )));
    }
    let block = BtcFinalBlock {
        height: mark_height,
        hash: mark_hash,
        time: u64::from(header.time),
    };
    Ok((best, tip, first, block, header_work(&header)))
}

/// The highest stored best-chain block at or below the confirmation-depth
/// target. The first stored height is always stored, so the lookup never
/// fails. A store that opens from checkpoints is sparse below its highest
/// checkpoint, so a target in that gap falls to the checkpoint row below it.
/// That row is at or below the final block, so a gap target never moves it.
fn standard_target<R: BtcReads>(
    reads: &R,
    fork: u64,
    tip: u64,
    first: u64,
    depth: u64,
) -> Result<u64, Error> {
    highest_stored_at_or_below(depth_target(tip, depth, first), first, |height| {
        Ok::<_, Error>(reads.header_at(fork, height)?.is_some())
    })?
    .ok_or_else(|| Error::Internal(format!("no stored block at the first height {first}")))
}

/// The stored block at `height` on `fork`, as the caller sees it.
fn stored_block<R: BtcReads>(
    reads: &R,
    fork: u64,
    height: u64,
) -> Result<Option<BtcFinalBlock>, Error> {
    Ok(reads.header_at(fork, height)?.map(|header| BtcFinalBlock {
        height,
        hash: header.block_hash(),
        time: u64::from(header.time),
    }))
}

/// The cumulative work from `from_height` to `to_height` on `fork`'s chain.
fn received_work<R: BtcReads>(
    reads: &R,
    fork: u64,
    from_height: u64,
    to_height: u64,
) -> Result<Work, Error> {
    let from = reads
        .work_at(fork, from_height)?
        .ok_or_else(|| Error::Internal(format!("no cumulative work at height {from_height}")))?;
    let to = reads
        .work_at(fork, to_height)?
        .ok_or_else(|| Error::Internal(format!("no cumulative work at height {to_height}")))?;
    if to < from {
        return Err(Error::Internal(format!(
            "the tip {to_height} carries less work than the mark {from_height}"
        )));
    }
    Ok(to - from)
}

/// Check that `coinbase` is the transaction at index 0 and that `merkle_block`
/// proves it against `block_hash`'s header. Shared by the write path and the
/// read path so stored rows are held to the same standard as incoming ones.
fn verify_coinbase(
    height: u64,
    block_hash: BlockHash,
    coinbase: &Transaction,
    merkle_block: &MerkleBlock,
) -> Result<(), Error> {
    if !coinbase.is_coinbase() {
        return Err(Error::CoinbaseInvalid {
            height,
            detail: "transaction is not a coinbase".into(),
        });
    }
    if merkle_block.header.block_hash() != block_hash {
        return Err(Error::CoinbaseInvalid {
            height,
            detail: format!(
                "proof header {} is not the block {}",
                merkle_block.header.block_hash(),
                block_hash
            ),
        });
    }

    let mut matches = Vec::new();
    let mut indexes = Vec::new();
    merkle_block
        .extract_matches(&mut matches, &mut indexes)
        .map_err(|e| Error::CoinbaseInvalid {
            height,
            detail: format!("merkle proof: {e}"),
        })?;
    let txid = coinbase.compute_txid();
    let Some(position) = matches.iter().position(|matched| *matched == txid) else {
        return Err(Error::CoinbaseInvalid {
            height,
            detail: format!("coinbase {txid} is not in the proof"),
        });
    };
    if indexes[position] != 0 {
        return Err(Error::CoinbaseInvalid {
            height,
            detail: format!("coinbase {txid} is at index {}, not 0", indexes[position]),
        });
    }
    Ok(())
}

/// Whether a stored `(fork, height)` block lies on the canonical chain.
fn is_canonical_at(txn: &ReadTxn, fork: u64, height: u64) -> Result<bool, Error> {
    let Some(best) = txn.best_fork()? else {
        return Ok(false);
    };
    if fork == best {
        return Ok(true);
    }
    // Walk from the best fork down to `fork`. A block on an ancestor fork is
    // canonical only below the forkpoint of the child on that path: at and
    // above the child's forkpoint the best chain follows the child, and the
    // ancestor's rows there are a dead branch. Comparing against the ancestor's
    // own forkpoint would accept those stale rows as canonical.
    let mut f = best;
    let mut child_forkpoint = None;
    loop {
        let Some(meta) = txn.fork_meta(f)? else {
            return Ok(false);
        };
        if fork == f {
            return Ok(child_forkpoint.is_none_or(|divergence| height < divergence));
        }
        let Some(parent) = meta.parent else {
            return Ok(false);
        };
        child_forkpoint = Some(meta.forkpoint);
        f = parent;
    }
}

// ── validation helpers ──────────────────────────────────────────────────────

/// The bits of the last block in the current period that does not carry the
/// proof-of-work limit.
///
/// Testnet lets a minimum-difficulty block follow a long gap, and the next
/// normal block must carry the last normal bits, not the minimum-difficulty
/// ones. This is Core's walk back from the parent to the period start.
fn last_normal_bits(
    at: &impl Fn(u64) -> Result<Option<BitcoinHeader>, Error>,
    height: u64,
    parent: &BitcoinHeader,
    params: &Params,
) -> Result<CompactTarget, Error> {
    let pow_limit = params.max_attainable_target.to_compact_lossy();
    let mut h = height - 1;
    let mut bits = parent.bits;
    while !h.is_multiple_of(DIFFICULTY_PERIOD) && bits == pow_limit {
        h -= 1;
        bits = at(h)?
            .ok_or_else(|| Error::Internal(format!("missing ancestor at {h}")))?
            .bits;
    }
    Ok(bits)
}

/// The median-time-past the header at `height` must exceed: the median of the
/// previous [`validation::MEDIAN_TIME_PAST`] timestamps. Returns `None` when
/// any of them is unavailable (e.g. just above a checkpoint that stores only
/// period boundaries), in which case the check is skipped for that header.
fn median_time_past_at(
    at: &impl Fn(u64) -> Result<Option<BitcoinHeader>, Error>,
    height: u64,
) -> Result<Option<u32>, Error> {
    let mut times = [0u32; validation::MEDIAN_TIME_PAST];
    for (k, slot) in times.iter_mut().enumerate() {
        let Some(h) = height.checked_sub(1 + k as u64) else {
            return Ok(None);
        };
        match at(h)? {
            Some(header) => *slot = header.time,
            None => return Ok(None),
        }
    }
    Ok(Some(validation::median_time_past(times)))
}

#[cfg(test)]
mod last_normal_bits_tests {
    use super::*;
    use bitcoin::Network;
    use std::collections::HashMap;

    fn header(time: u32, bits: u32) -> BitcoinHeader {
        use bitcoin::block::Version;
        use bitcoin::hashes::Hash;
        BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: Hash::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(bits),
            nonce: 0,
        }
    }

    #[test]
    fn walks_back_to_the_last_non_minimum_difficulty_block() -> Result<(), Error> {
        let params = Params::new(Network::Regtest);
        let mut stored = HashMap::new();
        stored.insert(2016, header(0, 0x207f_ffff));
        stored.insert(2017, header(1, 0x1d00_ffff)); // last normal block
        stored.insert(2018, header(2, 0x207f_ffff));
        stored.insert(2019, header(3, 0x207f_ffff));
        let at = |h: u64| Ok(stored.get(&h).copied());
        assert_eq!(
            last_normal_bits(&at, 2020, &stored[&2019], &params)?,
            CompactTarget::from_consensus(0x1d00_ffff)
        );
        Ok(())
    }

    #[test]
    fn stops_at_the_period_start() -> Result<(), Error> {
        let params = Params::new(Network::Regtest);
        let mut stored = HashMap::new();
        for h in 2016..=2019 {
            stored.insert(h, header(h as u32, 0x207f_ffff));
        }
        let at = |h: u64| Ok(stored.get(&h).copied());
        assert_eq!(
            last_normal_bits(&at, 2020, &stored[&2019], &params)?,
            CompactTarget::from_consensus(0x207f_ffff)
        );
        Ok(())
    }
}

// ── proof-of-work helper ────────────────────────────────────────────────────

/// Compute the `Work` carried by a header (needed by callers that assemble
/// branches before handing them to [`Core::submit_bitcoin_headers`]).
pub fn header_work(header: &BitcoinHeader) -> Work {
    header.target().to_work()
}

/// The public mutators: thin wrappers over `Core::apply`, so the node and the
/// tests go through the same state machine.
///
/// The clock mode is part of the type: a [`Core<Clocked>`] requires `now` on
/// every Bitcoin header submission, and a [`Core<Clockless>`] has no clock to
/// give.
impl Core<Clocked> {
    /// Submit a run of Bitcoin headers at the caller's clock.
    pub fn submit_bitcoin_headers(
        &self,
        headers: &[BitcoinHeader],
        now: u64,
    ) -> Result<SubmitBitcoinOutcome, Error> {
        self.submit_bitcoin_headers_with_clock(headers, Some(now))
    }
}

impl Core<Clockless> {
    /// Submit a run of Bitcoin headers with no caller clock.
    ///
    /// The future-time check is skipped, and the Bitcoin final block does not
    /// advance. No caller-clock mark is written.
    pub fn submit_bitcoin_headers(
        &self,
        headers: &[BitcoinHeader],
    ) -> Result<SubmitBitcoinOutcome, Error> {
        self.submit_bitcoin_headers_with_clock(headers, None)
    }
}

/// Test-only conveniences for the internal unit tests. The public specs use the
/// typed clocked or clockless constructors instead.
#[cfg(test)]
impl Core<Clocked> {
    /// Submit a single header (Electrum's near-tip `save_header` path) at the
    /// caller's clock.
    pub fn submit_bitcoin_header(
        &self,
        header: &BitcoinHeader,
        now: u64,
    ) -> Result<SubmitBitcoinOutcome, Error> {
        self.submit_bitcoin_headers(std::slice::from_ref(header), now)
    }

    /// Drive the internal clockless action from a clocked core. This is only
    /// for the unit tests that exercise the action itself; the public clockless
    /// path is [`Core<Clockless>::submit_bitcoin_headers`].
    fn submit_clockless(&self, headers: &[BitcoinHeader]) -> Result<SubmitBitcoinOutcome, Error> {
        self.submit_bitcoin_headers_with_clock(headers, None)
    }
}

impl<M: ClockMode> Core<M> {
    fn submit_bitcoin_headers_with_clock(
        &self,
        headers: &[BitcoinHeader],
        now: Option<u64>,
    ) -> Result<SubmitBitcoinOutcome, Error> {
        match self.apply(crate::Action::SubmitBitcoinHeaders { headers, now })? {
            crate::Outcome::BitcoinSubmitted(outcome) => Ok(outcome),
            other => Err(unexpected("submit_bitcoin_headers", other)),
        }
    }

    /// Store a canonical coinbase and its inclusion proof.
    pub fn store_coinbase(
        &self,
        height: u64,
        block_hash: BlockHash,
        coinbase: &Transaction,
        merkle_block: &MerkleBlock,
    ) -> Result<(), Error> {
        expect(
            self.apply(crate::Action::StoreCoinbase {
                height,
                block_hash,
                coinbase,
                merkle_block,
            })?,
            |outcome| matches!(outcome, crate::Outcome::CoinbaseStored),
        )
    }

    /// Backfill the cached tag on an existing coinbase row.
    pub fn set_coinbase_tag(&self, height: u64, tag: Option<Tag>) -> Result<bool, Error> {
        match self.apply(crate::Action::SetCoinbaseTag { height, tag })? {
            crate::Outcome::CoinbaseTagUpdated(updated) => Ok(updated),
            other => Err(unexpected("set_coinbase_tag", other)),
        }
    }

    /// Drop coinbases below the retention floor.
    pub fn prune_coinbases(&self) -> Result<usize, Error> {
        match self.apply(crate::Action::PruneCoinbases)? {
            crate::Outcome::CoinbasesPruned(pruned) => Ok(pruned),
            other => Err(unexpected("prune_coinbases", other)),
        }
    }
}

fn unexpected(method: &str, outcome: crate::Outcome) -> Error {
    Error::Internal(format!(
        "{method} produced an unexpected outcome: {outcome:?}"
    ))
}

fn expect(outcome: crate::Outcome, ok: impl Fn(&crate::Outcome) -> bool) -> Result<(), Error> {
    if ok(&outcome) {
        Ok(())
    } else {
        Err(Error::Internal(format!("unexpected outcome: {outcome:?}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Network;
    use bitcoin::block::{Block, Version};
    use bitcoin::blockdata::constants::genesis_block;
    use bitcoin::consensus::Decodable;
    use bitcoin::merkle_tree::MerkleBlock;
    use bitcoin::pow::CompactTarget;

    /// A fixed base timestamp for synthetic headers.
    const BASE_TIME: u32 = 1_600_000_000;

    /// The clock the synthetic tests submit at: 2,400,000 s (40 days) past
    /// [`BASE_TIME`]. It is comfortably after every synthetic header time and
    /// before any real clock, so it never trips HDR-08 — the neutral setting for
    /// tests that are not about time.
    const NOW: u64 = BASE_TIME as u64 + 2_400_000;

    /// The easiest valid Bitcoin target (`0x207fffff`): nearly any hash passes,
    /// so we can synthesize long chains quickly without a real miner. It is
    /// also exactly the regtest proof-of-work limit, which is the network the
    /// synthetic tests use.
    const EASY_BITS: u32 = 0x207f_ffff;

    /// Targets with per-block work exactly 20 and 22 (a 1.1x difficulty step).
    ///
    /// `Target::to_work` is an integer division (`2^256 / (target + 1)`), so
    /// near the top of the target range only whole multiples of `EASY_BITS`'s
    /// work of 2 are reachable (`0x207effff` also floors to 2). Starting from a
    /// larger base gives finer steps while still passing about one hash in 20,
    /// so mining stays instant.
    const WORK20_BITS: u32 = 0x200c_cccc;
    const WORK22_BITS: u32 = 0x200b_a2e8;

    /// Mine a header on top of `prev` with an explicit timestamp and target.
    fn mine_at(prev: BlockHash, time: u32, bits: u32) -> BitcoinHeader {
        let target = CompactTarget::from_consensus(bits);
        let mut nonce = 0u32;
        loop {
            let h = BitcoinHeader {
                version: Version::ONE,
                prev_blockhash: prev,
                merkle_root: bitcoin::hashes::Hash::all_zeros(),
                time,
                bits: target,
                nonce,
            };
            if h.validate_pow(h.target()).is_ok() {
                return h;
            }
            nonce = nonce.wrapping_add(1);
            assert!(nonce != 0, "could not mine a header");
        }
    }

    /// Mine a child of `parent`. `tag` shifts the timestamp forward from the
    /// parent's, which keeps timestamps monotonic across separate runs (so the
    /// median-time-past rule holds) and makes two children of the same parent
    /// distinct.
    fn mine_child(parent: &BitcoinHeader, bits: u32, tag: u32) -> BitcoinHeader {
        // Keep the timestamp one second above the parent. The tag seeds the
        // nonce, so competing children still get different hashes without
        // pushing their timestamps into the future.
        let target = CompactTarget::from_consensus(bits);
        let mut nonce = tag;
        loop {
            let h = BitcoinHeader {
                version: Version::ONE,
                prev_blockhash: parent.block_hash(),
                merkle_root: bitcoin::hashes::Hash::all_zeros(),
                time: parent.time + 1,
                bits: target,
                nonce,
            };
            if h.validate_pow(h.target()).is_ok() {
                return h;
            }
            nonce = nonce.wrapping_add(1);
        }
    }

    /// Mine `n` contiguous headers above `parent` with the given target bits.
    fn mine_chain_from(
        parent: &BitcoinHeader,
        n: usize,
        bits: u32,
        tag_offset: u32,
    ) -> Vec<BitcoinHeader> {
        let mut out = Vec::with_capacity(n);
        let mut cur = *parent;
        for i in 0..n {
            let h = mine_child(&cur, bits, tag_offset + i as u32);
            cur = h;
            out.push(h);
        }
        out
    }

    /// Mine the synthetic genesis (parent is the virtual all-zero block).
    fn mine_genesis(tag: u32) -> BitcoinHeader {
        mine_at(BlockHash::all_zeros(), BASE_TIME + tag, EASY_BITS)
    }

    /// A one-transaction block (the real Bitcoin genesis coinbase) with a
    /// matching header and a proof for that coinbase.
    fn coinbase_fixture(
        prev: BlockHash,
        time: u32,
    ) -> (BitcoinHeader, bitcoin::Transaction, MerkleBlock) {
        let coinbase = genesis_block(Network::Bitcoin).txdata[0].clone();
        let mut header = BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: prev,
            merkle_root: bitcoin::hashes::Hash::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(EASY_BITS),
            nonce: 0,
        };
        let block = Block {
            header,
            txdata: vec![coinbase.clone()],
        };
        header.merkle_root = block.compute_merkle_root().expect("one tx has a root");
        loop {
            if header.validate_pow(header.target()).is_ok() {
                break;
            }
            header.nonce = header.nonce.wrapping_add(1);
        }
        let block = Block {
            header,
            txdata: vec![coinbase.clone()],
        };
        let proof =
            MerkleBlock::from_block_with_predicate(&block, |txid| *txid == coinbase.compute_txid());
        (header, coinbase, proof)
    }

    /// Easy-target chain above `parent`; `tag_offset` separates competing forks.
    fn easy_chain(parent: &BitcoinHeader, n: usize, tag_offset: u32) -> Vec<BitcoinHeader> {
        mine_chain_from(parent, n, EASY_BITS, tag_offset)
    }

    /// A fresh in-memory chain initialized with `entries`, with the network
    /// defaults.
    fn initialized_with(network: Network, entries: &[(u64, BitcoinHeader)]) -> Core {
        Core::new(crate::Config::in_memory(network).with_checkpoints(entries))
            .expect("in-memory store")
    }

    /// A fresh in-memory regtest chain initialized with a synthetic checkpoint
    /// at 0.
    ///
    /// Regtest permits minimum-difficulty blocks, so the expected-bits rule
    /// follows the minimum-difficulty schedule rather than a production
    /// mainnet retarget. The tests here exercise the fork/finality machinery
    /// and the median-time-past rule; the difficulty rule itself is tested in
    /// [`crate::btc::validation`] and by `regtest_rejects_a_difficulty_change`.
    fn initialized() -> Core {
        initialized_with(Network::Regtest, &[(0, mine_genesis(0))])
    }

    /// The header at `height` on the canonical chain.
    fn canonical(chain: &Core, height: u64) -> BitcoinHeader {
        chain
            .header_at(height)
            .unwrap()
            .unwrap_or_else(|| panic!("no canonical header at {height}"))
    }

    /// The hash of the block at `height` on the canonical chain.
    fn canonical_hash(chain: &Core, height: u64) -> BlockHash {
        canonical(chain, height).block_hash()
    }

    fn real_genesis() -> BitcoinHeader {
        let hex = "0100000000000000000000000000000000000000000000000000000000000000000000003ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a29ab5f49ffff001d1dac2b7c";
        let bytes = hex::decode(hex).unwrap();
        let mut reader = bytes.as_slice();
        BitcoinHeader::consensus_decode(&mut reader).unwrap()
    }

    #[test]
    fn initializes_and_extends() -> eyre::Result<()> {
        let chain = initialized();
        assert_eq!(chain.tip_height()?, Some(0));
        assert_eq!(chain.btc_final_height()?, Some(0));
        assert_eq!(chain.best_fork()?, Some(0));

        let run = easy_chain(&canonical(&chain, 0), 5, 1);
        let out = chain.submit_bitcoin_headers(&run, NOW)?;
        assert_eq!(out.accepted, 5);
        assert_eq!(out.best_fork, Some(0));
        assert_eq!(out.tip_height, 5);

        let h3 = canonical_hash(&chain, 3);
        assert!(chain.is_canonical(3, &h3)?);
        assert_eq!(chain.height_of(&h3)?, Some(3));
        Ok(())
    }

    #[test]
    fn a_conflicting_checkpoint_is_refused_and_leaves_the_chain_intact() -> eyre::Result<()> {
        let chain = initialized();
        let run = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;
        let tip = chain.tip_height()?;
        let work = chain.chainwork()?;

        // The same store opened against a different genesis: `Core::new` runs
        // this exact check, and the store wins.
        let Core {
            store,
            config,
            mode: _,
        } = chain;
        let chain: Core = Core {
            store,
            config: config.with_checkpoints(&[(0, mine_genesis(42))]),
            mode: Default::default(),
        };
        let err = chain.initialize_with_checkpoints().unwrap_err();
        assert!(
            matches!(err, Error::CheckpointMismatch { height: 0, .. }),
            "got {err:?}"
        );

        assert_eq!(chain.tip_height()?, tip);
        assert_eq!(chain.chainwork()?, work);
        Ok(())
    }

    #[test]
    fn rejects_bad_pow() -> eyre::Result<()> {
        let chain = initialized();
        let mut bad = easy_chain(&canonical(&chain, 0), 1, 1);
        // Keep the expected bits and break only the proof of work.
        while bad[0].validate_pow(bad[0].target()).is_ok() {
            bad[0].nonce = bad[0].nonce.wrapping_add(1);
        }
        let err = chain.submit_bitcoin_headers(&bad, NOW).unwrap_err();
        assert!(matches!(err, Error::BadPow { .. }), "got {err:?}");
        Ok(())
    }

    #[test]
    fn rejects_unknown_ancestor() -> eyre::Result<()> {
        let chain = initialized();
        let run = [mine_at(BlockHash::all_zeros(), BASE_TIME + 1, EASY_BITS)]; // links to nothing stored
        let err = chain.submit_bitcoin_headers(&run, NOW).unwrap_err();
        assert!(matches!(err, Error::UnknownAncestor(_)), "got {err:?}");
        Ok(())
    }

    #[test]
    fn single_header_connects() -> eyre::Result<()> {
        let chain = initialized();
        let h = mine_child(&canonical(&chain, 0), EASY_BITS, 1);
        let out = chain.submit_bitcoin_header(&h, NOW)?;
        assert_eq!(out.accepted, 1);
        assert_eq!(out.tip_height, 1);
        assert!(chain.is_canonical(1, &h.block_hash())?);
        Ok(())
    }

    #[test]
    fn lighter_fork_is_kept_not_rejected() -> eyre::Result<()> {
        let chain = initialized();
        let main = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&main, NOW)?;
        assert_eq!(chain.tip_height()?, Some(5));

        // A lighter fork from height 3 (parent = main[2]) with 2 blocks. Its
        // tip (height 5) ties, but with strictly less work it must not become
        // best — and crucially it must be *stored*, not rejected.
        let fork = easy_chain(&main[2], 2, 1000);
        let out = chain.submit_bitcoin_headers(&fork, NOW)?;
        assert_eq!(out.accepted, 2);
        assert_eq!(out.best_fork, Some(0), "best chain must stay the root");

        // The fork survives in the tree and its headers are locatable.
        assert_eq!(chain.store.read()?.fork_count()?, 2);
        let (f, h) = chain.store.read()?.locate(&fork[0].block_hash())?.unwrap();
        assert_eq!(h, 4);
        assert_ne!(f, 0);
        // The fork's blocks are not canonical.
        assert!(!chain.is_canonical(4, &fork[0].block_hash())?);
        Ok(())
    }

    /// A fork's cumulative work below its forkpoint lives on its ancestors, so
    /// `chainwork_at` must resolve through them rather than read the fork's own
    /// (absent) rows.
    #[test]
    fn chainwork_at_resolves_the_ancestor_fork() -> eyre::Result<()> {
        let chain = initialized();
        let main = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&main, NOW)?;

        // A heavier fork from height 3 (parent = main[2]) wins; its forkpoint is
        // 4, so heights below it live on the root chain.
        let fork = easy_chain(&main[2], 5, 1000);
        chain.submit_bitcoin_headers(&fork, NOW)?;
        let best = chain.best_fork()?.expect("a best fork");
        assert_ne!(best, 0);

        let txn = chain.store.read()?;
        // Below the forkpoint both reads resolve to the root chain's row.
        assert_eq!(chain.chainwork_at(2)?, txn.work_at(0, 2)?);
        assert_eq!(txn.work_at(best, 2)?, txn.work_at(0, 2)?);
        // At/above the forkpoint the fork's own row is used.
        assert_eq!(chain.chainwork_at(4)?, txn.work_at(best, 4)?);
        Ok(())
    }

    #[test]
    fn failed_batch_leaves_no_partial_state() -> eyre::Result<()> {
        // A batch whose parent is not a chain tip starts a new fork; if a later
        // header in the same batch fails validation, the fork must be rolled
        // back too — the whole read/validate/write/advance runs in one txn.
        let chain = initialized();
        let main = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&main, NOW)?;
        assert_eq!(chain.store.read()?.fork_count()?, 1);

        // Fork from height 3 (parent = main[2], not the tip), second header
        // with bad PoW (a much harder target than it was mined for).
        let mut fork = easy_chain(&main[2], 2, 1000);
        // Keep the expected bits and break only the proof of work.
        while fork[1].validate_pow(fork[1].target()).is_ok() {
            fork[1].nonce = fork[1].nonce.wrapping_add(1);
        }
        let err = chain.submit_bitcoin_headers(&fork, NOW).unwrap_err();
        assert!(matches!(err, Error::BadPow { .. }), "got {err:?}");

        // No orphan fork, and no header of the batch was committed.
        assert_eq!(chain.store.read()?.fork_count()?, 1, "no orphan fork");
        assert!(chain.store.read()?.locate(&fork[0].block_hash())?.is_none());
        Ok(())
    }

    #[test]
    fn heavier_fork_wins() -> eyre::Result<()> {
        let chain = initialized();
        let main = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&main, NOW)?;

        // Fork from height 3 with 5 blocks → tip 8, strictly more work.
        let fork = easy_chain(&main[2], 5, 1000);
        let out = chain.submit_bitcoin_headers(&fork, NOW)?;
        assert_eq!(out.accepted, 5);
        assert_eq!(out.tip_height, 8);
        let best = chain.best_fork()?.unwrap();
        assert_ne!(best, 0, "fork must become best");
        assert_eq!(out.best_fork, Some(best));

        // Fork tip is canonical; old branch tip is not.
        assert!(chain.is_canonical(8, &fork[4].block_hash())?);
        assert!(!chain.is_canonical(5, &main[4].block_hash())?);
        // Canonical reads below the forkpoint fall back to the shared parent.
        assert!(chain.is_canonical(3, &main[2].block_hash())?);
        Ok(())
    }

    /// The block follows the best chain. A heavier fork that forked above the
    /// block becomes best, and the block moves with it.
    #[test]
    fn the_block_follows_the_best_chain() -> eyre::Result<()> {
        let chain = initialized();
        let genesis = canonical(&chain, 0);

        chain.submit_bitcoin_headers(&easy_chain(&genesis, 4_132, 1), NOW)?;
        assert_eq!(chain.btc_final_height()?, Some(4_032));

        // A heavier fork from height 4_100, above the block.
        let fork = easy_chain(&canonical(&chain, 4_100), 3_000, 2_000);
        chain.submit_bitcoin_headers(&fork, NOW)?;
        assert_ne!(chain.best_fork()?, Some(0), "the heavier fork is best");
        // The block moved with the best chain, to the depth below its new tip.
        assert_eq!(chain.btc_final_height()?, Some(7_000));
        assert!(chain.is_canonical(7_000, &fork[2_899].block_hash())?);

        // A fork below the block is refused.
        let sibling = easy_chain(&fork[0], 1, 3_000);
        let err = chain
            .submit_bitcoin_headers(&sibling, NOW)
            .expect_err("a fork below the block must be refused");
        assert!(
            matches!(err, Error::ForkBelowFinalized { .. }),
            "got {err:?}"
        );
        Ok(())
    }

    #[test]
    fn fork_below_checkpoint_is_refused() -> eyre::Result<()> {
        let genesis = mine_genesis(0);
        let high = DIFFICULTY_PERIOD;
        let second = mine_at(genesis.block_hash(), genesis.time + 1, EASY_BITS);
        let chain = initialized_with(Network::Regtest, &[(0, genesis), (high, second)]);

        // A fork from the first entry has forkpoint 1, at or below the floor.
        let fork = easy_chain(&genesis, 3, 1000);
        let err = chain.submit_bitcoin_headers(&fork, NOW).unwrap_err();
        assert!(
            matches!(err, Error::ForkBelowCheckpoint { .. }),
            "got {err:?}"
        );
        Ok(())
    }

    #[test]
    fn lighter_fork_then_extends_to_win() -> eyre::Result<()> {
        // Electrum's grace: a fork is kept even while lighter, so it can win
        // later when more of its headers arrive.
        let chain = initialized();
        let main = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&main, NOW)?;
        assert_eq!(chain.best_fork()?, Some(0));

        // First arrives a short, lighter slice of a fork from height 3.
        let fork_part1 = easy_chain(&main[2], 1, 1000);
        let out = chain.submit_bitcoin_headers(&fork_part1, NOW)?;
        assert_eq!(out.accepted, 1);
        assert_eq!(chain.best_fork()?, Some(0), "still root while lighter");

        // Later, more headers of the same fork arrive, tipping it heavier.
        let fork_part2 = easy_chain(&fork_part1[0], 4, 1001);
        let out = chain.submit_bitcoin_headers(&fork_part2, NOW)?;
        assert_eq!(out.accepted, 4);
        assert_eq!(out.tip_height, 8);
        let best = chain.best_fork()?.unwrap();
        assert_ne!(best, 0, "fork wins once it becomes heavier");
        // The two batches landed on the same fork.
        let txn = chain.store.read()?;
        let (f1, _) = txn.locate(&fork_part1[0].block_hash())?.unwrap();
        let (f2, _) = txn.locate(&fork_part2[3].block_hash())?.unwrap();
        assert_eq!(f1, f2);
        assert!(chain.is_canonical(8, &fork_part2[3].block_hash())?);
        Ok(())
    }

    #[test]
    fn a_clocked_submission_advances_the_block() -> eyre::Result<()> {
        let chain = initialized();
        let run = easy_chain(
            &canonical(&chain, 0),
            2 * DIFFICULTY_PERIOD as usize + 100,
            1,
        );
        // The submission carries a clock, so it advances the block in the same
        // transaction. Regtest has a zero bar, so the depth decides.
        chain.submit_bitcoin_headers(&run, NOW)?;
        assert_eq!(chain.tip_height()?, Some(2 * DIFFICULTY_PERIOD + 100));
        assert_eq!(
            chain.btc_final_height()?,
            Some(2 * DIFFICULTY_PERIOD),
            "the depth names the block at tip - 100"
        );

        // The tail work is the first period after the checkpoint.
        let expected = chain.chainwork_at(2 * DIFFICULTY_PERIOD)?.unwrap()
            - chain.chainwork_at(DIFFICULTY_PERIOD)?.unwrap();
        assert_eq!(chain.btc_tail_work(DIFFICULTY_PERIOD)?, Some(expected));
        assert!(expected > Work::from_be_bytes([0; 32]));

        // The block move keeps the canonical headers.
        assert!(chain.header_at(1)?.is_some());
        assert!(chain.header_at(DIFFICULTY_PERIOD)?.is_some());

        // A clockless submission at the same tip does not move the block.
        let more = easy_chain(&canonical(&chain, 2 * DIFFICULTY_PERIOD + 100), 1, 1);
        chain.submit_clockless(&more)?;
        assert_eq!(chain.tip_height()?, Some(2 * DIFFICULTY_PERIOD + 101));
        assert_eq!(chain.btc_final_height()?, Some(2 * DIFFICULTY_PERIOD));

        // A clocked submission at the new tip moves it by one more block.
        let more = easy_chain(&canonical(&chain, 2 * DIFFICULTY_PERIOD + 101), 1, 1);
        chain.submit_bitcoin_headers(&more, NOW)?;
        assert_eq!(chain.btc_final_height()?, Some(2 * DIFFICULTY_PERIOD + 2));
        Ok(())
    }

    #[test]
    fn finalized_checkpoints_stop_at_the_floor() -> eyre::Result<()> {
        let chain = initialized();
        // Two full periods plus a bit: the mark is 4,032, which happens to be a
        // boundary, and the next boundary (6,048) is above it.
        let parent = canonical(&chain, 0);
        let run = easy_chain(&parent, 2 * DIFFICULTY_PERIOD as usize + 100, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;

        let finalized = chain.btc_final_height()?.expect("a Bitcoin final block");
        assert_eq!(finalized, 2 * DIFFICULTY_PERIOD);
        let cps: Vec<_> = chain.finalized_checkpoints()?.collect::<Result<_, _>>()?;

        // Every exported checkpoint is at or below the mark, and the newest one
        // *is* the mark here — never a boundary above it.
        assert_eq!(cps.first().map(|(h, _)| *h), Some(0));
        assert_eq!(cps.last().map(|(h, _)| *h), Some(finalized));
        assert!(cps.iter().all(|(h, _)| *h <= finalized));
        assert_eq!(cps.len() as u64, finalized / DIFFICULTY_PERIOD + 1);

        // The mark sits finality::COINBASE_MATURITY below the tip.
        let tip = chain.tip_height()?.expect("a tip");
        assert_eq!(tip, finalized + finality::COINBASE_MATURITY);
        Ok(())
    }

    #[test]
    fn trusted_checkpoints_survive_pruning() -> eyre::Result<()> {
        let chain = initialized();
        let run = easy_chain(
            &canonical(&chain, 0),
            2 * DIFFICULTY_PERIOD as usize + 100,
            1,
        );
        chain.submit_bitcoin_headers(&run, NOW)?;
        let mark = chain.trust_best_chain()?;
        assert_eq!(mark.height, 2 * DIFFICULTY_PERIOD);

        // The trusted checkpoints still resolve: height 0 (the initial
        // genesis checkpoint) survives, its hash maps to its height, and its
        // work is intact.
        assert!(chain.header_at(0)?.is_some());
        let genesis_hash = canonical_hash(&chain, 0);
        assert_eq!(chain.height_of(&genesis_hash)?, Some(0));
        assert!(chain.store.read()?.work_at(0, 0)?.is_some());
        Ok(())
    }

    #[test]
    fn checkpoint_table_work_scales_by_full_periods() -> eyre::Result<()> {
        // Two trusted checkpoints, each an easy-target header with per-block
        // work `w`. The checkpoint table must report cumulative work as if every
        // one of the
        // 2016 blocks in the intervening period were stored:
        //   work_at(0)     = w                    (just the boundary block)
        //   work_at(2016)  = w + 2015*w + w = 2017*w
        let g0 = mine_genesis(0);
        let g2016 = mine_genesis(1);
        let w = header_work(&g0);
        let chain = initialized_with(Network::Regtest, &[(0, g0), (DIFFICULTY_PERIOD, g2016)]);

        assert_eq!(chain.store.read()?.work_at(0, 0).unwrap(), Some(w));
        let expected = {
            let mut acc = w; // block 0
            for _ in 1..DIFFICULTY_PERIOD {
                acc = acc + w; // the rest of period 0
            }
            acc + header_work(&g2016) // this boundary block
        };
        assert_eq!(
            chain.store.read()?.work_at(0, DIFFICULTY_PERIOD).unwrap(),
            Some(expected)
        );
        Ok(())
    }

    #[test]
    fn real_genesis_is_a_valid_pow_checkpoint() -> eyre::Result<()> {
        let genesis = real_genesis();
        // The real mainnet genesis satisfies the difficulty-1 target.
        genesis
            .validate_pow(genesis.target())
            .expect("real genesis PoW");
        let chain = initialized_with(Network::Regtest, &[(0, genesis)]);
        assert_eq!(
            chain.header_at(0)?.unwrap().block_hash(),
            genesis.block_hash()
        );
        // Regtest permits minimum-difficulty blocks after a 20-minute gap, so
        // synthetic easy-target headers connect on top of the real genesis
        // hash with production difficulty rules enabled.
        let h1 = mine_at(genesis.block_hash(), genesis.time + 1_201, EASY_BITS);
        let h2 = mine_at(h1.block_hash(), h1.time + 1_201, EASY_BITS);
        let out = chain.submit_bitcoin_headers(&[h1, h2], NOW)?;
        assert_eq!(out.accepted, 2);
        assert_eq!(out.tip_height, 2);
        Ok(())
    }

    #[test]
    fn a_submission_targets_the_reorg_depth() -> eyre::Result<()> {
        let chain = initialized();
        let checkpoint = DIFFICULTY_PERIOD as usize;

        let run1 = easy_chain(&canonical(&chain, 0), checkpoint, 1);
        chain.submit_bitcoin_headers(&run1, NOW)?;
        assert_eq!(
            chain.btc_final_height()?,
            Some(checkpoint as u64 - finality::COINBASE_MATURITY)
        );

        let run2 = easy_chain(&canonical(&chain, checkpoint as u64), checkpoint + 100, 1);
        chain.submit_bitcoin_headers(&run2, NOW)?;
        assert_eq!(
            chain.btc_final_height()?,
            Some((2 * checkpoint + 100) as u64 - finality::COINBASE_MATURITY)
        );
        Ok(())
    }

    /// The depth gates the trusted call: below it nothing advances, above it the
    /// mark moves to `tip - final_confirmations`.
    #[test]
    fn the_depth_gates_the_advance() -> eyre::Result<()> {
        let chain = initialized();
        let genesis = canonical(&chain, 0);

        // 90 blocks: the target is at the first stored block, so the mark
        // stays where it is.
        chain.submit_bitcoin_headers(&easy_chain(&genesis, 90, 1), NOW)?;
        let block = chain.trust_best_chain()?;
        assert_eq!(block.height, 0);
        assert_eq!(chain.btc_final_height()?, Some(0));

        // 101 blocks: one above the window, so the mark moves to height 1.
        let run = easy_chain(&canonical(&chain, 90), 11, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;
        assert_eq!(chain.tip_height()?, Some(101));
        let block = chain.trust_best_chain()?;
        assert_eq!(block.height, 1);
        assert_eq!(chain.btc_final_height()?, Some(1));
        Ok(())
    }

    /// A clocked submission stores its clock as the caller-clock mark, and a
    /// clockless submission writes none.
    #[test]
    fn a_clocked_submission_stores_the_caller_clock_mark() -> eyre::Result<()> {
        let chain = Core::new(
            crate::Config::in_memory(Network::Regtest)
                .with_final_confirmations(0)
                .with_checkpoints(&[(0, mine_genesis(0))]),
        )?;
        let genesis = canonical(&chain, 0);
        chain.submit_clockless(&easy_chain(&genesis, 10, 1))?;
        assert_eq!(
            chain.state()?.caller_clock_mark,
            None,
            "a clockless submission writes no clock"
        );

        let tip = canonical(&chain, 10);
        let high = tip.time as u64 + 60;
        chain.submit_bitcoin_headers(&easy_chain(&tip, 1, 1), high)?;
        assert_eq!(chain.state()?.caller_clock_mark, Some(high));

        let tip = canonical(&chain, 11);
        chain.submit_clockless(&easy_chain(&tip, 1, 1))?;
        assert_eq!(
            chain.state()?.caller_clock_mark,
            Some(high),
            "a clockless submission writes no clock"
        );
        Ok(())
    }

    /// A caller clock behind the chain time still becomes the caller-clock mark.
    /// The chain time floors the bar for that call only; it is not persisted.
    #[test]
    fn a_clocked_submission_below_the_chain_time_stores_the_caller_clock_mark() -> eyre::Result<()>
    {
        let chain = Core::new(
            crate::Config::in_memory(Network::Regtest)
                .with_final_confirmations(0)
                .with_checkpoints(&[(0, mine_genesis(0))]),
        )?;
        let genesis = canonical(&chain, 0);
        chain.submit_clockless(&easy_chain(&genesis, 10, 1))?;

        // The new tip is at genesis + 11. The caller's clock is the genesis
        // time, so it is behind the chain time.
        let clock = u64::from(genesis.time);
        let tip = canonical(&chain, 10);
        chain.submit_bitcoin_headers(&easy_chain(&tip, 1, 1), clock)?;

        assert_eq!(chain.state()?.caller_clock_mark, Some(clock));
        Ok(())
    }

    /// An explicit clock is the only basis for HDR-08: a stale one rejects a
    /// header that the chain itself would allow.
    #[test]
    fn a_stale_clock_fails_the_future_time_check() -> eyre::Result<()> {
        let chain = initialized();
        let genesis = canonical(&chain, 0);
        let anchor_time = genesis.time as u64;

        let child = mine_at(genesis.block_hash(), genesis.time + 600, EASY_BITS);
        let stale = anchor_time - 86_400;
        let err = chain.submit_bitcoin_headers(&[child], stale).unwrap_err();
        assert!(
            matches!(err, Error::TimestampTooNew { now, .. } if now == stale),
            "got {err:?}"
        );
        Ok(())
    }

    /// A clockless submission runs on the chain's own time and skips HDR-08:
    /// with no clock there is no frame of reference for the future-time check.
    #[test]
    fn a_clockless_connect_skips_the_future_time_check() -> eyre::Result<()> {
        let chain = initialized();
        let genesis = canonical(&chain, 0);
        let anchor_time = genesis.time as u64;

        let run = easy_chain(&genesis, 3, 1);
        let out = chain.submit_clockless(&run)?;
        assert_eq!(out.accepted, 3);

        // HDR-08 is skipped without an explicit clock, so a future header is not
        // rejected for its timestamp alone.
        let tip = canonical(&chain, 3);
        let ahead = mine_at(tip.block_hash(), (anchor_time + 10_000) as u32, EASY_BITS);
        let out = chain.submit_clockless(&[ahead])?;
        assert_eq!(out.accepted, 1, "no future-time bound without a clock");
        Ok(())
    }

    /// The chain clock is the median of the last 11 header times, not the tip's
    /// own time: one miner's timestamp cannot move it.
    #[test]
    fn the_chain_clock_is_the_median_time_past() -> eyre::Result<()> {
        let chain = initialized();
        let genesis = canonical(&chain, 0);
        let anchor_time = genesis.time as u64;

        // Twelve headers fill the 11-header window that ends at the tip.
        let run = easy_chain(&genesis, 12, 1);
        chain.submit_clockless(&run)?;
        assert_eq!(chain.tip_height()?, Some(12));

        // Times are one second apart, so the median of heights 2..=12 is the
        // time at height 7; the tip is five seconds later.
        let txn = chain.store.read()?;
        assert_eq!(chain_time_at(&txn, 0, 12)?, anchor_time + 7);
        Ok(())
    }

    /// Each trusted call re-anchors: the next target is measured from the new
    /// mark, not from the initialized tip.
    #[test]
    fn the_anchor_follows_the_mark() -> eyre::Result<()> {
        let g0 = mine_genesis(0);
        let g2016 = mine_child(&g0, EASY_BITS, 1);
        let chain = initialized_with(Network::Regtest, &[(0, g0), (DIFFICULTY_PERIOD, g2016)]);

        let run = easy_chain(&g2016, 4_100, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;
        let first = chain.trust_best_chain()?;
        assert_eq!(
            first.height,
            DIFFICULTY_PERIOD + 4_100 - finality::COINBASE_MATURITY
        );

        let tip = chain.tip_height()?.expect("a tip");
        let more = easy_chain(&canonical(&chain, tip), 10, 1);
        chain.submit_bitcoin_headers(&more, NOW)?;
        let second = chain.trust_best_chain()?;
        assert_eq!(second.height, first.height + 10);
        Ok(())
    }

    #[test]
    fn rejects_timestamp_at_or_below_median_time_past() -> eyre::Result<()> {
        let chain = initialized();
        // 11 headers so a 12th has a full median-time-past window.
        let run = easy_chain(&canonical(&chain, 0), 11, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;

        // A sibling of height 12 whose timestamp is below the median of the
        // previous 11 (the median is the 6th, well above the first block's time).
        let parent = canonical(&chain, 11);
        let too_early = canonical(&chain, 1).time;
        let bad = mine_at(parent.block_hash(), too_early, EASY_BITS);
        let err = chain.submit_bitcoin_headers(&[bad], NOW).unwrap_err();
        assert!(
            matches!(err, Error::BadTimestamp { height: 12, .. }),
            "got {err:?}"
        );
        Ok(())
    }

    /// The boundary retarget is enforced through the store: a period mined in a
    /// quarter of the target timespan must compute a fourfold harder target, and
    /// the header at the boundary must carry it.
    #[test]
    fn the_boundary_retarget_is_enforced() -> eyre::Result<()> {
        const PERIOD_BITS: u32 = 0x200f_ffff;
        const QUARTER_RETARGET_BITS: u32 = 0x2003_ffff;

        let mut params = bitcoin::consensus::Params::new(Network::Regtest);
        params.allow_min_difficulty_blocks = false;
        params.no_pow_retargeting = false;
        params.pow_target_timespan = 4;
        let genesis = mine_at(BlockHash::all_zeros(), BASE_TIME + 2_015, PERIOD_BITS);
        let chain = Core::new(
            crate::Config::in_memory(Network::Regtest)
                .with_params(params.clone())
                .with_checkpoints(&[(0, genesis)]),
        )?;

        let mut parent = genesis;
        let mut run = Vec::with_capacity(2_015);
        for i in 1..=2_015u32 {
            let header = mine_at(parent.block_hash(), BASE_TIME + i, PERIOD_BITS);
            run.push(header);
            parent = header;
        }
        chain.submit_clockless(&run)?;
        assert_eq!(chain.tip_height()?, Some(2_015));

        // The boundary header must carry the fourfold harder target.
        let expected = CompactTarget::from_header_difficulty_adjustment(genesis, parent, &params);
        assert_eq!(expected.to_consensus(), QUARTER_RETARGET_BITS);
        let boundary = mine_at(parent.block_hash(), parent.time + 1, QUARTER_RETARGET_BITS);
        chain.submit_clockless(&[boundary])?;
        assert_eq!(chain.tip_height()?, Some(2_016));

        // A sibling that keeps the old bits is refused at the boundary.
        let wrong = mine_at(parent.block_hash(), parent.time + 2, PERIOD_BITS);
        let err = chain.submit_clockless(&[wrong]).unwrap_err();
        assert!(
            matches!(err, Error::BadDifficulty { height: 2_016, .. }),
            "got {err:?}"
        );

        // Inside the new period the expected bits are the boundary's bits.
        let after = mine_at(
            boundary.block_hash(),
            boundary.time + 1,
            QUARTER_RETARGET_BITS,
        );
        chain.submit_clockless(&[after])?;
        let stale = mine_at(boundary.block_hash(), boundary.time + 2, PERIOD_BITS);
        let err = chain.submit_clockless(&[stale]).unwrap_err();
        assert!(
            matches!(err, Error::BadDifficulty { height: 2_017, .. }),
            "got {err:?}"
        );
        Ok(())
    }

    #[test]
    fn connecting_with_the_wrong_network_is_refused() -> eyre::Result<()> {
        let chain = initialized_with(Network::Regtest, &[(0, mine_genesis(0))]);
        assert_eq!(chain.store.read()?.network()?, Some(Network::Regtest));

        // Re-open the same store believing it is mainnet: the recorded network
        // wins over the caller's claim, at open and again at the first submission.
        let Core {
            store,
            config,
            mode: _,
        } = chain;
        let chain: Core = Core {
            store,
            config: config.with_params(bitcoin::consensus::Params::new(Network::Bitcoin)),
            mode: Default::default(),
        };
        assert!(matches!(
            chain.initialize_with_checkpoints(),
            Err(Error::NetworkMismatch { .. })
        ));
        let header = mine_child(&canonical(&chain, 0), EASY_BITS, 1);
        let err = chain.submit_bitcoin_headers(&[header], NOW).unwrap_err();
        assert!(
            matches!(
                err,
                Error::NetworkMismatch {
                    stored: Network::Regtest,
                    opened: Network::Bitcoin,
                }
            ),
            "got {err:?}"
        );
        Ok(())
    }

    // ── btc tail work tests ─────────────────────────────────────────────────

    /// Regtest enforces the expected-bits check: a header that changes the
    /// target inside a period is refused.
    #[test]
    fn regtest_rejects_a_difficulty_change() -> eyre::Result<()> {
        let chain = initialized();
        let mut bad = easy_chain(&canonical(&chain, 0), 1, 1);
        bad[0].bits = CompactTarget::from_consensus(0x1d00_ffff);
        let err = chain.submit_bitcoin_headers(&bad, NOW).unwrap_err();
        assert!(
            matches!(err, Error::BadDifficulty { height: 1, .. }),
            "got {err:?}"
        );
        Ok(())
    }

    /// Testnet walks back over a minimum-difficulty block: after a gap, the next
    /// normal header carries the last normal bits, not the minimum ones.
    #[test]
    fn testnet_walks_back_over_a_minimum_difficulty_block() -> eyre::Result<()> {
        let mut params = Params::new(Network::Testnet);
        params.max_attainable_target =
            bitcoin::pow::Target::from_compact(CompactTarget::from_consensus(EASY_BITS));
        let checkpoint = mine_at(BlockHash::all_zeros(), BASE_TIME, 0x207f_fffe);
        let chain = Core::new(
            crate::Config::in_memory(Network::Testnet)
                .with_params(params)
                .with_checkpoints(&[(DIFFICULTY_PERIOD, checkpoint)]),
        )?;

        // A gap lets a minimum-difficulty block through.
        let min = mine_at(
            checkpoint.block_hash(),
            checkpoint.time + 2 * 600 + 1,
            EASY_BITS,
        );
        assert_eq!(chain.submit_bitcoin_headers(&[min], NOW)?.accepted, 1);

        // Without a gap, the next header carries the last normal bits.
        let normal = mine_at(min.block_hash(), min.time + 1, 0x207f_fffe);
        assert_eq!(chain.submit_bitcoin_headers(&[normal], NOW)?.accepted, 1);
        Ok(())
    }

    /// The work is computed on the fly for the given tail start; without
    /// checkpoints, there is nothing to compute.
    #[test]
    fn btc_tail_work_none_without_checkpoints() -> eyre::Result<()> {
        let chain = Core::new(crate::Config::in_memory(Network::Regtest).with_checkpoints(&[]))?;
        assert_eq!(chain.btc_final_height()?, None);
        assert_eq!(chain.btc_tail_work(0)?, None);
        Ok(())
    }

    /// With less than a full period above the start there is no first period to
    /// measure.
    #[test]
    fn btc_tail_work_none_before_a_full_period() -> eyre::Result<()> {
        let chain = initialized();
        assert_eq!(chain.btc_final_height()?.unwrap(), 0);

        // 100 blocks is less than a period: work[0 .. 2016) is not stored.
        let run = easy_chain(&canonical(&chain, 0), 100, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;
        assert_eq!(chain.btc_final_height()?.unwrap(), 0, "no finalize yet");
        assert_eq!(chain.btc_tail_work(0)?, None);
        Ok(())
    }

    /// After two full periods + 100 blocks the tail work at 2016 is the work of
    /// the first period after it, [2016 .. 4032).
    #[test]
    fn btc_tail_work_is_the_first_tail_period() -> eyre::Result<()> {
        let chain = initialized();
        let parent = canonical(&chain, 0);
        let n = 2 * DIFFICULTY_PERIOD as usize + 100;
        let run = mine_chain_from(&parent, n, EASY_BITS, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;

        assert_eq!(chain.btc_final_height()?.unwrap(), 2 * DIFFICULTY_PERIOD);
        let window = chain.chainwork_at(2 * DIFFICULTY_PERIOD)?.unwrap()
            - chain.chainwork_at(DIFFICULTY_PERIOD)?.unwrap();
        assert_eq!(chain.btc_tail_work(DIFFICULTY_PERIOD)?, Some(window));
        assert!(window > chain.chainwork_at(0)?.unwrap());
        Ok(())
    }

    /// The work is the first period *after* the tail start, at that period's own
    /// difficulty — not the (heavier) period before it. With a drop to work 20
    /// after the boundary, it is 2016 * 20, below the preceding ~2015 * 22.
    #[test]
    fn btc_tail_work_uses_the_period_after_the_start() -> eyre::Result<()> {
        let g0 = mine_at(BlockHash::all_zeros(), BASE_TIME, WORK22_BITS);
        let g2016 = mine_at(g0.block_hash(), BASE_TIME + 1, WORK20_BITS);
        let chain = initialized_with(Network::Regtest, &[(0, g0), (DIFFICULTY_PERIOD, g2016)]);
        let period = DIFFICULTY_PERIOD as usize;

        let now = g2016.time as u64 + 1_000 * finality::TARGET_BLOCK_SECONDS;
        let tail_needed = (period * 22).div_ceil(20);
        let tail = mine_chain_from(&g2016, tail_needed, WORK20_BITS, 1);
        chain.submit_bitcoin_headers(&tail, now)?;

        assert_eq!(
            chain.btc_final_height()?.unwrap(),
            (period + tail_needed) as u64 - finality::COINBASE_MATURITY
        );
        let after = chain.chainwork_at(2 * DIFFICULTY_PERIOD)?.unwrap()
            - chain.chainwork_at(DIFFICULTY_PERIOD)?.unwrap();
        let before =
            chain.chainwork_at(DIFFICULTY_PERIOD)?.unwrap() - chain.chainwork_at(0)?.unwrap();
        assert_eq!(chain.btc_tail_work(DIFFICULTY_PERIOD)?, Some(after));
        assert!(after < before, "the drop makes the after-period lighter");
        Ok(())
    }

    #[test]
    fn bip34_height_is_the_minimal_script_number() {
        assert!(bip34_height(0).is_empty());
        assert!(bip34_height(16).is_empty());
        assert_eq!(bip34_height(500_000), vec![0x20, 0xa1, 0x07]);
        assert_eq!(bip34_height(527_857), vec![0xf1, 0x0d, 0x08]);
        assert_eq!(bip34_height(960_000), vec![0x00, 0xa6, 0x0e]);
        // A high bit needs the sign-padding byte.
        assert_eq!(bip34_height(0x80_0000), vec![0x00, 0x00, 0x80, 0x00]);
    }

    #[test]
    fn stores_and_reads_a_canonical_coinbase() -> eyre::Result<()> {
        let (header, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), BASE_TIME);
        let chain = initialized_with(Network::Regtest, &[(0, header)]);
        chain.store_coinbase(0, header.block_hash(), &coinbase, &proof)?;

        let got = chain.coinbase_at(0)?.expect("stored coinbase");
        assert_eq!(got.height, 0);
        assert_eq!(got.block_hash, header.block_hash());
        assert_eq!(got.coinbase, coinbase);
        assert_eq!(got.merkle_block.header, header);
        assert_eq!(got.merkle_block.txn.hashes(), proof.txn.hashes());
        Ok(())
    }

    #[test]
    fn rejects_a_proof_for_another_block() -> eyre::Result<()> {
        let (header, coinbase, _) = coinbase_fixture(BlockHash::all_zeros(), BASE_TIME);
        let (other, _, other_proof) = coinbase_fixture(BlockHash::all_zeros(), BASE_TIME + 1);
        let chain = initialized_with(Network::Regtest, &[(0, header)]);
        let err = chain
            .store_coinbase(0, header.block_hash(), &coinbase, &other_proof)
            .unwrap_err();
        assert!(matches!(err, Error::CoinbaseInvalid { .. }), "got {err:?}");
        assert!(chain.coinbase_at(0)?.is_none());
        // The other header is still a different block.
        assert_ne!(other.block_hash(), header.block_hash());
        Ok(())
    }

    /// The stored mark is a pair: the height and the hash round-trip together,
    /// and the time comes from the stored header.
    #[test]
    fn the_mark_pair_round_trips() -> eyre::Result<()> {
        let chain = initialized();
        let run = easy_chain(&canonical(&chain, 0), 5, 1);
        chain.submit_bitcoin_headers(&run, NOW)?;
        let header = canonical(&chain, 3);
        {
            let txn = chain.store.write()?;
            txn.set_finalized(3, header.block_hash())?;
            txn.commit()?;
        }
        let mark = chain.btc_final_block()?.expect("a mark");
        assert_eq!(mark.height, 3);
        assert_eq!(mark.hash, header.block_hash());
        assert_eq!(mark.time, u64::from(header.time));
        assert_eq!(
            chain.store.read()?.finalized_mark()?,
            Some((3, header.block_hash()))
        );
        Ok(())
    }

    /// A fork of a fork that excludes the mark is trimmed with its parent, so
    /// no orphaned rows survive.
    #[test]
    fn prune_to_mark_removes_a_fork_of_a_fork() -> eyre::Result<()> {
        let chain = Core::new(
            crate::Config::in_memory(Network::Regtest)
                .with_final_confirmations(0)
                .with_checkpoints(&[(0, mine_genesis(0))]),
        )?;
        // Build the tree with no clock, so no advance runs while the forks are
        // still legal.
        let root = easy_chain(&canonical(&chain, 0), 10, 1);
        chain.submit_clockless(&root)?;

        // Fork A from root[3] (height 4), five rows to height 8.
        let a = easy_chain(&root[3], 5, 20);
        chain.submit_clockless(&a)?;
        // Fork B of A from a[1] (height 6), two rows to height 7.
        let b = easy_chain(&a[1], 2, 40);
        chain.submit_clockless(&b)?;

        // A submission with a clock advances the block along the canonical root
        // chain, which trims both forks.
        let more = easy_chain(&root[9], 1, 1);
        chain.submit_bitcoin_headers(&more, NOW)?;
        assert_eq!(chain.btc_final_height()?, Some(11));
        assert!(chain.locate(&a[0].block_hash())?.is_none());
        assert!(chain.locate(&b[0].block_hash())?.is_none());
        assert_eq!(chain.store.read()?.fork_count()?, 1);
        Ok(())
    }

    /// A mark move keeps every coinbase row; the separate prune action keeps
    /// the mark as its floor.
    #[test]
    fn a_mark_move_keeps_coinbases() -> eyre::Result<()> {
        let (genesis, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), BASE_TIME);
        let chain = initialized_with(Network::Regtest, &[(0, genesis)]);
        chain.store_coinbase(0, genesis.block_hash(), &coinbase, &proof)?;
        assert!(chain.coinbase_at(0)?.is_some());

        let run1 = easy_chain(&canonical(&chain, 0), DIFFICULTY_PERIOD as usize, 1);
        chain.submit_bitcoin_headers(&run1, NOW)?;
        let run2 = easy_chain(
            &canonical(&chain, DIFFICULTY_PERIOD),
            DIFFICULTY_PERIOD as usize + 100,
            1,
        );
        chain.submit_bitcoin_headers(&run2, NOW)?;
        assert_eq!(chain.btc_final_height()?, Some(2 * DIFFICULTY_PERIOD));
        assert!(
            chain.coinbase_at(0)?.is_some(),
            "the block move must keep the row"
        );

        // The separate prune reads the mark as its retention floor.
        assert_eq!(chain.prune_coinbases()?, 1);
        assert!(chain.coinbase_at(0)?.is_none());
        Ok(())
    }

    #[test]
    fn prune_drops_coinbases_below_the_finalized_checkpoint() -> eyre::Result<()> {
        let (header, coinbase, proof) = coinbase_fixture(BlockHash::all_zeros(), BASE_TIME);
        let next = mine_child(&header, EASY_BITS, 1);
        // Two period boundaries: the mark is the second, so height 0 is a
        // superseded full difficulty period.
        let chain = initialized_with(Network::Regtest, &[(0, header), (DIFFICULTY_PERIOD, next)]);
        chain.store_coinbase(0, header.block_hash(), &coinbase, &proof)?;
        assert!(chain.coinbase_at(0)?.is_some());
        assert_eq!(chain.prune_coinbases()?, 1);
        assert!(chain.coinbase_at(0)?.is_none());
        Ok(())
    }
}
