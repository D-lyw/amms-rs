//! bopAMM mainnet Titan v2 WS live drift verification.
//!
//! Default 300 seconds:
//! ```text
//! ETHEREUM_PROVIDER=<mainnet-rpc> BOPAMM_LIVE_VERIFY_SECS=300 \
//!   AMMS_CODEGEN=0 cargo test --test bopamm_prop live_sync -- --ignored --nocapture
//! ```
//!
//! For each Titan venue snapshot, apply `apply_titan_snapshot` to the direct
//! pools, wait until its target block has landed, then compare local
//! `quote_exact_in` with `BopAmm.quote` via eth_call using the **same venue
//! stateOverride** at that block.  This is the next-block prestate price
//! (snapshot) drift validation, mirroring the Goliath/Kipseli live tests.
//!
//! Same-block `MakerFill` deduction is NOT applied in this sampler: the
//! stateOverride is the pre-block book and canonical block storage may still be
//! stale (BopAmm.update is coordinated by builders, not every block).  Event
//! deduction is covered by the unit tests (MakerFill totals + ceil) and the
//! anvil trace fixture; quote/swap parity is covered by `mainnet_fork`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{map::B256HashMap, Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        BlockOverrides, Filter, TransactionRequest,
    },
    sol_types::SolCall,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::bopamm_prop::{
            bopamm_block_time, bopamm_lane_base, bopamm_slot_plus,
            factory::BopAmmPropFactory, titan::apply_titan_snapshot_with_parent_words,
            types::IBopAmmVenue, BopAmmPropPool, BOPAMM_MAKER_FILL_EVENT,
            BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS,
        };
use amms::state_space::titan_stream::{
        fetch_overrides_snapshot, subscribe_overrides_stream, TitanOverridesSnapshot,
        TitanQuoteStreamConfig, TitanVenue,
    };
use futures::StreamExt;

#[derive(Default)]
struct Stats {
    snapshots: u64,
    bopamm_snapshots: u64,
    lanes_applied: u64,
    sequence_drops: u64,
    stale_rejected: u64,
    malformed_rejected: u64,
    maker_fill_logs_seen: u64,
    maker_fill_logs_preapplied: u64,
    samples: u64,
    sample_skips: u64,
    quotes_checked: u64,
    post_quotes_checked: u64,
    quote_mismatches: u64,
    both_reverted: u64,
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
    token_in: Address,
    token_out: Address,
    amount: U256,
    block: u64,
    block_time: u64,
    overrides: &StateOverride,
) -> Result<U256, String> {
    let data = IBopAmmVenue::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .to(BOPAMM_VENUE_ADDRESS)
        .from(Address::ZERO)
        .input(data.into());
    // Titan `stateOverride` is a delta relative to the latest canonical state
    // at the time the quote was produced (block N-1).  Calling it at block N
    // after N is mined would make omitted (unchanged) slots read N's post-block
    // storage.  Apply the delta on the parent block and override number/time
    // to the target block.
    let out = provider
        .call(tx)
        .overrides(overrides.clone())
        .block(BlockId::from(block.saturating_sub(1)))
        .with_block_overrides(BlockOverrides {
            number: Some(U256::from(block)),
            time: Some(block_time),
            ..Default::default()
        })
        .await
        .map_err(|e| e.to_string())?;
    if out.len() < 32 {
        return Err(format!("short return: {out:?}"));
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn apply_maker_fill_logs_range<P: Provider + Clone>(
    provider: &P,
    pools: &mut [BopAmmPropPool],
    from: u64,
    to: u64,
) -> eyre::Result<usize> {
    if from > to {
        return Ok(0);
    }
    let logs = provider
        .get_logs(
            &Filter::new()
                .address(BOPAMM_VENUE_ADDRESS)
                .event_signature(BOPAMM_MAKER_FILL_EVENT)
                .from_block(from)
                .to_block(to),
        )
        .await?;
    for log in &logs {
        for p in pools.iter_mut() {
            p.sync(log)
                .map_err(|e| eyre::eyre!("bopamm maker fill sync failed: {e}"))?;
        }
    }
    Ok(logs.len())
}

fn amount_samples(token_in: Address, decimals: u8, per_combo: usize) -> Vec<U256> {
    let unit = U256::from(10u8).pow(U256::from(decimals));
    let amounts = if token_in == BOPAMM_USDC_ADDRESS {
        vec![unit, unit * U256::from(10u64), unit * U256::from(100u64)]
    } else {
        vec![
            unit / U256::from(1000u64),
            unit / U256::from(100u64),
            unit / U256::from(10u64),
        ]
    };
    amounts.into_iter().take(per_combo.max(1)).collect()
}

fn is_transient_rpc_error(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("error sending request")
        || e.contains("error decoding response body")
        || e.contains("connection refused")
        || e.contains("connection reset")
        || e.contains("timed out")
        || e.contains("timeout")
}

async fn fetch_parent_lane_words<P: Provider + Clone>(
    provider: &P,
    pool: &BopAmmPropPool,
    target_block: u64,
) -> Option<Vec<U256>> {
    let parent = target_block.checked_sub(1)?;
    let block_id = BlockId::from(parent);
    let base = bopamm_lane_base(pool.pricing, pool.asset_id);
    let word0 = provider
        .get_storage_at(pool.registry, U256::from_be_bytes(base.0))
        .block_id(block_id)
        .await
        .ok()?;
    let num_slots = ((word0 >> 216usize) & U256::from(0xffu64)).to::<u64>();
    if !(2..=6).contains(&num_slots) {
        return None;
    }
    let mut words = vec![word0];
    for i in 1..num_slots {
        let slot = bopamm_slot_plus(base, i as u8);
        let w = provider
            .get_storage_at(pool.registry, U256::from_be_bytes(slot.0))
            .block_id(block_id)
            .await
            .ok()?;
        words.push(w);
    }
    Some(words)
}

async fn apply_snapshot_with_chain_parent<P: Provider + Clone>(
    provider: &P,
    pools: &mut [BopAmmPropPool],
    snapshot: &TitanOverridesSnapshot,
    parent_cache: &mut HashMap<(u8, u64), Option<Vec<U256>>>,
    stats: &mut Stats,
) -> eyre::Result<()> {
    let target_block = snapshot
        .venues
        .iter()
        .find(|v| v.quote_address == BOPAMM_VENUE_ADDRESS)
        .and_then(|v| v.block_number)
        .or(snapshot.block_number);
    for pool in pools.iter_mut() {
        let relevant = snapshot.venues.iter().any(|v| {
            v.quote_address == BOPAMM_VENUE_ADDRESS
                && v.asset_pairs.iter().any(|p| {
                    (p.token_1 == pool.token0 && p.token_2 == pool.token1)
                        || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
                })
        });
        let parent = match (relevant, target_block) {
            (true, Some(block)) => {
                let key = (pool.asset_id, block);
                if let Some(cached) = parent_cache.get(&key) {
                    cached.clone()
                } else {
                    let fetched = fetch_parent_lane_words(provider, pool, block).await;
                    parent_cache.insert(key, fetched.clone());
                    fetched
                }
            }
            _ => None,
        };
        let o = apply_titan_snapshot_with_parent_words(pool, snapshot, parent.as_deref());
        stats.lanes_applied += o.lanes_applied as u64;
        stats.sequence_drops += o.sequence_drops as u64;
        stats.stale_rejected += o.stale_rejected as u64;
        stats.malformed_rejected += o.malformed_rejected as u64;
    }
    Ok(())
}

async fn sample_live_quotes<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    pools: &mut [BopAmmPropPool],
    per_combo: usize,
    last_log_block: &mut u64,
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
    let block_time = bopamm_block_time(slot);
    let block_id = BlockId::from(block);
    let Some(header) = provider.get_block(block_id).await? else {
        stats.sample_skips += 1;
        return Ok(());
    };
    if header.header.timestamp != block_time {
        stats.sample_skips += 1;
        return Ok(());
    }

    let mut candidates = Vec::new();
    for (i, p) in pools.iter_mut().enumerate() {
        let pair_match = venue.asset_pairs.iter().any(|t| {
            (t.token_1 == p.token0 && t.token_2 == p.token1)
                || (t.token_1 == p.token1 && t.token_2 == p.token0)
        });
        if !pair_match
            || p.lane_block != Some(block)
            || p.lane_slot != Some(slot)
            || p.dirty_block == Some(block)
        {
            continue;
        }
        p.observe_target_block(block);
        if !p.quote_is_fresh_at(block_time) {
            stats.sample_skips += 1;
            continue;
        }
        candidates.push(i);
    }
    if candidates.is_empty() {
        stats.sample_skips += 1;
        return Ok(());
    }

    let overrides = state_override_from_titan_venue(venue);
    let mut checks: Vec<(usize, Address, Address, U256, Option<U256>)> = Vec::new();
    for &idx in &candidates {
        let p = &pools[idx];
        for token_in in [p.token0, p.token1] {
            let token_out = if token_in == p.token0 {
                p.token1
            } else {
                p.token0
            };
            let dec_in = p.token_decimals(token_in);
            for amount in amount_samples(token_in, dec_in, per_combo) {
                let local = p.quote_exact_in(token_in, token_out, amount).ok();
                checks.push((idx, token_in, token_out, amount, local));
            }
        }
    }
    // One sample may have up to six readings; issue them concurrently so a
    // sample does not block the WS reader for the sum of RPC latencies.
    let futs = checks.iter().map(|c| {
        let provider = provider.clone();
        let overrides = overrides.clone();
        let (_, token_in, token_out, amount, _) = *c;
        async move {
            chain_quote(
                &provider, token_in, token_out, amount, block, block_time, &overrides,
            )
            .await
        }
    });
    let chains = futures::future::join_all(futs).await;
    for (c, chain) in checks.iter().zip(chains) {
        let (idx, token_in, _, amount, local) = *c;
        let p = &pools[idx];
        match (local, chain) {
            (Some(l), Ok(ch)) => {
                stats.quotes_checked += 1;
                *stats
                    .pair_direction_quotes
                    .entry((p.virtual_address, token_in == p.base_token))
                    .or_insert(0) += 1;
                if l != ch {
                    stats.quote_mismatches += 1;
                    if stats.first_failures.len() < 20 {
                        stats.first_failures.push(format!(
                            "pair={} block={block} in_is_base={} amount={amount} local={l} chain={ch}",
                            p.virtual_address,
                            token_in == p.base_token
                        ));
                    }
                }
            }
            // The arithmetic comparison is only meaningful when the chain
            // call actually returned a value.  A transient HTTP transport
            // error (observed once on drpc during a long run) is neither a
            // mismatch nor a revert.
            (Some(_), Err(e)) if is_transient_rpc_error(&e) => {}
            (None, Err(_)) => stats.both_reverted += 1,
            other => {
                stats.quote_mismatches += 1;
                if stats.first_failures.len() < 20 {
                    stats.first_failures.push(format!(
                        "pair={} block={block} in_is_base={} amount={amount}: {other:?}",
                        p.virtual_address,
                        token_in == p.base_token
                    ));
                }
            }
        }
    }
    for &idx in &candidates {
        stats.samples += 1;
        println!(
            "bopamm live sample pair={} block={block} slot={slot}",
            pools[idx].virtual_address
        );
    }

    // Same-block MakerFill logs: fetch / apply only logs for the block range
    // since the last sample.  sync() itself accepts only logs whose block
    // equals the pool's current lane_block, so old blocks never mutate this
    // target book.
    if *last_log_block < block {
        let from = *last_log_block + 1;
        let n = apply_maker_fill_logs_range(provider, pools, from, block).await?;
        stats.maker_fill_logs_seen += n as u64;
        *last_log_block = block;
    }

    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_bopamm_prop_live_sync() -> eyre::Result<()> {
    let secs: u64 = std::env::var("BOPAMM_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let sample_secs: u64 = std::env::var("BOPAMM_LIVE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let per_combo: usize = std::env::var("BOPAMM_LIVE_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let Some(eth_rpc_url) = std::env::var("ETHEREUM_PROVIDER")
        .ok()
        .or_else(|| std::env::var("ETHEREUM_RPC_URL").ok())
    else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);

    let factory = BopAmmPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start_block_id, eth_provider.clone())
        .await?;
    assert_eq!(discovered.len(), 5, "expected 5 direct asset/USDC pools");
    let initialized = Variant::BopAmmPropPool
        .init_batch::<Ethereum, _>(discovered, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<BopAmmPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::BopAmmPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 5);
    println!(
        "bopamm live: initialized {} direct pools at block {start_block}",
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
    let mut last_venue: Option<TitanVenue> = None;
    let mut last_sampled_block: Option<u64> = None;
    let mut last_log_block = start_block;
    let mut parent_cache: HashMap<(u8, u64), Option<Vec<U256>>> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_sample = Instant::now();

    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
            Ok(Some(Ok(snapshot))) => {
                stats.snapshots += 1;
                for venue in snapshot
                    .venues
                    .iter()
                    .filter(|v| v.quote_address == BOPAMM_VENUE_ADDRESS)
                {
                    stats.bopamm_snapshots += 1;
                    last_venue = Some(venue.clone());
                }
                // Before applying target-block snapshot N, make sure MakerFill
                // logs through parent N-1 are applied.  The stateOverride is a
                // delta over the parent (post-block N-1) state; our frozen
                // baseline must therefore include those events.  Otherwise a
                // later same-block state could be merged against a stale
                // pre-event parent.  Fetching is cheap; quote comparisons are
                // still throttled below.
                if let Some(target) = snapshot.block_number {
                    // Do not issue get_block_number for every same-block
                    // sequence update: only when the parent block has not been
                    // log-synced yet.  A per-snapshot RPC here made the WS
                    // reader fall far behind (backlog observed live).
                    if target > last_log_block + 1 {
                        let head = eth_provider.get_block_number().await?;
                        let end = target.saturating_sub(1).min(head);
                        if end >= last_log_block + 1 {
                            let mut from = last_log_block + 1;
                            while from <= end {
                                let to = (from + 99).min(end);
                                let n = apply_maker_fill_logs_range(
                                    &eth_provider,
                                    &mut pools,
                                    from,
                                    to,
                                )
                                .await?;
                                stats.maker_fill_logs_preapplied += n as u64;
                                from = to + 1;
                            }
                            last_log_block = end;
                        }
                    }
                }
                apply_snapshot_with_chain_parent(
                    &eth_provider,
                    &mut pools,
                    &snapshot,
                    &mut parent_cache,
                    &mut stats,
                )
                .await?;
            }
            Ok(Some(Err(e))) => eprintln!("bopamm live stream error: {e}"),
            Ok(None) => {
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {}
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            // BopAmm publishes many sequence updates per target block.  Quote
            // once per block (same-block dedup) so the WS reader is not
            // starved by historical eth_call latency; sequence updates are
            // still applied to the book and validated by the unit/fork tests.
            if let Some(venue) = last_venue.as_ref() {
                if let Some(block) = venue.block_number {
                    if last_sampled_block != Some(block)
                        && eth_provider.get_block_number().await? >= block
                    {
                        if let Err(e) = sample_live_quotes(
                            &eth_provider,
                            venue,
                            &mut pools,
                            per_combo,
                            &mut last_log_block,
                            &mut stats,
                        )
                        .await
                        {
                            stats.sample_skips += 1;
                            eprintln!("bopamm live sample error: {e}");
                        }
                        last_sampled_block = Some(block);
                    }
                }
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            println!(
                "bopamm live progress snapshots={} bopamm_snapshots={} lanes_applied={} seq_drops={} stale_rejected={} malformed={} logs={} prelogs={} samples={} quotes_checked={} post_quotes={} mismatches={}",
                stats.snapshots,
                stats.bopamm_snapshots,
                stats.lanes_applied,
                stats.sequence_drops,
                stats.stale_rejected,
                stats.malformed_rejected,
                stats.maker_fill_logs_seen,
                stats.maker_fill_logs_preapplied,
                stats.samples,
                stats.quotes_checked,
                stats.post_quotes_checked,
                stats.quote_mismatches,
            );
            last_print = Instant::now();
        }
    }

    println!(
        "bopamm live final snapshots={} bopamm_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} maker_fill_logs_seen={} maker_fill_logs_preapplied={} samples={} sample_skips={} quotes_checked={} post_quotes_checked={} mismatches={} both_reverted={} pair_dirs={}",
        stats.snapshots,
        stats.bopamm_snapshots,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.maker_fill_logs_seen,
        stats.maker_fill_logs_preapplied,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.post_quotes_checked,
        stats.quote_mismatches,
        stats.both_reverted,
        stats.pair_direction_quotes.len()
    );
    for f in &stats.first_failures {
        println!("bopamm live first failure: {f}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(
        stats.bopamm_snapshots > 0,
        "no Bebop venue snapshots received"
    );
    assert!(stats.lanes_applied > 0, "no BopAmm lane applied");
    assert!(stats.samples > 0, "no BopAmm live quote samples");
    assert!(stats.quotes_checked > 0, "no BopAmm live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "BopAmm live quote mismatches");
    assert!(
        stats.pair_direction_quotes.len() >= 2,
        "did not cover both direct-pair directions"
    );
    Ok(())
}

/// Direct HTTP (`titan_getPammVenues`) 300s live drift.
///
/// The public WS stream can lag its own HTTP latest snapshot (observed: WS
/// sending target block N while `titan_getPammVenues` already returns N+10,
/// because the stream carries every sequence update).  This variant polls the
/// latest snapshot directly, which keeps it at the current chain head while
/// using exactly the same apply/sync/quote path as the WS test.  It is the
/// authoritative event-coverage drift gate.
#[tokio::test]
#[ignore]
async fn test_bopamm_prop_live_http_drift() -> eyre::Result<()> {
    let secs: u64 = std::env::var("BOPAMM_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let poll_secs: u64 = std::env::var("BOPAMM_LIVE_HTTP_POLL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let per_combo: usize = std::env::var("BOPAMM_LIVE_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let Some(eth_rpc_url) = std::env::var("ETHEREUM_PROVIDER")
        .ok()
        .or_else(|| std::env::var("ETHEREUM_RPC_URL").ok())
    else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);
    let factory = BopAmmPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start_block_id, eth_provider.clone())
        .await?;
    let initialized = Variant::BopAmmPropPool
        .init_batch::<Ethereum, _>(discovered, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<BopAmmPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::BopAmmPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 5);

    let titan_rpc_url = std::env::var("TITAN_OVERRIDES_RPC_URL")
        .unwrap_or_else(|_| "https://eu.data.titanbuilder.xyz/data".to_string());
    let mut stats = Stats::default();
    let mut last_venue: Option<TitanVenue> = None;
    let mut last_sampled_block: Option<u64> = None;
    let mut last_log_block = start_block;
    let mut parent_cache: HashMap<(u8, u64), Option<Vec<U256>>> = HashMap::new();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_poll = Instant::now() - Duration::from_secs(poll_secs + 1);

    while Instant::now() < deadline {
        if last_poll.elapsed() < Duration::from_secs(poll_secs) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            continue;
        }
        last_poll = Instant::now();
        let snapshot = match fetch_overrides_snapshot(&titan_rpc_url).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("bopamm http live snapshot error: {e}");
                continue;
            }
        };
        stats.snapshots += 1;
        for venue in snapshot
            .venues
            .iter()
            .filter(|v| v.quote_address == BOPAMM_VENUE_ADDRESS)
        {
            stats.bopamm_snapshots += 1;
            last_venue = Some(venue.clone());
        }

        // Prefetch parent MakerFill logs before applying the new target state.
        if let Some(target) = snapshot.block_number {
            if target > last_log_block + 1 {
                let head = eth_provider.get_block_number().await?;
                let end = target.saturating_sub(1).min(head);
                if end >= last_log_block + 1 {
                    let mut from = last_log_block + 1;
                    while from <= end {
                        let to = (from + 99).min(end);
                        let n = apply_maker_fill_logs_range(&eth_provider, &mut pools, from, to)
                            .await?;
                        stats.maker_fill_logs_preapplied += n as u64;
                        from = to + 1;
                    }
                    last_log_block = end;
                }
            }
        }
        apply_snapshot_with_chain_parent(
            &eth_provider,
            &mut pools,
            &snapshot,
            &mut parent_cache,
            &mut stats,
        )
        .await?;

        if let Some(venue) = last_venue.as_ref() {
            if let Some(block) = venue.block_number {
                let head = eth_provider.get_block_number().await?;
                if head >= block && last_sampled_block != Some(block) {
                    if let Err(e) = sample_live_quotes(
                        &eth_provider,
                        venue,
                        &mut pools,
                        per_combo,
                        &mut last_log_block,
                        &mut stats,
                    )
                    .await
                    {
                        stats.sample_skips += 1;
                        eprintln!("bopamm http live sample error: {e}");
                    }
                    last_sampled_block = Some(block);
                }
            }
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            println!(
                "bopamm live http progress snapshots={} lanes_applied={} logs={} prelogs={} samples={} quotes_checked={} post_quotes={} mismatches={}",
                stats.snapshots,
                stats.lanes_applied,
                stats.maker_fill_logs_seen,
                stats.maker_fill_logs_preapplied,
                stats.samples,
                stats.quotes_checked,
                stats.post_quotes_checked,
                stats.quote_mismatches,
            );
            last_print = Instant::now();
        }
    }

    println!(
        "bopamm live http final snapshots={} bopamm_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} maker_fill_logs_seen={} maker_fill_logs_preapplied={} samples={} sample_skips={} quotes_checked={} post_quotes_checked={} mismatches={} both_reverted={} pair_dirs={}",
        stats.snapshots,
        stats.bopamm_snapshots,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.maker_fill_logs_seen,
        stats.maker_fill_logs_preapplied,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.post_quotes_checked,
        stats.quote_mismatches,
        stats.both_reverted,
        stats.pair_direction_quotes.len()
    );
    for f in &stats.first_failures {
        println!("bopamm live http first failure: {f}");
    }
    assert!(stats.snapshots > 0, "no Titan HTTP snapshots received");
    assert!(
        stats.bopamm_snapshots > 0,
        "no Bebop HTTP snapshots received"
    );
    assert!(stats.lanes_applied > 0, "no BopAmm lane applied (http)");
    assert!(stats.samples > 0, "no BopAmm HTTP live quote samples");
    assert!(
        stats.quotes_checked > 0,
        "no BopAmm HTTP live quotes checked"
    );
    assert_eq!(
        stats.quote_mismatches, 0,
        "BopAmm HTTP live quote mismatches"
    );
    assert!(
        stats.pair_direction_quotes.len() >= 2,
        "did not cover both direct-pair directions (http)"
    );
    Ok(())
}
