//! Bitcoin header consensus rules for the SPV canonical chain.
//!
//! These are the checks a header-only client can and should make: Electrum's
//! `Blockchain.verify_header` / `get_target` plus the Bitcoin Core contextual
//! rules that make sense without full blocks.
//!
//! Checked (in [`crate::btc`], which supplies the surrounding headers):
//!
//! - **Proof of work** — the block hash meets the target encoded in `bits`
//!   (`Header::validate_pow`).
//! - **Target range** — `bits` decodes without a negative, zero or overflowing
//!   target, and the target is at or below the network proof-of-work limit.
//! - **Expected difficulty** — `bits` is exactly the target the retarget
//!   schedule calls for at this height (Core's `GetNextWorkRequired`, Electrum's
//!   `get_target`). Inside a period that is the parent's bits; at a period
//!   boundary the target is recomputed. Testnet's minimum-difficulty rule is
//!   included; regtest never retargets. The retarget clamps to the network's
//!   proof-of-work limit.
//! - **Median-time-past** — the timestamp is strictly greater than the median
//!   of the previous [`MEDIAN_TIME_PAST`] blocks (Core's
//!   `ContextualCheckBlockHeader`).
//! - **Future time** — the timestamp is at most [`MAX_FUTURE_BLOCK_TIME`]
//!   seconds after the caller's clock.
//!
//! Deliberately **not** checked:
//!
//! - **Transaction / merkle validity** — not visible in a header; out of scope.
//! - **Version rules** (BIP34/65/66/9) — height-activated and of no SPV value.

use alloy_primitives::U512;
use bitcoin::block::Header as BitcoinHeader;
use bitcoin::consensus::Params;
use bitcoin::pow::{CompactTarget, Target};

use crate::store::DIFFICULTY_PERIOD;

/// Number of prior blocks whose timestamps form the median-time-past.
pub(crate) const MEDIAN_TIME_PAST: usize = 11;

/// Whether `bits` decodes to a valid target at or below the network limit.
///
/// This mirrors Bitcoin Core's `DeriveTarget`: reject a negative mantissa, a
/// zero target, an overflowing exponent and a target above
/// [`Params::max_attainable_target`](bitcoin::consensus::Params::max_attainable_target).
pub(crate) fn target_in_range(bits: CompactTarget, params: &Params) -> bool {
    let raw = bits.to_consensus();
    let size = raw >> 24;
    let mantissa = raw & 0x007f_ffff;
    if raw & 0x0080_0000 != 0 || mantissa == 0 {
        return false;
    }
    if size > 34 || (mantissa > 0xff && size > 33) || (mantissa > 0xffff && size > 32) {
        return false;
    }
    let target = Target::from_compact(bits);
    // A nonzero mantissa can truncate to zero, for example `0x01000001`.
    if target == Target::ZERO {
        return false;
    }
    target <= params.max_attainable_target
}

/// The maximum time a header may lead the caller's clock, in seconds.
///
/// Bitcoin Core uses two hours. The header time is not checked against a
/// network-adjusted clock; the caller supplies `now` on every connect.
pub(crate) const MAX_FUTURE_BLOCK_TIME: u64 = 2 * 60 * 60;

/// The bits a period-boundary retarget produces.
///
/// Bitcoin Core multiplies the parent target by the clamped timespan in 256
/// bits, and also shifts the parent target twice for the clamp bound. A test
/// that relaxes the proof-of-work limit overflows both, so this runs in 512
/// bits. Every real network stays below 2^256, so the result matches Core
/// there.
fn retarget_bits(last: CompactTarget, timespan: u64, params: &Params) -> CompactTarget {
    let scaled = retarget_scaled(last, timespan, params);
    capped_target(scaled, params)
}

/// The parent target times the clamped timespan: the 512-bit numerator.
///
/// A target is below 2^256 and the clamp keeps the timespan below
/// `4 * pow_target_timespan`, so the product stays below 2^279 and cannot
/// overflow 512 bits.
fn retarget_scale(last: CompactTarget, timespan: u64, params: &Params) -> U512 {
    let min_timespan = params.pow_target_timespan >> 2;
    let max_timespan = params.pow_target_timespan << 2;
    let actual = timespan.clamp(min_timespan, max_timespan);
    let prev = Target::from(last);
    U512::from_be_slice(&prev.to_be_bytes()) * U512::from(actual)
}

/// The 512-bit scaled target, after the division by the target timespan.
fn retarget_scaled(last: CompactTarget, timespan: u64, params: &Params) -> U512 {
    retarget_scale(last, timespan, params) / U512::from(params.pow_target_timespan)
}

/// Cap a 512-bit scaled target at the network limit and encode it compactly.
///
/// The cap runs before the encode, so every decoded target is at or below
/// `params.max_attainable_target` whatever the division produced.
fn capped_target(scaled: U512, params: &Params) -> CompactTarget {
    let cap = U512::from_be_slice(&params.max_attainable_target.to_be_bytes());
    // Compare big-endian bytes rather than call `U512::min`: ruint's `Ord`
    // subtracts on x86_64 through `_subborrow_u64`, an LLVM intrinsic Kani
    // cannot model (issue #4770).
    let scaled = scaled.to_be_bytes::<64>();
    let cap = cap.to_be_bytes::<64>();
    let bytes = if scaled > cap { cap } else { scaled };
    let mut low = [0u8; 32];
    low.copy_from_slice(&bytes[32..]);
    Target::from_be_bytes(low).to_compact_lossy()
}

/// The `bits` the header at `height` must carry.
///
/// Inside a period the parent's bits are expected, except on a network that
/// permits minimum-difficulty blocks: there a header more than twice the target
/// spacing after its parent must carry the proof-of-work limit, and any other
/// header expects the bits of the last non-minimum-difficulty block in the
/// period (see `last_normal_bits` in `crate::btc`). At a period boundary the
/// retarget runs from the parent's bits; regtest keeps the parent's.
///
/// Returns `None` at a boundary without a period-start header. The connect path
/// treats that as an internal error: a trusted checkpoint at a period
/// boundary makes it
/// unreachable.
pub(crate) fn expected_bits(
    height: u64,
    header_time: u32,
    parent: &BitcoinHeader,
    period_start: Option<&BitcoinHeader>,
    last_normal_bits: CompactTarget,
    params: &Params,
) -> Option<CompactTarget> {
    if !height.is_multiple_of(DIFFICULTY_PERIOD) {
        if params.allow_min_difficulty_blocks {
            let gap =
                u64::from(header_time) > u64::from(parent.time) + params.pow_target_spacing * 2;
            return Some(if gap {
                params.max_attainable_target.to_compact_lossy()
            } else {
                last_normal_bits
            });
        }
        return Some(parent.bits);
    }

    if params.no_pow_retargeting {
        return Some(parent.bits);
    }
    let first = period_start?;
    let timespan = u64::from(parent.time).saturating_sub(u64::from(first.time));
    Some(retarget_bits(parent.bits, timespan, params))
}

/// The median-time-past of exactly [`MEDIAN_TIME_PAST`] timestamps: the sixth
/// smallest (Core's `GetMedianTimePast` uses `nMedian = 11 / 2`). No
/// allocation — the hot path calls this once per connected header.
pub(crate) fn median_time_past(mut times: [u32; MEDIAN_TIME_PAST]) -> u32 {
    times.sort_unstable();
    times[MEDIAN_TIME_PAST / 2]
}

/// Kani proofs for the target rules. They run under `cargo kani`, never under
/// `cargo test`.
///
/// There is no proof of [`median_time_past`]: it sorts eleven elements, and
/// `sort_unstable` needs a very deep unwind in CBMC. `hdr_07` pins the rule at
/// its boundaries instead.
#[cfg(kani)]
mod proofs {
    use super::*;
    use bitcoin::Network;
    use bitcoin::block::Version;
    use bitcoin::hashes::Hash as _;

    /// A header with the fields that the rule reads set by the caller.
    fn header(bits: u32, time: u32, nonce: u32) -> BitcoinHeader {
        BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: bitcoin::block::BlockHash::all_zeros(),
            merkle_root: bitcoin::TxMerkleNode::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(bits),
            nonce,
        }
    }

    /// HDR-02: the range check never panics on any 32-bit compact target.
    #[kani::proof]
    fn target_in_range_is_total() {
        let raw: u32 = kani::any();
        let _ = target_in_range(
            CompactTarget::from_consensus(raw),
            &Params::new(Network::Bitcoin),
        );
    }

    /// HDR-02: a negative mantissa is always out of range, whatever the
    /// exponent.
    #[kani::proof]
    fn target_range_rejects_a_negative_mantissa() {
        let exponent: u8 = kani::any();
        let mantissa: u32 = kani::any();
        // Keep the sign bit of the mantissa, so the decoder must reject it.
        let raw = u32::from(exponent) << 24 | (mantissa | 0x0080_0000) & 0x00ff_ffff;
        assert!(!target_in_range(
            CompactTarget::from_consensus(raw),
            &Params::new(Network::Bitcoin),
        ));
    }

    /// HDR-04: on mainnet, inside a period, the child must carry the parent's
    /// bits, for every height that is not a period boundary.
    #[kani::proof]
    fn a_mainnet_header_inside_a_period_keeps_the_parent_bits() {
        let height: u64 = kani::any();
        kani::assume(!height.is_multiple_of(DIFFICULTY_PERIOD));
        let parent = header(kani::any(), kani::any(), kani::any());
        let params = Params::new(Network::Bitcoin);
        assert!(!params.allow_min_difficulty_blocks);
        assert_eq!(
            expected_bits(height, kani::any(), &parent, None, parent.bits, &params),
            Some(parent.bits)
        );
    }

    /// HDR-06: a network that does not retarget keeps the parent's bits at a
    /// period boundary.
    #[kani::proof]
    fn a_network_without_retargeting_keeps_the_parent_bits_at_a_boundary() {
        let height: u64 = kani::any();
        kani::assume(height.is_multiple_of(DIFFICULTY_PERIOD));
        let parent = header(kani::any(), kani::any(), kani::any());
        let params = Params::new(Network::Regtest);
        assert!(params.no_pow_retargeting);
        assert_eq!(
            expected_bits(height, kani::any(), &parent, None, parent.bits, &params),
            Some(parent.bits)
        );
    }

    /// HDR-06: the cap holds for every 512-bit scaled target, so no division
    /// result can escape the network limit.
    ///
    /// This proof is deliberately about the cap alone. CBMC cannot unwind the
    /// generic 512-bit division in a useful time; the next two proofs cover the
    /// division and the composition separately.
    #[kani::proof]
    fn a_boundary_retarget_stays_inside_the_limit() {
        let scaled = U512::from_be_bytes(kani::any::<[u8; 64]>());
        let params = Params::new(Network::Bitcoin);
        assert!(Target::from(capped_target(scaled, &params)) <= params.max_attainable_target);
    }

    /// HDR-06: the numerator fits in 512 bits and the divisor is nonzero, so
    /// the division cannot panic. A target is below 2^256, and the clamp keeps
    /// the timespan below `4 * pow_target_timespan`.
    #[kani::proof]
    fn the_retarget_scale_fits_512_bits() {
        let bits: u32 = kani::any();
        let timespan: u64 = kani::any();
        let params = Params::new(Network::Bitcoin);
        // The multiplication must not overflow in debug builds.
        let _ = retarget_scale(CompactTarget::from_consensus(bits), timespan, &params);
        assert!(params.pow_target_timespan != 0);
    }

    /// HDR-04: at a period boundary, `expected_bits` returns the capped
    /// retarget. The relaxed quarter-timespan case runs end to end, through
    /// the real 512-bit division.
    ///
    /// The universal boundary claim rests on the two proofs above: the cap
    /// holds for every 512-bit value, and the scaled computation cannot panic.
    /// This harness pins the wiring between them on a concrete case that the
    /// 256-bit library answers differently.
    #[kani::proof]
    fn a_relaxed_boundary_expected_bits_is_four_times_harder() {
        let mut params = Params::new(Network::Bitcoin);
        params.max_attainable_target =
            Target::from_compact(CompactTarget::from_consensus(0x207f_ffff));
        // The parent is exactly one clamped quarter of the target timespan
        // after the period start, so the retarget makes the target four times
        // harder.
        let parent = header(0x207f_ffff, (params.pow_target_timespan / 4) as u32, 1);
        let period_start = header(0x1d00_ffff, 0, 0);
        let bits = expected_bits(
            DIFFICULTY_PERIOD,
            parent.time + 1,
            &parent,
            Some(&period_start),
            parent.bits,
            &params,
        )
        .expect("a boundary with a period start produces bits");
        assert_eq!(bits, CompactTarget::from_consensus(0x201f_ffff));
        assert!(Target::from(bits) <= params.max_attainable_target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Network;
    use bitcoin::block::Version;
    use bitcoin::hashes::Hash;

    fn header_with(time: u32, bits: u32) -> BitcoinHeader {
        BitcoinHeader {
            version: Version::ONE,
            prev_blockhash: bitcoin::block::BlockHash::all_zeros(),
            merkle_root: Hash::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(bits),
            nonce: 0,
        }
    }

    /// Mainnet and signet: inside a period the parent's bits are expected.
    #[test]
    fn off_boundary_bits_follow_the_parent() {
        let params = Params::new(Network::Bitcoin);
        let parent = header_with(1_600_000_000, 0x1d00_f3b3);
        assert_eq!(
            expected_bits(5, parent.time + 1, &parent, None, parent.bits, &params),
            Some(CompactTarget::from_consensus(0x1d00_f3b3)),
        );
    }

    #[test]
    fn boundary_bits_are_recomputed_from_the_previous_period() {
        let params = Params::new(Network::Bitcoin);
        let first = header_with(1_600_000_000, 0x1d00_ffff);
        // A full target timespan later, so the retarget is a no-op — but the
        // point is which headers feed the calculation.
        let parent = header_with(1_600_000_000 + 1_209_600, 0x1d00_ffff);
        let expected = CompactTarget::from_header_difficulty_adjustment(first, parent, &params);
        assert_eq!(
            expected_bits(
                DIFFICULTY_PERIOD,
                parent.time + 1,
                &parent,
                Some(&first),
                parent.bits,
                &params,
            ),
            Some(expected),
        );
        assert_eq!(
            expected_bits(
                DIFFICULTY_PERIOD,
                parent.time + 1,
                &parent,
                None,
                parent.bits,
                &params
            ),
            None,
        );
    }

    /// Testnet: a header more than twice the target spacing after its parent
    /// must carry the proof-of-work limit, whatever the last normal block had.
    #[test]
    fn a_minimum_difficulty_gap_requires_the_pow_limit() {
        let params = Params::new(Network::Testnet);
        let parent = header_with(1_600_000_000, 0x1d00_ffff);
        let expected = params.max_attainable_target.to_compact_lossy();
        assert_eq!(
            expected_bits(
                5,
                parent.time + 2 * 600 + 1,
                &parent,
                None,
                CompactTarget::from_consensus(0x1d00_ffff),
                &params,
            ),
            Some(expected),
        );
    }

    /// Testnet: without a gap, a normal block after a minimum-difficulty block
    /// carries the last normal bits, not the parent's minimum-difficulty bits.
    #[test]
    fn a_minimum_difficulty_parent_uses_the_last_normal_bits() {
        let params = Params::new(Network::Testnet);
        let parent = header_with(1_600_000_000, 0x1d00_ffff);
        let last_normal = CompactTarget::from_consensus(0x1c00_ffff);
        assert_eq!(
            expected_bits(5, parent.time + 1, &parent, None, last_normal, &params),
            Some(last_normal),
        );
    }

    /// Regtest never retargets, so a boundary keeps the parent's bits.
    #[test]
    fn regtest_keeps_the_parent_bits() {
        let params = Params::new(Network::Regtest);
        let first = header_with(1_600_000_000, 0x207f_ffff);
        let parent = header_with(1_600_000_100, 0x207f_ffff);
        assert_eq!(
            expected_bits(
                DIFFICULTY_PERIOD,
                parent.time + 1,
                &parent,
                Some(&first),
                parent.bits,
                &params,
            ),
            Some(parent.bits),
        );
    }

    #[test]
    fn the_mainnet_pow_limit_rejects_easier_targets() {
        let mainnet = Params::new(Network::Bitcoin);
        // Difficulty 1 is exactly the mainnet limit.
        assert!(target_in_range(
            CompactTarget::from_consensus(0x1d00_ffff),
            &mainnet
        ));
        // The next representable step up is above it.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x1d01_0000),
            &mainnet
        ));
        // A target regtest accepts is refused on mainnet.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x207f_ffff),
            &mainnet
        ));
        assert!(target_in_range(
            CompactTarget::from_consensus(0x207f_ffff),
            &Params::new(Network::Regtest)
        ));
    }

    #[test]
    fn malformed_targets_are_refused() {
        let params = Params::new(Network::Regtest);
        // The sign bit is set.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x1d80_0000),
            &params
        ));
        // A zero mantissa is not a target.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x1d00_0000),
            &params
        ));
        // A nonzero mantissa that truncates to zero is not a target either.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x0100_0001),
            &params
        ));
        // An exponent past the 256-bit range overflows.
        assert!(!target_in_range(
            CompactTarget::from_consensus(0x2300_0001),
            &params
        ));
    }

    #[test]
    fn median_of_eleven_is_the_sixth_smallest() {
        assert_eq!(median_time_past([5, 1, 3, 2, 4, 9, 7, 8, 6, 0, 10]), 5);
        assert_eq!(median_time_past([10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0]), 5);
    }

    /// The 512-bit retarget matches the library on real targets, where the
    /// product cannot overflow.
    #[test]
    fn the_retarget_matches_the_library_on_real_targets() {
        let params = Params::new(Network::Bitcoin);
        for bits in [0x1d00_f3b3u32, 0x1b04_04cb, 0x1d00_ffff] {
            let last = CompactTarget::from_consensus(bits);
            for timespan in [0u64, 302_400, 604_800, 1_209_600, 4_838_400, u64::MAX] {
                assert_eq!(
                    retarget_bits(last, timespan, &params),
                    CompactTarget::from_next_work_required(last, timespan, &params),
                    "bits {bits:#x}, timespan {timespan}"
                );
            }
        }
    }

    /// A relaxed limit does not overflow: the product exceeds 256 bits there,
    /// so the 256-bit library result would wrap to an arbitrary target.
    #[test]
    fn a_relaxed_limit_retargets_without_wrapping() {
        let mut params = Params::new(Network::Bitcoin);
        params.max_attainable_target =
            Target::from_compact(CompactTarget::from_consensus(0x207f_ffff));
        let last = CompactTarget::from_consensus(0x207f_ffff);
        let pow = params.pow_target_timespan;

        // One quarter of the target timespan makes the target four times
        // harder: 0x207f_ffff becomes 0x201f_ffff exactly.
        assert_eq!(
            retarget_bits(last, pow / 4, &params),
            CompactTarget::from_consensus(0x201f_ffff)
        );
        // The library wraps on the same input, so the fixed helper differs from
        // it here. This pins the bug, not the fix.
        assert_ne!(
            CompactTarget::from_next_work_required(last, pow / 4, &params),
            CompactTarget::from_consensus(0x201f_ffff)
        );

        // One and four times the timespan keep the target: four times is
        // capped at the network limit.
        assert_eq!(retarget_bits(last, pow, &params), last);
        assert_eq!(retarget_bits(last, pow * 4, &params), last);
    }
}
