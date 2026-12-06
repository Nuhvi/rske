//! Bitcoin chain state: the fork tree, the checkpoint table, and the
//! cumulative-work ladder.
//!
//! The tables, their record types and the transaction methods that read and
//! write them all live here, so every Bitcoin persistence detail is in one
//! place.

#[cfg(test)]
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use bitcoin::Network;
use bitcoin::block::BlockHash;
use bitcoin::block::Header as BitcoinHeader;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::pow::Work;
use redb::{ReadableTable, TableDefinition, TypeName, Value, WriteTransaction};

use super::{DIFFICULTY_PERIOD, Meta, ReadTxn, WriteTxn};
use crate::Tag;
use crate::btc::CoinbaseTag;
use crate::clock::ClockModeKind;
use crate::error::Error;

/// Headers + cumulative work keyed by `(fork_id, height)`.
const BTC_HEADERS: TableDefinition<(u64, u64), BtcRow> = TableDefinition::new("btc_headers");
/// `hash → (fork_id, height)`.
const BTC_HASH_LOC: TableDefinition<&[u8], (u64, u64)> = TableDefinition::new("btc_hash_loc");
/// Fork metadata: `fork_id → ForkMeta`.
const BTC_FORKS: TableDefinition<u64, ForkMeta> = TableDefinition::new("btc_forks");
/// The checkpoint table: the trusted set as installed at the first open, one
/// header per difficulty period. A submission never grows it; a later open
/// extends it with a configured suffix whose headers the best chain already
/// holds.
const BTC_CHECKPOINTS: TableDefinition<u64, BtcHeader> = TableDefinition::new("btc_checkpoints");
/// The canonical chain: the block hash the best fork holds at each height.
/// This is the single source of truth for `header_at`/`height_of`; forks are
/// divergent suffixes, not an implicit overlay resolved at read time.
const BTC_CANONICAL: TableDefinition<u64, CanonicalHash> = TableDefinition::new("btc_canonical");
/// Canonical coinbase transactions and their BIP37 merkle proofs, keyed by
/// height. The row carries the block hash so a reorg can be detected.
const BTC_COINBASES: TableDefinition<u64, CoinbaseRow> = TableDefinition::new("btc_coinbases");
const BTC_META: TableDefinition<&str, Meta> = TableDefinition::new("btc_meta");

/// The final **block**: the newest header settled as un-reorgable. Any height,
/// advanced only forward; it is also the **anchor** the next bar is measured
/// from, and the finalized period starts at or below it are the Bitcoin
/// checkpoints a Rootstock tail starts from. The store keeps the height and the
/// hash together. See [`crate::btc`] and [`crate::btc::finality`] for the rule.
const META_FINAL_BLOCK: &str = "final_block_height";
/// The block hash of the final block, written with [`META_FINAL_BLOCK`].
const META_FINAL_BLOCK_HASH: &str = "finalized_hash";
/// The greatest caller clock seen, so a later call cannot shrink the estimate
/// window by winding the clock back.
const META_CALLER_CLOCK_MARK: &str = "caller_clock_mark";
const META_BEST_FORK: &str = "best_fork";
const META_NEXT_FORK: &str = "next_fork";
const META_NETWORK: &str = "network";
/// The clock mode the store was initialized with. Missing on stores written
/// before the mode was recorded; those are treated as clocked.
const META_CLOCK_MODE: &str = "clock_mode";
/// The store layout version. Version 2 adds the materialized canonical index;
/// a store without it is rebuilt from the best fork at open.
const META_SCHEMA_VERSION: &str = "schema_version";
pub(crate) const SCHEMA_VERSION: u64 = 2;

/// Open every Bitcoin table (once, when the store is created).
pub(super) fn open_tables(txn: &WriteTransaction) -> Result<(), Error> {
    txn.open_table(BTC_HEADERS)?;
    txn.open_table(BTC_HASH_LOC)?;
    txn.open_table(BTC_FORKS)?;
    txn.open_table(BTC_CHECKPOINTS)?;
    txn.open_table(BTC_CANONICAL)?;
    txn.open_table(BTC_COINBASES)?;
    txn.open_table(BTC_META)?;
    Ok(())
}

/// The stored-header reads the finality helpers need. Implemented for both
/// transaction types so the helpers run inside the writer.
pub(crate) trait BtcReads {
    fn header_at(&self, fork_id: u64, height: u64) -> Result<Option<BitcoinHeader>, Error>;
    fn work_at(&self, fork_id: u64, height: u64) -> Result<Option<Work>, Error>;
}

macro_rules! impl_btc_reads {
    ($txn:ty) => {
        impl BtcReads for $txn {
            fn header_at(&self, fork_id: u64, height: u64) -> Result<Option<BitcoinHeader>, Error> {
                <$txn>::header_at(self, fork_id, height)
            }

            fn work_at(&self, fork_id: u64, height: u64) -> Result<Option<Work>, Error> {
                <$txn>::work_at(self, fork_id, height)
            }
        }
    };
}

impl_btc_reads!(ReadTxn);
impl_btc_reads!(WriteTxn);

/// A Bitcoin header row: the header and its cumulative work on its fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BtcRow {
    pub header: BitcoinHeader,
    pub work: Work,
}

impl Value for BtcRow {
    type SelfType<'a> = BtcRow;
    type AsBytes<'a> = [u8; 112];

    fn fixed_width() -> Option<usize> {
        Some(112)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> BtcRow
    where
        Self: 'a,
    {
        let mut reader = &data[..80];
        let header =
            BitcoinHeader::consensus_decode(&mut reader).expect("stored header is always valid");
        let work = Work::from_be_bytes(data[80..112].try_into().expect("32-byte work"));
        BtcRow { header, work }
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a BtcRow) -> [u8; 112]
    where
        Self: 'b,
    {
        let mut out = [0u8; 112];
        let mut buf = Vec::with_capacity(80);
        value
            .header
            .consensus_encode(&mut buf)
            .expect("encoding to vec is infallible");
        out[..80].copy_from_slice(&buf);
        out[80..].copy_from_slice(&value.work.to_be_bytes());
        out
    }

    fn type_name() -> TypeName {
        TypeName::new("rsk_core::BtcRow")
    }
}

/// A bare Bitcoin header (the checkpoint table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BtcHeader(pub BitcoinHeader);

impl Value for BtcHeader {
    type SelfType<'a> = BtcHeader;
    type AsBytes<'a> = [u8; 80];

    fn fixed_width() -> Option<usize> {
        Some(80)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> BtcHeader
    where
        Self: 'a,
    {
        let mut reader = &data[..80];
        BtcHeader(
            BitcoinHeader::consensus_decode(&mut reader).expect("stored header is always valid"),
        )
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a BtcHeader) -> [u8; 80]
    where
        Self: 'b,
    {
        let mut buf = Vec::with_capacity(80);
        value
            .0
            .consensus_encode(&mut buf)
            .expect("encoding to vec is infallible");
        buf.try_into().expect("80-byte header")
    }

    fn type_name() -> TypeName {
        TypeName::new("rsk_core::BtcHeader")
    }
}

/// One canonical-chain entry: the block hash the best chain holds at a height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CanonicalHash(pub BlockHash);

impl Value for CanonicalHash {
    type SelfType<'a> = CanonicalHash;
    type AsBytes<'a> = [u8; 32];

    fn fixed_width() -> Option<usize> {
        Some(32)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> CanonicalHash
    where
        Self: 'a,
    {
        CanonicalHash(BlockHash::from_byte_array(
            data[..32].try_into().expect("32-byte hash"),
        ))
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a CanonicalHash) -> [u8; 32]
    where
        Self: 'b,
    {
        value.0.to_byte_array()
    }

    fn type_name() -> TypeName {
        TypeName::new("rsk_core::CanonicalHash")
    }
}

/// A stored canonical coinbase: the block it belongs to, the raw non-witness
/// transaction, and the BIP37 `merkleblock` that proves its inclusion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoinbaseRow {
    pub block_hash: [u8; 32],
    /// Raw consensus encoding of the `merkleblock` (header + partial tree).
    pub merkle_block: Vec<u8>,
    /// Raw consensus encoding of the coinbase transaction (no witness).
    pub coinbase: Vec<u8>,
    /// Cached `RSKBLOCK` payload, if the coinbase was parsed when stored.
    /// `None` on rows written before tag caching existed.
    pub tag: Option<[u8; 32]>,
}

impl Value for CoinbaseRow {
    type SelfType<'a> = CoinbaseRow;
    type AsBytes<'a> = Vec<u8>;

    fn fixed_width() -> Option<usize> {
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> CoinbaseRow
    where
        Self: 'a,
    {
        assert!(data.len() >= 40, "stored coinbase row is truncated");
        let block_hash: [u8; 32] = data[..32].try_into().expect("32-byte hash");
        let mut at = 32;
        let proof_len = u32::from_be_bytes(data[at..at + 4].try_into().expect("4 bytes")) as usize;
        at += 4;
        let merkle_block = data[at..at + proof_len].to_vec();
        at += proof_len;
        let coinbase_len =
            u32::from_be_bytes(data[at..at + 4].try_into().expect("4 bytes")) as usize;
        at += 4;
        let coinbase = data[at..at + coinbase_len].to_vec();
        at += coinbase_len;
        let tag = if data.len() > at && data[at] == 1 && data.len() >= at + 33 {
            Some(
                data[at + 1..at + 33]
                    .try_into()
                    .expect("32-byte tag payload"),
            )
        } else {
            None
        };
        CoinbaseRow {
            block_hash,
            merkle_block,
            coinbase,
            tag,
        }
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a CoinbaseRow) -> Vec<u8>
    where
        Self: 'b,
    {
        let mut out = Vec::with_capacity(73 + value.merkle_block.len() + value.coinbase.len());
        out.extend_from_slice(&value.block_hash);
        out.extend_from_slice(&(value.merkle_block.len() as u32).to_be_bytes());
        out.extend_from_slice(&value.merkle_block);
        out.extend_from_slice(&(value.coinbase.len() as u32).to_be_bytes());
        out.extend_from_slice(&value.coinbase);
        match value.tag {
            Some(tag) => {
                out.push(1);
                out.extend_from_slice(&tag);
            }
            None => out.push(0),
        }
        out
    }

    fn type_name() -> TypeName {
        TypeName::new("rsk_core::CoinbaseRow")
    }
}

/// Metadata for one Bitcoin chain (fork) in the tree. The root chain (id 0)
/// has `parent == None`, starts at the first trusted checkpoint height, and is
/// the initial best chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForkMeta {
    /// Height of this fork's first header.
    pub forkpoint: u64,
    /// The chain this one diverged from; `None` for a root fork.
    pub parent: Option<u64>,
    /// Hash of the block at `forkpoint` (this fork's identity).
    pub forkpoint_hash: BlockHash,
    /// Highest accepted height on this fork.
    pub tip_height: u64,
    /// Hash of the block at `tip_height`.
    pub tip_hash: BlockHash,
    /// Cumulative work at `tip_height`.
    pub tip_work: Work,
}

impl Value for ForkMeta {
    type SelfType<'a> = ForkMeta;
    type AsBytes<'a> = [u8; 120];

    fn fixed_width() -> Option<usize> {
        Some(120)
    }

    fn from_bytes<'a>(data: &'a [u8]) -> ForkMeta
    where
        Self: 'a,
    {
        let parent = u64::from_be_bytes(data[8..16].try_into().expect("8 bytes"));
        let mut fp_hash = [0u8; 32];
        fp_hash.copy_from_slice(&data[16..48]);
        ForkMeta {
            forkpoint: u64::from_be_bytes(data[0..8].try_into().expect("8 bytes")),
            parent: (parent != NO_PARENT).then_some(parent),
            forkpoint_hash: BlockHash::from_byte_array(fp_hash),
            tip_height: u64::from_be_bytes(data[48..56].try_into().expect("8 bytes")),
            tip_hash: BlockHash::from_byte_array(data[56..88].try_into().expect("32 bytes")),
            tip_work: Work::from_be_bytes(data[88..120].try_into().expect("32 bytes")),
        }
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a ForkMeta) -> [u8; 120]
    where
        Self: 'b,
    {
        let mut out = [0u8; 120];
        out[0..8].copy_from_slice(&value.forkpoint.to_be_bytes());
        out[8..16].copy_from_slice(&value.parent.unwrap_or(NO_PARENT).to_be_bytes());
        out[16..48].copy_from_slice(value.forkpoint_hash.as_byte_array());
        out[48..56].copy_from_slice(&value.tip_height.to_be_bytes());
        out[56..88].copy_from_slice(value.tip_hash.as_byte_array());
        out[88..120].copy_from_slice(&value.tip_work.to_be_bytes());
        out
    }

    fn type_name() -> TypeName {
        TypeName::new("rsk_core::ForkMeta")
    }
}

/// Sentinel `parent` for a root fork (`ForkMeta::parent == None`).
const NO_PARENT: u64 = u64::MAX;

/// Bitcoin reads shared by [`ReadTxn`] and [`WriteTxn`], so a submission can read
/// what it has already staged.
macro_rules! btc_read_methods {
    () => {
        pub(crate) fn fork_meta(&self, fork_id: u64) -> Result<Option<ForkMeta>, Error> {
            let table = self.txn.open_table(BTC_FORKS)?;
            Ok(table.get(fork_id)?.map(|v| v.value()))
        }

        /// The current best (heaviest) chain id.
        pub(crate) fn best_fork(&self) -> Result<Option<u64>, Error> {
            self.meta_u64(META_BEST_FORK)
        }

        /// The tip of a fork: `(height, hash)`.
        pub(crate) fn fork_tip(&self, fork_id: u64) -> Result<Option<(u64, BlockHash)>, Error> {
            Ok(self.fork_meta(fork_id)?.map(|m| (m.tip_height, m.tip_hash)))
        }

        /// Where `hash` lives, if stored: `(fork_id, height)`.
        pub(crate) fn locate(&self, hash: &BlockHash) -> Result<Option<(u64, u64)>, Error> {
            let table = self.txn.open_table(BTC_HASH_LOC)?;
            Ok(table
                .get(hash.as_byte_array().as_slice())?
                .map(|v| v.value()))
        }

        /// The header at `height` on `fork_id`'s chain: the fork's own row, or an
        /// ancestor's below its forkpoint.
        pub(crate) fn header_at(
            &self,
            fork_id: u64,
            height: u64,
        ) -> Result<Option<BitcoinHeader>, Error> {
            let Some(owner) = self.owner_fork(fork_id, height)? else {
                return Ok(None);
            };
            let table = self.txn.open_table(BTC_HEADERS)?;
            Ok(table.get((owner, height))?.map(|v| v.value().header))
        }

        /// The cumulative work at `height` on `fork_id`'s chain. Resolves the
        /// owning fork exactly as [`header_at`](Self::header_at) does.
        pub(crate) fn work_at(&self, fork_id: u64, height: u64) -> Result<Option<Work>, Error> {
            let Some(owner) = self.owner_fork(fork_id, height)? else {
                return Ok(None);
            };
            let table = self.txn.open_table(BTC_HEADERS)?;
            Ok(table.get((owner, height))?.map(|v| v.value().work))
        }

        /// The fork on `fork_id`'s ancestor chain that owns `height`: the first
        /// fork whose forkpoint is at or below it. `None` when even the root
        /// chain starts above `height`.
        fn owner_fork(&self, fork_id: u64, height: u64) -> Result<Option<u64>, Error> {
            let mut f = fork_id;
            loop {
                let Some(meta) = self.fork_meta(f)? else {
                    return Ok(None);
                };
                if height >= meta.forkpoint {
                    return Ok(Some(f));
                }
                let Some(parent) = meta.parent else {
                    return Ok(None);
                };
                f = parent;
            }
        }

        /// Cumulative work of a fork at its tip — the number chain selection
        /// compares across forks (Electrum's `get_chainwork`).
        pub(crate) fn fork_chainwork(&self, fork_id: u64) -> Result<Option<Work>, Error> {
            match self.fork_meta(fork_id)? {
                None => Ok(None),
                Some(m) => self.work_at(fork_id, m.tip_height),
            }
        }

        /// The trusted checkpoint header stored at `height`, if any.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn checkpoint_at(&self, height: u64) -> Result<Option<BitcoinHeader>, Error> {
            let table = self.txn.open_table(BTC_CHECKPOINTS)?;
            Ok(table.get(height)?.map(|v| v.value().0))
        }

        /// Every fork's metadata, by id.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn all_forks(&self) -> Result<Vec<(u64, ForkMeta)>, Error> {
            let forks = self.txn.open_table(BTC_FORKS)?;
            let mut out = Vec::new();
            for item in forks.iter()? {
                let (id, meta) = item?;
                out.push((id.value(), meta.value()));
            }
            out.sort_by_key(|(id, _)| *id);
            Ok(out)
        }

        /// The height of the highest stored trusted checkpoint, if any.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn latest_checkpoint(&self) -> Result<Option<u64>, Error> {
            let table = self.txn.open_table(BTC_CHECKPOINTS)?;
            Ok(table.last()?.map(|(height, _)| height.value()))
        }

        /// The final block as a block identity, if the store is initialized.
        /// The height and the hash are written together, so the pair is always
        /// complete.
        pub(crate) fn final_block(&self) -> Result<Option<(u64, BlockHash)>, Error> {
            let height = self.meta_u64(META_FINAL_BLOCK)?;
            let text = {
                let table = self.txn.open_table(BTC_META)?;
                table
                    .get(META_FINAL_BLOCK_HASH)?
                    .and_then(|value| value.value().as_text().map(str::to_owned))
            };
            match (height, text) {
                (None, None) => Ok(None),
                (Some(height), Some(text)) => {
                    let hash = BlockHash::from_str(&text).map_err(|error| {
                        Error::Internal(format!("stored finality hash {text}: {error}"))
                    })?;
                    Ok(Some((height, hash)))
                }
                (Some(height), None) => Err(Error::Internal(format!(
                    "final block at {height} has no stored hash"
                ))),
                (None, Some(text)) => Err(Error::Internal(format!(
                    "finality hash {text} has no stored height"
                ))),
            }
        }

        /// The final block height, if the store is initialized. Monotonic:
        /// only the finality advance calls move it, and only forward.
        pub(crate) fn final_block_height(&self) -> Result<Option<u64>, Error> {
            Ok(self.final_block()?.map(|(height, _)| height))
        }

        /// Every fork that reaches the final block's height must contain it.
        ///
        /// A fork whose chain excludes the final block cannot win or be
        /// extended past the fork gate, so keeping rows at or above the final
        /// block only retains state that no reader can use. The advance prunes
        /// those rows (and the fork, when no row is left). This check is the
        /// invariant that makes the prune safe: a fork may sit entirely below
        /// the final block only when its rows are a canonical prefix, which
        /// `prune_to_final_block` keeps for ancestor resolution.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn validate_final_fork_gate(&self) -> Result<(), Error> {
            let Some((final_height, final_hash)) = self.final_block()? else {
                return Ok(());
            };
            for (fork, meta) in self.all_forks()? {
                if meta.tip_height < final_height {
                    continue;
                }
                let at = self.header_at(fork, final_height)?;
                if at.map(|header| header.block_hash()) != Some(final_hash) {
                    return Err(Error::Internal(format!(
                        "fork {fork} reaches the final block height {final_height} but does not \
                         contain the final block {final_hash}"
                    )));
                }
            }
            Ok(())
        }

        /// The best-chain block hash at `height`, if the canonical index holds
        /// one. A gap below the highest checkpoint is not an error: the store
        /// is sparse there by design.
        pub(crate) fn canonical_at(&self, height: u64) -> Result<Option<BlockHash>, Error> {
            let table = self.txn.open_table(BTC_CANONICAL)?;
            Ok(table.get(height)?.map(|value| value.value().0))
        }

        /// The highest height the canonical index holds, and its hash.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn canonical_tip(&self) -> Result<Option<(u64, BlockHash)>, Error> {
            let table = self.txn.open_table(BTC_CANONICAL)?;
            Ok(table
                .last()?
                .map(|(height, value)| (height.value(), value.value().0)))
        }

        /// The greatest caller clock seen, if any.
        #[allow(dead_code)] // both transaction types; production uses it on the writer, tests read it from a snapshot
        pub(crate) fn caller_clock_mark(&self) -> Result<Option<u64>, Error> {
            self.meta_u64(META_CALLER_CLOCK_MARK)
        }

        /// The full structural check.
        ///
        /// O(rows), so it runs in tests rather than on every open. It proves
        /// the properties the cheap check cannot afford to scan: every fork's
        /// rows are contiguous and reachable, every hash has the right
        /// location, work increases, and the tip metadata matches its row.
        #[cfg(test)]
        pub(crate) fn validate_chain_state(&self) -> Result<(), Error> {
            let latest = self.latest_checkpoint()?.unwrap_or(0);
            let Some(best) = self.best_fork()? else {
                if let Some((fork, _)) = self.all_forks()?.into_iter().next() {
                    return Err(Error::Internal(format!(
                        "the store has fork {fork} but no best fork"
                    )));
                }
                if self.final_block()?.is_some() {
                    return Err(Error::Internal(
                        "the store has a final block but no best fork".into(),
                    ));
                }
                return Ok(());
            };

            // A fork that reaches the final block must contain it. The prune
            // establishes this on every advance; this catches a store written
            // by an older version or corrupted outside the Core.
            self.validate_final_fork_gate()?;

            let best_meta = self
                .fork_meta(best)?
                .ok_or_else(|| Error::Internal(format!("the best fork {best} has no metadata")))?;
            let zero = || Work::from_be_bytes([0; 32]);
            let best_work = self.fork_chainwork(best)?.unwrap_or_else(zero);
            let latest_checkpoint = match self.latest_checkpoint()? {
                Some(height) => Some((
                    height,
                    self.checkpoint_at(height)?.ok_or_else(|| {
                        Error::Internal(format!(
                            "no stored checkpoint at the latest height {height}"
                        ))
                    })?,
                )),
                None => None,
            };
            let eligible = |fork: u64| -> Result<bool, Error> {
                match latest_checkpoint {
                    Some((height, checkpoint)) => Ok(self
                        .header_at(fork, height)?
                        .map(|header| header.block_hash())
                        == Some(checkpoint.block_hash())),
                    None => Ok(true),
                }
            };

            for (fork, meta) in self.all_forks()? {
                if meta.tip_height < meta.forkpoint {
                    return Err(Error::Internal(format!(
                        "fork {fork} has an empty header range: tip {} is below its forkpoint {}",
                        meta.tip_height, meta.forkpoint
                    )));
                }
                let work = self.fork_chainwork(fork)?.unwrap_or_else(zero);
                if eligible(fork)? && work > best_work {
                    return Err(Error::Internal(format!(
                        "fork {fork} carries more work than the best fork {best}"
                    )));
                }
                let tip_header = self.header_at(fork, meta.tip_height)?.ok_or_else(|| {
                    Error::Internal(format!(
                        "fork {fork} has no row at its tip {}",
                        meta.tip_height
                    ))
                })?;
                if tip_header.block_hash() != meta.tip_hash {
                    return Err(Error::Internal(format!(
                        "fork {fork} tip hash does not match its metadata"
                    )));
                }
                let tip_work = self.work_at(fork, meta.tip_height)?.ok_or_else(|| {
                    Error::Internal(format!(
                        "fork {fork} has no work at its tip {}",
                        meta.tip_height
                    ))
                })?;
                if tip_work != meta.tip_work {
                    return Err(Error::Internal(format!(
                        "fork {fork} tip work does not match its metadata"
                    )));
                }

                for height in meta.forkpoint..=meta.tip_height {
                    if self.header_at(fork, height)?.is_none() {
                        // The root chain may be sparse below the latest
                        // checkpoint: only the trusted checkpoint heights are
                        // retained there.
                        let sparse_below_latest =
                            fork == 0 && height < latest && self.checkpoint_at(height)?.is_none();
                        if !sparse_below_latest {
                            return Err(Error::Internal(format!(
                                "fork {fork} has a hole at height {height}"
                            )));
                        }
                    }
                }
                // Above the latest checkpoint every surviving fork must resolve
                // every height.
                for height in latest..=meta.tip_height {
                    if self.header_at(fork, height)?.is_none() {
                        return Err(Error::Internal(format!(
                            "fork {fork} cannot resolve height {height} above the latest checkpoint"
                        )));
                    }
                }
            }

            let mut previous_work: HashMap<u64, Work> = HashMap::new();
            let mut seen: HashSet<BlockHash> = HashSet::new();
            {
                let headers = self.txn.open_table(BTC_HEADERS)?;
                for item in headers.iter()? {
                    let (key, row) = item?;
                    let (fork, height) = key.value();
                    let row = row.value();
                    let hash = row.header.block_hash();
                    if !seen.insert(hash) {
                        return Err(Error::Internal(format!("header {hash} is stored twice")));
                    }
                    let located = self.locate(&hash)?.ok_or_else(|| {
                        Error::Internal(format!("header {hash} has no hash location"))
                    })?;
                    if located != (fork, height) {
                        return Err(Error::Internal(format!(
                            "header {hash} is at ({fork}, {height}) but locate says {located:?}"
                        )));
                    }
                    if let Some(previous) = previous_work.get(&fork)
                        && row.work <= *previous
                    {
                        return Err(Error::Internal(format!(
                            "fork {fork} work does not increase at height {height}"
                        )));
                    }
                    previous_work.insert(fork, row.work);
                }
            }

            let root = self
                .fork_meta(0)?
                .map_or(best_meta.forkpoint, |root| root.forkpoint);
            for height in root..=best_meta.tip_height {
                let canonical = self.canonical_at(height)?;
                let best_header = self.header_at(best, height)?;
                if canonical != best_header.map(|header| header.block_hash()) {
                    return Err(Error::Internal(format!(
                        "the canonical index diverges at height {height}"
                    )));
                }
            }
            if let Some((canonical_tip, _)) = self.canonical_tip()?
                && canonical_tip > best_meta.tip_height
            {
                return Err(Error::Internal(format!(
                    "the canonical index reaches {canonical_tip}, above the best tip {}",
                    best_meta.tip_height
                )));
            }

            if let Some((height, checkpoint)) = latest_checkpoint {
                let on_best = self.header_at(best, height)?;
                if height > best_meta.tip_height
                    || on_best.map(|header| header.block_hash()) != Some(checkpoint.block_hash())
                {
                    return Err(Error::Internal(format!(
                        "the latest checkpoint {height} is not on the best chain"
                    )));
                }
            }
            if let Some((final_height, final_hash)) = self.final_block()? {
                if final_height > best_meta.tip_height {
                    return Err(Error::Internal(format!(
                        "the final block {final_height} is above the best tip {}",
                        best_meta.tip_height
                    )));
                }
                let on_best = self.header_at(best, final_height)?;
                if on_best.map(|header| header.block_hash()) != Some(final_hash) {
                    return Err(Error::Internal(format!(
                        "the final block {final_hash} at {final_height} is not on the best chain"
                    )));
                }
                if let Some((latest, _)) = latest_checkpoint
                    && final_height < latest
                {
                    return Err(Error::Internal(format!(
                        "the final block {final_height} is below the latest checkpoint {latest}"
                    )));
                }
            }
            if let Some((height, checkpoint)) = latest_checkpoint
                && self.canonical_at(height)? != Some(checkpoint.block_hash())
            {
                return Err(Error::Internal(format!(
                    "the canonical index does not name the latest checkpoint {height}"
                )));
            }

            Ok(())
        }

        fn meta_u64(&self, key: &str) -> Result<Option<u64>, Error> {
            let table = self.txn.open_table(BTC_META)?;
            Ok(table.get(key)?.and_then(|v| v.value().as_u64()))
        }
    };
}

impl ReadTxn {
    btc_read_methods!();

    /// The header the canonical index names at `height`.
    ///
    /// A canonical hash with no stored row is a broken store, not a gap:
    /// return an internal error so a reader cannot silently invent a hole.
    pub(crate) fn canonical_header(&self, height: u64) -> Result<Option<BitcoinHeader>, Error> {
        let Some(hash) = self.canonical_at(height)? else {
            return Ok(None);
        };
        let Some((fork, stored_height)) = self.locate(&hash)? else {
            return Err(Error::Internal(format!(
                "the canonical block {hash} at {height} has no stored row"
            )));
        };
        self.header_at(fork, stored_height)
    }

    /// Cached tag states for the coinbase rows in `from..=to`.
    ///
    /// A row whose block is not canonical reads as [`CoinbaseTag::Missing`],
    /// matching `coinbase_tag_at`. Stored rows are kept, so a row from a chain a
    /// fork switch replaced must not feed the scan its tag.
    pub(crate) fn coinbase_tags(
        &self,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, CoinbaseTag)>, Error> {
        let canonical = self.txn.open_table(BTC_CANONICAL)?;
        let table = self.txn.open_table(BTC_COINBASES)?;
        let mut out = Vec::new();
        for item in table.range(from..=to)? {
            let (height, row) = item?;
            let height = height.value();
            let row = row.value();
            let on_best = canonical
                .get(height)?
                .map(|value| value.value().0.to_byte_array());
            let state = if on_best != Some(row.block_hash) {
                // The row belongs to a fork that is no longer canonical, such
                // as after a checkpoint-triggered switch on open. Match
                // `coinbase_tag_at`: the height is missing, not tagged.
                CoinbaseTag::Missing
            } else {
                match row.tag {
                    Some(payload) => CoinbaseTag::Tagged(Tag::from_payload(&payload)),
                    None => CoinbaseTag::Legacy,
                }
            };
            out.push((height, state));
        }
        Ok(out)
    }

    /// The stored coinbase row at `height`, if any.
    pub(crate) fn coinbase_at(&self, height: u64) -> Result<Option<CoinbaseRow>, Error> {
        let table = self.txn.open_table(BTC_COINBASES)?;
        Ok(table.get(height)?.map(|v| v.value()))
    }

    /// The first stored header on `fork_id` in `from_height..=tip_height`.
    #[cfg(test)]
    pub(crate) fn next_stored_header(
        &self,
        fork_id: u64,
        from_height: u64,
        tip_height: u64,
    ) -> Result<Option<(u64, BitcoinHeader)>, Error> {
        let table = self.txn.open_table(BTC_HEADERS)?;
        let mut range = table.range((fork_id, from_height)..=(fork_id, tip_height))?;
        let Some(item) = range.next() else {
            return Ok(None);
        };
        let (key, row) = item?;
        Ok(Some((key.value().1, row.value().header)))
    }

    /// Number of live forks (test-only).
    #[cfg(test)]
    pub(crate) fn fork_count(&self) -> Result<u64, Error> {
        let table = self.txn.open_table(BTC_FORKS)?;
        Ok(table.iter()?.count() as u64)
    }

    /// The network the store was initialized for, if any.
    #[cfg(test)]
    pub(crate) fn network(&self) -> Result<Option<Network>, Error> {
        let table = self.txn.open_table(BTC_META)?;
        Ok(table
            .get(META_NETWORK)?
            .and_then(|v| v.value().as_text().and_then(|t| t.parse().ok())))
    }
}

impl WriteTxn {
    btc_read_methods!();

    /// The store layout version, if recorded.
    pub(crate) fn schema_version(&self) -> Result<Option<u64>, Error> {
        self.meta_u64(META_SCHEMA_VERSION)
    }

    /// The clock mode the store was initialized with, if recorded.
    pub(crate) fn clock_mode(&self) -> Result<Option<ClockModeKind>, Error> {
        let table = self.txn.open_table(BTC_META)?;
        Ok(table
            .get(META_CLOCK_MODE)?
            .and_then(|value| value.value().as_text().and_then(ClockModeKind::parse)))
    }

    /// The full structural check: best fork, latest checkpoint, final block and every fork's
    /// work.
    ///
    /// O(forks), not O(rows). It runs once per open. A commit uses
    /// [`Self::validate_committed_state`], which checks only the forks the
    /// transaction wrote. The full row scan is [`validate_chain_state`],
    /// which is test/debug-only.
    pub(crate) fn validate_open_state(&self) -> Result<(), Error> {
        self.validate_state(None, &[])
    }

    /// The per-commit structural check: the same invariants as
    /// [`Self::validate_open_state`], but only the written forks are
    /// compared against the best fork.
    ///
    /// A fork is never rewritten outside the commit that writes it, so a
    /// fork the transaction did not touch cannot become heavier than the
    /// best fork. The open proves the whole set once per process.
    ///
    /// `pruned` names the forks the same transaction's finality advance
    /// removed. A written fork may be missing only when it is in that set;
    /// any other missing fork means the transaction lost state it wrote.
    pub(crate) fn validate_committed_state(
        &self,
        touched: &[u64],
        pruned: &[u64],
    ) -> Result<(), Error> {
        self.validate_state(Some(touched), pruned)
    }

    fn validate_state(&self, touched: Option<&[u64]>, pruned: &[u64]) -> Result<(), Error> {
        let Some(best) = self.best_fork()? else {
            return Ok(());
        };
        let best_meta = self
            .fork_meta(best)?
            .ok_or_else(|| Error::Internal(format!("the best fork {best} has no metadata")))?;
        let tip_height = best_meta.tip_height;
        let tip_header = self.header_at(best, tip_height)?.ok_or_else(|| {
            Error::Internal(format!(
                "the best fork {best} has no row at its tip {tip_height}"
            ))
        })?;
        if tip_header.block_hash() != best_meta.tip_hash {
            return Err(Error::Internal(format!(
                "the best fork {best} tip hash does not match its metadata"
            )));
        }
        let tip_work = self.work_at(best, tip_height)?.ok_or_else(|| {
            Error::Internal(format!("the best fork {best} has no work at its tip"))
        })?;
        if tip_work != best_meta.tip_work {
            return Err(Error::Internal(format!(
                "the best fork {best} tip work does not match its metadata"
            )));
        }

        // The latest checkpoint selects the eligible chain: the best fork
        // must contain it, and only forks that contain it compete on work. A
        // fork that diverged below it is an ineligible dead fork; it may carry
        // more work but cannot be best.
        let latest = self.latest_checkpoint()?;
        let latest_checkpoint = match latest {
            Some(height) => Some((
                height,
                self.checkpoint_at(height)?.ok_or_else(|| {
                    Error::Internal(format!(
                        "no stored checkpoint at the latest height {height}"
                    ))
                })?,
            )),
            None => None,
        };
        if let Some((height, checkpoint)) = latest_checkpoint {
            let on_best = self.header_at(best, height)?;
            if height > tip_height
                || on_best.map(|header| header.block_hash()) != Some(checkpoint.block_hash())
            {
                return Err(Error::Internal(format!(
                    "the latest checkpoint {height} is not on the best chain"
                )));
            }
        }
        let eligible = |fork: u64| -> Result<bool, Error> {
            match latest_checkpoint {
                Some((height, checkpoint)) => Ok(self
                    .header_at(fork, height)?
                    .map(|header| header.block_hash())
                    == Some(checkpoint.block_hash())),
                None => Ok(true),
            }
        };

        let best_work = best_meta.tip_work;
        match touched {
            None => {
                for (fork, meta) in self.all_forks()? {
                    if eligible(fork)? && meta.tip_work > best_work {
                        return Err(Error::Internal(format!(
                            "fork {fork} carries more work than the best fork {best}"
                        )));
                    }
                }
            }
            Some(touched) => {
                for &fork in touched {
                    if fork == best {
                        continue;
                    }
                    // The finality advance in this same transaction may have
                    // pruned a touched fork because the new final block
                    // excludes it. That is the only valid way for a written
                    // fork to disappear, so a missing fork outside `pruned`
                    // still fails closed.
                    let Some(meta) = self.fork_meta(fork)? else {
                        if pruned.contains(&fork) {
                            continue;
                        }
                        return Err(Error::Internal(format!(
                            "the written fork {fork} has no metadata and was not pruned"
                        )));
                    };
                    if eligible(fork)? && meta.tip_work > best_work {
                        return Err(Error::Internal(format!(
                            "fork {fork} carries more work than the best fork {best}"
                        )));
                    }
                }
            }
        }

        let final_block = self.final_block()?;
        if let Some((final_height, final_hash)) = final_block {
            if final_height > tip_height {
                return Err(Error::Internal(format!(
                    "the final block {final_height} is above the best tip {tip_height}"
                )));
            }
            let on_best = self.header_at(best, final_height)?;
            if on_best.map(|header| header.block_hash()) != Some(final_hash) {
                return Err(Error::Internal(format!(
                    "the final block {final_hash} at {final_height} is not on the best chain"
                )));
            }
            if let Some((latest, _)) = latest_checkpoint
                && final_height < latest
            {
                return Err(Error::Internal(format!(
                    "the final block {final_height} is below the latest checkpoint {latest}"
                )));
            }
            // No fork may reach the final block height without carrying the
            // final block. The advance prunes those forks in the same
            // transaction; a committed state that still has one is invalid.
            self.validate_final_fork_gate()?;
        }
        if let Some((height, checkpoint)) = latest_checkpoint
            && self.canonical_at(height)? != Some(checkpoint.block_hash())
        {
            return Err(Error::Internal(format!(
                "the canonical index does not name the latest checkpoint {height}"
            )));
        }

        if self.canonical_at(tip_height)? != Some(best_meta.tip_hash) {
            return Err(Error::Internal(format!(
                "the canonical index does not name the best tip {tip_height}"
            )));
        }
        if let Some((canonical_tip, _)) = self.canonical_tip()?
            && canonical_tip > tip_height
        {
            return Err(Error::Internal(format!(
                "the canonical index reaches {canonical_tip}, above the best tip {tip_height}"
            )));
        }

        Ok(())
    }

    /// The network the store was initialized for, if any. Recorded at
    /// initialization time so a resume with the wrong network is refused rather
    /// than silently validated against the wrong consensus parameters.
    pub(crate) fn network(&self) -> Result<Option<Network>, Error> {
        let table = self.txn.open_table(BTC_META)?;
        Ok(table
            .get(META_NETWORK)?
            .and_then(|v| v.value().as_text().and_then(|t| t.parse().ok())))
    }

    /// Write the trusted checkpoints: one header per difficulty period, taken
    /// on faith without validating ancestors, and create the root chain on top
    /// of them.
    ///
    /// Called by [`Core::initialize_with_checkpoints`](crate::Core) on a store
    /// with no chain. It is refused if the store already carries one, so it can
    /// never clobber a taller tip or a more advanced latest checkpoint.
    ///
    /// Because difficulty is constant within a period, each checkpoint header
    /// pins the work of its whole 2016-block period, so cumulative work is
    /// known at every boundary without holding every block. The entries must be
    /// one period apart (contiguous, ascending), starting at a period boundary.
    pub(crate) fn put_checkpoints(&self, entries: &[(u64, BitcoinHeader)]) -> Result<(), Error> {
        if self.fork_meta(0)?.is_some() {
            return Err(Error::Internal(
                "store already holds trusted checkpoints".into(),
            ));
        }
        if entries.is_empty() {
            return Err(Error::Internal("no trusted checkpoints to write".into()));
        }
        let mut sorted = entries.to_vec();
        sorted.sort_by_key(|(h, _)| *h);
        for w in sorted.windows(2) {
            if w[1].0 != w[0].0 + DIFFICULTY_PERIOD {
                return Err(Error::Internal(format!(
                    "checkpoints must be contiguous difficulty periods: {} then {}",
                    w[0].0, w[1].0
                )));
            }
        }
        if !sorted[0].0.is_multiple_of(DIFFICULTY_PERIOD) {
            return Err(Error::Internal(format!(
                "the trusted checkpoints must start at a difficulty-period boundary, got {}",
                sorted[0].0
            )));
        }

        {
            let mut headers = self.txn.open_table(BTC_HEADERS)?;
            let mut hash_loc = self.txn.open_table(BTC_HASH_LOC)?;
            let mut forks = self.txn.open_table(BTC_FORKS)?;
            let mut checkpoints = self.txn.open_table(BTC_CHECKPOINTS)?;
            let mut meta = self.txn.open_table(BTC_META)?;
            let mut cum = Work::from_be_bytes([0; 32]);
            let mut prev_w = Work::from_be_bytes([0; 32]);
            for (i, (height, header)) in sorted.iter().enumerate() {
                let w = header.target().to_work();
                cum = if i == 0 {
                    w // just the boundary block itself
                } else {
                    // Period (i-1) had `DIFFICULTY_PERIOD` blocks at `prev_w`;
                    // the boundary block `prev_w` was already counted, so add
                    // the remaining `DIFFICULTY_PERIOD - 1` plus this block.
                    cum + work_scaled(prev_w, DIFFICULTY_PERIOD - 1) + w
                };
                prev_w = w;
                checkpoints.insert(*height, BtcHeader(*header))?;
                hash_loc.insert(header.block_hash().as_byte_array().as_slice(), (0, *height))?;
                // The checkpoint table doubles as the root chain's headers at
                // these heights, with cumulative work.
                headers.insert(
                    (0, *height),
                    BtcRow {
                        header: *header,
                        work: cum,
                    },
                )?;
            }
            let last = sorted.last().expect("checked non-empty above").0;
            let last_hash = sorted
                .last()
                .expect("checked non-empty above")
                .1
                .block_hash();
            let root = ForkMeta {
                forkpoint: sorted[0].0,
                parent: None,
                forkpoint_hash: sorted[0].1.block_hash(),
                tip_height: last,
                tip_hash: last_hash,
                tip_work: cum,
            };
            forks.insert(0, root)?;
            meta.insert(META_FINAL_BLOCK, Meta::U64(last))?;
            meta.insert(META_FINAL_BLOCK_HASH, Meta::Text(last_hash.to_string()))?;
            meta.insert(META_BEST_FORK, Meta::U64(0))?;
            meta.insert(META_NEXT_FORK, Meta::U64(1))?;
        }
        self.ensure_canonical(0)?;
        Ok(())
    }

    /// Create a new fork diverging from `parent` at `forkpoint`; the block at
    /// `forkpoint` is `forkpoint_hash`. Returns the new fork id.
    ///
    /// The new fork's tip starts empty (`tip_height = forkpoint - 1`, pointing
    /// at its parent block) and is overwritten by the first `put_headers`.
    pub(crate) fn create_fork(
        &self,
        parent: u64,
        forkpoint: u64,
        forkpoint_hash: BlockHash,
    ) -> Result<u64, Error> {
        let id = {
            let mut meta = self.txn.open_table(BTC_META)?;
            let next = meta
                .get(META_NEXT_FORK)?
                .and_then(|v| v.value().as_u64())
                .unwrap_or(1);
            meta.insert(META_NEXT_FORK, Meta::U64(next + 1))?;
            next
        };
        let meta = ForkMeta {
            forkpoint,
            parent: Some(parent),
            forkpoint_hash,
            tip_height: forkpoint.saturating_sub(1),
            tip_hash: BlockHash::all_zeros(),
            tip_work: Work::from_be_bytes([0; 32]),
        };
        {
            let mut forks = self.txn.open_table(BTC_FORKS)?;
            forks.insert(id, meta)?;
        }
        Ok(id)
    }

    /// Append a contiguous run of headers to a fork in this transaction. Each
    /// entry carries its cumulative work (through that header, on this fork).
    ///
    /// The checkpoint table stays as the configured set. A synced boundary is
    /// an ordinary header row and never becomes a trusted checkpoint.
    pub(crate) fn put_headers(
        &self,
        fork_id: u64,
        entries: &[(u64, &BitcoinHeader, Work)],
    ) -> Result<(), Error> {
        if entries.is_empty() {
            return Ok(());
        }
        {
            let mut headers = self.txn.open_table(BTC_HEADERS)?;
            let mut hash_loc = self.txn.open_table(BTC_HASH_LOC)?;
            let mut forks = self.txn.open_table(BTC_FORKS)?;
            for &(height, header, cum) in entries {
                headers.insert(
                    (fork_id, height),
                    BtcRow {
                        header: *header,
                        work: cum,
                    },
                )?;
                hash_loc.insert(
                    header.block_hash().as_byte_array().as_slice(),
                    (fork_id, height),
                )?;
            }
            let last = entries.last().expect("checked non-empty above");
            let last_hash = last.1.block_hash();
            let mut meta = forks.get(fork_id)?.map(|v| v.value());
            if let Some(m) = meta.as_mut() {
                m.tip_height = last.0;
                m.tip_hash = last_hash;
                m.tip_work = last.2;
            }
            let meta = meta.expect("fork meta must exist before appending headers");
            forks.insert(fork_id, meta)?;
        }
        Ok(())
    }

    /// Insert trusted checkpoint rows in one table open.
    ///
    /// The header rows and their cumulative work must already be on a stored
    /// chain; this records the trust markers only. The open calls it to adopt
    /// the configured suffix the store already has. It never writes a header
    /// row or a hash location, so adoption cannot change chain selection or
    /// cumulative work.
    pub(crate) fn insert_checkpoints(&self, entries: &[(u64, BitcoinHeader)]) -> Result<(), Error> {
        let mut checkpoints = self.txn.open_table(BTC_CHECKPOINTS)?;
        for (height, header) in entries {
            checkpoints.insert(*height, BtcHeader(*header))?;
        }
        Ok(())
    }

    /// Write checkpoint rows directly. The header rows must already exist;
    /// only the checkpoint table changes.
    ///
    /// Test-only: the specs use this to reproduce the table an older store
    /// could hold.
    #[cfg(test)]
    pub(crate) fn put_checkpoint_rows(
        &self,
        entries: &[(u64, BitcoinHeader)],
    ) -> Result<(), Error> {
        self.insert_checkpoints(entries)
    }

    /// Drop every fork and row that cannot be on a chain containing the final
    /// block.
    ///
    /// The best chain must contain `hash` at `height`; the caller has just
    /// moved the final block onto it. Every other fork either contains the
    /// same block (it may diverge above it and stay extendable) or excludes it.
    /// An excluding fork loses every row from its first divergence from the
    /// canonical chain to its tip; when it diverged at its forkpoint, no row
    /// is left and the fork is removed. A fork with no divergence is a
    /// canonical prefix (an ancestor of the best chain), so it is kept: the
    /// canonical read still resolves through it below its tip.
    ///
    /// Only non-canonical rows are deleted. The canonical index, the best fork,
    /// the checkpoint table and the coinbase rows are untouched.
    ///
    /// Returns the ids of the forks it removed. A partially pruned fork keeps
    /// its id, so a commit's touched-fork check can still find it.
    pub(crate) fn prune_to_final_block(
        &self,
        height: u64,
        hash: BlockHash,
    ) -> Result<Vec<u64>, Error> {
        let Some(best) = self.best_fork()? else {
            return Err(Error::Internal(
                "the final block moved without a best chain".into(),
            ));
        };
        if !self.fork_contains(best, height, hash)? {
            return Err(Error::Internal(format!(
                "the best chain does not contain the final block {hash} at {height}"
            )));
        }
        let first_stored = self.fork_meta(0)?.map_or(0, |meta| meta.forkpoint);

        // Descending id: a child is pruned before its parent. A surviving
        // child always implies its parent contains the final block (or is a
        // canonical prefix), so a parent is never removed from under it.
        let mut forks = self.all_forks()?;
        forks.sort_by_key(|(fork, _)| std::cmp::Reverse(*fork));
        let mut removed = Vec::new();
        for (fork, meta) in forks {
            if fork == best || self.fork_contains(fork, height, hash)? {
                continue;
            }
            // The first height whose block on this fork's chain differs from
            // the canonical block there. Below its forkpoint the chain resolves
            // through the ancestors, so a shared prefix compares equal and is
            // kept: the canonical chain needs those rows. A divergence below
            // the forkpoint forces the fork's own first row to differ too, so
            // starting at the forkpoint cannot miss one and skips the dead
            // ancestor range.
            let start = first_stored.max(meta.forkpoint);
            let mut divergence = None;
            for h in start..=meta.tip_height {
                let here = self.header_at(fork, h)?.map(|header| header.block_hash());
                let canonical = self.header_at(best, h)?.map(|header| header.block_hash());
                if here != canonical {
                    divergence = Some(h);
                    break;
                }
            }
            let Some(first) = divergence else {
                // Every surviving row is canonical. Keep the fork so a caller
                // can still resolve the shared prefix.
                continue;
            };
            let from = first.max(meta.forkpoint);
            self.remove_fork_rows(fork, from, meta.tip_height)?;
            if from == meta.forkpoint {
                let mut forks = self.txn.open_table(BTC_FORKS)?;
                forks.remove(fork)?;
                removed.push(fork);
                continue;
            }
            // Keep the rows below the divergence and move the tip to the last
            // kept row.
            let mut meta = meta;
            meta.tip_height = from - 1;
            meta.tip_hash = self
                .header_at(fork, from - 1)?
                .ok_or_else(|| Error::Internal(format!("no kept row below {from}")))?
                .block_hash();
            meta.tip_work = self.work_at(fork, from - 1)?.ok_or_else(|| {
                Error::Internal(format!("no work at the pruned tip {}", from - 1))
            })?;
            let mut forks = self.txn.open_table(BTC_FORKS)?;
            forks.insert(fork, meta)?;
        }
        Ok(removed)
    }

    /// Whether `fork`'s chain has `hash` at `height`. A fork whose tip is below
    /// `height` does not reach it.
    fn fork_contains(&self, fork: u64, height: u64, hash: BlockHash) -> Result<bool, Error> {
        let Some(meta) = self.fork_meta(fork)? else {
            return Ok(false);
        };
        if meta.tip_height < height {
            return Ok(false);
        }
        Ok(self
            .header_at(fork, height)?
            .is_some_and(|header| header.block_hash() == hash))
    }

    /// Delete every row of `fork` in `from..=tip`.
    fn remove_fork_rows(&self, fork: u64, from: u64, tip: u64) -> Result<(), Error> {
        if tip < from {
            return Ok(());
        }
        let rows: Vec<(u64, BlockHash)> = {
            let headers = self.txn.open_table(BTC_HEADERS)?;
            let mut out = Vec::new();
            for item in headers.range((fork, from)..=(fork, tip))? {
                let (key, row) = item?;
                out.push((key.value().1, row.value().header.block_hash()));
            }
            out
        };
        for (height, hash) in rows {
            self.remove_header_row(fork, height, hash)?;
        }
        Ok(())
    }

    fn remove_header_row(&self, fork: u64, height: u64, hash: BlockHash) -> Result<(), Error> {
        // The prune must never delete a row the canonical index still names.
        // If it tries to, the store is inconsistent: fail closed instead of
        // leaving a dangling canonical entry.
        if self.canonical_at(height)? == Some(hash) {
            return Err(Error::Internal(format!(
                "the prune would remove the canonical header {hash} at {height}"
            )));
        }
        {
            let mut headers = self.txn.open_table(BTC_HEADERS)?;
            headers.remove((fork, height))?;
        }
        let mut hash_loc = self.txn.open_table(BTC_HASH_LOC)?;
        hash_loc.remove(hash.as_byte_array().as_slice())?;
        Ok(())
    }

    /// Store (or replace) the canonical coinbase at `height`.
    pub(crate) fn put_coinbase(&self, height: u64, row: CoinbaseRow) -> Result<(), Error> {
        let mut table = self.txn.open_table(BTC_COINBASES)?;
        table.insert(height, row)?;
        Ok(())
    }

    /// Cache the parsed tag on an existing coinbase row.
    pub(crate) fn update_coinbase_tag(
        &self,
        height: u64,
        tag: Option<[u8; 32]>,
    ) -> Result<bool, Error> {
        let mut table = self.txn.open_table(BTC_COINBASES)?;
        let Some(mut row) = table.get(height)?.map(|value| value.value()) else {
            return Ok(false);
        };
        row.tag = tag;
        table.insert(height, row)?;
        Ok(true)
    }

    /// Write one canonical-chain entry.
    fn put_canonical(&self, height: u64, hash: BlockHash) -> Result<(), Error> {
        let mut table = self.txn.open_table(BTC_CANONICAL)?;
        table.insert(height, CanonicalHash(hash))?;
        Ok(())
    }

    /// Remove one canonical-chain entry.
    fn remove_canonical(&self, height: u64) -> Result<(), Error> {
        let mut table = self.txn.open_table(BTC_CANONICAL)?;
        table.remove(height)?;
        Ok(())
    }

    /// Rebuild the canonical index from `best`'s chain, then stamp the schema
    /// version. Used on a fresh store and to migrate a store written before
    /// the canonical index existed.
    pub(crate) fn rebuild_canonical(&self, best: u64) -> Result<(), Error> {
        let meta = self.fork_meta(best)?.ok_or_else(|| {
            Error::Internal(format!(
                "cannot rebuild the canonical index for fork {best}"
            ))
        })?;
        let root = self
            .fork_meta(0)?
            .map_or(meta.forkpoint, |root| root.forkpoint);

        let keys: Vec<u64> = {
            let table = self.txn.open_table(BTC_CANONICAL)?;
            let mut keys = Vec::new();
            for item in table.iter()? {
                let (height, _) = item?;
                keys.push(height.value());
            }
            keys
        };
        {
            let mut table = self.txn.open_table(BTC_CANONICAL)?;
            for height in keys {
                table.remove(height)?;
            }
        }

        let mut rows = Vec::new();
        for height in root..=meta.tip_height {
            if let Some(header) = self.header_at(best, height)? {
                rows.push((height, header.block_hash()));
            }
        }
        {
            let mut table = self.txn.open_table(BTC_CANONICAL)?;
            for (height, hash) in rows {
                table.insert(height, CanonicalHash(hash))?;
            }
        }
        let mut meta_table = self.txn.open_table(BTC_META)?;
        meta_table.insert(META_SCHEMA_VERSION, Meta::U64(SCHEMA_VERSION))?;
        Ok(())
    }

    /// Rewrite the canonical suffix when the best fork changes.
    ///
    /// Forks only diverge, so the old and new chains share a prefix. Walk down
    /// from the lower tip until the new chain meets the old canonical index,
    /// then replace the old suffix with the new one.
    fn update_canonical(&self, old_best: Option<u64>, new_best: u64) -> Result<(), Error> {
        let new_meta = self.fork_meta(new_best)?.ok_or_else(|| {
            Error::Internal(format!("the new best fork {new_best} has no metadata"))
        })?;
        let Some(old_best) = old_best else {
            return self.rebuild_canonical(new_best);
        };
        let Some((old_tip, _)) = self.fork_tip(old_best)? else {
            return self.rebuild_canonical(new_best);
        };

        let root = self
            .fork_meta(0)?
            .map_or(new_meta.forkpoint, |root| root.forkpoint);
        let start = old_tip.min(new_meta.tip_height);
        let mut divergence = None;
        let mut height = start;
        loop {
            let canonical = self.canonical_at(height)?;
            let new = self
                .header_at(new_best, height)?
                .map(|header| header.block_hash());
            if canonical == new {
                divergence = Some(height.saturating_add(1));
                break;
            }
            if height <= root {
                break;
            }
            height -= 1;
        }
        let divergence = divergence.ok_or_else(|| {
            Error::Internal("the old and new best chains do not share a prefix".into())
        })?;

        for height in divergence..=old_tip {
            self.remove_canonical(height)?;
        }
        for height in divergence..=new_meta.tip_height {
            let header = self.header_at(new_best, height)?.ok_or_else(|| {
                Error::Internal(format!(
                    "the new best chain {new_best} has no header at {height}"
                ))
            })?;
            self.put_canonical(height, header.block_hash())?;
        }
        Ok(())
    }

    /// Ensure the canonical index exists. A store written before the index is
    /// rebuilt from the best chain; a fresh store is stamped by
    /// `put_checkpoints`.
    pub(crate) fn ensure_canonical(&self, best: u64) -> Result<(), Error> {
        let needs = self
            .schema_version()?
            .is_none_or(|version| version < SCHEMA_VERSION)
            || self.canonical_tip()?.is_none();
        if needs {
            self.rebuild_canonical(best)?;
        }
        Ok(())
    }

    /// Test-only: overwrite one canonical entry, to prove the validator
    /// catches a diverged index.
    #[cfg(test)]
    pub(crate) fn force_canonical(&self, height: u64, hash: BlockHash) -> Result<(), Error> {
        self.put_canonical(height, hash)
    }

    /// Test-only: remove the canonical index and its schema stamp, to build a
    /// store written before the index existed.
    #[cfg(test)]
    pub(crate) fn clear_canonical(&self) -> Result<(), Error> {
        let keys: Vec<u64> = {
            let table = self.txn.open_table(BTC_CANONICAL)?;
            let mut keys = Vec::new();
            for item in table.iter()? {
                let (height, _) = item?;
                keys.push(height.value());
            }
            keys
        };
        {
            let mut table = self.txn.open_table(BTC_CANONICAL)?;
            for height in keys {
                table.remove(height)?;
            }
        }
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.remove(META_SCHEMA_VERSION)?;
        Ok(())
    }

    /// Mark `fork_id` as the best (heaviest) chain, rewriting the canonical
    /// suffix when the choice changes.
    pub(crate) fn set_best_fork(&self, fork_id: u64) -> Result<(), Error> {
        let old = self.best_fork()?;
        // Always refresh: the fork id can stay the same while its tip grows.
        // `update_canonical` is idempotent when nothing moved.
        self.update_canonical(old, fork_id)?;
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.insert(META_BEST_FORK, Meta::U64(fork_id))?;
        Ok(())
    }

    /// Record the network the store is initialized for (read back by the
    /// network check at the top of [`crate::Core::submit_bitcoin_headers`]).
    pub(crate) fn set_network(&self, network: Network) -> Result<(), Error> {
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.insert(META_NETWORK, Meta::Text(network.to_string()))?;
        Ok(())
    }

    /// Record the clock mode the store was initialized with.
    pub(crate) fn set_clock_mode(&self, mode: ClockModeKind) -> Result<(), Error> {
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.insert(META_CLOCK_MODE, Meta::Text(mode.as_str().to_owned()))?;
        Ok(())
    }

    /// Record the final block: the height and the block hash, together.
    pub(crate) fn set_final_block(&self, height: u64, hash: BlockHash) -> Result<(), Error> {
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.insert(META_FINAL_BLOCK, Meta::U64(height))?;
        meta.insert(META_FINAL_BLOCK_HASH, Meta::Text(hash.to_string()))?;
        Ok(())
    }

    /// Record the greatest caller clock seen.
    pub(crate) fn set_caller_clock_mark(&self, now: u64) -> Result<(), Error> {
        let mut meta = self.txn.open_table(BTC_META)?;
        meta.insert(META_CALLER_CLOCK_MARK, Meta::U64(now))?;
        Ok(())
    }
}

/// `work` added to itself `n` times. (`Work` has no `Mul`, and the per-period
/// scaling only ever happens at initialization time, so a loop is fine.)
fn work_scaled(work: Work, n: u64) -> Work {
    let mut acc = Work::from_be_bytes([0; 32]);
    for _ in 0..n {
        acc = acc + work;
    }
    acc
}
