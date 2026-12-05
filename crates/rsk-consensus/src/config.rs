use alloy_primitives::{address, Address, Bytes, B256, U256};

use crate::types::header::Header;

/// Pre-funded account in the genesis state.
#[derive(Debug, Clone)]
pub struct GenesisAlloc {
    pub address: Address,
    pub balance: U256,
    pub nonce: U256,
}

/// Pre-initialized storage entry in the genesis state.
#[derive(Debug, Clone)]
pub struct GenesisStorage {
    pub address: Address,
    pub key: B256,
    pub value: Vec<u8>,
}

/// Hardfork activation heights for a given network.
/// A value of `u64::MAX` means "not yet activated".
#[derive(Clone, Debug)]
pub struct ActivationHeights {
    /// Orchid hardfork – enables RSKIP92/98 (merged mining PoW, no 10-min reset).
    pub orchid: u64,
    /// Wasabi100 hardfork – enables RSKIP110 (fork detection data in merged mining hash).
    pub wasabi100: u64,
    /// Papyrus200 hardfork – enables RSKIP156 (difficulty divisor 50 -> 400).
    pub papyrus200: u64,
    /// Iris300 hardfork – enables RSKIP180 (960-byte merged-mining merkle
    /// proof cap).
    pub iris300: u64,
    /// Fingerroot500 hardfork – enables RSKIP252 (transaction gas price cap).
    pub fingerroot500: u64,
    /// Hop400 hardfork – enables RSKIP297, which widens the RSKIP179
    /// Bitcoin-to-RSK timestamp window on testnet. Mainnet keeps 5 minutes at
    /// every height.
    pub hop400: u64,
    /// Height at which RSKIP97 ("no 10-minute difficulty drop") activates, or
    /// `None` where it never does. Not the same switch as `orchid`: mainnet
    /// defaults it to orchid, but testnet and regtest disable it.
    pub rskip97: Option<u64>,
    /// Height at which RSKIP290 (testnet's minimum difficulty raised to
    /// 550,000,000) activates, or `None`. Applies on testnet alone.
    pub rskip290: Option<u64>,
    /// Height at which RSKIP-351 (versioned headers) activates, or `None`.
    /// Mainnet never activates it, so no mainnet header carries a version.
    pub rskip351: Option<u64>,
    /// Height at which RSKIP-535 (a versioned header's base event) activates,
    /// or `None`.
    pub rskip535: Option<u64>,
}

/// Process-wide activation heights, consulted by block-hash computation
/// (RSKIP92 changes which header fields are hashed). Mirrors rskj's injected
/// ActivationConfig singleton. Defaults to mainnet if never installed.
static ACTIVATIONS: std::sync::OnceLock<ActivationHeights> = std::sync::OnceLock::new();

impl ActivationHeights {
    /// Install the process-wide activation heights. Call once at startup
    /// before any header decoding; later calls are ignored.
    pub fn install(self) {
        let _ = ACTIVATIONS.set(self);
    }

    /// The installed activation heights (mainnet if none installed).
    pub fn current() -> &'static ActivationHeights {
        ACTIVATIONS.get_or_init(Self::mainnet)
    }

    pub fn mainnet() -> Self {
        Self {
            orchid: 729_000,
            wasabi100: 1_591_000,
            papyrus200: 2_392_700,
            iris300: 3_614_800,
            fingerroot500: 5_468_000,
            hop400: 4_598_500,
            rskip97: Some(729_000),
            rskip290: Some(4_598_500),
            rskip351: None,
            rskip535: None,
        }
    }

    pub fn testnet() -> Self {
        // rskj config/testnet.conf. Testnet starts on wasabi100, but papyrus200
        // is a real height there (863,000), not genesis.
        Self {
            orchid: 0,
            wasabi100: 0,
            papyrus200: 863_000,
            iris300: 2_060_500,
            fingerroot500: 4_015_800,
            hop400: 3_103_000,
            rskip97: None,
            rskip290: Some(2_581_800),
            rskip351: Some(7_139_600),
            rskip535: Some(7_604_200),
        }
    }

    pub fn regtest() -> Self {
        Self {
            orchid: 0,
            wasabi100: 0,
            papyrus200: u64::MAX,
            iris300: 0,
            fingerroot500: 0,
            hop400: 0,
            rskip97: None,
            rskip290: Some(0),
            rskip351: Some(1),
            rskip535: Some(1),
        }
    }

    fn reached(height: Option<u64>, number: u64) -> bool {
        height.is_some_and(|height| number >= height)
    }

    /// Whether a header at `number` is versioned (RSKIP351).
    pub fn rskip351_active(&self, number: u64) -> bool {
        Self::reached(self.rskip351, number)
    }

    /// rskj `ActivationConfig.getHeaderVersion`: 2 with RSKIP535, 1 without
    /// it, and 0 before RSKIP351.
    pub fn header_version(&self, number: u64) -> u8 {
        match (
            self.rskip351_active(number),
            Self::reached(self.rskip535, number),
        ) {
            (false, _) => 0,
            (true, false) => 1,
            (true, true) => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChainConfig {
    pub chain_id: u8,
    pub network_id: u64,
    pub duration_limit: u64,
    pub difficulty_divisor: U256,
    pub min_difficulty: U256,
    /// The difficulty a block falls to when it is far enough behind to count
    /// as fallback-mined; `0` where that path is off.
    pub fallback_mining_difficulty: U256,
    /// rskj's `miner.server.skipPowValidation`, for a regtest chain mined
    /// without real merged mining.
    pub skip_pow_validation: bool,
    pub max_future_block_time: u64,
    pub gas_limit_bound_divisor: u64,
    pub min_gas_limit: u64,
    pub max_gas_limit: u64,
    pub activation_heights: ActivationHeights,
}

impl ChainConfig {
    pub fn mainnet() -> Self {
        Self {
            chain_id: 30,
            network_id: 775,
            duration_limit: 14,
            difficulty_divisor: U256::from(50),
            min_difficulty: U256::from(7_000_000_000_000_000u64), // 7e15, FALLBACK_MINING_DIFFICULTY / 2
            fallback_mining_difficulty: U256::from(14_000_000_000_000_000u64),
            skip_pow_validation: false,
            // rskj `Constants.newBlockMaxSecondsInTheFuture` on mainnet.
            max_future_block_time: 60,
            gas_limit_bound_divisor: 1024,
            min_gas_limit: 3_000_000,
            max_gas_limit: 1_000_000_000,
            activation_heights: ActivationHeights::mainnet(),
        }
    }

    pub fn testnet() -> Self {
        Self {
            chain_id: 31,
            network_id: 8100,
            duration_limit: 14,
            difficulty_divisor: U256::from(50),
            min_difficulty: U256::from(131072),
            fallback_mining_difficulty: U256::from(14_000_000_000_000_000u64),
            skip_pow_validation: false,
            max_future_block_time: 540,
            gas_limit_bound_divisor: 1024,
            min_gas_limit: 3_000_000,
            max_gas_limit: 1_000_000_000,
            activation_heights: ActivationHeights::testnet(),
        }
    }

    pub fn regtest() -> Self {
        Self {
            chain_id: 33,
            network_id: 7771,
            duration_limit: 10,
            difficulty_divisor: U256::from(2048),
            min_difficulty: U256::from(1),
            fallback_mining_difficulty: U256::ZERO,
            skip_pow_validation: false,
            max_future_block_time: 0,
            gas_limit_bound_divisor: 1024,
            min_gas_limit: 3_000_000,
            max_gas_limit: 10_000_000,
            activation_heights: ActivationHeights::regtest(),
        }
    }

    /// rskj's minimum difficulty at `number`: the chain floor, raised to
    /// 550,000,000 on testnet from RSKIP290.
    pub fn min_difficulty_at(&self, number: u64) -> U256 {
        // rskj's TESTNET_CHAIN_ID and TESTNET2_CHAIN_ID.
        let testnet = matches!(self.chain_id, 31 | 34);
        match self.activation_heights.rskip290 {
            Some(height) if testnet && number >= height => U256::from(550_000_000u64),
            _ => self.min_difficulty,
        }
    }

    /// Returns the well-known genesis hash for this network, if one exists.
    /// Mainnet and testnet have hardcoded hashes because Java's RLP encoding
    /// of the genesis difficulty includes a leading zero byte that differs
    /// from standard encoding, producing a different hash.
    pub fn known_genesis_hash(&self) -> Option<B256> {
        match self.chain_id {
            30 => Some(
                "0xf88529d4ab262c0f4d042e9d8d3f2472848eaafe1a9b7213f57617eb40a9f9e0"
                    .parse()
                    .expect("valid mainnet genesis hash"),
            ),
            31 => Some(
                "0xcabb7fbe88cd6d922042a32ffc08ce8b1fbb37d650b9d4e7dbfe2a7469adfa42"
                    .parse()
                    .expect("valid testnet genesis hash"),
            ),
            _ => None,
        }
    }

    /// Constructs the genesis header for this network.
    pub fn genesis_header(&self) -> Header {
        let empty_list_hash: B256 =
            "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347"
                .parse()
                .expect("valid empty-list hash");
        let empty_trie_hash: B256 =
            "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
                .parse()
                .expect("valid empty-trie hash");

        match self.chain_id {
            30 => Header {
                parent_hash: B256::ZERO,
                ommers_hash: empty_list_hash,
                beneficiary: "0x3333333333333333333333333333333333333333"
                    .parse()
                    .expect("valid mainnet beneficiary"),
                state_root: "0x9fa70f12726ac738640a86754741bb3f5680520ccc7e6ae9d95ace566a67fe01"
                    .parse()
                    .expect("valid mainnet genesis state root"),
                transactions_root: empty_trie_hash,
                receipts_root: empty_trie_hash,
                logs_bloom: Default::default(),
                extension_data: None,
                difficulty: U256::from(0x00100000),
                number: 0,
                gas_limit: U256::from(0x67c280),
                gas_used: 0,
                timestamp: 0x5a4af5b0,
                extra_data: Bytes::from_static(&hex_literal::hex!("486170707920426974636f696e20446179212030332f4a616e2f32303138202d2052534b20746563686e6f6c6f6779206174207468652073657276696365206f6620736f6369657479")),
                paid_fees: U256::ZERO,
                minimum_gas_price: U256::from(0x0AE85BC0),
                uncle_count: 0,
                umm_root: None,
                bitcoin_merged_mining_header: Some(Bytes::from_static(&[0x00])),
                bitcoin_merged_mining_merkle_proof: Some(Bytes::from_static(&[0x00])),
                bitcoin_merged_mining_coinbase_transaction: Some(Bytes::from_static(&[0x00])),
                cached_hash: None,
                cached_hash_for_merged_mining: None,
            },
            31 => Header {
                parent_hash: B256::ZERO,
                ommers_hash: B256::ZERO,
                beneficiary: Address::ZERO,
                state_root: "0x45bce5168430c42b3d568331753f900a32457b4f3748697cbd8375ff4da72641"
                    .parse()
                    .expect("valid testnet genesis state root"),
                transactions_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Default::default(),
                extension_data: None,
                difficulty: U256::from(0x00100000),
                number: 0,
                gas_limit: U256::from(0x4c4b40),
                gas_used: 0,
                timestamp: 0,
                extra_data: Bytes::from_static(&hex_literal::hex!("434d272841")),
                paid_fees: U256::ZERO,
                minimum_gas_price: U256::ZERO,
                uncle_count: 0,
                umm_root: None,
                bitcoin_merged_mining_header: None,
                bitcoin_merged_mining_merkle_proof: None,
                bitcoin_merged_mining_coinbase_transaction: None,
                cached_hash: None,
                cached_hash_for_merged_mining: None,
            },
            _ => Header {
                parent_hash: B256::ZERO,
                ommers_hash: B256::ZERO,
                beneficiary: Address::ZERO,
                state_root: B256::ZERO,
                transactions_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: Default::default(),
                extension_data: None,
                difficulty: U256::from(0x20000),
                number: 0,
                gas_limit: U256::from(10_000_000),
                gas_used: 0,
                timestamp: 0,
                extra_data: Bytes::from("rustock-genesis"),
                paid_fees: U256::ZERO,
                minimum_gas_price: U256::ZERO,
                uncle_count: 0,
                umm_root: None,
                bitcoin_merged_mining_header: None,
                bitcoin_merged_mining_merkle_proof: None,
                bitcoin_merged_mining_coinbase_transaction: None,
                cached_hash: None,
                cached_hash_for_merged_mining: None,
            },
        }
    }

    /// Returns the genesis state allocations for this network.
    ///
    /// For mainnet/testnet, the Bridge contract (0x01000006) is pre-funded with
    /// 21 million RBTC (matching Bitcoin's total supply). This is the only
    /// genesis allocation; all other accounts start empty.
    pub fn genesis_alloc(&self) -> Vec<GenesisAlloc> {
        const BRIDGE: Address = address!("0000000000000000000000000000000001000006");
        // 21_000_000 RBTC = 21_000_000 * 10^18 wei
        let twenty_one_million_rbtc =
            U256::from(21_000_000u64) * U256::from(10u64).pow(U256::from(18));

        match self.chain_id {
            30 | 31 => vec![GenesisAlloc {
                address: BRIDGE,
                balance: twenty_one_million_rbtc,
                nonce: U256::ZERO,
            }],
            _ => vec![],
        }
    }

    /// Returns genesis Bridge storage entries for this network.
    ///
    /// rskj initializes the Bridge with federation data, feePerKb, and
    /// lockingCap at genesis. Without these, Bridge getters return empty
    /// and the first `updateCollections` starts from a blank slate.
    ///
    /// Returns `(slot_key_as_U256, raw_value_bytes)` pairs.
    pub fn genesis_bridge_storage(&self) -> Vec<(U256, Vec<u8>)> {
        match self.chain_id {
            30 | 31 => {
                // Default fee per KB: 10000 satoshis (matching rskj)
                let fee_per_kb_key = bridge_storage_key_ascii("feePerKb");
                let fee_per_kb_value = U256::from(10_000u64);

                // Default locking cap: 21M RBTC in wei
                let locking_cap_key = bridge_storage_key_ascii("lockingCap");
                let locking_cap_value =
                    U256::from(21_000_000u64) * U256::from(10u64).pow(U256::from(18));

                vec![
                    (fee_per_kb_key, u256_to_storage_bytes(fee_per_kb_value)),
                    (locking_cap_key, u256_to_storage_bytes(locking_cap_value)),
                ]
            }
            _ => vec![],
        }
    }

    /// Returns the bootstrap peer addresses for this network, as `host:port`
    /// strings matching rskj's `peer.discovery.ip.list` (main.conf / testnet.conf).
    /// Node IDs are not known upfront; discovery learns them from signed pongs.
    pub fn bootnodes(&self) -> Vec<String> {
        match self.chain_id {
            30 => (1..=16)
                .map(|n| format!("bootstrap{n:02}.rsk.co:5050"))
                .collect(),
            31 => (1..=8)
                .map(|n| format!("bootstrap{n:02}.testnet.rsk.co:50505"))
                .collect(),
            _ => vec![],
        }
    }
}

/// Encode a short storage key name (≤32 bytes) as rskj's `DataWord.fromString`.
fn bridge_storage_key_ascii(name: &str) -> U256 {
    let bytes = name.as_bytes();
    debug_assert!(bytes.len() <= 32);
    let mut buf = [0u8; 32];
    buf[32 - bytes.len()..].copy_from_slice(bytes);
    U256::from_be_bytes(buf)
}

/// Convert a U256 to trimmed big-endian bytes for storage.
fn u256_to_storage_bytes(val: U256) -> Vec<u8> {
    let be = val.to_be_bytes::<32>();
    let start = be.iter().position(|&b| b != 0).unwrap_or(32);
    be[start..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;

    #[test]
    fn test_mainnet_activation_heights() {
        let heights = ActivationHeights::mainnet();
        assert_eq!(heights.orchid, 729_000);
        assert_eq!(heights.wasabi100, 1_591_000);
        assert_eq!(heights.papyrus200, 2_392_700);
        assert_eq!(heights.iris300, 3_614_800);
        assert_eq!(heights.fingerroot500, 5_468_000);
    }

    /// rskj `rskj-core/src/main/resources/config/testnet.conf`. Testnet begins
    /// already on wasabi100 (bahamas, orchid, orchid060 and wasabi100 are all
    /// height 0 there), but papyrus200 and everything after it are real
    /// heights. This previously asserted `papyrus200 == 0`, which made RSKIP156
    /// -- the difficulty divisor moving from 50 to 400 -- active from testnet
    /// genesis instead of from #863,000.
    #[test]
    fn test_testnet_activation_heights() {
        let heights = ActivationHeights::testnet();
        assert_eq!(heights.orchid, 0);
        assert_eq!(heights.wasabi100, 0);
        assert_eq!(heights.papyrus200, 863_000);
        assert_eq!(heights.iris300, 2_060_500);
        assert_eq!(heights.fingerroot500, 4_015_800);
    }

    #[test]
    fn test_regtest_activation_heights() {
        let heights = ActivationHeights::regtest();
        assert_eq!(heights.orchid, 0);
        assert_eq!(heights.wasabi100, 0);
        assert_eq!(heights.papyrus200, u64::MAX);
    }

    #[test]
    fn test_mainnet_chain_config() {
        let config = ChainConfig::mainnet();
        assert_eq!(config.chain_id, 30);
        assert_eq!(config.network_id, 775);
        assert_eq!(config.duration_limit, 14);
        assert_eq!(config.difficulty_divisor, U256::from(50));
        assert_eq!(config.min_difficulty, U256::from(7_000_000_000_000_000u64));
    }

    #[test]
    fn test_regtest_chain_config() {
        let config = ChainConfig::regtest();
        assert_eq!(config.chain_id, 33);
        assert_eq!(config.network_id, 7771); // rskj regtest.conf networkId
        assert_eq!(config.duration_limit, 10);
        assert_eq!(config.difficulty_divisor, U256::from(2048));
        assert_eq!(config.min_difficulty, U256::from(1));
    }

    #[test]
    fn test_mainnet_genesis_header() {
        let config = ChainConfig::mainnet();
        let genesis = config.genesis_header();
        assert_eq!(genesis.number, 0);
        assert_eq!(genesis.parent_hash, B256::ZERO);
        assert_eq!(genesis.difficulty, U256::from(0x00100000));
        assert!(genesis.bitcoin_merged_mining_header.is_some());
    }

    #[test]
    fn test_testnet_genesis_header() {
        let config = ChainConfig::testnet();
        let genesis = config.genesis_header();
        assert_eq!(genesis.number, 0);
        assert_eq!(genesis.difficulty, U256::from(0x00100000));
        assert!(genesis.bitcoin_merged_mining_header.is_none());
    }

    #[test]
    fn test_regtest_genesis_header() {
        let config = ChainConfig::regtest();
        let genesis = config.genesis_header();
        assert_eq!(genesis.number, 0);
        assert_eq!(genesis.difficulty, U256::from(0x20000));
    }

    #[test]
    fn test_known_genesis_hash() {
        let mainnet = ChainConfig::mainnet();
        assert!(mainnet.known_genesis_hash().is_some());

        let testnet = ChainConfig::testnet();
        assert!(testnet.known_genesis_hash().is_some());

        let regtest = ChainConfig::regtest();
        assert!(regtest.known_genesis_hash().is_none());
    }

    #[test]
    fn test_mainnet_bootnodes() {
        // rskj main.conf peer.discovery.ip.list: bootstrap01..16.rsk.co:5050
        let nodes = ChainConfig::mainnet().bootnodes();
        assert_eq!(nodes.len(), 16);
        assert_eq!(nodes[0], "bootstrap01.rsk.co:5050");
        assert_eq!(nodes[15], "bootstrap16.rsk.co:5050");
    }

    #[test]
    fn test_testnet_bootnodes() {
        // rskj testnet.conf peer.discovery.ip.list: bootstrap01..08.testnet.rsk.co:50505
        let nodes = ChainConfig::testnet().bootnodes();
        assert_eq!(nodes.len(), 8);
        assert_eq!(nodes[0], "bootstrap01.testnet.rsk.co:50505");
        assert_eq!(nodes[7], "bootstrap08.testnet.rsk.co:50505");
    }

    #[test]
    fn test_regtest_bootnodes() {
        let config = ChainConfig::regtest();
        assert!(config.bootnodes().is_empty());
    }

    // -----------------------------------------------------------------------
    // Genesis allocation tests — ported from rskj genesis JSON + GenesisJsonTest
    // -----------------------------------------------------------------------

    /// Ported from rskj rsk-mainnet.json + BridgeSupportIT.
    /// The Bridge (0x01000006) receives exactly 21M RBTC at genesis.
    #[test]
    fn rskj_genesis_bridge_balance_21m() {
        let config = ChainConfig::mainnet();
        let alloc = config.genesis_alloc();

        assert_eq!(
            alloc.len(),
            1,
            "mainnet genesis should have exactly 1 allocation"
        );

        let bridge = &alloc[0];
        let expected_addr: Address = address!("0000000000000000000000000000000001000006");
        assert_eq!(
            bridge.address, expected_addr,
            "allocation should go to Bridge"
        );

        let expected_balance = U256::from(21_000_000u64) * U256::from(10u64).pow(U256::from(18));
        assert_eq!(
            bridge.balance, expected_balance,
            "Bridge should receive 21000000000000000000000000 wei (21M RBTC)"
        );
        assert_eq!(bridge.nonce, U256::ZERO);
    }

    /// Ported from rskj: testnet uses the same 21M alloc.
    #[test]
    fn rskj_genesis_bridge_balance_testnet() {
        let config = ChainConfig::testnet();
        let alloc = config.genesis_alloc();
        assert_eq!(alloc.len(), 1);
        assert_eq!(
            alloc[0].balance,
            U256::from(21_000_000u64) * U256::from(10u64).pow(U256::from(18))
        );
    }

    /// Regtest has no pre-funded allocations (tests build their own state).
    #[test]
    fn rskj_genesis_regtest_no_alloc() {
        let config = ChainConfig::regtest();
        let alloc = config.genesis_alloc();
        assert!(
            alloc.is_empty(),
            "regtest should have no genesis allocations"
        );
    }

    /// Ported from rskj: genesis Bridge storage includes feePerKb and lockingCap.
    #[test]
    fn rskj_genesis_bridge_storage_fee_and_cap() {
        let config = ChainConfig::mainnet();
        let storage = config.genesis_bridge_storage();

        assert_eq!(storage.len(), 2, "should have feePerKb and lockingCap");

        let fee_per_kb_value = U256::from_be_slice(&storage[0].1);
        assert_eq!(
            fee_per_kb_value,
            U256::from(10_000u64),
            "feePerKb should be 10000 satoshis"
        );

        let locking_cap_value = U256::from_be_slice(&storage[1].1);
        let expected_cap = U256::from(21_000_000u64) * U256::from(10u64).pow(U256::from(18));
        assert_eq!(
            locking_cap_value, expected_cap,
            "lockingCap should be 21M RBTC in wei"
        );
    }

    /// Ported from rskj GenesisHashesTest: verify known mainnet genesis hash.
    #[test]
    fn rskj_known_mainnet_genesis_hash() {
        let config = ChainConfig::mainnet();
        let expected: B256 = "0xf88529d4ab262c0f4d042e9d8d3f2472848eaafe1a9b7213f57617eb40a9f9e0"
            .parse()
            .unwrap();
        assert_eq!(
            config.known_genesis_hash(),
            Some(expected),
            "mainnet genesis hash must match rskj GenesisHashesTest"
        );
    }

    /// Ported from rskj GenesisHashesTest: verify known testnet genesis hash.
    #[test]
    fn rskj_known_testnet_genesis_hash() {
        let config = ChainConfig::testnet();
        let expected: B256 = "0xcabb7fbe88cd6d922042a32ffc08ce8b1fbb37d650b9d4e7dbfe2a7469adfa42"
            .parse()
            .unwrap();
        assert_eq!(
            config.known_genesis_hash(),
            Some(expected),
            "testnet genesis hash must match rskj GenesisHashesTest"
        );
    }
}
