//! Kipseli propAMM（Ethereum 主网）常量、ABI、lane 解码与地址。
//!
//! 机制与逆向证据见 `docs/kipseli_prop/{protocol,internal}.md`。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

pub const KIPSELI_CHAIN_ID: u64 = 1;
/// KipseliPropAMMWrapper：`Swapped` emitter、getPairs、quote/swap entrypoint。
pub const KIPSELI_VENUE_ADDRESS: Address = address!("0x71e790dd841c8A9061487cb3E78C288E75cE0B3d");
pub const KIPSELI_PROP_AMM_ADDRESS: Address =
    address!("0x5CDbE59400Cc2EFDCC2B54acca4a99FE00dD588c");
pub const KIPSELI_QUOTE_WRAPPER_ADDRESS: Address =
    address!("0x054F0377e07d2F460151F935Dffc4D880017E63a");
/// 也是 PUR lane target、Titan quoteAddress。
pub const KIPSELI_QUOTE_ENGINE_ADDRESS: Address =
    address!("0xC9A956B5196DFe110DEBE8781857Bc8B97d32091");
pub const KIPSELI_ADJUSTER_ADDRESS: Address =
    address!("0xAF09ADC07FF86a11F22ade44565F1E2C019e8B8C");
pub const KIPSELI_VAULT_ADDRESS: Address = address!("0xBEEB9EEE061925CC6d2122f05a4e6536f0feb000");
pub const KIPSELI_REGISTRY_ADDRESS: Address =
    address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");
pub const KIPSELI_ROUTER_ADDRESS: Address = address!("0x4ddf368080cd7946db5b459ad591c350158175e1");
pub const KIPSELI_USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
/// KipseliPropAMMWrapper deployment block (creation tx
/// 0x398d749c4223…; Etherscan block 25237982).
pub const KIPSELI_CREATION_BLOCK: u64 = 25_237_982;

pub const KIPSELI_LANE_INDEX: u64 = 0;
pub const KIPSELI_BEACON_GENESIS_TS: u64 = 1_606_824_023;
pub const KIPSELI_SECS_PER_SLOT: u64 = 12;
pub const KIPSELI_TIER_COUNT: usize = 5;
/// slot1 有 4 个 64-bit chunk（当前四个 base pair）。
pub const KIPSELI_CHUNK_COUNT: usize = 4;

/// `IPropAMM.Swapped` topic0，同 Tempest / Stelaxis。
///
/// 这是 wrapper 自己的 swap 事件，只覆盖 wrapper 入口；直接在 propAMM /
/// quoteWrapper 上执行的 swap 不发它，因此不能作为 vault 余额 / 同块
/// `used[tokenIn]` 的唯一账本来源。状态同步用
/// [`KIPSELI_QUOTE_WRAPPER_SWAP_EVENT`]。
pub const KIPSELI_SWAPPED_EVENT: B256 =
    b256!("0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");

/// `quoteWrapper` 实际执行 Kipseli swap 时发出的事件（源码未验证，名称未知）。
///
/// 只有 topic0、没有 indexed 参数；data 的前 4 个 word 依次是
/// `tokenIn, tokenOut, amountIn, amountOut`（后面还有 timestamp、recipient 等）。
/// 全部 swap 入口（wrapper、直接 propAMM、直接 quoteWrapper）都会发这条事件；
/// 它只用于推进同块 `used[tokenIn]`；vault 余额的权威实时来源是 ERC20
/// `Transfer`（见 [`KIPSELI_ERC20_TRANSFER_EVENT`]）。
pub const KIPSELI_QUOTE_WRAPPER_SWAP_EVENT: B256 =
    b256!("0xa441699ef46589494a7167a03b4dc78a5adfb1dbf33323acd42fbdd30a27c5b0");

/// ERC20 `Transfer(address,address,uint256)` topic（token 合约 emit）。
///
/// Kipseli vault 的 token0/token1 余额以 `from == vault || to == vault` 的
/// Transfer 为权威账本：它同时覆盖 swap 结算（wrapper/直接入口）与非 swap 的
/// 直接转账。quoteWrapper swap 事件只负责同块 `used[tokenIn]`，两条事件不能
/// 都改余额（会双计）。
pub const KIPSELI_ERC20_TRANSFER_EVENT: B256 =
    b256!("0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

/// adjuster `BadPenaltySet(uint256,address)` (address indexed in topic1):
/// global bad-side penalty parameter. It changes frequently on mainnet.
pub const KIPSELI_BAD_PENALTY_SET_EVENT: B256 =
    b256!("0xa270ea028f956a097f5a0a78db9cc82622dabe49f0084ae15b39333027a195e1");

/// adjuster `CurveSet(address,int256,int256,address)`: per-base slippage curve
/// A/B (token indexed in topic1, caller indexed in topic2, A/B in data).
pub const KIPSELI_CURVE_SET_EVENT: B256 =
    b256!("0xab01596ba8cef4e7023eddd0c19e63e2cf9f488ba6fddeffdea1de720a9c5253");

/// Engine `getListedTokens()` 在当前主网的顺序，也是 chunk index 的顺序。
pub const KIPSELI_KNOWN_BASES: [Address; KIPSELI_CHUNK_COUNT] = [
    address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), // WBTC
    address!("0xdAC17F958D2ee523a2206206994597C13D831ec7"), // USDT
    address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf"), // cbBTC
];

sol! {
    #[sol(rpc)]
    interface IKipseliToken {
        function balanceOf(address account) external view returns (uint256);
    }
}

sol! {
    #[sol(rpc)]
    interface IKipseliWrapper {
        struct TokenPair {
            address token0;
            address token1;
        }
        function getPairs() external view returns (TokenPair[] memory);
        function propAMM() external view returns (address);
        function quoteWrapper() external view returns (address);
        function QUOTE_TOKEN() external view returns (address);
        function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
        function swap(
            address tokenIn,
            address tokenOut,
            uint256 amountIn,
            uint256 minOutAmount,
            address recipient,
            uint256 deadline
        ) external returns (uint256);
        function isActive(address tokenIn, address tokenOut) external view returns (bool);
    }
}

sol! {
    #[sol(rpc)]
    interface IKipseliQuoteEngine {
        /// 返回 engine 的 token 列表；其顺序就是 slot1 chunk 的顺序。
        function getListedTokens() external view returns (address[] memory);
    }
}

sol! {
    #[sol(rpc)]
    interface IKipseliAdjuster {
        function slippageCurve(address token) external view returns (uint256, uint256);
        function caps(address token) external view returns (uint256);
        function tokenTargetBalance(address token) external view returns (uint256);
        function badPenaltyIn1M() external view returns (uint256);
        function CURVE_RESOLUTION() external view returns (uint256);
        function minSlippageInBps() external view returns (int256);
    }
}

/// One 64-bit slot1 chunk. `q` is the 50-bit Q25 numerator, not `P`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KipseliChunk {
    pub q25: u64,
    pub spread: u16,
}

/// Decoded Kipseli lane for one base pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KipseliLaneState {
    pub update_timestamp: u64,
    pub chunk: KipseliChunk,
}

/// 5-point tier configuration for both USDC-relative directions.
///
/// `buy_*` is USDC -> base (A/B); `sell_*` is base -> USDC (C/D).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KipseliTierConfig {
    pub buy_amounts: [U256; KIPSELI_TIER_COUNT],
    pub buy_params: [U256; KIPSELI_TIER_COUNT],
    pub sell_amounts: [U256; KIPSELI_TIER_COUNT],
    pub sell_params: [U256; KIPSELI_TIER_COUNT],
}

/// `keccak256("PrioUpdateRegistry.lane")`.
pub fn kipseli_lane_namespace() -> B256 {
    keccak256(b"PrioUpdateRegistry.lane")
}

/// `keccak256(abi.encode(namespace, quoteEngine, laneIndex))`.
///
/// Kipseli 的 PUR target 是 quoteEngine（`0xC9A956…`），不是 wrapper，
/// 也不是 registry 自身。
pub fn kipseli_lane_slot(quote_engine: Address, lane_index: U256) -> B256 {
    let ns = kipseli_lane_namespace();
    let mut buf = [0u8; 96];
    buf[..32].copy_from_slice(ns.as_slice());
    buf[44..64].copy_from_slice(quote_engine.as_slice());
    buf[64..].copy_from_slice(&lane_index.to_be_bytes::<32>());
    keccak256(buf)
}

/// `1606824023 + 12*slot`.
pub fn kipseli_block_time(slot: u64) -> u64 {
    KIPSELI_BEACON_GENESIS_TS.saturating_add(slot.saturating_mul(KIPSELI_SECS_PER_SLOT))
}

/// 与 dex-arbitrage `pools_index/kipseli.rs` 的约定逐字节一致。
pub fn kipseli_virtual_address(
    quote_engine: Address,
    token_a: Address,
    token_b: Address,
) -> Address {
    let (a, b) = if token_a < token_b {
        (token_a, token_b)
    } else {
        (token_b, token_a)
    };
    Address::from_word(keccak256(("KipseliProp", quote_engine, a, b).abi_encode()))
}

/// Decoded lane status for one chunk.
///
/// `Unsupported` is a layout we do not understand (or a chunk outside the
/// current 4-chunk slot1); `Inactive` is a valid current lane with q25 == 0
/// (the pair is quoting zero / disabled). Titan metrics should count them
/// separately instead of folding both into `malformed_rejected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KipseliLaneDecode {
    Active(KipseliLaneState),
    Inactive,
    Unsupported,
}

/// Decode one chunk with an explicit status (Titan path).
///
/// `num_slots >= 2` is accepted: adding a third lane word must not stop the
/// already-listed four bases from updating. The chunk index is still bounded by
/// the 4 chunks currently packed in slot1 (`KIPSELI_CHUNK_COUNT`); a new base
/// outside those needs an explicit layout extension (init rejects it).
pub fn decode_kipseli_lane_status(
    slot0: U256,
    slot1: U256,
    chunk_index: usize,
) -> KipseliLaneDecode {
    if chunk_index >= KIPSELI_CHUNK_COUNT {
        return KipseliLaneDecode::Unsupported;
    }
    let update_timestamp = (slot0 >> 224usize).to::<u64>();
    let num_slots = ((slot0 >> 216usize) & U256::from(0xffu8)).to::<u8>();
    if num_slots < 2 {
        return KipseliLaneDecode::Unsupported;
    }
    let raw = (slot1 >> (64usize * chunk_index)) & U256::from(u64::MAX);
    let q25 = (raw & U256::from((1u64 << 50) - 1)).to::<u64>();
    if q25 == 0 {
        return KipseliLaneDecode::Inactive;
    }
    let spread = ((raw >> 50usize) & U256::from(0x3fffu16)).to::<u16>();
    KipseliLaneDecode::Active(KipseliLaneState {
        update_timestamp,
        chunk: KipseliChunk { q25, spread },
    })
}

/// Decode an active lane for one chunk (returns None for inactive/unsupported).
pub fn decode_kipseli_lane(
    slot0: U256,
    slot1: U256,
    chunk_index: usize,
) -> Option<KipseliLaneState> {
    match decode_kipseli_lane_status(slot0, slot1, chunk_index) {
        KipseliLaneDecode::Active(lane) => Some(lane),
        KipseliLaneDecode::Inactive | KipseliLaneDecode::Unsupported => None,
    }
}

/// Decode the engine's 21-word tier getter (`0xd1b44148(token)`).
/// `words` must be 4 × 5 control values + a trailing word.
pub fn decode_kipseli_tier_config(words: &[U256]) -> Option<KipseliTierConfig> {
    if words.len() < 21 {
        return None;
    }
    let arr = |start: usize| -> [U256; KIPSELI_TIER_COUNT] {
        let mut a = [U256::ZERO; KIPSELI_TIER_COUNT];
        a.copy_from_slice(&words[start..start + KIPSELI_TIER_COUNT]);
        a
    };
    let cfg = KipseliTierConfig {
        buy_amounts: arr(0),
        buy_params: arr(5),
        sell_amounts: arr(10),
        sell_params: arr(15),
    };
    // All four threshold arrays must be non-zero and strictly increasing.
    for xs in [&cfg.buy_amounts, &cfg.sell_amounts] {
        if xs.iter().any(|x| x.is_zero()) {
            return None;
        }
        if xs.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
    }
    Some(cfg)
}

/// Return the ABI encoding of the engine tier getter call.
pub fn kipseli_tier_call(token: Address) -> Vec<u8> {
    let mut data = vec![0xd1, 0xb4, 0x41, 0x48];
    data.extend_from_slice(&token.abi_encode());
    data
}

/// Decode the ABI return of `getListedTokens()`.
pub fn decode_listed_tokens(data: &[u8]) -> Option<Vec<Address>> {
    <Vec<Address> as SolValue>::abi_decode(data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    #[test]
    fn lane_slot_matches_titan_base() {
        let expected =
            B256::from_str("0x25c009fc7d8173c87c44eba2110cf042b3bb2f5c82befc107f5eb2e25d05b649")
                .unwrap();
        assert_eq!(
            kipseli_lane_slot(KIPSELI_QUOTE_ENGINE_ADDRESS, U256::ZERO),
            expected
        );
    }

    #[test]
    fn virtual_address_matches_pools_index_convention() {
        let a = kipseli_virtual_address(KIPSELI_QUOTE_ENGINE_ADDRESS, WETH, USDC);
        let b = kipseli_virtual_address(KIPSELI_QUOTE_ENGINE_ADDRESS, USDC, WETH);
        assert_eq!(a, b);
        let direct =
            keccak256(("KipseliProp", KIPSELI_QUOTE_ENGINE_ADDRESS, USDC, WETH).abi_encode());
        assert_eq!(a, Address::from_word(direct));
    }

    #[test]
    fn decode_chunks_is_low_to_high() {
        let slot0 =
            U256::from_str("0x6b2d072f020000000000000000000000000000000000000200000b72973c6191")
                .unwrap();
        let slot1 =
            U256::from_str("0x0020017905391d6c0024000001ff8c170034017906ad4928001c000c31176e8a")
                .unwrap();
        let weth = decode_kipseli_lane(slot0, slot1, 0).unwrap();
        assert_eq!(weth.update_timestamp, 0x6b2d072f);
        assert_eq!(weth.chunk.spread, 7);
        let wbtc = decode_kipseli_lane(slot0, slot1, 1).unwrap();
        assert_eq!(wbtc.chunk.spread, 13);
        let cb = decode_kipseli_lane(slot0, slot1, 3).unwrap();
        assert_eq!(cb.chunk.spread, 8);
    }

    #[test]
    fn malformed_lane_is_rejected() {
        assert!(decode_kipseli_lane(U256::ZERO, U256::ZERO, 0).is_none());
        assert!(decode_kipseli_lane(U256::ZERO, U256::ZERO, 4).is_none());
    }

    #[test]
    fn lane_status_distinguishes_inactive_unsupported_and_extra_slots() {
        let slot0 =
            U256::from_str("0x6b2d072f020000000000000000000000000000000000000200000b72973c6191")
                .unwrap();
        let slot1 =
            U256::from_str("0x0020017905391d6c0024000001ff8c170034017906ad4928001c000c31176e8a")
                .unwrap();

        // numSlots >= 2 must still decode the existing four slot1 chunks.
        let num3 = (slot0 & !(U256::from(0xffu8) << 216usize)) | (U256::from(3u8) << 216usize);
        assert!(matches!(
            decode_kipseli_lane_status(num3, slot1, 0),
            KipseliLaneDecode::Active(_)
        ));
        assert!(decode_kipseli_lane(num3, slot1, 0).is_some());

        // q25 == 0 is a valid inactive lane, not malformed.
        assert_eq!(
            decode_kipseli_lane_status(slot0, U256::ZERO, 0),
            KipseliLaneDecode::Inactive
        );
        assert!(decode_kipseli_lane(slot0, U256::ZERO, 0).is_none());
        // Unknown layout and out-of-range chunks stay unsupported.
        let num1 = (slot0 & !(U256::from(0xffu8) << 216usize)) | (U256::from(1u8) << 216usize);
        assert_eq!(
            decode_kipseli_lane_status(num1, slot1, 0),
            KipseliLaneDecode::Unsupported
        );
        assert_eq!(
            decode_kipseli_lane_status(slot0, slot1, 4),
            KipseliLaneDecode::Unsupported
        );
    }
}
