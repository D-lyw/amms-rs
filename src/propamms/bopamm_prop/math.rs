//! bopAMM per-lane exact-in math (current multi-maker mainnet semantics).
//!
//! The contract does NOT sort a maker's ladder by price and does NOT globally
//! sort all levels.  Each maker is a storage-ordered FIFO; the next level is
//! chosen by comparing the current heads across makers (k-way merge, tie ->
//! lower header record index).  `min_lots` is per maker and a maker whose
//! fill is below it is dropped and the walk restarts.
//!
//! See `docs/bopamm_prop/protocol.md` §5 and `internal.md` §4–§6.

use alloy::primitives::U256;
use serde::{Deserialize, Serialize};

use super::types::{BopAmmBook, BopAmmLevel, BopAmmMaker};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BopAmmSide {
    /// USDC -> base: eat asks.
    BuyBase,
    /// base -> USDC: eat bids.
    SellBase,
}

impl BopAmmSide {
    pub fn is_buy(self) -> bool {
        matches!(self, Self::BuyBase)
    }
}

/// Per-asset config needed by the pure math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BopAmmLaneSpec {
    pub decimals: u8,
    pub tick_size: u32,
    pub lot_size: U256,
    pub asset_min_base: U256,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BopAmmQuoteError {
    InsufficientLiquidity,
    ZeroOutput,
    BelowAssetMinimum,
    Arithmetic,
}

impl BopAmmQuoteError {
    pub fn message(self) -> &'static str {
        match self {
            Self::InsufficientLiquidity => "bopamm: InsufficientLiquidity",
            Self::ZeroOutput => "bopamm: zero output for non-zero input",
            Self::BelowAssetMinimum => "bopamm: BelowAssetMinimum",
            Self::Arithmetic => "bopamm: arithmetic overflow/underflow",
        }
    }
}

/// One consumed level in an accepted walk (for `simulate_swap_mut`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BopAmmLevelFill {
    pub maker_index: usize,
    pub level_index: usize,
    /// base raw consumed from this level: buy = output base, sell = input base.
    pub base_consumed: U256,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BopAmmWalk {
    pub amount_out: U256,
    pub fills: Vec<BopAmmLevelFill>,
}

struct WalkScratch {
    amount_out: U256,
    fills: Vec<BopAmmLevelFill>,
    fill_base: Vec<U256>,
}

fn pow10(decimals: u8) -> Option<U256> {
    let mut d = U256::from(1u64);
    for _ in 0..decimals {
        d = d.checked_mul(U256::from(10u64))?;
    }
    Some(d)
}

fn level(maker: &BopAmmMaker, is_buy: bool, index: usize) -> BopAmmLevel {
    if is_buy {
        maker.asks[index]
    } else {
        maker.bids[index]
    }
}

/// One walk pass over `active` makers (no minLots filtering).  Returns None
/// when the input cannot be fully consumed (=> InsufficientLiquidity).
fn walk_once(
    book: &BopAmmBook,
    spec: &BopAmmLaneSpec,
    side: BopAmmSide,
    amount_in: U256,
    active: &[bool],
) -> Option<WalkScratch> {
    let is_buy = side.is_buy();
    let n = book.makers.len();
    if spec.lot_size.is_zero() || spec.tick_size == 0 {
        return None;
    }
    let d = pow10(spec.decimals)?;
    let lot = spec.lot_size;
    let tick = U256::from(spec.tick_size);

    let mut pos = vec![0usize; n];
    let mut fill_base = vec![U256::ZERO; n];
    let mut fills: Vec<BopAmmLevelFill> = Vec::new();
    let mut rem = amount_in;
    let mut out = U256::ZERO;

    while rem > U256::ZERO {
        // Advance each active maker's FIFO pointer over empty chunks and pick
        // the best current head; ties keep the smaller header index.
        let mut best: Option<(usize, u32)> = None;
        for (k, is_active) in active.iter().copied().enumerate() {
            if !is_active {
                continue;
            }
            while pos[k] < 5 && level(&book.makers[k], is_buy, pos[k]).lots == 0 {
                pos[k] += 1;
            }
            if pos[k] >= 5 {
                continue;
            }
            let lvl = level(&book.makers[k], is_buy, pos[k]);
            let price_ticks = lvl.price_ticks(book.makers[k].base_price_ticks, is_buy)?;
            let better = match best {
                None => true,
                Some((_, bp)) => {
                    if is_buy {
                        price_ticks < bp
                    } else {
                        price_ticks > bp
                    }
                }
            };
            if better {
                best = Some((k, price_ticks));
            }
        }
        let (k, price_ticks) = best?;
        let lvl = level(&book.makers[k], is_buy, pos[k]);
        let s = U256::from(lvl.lots).checked_mul(lot)?;
        let p = U256::from(price_ticks).checked_mul(tick)?;
        if p.is_zero() {
            return None;
        }

        let level_index = pos[k];
        let consumed_base: U256;
        if is_buy {
            // USDC -> base, eat asks.
            let cap_cost = s.checked_mul(p)?.checked_div(d)?;
            if rem >= cap_cost {
                out = out.checked_add(s)?;
                rem = rem.checked_sub(cap_cost)?;
                consumed_base = s;
                pos[k] += 1;
            } else {
                let got = rem.checked_mul(d)?.checked_div(p)?;
                out = out.checked_add(got)?;
                consumed_base = got;
                rem = U256::ZERO;
            }
        } else {
            // base -> USDC, eat bids (whole level consumes s base raw).
            if rem >= s {
                let got = s.checked_mul(p)?.checked_div(d)?;
                out = out.checked_add(got)?;
                rem = rem.checked_sub(s)?;
                consumed_base = s;
                pos[k] += 1;
            } else {
                let got = rem.checked_mul(p)?.checked_div(d)?;
                out = out.checked_add(got)?;
                consumed_base = rem;
                rem = U256::ZERO;
            }
        }
        fills.push(BopAmmLevelFill {
            maker_index: k,
            level_index,
            base_consumed: consumed_base,
        });
        fill_base[k] += consumed_base;
    }

    Some(WalkScratch {
        amount_out: out,
        fills,
        fill_base,
    })
}

/// Pure exact-in quote for one asset lane (no freshness / paused gate).
pub fn quote_direct(
    book: &BopAmmBook,
    spec: &BopAmmLaneSpec,
    side: BopAmmSide,
    amount_in: U256,
) -> Result<BopAmmWalk, BopAmmQuoteError> {
    let n = book.makers.len();
    let mut active = vec![true; n];

    loop {
        let Some(fresh) = walk_once(book, spec, side, amount_in, &active) else {
            return Err(BopAmmQuoteError::InsufficientLiquidity);
        };
        if amount_in > U256::ZERO && fresh.amount_out.is_zero() {
            return Err(BopAmmQuoteError::ZeroOutput);
        }

        let mut dropped = false;
        if !spec.lot_size.is_zero() {
            for (k, is_active) in active.iter_mut().enumerate() {
                if !*is_active || fresh.fill_base[k].is_zero() {
                    continue;
                }
                let filled_lots = fresh.fill_base[k] / spec.lot_size;
                if filled_lots < U256::from(book.makers[k].min_lots) {
                    *is_active = false;
                    dropped = true;
                }
            }
        }
        if dropped {
            if !active.iter().any(|x| *x) {
                return Err(BopAmmQuoteError::InsufficientLiquidity);
            }
            continue; // restart the walk with the same original amount
        }

        let total_base = if side.is_buy() {
            fresh.amount_out
        } else {
            amount_in
        };
        if total_base < spec.asset_min_base {
            return Err(BopAmmQuoteError::BelowAssetMinimum);
        }
        return Ok(BopAmmWalk {
            amount_out: fresh.amount_out,
            fills: fresh.fills,
        });
    }
}

/// Two-leg USDC bridge quote: sell `amount_in` in `book_in`, then buy with the
/// resulting USDC in `book_out`.  This mirrors `BopAmm.quote` for a non-USDC
/// pair; the actual pools only build asset/USDC direct pools.
pub fn quote_cross(
    book_in: &BopAmmBook,
    spec_in: &BopAmmLaneSpec,
    book_out: &BopAmmBook,
    spec_out: &BopAmmLaneSpec,
    amount_in: U256,
) -> Result<(U256, U256), BopAmmQuoteError> {
    let first = quote_direct(book_in, spec_in, BopAmmSide::SellBase, amount_in)?;
    let second = quote_direct(book_out, spec_out, BopAmmSide::BuyBase, first.amount_out)?;
    Ok((first.amount_out, second.amount_out))
}

/// Deduct one maker's aggregate `base_consumed` across its storage-ordered
/// ladder (the MakerFill event path).  Returns false if the maker lacks enough
/// remaining base to explain the event (state drift; caller should invalidate).
pub fn apply_maker_fill(
    book: &mut BopAmmBook,
    side: BopAmmSide,
    maker_index: usize,
    mut base_consumed: U256,
    lot_size: U256,
) -> bool {
    if lot_size.is_zero() || maker_index >= book.makers.len() {
        return false;
    }
    let maker = &mut book.makers[maker_index];
    for i in 0..5 {
        if base_consumed.is_zero() {
            return true;
        }
        let lvl = if side.is_buy() {
            &mut maker.asks[i]
        } else {
            &mut maker.bids[i]
        };
        if lvl.lots == 0 {
            continue;
        }
        let s = U256::from(lvl.lots) * lot_size;
        if base_consumed >= s {
            base_consumed -= s;
            lvl.lots = 0;
        } else {
            let ceil = (base_consumed + lot_size - U256::from(1u64)) / lot_size;
            let deduction = ceil.to::<u64>().min(u16::MAX as u64) as u16;
            lvl.lots = lvl.lots.saturating_sub(deduction);
            base_consumed = U256::ZERO;
        }
    }
    base_consumed.is_zero()
}

/// Apply the per-level consumption of an accepted walk to a book:
/// `new_lots = lots - ceil(consumed_base / lot_size)` per touched level.
/// This reproduces the chain's `persistDeduction` (header unchanged).
pub fn apply_fills(
    book: &mut BopAmmBook,
    side: BopAmmSide,
    fills: &[BopAmmLevelFill],
    lot_size: U256,
) {
    if lot_size.is_zero() {
        return;
    }
    for f in fills {
        if f.maker_index >= book.makers.len() || f.level_index >= 5 {
            continue;
        }
        let lvl = if side.is_buy() {
            &mut book.makers[f.maker_index].asks[f.level_index]
        } else {
            &mut book.makers[f.maker_index].bids[f.level_index]
        };
        if f.base_consumed.is_zero() {
            continue;
        }
        let ceil = (f.base_consumed + lot_size - U256::from(1u64)) / lot_size;
        let deduction = ceil.to::<u64>().min(u16::MAX as u64) as u16;
        lvl.lots = lvl.lots.saturating_sub(deduction);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::bopamm_prop::types::{decode_bopamm_book, BopAmmLevel, BopAmmMaker};

    fn lvl(off: u16, lots: u16) -> BopAmmLevel {
        BopAmmLevel {
            offset_ticks: off,
            lots,
        }
    }

    fn maker(
        id: u8,
        base: u32,
        min_lots: u16,
        bids: &[(u16, u16)],
        asks: &[(u16, u16)],
    ) -> BopAmmMaker {
        let mut m = BopAmmMaker::default();
        m.maker_id = id;
        m.base_price_ticks = base;
        m.min_lots = min_lots;
        let fill = |arr: &mut [BopAmmLevel; 5], src: &[(u16, u16)]| {
            for (i, (off, lots)) in src.iter().take(5).enumerate() {
                arr[i] = lvl(*off, *lots);
            }
        };
        fill(&mut m.bids, bids);
        fill(&mut m.asks, asks);
        m
    }

    fn book(makers: Vec<BopAmmMaker>) -> BopAmmBook {
        BopAmmBook {
            update_timestamp: 1_798_277_399,
            num_slots: (1 + makers.len()) as u8,
            makers,
        }
    }

    fn weth_spec() -> BopAmmLaneSpec {
        BopAmmLaneSpec {
            decimals: 18,
            tick_size: 10_000,
            lot_size: U256::from(1_000_000_000_000_000u64),
            asset_min_base: U256::ZERO,
        }
    }

    fn real_26713641_book() -> BopAmmBook {
        let words: Vec<U256> = [
            "6b2f891704010132198000902642d0001004c88a000000000000000000000000",
            "05200c0ef01818c02136302e5d702e0c803916507320209f3d90d964d0d90000",
            "02d13f00000000000000000000000002e13f0000000000000000000000000000",
            "0104fc033fff080fff0f5fff00000001027e01227e038fff085fff0fbfff0000",
        ]
        .iter()
        .map(|s| U256::from_str_radix(s, 16).unwrap())
        .collect();
        decode_bopamm_book(&words).unwrap()
    }

    #[test]
    fn real_26713641_quote_vectors() {
        let b = real_26713641_book();
        let spec = weth_spec();
        let cases: [(BopAmmSide, u64, u128); 6] = [
            (BopAmmSide::BuyBase, 1_000_000, 637_930_044_591_310),
            (BopAmmSide::BuyBase, 10_000_000, 6_379_300_445_913_101),
            (BopAmmSide::BuyBase, 1_000_000_000, 637_930_044_591_310_116),
            (BopAmmSide::SellBase, 1_000_000_000_000_000, 1_567_250),
            (BopAmmSide::SellBase, 10_000_000_000_000_000, 15_672_500),
            (BopAmmSide::SellBase, 100_000_000_000_000_000, 156_725_000),
        ];
        for (side, amt, want) in cases {
            let got = quote_direct(&b, &spec, side, U256::from(amt)).unwrap();
            assert_eq!(got.amount_out, U256::from(want), "{side:?} {amt}");
        }
    }

    #[test]
    fn unsorted_storage_is_walked_in_storage_order() {
        // asks storage order: price 100020 then 100005. Current chain uses the
        // first (worse) level first.  NOT sorted by price.
        let b = book(vec![maker(1, 100_000, 0, &[], &[(20, 100), (5, 100)])]);
        let got = quote_direct(
            &b,
            &weth_spec(),
            BopAmmSide::BuyBase,
            U256::from(50_000_000u64),
        )
        .unwrap();
        assert_eq!(got.amount_out, U256::from(49_990_001_999_600_079u128));
        // The reverse storage order uses 100005 first.
        let b = book(vec![maker(1, 100_000, 0, &[], &[(5, 100), (20, 100)])]);
        let got = quote_direct(
            &b,
            &weth_spec(),
            BopAmmSide::BuyBase,
            U256::from(50_000_000u64),
        )
        .unwrap();
        assert_eq!(got.amount_out, U256::from(49_997_500_124_993_750u128));
    }

    #[test]
    fn per_maker_min_lots_skips_and_restarts() {
        let m2 = maker(2, 100_000, 100, &[], &[(5, 100)]);
        let m1 = maker(1, 100_000, 0, &[], &[(20, 100)]);
        let b = book(vec![m2, m1]);
        let spec = weth_spec();
        let cases: [(u64, u128); 6] = [
            (50_000_000, 49_990_001_999_600_079),
            (100_000_000, 99_980_003_999_200_159),
            (100_004_000, 99_984_003_199_360_127),
            (100_005_000, 100_000_000_000_000_000),
            (100_005_001, 100_000_000_999_800_039),
            (101_000_000, 100_994_801_039_792_041),
        ];
        for (amt, want) in cases {
            let got = quote_direct(&b, &spec, BopAmmSide::BuyBase, U256::from(amt)).unwrap();
            assert_eq!(got.amount_out, U256::from(want), "amt {amt}");
        }
        // both min=50: 110 USDC cannot fill (after M2 100 lots, M1 gets only
        // ~9.99 lots <50 and is dropped) => InsufficientLiquidity.
        let both = book(vec![
            maker(2, 100_000, 50, &[], &[(5, 100)]),
            maker(1, 100_000, 50, &[], &[(20, 100)]),
        ]);
        let e = quote_direct(
            &both,
            &spec,
            BopAmmSide::BuyBase,
            U256::from(110_000_000u64),
        )
        .unwrap_err();
        assert_eq!(e, BopAmmQuoteError::InsufficientLiquidity);
        let ok = quote_direct(
            &both,
            &spec,
            BopAmmSide::BuyBase,
            U256::from(200_000_000u64),
        )
        .unwrap();
        assert_eq!(ok.amount_out, U256::from(199_975_004_999_000_199u128));
    }

    #[test]
    fn zero_output_and_amount_zero_boundaries() {
        let b = real_26713641_book();
        let spec = weth_spec();
        assert_eq!(
            quote_direct(&b, &spec, BopAmmSide::SellBase, U256::from(500_000_000u64)).unwrap_err(),
            BopAmmQuoteError::ZeroOutput
        );
        assert_eq!(
            quote_direct(&b, &spec, BopAmmSide::SellBase, U256::from(999_999_999u64))
                .unwrap()
                .amount_out,
            U256::from(1u64)
        );
        assert_eq!(
            quote_direct(&b, &spec, BopAmmSide::SellBase, U256::ZERO)
                .unwrap()
                .amount_out,
            U256::ZERO
        );
        // A tiny amount that runs out of depth must revert.
        let b = book(vec![maker(1, 100_000, 0, &[], &[(0, 1)])]);
        let e =
            quote_direct(&b, &spec, BopAmmSide::BuyBase, U256::from(200_000_000u64)).unwrap_err();
        assert_eq!(e, BopAmmQuoteError::InsufficientLiquidity);
    }

    #[test]
    fn apply_fills_deducts_per_level_with_ceil() {
        // one maker, ask base=100000 => P=1e9, S(100 lots)=1e17; 2e6 USDC
        // buys 2 lots.  ceil(2 lots) -> 98.
        let mut b = book(vec![maker(1, 100_000, 0, &[], &[(0, 100)])]);
        let spec = weth_spec();
        let w = quote_direct(&b, &spec, BopAmmSide::BuyBase, U256::from(2_000_000u64)).unwrap();
        assert_eq!(w.amount_out, U256::from(2_000_000_000_000_000u128));
        apply_fills(&mut b, BopAmmSide::BuyBase, &w.fills, spec.lot_size);
        assert_eq!(b.makers[0].asks[0].lots, 98);

        // Buy 1.5 lots worth: 1_500_000 USDC -> 1.5e15 base; ceil -> 2 lots.
        let mut b = book(vec![maker(1, 100_000, 0, &[], &[(0, 100)])]);
        let w = quote_direct(&b, &spec, BopAmmSide::BuyBase, U256::from(1_500_000u64)).unwrap();
        assert_eq!(w.amount_out, U256::from(1_500_000_000_000_000u128));
        apply_fills(&mut b, BopAmmSide::BuyBase, &w.fills, spec.lot_size);
        assert_eq!(b.makers[0].asks[0].lots, 98);
    }

    #[test]
    fn cross_two_legs_floor_twice() {
        let weth_bid = book(vec![maker(1, 100_000, 0, &[(0, 100)], &[])]);
        let wbtc_ask = book(vec![maker(1, 100_000, 0, &[], &[(0, 100)])]);
        let weth_spec = weth_spec();
        let wbtc_spec = BopAmmLaneSpec {
            decimals: 8,
            tick_size: 100_000,
            lot_size: U256::from(100_000u64),
            asset_min_base: U256::ZERO,
        };
        let (usdc, out) = quote_cross(
            &weth_bid,
            &weth_spec,
            &wbtc_ask,
            &wbtc_spec,
            U256::from(100_000_000_000_000_000u128),
        )
        .unwrap();
        assert_eq!(usdc, U256::from(100_000_000u64));
        assert_eq!(out, U256::from(1_000_000u64));
    }

    #[test]
    fn pow10_rejects_wrapping_decimals() {
        assert_eq!(pow10(0), Some(U256::from(1u8)));
        assert_eq!(pow10(6), Some(U256::from(1_000_000u64)));
        assert!(pow10(77).is_some());
        assert!(pow10(78).is_none());
    }
}
