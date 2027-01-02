//! TwoCrypto `StableswapMath` 数学实现（`v2.1.0d` periphery / `v3.x`）
//!
//! 背景：
//! - 常规 TwoCrypto NG (`v2.1.0`) 走 CryptoSwap 数学路径（`cryptoswap.rs`）；
//! - YieldBasis 的 TwoCrypto 池部署在 `v2.1.0d` 分支，`get_dy` 依赖
//!   `TwocryptoView + StableswapMath` 组合逻辑（与标准路径不同）；
//! - twocrypto-ng **`v3.x`**（`version()` 形如 `v3.0.0`）沿用了同一套 `StableswapMath`
//!   不变量几何，并新增 `POLICY` 策略合约：池的 `_fee(xp)` 优先取 `POLICY.get_fee(xp)`
//!   （非零即覆盖原生 mid_fee/out_fee/fee_gamma 曲线）。
//!   因此 v3.x 的 quote 必须同时满足：
//!   1) 用 `StableswapMath` 求 `D` / `y`（而非 crypto 不变量）；
//!   2) 费率按 `policy_fee_rate` 复刻 `POLICY.get_fee(xp_post)`（见该函数文档），
//!      `None` 时才回退到本模块的 `fee()`（v2.1.0d 行为）。
//!   `fee()` 已是 v3 的 `fee_gamma * B / (fee_gamma * B / 1e18 + 1e18 - B)` 形式。
//!
//! 注意：`POLICY.get_fee` **不是常数**。对 `YBOraclizedPolicy`，它依赖 swap 之后的
//! `xp`、swap 方向相对 Pyth 报告价的 edge、报告年龄（`relax_time` 内折扣、之后回退
//! `fallback_fee`），以及 policy 快照的 `state.D` / `cached_A`。
//! "在 sync 时取一次 `fee()` 当常量"在报告新鲜窗口内会明显失真（可差 1% 以上）。
//!
//! 若对这类池使用标准 TwoCrypto 公式，本地 quote 会出现明显偏差，历史上出现过负输出问题。
//!
//! 来源：
//! - <https://github.com/curvefi/twocrypto-ng/blob/yb-pools-study/contracts/main/Twocrypto.vy>
//! - <https://github.com/curvefi/twocrypto-ng/blob/fynd-policy/contracts/main/Twocrypto.vy>（v3.0.0）
//! - <https://docs.yieldbasis.com/dev/contract-addresses>
//!
//! 维护说明：
//! - 本文件目标是按链上 view 路径进行“位级行为复刻”（尤其是 rounding 和 ramp 分支）；
//! - 后续升级时优先逐项比对 `_calc_D_ramp` / `_fee` / `get_dy` 相关逻辑。

use crate::amms::curve_ng::types::CurveNGTwoCryptoPolicyFee;
use crate::amms::error::AMMError;
use alloy::primitives::U256;

const N_COINS: U256 = U256::from_limbs([2, 0, 0, 0]);
const N_COINS_SQUARED: U256 = U256::from_limbs([4, 0, 0, 0]);
const A_MULTIPLIER: U256 = U256::from_limbs([10_000, 0, 0, 0]);
const PRECISION: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const MAX_ITER: usize = 255;
const FEE_DENOMINATOR: U256 = U256::from_limbs([10_000_000_000, 0, 0, 0]);
/// twocrypto v3 `MIN_FEE = 1e10 / 10 / 10000`（0.1 bps）
const MIN_FEE: U256 = U256::from_limbs([100_000, 0, 0, 0]);
/// twocrypto v3 `MAX_FEE = 1e10`（100%）
const MAX_FEE: U256 = U256::from_limbs([10_000_000_000, 0, 0, 0]);

fn mul_div(a: U256, b: U256, denom: U256, ctx: &str) -> Result<U256, AMMError> {
    if denom.is_zero() {
        return Err(AMMError::Msg(format!("{}: division by zero", ctx)));
    }
    let p = a
        .checked_mul(b)
        .ok_or_else(|| AMMError::Msg(format!("{}: mul overflow", ctx)))?;
    Ok(p / denom)
}

fn abs_diff(a: U256, b: U256) -> U256 {
    if a >= b {
        a - b
    } else {
        b - a
    }
}

pub fn stableswap_newton_d(amp: U256, xp: [U256; 2]) -> Result<U256, AMMError> {
    let s = xp[0]
        .checked_add(xp[1])
        .ok_or_else(|| AMMError::Msg("stableswap_newton_d: sum overflow".into()))?;
    if s.is_zero() {
        return Ok(U256::ZERO);
    }

    let ann = amp
        .checked_mul(N_COINS)
        .ok_or_else(|| AMMError::Msg("stableswap_newton_d: ann overflow".into()))?;

    let mut d = s;
    for _ in 0..MAX_ITER {
        let mut d_p = d;
        for x in xp {
            if x.is_zero() {
                return Err(AMMError::Msg("stableswap_newton_d: zero xp".into()));
            }
            d_p = mul_div(d_p, d, x, "stableswap_newton_d d_p")?;
        }
        d_p /= N_COINS_SQUARED;

        let d_prev = d;

        let ann_s = mul_div(ann, s, A_MULTIPLIER, "stableswap_newton_d ann_s")?;
        let d_p_n = d_p
            .checked_mul(N_COINS)
            .ok_or_else(|| AMMError::Msg("stableswap_newton_d: d_p_n overflow".into()))?;
        let num_left = ann_s
            .checked_add(d_p_n)
            .ok_or_else(|| AMMError::Msg("stableswap_newton_d: numerator overflow".into()))?;
        let numerator = num_left
            .checked_mul(d)
            .ok_or_else(|| AMMError::Msg("stableswap_newton_d: numerator mul overflow".into()))?;

        if ann < A_MULTIPLIER {
            return Err(AMMError::Msg(
                "stableswap_newton_d: ann below A_MULTIPLIER".into(),
            ));
        }
        let ann_minus = ann - A_MULTIPLIER;
        let den_left = mul_div(
            ann_minus,
            d,
            A_MULTIPLIER,
            "stableswap_newton_d denominator_left",
        )?;
        let den_right = d_p
            .checked_mul(U256::from(3u8))
            .ok_or_else(|| AMMError::Msg("stableswap_newton_d: denominator overflow".into()))?;
        let denominator = den_left
            .checked_add(den_right)
            .ok_or_else(|| AMMError::Msg("stableswap_newton_d: denominator add overflow".into()))?;

        if denominator.is_zero() {
            return Err(AMMError::Msg(
                "stableswap_newton_d: denominator is zero".into(),
            ));
        }
        d = numerator / denominator;

        if abs_diff(d, d_prev) <= U256::from(1u8) {
            return Ok(d);
        }
    }

    Err(AMMError::Msg(
        "stableswap_newton_d: did not converge".into(),
    ))
}

pub fn stableswap_get_y(amp: U256, xp: [U256; 2], d: U256, i: usize) -> Result<U256, AMMError> {
    if i >= 2 {
        return Err(AMMError::Msg("stableswap_get_y: i out of range".into()));
    }

    let ann = amp
        .checked_mul(N_COINS)
        .ok_or_else(|| AMMError::Msg("stableswap_get_y: ann overflow".into()))?;
    if ann.is_zero() {
        return Err(AMMError::Msg("stableswap_get_y: ann is zero".into()));
    }

    let other = if i == 0 { xp[1] } else { xp[0] };
    if other.is_zero() {
        return Err(AMMError::Msg("stableswap_get_y: other xp is zero".into()));
    }

    let mut c = d;
    c = mul_div(
        c,
        d,
        other
            .checked_mul(N_COINS)
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: other*N overflow".into()))?,
        "stableswap_get_y c1",
    )?;
    c = c
        .checked_mul(d)
        .ok_or_else(|| AMMError::Msg("stableswap_get_y: c*d overflow".into()))?;
    c = mul_div(
        c,
        A_MULTIPLIER,
        ann.checked_mul(N_COINS)
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: ann*N overflow".into()))?,
        "stableswap_get_y c2",
    )?;

    let b = other
        .checked_add(mul_div(d, A_MULTIPLIER, ann, "stableswap_get_y b")?)
        .ok_or_else(|| AMMError::Msg("stableswap_get_y: b overflow".into()))?;

    let mut y = d;
    for _ in 0..MAX_ITER {
        let y_prev = y;
        let y_sq = y
            .checked_mul(y)
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: y^2 overflow".into()))?;
        let numerator = y_sq
            .checked_add(c)
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: numerator overflow".into()))?;

        let two_y = y
            .checked_mul(U256::from(2u8))
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: 2y overflow".into()))?;
        let denominator = two_y
            .checked_add(b)
            .and_then(|v| v.checked_sub(d))
            .ok_or_else(|| AMMError::Msg("stableswap_get_y: denominator underflow".into()))?;

        if denominator.is_zero() {
            return Err(AMMError::Msg(
                "stableswap_get_y: denominator is zero".into(),
            ));
        }

        y = numerator / denominator;
        if abs_diff(y, y_prev) <= U256::from(1u8) {
            return Ok(y);
        }
    }

    Err(AMMError::Msg("stableswap_get_y: did not converge".into()))
}

pub fn calc_d_ramp(
    amp: U256,
    balances: [U256; 2],
    precisions: [U256; 2],
    price_scale: U256,
    stored_d: U256,
    future_a_gamma_time: U256,
    last_timestamp: U256,
) -> Result<U256, AMMError> {
    // 对齐 Twocrypto.vy 的 _calc_D_ramp:
    // ramp 未结束时使用 stableswap_newton_d 重算 D；否则使用存储的 D。
    if future_a_gamma_time > last_timestamp {
        let scaled = [
            balances[0]
                .checked_mul(precisions[0])
                .ok_or_else(|| AMMError::Msg("calc_d_ramp: xp0 overflow".into()))?,
            mul_div(
                balances[1],
                price_scale.checked_mul(precisions[1]).ok_or_else(|| {
                    AMMError::Msg("calc_d_ramp: price_scale*precision overflow".into())
                })?,
                PRECISION,
                "calc_d_ramp xp1",
            )?,
        ];
        stableswap_newton_d(amp, scaled)
    } else {
        Ok(stored_d)
    }
}

pub fn fee(xp: [U256; 2], mid_fee: U256, out_fee: U256, fee_gamma: U256) -> Result<U256, AMMError> {
    let mut b = xp[0]
        .checked_add(xp[1])
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: sum overflow".into()))?;
    if b.is_zero() {
        return Err(AMMError::Msg("twocrypto_v210d fee: zero balances".into()));
    }

    b = mul_div(
        PRECISION
            .checked_mul(N_COINS_SQUARED)
            .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: precision overflow".into()))?,
        xp[0],
        b,
        "twocrypto_v210d fee b1",
    )?;
    b = mul_div(
        b,
        xp[1],
        xp[0]
            .checked_add(xp[1])
            .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: sum overflow 2".into()))?,
        "twocrypto_v210d fee b2",
    )?;

    let fee_gamma_b = fee_gamma
        .checked_mul(b)
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: fee_gamma*B overflow".into()))?;
    let denominator = mul_div(
        fee_gamma_b,
        U256::from(1u8),
        PRECISION,
        "twocrypto_v210d fee denominator_left",
    )?
    .checked_add(PRECISION)
    .and_then(|v| v.checked_sub(b))
    .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: denominator overflow".into()))?;
    if denominator.is_zero() {
        return Err(AMMError::Msg(
            "twocrypto_v210d fee: denominator is zero".into(),
        ));
    }
    b = fee_gamma_b / denominator;

    let numerator = mid_fee
        .checked_mul(b)
        .and_then(|v| {
            out_fee
                .checked_mul(PRECISION - b)
                .and_then(|w| v.checked_add(w))
        })
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d fee: numerator overflow".into()))?;

    Ok(numerator / PRECISION)
}

/// `StableswapMath.get_p`（`gamma = 0`）：边际价 `dx/dy`，未乘 `price_scale`。
///
/// 复刻 `policy_math.vy::_get_p`（逐行照抄自 `StableswapMath.vy`）。
pub fn get_p(xp: [U256; 2], d: U256, a: U256) -> Result<U256, AMMError> {
    if xp[0].is_zero() || xp[1].is_zero() {
        return Err(AMMError::Msg("get_p: zero xp".into()));
    }
    let ann = a
        .checked_mul(N_COINS)
        .ok_or_else(|| AMMError::Msg("get_p: ann overflow".into()))?;
    let mut dr = d / N_COINS_SQUARED;
    for x in xp {
        dr = mul_div(dr, d, x, "get_p dr")?;
    }
    let xp0_a = mul_div(ann, xp[0], A_MULTIPLIER, "get_p xp0_a")?;
    let inner = xp0_a
        .checked_add(mul_div(dr, xp[0], xp[1], "get_p inner")?)
        .ok_or_else(|| AMMError::Msg("get_p: inner overflow".into()))?;
    let denom = xp0_a
        .checked_add(dr)
        .ok_or_else(|| AMMError::Msg("get_p: denom overflow".into()))?;
    mul_div(PRECISION, inner, denom, "get_p result")
}

/// `YBOraclizedPolicy._reported_edge`：swap 相对报告价的 edge（1e10 = 100%）。
fn reported_edge(
    xp: [U256; 2],
    old_xp: [U256; 2],
    price_scale: U256,
    report_price: U256,
    coin_in: usize,
) -> U256 {
    let coin_out = 1 - coin_in;
    let mut input_value = xp[coin_in].saturating_sub(old_xp[coin_in]);
    let mut output_value = old_xp[coin_out].saturating_sub(xp[coin_out]);
    if price_scale.is_zero() {
        return U256::ZERO;
    }
    if coin_in == 1 {
        input_value = input_value.saturating_mul(report_price) / price_scale;
    } else {
        output_value = output_value.saturating_mul(report_price) / price_scale;
    }
    if input_value >= output_value {
        return U256::ZERO;
    }
    FEE_DENOMINATOR - input_value.saturating_mul(FEE_DENOMINATOR) / output_value
}

/// `YBOraclizedPolicy._reported_fee`：fresh 费率按 `sqrt(age / relax_time)` 混合回 fallback。
fn reported_fee(p: &CurveNGTwoCryptoPolicyFee, reported_edge: U256, age_us: U256) -> U256 {
    let excess_edge = reported_edge.saturating_sub(reported_edge.min(p.base_fee));
    let fresh_fee = p
        .base_fee
        .saturating_add(p.capture.saturating_mul(excess_edge) / PRECISION)
        .min(p.fallback_fee);
    if age_us.is_zero() || fresh_fee == p.fallback_fee {
        return fresh_fee;
    }
    let relax_us = p.relax_time.saturating_mul(U256::from(1_000_000u64));
    if relax_us.is_zero() {
        return p.fallback_fee;
    }
    let discount = p.fallback_fee - fresh_fee;
    let root = super::cryptoswap::isqrt(
        discount.saturating_mul(discount).saturating_mul(age_us) / relax_us,
    );
    fresh_fee
        .saturating_add(root)
        .saturating_add(U256::from(1u8))
}

/// `YBOraclizedPolicy._is_corrective`：边际价朝报告价移动且未越过报告价。
fn is_corrective(
    xp: [U256; 2],
    old_xp: [U256; 2],
    d: U256,
    a: U256,
    price_scale: U256,
    report_price: U256,
    coin_in: usize,
) -> bool {
    if xp[0].is_zero() || xp[1].is_zero() {
        return false;
    }
    let (Ok(p_before), Ok(p_after)) = (get_p(old_xp, d, a), get_p(xp, d, a)) else {
        return false;
    };
    let p_before = p_before.saturating_mul(price_scale) / PRECISION;
    let p_after = p_after.saturating_mul(price_scale) / PRECISION;
    if coin_in == 0 {
        p_before < p_after && p_after <= report_price
    } else {
        p_before > p_after && p_after >= report_price
    }
}

/// 复刻 `YBOraclizedPolicy.get_fee(xp_post)`（v3.x 池 `_fee` 的覆盖源）。
///
/// 返回 0 表示 policy 不覆盖（`is_killed`）→ 调用方回退到原生 `fee()` 曲线；
/// 其余返回值由池按 `[MIN_FEE, MAX_FEE]` 截断。
///
/// - `xp_post`：**swap 之后、扣费之前**的缩放余额（与池 `_exchange` 传给 `_fee` 的一致）
/// - `pool_d`：本次 swap 使用的 `D`
/// - `now_ts`：求值时的区块时间戳（秒）；报告年龄 = `now_ts * 1e6 - report_obs_us`
pub fn policy_fee_rate(
    p: &CurveNGTwoCryptoPolicyFee,
    xp_post: [U256; 2],
    pool_d: U256,
    now_ts: U256,
) -> U256 {
    if p.killed {
        return U256::ZERO;
    }
    let old_xp = p.state_xp;
    // 只有 swap（一升一降）才可能拿到折扣
    let is_swap = (xp_post[0] > old_xp[0] && xp_post[1] < old_xp[1])
        || (xp_post[0] < old_xp[0] && xp_post[1] > old_xp[1]);
    if !is_swap {
        return p.fallback_fee;
    }
    if p.report_price.is_zero() || p.relax_time.is_zero() {
        return p.fallback_fee;
    }
    let age_us = now_ts
        .saturating_mul(U256::from(1_000_000u64))
        .saturating_sub(p.report_obs_us);
    // 报告年龄 >= relax_time → 折扣完全衰减
    if age_us >= p.relax_time.saturating_mul(U256::from(1_000_000u64)) {
        return p.fallback_fee;
    }
    // A ramp 中池会重算 D，与 policy 快照失配 → 无折扣
    if p.state_d.is_zero() || pool_d != p.state_d {
        return p.fallback_fee;
    }
    let coin_in = if xp_post[0] > old_xp[0] { 0 } else { 1 };
    let edge = reported_edge(
        xp_post,
        old_xp,
        p.state_price_scale,
        p.report_price,
        coin_in,
    );
    if edge.is_zero() {
        return p.fallback_fee;
    }
    let fee = reported_fee(p, edge, age_us);
    if fee < p.fallback_fee
        && is_corrective(
            xp_post,
            old_xp,
            p.state_d,
            p.cached_a,
            p.state_price_scale,
            p.report_price,
            coin_in,
        )
    {
        fee
    } else {
        p.fallback_fee
    }
}

/// `policy`：v3.x 池 `POLICY` 费率模型快照；`Some` 时按
/// [`policy_fee_rate`] 在 swap 后的 `xp` 上求费率（policy 返回 0 则回退原生 `fee()`），
/// `None` 时直接用原生 `fee()` 动态公式（v2.1.0d 行为）。
#[allow(clippy::too_many_arguments)]
pub fn get_dy(
    i: usize,
    j: usize,
    dx: U256,
    balances: [U256; 2],
    amp: U256,
    price_scale: U256,
    stored_d: U256,
    precisions: [U256; 2],
    mid_fee: U256,
    out_fee: U256,
    fee_gamma: U256,
    future_a_gamma_time: U256,
    last_timestamp: U256,
    policy: Option<&CurveNGTwoCryptoPolicyFee>,
    now_ts: U256,
) -> Result<U256, AMMError> {
    // 对齐 Twocrypto.vy 的 get_dy:
    // 1) 先经 _calc_D_ramp 得到 D
    // 2) 用 stableswap_get_y 求目标币 y
    // 3) 下采样并按 TwocryptoView._fee 扣费（v3.x 优先用 POLICY 覆盖值）
    if i >= 2 || j >= 2 || i == j {
        return Err(AMMError::Msg(
            "twocrypto_v210d get_dy: coin index out of range".into(),
        ));
    }
    if dx.is_zero() {
        return Err(AMMError::Msg("twocrypto_v210d get_dy: zero dx".into()));
    }

    let d = calc_d_ramp(
        amp,
        balances,
        precisions,
        price_scale,
        stored_d,
        future_a_gamma_time,
        last_timestamp,
    )?;

    let mut xp = balances;
    xp[i] = xp[i]
        .checked_add(dx)
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d get_dy: xp[i] overflow".into()))?;

    let mut scaled = [
        xp[0]
            .checked_mul(precisions[0])
            .ok_or_else(|| AMMError::Msg("twocrypto_v210d get_dy: xp0 scale overflow".into()))?,
        mul_div(
            xp[1],
            price_scale.checked_mul(precisions[1]).ok_or_else(|| {
                AMMError::Msg("twocrypto_v210d get_dy: xp1 scale overflow".into())
            })?,
            PRECISION,
            "twocrypto_v210d get_dy xp1 scale",
        )?,
    ];

    let y = stableswap_get_y(amp, scaled, d, j)?;
    if y >= scaled[j] {
        return Err(AMMError::Msg(
            "twocrypto_v210d get_dy: unsafe value for y".into(),
        ));
    }

    let mut dy = scaled[j]
        .checked_sub(y)
        .and_then(|v| v.checked_sub(U256::from(1u8)))
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d get_dy: dy underflow".into()))?;
    scaled[j] = y;

    if j > 0 {
        dy = mul_div(
            dy,
            PRECISION,
            price_scale,
            "twocrypto_v210d get_dy downscale",
        )?;
    }
    if precisions[j].is_zero() {
        return Err(AMMError::Msg(
            "twocrypto_v210d get_dy: precision is zero".into(),
        ));
    }
    dy /= precisions[j];

    let fee_rate = match policy {
        Some(p) => {
            // v3 `_fee(xp_post)`：policy 返回值非 0 即覆盖；0（killed）则回退原生曲线；
            // 两条分支在 v3 里都做 `[MIN_FEE, MAX_FEE]` 截断
            let f = policy_fee_rate(p, scaled, d, now_ts);
            let rate = if f.is_zero() {
                fee(scaled, mid_fee, out_fee, fee_gamma)?
            } else {
                f
            };
            rate.clamp(MIN_FEE, MAX_FEE)
        }
        None => fee(scaled, mid_fee, out_fee, fee_gamma)?,
    };
    let fee_amount = mul_div(dy, fee_rate, FEE_DENOMINATOR, "twocrypto_v210d get_dy fee")?;

    dy.checked_sub(fee_amount)
        .ok_or_else(|| AMMError::Msg("twocrypto_v210d get_dy: fee underflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn u(s: &str) -> U256 {
        U256::from_str(s).unwrap()
    }

    /// 0x6563…（crvUSD/WETH, v3.0.0）在块 26755600 的完整快照：
    /// 此刻银行里的 Pyth 报告 `age_us = 0`（obs_us = block.timestamp），
    /// `0 -> 1`（crvUSD 换 WETH）是朝报告价移动的 swap，费率按
    /// `base_fee + capture * edge` 折扣到 0.6%，而不是 2%。
    fn eth_pool_fresh_report_snapshot() -> CurveNGTwoCryptoPolicyFee {
        CurveNGTwoCryptoPolicyFee {
            base_fee: u("60000000"),
            capture: u("800000000000000000"),
            fallback_fee: u("200000000"),
            relax_time: u("90"),
            cached_a: u("50000"),
            state_xp: [
                u("16860280074790109616605150"),
                u("16851986684668798552566553"),
            ],
            state_d: u("33712266589440866458527141"),
            state_price_scale: u("1592940266453115164456"),
            report_price: u("1601583927059807004199"),
            report_obs_us: u("1798784616000000"),
            killed: false,
            synced_at_ts: u("1798784615"),
        }
    }

    const ETH_BAL: [&str; 2] = ["16860280074790109616605150", "10579170505992605732107"];
    const ETH_PRICE_SCALE: &str = "1592940266453115164456";
    const ETH_D: &str = "33712266589440866458527141";

    #[allow(clippy::too_many_arguments)]
    fn quote_eth_with_ts(
        i: usize,
        j: usize,
        dx: U256,
        policy: &CurveNGTwoCryptoPolicyFee,
        now_ts: U256,
    ) -> U256 {
        get_dy(
            i,
            j,
            dx,
            [u(ETH_BAL[0]), u(ETH_BAL[1])],
            u("50000"),
            u(ETH_PRICE_SCALE),
            u(ETH_D),
            [U256::from(1u8), U256::from(1u8)],
            u("136000000"),
            u("282000000"),
            u("4961947600000000"),
            U256::ZERO,
            u("1798784615"),
            Some(policy),
            now_ts,
        )
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn quote_eth(i: usize, j: usize, dx: U256, policy: Option<&CurveNGTwoCryptoPolicyFee>) -> U256 {
        get_dy(
            i,
            j,
            dx,
            [u(ETH_BAL[0]), u(ETH_BAL[1])],
            u("50000"),
            u(ETH_PRICE_SCALE),
            u(ETH_D),
            [U256::from(1u8), U256::from(1u8)],
            u("136000000"),
            u("282000000"),
            u("4961947600000000"),
            U256::ZERO,
            u("1798784615"),
            policy,
            u("1798784615"),
        )
        .unwrap()
    }

    /// 新鲜报告窗口内：`0 -> 1` 拿到折扣档 0.6%，本地逐 wei 等于链上 `get_dy`；
    /// 用"固定 fallback 2%"的旧建模会少报 1.39%（= 4394029157495 wei）。
    #[test]
    fn test_policy_fee_fresh_report_discount_matches_chain() {
        let policy = eth_pool_fresh_report_snapshot();
        let dx = u("500000000000000000"); // 0.5 WETH? no: 0.5 coin0 (crvUSD 0.5e18)
        let chain = u("311976070182101");

        let exact = quote_eth(0, 1, dx, Some(&policy));
        assert_eq!(
            exact, chain,
            "fresh report discount must match chain get_dy"
        );

        // 固定 fallback 费率（等价于"只缓存一个标量 rate"）会低估 1.39%
        let mut flat = eth_pool_fresh_report_snapshot();
        flat.report_price = U256::ZERO; // 报告不可用 → 走 fallback_fee
        let flat_out = quote_eth(0, 1, dx, Some(&flat));
        assert_eq!(flat_out, chain - u("4394029157495"));
        assert!(
            flat_out < exact,
            "flat fallback under-quotes in discount window"
        );
    }

    /// 反方向（WETH -> crvUSD）在报告窗口内也不享受折扣（边际价朝远离报告的方向走）
    #[test]
    fn test_policy_fee_wrong_direction_stays_fallback() {
        let policy = eth_pool_fresh_report_snapshot();
        let dx = u("500000000000000000");
        let exact = quote_eth(1, 0, dx, Some(&policy));
        assert_eq!(exact, u("780598591258288931496"));

        let mut flat = eth_pool_fresh_report_snapshot();
        flat.report_price = U256::ZERO;
        assert_eq!(quote_eth(1, 0, dx, Some(&flat)), exact);
    }

    /// 报告过期（age >= relax_time）→ 一律 fallback_fee：0x3136…（crvUSD/WBTC）在块
    /// 26755848 的报告年龄 2304s，链上 `get_dy` 与固定 2% 逐 wei 相等。
    #[test]
    fn test_policy_fee_stale_report_falls_back() {
        let balances = [u("10784166010423108517105681"), u("52577524597")];
        let price_scale = u("64377864816649183627075");
        let d = u("43379616536868407268013287");
        let policy = CurveNGTwoCryptoPolicyFee {
            base_fee: u("30000000"),
            capture: u("875000000000000000"),
            fallback_fee: u("200000000"),
            relax_time: u("90"),
            cached_a: u("50000"),
            // state.xp / state.D 取同一时刻的池子快照
            state_xp: [u("10784166010423108517105681"), u("338458433265382540336")],
            state_d: d,
            state_price_scale: price_scale,
            report_price: u("49535715069298280000000"),
            report_obs_us: u("1798785311000000"),
            killed: false,
            synced_at_ts: u("1798787615"),
        };
        let precisions = [U256::from(1u8), u("10000000000")];
        for (dx, expected) in [
            (u("250000000000000000000000"), u("493031784")),
            (u("500000000000000000000000"), u("980465483")),
        ] {
            let out = get_dy(
                0,
                1,
                dx,
                balances,
                u("50000"),
                price_scale,
                d,
                precisions,
                u("130000000"),
                u("130000000"),
                u("30000000000000000"),
                U256::ZERO,
                u("1798785311"),
                Some(&policy),
                u("1798787615"),
            )
            .unwrap();
            assert_eq!(out, expected, "stale report must charge fallback_fee (2%)");

            // 对照：不覆盖（None）时走原生 mid/out 曲线（1.3%）→ 偏乐观
            let legacy = get_dy(
                0,
                1,
                dx,
                balances,
                u("50000"),
                price_scale,
                d,
                precisions,
                u("130000000"),
                u("130000000"),
                u("30000000000000000"),
                U256::ZERO,
                u("1798785311"),
                None,
                U256::ZERO,
            )
            .unwrap();
            assert!(legacy > out, "native fee curve should over-quote");
        }
    }

    /// 报价时间可注入：把 `now_ts` 往后推 Δ 秒，等价于把报告观测时间往前挪 Δ 秒
    /// （受理的只有 age，非真实时间），且年龄越大报价越低（费率趋近 fallback_fee）。
    #[test]
    fn test_policy_fee_quote_timestamp_injection() {
        let policy = eth_pool_fresh_report_snapshot();
        let dx = u("500000000000000000");

        let at_snapshot = quote_eth(0, 1, dx, Some(&policy));
        assert_eq!(at_snapshot, u("311976070182101"));

        let mut later = policy.clone();
        later.synced_at_ts = policy.synced_at_ts + U256::from(12u64);

        // 等价：把 now_ts 推后 12s == 把 obs 提前 12s
        let mut shifted_obs = policy.clone();
        shifted_obs.report_obs_us = policy.report_obs_us - u("12000000");

        let a = quote_eth_with_ts(0, 1, dx, &later, later.synced_at_ts);
        let b = quote_eth_with_ts(0, 1, dx, &shifted_obs, policy.synced_at_ts);
        assert_eq!(a, b, "fee must depend on age only");
        assert!(a < at_snapshot, "older report must quote lower");
    }

    /// 报告年龄在折扣窗口内的中间点（0x6563…，块 26755635，`age = 12s`）：
    /// 费率是 `fresh + isqrt(discount^2 * age / relax)` 的混合值 1.1112%，
    /// 链上 `get_dy(0, 1, 0.5e18) = 309899276876429`，本地逐 wei 相等。
    /// （同块 26755650 `age = 59s` → 1.7335%，块 26755620 `age = 180s` → 2% 回落 fallback。）
    #[test]
    fn test_policy_fee_age_blend_matches_chain() {
        let policy = CurveNGTwoCryptoPolicyFee {
            base_fee: u("60000000"),
            capture: u("800000000000000000"),
            fallback_fee: u("200000000"),
            relax_time: u("90"),
            cached_a: u("50000"),
            state_xp: [
                u("16906904148611200402917342"),
                u("16817870807652095961837485"),
            ],
            state_d: u("33724755368837337597632321"),
            state_price_scale: u("1594095476652372659066"),
            report_price: u("1604539433415093209632"),
            report_obs_us: u("1798785035000000"),
            killed: false,
            synced_at_ts: u("1798785047"),
        };
        let out = get_dy(
            0,
            1,
            u("500000000000000000"),
            [
                u("16906904148611200402917342"),
                u("10550102584175138506936"),
            ],
            u("50000"),
            u("1594095476652372659066"),
            u("33724755368837337597632321"),
            [U256::from(1u8), U256::from(1u8)],
            u("136000000"),
            u("282000000"),
            u("4961947600000000"),
            U256::ZERO,
            u("1798785035"),
            Some(&policy),
            u("1798785047"),
        )
        .unwrap();
        assert_eq!(out, u("309899276876429"));
    }

    /// policy 费率按 v3 池 `_fee` 语义截断到 [MIN_FEE, MAX_FEE]；killed 返回 0 → 回退原生曲线
    #[test]
    fn test_policy_fee_clamped_and_killed() {
        let dx = u("500000000000000000");

        // policy 返回 0（killed / 未覆盖）→ 池回退原生 fee 曲线
        let mut zero = eth_pool_fresh_report_snapshot();
        zero.report_price = U256::ZERO;
        zero.fallback_fee = U256::ZERO;
        assert_eq!(quote_eth(0, 1, dx, Some(&zero)), quote_eth(0, 1, dx, None));

        // 低于 MIN_FEE 的 policy 返回值被截断到 MIN_FEE（不会出现负 fee）
        let mut low = eth_pool_fresh_report_snapshot();
        low.report_price = U256::ZERO;
        low.fallback_fee = U256::from(1u64);
        let low_out = quote_eth(0, 1, dx, Some(&low));
        let no_fee = quote_eth(
            0,
            1,
            dx,
            Some(&{
                let mut p = eth_pool_fresh_report_snapshot();
                p.killed = true; // killed → 原生曲线
                p
            }),
        );
        assert!(
            low_out >= no_fee,
            "1e-10 fee must not beat the native curve"
        );

        // fallback_fee >= MAX_FEE → 截断到 100%，输出为 0
        let mut huge = eth_pool_fresh_report_snapshot();
        huge.report_price = U256::ZERO;
        huge.fallback_fee = u("999999999999999999");
        assert_eq!(quote_eth(0, 1, dx, Some(&huge)), U256::ZERO);

        // killed：policy.get_fee 返回 0 → 池回退原生 fee 曲线
        let mut killed = eth_pool_fresh_report_snapshot();
        killed.killed = true;
        assert_eq!(
            quote_eth(0, 1, dx, Some(&killed)),
            quote_eth(0, 1, dx, None)
        );
        assert_eq!(
            policy_fee_rate(&killed, [u("1"), u("1")], u(ETH_D), u("1798784615")),
            U256::ZERO
        );
    }

    /// 报告年龄在 (0, relax_time) 内：`fresh + sqrt(discount^2 * age / relax)`，
    /// age 越大费率单调趋近 fallback_fee。
    #[test]
    fn test_policy_fee_age_blend_monotone() {
        let policy = eth_pool_fresh_report_snapshot();
        let mut fees = Vec::new();
        for age_s in [0u64, 10, 30, 60, 89, 90] {
            let mut p = policy.clone();
            p.report_obs_us = p
                .synced_at_ts
                .saturating_mul(U256::from(1_000_000u64))
                .saturating_sub(U256::from(age_s) * U256::from(1_000_000u64));
            // 取一个确实朝报告价移动的 post-swap xp：0->1 方向
            let dx = u("500000000000000000");
            let out = quote_eth(0, 1, dx, Some(&p));
            fees.push((age_s, out));
        }
        for w in fees.windows(2) {
            assert!(
                w[0].1 >= w[1].1,
                "larger report age must never improve the quote: {:?}",
                fees
            );
        }
        // age = 90s >= relax_time → 纯 fallback
        let mut stale = eth_pool_fresh_report_snapshot();
        stale.report_obs_us = stale
            .synced_at_ts
            .saturating_mul(U256::from(1_000_000u64))
            .saturating_sub(u("90000000"));
        assert_eq!(
            quote_eth(0, 1, u("500000000000000000"), Some(&stale)),
            quote_eth(
                0,
                1,
                u("500000000000000000"),
                Some(&{
                    let mut f = eth_pool_fresh_report_snapshot();
                    f.report_price = U256::ZERO;
                    f
                })
            )
        );
    }
}
