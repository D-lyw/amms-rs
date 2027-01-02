//! Tempest PropAMM 主网 Titan v2 实时 WS 漂移验证。
//!
//! 手动运行（默认 300 秒）：
//! ```
//! ETHEREUM_PROVIDER=<mainnet-rpc> TEMPEST_LIVE_VERIFY_SECS=300 \
//!   cargo test --test tempest_prop live_sync -- --ignored --nocapture
//! ```
//!
//! 流程：
//! 1. init 全部 14 个 Tempest pair（lane/decimals/vault 初始余额）；
//! 2. 消费 Titan v2 WS；对每条快照应用 `apply_titan_snapshot` 到全部池；
//! 3. 等 snapshot 的 blockNumber 上链后，在 block 上带 Titan stateOverride
//!    （并 zero laneFill，取块起点）调用链上 quote / quoteExactOut，
//!    与本地 `quote_exact_in` / `quote_exact_out` 逐位比较；
//! 4. 汇总 snapshot/apply/drop/stale 与 quote mismatch。
//!
//! 采样用 from=zero（非 allowlisted），和本地默认 `taker_is_allowed=false` 对齐。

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
        TransactionRequest,
    },
    sol_types::SolCall,
};
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
};
use amms::propamms::tempest_prop::{
            tempest_block_time, titan::apply_titan_snapshot, types::ITempestToken,
            ITempestVenue, TempestPropPool, TEMPEST_VENUE_ADDRESS,
        };
use amms::state_space::titan_stream::{
        subscribe_overrides_stream, TitanQuoteStreamConfig, TitanVenue,
    };
use futures::StreamExt;

use crate::common::rpc::provider_url;

#[derive(Default)]
struct Stats {
    snapshots: u64,
    tempest_snapshots: u64,
    venues_seen: u64,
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
    both_none: u64,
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

/// laneFill mapping slot = keccak256(abi.encode(lane, 6)).
fn lane_fill_slot(lane: U256) -> B256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(&lane.to_be_bytes::<32>());
    buf[32..].copy_from_slice(&U256::from(6u8).to_be_bytes::<32>());
    alloy::primitives::keccak256(buf)
}

fn sample_amounts(unit: U256, per_combo: usize) -> Vec<U256> {
    let mut out = Vec::new();
    for n in 1..=per_combo.min(4) as u64 {
        let a = unit / U256::from(10u64.pow(2 + n as u32));
        if !a.is_zero() {
            out.push(a);
        }
    }
    out
}

fn exact_in_data(token_in: Address, token_out: Address, amount: U256) -> Bytes {
    ITempestVenue::quoteCall { tokenIn: token_in, tokenOut: token_out, amountIn: amount }
        .abi_encode()
        .into()
}

fn exact_out_data(token_in: Address, token_out: Address, amount: U256) -> Bytes {
    ITempestVenue::quoteExactOutCall { tokenIn: token_in, tokenOut: token_out, amountOut: amount }
        .abi_encode()
        .into()
}

async fn chain_call<P: Provider + Clone>(
    provider: &P,
    venue: Address,
    data: Bytes,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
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

async fn sample_live_quote<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    pools: &mut [TempestPropPool],
    sample_counts: &mut HashMap<Address, usize>,
    stats: &mut Stats,
    per_combo: usize,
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
    let block_time = tempest_block_time(slot);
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
    for (i, pool) in pools.iter().enumerate() {
        let pair_match = venue.asset_pairs.iter().any(|p| {
            (p.token_1 == pool.token0 && p.token_2 == pool.token1)
                || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
        });
        if !pair_match || pool.lane_block != Some(block) || pool.lane_slot != Some(slot) {
            continue;
        }
        if pool.lane_update_ts != block_time {
            continue;
        }
        candidates.push(i);
    }
    let Some(idx) = candidates.iter().copied().min_by_key(|&i| {
        sample_counts.get(&pools[i].virtual_address).copied().unwrap_or(0)
    }) else {
        stats.sample_skips += 1;
        return Ok(());
    };

    let pair = pools[idx].virtual_address;
    *sample_counts.entry(pair).or_insert(0) += 1;
    {
        let p = &mut pools[idx];
        p.observe_target_block(block);
        // Refresh the only non-Titan dynamic field used by quote cap.
        p.vault_balance0 = ITempestToken::new(p.token0, provider.clone())
            .balanceOf(p.vault)
            .block(block_id)
            .call()
            .await?;
        p.vault_balance1 = ITempestToken::new(p.token1, provider.clone())
            .balanceOf(p.vault)
            .block(block_id)
            .call()
            .await?;
        assert!(p.lane_is_fresh_at(block_time));
    }

    let token0 = pools[idx].token0;
    let token1 = pools[idx].token1;
    let dec0 = pools[idx].decimals0;
    let dec1 = pools[idx].decimals1;
    let venue_address = pools[idx].venue;

    for zero_for_one in [true, false] {
        let (token_in, token_out) = if zero_for_one { (token0, token1) } else { (token1, token0) };
        let dec_in = if zero_for_one { dec0 } else { dec1 };
        let dec_out = if zero_for_one { dec1 } else { dec0 };
        let unit_in = U256::from(10u8).pow(U256::from(dec_in));
        let unit_out = U256::from(10u8).pow(U256::from(dec_out));

        for amount in sample_amounts(unit_in, per_combo) {
            let local = pools[idx].quote_exact_in(token_in, token_out, amount);
            let mut overrides = state_override_from_titan_venue(venue);
            overrides
                .entry(venue_address)
                .or_insert_with(AccountOverride::default)
                .state_diff
                .get_or_insert_with(B256HashMap::default)
                .insert(lane_fill_slot(pools[idx].lane_index), B256::ZERO);
            let chain = chain_call(
                provider,
                venue_address,
                exact_in_data(token_in, token_out, amount),
                block_id,
                overrides,
            )
            .await;
            match (local, chain) {
                (Some(l), Ok(c)) => {
                    stats.quotes_checked += 1;
                    if l != c {
                        stats.quote_mismatches += 1;
                        if stats.first_failures.len() < 10 {
                            stats.first_failures.push(format!(
                                "in pair={pair} dir={zero_for_one} amt={amount} block={block} local={l} chain={c}"
                            ));
                        }
                    }
                }
                (None, Err(_)) => stats.both_none += 1,
                other => {
                    stats.quote_mismatches += 1;
                    if stats.first_failures.len() < 10 {
                        stats.first_failures.push(format!(
                            "in option pair={pair} dir={zero_for_one} amt={amount} block={block}: {other:?}"
                        ));
                    }
                }
            }
        }

        for amount in sample_amounts(unit_out, per_combo) {
            let local = pools[idx].quote_exact_out(token_in, token_out, amount);
            let mut overrides = state_override_from_titan_venue(venue);
            overrides
                .entry(venue_address)
                .or_insert_with(AccountOverride::default)
                .state_diff
                .get_or_insert_with(B256HashMap::default)
                .insert(lane_fill_slot(pools[idx].lane_index), B256::ZERO);
            let chain = chain_call(
                provider,
                venue_address,
                exact_out_data(token_in, token_out, amount),
                block_id,
                overrides,
            )
            .await;
            match (local, chain) {
                (Some(l), Ok(c)) => {
                    stats.quotes_checked += 1;
                    if l != c {
                        stats.quote_mismatches += 1;
                        if stats.first_failures.len() < 10 {
                            stats.first_failures.push(format!(
                                "out pair={pair} dir={zero_for_one} amt={amount} block={block} local={l} chain={c}"
                            ));
                        }
                    }
                }
                (None, Err(_)) => stats.both_none += 1,
                other => {
                    stats.quote_mismatches += 1;
                    if stats.first_failures.len() < 10 {
                        stats.first_failures.push(format!(
                            "out option pair={pair} dir={zero_for_one} amt={amount} block={block}: {other:?}"
                        ));
                    }
                }
            }
        }
    }

    stats.samples += 1;
    println!("tempest live sample pair={pair} block={block} slot={slot} zero_for_one_sampled");
    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_tempest_prop_live_sync() -> eyre::Result<()> {
    let secs: u64 = std::env::var("TEMPEST_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let sample_secs: u64 = std::env::var("TEMPEST_LIVE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let per_combo: usize = std::env::var("TEMPEST_LIVE_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let Some(eth_rpc_url) = provider_url() else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);

    // Discover all 14 canonical pairs, then init in one batch.
    let venue = ITempestVenue::new(TEMPEST_VENUE_ADDRESS, eth_provider.clone());
    let pairs = venue.getPairs().block(start_block_id).call().await?;
    let amms: Vec<AMM> = pairs
        .into_iter()
        .map(|p| AMM::TempestPropPool(TempestPropPool::new(TEMPEST_VENUE_ADDRESS, p.token0, p.token1)))
        .collect();
    let initialized = Variant::TempestPropPool
        .init_batch::<Ethereum, _>(amms, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<TempestPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::TempestPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert!(!pools.is_empty(), "no Tempest pools initialized");
    println!("tempest live: initialized {} pools at block {start_block}", pools.len());

    let config = TitanQuoteStreamConfig::new(
        std::env::var("TITAN_OVERRIDES_WS_URL")
            .unwrap_or_else(|_| "wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2".to_string()),
        std::env::var("TITAN_OVERRIDES_RPC_URL")
            .unwrap_or_else(|_| "https://eu.data.titanbuilder.xyz/data".to_string()),
    );
    let mut stream = Box::pin(subscribe_overrides_stream(config.clone()));

    let mut stats = Stats::default();
    let mut sample_counts: HashMap<Address, usize> = HashMap::new();
    let mut last_tempest_venue: Option<TitanVenue> = None;
    let mut new_since_sample = false;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut last_print = Instant::now();
    let mut last_sample = Instant::now();

    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
            Ok(Some(Ok(snapshot))) => {
                stats.snapshots += 1;
                stats.venues_seen += snapshot.venues.len() as u64;
                for venue in snapshot.venues.iter().filter(|v| v.quote_address == TEMPEST_VENUE_ADDRESS) {
                    stats.tempest_snapshots += 1;
                    last_tempest_venue = Some(venue.clone());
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
            Ok(Some(Err(_))) => stats.parse_errors += 1,
            Ok(None) => {
                stats.stream_restarts += 1;
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => stats.idle_timeouts += 1,
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            if new_since_sample {
                if let Some(venue) = last_tempest_venue.as_ref() {
                    if let Err(e) = sample_live_quote(
                        &eth_provider,
                        venue,
                        &mut pools,
                        &mut sample_counts,
                        &mut stats,
                        per_combo,
                    )
                    .await
                    {
                        stats.sample_skips += 1;
                        eprintln!("tempest live sample error: {e}");
                    }
                }
                new_since_sample = false;
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            println!(
                "tempest live progress snapshots={} tempest_snapshots={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} samples={} quotes_checked={} mismatches={}",
                stats.snapshots,
                stats.tempest_snapshots,
                stats.lanes_applied,
                stats.sequence_drops,
                stats.stale_rejected,
                stats.malformed_rejected,
                stats.samples,
                stats.quotes_checked,
                stats.quote_mismatches
            );
            last_print = Instant::now();
        }
    }

    println!(
        "tempest live final snapshots={} tempest_snapshots={} venues_seen={} lanes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} parse_errors={} idle_timeouts={} restarts={} samples={} sample_skips={} quotes_checked={} mismatches={} both_none={}",
        stats.snapshots,
        stats.tempest_snapshots,
        stats.venues_seen,
        stats.lanes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.parse_errors,
        stats.idle_timeouts,
        stats.stream_restarts,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.quote_mismatches,
        stats.both_none
    );
    for f in &stats.first_failures {
        println!("tempest live first failure: {f}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(stats.tempest_snapshots > 0, "no Tempest venue snapshots received");
    assert!(stats.lanes_applied > 0, "no Tempest lane applied");
    assert!(stats.samples > 0, "no Tempest live quote samples");
    assert!(stats.quotes_checked > 0, "no Tempest live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "Tempest live quote mismatches");
    Ok(())
}
/// Maintenance refresh must not wipe an existing live Titan lane.
/// Run with ETHEREUM_PROVIDER and a pinned current block.
#[tokio::test]
#[ignore]
async fn test_tempest_init_refresh_preserves_live_lane() -> eyre::Result<()> {
    let Some(eth_rpc_url) = provider_url() else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);
    let venue = ITempestVenue::new(TEMPEST_VENUE_ADDRESS, provider.clone());
    let pairs = venue.getPairs().block(block_id).call().await?;
    let pair = pairs
        .into_iter()
        .next()
        .ok_or_else(|| eyre::eyre!("Tempest getPairs returned empty"))?;
    let pool = TempestPropPool::new(TEMPEST_VENUE_ADDRESS, pair.token0, pair.token1);
    let initialized = Variant::TempestPropPool
        .init_batch::<Ethereum, _>(vec![AMM::TempestPropPool(pool)], block_id, provider.clone())
        .await?;
    let mut p = match initialized.into_iter().next() {
        Some(AMM::TempestPropPool(p)) => p,
        _ => return Err(eyre::eyre!("Tempest init returned no pool")),
    };

    // Inject a synthetic live Titan lane and fingerprint all lane-owned fields.
    p.lane_slot = Some(15_939_198);
    p.lane_block = Some(block);
    p.mid_scaled = U256::from(646_884_650_000_000_000_000_000_000u128);
    p.num_bands = 1;
    p.bands[0].limit = U256::from(1_000_000u64);
    p.bands[0].spread = 10;
    p.lane_update_ts = tempest_block_time(15_939_198);
    p.pair_sequence = U256::from(9u8);
    p.lane_fill0 = U256::from(123u128);
    p.lane_fill1 = U256::from(456u128);
    p.lane_fill_block = p.lane_block;
    let before = (
        p.mid_scaled,
        p.num_bands,
        p.bands,
        p.lane_update_ts,
        p.lane_slot,
        p.lane_block,
        p.pair_sequence,
        p.lane_fill0,
        p.lane_fill1,
        p.lane_fill_block,
    );

    let refreshed = Variant::TempestPropPool
        .init_batch::<Ethereum, _>(vec![AMM::TempestPropPool(p)], block_id, provider.clone())
        .await?;
    let p = match refreshed.into_iter().next() {
        Some(AMM::TempestPropPool(p)) => p,
        _ => return Err(eyre::eyre!("Tempest refresh returned no pool")),
    };
    let after = (
        p.mid_scaled,
        p.num_bands,
        p.bands,
        p.lane_update_ts,
        p.lane_slot,
        p.lane_block,
        p.pair_sequence,
        p.lane_fill0,
        p.lane_fill1,
        p.lane_fill_block,
    );
    assert_eq!(
        after, before,
        "maintenance refresh wiped the Tempest live lane"
    );
    Ok(())
}
