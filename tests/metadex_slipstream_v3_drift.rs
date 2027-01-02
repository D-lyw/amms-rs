//! MetaDEX03 Slipstream V3 long-running event-replay drift test.
//!
//! Replays real Swap/Mint/Burn/IncreaseObservationCardinalityNext plus all hook
//! and factory configuration events over a long block range. Every checkpoint
//! compares the complete probe snapshot (slot0/liquidity, fee config, hook and
//! defaults) with chain state. The final state is also compared field-by-field
//! with a fresh batch initialization, including tick bitmap, ticks and
//! observations.

use std::collections::{HashMap, HashSet};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, Address, FixedBytes},
    providers::{Provider, ProviderBuilder},
    rpc::types::{Filter, Log},
    sol,
    sol_types::SolEvent,
};
use amms::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
};
use amms::dispatch::amm::AMM;
use amms::amms::metadex_slipstream_v3::{
        IMetadexSlipstreamV3FactoryEvents, IMetadexSlipstreamV3HookEvents,
        IMetadexSlipstreamV3PoolEvents, MetadexSlipstreamV3Pool,
    };
use eyre::Result;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract ICLPoolView {
        function slot0()
            external
            view
            returns (
                uint160 sqrtPriceX96,
                int24 tick,
                uint16 observationIndex,
                uint16 observationCardinality,
                uint16 observationCardinalityNext,
                bool unlocked
            );
        function liquidity() external view returns (uint128);
    }
}

fn provider(env: &str) -> Option<(impl Provider<Ethereum> + Clone, String)> {
    dotenv::dotenv().ok();
    let rpc_url = std::env::var(env).ok()?;
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().ok()?);
    Some((provider, rpc_url))
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

async fn fetch_logs<P: Provider + Clone>(
    provider: &P,
    address: Address,
    topics: Option<Vec<FixedBytes<32>>>,
    from: u64,
    to: u64,
) -> Result<Vec<Log>> {
    if from > to {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    let mut start = from;
    while start <= to {
        let end = (start + 1999).min(to);
        let mut filter = Filter::new()
            .address(address)
            .from_block(start)
            .to_block(end);
        if let Some(ref topics) = topics {
            filter = filter.event_signature(topics.clone());
        }
        let mut result = None;
        for attempt in 0..5u64 {
            match provider.get_logs(&filter).await {
                Ok(logs) => {
                    result = Some(logs);
                    break;
                }
                Err(e) => {
                    eprintln!("get_logs failed (attempt {}): {e:?}", attempt + 1);
                    tokio::time::sleep(std::time::Duration::from_secs(1 + attempt)).await;
                }
            }
        }
        all.extend(result.ok_or_else(|| eyre::eyre!("failed to fetch logs for {address}"))?);
        start = end + 1;
    }
    Ok(all)
}

fn sort_logs(logs: &mut [Log]) {
    logs.sort_by(|a, b| {
        a.block_number
            .unwrap_or(0)
            .cmp(&b.block_number.unwrap_or(0))
            .then_with(|| {
                a.transaction_index
                    .unwrap_or(0)
                    .cmp(&b.transaction_index.unwrap_or(0))
            })
            .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
    });
}

fn is_relevant_hook_event(log: &Log, pool: Address) -> bool {
    let Some(t0) = log.topics().first().copied() else {
        return false;
    };
    let per_pool = matches!(
        t0,
        IMetadexSlipstreamV3HookEvents::CustomFeeSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::FeeCapSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::ScalingFactorSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::DynamicFeeReset::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::InitialFeeSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::InitialFeeDisabled::SIGNATURE_HASH
    );
    if per_pool {
        return log.topics().get(1) == Some(&pool.into_word());
    }
    matches!(
        t0,
        IMetadexSlipstreamV3HookEvents::DefaultScalingFactorSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::DefaultFeeCapSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::SecondsAgoSet::SIGNATURE_HASH
            | IMetadexSlipstreamV3HookEvents::MevTaxModuleSet::SIGNATURE_HASH
    )
}

fn is_relevant_factory_event(log: &Log, pool: Address) -> bool {
    let Some(t0) = log.topics().first().copied() else {
        return false;
    };
    if t0 == IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged::SIGNATURE_HASH {
        return log.topics().get(1) == Some(&pool.into_word());
    }
    t0 == IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::SIGNATURE_HASH
}

async fn init_pool_at<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<MetadexSlipstreamV3Pool> {
    let inited = MetadexSlipstreamV3Pool::init_batch::<Ethereum, _>(
        vec![AMM::MetadexSlipstreamV3Pool(MetadexSlipstreamV3Pool::new(
            address,
        ))],
        BlockId::from(block),
        provider.clone(),
    )
    .await?;
    match inited.into_iter().next() {
        Some(AMM::MetadexSlipstreamV3Pool(pool)) => Ok(pool),
        _ => Err(eyre::eyre!(
            "pool {address} did not initialize at block {block}"
        )),
    }
}

async fn fetch_slot0<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<(alloy::primitives::U256, i32, u128)> {
    let p = ICLPoolView::new(address, provider.clone());
    let s = p.slot0().block(BlockId::from(block)).call().await?;
    let l = p.liquidity().block(BlockId::from(block)).call().await?;
    Ok((s.sqrtPriceX96.to(), s.tick.as_i32(), l))
}

async fn run_pool<P: Provider + Clone>(
    provider: &P,
    address: Address,
    label: &str,
    range: u64,
) -> Result<()> {
    let latest = provider.get_block_number().await?;
    let start = latest.saturating_sub(range);
    let check_interval = env_u64("METADEX_DRIFT_CHECK_INTERVAL", 50);

    let mut pool = init_pool_at(provider, address, start).await?;
    let (oc_sqrt, oc_tick, oc_liq) = fetch_slot0(provider, address, start).await?;
    assert_eq!(
        pool.inner.sqrt_price, oc_sqrt,
        "[{label}] initial sqrt mismatch"
    );
    assert_eq!(pool.inner.tick, oc_tick, "[{label}] initial tick mismatch");
    assert_eq!(
        pool.inner.liquidity, oc_liq,
        "[{label}] initial liquidity mismatch"
    );

    let pool_sigs = vec![
        IMetadexSlipstreamV3PoolEvents::Swap::SIGNATURE_HASH,
        IMetadexSlipstreamV3PoolEvents::Mint::SIGNATURE_HASH,
        IMetadexSlipstreamV3PoolEvents::Burn::SIGNATURE_HASH,
        IMetadexSlipstreamV3PoolEvents::IncreaseObservationCardinalityNext::SIGNATURE_HASH,
    ];
    let hook_sigs = vec![
        IMetadexSlipstreamV3HookEvents::ScalingFactorSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::FeeCapSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::DynamicFeeReset::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::DefaultScalingFactorSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::DefaultFeeCapSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::SecondsAgoSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::InitialFeeSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::InitialFeeDisabled::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::CustomFeeSet::SIGNATURE_HASH,
        IMetadexSlipstreamV3HookEvents::MevTaxModuleSet::SIGNATURE_HASH,
    ];
    let factory_sigs = vec![
        IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::SIGNATURE_HASH,
        IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged::SIGNATURE_HASH,
    ];

    let mut events = Vec::new();
    events.extend(fetch_logs(provider, address, Some(pool_sigs), start + 1, latest).await?);
    // Fetch from both the effective hook and the default hook: a default-hook
    // change is a factory event, while per-pool config events are emitted by the
    // effective hook.
    let mut hook_addresses = HashSet::new();
    hook_addresses.insert(pool.swap_hook);
    hook_addresses.insert(pool.default_swap_hook);
    hook_addresses.insert(pool.pool_swap_hook);
    for hook in hook_addresses.into_iter().filter(|a| !a.is_zero()) {
        let mut hook_logs =
            fetch_logs(provider, hook, Some(hook_sigs.clone()), start + 1, latest).await?;
        hook_logs.retain(|log| is_relevant_hook_event(log, address));
        events.extend(hook_logs);
    }
    let mut factory_logs = fetch_logs(
        provider,
        pool.factory,
        Some(factory_sigs),
        start + 1,
        latest,
    )
    .await?;
    factory_logs.retain(|log| is_relevant_factory_event(log, address));
    events.extend(factory_logs);
    sort_logs(&mut events);

    // Fill missing block timestamps from headers. Some RPCs return
    // blockTimestamp directly; this keeps the test correct for RPCs that do not.
    let mut missing: HashSet<u64> = events
        .iter()
        .filter(|log| log.block_timestamp.is_none())
        .filter_map(|log| log.block_number)
        .collect();
    let mut timestamps: HashMap<u64, u64> = HashMap::new();
    for block in missing.drain() {
        let Some(header) = provider.get_block(BlockId::from(block)).await? else {
            continue;
        };
        timestamps.insert(block, header.header.timestamp);
    }
    for log in events.iter_mut() {
        if log.block_timestamp.is_none() {
            if let Some(block) = log.block_number {
                if let Some(ts) = timestamps.get(&block) {
                    log.block_timestamp = Some(*ts);
                }
            }
        }
    }
    let events_len = events.len();

    let mut last_checked = start;
    let mut checkpoint_failures = 0usize;
    let mut max_sqrt_drift = 0.0f64;
    let mut max_liq_drift = 0.0f64;
    let mut max_tick_drift = 0i32;
    let mut i = 0usize;
    while i < events.len() {
        let block = events[i].block_number.unwrap_or(0);
        match pool.sync(&events[i]) {
            Ok(SyncAction::Resync) => {
                pool = init_pool_at(provider, address, block).await?;
                pool.set_last_synced_block(block);
                while i + 1 < events.len() && events[i + 1].block_number.unwrap_or(0) == block {
                    i += 1;
                }
            }
            Ok(_) => {
                pool.set_last_synced_block(block);
            }
            Err(e) => {
                return Err(eyre::eyre!(
                    "[{label}] sync error at block {block} sig {:?}: {e}",
                    events[i].topics().first()
                ));
            }
        }

        let is_last_in_block =
            i + 1 == events.len() || events[i + 1].block_number.unwrap_or(0) != block;
        if is_last_in_block && block >= last_checked + check_interval {
            let local = pool.probe_snapshot();
            let remote = MetadexSlipstreamV3Pool::fetch_probe_snapshots_batch(
                provider.clone(),
                vec![address],
                BlockId::from(block),
            )
            .await?;
            match remote.get(&address) {
                Some(remote) if *remote == local => {
                    let (r_sqrt, r_tick, r_liq) = fetch_slot0(provider, address, block).await?;
                    if r_sqrt != pool.inner.sqrt_price
                        || r_tick != pool.inner.tick
                        || r_liq != pool.inner.liquidity
                    {
                        checkpoint_failures += 1;
                        eprintln!(
                            "[{label}] ✗ direct state checkpoint block {block}: local=({}, {}, {}) chain=({r_sqrt}, {r_tick}, {r_liq})",
                            pool.inner.sqrt_price, pool.inner.tick, pool.inner.liquidity
                        );
                    } else {
                        let s = if !r_sqrt.is_zero() {
                            ((pool.inner.sqrt_price.to::<u128>() as f64
                                - r_sqrt.to::<u128>() as f64)
                                / r_sqrt.to::<u128>() as f64)
                                .abs()
                                * 100.0
                        } else {
                            0.0
                        };
                        let l = if r_liq != 0 {
                            ((pool.inner.liquidity as f64 - r_liq as f64) / r_liq as f64).abs()
                                * 100.0
                        } else {
                            0.0
                        };
                        max_sqrt_drift = max_sqrt_drift.max(s);
                        max_liq_drift = max_liq_drift.max(l);
                        max_tick_drift = max_tick_drift.max((pool.inner.tick - r_tick).abs());
                    }
                }
                Some(remote) => {
                    checkpoint_failures += 1;
                    eprintln!(
                        "[{label}] ✗ probe checkpoint block {block}:\n  local={local:?}\n  chain={remote:?}"
                    );
                }
                None => {
                    checkpoint_failures += 1;
                    eprintln!("[{label}] ✗ probe checkpoint block {block}: no remote row");
                }
            }
            last_checked = block;
        }
        i += 1;
    }

    // Final: refresh time-dependent fee at the captured head, then compare the
    // complete local state against a fresh chain snapshot.
    let final_block = provider
        .get_block(BlockId::from(latest))
        .await?
        .ok_or_else(|| eyre::eyre!("final block {latest} not found"))?;
    let final_timestamp = u32::try_from(final_block.header.timestamp)?;
    if pool.refresh_first_swap_fee(final_timestamp).is_none() {
        return Err(eyre::eyre!(
            "[{label}] fee model not supported at final head"
        ));
    }
    let fresh = init_pool_at(provider, address, latest).await?;
    let local_probe = pool.probe_snapshot();
    let fresh_probe = fresh.probe_snapshot();
    assert_eq!(
        local_probe, fresh_probe,
        "[{label}] final probe snapshot mismatch"
    );
    assert_eq!(
        pool.inner.sqrt_price, fresh.inner.sqrt_price,
        "[{label}] final sqrt mismatch"
    );
    assert_eq!(
        pool.inner.tick, fresh.inner.tick,
        "[{label}] final tick mismatch"
    );
    assert_eq!(
        pool.inner.liquidity, fresh.inner.liquidity,
        "[{label}] final liquidity mismatch"
    );
    assert_eq!(
        pool.inner.fee, fresh.inner.fee,
        "[{label}] final fee mismatch"
    );
    assert_eq!(
        pool.inner.ticks.as_ref(),
        fresh.inner.ticks.as_ref(),
        "[{label}] final ticks map mismatch"
    );
    assert_eq!(
        pool.inner.tick_bitmap.as_ref(),
        fresh.inner.tick_bitmap.as_ref(),
        "[{label}] final tick bitmap mismatch"
    );
    assert_eq!(
        pool.inner.observations_cache.index, fresh.inner.observations_cache.index,
        "[{label}] final observation index mismatch"
    );
    assert_eq!(
        pool.inner.observations_cache.cardinality, fresh.inner.observations_cache.cardinality,
        "[{label}] final observation cardinality mismatch"
    );
    assert_eq!(
        pool.inner.observations_cache.cardinality_next,
        fresh.inner.observations_cache.cardinality_next,
        "[{label}] final observation cardinality_next mismatch"
    );
    assert_eq!(
        pool.inner.observations_cache.observations.len(),
        fresh.inner.observations_cache.observations.len(),
        "[{label}] final observation array length mismatch"
    );
    for (idx, (a, b)) in pool
        .inner
        .observations_cache
        .observations
        .iter()
        .zip(fresh.inner.observations_cache.observations.iter())
        .enumerate()
    {
        assert_eq!(
            a.block_timestamp, b.block_timestamp,
            "[{label}] observation[{idx}] timestamp mismatch"
        );
        assert_eq!(
            a.tick_cumulative, b.tick_cumulative,
            "[{label}] observation[{idx}] cumulative mismatch"
        );
        assert_eq!(
            a.initialized, b.initialized,
            "[{label}] observation[{idx}] initialized mismatch"
        );
    }

    assert_eq!(
        checkpoint_failures, 0,
        "[{label}] {checkpoint_failures} drift checkpoint(s) failed in range {start}..={latest} ({events_len} events)"
    );
    println!(
        "[{label}] drift OK: range={start}..={latest}, events={events_len}, checks every {check_interval} blocks, max drift=(sqrt {max_sqrt_drift:.8}%, liq {max_liq_drift:.8}%, tick {max_tick_drift})"
    );
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_drift_ethereum() -> Result<()> {
    let Some((provider, _)) = provider("ETHEREUM_PROVIDER") else {
        eprintln!("skipping: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let range = env_u64("METADEX_DRIFT_BLOCKS", 10_000);
    for (address, label) in [
        (
            address!("1409cac1c462045a9b8439672e21f3e0c48170ad"),
            "Ethereum CL tickSpacing=1",
        ),
        (
            address!("941ddc62f8699f448e86c798e62520550616503d"),
            "Ethereum CL tickSpacing=10",
        ),
    ] {
        run_pool(&provider, address, label, range).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_drift_base() -> Result<()> {
    let Some((provider, _)) = provider("BASE_PROVIDER") else {
        eprintln!("skipping: BASE_PROVIDER not set");
        return Ok(());
    };
    let range = env_u64("METADEX_DRIFT_BLOCKS", 10_000);
    for (address, label) in [
        (
            address!("03bf20662f76312aec31ef28d4a024e1eca108af"),
            "Base CL tickSpacing=1",
        ),
        (
            address!("c85d5cb72d1aad6f152a8decad228ae4a59ac9b3"),
            "Base CL tickSpacing=200",
        ),
    ] {
        run_pool(&provider, address, label, range).await?;
    }
    Ok(())
}
