//! MetaDEX03 Basic long-running event-replay drift test.
//!
//! Mirrors the old AerodromeV2 drift test (init at a historic block, fetch real
//! logs, replay in order, periodically compare with chain), but also replays the
//! fee/pause/fee-module configuration events and compares fee/paused state and
//! the final full local snapshot with a fresh batch initialization.

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, Address, FixedBytes, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{Filter, Log},
    sol_types::SolEvent,
};
use amms::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
};
use amms::dispatch::amm::AMM;
use amms::amms::metadex_basic::{
        ICustomFeeModule, IMetadexBasicFactory, IMetadexBasicMevTaxModule, IMetadexBasicPool,
        MetadexBasicPool,
    };
use eyre::Result;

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
        let end = (start + 4999).min(to);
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

async fn init_pool_at<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<MetadexBasicPool> {
    let inited = MetadexBasicPool::init_batch::<Ethereum, _>(
        vec![AMM::MetadexBasicPool(MetadexBasicPool::new(address))],
        BlockId::from(block),
        provider.clone(),
    )
    .await?;
    match inited.into_iter().next() {
        Some(AMM::MetadexBasicPool(pool)) => Ok(pool),
        _ => Err(eyre::eyre!(
            "pool {address} did not initialize at block {block}"
        )),
    }
}

async fn fetch_reserves<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<(U256, U256)> {
    let pool = IMetadexBasicPool::new(address, provider.clone());
    let r = pool
        .getReserves()
        .block(BlockId::from(block))
        .call()
        .await?;
    Ok((r.reserve0, r.reserve1))
}

async fn fetch_fee_and_paused<P: Provider + Clone>(
    provider: &P,
    factory: Address,
    address: Address,
    block: u64,
) -> Result<(u32, bool)> {
    let f = IMetadexBasicFactory::new(factory, provider.clone());
    let fee = f
        .getBaseFee(
            address,
            Address::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
        )
        .block(BlockId::from(block))
        .call()
        .await?;
    let paused = f.isPaused().block(BlockId::from(block)).call().await?;
    Ok((u32::try_from(fee).unwrap_or(u32::MAX), paused))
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
    let (oc0, oc1) = fetch_reserves(provider, address, start).await?;
    assert_eq!(pool.reserve_0, oc0, "[{label}] initial reserve0 mismatch");
    assert_eq!(pool.reserve_1, oc1, "[{label}] initial reserve1 mismatch");
    let (oc_fee, oc_paused) = fetch_fee_and_paused(provider, pool.factory, address, start).await?;
    assert_eq!(pool.fee, oc_fee, "[{label}] initial fee mismatch");
    assert_eq!(pool.paused, oc_paused, "[{label}] initial paused mismatch");

    let pool_sigs = vec![IMetadexBasicPool::Sync::SIGNATURE_HASH];
    let fee_sigs = vec![ICustomFeeModule::SetCustomFee::SIGNATURE_HASH];
    let factory_sigs = vec![
        IMetadexBasicFactory::SetDefaultFee::SIGNATURE_HASH,
        IMetadexBasicFactory::SetFeeModule::SIGNATURE_HASH,
        IMetadexBasicFactory::SetMevTaxModule::SIGNATURE_HASH,
        IMetadexBasicFactory::SetPauseState::SIGNATURE_HASH,
        IMetadexBasicFactory::SetExactOutFeeQuoter::SIGNATURE_HASH,
    ];
    let mev_sigs = vec![
        IMetadexBasicMevTaxModule::MultiplierSet::SIGNATURE_HASH,
        IMetadexBasicMevTaxModule::MinThresholdSet::SIGNATURE_HASH,
        IMetadexBasicMevTaxModule::BaseFeeFactorSet::SIGNATURE_HASH,
    ];

    let mut events = Vec::new();
    events.extend(fetch_logs(provider, address, Some(pool_sigs), start + 1, latest).await?);
    events.extend(
        fetch_logs(
            provider,
            pool.factory,
            Some(factory_sigs),
            start + 1,
            latest,
        )
        .await?,
    );
    if !pool.fee_module.is_zero() {
        events.extend(
            fetch_logs(provider, pool.fee_module, Some(fee_sigs), start + 1, latest).await?,
        );
    }
    if !pool.mev_tax_module.is_zero() {
        events.extend(
            fetch_logs(
                provider,
                pool.mev_tax_module,
                Some(mev_sigs),
                start + 1,
                latest,
            )
            .await?,
        );
    }
    sort_logs(&mut events);
    let events_len = events.len();

    let mut last_checked = start;
    let mut last_fee_check = start;
    let mut checkpoint_failures = 0usize;
    let mut max_r0_drift = 0.0f64;
    let mut max_r1_drift = 0.0f64;
    let mut i = 0usize;
    while i < events.len() {
        let block = events[i].block_number.unwrap_or(0);
        match pool.sync(&events[i]) {
            Ok(SyncAction::Resync) => {
                // The snapshot at end of this block already includes all events
                // in this block. Skip the rest of the block after refreshing.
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
            let (r0, r1) = fetch_reserves(provider, address, block).await?;
            if r0 != pool.reserve_0 || r1 != pool.reserve_1 {
                checkpoint_failures += 1;
                eprintln!(
                    "[{label}] ✗ reserve checkpoint block {block}: local=({}, {}) chain=({}, {})",
                    pool.reserve_0, pool.reserve_1, r0, r1
                );
            } else {
                let d0 = if !r0.is_zero() {
                    ((pool.reserve_0.to::<u128>() as f64 - r0.to::<u128>() as f64)
                        / r0.to::<u128>() as f64)
                        .abs()
                        * 100.0
                } else {
                    0.0
                };
                let d1 = if !r1.is_zero() {
                    ((pool.reserve_1.to::<u128>() as f64 - r1.to::<u128>() as f64)
                        / r1.to::<u128>() as f64)
                        .abs()
                        * 100.0
                } else {
                    0.0
                };
                max_r0_drift = max_r0_drift.max(d0);
                max_r1_drift = max_r1_drift.max(d1);
                if block >= last_fee_check + check_interval * 5 {
                    let (fee, paused) =
                        fetch_fee_and_paused(provider, pool.factory, address, block).await?;
                    if fee != pool.fee || paused != pool.paused {
                        checkpoint_failures += 1;
                        eprintln!(
                            "[{label}] ✗ fee/pause checkpoint block {block}: local=({},{}) chain=({},{})",
                            pool.fee, pool.paused, fee, paused
                        );
                    }
                    last_fee_check = block;
                }
            }
            last_checked = block;
        }
        i += 1;
    }

    // Final comparison at the captured head.
    let (r0, r1) = fetch_reserves(provider, address, latest).await?;
    let (fee, paused) = fetch_fee_and_paused(provider, pool.factory, address, latest).await?;
    assert_eq!(pool.reserve_0, r0, "[{label}] final reserve0 mismatch");
    assert_eq!(pool.reserve_1, r1, "[{label}] final reserve1 mismatch");
    assert_eq!(pool.fee, fee, "[{label}] final fee mismatch");
    assert_eq!(pool.paused, paused, "[{label}] final paused mismatch");

    let fresh = init_pool_at(provider, address, latest).await?;
    assert_eq!(
        pool.fee, fresh.fee,
        "[{label}] final fee mismatch vs fresh init"
    );
    assert_eq!(
        pool.paused, fresh.paused,
        "[{label}] final paused mismatch vs fresh init"
    );
    assert_eq!(
        pool.stable, fresh.stable,
        "[{label}] final stable mismatch vs fresh init"
    );
    assert_eq!(
        pool.custom_fee, fresh.custom_fee,
        "[{label}] final custom_fee mismatch vs fresh init"
    );
    assert_eq!(
        pool.default_fee, fresh.default_fee,
        "[{label}] final default_fee mismatch vs fresh init"
    );
    assert_eq!(
        pool.fee_module, fresh.fee_module,
        "[{label}] final fee_module mismatch vs fresh init"
    );
    assert_eq!(
        pool.mev_tax_module, fresh.mev_tax_module,
        "[{label}] final mev module mismatch vs fresh init"
    );
    assert_eq!(
        pool.reserve_0, fresh.reserve_0,
        "[{label}] final reserve0 mismatch vs fresh init"
    );
    assert_eq!(
        pool.reserve_1, fresh.reserve_1,
        "[{label}] final reserve1 mismatch vs fresh init"
    );

    assert_eq!(
        checkpoint_failures, 0,
        "[{label}] {checkpoint_failures} drift checkpoint(s) failed in range {start}..={latest} ({events_len} events)"
    );
    println!(
        "[{label}] drift OK: range={start}..={latest}, events={events_len}, checks every {check_interval} blocks, max drift=({max_r0_drift:.8}%, {max_r1_drift:.8}%)"
    );
    Ok(())
}

#[tokio::test]
async fn metadex_basic_drift_ethereum() -> Result<()> {
    let Some((provider, _)) = provider("ETHEREUM_PROVIDER") else {
        eprintln!("skipping: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let range = env_u64("METADEX_DRIFT_BLOCKS", 10_000);
    for (address, label) in [
        (
            address!("F1f7273E506C3589E6C1240aD3b817d89033259a"),
            "Ethereum Basic volatile active",
        ),
        (
            address!("160312D5B2378beB469aEa1675aF9fe26033e1f9"),
            "Ethereum Basic volatile active 2",
        ),
    ] {
        run_pool(&provider, address, label, range).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_basic_drift_base() -> Result<()> {
    let Some((provider, _)) = provider("BASE_PROVIDER") else {
        eprintln!("skipping: BASE_PROVIDER not set");
        return Ok(());
    };
    let range = env_u64("METADEX_DRIFT_BLOCKS", 10_000);
    for (address, label) in [
        (
            address!("F634058dC94e6BF8e828E27621320C423bC8B18E"),
            "Base Basic volatile active",
        ),
        (
            address!("A5e16dC9A5cae37563116D9407D8C73927675674"),
            "Base Basic stable active",
        ),
    ] {
        run_pool(&provider, address, label, range).await?;
    }
    Ok(())
}
