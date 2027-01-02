//! Metric propAMM 链上 provider/oracle 对账探针。
//!
//! 这个探针**不使用 Titan 快照**：init 池后直接调用
//! `sync_services::reconcile_metric_pools_once`，验证仅靠 canonical 链上状态
//! 也能填充 oracle 读数 / priceGuard / target_block_time 并产出本地 quote。
//!
//! 用法：
//! `ETH_RPC_URL=... cargo run --example metric_prop_reconcile_probe -- [pool]`

use std::sync::atomic::Ordering;
use std::sync::Arc;

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{Address, U256},
    providers::{Provider, ProviderBuilder},
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::propamms::metric_prop::{quote::quote_for_pool, MetricPropPool};
use amms::state_space::{sync_services::reconcile_metric_pools_once, StateSpace};
use tokio::sync::RwLock;

#[tokio::main]
async fn main() -> eyre::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(true)
        .init();

    let rpc_url = std::env::var("ETH_RPC_URL")
        .or_else(|_| std::env::var("ETHEREUM_RPC_URL"))
        .unwrap_or_else(|_| "https://ethereum.publicnode.com".into());
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

    let pool_addr: Address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "0x2639728C2d03f382ef864CE8Af77A70A41956C6c".into())
        .parse()?;

    let block = provider.get_block_number().await?;
    let block_id = BlockId::Number(block.into());
    println!("pool={pool_addr} chain_block={block}");

    let pool = MetricPropPool::new(pool_addr)
        .init(block_id, provider.clone())
        .await?;
    println!(
        "init: provider_supported={} oracle_readings={} target_block_time={} provider_config_block={} oracle_guard_block={}",
        pool.provider.model.is_supported(),
        pool.oracle_readings.len(),
        pool.target_block_time,
        pool.provider_config_block,
        pool.oracle_guard_block,
    );

    let state = Arc::new(RwLock::new(StateSpace::default()));
    {
        let mut guard = state.write().await;
        guard.realtime_head.store(block, Ordering::Relaxed);
        guard.insert_amm(AMM::MetricPropPool(pool));
    }

    let stats = reconcile_metric_pools_once::<Ethereum, _>(&state, &provider).await?;
    println!(
        "reconcile: pools={} provider_refreshes={} provider_changes={} oracle_changes={} guard_changes={} paused_changes={} target_time_advances={} errors={}",
        stats.pools,
        stats.provider_refreshes,
        stats.provider_changes,
        stats.oracle_reading_changes,
        stats.guard_changes,
        stats.paused_changes,
        stats.target_block_time_advances,
        stats.errors,
    );

    let guard = state.read().await;
    let Some(AMM::MetricPropPool(pool)) = guard.get(&pool_addr) else {
        eyre::bail!("pool disappeared");
    };
    println!(
        "after: oracle_readings={} guards={} target_block_time={} last_synced_block={}",
        pool.oracle_readings.len(),
        pool.oracle_guards.len(),
        pool.target_block_time,
        pool.last_synced_block,
    );
    for (feed, reading) in &pool.oracle_readings {
        println!(
            "reading feed={feed} price={} spread0={} ts_ms={}",
            reading.price_e8, reading.spread0, reading.timestamp_ms
        );
    }
    if let amms::propamms::metric_prop::MetricPriceProviderModel::AnchoredPriceProvider(c) =
        &pool.provider.model
    {
        println!(
            "anchor: base_feed={} base_max_staleness={} quote_feed={} quote_max_staleness={} mutable={}",
            c.base_feed_id, c.base_max_staleness, c.quote_feed_id, c.quote_max_staleness, c.mutable_params
        );
    }
    match quote_for_pool(pool) {
        Ok(quote) => println!(
            "local quote: bid={} ask={} ref={}",
            quote.bid, quote.ask, quote.reference
        ),
        Err(e) => println!(
            "local quote ERROR (expected if the canonical-block source feed is stale): {e}"
        ),
    }
    let amount = U256::from(1_000_000_000_000_000_000u128);
    match pool.simulate_swap(pool.token0(), pool.token1(), amount) {
        Ok(out) => println!("local simulate_swap 1 token0 -> token1: amount_out={out}"),
        Err(e) => println!("local simulate_swap ERROR: {e}"),
    }

    Ok(())
}
