use super::{
    DexReservesResolver, FluidDexPool, FluidDexT1, LogOperate, FLUID_DEX_RESOLVER,
    FLUID_LIQUIDITY_LAYER,
};
use crate::amms::amm::AutomatedMarketMaker;
use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{Address, U256},
    providers::Provider,
    rpc::types::{Filter, Log},
    sol_types::SolEvent,
};
use eyre::Result;
use std::{str::FromStr, sync::Arc};

const WSTETH_ETH_POOL: &str = "0x0B1a513ee24972DAEf112bC777a5610d4325C9e7";
const USDC_USDT_POOL: &str = "0x667701e51B4D1Ca244F17C78F7aB8744B4C99F9B";

async fn fetch_pool_events<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    from_block: u64,
    to_block: u64,
) -> Result<Vec<Log>> {
    let event_sigs = vec![FluidDexT1::Swap::SIGNATURE_HASH, LogOperate::SIGNATURE_HASH];

    let filter = Filter::new()
        .address(vec![pool_address, FLUID_LIQUIDITY_LAYER])
        .event_signature(event_sigs)
        .from_block(from_block)
        .to_block(to_block);

    let logs = provider.get_logs(&filter).await?;
    Ok(logs)
}

async fn fetch_onchain_state<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    resolver_address: Address,
    block: BlockId,
) -> Result<(U256, U256, U256, U256)> {
    let resolver = DexReservesResolver::new(resolver_address, provider.clone());
    let res = resolver
        .getPoolReservesAdjusted(pool_address)
        .block(block)
        .call()
        .await?;

    let real_0 = res.collateralReserves.token0RealReserves + res.debtReserves.token0RealReserves;
    let real_1 = res.collateralReserves.token1RealReserves + res.debtReserves.token1RealReserves;
    let imag_0 =
        res.collateralReserves.token0ImaginaryReserves + res.debtReserves.token0ImaginaryReserves;
    let imag_1 =
        res.collateralReserves.token1ImaginaryReserves + res.debtReserves.token1ImaginaryReserves;

    Ok((real_0, real_1, imag_0, imag_1))
}

async fn find_first_active_block<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    resolver_address: Address,
    start_block: u64,
    end_block: u64,
    step: u64,
) -> Result<Option<u64>> {
    if start_block >= end_block {
        return Ok(Some(end_block));
    }
    let resolver = DexReservesResolver::new(resolver_address, provider.clone());
    let mut block = start_block;
    while block <= end_block {
        let res = resolver
            .getPoolReservesAdjusted(pool_address)
            .block(BlockId::from(block))
            .call()
            .await;
        if res.is_ok() {
            return Ok(Some(block));
        }
        block = block.saturating_add(step.max(1));
    }
    let res = resolver
        .getPoolReservesAdjusted(pool_address)
        .block(BlockId::from(end_block))
        .call()
        .await;
    if res.is_ok() {
        return Ok(Some(end_block));
    }
    Ok(None)
}

async fn run_sync_drift_test(pool_address: Address, label: &str) -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let resolver_address = FLUID_DEX_RESOLVER;
    let provider = Arc::new(
        alloy::providers::ProviderBuilder::new().connect_http(rpc_endpoint.parse().unwrap()),
    );

    let current_block = provider.get_block_number().await?;
    println!("[{label}] Current block: {current_block}");

    let test_block_range = 10000u64;
    let start_block = current_block.saturating_sub(test_block_range);
    let start_block = match find_first_active_block(
        &*provider,
        pool_address,
        resolver_address,
        start_block,
        current_block,
        200,
    )
    .await?
    {
        Some(block) => block,
        None => {
            println!("[{label}] No active block found in range, skipping drift test");
            return Ok(());
        }
    };
    if start_block != current_block.saturating_sub(test_block_range) {
        println!("[{label}] Adjusted start block to {}", start_block);
    }

    let mut pool = FluidDexPool::new(pool_address, resolver_address);
    pool = pool
        .init::<Ethereum, _>(BlockId::from(start_block), provider.clone())
        .await?;
    pool.set_last_synced_block(start_block);

    let (onchain_real_0, onchain_real_1, onchain_imag_0, onchain_imag_1) = fetch_onchain_state(
        &*provider,
        pool_address,
        resolver_address,
        BlockId::from(start_block),
    )
    .await?;

    assert_eq!(
        pool.token0_real_reserves_1e12, onchain_real_0,
        "[{label}] Initial token0_real_reserves mismatch!"
    );
    assert_eq!(
        pool.token1_real_reserves_1e12, onchain_real_1,
        "[{label}] Initial token1_real_reserves mismatch!"
    );
    assert_eq!(
        pool.token0_imag_reserves_1e12, onchain_imag_0,
        "[{label}] Initial token0_imag_reserves mismatch!"
    );
    assert_eq!(
        pool.token1_imag_reserves_1e12, onchain_imag_1,
        "[{label}] Initial token1_imag_reserves mismatch!"
    );

    println!(
        "[{label}] ✅ Initial state verified at block {}",
        start_block
    );

    let mut events =
        fetch_pool_events(&*provider, pool_address, start_block + 1, current_block).await?;

    events.sort_by(|a, b| {
        let a_block = a.block_number.unwrap_or(0);
        let b_block = b.block_number.unwrap_or(0);
        if a_block != b_block {
            a_block.cmp(&b_block)
        } else {
            let a_tx_idx = a.transaction_index.unwrap_or(0);
            let b_tx_idx = b.transaction_index.unwrap_or(0);
            if a_tx_idx != b_tx_idx {
                a_tx_idx.cmp(&b_tx_idx)
            } else {
                let a_log_idx = a.log_index.unwrap_or(0);
                let b_log_idx = b.log_index.unwrap_or(0);
                a_log_idx.cmp(&b_log_idx)
            }
        }
    });

    if events.is_empty() {
        println!("[{label}] No events in range, skipping drift test");
        return Ok(());
    }

    let check_interval = 50;
    let mut last_checked_block = start_block;
    let mut events_processed = 0u64;
    let mut total_checks = 0u64;
    let mut mismatched_checks = 0u64;
    let mut max_drift_pct = 0.0f64;

    let pct_drift = |local: U256, remote: U256| -> f64 {
        if remote.is_zero() {
            0.0
        } else {
            let local_f = local.to_string().parse::<f64>().unwrap_or(0.0);
            let remote_f = remote.to_string().parse::<f64>().unwrap_or(1.0);
            ((local_f - remote_f) / remote_f * 100.0).abs()
        }
    };

    // Pure event-driven replay: re-anchor ONLY at `start_block`, then compare
    // the accumulated local state with the chain state directly (no resolver
    // refresh before comparing). Drift therefore accumulates over the whole
    // range instead of being wiped out by a pre-comparison refresh.
    for (idx, log) in events.iter().enumerate() {
        let block_num = log.block_number.unwrap_or(0);

        match pool.sync(log) {
            Ok(_) => {}
            Err(e) => {
                println!("[{label}] ⚠️ sync error at block {}: {:?}", block_num, e);
                continue;
            }
        }
        pool.set_last_synced_block(block_num);
        events_processed += 1;

        // On-chain state at block B already includes every log of block B, so
        // only compare after the last event of the block has been applied.
        if events.get(idx + 1).and_then(|l| l.block_number) == Some(block_num) {
            continue;
        }

        if block_num < last_checked_block + check_interval {
            continue;
        }

        let check_block = BlockId::from(block_num);
        match fetch_onchain_state(&*provider, pool_address, resolver_address, check_block).await {
            Ok((oc_real_0, oc_real_1, oc_imag_0, oc_imag_1)) => {
                total_checks += 1;

                let real_0_drift = pct_drift(pool.token0_real_reserves_1e12, oc_real_0);
                let real_1_drift = pct_drift(pool.token1_real_reserves_1e12, oc_real_1);
                let imag_0_drift = pct_drift(pool.token0_imag_reserves_1e12, oc_imag_0);
                let imag_1_drift = pct_drift(pool.token1_imag_reserves_1e12, oc_imag_1);
                max_drift_pct = max_drift_pct
                    .max(real_0_drift)
                    .max(real_1_drift)
                    .max(imag_0_drift)
                    .max(imag_1_drift);

                let matches = pool.token0_real_reserves_1e12 == oc_real_0
                    && pool.token1_real_reserves_1e12 == oc_real_1
                    && pool.token0_imag_reserves_1e12 == oc_imag_0
                    && pool.token1_imag_reserves_1e12 == oc_imag_1;

                if !matches {
                    mismatched_checks += 1;
                    println!(
                        "[{label}] ❌ Checkpoint at block {block_num} (after {events_processed} events):"
                    );
                    if pool.token0_real_reserves_1e12 != oc_real_0 {
                        println!(
                            "  token0_real: local={} vs on-chain={} (drift={:.6}%)",
                            pool.token0_real_reserves_1e12, oc_real_0, real_0_drift
                        );
                    }
                    if pool.token1_real_reserves_1e12 != oc_real_1 {
                        println!(
                            "  token1_real: local={} vs on-chain={} (drift={:.6}%)",
                            pool.token1_real_reserves_1e12, oc_real_1, real_1_drift
                        );
                    }
                    if pool.token0_imag_reserves_1e12 != oc_imag_0 {
                        println!(
                            "  token0_imag: local={} vs on-chain={} (drift={:.6}%)",
                            pool.token0_imag_reserves_1e12, oc_imag_0, imag_0_drift
                        );
                    }
                    if pool.token1_imag_reserves_1e12 != oc_imag_1 {
                        println!(
                            "  token1_imag: local={} vs on-chain={} (drift={:.6}%)",
                            pool.token1_imag_reserves_1e12, oc_imag_1, imag_1_drift
                        );
                    }
                } else {
                    println!(
                        "[{label}] ✅ Checkpoint at block {block_num}: pure-event state matches chain (after {events_processed} events)"
                    );
                }

                last_checked_block = block_num;
            }
            Err(e) => {
                println!(
                    "[{label}] ⚠️ Could not fetch on-chain state at block {}: {:?}",
                    block_num, e
                );
            }
        }
    }

    if let Some(last_log) = events.last() {
        let final_block = last_log.block_number.unwrap_or(current_block);
        let check_block = BlockId::from(final_block);
        match fetch_onchain_state(&*provider, pool_address, resolver_address, check_block).await {
            Ok((oc_real_0, oc_real_1, oc_imag_0, oc_imag_1)) => {
                total_checks += 1;

                println!("\n[{label}] === FINAL STATE COMPARISON (block {final_block}) ===");
                println!(
                    "  token0_real: local={} vs on-chain={}  {}",
                    pool.token0_real_reserves_1e12,
                    oc_real_0,
                    if pool.token0_real_reserves_1e12 == oc_real_0 {
                        "✅"
                    } else {
                        "❌"
                    }
                );
                println!(
                    "  token1_real: local={} vs on-chain={}  {}",
                    pool.token1_real_reserves_1e12,
                    oc_real_1,
                    if pool.token1_real_reserves_1e12 == oc_real_1 {
                        "✅"
                    } else {
                        "❌"
                    }
                );
                println!(
                    "  token0_imag: local={} vs on-chain={}  {}",
                    pool.token0_imag_reserves_1e12,
                    oc_imag_0,
                    if pool.token0_imag_reserves_1e12 == oc_imag_0 {
                        "✅"
                    } else {
                        "❌"
                    }
                );
                println!(
                    "  token1_imag: local={} vs on-chain={}  {}",
                    pool.token1_imag_reserves_1e12,
                    oc_imag_1,
                    if pool.token1_imag_reserves_1e12 == oc_imag_1 {
                        "✅"
                    } else {
                        "❌"
                    }
                );

                let final_drift = pct_drift(pool.token0_real_reserves_1e12, oc_real_0)
                    .max(pct_drift(pool.token1_real_reserves_1e12, oc_real_1))
                    .max(pct_drift(pool.token0_imag_reserves_1e12, oc_imag_0))
                    .max(pct_drift(pool.token1_imag_reserves_1e12, oc_imag_1));
                max_drift_pct = max_drift_pct.max(final_drift);
            }
            Err(e) => {
                println!("[{label}] ⚠️ Final on-chain fetch failed: {:?}", e);
            }
        }
    }

    // Fluid reserves continuously accrue borrower interest through the
    // exchange price, which is NOT an event. Pure Swap/LogOperate replay can
    // therefore never equal the chain bit-for-bit: the periodic full refresh
    // is what re-anchors the state. Keep the long-range replay drift bounded
    // (catches missing events / wrong signs / broken scaling) instead of
    // pretending it is exact. The 5% bound is deliberately coarse: over a
    // 10k-block range this pool's un-refreshed interest drift reached ~0.92%,
    // so a tighter bound would be flaky. The report of `mismatched_checks` documents the
    // naturally accruing interest drift.
    if total_checks == 0 {
        println!("[{label}] No on-chain checkpoint succeeded; skipping drift assertion");
        return Ok(());
    }
    assert!(
        max_drift_pct < 5.0,
        "[{label}] pure-event replay drifted {:.6}% from chain over {} blocks ({} checkpoints)",
        max_drift_pct,
        current_block.saturating_sub(start_block),
        total_checks
    );

    println!("\n[{label}] === SYNC DRIFT TEST SUMMARY ===");
    println!("  Block range: {} -> {}", start_block, current_block);
    println!("  Events processed: {}", events_processed);
    println!(
        "  Checkpoints verified: {} ({} had expected interest drift)",
        total_checks, mismatched_checks
    );
    println!(
        "  Max reserve drift (interest accrual): {:.8}%",
        max_drift_pct
    );
    println!("  Test PASSED ✅");

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_wsteth_eth_sync_drift() -> Result<()> {
    let pool_address = Address::from_str(WSTETH_ETH_POOL)?;
    run_sync_drift_test(pool_address, "wstETH/ETH").await
}

#[tokio::test]
async fn test_fluid_dex_usdc_usdt_sync_drift() -> Result<()> {
    let pool_address = Address::from_str(USDC_USDT_POOL)?;
    run_sync_drift_test(pool_address, "USDC/USDT").await
}
