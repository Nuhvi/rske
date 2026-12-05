//! A Bitcoin partial Merkle tree, as bitcoinj-thin's `PartialMerkleTree`
//! (`v0.14.4-rsk-18`) reads and walks it, and as rskj's
//! `PartialMerkleTreeFormatUtils.hasExpectedSize` sizes it.
//!
//! rskj reads one wherever it has to be shown that a Bitcoin transaction is
//! in a Bitcoin block: below RSKIP92, a merge-mined block's coinbase
//! (`GenesisMerkleProofValidator`), and in the Bridge, a peg-in or a coinbase
//! registered for its witness root. Each goes through the one bitcoinj
//! class, so each goes through this.
//!
//! bitcoinj holds every hash in display order, the reverse of the bytes a
//! Bitcoin block hashes, and so does this. The hashes a tree matches and its
//! root come back that way, and two nodes are tested for a 64-byte
//! transaction that way, as bitcoinj tests them.
//!
//! A tree is the block's transaction count, four bytes little-endian, read
//! into a Java `int`; a varint count of hashes, then the hashes, 32 bytes
//! each; and a varint count of flag bytes, then the flag bytes, whose bits
//! are read least significant first.

use crate::validation::merged_mining::{combine_left_right, parses_as_a_64_byte_transaction};

/// bitcoinj `BtcBlock.MAX_BLOCK_SIZE / 60`: no more transactions than a
/// block of a million bytes holds at 60 bytes each, the least one takes.
pub const MAX_TRANSACTIONS: i32 = 1_000_000 / 60;

/// bitcoinj `Message.MAX_SIZE`: the longest array it reads, 32 MiB.
const MAX_ARRAY: i32 = 0x0200_0000;

/// Where bitcoinj throws: a `ProtocolException` reading a tree, or a
/// `VerificationException` walking it. rskj takes them alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PmtError {
    #[error("the partial merkle tree runs past its bytes, or counts below zero")]
    Unreadable,
    #[error("the partial merkle tree has no transactions")]
    NoTransactions,
    #[error("the partial merkle tree has more transactions than a block holds")]
    TooManyTransactions,
    #[error("the partial merkle tree has more hashes than transactions")]
    MoreHashesThanTransactions,
    #[error("the partial merkle tree has fewer flag bits than hashes")]
    FewerBitsThanHashes,
    #[error("the partial merkle tree runs out of flag bits")]
    OutOfBits,
    #[error("the partial merkle tree runs out of hashes")]
    OutOfHashes,
    #[error("the partial merkle tree repeats a branch")]
    DuplicatedBranches,
    #[error("two nodes of the partial merkle tree form a Bitcoin transaction")]
    NodesFormTransaction,
    #[error("the partial merkle tree has flag bits or hashes it does not use")]
    UnusedData,
}

/// A partial Merkle tree as bitcoinj reads one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialMerkleTree {
    transaction_count: i32,
    /// In display order: bitcoinj's `readHash` reverses each.
    hashes: Vec<[u8; 32]>,
    matched_child_bits: Vec<u8>,
}

impl PartialMerkleTree {
    /// `new PartialMerkleTree(params, payload, 0)`, which reads a tree from the
    /// start of `payload` and leaves whatever follows it unread.
    pub fn parse(payload: &[u8]) -> Result<Self, PmtError> {
        let count = payload.get(..4).ok_or(PmtError::Unreadable)?;
        // `(int) readUint32()`: from 2^31 on, negative.
        let transaction_count = u32::from_le_bytes(count.try_into().expect("four bytes")) as i32;
        let mut cursor = 4;

        // `(int) readVarInt()` keeps a varint's low 32 bits, and a count
        // below zero sizes the list bitcoinj makes for the hashes below zero,
        // which throws.
        let (hash_count, size) = var_int(payload, cursor).ok_or(PmtError::Unreadable)?;
        cursor += size;
        let hash_count = hash_count as i32;
        if hash_count < 0 {
            return Err(PmtError::Unreadable);
        }
        let mut hashes = Vec::new();
        for _ in 0..hash_count {
            let wire = payload
                .get(cursor..cursor + 32)
                .ok_or(PmtError::Unreadable)?;
            let mut hash: [u8; 32] = wire.try_into().expect("32 bytes");
            hash.reverse();
            hashes.push(hash);
            cursor += 32;
        }

        // `readBytes((int) readVarInt())`, which refuses more than 32 MiB or
        // more than is left, and below zero cannot make the array.
        let (flag_bytes, size) = var_int(payload, cursor).ok_or(PmtError::Unreadable)?;
        cursor += size;
        let flag_bytes = flag_bytes as i32;
        if !(0..=MAX_ARRAY).contains(&flag_bytes) {
            return Err(PmtError::Unreadable);
        }
        let bits = payload
            .get(cursor..cursor + flag_bytes as usize)
            .ok_or(PmtError::Unreadable)?;

        Ok(Self {
            transaction_count,
            hashes,
            matched_child_bits: bits.to_vec(),
        })
    }

    /// The block's transaction count, as the Java `int` bitcoinj holds it in.
    pub fn transaction_count(&self) -> i32 {
        self.transaction_count
    }

    /// The tree's hashes, in display order.
    pub fn hashes(&self) -> &[[u8; 32]] {
        &self.hashes
    }

    /// The flag bytes.
    pub fn matched_child_bits(&self) -> &[u8] {
        &self.matched_child_bits
    }

    /// `getTxnHashAndMerkleRoot`: the transactions the tree matches and the
    /// root it walks up to, both in display order.
    pub fn txn_hashes_and_merkle_root(&self) -> Result<(Vec<[u8; 32]>, [u8; 32]), PmtError> {
        let count = self.transaction_count;
        if count == 0 {
            return Err(PmtError::NoTransactions);
        }
        if count > MAX_TRANSACTIONS {
            return Err(PmtError::TooManyTransactions);
        }
        // Java `int`s, so a count below zero fails here.
        if self.hashes.len() as i64 > i64::from(count) {
            return Err(PmtError::MoreHashesThanTransactions);
        }
        // At least a bit for every node, and a node for every hash.
        if self.matched_child_bits.len() * 8 < self.hashes.len() {
            return Err(PmtError::FewerBitsThanHashes);
        }

        let mut height = 0;
        while tree_width(count, height) > 1 {
            height += 1;
        }
        let mut walk = Walk {
            tree: self,
            bits_used: 0,
            hashes_used: 0,
            matched: Vec::new(),
        };
        let root = walk.extract(height, 0)?;

        // Every bit, but for the last byte's padding, and every hash.
        if walk.bits_used.div_ceil(8) != self.matched_child_bits.len()
            || walk.hashes_used != self.hashes.len()
        {
            return Err(PmtError::UnusedData);
        }
        Ok((walk.matched, root))
    }
}

/// bitcoinj `getTreeWidth`: how many nodes the tree of `count` transactions
/// has `height` levels up.
fn tree_width(count: i32, height: u32) -> i32 {
    (count + (1 << height) - 1) >> height
}

/// bitcoinj's `recursiveExtractHashes`, with its `ValuesUsed` and the list it
/// gathers the matched hashes in.
struct Walk<'a> {
    tree: &'a PartialMerkleTree,
    bits_used: usize,
    hashes_used: usize,
    matched: Vec<[u8; 32]>,
}

impl Walk<'_> {
    /// The hash of the node `height` levels up at `pos`, depth first.
    fn extract(&mut self, height: u32, pos: i32) -> Result<[u8; 32], PmtError> {
        let bits = &self.tree.matched_child_bits;
        if self.bits_used >= bits.len() * 8 {
            return Err(PmtError::OutOfBits);
        }
        let bit = self.bits_used;
        self.bits_used += 1;
        let parent_of_match = bits[bit / 8] & (1 << (bit % 8)) != 0;

        if height == 0 || !parent_of_match {
            // A leaf, or nothing matched below: the node's hash is given.
            let Some(&hash) = self.tree.hashes.get(self.hashes_used) else {
                return Err(PmtError::OutOfHashes);
            };
            self.hashes_used += 1;
            if height == 0 && parent_of_match {
                self.matched.push(hash);
            }
            return Ok(hash);
        }

        let left = self.extract(height - 1, pos * 2)?;
        let right = if pos * 2 + 1 < tree_width(self.tree.transaction_count, height - 1) {
            let right = self.extract(height - 1, pos * 2 + 1)?;
            if right == left {
                return Err(PmtError::DuplicatedBranches);
            }
            right
        } else {
            left
        };
        if parses_as_a_64_byte_transaction(&left, &right) {
            return Err(PmtError::NodesFormTransaction);
        }
        Ok(combine_left_right(&left, &right))
    }
}

/// rskj `PartialMerkleTreeFormatUtils.hasExpectedSize`: whether `pmt` is
/// exactly the tree its two counts declare, nothing short and nothing over.
/// rskj works the sizes out in Java's exact `int` arithmetic, where an
/// overflow throws, and takes any throw for a no; so does this.
pub fn has_expected_size(pmt: &[u8]) -> bool {
    declared_size(pmt).is_some_and(|size| i64::from(size) == pmt.len() as i64)
}

/// The size `pmt`'s counts declare, where rskj can work it out.
fn declared_size(pmt: &[u8]) -> Option<i32> {
    // `getHashesCount`, the varint after the transaction count, and
    // `Math.multiplyExact(Math.toIntExact(count), 32)`.
    let (hashes, hashes_size) = var_int(pmt, 4)?;
    let hash_bytes = i32::try_from(hashes).ok()?.checked_mul(32)?;
    // `getFlagBitsCount`, the varint after the hashes, at an offset
    // `Math.addExact` works out; one below zero is outside the array.
    let flags_at = (4 + hashes_size as i32).checked_add(hash_bytes)?;
    let (flags, flags_size) = var_int(pmt, usize::try_from(flags_at).ok()?)?;
    let flags = i32::try_from(flags).ok()?;
    (4 + hashes_size as i32 + flags_size as i32)
        .checked_add(flags)?
        .checked_add(hash_bytes)
}

/// bitcoinj `new VarInt(buf, offset)`: the value in the Java `long` it is
/// read into, where a nine-byte one can be negative, and how many bytes it
/// took. `None` where it runs past the end, where bitcoinj throws.
pub fn var_int(buf: &[u8], offset: usize) -> Option<(i64, usize)> {
    let first = *buf.get(offset)?;
    let rest = |n: usize| buf.get(offset + 1..offset + 1 + n);
    Some(match first {
        0..=252 => (i64::from(first), 1),
        253 => (i64::from(u16::from_le_bytes(rest(2)?.try_into().ok()?)), 3),
        254 => (i64::from(u32::from_le_bytes(rest(4)?.try_into().ok()?)), 5),
        255 => (i64::from_le_bytes(rest(8)?.try_into().ok()?), 9),
    })
}
