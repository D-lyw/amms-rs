//! Kipseli PropAMM 主网 Titan v2 实时 WS 漂移验证。
//!
//! 手动运行（默认 300 秒）：
//! ```text
//! ETHEREUM_PROVIDER=<mainnet-rpc> KIPSELI_LIVE_VERIFY_SECS=300 \
//!   cargo test --test kipseli_prop live_sync -- --ignored --nocapture
//! ```
//!
//! 流程：
//! 1. 通过 `KipseliPropFactory::discover` + `init_batch` 初始化全部四个 pair；
//! 2. 消费 Titan v2 WS；对每条快照应用 `apply_titan_snapshot` 到全部池；
//! 3. 等 snapshot 的 blockNumber 上链后，在 block 上带 Titan stateOverride
//!    调用 wrapper.quote，与本地 `quote_exact_in` 逐位比较；
//! 4. 汇总 snapshot/apply/drop/stale，以及四 pair × 双向的 quote mismatch。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{map::B256HashMap, Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        Filter, TransactionRequest,
    },
    sol_types::SolCall,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::kipseli_prop::{
            factory::KipseliPropFactory,
            kipseli_block_time,
            titan::apply_titan_snapshot,
            types::{IKipseliToken, IKipseliWrapper},
            KipseliPropPool, KIPSELI_ADJUSTER_ADDRESS, KIPSELI_QUOTE_ENGINE_ADDRESS,
            KIPSELI_QUOTE_WRAPPER_ADDRESS, KIPSELI_QUOTE_WRAPPER_SWAP_EVENT, KIPSELI_USDC,
            KIPSELI_VENUE_ADDRESS,
        };
use amms::state_space::titan_stream::{subscribe_overrides_stream, TitanQuoteStreamConfig, TitanVenue};
use futures::StreamExt;

use crate::common::rpc::provider_url;

#[derive(Default)]
struct Stats {
    snapshots: u64,
    kipseli_snapshots: u64,
    venues_seen: u64,
    lanes_applied: u64,
    sequence_drops: u64,
    stale_rejected: u64,
    malformed_rejected: u64,
    adjuster_logs_applied: u64,
    swapped_logs_applied: u64,
    parse_errors: u64,
    idle_timeouts: u64,
    stream_restarts: u64,
    samples: u64,
    sample_skips: u64,
    quotes_checked: u64,
    quote_mismatches: u64,
    both_none: u64,
    pair_direction_quotes: HashMap<(Address, bool), u64>,
    first_failures: Vec<String>,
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

async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    venue: Address,
    token_in: Address,
    token_out: Address,
    amount: U256,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data: Bytes = IKipseliWrapper::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
    }
    .abi_encode()
    .into();
    let tx = TransactionRequest::default()
        .to(venue)
        .from(Address::ZERO)
        .input(data.into());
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

fn amount_samples(token_in: Address, decimals: u8, per_combo: usize) -> Vec<U256> {
    let unit = U256::from(10u8).pow(U256::from(decimals));
    // Use economically meaningful sizes for both sides while keeping enough
    // headroom below Kipseli's per-base hard caps.
    let amounts = if token_in == KIPSELI_USDC {
        vec![
            unit * U256::from(100u64),
            unit * U256::from(1000u64),
            unit * U256::from(10000u64),
            unit * U256::from(50000u64),
        ]
    } else {
        vec![
            unit / U256::from(100u64),
            unit / U256::from(10u64),
            unit,
            unit * U256::from(10u64),
        ]
    };
    amounts.into_iter().take(per_combo.max(1)).collect()
}

/// Sample every pair whose lane matches this snapshot. We intentionally sample
/// all four pairs (not just one) so the live test covers all four chunks and
/// both directions over a short run.
async fn sample_live_quotes<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    pools: &mut [KipseliPropPool],
    per_combo: usize,
    adjuster_synced_block: &mut u64,
    stats: &mut Stats,
) -> eyre::Result<()> {
    let Some(block) = venue.block_number else {
        stats.sample_skips += 1;
        return Ok(());
    };
    let Some(slot) = venue.slot else {
        stats.sample_skips += 1;
        return Ok(());
    };
    let head = provider.get_block_number().await?;
    if head < block {
        stats.sample_skips += 1;
        return Ok(());
    }
    let block_time = kipseli_block_time(slot);
    let block_id = BlockId::from(block);
    let Some(header) = provider.get_block(block_id).await? else {
        stats.sample_skips += 1;
        return Ok(());
    };
    if header.header.timestamp != block_time {
        stats.sample_skips += 1;
        return Ok(());
    }

    // quoteEngine/adjuster parameters are NOT static: badPenaltyIn1M and
    // per-base slippageCurve A are changed frequently via adjuster events.
    // Mirror production log sync for all blocks that passed since the last sample.
    if *adjuster_synced_block < block {
        let from = *adjuster_synced_block + 1;
        let filter = Filter::new()
            .address(KIPSELI_ADJUSTER_ADDRESS)
            .from_block(from)
            .to_block(block);
        let logs = provider.get_logs(&filter).await?;
        for log in &logs {
            for p in pools.iter_mut() {
                p.sync(log)
                    .map_err(|e| eyre::eyre!("kipseli adjuster sync failed: {e}"))?;
            }
        }
        stats.adjuster_logs_applied += logs.len() as u64;

        // quoteWrapper swap event drives same-block used[tokenIn] (covers
        // swaps that bypass the wrapper and emit no `Swapped`; wrapper
        // `Swapped` is intentionally not synced). Vault balances in this live
        // sampler are pinned from `balanceOf(vault)` below; production uses the
        // ERC20 Transfer ledger.
        let swap_filter = Filter::new()
            .address(KIPSELI_QUOTE_WRAPPER_ADDRESS)
            .event_signature(KIPSELI_QUOTE_WRAPPER_SWAP_EVENT)
            .from_block(from)
            .to_block(block);
        let swap_logs = provider.get_logs(&swap_filter).await?;
        for log in &swap_logs {
            for p in pools.iter_mut() {
                p.sync(log)
                    .map_err(|e| eyre::eyre!("kipseli swapped sync failed: {e}"))?;
            }
        }
        stats.swapped_logs_applied += swap_logs.len() as u64;
        *adjuster_synced_block = block;
    }

    let mut candidates = Vec::new();
    for (i, pool) in pools.iter().enumerate() {
        let pair_match = venue.asset_pairs.iter().any(|p| {
            (p.token_1 == pool.token0 && p.token_2 == pool.token1)
                || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
        });
        if !pair_match
            || pool.lane_block != Some(block)
            || pool.lane_slot != Some(slot)
            || pool.lane_update_ts != block_time
        {
            continue;
        }
        candidates.push(i);
    }
    if candidates.is_empty() {
        stats.sample_skips += 1;
        return Ok(());
    }

    let overrides = state_override_from_titan_venue(venue);
    for idx in candidates {
        let p = &mut pools[idx];
        p.observe_target_block(block);
        // The venue's stateOverride only contains PUR lane state (and an EOA
        // balance/nonce); both side balances still come from the block itself.
        p.vault_balance0 = IKipseliToken::new(p.token0, provider.clone())
            .balanceOf(p.vault)
            .block(block_id)
            .call()
            .await?;
        p.vault_balance1 = IKipseliToken::new(p.token1, provider.clone())
            .balanceOf(p.vault)
            .block(block_id)
            .call()
            .await?;
        if !p.lane_is_fresh_at(block_time) {
            stats.sample_skips += 1;
            continue;
        }

        let pair = p.virtual_address;
        for token_in in [p.token0, p.token1] {
            let token_out = if token_in == p.token0 {
                p.token1
            } else {
                p.token0
            };
            let dec_in = p.token_decimals(token_in);
            for amount in amount_samples(token_in, dec_in, per_combo) {
                let local = p.quote_exact_in(token_in, token_out, amount);
                let chain = chain_quote(
                    provider,
                    KIPSELI_VENUE_ADDRESS,
                    token_in,
                    token_out,
                    amount,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local, chain) {
                    (Some(l), Ok(c)) => {
                        stats.quotes_checked += 1;
                        *stats
                            .pair_direction_quotes
                            .entry((p.base_token(), token_in == KIPSELI_USDC))
                            .or_insert(0) += 1;
                        if l != c {
                            stats.quote_mismatches += 1;
                            if stats.first_failures.len() < 10 {
                                stats.first_failures.push(format!(
                                    "pair={pair} base={} in_is_usdc={} amt={} block={block} local={l} chain={c}",
                                    p.base_token(),
                                    token_in == KIPSELI_USDC,
                                    amount
                                ));
                            }
                        }
                    }
                    (None, Err(_)) => stats.both_none += 1,
                    other => {
                        stats.quote_mismatches += 1;
                        if stats.first_failures.len() < 10 {
                            stats.first_failures.push(format!(
                                "pair={pair} base={} in_is_usdc={} amt={} block={block}: {other:?}",
                                p.base_token(),
                                token_in == KIPSELI_USDC,
                                amount
                            ));
                        }
                    }
                }
            }
        }
        stats.samples += 1;
        println!("kipseli live sample pair={pair} block={block} slot={slot}");
    }
    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_kipseli_prop_live_sync() -> eyre::Result<()> {
    let secs: u64 = std::env::var("KIPSELI_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let sample_secs: u64 = std::env::var("KIPSELI_LIVE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let per_combo: usize = std::env::var("KIPSELI_LIVE_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let Some(eth_rpc_url) = provider_url() else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);

    // Exercise production discovery (wrapper.getPairs ∪ known Titan bases).
    let factory = KipseliPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start_block_id, eth_provider.clone())
        .await?;
    let initialized = Variant::KipseliPropPool
        .init_batch::<Ethereum, _>(discovered, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<KipseliPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::KipseliPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    pools.sort_by_key(|p| p.chunk_index);
    assert_eq!(pools.len(), 4, "expected WETH/WBTC/USDT/cbBTC pairs");
    println!(
        "kipseli live: initialized {} pools at block {start_block}",
        pools.len()
    );

    let config = TitanQuoteStreamConfig::new(
        std::env::var("TITAN_OVERRIDES_WS_URL").unwrap_or_else(|_| {
            "wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2".to_string()
        }),
        std::env::var("TITAN_OVERRIDES_RPC_URL")
            .unwrap_or_else(|_| "https://eu.data.titanbuilder.xyz/data".to_string()),
    );
    let mut stream = Box::pin(subscribe_overrides_stream(config.clone()));

    let mut stats = Stats::default();
    let mut adjuster_synced_block = start_block;
    let mut last_venue: Option<TitanVenue> = None;
    let mut new_since_sample = false;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_sample = Instant::now();

    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
            Ok(Some(Ok(snapshot))) => {
                stats.snapshots += 1;
                stats.venues_seen += snapshot.venues.len() as u64;
                for venue in snapshot
                    .venues
                    .iter()
                    .filter(|v| v.quote_address == KIPSELI_QUOTE_ENGINE_ADDRESS)
                {
                    stats.kipseli_snapshots += 1;
                    last_venue = Some(venue.clone());
                    new_since_sample = true;
                }
                for pool in &mut pools {
                    let o = apply_titan_snapshot(pool, &snapshot);
                    stats.lanes_applied += o.lanes_applied as u64;
                    stats.sequence_drops += o.sequence_drops as u64;
                    stats.stale_rejected += o.stale_rejected as u64;
                    stats.malformed_rejected += o.malformed_rejected as u64;
                }
            }
            Ok(Some(Err(e))) => {
                stats.parse_errors += 1;
                eprintln!("kipseli live stream error: {e}");
            }
            Ok(None) => {
                stats.stream_restarts += 1;
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => stats.idle_timeouts += 1,
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            if new_since_sample {
                if let Some(venue) = last_venue.as_ref() {
                    if let Err(e) = sample_live_quotes(
                        &eth_provider,
                        venue,
                        &mut pools,
                        per_combo,
                        &mut adjuster_synced_block,
                        &mut stats,
                    )
                    .await
                    {
                        stats.sample_skips += 1;
                        eprintln!("kipseli live sample error: {e}");
                    }
                }
                new_since_sample = false;
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            println!(
                "kipseli live progress snapshots={} kipseli_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} adjuster_logs={} swapped_logs={} samples={} quotes_checked={} mismatches={} pair_dirs={}",
                stats.snapshots,
                stats.kipseli_snapshots,
                stats.lanes_applied,
                stats.sequence_drops,
                stats.stale_rejected,
                stats.malformed_rejected,
                stats.adjuster_logs_applied,
                stats.swapped_logs_applied,
                stats.samples,
                stats.quotes_checked,
                stats.quote_mismatches,
                stats.pair_direction_quotes.len()
            );
            last_print = Instant::now();
        }
    }

    println!(
        "kipseli live final snapshots={} kipseli_snapshots={} venues_seen={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} adjuster_logs_applied={} swapped_logs_applied={} parse_errors={} idle_timeouts={} restarts={} samples={} sample_skips={} quotes_checked={} mismatches={} both_none={} pair_dirs={}",
        stats.snapshots,
        stats.kipseli_snapshots,
        stats.venues_seen,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.adjuster_logs_applied,
        stats.swapped_logs_applied,
        stats.parse_errors,
        stats.idle_timeouts,
        stats.stream_restarts,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.quote_mismatches,
        stats.both_none,
        stats.pair_direction_quotes.len()
    );
    for f in &stats.first_failures {
        println!("kipseli live first failure: {f}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(
        stats.kipseli_snapshots > 0,
        "no Kipseli venue snapshots received"
    );
    assert!(stats.lanes_applied > 0, "no Kipseli lane applied");
    assert!(stats.samples > 0, "no Kipseli live quote samples");
    assert!(stats.quotes_checked > 0, "no Kipseli live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "Kipseli live quote mismatches");
    assert_eq!(
        stats.pair_direction_quotes.len(),
        8,
        "live run did not cover all 4 pairs × 2 directions"
    );
    for count in stats.pair_direction_quotes.values() {
        assert!(*count > 0);
    }
    Ok(())
}
