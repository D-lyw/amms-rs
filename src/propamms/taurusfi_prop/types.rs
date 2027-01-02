//! TaurusFi (Tokka) propAMM — Ethereum 主网常量、ABI 与 lane 解码。
//!
//! 机制与对拍：`docs/taurusfi_prop/protocol.md`、`internal.md`。
//! 关键点（2026-12-27 解出）：
//! - lane word 只有 1 个；`A = buy8(8) | sell8(8) | step(24)`；
//! - 容量系数 `F_buy_bps = f(buy8)`、`F_sell_bps = f(sell8)`，
//!   `f(x) = x == 0 ? 10000 : floor(x * 10000 / 255)`；
//! - step 是 24-bit 阶梯步长；`step == 0` 时取 `getParams()[0]`。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

pub const TAURUSFI_CHAIN_ID: u64 = 1;

/// Venue / Entry（SwapWrapperRegistry，ERC-1967 proxy）。
pub const TAURUSFI_VENUE_ADDRESS: Address = address!("0x20861433D9119B866EEB398cb1AD46652A3cF953");
/// 当前 implementation（EIP-1967）。
pub const TAURUSFI_IMPL_ADDRESS: Address = address!("0xd38dcbd8d6bf595aabb07351c5e4e26167a2e649");
/// PricingEngine（venue.amm()）
pub const TAURUSFI_ORACLE_ADDRESS: Address = address!("0xda757fcb5c2bb22a2ff88f2b50c3792f26c702d2");
/// 共享优先更新注册表。
pub const TAURUSFI_REGISTRY_ADDRESS: Address =
    address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");
/// 做市库存 vault（容量按 out-token 的余额决定）。
pub const TAURUSFI_VAULT_ADDRESS: Address = address!("0x8b2833425d751c1fbfb5c6d43d209ff9b366439e");

/// 通用 propAMM `Swapped(address,address,address,uint256,uint256,address)` topic。
pub const TAURUSFI_SWAPPED_EVENT: B256 =
    b256!("0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");
/// ERC20 `Transfer(address,address,uint256)` topic（vault 余额的权威账本）。
pub const TAURUSFI_TRANSFER_EVENT: B256 =
    b256!("0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

/// 主网 beacon 创世时间戳；`block.timestamp = genesis + 12*slot`。
pub const TAURUSFI_BEACON_GENESIS_TS: u64 = 1_606_824_023;
pub const TAURUSFI_SECS_PER_SLOT: u64 = 12;
/// lane word 数（numSlots 必须 == 1）。
pub const TAURUSFI_LANE_SLOTS: u8 = 1;
/// 固定 5 档。
pub const TAURUSFI_LEVELS: usize = 5;

/// `A`（40-bit payload 字段）拆分后的容量参数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaurusFiCapacityFields {
    /// `hi >> 12`：buy-base 的 bps 分子（8-bit）。
    pub buy8: u8,
    /// `(hi >> 4) & 0xff`：sell-base 的 bps 分子（8-bit）。
    pub sell8: u8,
}

/// 容量字节 → bps：`x==0 ? 10000 : floor(x*10000/255)`（0 与 255 都是满额）。
pub const fn taurusfi_capacity_bps(byte: u8) -> u32 {
    if byte == 0 {
        10_000
    } else {
        (byte as u32 * 10_000) / 255
    }
}

/// 一条 lane word 解码结果（`numSlots == 1`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaurusFiLaneState {
    /// 目标块的 `block.timestamp`（必须 == 当前模拟块的 timestamp）。
    pub header_ts: u64,
    /// 40-bit A：`buy8 | sell8 | step`。
    pub buy8: u8,
    pub sell8: u8,
    /// 24-bit per-level price step (`hi & 0xF` is its top nibble, NOT a mode).
    pub step: u32,
    /// 发布时刻（毫秒，仅元数据，不参与新鲜度）。
    pub ts_ms: u64,
    pub up: u32,
    pub down: u32,
    pub mid: u64,
    /// 完整 word（便于对账）。
    pub word: U256,
}

impl TaurusFiLaneState {
    pub fn capacity_fields(&self) -> TaurusFiCapacityFields {
        TaurusFiCapacityFields {
            buy8: self.buy8,
            sell8: self.sell8,
        }
    }
}

/// `block.timestamp = 1606824023 + 12*slot`。
pub fn taurusfi_block_time(slot: u64) -> u64 {
    TAURUSFI_BEACON_GENESIS_TS.saturating_add(TAURUSFI_SECS_PER_SLOT.saturating_mul(slot))
}

/// `pairKey = keccak256(abi.encodePacked(base, quote))`（getPool 方向，未排序）。
pub fn taurusfi_pair_key(base: Address, quote: Address) -> B256 {
    let mut buf = [0u8; 40];
    buf[..20].copy_from_slice(base.as_slice());
    buf[20..].copy_from_slice(quote.as_slice());
    keccak256(buf)
}

/// `laneSlot = keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), venue, pairKey))`。
pub fn taurusfi_lane_slot(venue: Address, base: Address, quote: Address) -> B256 {
    let ns = keccak256(b"PrioUpdateRegistry.lane");
    let pair_key = taurusfi_pair_key(base, quote);
    keccak256((ns, venue, pair_key).abi_encode())
}

/// 虚拟子池地址；按仓库约定对 token 地址排序（与 base/quote 方向无关）。
pub fn taurusfi_virtual_address(venue: Address, token_a: Address, token_b: Address) -> Address {
    let (a, b) = if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    };
    let digest = keccak256(("TaurusFiProp", venue, a, b).abi_encode());
    Address::from_word(digest)
}

/// 解码 lane word。
///
/// ```text
/// word    = headerTs(4B) | numSlots(1B) | payload(27B)
/// payload = A(40bit) | tsMs(48) | up(32) | down(32) | mid(64)
/// A       = buy8(8) | sell8(8) | step(24)
/// ```
pub fn decode_taurusfi_lane(word: U256) -> Option<TaurusFiLaneState> {
    let num_slots = ((word >> 216usize) & U256::from(0xffu64)).to::<u8>();
    if num_slots != TAURUSFI_LANE_SLOTS {
        return None;
    }
    let header_ts = (word >> 224usize).to::<u64>();
    let payload = word & ((U256::from(1u8) << 216usize) - U256::from(1u8));
    let a = ((payload >> 176usize) & ((U256::from(1u8) << 40usize) - U256::from(1u8))).to::<u64>();
    let ts_ms =
        ((payload >> 128usize) & ((U256::from(1u8) << 48usize) - U256::from(1u8))).to::<u64>();
    let up = ((payload >> 96usize) & U256::from(u32::MAX)).to::<u32>();
    let down = ((payload >> 64usize) & U256::from(u32::MAX)).to::<u32>();
    let mid = (payload & U256::from(u64::MAX)).to::<u64>();

    let buy8 = ((a >> 32usize) & 0xff) as u8;
    let sell8 = ((a >> 24usize) & 0xff) as u8;
    let step = (a & 0x00ff_ffff) as u32;

    Some(TaurusFiLaneState {
        header_ts,
        buy8,
        sell8,
        step,
        ts_ms,
        up,
        down,
        mid,
        word,
    })
}

/// 上 [`decode_taurusfi_lane`] 的逆变换（测试 / 构造 stateOverride 用）。
pub fn encode_taurusfi_lane(state: &TaurusFiLaneState) -> U256 {
    let a = ((state.buy8 as u64) << 32)
        | ((state.sell8 as u64) << 24)
        | (state.step as u64 & 0x00ff_ffff);
    let payload = (U256::from(a) << 176usize)
        | (U256::from(state.ts_ms) << 128usize)
        | (U256::from(state.up) << 96usize)
        | (U256::from(state.down) << 64usize)
        | U256::from(state.mid);
    (U256::from(state.header_ts) << 224usize)
        | (U256::from(TAURUSFI_LANE_SLOTS) << 216usize)
        | payload
}

// ============================================================================
// 合约 ABI
// ============================================================================

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ITaurusFiVenue {
        function amm() external view returns (address);
        function registry() external view returns (address);
        function vault() external view returns (address);
        function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut) external view returns (uint256);
        function swap(
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            uint256 minAmountOut,
            address recipient,
            uint256 deadline
        ) external returns (uint256);
        function isActive(address tokenIn, address tokenOut) external view returns (bool);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ITaurusFiToken {
        function decimals() external view returns (uint8);
        function balanceOf(address account) external view returns (uint256);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ITaurusFiPricingEngine {
        function getPool(address tokenA, address tokenB)
            external view returns (address base, address quote, uint256 priceScale);
        function getLiquidity(address base, address quote)
            external view returns (uint256[16] memory);
        function getParams(address base, address quote)
            external view returns (uint256[19] memory);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");

    #[test]
    fn lane_slots_match_live_titan_keys() {
        // block 26714402 的 Titan stateDiff keys。
        assert_eq!(
            format!(
                "{:x}",
                taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, WETH, USDC)
            ),
            "df6a5fb7053edfdb25b7d225d54c54b7cc0d2f55eccbfcdf5470775a1573965f"
        );
        assert_eq!(
            format!(
                "{:x}",
                taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, WETH, USDT)
            ),
            "4129fd74ec25df4d7f38153db5ee689c566d2391ced2e841c25f44ee63e6e626"
        );
        assert_eq!(
            format!(
                "{:x}",
                taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, USDC, USDT)
            ),
            "7c500e00776e80b25202b6c67646ccc6c8ba3d61992218e6477289b54966263b"
        );
        // 排序版 pairKey 不是 lane key。
        assert_ne!(
            taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, USDC, WETH),
            taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, WETH, USDC)
        );
    }

    #[test]
    fn decode_live_word_and_capacity_fields() {
        let word = U256::from_str_radix(
            "6b2f286f01bfcc00013e01a2b035f19e0000018d0000009f0000000000183d22",
            16,
        )
        .unwrap();
        let s = decode_taurusfi_lane(word).expect("valid word");
        assert_eq!(s.header_ts, 1_798_252_655);
        assert_eq!(s.buy8, 0xbf); // 191
        assert_eq!(s.sell8, 0xcc); // 204
        assert_eq!(s.step, 0x13e); // 318
        assert_eq!(s.ts_ms, 1_798_252_655_006);
        assert_eq!(s.up, 0x18d);
        assert_eq!(s.down, 0x9f);
        assert_eq!(s.mid, 0x183d22);
        assert_eq!(taurusfi_capacity_bps(s.buy8), 7490);
        assert_eq!(taurusfi_capacity_bps(s.sell8), 8000);
        assert_eq!(encode_taurusfi_lane(&s), word);
    }

    #[test]
    fn decode_rejects_wrong_num_slots() {
        let word = U256::from(2u64) << 216usize;
        assert!(decode_taurusfi_lane(word).is_none());
    }

    #[test]
    fn capacity_byte_formula_and_zero_fallback() {
        assert_eq!(taurusfi_capacity_bps(0), 10_000);
        assert_eq!(taurusfi_capacity_bps(1), 39);
        assert_eq!(taurusfi_capacity_bps(18), 705);
        assert_eq!(taurusfi_capacity_bps(124), 4862);
        assert_eq!(taurusfi_capacity_bps(190), 7450);
        assert_eq!(taurusfi_capacity_bps(204), 8000);
        assert_eq!(taurusfi_capacity_bps(255), 10_000);
    }

    #[test]
    fn virtual_address_is_sorted_and_deterministic() {
        assert_eq!(
            taurusfi_virtual_address(TAURUSFI_VENUE_ADDRESS, WETH, USDC),
            taurusfi_virtual_address(TAURUSFI_VENUE_ADDRESS, USDC, WETH)
        );
    }
}
