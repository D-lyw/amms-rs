//! Kipseli init helpers (Ethereum mainnet).
//!
//! A Kipseli pool needs the wrapper/quote-engine/adjuster addresses, the shared
//! PUR lane, engine tier config for this base token, adjuster parameters,
//! token decimals and both vault balances. Chain state is only used as the
//! initial snapshot; only a fresh Titan snapshot makes the lane quotable.

use alloy::{
    eips::BlockId,
    network::{Network, TransactionBuilder},
    primitives::{Address, Bytes, B256, U256},
    providers::Provider,
};

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
    evm_storage::storage_slots_at_chunked,
    IERC20,
};
use crate::dispatch::amm::AMM;

use super::types::{
    decode_kipseli_lane, decode_kipseli_tier_config, kipseli_lane_slot, kipseli_tier_call,
    IKipseliAdjuster, IKipseliQuoteEngine, IKipseliToken, IKipseliWrapper, KIPSELI_USDC,
};
use super::KipseliPropPool;

fn next_slot(slot: B256) -> B256 {
    let mut out = [0u8; 32];
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    out.copy_from_slice(&v.to_be_bytes::<32>());
    B256::from(out)
}

async fn raw_call<N, P>(
    provider: &P,
    to: Address,
    data: Vec<u8>,
    block: BlockId,
) -> Result<Bytes, AMMError>
where
    N: Network,
    P: Provider<N>,
{
    let tx = N::TransactionRequest::default()
        .with_to(to)
        .with_input(Bytes::from(data));
    provider
        .call(tx)
        .block(block)
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: raw eth_call failed: {e}")))
}

/// Fields fetched by the periodic reconcile path (no wrapper/lane/A-B reads).
pub struct KipseliReconcileSnapshot {
    pub chunk_index: u8,
    pub tier_buy_amounts: [U256; super::types::KIPSELI_TIER_COUNT],
    pub tier_buy_params: [U256; super::types::KIPSELI_TIER_COUNT],
    pub tier_sell_amounts: [U256; super::types::KIPSELI_TIER_COUNT],
    pub tier_sell_params: [U256; super::types::KIPSELI_TIER_COUNT],
    pub target_balance: U256,
    pub cap_balance: U256,
    pub min_slippage_in_bps: i64,
    pub vault_balance0: U256,
    pub vault_balance1: U256,
}

/// Read only the fields owned by periodic reconcile: listed-token index, tier
/// config, adjuster caps/target/min-slippage and the two vault balances.
pub async fn fetch_reconcile_snapshot<N, P>(
    pool: &KipseliPropPool,
    block: BlockId,
    provider: &P,
) -> Result<KipseliReconcileSnapshot, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let base = pool.base_token();
    if base == KIPSELI_USDC || base == Address::ZERO {
        return Err(AMMError::Msg("kipseli: pool must be base/USDC".to_string()));
    }
    let engine = IKipseliQuoteEngine::new(pool.quote_engine, provider.clone());
    let listed = engine
        .getListedTokens()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: getListedTokens failed: {e}")))?;
    let chunk_index = listed.iter().position(|t| *t == base).ok_or_else(|| {
        AMMError::Msg(format!("kipseli: base token {base} not in getListedTokens"))
    })?;
    if chunk_index >= super::types::KIPSELI_CHUNK_COUNT {
        return Err(AMMError::Msg(format!(
            "kipseli: listed token index {chunk_index} exceeds the supported {} slot1 chunks",
            super::types::KIPSELI_CHUNK_COUNT
        )));
    }
    let raw = raw_call::<N, P>(provider, pool.quote_engine, kipseli_tier_call(base), block).await?;
    if raw.len() < 21 * 32 {
        return Err(AMMError::Msg(format!(
            "kipseli: tier config returned {} bytes (need >= 672)",
            raw.len()
        )));
    }
    let words: Vec<U256> = raw.chunks_exact(32).map(U256::from_be_slice).collect();
    let tier = decode_kipseli_tier_config(&words)
        .ok_or_else(|| AMMError::Msg("kipseli: malformed tier config".to_string()))?;
    let adjuster = IKipseliAdjuster::new(pool.adjuster, provider.clone());
    let cap_balance = adjuster
        .caps(base)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: caps failed: {e}")))?;
    let target_balance = adjuster
        .tokenTargetBalance(base)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: tokenTargetBalance failed: {e}")))?;
    let min_slippage = adjuster
        .minSlippageInBps()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: minSlippageInBps failed: {e}")))?;
    let min_slippage_in_bps = i64::try_from(min_slippage)
        .map_err(|e| AMMError::Msg(format!("kipseli: minSlippageInBps out of range: {e}")))?;
    let vault_balance0 = IKipseliToken::new(pool.token0, provider.clone())
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: vault balance0 failed: {e}")))?;
    let vault_balance1 = IKipseliToken::new(pool.token1, provider.clone())
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: vault balance1 failed: {e}")))?;
    Ok(KipseliReconcileSnapshot {
        chunk_index: chunk_index as u8,
        tier_buy_amounts: tier.buy_amounts,
        tier_buy_params: tier.buy_params,
        tier_sell_amounts: tier.sell_amounts,
        tier_sell_params: tier.sell_params,
        target_balance,
        cap_balance,
        min_slippage_in_bps,
        vault_balance0,
        vault_balance1,
    })
}

pub async fn init_one<N, P>(
    pool: &mut KipseliPropPool,
    block: BlockId,
    provider: &P,
) -> Result<(), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    // The public constants are readable from wrapper; validate the quote token
    // and populate the runtime-resolved contracts.
    let wrapper = IKipseliWrapper::new(pool.venue, provider.clone());
    let quote_token = wrapper
        .QUOTE_TOKEN()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: QUOTE_TOKEN failed: {e}")))?;
    if quote_token != KIPSELI_USDC {
        return Err(AMMError::Msg(format!(
            "kipseli: unsupported QUOTE_TOKEN {quote_token}"
        )));
    }
    pool.prop_amm = wrapper
        .propAMM()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: propAMM failed: {e}")))?;
    pool.quote_wrapper = wrapper
        .quoteWrapper()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: quoteWrapper failed: {e}")))?;

    let base = pool.base_token();
    if base == KIPSELI_USDC || base == Address::ZERO {
        return Err(AMMError::Msg("kipseli: pool must be base/USDC".to_string()));
    }

    let engine = IKipseliQuoteEngine::new(pool.quote_engine, provider.clone());
    let listed = engine
        .getListedTokens()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: getListedTokens failed: {e}")))?;
    let chunk_index = listed.iter().position(|t| *t == base).ok_or_else(|| {
        AMMError::Msg(format!("kipseli: base token {base} not in getListedTokens"))
    })?;
    if chunk_index >= super::types::KIPSELI_CHUNK_COUNT {
        return Err(AMMError::Msg(format!(
            "kipseli: listed token index {chunk_index} exceeds the supported {} slot1 chunks; a new base needs an explicit lane-layout extension",
            super::types::KIPSELI_CHUNK_COUNT
        )));
    }
    pool.chunk_index = chunk_index as u8;

    // 21-word per-token tier config from quoteEngine. The selector is known
    // from trace/decompilation but the ABI name is not; use raw ABI calldata.
    let raw = raw_call::<N, P>(provider, pool.quote_engine, kipseli_tier_call(base), block).await?;
    if raw.len() < 21 * 32 {
        return Err(AMMError::Msg(format!(
            "kipseli: tier config returned {} bytes (need >= 672)",
            raw.len()
        )));
    }
    let words: Vec<U256> = raw.chunks_exact(32).map(U256::from_be_slice).collect();
    let tier = decode_kipseli_tier_config(&words)
        .ok_or_else(|| AMMError::Msg("kipseli: malformed tier config".to_string()))?;
    pool.tier_buy_amounts = tier.buy_amounts;
    pool.tier_buy_params = tier.buy_params;
    pool.tier_sell_amounts = tier.sell_amounts;
    pool.tier_sell_params = tier.sell_params;

    let adjuster = IKipseliAdjuster::new(pool.adjuster, provider.clone());
    let curve = adjuster
        .slippageCurve(base)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: slippageCurve failed: {e}")))?;
    pool.slippage_a = curve._0;
    pool.slippage_b = curve._1;
    pool.cap_balance = adjuster
        .caps(base)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: caps failed: {e}")))?;
    pool.target_balance = adjuster
        .tokenTargetBalance(base)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: tokenTargetBalance failed: {e}")))?;
    pool.bad_penalty_in_1m = adjuster
        .badPenaltyIn1M()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: badPenaltyIn1M failed: {e}")))?;
    pool.curve_resolution = adjuster
        .CURVE_RESOLUTION()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: CURVE_RESOLUTION failed: {e}")))?;
    let min_slippage = adjuster
        .minSlippageInBps()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: minSlippageInBps failed: {e}")))?;
    pool.min_slippage_in_bps = i64::try_from(min_slippage)
        .map_err(|e| AMMError::Msg(format!("kipseli: minSlippageInBps out of range: {e}")))?;
    if pool.slippage_b != U256::ZERO {
        return Err(AMMError::Msg(
            "kipseli: non-zero slippageCurve B is not modelled".to_string(),
        ));
    }
    // The adjuster's getter returns A as uint256 while CurveSet carries int256.
    // A negative A is stored as a two's-complement word; treat its sign bit
    // exactly like the event path (fail closed) instead of enabling a quote
    // with a nonsensical huge unsigned A.
    let sign_bit = U256::from(1u8) << 255usize;
    pool.curve_supported = (pool.slippage_a & sign_bit) == U256::ZERO;

    pool.decimals0 = IERC20::new(pool.token0, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: token0 decimals failed: {e}")))?;
    pool.decimals1 = IERC20::new(pool.token1, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: token1 decimals failed: {e}")))?;

    pool.vault_balance0 = IKipseliToken::new(pool.token0, provider.clone())
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: vault balance0 failed: {e}")))?;
    pool.vault_balance1 = IKipseliToken::new(pool.token1, provider.clone())
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("kipseli: vault balance1 failed: {e}")))?;

    // Initial chain lane is only a stale snapshot; quote stays gated until a
    // phase-0 Titan snapshot supplies the target next-block lane.
    let base_slot = kipseli_lane_slot(pool.quote_engine, U256::from(0u8));
    let words = storage_slots_at_chunked::<N, P>(
        provider,
        pool.oracle,
        &[base_slot, next_slot(base_slot)],
        block,
    )
    .await?;
    if words.len() == 2 {
        if let Some(lane) = decode_kipseli_lane(words[0], words[1], chunk_index) {
            pool.price_q25 = U256::from(lane.chunk.q25);
            pool.spread = lane.chunk.spread;
            pool.lane_update_ts = lane.update_timestamp;
        }
    }
    pool.lane_slot = None;
    pool.lane_block = None;
    pool.pair_sequence = U256::ZERO;
    if let Some(block_num) = block.as_u64() {
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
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
            .map_err(|e| AMMError::Msg(format!("kipseli: get_block_number failed: {e}")))?,
    };
    let fixed_block = BlockId::from(block_num);
    let mut out = Vec::with_capacity(amms.len());
    let mut last_error = None;
    for amm in amms {
        let AMM::KipseliPropPool(mut pool) = amm else {
            continue;
        };
        let pool_address = pool.virtual_address;
        match init_one::<N, P>(&mut pool, fixed_block, &provider).await {
            Ok(()) => {
                // The balanceOf reads inside init_one are block-end at block_num;
                // transfers at or before this block must not be replayed.
                pool.vault_ledger
                    .anchor(block_num, pool.vault_balance0, pool.vault_balance1);
                pool.vault_snapshot_block = block_num;
                pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
                pool.set_last_synced_block(block_num);
                out.push(AMM::KipseliPropPool(pool));
            }
            Err(e) => {
                // One bad pool/RPC read must not abort the whole Kipseli batch:
                // maintenance treats a missing returned address as a failed
                // request and retries it next cycle; other pools still refresh.
                tracing::warn!(
                    pool = %pool_address,
                    error = %e,
                    "kipseli: init_one failed; skipping pool in batch"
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
