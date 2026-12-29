//! Metric 池初始化：从链上读 immutables + slot0/binTotals + 全部 bin 状态 + provider。
//!
//! 读取方式：
//! - `getImmutables()`：一次 eth_call（PoolImmutables 24 个字段）；
//! - slot0 / slot1 / slot2 / slot3 + `_binStates[lowest..=highest]`：走
//!   `storage_slots_at_chunked`（bulk-SLOAD runtime，一次 eth_call 读多个槽）；
//! - token decimals：ERC20 `decimals()`；
//! - provider：`MetricPriceProvider::fetch`（`version()` → 分类 → 参数）。
//!
//! 本文件不做任何报价计算；只构造可序列化的池状态。

use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
};
use tracing::warn;

use crate::amms::amm::AMM;
use crate::amms::error::AMMError;
use crate::amms::evm_storage::storage_slots_at_chunked;
use crate::amms::IERC20;

use super::provider::MetricPriceProvider;
use super::types::{
    metric_bin_state_slot, IMetricOffchainOracle, IMetricOmmPool, MetricBinState, MetricBinTotals,
    MetricPoolImmutables, MetricPriceGuard, MetricSlot0, METRIC_CHAIN_ID, METRIC_SLOT0,
    METRIC_SLOT1_BIN_TOTALS, METRIC_SLOT2_NOTIONAL_ACCUMULATORS, METRIC_SLOT3_PRICE_PROVIDER,
};

fn slot_word(slot: u64) -> B256 {
    B256::from(U256::from(slot).to_be_bytes::<32>())
}

/// 阈值保护：单个池的 bin 数超过该值时拒绝初始化（正常 1..=160，见文档）。
const MAX_BIN_COUNT: usize = 4096;

pub(crate) async fn init_one<N, P>(
    mut pool: super::MetricPropPool,
    block: BlockId,
    provider: P,
) -> Result<super::MetricPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    if pool.pool_address == Address::ZERO {
        return Err(AMMError::Msg(
            "metric: init_one called with zero pool address".into(),
        ));
    }

    let imm_sol = IMetricOmmPool::new(pool.pool_address, provider.clone())
        .getImmutables()
        .block(block)
        .call()
        .await?;
    let immutables = MetricPoolImmutables::from_sol(imm_sol).map_err(AMMError::Msg)?;

    let bin_count = immutables.bin_count();
    if bin_count == 0 || bin_count > MAX_BIN_COUNT {
        return Err(AMMError::Msg(format!(
            "metric: unsupported bin range {}..={} ({} bins)",
            immutables.lowest_bin, immutables.highest_bin, bin_count
        )));
    }

    // --- bulk-SLOAD: 固定 4 个槽 + 全部 bin 槽 ---------------------------
    let mut slots = Vec::with_capacity(4 + bin_count);
    slots.push(slot_word(METRIC_SLOT0));
    slots.push(slot_word(METRIC_SLOT1_BIN_TOTALS));
    slots.push(slot_word(METRIC_SLOT2_NOTIONAL_ACCUMULATORS));
    slots.push(slot_word(METRIC_SLOT3_PRICE_PROVIDER));
    for idx in (immutables.lowest_bin as i32)..=(immutables.highest_bin as i32) {
        slots.push(metric_bin_state_slot(idx as i16));
    }

    let words =
        storage_slots_at_chunked::<N, P>(&provider, pool.pool_address, &slots, block).await?;
    if words.len() != slots.len() {
        return Err(AMMError::Msg(format!(
            "metric: bulk-SLOAD returned {} values, expected {}",
            words.len(),
            slots.len()
        )));
    }

    pool.immutables = immutables;
    pool.slot0 = MetricSlot0::from_word(words[0]);
    pool.bin_totals = MetricBinTotals::from_word(words[1]);
    pool.stored_price_provider = Address::from_word(B256::from(words[3]));

    for (i, idx) in
        ((pool.immutables.lowest_bin as i32)..=(pool.immutables.highest_bin as i32)).enumerate()
    {
        let word = words[4 + i];
        pool.bin_states
            .insert(idx as i16, MetricBinState::from_word(word));
    }

    // --- token decimals ----------------------------------------------------
    pool.decimals0 = IERC20::new(pool.immutables.token0, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await?;
    pool.decimals1 = IERC20::new(pool.immutables.token1, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await?;

    // --- provider ----------------------------------------------------------
    let active_provider = if pool.immutables.immutable_price_provider != Address::ZERO {
        pool.immutables.immutable_price_provider
    } else {
        pool.stored_price_provider
    };
    pool.provider = MetricPriceProvider::fetch::<N, P>(
        active_provider,
        pool.pool_address,
        provider.clone(),
        block,
    )
    .await?;
    if let Some(reason) = pool.provider.model.unsupported_reason() {
        return Err(AMMError::UnsupportedProvider {
            provider: active_provider,
            reason: reason.to_string(),
        });
    }

    // priceGuard(feedId) 是 oracle 的 view（不在 Titan stateOverride 里；初始化时读一次）。
    for (oracle, feed_id) in pool.provider.model.oracle_inputs() {
        if let Ok(ret) = IMetricOffchainOracle::new(oracle, provider.clone())
            .priceGuard(feed_id)
            .block(block)
            .call()
            .await
        {
            pool.oracle_guards.insert(
                feed_id,
                MetricPriceGuard {
                    min: ret.min,
                    max: ret.max,
                },
            );
        }
    }

    pool.chain_id = METRIC_CHAIN_ID;
    if let BlockId::Number(BlockNumberOrTag::Number(n)) = block {
        pool.last_synced_block = pool.last_synced_block.max(n);
        // provider 参数与 priceGuard 是在这个块读的。单独维护字段级水位，
        // 周期对账不能用它判断池状态新鲜度（那由 last_synced_block/事件驱动）。
        pool.provider_config_block = n;
        pool.oracle_guard_block = n;
    }

    Ok(pool)
}

/// `Factory::init_batch` 的 Metric 分支。
pub async fn init_batch<N, P>(
    amms: Vec<AMM>,
    block: BlockId,
    provider: P,
) -> Result<Vec<AMM>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut out = Vec::with_capacity(amms.len());
    for amm in amms {
        match amm {
            AMM::MetricPropPool(pool) => {
                let pool_address = pool.pool_address;
                match init_one::<N, P>(pool, block, provider.clone()).await {
                    Ok(pool) => out.push(AMM::MetricPropPool(pool)),
                    Err(AMMError::UnsupportedProvider { provider, reason }) => {
                        warn!(
                            pool = %pool_address,
                            provider = %provider,
                            reason = %reason,
                            "metric: unsupported provider; skipping pool in batch"
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_word_is_big_endian_slot_number() {
        assert_eq!(
            slot_word(3).to_string(),
            "0x0000000000000000000000000000000000000000000000000000000000000003"
        );
    }
}
