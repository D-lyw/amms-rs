//! GoliathAMM propAMM（Ethereum 主网）的链上常量、ABI 与 slot0 编解码。
//!
//! 机制、公式与对拍细节见 `docs/goliath_prop/protocol.md` /
//! `docs/goliath_prop/internal.md`。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

/// Goliath 所在链（Ethereum 主网）。
pub const GOLIATH_CHAIN_ID: u64 = 1;

/// `GoliathAMM` router（也是 `Swapped` 事件 emitter）。
pub const GOLIATH_AMM_ADDRESS: Address = address!("0x4367985A63063fc970b009c6E599e9225181f551");
/// 调用 `PriceEngine.updatePrice` 的白名单 Updater。
pub const GOLIATH_UPDATER_ADDRESS: Address = address!("0x3bfd45d8b30948beea1610f8338a4076c88cba62");

// ---------------------------------------------------------------------------
// 当前四个 pair 的 Vault / PriceEngine（2026-12-25 复核）
// ---------------------------------------------------------------------------

/// USDC/WETH vault。
pub const GOLIATH_VAULT_USDC_WETH: Address = address!("0x93bf01ce743579f928d30d05695824886bd5f37a");
/// USDC/WETH price engine。
pub const GOLIATH_ENGINE_USDC_WETH: Address =
    address!("0x5f16633c2a621e22ca7eb3e77458fa748b14fab4");
/// WETH/USDT vault。
pub const GOLIATH_VAULT_WETH_USDT: Address = address!("0x0251960c811980893bae0ae4a144cfd7c509c569");
/// WETH/USDT price engine。
pub const GOLIATH_ENGINE_WETH_USDT: Address =
    address!("0xb0b0c665e91c77caf6c593552392ca0de7f31c79");
/// WBTC/USDC vault。
pub const GOLIATH_VAULT_WBTC_USDC: Address = address!("0x0c6282be8b475e8c13a81c32a7dae00c4f79c92a");
/// WBTC/USDC price engine。
pub const GOLIATH_ENGINE_WBTC_USDC: Address =
    address!("0xf7a7f3ddf45460ecc8d84a5b55547c8abd6656e0");
/// WBTC/USDT vault。
pub const GOLIATH_VAULT_WBTC_USDT: Address = address!("0x17167ac4dbf5577bad9751b8a5a3c29c9ba04285");
/// WBTC/USDT price engine（注意末尾是 `…dd94`，早期调研记录的 `…dd940` 多一位）。
pub const GOLIATH_ENGINE_WBTC_USDT: Address =
    address!("0x1ed30d91ba249d922146ef725f723480c480dd94");

/// USDC（6 decimals）。
pub const GOLIATH_USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
/// USDT（6 decimals）。
pub const GOLIATH_USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
/// WETH（18 decimals）。
pub const GOLIATH_WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
/// WBTC（8 decimals）。
pub const GOLIATH_WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

/// 当前协议语义上的 quote token 集合。`base` 是另一个 token。
pub const GOLIATH_QUOTE_TOKENS: [Address; 2] = [GOLIATH_USDC, GOLIATH_USDT];

/// beacon 链 genesis 时间戳（Titan `slot → block.timestamp` 基准）。
pub const GOLIATH_BEACON_GENESIS_TS: u64 = 1_606_824_023;
/// Ethereum 每 slot 秒数。
pub const GOLIATH_SECS_PER_SLOT: u64 = 12;

/// `block_timestamp = 1606824023 + 12 * slot`（Titan v2 的 block time）。
pub fn goliath_block_time(slot: u64) -> u64 {
    GOLIATH_BEACON_GENESIS_TS.saturating_add(slot.saturating_mul(GOLIATH_SECS_PER_SLOT))
}

/// 该 slot 的结束时刻（下一个 slot 的开始）。
pub fn goliath_slot_deadline(slot: u64) -> u64 {
    GOLIATH_BEACON_GENESIS_TS
        .saturating_add(slot.saturating_add(1).saturating_mul(GOLIATH_SECS_PER_SLOT))
}

/// 通用 propAMM `Swapped` topic。
pub const GOLIATH_SWAPPED_EVENT: B256 =
    b256!("0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");

/// 价格护栏/规模 denominator cap 的编译期配置。
///
/// 这些值在 `PriceEngine` 字节码里写死，没有 view getter。新 pair/新部署必须
/// 重新从新引擎字节码提取并更新 [`goliath_engine_config`]，不能猜。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoliathEngineConfig {
    /// 该 engine 对应的 vault（仅用于人工核对；owner 可替换 vault）。
    pub vault: Address,
    /// base token（WETH / WBTC）。
    pub base_token: Address,
    /// quote token（USDC / USDT）。
    pub quote_token: Address,
    /// `denom = min(bal_base+Y, cap)` 的 cap；None = 无上限。
    pub cap: Option<U256>,
    /// 最终有效价 `p_final` 的严格下界（不含）。
    pub price_min: U256,
    /// 最终有效价 `p_final` 的严格上界（不含）。
    pub price_max: U256,
}

/// 返回当前主网已知 PriceEngine 的编译期参数。
pub fn goliath_engine_config(engine: Address) -> Option<GoliathEngineConfig> {
    let weth_cap = Some(U256::from(50_000_000_000_000_000_000u128)); // 50 WETH
    let wbtc_cap = Some(U256::from(100_000_000u128)); // 1 WBTC
    Some(match engine {
        GOLIATH_ENGINE_USDC_WETH => GoliathEngineConfig {
            vault: GOLIATH_VAULT_USDC_WETH,
            base_token: GOLIATH_WETH,
            quote_token: GOLIATH_USDC,
            cap: weth_cap,
            price_min: U256::from(500_000_000u64),
            price_max: U256::from(5_000_000_000u64),
        },
        GOLIATH_ENGINE_WETH_USDT => GoliathEngineConfig {
            vault: GOLIATH_VAULT_WETH_USDT,
            base_token: GOLIATH_WETH,
            quote_token: GOLIATH_USDT,
            cap: None,
            price_min: U256::from(500_000_000u64),
            price_max: U256::from(5_000_000_000u64),
        },
        GOLIATH_ENGINE_WBTC_USDC => GoliathEngineConfig {
            vault: GOLIATH_VAULT_WBTC_USDC,
            base_token: GOLIATH_WBTC,
            quote_token: GOLIATH_USDC,
            cap: wbtc_cap,
            price_min: U256::from(100_000_000_000_000_000_000u128), // 1e20
            price_max: U256::from(2_500_000_000_000_000_000_000u128), // 2.5e21
        },
        GOLIATH_ENGINE_WBTC_USDT => GoliathEngineConfig {
            vault: GOLIATH_VAULT_WBTC_USDT,
            base_token: GOLIATH_WBTC,
            quote_token: GOLIATH_USDT,
            cap: wbtc_cap,
            price_min: U256::from(100_000_000_000_000_000_000u128),
            price_max: U256::from(2_500_000_000_000_000_000_000u128),
        },
        _ => return None,
    })
}

/// PriceEngine slot0 解包结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoliathSlot0 {
    /// bits [0..127]：价格 `A`。
    pub price: u128,
    /// bits [128..191]：1e18 定点费率 `B`。
    pub fee: u64,
    /// bits [192..255]：Unix 秒 expiry。
    pub expiry: u64,
}

/// 解包 slot0：`price u128 | fee u64 | expiry u64`（由低到高）。
pub fn decode_goliath_slot0(word: U256) -> GoliathSlot0 {
    let price_mask = (U256::from(1u8) << 128usize) - U256::from(1u8);
    let fee_mask = U256::from(u64::MAX);
    GoliathSlot0 {
        price: (word & price_mask).to::<u128>(),
        fee: ((word >> 128usize) & fee_mask).to::<u64>(),
        expiry: (word >> 192usize).to::<u64>(),
    }
}

/// [`decode_goliath_slot0`] 的逆变换（测试 / 构造 stateOverride 用）。
pub fn encode_goliath_slot0(slot0: &GoliathSlot0) -> U256 {
    U256::from(slot0.price)
        | (U256::from(slot0.fee) << 128usize)
        | (U256::from(slot0.expiry) << 192usize)
}

/// GoliathAMM per-pair 虚拟子池地址（StateSpace key）。
///
/// `keccak256(abi.encode("GoliathProp", goliath, sorted(tokenA, tokenB)))`。
/// token 排序只用于 key；base/quote 的语义方向由池字段保存。
pub fn goliath_virtual_address(goliath: Address, token_a: Address, token_b: Address) -> Address {
    let (token0, token1) = if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    };
    let digest = keccak256(("GoliathProp", goliath, token0, token1).abi_encode());
    Address::from_word(digest)
}

/// 排序 token 对（与 `GoliathAMM.getToken0Token1` 一致）。
pub fn sorted_goliath_tokens(token_a: Address, token_b: Address) -> (Address, Address) {
    if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    }
}

/// 从 `(tokenA,tokenB)` 推断协议语义的 `(base,quote)`。
///
/// 当前主网的 quote 只可能是 USDC/USDT；两者都不是（或两者都是）时返回
/// `None`，调用方必须用 `new_with_base_quote` 显式给出方向。
pub fn infer_goliath_base_quote(token_a: Address, token_b: Address) -> Option<(Address, Address)> {
    let a_quote = GOLIATH_QUOTE_TOKENS.contains(&token_a);
    let b_quote = GOLIATH_QUOTE_TOKENS.contains(&token_b);
    match (a_quote, b_quote) {
        (true, false) => Some((token_b, token_a)),
        (false, true) => Some((token_a, token_b)),
        _ => None,
    }
}

/// 一次链上读取得到的动态快照（永远锚定 `block`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoliathSnapshot {
    /// 读取时的链上块号（块末状态）。
    pub block: u64,
    /// 当轮 `getVault(token0,token1)` 返回的 vault（可能被 owner 替换）。
    pub vault_address: Address,
    /// 该 vault 的 slot1。
    pub price_engine_address: Address,
    /// slot0 解包字段。
    pub price: u128,
    pub fee: u64,
    pub expiry: u64,
    /// vault 的 base/quote 余额。
    pub bal_base: U256,
    pub bal_quote: U256,
}

/// Periodic-reconcile snapshot: chain metadata + vault balances only.
///
/// It deliberately excludes the priceEngine slot0 (Titan price/fee/expiry);
/// reconcile must not poll or overwrite the next-block quote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoliathReconcileSnapshot {
    pub block: u64,
    pub vault_address: Address,
    pub price_engine_address: Address,
    pub bal_base: U256,
    pub bal_quote: U256,
}

// ============================================================================
// 合约 ABI
// ============================================================================

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IGoliathAmm {
        struct TokenPair {
            address token0;
            address token1;
        }
        function getPairs() external view returns (TokenPair[] memory);
        function getVault(address token0, address token1) external view returns (address);
        function isActive(address tokenIn, address tokenOut) external view returns (bool);
        function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
        function swap(
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            uint256 minAmountOut,
            address recipient,
            uint256 deadline
        ) external returns (uint256);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IGoliathPriceEngine {
        function isActive() external view returns (bool);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IGoliathErc20 {
        function decimals() external view returns (uint8);
        function balanceOf(address owner) external view returns (uint256 balance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot0_roundtrip_and_anchor_sample() {
        let word = U256::from_str_radix(
            "000000006b2bd1700000246139ca800000000000000000000000000059be8c6e",
            16,
        )
        .unwrap();
        let s = decode_goliath_slot0(word);
        assert_eq!(s.price, 1_505_660_014);
        assert_eq!(s.fee, 40_000_000_000_000);
        assert_eq!(s.expiry, 1_798_033_776);
        assert_eq!(encode_goliath_slot0(&s), word);
    }

    #[test]
    fn virtual_address_is_sorted_and_deterministic() {
        let weth = GOLIATH_WETH;
        let usdc = GOLIATH_USDC;
        let a = goliath_virtual_address(GOLIATH_AMM_ADDRESS, weth, usdc);
        let b = goliath_virtual_address(GOLIATH_AMM_ADDRESS, usdc, weth);
        assert_eq!(a, b);
        assert_ne!(a, Address::ZERO);
        assert_ne!(a, GOLIATH_AMM_ADDRESS);
    }

    #[test]
    fn base_quote_inference_handles_both_token_orders() {
        assert_eq!(
            infer_goliath_base_quote(GOLIATH_USDC, GOLIATH_WETH),
            Some((GOLIATH_WETH, GOLIATH_USDC))
        );
        assert_eq!(
            infer_goliath_base_quote(GOLIATH_WETH, GOLIATH_USDT),
            Some((GOLIATH_WETH, GOLIATH_USDT))
        );
        assert_eq!(
            infer_goliath_base_quote(GOLIATH_USDT, GOLIATH_WBTC),
            Some((GOLIATH_WBTC, GOLIATH_USDT))
        );
        assert_eq!(infer_goliath_base_quote(GOLIATH_WETH, GOLIATH_WBTC), None);
    }

    #[test]
    fn engine_configs_are_consistent() {
        let weth = goliath_engine_config(GOLIATH_ENGINE_USDC_WETH).unwrap();
        assert_eq!(weth.cap, Some(U256::from(50_000_000_000_000_000_000u128)));
        assert_eq!(weth.price_min, U256::from(500_000_000u64));
        assert_eq!(weth.price_max, U256::from(5_000_000_000u64));

        let wbtc = goliath_engine_config(GOLIATH_ENGINE_WBTC_USDT).unwrap();
        assert_eq!(wbtc.cap, Some(U256::from(100_000_000u128)));
        assert_eq!(wbtc.base_token, GOLIATH_WBTC);
        assert_eq!(wbtc.quote_token, GOLIATH_USDT);

        assert!(goliath_engine_config(Address::ZERO).is_none());
    }
}
