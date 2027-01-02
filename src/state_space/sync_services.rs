use alloy::consensus::BlockHeader;
use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::amms::aerodrome_slipstream::pool::FEE_MODULE_GLOBALS;
use crate::amms::aerodrome_slipstream::pool::{
    DynamicFeeConfig, FeeModuleGlobals, GetAerodromeSlipstreamFeeConfigBatchRequest,
};
use crate::core::amm::AutomatedMarketMaker;
use crate::dispatch::amm::AMM;
use crate::amms::balancer_v2::BalancerV2Pool;
use crate::amms::balancer_v3::BalancerV3Pool;
use crate::propamms::binaryfi_prop::{BinaryFiPropPool, Snapshot};
use crate::amms::curve_ng::{CurveNGFactory, ICurveNGStableSwap};
use crate::propamms::elfomo_prop::types::OrderbookSnapshot;
use crate::propamms::elfomo_prop::ElfomoFiPropPool;
use crate::core::error::AMMError;
use crate::amms::fluid_dex::{
    DexReservesResolver, FluidDexPeriodicSnapshot, FluidDexPool, FluidDexT1, FluidLiquidity,
    ICenterPrice, IFluidLiquidityResolver, PoolWithReserves, FLUID_DEX_RESOLVER,
    FLUID_LIQUIDITY_RESOLVER,
};
use crate::propamms::metric_prop::provider::{
    fetch_anchored_source, fetch_source_paused, MetricPriceProvider, MetricPriceProviderModel,
    MetricSourceModel,
};
use crate::propamms::metric_prop::reconcile::{
    fetch_mutable_price_provider, fetch_oracle_readings, fetch_price_guards, merge_oracle_readings,
    merge_price_guards, merge_provider_config, merge_source_paused, MetricFeedKey,
};
use crate::amms::pendle::PendlePool;
use crate::amms::rocketpool::RocketPoolConverter;
use crate::amms::uniswap_v3::GetUniswapV3PoolStaticMetaBatchRequest;
use crate::state_space::StateSpace;

const STARTUP_JITTER_PCT: u128 = 15;

fn startup_delay_with_jitter(interval: Duration, task_key: &str) -> Duration {
    if interval.is_zero() {
        return Duration::ZERO;
    }

    let base_ms = interval.as_millis();
    if base_ms == 0 {
        return interval;
    }

    // Stable per-task deterministic offset to spread wake-up edges.
    let mut hash = 14695981039346656037u64; // FNV-1a 64-bit offset basis
    for b in task_key.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }

    let jitter_budget_ms = base_ms
        .saturating_mul(STARTUP_JITTER_PCT)
        .checked_div(100)
        .unwrap_or(0);
    if jitter_budget_ms == 0 {
        return interval;
    }

    let jitter_ms = (hash as u128) % (jitter_budget_ms + 1);
    let total_ms = base_ms.saturating_add(jitter_ms).min(u64::MAX as u128) as u64;
    Duration::from_millis(total_ms)
}

/// Periodically updates rates for Balancer V2 pools that have rate providers.
/// This is necessary because rate changes are not emitted as events.
pub async fn start_balancer_v2_rate_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "balancer_v2_rate");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 1. Collect pools that need update
        // We clone them to release the read lock quickly and to perform async RPC calls without holding the lock
        let mut target_pools: Vec<BalancerV2Pool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| {
                    if let AMM::BalancerV2Pool(pool) = amm.as_ref() {
                        // Check if pool has any token with rate provider
                        if pool.tokens.values().any(|t| t.rate_provider.is_some()) {
                            return Some(pool.clone());
                        }
                    }
                    None
                })
                .collect()
        };

        if target_pools.is_empty() {
            continue;
        }

        info!(
            "Updating rates for {} Balancer V2 pools",
            target_pools.len()
        );

        // 2. Batch update rates (this does RPC calls)
        if let Err(e) =
            BalancerV2Pool::batch_update_rates::<N, P>(&mut target_pools, provider.clone()).await
        {
            error!("Failed to update Balancer V2 rates: {:?}", e);
            continue;
        }

        // 3. Update state
        {
            let mut write_guard = state.write().await;
            for pool in target_pools {
                // Update only if it still exists
                if let Some(existing_amm) = write_guard.get_mut_cow(&pool.address) {
                    if let AMM::BalancerV2Pool(existing_pool) = existing_amm {
                        for (token_addr, token_state) in pool.tokens {
                            if let Some(existing_token_state) =
                                existing_pool.tokens.get_mut(&token_addr)
                            {
                                if let Some(new_rate) = token_state.rate {
                                    existing_token_state.rate = Some(new_rate);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Periodically updates rates for Balancer V3 pools that have rate providers.
pub async fn start_balancer_v3_rate_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "balancer_v3_rate");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 1. Collect pools that need update
        let mut target_pools: Vec<BalancerV3Pool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| {
                    if let AMM::BalancerV3Pool(pool) = amm.as_ref() {
                        // Check if pool has any token with rate provider
                        if pool.tokens.values().any(|t| t.rate_provider.is_some()) {
                            return Some(pool.clone());
                        }
                    }
                    None
                })
                .collect()
        };

        if target_pools.is_empty() {
            continue;
        }

        info!(
            "Updating rates for {} Balancer V3 pools",
            target_pools.len()
        );

        // 2. Batch update rates (this does RPC calls)
        if let Err(e) =
            BalancerV3Pool::batch_update_rates::<N, P>(&mut target_pools, provider.clone()).await
        {
            error!("Failed to update Balancer V3 rates: {:?}", e);
            continue;
        }

        // 3. Update state
        {
            let mut write_guard = state.write().await;
            for pool in target_pools {
                // Update only if it still exists
                if let Some(existing_amm) = write_guard.get_mut_cow(&pool.address) {
                    if let AMM::BalancerV3Pool(existing_pool) = existing_amm {
                        for (token_addr, token_state) in pool.tokens {
                            if let Some(existing_token_state) =
                                existing_pool.tokens.get_mut(&token_addr)
                            {
                                existing_token_state.rate = token_state.rate;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Periodically updates swap fees for all Balancer V3 pools.
/// This is necessary because:
/// 1. swap_fee might fail to fetch during initial pool discovery
/// 2. swap_fee can be updated by governance without emitting events
/// 3. Some pools use dynamic fees that change over time
pub async fn start_balancer_v3_fee_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "balancer_v3_fee");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 1. Collect ALL Balancer V3 pools (not just those with rate providers)
        let mut target_pools: Vec<BalancerV3Pool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| {
                    if let AMM::BalancerV3Pool(pool) = amm.as_ref() {
                        Some(pool.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };

        if target_pools.is_empty() {
            continue;
        }

        info!(
            "Syncing swap_fee for {} Balancer V3 pools",
            target_pools.len()
        );

        // 2. Batch update swap fees
        if let Err(e) =
            BalancerV3Pool::batch_update_swap_fees::<N, P>(&mut target_pools, provider.clone())
                .await
        {
            error!("Failed to update Balancer V3 swap fees: {:?}", e);
            continue;
        }

        // 3. Update state
        {
            let mut write_guard = state.write().await;
            let mut updated_count = 0;
            for pool in target_pools {
                if let Some(existing_amm) = write_guard.get_mut_cow(&pool.address) {
                    if let AMM::BalancerV3Pool(existing_pool) = existing_amm {
                        // Only update if swap_fee actually changed or was zero
                        if existing_pool.swap_fee.is_zero()
                            || existing_pool.swap_fee != pool.swap_fee
                        {
                            if !pool.swap_fee.is_zero() {
                                existing_pool.swap_fee = pool.swap_fee;
                                updated_count += 1;
                            }
                        }
                    }
                }
            }
            if updated_count > 0 {
                info!(
                    "Applied swap_fee updates to {} Balancer V3 pools in state",
                    updated_count
                );
            }
        }
    }
}

/// Periodically refreshes Slipstream pool `fee` from chain.
///
/// We do not rely on `CustomFeeSet` events alone because dynamic fee updates can
/// drift without this event being observed in our pipeline.
/// Push the latest chain-head timestamp into every MetaDEX03 Slipstream V3 pool.
///
/// The dynamic first-swap fee depends on `block.timestamp`; event-driven sync
/// cannot refresh a quiet pool. This task only stores an atomic timestamp per
/// pool (no TWAP computation, no copy-on-write). Each pool's `simulate_swap`
/// computes its fee on demand from this timestamp and local observations.
pub async fn start_metadex_slipstream_v3_head_timestamp_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    const HEAD_RECONNECT_DELAY: Duration = Duration::from_secs(5);

    loop {
        match provider.subscribe_blocks().await {
            Ok(subscription) => {
                let mut stream = subscription.into_stream();
                while let Some(header) = stream.next().await {
                    let Ok(timestamp) = u32::try_from(header.timestamp()) else {
                        continue;
                    };
                    let guard = state.read().await;
                    for amm in guard.state.values() {
                        if let AMM::MetadexSlipstreamV3Pool(pool) = amm.as_ref() {
                            pool.observe_head_timestamp(timestamp);
                        }
                    }
                }
                warn!(
                    target: "state_space::sync",
                    "MetaDEX03 Slipstream head timestamp stream ended; reconnecting"
                );
            }
            Err(e) => {
                warn!(
                    target: "state_space::sync",
                    error = %e,
                    "MetaDEX03 Slipstream head timestamp subscription failed; retrying"
                );
            }
        }
        sleep(HEAD_RECONNECT_DELAY).await;
    }
}

pub async fn start_slipstream_fee_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    const BATCH_SIZE: usize = 150;

    let mut next_sleep = startup_delay_with_jitter(interval, "slipstream_fee");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        let target_addresses: Vec<Address> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::AerodromeSlipstreamPool(pool) => Some(pool.address),
                    _ => None,
                })
                .collect()
        };

        if target_addresses.is_empty() {
            continue;
        }

        let mut fee_map: HashMap<Address, u32> = HashMap::new();
        for chunk in target_addresses.chunks(BATCH_SIZE) {
            let chunk_addrs = chunk.to_vec();
            let return_data = match GetUniswapV3PoolStaticMetaBatchRequest::deploy_builder(
                provider.clone(),
                chunk_addrs.clone(),
            )
            .call_raw()
            .await
            {
                Ok(data) => data,
                Err(e) => {
                    error!("Slipstream fee sync batch RPC failed: {:?}", e);
                    continue;
                }
            };

            let static_data =
                match <Vec<(Address, Address, i32, u32)> as SolValue>::abi_decode(&return_data) {
                    Ok(data) => data,
                    Err(e) => {
                        error!(
                            "Slipstream fee sync decode failed: {:?}, return_data_len={}",
                            e,
                            return_data.len()
                        );
                        continue;
                    }
                };

            for ((_, _, _, fee), addr) in static_data.into_iter().zip(chunk_addrs.into_iter()) {
                fee_map.insert(addr, fee);
            }
        }

        if fee_map.is_empty() {
            continue;
        }

        let mut updated_count = 0usize;
        {
            let mut write_guard = state.write().await;
            for (address, new_fee) in fee_map {
                if let Some(existing_amm) = write_guard.get_mut_cow(&address) {
                    if let AMM::AerodromeSlipstreamPool(pool) = existing_amm {
                        if pool.fee != new_fee {
                            pool.fee = new_fee;
                            updated_count += 1;
                        }
                    }
                }
            }
        }

        if updated_count > 0 {
            info!(
                "Applied fee updates to {} Slipstream pools in state",
                updated_count
            );
        }
    }
}

// ── FeeModule reader interface ──
sol! {
    #[sol(rpc)]
    contract IDynamicFeeModuleReader {
        function dynamicFeeConfig(address pool) external view returns (uint24 baseFee, uint24 feeCap, uint64 scalingFactor, bool initialFeeEnabled, uint24 initialFee);
        function defaultScalingFactor() external view returns (uint256);
        function defaultFeeCap() external view returns (uint256);
        function secondsAgo() external view returns (uint32);
    }
}

/// Periodically refreshes DynamicFeeConfig and global FeeModule parameters
/// for all Slipstream pools.
///
/// These parameters (scalingFactor, feeCap, initialFee, etc.) are changed by
/// governance operations which emit events we don't fully subscribe to.
/// This low-frequency task acts as a safety net to keep fee config in sync.
///
/// Note: `pool.fee` and `observations` are maintained in real-time via event-driven
/// sync and do NOT require periodic refresh.
pub async fn start_slipstream_fee_config_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
    fee_module_addresses: Vec<Address>,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    const BATCH_SIZE: usize = 40;

    let mut next_sleep = startup_delay_with_jitter(interval, "slipstream_fee_config");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 1. Collect all Slipstream pool addresses
        let pool_list: Vec<Address> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::AerodromeSlipstreamPool(pool) => Some(pool.address),
                    _ => None,
                })
                .collect()
        };

        if pool_list.is_empty() {
            continue;
        }

        // 2. Refresh global FeeModule parameters (from first available FeeModule)
        if let Some(&fm_addr) = fee_module_addresses.first() {
            let fee_module = IDynamicFeeModuleReader::new(fm_addr, provider.clone());
            let globals = FeeModuleGlobals {
                default_scaling_factor: match fee_module.defaultScalingFactor().call().await {
                    Ok(v) => v.to::<u64>(),
                    Err(_) => 0,
                },
                default_fee_cap: match fee_module.defaultFeeCap().call().await {
                    Ok(v) => v.to::<u32>(),
                    Err(_) => 50_000,
                },
                seconds_ago: match fee_module.secondsAgo().call().await {
                    Ok(v) => v,
                    Err(_) => 600,
                },
            };
            if let Ok(mut g) = FEE_MODULE_GLOBALS.lock() {
                *g = globals;
            }
        }

        // 3. Batch-process pools: refresh dynamicFeeConfig via batch contract
        for chunk in pool_list.chunks(BATCH_SIZE) {
            let batch_result = GetAerodromeSlipstreamFeeConfigBatchRequest::deploy_builder(
                provider.clone(),
                chunk.to_vec(),
            )
            .call_raw()
            .await;

            match batch_result {
                Ok(data) => {
                    use alloy::sol_types::SolType;
                    type FeeConfigDataArray = sol!((address, address, bool, bool, bool, bool, bool, int24, uint24, uint24, uint24, uint64, bool, uint24)[]);
                    if let Ok(decoded) = FeeConfigDataArray::abi_decode(&data) {
                        let mut write_guard = state.write().await;
                        for (i, fcd) in decoded.iter().enumerate() {
                            if i >= chunk.len() {
                                break;
                            }
                            let pool_addr = chunk[i];
                            if let Some(amm) = write_guard.get_mut_cow(&pool_addr) {
                                if let AMM::AerodromeSlipstreamPool(pool) = amm {
                                    // Periodic task is best-effort:
                                    // update only fields explicitly marked successful by batch contract.
                                    // fcd layout:
                                    // (factory, feeModule, factoryOk, tickSpacingOk, tickSpacingFeeOk, feeModuleOk, dynamicFeeConfigOk, tickSpacing, tickSpacingFee, baseFee, feeCap, scalingFactor, initialFeeEnabled, initialFee)
                                    if !fcd.2
                                        || !fcd.3
                                        || fcd.0 == Address::ZERO
                                        || fcd.7.as_i32() == 0
                                    {
                                        tracing::warn!(
                                            target: "state_space::slipstream_fee_config_sync",
                                            pool = ?pool_addr,
                                            factory = ?fcd.0,
                                            tick_spacing = fcd.7.as_i32(),
                                            "partial fee-context fetch detected; skipping this pool update and preserving cached values"
                                        );
                                        continue;
                                    }

                                    pool.tick_spacing = fcd.7.as_i32();
                                    if fcd.4 && fcd.8.to::<u32>() != 0 {
                                        pool.factory_tick_spacing_fee = fcd.8.to::<u32>();
                                    } else {
                                        tracing::warn!(
                                            target: "state_space::slipstream_fee_config_sync",
                                            pool = ?pool_addr,
                                            tick_spacing = pool.tick_spacing,
                                            "tickSpacingToFee missing in this sync round; preserving previous cached mapping"
                                        );
                                    }
                                    if fcd.5 && fcd.6 && fcd.1 != Address::ZERO {
                                        // feeModule != Address::ZERO
                                        pool.dynamic_fee_config = DynamicFeeConfig {
                                            base_fee: fcd.9.to::<u32>(),
                                            fee_cap: fcd.10.to::<u32>(),
                                            scaling_factor: fcd.11,
                                            initial_fee_enabled: fcd.12,
                                            initial_fee: fcd.13.to::<u32>(),
                                        };
                                    }
                                }
                            }
                        }
                    } else {
                        error!("Slipstream fee config sync: batch decode failed");
                    }
                }
                Err(e) => {
                    error!("Slipstream fee config sync: batch call failed: {:?}", e);
                }
            }
        }

        info!(
            "Slipstream fee config sync: refreshed {} pools",
            pool_list.len()
        );
    }
}

/// Periodically updates non-event runtime data for Curve pools (NG and Legacy).
///
/// This task handles two main categories of updates:
/// 1. StableSwap runtime data:
///    - Curve NG StableSwap pools: balances/amp/fee/admin_fee/stored_rates/offpeg multiplier.
///    - Curve Legacy StableSwap pools: stored_rates for lending/rebasing variants.
/// 2. `price_scale` and related runtime data for CryptoSwap pools:
///    - Curve NG and Legacy CryptoSwap pools (TwoCrypto, TriCrypto).
///
/// This is necessary because these values change dynamically (e.g., via interest accumulation or internal oracle updates)
/// without emitting standard Swap events.
pub async fn start_curve_rate_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "curve_rate");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // =========================================================================
        // Task A: Sync StableSwap runtime data
        // =========================================================================

        // A.1 Collect target pools (StableSwap only)
        // We target both NG and Legacy pools because both can drift outside events.
        let (mut ng_stable_pools, legacy_stable_targets): (Vec<_>, Vec<_>) = {
            let read_guard = state.read().await;
            let mut ng = Vec::new();
            let mut legacy = Vec::new();

            for amm in read_guard.state.values() {
                match amm.as_ref() {
                    AMM::CurveNGPool(pool) if pool.pool_type.is_stable() && pool.n_coins > 0 => {
                        ng.push(pool.clone());
                    }
                    AMM::CurveLegacyPool(pool)
                        if pool.pool_type
                            == crate::amms::curve_legacy::CurveLegacyPoolType::StableSwap
                            && pool.n_coins > 0 =>
                    {
                        legacy.push(pool.address);
                    }
                    _ => {}
                }
            }

            (ng, legacy)
        };

        let stable_target_count = ng_stable_pools.len() + legacy_stable_targets.len();
        if stable_target_count > 0 {
            info!(
                "Syncing StableSwap runtime data for {} Curve pools (NG & Legacy)",
                stable_target_count
            );

            let mut updated_count = 0;

            if !ng_stable_pools.is_empty() {
                match provider.get_block_number().await {
                    Ok(fetch_block) => {
                        let block_id = BlockId::from(fetch_block);
                        if let Err(e) = CurveNGFactory::refresh_runtime_data_batch::<N, _>(
                            &mut ng_stable_pools,
                            block_id,
                            provider.clone(),
                        )
                        .await
                        {
                            error!(
                                "Curve NG stable runtime refresh(batch-contract) failed: block={}, err={:?}",
                                fetch_block, e
                            );
                        } else {
                            let mut write_guard = state.write().await;
                            for mut pool in ng_stable_pools.drain(..) {
                                if let Some(existing) = write_guard.get(&pool.address) {
                                    if existing.last_synced_block() > fetch_block {
                                        continue;
                                    }
                                }
                                pool.set_last_synced_block(fetch_block);
                                write_guard.insert_amm(AMM::CurveNGPool(pool));
                                updated_count += 1;
                            }
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to fetch block number for Curve NG stable refresh: {:?}",
                            e
                        );
                    }
                }
            }

            for addr in legacy_stable_targets {
                let stable_pool = ICurveNGStableSwap::new(addr, provider.clone());
                let rates_res = stable_pool.stored_rates().call().await.ok();
                let mut write_guard = state.write().await;
                if let Some(AMM::CurveLegacyPool(pool)) = write_guard.get_mut_cow(&addr) {
                    if let Some(rates) = rates_res {
                        if rates.len() == pool.n_coins as usize {
                            pool.rates = rates;
                            updated_count += 1;
                        }
                    }
                }
            }

            if updated_count > 0 {
                state.write().await.rebuild_curve_legacy_meta_views();
            }

            if updated_count > 0 {
                info!(
                    "Updated StableSwap runtime data for {} Curve pools",
                    updated_count
                );
            }
        }

        // =========================================================================
        // Task B: Sync `price_scale` for CryptoSwap Pools
        // =========================================================================

        // B.1 Collect target pools (CryptoSwap only)
        let crypto_targets: Vec<Address> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::CurveNGPool(pool) => {
                        if pool.pool_type.is_crypto() && pool.n_coins > 0 {
                            Some(pool.address)
                        } else {
                            None
                        }
                    }
                    AMM::CurveLegacyPool(pool) => {
                        if pool.pool_type
                            == crate::amms::curve_legacy::CurveLegacyPoolType::CryptoSwap
                            && pool.n_coins > 0
                        {
                            Some(pool.address)
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .collect()
        };

        if !crypto_targets.is_empty() {
            let mut ps_updated_count = 0;

            // B.2 Fetch and Update
            // Reuse per-pool update(multicall) to preserve variant-specific logic paths.
            for addr in crypto_targets {
                let Some(mut updated_amm) = ({
                    let read_guard = state.read().await;
                    read_guard.get(&addr).cloned()
                }) else {
                    continue;
                };

                if let Err(e) = updated_amm.update::<N, _>(provider.clone()).await {
                    error!(
                        "Curve crypto update(multicall) failed: addr={:?}, err={:?}",
                        addr, e
                    );
                    continue;
                }

                let mut write_guard = state.write().await;
                match (write_guard.get_mut_cow(&addr), updated_amm) {
                    (Some(AMM::CurveNGPool(pool)), AMM::CurveNGPool(mut updated))
                        if pool.pool_type.is_crypto() =>
                    {
                        if let Some(new_price_scale) = updated.price_scale.take() {
                            pool.price_scale = Some(new_price_scale);
                            ps_updated_count += 1;
                        }
                        if let Some(d) = updated.d {
                            pool.d = Some(d);
                        }
                        if updated.balances.len() == pool.n_coins as usize {
                            pool.balances = updated.balances;
                        }
                        // TwoCrypto-specific runtime params refreshed in update(multicall).
                        pool.twocrypto_future_a_gamma_time = updated.twocrypto_future_a_gamma_time;
                        pool.twocrypto_last_timestamp = updated.twocrypto_last_timestamp;
                        pool.spot_prices = updated.spot_prices;
                    }
                    (Some(AMM::CurveLegacyPool(pool)), AMM::CurveLegacyPool(mut updated))
                        if pool.pool_type
                            == crate::amms::curve_legacy::CurveLegacyPoolType::CryptoSwap =>
                    {
                        if let Some(new_price_scale) = updated.price_scale.take() {
                            pool.price_scale = Some(new_price_scale);
                            ps_updated_count += 1;
                        }
                        if let Some(d) = updated.d {
                            pool.d = Some(d);
                        }
                        if updated.balances.len() == pool.n_coins as usize {
                            pool.balances = updated.balances;
                        }
                        pool.spot_prices = updated.spot_prices;
                    }
                    _ => {}
                }
            }

            if ps_updated_count > 0 {
                state.write().await.rebuild_curve_legacy_meta_views();
            }

            if ps_updated_count > 0 {
                info!(
                    "Updated price_scale for {} CryptoSwap pools (NG & Legacy)",
                    ps_updated_count
                );
            }
        }
    }
}

/// Multicall3 is deployed at the same address on every Fluid DEX chain.
const FLUID_SYNC_MULTICALL3: Address =
    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

/// Fetches the latest block's timestamp, falling back to the wall clock if the
/// header request fails or does not carry a parsable timestamp.
async fn latest_block_timestamp<N, P>(provider: &P) -> u64
where
    N: Network,
    P: Provider<N>,
{
    let header: Result<serde_json::Value, _> = provider
        .raw_request(
            "eth_getBlockByNumber".into(),
            (alloy::eips::BlockNumberOrTag::Latest, false),
        )
        .await;
    match header {
        Ok(header) => header
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .unwrap_or_else(|| {
                warn!("latest block header missing timestamp; using wall clock");
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            }),
        Err(e) => {
            warn!(
                error = %e,
                "failed to fetch latest block header timestamp; using wall clock"
            );
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        }
    }
}

/// Decode a `uint256` from a Multicall3 sub-call. A failed/empty sub-call
/// degrades to zero, matching the legacy per-call `.unwrap_or(U256::ZERO)`.
fn fluid_sync_u256(result: &IMulticall3::Result) -> U256 {
    if !result.success || result.returnData.len() < 32 {
        return U256::ZERO;
    }
    U256::from_be_slice(&result.returnData[..32])
}

/// Periodically updates limits and centerPrice for Fluid DEX pools.
/// This is necessary because:
/// 1. Limits (borrowable/withdrawable) expand over time and are affected by borrow/withdraw operations
/// 2. CenterPrice drifts over time even without events
/// 3. Fluid docs recommend refreshing every 5-10 minutes if no event happened
///
/// Three-phase design (no RPC under the state lock):
///   1. read lock: clone the pools (baseline);
///   2. lock-free: batch resolver call + Multicall3 storage reads
///      (slots 0/1/7/8/9 + liquidity exchange-price slots) + batched
///      `centerPrice()` hook calls, then apply the snapshot to a baseline clone;
///   3. short write lock: commit into the live pool. If realtime events changed
///      the reserves since the baseline, the event-derived reserves/spot prices
///      are kept and only snapshot-owned fields are applied.
pub async fn start_fluid_dex_limits_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let resolver_address = FLUID_DEX_RESOLVER;
    let resolver = DexReservesResolver::new(resolver_address, provider.clone());
    let multicall = IMulticall3::new(FLUID_SYNC_MULTICALL3, provider.clone());

    let mut next_sleep = startup_delay_with_jitter(interval, "fluid_limits");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 1. Phase 1 (read lock): clone the Fluid pools as the merge baseline.
        let baselines: Vec<FluidDexPool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::FluidDexPool(pool) => Some(pool.clone()),
                    _ => None,
                })
                .collect()
        };

        if baselines.is_empty() {
            continue;
        }

        info!(
            "Updating limits and centerPrice for {} Fluid DEX pools",
            baselines.len()
        );

        // 2. Phase 2 (no lock): batch fetch.
        let addresses: Vec<Address> = baselines.iter().map(|p| p.address).collect();
        let pools_reserves = match resolver.getPoolsReservesAdjusted(addresses).call().await {
            Ok(res) => res,
            Err(e) => {
                error!("Failed to fetch Fluid DEX reserves: {:?}", e);
                continue;
            }
        };
        let reserves_by_pool: HashMap<Address, PoolWithReserves> =
            pools_reserves.into_iter().map(|pr| (pr.pool, pr)).collect();

        // Only pools present in both the baseline snapshot and the resolver
        // response are refreshed (the same set the legacy loop visited).
        let target_indexes: Vec<usize> = (0..baselines.len())
            .filter(|&i| reserves_by_pool.contains_key(&baselines[i].address))
            .collect();
        if target_indexes.is_empty() {
            continue;
        }

        // Snapshot timestamp: use the chain's latest block header timestamp, not
        // the wall clock, so limit expansion and Liquidity Layer interest accrual
        // are evaluated at the block the state was read from.
        let block_timestamp = latest_block_timestamp(&provider).await;

        #[derive(Clone, Copy)]
        struct LiquiditySlotIndex {
            exchange0: usize,
            exchange1: usize,
            total0: usize,
            user_supply0: usize,
            user_borrow0: usize,
            configs2_0: usize,
            total1: usize,
            user_supply1: usize,
            user_borrow1: usize,
            configs2_1: usize,
        }

        struct FluidSlotIndex {
            vars: usize,
            vars2: usize,
            range_shift: usize,
            threshold_shift: usize,
            center_shift: usize,
            liquidity: Option<LiquiditySlotIndex>,
        }

        let mut mc_calls: Vec<IMulticall3::Call3> = Vec::with_capacity(target_indexes.len() * 15);
        let mut slot_indexes: Vec<FluidSlotIndex> = Vec::with_capacity(target_indexes.len());
        for &i in &target_indexes {
            let pool = &baselines[i];
            let base = mc_calls.len();
            for slot in [0u64, 1, 7, 8, 9] {
                mc_calls.push(IMulticall3::Call3 {
                    target: pool.address,
                    allowFailure: true,
                    callData: FluidDexT1::readFromStorageCall {
                        slot_: B256::from(U256::from(slot)),
                    }
                    .abi_encode()
                    .into(),
                });
            }
            let liquidity = if pool.liquidity_address.is_zero() {
                None
            } else {
                let mut push_call = |target: Address, data: Vec<u8>| -> usize {
                    let idx = mc_calls.len();
                    mc_calls.push(IMulticall3::Call3 {
                        target,
                        allowFailure: true,
                        callData: data.into(),
                    });
                    idx
                };
                let exchange0 = push_call(
                    pool.liquidity_address,
                    FluidLiquidity::readFromStorageCall {
                        slot_: pool.exchange_price_token0_slot,
                    }
                    .abi_encode(),
                );
                let exchange1 = push_call(
                    pool.liquidity_address,
                    FluidLiquidity::readFromStorageCall {
                        slot_: pool.exchange_price_token1_slot,
                    }
                    .abi_encode(),
                );
                // Layout-agnostic reads through the official Liquidity resolver.
                let read_total = |token: Address| {
                    IFluidLiquidityResolver::getTotalAmountsCall { token_: token }.abi_encode()
                };
                let read_supply = |token: Address| {
                    IFluidLiquidityResolver::getUserSupplyCall {
                        user_: pool.address,
                        token_: token,
                    }
                    .abi_encode()
                };
                let read_borrow = |token: Address| {
                    IFluidLiquidityResolver::getUserBorrowCall {
                        user_: pool.address,
                        token_: token,
                    }
                    .abi_encode()
                };
                let read_configs2 = |token: Address| {
                    IFluidLiquidityResolver::getConfigs2Call { token_: token }.abi_encode()
                };
                let total0 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_total(pool.token_a.address));
                let user_supply0 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_supply(pool.token_a.address));
                let user_borrow0 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_borrow(pool.token_a.address));
                let configs2_0 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_configs2(pool.token_a.address));
                let total1 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_total(pool.token_b.address));
                let user_supply1 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_supply(pool.token_b.address));
                let user_borrow1 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_borrow(pool.token_b.address));
                let configs2_1 =
                    push_call(FLUID_LIQUIDITY_RESOLVER, read_configs2(pool.token_b.address));
                Some(LiquiditySlotIndex {
                    exchange0,
                    exchange1,
                    total0,
                    user_supply0,
                    user_borrow0,
                    configs2_0,
                    total1,
                    user_supply1,
                    user_borrow1,
                    configs2_1,
                })
            };
            slot_indexes.push(FluidSlotIndex {
                vars: base,
                vars2: base + 1,
                range_shift: base + 2,
                threshold_shift: base + 3,
                center_shift: base + 4,
                liquidity,
            });
        }

        let expected_slot_results = mc_calls.len();
        let slot_results = match multicall.aggregate3(mc_calls).call().await {
            Ok(results) => results,
            Err(e) => {
                error!("Failed to fetch Fluid DEX storage words: {:?}", e);
                continue;
            }
        };
        if slot_results.len() != expected_slot_results {
            error!(
                expected = expected_slot_results,
                got = slot_results.len(),
                "Unexpected Fluid DEX Multicall3 response length"
            );
            continue;
        }

        // The centerPrice() hook address depends on dex_variables2 (slot 1),
        // so it is a second batched round after the first one decodes.
        let mut external_prices = vec![U256::ZERO; target_indexes.len()];
        let mut center_calls: Vec<IMulticall3::Call3> = Vec::new();
        let mut center_result_positions: Vec<(usize, usize)> = Vec::new();
        for (pos, &i) in target_indexes.iter().enumerate() {
            let dex_variables2 = fluid_sync_u256(&slot_results[slot_indexes[pos].vars2]);
            if let Some(hook) = baselines[i].center_price_hook(dex_variables2) {
                center_result_positions.push((pos, center_calls.len()));
                center_calls.push(IMulticall3::Call3 {
                    target: hook,
                    allowFailure: true,
                    callData: ICenterPrice::centerPriceCall {}.abi_encode().into(),
                });
            }
        }
        if !center_calls.is_empty() {
            match multicall.aggregate3(center_calls).call().await {
                Ok(results) => {
                    for (pos, call_idx) in center_result_positions {
                        external_prices[pos] = results
                            .get(call_idx)
                            .map(fluid_sync_u256)
                            .unwrap_or(U256::ZERO);
                    }
                }
                Err(e) => {
                    // Same degradation as the legacy per-call unwrap_or(ZERO):
                    // keep the current center price for this round.
                    warn!("Failed to fetch Fluid DEX centerPrice hooks: {:?}", e);
                }
            }
        }

        // Build the candidate state outside the lock (pure, no I/O).
        let mut prepared: Vec<(Address, FluidDexPool, FluidDexPool)> =
            Vec::with_capacity(target_indexes.len());
        for (pos, &i) in target_indexes.iter().enumerate() {
            let baseline = &baselines[i];
            let Some(pr) = reserves_by_pool.get(&baseline.address) else {
                continue;
            };
            let idx = &slot_indexes[pos];
            let word = |j: usize| fluid_sync_u256(&slot_results[j]);
            let snap = FluidDexPeriodicSnapshot {
                center_price: pr.centerPrice,
                collateral_reserves: pr.collateralReserves.clone(),
                debt_reserves: pr.debtReserves.clone(),
                limits: pr.limits.clone(),
                dex_variables: word(idx.vars),
                dex_variables2: word(idx.vars2),
                range_shift: word(idx.range_shift),
                threshold_shift: word(idx.threshold_shift),
                center_price_shift: word(idx.center_shift),
                external_center_price: external_prices[pos],
                exchange_price_token0: idx.liquidity.map(|l| word(l.exchange0)).unwrap_or(U256::ZERO),
                exchange_price_token1: idx.liquidity.map(|l| word(l.exchange1)).unwrap_or(U256::ZERO),
                total_amounts_token0: idx.liquidity.map(|l| word(l.total0)).unwrap_or(U256::ZERO),
                total_amounts_token1: idx.liquidity.map(|l| word(l.total1)).unwrap_or(U256::ZERO),
                user_supply_token0: idx
                    .liquidity
                    .map(|l| word(l.user_supply0))
                    .unwrap_or(U256::ZERO),
                user_supply_token1: idx
                    .liquidity
                    .map(|l| word(l.user_supply1))
                    .unwrap_or(U256::ZERO),
                user_borrow_token0: idx
                    .liquidity
                    .map(|l| word(l.user_borrow0))
                    .unwrap_or(U256::ZERO),
                user_borrow_token1: idx
                    .liquidity
                    .map(|l| word(l.user_borrow1))
                    .unwrap_or(U256::ZERO),
                configs2_token0: idx.liquidity.map(|l| word(l.configs2_0)).unwrap_or(U256::ZERO),
                configs2_token1: idx.liquidity.map(|l| word(l.configs2_1)).unwrap_or(U256::ZERO),
            };
            let mut candidate = baseline.clone();
            candidate.apply_periodic_snapshot(&snap, block_timestamp);
            prepared.push((baseline.address, baseline.clone(), candidate));
        }

        // 3. Phase 3 (short write lock, no I/O): commit the prepared snapshot,
        //    keeping realtime event updates that landed while fetching.
        let mut updated_count = 0usize;
        {
            let mut write_guard = state.write().await;
            for (address, baseline, candidate) in &prepared {
                if let Some(amm) = write_guard.get_mut_cow(address) {
                    if let AMM::FluidDexPool(pool) = amm {
                        pool.commit_periodic_snapshot(baseline, candidate);
                        updated_count += 1;
                    }
                }
            }
        }

        if updated_count > 0 {
            info!(
                "Updated limits and centerPrice for {} Fluid DEX pools",
                updated_count
            );
        }
    }
}

/// Periodically refreshes Rocket Pool redemption state.
///
/// Rocket Pool redemption capacity depends on protocol accounting plus deposit
/// pool excess balance, so relying on pool-local logs is not sufficient.
pub async fn start_rocketpool_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "rocketpool");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        let mut target_pools: Vec<RocketPoolConverter> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::RocketPoolConverter(pool) => Some(pool.clone()),
                    _ => None,
                })
                .collect()
        };

        if target_pools.is_empty() {
            continue;
        }

        info!(
            "Updating redemption state for {} Rocket Pool converters",
            target_pools.len()
        );

        for pool in &mut target_pools {
            if let Err(e) = pool.update::<N, P>(provider.clone()).await {
                error!(
                    address = ?pool.address,
                    error = ?e,
                    "Failed to update Rocket Pool converter"
                );
            }
        }

        let mut write_guard = state.write().await;
        for pool in target_pools {
            if let Some(existing_amm) = write_guard.get_mut_cow(&pool.address) {
                if let AMM::RocketPoolConverter(existing_pool) = existing_amm {
                    *existing_pool = pool;
                }
            }
        }
    }
}

/// 定期刷新 PendlePool 的 sy_exchange_rate（底层计息资产收益率）。
/// sy_exchange_rate 变化缓慢且无事件通知，需周期性拉取。推荐 5-15 分钟间隔。
pub async fn start_pendle_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "pendle");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        let mut target_pools: Vec<PendlePool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::PendlePool(pool) => Some(pool.clone()),
                    _ => None,
                })
                .collect()
        };

        if target_pools.is_empty() {
            continue;
        }

        info!(
            "Updating {} Pendle pools (sy_exchange_rate)",
            target_pools.len()
        );

        for pool in &mut target_pools {
            if let Err(e) = pool.update::<N, P>(provider.clone()).await {
                error!(
                    address = ?pool.address,
                    error = ?e,
                    "Failed to update Pendle pool"
                );
            }
        }

        let mut write_guard = state.write().await;
        for pool in target_pools {
            if let Some(existing_amm) = write_guard.get_mut_cow(&pool.address) {
                if let AMM::PendlePool(existing) = existing_amm {
                    *existing = pool;
                }
            }
        }
    }
}

/// Periodically reconciles Caliber propAMM pool ladder snapshots.
///
/// 实时模式下（默认）报价更新由 Xlayer flashblocks 原始交易流
/// （`batchUpdateParameters` calldata）驱动，本任务降频为**对账/兜底**：
/// - 冷启动 / flashblocks 断流回填；
/// - 储备、pos（`cfg+4/5`、`cfg+7`）等不随更新交易变化的低频变动；
/// - 漏更新 / calldata 解码失败的纠正。
///
/// 对账间隔即断流期间报价滞后的上界（默认 45s，`with_caliber_reconcile_interval`
/// 可配置）；关闭实时开关（`with_caliber_realtime_sync(false)`）时退回纯周期拉取
/// （`caliber_ladder_sync_interval`）。
///
/// 批量刷新：`caliber_prop::fetch_snapshots_for_pairs` 把一个合约下所有 pool 的
/// `eth_getStorageAt`（固定槽位 + ladder 槽位）折叠进 JSON-RPC batch，
/// 每合约一次 `eth_call` bulk-SLOAD（走调用方注入的 provider），RPC 往返从
/// 每 pool ~10+n 次降到几乎常数。
///
/// ⚠️ **拉取在锁外、合并在锁内**（2026-09-10 幻影报价事故根因）：
/// 旧实现是「持锁克隆整池 → 锁外 RPC（十几秒）→ 写锁内整只覆盖」。RPC 窗口内
/// 到达的实时 swap / 报价更新会被整只覆盖丢弃，`last_synced_block` 与储备一起
/// 回卷，本地报价停在旧水位 → 幻影机会 → 上链还款不足回滚。
/// 现在改为：读锁内只取元数据（pair 路由三元组）→ 锁外批量拉快照 →
/// 短写锁内对**当时的 current existing** 调 `apply_snapshot_merged` 就地合并
/// （A 类累积量走事件账本 rebase-merge、B 类报价字段水位保鲜、C 类低频字段覆盖）。
pub async fn start_caliber_prop_ladder_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    // caliber 对账轮询下限 30s（断流期间报价滞后上界，兼顾 RPC 限流与
    // 陈旧报价窗口）。caliber 价格新鲜度由 flashblocks 实时交易流保证，
    // 对账仅为冷启动/断流/储备/漏更新的低频兜底。
    const MIN_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
    let configured_interval = interval;
    let interval = interval.max(MIN_RECONCILE_INTERVAL);
    if configured_interval < MIN_RECONCILE_INTERVAL {
        warn!(
            configured_secs = configured_interval.as_secs(),
            effective_secs = interval.as_secs(),
            "Caliber reconcile interval clamped to 30s (RPC rate-limit guard); \
             realtime flashblock stream remains the primary freshness source"
        );
    }
    // 对账失败退避上限：RPC 限流/网关过载时避免持续硬撞（间隔翻倍，
    // 成功恢复 `interval`）。
    const MAX_RECONCILE_BACKOFF: Duration = Duration::from_secs(300);
    let mut next_sleep = startup_delay_with_jitter(interval, "caliber_prop");
    loop {
        sleep(next_sleep).await;

        // 快照块号**显式钉死**（存储节点 canonical head）：它既是事件账本
        // rebase-merge 的自变量，也保证"储备与 ladder 读的是同一块"。
        let snap_block =
            match crate::propamms::caliber_prop::caliber_storage_head::<N, P>(&provider).await {
                Ok(b) => b,
                Err(e) => {
                    warn!(error = ?e, "Caliber reconcile: storage head query failed");
                    next_sleep = next_sleep.saturating_mul(2).min(MAX_RECONCILE_BACKOFF);
                    continue;
                }
            };

        // Phase-1（读锁，只取元数据）：按合约地址分组收集 pair 路由三元组，
        // 不克隆池子状态（克隆整池再整只覆盖正是旧实现的错误所在）。
        let mut groups: Vec<(
            alloy::primitives::Address,
            Vec<(
                alloy::primitives::Address,
                B256,
                alloy::primitives::Address,
                alloy::primitives::Address,
            )>,
        )> = Vec::new();
        {
            let read_guard = state.read().await;
            for amm in read_guard.state.values() {
                let AMM::CaliberPropPool(pool) = amm.as_ref() else {
                    continue;
                };
                let entry = (
                    pool.virtual_address,
                    pool.pair_id,
                    pool.token_x,
                    pool.token_y,
                );
                if let Some((_, items)) =
                    groups.iter_mut().find(|(c, _)| *c == pool.contract_address)
                {
                    items.push(entry);
                } else {
                    groups.push((pool.contract_address, vec![entry]));
                }
            }
        }

        if groups.is_empty() {
            next_sleep = interval;
            continue;
        }

        let pool_count: usize = groups.iter().map(|(_, items)| items.len()).sum();
        debug!(
            pools = pool_count,
            block = snap_block,
            "Reconciling ladder snapshots for Caliber propAMM pools"
        );

        // Phase-2（锁外，慢）：批量拉取快照。失败按组隔离，逐 pool 结果单独处理。
        let mut reconcile_failed = false;
        let mut fetched: Vec<(
            alloy::primitives::Address,
            crate::propamms::caliber_prop::CaliberSnapshot,
        )> = Vec::with_capacity(pool_count);
        for (contract_address, items) in groups {
            let pairs: Vec<(B256, alloy::primitives::Address, alloy::primitives::Address)> = items
                .iter()
                .map(|(_, pid, tx, ty)| (*pid, *tx, *ty))
                .collect();
            match crate::propamms::caliber_prop::fetch_snapshots_for_pairs::<N, P>(
                &provider,
                contract_address,
                &pairs,
                snap_block,
            )
            .await
            {
                Ok(snaps) => {
                    for ((key, _, _, _), snap_res) in items.into_iter().zip(snaps) {
                        match snap_res {
                            Ok(snap) => fetched.push((key, snap)),
                            Err(e) => {
                                reconcile_failed = true;
                                error!(
                                    address = ?key,
                                    block = snap_block,
                                    error = ?e,
                                    "Caliber reconcile: pool snapshot failed"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    reconcile_failed = true;
                    error!(
                        error = ?e,
                        block = snap_block,
                        "Caliber reconcile snapshot batch fetch failed"
                    );
                }
            }
        }

        // Phase-3（短写锁，无 RPC）：基于**当时的 current existing** 就地合并写回。
        // 写锁内不做任何网络调用，读者不会看到同部署半新半旧。
        let mut applied = 0usize;
        {
            let mut write_guard = state.write().await;
            for (key, snap) in fetched {
                let Some(existing_amm) = write_guard.get_mut_cow(&key) else {
                    continue;
                };
                if let AMM::CaliberPropPool(existing) = existing_amm {
                    existing.apply_snapshot_merged(snap, snap_block);
                    applied += 1;
                }
            }
        }

        if reconcile_failed {
            warn!(
                applied,
                pools = pool_count,
                "Caliber reconcile partially failed"
            );
        } else {
            info!(
                pools = applied,
                block = snap_block,
                "Caliber reconcile ok (flashblock realtime sync healthy)"
            );
        }

        // 失败退避：成功恢复基础间隔；失败翻倍（上限 300s），限流恢复后
        // 不会多实例/多轮集体打爆网关。
        next_sleep = if reconcile_failed {
            let doubled = next_sleep.saturating_mul(2).min(MAX_RECONCILE_BACKOFF);
            warn!(
                next_sleep_secs = doubled.as_secs(),
                "Caliber reconcile backed off after failure (RPC limit / gateway overload)"
            );
            doubled
        } else {
            interval
        };
    }
}

/// BinaryFi propAMM 周期全量校正任务。
///
/// 与 Caliber 不同，BinaryFi 的价格/费率完全由事件驱动（L2 raw-tx 注入，
/// 逐位精确），本任务只负责重新锚定**事件不可观测**的引擎状态：
/// `maxIn/maxOut`（会被 swap 消耗、重置时机引擎内部决定）、买入禁用/冻结态、
/// 金库外部转账引起的余额漂移。
///
/// 更新方式与 caliber 周期任务一致：直接复用池子的 `update()`（批量快照路径）。
/// BinaryFi 的 `update()` 是 stale 驱动（AsyncUpdate 事件触发时标记局部 stale），
/// 周期任务先把全部 pair 标记 stale，再调 `update()` 即等价于全量快照校正，
/// 不新增任何 fetch 逻辑（一次批量静态调用覆盖全部 132 条费率 + 大额 cap + 余额）。
pub async fn start_binaryfi_prop_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_sleep = startup_delay_with_jitter(interval, "binaryfi_prop");
    loop {
        sleep(next_sleep).await;
        next_sleep = interval;

        // 虚拟子池化后按部署分组：每组取 seed 做一次全量快照刷新，再把刷新结果
        // 整份应用到同部署其余实例（恢复各自虚拟身份），避免 65 个实例各自触发
        // 一次链上批量读取。
        let mut groups: HashMap<(Address, Address, Address, Address), Vec<BinaryFiPropPool>> =
            HashMap::new();
        {
            let read_guard = state.read().await;
            for amm in read_guard.state.values() {
                if let AMM::BinaryFiPropPool(pool) = amm.as_ref() {
                    groups
                        .entry(pool.deployment_key())
                        .or_default()
                        .push(pool.clone());
                }
            }
        }

        if groups.is_empty() {
            continue;
        }

        debug!(
            "Re-anchoring {} BinaryFi propAMM deployment(s) via full snapshot",
            groups.len()
        );

        // 锁外执行链上批量读取：网络调用不持写锁，避免阻塞 flashblocks 实时流
        // 与引擎快照读锁（历史实现把 fetch_full_snapshot 放在 write_guard 作用域内，
        // 每 15s 一次全量快照 RPC 会让整条实时管线停顿 100-500ms）。
        // 每组一次全量快照（fetch_full_snapshot 只读、只标记 seed 本地 stale，
        // 不改共享状态）；返回 (snap, snap_block) 供锁内分发。
        let mut fetched: Vec<(Snapshot, u64, Vec<BinaryFiPropPool>)> = Vec::new();
        for (_, group) in groups {
            let Some(mut seed) = group.first().cloned() else {
                continue;
            };
            match seed.fetch_full_snapshot::<N, P>(provider.clone()).await {
                Ok((snap, snap_block)) => {
                    fetched.push((snap, snap_block, group));
                }
                Err(e) => {
                    error!(
                        address = ?seed.pool_address,
                        error = ?e,
                        "Failed to refresh BinaryFi propAMM full snapshot"
                    );
                }
            }
        }

        if fetched.is_empty() {
            continue;
        }

        // 短写锁临界区内整组写回（无 RPC，读者不会看到同部署半新半旧）：
        // - 基于写回时刻的 current existing 克隆再 apply_snapshot：快照的日志保鲜
        //   （price_updated_block >= snap_block 不覆盖）与 reserves ledger.rebase
        //   都作用在实例自身状态上，必须保留 RPC 期间到达的实时事件，不能回退到
        //   Phase-1 的旧克隆（否则事件从 reserves + ledger 一起丢失）；
        // - last_synced_block 取 max 单调，防止快照把已推进的块号回卷导致旧块日志
        //   被重新应用（与 execute_pending_task AsyncUpdate 分支同语义）；
        // - 不做 last_synced_block 前置跳过：BinaryFi 每块都有 MM update 事件、
        //   last_synced_block 恒新（v1.19.6 教训），快照必须无条件应用，由
        //   apply_snapshot 内部判据保证不回退日志价格/事件余额。
        let mut write_guard = state.write().await;
        for (snap, snap_block, group) in fetched {
            let refreshed_pairs: Vec<usize> =
                snap.quotePairs.iter().map(|p| p.to::<usize>()).collect();
            for pool in group {
                let addr = pool.address();
                if let Some(existing_amm) = write_guard.get_mut_cow(&addr) {
                    if let AMM::BinaryFiPropPool(existing) = existing_amm {
                        let prev_last_synced = existing.last_synced_block();
                        let mut refreshed = (*existing).clone();
                        refreshed.apply_snapshot(&snap, snap_block);
                        refreshed.set_last_synced_block(prev_last_synced.max(snap_block));
                        refreshed.clear_stale_pairs(&refreshed_pairs);
                        *existing = refreshed;
                    }
                }
            }
        }
    }
}

/// ElfomoFi propAMM 周期 orderbook 快照（最后兜底）。
///
/// ElfomoFi 报价更新主通道是块级实时 raw-tx：flashblocks 流按 selector
/// `0xae7e8d81` 拦截 `updatePrices` 原始交易，解析出价格种子后本地直算
/// orderbook（零 RPC）；Pool `updatePrices` 空事件已不再订阅（零信息量），
/// 提取通道失效由覆盖率自证暴露。本任务作为**唯一兜底**，在事件流断供
/// （flashblocks 断流/重连/漏块、matcher 未覆盖）时低频重拉整档回正 + 种子 +
/// vault 余额，防止本地报价长期过期。单池部署：每轮每池一次 `fetch_snapshot_at`
/// （档位 + 价格种子槽 `ELFOMO_SEED_SLOT` = slot2，v1 池的 slot1 已停用）+
/// 2 次 `balanceOf` 静态调用，开销可忽略；失败退避上限 300s。
pub async fn start_elfomo_prop_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    const MAX_RECONCILE_BACKOFF: Duration = Duration::from_secs(300);
    let mut next_sleep = startup_delay_with_jitter(interval, "elfomo_prop");
    loop {
        sleep(next_sleep).await;

        let pools: Vec<ElfomoFiPropPool> = {
            let read_guard = state.read().await;
            read_guard
                .state
                .values()
                .filter_map(|amm| match amm.as_ref() {
                    AMM::ElfomoFiPropPool(pool) => Some(pool.clone()),
                    _ => None,
                })
                .collect()
        };

        if pools.is_empty() {
            next_sleep = interval;
            continue;
        }

        let mut reconcile_failed = false;
        // 锁外拉取快照（网络调用不持写锁）→ **锁内对 current existing 合并写回**。
        // 绝不整只替换：锁外克隆整池 + RPC + 锁内 `*existing = clone` 会丢掉
        // RPC 窗口内落在 live 池子上的 ElfomoTrade 增量，并把水位回退到克隆时
        // 的值（后续同区间日志被水位守卫跳过 → 永久漏账）。合并语义见
        // `ElfomoFiPropPool::merge_snapshot`（本地水位更高时跳过，保留实时账本）。
        let mut refreshed: Vec<(Address, OrderbookSnapshot, u64)> = Vec::with_capacity(pools.len());
        for pool in &pools {
            match pool
                .fetch_snapshot_at::<N, P>(provider.clone(), BlockId::latest())
                .await
            {
                Ok((snap, snap_block)) => refreshed.push((pool.pool_address, snap, snap_block)),
                Err(e) => {
                    reconcile_failed = true;
                    error!(
                        address = ?pool.pool_address,
                        error = ?e,
                        "Failed to refresh ElfomoFi propAMM orderbook snapshot"
                    );
                }
            }
        }

        let mut write_guard = state.write().await;
        for (address, snap, snap_block) in refreshed {
            if let Some(existing_amm) = write_guard.get_mut_cow(&address) {
                if let AMM::ElfomoFiPropPool(existing) = existing_amm {
                    existing.merge_snapshot(snap, snap_block);
                }
            }
        }
        drop(write_guard);

        next_sleep = if reconcile_failed {
            let doubled = next_sleep.saturating_mul(2).min(MAX_RECONCILE_BACKOFF);
            warn!(
                next_sleep_secs = doubled.as_secs(),
                "ElfomoFi reconcile backed off after failure (RPC limit / gateway overload)"
            );
            doubled
        } else {
            interval
        };
    }
}

#[derive(Debug, Default)]
pub struct MetricReconcileStats {
    pub pools: usize,
    pub provider_refreshes: usize,
    pub provider_changes: usize,
    pub oracle_reading_changes: usize,
    pub guard_changes: usize,
    pub paused_changes: usize,
    pub errors: usize,
}

impl MetricReconcileStats {
    pub fn changed(&self) -> bool {
        self.provider_changes > 0
            || self.oracle_reading_changes > 0
            || self.guard_changes > 0
            || self.paused_changes > 0
    }
}

struct MetricProviderJob {
    pool_address: Address,
    immutable_price_provider: Address,
    provider: MetricPriceProvider,
    provider_config_block: u64,
    model_supported: bool,
}

struct MetricProviderFetch {
    pool_address: Address,
    stored_provider: Option<Address>,
    provider: MetricPriceProvider,
}

/// 判断一个 Metric pool 是否需要检查/刷新 provider 侧状态。
///
/// - mutable 模式（immutablePriceProvider == 0）：provider 地址可能在 slot3
///   变化，需要每轮读 slot3；旧模型是标准模板且地址未变时不再抓参数；
/// - AnchoredPriceProvider：source pointer / `MUTABLE_PARAMS` 需要探测；
/// - 其余 immutable 模式模板参数视为不可变，只在 provider 地址变化时刷新。
async fn maybe_refresh_metric_provider<N, P>(
    job: MetricProviderJob,
    provider: P,
    block_id: BlockId,
) -> Result<Option<MetricProviderFetch>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mutable = job.immutable_price_provider == Address::ZERO;
    let active = if mutable {
        fetch_mutable_price_provider(&provider, job.pool_address, block_id).await?
    } else {
        job.immutable_price_provider
    };
    let active_changed = active != job.provider.address;
    let mut source_changed = false;

    let need_full = match &job.provider.model {
        MetricPriceProviderModel::PriceProviderV1(_)
        | MetricPriceProviderModel::NoExpiryHalfSpread(_) => active_changed,
        MetricPriceProviderModel::AnchoredPriceProvider(config) => {
            if active_changed {
                true
            } else {
                let latest_source =
                    fetch_anchored_source(active, provider.clone(), block_id).await?;
                source_changed = latest_source != config.source;
                source_changed || config.mutable_params
            }
        }
        MetricPriceProviderModel::Unsupported(_) => active_changed,
    };

    if !need_full {
        return Ok(None);
    }

    let new_provider =
        MetricPriceProvider::fetch(active, job.pool_address, provider, block_id).await?;
    let accept = new_provider.model.is_supported()
        || !job.model_supported
        || active_changed
        || source_changed;
    if !accept {
        warn!(
            target: "state_space::metric_prop_sync",
            pool = %job.pool_address,
            provider = %active,
            provider_config_block = job.provider_config_block,
            "Metric provider refresh returned Unsupported for a still-supported model; keeping previous state"
        );
        return Ok(None);
    }

    Ok(Some(MetricProviderFetch {
        pool_address: job.pool_address,
        stored_provider: mutable.then_some(active),
        provider: new_provider,
    }))
}

/// 一次性执行 Metric 的 provider/oracle 对账：读取在锁外，合并只持短写锁。
///
/// 注意：这里**不更新** `last_synced_block`，也不修改 slot0/bins/binTotals/
/// `venue_sequences`。池状态继续由事件 Resync 与通用 maintenance coverage 管理。
pub async fn reconcile_metric_pools_once<N, P>(
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> Result<MetricReconcileStats, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    // 没有 Metric 池时不做任何 RPC（该任务在 builder 中默认启用，不能给
    // 其他链/其他协议增加每 30s 一次的 head/block 请求）。
    if !state
        .read()
        .await
        .state
        .values()
        .any(|amm| matches!(amm.as_ref(), AMM::MetricPropPool(_)))
    {
        return Ok(MetricReconcileStats::default());
    }

    let block = provider
        .get_block_number()
        .await
        .map_err(|e| AMMError::Msg(format!("metric reconcile: storage head query failed: {e}")))?;
    let block_id = BlockId::Number(block.into());

    let mut stats = MetricReconcileStats::default();

    // --- Phase 1: 读锁收集 provider 刷新任务（不克隆整池） ---
    let jobs: Vec<MetricProviderJob> = {
        let guard = state.read().await;
        guard
            .state
            .values()
            .filter_map(|amm| {
                let AMM::MetricPropPool(pool) = amm.as_ref() else {
                    return None;
                };
                stats.pools += 1;
                if block < pool.provider_config_block {
                    return None;
                }
                let anchored = matches!(
                    pool.provider.model,
                    MetricPriceProviderModel::AnchoredPriceProvider(_)
                );
                // Anchored 需要探测 source pointer/mutable params；mutable 模式
                // 还需要检查 slot3 是否被换 provider。
                if !anchored && pool.immutables.immutable_price_provider != Address::ZERO {
                    return None;
                }
                Some(MetricProviderJob {
                    pool_address: pool.pool_address,
                    immutable_price_provider: pool.immutables.immutable_price_provider,
                    provider: pool.provider.clone(),
                    provider_config_block: pool.provider_config_block,
                    model_supported: pool.provider.model.is_supported(),
                })
            })
            .collect()
    };

    // --- Phase 2: 锁外并发刷新 provider（最多 8 个并发，避免逐池串行 RPC） ---
    let job_results: Vec<(Address, Result<Option<MetricProviderFetch>, AMMError>)> =
        futures::stream::iter(jobs.into_iter().map(|job| {
            let provider = provider.clone();
            async move {
                let pool_address = job.pool_address;
                let result = maybe_refresh_metric_provider::<N, P>(job, provider, block_id).await;
                (pool_address, result)
            }
        }))
        .buffer_unordered(8)
        .collect()
        .await;

    // --- Phase 3: 短写锁合并 provider；每池水位独立 ---
    if !job_results.is_empty() {
        let mut write_guard = state.write().await;
        for (address, result) in job_results {
            match result {
                Ok(Some(fetch)) => {
                    stats.provider_refreshes += 1;
                    if let Some(AMM::MetricPropPool(pool)) =
                        write_guard.get_mut_cow(&fetch.pool_address)
                    {
                        if merge_provider_config(pool, fetch.provider, fetch.stored_provider, block)
                        {
                            stats.provider_changes += 1;
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    stats.errors += 1;
                    warn!(
                        target: "state_space::metric_prop_sync",
                        pool = %address,
                        error = %e,
                        "Metric provider refresh failed"
                    );
                }
            }
        }
    }

    // --- Phase 4: 读锁收集当前 provider 的 oracle feeds / paused 目标 ---
    let mut all_addresses: Vec<Address> = Vec::new();
    let mut feed_keys: HashSet<MetricFeedKey> = HashSet::new();
    let mut paused_targets: Vec<(Address, Address)> = Vec::new();
    {
        let guard = state.read().await;
        for amm in guard.state.values() {
            let AMM::MetricPropPool(pool) = amm.as_ref() else {
                continue;
            };
            all_addresses.push(pool.pool_address);
            for (oracle, feed_id) in pool.provider.model.oracle_inputs() {
                feed_keys.insert(MetricFeedKey { oracle, feed_id });
            }
            // provider 配置/完整 fetch 已包含 paused 时，同一块不重复读。
            if block > pool.provider_config_block {
                if let MetricPriceProviderModel::AnchoredPriceProvider(config) =
                    &pool.provider.model
                {
                    if config.source_model.paused_guard_supported() {
                        if let MetricSourceModel::CompressedOracleMidSpread(source_model) =
                            &config.source_model
                        {
                            paused_targets.push((pool.pool_address, source_model.address));
                        }
                    }
                }
            }
        }
    }

    if all_addresses.is_empty() {
        return Ok(stats);
    }

    // --- Phase 5: 锁外读取 oracle feed / priceGuard / source paused ---
    let feed_vec: Vec<MetricFeedKey> = feed_keys.iter().copied().collect();
    let guard_pairs: Vec<(Address, B256)> = feed_vec
        .iter()
        .map(|key| (key.oracle, key.feed_id))
        .collect();
    let readings = if feed_vec.is_empty() {
        HashMap::new()
    } else {
        fetch_oracle_readings(provider, block_id, &feed_vec).await
    };
    let guards = if guard_pairs.is_empty() {
        HashMap::new()
    } else {
        fetch_price_guards(provider, block_id, &guard_pairs).await
    };
    let paused_results: Vec<(Address, Address, Result<bool, AMMError>)> =
        futures::stream::iter(paused_targets.into_iter().map(|(pool_address, source)| {
            let provider = provider.clone();
            async move {
                let result =
                    fetch_source_paused::<N, P>(source, pool_address, provider, block_id).await;
                (pool_address, source, result)
            }
        }))
        .buffer_unordered(8)
        .collect()
        .await;

    // --- Phase 6: 短写锁合并（只写 provider 侧字段；不推进报价目标水位） ---
    let mut write_guard = state.write().await;
    for address in all_addresses {
        let Some(AMM::MetricPropPool(pool)) = write_guard.get_mut_cow(&address) else {
            continue;
        };
        stats.oracle_reading_changes += merge_oracle_readings(pool, &readings);
        stats.guard_changes += merge_price_guards(pool, &guards, block);
    }
    for (address, source, result) in paused_results {
        match result {
            Ok(paused) => {
                if let Some(AMM::MetricPropPool(pool)) = write_guard.get_mut_cow(&address) {
                    if merge_source_paused(pool, source, paused, block) {
                        stats.paused_changes += 1;
                    }
                }
            }
            Err(e) => {
                stats.errors += 1;
                warn!(
                    target: "state_space::metric_prop_sync",
                    pool = %address,
                    error = %e,
                    "Metric source paused refresh failed"
                );
            }
        }
    }

    Ok(stats)
}

/// Metric propAMM 专属周期对账任务。
///
/// 只处理事件与 Titan 都覆盖不到的定制状态：
/// - oracle feed 读数（CompressedOracleV1 / PythOracle / ChainlinkOracle）；
/// - oracle `priceGuard`；
/// - provider 参数 / source pointer / per-pool paused；
/// - canonical block timestamp → `target_block_time`（Titan 断流时仍能判断 stale）。
///
/// 池 slot0 / bins / binTotals / fees / pause 继续走池事件 Resync +
/// 通用 maintenance coverage；本任务不更新 `last_synced_block`，也不动
/// `venue_sequences`。默认间隔 30s，独立于全局 maintenance interval。
pub async fn start_metric_prop_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    const MAX_RECONCILE_BACKOFF: Duration = Duration::from_secs(300);
    let mut next_sleep = startup_delay_with_jitter(interval, "metric_prop");
    loop {
        sleep(next_sleep).await;
        match reconcile_metric_pools_once::<N, P>(&state, &provider).await {
            Ok(stats) => {
                next_sleep = interval;
                if stats.changed() || stats.errors > 0 {
                    debug!(
                        target: "state_space::metric_prop_sync",
                        pools = stats.pools,
                        provider_refreshes = stats.provider_refreshes,
                        provider_changes = stats.provider_changes,
                        oracle_reading_changes = stats.oracle_reading_changes,
                        guard_changes = stats.guard_changes,
                        paused_changes = stats.paused_changes,
                        errors = stats.errors,
                        "Metric provider/oracle reconcile applied"
                    );
                }
            }
            Err(e) => {
                next_sleep = next_sleep.saturating_mul(2).min(MAX_RECONCILE_BACKOFF);
                warn!(
                    target: "state_space::metric_prop_sync",
                    error = %e,
                    next_sleep_secs = next_sleep.as_secs(),
                    "Metric provider/oracle reconcile failed; backing off"
                );
            }
        }
    }
}
