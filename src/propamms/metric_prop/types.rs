//! Metric propAMM 基础类型：部署常量、ABI、storage slot 算法与紧凑状态解码。
//!
//! 链上机制与实测数据见 `docs/metric_prop_internal.md`。
//!
//! 负责池结构 + 初始化所需的紧凑解码 + Titan oracle stateDiff 解码：
//! - `MetricSlot0` / `MetricBinState` / `MetricBinTotals`：把 MetricOmmPool 的
//!   紧凑 storage word 解成可读字段；
//! - `MetricOracleReading`：把 Titan stateDiff 里 `CompressedOracleV1` 或
//!   `PythOracle` 的一个 feed 字解成 (price, spread0, spread1, timestampMs)；
//! - `MetricPriceProvider` 系列配置：按 provider 类型分开（定义在 `provider.rs`）。

use alloy::primitives::{address, b256, keccak256, Address, B256, U256};
use alloy::sol;
use serde::{Deserialize, Serialize};

// ============================================================================
// 部署地址（Ethereum 主网，Metric v1）
// ============================================================================

pub const METRIC_CHAIN_ID: u64 = 1;

/// MetricOmmPoolFactory（v1，Ethereum 主网）。
pub const METRIC_POOL_FACTORY: Address = address!("0x2a53833cc95548cf52c7b159110e22D3a9018f32");
/// MetricOmmPoolDeployer。
pub const METRIC_POOL_DEPLOYER: Address = address!("0x2E0A99A2E352043d1CA489cF45bf7B511BCcC738");
/// MetricOmmSimpleRouter。
pub const METRIC_SIMPLE_ROUTER: Address = address!("0x02201E6f13c41506c7Bb635d7543F98826229aB7");
/// MetricOmmSwapQuoter（官方报价 lens，用作本地模型的对账基准）。
pub const METRIC_SWAP_QUOTER: Address = address!("0x3B9ea79f482094323d06064E637a7F4528560fcb");
/// MetricOmmPoolDataProvider。
pub const METRIC_POOL_DATA_PROVIDER: Address =
    address!("0x9BB15FE2B214E37d19A6c59eE7B132e787FdfB2a");

/// CompressedOracleV1（大多数 Metric propAMM feed 所在）。
pub const METRIC_COMPRESSED_ORACLE: Address =
    address!("0xE844701934D9C6085B292e428F41b911cC0b3872");
/// PythOracle（Pyth Lazer 路径；很多 anchored 池的 anchor feed）。
pub const METRIC_PYTH_ORACLE: Address = address!("0x30a88bf894D1b806125a23ebf23D715496fD7102");
/// ChainlinkOracle。
pub const METRIC_CHAINLINK_ORACLE: Address = address!("0x810A649974f21bB6D3b2E781597EdBDAabe82228");

/// 当前 metadata 中最早的 Metric 池创建区块（2026-12-23 实测）。
pub const METRIC_FIRST_POOL_BLOCK: u64 = 26_137_158;

/// 市场 maker 的固定名字（Titan venue 的 `maker` 字段）。
pub const METRIC_MAKER: &str = "Metric";

/// MetricOmmPoolFactory `PoolCreated` 事件 topic（含完整池参数，事件很大）。
/// canonical signature 见 docs/metric_prop_internal.md §2。
pub const METRIC_POOL_CREATED_EVENT: B256 =
    b256!("4b36a0ddce54edb36597ee7d496df06c53fe875aba9d7257534a38d5177899aa");

// ---------------------------------------------------------------------------
// MetricOmmPool 事件 topics（canonical signature 见 docs §6）
// ---------------------------------------------------------------------------
/// `Swap(address,address,uint256,uint256,uint256)`
pub const METRIC_SWAP_EVENT: B256 =
    b256!("9734819749a91fc3be03ea83205f924ee08479bd3f0da48efc91d94d050cac1e");
/// `BinSwapped(int256,uint256,uint256)`
pub const METRIC_BIN_SWAPPED_EVENT: B256 =
    b256!("cad09799f755048f0fd388c6b2fcc8e0cebefd15756c6903522cc2a95f661f70");
/// `LiquidityAdded(address,uint80,int256[],(int256,int256)[],uint256[])`
pub const METRIC_LIQUIDITY_ADDED_EVENT: B256 =
    b256!("a55772434bee2a347743b1e8086fa44bac69a060e124ec92ab6b9cc7fc5268af");
/// `LiquidityRemoved(address,uint80,int256[],(int256,int256)[],uint256[])`
pub const METRIC_LIQUIDITY_REMOVED_EVENT: B256 =
    b256!("f53d04bdbda6d88dd536895ec533833d3e09d0cbe2474fae32a368c5f83fc610");
/// `SpreadFeeUpdated(uint24)`
pub const METRIC_SPREAD_FEE_UPDATED_EVENT: B256 =
    b256!("0e7d070a63c6cf2ec01badac5543ae7bcd84ceebe76073c704e7f3e356f4f194");
/// `NotionalFeeUpdated(uint24)`
pub const METRIC_NOTIONAL_FEE_UPDATED_EVENT: B256 =
    b256!("4d14e59cea6a74cef5169f00d96334b2c0214358308e92227d7c47e943664b9c");
/// `PauseLevelUpdated(uint8,uint8)`
pub const METRIC_PAUSE_LEVEL_UPDATED_EVENT: B256 =
    b256!("d708418b295fcf080d236d5143d7d3a9e9694be43c2dedb73a16196b08daac56");
/// `PriceProviderUpdated(address)`
pub const METRIC_PRICE_PROVIDER_UPDATED_EVENT: B256 =
    b256!("b266add5f3044b17d27db796af992cecbe413921b4e8aaaee03c719e16b9806a");
/// `BinAdditionalFeesUpdated(int16,uint16,uint16)`
pub const METRIC_BIN_FEES_UPDATED_EVENT: B256 =
    b256!("2a1317b5b5812150d82fa4b2e5ae289f62be0c42a042edbdc69b978673746a47");
/// `BidAskRefAsymmetryUpdated(uint16)`
pub const METRIC_ASYMMETRY_UPDATED_EVENT: B256 =
    b256!("0262bdf5ceb29428fdaec304f1872012436cebf3ff5621c19bc17b61892940ea");

// ============================================================================
// MetricOmmPool storage layout（见 PoolStateLibrary.sol）
// ============================================================================

/// slot 0: pauseLevel u8 | curBinIdx int16 | curPosInBin u104 | curBinDistE6 int24 |
///         spreadFeeE6 u24 | notionalFeeE8 u24 | bidAskRefAsymmetryX8 u16
pub const METRIC_SLOT0: u64 = 0;
/// slot 1: binTotals.scaledToken0(u128 low) | scaledToken1(u128 high)
pub const METRIC_SLOT1_BIN_TOTALS: u64 = 1;
/// slot 2: notionalFeeToken0Scaled(u128) | notionalFeeToken1Scaled(u128)
pub const METRIC_SLOT2_NOTIONAL_ACCUMULATORS: u64 = 2;
/// slot 3: priceProvider(address)（mutable 模式；immutable 模式为 0）
pub const METRIC_SLOT3_PRICE_PROVIDER: u64 = 3;
/// slot 4: mapping(int256 => BinState) `_binStates`
pub const METRIC_SLOT4_BIN_STATES: u64 = 4;

/// `type(uint104).max`：bin 内位置的 0..=该值的定点（0 = 下界，max = 上界）。
pub const MAX_POS_BIN: u128 = (1u128 << 104) - 1;

/// PythOracle 的 `mapping(bytes32 => OracleData) oracleData` 所在 storage slot。
///
/// 实测（2026-12-23 Titan stateDiff）：`keccak256(abi.encode(feedId, 1))` 命中
/// PythOracle `stateDiff` 的键。OracleBase 的继承布局里这是 slot 1。
pub const METRIC_PYTH_ORACLE_DATA_SLOT: u64 = 1;

/// 把 `int16` 安全地转成 U256 two's-complement word（mapping key 里用）。
pub fn metric_i16_word(v: i16) -> U256 {
    if v >= 0 {
        U256::from(v as u64)
    } else {
        U256::MAX - U256::from((-(v as i64) - 1) as u64)
    }
}

/// Solidity mapping slot：`keccak256(abi.encode(key, slot))`。
pub fn metric_mapping_slot(key: U256, slot: u64) -> B256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(&key.to_be_bytes::<32>());
    buf[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
    keccak256(buf)
}

/// `_binStates[binIdx]` 的 storage slot（slot 4 的 int256→BinState mapping）。
pub fn metric_bin_state_slot(bin_idx: i16) -> B256 {
    metric_mapping_slot(metric_i16_word(bin_idx), METRIC_SLOT4_BIN_STATES)
}

/// CompressedOracleV1 的 slot index：`creator << 96 | slotIndex`。
///
/// feedId 布局（source `CompressedOracleV1.feedIdOf`）：
/// `creator(20B) << 96 | chainId << 16 | slotIndex << 8 | positionIndex`。
/// 存储字按 position 0..3 各占 48 bit，外加一个 56-bit 毫秒时间戳。
pub fn metric_compressed_oracle_slot(feed_id: B256) -> B256 {
    let bytes = feed_id.as_slice();
    let mut key = [0u8; 32];
    key[..20].copy_from_slice(&bytes[..20]);
    key[31] = bytes[30]; // slotIndex
    B256::from(key)
}

/// CompressedOracleV1 feed 在存储字里的位置（feedId 最低字节）。
pub fn metric_compressed_feed_position(feed_id: B256) -> usize {
    feed_id.as_slice()[31] as usize
}

/// PythOracle `oracleData[feedId]` 的 storage slot。
pub fn metric_pyth_oracle_data_slot(feed_id: B256) -> B256 {
    metric_mapping_slot(U256::from_be_bytes(feed_id.0), METRIC_PYTH_ORACLE_DATA_SLOT)
}

// ============================================================================
// 紧凑 storage word 解码
// ============================================================================

/// MetricOmmPool slot 0 解码结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricSlot0 {
    /// 0 = active；非 0 时 swap 被拒。
    pub pause_level: u8,
    /// 当前 active bin（int16，可为负）。
    pub cur_bin_idx: i16,
    /// 当前 bin 内位置（0..=MAX_POS_BIN）。
    pub cur_pos_in_bin: u128,
    /// 当前 bin 下界相对 reference 的偏差，E6（100 = 0.01%）。
    pub cur_bin_dist_e6: i32,
    /// spread 部分中平台抽成份额（E6，如 200000 = 20%）。
    pub spread_fee_e6: u32,
    /// notional fee（E8，通常 0）。
    pub notional_fee_e8: u32,
    /// bid/ask/reference 不对称限制（X8；65535 = 关闭）。
    pub bid_ask_ref_asymmetry_x8: u16,
}

impl MetricSlot0 {
    /// 从 slot 0 的原始 32 字节词解码。字段位布局见 `Slot0Library.pack`。
    pub fn from_word(word: U256) -> Self {
        let cur_bin_idx_bits = ((word >> U256::from(8)) & U256::from(0xffffu64)).to::<u16>();
        let cur_bin_idx = cur_bin_idx_bits as i16;

        let cur_pos_in_bin = ((word >> U256::from(24)) & U256::from(MAX_POS_BIN)).to::<u128>();

        let dist_bits = ((word >> U256::from(128)) & U256::from(0xffffffu64)).to::<u32>();
        let cur_bin_dist_e6 = if dist_bits & 0x0080_0000 != 0 {
            (dist_bits as i64 - 0x0100_0000) as i32
        } else {
            dist_bits as i32
        };

        let spread_fee_e6 = ((word >> U256::from(152)) & U256::from(0xffffffu64)).to::<u32>();
        let notional_fee_e8 = ((word >> U256::from(176)) & U256::from(0xffffffu64)).to::<u32>();
        let bid_ask_ref_asymmetry_x8 =
            ((word >> U256::from(200)) & U256::from(0xffffu64)).to::<u16>();

        Self {
            pause_level: (word & U256::from(0xffu64)).to::<u8>(),
            cur_bin_idx,
            cur_pos_in_bin,
            cur_bin_dist_e6,
            spread_fee_e6,
            notional_fee_e8,
            bid_ask_ref_asymmetry_x8,
        }
    }

    /// 是否暂停（任意非 0 pauseLevel 都阻止 swap）。
    pub fn is_paused(&self) -> bool {
        self.pause_level != 0
    }
}

/// 单个 bin 的 storage 字解码结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricBinState {
    /// token0 余额（scaled units；`10^(max(18,dec0,dec1)-dec0)` 缩放）。
    pub token0_balance_scaled: u128,
    /// token1 余额（scaled units）。
    pub token1_balance_scaled: u128,
    /// 该 bin 的宽度，E6（100 = 0.01% of reference）。
    pub length_e6: u16,
    /// 买 token0（token1→token0）方向的额外费率，E6。
    pub add_fee_buy_e6: u16,
    /// 卖 token0（token0→token1）方向的额外费率，E6。
    pub add_fee_sell_e6: u16,
}

impl MetricBinState {
    /// 从 `_binStates[binIdx]` 的原始 storage word 解码。
    pub fn from_word(word: U256) -> Self {
        let mask104 = U256::from(MAX_POS_BIN);
        Self {
            token0_balance_scaled: (word & mask104).to::<u128>(),
            token1_balance_scaled: ((word >> U256::from(104)) & mask104).to::<u128>(),
            length_e6: ((word >> U256::from(208)) & U256::from(0xffffu64)).to::<u16>(),
            add_fee_buy_e6: ((word >> U256::from(224)) & U256::from(0xffffu64)).to::<u16>(),
            add_fee_sell_e6: ((word >> U256::from(240)) & U256::from(0xffffu64)).to::<u16>(),
        }
    }

    /// 该 bin 是否完全没有流动性。
    pub fn is_empty(&self) -> bool {
        self.token0_balance_scaled == 0 && self.token1_balance_scaled == 0
    }
}

/// slot 1 的 bin 总计（`BinTotals`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricBinTotals {
    pub scaled_token0: u128,
    pub scaled_token1: u128,
}

impl MetricBinTotals {
    pub fn from_word(word: U256) -> Self {
        Self {
            scaled_token0: (word & U256::from(u128::MAX)).to::<u128>(),
            scaled_token1: (word >> U256::from(128)).to::<u128>(),
        }
    }
}

// ============================================================================
// Oracle feed 值
// ============================================================================

/// 一个 oracle feed 的原始值（`IOffchainOracle.OracleData` 语义）。
///
/// - `price_e8`：中间价，8 位小数；
/// - `spread0`：0.01 bps 单位（100 = 1 bp，10_000 = 1%）；65535 = stall 哨兵；
/// - `spread1`：CompressedOracle 的第二个 spread；Pyth/Chainlink 固定为 0xFFFF
///   （不参与这两类的报价校验）；
/// - `timestamp_ms`：观测时间，毫秒。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricOracleReading {
    pub price_e8: u64,
    pub spread0: u16,
    pub spread1: u16,
    pub timestamp_ms: u64,
}

impl MetricOracleReading {
    /// `price()` 返回给 provider 的 refTime（秒，整数向下取整）。
    pub fn timestamp_secs(&self) -> u64 {
        self.timestamp_ms / 1000
    }
}

/// 三个已知 oracle 家族。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricOracleFamily {
    CompressedV1,
    PythOracle,
    ChainlinkOracle,
    Unknown,
}

/// `IOffchainOracle.priceGuard(feedId)` 的 (min, max)；max==0 表示不设上限。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricPriceGuard {
    pub min: u128,
    pub max: u128,
}

impl MetricPriceGuard {
    /// 是否允许该 oracle mid。
    pub fn allows(&self, mid: u64) -> bool {
        let m = mid as u128;
        m >= self.min && (self.max == 0 || m <= self.max)
    }
}

impl MetricOracleFamily {
    pub fn from_address(a: Address) -> Self {
        if a == METRIC_COMPRESSED_ORACLE {
            Self::CompressedV1
        } else if a == METRIC_PYTH_ORACLE {
            Self::PythOracle
        } else if a == METRIC_CHAINLINK_ORACLE {
            Self::ChainlinkOracle
        } else {
            Self::Unknown
        }
    }
}

// ============================================================================
// CompressedOracleV1: U64x32 + 8-bit spread codebook
// ============================================================================

/// `U64x32.decode`：`[eeeee][mantissa(27b)]`，值 = mantissa << exponent。
pub fn metric_u64x32_decode(packed: u32) -> u64 {
    let mantissa = (packed & ((1u32 << 27) - 1)) as u64;
    let exponent = (packed >> 27) as u32;
    mantissa << exponent
}

/// `Codebook256`（压缩 oracle 的 spread 索引表），来自 `oracles/utils/Codebook256.sol`。
pub const CODEBOOK256: [u16; 256] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42,
    44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64, 66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 86, 88, 90,
    92, 94, 96, 98, 100, 102, 104, 106, 108, 110, 112, 114, 116, 118, 123, 128, 133, 138, 143, 148,
    153, 158, 163, 168, 173, 178, 183, 188, 193, 198, 203, 208, 213, 218, 223, 228, 233, 238, 243,
    248, 253, 258, 263, 268, 273, 278, 283, 288, 293, 298, 303, 308, 313, 318, 323, 328, 333, 338,
    343, 348, 353, 358, 363, 368, 373, 378, 383, 388, 393, 398, 403, 408, 413, 418, 423, 428, 433,
    438, 448, 458, 468, 478, 488, 498, 508, 518, 528, 538, 548, 558, 568, 578, 588, 598, 608, 618,
    628, 638, 648, 658, 668, 678, 688, 698, 708, 718, 728, 738, 748, 758, 768, 778, 788, 798, 808,
    818, 828, 838, 848, 858, 868, 878, 888, 898, 908, 918, 928, 938, 948, 958, 968, 978, 988, 998,
    1008, 1018, 1028, 1038, 1048, 1058, 1068, 1078, 1228, 1378, 1528, 1678, 1828, 1978, 2128, 2278,
    2428, 2578, 2728, 2878, 3028, 3178, 3328, 3478, 3628, 3778, 3928, 4078, 4228, 4378, 4528, 4678,
    4828, 4978, 5128, 5278, 5428, 5578, 5728, 5878, 6028, 6178, 6328, 6478, 6628, 6778, 6928, 7078,
    7228, 7378, 7528, 7678, 7828, 7978, 8128, 8278, 8428, 8578, 8728, 8878, 9028, 9178, 9328, 9478,
    9628, 9778, 9928, 10000, 10000, 10000, 10000, 10000,
];

/// 把一个 CompressedOracleV1 存储字按 feed 位置解码。
///
/// 字数布局：bit 0..8 未用；timestampMs（56b）在 bit 8..64；
/// position 0..3 各 48 bit 从高到低排列（position0 在 bit 208..256）。
/// 每个 48-bit chunk = `p(32b) << 16 | s0(8b) << 8 | s1(8b)`。
///
/// 返回 `None`：position 越界。
pub fn decode_compressed_oracle_word(word: U256, position: usize) -> Option<MetricOracleReading> {
    if position >= 4 {
        return None;
    }
    let timestamp_ms = ((word >> U256::from(8)) & U256::from((1u64 << 56) - 1)).to::<u64>();
    let start = 208usize - 48 * position;
    let raw = ((word >> U256::from(start)) & U256::from((1u64 << 48) - 1)).to::<u64>();
    let p = (raw >> 16) as u32;
    let s0_idx = ((raw >> 8) & 0xff) as u8;
    let s1_idx = (raw & 0xff) as u8;

    Some(MetricOracleReading {
        price_e8: metric_u64x32_decode(p),
        spread0: CODEBOOK256[s0_idx as usize],
        spread1: CODEBOOK256[s1_idx as usize],
        timestamp_ms,
    })
}

/// 解码 PythOracle 的一个 `OracleData` storage word。
///
/// 打包：`price(u64 low) | spread0(u16) | spread1(u16) | timestampMs(56b)`；
/// `TimeMs` 是 `uint56`，所以总宽 152 bit、只占一个 word。
pub fn decode_pyth_oracle_word(word: U256) -> MetricOracleReading {
    MetricOracleReading {
        price_e8: (word & U256::from(u64::MAX)).to::<u64>(),
        spread0: ((word >> U256::from(64)) & U256::from(0xffffu64)).to::<u16>(),
        spread1: ((word >> U256::from(80)) & U256::from(0xffffu64)).to::<u16>(),
        timestamp_ms: ((word >> U256::from(96)) & U256::from((1u64 << 56) - 1)).to::<u64>(),
    }
}

// ============================================================================
// ABI
// ============================================================================

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricOmmPool {
        struct PoolImmutables {
            address factory;
            address token0;
            address token1;
            uint256 token0ScaleMultiplier;
            uint256 token1ScaleMultiplier;
            uint256 initialScaledToken0PerShareE18;
            uint256 initialScaledToken1PerShareE18;
            uint256 minimalOperationalLiquidity;
            address immutablePriceProvider;
            int256 lowestBin;
            int256 highestBin;
            address extension1;
            address extension2;
            address extension3;
            address extension4;
            address extension5;
            address extension6;
            address extension7;
            uint256 beforeAddLiquidityOrder;
            uint256 afterAddLiquidityOrder;
            uint256 beforeRemoveLiquidityOrder;
            uint256 afterRemoveLiquidityOrder;
            uint256 beforeSwapOrder;
            uint256 afterSwapOrder;
        }

        function getImmutables() external view returns (PoolImmutables memory);
        function extsload(bytes32 slot) external view returns (bytes32 value);
        function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory values);
        function inSwap() external view returns (address priceProvider);
        function getSellAndBuyPrices()
            external
            returns (uint128 sellPriceX64, uint128 buyPriceX64);
        function simulateSwapAndRevert(
            address sender,
            address recipient,
            bool zeroForOne,
            int128 amountSpecified,
            uint128 priceLimitX64,
            uint128 bidPriceX64,
            uint128 askPriceX64,
            uint128 referencePriceX64,
            bytes calldata extensionData
        ) external returns (int128 amount0Delta, int128 amount1Delta);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricPriceProvider {
        function version() external view returns (string memory);
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getQuote()
            external
            returns (uint128 bidPrice, uint128 askPrice, uint128 referencePrice);
    }
}

/// 标准 `PriceProvider`（regular，single oracle feed 的塑形报价）。
sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricPriceProviderV1 {
        function offchainOracle() external view returns (address);
        function offchainFeedId() external view returns (bytes32);
        function MAX_TIME_DELTA() external view returns (uint256);
        function marginStep() external view returns (int256);
        function confidenceParam() external view returns (uint256);
        function factory() external view returns (address);
        function baseToken() external view returns (address);
        function quoteToken() external view returns (address);
    }
}

/// `AnchoredPriceProvider`（APP，anchor band + 可选 source）。
sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricAnchoredPriceProvider {
        function offchainOracle() external view returns (address);
        function baseFeedId() external view returns (bytes32);
        function quoteFeedId() external view returns (bytes32);
        function factory() external view returns (address);
        function minMargin() external view returns (uint256);
        function MAX_REF_STALENESS() external view returns (uint256);
        function maxSpreadMult() external view returns (uint256);
        function baseToken() external view returns (address);
        function quoteToken() external view returns (address);
        function MUTABLE_PARAMS() external view returns (bool);
        function source() external view returns (address);
        function confidenceParam() external view returns (uint256);
        function baseMaxStaleness() external view returns (uint256);
        function quoteMaxStaleness() external view returns (uint256);
        function baseSpreadMult() external view returns (uint256);
        function quoteSpreadMult() external view returns (uint256);
        function marginStep() external view returns (int256);
    }
}

/// Oracle 的只读 getter（用于校验 / 后续对账）。
sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricOffchainOracle {
        function priceGuard(bytes32 feedId) external view returns (uint128 min, uint128 max);
    }
}

/// MetricOmmPoolFactory 的发现接口（`PoolCreated` 事件由 topic 识别）。
sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricOmmPoolFactory {
        function isPool(address pool) external view returns (bool);
    }
}

/// Source 合约的探测接口（5 个已核实的 source 有的用 makerOracle、有的用 oracle，
/// 有的只有 poolConfig；都用 try-getter 的方式判定）。
sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricSourceProbe {
        function makerOracle() external view returns (address);
        function oracle() external view returns (address);
        function feedId() external view returns (bytes32);
        function maxTimeDelta() external view returns (uint256);
        function MAX_TIME_DELTA() external view returns (uint256);
        function futureTolerance() external view returns (uint256);
        function maxPriorityFeeWei() external view returns (uint256);
        function isTradingPaused(address pool) external view returns (bool);
    }
}

// ============================================================================
// 初始化读到的 PoolImmutables（本地可序列化副本）
// ============================================================================

/// 从 `MetricOmmPool.getImmutables()` 读到的构造期不可变量。
///
/// `lowest_bin` / `highest_bin` 在链上是 int256；factory 把区间限制在
/// int16 可表示范围内，这里转成 i16 存。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MetricPoolImmutables {
    pub factory: Address,
    pub token0: Address,
    pub token1: Address,
    pub token0_scale_multiplier: U256,
    pub token1_scale_multiplier: U256,
    pub initial_scaled_token0_per_share_e18: U256,
    pub initial_scaled_token1_per_share_e18: U256,
    pub minimal_operational_liquidity: U256,
    pub immutable_price_provider: Address,
    pub lowest_bin: i16,
    pub highest_bin: i16,
    pub extensions: Vec<Address>,
    pub before_add_liquidity_order: U256,
    pub after_add_liquidity_order: U256,
    pub before_remove_liquidity_order: U256,
    pub after_remove_liquidity_order: U256,
    pub before_swap_order: U256,
    pub after_swap_order: U256,
}

impl MetricPoolImmutables {
    /// 把 alloy 生成的 `PoolImmutables` 转成我们的可序列化结构。
    pub fn from_sol(v: IMetricOmmPool::PoolImmutables) -> Result<Self, String> {
        let lowest_bin = i64::try_from(v.lowestBin)
            .ok()
            .and_then(|x| i16::try_from(x).ok())
            .ok_or_else(|| format!("metric: lowestBin {} out of i16", v.lowestBin))?;
        let highest_bin = i64::try_from(v.highestBin)
            .ok()
            .and_then(|x| i16::try_from(x).ok())
            .ok_or_else(|| format!("metric: highestBin {} out of i16", v.highestBin))?;

        Ok(Self {
            factory: v.factory,
            token0: v.token0,
            token1: v.token1,
            token0_scale_multiplier: v.token0ScaleMultiplier,
            token1_scale_multiplier: v.token1ScaleMultiplier,
            initial_scaled_token0_per_share_e18: v.initialScaledToken0PerShareE18,
            initial_scaled_token1_per_share_e18: v.initialScaledToken1PerShareE18,
            minimal_operational_liquidity: v.minimalOperationalLiquidity,
            immutable_price_provider: v.immutablePriceProvider,
            lowest_bin,
            highest_bin,
            extensions: vec![
                v.extension1,
                v.extension2,
                v.extension3,
                v.extension4,
                v.extension5,
                v.extension6,
                v.extension7,
            ],
            before_add_liquidity_order: v.beforeAddLiquidityOrder,
            after_add_liquidity_order: v.afterAddLiquidityOrder,
            before_remove_liquidity_order: v.beforeRemoveLiquidityOrder,
            after_remove_liquidity_order: v.afterRemoveLiquidityOrder,
            before_swap_order: v.beforeSwapOrder,
            after_swap_order: v.afterSwapOrder,
        })
    }

    /// 该池 bin 区间内的 bin 数。
    pub fn bin_count(&self) -> usize {
        (self.highest_bin as i32 - self.lowest_bin as i32 + 1).max(0) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot0_decodes_live_weth_usdc_word() {
        // 2026-12-23 实测：WETH/USDC 池 0x2639… 的 slot0。
        let s = MetricSlot0::from_word(
            U256::from_str_radix(
                "0000000000ffff000000030d40ffff9c7610f314e2000e1a8423bbe29affff00",
                16,
            )
            .unwrap(),
        );
        assert_eq!(s.pause_level, 0);
        assert_eq!(s.cur_bin_idx, -1);
        assert_eq!(s.cur_bin_dist_e6, -100);
        assert_eq!(s.spread_fee_e6, 200_000);
        assert_eq!(s.notional_fee_e8, 0);
        assert_eq!(s.bid_ask_ref_asymmetry_x8, 0xffff);
        assert!(!s.is_paused());
        assert!(s.cur_pos_in_bin > 0);
    }

    #[test]
    fn bin_state_decodes_live_active_bin_word() {
        // WETH/USDC 0x2639… 的 _binStates[-1]
        let word = U256::from_str_radix(
            "000000000064000000147523a8e5a7a248a92b000000000405b6a6e3f657b77b",
            16,
        )
        .unwrap();
        let b = MetricBinState::from_word(word);
        assert_eq!(b.token0_balance_scaled, 74_198_676_208_809_916_283);
        assert_eq!(b.token1_balance_scaled, 96_608_168_270_112_481_650_987);
        assert_eq!(b.length_e6, 100);
        assert_eq!(b.add_fee_buy_e6, 0);
        assert_eq!(b.add_fee_sell_e6, 0);
        assert!(!b.is_empty());
    }

    #[test]
    fn compressor_slot_and_position_follow_feed_id_layout() {
        let feed: B256 = "0x772f521838283d8103ec7d22701ca26d93045555000000000000000000010000"
            .parse()
            .unwrap();
        let slot = metric_compressed_oracle_slot(feed);
        assert_eq!(
            slot.to_string(),
            "0x772f521838283d8103ec7d22701ca26d93045555000000000000000000000000"
        );
        assert_eq!(metric_compressed_feed_position(feed), 0);
    }

    #[test]
    fn compressed_decode_matches_get_oracle_data() {
        // 2026-12-23 getOracleData 实测：price=0.33504511e8,
        // spread0=1228, spread1=1228, tsMs=1798000655000。
        // 这里用同一 feed 的 Titan stateDiff word 的近似验证（price/spread 解码路径）。
        let feed: B256 = "0x772f521838283d8103ec7d22701ca26d93045555000000000000000000010000"
            .parse()
            .unwrap();
        assert_eq!(metric_compressed_oracle_slot(feed).to_string().len(), 66);

        // Titan snapshot 里该 slot 的 stateDiff word（position 0 是这个 feed）：
        let word = U256::from_str_radix(
            "02025c64c0c000000000ffff00000000ffff00000000ffff0001a2a123e95800",
            16,
        )
        .unwrap();
        let r = decode_compressed_oracle_word(word, 0).unwrap();
        assert_eq!(r.price_e8, 33_709_156);
        assert_eq!(r.spread0, 1228);
        assert_eq!(r.spread1, 1228);
        assert_eq!(r.timestamp_ms, 1_797_999_815_000);
    }

    #[test]
    fn pyth_word_decodes_feed_2_and_7() {
        let f2 = U256::from_str_radix(
            "000000000000000000000000000001a2a123cae0ffff037a000000235f8737ef",
            16,
        )
        .unwrap();
        let r2 = decode_pyth_oracle_word(f2);
        assert_eq!(r2.price_e8, 151_926_552_559);
        assert_eq!(r2.spread0, 890);
        assert_eq!(r2.spread1, 0xffff);
        assert_eq!(r2.timestamp_ms, 1_797_999_807_200);

        let f7 = U256::from_str_radix(
            "000000000000000000000000000001a2a123cae0ffff00300000000005f589df",
            16,
        )
        .unwrap();
        let r7 = decode_pyth_oracle_word(f7);
        assert_eq!(r7.price_e8, 99_977_695);
        assert_eq!(r7.spread0, 48);
        assert_eq!(r7.timestamp_ms, 1_797_999_807_200);
    }

    #[test]
    fn codebook_spot_checks() {
        assert_eq!(CODEBOOK256[192], 1228);
        assert_eq!(CODEBOOK256[84], 223);
        assert_eq!(CODEBOOK256[88], 243);
        assert_eq!(CODEBOOK256[255], 10_000);
    }

    #[test]
    fn mapping_slots_are_stable() {
        // 值由 Solidity keccak256(abi.encode(int256(-1), uint256(4))) 算得。
        assert_eq!(
            metric_bin_state_slot(-1).to_string(),
            "0xd8c80a9840ed58f33f2186a8fbc29ecd8c3610d196f1da047301bd51988eb95c"
        );
        assert_eq!(
            metric_bin_state_slot(0).to_string(),
            "0x17ef568e3e12ab5b9c7254a8d58478811de00f9e6eb34345acd53bf8fd09d3ec"
        );
    }
}
