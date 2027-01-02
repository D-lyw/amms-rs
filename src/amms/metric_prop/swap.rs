//! MetricOmmPool 的本地 `SwapMath` 复刻（exact-in + exact-out）。
//!
//! 逐行对应 `Metricxyz/pool-contracts`：
//! - `SwapMath.sol`：bin 内价格/仓位/成交量公式
//!   （`buyToken*InBinSpecifiedIn` 与 `buyToken*InBinSpecifiedOut`）
//! - `FeeMath.sol`：fee 组合、platform share、`totalFeeOfGrossX64`
//! - `MetricOmmPool._swapAcrossBins` 的 loop 结构
//!
//! 所有算术用 U256，512-bit 中间积走 `arith::mul_div_*`。失败时 fail closed 返回 `Err`。

use alloy::primitives::{Address, U256};

use crate::core::error::AMMError;

use super::arith::{div_ceil, isqrt, mul_div_ceil, mul_div_floor, ONE_X128, ONE_X64};
use super::quote::quote_for_pool;
use super::{MetricBinState, MetricPropPool};

const MAX_POS_U128: u128 = (1u128 << 104) - 1;

fn max_pos() -> U256 {
    U256::from(MAX_POS_U128)
}

fn err(msg: impl Into<String>) -> AMMError {
    AMMError::Msg(format!("metric swap: {}", msg.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rounding {
    Floor,
    Ceil,
}

/// 对应 `SwapMath.SwapState`。
struct SwapState {
    remaining_scaled: U256,
    calculated_scaled: U256,
}

struct InBinResult {
    final_pos: U256,
    out_scaled: U256,
    platform_fee_scaled: U256,
}

/// `distanceE6ToPriceX64`（reference × (1 + dist/1e6)）。
fn distance_e6_to_price_x64(dist_e6: i64, reference: U256) -> Option<U256> {
    let million = U256::from(1_000_000u64);
    if dist_e6 >= 0 {
        let factor = U256::from(1_000_000u64 + dist_e6 as u64);
        mul_div_floor(reference, factor, million)
    } else {
        let m = 1_000_000i64.checked_sub(-dist_e6)?;
        if m <= 0 {
            return None;
        }
        mul_div_floor(reference, U256::from(m as u64), million)
    }
}

/// `calculatePriceAtBinPosition`。
fn price_at_pos(lower: U256, upper: U256, pos: U256, rounding: Rounding) -> Option<U256> {
    let max_pos = max_pos();
    let max_sub = max_pos.checked_sub(pos)?;
    let numerator = lower
        .checked_mul(max_sub)?
        .checked_add(upper.checked_mul(pos)?)?;
    match rounding {
        Rounding::Floor => Some(numerator / max_pos),
        Rounding::Ceil => div_ceil(numerator, max_pos),
    }
}

/// `calculateBinPositionAtPrice`。
fn pos_at_price(lower: U256, upper: U256, price: U256, rounding: Rounding) -> Option<U256> {
    if price < lower || upper <= lower {
        return None;
    }
    let dx = upper.checked_sub(lower)?;
    let numerator = price.checked_sub(lower)?.checked_mul(max_pos())?;
    match rounding {
        Rounding::Floor => Some(numerator / dx),
        Rounding::Ceil => div_ceil(numerator, dx),
    }
}

/// `calculateBinPositionAfterSellingAmount0`。
fn pos_after_selling_amount0(curr: U256, traded: U256, available: U256) -> Option<U256> {
    if available.is_zero() {
        return None;
    }
    let add = max_pos().checked_sub(curr)?.checked_mul(traded)? / available;
    curr.checked_add(add)
}

/// `calculateBinPositionAfterSellingAmount1`。
fn pos_after_selling_amount1(curr: U256, traded: U256, available: U256) -> Option<U256> {
    if available.is_zero() || traded > available {
        return None;
    }
    let numerator = curr.checked_mul(available.checked_sub(traded)?)?;
    div_ceil(numerator, available)
}

/// `calculateOutputToken0FromBinPosition`。
fn out_token0_from_pos(available: U256, curr: U256, final_pos: U256) -> Option<U256> {
    if final_pos < curr {
        return None;
    }
    let denom = max_pos().checked_sub(curr)?;
    if denom.is_zero() {
        return None;
    }
    Some(available.checked_mul(final_pos - curr)? / denom)
}

/// `calculateOutputToken1FromBinPosition`。
fn out_token1_from_pos(available: U256, curr: U256, final_pos: U256) -> Option<U256> {
    if final_pos > curr || curr.is_zero() {
        return None;
    }
    Some(available.checked_mul(curr - final_pos)? / curr)
}

fn arithmetic_mean(a: U256, b: U256) -> Option<U256> {
    a.checked_add(b)?
        .checked_add(U256::from(1u64))
        .map(|x| x / U256::from(2u64))
}

/// `calculateRequiredToken1`。
fn required_token1(token0_out: U256, start: U256, final_: U256) -> Option<U256> {
    // price 的计价方向是 token1/token0。买 token0（token1 进）时输入应为
    // token0_out × price，而不是 ÷ price；两端价格分别取 ceil 再求均值，
    // 与 `calculateRequiredToken1` 的 Solidity 实现及 target_pos_buy_token0
    // 的一致方向对齐。
    let a = mul_div_ceil(token0_out, start, ONE_X64)?;
    let b = mul_div_ceil(token0_out, final_, ONE_X64)?;
    arithmetic_mean(a, b)
}

/// `calculateRequiredToken0`。
fn required_token0(token1_out: U256, start: U256, final_: U256) -> Option<U256> {
    let a = mul_div_ceil(token1_out, ONE_X64, start)?;
    let b = mul_div_ceil(token1_out, ONE_X64, final_)?;
    arithmetic_mean(a, b)
}

fn invert_price(price: U256) -> Option<U256> {
    div_ceil(ONE_X128, price)
}

/// `computeAnalyticalTargetPosForBuyToken0`。
fn target_pos_buy_token0(
    curr: U256,
    max_final: U256,
    input: U256,
    token0_balance: U256,
    lower: U256,
    upper: U256,
) -> Option<U256> {
    let m = max_pos();
    let max_sub = m.checked_sub(curr)?;
    let delta_price = upper.checked_sub(lower)?;
    let price_at_curr = lower.checked_add(delta_price.checked_mul(curr)? / m)?;
    let mut delta_pos = U256::ZERO;
    if !token0_balance.is_zero() && !price_at_curr.is_zero() && !max_sub.is_zero() {
        let a_x128 = mul_div_floor(token0_balance, price_at_curr.checked_mul(ONE_X64)?, max_sub)?;
        if !a_x128.is_zero() {
            let q_x128 = mul_div_floor(input.checked_mul(ONE_X128)?, ONE_X128, a_x128)?;
            let rq_x128 = mul_div_floor(
                delta_price,
                q_x128,
                (U256::from(2u64) * m).checked_mul(price_at_curr)?,
            )?;
            let sqrt_arg = ONE_X128.checked_add(rq_x128.checked_mul(U256::from(4u64))?)?;
            let sqrt_val = isqrt(sqrt_arg);
            let denom = ONE_X128.checked_add(sqrt_val.checked_mul(ONE_X64)?)?;
            delta_pos = (q_x128.checked_mul(U256::from(2u64))?) / denom;
        }
    }
    if delta_pos.is_zero() && !input.is_zero() {
        delta_pos = U256::from(1u64);
    }
    if delta_pos > max_sub {
        delta_pos = max_sub;
    }
    let sum = curr.checked_add(delta_pos)?;
    let mut target = if sum > max_final { max_final } else { sum };
    if target <= curr {
        target = if curr < max_final {
            curr + U256::from(1u64)
        } else {
            curr
        };
    }
    Some(target)
}

/// `computeAnalyticalTargetPosForSellToken0`（镜像成 buyToken0）。
fn target_pos_sell_token0(
    curr: U256,
    min_final: U256,
    input: U256,
    token1_balance: U256,
    lower: U256,
    upper: U256,
) -> Option<U256> {
    let m = max_pos();
    let mirrored = target_pos_buy_token0(
        m.checked_sub(curr)?,
        m.checked_sub(min_final)?,
        input,
        token1_balance,
        invert_price(upper)?,
        invert_price(lower)?,
    )?;
    m.checked_sub(mirrored)
}

/// `FeeMath.totalFeeOfGrossX64`。
fn total_fee_of_gross(total_fee_x64: U256) -> Option<U256> {
    if total_fee_x64.is_zero() {
        return Some(U256::ZERO);
    }
    mul_div_floor(total_fee_x64, ONE_X64, ONE_X64.checked_add(total_fee_x64)?)
}

/// `FeeMath.platformPartOfTotalFeeX64`。
fn platform_part_of_total_fee(
    total_fee_x64: U256,
    notional_fee_x64: U256,
    spread_fee_e6: u32,
) -> Option<U256> {
    if total_fee_x64.is_zero() {
        return Some(U256::ZERO);
    }
    let spread_leg = total_fee_x64.checked_sub(notional_fee_x64)?;
    let rate = notional_fee_x64.checked_add(
        spread_leg.checked_mul(U256::from(spread_fee_e6))? / U256::from(1_000_000u64),
    )?;
    mul_div_floor(rate, ONE_X64, total_fee_x64)
}

/// `FeeMath.effectivePriceX64`。
fn effective_price(price: U256, total_fee: U256, zero_for_one: bool) -> Option<U256> {
    if zero_for_one {
        mul_div_floor(price, ONE_X64, ONE_X64.checked_add(total_fee)?)
    } else {
        mul_div_ceil(price, ONE_X64.checked_add(total_fee)?, ONE_X64)
    }
}

/// `buyToken0InBinSpecifiedIn`：token1 in → token0 out（价格向上）。
fn buy_token0_in_bin_specified_in(
    bin: &mut MetricBinState,
    curr_pos: U256,
    state: &mut SwapState,
    total_fee_of_gross_x64: U256,
    platform_share_x64: U256,
    lower_eff: U256,
    upper_eff: U256,
    price_limit: U256,
) -> Option<InBinResult> {
    let zero_result = || InBinResult {
        final_pos: curr_pos,
        out_scaled: U256::ZERO,
        platform_fee_scaled: U256::ZERO,
    };

    let starting_price = price_at_pos(lower_eff, upper_eff, curr_pos, Rounding::Ceil)?;
    if state
        .remaining_scaled
        .checked_mul(ONE_X64)
        .map_or(true, |v| v < starting_price)
    {
        return Some(zero_result());
    }

    let max_final = if upper_eff <= price_limit {
        max_pos()
    } else {
        if price_limit <= lower_eff {
            return Some(zero_result());
        }
        let p = pos_at_price(lower_eff, upper_eff, price_limit, Rounding::Floor)?;
        if p <= curr_pos {
            return Some(zero_result());
        }
        p
    };

    let token0_balance = U256::from(bin.token0_balance_scaled);
    let mut out0 = out_token0_from_pos(token0_balance, curr_pos, max_final)?;
    let mut final_price = price_at_pos(lower_eff, upper_eff, max_final, Rounding::Ceil)?;
    let mut total_in1 = required_token1(out0, starting_price, final_price)?;
    let mut target_pos;

    if total_in1 <= state.remaining_scaled {
        target_pos = max_final;
    } else {
        target_pos = target_pos_buy_token0(
            curr_pos,
            max_final,
            state.remaining_scaled,
            token0_balance,
            lower_eff,
            upper_eff,
        )?;
        out0 = out_token0_from_pos(token0_balance, curr_pos, target_pos)?;
        final_price = price_at_pos(lower_eff, upper_eff, target_pos, Rounding::Ceil)?;
        total_in1 = required_token1(out0, starting_price, final_price)?;

        if total_in1 < state.remaining_scaled && target_pos < max_final {
            if total_in1.is_zero() {
                total_in1 = U256::from(1u64);
            }
            let delta = target_pos.checked_sub(curr_pos)?;
            let scaled_delta = delta.checked_mul(state.remaining_scaled)? / total_in1;
            if scaled_delta.is_zero() {
                total_in1 = state.remaining_scaled;
                target_pos = curr_pos;
                out0 = U256::ZERO;
            } else {
                let scaled_target = curr_pos.checked_add(scaled_delta)?;
                target_pos = if scaled_target > max_final {
                    max_final
                } else {
                    scaled_target
                };
                out0 = out_token0_from_pos(token0_balance, curr_pos, target_pos)?;
                final_price = price_at_pos(lower_eff, upper_eff, target_pos, Rounding::Ceil)?;
                total_in1 = required_token1(out0, starting_price, final_price)?;
            }
        }
        if total_in1 < state.remaining_scaled && target_pos < max_final {
            total_in1 = state.remaining_scaled;
        }
        if total_in1 > state.remaining_scaled {
            out0 = out0.checked_mul(state.remaining_scaled)? / total_in1;
            target_pos = pos_after_selling_amount0(curr_pos, out0, token0_balance)?;
            total_in1 = state.remaining_scaled;
        }
    }

    if out0.is_zero() {
        target_pos = curr_pos;
    }

    let total_fee = total_in1.checked_mul(total_fee_of_gross_x64)? / ONE_X64;
    let platform_fee = total_fee.checked_mul(platform_share_x64)? / ONE_X64;
    let lp_fee = total_fee.checked_sub(platform_fee)?;
    let bin_credit = total_in1.checked_sub(platform_fee)?;

    let out_u128 = u128::try_from(out0).ok()?;
    if out_u128 > bin.token0_balance_scaled {
        return None;
    }
    bin.token0_balance_scaled -= out_u128;
    let new_t1 = U256::from(bin.token1_balance_scaled).checked_add(bin_credit)?;
    if new_t1 > max_pos() {
        return None;
    }
    bin.token1_balance_scaled = new_t1.to::<u128>();

    state.remaining_scaled = state.remaining_scaled.checked_sub(total_in1)?;
    state.calculated_scaled = state.calculated_scaled.checked_add(out0)?;

    let _ = lp_fee;
    Some(InBinResult {
        final_pos: target_pos,
        out_scaled: out0,
        platform_fee_scaled: platform_fee,
    })
}

/// `buyToken1InBinSpecifiedIn`：token0 in → token1 out（价格向下）。
fn buy_token1_in_bin_specified_in(
    bin: &mut MetricBinState,
    curr_pos: U256,
    state: &mut SwapState,
    total_fee_of_gross_x64: U256,
    platform_share_x64: U256,
    lower_eff: U256,
    upper_eff: U256,
    price_limit: U256,
) -> Option<InBinResult> {
    let zero_result = || InBinResult {
        final_pos: curr_pos,
        out_scaled: U256::ZERO,
        platform_fee_scaled: U256::ZERO,
    };

    let starting_price = price_at_pos(lower_eff, upper_eff, curr_pos, Rounding::Floor)?;
    let minimum_input = div_ceil(ONE_X64, starting_price)?;
    if state.remaining_scaled < minimum_input {
        return Some(zero_result());
    }

    let min_final = if price_limit <= lower_eff {
        U256::ZERO
    } else {
        let p = pos_at_price(lower_eff, upper_eff, price_limit, Rounding::Ceil)?;
        if curr_pos <= p {
            return Some(zero_result());
        }
        p
    };

    let token1_balance = U256::from(bin.token1_balance_scaled);
    let mut out1 = out_token1_from_pos(token1_balance, curr_pos, min_final)?;
    let mut final_price = price_at_pos(lower_eff, upper_eff, min_final, Rounding::Floor)?;
    let mut total_in0 = required_token0(out1, starting_price, final_price)?;
    let mut target_pos;

    if total_in0 <= state.remaining_scaled {
        target_pos = min_final;
    } else {
        target_pos = target_pos_sell_token0(
            curr_pos,
            min_final,
            state.remaining_scaled,
            token1_balance,
            lower_eff,
            upper_eff,
        )?;
        out1 = out_token1_from_pos(token1_balance, curr_pos, target_pos)?;
        final_price = price_at_pos(lower_eff, upper_eff, target_pos, Rounding::Floor)?;
        total_in0 = required_token0(out1, starting_price, final_price)?;

        if total_in0 < state.remaining_scaled && target_pos > min_final {
            if total_in0.is_zero() {
                total_in0 = U256::from(1u64);
            }
            let delta = curr_pos.checked_sub(target_pos)?;
            let scaled_delta = delta.checked_mul(state.remaining_scaled)? / total_in0;
            if scaled_delta.is_zero() {
                total_in0 = state.remaining_scaled;
                target_pos = curr_pos;
                out1 = U256::ZERO;
            } else {
                target_pos = if curr_pos > scaled_delta {
                    curr_pos - scaled_delta
                } else {
                    U256::ZERO
                };
                if target_pos < min_final {
                    target_pos = min_final;
                }
                out1 = out_token1_from_pos(token1_balance, curr_pos, target_pos)?;
                final_price = price_at_pos(lower_eff, upper_eff, target_pos, Rounding::Floor)?;
                total_in0 = required_token0(out1, starting_price, final_price)?;
            }
        }
        if total_in0 < state.remaining_scaled && target_pos > min_final {
            total_in0 = state.remaining_scaled;
        }
        if total_in0 > state.remaining_scaled {
            out1 = out1.checked_mul(state.remaining_scaled)? / total_in0;
            target_pos = pos_after_selling_amount1(curr_pos, out1, token1_balance)?;
            total_in0 = state.remaining_scaled;
        }
    }

    if out1.is_zero() {
        target_pos = curr_pos;
    }

    let total_fee = total_in0.checked_mul(total_fee_of_gross_x64)? / ONE_X64;
    let platform_fee = total_fee.checked_mul(platform_share_x64)? / ONE_X64;
    let bin_credit = total_in0.checked_sub(platform_fee)?;

    let out_u128 = u128::try_from(out1).ok()?;
    if out_u128 > bin.token1_balance_scaled {
        return None;
    }
    bin.token1_balance_scaled -= out_u128;
    let new_t0 = U256::from(bin.token0_balance_scaled).checked_add(bin_credit)?;
    if new_t0 > max_pos() {
        return None;
    }
    bin.token0_balance_scaled = new_t0.to::<u128>();

    state.remaining_scaled = state.remaining_scaled.checked_sub(total_in0)?;
    state.calculated_scaled = state.calculated_scaled.checked_add(out1)?;

    Some(InBinResult {
        final_pos: target_pos,
        out_scaled: out1,
        platform_fee_scaled: platform_fee,
    })
}

/// `buyToken0InBinSpecifiedOut`：token1 in → token0 out，exact-out。
fn buy_token0_in_bin_specified_out(
    bin: &mut MetricBinState,
    curr_pos: U256,
    state: &mut SwapState,
    total_fee_of_gross_x64: U256,
    platform_share_x64: U256,
    lower_eff: U256,
    upper_eff: U256,
    price_limit: U256,
) -> Option<InBinResult> {
    let zero_result = || InBinResult {
        final_pos: curr_pos,
        out_scaled: U256::ZERO,
        platform_fee_scaled: U256::ZERO,
    };
    let token0_balance = U256::from(bin.token0_balance_scaled);
    let mut final_pos;
    let mut out0;
    if state.remaining_scaled < token0_balance {
        final_pos = pos_after_selling_amount0(curr_pos, state.remaining_scaled, token0_balance)?;
        out0 = state.remaining_scaled;
    } else {
        final_pos = max_pos();
        out0 = token0_balance;
    }

    if price_limit < upper_eff {
        if price_limit <= lower_eff {
            return Some(zero_result());
        }
        let pos_at_limit = pos_at_price(lower_eff, upper_eff, price_limit, Rounding::Floor)?;
        if pos_at_limit <= curr_pos {
            return Some(zero_result());
        }
        if pos_at_limit < final_pos {
            final_pos = pos_at_limit;
            let helper = out_token0_from_pos(token0_balance, curr_pos, final_pos)?;
            if helper < out0 {
                out0 = helper;
            }
        }
    }
    if out0.is_zero() {
        return Some(zero_result());
    }

    let start_price = price_at_pos(lower_eff, upper_eff, curr_pos, Rounding::Ceil)?;
    let final_price = price_at_pos(lower_eff, upper_eff, final_pos, Rounding::Ceil)?;
    let amount_in = required_token1(out0, start_price, final_price)?;
    let total_fee = amount_in.checked_mul(total_fee_of_gross_x64)? / ONE_X64;
    let platform_fee = total_fee.checked_mul(platform_share_x64)? / ONE_X64;
    let bin_credit = amount_in.checked_sub(platform_fee)?;

    let out_u128 = u128::try_from(out0).ok()?;
    if out_u128 > bin.token0_balance_scaled {
        return None;
    }
    bin.token0_balance_scaled -= out_u128;
    let new_t1 = U256::from(bin.token1_balance_scaled).checked_add(bin_credit)?;
    if new_t1 > max_pos() {
        return None;
    }
    bin.token1_balance_scaled = new_t1.to::<u128>();

    state.remaining_scaled = state.remaining_scaled.checked_sub(out0)?;
    state.calculated_scaled = state.calculated_scaled.checked_add(amount_in)?;
    Some(InBinResult {
        final_pos,
        out_scaled: out0,
        platform_fee_scaled: platform_fee,
    })
}

/// `buyToken1InBinSpecifiedOut`：token0 in → token1 out，exact-out。
fn buy_token1_in_bin_specified_out(
    bin: &mut MetricBinState,
    curr_pos: U256,
    state: &mut SwapState,
    total_fee_of_gross_x64: U256,
    platform_share_x64: U256,
    lower_eff: U256,
    upper_eff: U256,
    price_limit: U256,
) -> Option<InBinResult> {
    let zero_result = || InBinResult {
        final_pos: curr_pos,
        out_scaled: U256::ZERO,
        platform_fee_scaled: U256::ZERO,
    };
    let token1_balance = U256::from(bin.token1_balance_scaled);
    let mut final_pos;
    let mut out1;
    if state.remaining_scaled < token1_balance {
        final_pos = pos_after_selling_amount1(curr_pos, state.remaining_scaled, token1_balance)?;
        out1 = state.remaining_scaled;
    } else {
        final_pos = U256::ZERO;
        out1 = token1_balance;
    }

    if lower_eff < price_limit {
        if price_limit >= upper_eff {
            return Some(zero_result());
        }
        let pos_at_limit = pos_at_price(lower_eff, upper_eff, price_limit, Rounding::Ceil)?;
        if pos_at_limit >= curr_pos {
            return Some(zero_result());
        }
        if final_pos < pos_at_limit {
            final_pos = pos_at_limit;
            let helper = out_token1_from_pos(token1_balance, curr_pos, final_pos)?;
            if helper < out1 {
                out1 = helper;
            }
        }
    }
    if out1.is_zero() {
        return Some(zero_result());
    }

    let start_price = price_at_pos(lower_eff, upper_eff, curr_pos, Rounding::Floor)?;
    let final_price = price_at_pos(lower_eff, upper_eff, final_pos, Rounding::Floor)?;
    let amount_in = required_token0(out1, start_price, final_price)?;
    let total_fee = amount_in.checked_mul(total_fee_of_gross_x64)? / ONE_X64;
    let platform_fee = total_fee.checked_mul(platform_share_x64)? / ONE_X64;
    let bin_credit = amount_in.checked_sub(platform_fee)?;

    let out_u128 = u128::try_from(out1).ok()?;
    if out_u128 > bin.token1_balance_scaled {
        return None;
    }
    bin.token1_balance_scaled -= out_u128;
    let new_t0 = U256::from(bin.token0_balance_scaled).checked_add(bin_credit)?;
    if new_t0 > max_pos() {
        return None;
    }
    bin.token0_balance_scaled = new_t0.to::<u128>();

    state.remaining_scaled = state.remaining_scaled.checked_sub(out1)?;
    state.calculated_scaled = state.calculated_scaled.checked_add(amount_in)?;
    Some(InBinResult {
        final_pos,
        out_scaled: out1,
        platform_fee_scaled: platform_fee,
    })
}

/// Swap 的结果（供测试/诊断用）。
#[derive(Debug, Clone, Copy)]
pub struct MetricSwapResult {
    pub amount_out: U256,
    pub amount_in_effective: U256,
    pub amount_in_scaled: U256,
    pub amount_out_scaled: U256,
    pub platform_fee_scaled: U256,
}

/// exact-in：给 `amount_in` 的 `token_in`（token0/token1 任一方向），执行本地模拟。
///
/// 成功时**就地更新**池的 slot0 游标 / bin balances / binTotals（与合约 `swap` 一致）。
/// 失败时返回 Err 并保持 pool 不变（在临时 clone 上执行、成功后才写回）。
///
/// 与 Metric 合约一致：exact-in 在书深不足时允许**部分成交**，返回的
/// `amount_in_effective` 可能小于请求的 `amount_in`，不是错误。
pub fn swap_exact_in_mut(
    pool: &mut MetricPropPool,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Result<MetricSwapResult, AMMError> {
    let zero_for_one = if token_in == pool.token0() && token_out == pool.token1() {
        true
    } else if token_in == pool.token1() && token_out == pool.token0() {
        false
    } else {
        return Err(err("token pair mismatch"));
    };

    if amount_in.is_zero() {
        return Err(err("amountIn == 0"));
    }
    if amount_in > U256::from(i128::MAX as u128) {
        return Err(err("amountIn exceeds int128"));
    }

    let quote = quote_for_pool(pool)?;
    // 合约的 amountSpecifiedScaled > u128::MAX 会 revert（AmountScaledExceedsMax）。
    let scale_in = if zero_for_one {
        pool.immutables.token0_scale_multiplier
    } else {
        pool.immutables.token1_scale_multiplier
    };
    let amount_in_scaled = amount_in
        .checked_mul(scale_in)
        .ok_or_else(|| err("amountIn scaling overflow"))?;
    if amount_in_scaled > U256::from(u128::MAX) {
        return Err(err("amountScaled exceeds u128::MAX"));
    }

    let reference = U256::from(quote.reference);
    let bid = U256::from(quote.bid);
    let ask = U256::from(quote.ask);
    let base_fee = if zero_for_one {
        // ceil(reference * 2^64 / bid) - 2^64
        div_ceil(
            reference
                .checked_mul(ONE_X64)
                .ok_or_else(|| err("baseFee mul overflow"))?,
            bid,
        )
        .ok_or_else(|| err("baseFee div overflow"))?
        .checked_sub(ONE_X64)
        .ok_or_else(|| err("baseFee underflow"))?
    } else {
        div_ceil(
            ask.checked_mul(ONE_X64)
                .ok_or_else(|| err("baseFee mul overflow"))?,
            reference,
        )
        .ok_or_else(|| err("baseFee div overflow"))?
        .checked_sub(ONE_X64)
        .ok_or_else(|| err("baseFee underflow"))?
    };

    let price_limit = if zero_for_one {
        U256::ZERO
    } else {
        U256::from(u128::MAX)
    };

    // Work on a clone; only write back on success (contract revert semantics).
    let mut work = pool.clone();
    let (out_scaled, in_scaled_used) = swap_exact_in_core(
        &mut work,
        zero_for_one,
        false,
        amount_in_scaled,
        reference,
        base_fee,
        price_limit,
    )?;

    let out_scale = if zero_for_one {
        work.immutables.token1_scale_multiplier
    } else {
        work.immutables.token0_scale_multiplier
    };
    let amount_out = out_scaled / out_scale;
    let amount_in_eff = div_ceil(in_scaled_used, scale_in).unwrap_or(amount_in_scaled);
    if amount_out.is_zero() || amount_in_eff.is_zero() {
        return Err(err("FinalAmountIsZero"));
    }

    // swap_exact_in_core 已把 slot0 / bin state / binTotals 写到 work；
    // 这里用 clone 写回。
    *pool = work;
    Ok(MetricSwapResult {
        amount_out,
        amount_in_effective: amount_in_eff,
        amount_in_scaled,
        amount_out_scaled: out_scaled,
        platform_fee_scaled: U256::ZERO,
    })
}

/// core 返回 (out_scaled, in_scaled_used)（state 已写入 work）。
/// `specified_out=true` 时 `amount_specified_scaled` 是期望 output。
fn swap_exact_in_core(
    pool: &mut MetricPropPool,
    zero_for_one: bool,
    specified_out: bool,
    mut amount_specified_scaled: U256,
    reference: U256,
    base_fee_x64: U256,
    price_limit: U256,
) -> Result<(U256, U256), AMMError> {
    let lowest_bin = pool.immutables.lowest_bin;
    let highest_bin = pool.immutables.highest_bin;
    let spread_fee_e6 = pool.slot0.spread_fee_e6;
    let notional_fee_x64 = U256::from(pool.slot0.notional_fee_e8)
        .checked_mul(ONE_X64)
        .ok_or_else(|| err("notional fee overflow"))?
        / U256::from(100_000_000u64);

    if specified_out {
        let avail = if zero_for_one {
            U256::from(pool.bin_totals.scaled_token1)
        } else {
            U256::from(pool.bin_totals.scaled_token0)
        };
        if amount_specified_scaled > avail {
            amount_specified_scaled = avail;
        }
    }

    let mut st = SwapState {
        remaining_scaled: amount_specified_scaled,
        calculated_scaled: U256::ZERO,
    };
    let mut cur_bin_idx = pool.slot0.cur_bin_idx as i32;
    let mut cur_pos = U256::from(pool.slot0.cur_pos_in_bin);
    let mut cur_dist = pool.slot0.cur_bin_dist_e6 as i64;

    let mut bin_state = pool
        .bin_states
        .get(&(cur_bin_idx as i16))
        .cloned()
        .ok_or_else(|| err("missing current bin state"))?;
    let mut lower = distance_e6_to_price_x64(cur_dist, reference)
        .ok_or_else(|| err("distance -> price failed"))?;
    let mut upper = distance_e6_to_price_x64(cur_dist + bin_state.length_e6 as i64, reference)
        .ok_or_else(|| err("distance -> price failed"))?;
    let mut total_available_out = if specified_out {
        U256::ZERO
    } else if zero_for_one {
        U256::from(pool.bin_totals.scaled_token1)
    } else {
        U256::from(pool.bin_totals.scaled_token0)
    };
    let mut total_platform_fee = U256::ZERO;

    while !st.remaining_scaled.is_zero() {
        let add_fee_e6 = if zero_for_one {
            bin_state.add_fee_sell_e6
        } else {
            bin_state.add_fee_buy_e6
        };
        let total_fee = base_fee_x64
            .checked_add(
                U256::from(add_fee_e6)
                    .checked_mul(ONE_X64)
                    .ok_or_else(|| err("addFee mul overflow"))?
                    / U256::from(1_000_000u64),
            )
            .and_then(|x| x.checked_add(notional_fee_x64))
            .ok_or_else(|| err("totalFee overflow"))?;

        let eff_lower = effective_price(lower, total_fee, zero_for_one)
            .ok_or_else(|| err("effLower overflow"))?;
        let eff_upper = effective_price(upper, total_fee, zero_for_one)
            .ok_or_else(|| err("effUpper overflow"))?;

        let non_empty = if zero_for_one {
            if bin_state.token1_balance_scaled == 0 || cur_pos.is_zero() {
                if specified_out {
                    if price_limit >= eff_lower {
                        break;
                    }
                } else {
                    if price_limit != U256::ZERO && price_limit >= eff_lower {
                        break;
                    }
                    if total_available_out.is_zero() {
                        break;
                    }
                }
                false
            } else {
                true
            }
        } else {
            if bin_state.token0_balance_scaled == 0 || cur_pos >= max_pos() {
                if specified_out {
                    if price_limit <= eff_upper {
                        break;
                    }
                } else {
                    if price_limit != U256::ZERO && price_limit <= eff_upper {
                        break;
                    }
                    if total_available_out.is_zero() {
                        break;
                    }
                }
                false
            } else {
                true
            }
        };

        if non_empty {
            let gross_fee =
                total_fee_of_gross(total_fee).ok_or_else(|| err("gross fee overflow"))?;
            let platform_share =
                platform_part_of_total_fee(total_fee, notional_fee_x64, spread_fee_e6)
                    .ok_or_else(|| err("platform share overflow"))?;
            let result = if zero_for_one {
                if specified_out {
                    buy_token1_in_bin_specified_out(
                        &mut bin_state,
                        cur_pos,
                        &mut st,
                        gross_fee,
                        platform_share,
                        eff_lower,
                        eff_upper,
                        price_limit,
                    )
                } else {
                    buy_token1_in_bin_specified_in(
                        &mut bin_state,
                        cur_pos,
                        &mut st,
                        gross_fee,
                        platform_share,
                        eff_lower,
                        eff_upper,
                        price_limit,
                    )
                }
            } else if specified_out {
                buy_token0_in_bin_specified_out(
                    &mut bin_state,
                    cur_pos,
                    &mut st,
                    gross_fee,
                    platform_share,
                    eff_lower,
                    eff_upper,
                    price_limit,
                )
            } else {
                buy_token0_in_bin_specified_in(
                    &mut bin_state,
                    cur_pos,
                    &mut st,
                    gross_fee,
                    platform_share,
                    eff_lower,
                    eff_upper,
                    price_limit,
                )
            }
            .ok_or_else(|| err("in-bin swap math failed"))?;

            cur_pos = result.final_pos;
            total_platform_fee = total_platform_fee
                .checked_add(result.platform_fee_scaled)
                .ok_or_else(|| err("platform fee overflow"))?;
            if !specified_out {
                total_available_out = total_available_out.saturating_sub(result.out_scaled);
            }
        }

        let exhausted = if zero_for_one {
            cur_pos.is_zero()
        } else {
            cur_pos >= max_pos()
        };

        if exhausted || !non_empty {
            // 对应 Solidity 每次换 bin 前的 `_saveBinState(curBinIdxCache,
            // binState)`：把当前 bin 的余额/仓位写回，再继续移动到相邻 bin。
            // 否则跨多 bin 时只有最后一个 bin 的状态会被落到 `pool.bin_states`。
            pool.bin_states
                .insert(cur_bin_idx as i16, bin_state.clone());
            if zero_for_one {
                if cur_bin_idx <= lowest_bin as i32 {
                    break;
                }
                cur_bin_idx -= 1;
                bin_state = pool
                    .bin_states
                    .get(&(cur_bin_idx as i16))
                    .cloned()
                    .unwrap_or_default();
                cur_pos = max_pos();
                cur_dist -= bin_state.length_e6 as i64;
                upper = lower;
                lower = distance_e6_to_price_x64(cur_dist, reference)
                    .ok_or_else(|| err("distance -> price failed"))?;
            } else {
                if cur_bin_idx >= highest_bin as i32 {
                    break;
                }
                cur_bin_idx += 1;
                cur_pos = U256::ZERO;
                cur_dist = (cur_dist + bin_state.length_e6 as i64).clamp(-8_388_608, 8_388_607);
                lower = upper;
                bin_state = pool
                    .bin_states
                    .get(&(cur_bin_idx as i16))
                    .cloned()
                    .unwrap_or_default();
                upper = distance_e6_to_price_x64(cur_dist + bin_state.length_e6 as i64, reference)
                    .ok_or_else(|| err("distance -> price failed"))?;
            }
        } else {
            break;
        }
    }

    // 写回最后一个 bin（循环内换 bin 时已逐个写回前面的 bin）。
    pool.bin_states.insert(cur_bin_idx as i16, bin_state);

    let (amount_in_scaled, amount_out_scaled) = if specified_out {
        (
            st.calculated_scaled,
            amount_specified_scaled.saturating_sub(st.remaining_scaled),
        )
    } else {
        (
            amount_specified_scaled.saturating_sub(st.remaining_scaled),
            st.calculated_scaled,
        )
    };

    // binTotals update（`_executeSwap` 尾部）。
    let total_fee_scaled = total_platform_fee;
    if zero_for_one {
        let t0 = U256::from(pool.bin_totals.scaled_token0)
            .checked_add(amount_in_scaled)
            .and_then(|x| x.checked_sub(total_fee_scaled))
            .ok_or_else(|| err("binTotals t0 underflow"))?;
        let t1 = U256::from(pool.bin_totals.scaled_token1)
            .checked_sub(amount_out_scaled)
            .ok_or_else(|| err("binTotals t1 underflow"))?;
        pool.bin_totals.scaled_token0 = u128::try_from(t0).map_err(|_| err("t0 overflow"))?;
        pool.bin_totals.scaled_token1 = u128::try_from(t1).map_err(|_| err("t1 overflow"))?;
    } else {
        let t1 = U256::from(pool.bin_totals.scaled_token1)
            .checked_add(amount_in_scaled)
            .and_then(|x| x.checked_sub(total_fee_scaled))
            .ok_or_else(|| err("binTotals t1 underflow"))?;
        let t0 = U256::from(pool.bin_totals.scaled_token0)
            .checked_sub(amount_out_scaled)
            .ok_or_else(|| err("binTotals t0 underflow"))?;
        pool.bin_totals.scaled_token1 = u128::try_from(t1).map_err(|_| err("t1 overflow"))?;
        pool.bin_totals.scaled_token0 = u128::try_from(t0).map_err(|_| err("t0 overflow"))?;
    }

    pool.slot0.cur_bin_idx = cur_bin_idx as i16;
    pool.slot0.cur_pos_in_bin = u128::try_from(cur_pos).map_err(|_| err("pos overflow"))?;
    pool.slot0.cur_bin_dist_e6 = cur_dist as i32;

    Ok((amount_out_scaled, amount_in_scaled))
}

/// exact-out：给 `amount_out` 的 `token_out`，反推需要的 `token_in`。
///
/// 成功时就地更新 pool（slot0 / bin balances / binTotals），与合约 `swap`
/// 的 `amountSpecified < 0` 路径一致。返回 `amount_in_effective` = 需要付的
/// token_in（外部单位，向上取整）。
///
/// 与 Metric 合约一致：请求输出超过可用量时合约会 clamp 并**部分成交**；
/// 返回的 `amount_out` 可能小于请求值，调用方需要检查。
pub fn swap_exact_out_mut(
    pool: &mut MetricPropPool,
    token_in: Address,
    token_out: Address,
    amount_out: U256,
) -> Result<MetricSwapResult, AMMError> {
    let zero_for_one = if token_in == pool.token0() && token_out == pool.token1() {
        true
    } else if token_in == pool.token1() && token_out == pool.token0() {
        false
    } else {
        return Err(err("token pair mismatch"));
    };

    if amount_out.is_zero() {
        return Err(err("amountOut == 0"));
    }
    if amount_out > U256::from(i128::MAX as u128) {
        return Err(err("amountOut exceeds int128"));
    }

    let quote = quote_for_pool(pool)?;
    let scale_out = if zero_for_one {
        pool.immutables.token1_scale_multiplier
    } else {
        pool.immutables.token0_scale_multiplier
    };
    // 合约先按可用输出量 clamp 再做 scaling；必须先 clamp 再检查 u128 上界。
    // 否则一个远大于池深、但 raw 值合法（<= int128）的 exact-out 请求会在本地
    // 因 `amount_out * scale_out` 溢出而 Err，链上 quoter 却能成功返回部分成交。
    let available_out_scaled = if zero_for_one {
        U256::from(pool.bin_totals.scaled_token1)
    } else {
        U256::from(pool.bin_totals.scaled_token0)
    };
    let amount_out_scaled = match amount_out.checked_mul(scale_out) {
        Some(v) if v <= available_out_scaled => v,
        _ => available_out_scaled,
    };

    let reference = U256::from(quote.reference);
    let bid = U256::from(quote.bid);
    let ask = U256::from(quote.ask);
    let base_fee = if zero_for_one {
        div_ceil(
            reference
                .checked_mul(ONE_X64)
                .ok_or_else(|| err("baseFee mul overflow"))?,
            bid,
        )
        .ok_or_else(|| err("baseFee div overflow"))?
        .checked_sub(ONE_X64)
        .ok_or_else(|| err("baseFee underflow"))?
    } else {
        div_ceil(
            ask.checked_mul(ONE_X64)
                .ok_or_else(|| err("baseFee mul overflow"))?,
            reference,
        )
        .ok_or_else(|| err("baseFee div overflow"))?
        .checked_sub(ONE_X64)
        .ok_or_else(|| err("baseFee underflow"))?
    };
    let price_limit = if zero_for_one {
        U256::ZERO
    } else {
        U256::from(u128::MAX)
    };

    let mut work = pool.clone();
    let (out_scaled, in_scaled) = swap_exact_in_core(
        &mut work,
        zero_for_one,
        true,
        amount_out_scaled,
        reference,
        base_fee,
        price_limit,
    )?;

    let scale_in = if zero_for_one {
        work.immutables.token0_scale_multiplier
    } else {
        work.immutables.token1_scale_multiplier
    };
    let amount_in = div_ceil(in_scaled, scale_in).ok_or_else(|| err("amountIn ceil overflow"))?;
    let out_ext = out_scaled / scale_out;
    if amount_in.is_zero() || out_ext.is_zero() {
        return Err(err("FinalAmountIsZero"));
    }

    *pool = work;
    Ok(MetricSwapResult {
        amount_out: out_ext,
        amount_in_effective: amount_in,
        amount_in_scaled: in_scaled,
        amount_out_scaled: out_scaled,
        platform_fee_scaled: U256::ZERO,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 跨 3 个 bin 的 exact-in：间隔 bin（被完全耗尽但已离开）也必须写回。
    /// 回归：此前只在循环结束后写回 `cur_bin_idx`，中间 bin 的余额变化会丢。
    #[test]
    fn swap_writeback_persists_every_crossed_bin() {
        // 价格 2000（token1/token0）。每个 bin 1e18 token1 约需 5e14 token0 输入。
        let reference = ONE_X64.checked_mul(U256::from(2_000u64)).unwrap();
        let initial_t1 = 1_000_000_000_000_000_000u128;

        let mut pool = MetricPropPool::default();
        pool.immutables.lowest_bin = -5;
        pool.immutables.highest_bin = 5;
        pool.immutables.token0_scale_multiplier = U256::from(1u64);
        pool.immutables.token1_scale_multiplier = U256::from(1u64);
        pool.slot0.cur_bin_idx = 0;
        pool.slot0.cur_pos_in_bin = max_pos().to::<u128>();
        pool.slot0.cur_bin_dist_e6 = 0;
        for idx in -5i16..=5 {
            pool.bin_states.insert(
                idx,
                MetricBinState {
                    token0_balance_scaled: 0,
                    token1_balance_scaled: initial_t1,
                    length_e6: 100,
                    add_fee_buy_e6: 0,
                    add_fee_sell_e6: 0,
                },
            );
        }
        pool.bin_totals.scaled_token1 = initial_t1 * 11;

        // 1.75e15 的输入会耗尽 bin 0、bin -1（各约 5e14），
        // 剩余部分在 bin -2 成交。
        let amount_in = U256::from(1_750_000_000_000_000u128);
        swap_exact_in_core(
            &mut pool,
            true,
            false,
            amount_in,
            reference,
            U256::ZERO,
            U256::ZERO,
        )
        .unwrap();

        assert!(
            pool.bin_states[&0].token1_balance_scaled < initial_t1,
            "bin 0 must be saved after being exhausted"
        );
        assert!(
            pool.bin_states[&-1].token1_balance_scaled < initial_t1,
            "bin -1 must be saved after being exhausted"
        );
        assert!(
            pool.bin_states[&-2].token1_balance_scaled < initial_t1,
            "final bin must be saved"
        );
        // 被完全耗尽的 bin 余额应为 0（或只剩无法再产出的 dust），
        // 不能保留原始余额。
        assert_eq!(pool.bin_states[&0].token1_balance_scaled, 0);
        assert_eq!(pool.bin_states[&-1].token1_balance_scaled, 0);
        assert!(pool.slot0.cur_bin_idx < 0);
    }
}
