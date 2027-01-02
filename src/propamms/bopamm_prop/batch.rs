//! bopAMM init helpers (Ethereum mainnet).
//!
//! Only static asset config / paused state is read here.  The chain lane is
//! normally stale and is never turned into a quotable book: `book` is cleared
//! and the pool waits for the next Titan v2 stateOverride snapshot.

use alloy::{eips::BlockId, network::Network, primitives::U256, providers::Provider};
use tracing::warn;

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use crate::dispatch::amm::AMM;

use super::types::{
    bopamm_lane_base, bopamm_slot_plus, decode_bopamm_book, IBopAmmErc20, IBopAmmPricing,
    IBopAmmVenue, BOPAMM_PRICING_ADDRESS, BOPAMM_REGISTRY_ADDRESS, BOPAMM_USDC_ADDRESS,
};
use super::BopAmmPropPool;

/// Fields fetched by the periodic reconcile path (no paused/decimals/book).
pub struct BopAmmReconcileSnapshot {
    pub tick_size: u32,
    pub lot_size: U256,
    pub asset_min_base: U256,
}

pub async fn fetch_reconcile_snapshot<N, P>(
    pool: &BopAmmPropPool,
    block: BlockId,
    provider: &P,
) -> Result<BopAmmReconcileSnapshot, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let pricing = IBopAmmPricing::new(pool.pricing, provider.clone());
    let cfg = pricing
        .getAssetConfig(pool.asset_id)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: getAssetConfig failed: {e}")))?;
    if cfg.tokenAddress != pool.base_token {
        return Err(AMMError::Msg(format!(
            "bopamm: assetId {} token {} != base {}",
            pool.asset_id, cfg.tokenAddress, pool.base_token
        )));
    }
    Ok(BopAmmReconcileSnapshot {
        tick_size: cfg.tickSize,
        lot_size: U256::from(cfg.lotSize),
        asset_min_base: U256::from(cfg.assetMinBase),
    })
}

pub async fn init_one<N, P>(
    mut pool: BopAmmPropPool,
    block: BlockId,
    provider: &P,
) -> Result<BopAmmPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = block
        .as_u64()
        .ok_or_else(|| AMMError::Msg("bopamm: init block must be a number".into()))?;

    let venue = IBopAmmVenue::new(pool.venue, provider.clone());
    let usdc = venue
        .usdc()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: usdc() failed: {e}")))?;
    if usdc != BOPAMM_USDC_ADDRESS || usdc != pool.usdc {
        return Err(AMMError::Msg(format!(
            "bopamm: unexpected usdc {usdc} (expected {BOPAMM_USDC_ADDRESS})"
        )));
    }
    let pricing_addr = venue
        .pricing()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: pricing() failed: {e}")))?;
    if pricing_addr != BOPAMM_PRICING_ADDRESS || pricing_addr != pool.pricing {
        return Err(AMMError::Msg(format!(
            "bopamm: unexpected pricing address {pricing_addr}"
        )));
    }
    let pricing = IBopAmmPricing::new(pricing_addr, provider.clone());
    let registry = pricing
        .prioRegistry()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: prioRegistry() failed: {e}")))?;
    if registry != BOPAMM_REGISTRY_ADDRESS || registry != pool.registry {
        return Err(AMMError::Msg(format!(
            "bopamm: unexpected registry {registry} (expected {BOPAMM_REGISTRY_ADDRESS})"
        )));
    }
    pool.paused = venue
        .paused()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: paused() failed: {e}")))?;

    if pool.base_token == BOPAMM_USDC_ADDRESS || pool.base_token == pool.usdc {
        return Err(AMMError::Msg(
            "bopamm: direct pool must be base/USDC".into(),
        ));
    }
    let asset_id = pricing
        .assetIdOfStrict(pool.base_token)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: assetIdOfStrict failed: {e}")))?;
    let cfg = pricing
        .getAssetConfig(asset_id)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: getAssetConfig failed: {e}")))?;
    if cfg.tokenAddress != pool.base_token {
        return Err(AMMError::Msg(format!(
            "bopamm: assetId {asset_id} token {} != base {}",
            cfg.tokenAddress, pool.base_token
        )));
    }

    pool.asset_id = asset_id;
    pool.tick_size = cfg.tickSize;
    pool.lot_size = U256::from(cfg.lotSize);
    pool.asset_min_base = U256::from(cfg.assetMinBase);

    let d0 = IBopAmmErc20::new(pool.token0, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: token0 decimals failed: {e}")))?;
    let d1 = IBopAmmErc20::new(pool.token1, provider.clone())
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("bopamm: token1 decimals failed: {e}")))?;
    pool.decimals0 = d0;
    pool.decimals1 = d1;
    let base_decimals = if pool.base_token == pool.token0 {
        d0
    } else {
        d1
    };
    if base_decimals != cfg.decimals {
        return Err(AMMError::Msg(format!(
            "bopamm: decimals mismatch for asset {asset_id}: config {} vs erc20 {base_decimals}",
            cfg.decimals
        )));
    }
    if pool.asset_id != 0 {
        // USDC is 6 decimals in the deployed contract; not needed for math
        // beyond the config decimals, but check rather than silently assume.
        let usdc_decimals = if pool.token0 == pool.usdc { d0 } else { d1 };
        if usdc_decimals != 6 {
            return Err(AMMError::Msg(format!(
                "bopamm: unexpected USDC decimals {usdc_decimals}"
            )));
        }
    }

    // The on-chain lane is normally from an old block.  Never mark it fresh;
    // wait for a Titan v2 next-block stateOverride.  But keep the decoded stale
    // book as the **fallback** for Titan's sparse stateDiff: stateOverride is a
    // delta over latest chain state, so unchanged lane words can be omitted
    // (e.g. word2 stayed non-zero but disappeared from stateDiff).  Without
    // this seed a fresh pool can never decode its first sparse snapshot.
    let lane_base = bopamm_lane_base(pricing_addr, asset_id);
    let mut seed_words: Vec<U256> = Vec::new();
    let mut seed_n = 0u64;
    if let Ok(word0) = provider
        .get_storage_at(BOPAMM_REGISTRY_ADDRESS, U256::from_be_bytes(lane_base.0))
        .block_id(block)
        .await
    {
        seed_n = ((word0 >> 216usize) & U256::from(0xffu64)).to::<u64>();
        if (2..=6).contains(&seed_n) {
            seed_words.push(word0);
            for i in 1..seed_n {
                let slot = bopamm_slot_plus(lane_base, i as u8);
                match provider
                    .get_storage_at(BOPAMM_REGISTRY_ADDRESS, U256::from_be_bytes(slot.0))
                    .block_id(block)
                    .await
                {
                    Ok(word) => seed_words.push(word),
                    Err(_) => {
                        seed_words.clear();
                        break;
                    }
                }
            }
        }
    }
    let seed_book = if seed_words.len() as u64 == seed_n && seed_n >= 2 {
        decode_bopamm_book(&seed_words)
    } else {
        None
    };
    pool.book = seed_book;
    pool.lane_slot = None;
    pool.lane_block = None;
    pool.pair_sequence = U256::ZERO;
    pool.dirty_block = None;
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
            .map_err(|e| AMMError::Msg(format!("bopamm: get_block_number failed: {e}")))?,
    };
    let block = BlockId::from(block_num);
    let mut out = Vec::with_capacity(amms.len());
    let mut last_error: Option<AMMError> = None;
    for amm in amms {
        let AMM::BopAmmPropPool(pool) = amm else {
            continue;
        };
        let pool_address = pool.virtual_address;
        match init_one::<N, P>(pool, block, &provider).await {
            Ok(pool) => out.push(AMM::BopAmmPropPool(pool)),
            Err(e) => {
                warn!(
                    target: "amms::bopamm_prop",
                    pool = %pool_address,
                    error = %e,
                    "bopamm: init_one failed; skipping pool in batch"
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
