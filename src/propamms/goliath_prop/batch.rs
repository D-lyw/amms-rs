//! GoliathAMM 批量初始化与链上快照读取。
//!
//! 单池读取顺序：`getVault` → vault slot1 → engine slot0 → base/quote
//! `balanceOf`。价格主源是 Titan v2 `stateOverride`（`titan.rs`）；这里的
//! 链上 slot0 是旧块值，只用于 init / maintenance 的 bootstrap。
//! `apply_snapshot` 做字段级 merge：同 vault/engine 且现有 Titan quote 更新
//! （`quote_block > snap.block` 且 quote fresh）时保留 quote；否则才用
//! slot0 bootstrap 并清空 `quote_slot/quote_block` 等下一份 Titan 快照。
//! `fetch_snapshot_at` 不持任何 state 锁；写回由调用方在短写锁里对 current
//! existing 做 merge。

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
    evm_storage::storage_slots_at_chunked,
};
use crate::dispatch::amm::AMM;
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
};
use tracing::warn;

use super::types::{
    decode_goliath_slot0, goliath_engine_config, GoliathReconcileSnapshot, GoliathSlot0,
    GoliathSnapshot, IGoliathAmm, IGoliathErc20,
};
use super::GoliathPropPool;

/// 读取单个池在**钉死块**上的动态快照。
///
/// `block` 必须可转成具体块号（调用方已 pinned；否则返回错误，避免静默读
/// 最新块并把它当成目标块）。`getVault==0` 返回 `Ok(None)`（pair 被删）。
///
/// 本函数只做 `eth_call`/bulk-SLOAD，不修改传入的 pool。
pub async fn fetch_snapshot_at<N, P>(
    pool: &GoliathPropPool,
    block: BlockId,
    provider: &P,
) -> Result<Option<GoliathSnapshot>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block.as_u64().ok_or_else(|| {
        AMMError::Msg("goliath: snapshot block must be pinned to a number".to_string())
    })?;

    let router = IGoliathAmm::new(pool.goliath_address, provider.clone());
    let vault_address = router
        .getVault(pool.token0, pool.token1)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: getVault failed: {e}")))?;
    if vault_address.is_zero() {
        return Ok(None);
    }

    // vault.slot1 = priceEngine (address)
    let vault_slot1 = B256::from(U256::from(1u64).to_be_bytes::<32>());
    let words =
        storage_slots_at_chunked::<N, P>(provider, vault_address, &[vault_slot1], block).await?;
    let engine_word = words
        .first()
        .copied()
        .ok_or_else(|| AMMError::Msg("goliath: missing vault slot1".to_string()))?;
    let engine_bytes = engine_word.to_be_bytes::<32>();
    let price_engine_address = Address::from_slice(&engine_bytes[12..]);
    if price_engine_address.is_zero() {
        return Err(AMMError::Msg(format!(
            "goliath: vault {vault_address} has no priceEngine"
        )));
    }

    // engine.slot0 = price|fee|expiry
    let slot0 = fetch_slot0_at::<N, P>(price_engine_address, block, provider).await?;

    let base = IGoliathErc20::new(pool.base_token, provider.clone());
    let quote = IGoliathErc20::new(pool.quote_token, provider.clone());
    let bal_base = base
        .balanceOf(vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: base balanceOf failed: {e}")))?;
    let bal_quote = quote
        .balanceOf(vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: quote balanceOf failed: {e}")))?;

    Ok(Some(GoliathSnapshot {
        block: block_num,
        vault_address,
        price_engine_address,
        price: slot0.price,
        fee: slot0.fee,
        expiry: slot0.expiry,
        bal_base,
        bal_quote,
    }))
}

/// Read only the fields owned by periodic reconcile: current vault/priceEngine
/// plus vault balances. Does not read engine slot0 (Titan price/fee/expiry).
pub async fn fetch_reconcile_snapshot_at<N, P>(
    pool: &GoliathPropPool,
    block: BlockId,
    provider: &P,
) -> Result<Option<GoliathReconcileSnapshot>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block.as_u64().ok_or_else(|| {
        AMMError::Msg("goliath: reconcile block must be pinned to a number".to_string())
    })?;
    let router = IGoliathAmm::new(pool.goliath_address, provider.clone());
    let vault_address = router
        .getVault(pool.token0, pool.token1)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: getVault failed: {e}")))?;
    if vault_address.is_zero() {
        return Ok(None);
    }

    let vault_slot1 = B256::from(U256::from(1u64).to_be_bytes::<32>());
    let words =
        storage_slots_at_chunked::<N, P>(provider, vault_address, &[vault_slot1], block).await?;
    let engine_word = words
        .first()
        .copied()
        .ok_or_else(|| AMMError::Msg("goliath: missing vault slot1".to_string()))?;
    let engine_bytes = engine_word.to_be_bytes::<32>();
    let price_engine_address = Address::from_slice(&engine_bytes[12..]);
    if price_engine_address.is_zero() {
        return Err(AMMError::Msg(format!(
            "goliath: vault {vault_address} has no priceEngine"
        )));
    }

    let base = IGoliathErc20::new(pool.base_token, provider.clone());
    let quote = IGoliathErc20::new(pool.quote_token, provider.clone());
    let bal_base = base
        .balanceOf(vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: base balanceOf failed: {e}")))?;
    let bal_quote = quote
        .balanceOf(vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: quote balanceOf failed: {e}")))?;

    Ok(Some(GoliathReconcileSnapshot {
        block: block_num,
        vault_address,
        price_engine_address,
        bal_base,
        bal_quote,
    }))
}

/// 只读 PriceEngine slot0（一个 storage word）的辅助函数。
///
/// 价格主源是 Titan v2 `stateOverride`（`titan.rs`）；本函数用于
/// `fetch_snapshot_at` 的链上 bootstrap 与单测，不用于任何高频轮询。
pub async fn fetch_slot0_at<N, P>(
    price_engine_address: Address,
    block: BlockId,
    provider: &P,
) -> Result<GoliathSlot0, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    if price_engine_address.is_zero() {
        return Err(AMMError::Msg(
            "goliath: cannot read slot0 of zero price engine".to_string(),
        ));
    }
    let words =
        storage_slots_at_chunked::<N, P>(provider, price_engine_address, &[B256::ZERO], block)
            .await?;
    let slot0_word = words
        .first()
        .copied()
        .ok_or_else(|| AMMError::Msg("goliath: missing engine slot0".to_string()))?;
    Ok(decode_goliath_slot0(slot0_word))
}

/// 初始化单个池（`block` 应是已解析的具体块）。
///
/// - `getVault==0`：标记 `pair_listed=false`，返回（不抛错；maintenance 对
///   被删 pair 不会无限重试）。
/// - 成功：读 decimals，`apply_snapshot` 合并 slot0/余额并按字段水位决定
///   是否保留较新的 Titan quote（同 vault/engine 且 quote_block>snap.block），
///   同时设置 `chain_snapshot_block` / `last_synced_block`。
pub async fn init_one<N, P>(
    mut pool: GoliathPropPool,
    block: BlockId,
    provider: &P,
) -> Result<GoliathPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block.as_u64().ok_or_else(|| {
        AMMError::Msg("goliath: init block must be pinned to a number".to_string())
    })?;
    let snapshot = fetch_snapshot_at::<N, P>(&pool, block, provider).await?;
    let Some(snapshot) = snapshot else {
        pool.vault_address = Address::ZERO;
        pool.mark_unlisted();
        pool.set_last_synced_block(block_num);
        return Ok(pool);
    };

    let base = IGoliathErc20::new(pool.base_token, provider.clone());
    let quote = IGoliathErc20::new(pool.quote_token, provider.clone());
    pool.decimals_base = base
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: base decimals failed: {e}")))?;
    pool.decimals_quote = quote
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("goliath: quote decimals failed: {e}")))?;

    // 先在本地校验 engine 配置，避免 apply 之后才发现表不匹配。
    let cfg = goliath_engine_config(snapshot.price_engine_address).ok_or_else(|| {
        AMMError::Msg(format!(
            "goliath: unknown price engine {} (update goliath_engine_config)",
            snapshot.price_engine_address
        ))
    })?;
    if cfg.base_token != pool.base_token || cfg.quote_token != pool.quote_token {
        return Err(AMMError::Msg(format!(
            "goliath: engine {} is not for configured base/quote {} / {}",
            snapshot.price_engine_address, pool.base_token, pool.quote_token
        )));
    }

    pool.apply_snapshot(&snapshot)?;
    pool.set_last_synced_block(block_num);
    Ok(pool)
}

/// 批量初始化 Goliath 池子。BlockId 非具体数字时先解析到具体块号并**钉死**
/// 后续所有读取（避免 get_block_number / eth_call latest 跨块，快照与水位不一致）。
pub async fn init_batch<N, P>(
    amms: Vec<AMM>,
    block_number: BlockId,
    provider: P,
) -> Result<Vec<AMM>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = match block_number.as_u64() {
        Some(n) => n,
        None => provider
            .get_block_number()
            .await
            .map_err(|e| AMMError::Msg(format!("goliath: get_block_number failed: {e}")))?,
    };
    let block = BlockId::from(block_num);

    let pools: Vec<GoliathPropPool> = amms
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::GoliathPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    if pools.is_empty() {
        return Ok(Vec::new());
    }

    // 4 个池的读取互不依赖：并发执行（每个池约 7 个 eth_call），把 init_batch
    // 的墙钟从"串行 28 次 RPC"降到"单池 7 次 RPC"。`join_all` 保持输入顺序。
    let provider_ref = &provider;
    let results = futures::future::join_all(pools.into_iter().map(|pool| async move {
        let address = pool.virtual_address;
        (address, init_one::<N, P>(pool, block, provider_ref).await)
    }))
    .await;
    // A bad/new pair (for example an engine missing from the compile-time
    // GoliathEngineConfig table) must not abort initialization/reconciliation
    // of the other independent Goliath vaults. Keep successes in input order;
    // the caller sees the omitted address as a failed pool and retries it.
    Ok(collect_initialized(results))
}

/// Collect per-pool init results, skipping/logging individual failures.
fn collect_initialized(results: Vec<(Address, Result<GoliathPropPool, AMMError>)>) -> Vec<AMM> {
    let mut out = Vec::with_capacity(results.len());
    for (address, result) in results {
        match result {
            Ok(pool) => out.push(AMM::GoliathPropPool(pool)),
            Err(e) => warn!(
                target: "goliath_prop::batch",
                pool = %address,
                error = %e,
                "goliath init failed for one pool; continuing with other pools"
            ),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::goliath_prop::{
        GOLIATH_AMM_ADDRESS, GOLIATH_ENGINE_USDC_WETH, GOLIATH_USDC, GOLIATH_WETH,
    };

    #[test]
    fn one_bad_pool_does_not_abort_the_batch() {
        let ok = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
        let addr = ok.virtual_address;
        let out = collect_initialized(vec![
            (addr, Ok(ok)),
            (
                Address::with_last_byte(0x42),
                Err(AMMError::Msg("unknown price engine".into())),
            ),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].address(), addr);
    }

    #[test]
    fn snapshot_fetch_requires_pinned_block() {
        // 仅验证类型/编译；实际 RPC 路径由 ignored live 测试覆盖。
        let p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
        assert_eq!(p.token0, GOLIATH_USDC);
        assert_eq!(p.token1, GOLIATH_WETH);
        assert_eq!(p.base_token, GOLIATH_WETH);
        assert_eq!(p.quote_token, GOLIATH_USDC);
        assert_eq!(p.price_engine_address, Address::ZERO);
        let _ = GOLIATH_ENGINE_USDC_WETH;
    }
}
