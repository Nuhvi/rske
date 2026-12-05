use super::{ParentHeaderValidator, ValidationError};
use crate::types::header::Header;
use alloy_primitives::U256;

/// RSKIP156 increases the difficulty divisor from 50 to 400.
const RSKIP156_DIFFICULTY_DIVISOR: U256 = U256::from_limbs([400, 0, 0, 0]);

/// Pre-RSKIP97: if block is mined > 600s after parent, reset to minimum difficulty.
const TEN_MINUTES: u64 = 600;

pub struct DifficultyRule {
    pub config: std::sync::Arc<crate::config::ChainConfig>,
}

impl ParentHeaderValidator for DifficultyRule {
    fn validate_with_parent(
        &self,
        header: &Header,
        parent: &Header,
    ) -> Result<(), ValidationError> {
        let expected = self.calculate_expected_difficulty(header, parent);
        if header.difficulty != expected {
            return Err(ValidationError::DifficultyMismatch {
                expected,
                got: header.difficulty,
            });
        }
        Ok(())
    }
}

impl DifficultyRule {
    /// The difficulty a child of `parent` must carry, given the fields a miner
    /// chooses: its height, timestamp and uncle count.
    ///
    /// Validation answers the same question from a header that already exists;
    /// a miner needs it before one does, so the calculation is shared rather
    /// than duplicated -- the two must not be allowed to drift.
    pub fn difficulty_for_child(
        &self,
        parent: &Header,
        number: u64,
        timestamp: u64,
        uncle_count: u64,
    ) -> U256 {
        let mut probe = parent.clone();
        probe.number = number;
        probe.timestamp = timestamp;
        probe.uncle_count = uncle_count;
        self.calculate_expected_difficulty(&probe, parent)
    }

    fn calculate_expected_difficulty(&self, header: &Header, parent: &Header) -> U256 {
        let activations = &self.config.activation_heights;

        // Before RSKIP97: a block more than ten minutes after its parent
        // resets to the minimum difficulty, so private fallback mining can
        // recover a stalled chain.
        //
        // Gated on its own height, not on orchid. reference.conf defaults
        // `rskip97 = orchid` -- which is mainnet -- but testnet.conf and
        // regtest.conf both override it to -1, so on those chains the drop
        // never goes away. Reading it as orchid made rustock compute
        // 1,027,605 for testnet block #1 against the real 131,072, reject the
        // header, and then fail on #2 for not extending the executed head.
        let rskip97_active = match activations.rskip97 {
            Some(height) => header.number >= height,
            None => false,
        };
        if !rskip97_active {
            let delta_ts = header.timestamp.saturating_sub(parent.timestamp);
            if delta_ts >= TEN_MINUTES {
                return self.config.min_difficulty_at(header.number);
            }
        }

        let delta = header.timestamp.saturating_sub(parent.timestamp);

        // Java's DifficultyCalculator: `if (delta < 0) return pd;`
        // With u64 saturating_sub, negative delta becomes 0 — detect via
        // the original timestamps.  Equal timestamps (delta == 0) must NOT
        // short-circuit: Java continues and sign becomes 1 (calcDur > 0).
        if header.timestamp < parent.timestamp {
            return parent.difficulty;
        }

        // rskj: `int calcDur = (1 + uncleCount) * duration`, in Java `int`
        // arithmetic, which wraps. Nothing ties a header's uncle count to the
        // uncles it carries, so the count is the miner's to choose, and one
        // that wraps the product to zero or below makes any block late: a
        // lower difficulty, which rskj takes, and so must this. Both
        // timestamps are Java `long`s, so the gap fits an `i64`.
        let calc_dur = i64::from(
            1i32.wrapping_add(header.uncle_count as i32)
                .wrapping_mul(self.config.duration_limit as i32),
        );
        let delta = delta as i64;

        let sign = if calc_dur > delta {
            1i8
        } else if calc_dur < delta {
            -1i8
        } else {
            0i8
        };

        if sign == 0 {
            return parent.difficulty;
        }

        // RSKIP156 (papyrus200): the divisor goes from 50 to 400, except on
        // regtest, which keeps its 2,048 (`Constants.getDifficultyBoundDivisor`,
        // `getChainId() != REGTEST_CHAIN_ID`).
        let divisor = if header.number >= activations.papyrus200 && self.config.chain_id != 33 {
            RSKIP156_DIFFICULTY_DIVISOR
        } else {
            self.config.difficulty_divisor
        };

        let quotient = parent.difficulty / divisor;

        let from_parent = if sign == 1 {
            parent.difficulty + quotient
        } else if parent.difficulty > quotient {
            parent.difficulty - quotient
        } else {
            U256::ZERO
        };

        // Clamp to the floor in force at this height: rskj's
        // max(getMinimumDifficulty(number), fromParent).
        let floor = self.config.min_difficulty_at(header.number);
        if from_parent < floor {
            floor
        } else {
            from_parent
        }
    }
}
