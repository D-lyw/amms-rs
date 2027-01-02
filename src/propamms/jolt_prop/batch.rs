//! Jolt initialization and on-chain bootstrap snapshots.
//!
//! The chain lane word read here is only used to initialize/repair state.
//! It is not a next-block quote: `apply_snapshot` clears the Titan quote
//! identity until a fresh stateOverride frame arrives.

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
    evm_storage::storage_slots_at_chunked,
};
use crate::dispatch::amm::AMM;
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, U256},
    providers::Provider,
};
use tracing::warn;

use super::types::{
    decode_jolt_lane_word, jolt_lane_base, IJoltErc20, IJoltVenue, JoltSnapshot,
    JOLT_REGISTRY_ADDRESS,
};
use super::JoltPropPool;

/// Read the on-chain bootstrap snapshot for one pool at a pinned block.
pub async fn fetch_snapshot_at<N, P>(
    pool: &JoltPropPool,
    block: BlockId,
    provider: &P,
) -> Result<Option<JoltSnapshot>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block
        .as_u64()
        .ok_or_else(|| AMMError::Msg("jolt: snapshot block must be a number".into()))?;

    let lane_base = jolt_lane_base(pool.venue_address, pool.token0, pool.token1);
    let words =
        storage_slots_at_chunked::<N, P>(provider, JOLT_REGISTRY_ADDRESS, &[lane_base], block)
            .await?;
    let word = words
        .first()
        .copied()
        .ok_or_else(|| AMMError::Msg("jolt: missing lane word".into()))?;
    let Some((update_timestamp, slot0)) = decode_jolt_lane_word(word) else {
        // A listed pair can still have no active lane yet (numSlots=0/slot0
        // zero).  It is initialized as unlisted rather than failing the whole
        // batch; maintenance / a later Titan snapshot can reactivate it.
        return Ok(None);
    };

    let t0 = IJoltErc20::new(pool.token0, provider.clone());
    let t1 = IJoltErc20::new(pool.token1, provider.clone());
    let bal0 = t0
        .balanceOf(pool.vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: token0 balanceOf failed: {e}")))?;
    let bal1 = t1
        .balanceOf(pool.vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: token1 balanceOf failed: {e}")))?;

    let venue = IJoltVenue::new(pool.venue_address, provider.clone());
    let max_balance0 = venue
        .maxBalance(pool.token0)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: maxBalance(token0) failed: {e}")))?;
    let max_balance1 = venue
        .maxBalance(pool.token1)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: maxBalance(token1) failed: {e}")))?;

    Ok(Some(JoltSnapshot {
        block: block_num,
        slot0,
        update_timestamp,
        bal0,
        bal1,
        max_balance0,
        max_balance1,
    }))
}

pub async fn init_one<N, P>(
    mut pool: JoltPropPool,
    block: BlockId,
    provider: &P,
) -> Result<JoltPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block
        .as_u64()
        .ok_or_else(|| AMMError::Msg("jolt: init block must be a number".into()))?;
    let t0 = IJoltErc20::new(pool.token0, provider.clone());
    let t1 = IJoltErc20::new(pool.token1, provider.clone());
    // Read decimals before the unlisted early return: a later reconcile can
    // re-list the pair without reloading decimals, and zero decimals would
    // corrupt every human-price calculation.
    pool.decimals0 = t0
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: token0 decimals failed: {e}")))?;
    pool.decimals1 = t1
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("jolt: token1 decimals failed: {e}")))?;
    let Some(snapshot) = fetch_snapshot_at::<N, P>(&pool, block, provider).await? else {
        pool.mark_unlisted();
        pool.quote_slot = None;
        pool.quote_block = None;
        pool.pair_sequence = U256::ZERO;
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
        pool.set_last_synced_block(block_num);
        return Ok(pool);
    };

    pool.apply_snapshot(&snapshot)?;
    pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
    pool.set_last_synced_block(block_num);
    Ok(pool)
}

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
            .map_err(|e| AMMError::Msg(format!("jolt: get_block_number failed: {e}")))?,
    };
    let block = BlockId::from(block_num);
    let pools: Vec<JoltPropPool> = amms
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::JoltPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    if pools.is_empty() {
        return Ok(Vec::new());
    }
    let provider_ref = &provider;
    let results = futures::future::join_all(pools.into_iter().map(|pool| {
        let pool_address = pool.virtual_address;
        async move {
            (
                pool_address,
                init_one::<N, P>(pool, block, provider_ref).await,
            )
        }
    }))
    .await;
    let mut out = Vec::with_capacity(results.len());
    let mut last_error: Option<AMMError> = None;
    for (pool_address, result) in results {
        match result {
            Ok(pool) => out.push(AMM::JoltPropPool(pool)),
            Err(e) => {
                warn!(
                    target: "amms::jolt_prop",
                    pool = %pool_address,
                    error = %e,
                    "jolt: init_one failed; skipping pool in batch"
                );
                last_error = Some(e);
            }
        }
    }
    if out.is_empty() {
        if let Some(e) = last_error {
            return Err(e);
        }
    }
    Ok(out)
}
