//! Fermi propAMM 类型定义：部署地址、合约 ABI、PairParams/lane 结构、事件签名。
//!
//! 链上事实与数据结构说明见 `docs/fermi_prop/internal.md`（长期维护必读）。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

// ============================================================================
// 部署地址（Ethereum 主网，Titan v2 / 当前 Fermi 生产部署）
// ============================================================================

/// Fermi 链 ID（Ethereum 主网）。
pub const FERMI_CHAIN_ID: u64 = 1;
/// Fermi Oracle / pricing engine：pair 管理、lane 存储、quote 核心。
/// 当前生产部署（Ethereum 主网，约 2026-11-12 部署）。
pub const FERMI_ORACLE_ADDRESS: Address = address!("0x10e1A2b624e14ac59426199E520320313a98b0bE");
/// Fermi Router / Titan v2 quote address：执行层与标准 quote/swap 入口。
pub const FERMI_ROUTER_ADDRESS: Address = address!("0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977");
/// trader vault：全部 8 个 pair 共享的流动性金库（未变更）。
pub const FERMI_VAULT_ADDRESS: Address = address!("0x585d44727129B9C69791B10238Ca605932938B4F");

// ---------------------------------------------------------------------------
// 历史 v1 部署（2026-08，仅保留用于测试/历史追溯；不得作为生产默认值，
// 也不得被当前 Titan v2 匹配逻辑依赖）。
// ---------------------------------------------------------------------------

/// v1 engine（历史）。
pub const FERMI_V1_ENGINE_ADDRESS: Address = address!("0x90f73fEA1Ee2Dc514d4dbAc0bfF7ff04b933767f");
/// v1 swapper（历史）。
pub const FERMI_V1_SWAPPER_ADDRESS: Address =
    address!("0xb1076fE3AB5e28005C7c323Bac5AC06a680d452e");
/// v1 IPropAMM wrapper（历史）。
pub const FERMI_V1_WRAPPER_ADDRESS: Address =
    address!("0x5979458912F80B96d30D4220af8E2e4925A33320");
/// v1 registry（历史）。
pub const FERMI_V1_REGISTRY_ADDRESS: Address =
    address!("0xDA7AFeEd01fe625cF15D187A19F94B45F00b8C5f");

/// Fermi 部署描述：当前生产架构只需要 Oracle / Router / vault。
///
/// 旧部署的 engine/swapper/wrapper/registry 字段不作为默认部署的一部分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FermiDeployment {
    /// Oracle / pricing engine 地址
    pub oracle: Address,
    /// Router / Titan quote address
    pub router: Address,
    /// 共享 trader vault
    pub vault: Address,
    /// 链 ID
    pub chain_id: u64,
    /// 部署/创建区块（StateSpace 扫描起点）
    pub creation_block: u64,
}

impl FermiDeployment {
    /// 当前 Ethereum 主网生产部署。
    pub fn mainnet(creation_block: u64) -> Self {
        Self {
            oracle: FERMI_ORACLE_ADDRESS,
            router: FERMI_ROUTER_ADDRESS,
            vault: FERMI_VAULT_ADDRESS,
            chain_id: FERMI_CHAIN_ID,
            creation_block,
        }
    }
}

impl Default for FermiDeployment {
    fn default() -> Self {
        Self::mainnet(0)
    }
}

/// 计算 Oracle 的"最后成交"记录槽。
///
/// 当前 Oracle 把 last-trade 记录放在存储槽 9 的嵌套映射：
/// `keccak256(abi.encode(sub_key, keccak256(abi.encode(laneIndex, 9))))`
/// - `sub_key = 0`：正向（token_a→token_b）路径；
/// - `sub_key = 1`：反向（token_b→token_a）路径。
///
/// 值布局仍为 `(last_trade_x << 64) | last_trade_block`（low 32 位 = 成交区块号）。
pub fn fermi_last_trade_slot(token_a: Address, token_b: Address, sub_key: u64) -> B256 {
    let lane = fermi_lane_index(token_a, token_b);
    let mut inner_input = [0u8; 64];
    inner_input[..32].copy_from_slice(lane.as_ref());
    inner_input[63] = 9; // 当前 Oracle 存储槽 9 的嵌套 mapping
    let inner = keccak256(inner_input);

    let mut input = [0u8; 64];
    // abi.encode(uint256(sub_key), inner)：外层 key = sub_key（0=正向 / 1=反向）。
    input[24..32].copy_from_slice(&sub_key.to_be_bytes());
    input[32..].copy_from_slice(inner.as_ref());
    keccak256(input)
}

/// 历史 v1 engine 的 last-trade 槽位公式（仅供 v1 历史测试）。
pub fn fermi_engine_last_trade_slot(token_a: Address, token_b: Address, sub_key: u64) -> B256 {
    let lane = fermi_lane_index(token_a, token_b);
    let mut inner_input = [0u8; 64];
    inner_input[..32].copy_from_slice(lane.as_ref());
    inner_input[63] = 7; // v1 engine 存储槽 7
    let inner = keccak256(inner_input);

    let mut input = [0u8; 64];
    input[24..32].copy_from_slice(&sub_key.to_be_bytes());
    input[32..].copy_from_slice(inner.as_ref());
    keccak256(input)
}

// ============================================================================
// 事件签名（keccak256 实测）
// ============================================================================

/// engine `PairRegistered(address indexed, address indexed)`
pub const FERMI_PAIR_REGISTERED_EVENT: B256 =
    b256!("04a8c4a40701c933bc98762acf207e7bb0cc55872b52944ea3f679bf9d41de81");
/// engine `PairUnregistered(address indexed, address indexed)`
pub const FERMI_PAIR_UNREGISTERED_EVENT: B256 =
    b256!("c76e5bce9803daa26e5f8b050cee416f8c094680f99b2c663a2ea44f0de5d546");
/// engine `PairActiveSet(address indexed, address indexed, bool active)`
pub const FERMI_PAIR_ACTIVE_SET_EVENT: B256 =
    b256!("c098775b03191ddef27a0b0b986b185483df93ec65834cfd5cefab841dc556a9");
/// wrapper `Swapped(address indexed sender, address indexed tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut, address recipient)`
pub const FERMI_SWAPPED_EVENT: B256 =
    b256!("1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");
/// ERC20 `Transfer(address indexed, address indexed, uint256)`（vault 余额对账）
pub const ERC20_TRANSFER_EVENT: B256 =
    b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

// ============================================================================
// 合约 ABI（alloy sol! 生成，供 init/quote/事件解码使用）
// ============================================================================

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IFermiEngine {
        struct TokenPair {
            address token0;
            address token1;
            bool active;
        }

        struct CurveSegment {
            int128 x;
            int128 y;
            int128 a;
            int128 b;
            int128 c;
            int128 d;
        }

        struct PairParams {
            uint128 a;
            uint16 b;
            uint128 c;
            uint128 d;
            uint128 e;
            uint16 f;
            uint128 g;
            uint128 h;
            CurveSegment[] c1;
            CurveSegment[] c2;
        }

        function getPairs() external view returns (TokenPair[] memory pairs);

        function getPairParams(address baseAsset, address quoteAsset)
            external
            view
            returns (PairParams memory p);

        function isActive(address baseAsset, address quoteAsset) external view returns (bool active);

        function traderVault() external view returns (address vault);

        function unlocked(address tokenIn, address tokenOut) external view returns (bool unlocked_);

        function quote(
            address tokenIn,
            address tokenOut,
            int256 amountSpecified,
            address sender
        ) external view returns (uint256 amountIn, uint256 amountOut);

        event PairRegistered(address indexed baseAsset, address indexed quoteAsset);

        event PairUnregistered(address indexed baseAsset, address indexed quoteAsset);

        event PairActiveSet(address indexed baseAsset, address indexed quoteAsset, bool active);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    GetFermiPropStateBatchRequest,
    "src/core/abi/GetFermiPropStateBatchRequest.json",
}

sol! {
    #[allow(missing_docs)]
    #[derive(Debug, PartialEq)]
    struct FermiBatchCurveSegment {
        int128 x;
        int128 y;
        int128 a;
        int128 b;
        int128 c;
        int128 d;
    }

    #[allow(missing_docs)]
    #[derive(Debug, PartialEq)]
    struct FermiBatchPairParams {
        uint128 a;
        uint16 b;
        uint128 c;
        uint128 d;
        uint128 e;
        uint16 f;
        uint128 g;
        uint128 h;
        FermiBatchCurveSegment[] c1;
        FermiBatchCurveSegment[] c2;
    }

    #[allow(missing_docs)]
    #[derive(Debug, PartialEq)]
    struct FermiBatchSnapshot {
        address oracle;
        address vault;
        FermiBatchPairParams[] params;
        bool[] active;
        uint8[] decimals_a;
        uint8[] decimals_b;
        uint256[] vault_balances_a;
        uint256[] vault_balances_b;
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IFermiSwapper {
        function quoteAmounts(address tokenIn, address tokenOut, int256 amountSpecified)
            external
            view
            returns (uint256 amountIn, uint256 amountOut);

        function getPairsWithStatus() external view returns (address[] memory, bool[] memory);

        function fermi() external view returns (address);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IFermiRegistry {
        function getState(uint256 laneIndex, uint32 minTimestamp, uint32 maxTimestamp)
            external
            view
            returns (uint32 updateTimestamp, uint8 flag, uint256 fairPriceE8);

        function updateState(
            address target,
            uint256 laneIndex,
            uint32 updateTimestamp,
            uint256[] slots
        ) external;

        struct Update {
            address target;
            address signer;
            uint256 laneIndex;
            uint32 updateTimestamp;
            uint256[] slots;
            bytes signature;
        }

        function batchUpdateStateWithSignature(Update[] updates) external;

        function isUpdater(address target, address updater) external view returns (bool);

        function MAX_UPDATE_AGE() external view returns (uint256);

        function MAX_UPDATE_LEAD_TIME() external view returns (uint256);

        event UpdaterAdded(address indexed target, address indexed updater);

        event UpdaterRemoved(address indexed target, address indexed updater);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IFermiWrapper {
        function quote(address tokenIn, address tokenOut, uint256 amountIn)
            external
            view
            returns (uint256 amountOut);

        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut)
            external
            view
            returns (uint256 amountIn);

        function isActive(address tokenIn, address tokenOut) external view returns (bool active);

        function getPairs() external view returns (address[] memory token0, address[] memory token1);

        event Swapped(
            address indexed sender,
            address indexed tokenIn,
            address indexed tokenOut,
            uint256 amountIn,
            uint256 amountOut,
            address recipient
        );
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IFermiERC20 {
        function balanceOf(address owner) external view returns (uint256 balance);

        function decimals() external view returns (uint8 decimals_);
    }
}

// ============================================================================
// 状态结构
// ============================================================================

/// PairParams 曲线段（engine `getPairParams` 返回的 c1/c2 元素）。
///
/// 每段为 (x1, x2, a, b, c, d)：本地 `x` 为区间上界、`y` 为下界（`y <= v <= x`）。
/// 当前 Oracle 的段内偏移计算为 `delta = c * p / 1e18 + d`，其中
/// `p = (v - y) * 1e18 / (x - y)`；`c` 是随区间插值的斜率项，`d` 是常数项。
/// c1 为正向数量曲线，c2 为失衡度曲线。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FermiCurveSegment {
    pub x: i128,
    pub y: i128,
    pub a: i128,
    pub b: i128,
    pub c: i128,
    pub d: i128,
}

/// Pair 曲线参数（engine `getPairParams(baseAsset, quoteAsset)`）。
///
/// 当前 Oracle 返回 8 个静态参数（旧的 v1 只有前 4 个）。已确认的当前语义：
/// - `a`：叠加到 c1 delta 的常数项（WBTC/cbBTC 系 = 5e17，WETH 系 = 0）
/// - `b`：c2 失衡度的目标比例，单位 1e-4（WETH/USDT = 6000，WBTC/USDT = 2000）
/// - `c`：c1 数量归一化分母 D（WETH 系 = 1.5e12，WBTC 系 = 1e12）
/// - `d`：与 `c` 同值（静态参数保留；当前 quote 由 c1/c2 段内 c/d 决定曲线）
/// - `e`：PB 价格带中心（与 fairPriceE8 同缩放）；
/// - `f`：PB 万分比容许带宽；报价必须满足
///   `e - e*f/10000 <= fairPriceE8 <= e + e*f/10000`
/// - `g`：价格修正 X 的全局下界（WETH/USDT = 6e17）
/// - `h`：X 的减法下界 `base - h`（WETH/USDT = 2e18）
/// - `c1`：数量分段曲线（7 段）
/// - `c2`：失衡度分段曲线（5 段）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FermiPairParams {
    pub a: u128,
    pub b: u16,
    pub c: u128,
    pub d: u128,
    pub e: u128,
    pub f: u16,
    pub g: u128,
    pub h: u128,
    pub c1: Vec<FermiCurveSegment>,
    pub c2: Vec<FermiCurveSegment>,
}

impl FermiPairParams {
    /// 从 alloy sol! 生成的 `IFermiEngine::PairParams` 转换。
    pub fn from_sol(p: IFermiEngine::PairParams) -> Self {
        Self {
            a: p.a,
            b: p.b,
            c: p.c,
            d: p.d,
            e: p.e,
            f: p.f,
            g: p.g,
            h: p.h,
            c1: p.c1.into_iter().map(FermiCurveSegment::from_sol).collect(),
            c2: p.c2.into_iter().map(FermiCurveSegment::from_sol).collect(),
        }
    }
}

impl FermiCurveSegment {
    /// getPairParams ABI 字段序 = `(x=下界, y=上界, a, b, c, d)`；本地曲线数学
    /// 按 `(x=上界, y=下界, c, d)` 解释，故只交换 x↔y。
    ///
    /// 当前 v2 Oracle 的段内 delta 为 `c * p / 1e18 + d`（`p` 为 0..1e18 的区间
    /// 插值比例），即 `c` 是插值项、`d` 是常数项；已用链上 `getPairParams` +
    /// quote 对拍确认。
    fn from_sol(s: IFermiEngine::CurveSegment) -> Self {
        Self {
            x: s.y,
            y: s.x,
            a: s.a,
            b: s.b,
            c: s.c,
            d: s.d,
        }
    }
}

/// 单个 pair 的实时 lane 状态（Titan v2 快照）。
///
/// 当前 Oracle 的 lane 不再打包在一个存储字里，而是：
/// - `+1` 槽：`fair_price_e8`
/// - `+2` 槽：meta，`b` / `a` / `update_block`（低 64 位）
/// - `+0` 槽：flag / active
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FermiLane {
    /// 该报价对应的执行区块号（Titan `blockNumber`）。当前 Oracle 的新鲜度检查
    /// 要求模拟块号与 update_block 对齐。
    pub update_block: u64,
    pub flag: u8,
    pub fair_price_e8: u64,
    /// lane meta 中随更新打包的 a 参数
    pub a: u64,
    /// lane meta 中随更新打包的 b 参数
    pub b: u16,
}

impl FermiLane {
    /// 历史 v1 lane 解码（高 32 位时间戳 / flag / 低 20 字节价格）。
    pub fn from_v1_slot_word(value: U256) -> Option<Self> {
        let update_timestamp = (value >> U256::from(224)).to::<u32>();
        let flag = ((value >> U256::from(216)) & U256::from(0xff)).to::<u8>();
        let mask = (U256::from(1) << U256::from(160)) - U256::from(1);
        let fair_price_e8 = (value & mask).to::<u64>();
        Some(Self {
            update_block: update_timestamp as u64,
            flag,
            fair_price_e8,
            a: 0,
            b: 0,
        })
    }

    /// 从当前 Oracle 的 `+1`(price) / `+2`(meta) 槽位值解码 lane。
    pub fn from_v2_slots(price_word: U256, meta_word: Option<U256>, flag: u8) -> Option<Self> {
        let fair_price_e8 = (price_word & U256::from(u64::MAX)).to::<u64>();
        let meta = meta_word.unwrap_or_default();
        let update_block = (meta & U256::from(u64::MAX)).to::<u64>();
        let a = ((meta >> U256::from(64)) & U256::from(u64::MAX)).to::<u64>();
        let b = ((meta >> U256::from(192)) & U256::from(u64::MAX)).to::<u64>() as u16;
        Some(Self {
            update_block,
            flag,
            fair_price_e8,
            a,
            b,
        })
    }
}

// ============================================================================
// lane 索引与虚拟地址
// ============================================================================

/// 历史 v1 的全局输出上限槽位：`keccak256(abi.encode(token, uint256(8)))`。
///
/// v1 engine 的 `maxOutput` 为 mapping(address => uint256) 存储于槽位 8。
/// 当前 Oracle 已把 maxOutput 放入全局 slot 10 的 mapping（见
/// [`fermi_oracle_max_output_slot`]），这里仅保留历史对照。
pub fn fermi_max_output_slot(token: Address) -> B256 {
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(token.as_ref());
    input[32..].copy_from_slice(&U256::from(8).to_be_bytes::<32>());
    keccak256(input)
}

/// 当前 Oracle 的 maxOutput mapping 槽位：`keccak256(abi.encode(token, uint256(10)))`。
///
/// 实测当前 Oracle 全局扫描 slot 10 得到：WETH=1e18、USDT/USDC=4e12、
/// WBTC/cbBTC=1e7。`quote` 用它做输入侧 IL 检查：
/// `vault(tokenIn) + amountIn > maxOutput[tokenIn]` → revert `IL`。
pub fn fermi_oracle_max_output_slot(token: Address) -> B256 {
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(token.as_ref());
    input[32..].copy_from_slice(&U256::from(10).to_be_bytes::<32>());
    keccak256(input)
}

/// 计算 lane 索引：`keccak256(abi.encode(tokenA, tokenB))`。
/// 地址按 ABI 编码左填充为 32 字节（与当前 Oracle 一致）。
pub fn fermi_lane_index(token_a: Address, token_b: Address) -> B256 {
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(token_a.as_ref());
    input[44..64].copy_from_slice(token_b.as_ref());
    keccak256(input)
}

/// 当前 Oracle 的 lane 结构基槽：`keccak256(abi.encode(lane_index, uint256(6)))`。
///
/// 当前 Oracle 使用 `mapping(bytes32 laneIndex => Lane)`，该 mapping 位于存储槽 6。
/// Lane 结构占用连续槽位：
/// - `base + 0`：flag / active
/// - `base + 1`：`fairPriceE8`
/// - `base + 2`：meta (`b` / `a` / `updateBlock`)
/// - `base + 3`：`(c, d)`
/// - `base + 4`：`(e, f)`
/// - `base + 5`：`(g, h)`
/// - `base + 6`：maxOutput（low128 = token_a，high128 = token_b）
/// - `base + 7/8`：token_a / token_b
/// - `base + 9/10`：c1 / c2 动态数组长度
///
/// 实测（2026-12）：8 个 pair 的 Titan `stateDiff` 槽位逐一命中。
pub fn fermi_oracle_lane_base_slot(token_a: Address, token_b: Address) -> U256 {
    let lane = fermi_lane_index(token_a, token_b);
    let mut input = [0u8; 64];
    input[..32].copy_from_slice(lane.as_ref());
    input[32..].copy_from_slice(&U256::from(6).to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(input).0)
}

/// 当前 Oracle lane 的 fair price 槽位（`base + 1`）。
pub fn fermi_oracle_price_slot(token_a: Address, token_b: Address) -> B256 {
    B256::from(fermi_oracle_lane_base_slot(token_a, token_b) + U256::from(1))
}

/// 当前 Oracle lane 的 meta 槽位（`base + 2`）。
pub fn fermi_oracle_meta_slot(token_a: Address, token_b: Address) -> B256 {
    B256::from(fermi_oracle_lane_base_slot(token_a, token_b) + U256::from(2))
}

/// 当前 Oracle lane 的 decimals scale 槽位（`base + 6`）：
/// high128 = `10^decimals_b`，low128 = `10^decimals_a`。
///
/// 实测值：WETH/USDT = `(1e6, 1e18)`，WBTC/USDT = `(1e6, 1e8)`，
/// USDC/USDT = `(1e6, 1e6)`。它不是 v1 的 maxOutput mapping。
pub fn fermi_oracle_decimals_slot(token_a: Address, token_b: Address) -> B256 {
    B256::from(fermi_oracle_lane_base_slot(token_a, token_b) + U256::from(6))
}

/// 历史 v1 registry lane 存储槽位：`keccak256(abi.encode(engine, lane_index))`。
///
/// registry（PrioUpdateRegistry）的 lane 状态槽 = 嵌套映射
/// `mapping(caller => mapping(bytes32 laneIndex => uint256))`：
/// 外层 key = 调用方（engine 地址；engine STATICCALL getState 时 msg.sender = engine），
/// 内层 key = laneIndex（`fermi_lane_index`）。
///
/// 仅用于 v1 历史测试/迁移对照；当前生产 Oracle 不再使用 registry。
pub fn fermi_registry_lane_slot(engine: Address, token_a: Address, token_b: Address) -> B256 {
    let lane = fermi_lane_index(token_a, token_b);
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(engine.as_ref());
    input[32..].copy_from_slice(lane.as_ref());
    keccak256(input)
}

/// 生成 Fermi 虚拟子池地址（StateSpace key）。
///
/// 先对 token 对按地址排序，再与 engine 一起做命名空间哈希：
/// 这样虚拟地址不受 `getPairs()` 的 base/quote 方向影响，与 poolindex
/// 落库的 `virtual_address` 保持一致；`token_a`/`token_b` 自身仍保留
/// base/quote 方向供 lane_index 和报价使用。
pub fn fermi_virtual_address(engine: Address, token_a: Address, token_b: Address) -> Address {
    let (token_a, token_b) = sorted_tokens(token_a, token_b);
    let digest = keccak256(("FermiProp", engine, token_a, token_b).abi_encode());
    Address::from_word(digest)
}

/// 有序 token 对（token0 < token1）。当前 v2 Oracle 的 `getPairs()` 保留
/// base/quote 报价方向，不保证地址有序；因此仅用于地址派生和拓扑索引。
pub fn sorted_tokens(token_a: Address, token_b: Address) -> (Address, Address) {
    if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_index_matches_abi_encode() {
        let a = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let b = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let idx = fermi_lane_index(a, b);
        // 与 keccak256(abi.encode(a, b)) 一致（独立验证）
        let expected = keccak256((a, b).abi_encode());
        assert_eq!(idx, expected);
        // 长度 32 字节
        assert_eq!(idx.len(), 32);
    }

    #[test]
    fn oracle_lane_base_matches_titan_v2_state_diff() {
        // 2026-12 实测：当前 Oracle 的 lane mapping 在存储槽 6：
        // base = keccak256(abi.encode(laneIndex, 6))；price=base+1，meta=base+2。
        let weth = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let usdc = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let usdt = address!("0xdac17f958d2ee523a2206206994597c13d831ec7");
        let wbtc = address!("0x2260fac5e5542a773aa44fbcfedf7c193bc2c599");
        let cbbtc = address!("0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf");
        let cases: [(Address, Address, &str); 6] = [
            (
                weth,
                usdt,
                "156b1d71de08fed89d0fce38008e2b9d03a8998077e394b20597ef3d148f5ebc",
            ),
            (
                usdc,
                usdt,
                "bb3ced3788a14d74a5ae4731b9cd3b1d86b85903bb5c31829df82a13ecb837f3",
            ),
            (
                wbtc,
                usdt,
                "7edcbfd13f488aa506084460af62070c2c56a0e4b660f321d2d0f3b89222c5b9",
            ),
            (
                cbbtc,
                usdc,
                "c797053e5a0169b17eb863d19d59b0c64eacb2d1c9094367abda4ce231f9ce8f",
            ),
            (
                cbbtc,
                usdt,
                "65fe15b825388fd9d47e46ca4feb06418ef702777cca27cd8f294355ee5a0f69",
            ),
            (
                wbtc,
                cbbtc,
                "3630322bca15d0e10882352d9f935afe6e059e759bc1320ab58b1db22945e3e3",
            ),
        ];
        for (a, b, slot_hex) in cases {
            let slot = fermi_oracle_lane_base_slot(a, b);
            assert_eq!(
                format!("{slot:#x}"),
                format!("0x{slot_hex}"),
                "slot mismatch for pair"
            );
            assert_eq!(
                B256::from(slot + U256::from(1)),
                fermi_oracle_price_slot(a, b)
            );
            assert_eq!(
                B256::from(slot + U256::from(2)),
                fermi_oracle_meta_slot(a, b)
            );
        }
    }

    #[test]
    fn lane_decodes_v2_price_and_meta_slots() {
        // 实测 WETH/USDT Titan v2 stateDiff：
        // price=0x22defaeb96；meta 高 64 位 b=0x1770=6000，低 64 位 updateBlock。
        let price = U256::from_str_radix("22defaeb96", 16).unwrap();
        let meta = U256::from_str_radix(
            "0000000000001770000000000000000000000000000000000000000001971270",
            16,
        )
        .unwrap();
        let lane = FermiLane::from_v2_slots(price, Some(meta), 1).unwrap();
        assert_eq!(lane.fair_price_e8, 0x22defaeb96);
        assert_eq!(lane.update_block, 0x1971270);
        assert_eq!(lane.a, 0);
        assert_eq!(lane.b, 6000);
        assert_eq!(lane.flag, 1);
    }

    #[test]
    fn sorted_tokens_orders() {
        let usdc = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let weth = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        assert!(weth > usdc);
        let (t0, t1) = sorted_tokens(weth, usdc);
        assert_eq!(t0, usdc);
        assert_eq!(t1, weth);
        let (t0b, t1b) = sorted_tokens(usdc, weth);
        assert_eq!((t0b, t1b), (t0, t1));
    }

    #[test]
    fn virtual_address_is_deterministic_and_sorted() {
        let engine = FERMI_ORACLE_ADDRESS;
        let a = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let b = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        assert_eq!(
            fermi_virtual_address(engine, a, b),
            fermi_virtual_address(engine, a, b)
        );
        assert_eq!(
            fermi_virtual_address(engine, a, b),
            fermi_virtual_address(engine, b, a)
        );
        // 与 poolindex 的 StateSpace key 约定一致（排序后的 WETH/USDC）。
        assert_eq!(
            fermi_virtual_address(engine, a, b),
            address!("0xebdec197da91e9316fe0e52df29adb95804b78f2")
        );
        // cbBTC/USDC：base 地址大于 quote，排序后地址与 base/quote 顺序不同。
        let cbbtc = address!("0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf");
        assert_eq!(
            fermi_virtual_address(engine, cbbtc, b),
            address!("0x28ecb419d7d22a3761dda988570c206a1e1de516")
        );
    }
}
