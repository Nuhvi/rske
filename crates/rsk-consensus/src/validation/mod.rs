use crate::types::header::Header;
use alloy_primitives::{B256, U256};
use num_bigint::BigUint;
use thiserror::Error;

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ValidationError {
    #[error("Block number is invalid: expected {expected}, got {got}")]
    InvalidBlockNumber { expected: u64, got: u64 },

    #[error("Parent hash mismatch: expected {expected}, got {got}")]
    ParentHashMismatch { expected: B256, got: B256 },

    #[error("Timestamp is in the future: current {current}, got {got}")]
    TimestampInFuture { current: u64, got: u64 },

    #[error("Timestamp is older than parent: parent {parent}, got {got}")]
    TimestampOlderThanParent { parent: u64, got: u64 },

    #[error("Failed to read system time")]
    SystemTimeError,

    /// `limit` is the gas limit's low 64 bits, as `ValidGasUsedRule` reads it.
    #[error("Gas used {used} exceeds gas limit {limit}")]
    GasUsedExceedsLimit { used: u64, limit: i64 },

    #[error("Gas limit {got} is below the minimum {min}")]
    GasLimitBelowMinimum { min: u64, got: BigUint },

    /// Both read whole, as rskj's BigIntegers.
    #[error("Gas limit {got} is invalid compared to parent {parent}")]
    GasLimitInvalid { parent: BigUint, got: BigUint },

    #[error("Difficulty mismatch: expected {expected}, got {got}")]
    DifficultyMismatch { expected: U256, got: U256 },

    #[error("Failed to decode Bitcoin block header")]
    BitcoinHeaderDecodeError,

    #[error(
        "RSKIP179: RSK timestamp {rsk} and Bitcoin block time {btc} differ by {max} s or more"
    )]
    BitcoinTimestampTooFar { rsk: u64, btc: u64, max: u64 },

    #[error("Failed to decode Bitcoin coinbase transaction")]
    BitcoinCoinbaseDecodeError,

    #[error("Failed to decode Bitcoin merkle proof")]
    BitcoinMerkleProofDecodeError,

    #[error("Bitcoin Proof of Work invalid: hash {hash} exceeds target {target}")]
    BitcoinPowInvalid { hash: B256, target: U256 },

    #[error("Fallback-mined block #{number} is not signed by its fallback-mining key")]
    FallbackMiningSignatureInvalid { number: u64 },

    #[error("Bitcoin Merkle proof invalid")]
    BitcoinMerkleProofInvalid,

    #[error("Bitcoin coinbase tag missing or invalid")]
    BitcoinCoinbaseTagInvalid,

    #[error("Merged-mining merkle proof is {got} bytes, over the {max}-byte limit")]
    MerkleProofTooLarge { max: usize, got: usize },

    #[error("Merged-mining coinbase is {length} bytes long, must be over 64")]
    CoinbaseTooShort { length: i64 },

    #[error("Two nodes of the merged-mining merkle proof parse as a 64-byte Bitcoin transaction")]
    MerkleNodesFormTransaction,

    #[error("Merged-mining partial merkle tree refused: {0}")]
    PartialMerkleTreeInvalid(crate::partial_merkle_tree::PmtError),

    #[error("UMM root is {len} bytes, must be empty or 20")]
    UmmRootInvalid { len: usize },

    #[error("Tx gas price {tx_gas_price} is below the block minimum {block_minimum}")]
    TxGasPriceBelowMinimum {
        tx_gas_price: U256,
        block_minimum: BigUint,
    },

    #[error("Tx gas price {tx_gas_price} is above the cap {cap}")]
    TxGasPriceAboveCap { tx_gas_price: U256, cap: U256 },

    #[error("Block's last transaction is not the REMASC transaction")]
    RemascTxMissing,

    #[error("Extra data is {got} bytes, over the {max}-byte maximum")]
    ExtraDataTooLarge { max: usize, got: usize },

    #[error("Header version is {got}, but block {number} requires {required}")]
    HeaderVersionMismatch { number: u64, required: u8, got: u8 },

    /// rskj `BlockValidatorImpl.isValid`: `if (block.isGenesis()) return false`.
    ///
    /// Not a statement that the chain's genesis is wrong. It is the validator
    /// refusing to answer for a block that never arrives through validation --
    /// genesis is loaded from configuration -- so a height-0 block offered to
    /// this entry point came from somewhere it should not have.
    #[error(
        "Block 0 is not validated: genesis is loaded from configuration, not accepted from a peer"
    )]
    GenesisNotValidated,

    /// rskj `BlockUnclesHashValidationRule`, which it runs inside
    /// `BlockUnclesValidationRule` and therefore in the block rule list.
    #[error("Ommers hash is {header}, but the uncle list hashes to {computed}")]
    OmmersHashMismatch { header: B256, computed: B256 },

    /// Read whole, as rskj's `Coin`s.
    #[error("Minimum gas price {got} outside the allowed range [{lower}, {upper}]")]
    MinGasPriceOutOfRange {
        lower: BigUint,
        upper: BigUint,
        got: BigUint,
    },

    #[error("Uncle list has {got} entries, over the limit of {max}")]
    TooManyUncles { max: usize, got: usize },

    #[error("Uncle {hash} is a direct ancestor of the block")]
    UncleIsAncestor { hash: B256 },

    #[error("Uncle {hash} was already included by an ancestor")]
    UncleAlreadyUsed { hash: B256 },

    #[error("Uncle {hash} appears twice in the same block")]
    UncleRepeated { hash: B256 },

    #[error("Uncle {hash} is a sibling or descendant of the block")]
    UncleIsSiblingOrDescendant { hash: B256 },

    #[error("Uncle {hash} is older than the {limit}-generation limit")]
    UncleTooOld { hash: B256, limit: u64 },

    #[error("Uncle {hash} has no parent among the block's ancestors")]
    UncleHasNoCommonParent { hash: B256 },

    #[error("Fork detection data mismatch: expected {expected:?}, got {got:?}")]
    ForkDetectionDataMismatch { expected: [u8; 12], got: [u8; 12] },

    #[error("Fork detection data could not be read from the coinbase")]
    ForkDetectionDataUnreadable,

    #[error(
        "The uncle counts of the 32 blocks below sum to {sum} as a Java int, which rskj refuses"
    )]
    UncleCountsSumBelowZero { sum: i32 },

    #[error("Invalid transaction execution sublist edges: {reason}")]
    InvalidSublistEdges { reason: String },
}

pub trait HeaderValidator: Send + Sync {
    fn validate(&self, header: &Header) -> Result<(), ValidationError>;
}

pub trait ParentHeaderValidator: Send + Sync {
    fn validate_with_parent(&self, header: &Header, parent: &Header)
        -> Result<(), ValidationError>;
}

/// Orchestrator to run multiple validation rules.
pub struct HeaderVerifier {
    static_rules: Vec<Box<dyn HeaderValidator>>,
    parent_rules: Vec<Box<dyn ParentHeaderValidator>>,
    /// The rules an uncle passes, which are not a trunk header's: rskj gives
    /// its uncle rule lists of its own.
    uncle_rules: Vec<Box<dyn HeaderValidator>>,
    uncle_parent_rules: Vec<Box<dyn ParentHeaderValidator>>,
    /// The rules a block a peer sent whole meets against its parent before
    /// it is taken and relayed, past a trunk header's: see
    /// [`Self::verify_for_relay`].
    relay_parent_rules: Vec<Box<dyn ParentHeaderValidator>>,
}

impl Default for HeaderVerifier {
    fn default() -> Self {
        Self::new()
    }
}

impl HeaderVerifier {
    pub fn new() -> Self {
        Self {
            static_rules: Vec::new(),
            parent_rules: Vec::new(),
            uncle_rules: Vec::new(),
            uncle_parent_rules: Vec::new(),
            relay_parent_rules: Vec::new(),
        }
    }

    /// Creates a standard RSK verifier with all consensus rules, and rskj's
    /// rules for uncles, [`uncles::rsk_header_rules`] and
    /// [`uncles::rsk_parent_rules`].
    ///
    /// Note: `ParentHashRule` is intentionally **not** included here because
    /// the sync pipeline looks up the parent by `header.parent_hash`, so
    /// finding it in the store already proves hash consistency. A store keys
    /// a header by the hash it came with, and block 0 is the one header that
    /// ever read back to another: in a store written before it kept its
    /// difficulty's bytes as the genesis file writes them, which the node
    /// writes again when it opens one.
    pub fn default_rsk(config: std::sync::Arc<crate::config::ChainConfig>) -> Self {
        let mut verifier = Self::new()
            .with_static_rule(GasUsedRule)
            .with_static_rule(GasLimitRule {
                min_gas_limit: config.min_gas_limit,
            })
            .with_static_rule(MergedMiningRule {
                config: config.clone(),
            })
            .with_static_rule(BitcoinTimestampRule {
                config: config.clone(),
            })
            // rskj `newBlockMaxSecondsInTheFuture`; zero turns the rule off. On
            // the header alone, as rskj's `BlockValidatorImpl` and its header
            // sync run it: a block no later than its parent is one rskj imports.
            .with_static_rule(TimestampRule::new(config.max_future_block_time))
            .with_static_rule(block_rules::ExtraDataRule::default())
            // rskj's `BlockHeaderVersionRule`, which `RskContext` puts in both
            // the block rule list and the snap one. Rustock computed the
            // required version for *building* a header and nothing checked an
            // incoming one against it, so a header declaring a version its
            // height does not call for was accepted here and rejected there.
            .with_static_rule(HeaderVersionRule {
                config: config.clone(),
            })
            .with_parent_rule(BlockNumberRule)
            .with_parent_rule(BlockParentGasLimitRule {
                config: config.clone(),
            })
            .with_parent_rule(block_rules::PrevMinGasPriceRule)
            .with_parent_rule(DifficultyRule {
                config: config.clone(),
            });
        verifier.uncle_rules = uncles::rsk_header_rules(config.clone());
        verifier.relay_parent_rules =
            vec![Box::new(TimestampRule::new(config.max_future_block_time))];
        verifier.uncle_parent_rules = uncles::rsk_parent_rules(config);
        verifier
    }

    /// The rules that judge a trunk header on its own, proof of work among
    /// them.
    pub fn static_rules(&self) -> &[Box<dyn HeaderValidator>] {
        &self.static_rules
    }

    /// The rules that judge a trunk header against its parent.
    pub fn parent_rules(&self) -> &[Box<dyn ParentHeaderValidator>] {
        &self.parent_rules
    }

    /// The rules that judge an uncle on its own: rskj's, which are not a
    /// trunk header's. An uncle checked less hard than rskj checks it is work
    /// credited that nobody did; one checked harder is work rskj counts and
    /// this node does not.
    pub fn uncle_rules(&self) -> &[Box<dyn HeaderValidator>] {
        &self.uncle_rules
    }

    /// The rules that judge an uncle against its own parent.
    pub fn uncle_parent_rules(&self) -> &[Box<dyn ParentHeaderValidator>] {
        &self.uncle_parent_rules
    }

    /// Runs the rules an uncle faces on its own, for a caller that does not
    /// hold its parent.
    pub fn verify_uncle(&self, uncle: &Header) -> Result<(), ValidationError> {
        for rule in &self.uncle_rules {
            rule.validate(uncle)?;
        }
        Ok(())
    }

    pub fn with_static_rule(mut self, rule: impl HeaderValidator + 'static) -> Self {
        self.static_rules.push(Box::new(rule));
        self
    }

    pub fn with_uncle_rule(mut self, rule: impl HeaderValidator + 'static) -> Self {
        self.uncle_rules.push(Box::new(rule));
        self
    }

    pub fn with_uncle_parent_rule(mut self, rule: impl ParentHeaderValidator + 'static) -> Self {
        self.uncle_parent_rules.push(Box::new(rule));
        self
    }

    pub fn with_parent_rule(mut self, rule: impl ParentHeaderValidator + 'static) -> Self {
        self.parent_rules.push(Box::new(rule));
        self
    }

    pub fn with_relay_parent_rule(mut self, rule: impl ParentHeaderValidator + 'static) -> Self {
        self.relay_parent_rules.push(Box::new(rule));
        self
    }

    /// What rskj's relay validator holds a block to against its parent, past
    /// the rules every trunk header meets (`RskContext.getBlockRelayValidator`):
    /// its time later than its parent's, the parent form of
    /// `BlockTimeStampValidationRule`.
    ///
    /// rskj runs that validator on a block a peer sends whole
    /// (`AsyncNodeBlockProcessor.processBlock`, its default): one that fails
    /// is an invalid block to it, neither queued to be connected nor relayed.
    /// `BlockValidatorImpl` doesn't run it, so the same block is still one
    /// rskj connects, with a descendant that arrives or through its sync, and
    /// [`Self::verify`] doesn't run it either.
    pub fn verify_for_relay(
        &self,
        header: &Header,
        parent: &Header,
    ) -> Result<(), ValidationError> {
        for rule in &self.relay_parent_rules {
            rule.validate_with_parent(header, parent)?;
        }
        Ok(())
    }

    /// Runs only the rules that relate a header to its parent.
    ///
    /// For walking a chain, where each header's own rules are checked once as
    /// it arrives and its relationship to its neighbour once as the walk
    /// passes: `verify` would re-run the static rules on every header a second
    /// time, and proof-of-work is the expensive half of them.
    pub fn verify_against_parent(
        &self,
        header: &Header,
        parent: &Header,
    ) -> Result<(), ValidationError> {
        for rule in &self.parent_rules {
            rule.validate_with_parent(header, parent)?;
        }
        Ok(())
    }

    pub fn verify(&self, header: &Header, parent: Option<&Header>) -> Result<(), ValidationError> {
        for rule in &self.static_rules {
            rule.validate(header)?;
        }

        if let Some(parent_header) = parent {
            for rule in &self.parent_rules {
                rule.validate_with_parent(header, parent_header)?;
            }
        }

        Ok(())
    }
}

pub mod block_rules;
pub mod difficulty;
pub mod fork_detection;
pub mod header_rules;
pub mod merged_mining;
pub mod uncles;

pub use block_rules::{ExtraDataRule, PrevMinGasPriceRule};
pub use difficulty::DifficultyRule;
pub use header_rules::{
    BlockNumberRule, BlockParentGasLimitRule, GasLimitRule, GasUsedRule, HeaderVersionRule,
    ParentHashRule, TimestampRule,
};
pub use merged_mining::{BitcoinTimestampRule, MergedMiningRule};

#[cfg(test)]
mod tests;
