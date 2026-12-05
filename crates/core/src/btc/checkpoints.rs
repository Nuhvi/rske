//! The embedded trusted checkpoints.
//!
//! One trusted header per difficulty period — heights `0, 2016, 4032, …` — one
//! lowercase-hex 80-byte header per line, line `i` at height
//! `i * DIFFICULTY_PERIOD`. The period is 2016 on every supported network;
//! Bitcoin Core uses 144 on regtest, and HDR-10 records that deviation.
//! Writing these to an empty store lets a node skip the whole-history download
//! (the Electrum model) while still PoW-,
//! continuity-, difficulty- and timestamp-validating every header above the
//! first trusted checkpoint.
//!
//! The file holds only **finalized** checkpoints — each one met the finality
//! rule in force when the file was generated (see [`crate::btc::finality`]), so
//! none of them is subject to reorg. The tip's nearest boundary is deliberately
//! not included.
//!
//! The file lives in this crate at `data/checkpoints.txt`, is compiled in, and
//! is regenerated from a synced store with `rsk-cli export-checkpoints`.

use bitcoin::block::Header as BitcoinHeader;
use bitcoin::consensus::Decodable;

use crate::error::Error;
use crate::store::DIFFICULTY_PERIOD;

/// The embedded trusted checkpoints, one hex header per line in height order.
const CHECKPOINTS: &str = include_str!("../../data/checkpoints.txt");

/// The raw checkpoint file contents (one hex header per line).
pub fn text() -> &'static str {
    CHECKPOINTS
}

/// The trusted checkpoints as `(height, header)`, line `i` at height
/// `i * DIFFICULTY_PERIOD`.
pub fn parse() -> Result<Vec<(u64, BitcoinHeader)>, Error> {
    parse_text(CHECKPOINTS)
}

/// Parse checkpoint text: one hex 80-byte header per line, in height order.
///
/// Empty lines are skipped. Line `i` is at height `i * DIFFICULTY_PERIOD`.
/// [`parse`] applies this to the embedded file; the separate entry point lets
/// the fuzz target feed arbitrary bytes.
pub fn parse_text(text: &str) -> Result<Vec<(u64, BitcoinHeader)>, Error> {
    let mut out = Vec::new();
    for (i, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let bytes = hex::decode(line.trim()).map_err(|e| Error::CheckpointFormat {
            line: i,
            detail: e.to_string(),
        })?;
        if bytes.len() != 80 {
            return Err(Error::CheckpointFormat {
                line: i,
                detail: format!("{} bytes, want 80", bytes.len()),
            });
        }
        let mut reader = bytes.as_slice();
        let header =
            BitcoinHeader::consensus_decode(&mut reader).map_err(|e| Error::CheckpointFormat {
                line: i,
                detail: e.to_string(),
            })?;
        out.push((i as u64 * DIFFICULTY_PERIOD, header));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_checkpoints_parse_contiguously_from_genesis() {
        let checkpoints = parse().expect("embedded checkpoints parse");
        // The file may be trimmed for experiments, so only the shape is
        // asserted: contiguous whole periods from the real genesis.
        assert!(
            checkpoints.len() >= 2,
            "the embedded file needs at least two checkpoints, got {}",
            checkpoints.len()
        );
        assert_eq!(checkpoints[0].0, 0);
        // Line i is at height i * 2016, contiguous.
        for window in checkpoints.windows(2) {
            assert_eq!(window[1].0, window[0].0 + DIFFICULTY_PERIOD);
        }
        // Line 0 is the real mainnet genesis.
        assert_eq!(
            checkpoints[0].1.block_hash().to_string(),
            "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
        );
    }

    /// A valid 80-byte header on its own line parses; blank lines are skipped.
    #[test]
    fn parse_text_accepts_blank_lines_and_a_valid_header() {
        use bitcoin::Network;
        use bitcoin::blockdata::constants::genesis_block;
        use bitcoin::consensus::Encodable;

        let genesis = genesis_block(Network::Bitcoin);
        let mut bytes = Vec::new();
        genesis
            .header
            .consensus_encode(&mut bytes)
            .expect("vec is infallible");
        let text = format!("\n  {}\n\n", hex::encode(bytes));

        let parsed = parse_text(&text).expect("valid header parses");
        assert_eq!(parsed, vec![(0, genesis.header)]);
    }

    /// Non-hex text is reported against the line it came from, not a panic.
    #[test]
    fn parse_text_rejects_non_hex() {
        let err = parse_text("zz").unwrap_err();
        assert!(
            matches!(err, Error::CheckpointFormat { line: 0, .. }),
            "got {err:?}"
        );
    }

    /// Hex that does not decode to one 80-byte header is rejected.
    #[test]
    fn parse_text_rejects_a_short_header() {
        let err = parse_text("00").unwrap_err();
        assert!(
            matches!(err, Error::CheckpointFormat { line: 0, .. }),
            "got {err:?}"
        );
    }

    /// A bad later line is named relative to the non-empty lines before it.
    #[test]
    fn parse_text_reports_the_failing_line() {
        use bitcoin::Network;
        use bitcoin::blockdata::constants::genesis_block;
        use bitcoin::consensus::Encodable;

        let genesis = genesis_block(Network::Bitcoin);
        let mut bytes = Vec::new();
        genesis
            .header
            .consensus_encode(&mut bytes)
            .expect("vec is infallible");
        let text = format!("{}\nzz", hex::encode(bytes));

        let err = parse_text(&text).unwrap_err();
        assert!(
            matches!(err, Error::CheckpointFormat { line: 1, .. }),
            "got {err:?}"
        );
    }
}
