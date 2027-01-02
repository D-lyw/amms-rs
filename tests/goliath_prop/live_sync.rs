//! GoliathAMM 主网 Titan v2 实时 WS 漂移验证。
//!
//! 默认 300 秒（env 可调）：
//! ```text
//! ETHEREUM_PROVIDER=<mainnet-rpc> GOLIATH_LIVE_VERIFY_SECS=300 \
//!   AMMS_CODEGEN=0 cargo test --test goliath_prop live_sync -- --ignored --nocapture
//! ```
//!
//! 流程：discover + init_batch 4 个池；消费 Titan v2 WS，对每条快照应用
//! `apply_titan_snapshot`；等 snapshot.blockNumber 上链后，在目标块上带同一
//! stateOverride 调 `GoliathAMM.quote`，与本地 `simulate_swap` 逐位比较。
//! 同时用 `Swapped` 日志 + block 末 `balanceOf` 维持 vault ledger。

use std::collections::HashMap;
use std::time::{Duration, Instant};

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
use amms::propamms::goliath_prop::{
            factory::GoliathPropFactory, goliath_block_time, titan::apply_titan_snapshot,
            GoliathPropPool, IGoliathAmm, IGoliathErc20, GOLIATH_AMM_ADDRESS,
            GOLIATH_SWAPPED_EVENT, GOLIATH_USDC, GOLIATH_USDT, GOLIATH_WBTC,
        };
use amms::state_space::titan_stream::{subscribe_overrides_stream, TitanQuoteStreamConfig, TitanVenue};
use futures::StreamExt;

#[derive(Default)]
struct Stats {
    snapshots: u64,
    goliath_snapshots: u64,
    venues_seen: u64,
    quotes_applied: u64,
    sequence_drops: u64,
    stale_rejected: u64,
    malformed_rejected: u64,
    swapped_logs_applied: u64,
    samples: u64,
    sample_skips: u64,
    quotes_checked: u64,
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
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data: Bytes = IGoliathAmm::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
    }
    .abi_encode()
    .into();
    let tx = TransactionRequest::default()
        .to(GOLIATH_AMM_ADDRESS)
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
    let amounts = if token_in == GOLIATH_USDC || token_in == GOLIATH_USDT {
        vec![unit, unit * U256::from(10u64), unit * U256::from(100u64)]
    } else if token_in == GOLIATH_WBTC {
        vec![
            unit / U256::from(1000u64),
            unit / U256::from(100u64),
            unit / U256::from(10u64),
        ]
    } else {
        vec![unit / U256::from(100u64), unit / U256::from(10u64), unit]
    };
    amounts.into_iter().take(per_combo.max(1)).collect()
}

async fn sample_live_quotes<P: Provider + Clone>(
    provider: &P,
    venue: &TitanVenue,
    pools: &mut [GoliathPropPool],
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
    let block_time = goliath_block_time(slot);
    let block_id = BlockId::from(block);
    let Some(header) = provider.get_block(block_id).await? else {
        stats.sample_skips += 1;
        return Ok(());
    };
    if header.header.timestamp != block_time {
        stats.sample_skips += 1;
        return Ok(());
    }

    // 把上一次 sample 以来的 Swapped 事件喂给 ledger（与 StateSpace 实时路径同语义）。
    if *last_log_block < block {
        let filter = Filter::new()
            .address(GOLIATH_AMM_ADDRESS)
            .event_signature(GOLIATH_SWAPPED_EVENT)
            .from_block(*last_log_block + 1)
            .to_block(block);
        let logs = provider.get_logs(&filter).await?;
        for log in &logs {
            for p in pools.iter_mut() {
                p.sync(log)
                    .map_err(|e| eyre::eyre!("goliath swapped sync failed: {e}"))?;
            }
        }
        stats.swapped_logs_applied += logs.len() as u64;
        *last_log_block = block;
    }

    // 只比较已经收到对应 Titan 快照的 pools；用 block 末 balanceOf 给 ledger
    // 做一次 rebase，消除短窗口内直接转账/漏日志的不确定性。
    let mut candidates = Vec::new();
    for (i, p) in pools.iter_mut().enumerate() {
        if p.quote_block != Some(block) || p.quote_slot != Some(slot) {
            continue;
        }
        let base_bal = IGoliathErc20::new(p.base_token, provider.clone())
            .balanceOf(p.vault_address)
            .block(block_id)
            .call()
            .await?;
        let quote_bal = IGoliathErc20::new(p.quote_token, provider.clone())
            .balanceOf(p.vault_address)
            .block(block_id)
            .call()
            .await?;
        p.balance_ledger.rebase(block, base_bal, quote_bal);
        p.observe_target_block(block);
        if !p.quote_is_fresh() {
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
    for idx in candidates {
        let p = &mut pools[idx];
        let base = p.base_token;
        let quote = p.quote_token;
        for (token_in, token_out) in [(base, quote), (quote, base)] {
            let dec_in = p.token_decimals(token_in);
            for amount in amount_samples(token_in, dec_in, per_combo) {
                let local_view = p.quote_exact_in(token_in, token_out, amount);
                let local_swap = p.simulate_swap(token_in, token_out, amount);
                let chain = chain_quote(
                    provider,
                    token_in,
                    token_out,
                    amount,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local_view, chain) {
                    (Ok(lv), Ok(cv)) => {
                        stats.quotes_checked += 1;
                        *stats
                            .pair_direction_quotes
                            .entry((p.virtual_address, token_in == base))
                            .or_insert(0) += 1;
                        // view 对拍 quote；view=0 时 sim 必须 Err（swap revert，
                        // 不是 Ok(0)）；view>0 时 sim 必须等于 view。
                        let ok = lv == cv
                            && if cv.is_zero() {
                                local_swap.is_err()
                            } else {
                                matches!(local_swap, Ok(ls) if ls == cv)
                            };
                        if !ok {
                            stats.quote_mismatches += 1;
                            if stats.first_failures.len() < 10 {
                                stats.first_failures.push(format!(
                                    "pair={} in_is_base={} amt={} block={block} slot={slot} view={lv} chain={cv} sim={local_swap:?}",
                                    p.virtual_address,
                                    token_in == base,
                                    amount
                                ));
                            }
                        }
                    }
                    (Err(_), Err(_)) => stats.both_reverted += 1,
                    other => {
                        stats.quote_mismatches += 1;
                        if stats.first_failures.len() < 10 {
                            stats.first_failures.push(format!(
                                "pair={} in_is_base={} amt={} block={block} slot={slot}: {other:?}",
                                p.virtual_address,
                                token_in == base,
                                amount
                            ));
                        }
                    }
                }
            }
        }
        stats.samples += 1;
        println!(
            "goliath live sample pair={} block={block} slot={slot}",
            p.virtual_address
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore]
async fn test_goliath_prop_live_sync() -> eyre::Result<()> {
    let secs: u64 = std::env::var("GOLIATH_LIVE_VERIFY_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let sample_secs: u64 = std::env::var("GOLIATH_LIVE_SAMPLE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    let per_combo: usize = std::env::var("GOLIATH_LIVE_QUOTES_PER_COMBO")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let Some(eth_rpc_url) = std::env::var("ETHEREUM_PROVIDER")
        .ok()
        .or_else(|| std::env::var("ETHEREUM_RPC_URL").ok())
    else {
        return Err(eyre::eyre!("ETHEREUM_PROVIDER/ETHEREUM_RPC_URL required"));
    };
    let eth_provider = ProviderBuilder::new().connect_http(eth_rpc_url.parse()?);
    let start_block = eth_provider.get_block_number().await?;
    let start_block_id = BlockId::from(start_block);

    let factory = GoliathPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start_block_id, eth_provider.clone())
        .await?;
    let initialized = Variant::GoliathPropPool
        .init_batch::<Ethereum, _>(discovered, start_block_id, eth_provider.clone())
        .await?;
    let mut pools: Vec<GoliathPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::GoliathPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 4, "expected 4 Goliath pairs");
    println!(
        "goliath live: initialized {} pools at block {start_block}",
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
    let mut last_log_block = start_block;
    let mut last_venue: Option<TitanVenue> = None;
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
                    .filter(|v| v.quote_address == GOLIATH_AMM_ADDRESS)
                {
                    stats.goliath_snapshots += 1;
                    last_venue = Some(venue.clone());
                }
                for pool in &mut pools {
                    let o = apply_titan_snapshot(pool, &snapshot);
                    stats.quotes_applied += o.quotes_applied as u64;
                    stats.sequence_drops += o.sequence_drops as u64;
                    stats.stale_rejected += o.stale_rejected as u64;
                    stats.malformed_rejected += o.malformed_rejected as u64;
                }
            }
            Ok(Some(Err(e))) => {
                eprintln!("goliath live stream error: {e}");
            }
            Ok(None) => {
                stream = Box::pin(subscribe_overrides_stream(config.clone()));
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(_) => {}
        }

        if last_sample.elapsed() >= Duration::from_secs(sample_secs) {
            if let Some(venue) = last_venue.as_ref() {
                // Titan may send multiple quote updates for the same block
                // (pairSequences changes within one slot); sample every round
                // even when blockNumber did not advance.
                if venue.block_number.is_some()
                    && eth_provider.get_block_number().await? >= venue.block_number.unwrap_or(0)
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
                        eprintln!("goliath live sample error: {e}");
                    }
                }
            }
            last_sample = Instant::now();
        }

        if last_print.elapsed() >= Duration::from_secs(30) {
            println!(
                "goliath live progress snapshots={} goliath_snapshots={} quotes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} swapped_logs={} samples={} quotes_checked={} mismatches={} pair_dirs={}",
                stats.snapshots,
                stats.goliath_snapshots,
                stats.quotes_applied,
                stats.sequence_drops,
                stats.stale_rejected,
                stats.malformed_rejected,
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
        "goliath live final snapshots={} goliath_snapshots={} venues_seen={} quotes_applied={} sequence_drops={} stale_rejected={} malformed_rejected={} swapped_logs_applied={} samples={} sample_skips={} quotes_checked={} mismatches={} both_reverted={} pair_dirs={}",
        stats.snapshots,
        stats.goliath_snapshots,
        stats.venues_seen,
        stats.quotes_applied,
        stats.sequence_drops,
        stats.stale_rejected,
        stats.malformed_rejected,
        stats.swapped_logs_applied,
        stats.samples,
        stats.sample_skips,
        stats.quotes_checked,
        stats.quote_mismatches,
        stats.both_reverted,
        stats.pair_direction_quotes.len()
    );
    for f in &stats.first_failures {
        println!("goliath live first failure: {f}");
    }

    assert!(stats.snapshots > 0, "no Titan v2 snapshots received");
    assert!(
        stats.goliath_snapshots > 0,
        "no Goliath venue snapshots received"
    );
    assert!(stats.quotes_applied > 0, "no Goliath quote applied");
    assert!(stats.samples > 0, "no Goliath live quote samples");
    assert!(stats.quotes_checked > 0, "no Goliath live quotes checked");
    assert_eq!(stats.quote_mismatches, 0, "Goliath live quote mismatches");
    assert_eq!(
        stats.pair_direction_quotes.len(),
        8,
        "live run did not cover all 4 pairs x 2 directions"
    );
    for count in stats.pair_direction_quotes.values() {
        assert!(*count > 0, "pair direction not sampled");
    }
    Ok(())
}
