//! Whether bitcoinj-thin's `BtcBlock` (`v0.14.4-rsk-18`) makes a Bitcoin
//! block of some bytes, or throws.
//!
//! Below RSKIP98 (orchid), rskj's `ProofOfWorkRule` takes a merge-mined
//! block's Bitcoin-header field at any length and makes a bitcoinj block of
//! it: the 80 bytes of a header and, if anything follows, the block's
//! transactions. Nothing after the header is used, but where bitcoinj cannot
//! read it, it throws, and the block is refused. Every merge-mined header on
//! mainnet below orchid is the 80 bytes alone; this decides the rest as
//! bitcoinj does.
//!
//! bitcoinj reads each input and output twice: once into its own message, and
//! once to step the transaction past it, in Java `long`s narrowed into an
//! `int` cursor. Wherever the first reading returns, the second lands where it
//! stopped, since each length it narrows was read whole the first time. So
//! only the first is followed here.

use crate::partial_merkle_tree::var_int;

/// bitcoinj `BtcBlock.HEADER_SIZE`.
pub const HEADER_SIZE: usize = 80;
/// bitcoinj `Message.MAX_SIZE`: the longest array `readBytes` makes, 32 MiB.
const MAX_SIZE: i32 = 0x0200_0000;
/// bitcoinj `TransactionOutPoint.MESSAGE_LENGTH`: a hash and an index.
const OUTPOINT_LENGTH: usize = 36;
/// bitcoinj `Utils.MAX_INITIAL_ARRAY_LENGTH`.
const MAX_INITIAL_ARRAY_LENGTH: i32 = 20;

/// Whether `new BtcBlock(params, payload, 0, serializer, payload.length)`
/// returns rather than throws.
pub fn bitcoinj_reads(payload: &[u8]) -> bool {
    Reader { payload, cursor: 0 }.block().is_some()
}

struct Reader<'a> {
    payload: &'a [u8],
    cursor: usize,
}

impl Reader<'_> {
    /// `BtcBlock.parse` and `parseTransactions`, which reads none where the
    /// header is all there is, and leaves unread whatever follows the last.
    fn block(&mut self) -> Option<()> {
        // Version, the previous block's hash, the merkle root, time, target
        // and nonce.
        self.skip(HEADER_SIZE)?;
        if self.cursor == self.payload.len() {
            return Some(());
        }
        let count = self.var_int()? as i32;
        list(count)?;
        for _ in 0..count {
            self.transaction()?;
        }
        Some(())
    }

    /// `BtcTransaction.parse`: with no inputs, a byte of flags follows, and
    /// its lowest bit, the only one known, says there are witnesses.
    fn transaction(&mut self) -> Option<()> {
        self.skip(4)?;
        let mut inputs = self.inputs()?;
        let mut flags = 0;
        if inputs == 0 {
            flags = self.bytes(1)?[0];
            if flags != 0 {
                inputs = self.inputs()?;
                self.outputs()?;
            }
        } else {
            self.outputs()?;
        }
        if flags & 1 != 0 {
            flags ^= 1;
            self.witnesses(inputs)?;
        }
        if flags != 0 {
            return None;
        }
        // The lock time.
        self.skip(4)
    }

    /// `readInputs`, each input read by `TransactionInput.parse`: its outpoint,
    /// its script and its sequence. How many it read.
    fn inputs(&mut self) -> Option<usize> {
        let count = self.var_int()?;
        list(count as i32)?;
        let mut read = 0;
        // A `long` loop, so a count below zero reads none.
        while (read as i64) < count {
            self.skip(OUTPOINT_LENGTH)?;
            let script = self.var_int()? as i32;
            self.bytes(script)?;
            self.skip(4)?;
            read += 1;
        }
        Some(read)
    }

    /// `readOutputs`, each output read by `TransactionOutput.parse`: its value
    /// and its script.
    fn outputs(&mut self) -> Option<()> {
        let count = self.var_int()?;
        list(count as i32)?;
        let mut read = 0;
        while read < count {
            self.skip(8)?;
            let script = self.var_int()? as i32;
            self.bytes(script)?;
            read += 1;
        }
        Some(())
    }

    /// `readWitness`: for each input, a count of pushes and the pushes, the
    /// count first sizing the list `TransactionWitness` keeps them in.
    fn witnesses(&mut self, inputs: usize) -> Option<()> {
        for _ in 0..inputs {
            let pushes = self.var_int()?;
            list(pushes as i32)?;
            let mut read = 0;
            while read < pushes {
                let push = self.var_int()? as i32;
                self.bytes(push)?;
                read += 1;
            }
        }
        Some(())
    }

    /// `readUint32`, `readInt64` and `readHash`: that many bytes, or a throw.
    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self
            .cursor
            .checked_add(n)
            .filter(|&end| end <= self.payload.len())?;
        self.cursor = end;
        Some(())
    }

    /// `readBytes`, which refuses more than 32 MiB or more than is left, and
    /// cannot make an array below zero.
    fn bytes(&mut self, n: i32) -> Option<&[u8]> {
        if !(0..=MAX_SIZE).contains(&n) {
            return None;
        }
        let start = self.cursor;
        self.skip(n as usize)?;
        Some(&self.payload[start..self.cursor])
    }

    /// `readVarInt`, the value in a Java `long`.
    fn var_int(&mut self) -> Option<i64> {
        let (value, size) = var_int(self.payload, self.cursor)?;
        self.cursor += size;
        Some(value)
    }
}

/// `new ArrayList<>(Math.min(n, Utils.MAX_INITIAL_ARRAY_LENGTH))`, which
/// throws for a capacity below zero.
fn list(n: i32) -> Option<()> {
    (n.min(MAX_INITIAL_ARRAY_LENGTH) >= 0).then_some(())
}
