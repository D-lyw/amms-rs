//! Fermi PropAMM 当前部署 + Titan v2 实时 WS 长跑验证。
//!
//! 默认 `#[ignore]`，手动运行：
//!   `ETHEREUM_PROVIDER=<mainnet-rpc> FERMI_WS_VERIFY_SECS=600 \
//!    cargo test --test fermi_prop ws_live_verify -- --ignored --nocapture`
//!
//! 环境变量：
//! - `ETHEREUM_PROVIDER` / `ETHEREUM_RPC_URL`：Ethereum 主网 RPC（初始化 8 个池、采样时读链上状态）；
//! - `FERMI_WS_VERIFY_SECS`：运行秒数（默认 600，即 10 分钟）；
//! - `FERMI_WS_SAMPLE_SECS`：quote 准确率采样间隔秒数（默认 20）；
//! - `FERMI_WS_QUOTES_PER_COMBO`：每个方向/模式采样金额数（默认 3）；
//! - `TITAN_OVERRIDES_WS_URL` / `TITAN_OVERRIDES_RPC_URL`：覆盖默认 Titan v2 端点。
//!
//! 长跑会：
//! 1. 启动时按链上 `getPairs()` 初始化当前全部 active Fermi pool；
//! 2. 消费 Titan v2 WS，把每条快照应用到全部 pool 并统计 lane 更新/拒绝；
//! 3. 每 `FERMI_WS_SAMPLE_SECS` 选一个 fresh pair，刷新链上 vault/pair_params/
//!    maxOutput/last-trade 后，把当前 Titan lane 与同一 stateOverride 的链上 quote
//!    做逐位对拍。这样验证的是实时 lane/quote 逻辑；链上 ERC20 余额本身是事件
//!    账本职责，本测试在采样时用链上值对齐，避免把未订阅事件造成的 vault 漂移
//!    混入 quote 误差。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{Address, U256},
    providers::{Provider, ProviderBuilder},
};
use amms::{
    amms::{
        amm::AMM,
        fermi_prop::{
            factory::FermiPropFactory,
            fermi_oracle_meta_slot, fermi_oracle_price_slot,
            titan::apply_titan_snapshot,
            types::IFermiEngine,
            FermiPropPool,
        },
    },
    state_space::titan_stream::{
        subscribe_overrides_stream, TitanQuoteStreamConfig, TitanVenue, DEFAULT_OVERRIDES_RPC_URL,
        DEFAULT_OVERRIDES_WS_URL,
    },
};
use futures::StreamExt;
use tracing::info;

use crate::common::rpc::provider_url;
use crate::live_helpers::{
    compare_pool_quotes, refresh_chain_quote_state, state_override_from_titan_venue,
};

#[derive(Default)]
struct Stats {
    snapshots: u64,
    fermi_snapshots: u64,
    venues_seen: u64,
    fermi_venue_updates: u64,
    lanes_applied: u64,
    sequence_drops: u64,
    stale_rejected: u64,
    parse_errors: u64,
    idle_timeouts: u64,
    stream_restarts: u64,
    samples: u64,
    sample_skips: u64,
    quotes_checked: u64,
    quote_mismatches: u64,
    lane_mismatches: u64,
    stale_lane_pairs: u64,
    first_quote_failures: Vec<String>,
}

/// 取当前 pool 在 venue oracle stateDiff 中的 price/meta words。
fn venue_words(venue: &TitanVenue, pool: &FermiPropPool) -> Option<(Option<U256>, Option<U256>)> {
    let account = venue.accounts.get(&pool.oracle_address)?;
    let price_slot = fermi_oracle_price_slot(pool.token_a, pool.token_b);
    let meta_slot = fermi_oracle_meta_slot(pool.token_a, pool.token_b);
    let price = account.state_diff.get(&price_slot).copied();
    let meta = account.state_diff.get(&meta_slot).copied();
    if price.is_none() && meta.is_none() {
        None
    } else {
        Some((price, meta))
    }
}

fn meta_update_block(meta: U256) -> u64 {
    (meta & U256::from(u64::MAX)).to::<u64>()
}

fn lane_fresh(meta: Option<U256>, block: u64) -> bool {
    meta.map(|m| meta_update_block(m) == block).unwrap_or(false)
}

fn expected_lane_matches(pool: &FermiPropPool, price: Option<U256>, meta: Option<U256>) -> bool {
    if let Some(price) = price {
        if pool.lane.fair_price_e8 != (price & U256::from(u64::MAX)).to::<u64>() {
            return false;
        }
    }
    if let Some(meta) = meta {
        if pool.lane.update_block != meta_update_block(meta) {
            return false;
        }
        if pool.lane.a != ((meta >> U256::from(64)) & U256::from(u64::MAX)).to::<u64>() {
            return false;
        }
        if pool.lane.b
            != ((meta >> U256::from(192)) & U256::from(u64::MAX)).to::<u64>() as u16
        {
            return false;
        }
    }
    true
}

/// 从当前 Fermi venue 选择一个 fresh pair，做一次实时 lane/quote 链上对拍。
async fn sample_live_quote<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    fallback_block: Option<u64>,
    pools: &mut [FermiPropPool],
    sample_counts: &mut HashMap<Address, usize>,
    stats: &mut Stats,
    per_combo: usize,
) -> eyre::Result<()> {
    let Some(block) = venue.block_number.or(fallback_block) else {
        stats.sample_skips += 1;
        return Ok(());
    };
    let head = provider.get_block_number().await?;
    if head < block {
        stats.sample_skips += 1;
        return Ok(());
    }

    let mut fresh_indices = Vec::new();
    let mut lane_mismatches = 0u64;
    let mut stale_lane_pairs = 0u64;
    for (i, pool) in pools.iter().enumerate() {
        let Some((price, meta)) = venue_words(venue, pool) else {
            continue;
        };
        if !lane_fresh(meta, block) {
            stale_lane_pairs += 1;
            continue;
        }
        if !expected_lane_matches(pool, price, meta) {
            lane_mismatches += 1;
            continue;
        }
        fresh_indices.push(i);
    }
    stats.stale_lane_pairs += stale_lane_pairs;
    stats.lane_mismatches += lane_mismatches;
    if lane_mismatches > 0 {
        info!(
            block,
            lane_mismatches,
            "fermi ws: local lane differs from fresh Titan lane"
        );
    }
    let Some(idx) = fresh_indices
        .iter()
        .copied()
        .min_by_key(|&i| {
            sample_counts
                .get(&pools[i].virtual_address)
                .copied()
                .unwrap_or(0)
        })
    else {
        stats.sample_skips += 1;
        return Ok(());
    };

    let pool = &mut pools[idx];
    let pair = pool.virtual_address;
    *sample_counts.entry(pair).or_insert(0) += 1;
    let block_id = BlockId::from(block);
    if let Err(e) = refresh_chain_quote_state(provider, pool, block_id, block).await {
        stats.sample_skips += 1;
        info!(pair = %pair, block, error = %e, "fermi ws: chain state refresh failed");
        return Ok(());
    }
    // 本次模拟固定在该 Titan lane 的 block；生产中的 head task 会用同一链头更新。
    pool.observe_target_block(block);

    let overrides = state_override_from_titan_venue(venue);
    match compare_pool_quotes(provider, pool, block_id, &overrides, per_combo).await {
        Ok((checked, failures)) => {
            stats.samples += 1;
            stats.quotes_checked += checked as u64;
            stats.quote_mismatches += failures.len() as u64;
            for failure in &failures {
                if stats.first_quote_failures.len() < 10 {
                    stats.first_quote_failures.push(failure.clone());
                }
                info!(pair = %pair, block, "{failure}");
            }
            info!(
                pair = %pair,
                block,
                checked,
                failures = failures.len(),
                "fermi ws quote sample"
            );
        }
        Err(e) => {
            stats.sample_skips += 1;
            info!(pair = %pair, block, error = %e, "fermi ws: quote comparison failed");
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_fermi_prop_ws_live_v2() -> eyre::Result<()> {
    let secs: u64 = std::env::var("FERMI_WS_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let sample_secs: u64 = std::env::var("FERMI_WS_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let per_combo: usize = std::env::var("FERMI_WS_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let ws_url = std::env::var("TITAN_OVERRIDES_WS_URL")
        .unwrap_or_else(|_| DEFAULT_OVERRIDES_WS_URL.to_string());
    let rpc_url = std::env::var("TITAN_OVERRIDES_RPC_URL")
        .unwrap_or_else(|_| DEFAULT_OVERRIDES_RPC_URL.to_string());
    let Some(eth_rpc_url) = provider_url() else {
        return Err(eyre::eyre!(
            "ETHEREUM_PROVIDER/ETHEREUM_RPC_URL is required for live quote accuracy sampling"
        ));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let factory = FermiPropFactory::new_default(1, 0);

    // 启动时初始化当前全部 active pair；后续采样复用这些池的 pair 参数和 Chain 状态。
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);
    let oracle = IFermiEngine::new(factory.deployment.oracle, eth_provider.clone());
    let pairs = oracle.getPairs().block(start_block_id).call().await?;
    assert_eq!(pairs.len(), 8, "current Fermi Oracle must expose 8 pairs");
    let skeletons: Vec<AMM> = pairs
        .iter()
        .cloned()
        .map(|pair| AMM::FermiPropPool(factory.skeleton(pair, 0)))
        .collect();
    let initialized =
        FermiPropPool::init_batch::<Ethereum, _>(skeletons, start_block_id, eth_provider.clone())
            .await?;
    let mut pools: Vec<FermiPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::FermiPropPool(pool) => Some(pool),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 8, "all Fermi pools must initialize");
    let router = factory.deployment.router;
    let config = TitanQuoteStreamConfig::new(ws_url, rpc_url);
    let mut stream = Box::pin(subscribe_overrides_stream(config.clone()));

    let mut stats = Stats::default();
    let mut sample_counts: HashMap<Address, usize> = HashMap::new();
    let mut last_fermi_venue: Option<(TitanVenue, Option<u64>)> = None;
    let mut new_fermi_since_sample = false;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_sample = Instant::now();

    while Instant::now() < deadline {
        let item = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
        match item {
            Ok(Some(Ok(snapshot))) => {
                stats.snapshots += 1;
                stats.venues_seen += snapshot.venues.len() as u64;
                let fermi_venues: Vec<_> = snapshot
                    .venues
                    .iter()
                    .filter(|venue| venue.quote_address == router)
                    .collect();
                if !fermi_venues.is_empty() {
                    stats.fermi_snapshots += 1;
                    stats.fermi_venue_updates += fermi_venues.len() as u64;
                    if let Some(venue) = fermi_venues.first() {
                        let block = venue.block_number.or(snapshot.block_number);
                        last_fermi_venue = Some(((*venue).clone(), block));
                        new_fermi_since_sample = true;
                    }
                }
                for pool in &mut pools {
                    let outcome = apply_titan_snapshot(pool, &snapshot);
                    stats.lanes_applied += outcome.lanes_applied as u64;
                    stats.sequence_drops += outcome.sequence_drops as u64;
                    stats.stale_rejected += outcome.stale_rejected as u64;
                }
            }
            Ok(Some(Err(e))) => {
                stats.parse_errors += 1;
                info!(error = %e, "fermi ws: stream item error");
            }
            Ok(None) => {
                stats.stream_restarts += 1;
                info!("fermi ws: stream ended, reconnecting");
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {
                stats.idle_timeouts += 1;
            }
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            if new_fermi_since_sample {
                if let Some((venue, fallback_block)) = last_fermi_venue.as_ref() {
                    if let Err(e) = sample_live_quote(
                        &eth_provider,
                        venue,
                        *fallback_block,
                        &mut pools,
                        &mut sample_counts,
                        &mut stats,
                        per_combo,
                    )
                    .await
                    {
                        stats.sample_skips += 1;
                        info!(error = %e, "fermi ws: live quote sample error");
                    }
                }
                new_fermi_since_sample = false;
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            info!(
                snapshots = stats.snapshots,
                fermi_snapshots = stats.fermi_snapshots,
                lanes_applied = stats.lanes_applied,
                sequence_drops = stats.sequence_drops,
                stale_rejected = stats.stale_rejected,
                samples = stats.samples,
                quotes_checked = stats.quotes_checked,
                quote_mismatches = stats.quote_mismatches,
                lane_mismatches = stats.lane_mismatches,
                "fermi ws v2 progress"
            );
            last_print = Instant::now();
        }
    }

    let mut coverage: Vec<String> = pools
        .iter()
        .map(|pool| {
            format!(
                "{}={}",
                pool.virtual_address,
                sample_counts
                    .get(&pool.virtual_address)
                    .copied()
                    .unwrap_or(0)
            )
        })
        .collect();
    coverage.sort();
    info!(
        snapshots = stats.snapshots,
        fermi_snapshots = stats.fermi_snapshots,
        venues_seen = stats.venues_seen,
        fermi_venue_updates = stats.fermi_venue_updates,
        lanes_applied = stats.lanes_applied,
        sequence_drops = stats.sequence_drops,
        stale_rejected = stats.stale_rejected,
        parse_errors = stats.parse_errors,
        idle_timeouts = stats.idle_timeouts,
        stream_restarts = stats.stream_restarts,
        samples = stats.samples,
        sample_skips = stats.sample_skips,
        quotes_checked = stats.quotes_checked,
        quote_mismatches = stats.quote_mismatches,
        lane_mismatches = stats.lane_mismatches,
        stale_lane_pairs = stats.stale_lane_pairs,
        "fermi ws v2 final stats"
    );
    println!(
        "fermi ws v2 final: snapshots={} fermi_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} parse_errors={} idle_timeouts={} stream_restarts={} samples={} sample_skips={} quotes_checked={} quote_mismatches={} lane_mismatches={} stale_lane_pairs={}",
        stats.snapshots,
        stats.fermi_snapshots,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.parse_errors,
        stats.idle_timeouts,
        stats.stream_restarts,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.quote_mismatches,
        stats.lane_mismatches,
        stats.stale_lane_pairs
    );
    println!("fermi ws v2 pair sample coverage: {}", coverage.join(" "));
    for failure in &stats.first_quote_failures {
        println!("fermi ws v2 first failure: {failure}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(stats.fermi_snapshots > 0, "no Fermi venue snapshots received");
    assert!(stats.lanes_applied > 0, "no Fermi lane applied");
    assert_eq!(stats.lane_mismatches, 0, "local lane != fresh Titan lane");
    assert!(stats.samples > 0, "no live quote samples completed");
    assert!(stats.quotes_checked > 0, "no live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "live quote mismatches found");
    Ok(())
}
