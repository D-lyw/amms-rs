//! Curve NG 池类型定义

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

/// Curve NG 池类型枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CurveNGPoolType {
    /// StableSwap-NG: 2-8 个锚定资产 (如稳定币、LSD)
    StableSwap,
    /// TwoCrypto-NG: 2 个波动资产
    TwoCrypto,
    /// TriCrypto-NG: 3 个波动资产
    TriCrypto,
}

impl CurveNGPoolType {
    /// 是否为 CryptoSwap 类型 (TwoCrypto 或 TriCrypto)
    pub fn is_crypto(&self) -> bool {
        matches!(self, Self::TwoCrypto | Self::TriCrypto)
    }

    /// 是否为 StableSwap 类型
    pub fn is_stable(&self) -> bool {
        matches!(self, Self::StableSwap)
    }
}

/// TwoCrypto 的实现分支
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CurveNGTwoCryptoVariant {
    /// 标准 twocrypto-ng v2.1.0 路径
    #[default]
    StandardV210,
    /// v2.1.0d periphery 路径 (TwocryptoView + StableswapMath)
    /// 典型于 YieldBasis 这组特殊池（见 docs.yieldbasis.com）
    PeripheryV210d,
    /// twocrypto-ng v3.x 路径（`version()` 主版本 >= 3）
    ///
    /// 不变量几何与 v2.1.0d 相同（StableswapMath，不再使用 crypto 不变量），
    /// 但 `_fee` 优先取 `POLICY.get_fee(xp)`；pool 存在 `POLICY` 且其返回值非零时，
    /// 用其覆盖原生 mid_fee/out_fee/fee_gamma 曲线。
    /// 详见 `math/twocrypto_v210d.rs` 顶部文档。
    StableswapV300,
}

impl CurveNGTwoCryptoVariant {
    /// 按链上 `version()` 字符串判定 TwoCrypto 变体。
    ///
    /// - `v2.1.0d` → `PeripheryV210d`
    /// - 主版本号 >= 3（如 `v3.0.0`、`v3.1.0`）→ `StableswapV300`
    /// - 其它版本（含 `v2.1.0`）返回 `None`，由调用方回退到 `VIEW()` 探测/默认标准路径
    pub fn from_version(version: &str) -> Option<Self> {
        let v = version.trim();
        if v == "v2.1.0d" {
            return Some(Self::PeripheryV210d);
        }
        let major = v
            .strip_prefix('v')?
            .split('.')
            .next()?
            .parse::<u32>()
            .ok()?;
        if major >= 3 {
            Some(Self::StableswapV300)
        } else {
            None
        }
    }

    /// 是否使用 StableswapMath 不变量（区别于标准 v2.1.0 的 crypto 不变量）
    pub fn uses_stableswap_math(self) -> bool {
        matches!(self, Self::PeripheryV210d | Self::StableswapV300)
    }
}

/// v3.x 池 `POLICY` 的费率模型快照（`YBOraclizedPolicy` 语义）。
///
/// 池的 `_fee(xp)` 在存在 `POLICY` 时优先取 `policy.get_fee(xp)`（非 0 即覆盖，
/// 并对返回值做 `[MIN_FEE, MAX_FEE]` 截断）。它**不是**一个标量，而是如下确定性函数：
///
/// ```text
/// get_fee(xp_post):
///   非 swap / 报告不可用(age >= relax_time) / D 失配 / 边际价不朝报告价移动
///        -> fallback_fee                       （2% 那种"无折扣"档）
///   否则 -> base_fee + capture * (edge - base_fee)，再按 sqrt(age / relax_time)
///           混合回 fallback_fee                （有生息 Pyth 报告时的折扣档）
/// ```
///
/// 因此本地必须在 **swap 之后的 xp** 上求值，并且需要 policy 的快照状态
/// （`state.xp` / `state.D` / `cached_A`）、Pyth 报告价与其年龄。
/// 这里的字段即该函数所需的全部输入，全部来自链上 view（`config()` / `state()` /
/// `cached_A()` / `get_report()` / `is_killed()`），逐项复刻在
/// `math::twocrypto_v210d::policy_fee_rate`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurveNGTwoCryptoPolicyFee {
    /// 折扣档下限费率（1e10 = 100%）
    pub base_fee: U256,
    /// 相对报告价 `edge` 的捕获系数（1e18 = 100%）
    pub capture: U256,
    /// 无折扣费率，同时是费率上限
    pub fallback_fee: U256,
    /// 折扣完全衰减到 `fallback_fee` 的报告年龄（秒）
    pub relax_time: U256,
    /// policy 缓存的 A（`cached_A()`，用于边际价 `get_p`）
    pub cached_a: U256,
    /// policy 上次回调/同步时的缩放余额 `state.xp`
    pub state_xp: [U256; 2],
    /// policy 快照的 `state.D`（与执行时池的 `D()` 不等则无折扣）
    pub state_d: U256,
    /// policy 快照的 `state.price_scale`
    pub state_price_scale: U256,
    /// 报告价：coin1 以 coin0 计价（已含 basis pool 与 crvUSD 汇率）；0 表示不可用
    pub report_price: U256,
    /// 报告观测时间（微秒，Pyth Lazer 时间轴）
    pub report_obs_us: U256,
    /// policy 被 kill 时 `get_fee` 返回 0 → 池回退到原生曲线
    pub killed: bool,
    /// 该快照对应区块的时间戳（秒）；报告年龄从此处起算
    pub synced_at_ts: U256,
}

impl Default for CurveNGTwoCryptoPolicyFee {
    fn default() -> Self {
        Self {
            base_fee: U256::ZERO,
            capture: U256::ZERO,
            fallback_fee: U256::ZERO,
            relax_time: U256::ZERO,
            cached_a: U256::ZERO,
            state_xp: [U256::ZERO, U256::ZERO],
            state_d: U256::ZERO,
            state_price_scale: U256::ZERO,
            report_price: U256::ZERO,
            report_obs_us: U256::ZERO,
            killed: false,
            synced_at_ts: U256::ZERO,
        }
    }
}

/// Curve NG 索引参数签名类型（用于 coins/balances/get_dy）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CurveIndexSignature {
    #[default]
    Unknown,
    Uint256,
    Int128,
}

/// Curve NG 池状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurveNGPool {
    /// 池子地址
    pub address: Address,
    /// 最后同步区块
    pub last_synced_block: u64,
    /// 池子类型
    pub pool_type: CurveNGPoolType,
    /// 代币数量
    pub n_coins: u8,
    /// 代币地址列表
    pub coins: Vec<Address>,
    /// 各代币余额
    pub balances: Vec<U256>,
    /// StableSwap NG 管理费余额；链上 `balances(i)` = stored balance - admin_balances(i)。
    #[serde(default)]
    pub admin_balances: Vec<U256>,
    /// 各代币精度
    pub decimals: Vec<u8>,
    /// 费率/汇率 (用于 rate provider, 如 wstETH)
    pub rates: Vec<U256>,
    /// 各代币资产类型 (0=Standard, 3=ERC4626, Stableswap-ng only)
    /// 通过检测各代币合约的 convertToAssets() 确定。池合约的 immutable
    /// asset_types 无 public getter，无法直接读取。
    #[serde(default)]
    pub asset_types: Vec<u8>,

    // === StableSwap 参数 ===
    /// 放大系数 A (StableSwap)
    pub amp: Option<U256>,
    /// 手续费 (1e10 = 100%)
    pub fee: U256,
    /// 管理费分成
    /// 管理费分成
    pub admin_fee: U256,
    /// 动态费率乘数 (Off-peg fee multiplier)
    pub offpeg_fee_multiplier: U256,
    /// Ramp A: initial precise A (includes A_PRECISION)
    pub initial_a_precise: Option<U256>,
    /// Ramp A: future precise A (includes A_PRECISION)
    pub future_a_precise: Option<U256>,
    /// Ramp A: initial timestamp
    pub initial_a_time: Option<U256>,
    /// Ramp A: future timestamp
    pub future_a_time: Option<U256>,
    /// 是否支持 stored_rates()（初始化能力探测结果）
    #[serde(default = "default_true")]
    pub supports_stored_rates: bool,
    /// 是否支持 offpeg_fee_multiplier()（初始化能力探测结果）
    #[serde(default = "default_true")]
    pub supports_offpeg_fee_multiplier: bool,
    /// coins() 索引签名
    #[serde(default)]
    pub coins_index_signature: CurveIndexSignature,
    /// balances() 索引签名
    #[serde(default)]
    pub balances_index_signature: CurveIndexSignature,
    /// get_dy() 索引签名
    #[serde(default)]
    pub get_dy_index_signature: CurveIndexSignature,
    /// 能力模型版本号，0 表示旧快照未探测
    #[serde(default)]
    pub capability_version: u8,

    // === CryptoSwap 额外参数 ===
    /// 价格缩放因子 (CryptoSwap)
    pub price_scale: Option<Vec<U256>>,
    /// 内部预言机价格 (CryptoSwap)
    pub price_oracle: Option<Vec<U256>>,
    /// 最后交易价格 (CryptoSwap)
    pub last_prices: Option<Vec<U256>>,
    /// D 不变量缓存 (CryptoSwap)
    pub d: Option<U256>,
    /// gamma 参数 (CryptoSwap)
    pub gamma: Option<U256>,
    /// 虚拟价格
    pub virtual_price: Option<U256>,

    // === CryptoSwap 动态费率参数 ===
    /// 中间费率
    pub mid_fee: Option<U256>,
    /// 外部费率
    pub out_fee: Option<U256>,
    /// 费用 Gamma
    pub fee_gamma: Option<U256>,
    /// 允许的额外利润
    pub allowed_extra_profit: Option<U256>,
    /// 调整步长
    pub adjustment_step: Option<U256>,
    /// 移动平均半衰期
    pub ma_half_time: Option<U256>,

    // === TwoCrypto 变体识别/参数 ===
    /// TwoCrypto 的具体实现分支
    pub twocrypto_variant: CurveNGTwoCryptoVariant,
    /// TwoCrypto periphery VIEW 地址（仅 v2.1.0d 使用）
    pub twocrypto_view: Option<Address>,
    /// TwoCrypto periphery MATH 地址（仅 v2.1.0d 使用）
    pub twocrypto_math: Option<Address>,
    /// TwoCrypto 合约版本字符串
    pub twocrypto_version: Option<String>,
    /// TwoCrypto precisions() 返回值（优先于 decimals 推导）
    pub twocrypto_precisions: Option<Vec<U256>>,
    /// TwoCrypto last_timestamp（用于 _calc_D_ramp 判定）
    pub twocrypto_last_timestamp: Option<U256>,
    /// TwoCrypto future_A_gamma_time（用于 _calc_D_ramp 判定）
    pub twocrypto_future_a_gamma_time: Option<U256>,
    /// TwoCrypto POLICY 合约地址（v3.x 起存在；非零表示费用可能由 policy 覆盖）
    #[serde(default)]
    pub twocrypto_policy: Option<Address>,
    /// POLICY 生效时的费率模型快照（v3.x）。`Some` 表示池的 `_fee` 由 policy 决定。
    /// 见 [`CurveNGTwoCryptoPolicyFee`]。
    #[serde(default)]
    pub twocrypto_policy_fee: Option<CurveNGTwoCryptoPolicyFee>,
    /// quote 时刻的区块时间戳（秒）。`None` → 用 policy 快照的 `synced_at_ts`
    /// （即"恰好在快照块上估值"）。报告折扣窗口（`relax_time` 内）费率随年龄单调上升，
    /// 若调用方知道即将执行的块时间，应注入它以避免把折扣档估得偏乐观。
    #[serde(default)]
    pub twocrypto_quote_ts: Option<U256>,

    /// 缓存的现货价格 (base_token, quote_token) -> price
    #[serde(skip)]
    pub spot_prices: std::collections::HashMap<(Address, Address), f64>,
}

impl CurveNGPool {
    /// 创建新的空池子实例
    pub fn new(address: Address, pool_type: CurveNGPoolType) -> Self {
        Self {
            address,
            last_synced_block: 0,
            pool_type,
            n_coins: 0,
            coins: Vec::new(),
            balances: Vec::new(),
            admin_balances: Vec::new(),
            decimals: Vec::new(),
            rates: Vec::new(),
            asset_types: Vec::new(),
            amp: None,
            fee: U256::ZERO,
            admin_fee: U256::ZERO,
            offpeg_fee_multiplier: U256::ZERO,
            initial_a_precise: None,
            future_a_precise: None,
            initial_a_time: None,
            future_a_time: None,
            supports_stored_rates: true,
            supports_offpeg_fee_multiplier: true,
            coins_index_signature: CurveIndexSignature::Unknown,
            balances_index_signature: CurveIndexSignature::Unknown,
            get_dy_index_signature: CurveIndexSignature::Unknown,
            capability_version: 0,
            price_scale: None,
            price_oracle: None,
            last_prices: None,
            d: None,
            gamma: None,
            virtual_price: None,
            mid_fee: None,
            out_fee: None,
            fee_gamma: None,
            allowed_extra_profit: None,
            adjustment_step: None,
            ma_half_time: None,
            twocrypto_variant: CurveNGTwoCryptoVariant::StandardV210,
            twocrypto_view: None,
            twocrypto_math: None,
            twocrypto_version: None,
            twocrypto_precisions: None,
            twocrypto_last_timestamp: None,
            twocrypto_future_a_gamma_time: None,
            twocrypto_policy: None,
            twocrypto_policy_fee: None,
            twocrypto_quote_ts: None,
            spot_prices: std::collections::HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_twocrypto_variant_from_version() {
        assert_eq!(
            CurveNGTwoCryptoVariant::from_version("v2.1.0d"),
            Some(CurveNGTwoCryptoVariant::PeripheryV210d)
        );
        assert_eq!(
            CurveNGTwoCryptoVariant::from_version("v3.0.0"),
            Some(CurveNGTwoCryptoVariant::StableswapV300)
        );
        assert_eq!(
            CurveNGTwoCryptoVariant::from_version(" v3.1.0 "),
            Some(CurveNGTwoCryptoVariant::StableswapV300)
        );
        // 标准 v2.1.0 不由版本识别（回退 VIEW 探测 / 默认标准路径）
        assert_eq!(CurveNGTwoCryptoVariant::from_version("v2.1.0"), None);
        assert_eq!(CurveNGTwoCryptoVariant::from_version("garbage"), None);
    }

    #[test]
    fn test_twocrypto_variant_math_paths() {
        assert!(!CurveNGTwoCryptoVariant::StandardV210.uses_stableswap_math());
        assert!(CurveNGTwoCryptoVariant::PeripheryV210d.uses_stableswap_math());
        assert!(CurveNGTwoCryptoVariant::StableswapV300.uses_stableswap_math());
    }

    #[test]
    fn test_new_pool_capability_defaults() {
        let pool = CurveNGPool::new(
            address!("0000000000000000000000000000000000000001"),
            CurveNGPoolType::StableSwap,
        );

        assert!(pool.supports_stored_rates);
        assert!(pool.supports_offpeg_fee_multiplier);
        assert_eq!(pool.coins_index_signature, CurveIndexSignature::Unknown);
        assert_eq!(pool.balances_index_signature, CurveIndexSignature::Unknown);
        assert_eq!(pool.get_dy_index_signature, CurveIndexSignature::Unknown);
        assert_eq!(pool.capability_version, 0);
    }
}
