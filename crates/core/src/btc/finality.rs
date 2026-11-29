//! The work estimate for the Rootstock IBD readiness call.
//!
//! This module prices the work the Bitcoin network was expected to do over a
//! time window. The readiness rule lives in [`crate::btc::readiness`] and
//! [`crate::btc`]: the finality mark is a stored block identity, the
//! confirmation depth is the minimum every advance obeys, and the estimate is
//! the extra evidence a mainnet automatic call needs.
//!
//! ## The model
//!
//! The estimate is the cumulative work the network did over
//! `[anchor_time, now]`, in hashes, from the Bitcoin price power law converted
//! to hashrate with the frozen dbtc relation:
//!
//! ```text
//! price(days)   = 10^(-17.432 + 5.834 * log10(days))            USD/BTC
//! difficulty    = 54_621_616_002 * (price / 455.910_174)^(1/0.673_473)
//! hashrate      = difficulty * 2^32 / 600                       hashes/s
//! work(t0, now) = hashrate(t0) * a0 / (p + 1) * ((1 + T/a0)^(p + 1) - 1)
//! ```
//!
//! `p = 5.834 / 0.673_473`. `a0` is the chain's age at the mark, in seconds,
//! from the network genesis time. `T` is the window, in seconds.
//!
//! The price law is the **bottom** variant, the low end of the estimate; over
//! the sampled 2016+ history it sits below the realised work, so the honest
//! chain clears it. The expected work is a cost, not a proof.
//!
//! ## Edges
//!
//! A mark at the network genesis fails closed at [`U256::MAX`]: the price law
//! is undefined at the chain's birth, so a genesis-only checkpoint set cannot
//! price modern work. The guard runs before the zero-window rule, so a genesis
//! mark never passes. A clock at or before the mark's time gives zero expected
//! work; the readiness rule then lets the confirmation depth decide. A very
//! large window saturates at [`U256::MAX`], which fails closed.
//!
//! The estimate is mainnet-only. Test networks permit minimum-difficulty
//! blocks, so elapsed time is not a reliable measure of the work done; the
//! readiness call returns `PartitionUnchecked` there and the caller uses the
//! trusted call.

use alloy_primitives::U256;
use bitcoin::pow::Work;

use crate::store::DIFFICULTY_PERIOD;

/// Bitcoin's coinbase maturity: a coinbase output is spendable this many blocks
/// after the block that creates it.
///
/// The readiness rule uses the same window as its default confirmation depth: a
/// reorg below the target would also reorg a spendable coinbase.
pub const COINBASE_MATURITY: u64 = 100;

/// Bitcoin's target block interval, in seconds.
pub const TARGET_BLOCK_SECONDS: u64 = 600;

/// A Julian year, in seconds.
pub const SECONDS_PER_YEAR: f64 = 31_557_600.0;

/// Bottom price law `P(d) = 10^(A + N log10 d)`, USD/BTC, `d` days since
/// genesis. The low end of the price estimate; the study's security bound is
/// taken at this level.
const PRICE_A: f64 = -17.432;
const PRICE_N: f64 = 5.834;

/// The frozen dbtc price -> difficulty constants.
const DBTC_D0: f64 = 54_621_616_002.157_09;
const DBTC_P0: f64 = 455.910_174_203_227_37;
const DBTC_B: f64 = 0.673_473_301_558_825_5;

/// `p = n / b`: the power-law exponent of hashrate in chain age. The estimated
/// hashrate is `H(t) ∝ age(t)^p`, so its cumulative integral is closed-form.
const PRICE_P: f64 = PRICE_N / DBTC_B;

/// Whether `height` is a Bitcoin period boundary: it starts a difficulty
/// period.
///
/// "Checkpoint" here always means this boundary — never an RSK checkpoint (a
/// trusted RSK block) and never a CPV sample.
///
/// Whether it is *finalized* is a separate question — see
/// [`crate::Core::finalized_checkpoints`], which intersects this with the mark.
pub fn is_checkpoint(height: u64) -> bool {
    height.is_multiple_of(DIFFICULTY_PERIOD)
}

/// Cumulative work the bottom price law says the network did over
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
///
/// A mark at or before the network genesis fails closed at [`U256::MAX`]: the
/// law is undefined at the chain's birth. The guard runs before the zero-window
/// rule. The result saturates at [`U256::MAX`] for absurd extrapolations, which
/// fails closed.
pub fn estimated_work(anchor_time: u64, genesis_time: u64, now: u64) -> U256 {
    if anchor_time <= genesis_time {
        return U256::MAX;
    }
    f64_to_u256(estimated_work_f(anchor_time, genesis_time, now))
}

fn estimated_work_f(anchor_time: u64, genesis_time: u64, now: u64) -> f64 {
    if now <= anchor_time {
        return 0.0;
    }
    let age_years = anchor_time.saturating_sub(genesis_time) as f64 / SECONDS_PER_YEAR;
    let h0 = estimated_hashrate(anchor_time, genesis_time);
    let elapsed_years = (now - anchor_time) as f64 / SECONDS_PER_YEAR;
    let exponent = PRICE_P + 1.0;
    h0 * age_years * SECONDS_PER_YEAR / exponent
        * ((1.0 + elapsed_years / age_years).powf(exponent) - 1.0)
}

/// Estimated hashrate at `t`, in hashes per second, from the bottom price law
/// and the frozen dbtc conversion.
fn estimated_hashrate(t: u64, genesis_time: u64) -> f64 {
    let days = t.saturating_sub(genesis_time) as f64 / 86_400.0;
    if days <= 0.0 {
        return 0.0;
    }
    let price = 10f64.powf(PRICE_A + PRICE_N * days.log10());
    let difficulty = DBTC_D0 * (price / DBTC_P0).powf(1.0 / DBTC_B);
    difficulty * (1u64 << 32) as f64 / TARGET_BLOCK_SECONDS as f64
}

/// A [`Work`] as a [`U256`], for arithmetic [`Work`] does not carry (it has no
/// `Mul`).
pub fn work_to_u256(work: Work) -> U256 {
    U256::from_be_bytes(work.to_be_bytes())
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

/// Kani proofs for the estimate edges. They run under `cargo kani`, never under
/// `cargo test`.
#[cfg(kani)]
mod proofs {
    use super::*;

    /// A mark at or before the network genesis fails closed, before the
    /// zero-window rule can turn it into a pass.
    #[kani::proof]
    fn a_genesis_mark_fails_closed() {
        let genesis: u64 = kani::any();
        let anchor: u64 = kani::any();
        let now: u64 = kani::any();
        kani::assume(anchor <= genesis);
        assert_eq!(estimated_work(anchor, genesis, now), U256::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mainnet genesis time the price law is defined on.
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

    /// A clock at the mark's time is a zero window: no work is expected.
    #[test]
    fn a_zero_window_gives_zero_work() {
        let t0 = 1_789_801_745;
        assert_eq!(estimated_work(t0, GENESIS, t0), U256::ZERO);
        assert_eq!(estimated_work(t0, GENESIS, t0 - 1), U256::ZERO);
    }

    /// One second of window is above zero.
    #[test]
    fn one_second_gives_work_above_zero() {
        let t0 = 1_789_801_745;
        assert!(estimated_work(t0, GENESIS, t0 + 1) > U256::ZERO);
    }

    /// A genesis mark cannot be priced: the estimate fails closed.
    #[test]
    fn a_genesis_mark_fails_closed() {
        assert_eq!(
            estimated_work(GENESIS, GENESIS, GENESIS + 1_500 * 86_400),
            U256::MAX
        );
        assert_eq!(
            estimated_work(GENESIS - 1, GENESIS, GENESIS + 1_500 * 86_400),
            U256::MAX
        );
    }

    /// An absurdly large window saturates at the maximum, which fails closed.
    #[test]
    fn an_absurd_window_saturates() {
        assert_eq!(estimated_work(1_700_000_000, GENESIS, u64::MAX), U256::MAX);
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
            .map(|i| estimated_hashrate(t0 + (i as f64 * dt) as u64, GENESIS) * dt)
            .sum();
        let relative = (analytic - numeric).abs() / analytic;
        assert!(
            relative < 1e-4,
            "analytic {analytic:.6e} vs numeric {numeric:.6e} ({relative:.2e})"
        );
    }

    /// A month after the shipped trusted checkpoint tip the estimate is a few
    /// thousand blocks — well below the `T/600` age term, because the bottom
    /// law prices the network below its realised work.
    #[test]
    fn a_modern_anchor_is_priced_below_its_age() {
        let checkpoints = crate::btc::checkpoints::parse().expect("embedded checkpoints parse");
        let (_, header) = *checkpoints.last().expect("non-empty checkpoints");
        let w0 = header.target().to_work();
        let t0 = header.time as u64;
        let now = t0 + 31 * 86_400;

        let blocks = estimated_work(t0, GENESIS, now) / work_to_u256(w0);
        let age_blocks = 31 * 86_400 / TARGET_BLOCK_SECONDS;
        assert!(
            blocks > U256::from(2_000u64) && blocks < U256::from(3_500u64),
            "estimate {blocks} blocks"
        );
        assert!(
            blocks < U256::from(age_blocks),
            "the bottom law must price below the age term"
        );
    }

    #[test]
    fn the_estimate_grows_with_the_clock() {
        let t0 = 1_789_801_745;
        let day = 86_400u64;
        assert!(
            estimated_work(t0, GENESIS, t0 + 30 * day) < estimated_work(t0, GENESIS, t0 + 60 * day)
        );
        assert!(
            estimated_work(t0, GENESIS, t0 + 60 * day)
                < estimated_work(t0, GENESIS, t0 + 365 * day)
        );
    }
}
