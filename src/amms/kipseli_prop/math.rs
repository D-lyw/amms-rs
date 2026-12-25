//! Kipseli stage-1 tier discount and stage-2 balance adjustment math.
//!
//! All formulas are integer-only and were reconstructed from mainnet traces;
//! see `docs/kipseli_prop/internal.md` §5/§6.

use alloy::primitives::U256;
use ruint::Uint;

/// 1024-bit accumulator for squared balance distances × A. A U256 would
/// overflow for realistic larger trades (d²·A).
type U1024 = Uint<1024, 16>;

const TIER_COUNT: usize = 5;
const FEE_SCALE: u64 = 100_000;
const ADJUST_SCALE: u64 = 10_000_000_000;
/// Relative base coefficient denominator (1bp = 1e-4) in the adjuster curve.

fn wide(x: U256) -> U1024 {
    U1024::from(x)
}

fn narrow(x: U1024) -> Option<U256> {
    let limbs = x.as_limbs();
    if limbs[4..].iter().any(|&l| l != 0) {
        return None;
    }
    Some(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
}

/// `k` = floor of the average of the piecewise-linear control-point function
/// over `[0, amount]`.
///
/// `thresholds[i]` are cumulative amount boundaries; `params[i]` are the
/// per-tier parameters and the curve value at `thresholds[i]` is
/// `10*params[i]`. The last value is held constant above the last threshold.
///
/// The integer trapezoid rounding here was checked against `quoteEngine`
/// across all four Ethereum mainnet pairs (both directions).
pub fn tier_discount(
    amount: U256,
    thresholds: &[U256; TIER_COUNT],
    params: &[U256; TIER_COUNT],
) -> Option<U256> {
    if amount.is_zero() {
        return None;
    }
    let ten = U256::from(10u8);
    let mut area = U256::ZERO;
    let mut prev_x = U256::ZERO;
    let mut prev_y = U256::ZERO;

    for i in 0..TIER_COUNT {
        let x = thresholds[i];
        if x <= prev_x {
            return None;
        }
        let y = params[i].checked_mul(ten)?;
        if y < prev_y {
            return None;
        }
        if amount <= x {
            let span = x.checked_sub(prev_x)?;
            let take = amount.checked_sub(prev_x)?;
            let height = prev_y.checked_add(
                y.checked_sub(prev_y)?
                    .checked_mul(take)?
                    .checked_div(span)?,
            )?;
            let trapezoid = prev_y
                .checked_add(height)?
                .checked_mul(take)?
                .checked_div(U256::from(2u8))?;
            area = area.checked_add(trapezoid)?;
            return area.checked_div(amount);
        }
        // Full prior segment.
        let span = x.checked_sub(prev_x)?;
        area = area.checked_add(
            prev_y
                .checked_add(y)?
                .checked_mul(span)?
                .checked_div(U256::from(2u8))?,
        )?;
        prev_x = x;
        prev_y = y;
    }
    // Beyond the last threshold the curve is flat at 10*params[4].
    let dx = amount.checked_sub(prev_x)?;
    area = area.checked_add(prev_y.checked_mul(dx)?)?;
    area.checked_div(amount)
}

/// 2× the integral of a linear (or capped constant) distance term over `[lo,hi]`.
/// Returns (positive_contribution, negative_contribution) with `p` already
/// multiplied in. `lo < hi`.
fn integral_parts(
    lo: U256,
    hi: U256,
    target: U256,
    is_sell: bool,
    bad_p: U256,
) -> Option<(U1024, U1024)> {
    if lo >= hi || target.is_zero() {
        return None;
    }
    let ten = U256::from(10u8);
    let two = U256::from(2u8);
    let two_target = target.checked_mul(two)?;
    let mut pos = U1024::ZERO;
    let mut neg = U1024::ZERO;

    let add = |slot: &mut U1024, a: U256, b: U256, p: U256, endpoint_sum: U256| -> Option<()> {
        // For linear d(x) over [a,b]: 2∫d dx = (b-a)*(d(a)+d(b)).
        // The caller passes `endpoint_sum = d(a)+d(b)` (or 2T for a flat
        // distance-T segment).
        let span = b.checked_sub(a)?;
        let area2 = span.checked_mul(endpoint_sum)?;
        *slot = slot.checked_add(wide(p).checked_mul(wide(area2))?)?;
        Some(())
    };

    if is_sell {
        // x < T: bonus, linear in T-x.
        if lo < target {
            let b = hi.min(target);
            let da = target.checked_sub(lo)?;
            let db = target.checked_sub(b)?;
            add(&mut pos, lo, b, ten, da.checked_add(db)?)?;
        }
        // x > T: penalty, linear in x-T. (beyond T for an arbitrarily large path)
        if hi > target {
            let a = lo.max(target);
            let da = a.checked_sub(target)?;
            let db = hi.checked_sub(target)?;
            add(&mut neg, a, hi, bad_p, da.checked_add(db)?)?;
        }
    } else {
        // Buy: x < T is the bad (penalty) side, linear in T-x.
        if lo < target {
            let b = hi.min(target);
            let da = target.checked_sub(lo)?;
            let db = target.checked_sub(b)?;
            add(&mut neg, lo, b, bad_p, da.checked_add(db)?)?;
        }
        // x > T is the good side; deviation is capped at T (100%).
        if hi > target {
            let a = lo.max(target);
            let b = hi.min(two_target);
            if a < b {
                let da = a.checked_sub(target)?;
                let db = b.checked_sub(target)?;
                add(&mut pos, a, b, ten, da.checked_add(db)?)?;
            }
            // x > 2T: flat at the capped value d=T.
            let c = lo.max(two_target);
            if c < hi {
                add(&mut pos, c, hi, ten, target.checked_mul(two)?)?;
            }
        }
    }
    Some((pos, neg))
}

/// Stage-2 `adjustToBalance` equivalent.
///
/// * `stage1_out` is the engine exact-in output before inventory skew.
/// * `amount_in` is in tokenIn units (only used for sell-base path length).
/// * `base_balance` is the base-token vault balance passed to adjuster.
/// * `is_sell` is true when tokenIn is the non-USDC base token.
///
/// The result is the value *before* the final vault-balance `min`.
#[allow(clippy::too_many_arguments)]
pub fn adjust_to_balance(
    stage1_out: U256,
    amount_in: U256,
    base_balance: U256,
    is_sell: bool,
    slippage_a: U256,
    slippage_b: U256,
    target: U256,
    cap: U256,
    resolution: U256,
    bad_penalty_in_1m: U256,
    min_slippage_in_bps: i64,
) -> Option<U256> {
    // The mainnet adjuster has minB=maxB=0. A non-zero B would change the
    // curve and is not modelled.
    if !slippage_b.is_zero() || target.is_zero() || resolution.is_zero() {
        return None;
    }
    if stage1_out.is_zero() {
        return Some(U256::ZERO);
    }
    // sell-base hard gate. `>=` was observed at balance+amount == caps.
    if is_sell {
        let post = base_balance.checked_add(amount_in)?;
        if post >= cap {
            return Some(U256::ZERO);
        }
    }

    // Shift both endpoints by `offset` so the buy path's possibly-negative
    // post balance does not need signed arithmetic. Differences (x-T) are
    // invariant under the shift.
    let (x0, x1, offset) = if is_sell {
        (
            base_balance,
            base_balance.checked_add(amount_in)?,
            U256::ZERO,
        )
    } else if stage1_out > base_balance {
        let off = stage1_out.checked_sub(base_balance)?;
        (base_balance.checked_add(off)?, U256::ZERO, off)
    } else {
        (
            base_balance,
            base_balance.checked_sub(stage1_out)?,
            U256::ZERO,
        )
    };
    let shifted_target = target.checked_add(offset)?;
    let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let length = hi.checked_sub(lo)?;
    if length.is_zero() {
        return Some(stage1_out);
    }

    let p_bad =
        U256::from(10u8).checked_add(bad_penalty_in_1m.checked_div(U256::from(FEE_SCALE))?)?;
    let (pos, neg) = integral_parts(lo, hi, shifted_target, is_sell, p_bad)?;

    // s = floor(|avg| * 1e10)
    //   = floor(|Σ p·2∫d dx| * a * 1e5 / (2 * resolution * T * length)).
    let diff = if pos >= neg {
        pos.checked_sub(neg)?
    } else {
        neg.checked_sub(pos)?
    };
    let denom = U1024::from(2u8)
        .checked_mul(wide(resolution))?
        .checked_mul(wide(target))?
        .checked_mul(wide(length))?;
    let numer = diff
        .checked_mul(wide(slippage_a))?
        .checked_mul(U1024::from(100_000u64))?;
    let s_wide = if denom.is_zero() {
        U1024::ZERO
    } else {
        numer.checked_div(denom)?
    };
    let s = narrow(s_wide)?;
    if s >= U256::from(ADJUST_SCALE) {
        return Some(U256::ZERO);
    }
    let is_bonus = pos >= neg;
    if is_bonus && min_slippage_in_bps < 0 {
        // minSlippageInBps is a signed floor (currently -3bp). With s in
        // 1e-10 units, 1bp = 1e6. Exactly-the-floor is allowed; the chain
        // reverts "slippage too low" beyond it.
        let allowed =
            U256::from(min_slippage_in_bps.unsigned_abs()).checked_mul(U256::from(1_000_000u64));
        if allowed.is_some_and(|a| s > a) {
            return None;
        }
    }

    let scale = U256::from(ADJUST_SCALE);
    if is_bonus {
        // avg >= 0: bonus. floor(stage1Out * (scale+s)/scale)
        stage1_out
            .checked_mul(scale.checked_add(s)?)?
            .checked_div(scale)
    } else {
        // penalty: floor(stage1Out * (scale-s)/scale)
        stage1_out
            .checked_mul(scale.checked_sub(s)?)?
            .checked_div(scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weth_sell_cfg() -> ([U256; 5], [U256; 5]) {
        let c = [
            "9708737864077669902",
            "97087378640776699029",
            "194174757281553398058",
            "291262135922330097087",
            "485436893203883495145",
        ];
        let d = [1u64, 2, 9, 17, 30];
        (
            c.map(|s| U256::from_str_radix(s, 10).unwrap()),
            d.map(U256::from),
        )
    }

    #[test]
    fn tier_discount_matches_weth_samples() {
        let (c, d) = weth_sell_cfg();
        let expected = [
            (0.01, 0u64),
            (0.5, 0),
            (1.0, 0),
            (1.95, 1),
            (2.0, 1),
            (5.0, 2),
            (10.0, 5),
            (50.0, 10),
            (100.0, 14),
            (200.0, 36),
            (500.0, 138),
        ];
        for (eth, k) in expected {
            let amt = U256::from((eth * 1e18) as u128);
            assert_eq!(tier_discount(amt, &c, &d).unwrap(), U256::from(k));
        }
    }

    #[test]
    fn adjust_penalty_bonus_and_gate() {
        let a = U256::from(15u128) * U256::from(10u128).pow(U256::from(17u8));
        let target = U256::from(120u128) * U256::from(10u128).pow(U256::from(18u8));
        let cap = U256::from(250u128) * U256::from(10u128).pow(U256::from(18u8));
        let res = U256::from(10u128).pow(U256::from(18u8));
        let bad = U256::from(1_200_000u64);
        let stage1 = U256::from(156_245_060u64);
        let amount = U256::from(10u128).pow(U256::from(17u8));

        // sell-base below target => bonus (observed 156,247,086 at this balance).
        let out = adjust_to_balance(
            stage1,
            amount,
            U256::from(109_576_438_210_870_918_495u128),
            true,
            a,
            U256::ZERO,
            target,
            cap,
            res,
            bad,
            -3,
        )
        .unwrap();
        assert_eq!(out, U256::from(156_247_086u64));

        // buying with base balance 0 => penalty (observed 639,763,674,685,900,953).
        let buy_stage1 = U256::from(639_975_429_692_079_926u128);
        let out = adjust_to_balance(
            buy_stage1,
            U256::from(1_000_000_000u64),
            U256::ZERO,
            false,
            a,
            U256::ZERO,
            target,
            cap,
            res,
            bad,
            -3,
        )
        .unwrap();
        assert_eq!(out, U256::from(639_763_674_685_900_953u128));

        // balance + amount >= cap -> zero.
        let out = adjust_to_balance(
            stage1,
            amount,
            U256::from(249_900_000_000_000_000_000u128),
            true,
            a,
            U256::ZERO,
            target,
            cap,
            res,
            bad,
            -3,
        )
        .unwrap();
        assert!(out.is_zero());
    }

    #[test]
    fn adjust_integrates_across_target_boundary() {
        // Large buy where the path crosses T: midpoint-only math is wrong here.
        // Observed on mainnet adjuster at snapshot block 26700137.
        let a = U256::from(15u128) * U256::from(10u128).pow(U256::from(17u8));
        let target = U256::from(120u128) * U256::from(10u128).pow(U256::from(18u8));
        let cap = U256::from(250u128) * U256::from(10u128).pow(U256::from(18u8));
        let res = U256::from(10u128).pow(U256::from(18u8));
        let bad = U256::from(1_200_000u64);
        let stage1 = U256::from_str_radix("276695042146499443877", 10).unwrap();
        let out = adjust_to_balance(
            stage1,
            U256::from(432_521_296_963u64),
            U256::from_str_radix("223425045840662265856", 10).unwrap(),
            false,
            a,
            U256::ZERO,
            target,
            cap,
            res,
            bad,
            -3,
        )
        .unwrap();
        assert_eq!(
            out,
            U256::from_str_radix("276660446688684824905", 10).unwrap()
        );
    }

    #[test]
    fn min_slippage_floor_is_enforced() {
        let a = U256::from(4u128) * U256::from(10u128).pow(U256::from(18u8));
        let target = U256::from(120u128) * U256::from(10u128).pow(U256::from(18u8));
        let cap = U256::from(250u128) * U256::from(10u128).pow(U256::from(18u8));
        let res = U256::from(10u128).pow(U256::from(18u8));
        let stage1 = U256::from(10u128).pow(U256::from(18u8));
        let amount = U256::from(10u128).pow(U256::from(14u8));
        let call = |balance: U256| {
            adjust_to_balance(
                stage1,
                amount,
                balance,
                true,
                a,
                U256::ZERO,
                target,
                cap,
                res,
                U256::from(1_200_000u64),
                -3,
            )
        };
        // 3bp exactly at mid balance 30-ish -> allowed by the -3bp floor.
        assert!(call(U256::from(30u128) * U256::from(10u128).pow(U256::from(18u8))).is_some());
        // >3bp bonus -> chain reverts "slippage too low"; local returns None.
        assert!(call(U256::from(29u128) * U256::from(10u128).pow(U256::from(18u8))).is_none());
    }
}
