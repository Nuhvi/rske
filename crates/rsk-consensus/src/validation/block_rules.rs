//! Header-level consensus rules.
//!
//! rskj composes these in `RskContext.getBlockValidationRule` alongside the
//! other header rules. The body-dependent rules (`TxsMinGasPriceRule`,
//! `BlockTxsMaxGasPriceRule`, `RemascValidationRule`) are not vendored: this is
//! a header-only light client and never holds a block body to run them on.

use super::{HeaderValidator, ParentHeaderValidator, ValidationError};
use crate::types::header::Header;
use num_bigint::BigUint;

/// rskj `ExtraDataRule`: `extraData` may not exceed
/// `Constants.getMaximumExtraDataSize()` (32 on every RSK network).
pub struct ExtraDataRule {
    pub max_size: usize,
}

impl Default for ExtraDataRule {
    fn default() -> Self {
        Self { max_size: 32 }
    }
}

impl HeaderValidator for ExtraDataRule {
    fn validate(&self, header: &Header) -> Result<(), ValidationError> {
        if header.extra_data.len() > self.max_size {
            return Err(ValidationError::ExtraDataTooLarge {
                max: self.max_size,
                got: header.extra_data.len(),
            });
        }
        Ok(())
    }
}

/// rskj `PrevMinGasPriceRule` + `BlockGasPriceRange`: a block's
/// `minimumGasPrice` may move by at most 1% of its parent's, in either
/// direction, per block.
///
/// `BlockGasPriceRange(center)`:
/// ```text
///   delta = center * 1 / 100        (integer division)
///   delta = 1 when that is zero     (so a zero parent can still rise to 1)
///   upper = center + delta
///   lower = max(0, center - delta)
/// ```
/// and the header's value must lie in `[lower, upper]` inclusive. rskj
/// computes it in `Coin`, a `BigInteger`, and nothing bounds the price from
/// above, so both are read whole, of any size.
pub struct PrevMinGasPriceRule;

impl PrevMinGasPriceRule {
    /// The inclusive `[lower, upper]` band a child's minimum gas price may
    /// occupy, given the parent's.
    pub fn range(parent_min_gas_price: &BigUint) -> (BigUint, BigUint) {
        let center = parent_min_gas_price;
        let mut delta = center / 100u32;
        if delta == BigUint::ZERO {
            delta = BigUint::from(1u32);
        }
        let upper = center + &delta;
        let lower = if *center >= delta {
            center - &delta
        } else {
            BigUint::ZERO
        };
        (lower, upper)
    }
}

impl ParentHeaderValidator for PrevMinGasPriceRule {
    fn validate_with_parent(
        &self,
        header: &Header,
        parent: &Header,
    ) -> Result<(), ValidationError> {
        if header.number == 0 {
            return Ok(());
        }
        let (lower, upper) = Self::range(&parent.minimum_gas_price_value());
        let got = header.minimum_gas_price_value();
        if got < lower || got > upper {
            return Err(ValidationError::MinGasPriceOutOfRange { lower, upper, got });
        }
        Ok(())
    }
}
