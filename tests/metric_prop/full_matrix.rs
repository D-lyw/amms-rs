//! 手动全量 Metric 已支持池 quote matrix。
//!
//! 默认忽略。只对当前 Titan snapshot 的 `pricedAddresses` 候选池做 init 和
//! 双向 quote 对拍（全链历史 300+ 池中有大量无成交/未支持池，逐个 init 太慢），
//! 耗时仍明显高于 representative 测试。运行：
//!
//! ```text
//! METRIC_FULL_MATRIX=1 ETHEREUM_RPC_URL=... \
//!   cargo test --test metric_prop full_supported_pool_quote_matrix -- --ignored --nocapture
//! ```

use std::{collections::HashSet, time::Instant};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::U256,
    providers::{Provider, ProviderBuilder},
};
use amms::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use amms::dispatch::{
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::metric_prop::{
        factory::MetricPropFactory, quote::quote_for_pool, swap::swap_exact_out_mut,
        titan::apply_titan_snapshot, types::MetricOracleFamily, MetricPriceProviderModel,
        MetricPropPool,
    };
use eyre::{eyre, Result};
use futures::StreamExt;

use crate::mainnet_fork::{
    fetch_metric_snapshot, quoter_exact_in, quoter_exact_out, rpc_url, wait_for_block,
};

#[tokio::test]
#[ignore = "manual full-factory Metric batch init smoke; set METRIC_BATCH_SMOKE=1"]
async fn factory_batch_init_smoke() -> Result<()> {
    if std::env::var("METRIC_BATCH_SMOKE").ok().as_deref() != Some("1") {
        eprintln!("skip metric factory batch init smoke: set METRIC_BATCH_SMOKE=1");
        return Ok(());
    }
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric factory batch init smoke: set METRIC_FORK_RPC_URL/ETHEREUM_RPC_URL");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);

    let discovered = MetricPropFactory::default()
        .discover(block_id, provider.clone())
        .await?;
    let total = discovered.len();
    let started = Instant::now();
    let synced = amms::propamms::metric_prop::batch::init_batch::<Ethereum, _>(
        discovered,
        block_id,
        provider.clone(),
    )
    .await?;
    let elapsed = started.elapsed();

    for amm in &synced {
        let AMM::MetricPropPool(pool) = amm else {
            panic!("init_batch returned a non-Metric pool")
        };
        assert!(
            pool.provider.model.is_supported(),
            "{}: batch init returned unsupported provider",
            pool.pool_address
        );
        assert_eq!(pool.last_synced_block, block);
    }
    eprintln!(
        "metric factory batch init: discovered={total} supported={} elapsed={elapsed:?}",
        synced.len()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "manual full supported-pool matrix; run with --ignored and METRIC_FULL_MATRIX=1"]
async fn full_supported_pool_quote_matrix() -> Result<()> {
    if std::env::var("METRIC_FULL_MATRIX").ok().as_deref() != Some("1") {
        eprintln!("skip metric_prop full matrix: set METRIC_FULL_MATRIX=1");
        return Ok(());
    }
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric_prop full matrix: set METRIC_FORK_RPC_URL/ETHEREUM_RPC_URL");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let snapshot = fetch_metric_snapshot().await?;
    let block = snapshot
        .block_number
        .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
    wait_for_block(&provider, block).await?;
    let block_id = BlockId::Number(block.into());

    // 只 init 当前 Titan snapshot 实际覆盖的 Metric pool（pricedAddresses）。
    // 全链历史 PoolCreated 有 300+ 个（大量无成交/未支持），逐个 init 既慢也
    // 无意义；本测试目标是“当前有报价的池”的全量 matrix。
    let mut candidates = HashSet::new();
    for venue in &snapshot.venues {
        if !venue
            .maker
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case("Metric"))
            .unwrap_or(false)
        {
            continue;
        }
        for address in &venue.priced_addresses {
            candidates.insert(*address);
        }
    }
    // pricedAddresses 也包含 oracle 等非 pool 地址；用工厂 PoolCreated 集合过滤，
    // 避免把 oracle 地址当池子 init（会得到无意义的 revert）。
    let discovered = MetricPropFactory::default()
        .discover(block_id, provider.clone())
        .await?;
    let factory_pools: HashSet<_> = discovered
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::MetricPropPool(pool) => Some(pool.pool_address),
            _ => None,
        })
        .collect();
    let candidates: Vec<_> = candidates
        .into_iter()
        .filter(|address| factory_pools.contains(address))
        .collect();
    let total_pools = candidates.len();
    eprintln!(
        "metric full matrix: factory_pools={} snapshot_priced_pools={total_pools}",
        factory_pools.len()
    );
    let init_started = Instant::now();
    let mut addresses = candidates;
    addresses.sort();
    let init_results: Vec<_> = futures::stream::iter(addresses.into_iter().map(|address| {
        let provider = provider.clone();
        async move {
            let result = MetricPropPool::new(address).init(block_id, provider).await;
            (address, result)
        }
    }))
    .buffer_unordered(4)
    .collect()
    .await;

    let mut initialized = Vec::with_capacity(init_results.len());
    let mut init_errors = 0usize;
    let mut unsupported = 0usize;
    for (i, (address, result)) in init_results.into_iter().enumerate() {
        match result {
            Ok(pool) => initialized.push(pool),
            Err(AMMError::UnsupportedProvider { reason, .. }) => {
                unsupported += 1;
                eprintln!("metric full matrix: unsupported {address}: {reason}");
            }
            Err(e) => {
                init_errors += 1;
                eprintln!("metric full matrix: init failed {address}: {e}");
            }
        }
        if (i + 1) % 10 == 0 || i + 1 == total_pools {
            eprintln!(
                "metric full matrix: initialized {}/{} pools in {:?}",
                i + 1,
                total_pools,
                init_started.elapsed()
            );
        }
    }

    let mut supported = 0usize;
    let mut covered = 0usize;
    let mut uncovered = 0usize;
    let mut quote_skips = 0usize;
    let mut zero_liquidity_directions = 0usize;
    let mut partial_fills = 0usize;
    let mut quote_errors = 0usize;
    let mut comparisons = 0usize;
    let mut mismatches = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut skips: Vec<String> = Vec::new();
    let mut chainlink_supported = 0usize;
    let mut chainlink_covered = 0usize;
    let mut anchored_supported = 0usize;
    let mut plain_supported = 0usize;
    let mut noexpiry_supported = 0usize;

    for mut pool in initialized {
        let pool_addr = pool.pool_address;
        supported += 1;
        match &pool.provider.model {
            MetricPriceProviderModel::AnchoredPriceProvider(_) => anchored_supported += 1,
            MetricPriceProviderModel::PriceProviderV1(_) => plain_supported += 1,
            MetricPriceProviderModel::NoExpiryHalfSpread(_) => noexpiry_supported += 1,
            MetricPriceProviderModel::Unsupported(_) => {}
        }
        if pool.provider.model.oracle_family() == Some(MetricOracleFamily::ChainlinkOracle) {
            chainlink_supported += 1;
        }

        let outcome = apply_titan_snapshot(&mut pool, &snapshot);
        if outcome.readings_applied == 0 {
            uncovered += 1;
            continue;
        }
        covered += 1;
        if pool.provider.model.oracle_family() == Some(MetricOracleFamily::ChainlinkOracle) {
            chainlink_covered += 1;
        }
        if let Err(e) = quote_for_pool(&pool) {
            quote_skips += 1;
            if skips.len() < 20 {
                skips.push(format!("{pool_addr}: quote_for_pool skipped: {e}"));
            }
            continue;
        }

        let token0 = pool.token0();
        let token1 = pool.token1();
        let unit0 = 10u128.pow(pool.decimals0 as u32);
        let unit1 = 10u128.pow(pool.decimals1 as u32);
        let cases = [(true, unit0 / 1_000u128), (false, unit1)];

        for (zero_for_one, amount_in) in cases {
            let output_empty = if zero_for_one {
                pool.bin_totals.scaled_token1 == 0
            } else {
                pool.bin_totals.scaled_token0 == 0
            };
            if output_empty {
                zero_liquidity_directions += 1;
                continue;
            }
            let (token_in, token_out) = if zero_for_one {
                (token0, token1)
            } else {
                (token1, token0)
            };
            let local = match pool.simulate_swap(token_in, token_out, U256::from(amount_in)) {
                Ok(out) => out,
                Err(e) => {
                    quote_errors += 1;
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr}: exactIn {zero_for_one} {amount_in}: {e}"
                        ));
                    }
                    continue;
                }
            };
            let onchain = match quoter_exact_in(
                &provider,
                &snapshot,
                block,
                pool_addr,
                zero_for_one,
                amount_in,
            )
            .await
            {
                Ok(out) => out,
                Err(e) => {
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr}: quoter exactIn {zero_for_one} {amount_in}: {e}"
                        ));
                    }
                    mismatches += 1;
                    continue;
                }
            };
            comparisons += 1;
            if local != onchain {
                mismatches += 1;
                if failures.len() < 20 {
                    failures.push(format!(
                        "{pool_addr}: exactIn zeroForOne={zero_for_one} amountIn={amount_in} local={local} onchain={onchain}"
                    ));
                }
            }
        }

        for (zero_for_one, amount_out) in [(true, unit1), (false, unit0 / 100u128)] {
            let output_empty = if zero_for_one {
                pool.bin_totals.scaled_token1 == 0
            } else {
                pool.bin_totals.scaled_token0 == 0
            };
            if output_empty {
                zero_liquidity_directions += 1;
                continue;
            }
            let (token_in, token_out) = if zero_for_one {
                (token0, token1)
            } else {
                (token1, token0)
            };
            let mut local_pool = pool.clone();
            let local_result = match swap_exact_out_mut(
                &mut local_pool,
                token_in,
                token_out,
                U256::from(amount_out),
            ) {
                Ok(result) => result,
                Err(e) => {
                    quote_errors += 1;
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr}: exactOut {zero_for_one} {amount_out}: {e}"
                        ));
                    }
                    continue;
                }
            };
            let local_in = local_result.amount_in_effective;
            let local_out = local_result.amount_out;
            let (q_in, q_out) = match quoter_exact_out(
                &provider,
                &snapshot,
                block,
                pool_addr,
                zero_for_one,
                amount_out,
            )
            .await
            {
                Ok(out) => out,
                Err(e) => {
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr}: quoter exactOut {zero_for_one} {amount_out}: {e}"
                        ));
                    }
                    mismatches += 1;
                    continue;
                }
            };
            comparisons += 1;
            if q_out != U256::from(amount_out) {
                partial_fills += 1;
            }
            if local_in != q_in || local_out != q_out {
                mismatches += 1;
                if failures.len() < 20 {
                    failures.push(format!(
                        "{pool_addr}: exactOut zeroForOne={zero_for_one} amountOut={amount_out} localIn={local_in} localOut={local_out} qIn={q_in} qOut={q_out}"
                    ));
                }
            }
        }
        eprintln!(
            "metric full matrix: {pool_addr} checked (supported={} covered={})",
            supported, covered
        );
    }

    eprintln!(
        "metric full matrix summary: total={total_pools} init_errors={init_errors} supported={supported} unsupported={unsupported} covered={covered} uncovered={uncovered} quote_skips={quote_skips} zero_liquidity_directions={zero_liquidity_directions} partial_fills={partial_fills} quote_errors={quote_errors} comparisons={comparisons} mismatches={mismatches} chainlink_supported={chainlink_supported} chainlink_covered={chainlink_covered} anchored={anchored_supported} plain={plain_supported} noexpiry={noexpiry_supported}"
    );
    if !skips.is_empty() {
        eprintln!("first data skips:\n{}", skips.join("\n"));
    }
    if !failures.is_empty() {
        eprintln!("first failures:\n{}", failures.join("\n"));
    }
    assert_eq!(
        init_errors, 0,
        "Metric full matrix init failures: {init_errors}"
    );
    assert_eq!(mismatches, 0, "Metric full matrix mismatches: {mismatches}");
    assert_eq!(
        quote_errors, 0,
        "Metric full matrix quote errors: {quote_errors}"
    );
    assert!(comparisons > 0, "Metric full matrix compared no quotes");
    Ok(())
}
