//! Stelaxis PropAMM 主网 Titan v2 实时 WS 长跑验证。
//!
//! 默认 `#[ignore]`，手动运行：
//! ```
//! ETHEREUM_PROVIDER=<mainnet-rpc> STELAXIS_WS_VERIFY_SECS=600 \
//!   cargo test --test stelaxis_prop ws_live_verify -- --ignored --nocapture
//! ```
//!
//! 环境变量：
//! - `ETHEREUM_PROVIDER` / `ETHEREUM_RPC_URL`：Ethereum 主网 RPC；
//! - `STELAXIS_WS_VERIFY_SECS`：运行秒数（默认 600）；
//! - `STELAXIS_WS_SAMPLE_SECS`：采样间隔（默认 20 秒）；
//! - `STELAXIS_WS_QUOTES_PER_COMBO`：每个方向/模式采样金额数（默认 3）；
//! - `TITAN_OVERRIDES_WS_URL` / `TITAN_OVERRIDES_RPC_URL`：覆盖 Titan v2 端点。
//!
//! 长跑流程：
//! 1. 用 `getPairs()/pair(i)` 初始化全部 5 个 Stelaxis pool；
//! 2. 消费 Titan v2 WS，把每条快照应用到全部 pool（stateDiff → lane）；
//! 3. 每条快照的 `blockNumber` 已上链后，取该 venue 的 `stateOverride`
//!    在原块上 `eth_call quote/quoteExactOut`，与本地同方向/同金额逐位对拍；
//! 4. 统计 lanes_applied / sequence_drops / stale_rejected 与 quote 漂移。
//!
//! 关键点：采样只在 `head >= venue.blockNumber` 后进行（即该块已经可被
//! eth_call 读取；Titan blockNumber 是待出块 N+1，不是 latest）。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockId,
    network::{Ethereum, TransactionBuilder},
    primitives::{map::B256HashMap, Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    },
    sol,
    sol_types::SolCall,
};
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
};
use amms::propamms::stelaxis_prop::{
            decode_stelaxis_lane, stelaxis_block_time, stelaxis_lane_slot,
            titan::apply_titan_snapshot, StelaxisPropPool, STELAXIS_VENUE_ADDRESS,
        };
use amms::state_space::titan_stream::{
        subscribe_overrides_stream, TitanQuoteStreamConfig, TitanVenue, DEFAULT_OVERRIDES_RPC_URL,
        DEFAULT_OVERRIDES_WS_URL,
    };
use futures::StreamExt;
use tracing::info;

use crate::common::rpc::provider_url;

sol! {
    interface IStelaxisQuoterLive {
        function quote(address tokenIn, address tokenOut, uint256 amountIn)
            external
            view
            returns (uint256);
        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut)
            external
            view
            returns (uint256);
    }
}

#[derive(Default)]
struct Stats {
    snapshots: u64,
    stelaxis_snapshots: u64,
    venues_seen: u64,
    venue_updates: u64,
    lanes_applied: u64,
    sequence_drops: u64,
    stale_rejected: u64,
    malformed_rejected: u64,
    parse_errors: u64,
    idle_timeouts: u64,
    stream_restarts: u64,
    samples: u64,
    sample_skips: u64,
    quotes_checked: u64,
    quote_mismatches: u64,
    lane_mismatches: u64,
    first_quote_failures: Vec<String>,
}

fn state_override_from_titan_venue(venue: &TitanVenue) -> StateOverride {
    let mut overrides = StateOverride::default();
    for (address, account) in &venue.accounts {
        let state = if account.state.is_empty() {
            None
        } else {
            let mut map = B256HashMap::default();
            for (slot, value) in &account.state {
                map.insert(*slot, B256::from(value.to_be_bytes::<32>()));
            }
            Some(map)
        };
        let state_diff = if account.state_diff.is_empty() {
            None
        } else {
            let mut map = B256HashMap::default();
            for (slot, value) in &account.state_diff {
                map.insert(*slot, B256::from(value.to_be_bytes::<32>()));
            }
            Some(map)
        };
        let code = account.code.as_ref().and_then(|raw| {
            alloy::hex::decode(raw.trim_start_matches("0x"))
                .ok()
                .map(Bytes::from)
        });
        overrides.insert(
            *address,
            AccountOverride {
                balance: account.balance,
                nonce: account.nonce,
                code,
                state,
                state_diff,
                ..Default::default()
            },
        );
    }
    overrides
}

fn slot_plus_one(slot: B256) -> B256 {
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    B256::from(out)
}

fn venue_lane_words(venue: &TitanVenue, pool: &StelaxisPropPool) -> Option<(U256, U256)> {
    let account = venue.accounts.get(&pool.registry)?;
    let base = stelaxis_lane_slot(pool.oracle, pool.lane_index as u64);
    let w0 = account.state_diff.get(&base).copied()?;
    let w1 = account.state_diff.get(&slot_plus_one(base)).copied()?;
    Some((w0, w1))
}

fn lane_matches_pool(venue: &TitanVenue, pool: &StelaxisPropPool) -> bool {
    let Some((w0, w1)) = venue_lane_words(venue, pool) else {
        return false;
    };
    let Some(lane) = decode_stelaxis_lane(w0, w1) else {
        return false;
    };
    lane.anchor == pool.anchor
        && lane.block_tag == pool.block_tag
        && lane.update_timestamp == pool.update_timestamp
        && lane.sell_levels == pool.sell_levels
        && lane.buy_levels == pool.buy_levels
}

fn denom(pool: &StelaxisPropPool) -> U256 {
    U256::from(10u8).pow(U256::from(pool.decimals0))
}

fn depth_in(pool: &StelaxisPropPool, zero_for_one: bool) -> U256 {
    let a = U256::from(pool.price_scale);
    let b = U256::from(pool.size_unit);
    let d = denom(pool);
    if zero_for_one {
        pool.sell_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| U256::from(l.size) * b)
            .sum()
    } else {
        pool.buy_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| {
                let out = U256::from(l.size) * b;
                let price = (U256::from(pool.anchor) + U256::from(l.discount)) * a;
                out * price / d
            })
            .sum()
    }
}

fn depth_out(pool: &StelaxisPropPool, zero_for_one: bool) -> U256 {
    let a = U256::from(pool.price_scale);
    let b = U256::from(pool.size_unit);
    let d = denom(pool);
    if zero_for_one {
        pool.sell_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| {
                let inp = U256::from(l.size) * b;
                let price = (U256::from(pool.anchor) - U256::from(l.discount)) * a;
                inp * price / d
            })
            .sum()
    } else {
        pool.buy_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| U256::from(l.size) * b)
            .sum()
    }
}

fn sample_amounts(depth: U256, per_combo: usize) -> Vec<U256> {
    if depth.is_zero() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for n in 1..=per_combo.min(4) as u64 {
        let denom = (per_combo.min(4) as u64 + 1) as u64;
        let a = depth * U256::from(n) / U256::from(denom);
        if !a.is_zero() {
            out.push(a);
        }
    }
    out
}

async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    venue: Address,
    token_in: Address,
    token_out: Address,
    amount: U256,
    exact_out: bool,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data: Bytes = if exact_out {
        IStelaxisQuoterLive::quoteExactOutCall {
            tokenIn: token_in,
            tokenOut: token_out,
            amountOut: amount,
        }
        .abi_encode()
        .into()
    } else {
        IStelaxisQuoterLive::quoteCall {
            tokenIn: token_in,
            tokenOut: token_out,
            amountIn: amount,
        }
        .abi_encode()
        .into()
    };
    let tx = TransactionRequest::default()
        .with_to(venue)
        .with_input(data);
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await
        .map_err(|e| e.to_string())?;
    if out.len() < 32 {
        return Err(format!("short return: {out:?}"));
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn sample_live_quote<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    fallback_block: Option<u64>,
    pools: &mut [StelaxisPropPool],
    sample_counts: &mut HashMap<Address, usize>,
    stats: &mut Stats,
    per_combo: usize,
) -> eyre::Result<()> {
    let Some(block) = venue.block_number.or(fallback_block) else {
        stats.sample_skips += 1;
        return Ok(());
    };
    let Some(slot) = venue.slot else {
        stats.sample_skips += 1;
        return Ok(());
    };
    let head = provider.get_block_number().await?;
    // Titan blockNumber 是待出块（N+1）：等它真的出块后，才能带着它的
    // stateOverride 在 block.timestamp == updateTimestamp 的块上做 eth_call。
    if head < block {
        stats.sample_skips += 1;
        return Ok(());
    }
    let block_time = stelaxis_block_time(slot);

    let mut fresh_indices = Vec::new();
    for (i, pool) in pools.iter().enumerate() {
        if !lane_matches_pool(venue, pool) {
            stats.lane_mismatches += 1;
            continue;
        }
        if pool.update_timestamp != block_time {
            stats.sample_skips += 1;
            continue;
        }
        fresh_indices.push(i);
    }
    let Some(idx) = fresh_indices.iter().copied().min_by_key(|&i| {
        sample_counts
            .get(&pools[i].virtual_address)
            .copied()
            .unwrap_or(0)
    }) else {
        stats.sample_skips += 1;
        return Ok(());
    };

    let pool = &mut pools[idx];
    let pair = pool.virtual_address;
    *sample_counts.entry(pair).or_insert(0) += 1;
    pool.observe_target_block(block);
    if !pool.lane_is_fresh_at(block_time) {
        stats.sample_skips += 1;
        return Ok(());
    }

    let block_id = BlockId::from(block);
    // 极少数 slot 会 missed / 实际块 timestamp 与 Titan slot 推算不同；
    // 这种块上链上 quote 会 StaleBook，不是本地模型错，直接算 skip。
    if let Some(header_ts) = provider
        .get_block(block_id)
        .await?
        .map(|b| b.header.timestamp)
    {
        if header_ts != block_time {
            stats.sample_skips += 1;
            return Ok(());
        }
    }
    let mut overrides = state_override_from_titan_venue(venue);
    // 同 mainnet_sync_drift：采样的是“下一块”的 quote，必须屏蔽 oracle
    // per-lane slot `4+laneIndex` 里的同块已消耗量；否则采样若等到该块
    // 有真实成交后再查，链上会把同块用量从容量里扣掉，造成假漂移。
    let oracle_account = overrides
        .entry(pool.oracle)
        .or_insert_with(AccountOverride::default);
    let state_diff = oracle_account
        .state_diff
        .get_or_insert_with(B256HashMap::default);
    for lane in 0..5u64 {
        state_diff.insert(B256::from(U256::from(4u64 + lane)), B256::ZERO);
    }
    for zero_for_one in [true, false] {
        let (token_in, token_out) = if zero_for_one {
            (pool.token0, pool.token1)
        } else {
            (pool.token1, pool.token0)
        };
        for amt in sample_amounts(depth_in(pool, zero_for_one), per_combo) {
            let local = pool.quote_exact_in(token_in, token_out, amt);
            let chain = chain_quote(
                provider,
                pool.venue,
                token_in,
                token_out,
                amt,
                false,
                block_id,
                overrides.clone(),
            )
            .await;
            match (local, chain) {
                (Some(l), Ok(c)) => {
                    stats.quotes_checked += 1;
                    if l != c {
                        stats.quote_mismatches += 1;
                        if stats.first_quote_failures.len() < 10 {
                            stats.first_quote_failures.push(format!(
                                "exact-in lane={} dir={zero_for_one} amt={amt} block={block} slot={slot:?} local={l} chain={c}",
                                pool.lane_index
                            ));
                        }
                    }
                }
                (None, Err(_)) => {}
                other => {
                    stats.quote_mismatches += 1;
                    if stats.first_quote_failures.len() < 10 {
                        stats.first_quote_failures.push(format!(
                            "exact-in option mismatch lane={} dir={zero_for_one} amt={amt} block={block} slot={slot:?}: {other:?}",
                            pool.lane_index
                        ));
                    }
                }
            }
        }
        for amt in sample_amounts(depth_out(pool, zero_for_one), per_combo) {
            let local = pool.quote_exact_out(token_in, token_out, amt);
            let chain = chain_quote(
                provider,
                pool.venue,
                token_in,
                token_out,
                amt,
                true,
                block_id,
                overrides.clone(),
            )
            .await;
            match (local, chain) {
                (Some(l), Ok(c)) => {
                    stats.quotes_checked += 1;
                    if l != c {
                        stats.quote_mismatches += 1;
                        if stats.first_quote_failures.len() < 10 {
                            stats.first_quote_failures.push(format!(
                                "exact-out lane={} dir={zero_for_one} amt={amt} block={block} slot={slot:?} local={l} chain={c}",
                                pool.lane_index
                            ));
                        }
                    }
                }
                (None, Err(_)) => {}
                other => {
                    stats.quote_mismatches += 1;
                    if stats.first_quote_failures.len() < 10 {
                        stats.first_quote_failures.push(format!(
                            "exact-out option mismatch lane={} dir={zero_for_one} amt={amt} block={block} slot={slot:?}: {other:?}",
                            pool.lane_index
                        ));
                    }
                }
            }
        }
    }
    stats.samples += 1;
    println!("stelaxis ws sample pair={pair} block={block} slot={slot:?}");
    info!(pair = %pair, block, "stelaxis ws quote sample");
    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_stelaxis_prop_ws_live() -> eyre::Result<()> {
    let secs: u64 = std::env::var("STELAXIS_WS_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let sample_secs: u64 = std::env::var("STELAXIS_WS_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let per_combo: usize = std::env::var("STELAXIS_WS_QUOTES_PER_COMBO")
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
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);
    // 生产路径：loader 用 new(venue, token0, token1) 构造，with_amms 的运行时
    // Variant::init_batch 补齐 oracle/registry/laneIndex/levels/outflow。
    let weth = alloy::primitives::address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = alloy::primitives::address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = alloy::primitives::address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let wbtc = alloy::primitives::address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let amms = [
        (weth, usdc),
        (weth, usdt),
        (wbtc, usdc),
        (wbtc, usdt),
        (usdc, usdt),
    ]
    .into_iter()
    .map(|(token0, token1)| {
        AMM::StelaxisPropPool(StelaxisPropPool::new(
            STELAXIS_VENUE_ADDRESS,
            token0,
            token1,
        ))
    })
    .collect();
    let initialized = Variant::StelaxisPropPool
        .init_batch::<Ethereum, _>(amms, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<StelaxisPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::StelaxisPropPool(pool) => Some(pool),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 5, "all Stelaxis pools must initialize");

    let config = TitanQuoteStreamConfig::new(ws_url, rpc_url);
    let mut stream = Box::pin(subscribe_overrides_stream(config.clone()));

    let mut stats = Stats::default();
    let mut sample_counts: HashMap<Address, usize> = HashMap::new();
    let mut last_stelaxis_venue: Option<(TitanVenue, Option<u64>)> = None;
    let mut new_since_sample = false;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_sample = Instant::now();

    while Instant::now() < deadline {
        let item = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
        match item {
            Ok(Some(Ok(snapshot))) => {
                stats.snapshots += 1;
                stats.venues_seen += snapshot.venues.len() as u64;
                for venue in snapshot
                    .venues
                    .iter()
                    .filter(|v| v.quote_address == STELAXIS_VENUE_ADDRESS)
                {
                    stats.stelaxis_snapshots += 1;
                    stats.venue_updates += 1;
                    let block = venue.block_number.or(snapshot.block_number);
                    last_stelaxis_venue = Some((venue.clone(), block));
                    new_since_sample = true;
                }
                for pool in &mut pools {
                    let outcome = apply_titan_snapshot(pool, &snapshot);
                    stats.lanes_applied += outcome.lanes_applied as u64;
                    stats.sequence_drops += outcome.sequence_drops as u64;
                    stats.stale_rejected += outcome.stale_rejected as u64;
                    stats.malformed_rejected += outcome.malformed_rejected as u64;
                }
            }
            Ok(Some(Err(e))) => {
                stats.parse_errors += 1;
                info!(error = %e, "stelaxis ws: stream item error");
            }
            Ok(None) => {
                stats.stream_restarts += 1;
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {
                stats.idle_timeouts += 1;
            }
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            if new_since_sample {
                if let Some((venue, fallback_block)) = last_stelaxis_venue.as_ref() {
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
                        info!(error = %e, "stelaxis ws: live quote sample error");
                    }
                }
                new_since_sample = false;
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            info!(
                snapshots = stats.snapshots,
                stelaxis_snapshots = stats.stelaxis_snapshots,
                lanes_applied = stats.lanes_applied,
                sequence_drops = stats.sequence_drops,
                stale_rejected = stats.stale_rejected,
                malformed_rejected = stats.malformed_rejected,
                samples = stats.samples,
                quotes_checked = stats.quotes_checked,
                quote_mismatches = stats.quote_mismatches,
                lane_mismatches = stats.lane_mismatches,
                "stelaxis ws live progress"
            );
            last_print = Instant::now();
        }
    }

    info!(
        snapshots = stats.snapshots,
        stelaxis_snapshots = stats.stelaxis_snapshots,
        venues_seen = stats.venues_seen,
        venue_updates = stats.venue_updates,
        lanes_applied = stats.lanes_applied,
        sequence_drops = stats.sequence_drops,
        stale_rejected = stats.stale_rejected,
        malformed_rejected = stats.malformed_rejected,
        parse_errors = stats.parse_errors,
        idle_timeouts = stats.idle_timeouts,
        stream_restarts = stats.stream_restarts,
        samples = stats.samples,
        sample_skips = stats.sample_skips,
        quotes_checked = stats.quotes_checked,
        quote_mismatches = stats.quote_mismatches,
        lane_mismatches = stats.lane_mismatches,
        "stelaxis ws live final stats"
    );
    println!(
        "stelaxis ws live final: snapshots={} stelaxis_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} samples={} sample_skips={} quotes_checked={} quote_mismatches={} lane_mismatches={}",
        stats.snapshots,
        stats.stelaxis_snapshots,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.quote_mismatches,
        stats.lane_mismatches
    );
    for failure in &stats.first_quote_failures {
        println!("stelaxis ws first failure: {failure}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(
        stats.stelaxis_snapshots > 0,
        "no Stelaxis venue snapshots received"
    );
    assert!(stats.lanes_applied > 0, "no Stelaxis lane applied");
    assert_eq!(stats.lane_mismatches, 0, "local lane != fresh Titan lane");
    assert!(stats.samples > 0, "no live quote samples completed");
    assert!(stats.quotes_checked > 0, "no live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "live quote mismatches found");
    Ok(())
}
