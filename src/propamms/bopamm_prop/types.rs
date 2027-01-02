//! bopAMM (BopAmm) 常量、ABI、PUR lane 解码与虚拟地址。
//!
//! 机制、位布局与对拍证据见 `docs/bopamm_prop/{protocol,internal}.md`。
//! 2026-12-26 实测：`slots[0]` 是 1 个保留 bit + 最多 5 个 43-bit maker
//! record（makerId 8 / basePriceTicks 24 / minLots 11）；`numSlots` = 1 +
//! maker 档位 word 数。详见 protocol.md §3。

use alloy::{
    primitives::{address, b256, keccak256, Address, B256, U256},
    sol,
    sol_types::SolValue,
};
use serde::{Deserialize, Serialize};

pub const BOPAMM_CHAIN_ID: u64 = 1;
pub const BOPAMM_VENUE_ADDRESS: Address = address!("0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a");
pub const BOPAMM_ROUTER_ADDRESS: Address = address!("0xB098881c587f623FAC85eAe60809bEE7A174CeE7");
pub const BOPAMM_PRICING_ADDRESS: Address = address!("0xb09999a44e3240193193be9dd99cc73c8cc945a6");
pub const BOPAMM_REGISTRY_ADDRESS: Address = address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81");
pub const BOPAMM_USDC_ADDRESS: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

pub const BOPAMM_BEACON_GENESIS_TS: u64 = 1_606_824_023;
pub const BOPAMM_SECS_PER_SLOT: u64 = 12;

/// `MakerFill(uint8,address,address,uint256,uint256)` topic0.
pub const BOPAMM_MAKER_FILL_EVENT: B256 =
    b256!("ea517215d352d6f050ff2edf87054f872fa70a812f2b81c555ad79f8a398d678");
/// OZ Pausable `Paused(address)` topic0.
pub const BOPAMM_PAUSED_EVENT: B256 =
    b256!("62e78cea01bee320cd4e420270b5ea74000d11b0c9f74754ebdbfc544b05a258");
/// OZ Pausable `Unpaused(address)` topic0.
pub const BOPAMM_UNPAUSED_EVENT: B256 =
    b256!("5db9ee0a495bf2e6ff9c91a7834c1ba4fdd244a5e8aa4e537bd38aeae4b073aa");
/// Informational only: `Swapped(...)` is NOT used to mutate the book.
pub const BOPAMM_SWAPPED_EVENT: B256 =
    b256!("1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d");

/// Maximum maker records in a 216-bit header: 1 reserved bit + 5*43 bits.
pub const BOPAMM_MAX_MAKERS: usize = 5;
pub const BOPAMM_MAX_NUM_SLOTS: usize = 1 + BOPAMM_MAX_MAKERS;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BopAmmLevel {
    pub offset_ticks: u16,
    pub lots: u16,
}

impl BopAmmLevel {
    /// Validate a level's tick price and return `(price_ticks, lots)`.
    /// `is_buy == true` means the ask side (price = base + offset).
    pub fn price_ticks(&self, base_price_ticks: u32, is_buy: bool) -> Option<u32> {
        if is_buy {
            base_price_ticks.checked_add(self.offset_ticks as u32)
        } else {
            base_price_ticks.checked_sub(self.offset_ticks as u32)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BopAmmMaker {
    pub maker_id: u8,
    pub base_price_ticks: u32,
    pub min_lots: u16,
    /// storage 顺序，不按价格排序。
    pub bids: [BopAmmLevel; 5],
    pub asks: [BopAmmLevel; 5],
}

impl Default for BopAmmMaker {
    fn default() -> Self {
        Self {
            maker_id: 0,
            base_price_ticks: 0,
            min_lots: 0,
            bids: [BopAmmLevel::default(); 5],
            asks: [BopAmmLevel::default(); 5],
        }
    }
}

/// 一条 asset lane 的 book（多 maker）。`num_slots == 1 + makers.len()`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BopAmmBook {
    pub update_timestamp: u32,
    pub num_slots: u8,
    pub makers: Vec<BopAmmMaker>,
}

impl Default for BopAmmBook {
    fn default() -> Self {
        Self {
            update_timestamp: 0,
            num_slots: 0,
            makers: Vec::new(),
        }
    }
}

/// Decode a lane from `words[0]` (full word0) + `words[1..num_slots]`.
///
/// Current production is multi-maker: header is 1 reserved bit + up to five
/// 43-bit maker records.  Early (single-maker) analysis read the leading
/// zero bit as part of a 9-bit maker id; both agree only when there is a
/// single record with id < 128.  We always use the current layout.
pub fn decode_bopamm_book(words: &[U256]) -> Option<BopAmmBook> {
    let word0 = *words.first()?;
    let num_slots = ((word0 >> 216usize) & U256::from(0xffu64)).to::<u64>() as u8;
    if !(2..=BOPAMM_MAX_NUM_SLOTS as u8).contains(&num_slots) {
        return None;
    }
    if words.len() < num_slots as usize {
        return None;
    }
    let update_timestamp = (word0 >> 224usize).to::<u32>();
    let slots0_mask = (U256::from(1u64) << 216usize) - U256::from(1u64);
    let slots0 = word0 & slots0_mask;
    let record_mask = (U256::from(1u64) << 43usize) - U256::from(1u64);

    let n_makers = num_slots as usize - 1;
    let mut makers = Vec::with_capacity(n_makers);
    for k in 0..n_makers {
        let shift = 216usize - (1 + 43 * (k + 1));
        let rec = (slots0 >> shift) & record_mask;
        let maker_id = (rec >> 35usize).to::<u64>() as u8;
        if maker_id == 0 {
            return None; // reserved sentinel: a record read via numSlots is active
        }
        let base_price_ticks = ((rec >> 11usize) & U256::from(0xffffffu64)).to::<u32>();
        let min_lots = (rec & U256::from(0x7ffu64)).to::<u64>() as u16;
        let word = words[1 + k];

        let mut bids = [BopAmmLevel::default(); 5];
        let mut asks = [BopAmmLevel::default(); 5];
        for i in 0..10usize {
            let chunk = (word >> (256usize - 24 * (i + 1))) & U256::from(0xffffffu64);
            let level = BopAmmLevel {
                offset_ticks: (chunk >> 12usize).to::<u64>() as u16,
                lots: (chunk & U256::from(0xfffu64)).to::<u64>() as u16,
            };
            if i < 5 {
                bids[i] = level;
            } else {
                asks[i - 5] = level;
            }
        }
        // Solidity checked subtraction panics `0x4e487b71..11`; treat such a
        // lane as malformed rather than allowing an invalid quote.
        for level in bids {
            if level.lots != 0 && level.offset_ticks as u32 > base_price_ticks {
                return None;
            }
        }
        for level in asks {
            // priceTicks may grow past 24 bits; only overflow of u32 matters.
            if level.lots != 0
                && base_price_ticks
                    .checked_add(level.offset_ticks as u32)
                    .is_none()
            {
                return None;
            }
        }
        makers.push(BopAmmMaker {
            maker_id,
            base_price_ticks,
            min_lots,
            bids,
            asks,
        });
    }
    Some(BopAmmBook {
        update_timestamp,
        num_slots,
        makers,
    })
}

/// Test / stateOverride helper: encode a 43-bit maker record.
pub fn encode_bopamm_maker_record(maker_id: u8, base_price_ticks: u32, min_lots: u16) -> U256 {
    (U256::from(maker_id) << 35usize)
        | (U256::from(base_price_ticks) << 11usize)
        | U256::from(min_lots)
}

/// Test / stateOverride helper: encode one maker level word (5 bid + 5 ask
/// chunks, 24 bits each, with the trailing 16 reserved bits = 0).
pub fn encode_bopamm_level_word(maker: &BopAmmMaker) -> U256 {
    let mut word = U256::ZERO;
    for level in maker.bids.iter().chain(maker.asks.iter()) {
        let chunk = (U256::from(level.offset_ticks) << 12usize) | U256::from(level.lots);
        word = (word << 24usize) | chunk;
    }
    word << 16usize
}

/// Encode `(timestamp, numSlots, slots0)` + maker words (for tests / fixtures).
pub fn encode_bopamm_lane(update_timestamp: u32, makers: &[BopAmmMaker]) -> Vec<U256> {
    let mut slots0 = U256::ZERO;
    for (k, maker) in makers.iter().enumerate() {
        let shift = 216usize - (1 + 43 * (k + 1));
        slots0 |=
            encode_bopamm_maker_record(maker.maker_id, maker.base_price_ticks, maker.min_lots)
                << shift;
    }
    let num_slots = 1 + makers.len() as u64;
    let word0 =
        (U256::from(update_timestamp) << 224usize) | (U256::from(num_slots) << 216usize) | slots0;
    let mut out = Vec::with_capacity(1 + makers.len());
    out.push(word0);
    for maker in makers {
        out.push(encode_bopamm_level_word(maker));
    }
    out
}

/// `keccak256("PrioUpdateRegistry.lane")`.
pub fn bopamm_lane_namespace() -> B256 {
    keccak256(b"PrioUpdateRegistry.lane")
}

/// `laneBase = keccak256(abi.encode(namespace, pricing, uint256(assetId)))`.
pub fn bopamm_lane_base(pricing: Address, asset_id: u8) -> B256 {
    keccak256((bopamm_lane_namespace(), pricing, U256::from(asset_id)).abi_encode())
}

/// Add a small word index to a B256 slot (laneBase + i).
pub fn bopamm_slot_plus(base: B256, index: u8) -> B256 {
    let v = U256::from_be_bytes(base.0) + U256::from(index);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    B256::from(out)
}

pub fn sorted_bopamm_tokens(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// StateSpace virtual address for one BopAmm direct pool.
pub fn bopamm_virtual_address(venue: Address, token_a: Address, token_b: Address) -> Address {
    let (t0, t1) = sorted_bopamm_tokens(token_a, token_b);
    let digest = keccak256(("BopAmmProp", venue, t0, t1).abi_encode());
    Address::from_word(digest)
}

pub fn bopamm_block_time(slot: u64) -> u64 {
    BOPAMM_BEACON_GENESIS_TS + BOPAMM_SECS_PER_SLOT.saturating_mul(slot)
}

sol! {
    #[sol(rpc)]
    interface IBopAmmVenue {
        function pricing() external view returns (address);
        function usdc() external view returns (address);
        function paused() external view returns (bool);
        function quote(address tokenIn, address tokenOut, uint256 amountIn) external view returns (uint256);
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
    #[sol(rpc)]
    interface IBopAmmPricing {
        struct AssetConfig {
            address tokenAddress;
            uint8 decimals;
            uint32 tickSize;
            uint64 lotSize;
            uint64 assetMinBase;
        }
        struct LevelView {
            uint8 makerId;
            uint32 priceTicks;
            uint16 lots;
        }
        function getAssetIds() external view returns (uint8[] memory);
        function getBook(uint8 assetId, uint8 side) external view returns (LevelView[] memory);
        function getAssetConfig(uint8 assetId) external view returns (AssetConfig memory);
        function prioRegistry() external view returns (address);
        function assetIdOfStrict(address token) external view returns (uint8);
    }
}

sol! {
    #[sol(rpc)]
    interface IBopAmmErc20 {
        function decimals() external view returns (uint8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maker(id: u8, base: u32, bids: [(u16, u16); 5], asks: [(u16, u16); 5]) -> BopAmmMaker {
        BopAmmMaker {
            maker_id: id,
            base_price_ticks: base,
            min_lots: 0,
            bids: bids.map(|(off, lots)| BopAmmLevel {
                offset_ticks: off,
                lots,
            }),
            asks: asks.map(|(off, lots)| BopAmmLevel {
                offset_ticks: off,
                lots,
            }),
        }
    }

    #[test]
    fn lane_base_matches_cast_vector() {
        assert_eq!(
            bopamm_lane_base(BOPAMM_PRICING_ADDRESS, 1),
            b256!("1fd1c7879134a4dcfaf535985d68faba9674dc184b05b94e167efbe9c2b3da73")
        );
        let base = bopamm_lane_base(BOPAMM_PRICING_ADDRESS, 1);
        assert_eq!(
            bopamm_slot_plus(base, 3),
            b256!("1fd1c7879134a4dcfaf535985d68faba9674dc184b05b94e167efbe9c2b3da76")
        );
    }

    #[test]
    fn decodes_real_26713641_word0_header() {
        let words = [
            U256::from_str_radix(
                "6b2f891704010132198000902642d0001004c88a000000000000000000000000",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "05200c0ef01818c02136302e5d702e0c803916507320209f3d90d964d0d90000",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "02d13f00000000000000000000000002e13f0000000000000000000000000000",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "0104fc033fff080fff0f5fff00000001027e01227e038fff085fff0fbfff0000",
                16,
            )
            .unwrap(),
        ];
        let book = decode_bopamm_book(&words).unwrap();
        assert_eq!(book.update_timestamp, 1_798_277_399);
        assert_eq!(book.num_slots, 4);
        assert_eq!(book.makers.len(), 3);
        assert_eq!(
            book.makers
                .iter()
                .map(|m| (m.maker_id, m.base_price_ticks, m.min_lots))
                .collect::<Vec<_>>(),
            vec![(2, 156_723, 0), (9, 156_717, 0), (8, 156_741, 0)]
        );
        assert_eq!(
            book.makers[0].bids[0],
            BopAmmLevel {
                offset_ticks: 82,
                lots: 12
            }
        );
        assert_eq!(
            book.makers[0].asks[0],
            BopAmmLevel {
                offset_ticks: 200,
                lots: 57
            }
        );
        assert_eq!(
            book.makers[1].bids[0],
            BopAmmLevel {
                offset_ticks: 45,
                lots: 319
            }
        );
        assert_eq!(
            book.makers[2].asks[0],
            BopAmmLevel {
                offset_ticks: 16,
                lots: 638
            }
        );
        // roundtrip
        assert_eq!(
            encode_bopamm_lane(book.update_timestamp, &book.makers),
            words.to_vec()
        );
    }

    #[test]
    fn single_maker_legacy_layout_decodes_as_record_zero() {
        // Real stale WBTC lane at block ~26713641: ts, numSlots=2, maker 7,
        // base 490111, minLots=1. (We only assert the header here.)
        let word0 = U256::from_str_radix(
            "6b2f4963020383bd3f8010000000000000000000000000000000000000000000",
            16,
        )
        .unwrap();
        let hdr = word0 & ((U256::from(1u64) << 216usize) - U256::from(1u64));
        let rec =
            (hdr >> (216usize - 44usize)) & ((U256::from(1u64) << 43usize) - U256::from(1u64));
        // old single-maker 9-bit view: maker 7
        assert_eq!((hdr >> 207usize).to::<u64>(), 7);
        // new record view: maker 7, base 490111, min 1
        assert_eq!((rec >> 35usize).to::<u64>() as u8, 7);
        assert_eq!(
            ((rec >> 11usize) & U256::from(0xffffffu64)).to::<u64>(),
            490_111
        );
        assert_eq!((rec & U256::from(0x7ffu64)).to::<u64>(), 1);
    }

    #[test]
    fn maker_words_roundtrip_and_reject_bid_underflow() {
        let m = maker(
            3,
            100_000,
            [(0, 1), (1, 2), (2, 3), (3, 4), (4, 5)],
            [(5, 6), (6, 0), (7, 8), (8, 0), (9, 10)],
        );
        let words = encode_bopamm_lane(123, &[m.clone()]);
        let got = decode_bopamm_book(&words).unwrap();
        assert_eq!(got.makers, vec![m]);

        let mut bad = got.makers[0].clone();
        bad.base_price_ticks = 1;
        bad.bids[2] = BopAmmLevel {
            offset_ticks: 2,
            lots: 1,
        };
        let words = encode_bopamm_lane(123, &[bad]);
        assert!(decode_bopamm_book(&words).is_none());
    }

    #[test]
    fn num_slots_bounds_and_single_maker_compat() {
        let m = maker(1, 100_000, [(0, 1); 5], [(0, 1); 5]);
        let words = encode_bopamm_lane(123, &[m]);
        assert_eq!(decode_bopamm_book(&words).unwrap().num_slots, 2);
        // numSlots=7 is over the 1+5 record bound
        let mut bad = words.clone();
        bad[0] = (bad[0] & !(U256::from(0xffu64) << 216usize)) | (U256::from(7u64) << 216usize);
        assert!(decode_bopamm_book(&bad).is_none());
    }
}
