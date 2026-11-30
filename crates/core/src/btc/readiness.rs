//! When the node may start a Rootstock sync, and which Bitcoin block it trusts.
//!
//! A caller reads RSKBLOCK tags backwards from the trusted block to find a
//! Rootstock checkpoint. A reorg below that block orphans the tags, so the Core
//! answers one question: is its Bitcoin view final enough, and from which block
//! may the scan start?
//!
//! The Core stores a finality mark as a block identity. The automatic call
//! tests the three conditions and advances the mark when they pass. The trusted
//! call skips the conditions: it is the caller's assertion. This module holds
//! the result types and the pure condition helpers. The single write
//! transaction lives in [`crate::btc`].

use alloy_primitives::U256;
use bitcoin::block::BlockHash;
use bitcoin::pow::Work;

/// A Bitcoin block the Core treats as final: the height, the hash and the
/// stored header's own time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrustedBlock {
    pub height: u64,
    pub hash: BlockHash,
    pub time: u64,
}

/// What the automatic readiness call decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Readiness {
    /// The mark is final. The caller may scan from it.
    Ready(TrustedBlock),
    /// An automatic condition failed, or the network has no estimate.
    NotReady(Reason),
}

/// Why the automatic call did not advance the mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// The best tip's own time is outside the freshness window of the caller's
    /// clock.
    StaleTip,
    /// The work from the mark to the tip is below the expected work.
    WorkShort { received: Work, expected: U256 },
    /// The network or the configuration has no automatic estimate.
    PartitionUnchecked,
}

/// The target at the confirmation depth, saturated at the first stored height.
///
/// `tip - depth` cannot underflow: a shallower chain names the first stored
/// block.
pub(crate) fn depth_target(tip: u64, depth: u64, first: u64) -> u64 {
    tip.saturating_sub(depth).max(first)
}

/// The zero-estimate target height, before the stored-row lookup: the
/// clock-anchored block minus the depth, saturated at the first stored height.
pub(crate) fn zero_target_height(anchor: u64, depth: u64, first: u64) -> u64 {
    anchor.saturating_sub(depth).max(first)
}

/// Whether `target` is above `mark`, so the call may advance.
pub(crate) fn is_above_mark(target: u64, mark: u64) -> bool {
    target > mark
}

/// Whether the tip's own time is within `freshness` seconds of the caller's
/// clock, in either direction.
pub(crate) fn is_recent(tip_time: u64, now: u64, freshness: u64) -> bool {
    tip_time.abs_diff(now) <= freshness
}

/// The clock the automatic call's estimate runs on: the greatest of the
/// caller's clock, the stored high-water mark and the chain time at the tip.
pub(crate) fn effective_clock(now: u64, high_water: Option<u64>, chain_time: u64) -> u64 {
    now.max(high_water.unwrap_or(0)).max(chain_time)
}

/// The highest best-chain height at or before `clock`, with a stored header.
///
/// `from` is the tip and `first` the first stored height. `time_at` returns the
/// stored header's time, or `None` where no row is stored (a sparse checkpoint
/// table below the floor).
pub(crate) fn clock_anchored_block<E>(
    from: u64,
    first: u64,
    clock: u64,
    mut time_at: impl FnMut(u64) -> Result<Option<u64>, E>,
) -> Result<Option<u64>, E> {
    let mut height = from.max(first);
    loop {
        if let Some(time) = time_at(height)?
            && time <= clock
        {
            return Ok(Some(height));
        }
        if height == first {
            return Ok(None);
        }
        height -= 1;
    }
}

/// The highest stored best-chain height at or below `from`.
///
/// `from` is the depth target and `first` the first stored height. `stored`
/// reports whether a row exists at a height.
pub(crate) fn highest_stored_at_or_below<E>(
    from: u64,
    first: u64,
    mut stored: impl FnMut(u64) -> Result<bool, E>,
) -> Result<Option<u64>, E> {
    let mut height = from.max(first);
    loop {
        if stored(height)? {
            return Ok(Some(height));
        }
        if height == first {
            return Ok(None);
        }
        height -= 1;
    }
}

/// Kani proofs for the readiness arithmetic. They run under `cargo kani`, never
/// under `cargo test`.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// The depth subtraction saturates: the target is never below the first
    /// stored block.
    #[kani::proof]
    fn the_depth_target_never_underflows() {
        let tip: u64 = kani::any();
        let depth: u64 = kani::any();
        let first: u64 = kani::any();
        kani::assume(first <= tip);
        let target = depth_target(tip, depth, first);
        assert!(target >= first);
        assert!(target <= tip);
    }

    /// A depth of zero names the tip.
    #[kani::proof]
    fn a_zero_depth_names_the_tip() {
        let tip: u64 = kani::any();
        let first: u64 = kani::any();
        kani::assume(first <= tip);
        assert_eq!(depth_target(tip, 0, first), tip);
    }

    /// The zero-estimate target saturates the same way and never names a height
    /// above the clock-anchored block unless the first stored block is above it.
    #[kani::proof]
    fn the_zero_estimate_target_is_the_anchor_minus_the_depth() {
        let anchor: u64 = kani::any();
        let depth: u64 = kani::any();
        let first: u64 = kani::any();
        kani::assume(first <= anchor);
        let target = zero_target_height(anchor, depth, first);
        assert!(target >= first);
        assert!(target <= anchor);
    }

    /// The mark comparison is strict: a target at the mark does not advance.
    #[kani::proof]
    fn the_mark_comparison_is_strict() {
        let target: u64 = kani::any();
        let mark: u64 = kani::any();
        assert_eq!(is_above_mark(target, mark), target > mark);
    }

    /// The clock-anchored block is the highest stored best-chain block at or
    /// before the clock, and `None` means every row is after it.
    #[kani::proof]
    fn the_clock_anchored_block_is_the_highest_row_at_or_before_the_clock() {
        let t0: u64 = kani::any();
        let t1: u64 = kani::any();
        let t2: u64 = kani::any();
        let clock: u64 = kani::any();
        let times = [t0, t1, t2];
        let anchored = clock_anchored_block(2, 0, clock, |height| {
            Ok::<_, ()>(Some(times[height as usize]))
        })
        .expect("infallible");
        match anchored {
            Some(height) => {
                assert!(times[height as usize] <= clock);
                // No higher row qualifies.
                assert!(!(height < 1 && times[1] <= clock));
                assert!(!(height < 2 && times[2] <= clock));
            }
            None => {
                assert!(times[0] > clock);
                assert!(times[1] > clock);
                assert!(times[2] > clock);
            }
        }
    }

    /// The stored-height lookup names the highest stored row at or below
    /// `from`, and `None` means no row in the range is stored.
    #[kani::proof]
    fn the_stored_height_lookup_is_the_highest_stored_row() {
        let s0: bool = kani::any();
        let s1: bool = kani::any();
        let s2: bool = kani::any();
        let s3: bool = kani::any();
        let stored = [s0, s1, s2, s3];
        let found = highest_stored_at_or_below(3, 0, |height| Ok::<_, ()>(stored[height as usize]))
            .expect("infallible");
        match found {
            Some(height) => {
                assert!(stored[height as usize]);
                // No higher row is stored.
                assert!(!(height < 1 && stored[1]));
                assert!(!(height < 2 && stored[2]));
                assert!(!(height < 3 && stored[3]));
            }
            None => {
                assert!(!stored[0]);
                assert!(!stored[1]);
                assert!(!stored[2]);
                assert!(!stored[3]);
            }
        }
    }

    /// The recency window is absolute: the same answer in either direction.
    #[kani::proof]
    fn the_recency_window_is_symmetric() {
        let a: u64 = kani::any();
        let b: u64 = kani::any();
        let window: u64 = kani::any();
        assert_eq!(is_recent(a, b, window), is_recent(b, a, window));
    }

    /// The effective clock is at least each of its inputs.
    #[kani::proof]
    fn the_effective_clock_is_the_greatest() {
        let now: u64 = kani::any();
        let chain: u64 = kani::any();
        let has_high_water: bool = kani::any();
        let high_water_value: u64 = kani::any();
        let high_water = if has_high_water {
            Some(high_water_value)
        } else {
            None
        };
        let effective = effective_clock(now, high_water, chain);
        assert!(effective >= now);
        assert!(effective >= chain);
        if has_high_water {
            assert!(effective >= high_water_value);
        }
    }

    /// A zero estimate is never short: the comparison passes for every
    /// received value, so the depth alone decides.
    #[kani::proof]
    fn a_zero_estimate_is_always_met() {
        let received: Work = Work::from_be_bytes(kani::any());
        let expected = U256::ZERO;
        assert!(U256::from_be_bytes(received.to_be_bytes()) >= expected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recency_window_is_absolute() {
        assert!(is_recent(100, 100, 0));
        assert!(is_recent(100, 3_700, 3_600));
        assert!(is_recent(3_700, 100, 3_600));
        assert!(!is_recent(100, 3_701, 3_600));
        assert!(!is_recent(3_701, 100, 3_600));
    }

    #[test]
    fn the_effective_clock_takes_the_greatest() {
        assert_eq!(effective_clock(5, None, 0), 5);
        assert_eq!(effective_clock(5, Some(9), 0), 9);
        assert_eq!(effective_clock(5, Some(9), 12), 12);
    }

    #[test]
    fn the_clock_anchored_block_skips_sparse_rows() {
        // Rows exist at 0, 100 and 200 only, and the clock is 150.
        let times = |height: u64| -> Result<Option<u64>, ()> {
            match height {
                0 => Ok(Some(10)),
                100 => Ok(Some(110)),
                200 => Ok(Some(210)),
                _ => Ok(None),
            }
        };
        assert_eq!(
            clock_anchored_block(200, 0, 150, times).expect("infallible"),
            Some(100)
        );
        assert_eq!(
            clock_anchored_block(200, 0, 210, times).expect("infallible"),
            Some(200)
        );
        assert_eq!(
            clock_anchored_block(200, 0, 5, times).expect("infallible"),
            None
        );
    }

    #[test]
    fn the_depth_target_saturates() {
        assert_eq!(depth_target(101, 100, 0), 1);
        assert_eq!(depth_target(100, 100, 0), 0);
        assert_eq!(depth_target(99, 100, 0), 0);
        assert_eq!(depth_target(50, 100, 48), 48);
    }

    #[test]
    fn the_zero_estimate_target_saturates() {
        assert_eq!(zero_target_height(210, 100, 0), 110);
        assert_eq!(zero_target_height(110, 100, 0), 10);
        assert_eq!(zero_target_height(50, 100, 48), 48);
    }

    #[test]
    fn the_stored_height_lookup_skips_gaps() {
        let stored = |height: u64| Ok::<_, ()>(matches!(height, 0 | 100 | 200));
        assert_eq!(
            highest_stored_at_or_below(250, 0, stored).expect("infallible"),
            Some(200)
        );
        assert_eq!(
            highest_stored_at_or_below(150, 0, stored).expect("infallible"),
            Some(100)
        );
        assert_eq!(
            highest_stored_at_or_below(99, 0, stored).expect("infallible"),
            Some(0)
        );
    }
}
