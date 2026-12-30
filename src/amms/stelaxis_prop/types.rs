//! Stelaxis propAMM（Ethereum 主网）的链上常量、ABI 与 lane 状态解码。
//!
//! 机制与对拍细节见 `docs/stelaxis_prop/internal.md`。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

/// Stelaxis 所在链（Ethereum 主网）。
pub const STELAXIS_CHAIN_ID: u64 = 1;

/// Venue / ERC1967 proxy（也是 Titan venue 的 `quoteAddress`）。
pub const STELAXIS_VENUE_ADDRESS: Address = address!("0x77047af6cd8f7f84d96a020a2833d24916b75fde");
/// 当前实现地址（EIP-1967 implementation）。
pub const STELAXIS_IMPL_ADDRESS: Address = address!("0x5922CaD27c88e4d9D8701A2706229072768A707a");
/// Oracle：`venue.oracle()`，也是 `PrioUpdateRegistry` 里 lane 的 target。
pub const STELAXIS_ORACLE_ADDRESS: Address = address!("0x07F04d0346A8B8584d4C35D88b4AF42de34D8e71");
/// 共享优先更新注册表 `oracle.REGISTRY()`。
pub const STELAXIS_REGISTRY_ADDRESS: Address =
    address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");

/// 通用 propAMM `Swapped` topic。
pub const STELAXIS_SWAPPED_EVENT: B256 =
    b256!("0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");
/// OpenZeppelin `Paused(address)`；venue `pause()` 时 emit。
pub const STELAXIS_PAUSED_EVENT: B256 =
    b256!("0x62e78cea01bee320cd4e420270b5ea74000d11b0c9f74754ebdbfc544b05a258");
/// OpenZeppelin `Unpaused(address)`；venue `unpause()` 时 emit。
pub const STELAXIS_UNPAUSED_EVENT: B256 =
    b256!("0x5db9ee0a495bf2e6ff9c91a7834c1ba4fdd244a5e8aa4e537bd38aeae4b073aa");

/// beacon 链 genesis 时间戳（Titan 的 `slot → block.timestamp` 换算）。
pub const STELAXIS_BEACON_GENESIS_TS: u64 = 1_606_824_023;
/// Ethereum 每 slot 秒数。
pub const STELAXIS_SECS_PER_SLOT: u64 = 12;
/// `slots[0]` 的 blockTag 高位固定标记 (`1 << 32`)。
pub const STELAXIS_BLOCK_TAG_FLAG: u64 = 1 << 32;
/// 每侧最多 5 档，`slots[1]` 共装 10 档。
pub const STELAXIS_LEVELS_PER_SIDE: usize = 5;
/// 每条 lane 的 slot 数量（`slots[0]` + `slots[1]`）。
pub const STELAXIS_LANE_SLOTS: u8 = 2;

/// 一个 book 档位：相对 anchor 的折扣（12 bit）与该档的 size（12 bit）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StelaxisLevel {
    /// 12-bit offset：卖方向是 `anchor - discount`，买方向是 `anchor + discount`。
    pub discount: u16,
    /// 12-bit size；实际数量 = `size * size_unit`（token0 raw）。
    pub size: u16,
}

/// 解码后的一条 lane（`slots[0]` + `slots[1]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StelaxisLaneState {
    /// 该 lane 写入时的 `updateTimestamp`（秒，写在 `slot0` 高 4 字节）。
    pub update_timestamp: u64,
    /// 价格锚 `P`（`slots[0]` 低 64 位）。
    pub anchor: u64,
    /// `block.number + 2^32`（`slots[0]` 的 33-bit blockTag）。
    pub block_tag: u64,
    /// token0 -> token1（卖 token0）的 5 档。
    pub sell_levels: [StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
    /// token1 -> token0（买 token0）的 5 档。
    pub buy_levels: [StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
}

/// `PrioUpdateRegistry.LANE_STORAGE_NAMESPACE` = `keccak256("PrioUpdateRegistry.lane")`。
pub fn stelaxis_lane_namespace() -> B256 {
    keccak256(b"PrioUpdateRegistry.lane")
}

/// lane 的 storage base slot：
/// `keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), oracle, lane_index))`。
pub fn stelaxis_lane_slot(oracle: Address, lane_index: u64) -> B256 {
    let ns = stelaxis_lane_namespace();
    let mut buf = [0u8; 96];
    buf[..32].copy_from_slice(ns.as_slice());
    // abi.encode(address)：左侧补 12 字节 0
    buf[44..64].copy_from_slice(oracle.as_slice());
    buf[64..].copy_from_slice(&U256::from(lane_index).to_be_bytes::<32>());
    keccak256(buf)
}

/// `block_timestamp = 1606824023 + 12 * slot`。
pub fn stelaxis_block_time(slot: u64) -> u64 {
    STELAXIS_BEACON_GENESIS_TS.saturating_add(slot.saturating_mul(STELAXIS_SECS_PER_SLOT))
}

/// 该 slot 的结束时刻（下一个 slot 的开始；用于本地防 missed-slot 的过期判断）。
pub fn stelaxis_slot_deadline(slot: u64) -> u64 {
    STELAXIS_BEACON_GENESIS_TS.saturating_add(
        slot.saturating_add(1)
            .saturating_mul(STELAXIS_SECS_PER_SLOT),
    )
}

/// per-pair 虚拟子池地址（StateSpace key），与 Fermi 同样按排序 token 对派生。
pub fn stelaxis_virtual_address(venue: Address, token_a: Address, token_b: Address) -> Address {
    let (a, b) = if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    };
    let digest = keccak256(("StelaxisProp", venue, a, b).abi_encode());
    Address::from_word(digest)
}

/// 解码一条 lane 的两个 storage word。
///
/// `slot0` 由 `PrioUpdateRegistry.getState` 返回的形状：
/// `updateTimestamp(4B) | numSlots(1B) | slots[0](27B)`；
/// `slot1` 就是 `slots[1]`（10 × 24-bit 档位）。
pub fn decode_stelaxis_lane(slot0: U256, slot1: U256) -> Option<StelaxisLaneState> {
    let update_timestamp = (slot0 >> 224usize).to::<u64>();
    let num_slots = ((slot0 >> 216usize) & U256::from(0xffu64)).to::<u8>();
    if num_slots != STELAXIS_LANE_SLOTS {
        return None;
    }

    let payload: U256 = slot0 & ((U256::from(1u8) << 216usize) - U256::from(1u8));
    let anchor_word: U256 = payload & U256::from(u64::MAX);
    let anchor = anchor_word.to::<u64>();
    let block_word: U256 = payload >> 64usize;
    // block_word is 152 bits after shifting payload; the top 88 bits must be
    // zero. A malformed/high-bit lane must fail closed, not panic.
    let block_tag = u64::try_from(block_word).ok()?;

    let mut sell_levels = [StelaxisLevel::default(); STELAXIS_LEVELS_PER_SIDE];
    let mut buy_levels = [StelaxisLevel::default(); STELAXIS_LEVELS_PER_SIDE];
    for i in 0..(STELAXIS_LEVELS_PER_SIDE * 2) {
        // 从最高位开始，每 24 bit 一档；低 16 bit 未使用。
        let shift = (29u32 - 3 * i as u32) * 8;
        let chunk = ((slot1 >> shift as usize) & U256::from(0x00ff_ffffu64)).to::<u32>();
        let level = StelaxisLevel {
            discount: (chunk >> 12) as u16,
            size: (chunk & 0x0fff) as u16,
        };
        if i < STELAXIS_LEVELS_PER_SIDE {
            sell_levels[i] = level;
        } else {
            buy_levels[i - STELAXIS_LEVELS_PER_SIDE] = level;
        }
    }
    if slot1 & U256::from(0xffffu64) != U256::ZERO {
        // 低 16 bit 应为 0；若被写入未知数据，按格式错误拒绝，避免误读。
        return None;
    }

    Some(StelaxisLaneState {
        update_timestamp,
        anchor,
        block_tag,
        sell_levels,
        buy_levels,
    })
}

/// 上 [`decode_stelaxis_lane`] 的逆变换（供测试 / 构造 stateOverride 用）。
pub fn encode_stelaxis_lane(lane: &StelaxisLaneState) -> (U256, U256) {
    let mut word1 = U256::ZERO;
    for (i, lvl) in lane
        .sell_levels
        .iter()
        .chain(lane.buy_levels.iter())
        .enumerate()
    {
        let chunk = ((u32::from(lvl.discount) & 0x0fff) << 12) | (u32::from(lvl.size) & 0x0fff);
        let shift = (29usize - 3 * i) * 8;
        word1 |= U256::from(chunk) << shift;
    }
    let payload = U256::from(lane.anchor) | (U256::from(lane.block_tag) << 64usize);
    let word0 = (U256::from(lane.update_timestamp) << 224usize)
        | (U256::from(STELAXIS_LANE_SLOTS) << 216usize)
        | payload;
    (word0, word1)
}

// ============================================================================
// 合约 ABI
// ============================================================================

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IStelaxisOracle {
        struct StelaxisPair {
            address token0;
            address token1;
        }
        function getPairs() external view returns (StelaxisPair[] memory);
        function pairCount() external view returns (uint256);
        function pair(uint256 index)
            external
            view
            returns (address token0, uint256 priceScale, uint256 sizeUnit, uint8 decimals0, address token1);
        function pairIdOf(address tokenA, address tokenB)
            external
            view
            returns (bool exists, uint256 pairId);
        function REGISTRY() external view returns (address);
        function isActive(address tokenIn, address tokenOut) external view returns (bool active);
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IStelaxisVenue {
        function oracle() external view returns (address);
        function paused() external view returns (bool);
        /// 返回 (outflow cap, last block, used) 三个字段；quote 只比较第一个（cap）。
        // 链上实际是 (uint96,uint32,uint96)；ABI 按 word 解码，这里统一用 uint256。
        function outflow(address token) external view returns (uint256 cap, uint256 blockNumber, uint256 used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_slot_matches_titan_state_diff_key() {
        // block 26691752 的 Stelaxis venue：lane 0 的 base slot。
        let expected = b256!("0x464a04b53fba526568c83d545f707970d8cdb5a3d94aa5b4b0974a82778c23cb");
        assert_eq!(stelaxis_lane_slot(STELAXIS_ORACLE_ADDRESS, 0), expected);
    }

    #[test]
    fn virtual_address_matches_poolindex_formula() {
        // 与 dex-arbitrage/pools_index/src/stelaxis.rs 的公式逐字节一致：
        // keccak256(abi.encode("StelaxisProp", router, sorted(token0), sorted(token1)))
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let expected = address!("0xd665e0e479ad3238b6d13d44451e5efa323acb46");
        assert_eq!(
            stelaxis_virtual_address(STELAXIS_VENUE_ADDRESS, usdc, weth),
            expected
        );
        assert_eq!(
            stelaxis_virtual_address(STELAXIS_VENUE_ADDRESS, weth, usdc),
            expected
        );
    }

    #[test]
    fn decode_known_lane0_snapshot() {
        // 2026-12-23 snapshot block 26691752 / slot 15932391 (Titan v2)
        let slot0 = U256::from_str_radix(
            "6b2b7f2b02000000000000000000000000000001019748a8000000000002546c",
            16,
        )
        .unwrap();
        let slot1 = U256::from_str_radix(
            "04428f06aa3c07551e08128f00000004310606a189094a3c09f51e0b628f0000",
            16,
        )
        .unwrap();
        let lane = decode_stelaxis_lane(slot0, slot1).expect("lane decode");
        assert_eq!(lane.update_timestamp, 1_798_012_715);
        assert_eq!(lane.update_timestamp, stelaxis_block_time(15_932_391));
        assert_eq!(lane.anchor, 152_684);
        assert_eq!(lane.block_tag, 0x1_0197_48a8);
        assert_eq!(lane.block_tag & 0xffff_ffff, 26_691_752);
        assert_eq!(
            lane.sell_levels[0],
            StelaxisLevel {
                discount: 68,
                size: 655
            }
        );
        assert_eq!(
            lane.sell_levels[1],
            StelaxisLevel {
                discount: 106,
                size: 2620
            }
        );
        assert_eq!(
            lane.buy_levels[0],
            StelaxisLevel {
                discount: 67,
                size: 262
            }
        );
        assert_eq!(
            lane.buy_levels[4],
            StelaxisLevel {
                discount: 182,
                size: 655
            }
        );

        let (w0, w1) = encode_stelaxis_lane(&lane);
        assert_eq!(w0, slot0);
        assert_eq!(w1, slot1);
    }

    #[test]
    fn decode_rejects_high_bits_in_block_word() {
        let lane = StelaxisLaneState {
            update_timestamp: 1,
            anchor: 2,
            block_tag: 3,
            sell_levels: [Default::default(); STELAXIS_LEVELS_PER_SIDE],
            buy_levels: [Default::default(); STELAXIS_LEVELS_PER_SIDE],
        };
        let (slot0, slot1) = encode_stelaxis_lane(&lane);
        assert!(decode_stelaxis_lane(slot0, slot1).is_some());
        let malformed = slot0 | (U256::from(1u8) << 128usize);
        assert!(
            decode_stelaxis_lane(malformed, slot1).is_none(),
            "high bits in the 152-bit block word must be rejected, not truncated"
        );
    }
}
