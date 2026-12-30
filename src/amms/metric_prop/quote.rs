//! Metric Price Provider 的本地 `quote()`。
//!
//! 复刻 `PriceProvider` / `AnchoredPriceProvider` 的 getQuote，及 5 个已验证
//! `source` 的共同公式（CompressedOracle mid ± spread）。使用的 oracle 值来自
//! Titan stateOverride 解码后的 `pool.oracle_readings`；`now` 用
//! `pool.target_block_time`（`1606824023 + 12*slot`）。
//!
//! provider 内部 staleness 仍以 target_block_time 为 block.timestamp；外层
//! 另由 `pool.quote_is_fresh()` 检查 processed_head 与墙钟，避免旧快照自证新鲜。
//!
//! 这里的失败一律返回 `Err`（fail closed），不输出“大概”的价格。

use std::collections::HashMap;

use alloy::primitives::{B256, U256};
use serde::{Deserialize, Serialize};

use crate::amms::error::AMMError;

use super::arith::{mul_div_ceil, mul_div_floor, ONE_X64};
use super::provider::{
    MetricAnchoredPriceProviderConfig, MetricCompressedOracleMidSpreadSource,
    MetricNoExpiryHalfSpreadConfig, MetricPriceProviderModel, MetricPriceProviderV1Config,
    MetricSourceModel, METRIC_BPS_BASE,
};
use super::types::{MetricOracleReading, MetricPriceGuard};
use super::MetricPropPool;

/// Q64.64 三元组；`bid`/`ask`/`reference` 都是 whole token1 per whole token0。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricQuote {
    pub bid: u128,
    pub ask: u128,
    pub reference: u128,
}

const Q64: U256 = ONE_X64;
const ORACLE_DECIMALS: u64 = 100_000_000;
const BPS_BASE: u128 = METRIC_BPS_BASE;
const CONFIDENCE_BASE: u128 = 10_000_000_000;
const STALL_SPREAD: u16 = u16::MAX;
const SATURATED_SPREAD: u16 = u16::MAX - 1;
const MAX_SPREAD_BPS: u16 = 50_000;

fn err(msg: impl Into<String>) -> AMMError {
    AMMError::Msg(format!("metric quote: {}", msg.into()))
}

fn is_stale(ref_time: u64, now: u64, max_delta: U256) -> bool {
    if ref_time == 0 || ref_time > now {
        return true;
    }
    U256::from(now - ref_time) > max_delta
}

fn guard_allows(guards: &HashMap<B256, MetricPriceGuard>, feed: B256, mid: u64) -> bool {
    // 没读到 guard 时按“无上限”处理（与 oracle 的 max==0 语义一致）。
    match guards.get(&feed) {
        Some(g) => g.allows(mid),
        None => true,
    }
}

/// 当前 pool 的本地 quote。`pool.target_block_time` 必须由 Titan slot 设置。
pub fn quote_for_pool(pool: &MetricPropPool) -> Result<MetricQuote, AMMError> {
    if !pool.quote_is_fresh() {
        return Err(err(
            "stale snapshot (processed head / wall-clock freshness gate)",
        ));
    }
    if pool.slot0.is_paused() {
        return Err(err("pool paused"));
    }
    let now = pool.target_block_time;
    if now == 0 {
        return Err(err("no target block time (no Titan slot yet)"));
    }
    match &pool.provider.model {
        MetricPriceProviderModel::PriceProviderV1(c) => {
            price_provider_v1_quote(c, &pool.oracle_readings, &pool.oracle_guards, now)
        }
        MetricPriceProviderModel::AnchoredPriceProvider(c) => {
            anchored_quote(c, &pool.oracle_readings, &pool.oracle_guards, now)
        }
        MetricPriceProviderModel::NoExpiryHalfSpread(c) => {
            no_expiry_half_spread_quote(c, &pool.oracle_readings, &pool.oracle_guards, now)
        }
        MetricPriceProviderModel::Unsupported(u) => Err(err(format!("unsupported: {}", u.reason))),
    }
}

/// 标准 `PriceProvider`（1.1.0）的 quote。逐行对应 `PriceProvider._getQuote`。
pub fn price_provider_v1_quote(
    c: &MetricPriceProviderV1Config,
    readings: &HashMap<B256, MetricOracleReading>,
    guards: &HashMap<B256, MetricPriceGuard>,
    now: u64,
) -> Result<MetricQuote, AMMError> {
    let r = readings
        .get(&c.offchain_feed_id)
        .ok_or_else(|| err("missing oracle reading"))?;

    if is_stale(r.timestamp_secs(), now, c.max_time_delta) {
        return Err(err("FeedStalled: stale oracle timestamp"));
    }
    let mid = r.price_e8;
    let spread = r.spread0;
    if mid == 0 || spread == STALL_SPREAD || spread > MAX_SPREAD_BPS {
        return Err(err("FeedStalled: invalid oracle mid/spread"));
    }
    if !guard_allows(guards, c.offchain_feed_id, mid) {
        return Err(err("FeedStalled: priceGuard violation"));
    }

    let mid = U256::from(mid);
    let spread = U256::from(spread);
    let confidence = c.confidence_param;
    let n = spread
        .checked_mul(confidence)
        .ok_or_else(|| err("confidence overflow"))?;

    let cb = U256::from(CONFIDENCE_BASE);
    let cb_plus_n = cb
        .checked_add(n)
        .ok_or_else(|| err("confidence base + spread overflow"))?;
    let bid_num = if n >= cb {
        U256::ZERO
    } else {
        mid.checked_mul(cb - n)
            .ok_or_else(|| err("bid num overflow"))?
    };
    let ask_num = mid
        .checked_mul(cb_plus_n)
        .ok_or_else(|| err("ask num overflow"))?;

    let bps = U256::from(BPS_BASE);
    let abs_step = U256::from(c.margin_step.unsigned_abs());
    let (step_bid, step_ask) = if c.margin_step >= 0 {
        (
            bps.checked_sub(abs_step)
                .ok_or_else(|| err("marginStep exceeds 100%"))?,
            bps.checked_add(abs_step)
                .ok_or_else(|| err("marginStep exceeds 100%"))?,
        )
    } else {
        (
            bps.checked_add(abs_step)
                .ok_or_else(|| err("marginStep exceeds 100%"))?,
            bps.checked_sub(abs_step)
                .ok_or_else(|| err("marginStep exceeds 100%"))?,
        )
    };

    let shaped_denom = U256::from(ORACLE_DECIMALS)
        .checked_mul(bps)
        .and_then(|x| x.checked_mul(cb))
        .ok_or_else(|| err("shaped denom overflow"))?;

    let bid_out = mul_div_floor(
        bid_num,
        Q64.checked_mul(step_bid)
            .ok_or_else(|| err("bid factor overflow"))?,
        shaped_denom,
    )
    .ok_or_else(|| err("bid mulDiv overflow"))?;
    let ask_out = mul_div_ceil(
        ask_num,
        Q64.checked_mul(step_ask)
            .ok_or_else(|| err("ask factor overflow"))?,
        shaped_denom,
    )
    .ok_or_else(|| err("ask mulDiv overflow"))?;

    if bid_out > ask_out {
        return Err(err("inverted shaped quote"));
    }

    // E8 量化 cover（PriceProvider 的 step 6）。
    let cover_factor = std::cmp::max(
        cb_plus_n
            .checked_mul(step_ask)
            .ok_or_else(|| err("cover factor overflow"))?,
        cb.checked_mul(bps)
            .ok_or_else(|| err("cover factor overflow"))?,
    );
    let ask_out = mul_div_ceil(
        mid + U256::from(1u64),
        Q64.checked_mul(cover_factor)
            .ok_or_else(|| err("cover numerator overflow"))?,
        shaped_denom,
    )
    .ok_or_else(|| err("ask cover mulDiv overflow"))?;

    if bid_out.is_zero() || ask_out > U256::from(u128::MAX) || bid_out >= ask_out {
        return Err(err("FeedStalled: invalid shaped quote"));
    }
    let ref_out =
        mul_div_floor(mid, Q64, U256::from(ORACLE_DECIMALS)).ok_or_else(|| err("ref overflow"))?;
    if ref_out < bid_out || ref_out > ask_out {
        return Err(err("FeedStalled: reference outside bid/ask"));
    }

    Ok(MetricQuote {
        bid: bid_out.to::<u128>(),
        ask: ask_out.to::<u128>(),
        reference: ref_out.to::<u128>(),
    })
}

/// `_scaledHalf(spreadBps, mult)`：`ceil(spread·1e12·mult / 1e18)`。
fn scaled_half(spread: U256, mult: U256) -> Option<U256> {
    mul_div_ceil(
        spread.checked_mul(U256::from(1_000_000_000_000u64))?,
        mult,
        U256::from(BPS_BASE),
    )
}

fn leg_ok(
    r: &MetricOracleReading,
    now: u64,
    max_staleness: U256,
    guards: &HashMap<B256, MetricPriceGuard>,
    feed: B256,
) -> bool {
    if is_stale(r.timestamp_secs(), now, max_staleness) {
        return false;
    }
    if r.price_e8 == 0 || r.spread0 >= SATURATED_SPREAD {
        return false;
    }
    guard_allows(guards, feed, r.price_e8)
}

/// 标准 `AnchoredPriceProvider`（不可变参数版本；我们抓到的 31 个 anchored 池
/// 的 `MUTABLE_PARAMS` 全为 false）的 quote。
pub fn anchored_quote(
    c: &MetricAnchoredPriceProviderConfig,
    readings: &HashMap<B256, MetricOracleReading>,
    guards: &HashMap<B256, MetricPriceGuard>,
    now: u64,
) -> Result<MetricQuote, AMMError> {
    if c.mutable_params {
        return Err(err("mutable AnchoredPriceProvider params not modeled"));
    }
    let base = readings
        .get(&c.base_feed_id)
        .ok_or_else(|| err("missing base anchor reading"))?;
    if !leg_ok(base, now, c.base_max_staleness, guards, c.base_feed_id) {
        return Err(err("base anchor leg invalid/stale"));
    }

    let bps = U256::from(BPS_BASE);
    let synthetic = c.quote_feed_id != B256::ZERO;
    let mut mid_num = U256::from(base.price_e8);
    let mut mid_den = U256::from(ORACLE_DECIMALS);
    let mut spread_sum = U256::from(base.spread0);
    let base_half =
        scaled_half(spread_sum, c.base_spread_mult).ok_or_else(|| err("baseHalf overflow"))?;
    let mut quote_half = U256::ZERO;

    if synthetic {
        let quote = readings
            .get(&c.quote_feed_id)
            .ok_or_else(|| err("missing quote anchor reading"))?;
        if !leg_ok(quote, now, c.quote_max_staleness, guards, c.quote_feed_id) {
            return Err(err("quote anchor leg invalid/stale"));
        }
        mid_den = U256::from(quote.price_e8);
        spread_sum = spread_sum
            .checked_add(U256::from(quote.spread0))
            .ok_or_else(|| err("spread sum overflow"))?;
        quote_half = scaled_half(U256::from(quote.spread0), c.quote_spread_mult)
            .ok_or_else(|| err("quoteHalf overflow"))?;
    }

    if base_half >= bps || quote_half >= bps || c.min_margin >= bps {
        return Err(err("anchor band invalid"));
    }
    let ask_half = if synthetic {
        mul_div_ceil(base_half + quote_half, bps, bps - quote_half)
            .ok_or_else(|| err("askHalf overflow"))?
    } else {
        base_half
    };
    if ask_half >= bps - c.min_margin {
        return Err(err("anchor ask band invalid"));
    }

    let (mut ref_bid, mut ref_ask);
    if synthetic {
        ref_bid = mul_div_floor(
            mid_num,
            Q64.checked_mul(bps - base_half)
                .ok_or_else(|| err("refBid numerator overflow"))?,
            (mid_den + U256::from(1u64))
                .checked_mul(bps + quote_half)
                .ok_or_else(|| err("refBid denominator overflow"))?,
        )
        .ok_or_else(|| err("refBid mulDiv overflow"))?;
        ref_ask = mul_div_ceil(
            mid_num + U256::from(1u64),
            Q64.checked_mul(bps + base_half)
                .ok_or_else(|| err("refAsk numerator overflow"))?,
            mid_den
                .checked_mul(bps - quote_half)
                .ok_or_else(|| err("refAsk denominator overflow"))?,
        )
        .ok_or_else(|| err("refAsk mulDiv overflow"))?;
        let margin = mul_div_ceil(
            mid_num,
            Q64.checked_mul(c.min_margin)
                .ok_or_else(|| err("margin numerator overflow"))?,
            mid_den
                .checked_mul(bps)
                .ok_or_else(|| err("margin denominator overflow"))?,
        )
        .ok_or_else(|| err("margin mulDiv overflow"))?;
        if ref_bid <= margin {
            return Err(err("anchor bid below margin"));
        }
        ref_bid -= margin;
        ref_ask = ref_ask
            .checked_add(margin)
            .ok_or_else(|| err("refAsk margin overflow"))?;
    } else {
        let half = base_half
            .checked_add(c.min_margin)
            .ok_or_else(|| err("anchor half overflow"))?;
        ref_bid = mul_div_floor(
            mid_num,
            Q64.checked_mul(bps - half)
                .ok_or_else(|| err("refBid numerator overflow"))?,
            mid_den
                .checked_mul(bps)
                .ok_or_else(|| err("den overflow"))?,
        )
        .ok_or_else(|| err("refBid mulDiv overflow"))?;
        ref_ask = mul_div_ceil(
            mid_num,
            Q64.checked_mul(bps + half)
                .ok_or_else(|| err("refAsk numerator overflow"))?,
            mid_den
                .checked_mul(bps)
                .ok_or_else(|| err("den overflow"))?,
        )
        .ok_or_else(|| err("refAsk mulDiv overflow"))?;
    }

    let ref_mid = mul_div_floor(mid_num, Q64, mid_den).ok_or_else(|| err("refMid overflow"))?;
    if ref_bid.is_zero() || ref_ask > U256::from(u128::MAX) || ref_bid >= ref_ask {
        return Err(err("anchor band degenerate"));
    }
    if !synthetic {
        // single-feed E8 cover: refAsk = bandEdge(mid+1, 1e18+baseHalf+minMargin, ceil)
        ref_ask = mul_div_ceil(
            mid_num + U256::from(1u64),
            Q64.checked_mul(bps + base_half + c.min_margin)
                .ok_or_else(|| err("cover numerator overflow"))?,
            mid_den
                .checked_mul(bps)
                .ok_or_else(|| err("den overflow"))?,
        )
        .ok_or_else(|| err("cover mulDiv overflow"))?;
    }
    if ref_ask > U256::from(u128::MAX) {
        return Err(err("anchor ask overflow"));
    }

    match &c.source_model {
        MetricSourceModel::None => {
            if c.source != alloy::primitives::Address::ZERO {
                return Err(err("source address set but source model missing"));
            }
            Ok(MetricQuote {
                bid: ref_bid.to::<u128>(),
                ask: ref_ask.to::<u128>(),
                reference: ref_mid.to::<u128>(),
            })
        }
        MetricSourceModel::CompressedOracleMidSpread(s) => {
            let (cb, ca) = source_mid_spread_quote(s, readings, guards, now)
                .ok_or_else(|| err("source getQuote failed"))?;
            let bid = std::cmp::min(ref_bid, U256::from(cb));
            let ask = std::cmp::max(ref_ask, U256::from(ca));
            if bid.is_zero() || bid >= ask {
                return Err(err("clamped quote invalid"));
            }
            Ok(MetricQuote {
                bid: bid.to::<u128>(),
                ask: ask.to::<u128>(),
                reference: ref_mid.to::<u128>(),
            })
        }
        MetricSourceModel::Unsupported(u) => Err(err(format!("unsupported source: {}", u.reason))),
    }
}

/// `mainnet-noexpiry-halfspread-1.0.0`（USDC/USDT 头号池）的 quote。
///
/// 与 PriceProvider 的塑形公式一致（confidence=5000、marginStep=0），但：
/// 只检查 `refTime == 0 || refTime > block.timestamp`，**没有最大过期时间**。
pub fn no_expiry_half_spread_quote(
    c: &MetricNoExpiryHalfSpreadConfig,
    readings: &HashMap<B256, MetricOracleReading>,
    guards: &HashMap<B256, MetricPriceGuard>,
    now: u64,
) -> Result<MetricQuote, AMMError> {
    let r = readings
        .get(&c.offchain_feed_id)
        .ok_or_else(|| err("missing oracle reading"))?;

    if r.timestamp_secs() == 0 || r.timestamp_secs() > now {
        return Err(err("FeedStalled: zero/future oracle timestamp"));
    }
    let mid = r.price_e8;
    let spread = r.spread0;
    if mid == 0 || spread == STALL_SPREAD || spread > MAX_SPREAD_BPS {
        return Err(err("FeedStalled: invalid oracle mid/spread"));
    }
    if !guard_allows(guards, c.offchain_feed_id, mid) {
        return Err(err("FeedStalled: priceGuard violation"));
    }

    let mid = U256::from(mid);
    let spread = U256::from(spread);
    let cb = U256::from(CONFIDENCE_BASE);
    let n = spread
        .checked_mul(c.confidence_param)
        .ok_or_else(|| err("confidence overflow"))?;
    if n >= cb {
        return Err(err("confidence >= 100%"));
    }
    let cb_plus_n = cb
        .checked_add(n)
        .ok_or_else(|| err("confidence base + spread overflow"))?;

    let denom = U256::from(ORACLE_DECIMALS)
        .checked_mul(cb)
        .ok_or_else(|| err("denom overflow"))?;
    let bid = mul_div_floor(
        mid.checked_mul(cb - n)
            .ok_or_else(|| err("bid num overflow"))?,
        Q64,
        denom,
    )
    .ok_or_else(|| err("bid mulDiv overflow"))?;
    let ask = mul_div_ceil(
        mid + U256::from(1u64),
        Q64.checked_mul(cb_plus_n)
            .ok_or_else(|| err("ask factor overflow"))?,
        denom,
    )
    .ok_or_else(|| err("ask mulDiv overflow"))?;
    let reference =
        mul_div_floor(mid, Q64, U256::from(ORACLE_DECIMALS)).ok_or_else(|| err("ref overflow"))?;

    if bid.is_zero()
        || bid >= ask
        || ask > U256::from(u128::MAX)
        || reference < bid
        || reference > ask
    {
        return Err(err("FeedStalled: invalid no-expiry quote"));
    }

    Ok(MetricQuote {
        bid: bid.to::<u128>(),
        ask: ask.to::<u128>(),
        reference: reference.to::<u128>(),
    })
}

/// 5 个已验证 source 的共同公式：`mid × (1e6 ± spread) / (1e6)`，Q64.64。
///
/// 返回 (bid, ask)；source 自己的 reference 被 Anchored 丢弃。
pub fn source_mid_spread_quote(
    s: &MetricCompressedOracleMidSpreadSource,
    readings: &HashMap<B256, MetricOracleReading>,
    guards: &HashMap<B256, MetricPriceGuard>,
    now: u64,
) -> Option<(u128, u128)> {
    if s.paused {
        return None;
    }
    let r = readings.get(&s.feed_id)?;
    if is_stale(r.timestamp_secs(), now, s.max_time_delta) {
        return None;
    }
    if r.timestamp_secs() > now {
        return None;
    }
    if r.price_e8 == 0
        || r.spread0 == STALL_SPREAD
        || r.spread1 == STALL_SPREAD
        || r.spread0 > MAX_SPREAD_BPS
        || r.spread1 > MAX_SPREAD_BPS
    {
        return None;
    }
    if !guard_allows(guards, s.feed_id, r.price_e8) {
        return None;
    }

    let million = U256::from(1_000_000u64);
    let mid = U256::from(r.price_e8);
    let bid = mul_div_floor(
        mid.checked_mul(million - U256::from(r.spread0))?,
        Q64,
        U256::from(ORACLE_DECIMALS).checked_mul(million)?,
    )?;
    let ask = mul_div_ceil(
        mid.checked_mul(million + U256::from(r.spread1))?,
        Q64,
        U256::from(ORACLE_DECIMALS).checked_mul(million)?,
    )?;
    if bid.is_zero() || bid > U256::from(u128::MAX) || ask > U256::from(u128::MAX) || bid >= ask {
        return None;
    }
    Some((bid.to::<u128>(), ask.to::<u128>()))
}

/// 给 tests / 外层使用的本地 `getQuote` 便捷入口：只有 provider 与 oracle 读数
/// 就够（不要求 pool 有 bin 状态）。
pub fn quote_from_readings(
    model: &MetricPriceProviderModel,
    readings: &HashMap<B256, MetricOracleReading>,
    guards: &HashMap<B256, MetricPriceGuard>,
    now: u64,
) -> Result<MetricQuote, AMMError> {
    match model {
        MetricPriceProviderModel::PriceProviderV1(c) => {
            price_provider_v1_quote(c, readings, guards, now)
        }
        MetricPriceProviderModel::AnchoredPriceProvider(c) => {
            anchored_quote(c, readings, guards, now)
        }
        MetricPriceProviderModel::NoExpiryHalfSpread(c) => {
            no_expiry_half_spread_quote(c, readings, guards, now)
        }
        MetricPriceProviderModel::Unsupported(u) => Err(err(format!("unsupported: {}", u.reason))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_formula_matches_f41a_quote() {
        let reading = MetricOracleReading {
            price_e8: 152_416_446_464,
            spread0: 153,
            spread1: 153,
            timestamp_ms: 1_798_009_583_000,
        };
        let s = MetricCompressedOracleMidSpreadSource {
            address: Default::default(),
            oracle: Default::default(),
            feed_id: B256::ZERO,
            max_time_delta: U256::ZERO,
            future_tolerance: U256::ZERO,
            paused: false,
            paused_guard_supported: false,
        };
        let mut readings = HashMap::new();
        readings.insert(B256::ZERO, reading);
        let (bid, ask) =
            source_mid_spread_quote(&s, &readings, &HashMap::new(), 1_798_009_583).expect("quote");
        assert_eq!(bid, 28_111_570_077_070_376_576_105u128);
        assert_eq!(ask, 28_120_173_533_842_846_299_206u128);
    }

    #[test]
    fn source_formula_matches_928e_quote() {
        let reading = MetricOracleReading {
            price_e8: 13_995_997_056,
            spread0: 1078,
            spread1: 1078,
            timestamp_ms: 1_798_012_499_000,
        };
        let s = MetricCompressedOracleMidSpreadSource {
            address: Default::default(),
            oracle: Default::default(),
            feed_id: B256::ZERO,
            max_time_delta: U256::ZERO,
            future_tolerance: U256::ZERO,
            paused: false,
            paused_guard_supported: false,
        };
        let mut readings = HashMap::new();
        readings.insert(B256::ZERO, reading);
        let (bid, ask) =
            source_mid_spread_quote(&s, &readings, &HashMap::new(), 1_798_012_499).expect("quote");
        assert_eq!(bid, 2_579_022_570_877_675_299_873u128);
        assert_eq!(ask, 2_584_588_944_090_811_328_459u128);
    }

    #[test]
    fn no_expiry_quote_matches_usdc_usdt_onchain() {
        let reading = MetricOracleReading {
            price_e8: 100_102_500,
            spread0: 18,
            spread1: 18,
            timestamp_ms: 1_798_012_823_000,
        };
        let c = MetricNoExpiryHalfSpreadConfig {
            offchain_oracle: Default::default(),
            offchain_feed_id: B256::ZERO,
            confidence_param: U256::from(5_000u64),
        };
        let mut readings = HashMap::new();
        readings.insert(B256::ZERO, reading);
        let q = no_expiry_half_spread_quote(&c, &readings, &HashMap::new(), 1_798_013_447)
            .expect("quote");
        assert_eq!(q.bid, 18_465_485_795_517_226_440u128);
        assert_eq!(q.ask, 18_465_818_361_722_082_317u128);
        assert_eq!(q.reference, 18_465_651_986_385_103_906u128);
    }
}
