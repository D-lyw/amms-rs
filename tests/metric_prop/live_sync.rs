//! Metric 长跑 live drift：持续取 Titan 快照，在每个目标块上对四类代表池做
//! 本地 vs MetricOmmSwapQuoter 对拍。
//!
//! 运行（默认 300s，采样间隔 20s；本机直连 Titan 推送不稳定时必须设置代理）：
//!
//! ```text
//! export https_proxy=http://127.0.0.1:7897 http_proxy=http://127.0.0.1:7897 \
//!        all_proxy=socks5://127.0.0.1:7897
//! export NO_PROXY=ethereum-mainnet.core.chainstack.com \
//!        no_proxy=ethereum-mainnet.core.chainstack.com
//! ETHEREUM_PROVIDER=... METRIC_LIVE_VERIFY_SECS=300 \
//!   cargo test --test metric_prop live_titan_quote_drift -- --ignored --nocapture
//! ```
//!
//! 注意：该测试是每 ~20s 通过 Titan HTTP RPC 取一次快照后重新 init 对拍，不是
//! 10Hz WS 全帧回放。Titan WS 的代理支持见 `state_space/titan_stream.rs` 和
//! `docs/bopamm_prop/titan_baseline.md`。

use std::time::{Duration, Instant};

use alloy::{eips::BlockId, primitives::U256, providers::ProviderBuilder};
use amms::core::amm::AutomatedMarketMaker;
use amms::propamms::metric_prop::{
        quote::quote_for_pool, swap::swap_exact_out_mut, titan::apply_titan_snapshot,
        MetricPropPool,
    };
use eyre::{eyre, Result};

use crate::mainnet_fork::{
    fetch_metric_snapshot, quoter_exact_in, quoter_exact_out, rpc_url, wait_for_block, CBBTC_USDC,
    ETHFI_USDC, USDC_USDT, WETH_USDC,
};

#[tokio::test]
#[ignore = "long-running live Metric drift; run with --ignored"]
async fn live_titan_quote_drift() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric_prop live drift: set METRIC_FORK_RPC_URL/ETHEREUM_RPC_URL");
        return Ok(());
    };
    let verify_secs: u64 = std::env::var("METRIC_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let sample_secs: u64 = std::env::var("METRIC_LIVE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let pools = [WETH_USDC, ETHFI_USDC, CBBTC_USDC, USDC_USDT];

    let start = Instant::now();
    let mut snapshots = 0usize;
    let mut pools_checked = 0usize;
    let mut comparisons = 0usize;
    let mut mismatches = 0usize;
    let mut uncovered = 0usize;
    let mut quote_errors = 0usize;
    let mut failures: Vec<String> = Vec::new();

    while start.elapsed() < Duration::from_secs(verify_secs) {
        let snapshot = fetch_metric_snapshot().await?;
        let block = snapshot
            .block_number
            .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
        wait_for_block(&provider, block).await?;
        let block_id = BlockId::Number(block.into());
        snapshots += 1;

        for pool_addr in pools {
            let mut pool = MetricPropPool::new(pool_addr)
                .init(block_id, provider.clone())
                .await?;
            if !pool.provider.model.is_supported() {
                uncovered += 1;
                continue;
            }
            let outcome = apply_titan_snapshot(&mut pool, &snapshot);
            if outcome.readings_applied == 0 {
                uncovered += 1;
                continue;
            }
            if let Err(e) = quote_for_pool(&pool) {
                quote_errors += 1;
                if failures.len() < 20 {
                    failures.push(format!("{pool_addr} block {block}: quote_for_pool: {e}"));
                }
                continue;
            }
            pools_checked += 1;
            let token0 = pool.token0();
            let token1 = pool.token1();
            let unit0 = 10u128.pow(pool.decimals0 as u32);
            let unit1 = 10u128.pow(pool.decimals1 as u32);

            for (zero_for_one, amount_in) in [(true, unit0 / 1_000u128), (false, unit1)] {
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
                                "{pool_addr} block {block}: exactIn {zero_for_one} {amount_in}: {e}"
                            ));
                        }
                        continue;
                    }
                };
                let onchain = quoter_exact_in(
                    &provider,
                    &snapshot,
                    block,
                    pool_addr,
                    zero_for_one,
                    amount_in,
                )
                .await?;
                comparisons += 1;
                if local != onchain {
                    mismatches += 1;
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr} block {block}: exactIn {zero_for_one} {amount_in} local={local} onchain={onchain}"
                        ));
                    }
                }
            }

            for (zero_for_one, amount_out) in [(true, unit1), (false, unit0 / 100u128)] {
                let (token_in, token_out) = if zero_for_one {
                    (token0, token1)
                } else {
                    (token1, token0)
                };
                let mut local_pool = pool.clone();
                let local = match swap_exact_out_mut(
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
                                "{pool_addr} block {block}: exactOut {zero_for_one} {amount_out}: {e}"
                            ));
                        }
                        continue;
                    }
                };
                let (q_in, q_out) = quoter_exact_out(
                    &provider,
                    &snapshot,
                    block,
                    pool_addr,
                    zero_for_one,
                    amount_out,
                )
                .await?;
                comparisons += 1;
                if local.amount_in_effective != q_in || local.amount_out != q_out {
                    mismatches += 1;
                    if failures.len() < 20 {
                        failures.push(format!(
                            "{pool_addr} block {block}: exactOut {zero_for_one} {amount_out} localIn={} localOut={} qIn={q_in} qOut={q_out}",
                            local.amount_in_effective, local.amount_out
                        ));
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(sample_secs)).await;
    }

    println!(
        "metric live drift: elapsed_s={} snapshots={} pools_checked={} comparisons={} mismatches={} uncovered={} quote_errors={}",
        start.elapsed().as_secs(),
        snapshots,
        pools_checked,
        comparisons,
        mismatches,
        uncovered,
        quote_errors
    );
    if !failures.is_empty() {
        println!("first failures:\n{}", failures.join("\n"));
    }
    assert_eq!(mismatches, 0, "Metric live drift mismatches: {mismatches}");
    assert_eq!(
        quote_errors, 0,
        "Metric live drift quote errors: {quote_errors}"
    );
    assert!(comparisons > 0, "Metric live drift compared no quotes");
    Ok(())
}
