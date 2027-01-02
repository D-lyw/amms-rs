//! TaurusFi 批量初始化。
//!
//! 每个池读取（全部锚定到同一个显式 block）：
//! - venue.amm()/registry()/vault()
//! - PricingEngine.getPool(tokenA, tokenB) → base/quote/priceScale（方向规范化）
//! - 两个 token 的 decimals 与 vault 的 balanceOf
//! - getLiquidity(16 words；两组各 8 个) → 5 档权重
//! - getParams(19 words；原样缓存)
//! - Registry 的 lane word（链上值只作为初始快照；`quote_slot=None` 等 Titan）
//!
//! 说明：初始化拿到的 lane 通常是当前块（不是 next-block），因此设置
//! `quote_slot=None / quote_block=None`，必须等下一份 Titan 快照才能报价。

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
};
use crate::dispatch::amm::AMM;

use super::types::{
    decode_taurusfi_lane, taurusfi_lane_slot, ITaurusFiPricingEngine, ITaurusFiToken,
    ITaurusFiVenue, TAURUSFI_LEVELS,
};
use super::TaurusFiPropPool;

fn read_weights(words: &[U256; 16], offset: usize) -> Option<[u64; TAURUSFI_LEVELS]> {
    let mut out = [0u64; TAURUSFI_LEVELS];
    for (i, slot) in out.iter_mut().enumerate() {
        let index = offset.checked_add(i)?;
        *slot = u64::try_from(*words.get(index)?).ok()?;
    }
    Some(out)
}

fn sum_weights(w: &[u64; TAURUSFI_LEVELS]) -> u64 {
    w.iter().fold(0u64, |a, b| a.saturating_add(*b))
}

/// Fields fetched by the periodic reconcile path (no venue/lane/decimals reads).
pub struct TaurusFiReconcileSnapshot {
    pub token_base: Address,
    pub token_quote: Address,
    pub price_scale: U256,
    pub sell_weights: [u64; TAURUSFI_LEVELS],
    pub buy_weights: [u64; TAURUSFI_LEVELS],
    pub sell_weight_sum: u64,
    pub buy_weight_sum: u64,
    pub params: [U256; 19],
    pub default_step: u32,
    pub vault_balance_base: U256,
    pub vault_balance_quote: U256,
}

/// Read only reconcile-owned configuration and vault balances. Token
/// orientation is returned so the merge can fail closed on an identity change.
pub async fn fetch_reconcile_snapshot<N, P>(
    pool: &TaurusFiPropPool,
    block: BlockId,
    provider: &P,
) -> Result<TaurusFiReconcileSnapshot, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let oracle = ITaurusFiPricingEngine::new(pool.oracle, provider.clone());
    let p = oracle
        .getPool(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getPool failed: {e}")))?;
    let liquidity: [U256; 16] = oracle
        .getLiquidity(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getLiquidity failed: {e}")))?;
    let sell_weights = read_weights(&liquidity, 0)
        .ok_or_else(|| AMMError::Msg("taurusfi: sell weights out of u64".to_string()))?;
    let buy_weights = read_weights(&liquidity, 8)
        .ok_or_else(|| AMMError::Msg("taurusfi: buy weights out of u64".to_string()))?;
    let sum_sell = sum_weights(&sell_weights);
    let sum_buy = sum_weights(&buy_weights);
    let params = oracle
        .getParams(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getParams failed: {e}")))?;
    let cached_sell = u64::try_from(params[6]).unwrap_or(u64::MAX);
    let cached_buy = u64::try_from(params[7]).unwrap_or(u64::MAX);
    let default_step = {
        let max = U256::from(u32::MAX);
        let v = if params[0] > max { max } else { params[0] };
        v.to::<u32>()
    };
    let token_base = ITaurusFiToken::new(pool.token_base, provider.clone());
    let token_quote = ITaurusFiToken::new(pool.token_quote, provider.clone());
    let vault_balance_base = token_base
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: vault base balance failed: {e}")))?;
    let vault_balance_quote = token_quote
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: vault quote balance failed: {e}")))?;
    Ok(TaurusFiReconcileSnapshot {
        token_base: p.base,
        token_quote: p.quote,
        price_scale: p.priceScale,
        sell_weights,
        buy_weights,
        sell_weight_sum: if cached_sell == 0 {
            sum_sell
        } else {
            cached_sell
        },
        buy_weight_sum: if cached_buy == 0 { sum_buy } else { cached_buy },
        params,
        default_step,
        vault_balance_base,
        vault_balance_quote,
    })
}

/// 初始化单个 TaurusFi pool。`block` 应为显式块（不要用 latest）。
pub async fn init_one<N, P>(
    pool: &mut TaurusFiPropPool,
    block: BlockId,
    provider: &P,
) -> Result<(), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let venue = ITaurusFiVenue::new(pool.venue, provider.clone());
    let oracle_addr = venue
        .amm()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: venue.amm() failed: {e}")))?;
    pool.oracle = oracle_addr;
    pool.registry = venue
        .registry()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: venue.registry() failed: {e}")))?;
    pool.vault = venue
        .vault()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: venue.vault() failed: {e}")))?;

    let oracle = ITaurusFiPricingEngine::new(pool.oracle, provider.clone());
    // getPool 会把 token 顺序规范化成 base/quote（我们两个顺序都试过，返回同向）。
    let p = oracle
        .getPool(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getPool failed: {e}")))?;
    pool.token_base = p.base;
    pool.token_quote = p.quote;
    pool.price_scale = p.priceScale;
    pool.refresh_virtual_address();

    let token_base = ITaurusFiToken::new(pool.token_base, provider.clone());
    let token_quote = ITaurusFiToken::new(pool.token_quote, provider.clone());
    pool.decimals_base = token_base
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: base decimals failed: {e}")))?;
    pool.decimals_quote = token_quote
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: quote decimals failed: {e}")))?;

    pool.vault_balance_base = token_base
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: vault base balance failed: {e}")))?;
    pool.vault_balance_quote = token_quote
        .balanceOf(pool.vault)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: vault quote balance failed: {e}")))?;

    let liquidity: [U256; 16] = oracle
        .getLiquidity(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getLiquidity failed: {e}")))?;
    // 16 words = 两组各 8：v3 反事实确认第 0 组是 sell base，第 1 组是 buy base。
    pool.sell_weights = read_weights(&liquidity, 0)
        .ok_or_else(|| AMMError::Msg("taurusfi: sell weights out of u64".to_string()))?;
    pool.buy_weights = read_weights(&liquidity, 8)
        .ok_or_else(|| AMMError::Msg("taurusfi: buy weights out of u64".to_string()))?;
    let sum_sell_from_weights = sum_weights(&pool.sell_weights);
    let sum_buy_from_weights = sum_weights(&pool.buy_weights);

    let params = oracle
        .getParams(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getParams failed: {e}")))?;
    // 链上使用缓存 sum（params[6]/[7]），不是每次重算 weights 和；只有字段缺失
    // (0) 才回落到 sum_weights。两者不一致时 warn，保留链上使用的缓存值。
    let cached_sell = u64::try_from(params[6]).unwrap_or(u64::MAX);
    let cached_buy = u64::try_from(params[7]).unwrap_or(u64::MAX);
    pool.sell_weight_sum = if cached_sell == 0 {
        sum_sell_from_weights
    } else {
        cached_sell
    };
    pool.buy_weight_sum = if cached_buy == 0 {
        sum_buy_from_weights
    } else {
        cached_buy
    };
    if pool.sell_weight_sum != sum_sell_from_weights || pool.buy_weight_sum != sum_buy_from_weights
    {
        tracing::warn!(
            sell_sum = %pool.sell_weight_sum,
            sell_weights_sum = sum_sell_from_weights,
            buy_sum = %pool.buy_weight_sum,
            buy_weights_sum = sum_buy_from_weights,
            "taurusfi: cached weight sum differs from Σweights; using cached chain sum"
        );
    }
    pool.default_step = {
        let max = U256::from(u32::MAX);
        let v = if params[0] > max { max } else { params[0] };
        v.to::<u32>()
    };
    pool.params = params;

    let slot = taurusfi_lane_slot(pool.venue, pool.token_base, pool.token_quote);
    let word = provider
        .get_storage_at(pool.registry, U256::from_be_slice(slot.as_slice()))
        .block_id(block)
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: lane storage read failed: {e}")))?;
    let Some(lane) = decode_taurusfi_lane(word) else {
        return Err(AMMError::Msg(
            "taurusfi: malformed on-chain lane word".to_string(),
        ));
    };
    // 链上的 word 不是 next-block 的；故意清空 quote_slot/block 等 Titan。
    pool.apply_lane_state(&lane, None, None);
    pool.consumed = [U256::ZERO; 2];
    pool.consumed_block = 0;
    if let Some(block_num) = block.as_u64() {
        pool.vault_ledger
            .anchor(block_num, pool.vault_balance_base, pool.vault_balance_quote);
        pool.vault_snapshot_block = block_num;
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
    }

    Ok(())
}

/// 批量初始化 TaurusFi 池子（只返回 TaurusFi 的池）。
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
            .map_err(|e| AMMError::Msg(format!("taurusfi: get_block_number failed: {e}")))?,
    };
    let fixed_block = BlockId::from(block_num);

    let mut pools: Vec<TaurusFiPropPool> = amms
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::TaurusFiPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    if pools.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(pools.len());
    let mut last_error: Option<AMMError> = None;
    for mut pool in pools {
        let pool_address = pool.virtual_address;
        match init_one::<N, P>(&mut pool, fixed_block, &provider).await {
            Ok(()) => {
                pool.set_last_synced_block(block_num);
                out.push(AMM::TaurusFiPropPool(pool));
            }
            Err(e) => {
                warn!(
                    target: "amms::taurusfi_prop",
                    pool = %pool_address,
                    error = %e,
                    "taurusfi: init_one failed; skipping pool in batch"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_weight_fails_closed() {
        let mut words = [U256::ZERO; 16];
        words[0] = U256::from(u64::MAX) + U256::from(1u8);
        assert!(read_weights(&words, 0).is_none());
        words[0] = U256::from(7u64);
        assert_eq!(read_weights(&words, 0).unwrap()[0], 7);
        assert!(read_weights(&words, 12).is_none());
    }
}
