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

use alloy::{eips::BlockId, network::Network, primitives::U256, providers::Provider};

use crate::amms::{
    amm::{AutomatedMarketMaker, AMM},
    error::AMMError,
};

use super::types::{
    decode_taurusfi_lane, taurusfi_lane_slot, ITaurusFiPricingEngine, ITaurusFiToken,
    ITaurusFiVenue, TAURUSFI_LEVELS,
};
use super::TaurusFiPropPool;

fn read_weights(words: &[U256; 16], offset: usize) -> [u64; TAURUSFI_LEVELS] {
    std::array::from_fn(|i| words[offset + i].to::<u64>())
}

fn sum_weights(w: &[u64; TAURUSFI_LEVELS]) -> u64 {
    w.iter().fold(0u64, |a, b| a.saturating_add(*b))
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
    // 16 words = 两组各 8：假设第 0 组是 base→quote（sell base），第 1 组是
    // buy base。当前 live 两组完全相同，无法用非对称样本验证顺序。
    pool.sell_weights = read_weights(&liquidity, 0);
    pool.buy_weights = read_weights(&liquidity, 8);
    pool.sell_weight_sum = sum_weights(&pool.sell_weights);
    pool.buy_weight_sum = sum_weights(&pool.buy_weights);

    let params = oracle
        .getParams(pool.token_base, pool.token_quote)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("taurusfi: getParams failed: {e}")))?;
    pool.default_step = params[0].to::<u32>();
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

    for pool in &mut pools {
        init_one::<N, P>(pool, fixed_block, &provider).await?;
        pool.set_last_synced_block(block_num);
    }
    Ok(pools.into_iter().map(AMM::TaurusFiPropPool).collect())
}
