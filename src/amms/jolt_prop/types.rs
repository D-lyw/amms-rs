//! Jolt propAMM 基础类型、地址常量与 slot0 编解码。
//!
//! 机制与链上证据见 `docs/jolt_prop/protocol.md` / `internal.md`。

use alloy::primitives::{address, keccak256, Address, B256, U256};
use alloy::sol_types::SolValue;
use serde::{Deserialize, Serialize};

pub const JOLT_CHAIN_ID: u64 = 1;
pub const JOLT_VENUE_ADDRESS: Address = address!("0xc72F21E158B62658fdCb745D786A43A205030f3c");
pub const JOLT_IMPLEMENTATION_ADDRESS: Address =
    address!("0x105ea6d54b724890496a69948ed55636c721a140");
pub const JOLT_REGISTRY_ADDRESS: Address = address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");
pub const JOLT_VAULT_ADDRESS: Address = address!("0x43f3c2464359f30025fa0374a0f080a7e24aafa8");

/// Mainnet beacon slot time anchor (same convention as other propAMMs).
pub const JOLT_BEACON_GENESIS_TS: u64 = 1_606_824_023;
pub const JOLT_SECS_PER_SLOT: u64 = 12;

fn slot0_mask() -> U256 {
    (U256::from(1u64) << 216usize) - U256::from(1u64)
}

/// Decode a full registry lane word: top32 updateTimestamp, next8 numSlots,
/// low216 slot0.  Only `numSlots == 1` is valid for current Jolt lanes.
pub fn decode_jolt_lane_word(word: U256) -> Option<(u32, JoltSlot0)> {
    let num_slots = ((word >> 216usize) & U256::from(0xffu64)).to::<u64>();
    if num_slots != 1 {
        return None;
    }
    let update_timestamp = (word >> 224usize).to::<u32>();
    Some((update_timestamp, decode_jolt_slot0(word & slot0_mask())))
}

/// Encode a lane word.  Current lanes only carry one slot.
pub fn encode_jolt_lane_word(update_timestamp: u32, slot0: &JoltSlot0) -> U256 {
    (U256::from(update_timestamp) << 224usize)
        | (U256::from(1u64) << 216usize)
        | encode_jolt_slot0(slot0)
}

/// `PrioUpdateRegistry.lane` namespace hash.
pub fn jolt_lane_namespace() -> B256 {
    keccak256(b"PrioUpdateRegistry.lane")
}

/// Decoded 216-bit Jolt slot0 (field names are reverse-engineering labels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct JoltSlot0 {
    pub x: u64,
    pub f160: u64,
    pub f140: u64,
    pub f120: u64,
    pub f90: u64,
    pub f82: u64,
    pub f52: u64,
    pub f44: u64,
    pub f24: u64,
    pub f4: u64,
    pub f0: u64,
}

/// One block-anchored on-chain bootstrap snapshot (not a Titan quote).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoltSnapshot {
    pub block: u64,
    pub slot0: JoltSlot0,
    pub update_timestamp: u32,
    pub bal0: U256,
    pub bal1: U256,
    pub max_balance0: U256,
    pub max_balance1: U256,
}

fn bits(word: U256, shift: usize, width: usize) -> u64 {
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    ((word >> shift) & U256::from(mask)).to::<u64>()
}

/// Decode a 216-bit slot0.  The caller is expected to strip the lane word's
/// updateTimestamp/numSlots high bits first.
pub fn decode_jolt_slot0(word: U256) -> JoltSlot0 {
    JoltSlot0 {
        x: bits(word, 168, 48),
        f160: bits(word, 160, 8),
        f140: bits(word, 140, 20),
        f120: bits(word, 120, 20),
        f90: bits(word, 90, 30),
        f82: bits(word, 82, 8),
        f52: bits(word, 52, 30),
        f44: bits(word, 44, 8),
        f24: bits(word, 24, 20),
        f4: bits(word, 4, 20),
        f0: bits(word, 0, 4),
    }
}

/// Inverse of [`decode_jolt_slot0`] (tests / stateOverride construction).
pub fn encode_jolt_slot0(s: &JoltSlot0) -> U256 {
    (U256::from(s.x) << 168usize)
        | (U256::from(s.f160) << 160usize)
        | (U256::from(s.f140) << 140usize)
        | (U256::from(s.f120) << 120usize)
        | (U256::from(s.f90) << 90usize)
        | (U256::from(s.f82) << 82usize)
        | (U256::from(s.f52) << 52usize)
        | (U256::from(s.f44) << 44usize)
        | (U256::from(s.f24) << 24usize)
        | (U256::from(s.f4) << 4usize)
        | U256::from(s.f0)
}

pub fn sorted_jolt_tokens(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// `laneIndex = keccak256(abi.encode(token0, token1))` with sorted tokens.
pub fn jolt_lane_index(token_a: Address, token_b: Address) -> B256 {
    let (t0, t1) = sorted_jolt_tokens(token_a, token_b);
    keccak256((t0, t1).abi_encode())
}

/// `laneBase = keccak256(abi.encode(keccak("PrioUpdateRegistry.lane"), venue, uint256(laneIndex)))`.
pub fn jolt_lane_base(venue: Address, token_a: Address, token_b: Address) -> B256 {
    let lane = jolt_lane_index(token_a, token_b);
    let lane_u256 = U256::from_be_bytes(lane.0);
    let namespace = jolt_lane_namespace();
    keccak256((namespace, venue, lane_u256).abi_encode())
}

/// StateSpace virtual address for a Jolt pair.
pub fn jolt_virtual_address(venue: Address, token_a: Address, token_b: Address) -> Address {
    let (t0, t1) = sorted_jolt_tokens(token_a, token_b);
    let digest = keccak256(("JoltProp", venue, t0, t1).abi_encode());
    Address::from_word(digest)
}

/// Beacon slot -> Ethereum block timestamp.
pub fn jolt_block_time(slot: u64) -> u64 {
    JOLT_BEACON_GENESIS_TS + JOLT_SECS_PER_SLOT.saturating_mul(slot)
}

alloy::sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IJoltVenue {
        function getPairs() external view returns (address[2][] memory);
        function maxBalance(address token) external view returns (uint256);
        function quote(address tokenIn, address tokenOut, uint256 amountIn)
            external view returns (uint256);
        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut)
            external view returns (uint256);
    }
}

alloy::sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IJoltErc20 {
        function decimals() external view returns (uint8);
        function balanceOf(address owner) external view returns (uint256 balance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::b256;

    const UNI: Address = address!("0x1f9840a85d5af5bf1d1762f925bdaddc4201f984");
    const USDC: Address = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

    #[test]
    fn slot0_decode_roundtrip() {
        let word =
            U256::from_str_radix("c7f1eb0ae20b210036b01201a7a97170354f03ae304493e0005dc0", 16)
                .unwrap();
        let s = decode_jolt_slot0(word);
        assert_eq!(s.x, 219_841_844_404_747);
        assert_eq!(s.f160, 33);
        assert_eq!(s.f140, 875);
        assert_eq!(s.f120, 4609);
        assert_eq!(s.f90, 703_224_924);
        assert_eq!(s.f82, 13);
        assert_eq!(s.f52, 351_288_035);
        assert_eq!(s.f44, 4);
        assert_eq!(s.f24, 300_000);
        assert_eq!(s.f4, 1500);
        assert_eq!(encode_jolt_slot0(&s), word);
    }

    #[test]
    fn lane_and_virtual_address_match_testnet_vectors() {
        assert_eq!(
            jolt_lane_index(UNI, USDC),
            b256!("e2118b274d1efa3dabcfed61d712bfa21bd48107d9978b35e1d65c674a252829")
        );
        assert_eq!(
            jolt_lane_base(JOLT_VENUE_ADDRESS, UNI, USDC),
            b256!("bdae4692781a07e9bc616bef21088d1dad1f1c2a777268811d597d997c0643d2")
        );
        assert_eq!(
            jolt_virtual_address(JOLT_VENUE_ADDRESS, UNI, USDC),
            address!("0x951bfd62c945b33b7a92c2d0eeae2b85a271cdbe")
        );
    }
}
