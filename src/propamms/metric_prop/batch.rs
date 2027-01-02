//! Metric 池初始化：从链上批量读 immutables + slot0/binTotals + 全部 bin 状态 + provider。
//!
//! 读取方式（与仓库里 UniswapV3 等模块的 batch request 约定一致）：
//! - 池状态：调用 `GetMetricPropPoolMetaBatchRequest` / `GetMetricPropPoolBinsBatchRequest`
//!   的构造器字节码（`deploy_builder().call_raw()`，一次 `eth_call` 批量处理多个池）；
//! - provider/source 分类：异构、带预期 revert 的 try-getter，走 Multicall3
//!   `aggregate3(allowFailure=true)` 分批探测（`provider_batch.rs`）；
//! - priceGuard：同样用 Multicall3 批量读取。
//!
//! 所有阶段固定同一个 `block`，先完成 provider 分类再只对 supported 池读取 bins，
//! 避免对 unsupported 池做无用的重存储读取。

use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    sol,
    sol_types::{SolCall, SolValue},
};
use futures::StreamExt;
use tracing::warn;

use crate::core::error::AMMError;
use crate::dispatch::amm::AMM;

use super::{
    multicall::{aggregate3_batch, BatchCall},
    provider::MetricPriceProvider,
    provider_batch::MetricProviderRequest,
    types::{
        metric_bin_state_slot, IMetricOffchainOracle, IMetricOmmPool, MetricBinState,
        MetricBinTotals, MetricPoolImmutables, MetricPriceGuard, MetricSlot0, METRIC_CHAIN_ID,
    },
    MetricPropPool,
};

sol! {
    #[sol(rpc)]
    GetMetricPropPoolMetaBatchRequest,
    "src/core/abi/GetMetricPropPoolMetaBatchRequest.json",
}

sol! {
    #[sol(rpc)]
    GetMetricPropPoolBinsBatchRequest,
    "src/core/abi/GetMetricPropPoolBinsBatchRequest.json",
}

/// Solidity `abi.encode(a, b, ...)`（多个顶层动态值）在开头只有各分量偏移；
/// alloy 的 `SolValue` 对多元组按“单个动态 tuple”编码，需要先补一个
/// 指向 tuple 起点的外层偏移（0x20）。
fn tuple_payload(bytes: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(bytes.len() + 32);
    payload.resize(31, 0);
    payload.push(0x20);
    payload.extend_from_slice(bytes);
    payload
}

/// 阈值保护：单个池的 bin 数超过该值时拒绝初始化（正常 1..=160，见文档）。
const MAX_BIN_COUNT: usize = 4096;

/// 单个 Meta batch call 的池数上限。
///
/// batch request 合约通过构造器 `return` 数据，Ethereum 把返回值当 deployed
/// code 检查 EIP-170 24KB 上限；每池约 28 words，20 池约 18KB，留足余量。
const META_BATCH_POOLS: usize = 20;

/// 单个 Bins batch call 的 bin 槽总数上限（返回值受 EIP-170 24KB 限制）。
const BINS_BATCH_MAX_SLOTS: usize = 512;

/// 单个 Bins batch call 的条目数上限（控制数组 offset/长度等头部开销）。
const BINS_BATCH_MAX_ENTRIES: usize = 32;

/// 单个 Multicall3 batch 的调用数上限（用于 provider/source 探测）。
const MAX_CALLS_PER_MULTICALL: usize = 200;

/// 同一批内的专用 batch request 调用并发上限（不同 chunk 之间并发）。
const BATCH_CONTRACT_IN_FLIGHT: usize = 3;

struct BinReadEntry {
    pool_idx: usize,
    start_bin: i32,
    pool_address: Address,
    token0: Address,
    token1: Address,
    slots: Vec<B256>,
}

type MetaPoolResult = Result<(MetricPoolImmutables, Vec<B256>), AMMError>;
type BinsPoolResult = Result<(Vec<B256>, u8, u8), AMMError>;

async fn fetch_meta_chunk<N, P>(
    provider: &P,
    block: BlockId,
    indices: Vec<usize>,
    addresses: Vec<Address>,
) -> Result<Vec<(usize, MetaPoolResult)>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let bytes =
        GetMetricPropPoolMetaBatchRequest::deploy_builder(provider.clone(), addresses.clone())
            .call_raw()
            .block(block)
            .await
            .map_err(|e| AMMError::Msg(format!("metric: meta batch eth_call failed: {e}")))?;
    let meta_payload = tuple_payload(&bytes);
    let (success, immutables, fixed_slots): (
        Vec<bool>,
        Vec<IMetricOmmPool::PoolImmutables>,
        Vec<Vec<B256>>,
    ) = <(
        Vec<bool>,
        Vec<IMetricOmmPool::PoolImmutables>,
        Vec<Vec<B256>>,
    ) as SolValue>::abi_decode(&meta_payload)
    .map_err(|e| AMMError::Msg(format!("metric: meta batch decode failed: {e}")))?;
    if success.len() != indices.len()
        || immutables.len() != indices.len()
        || fixed_slots.len() != indices.len()
    {
        return Err(AMMError::Msg(
            "metric: meta batch returned mismatched array lengths".into(),
        ));
    }

    let mut out = Vec::with_capacity(indices.len());
    for j in 0..indices.len() {
        let i = indices[j];
        let address = addresses[j];
        if !success[j] {
            out.push((
                i,
                Err(AMMError::Msg(format!(
                    "metric: getImmutables/extsload failed for {address}"
                ))),
            ));
            continue;
        }
        let slots = fixed_slots[j].clone();
        if slots.len() != 4 {
            out.push((
                i,
                Err(AMMError::Msg(format!(
                    "metric: expected 4 fixed storage words for {address}, got {}",
                    slots.len()
                ))),
            ));
            continue;
        }
        match MetricPoolImmutables::from_sol(immutables[j].clone()) {
            Ok(immutables) => out.push((i, Ok((immutables, slots)))),
            Err(e) => out.push((i, Err(AMMError::Msg(e)))),
        }
    }
    Ok(out)
}

async fn fetch_bins_chunk<N, P>(
    provider: &P,
    block: BlockId,
    group: Vec<BinReadEntry>,
) -> Result<Vec<(BinReadEntry, BinsPoolResult)>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let pool_addresses: Vec<Address> = group.iter().map(|e| e.pool_address).collect();
    let token0s: Vec<Address> = group.iter().map(|e| e.token0).collect();
    let token1s: Vec<Address> = group.iter().map(|e| e.token1).collect();
    let bin_slots: Vec<Vec<B256>> = group.iter().map(|e| e.slots.clone()).collect();
    let bytes = GetMetricPropPoolBinsBatchRequest::deploy_builder(
        provider.clone(),
        pool_addresses,
        token0s,
        token1s,
        bin_slots,
    )
    .call_raw()
    .block(block)
    .await
    .map_err(|e| AMMError::Msg(format!("metric: bins batch eth_call failed: {e}")))?;
    let bins_payload = tuple_payload(&bytes);
    let (success, bin_words, decimals0, decimals1): (
        Vec<bool>,
        Vec<Vec<B256>>,
        Vec<U256>,
        Vec<U256>,
    ) = <(Vec<bool>, Vec<Vec<B256>>, Vec<U256>, Vec<U256>) as SolValue>::abi_decode(&bins_payload)
        .map_err(|e| AMMError::Msg(format!("metric: bins batch decode failed: {e}")))?;
    if success.len() != group.len()
        || bin_words.len() != group.len()
        || decimals0.len() != group.len()
        || decimals1.len() != group.len()
    {
        return Err(AMMError::Msg(
            "metric: bins batch returned mismatched array lengths".into(),
        ));
    }

    let mut out = Vec::with_capacity(group.len());
    for (j, entry) in group.into_iter().enumerate() {
        let address = entry.pool_address;
        let result = if !success[j] {
            Err(AMMError::Msg(format!(
                "metric: bins/decimals batch failed for {address}"
            )))
        } else if bin_words[j].len() != entry.slots.len() {
            Err(AMMError::Msg(format!(
                "metric: bins batch returned {} words for {address}, expected {}",
                bin_words[j].len(),
                entry.slots.len()
            )))
        } else {
            let d0 = u8::try_from(decimals0[j]).map_err(|_| {
                AMMError::Msg(format!("metric: token0 decimals out of u8 for {address}"))
            })?;
            let d1 = u8::try_from(decimals1[j]).map_err(|_| {
                AMMError::Msg(format!("metric: token1 decimals out of u8 for {address}"))
            })?;
            Ok((bin_words[j].clone(), d0, d1))
        };
        out.push((entry, result));
    }
    Ok(out)
}

/// 单池初始化（保持原 API；内部走同一套批量实现）。
pub(crate) async fn init_one<N, P>(
    pool: MetricPropPool,
    block: BlockId,
    provider: P,
) -> Result<MetricPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut results = init_pools_batch::<N, P>(vec![pool], block, &provider).await?;
    results
        .pop()
        .unwrap_or_else(|| Err(AMMError::Msg("metric: init_one returned no result".into())))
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
    // 批处理的所有阶段必须固定在同一个块上；`latest` 等 tag 先解析成具体块号。
    let block = match block.as_u64() {
        Some(n) => BlockId::from(n),
        None => BlockId::from(
            provider
                .get_block_number()
                .await
                .map_err(|e| AMMError::Msg(format!("metric: get_block_number failed: {e}")))?,
        ),
    };

    enum Order {
        Other(AMM),
        Metric(usize),
    }

    let mut order = Vec::with_capacity(amms.len());
    let mut metric_pools = Vec::new();
    for amm in amms {
        match amm {
            AMM::MetricPropPool(pool) => {
                order.push(Order::Metric(metric_pools.len()));
                metric_pools.push(pool);
            }
            other => order.push(Order::Other(other)),
        }
    }
    if metric_pools.is_empty() {
        return Ok(order
            .into_iter()
            .filter_map(|slot| match slot {
                Order::Other(amm) => Some(amm),
                Order::Metric(_) => None,
            })
            .collect());
    }

    let addresses: Vec<Address> = metric_pools.iter().map(|p| p.pool_address).collect();
    let results = init_pools_batch::<N, P>(metric_pools, block, &provider).await?;

    let mut initialized: Vec<Option<MetricPropPool>> = (0..results.len()).map(|_| None).collect();
    let mut last_error: Option<AMMError> = None;
    for (i, result) in results.into_iter().enumerate() {
        match result {
            Ok(pool) => initialized[i] = Some(pool),
            Err(AMMError::UnsupportedProvider { provider, reason }) => {
                warn!(
                    pool = %addresses[i],
                    provider = %provider,
                    reason = %reason,
                    "metric: unsupported provider; skipping pool in batch"
                );
            }
            Err(e) => {
                warn!(
                    pool = %addresses[i],
                    error = %e,
                    "metric: init failed for one pool; continuing with other pools"
                );
                last_error = Some(e);
            }
        }
    }
    if initialized.iter().all(Option::is_none) {
        if let Some(e) = last_error {
            return Err(e);
        }
    }

    let mut out = Vec::with_capacity(order.len());
    for slot in order {
        match slot {
            Order::Other(amm) => out.push(amm),
            Order::Metric(i) => {
                if let Some(pool) = initialized[i].take() {
                    out.push(AMM::MetricPropPool(pool));
                }
            }
        }
    }
    Ok(out)
}

/// 真正的批量初始化实现。
///
/// 外层 `Err` 表示共享批量 RPC 失败；每个池自己的读取/解码错误放在内层
/// `Err`，由 `init_batch` / `init_one` 决定跳过还是向上抛。
async fn init_pools_batch<N, P>(
    mut pools: Vec<MetricPropPool>,
    block: BlockId,
    provider: &P,
) -> Result<Vec<Result<MetricPropPool, AMMError>>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let n = pools.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut errors: Vec<Option<AMMError>> = (0..n).map(|_| None).collect();
    for (i, pool) in pools.iter().enumerate() {
        if pool.pool_address == Address::ZERO {
            errors[i] = Some(AMMError::Msg(
                "metric: init_one called with zero pool address".into(),
            ));
        }
    }

    // --- 1) getImmutables + slot0/1/2/3：专用批量合约，一批多个池 ---------
    let mut active: Vec<usize> = (0..n).filter(|&i| errors[i].is_none()).collect();
    let meta_chunks: Vec<(Vec<usize>, Vec<Address>)> = active
        .chunks(META_BATCH_POOLS)
        .map(|chunk| {
            let indices = chunk.to_vec();
            let addresses = chunk.iter().map(|&i| pools[i].pool_address).collect();
            (indices, addresses)
        })
        .collect();
    let mut meta_stream =
        futures::stream::iter(meta_chunks.into_iter().map(|(indices, addresses)| {
            let provider = provider.clone();
            async move { fetch_meta_chunk::<N, P>(&provider, block, indices, addresses).await }
        }))
        .buffered(BATCH_CONTRACT_IN_FLIGHT);
    while let Some(chunk_result) = meta_stream.next().await {
        for (i, result) in chunk_result? {
            let (immutables, slots) = match result {
                Ok(value) => value,
                Err(e) => {
                    errors[i] = Some(e);
                    continue;
                }
            };
            let bin_count = immutables.bin_count();
            if bin_count == 0 || bin_count > MAX_BIN_COUNT {
                errors[i] = Some(AMMError::Msg(format!(
                    "metric: unsupported bin range {}..={} ({} bins)",
                    immutables.lowest_bin, immutables.highest_bin, bin_count
                )));
                continue;
            }

            pools[i].immutables = immutables;
            pools[i].slot0 = MetricSlot0::from_word(U256::from_be_slice(slots[0].as_slice()));
            pools[i].bin_totals =
                MetricBinTotals::from_word(U256::from_be_slice(slots[1].as_slice()));
            pools[i].stored_price_provider = Address::from_word(slots[3]);
        }
    }

    // --- 2) provider/source 分类：Multicall3 批量 try-getter ---------------
    active = (0..n).filter(|&i| errors[i].is_none()).collect();
    if !active.is_empty() {
        let requests: Vec<MetricProviderRequest> = active
            .iter()
            .map(|&i| {
                let active_provider =
                    if pools[i].immutables.immutable_price_provider != Address::ZERO {
                        pools[i].immutables.immutable_price_provider
                    } else {
                        pools[i].stored_price_provider
                    };
                MetricProviderRequest {
                    address: active_provider,
                    pool_address: pools[i].pool_address,
                }
            })
            .collect();
        let provider_results =
            MetricPriceProvider::fetch_batch::<N, P>(&requests, provider, block).await?;
        for (&i, result) in active.iter().zip(provider_results) {
            match result {
                Ok(provider) => {
                    if let Some(reason) = provider.model.unsupported_reason() {
                        errors[i] = Some(AMMError::UnsupportedProvider {
                            provider: provider.address,
                            reason: reason.to_string(),
                        });
                    } else {
                        pools[i].provider = provider;
                    }
                }
                Err(e) => errors[i] = Some(e),
            }
        }
    }

    // --- 3) 只对 supported 池批量读 bins + token decimals ------------------
    //
    // 每个 Bins batch 按 bin 槽总数切组；provider 分类失败的池不再浪费重读取。
    // 单个池超过 512 bins 时拆成多个条目，避免触发 EIP-170 返回值大小限制。
    let supported: Vec<usize> = (0..n).filter(|&i| errors[i].is_none()).collect();
    let mut entries: Vec<BinReadEntry> = Vec::new();
    for i in supported {
        let imm = &pools[i].immutables;
        let mut start = imm.lowest_bin as i32;
        let end = imm.highest_bin as i32;
        while start <= end {
            let chunk_end = (start + BINS_BATCH_MAX_SLOTS as i32 - 1).min(end);
            let slots = (start..=chunk_end)
                .map(|idx| metric_bin_state_slot(idx as i16))
                .collect();
            entries.push(BinReadEntry {
                pool_idx: i,
                start_bin: start,
                pool_address: pools[i].pool_address,
                token0: imm.token0,
                token1: imm.token1,
                slots,
            });
            start = chunk_end + 1;
        }
    }

    let mut groups: Vec<Vec<BinReadEntry>> = Vec::new();
    let mut current: Vec<BinReadEntry> = Vec::new();
    let mut current_slots = 0usize;
    for entry in entries {
        let entry_slots = entry.slots.len();
        if !current.is_empty()
            && (current_slots.saturating_add(entry_slots) > BINS_BATCH_MAX_SLOTS
                || current.len() >= BINS_BATCH_MAX_ENTRIES)
        {
            groups.push(std::mem::take(&mut current));
            current_slots = 0;
        }
        current_slots = current_slots.saturating_add(entry_slots);
        current.push(entry);
    }
    if !current.is_empty() {
        groups.push(current);
    }

    let mut bins_stream = futures::stream::iter(groups.into_iter().map(|group| {
        let provider = provider.clone();
        async move { fetch_bins_chunk::<N, P>(&provider, block, group).await }
    }))
    .buffered(BATCH_CONTRACT_IN_FLIGHT);
    while let Some(chunk_result) = bins_stream.next().await {
        for (entry, result) in chunk_result? {
            let i = entry.pool_idx;
            match result {
                Ok((words, d0, d1)) => {
                    if errors[i].is_some() {
                        continue;
                    }
                    for (offset, word) in words.iter().enumerate() {
                        let idx = (entry.start_bin + offset as i32) as i16;
                        pools[i].bin_states.insert(
                            idx,
                            MetricBinState::from_word(U256::from_be_slice(word.as_slice())),
                        );
                    }
                    pools[i].decimals0 = d0;
                    pools[i].decimals1 = d1;
                }
                Err(e) => {
                    if errors[i].is_none() {
                        errors[i] = Some(e);
                    }
                }
            }
        }
    }

    // --- 4) 批量读取 priceGuard --------------------------------------------
    let mut guard_calls = Vec::new();
    let mut guard_meta = Vec::new();
    for i in 0..n {
        if errors[i].is_some() {
            continue;
        }
        for (oracle, feed_id) in pools[i].provider.model.oracle_inputs() {
            guard_calls.push(BatchCall::new(
                oracle,
                IMetricOffchainOracle::priceGuardCall { feedId: feed_id }.abi_encode(),
            ));
            guard_meta.push((i, feed_id));
        }
    }
    if !guard_calls.is_empty() {
        let results =
            aggregate3_batch::<N, P>(provider, block, guard_calls, MAX_CALLS_PER_MULTICALL).await?;
        for ((i, feed_id), result) in guard_meta.into_iter().zip(results) {
            if !result.success {
                continue;
            }
            let decoded = <IMetricOffchainOracle::priceGuardCall as SolCall>::abi_decode_returns(
                &result.data,
            );
            if let Ok(guard) = decoded {
                pools[i].oracle_guards.insert(
                    feed_id,
                    MetricPriceGuard {
                        min: guard.min,
                        max: guard.max,
                    },
                );
            }
        }
    }

    // --- 5) 整理结果 --------------------------------------------------------
    let mut results = Vec::with_capacity(n);
    for (mut pool, error) in pools.into_iter().zip(errors.into_iter()) {
        match error {
            Some(e) => results.push(Err(e)),
            None => {
                pool.chain_id = METRIC_CHAIN_ID;
                if let BlockId::Number(BlockNumberOrTag::Number(n)) = block {
                    pool.last_synced_block = pool.last_synced_block.max(n);
                    // provider 参数与 priceGuard 是在这个块读的。单独维护字段级水位，
                    // 周期对账不能用它判断池状态新鲜度（那由 last_synced_block/事件驱动）。
                    pool.provider_config_block = n;
                    pool.oracle_guard_block = n;
                }
                results.push(Ok(pool));
            }
        }
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    #[test]
    fn metrics_fixed_slot_constants_are_0_to_3() {
        use crate::propamms::metric_prop::types::{
            METRIC_SLOT0, METRIC_SLOT1_BIN_TOTALS, METRIC_SLOT2_NOTIONAL_ACCUMULATORS,
            METRIC_SLOT3_PRICE_PROVIDER,
        };
        let slots = [
            METRIC_SLOT0,
            METRIC_SLOT1_BIN_TOTALS,
            METRIC_SLOT2_NOTIONAL_ACCUMULATORS,
            METRIC_SLOT3_PRICE_PROVIDER,
        ];
        assert_eq!(slots, [0, 1, 2, 3]);
    }
}
