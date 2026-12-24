//! Tempest propAMM 常量、ABI、lane 解码与虚拟地址。
//!
//! 协议机制见 `docs/tempest_prop/protocol.md`。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

pub const TEMPEST_CHAIN_ID: u64 = 1;
pub const TEMPEST_VENUE_ADDRESS: Address =
    address!("0x00000003f1ec2379e79F58E12EC6C4F51Ee92149");
pub const TEMPEST_VAULT_ADDRESS: Address =
    address!("0xC9d748e601d9984A43Da0b80E5b91dc28d31d9fB");
pub const TEMPEST_ORACLE_ADDRESS: Address =
    address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");
pub const TEMPEST_ROUTER_ADDRESS: Address =
    address!("0x4ddf368080cd7946db5b459ad591c350158175e1");
pub const TEMPEST_CREATION_BLOCK: u64 = 25_637_319;

/// `Swapped(sender, tokenIn, tokenOut, amountIn, amountOut, recipient)` topic0.
pub const TEMPEST_SWAPPED_EVENT: B256 =
    b256!("0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");
/// OpenZeppelin Pausable events.
pub const TEMPEST_PAUSED_EVENT: B256 =
    b256!("0x62e78cea01bee320cd4e420270b5ea74000d11b0c9f74754ebdbfc544b05a258");
pub const TEMPEST_UNPAUSED_EVENT: B256 =
    b256!("0x5db9ee0a495bf2e6ff9c91a7834c1ba4fdd244a5e8aa4e537bd38aeae4b073aa");
/// EIP-1967 proxy `Upgraded(address)`.
pub const TEMPEST_UPGRADED_EVENT: B256 =
    b256!("0xbc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b");
/// `OpenTakerAccessSet(bool)` — observed at block 25744018 with data word 1.
pub const TEMPEST_OPEN_TAKER_ACCESS_EVENT: B256 =
    b256!("0x69188bf428afc47cdfd11dc9c7749df09e655e0337630064679ac39aee12de6d");

pub const TEMPEST_BEACON_GENESIS_TS: u64 = 1_606_824_023;
pub const TEMPEST_SECS_PER_SLOT: u64 = 12;
pub const TEMPEST_NUM_BANDS: usize = 8;

sol! {
    #[sol(rpc)]
    interface ITempestToken {
        function balanceOf(address account) external view returns (uint256);
    }
}

sol! {
    #[sol(rpc)]
    interface ITempestVenue {
        struct TokenPair {
            address token0;
            address token1;
        }
        function getPairs() external view returns (TokenPair[] memory);
        function vault() external view returns (address);
        function oracle() external view returns (address);
        function paused() external view returns (bool);
        function openTakerAccess() external view returns (bool);
        function isActive(address tokenIn, address tokenOut) external view returns (bool);
        function laneFor(address tokenIn, address tokenOut) external view returns (uint256);
        function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut) external view returns (uint256);
    }
}

/// One of Tempest's 8 cumulative spread bands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempestBand {
    /// Cumulative upper bound in token0 raw units.
    pub limit: U256,
    /// 16-bit spread parameter (f).
    pub spread: u16,
}

/// Decoded Tempest lane (two registry slots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempestLaneState {
    pub update_timestamp: u64,
    /// mantissa * 10^exponent (18-decimal scaled quote price in trace terms).
    pub mid_scaled: U256,
    /// Number of valid entries in `bands` (live data has both 7 and 8).
    pub num_bands: u8,
    pub bands: [TempestBand; TEMPEST_NUM_BANDS],
}

fn pow10(exp: u8) -> Option<U256> {
    (exp <= 77).then(|| U256::from(10u8).pow(U256::from(exp)))
}

/// `keccak256("PrioUpdateRegistry.lane")`.
pub fn tempest_lane_namespace() -> B256 {
    keccak256(b"PrioUpdateRegistry.lane")
}

/// `keccak256(abi.encode(namespace, venue, laneIndex))` for the fixed registry.
pub fn tempest_lane_slot(venue: Address, lane_index: U256) -> B256 {
    let ns = tempest_lane_namespace();
    let mut buf = [0u8; 96];
    buf[..32].copy_from_slice(ns.as_slice());
    buf[44..64].copy_from_slice(venue.as_slice());
    buf[64..].copy_from_slice(&lane_index.to_be_bytes::<32>());
    keccak256(buf)
}

/// `1606824023 + 12 * slot`.
pub fn tempest_block_time(slot: u64) -> u64 {
    TEMPEST_BEACON_GENESIS_TS.saturating_add(slot.saturating_mul(TEMPEST_SECS_PER_SLOT))
}

/// Same virtual-address convention as dex-arbitrage's `pools_index` Tempest source.
pub fn tempest_virtual_address(venue: Address, token_a: Address, token_b: Address) -> Address {
    let (a, b) = if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    };
    Address::from_word(keccak256(("TempestProp", venue, a, b).abi_encode()))
}

/// Decode the two registry slots. Returns None on malformed/unsupported lanes.
pub fn decode_tempest_lane(slot0: U256, slot1: U256) -> Option<TempestLaneState> {
    let update_timestamp = (slot0 >> 224usize).to::<u64>();
    let num_slots = ((slot0 >> 216usize) & U256::from(0xffu8)).to::<u8>();
    if num_slots != 2 {
        return None;
    }
    // Registered lane slot1 is 5 x 48-bit bands in its low 240 bits.
    if (slot1 >> 240usize) != U256::ZERO {
        return None;
    }
    let payload = slot0 & ((U256::from(1u8) << 216usize) - U256::from(1u8));
    let low_bits = (payload & U256::from(0xffu8)).to::<u8>();
    // High nibble is the band count. The low nibble has been 2 on every sampled
    // lane but its semantics are NOT established; do not reject on it.
    let num_bands = (low_bits >> 4) as usize;
    if num_bands == 0 || num_bands > TEMPEST_NUM_BANDS {
        return None;
    }
    let mantissa = (payload >> 8usize) & ((U256::from(1u8) << 40usize) - U256::from(1u8));
    let exp = ((payload >> 48usize) & U256::from(0xffu8)).to::<u8>();
    let mid_scaled = mantissa.checked_mul(pow10(exp)? )?;

    let mut bands = [TempestBand::default(); TEMPEST_NUM_BANDS];
    let mut prev = U256::ZERO;
    for i in 0..num_bands {
        let v = if i < 3 {
            (payload >> (56usize + 48 * i)) & ((U256::from(1u8) << 48usize) - U256::from(1u8))
        } else {
            (slot1 >> (48 * (i - 3))) & ((U256::from(1u8) << 48usize) - U256::from(1u8))
        };
        let size_lo = v & U256::from(0x00ff_ffffu64);
        let size_exp = ((v >> 24usize) & U256::from(0xffu8)).to::<u8>();
        let spread = ((v >> 32usize) & U256::from(0xffffu64)).to::<u16>();
        let limit = size_lo.checked_mul(pow10(size_exp)? )?;
        if limit <= prev {
            return None;
        }
        bands[i] = TempestBand { limit, spread };
        prev = limit;
    }
    if mid_scaled.is_zero() {
        return None;
    }
    Some(TempestLaneState {
        update_timestamp,
        mid_scaled,
        num_bands: num_bands as u8,
        bands,
    })
}

/// Decode one laneFill field (24-bit mantissa, 8-bit decimal exponent).
pub fn decode_tempest_fill_word(word: u32) -> U256 {
    let exp = (word >> 24) as u8;
    let mantissa = U256::from(word & 0x00ff_ffff);
    mantissa * U256::from(10u8).pow(U256::from(exp))
}

/// Encode a laneFill amount with the contract's compact float: smallest decimal
/// exponent e such that ceil(value / 10^e) fits in 24 bits.
/// Example: 3,075,794,350,017,633,917 -> 0x0c2eeed3 (mant=3,075,795, e=12).
pub fn encode_tempest_fill_word(value: U256) -> Option<u32> {
    if value.is_zero() {
        return Some(0);
    }
    for exp in 0u32..=77 {
        let pow = U256::from(10u8).pow(U256::from(exp));
        let mantissa = value.checked_add(pow.checked_sub(U256::from(1u8))?)?.checked_div(pow)?;
        if mantissa <= U256::from(0x00ff_ffffu32) {
            return Some((exp << 24) | mantissa.to::<u32>());
        }
    }
    None
}
