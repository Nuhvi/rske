//! The fitted-hashrate bar and the arithmetic of the Bitcoin finality rule.
//!
//! This module estimates the work the Bitcoin network was expected to do over a
//! time window. [`crate::btc`] applies the result: the final block is a
//! stored block identity, the confirmation depth is the minimum every advance
//! obeys, and the bar is the evidence a mainnet submission needs.
//!
//! ## The model
//!
//! The bar starts as the cumulative work the network did over
//! `[anchor_time, now]`, in hashes, from the hashrate power law fitted directly
//! to the 2014-2024 difficulty periods:
//!
//! ```text
//! hashrate(days) = 10^(-30.185 + 8.859 * log10(days))            EH/s
//! work(t0, now)  = hashrate(t0) * a0 / (p + 1) * ((1 + T/a0)^(p + 1) - 1)
//! ```
//!
//! `p = 8.859`. `a0` is the chain's age at the anchor, in seconds, from the
//! network genesis time. `T` is the window, in seconds.
//!
//! The law is divided by 4.05 for the **bottom** variant, the base level. A
//! second law, the **median** law, gives the centre of the fit.
//!
//! The fit covers the 2014-2024 difficulty periods. Before 2014 it is a
//! backward extrapolation: it sits above the realised hashrate at some moments
//! and below it at others, so it is not a useful bound there. A **clocked**
//! mainnet Core therefore refuses a final block before 2014 at open; the node
//! needs a checkpoint from 2014 or later. The invariant holds for every later
//! state because the final block only moves forward. A clockless core never
//! runs the bar and advances only on explicit trust, so it is exempt.
//!
//! ## The margin
//!
//! The bottom law is a trend, not a level. A network can sit far above it in a
//! boom, or below it in a bust. The margin corrects the level from the anchor:
//! the stored anchor header gives the work of one block, and therefore the
//! network's hashrate at that block. The distance from that hashrate to the
//! median law is the correction, and a weight decays it as the anchor ages:
//!
//! ```text
//! d(anchor) = (work(anchor) / 600) / median_hashrate(anchor)
//! w(T)      = exp(-(T / 2.6 years)^2)
//! bar(T)    = d(anchor)^w(T) * work(t0, now)
//! ```
//!
//! The study states the bar in target blocks as `d^w * r * law_bar`, with
//! `r = H_bottom / H_actual` at the anchor. The received work here is in
//! hashes, and the two forms agree: `r` and the anchor's block work cancel, so
//! the bar in work is the estimate times the decayed distance.
//!
//! A distance of one leaves the bar alone. A boom raises it and a bust lowers
//! it. The study reports no 5% false positive for anchor ages from two weeks to
//! five years and keeps the cumulative liveness test under the honest limit;
//! the weakest sampled 2016+ gate keeps out 8.94% of the network, on the
//! margin, and 7.94% on the base bar.
//!
//! ## Edges
//!
//! An anchor at or before the network genesis fails closed at [`U256::MAX`]:
//! the hashrate model is undefined at the chain's birth. The genesis guard runs
//! before the zero-window rule and before the margin, so a genesis anchor never
//! passes. A pre-2014 anchor never reaches a clocked production core: the open
//! refuses it. A clock at the anchor's time gives zero work; the finality
//! advance then lets the confirmation depth decide. A clock **before** the
//! anchor's time fails closed:
//! a clockless submission may carry a far-future timestamp, and the final block
//! can land on that block, so treating the negative window as zero would let
//! the next advance skip the work evidence. A very large window saturates at
//! [`U256::MAX`], which fails closed.
//!
//! The bar is mainnet-only. Test networks permit minimum-difficulty blocks, so
//! elapsed time is not a reliable measure of the work done; the caller gets a
//! bar of zero there and the depth decides.

use alloy_primitives::U256;
use bitcoin::pow::Work;

#[cfg(test)]
use crate::store::DIFFICULTY_PERIOD;

/// Bitcoin's coinbase maturity: a coinbase output is spendable this many blocks
/// after the block that creates it.
///
/// The finality advance uses the same window as its default confirmation depth:
/// a reorg below the target would also reorg a spendable coinbase.
pub const COINBASE_MATURITY: u64 = 100;

/// Bitcoin's target block interval, in seconds.
const TARGET_BLOCK_SECONDS: u64 = 600;

/// A Julian year, in seconds.
pub(crate) const SECONDS_PER_YEAR: f64 = 31_557_600.0;

/// The decay constant of the margin weight, in years.
///
/// The study fits it to the measured mean reversion of `log(actual/median)`:
/// the slope against its own past is 1.01 at a quarter year, 0.89 at one year,
/// 0.59 at two, and 0.24 at three.
const MARGIN_TAU_YEARS: f64 = 2.6;

/// The hashrate power law, fitted by ordinary least squares in log-log space
/// over the 2014-2024 difficulty periods: `H(d) = 10^(A + N log10 d)` EH/s,
/// with `d` days since genesis.
///
/// This is the **median** law, the centre of the fit. The bottom law is the same
/// line divided by [`HASH_BOTTOM_DIV`].
const HASH_A: f64 = -30.185;
const HASH_N: f64 = 8.859;

/// The bottom law is the median law divided by this factor. It sits about 16%
/// below the lowest realised hashrate in the 2014-2024 window (the first 2014
/// period).
const HASH_BOTTOM_DIV: f64 = 4.05;

/// The power-law exponent of hashrate in chain age. The estimated hashrate is
/// `H(t) = C · age(t)^p`, so its cumulative integral is closed-form.
const HASH_P: f64 = HASH_N;

/// One exahash per second, in hashes per second.
const HASHES_PER_EH: f64 = 1e18;

/// The first moment covered by the fitted law: 2014-01-01 00:00:00 UTC.
///
/// The fit is a backward extrapolation before this point. A clocked mainnet
/// Core open refuses a final block before it, so such a node must ship a
/// checkpoint from 2014 or later. A clockless core is exempt.
pub(crate) const HASHRATE_FIT_START: u64 = 1_388_534_400;

/// Whether `height` is a Bitcoin period boundary: it starts a difficulty
/// period.
///
/// "Checkpoint" here always means this boundary — never an RSK checkpoint (a
/// trusted RSK block) and never a CPV sample.
///
/// Whether it is *finalized* is a separate question — see
/// [`crate::Core::finalized_checkpoints`], which intersects this with the final block.
#[cfg(test)]
fn is_checkpoint(height: u64) -> bool {
    height.is_multiple_of(DIFFICULTY_PERIOD)
}

/// The bar: the work a mainnet chain must carry since the anchor, in hashes.
///
/// `scale` is a test-only factor on the whole product. Production passes
/// exactly `1.0`. A test moves the bar to arrange a boundary without replacing
/// the law, the anchor or the decay.
///
/// The genesis guard and the zero-window rule run before the product, so no
/// scale can turn a fail-closed result into a pass.
///
/// A clocked mainnet Core open refuses a final block before
/// [`HASHRATE_FIT_START`], so this function never sees a pre-2014 anchor there.
/// A clockless core never calls the bar.
pub(crate) fn bar(
    anchor_time: u64,
    anchor_work: Work,
    genesis_time: u64,
    now: u64,
    scale: f64,
) -> U256 {
    if anchor_time <= genesis_time {
        return U256::MAX;
    }
    f64_to_u256(bar_f(anchor_time, anchor_work, genesis_time, now, scale))
}

fn bar_f(anchor_time: u64, anchor_work: Work, genesis_time: u64, now: u64, scale: f64) -> f64 {
    if now < anchor_time {
        // A clock before the anchor cannot estimate the window. A clockless
        // submission may carry a far-future timestamp, and the final block can
        // land on that block; a zero bar there would let the next advance skip
        // the work evidence. Fail closed instead.
        return f64::INFINITY;
    }
    if now == anchor_time {
        return 0.0;
    }
    estimated_work_f(anchor_time, genesis_time, now)
        * margin_factor(anchor_work, anchor_time, genesis_time, now)
        * scale
}

/// Whether the received work meets the bar. The comparison is inclusive: a
/// chain at the bar passes.
pub(crate) fn work_meets(received: Work, expected: U256) -> bool {
    // Big-endian bytes compare in numeric order. Using `U256`'s `Ord` instead
    // would reach ruint's x86_64 `_subborrow_u64` intrinsic under Kani (issue #4770).
    received.to_be_bytes() >= expected.to_be_bytes()
}

/// Cumulative work the bottom hashrate law says the network did over
/// `[anchor_time, now]`, in hashes.
///
/// The power law gives a hashrate `H(t) = C · age(t)^p`; integrating that from
/// `t0` to `now` is closed-form:
///
/// ```text
/// W_est = H(t0) · a0 · YEAR / (p + 1) · ( (1 + T_y / a0)^(p + 1) − 1 )
/// ```
///
/// with `a0` the anchor's age in years and `T_y` the elapsed years.
fn estimated_work_f(anchor_time: u64, genesis_time: u64, now: u64) -> f64 {
    if now <= anchor_time {
        return 0.0;
    }
    let age_years = anchor_time.saturating_sub(genesis_time) as f64 / SECONDS_PER_YEAR;
    let h0 = bottom_hashrate(anchor_time, genesis_time);
    let elapsed_years = (now - anchor_time) as f64 / SECONDS_PER_YEAR;
    let exponent = HASH_P + 1.0;
    h0 * age_years * SECONDS_PER_YEAR / exponent
        * ((1.0 + elapsed_years / age_years).powf(exponent) - 1.0)
}

/// The estimate: the bottom-law cumulative work over `[anchor_time, now]`, in
/// hashes. The bar is this value times the margin and the caller's scale.
///
/// Test-visible: the specs compare the bar against the estimate, so a reader
/// can see that the margin is the whole difference between them.
#[cfg(test)]
pub(crate) fn estimated_work(anchor_time: u64, genesis_time: u64, now: u64) -> U256 {
    f64_to_u256(estimated_work_f(anchor_time, genesis_time, now))
}

/// The median-law hashrate at `t`, in hashes per second. The margin measures a
/// distance from this level.
pub(crate) fn median_hashrate(t: u64, genesis_time: u64) -> f64 {
    law_hashrate(t, genesis_time, HASH_A)
}

/// The bottom-law hashrate at `t`, in hashes per second. The estimate
/// integrates this level.
fn bottom_hashrate(t: u64, genesis_time: u64) -> f64 {
    law_hashrate(t, genesis_time, HASH_A) / HASH_BOTTOM_DIV
}

/// The margin: the distance from the anchor's hashrate to the median law,
/// raised to a weight that falls with the age of the anchor.
///
/// The distance is one point at the anchor, not an average. A zero window keeps
/// the whole distance; a window far beyond the decay constant leaves a factor
/// near one, so the bar reverts to the bottom law.
///
/// The caller guarantees an anchor after genesis and a block work above zero,
/// so the median law is above zero. [`bar`] owns that guard, and its failure
/// returns `U256::MAX` before this function runs.
pub(crate) fn margin_factor(
    anchor_work: Work,
    anchor_time: u64,
    genesis_time: u64,
    now: u64,
) -> f64 {
    let actual = work_to_f64(anchor_work) / TARGET_BLOCK_SECONDS as f64;
    let median = median_hashrate(anchor_time, genesis_time);
    (actual / median).powf(margin_weight(now.saturating_sub(anchor_time)))
}

/// The weight kept on the anchor distance at this age, in seconds.
fn margin_weight(age: u64) -> f64 {
    let years = age as f64 / SECONDS_PER_YEAR;
    (-(years / MARGIN_TAU_YEARS).powi(2)).exp()
}

/// A hashrate from the fitted law at `t`, in hashes per second.
///
/// `a` is the log10 amplitude of the law in EH/s. The median law passes
/// [`HASH_A`]; the bottom law divides the result by [`HASH_BOTTOM_DIV`].
fn law_hashrate(t: u64, genesis_time: u64, a: f64) -> f64 {
    let days = t.saturating_sub(genesis_time) as f64 / 86_400.0;
    if days <= 0.0 {
        return 0.0;
    }
    10f64.powf(a + HASH_N * days.log10()) * HASHES_PER_EH
}

/// A [`Work`] as an `f64`. Each step rounds, so the result is exact to about
/// one part in ten thousand million million, far below any other error.
fn work_to_f64(work: Work) -> f64 {
    let mut value = 0.0f64;
    for byte in work.to_be_bytes() {
        value = value * 256.0 + f64::from(byte);
    }
    value
}

/// A positive `f64` as a [`U256`]. Saturates at the `u128` range, far above any
/// plausible estimate; non-finite values fail closed at the maximum.
fn f64_to_u256(value: f64) -> U256 {
    if !value.is_finite() || value >= u128::MAX as f64 {
        return U256::MAX;
    }
    if value <= 0.0 {
        return U256::ZERO;
    }
    U256::from(value as u128)
}

/// The target at the confirmation depth, saturated at the first stored height.
///
/// `tip - depth` cannot underflow: a shallower chain names the first stored
/// block.
pub(crate) fn depth_target(tip: u64, depth: u64, first: u64) -> u64 {
    tip.saturating_sub(depth).max(first)
}

/// Whether `target` is above the stored block, so an advance may move it.
pub(crate) fn is_above_final_block(target: u64, final_height: u64) -> bool {
    target > final_height
}

/// The clock the bar runs on: the greatest of the caller's clock, the stored
/// caller-clock mark and the chain time at the tip.
pub(crate) fn effective_clock(now: u64, caller_clock_mark: Option<u64>, chain_time: u64) -> u64 {
    now.max(caller_clock_mark.unwrap_or(0)).max(chain_time)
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

/// Kani proofs for the rule arithmetic. They run under `cargo kani`, never
/// under `cargo test`.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// A final block at or before the network genesis fails closed, before the
    /// zero-window rule can turn it into a pass.
    ///
    /// The scale does not reach the guard, so the proof covers the neutral
    /// scale and the zero scale, the one that could zero a product.
    #[kani::proof]
    fn a_genesis_mark_fails_closed() {
        let genesis: u64 = kani::any();
        let anchor: u64 = kani::any();
        let now: u64 = kani::any();
        let work: Work = Work::from_be_bytes(kani::any());
        kani::assume(anchor <= genesis);
        assert_eq!(bar(anchor, work, genesis, now, 1.0), U256::MAX);
        assert_eq!(bar(anchor, work, genesis, now, 0.0), U256::MAX);
    }

    /// The work comparison is inclusive, and it agrees with the integer order
    /// of its inputs.
    #[kani::proof]
    fn the_work_comparison_is_inclusive() {
        let value: u64 = kani::any();
        let expected: u64 = kani::any();
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&value.to_be_bytes());
        let received = Work::from_be_bytes(bytes);
        assert!(work_meets(received, U256::from(value)));
        assert_eq!(
            work_meets(received, U256::from(expected)),
            value >= expected
        );
    }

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

    /// The final block comparison is strict: a target at the final block does not advance.
    #[kani::proof]
    fn the_final_block_comparison_is_strict() {
        let target: u64 = kani::any();
        let final_height: u64 = kani::any();
        assert_eq!(
            is_above_final_block(target, final_height),
            target > final_height
        );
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

    /// The effective clock is at least each of its inputs.
    #[kani::proof]
    fn the_effective_clock_is_the_greatest() {
        let now: u64 = kani::any();
        let chain: u64 = kani::any();
        let has_caller_clock_mark: bool = kani::any();
        let caller_clock_mark_value: u64 = kani::any();
        let caller_clock_mark = if has_caller_clock_mark {
            Some(caller_clock_mark_value)
        } else {
            None
        };
        let effective = effective_clock(now, caller_clock_mark, chain);
        assert!(effective >= now);
        assert!(effective >= chain);
        if has_caller_clock_mark {
            assert!(effective >= caller_clock_mark_value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mainnet genesis time the hashrate model is defined on.
    const GENESIS: u64 = 1_231_006_505;

    #[test]
    fn checkpoints_are_period_starts() {
        assert!(is_checkpoint(0));
        assert!(is_checkpoint(DIFFICULTY_PERIOD));
        assert!(is_checkpoint(2 * DIFFICULTY_PERIOD));
        assert!(!is_checkpoint(1));
        assert!(!is_checkpoint(DIFFICULTY_PERIOD - 1));
        assert!(!is_checkpoint(DIFFICULTY_PERIOD + 1));
    }

    /// The weight the study publishes: 1 at the anchor, 0.86 at one year, and
    /// 0.02 at five years.
    #[test]
    fn the_weight_falls_with_the_age() {
        let year = SECONDS_PER_YEAR as u64;
        assert_eq!(margin_weight(0), 1.0);
        assert!((margin_weight(year) - 0.862).abs() < 0.01);
        assert!(
            (margin_weight((2.6 * SECONDS_PER_YEAR) as u64) - 1.0 / std::f64::consts::E).abs()
                < 1e-3
        );
        assert!((margin_weight(3 * year) - 0.264).abs() < 0.01);
        assert!(margin_weight(5 * year) < 0.03);
        // Monotone down.
        assert!(margin_weight(year) > margin_weight(2 * year));
        assert!(margin_weight(2 * year) > margin_weight(3 * year));
    }

    /// The fitted line at a fixed time, from the study's equation. This pins
    /// the amplitude and the exponent, which the ratio test cannot.
    #[test]
    fn the_hashrate_law_matches_the_fitted_line() {
        let t = 1_700_000_000u64;
        let expected = 7.948_617_622_136_234e20;
        let got = median_hashrate(t, GENESIS);
        assert!(
            (got / expected - 1.0).abs() < 1e-9,
            "median hashrate at {t} is {got}, want {expected}"
        );
    }

    /// The median law sits 4.05 times above the bottom law. The study reports
    /// the two levels, so this pins the division.
    #[test]
    fn the_two_laws_keep_their_ratio() {
        let t = 1_785_000_000u64; // 2026-07
        let bottom = bottom_hashrate(t, GENESIS);
        let median = median_hashrate(t, GENESIS);
        let ratio = median / bottom;
        assert!(
            (ratio - HASH_BOTTOM_DIV).abs() < 1e-9,
            "median over bottom at {t} is {ratio}"
        );
    }

    /// The margin at a zero window keeps the whole distance: the anchor's
    /// target work over 600 seconds, over the median law.
    #[test]
    fn a_fresh_anchor_keeps_the_whole_distance() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = *checkpoints.last().expect("non-empty checkpoints");
        let t0 = header.time as u64;
        let work = header.target().to_work();
        let distance =
            work_to_f64(work) / TARGET_BLOCK_SECONDS as f64 / median_hashrate(t0, GENESIS);
        let factor = margin_factor(work, t0, GENESIS, t0);
        assert!((factor - distance).abs() / distance < 1e-12);
    }

    /// The decay pulls the distance back to one: at 2.6 years the factor is
    /// `d^(1/e)`, and at five years it is within 5% of one.
    #[test]
    fn the_decay_reverts_the_distance() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = *checkpoints.last().expect("non-empty checkpoints");
        let t0 = header.time as u64;
        let work = header.target().to_work();
        let distance =
            work_to_f64(work) / TARGET_BLOCK_SECONDS as f64 / median_hashrate(t0, GENESIS);
        let at_tau = margin_factor(work, t0, GENESIS, t0 + (2.6 * SECONDS_PER_YEAR) as u64);
        assert!((at_tau - distance.powf(1.0 / std::f64::consts::E)).abs() / at_tau < 1e-6);
        let at_five = margin_factor(work, t0, GENESIS, t0 + (5.0 * SECONDS_PER_YEAR) as u64);
        assert!((at_five - 1.0).abs() < 0.05, "five-year factor {at_five}");
    }

    /// A clock at the anchor's time is a zero window: no work is expected. A
    /// clock before the anchor's time is not a zero window; the bar fails
    /// closed, because a clockless submission can put a far-future timestamp on
    /// the block that becomes the final block.
    #[test]
    fn a_zero_window_gives_zero_work() {
        let t0 = 1_789_801_745;
        let work = Work::from_be_bytes([0xff; 32]);
        assert_eq!(bar(t0, work, GENESIS, t0, 1.0), U256::ZERO);
        assert_eq!(bar(t0, work, GENESIS, t0 - 1, 1.0), U256::MAX);
    }

    /// One second of window is above zero.
    #[test]
    fn one_second_gives_work_above_zero() {
        let t0 = 1_789_801_745;
        let work = Work::from_be_bytes([0xff; 32]);
        assert!(bar(t0, work, GENESIS, t0 + 1, 1.0) > U256::ZERO);
    }

    /// A genesis final block cannot be estimated: the bar fails closed, at every scale.
    #[test]
    fn a_genesis_mark_fails_closed() {
        let work = Work::from_be_bytes([0xff; 32]);
        assert_eq!(
            bar(GENESIS, work, GENESIS, GENESIS + 1_500 * 86_400, 1.0),
            U256::MAX
        );
        assert_eq!(
            bar(GENESIS - 1, work, GENESIS, GENESIS + 1_500 * 86_400, 1.0),
            U256::MAX
        );
        assert_eq!(
            bar(GENESIS, work, GENESIS, GENESIS + 86_400, 0.0),
            U256::MAX
        );
    }

    /// The first covered day has a finite bar.
    #[test]
    fn a_2014_mark_has_a_finite_bar() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = checkpoints
            .iter()
            .find(|(_, header)| u64::from(header.time) >= HASHRATE_FIT_START)
            .expect("a 2014 checkpoint");
        let t0 = u64::from(header.time);
        let value = bar(t0, header.target().to_work(), GENESIS, t0 + 86_400, 1.0);
        assert!(value > U256::ZERO && value < U256::MAX, "bar {value}");
    }

    /// An absurdly large window saturates at the maximum, which fails closed.
    #[test]
    fn an_absurd_window_saturates() {
        let work = Work::from_be_bytes([0xff; 32]);
        assert_eq!(bar(1_700_000_000, work, GENESIS, u64::MAX, 1.0), U256::MAX);
    }

    /// The closed-form integral must match a numeric integration of the same
    /// power law, or the constants and the exponent are wrong.
    #[test]
    fn the_closed_form_matches_numeric_integration() {
        let t0 = 1_700_000_000u64;
        let days = 200u64;
        let now = t0 + days * 86_400;
        let analytic = estimated_work_f(t0, GENESIS, now);

        let steps = 20_000u64;
        let dt = (now - t0) as f64 / steps as f64;
        let numeric: f64 = (0..steps)
            .map(|i| bottom_hashrate(t0 + (i as f64 * dt) as u64, GENESIS) * dt)
            .sum();
        let relative = (analytic - numeric).abs() / analytic;
        assert!(
            relative < 1e-4,
            "analytic {analytic:.6e} vs numeric {numeric:.6e} ({relative:.2e})"
        );
    }

    /// A month after the shipped trusted checkpoint tip the estimate is about
    /// 4,400 target blocks, close to the `T/600` age term: at this checkpoint
    /// the bottom law sits just below the realised hashrate.
    #[test]
    fn a_modern_anchor_is_estimated_near_its_age() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = *checkpoints.last().expect("non-empty checkpoints");
        let w0 = header.target().to_work();
        let t0 = header.time as u64;
        let now = t0 + 31 * 86_400;

        let blocks = estimated_work_f(t0, GENESIS, now) / work_to_f64(w0);
        assert!(
            blocks > 3_500.0 && blocks < 5_000.0,
            "estimate {blocks} blocks"
        );
    }

    #[test]
    fn the_estimate_grows_with_the_clock() {
        let t0 = 1_789_801_745;
        let day = 86_400u64;
        assert!(
            estimated_work_f(t0, GENESIS, t0 + 30 * day)
                < estimated_work_f(t0, GENESIS, t0 + 60 * day)
        );
        assert!(
            estimated_work_f(t0, GENESIS, t0 + 60 * day)
                < estimated_work_f(t0, GENESIS, t0 + 365 * day)
        );
    }

    /// The scale is a factor on the whole bar, and it leaves a zero window at
    /// zero.
    #[test]
    fn the_scale_multiplies_the_bar() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = *checkpoints.last().expect("non-empty checkpoints");
        let work = header.target().to_work();
        let t0 = header.time as u64;
        let now = t0 + 30 * 86_400;

        let one = bar(t0, work, GENESIS, now, 1.0);
        let two = bar(t0, work, GENESIS, now, 2.0);
        // The conversion truncates, so a doubling can lose one unit.
        let doubled = one * U256::from(2u64);
        assert!(
            two >= doubled && two <= doubled + U256::from(1u64),
            "one {one}, two {two}"
        );
        assert_eq!(bar(t0, work, GENESIS, now, 0.0), U256::ZERO);
    }

    /// The work comparison at its boundary.
    #[test]
    fn the_work_comparison_at_the_boundary() {
        let expected = U256::from(1_000u64);
        let mut bytes = [0u8; 32];
        bytes[24..].copy_from_slice(&1_000u64.to_be_bytes());
        assert!(work_meets(Work::from_be_bytes(bytes), expected));
        bytes[24..].copy_from_slice(&999u64.to_be_bytes());
        assert!(!work_meets(Work::from_be_bytes(bytes), expected));
        bytes[24..].copy_from_slice(&1_001u64.to_be_bytes());
        assert!(work_meets(Work::from_be_bytes(bytes), expected));
    }

    #[test]
    fn the_effective_clock_takes_the_greatest() {
        assert_eq!(effective_clock(5, None, 0), 5);
        assert_eq!(effective_clock(5, Some(9), 0), 9);
        assert_eq!(effective_clock(5, Some(9), 12), 12);
    }

    /// The block comparison is strict: a target at the block does not move it.
    #[test]
    fn the_block_comparison_is_strict() {
        assert!(!is_above_final_block(100, 100));
        assert!(is_above_final_block(101, 100));
        assert!(!is_above_final_block(99, 100));
    }

    #[test]
    fn the_depth_target_saturates() {
        assert_eq!(depth_target(101, 100, 0), 1);
        assert_eq!(depth_target(100, 100, 0), 0);
        assert_eq!(depth_target(99, 100, 0), 0);
        assert_eq!(depth_target(50, 100, 48), 48);
    }

    #[test]
    fn the_stored_height_lookup_skips_gaps() {
        let stored = |height: u64| Ok::<_, ()>(matches!(height, 0 | 100 | 200));
        // A stored target is its own answer.
        assert_eq!(highest_stored_at_or_below(200, 0, stored), Ok(Some(200)));
        // A target in a gap falls to the row below it.
        assert_eq!(highest_stored_at_or_below(250, 0, stored), Ok(Some(200)));
        assert_eq!(highest_stored_at_or_below(150, 0, stored), Ok(Some(100)));
        // The walk stops at a stored first height.
        assert_eq!(highest_stored_at_or_below(99, 0, stored), Ok(Some(0)));
        assert_eq!(highest_stored_at_or_below(199, 100, stored), Ok(Some(100)));
        // Nothing is stored at or below the first height.
        assert_eq!(highest_stored_at_or_below(99, 101, stored), Ok(None));
    }
}
