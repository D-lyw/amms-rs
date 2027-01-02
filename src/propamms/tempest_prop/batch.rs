//! Tempest init helpers.
//!
//! 一个 Tempest pair 初始化需要：`vault()` / `oracle()`、`laneFor`、registry
//! 的 2 个 lane slot、两 token decimals、`paused()`、`openTakerAccess()`、
//! vault 的两个 balance。链上初始 lane 不是 Titan next-block 报价，所以
//! `lane_slot/lane_block` 保持 None，等第一份 Titan snapshot 后才能报价。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, U256},
    providers::Provider,
};
use tracing::warn;

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
    evm_storage::storage_slots_at_chunked,
    IERC20,
};
use crate::dispatch::amm::AMM;

use super::types::{decode_tempest_lane, tempest_lane_slot, ITempestToken, ITempestVenue};
use super::TempestPropPool;

fn next_slot(slot: alloy::primitives::B256) -> alloy::primitives::B256 {
    let mut out = [0u8; 32];
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    out.copy_from_slice(&v.to_be_bytes::<32>());
    alloy::primitives::B256::from(out)
}

pub async fn init_one<N, P>(
    pool: &mut TempestPropPool,
    block: BlockId,
    provider: &P,
) -> Result<(), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let venue = ITempestVenue::new(pool.venue, provider.clone());
    let previous_oracle = pool.oracle;
    let previous_lane_index = pool.lane_index;
    let has_live_lane = pool.lane_slot.is_some() && pool.lane_block.is_some();
    let vault = venue
        .vault()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: vault() failed: {e}")))?;
    let oracle = venue
        .oracle()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: oracle() failed: {e}")))?;
    let lane = venue
        .laneFor(pool.token0, pool.token1)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: laneFor failed: {e}")))?;
    // Maintenance must not wipe a live Titan lane. Only refresh the chain-derived
    // metadata when the lane identity is unchanged; otherwise the old lane is
    // no longer valid and falls back to chain bootstrap (still non-quotable).
    let lane_identity_changed = previous_oracle != oracle || previous_lane_index != lane;
    let preserve_live_lane = has_live_lane && !lane_identity_changed;
    pool.vault = vault;
    pool.oracle = oracle;
    pool.lane_index = lane;
    let base = tempest_lane_slot(pool.venue, lane);
    let words =
        storage_slots_at_chunked::<N, P>(provider, oracle, &[base, next_slot(base)], block).await?;
    if words.len() != 2 {
        return Err(AMMError::Msg(format!(
            "tempest: expected 2 lane words, got {}",
            words.len()
        )));
    }
    // Some getPairs() entries have never been written (zero/partial lane).
    // Keep such a pool in the set; its first Titan snapshot will initialize it.
    if !preserve_live_lane {
        if let Some(lane_state) = decode_tempest_lane(words[0], words[1]) {
            pool.mid_scaled = lane_state.mid_scaled;
            pool.num_bands = lane_state.num_bands;
            pool.bands = lane_state.bands;
            pool.lane_update_ts = lane_state.update_timestamp;
        }
        // Chain state is not a next-block Titan quotation.
        pool.lane_slot = None;
        pool.lane_block = None;
        pool.lane_fill0 = U256::ZERO;
        pool.lane_fill1 = U256::ZERO;
        pool.lane_fill_block = None;
        if lane_identity_changed {
            pool.pair_sequence = U256::ZERO;
        }
    }

    pool.decimals0 = IERC20::new(pool.token0, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: token0 decimals failed: {e}")))?;
    pool.decimals1 = IERC20::new(pool.token1, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: token1 decimals failed: {e}")))?;

    pool.paused = venue
        .paused()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: paused() failed: {e}")))?;
    pool.open_taker_access = venue
        .openTakerAccess()
        .block(block)
        .call()
        .await
        .unwrap_or(false);

    pool.vault_balance0 = ITempestToken::new(pool.token0, provider.clone())
        .balanceOf(vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: vault balance0 failed: {e}")))?;
    pool.vault_balance1 = ITempestToken::new(pool.token1, provider.clone())
        .balanceOf(vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: vault balance1 failed: {e}")))?;
    if let Some(block_num) = block.as_u64() {
        pool.vault_ledger
            .anchor(block_num, pool.vault_balance0, pool.vault_balance1);
        pool.vault_snapshot_block = block_num;
    }
    pool.refresh_virtual_address();
    Ok(())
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
            .map_err(|e| AMMError::Msg(format!("tempest: get_block_number failed: {e}")))?,
    };
    let fixed_block = BlockId::from(block_num);
    let mut out = Vec::with_capacity(amms.len());
    let mut last_error: Option<AMMError> = None;
    for amm in amms {
        let AMM::TempestPropPool(mut pool) = amm else {
            continue;
        };
        let pool_address = pool.virtual_address;
        match init_one::<N, P>(&mut pool, fixed_block, &provider).await {
            Ok(()) => {
                pool.vault_snapshot_block = pool.vault_snapshot_block.max(block_num);
                pool.set_last_synced_block(block_num);
                out.push(AMM::TempestPropPool(pool));
            }
            Err(e) => {
                warn!(
                    target: "amms::tempest_prop",
                    pool = %pool_address,
                    error = %e,
                    "tempest: init_one failed; skipping pool in batch"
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

/// Probe helper for tests.
pub async fn fetch_vault_balance<N, P>(
    token: Address,
    vault: Address,
    block: BlockId,
    provider: &P,
) -> Result<U256, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    ITempestToken::new(token, provider.clone())
        .balanceOf(vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("tempest: balanceOf failed: {e}")))
}
