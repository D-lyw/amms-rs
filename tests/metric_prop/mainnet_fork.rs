//! Metric propAMM mainnet quote parity + chain reconcile tests.
//!
//! Run with an Ethereum RPC (Titan stateOverride is fetched from the public
//! Titan endpoint):
//! `ETHEREUM_RPC_URL=https://... cargo test --test metric_prop -- --nocapture`
//! Tests skip when no RPC env is configured.

use std::{collections::HashMap, sync::Arc};

use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    network::{Ethereum, TransactionBuilder},
    primitives::{address, map::B256HashMap, Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    },
    sol,
    sol_types::{SolCall, SolValue},
};
use amms::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use amms::dispatch::amm::AMM;
use amms::propamms::metric_prop::{
            quote::quote_for_pool, swap::swap_exact_out_mut, titan::apply_titan_snapshot,
            types::METRIC_SWAP_QUOTER, MetricPropPool,
        };
use amms::state_space::{
        sync_services::reconcile_metric_pools_once, titan_stream::TitanOverridesSnapshot,
        StateSpace,
    };
use eyre::{eyre, Result};
use tokio::sync::RwLock;

pub(crate) const WETH_USDC: Address = address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c");
pub(crate) const ETHFI_USDC: Address = address!("0x4f061B8E26eb762ed593d76c7567d54F320B9781");
pub(crate) const CBBTC_USDC: Address = address!("0x4569F53B00f3250BDA1328240e8e713AFbd1f787");
pub(crate) const USDC_USDT: Address = address!("0xaef2ad7aBB651945e6D24276715f25BDED0ad41e");
const PREVIOUSLY_UNSUPPORTED_WETH_USDC: Address =
    address!("0x96C711603887913f45Bc06dE445Cb1CBdEE1BD73");

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMetricSwapQuoterProbe {
        function quoteLiveExactInSingle(
            address pool,
            address sender,
            bool zeroForOne,
            uint128 amountIn,
            uint128 priceLimitX64
        ) external returns (uint256 amountIn_, uint256 amountOut);

        function quoteLiveExactOutSingle(
            address pool,
            address sender,
            bool zeroForOne,
            uint128 amountOutDesired,
            uint128 priceLimitX64
        ) external returns (uint256 amountIn_, uint256 amountOut);
    }
}

pub(crate) fn rpc_url() -> Option<String> {
    dotenv::dotenv().ok();
    [
        "METRIC_FORK_RPC_URL",
        "ETHEREUM_RPC_URL",
        "ETHEREUM_PROVIDER",
    ]
    .into_iter()
    .find_map(|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
}

pub(crate) fn build_state_override(
    snapshot: &TitanOverridesSnapshot,
    pool_filter: Option<Address>,
) -> StateOverride {
    let mut so = StateOverride::default();
    for venue in &snapshot.venues {
        let is_metric = venue
            .maker
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case("Metric"))
            .unwrap_or(false);
        if !is_metric {
            continue;
        }
        if let Some(pool) = pool_filter {
            // Quoter 只读该 pool 的 oracle / source 状态；只带命中它的 venue
            // 的 stateOverride，避免每次调用都发送全部 Metric venue 的大对象。
            if !venue.priced_addresses.contains(&pool) && venue.quote_address != pool {
                continue;
            }
        }
        for (addr, acc) in &venue.accounts {
            let entry: &mut AccountOverride = so.entry(*addr).or_default();
            if let Some(b) = acc.balance {
                entry.balance = Some(b);
            }
            if let Some(n) = acc.nonce {
                entry.nonce = Some(n);
            }
            if !acc.state_diff.is_empty() {
                let m: &mut B256HashMap<B256> =
                    entry.state_diff.get_or_insert_with(Default::default);
                for (k, v) in &acc.state_diff {
                    m.insert(*k, B256::from(v.to_be_bytes::<32>()));
                }
            }
            if !acc.state.is_empty() {
                let m: &mut B256HashMap<B256> = entry.state.get_or_insert_with(Default::default);
                for (k, v) in &acc.state {
                    m.insert(*k, B256::from(v.to_be_bytes::<32>()));
                }
            }
        }
    }
    so
}

pub(crate) async fn fetch_metric_snapshot() -> Result<TitanOverridesSnapshot> {
    let url = std::env::var("TITAN_RPC_URL")
        .unwrap_or_else(|_| "https://eu.data.titanbuilder.xyz/data".into());
    let resp: serde_json::Value = reqwest::Client::new()
        .post(&url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "method": "titan_getPammVenues", "params": []
        }))
        .send()
        .await?
        .json()
        .await?;
    let result = resp
        .get("result")
        .ok_or_else(|| eyre!("no result in Titan response: {resp}"))?;
    TitanOverridesSnapshot::parse(result).map_err(|e| eyre!("parse Titan snapshot: {e}"))
}

pub(crate) async fn wait_for_block<P: Provider<Ethereum>>(provider: &P, block: u64) -> Result<()> {
    loop {
        if provider.get_block_number().await? >= block {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

pub(crate) async fn quoter_exact_in<P: Provider<Ethereum> + Clone>(
    provider: &P,
    snapshot: &TitanOverridesSnapshot,
    block: u64,
    pool: Address,
    zero_for_one: bool,
    amount_in: u128,
) -> Result<U256> {
    let call = IMetricSwapQuoterProbe::quoteLiveExactInSingleCall {
        pool,
        sender: pool,
        zeroForOne: zero_for_one,
        amountIn: amount_in,
        priceLimitX64: if zero_for_one { 0 } else { u128::MAX },
    };
    let tx = TransactionRequest::default()
        .with_to(METRIC_SWAP_QUOTER)
        .with_input(Bytes::from(call.abi_encode()));
    let out = provider
        .call(tx)
        .block(BlockId::Number(BlockNumberOrTag::Number(block)))
        .overrides(build_state_override(snapshot, Some(pool)))
        .await?;
    let (_q_in, q_out): (U256, U256) = SolValue::abi_decode(&out)?;
    Ok(q_out)
}

pub(crate) async fn quoter_exact_out<P: Provider<Ethereum> + Clone>(
    provider: &P,
    snapshot: &TitanOverridesSnapshot,
    block: u64,
    pool: Address,
    zero_for_one: bool,
    amount_out: u128,
) -> Result<(U256, U256)> {
    let call = IMetricSwapQuoterProbe::quoteLiveExactOutSingleCall {
        pool,
        sender: pool,
        zeroForOne: zero_for_one,
        amountOutDesired: amount_out,
        priceLimitX64: if zero_for_one { 0 } else { u128::MAX },
    };
    let tx = TransactionRequest::default()
        .with_to(METRIC_SWAP_QUOTER)
        .with_input(Bytes::from(call.abi_encode()));
    let out = provider
        .call(tx)
        .block(BlockId::Number(BlockNumberOrTag::Number(block)))
        .overrides(build_state_override(snapshot, Some(pool)))
        .await?;
    let decoded: (U256, U256) = SolValue::abi_decode(&out)?;
    Ok(decoded)
}

#[tokio::test]
async fn mainnet_quote_matrix_matches_metric_quoter() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!(
            "skip metric_prop mainnet fork quote test: set METRIC_FORK_RPC_URL/ETHEREUM_RPC_URL"
        );
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let pool_addresses = [WETH_USDC, ETHFI_USDC, CBBTC_USDC, USDC_USDT];
    // Titan 快照不一定每个 tick 都携带所有 venue/feed；缺失时换下一份快照重试。
    for attempt in 1..=8 {
        let snapshot = fetch_metric_snapshot().await?;
        let block = snapshot
            .block_number
            .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
        wait_for_block(&provider, block).await?;
        let block_id = BlockId::Number(block.into());

        let mut pools = Vec::new();
        let mut missing = None;
        for pool_addr in pool_addresses {
            let mut pool = MetricPropPool::new(pool_addr)
                .init(block_id, provider.clone())
                .await?;
            assert!(
                pool.provider.model.is_supported(),
                "{pool_addr}: provider not supported"
            );
            let outcome = apply_titan_snapshot(&mut pool, &snapshot);
            if outcome.readings_applied == 0 || quote_for_pool(&pool).is_err() {
                missing = Some(pool_addr);
                break;
            }
            pools.push((pool_addr, pool));
        }
        if let Some(pool_addr) = missing {
            eprintln!(
                "metric_prop quote matrix attempt {attempt}: snapshot block {block} did not cover {pool_addr}; retrying"
            );
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            continue;
        }

        for (pool_addr, pool) in pools {
            let token0 = pool.token0();
            let token1 = pool.token1();
            let unit0 = 10u128.pow(pool.decimals0 as u32);
            let unit1 = 10u128.pow(pool.decimals1 as u32);
            // exact-in matrix: both directions, two sizes.
            for (zero_for_one, amount_in) in [
                (true, unit0 / 1_000),
                (true, unit0 / 100),
                (false, unit1),
                (false, unit1 * 10),
            ] {
                let (token_in, token_out) = if zero_for_one {
                    (token0, token1)
                } else {
                    (token1, token0)
                };
                let local = pool
                    .simulate_swap(token_in, token_out, U256::from(amount_in))
                    .unwrap_or_else(|e| {
                        panic!("{pool_addr} exactIn {zero_for_one} {amount_in}: {e}")
                    });
                let onchain = quoter_exact_in(
                    &provider,
                    &snapshot,
                    block,
                    pool_addr,
                    zero_for_one,
                    amount_in,
                )
                .await?;
                assert_eq!(
                    local, onchain,
                    "{pool_addr} exactIn zeroForOne={zero_for_one} amountIn={amount_in}"
                );
            }

            // exact-out: both directions.
            for (zero_for_one, amount_out) in [(true, unit1), (false, unit0 / 100)] {
                let (token_in, token_out) = if zero_for_one {
                    (token0, token1)
                } else {
                    (token1, token0)
                };
                let mut local_pool = pool.clone();
                let local = swap_exact_out_mut(
                    &mut local_pool,
                    token_in,
                    token_out,
                    U256::from(amount_out),
                )
                .unwrap_or_else(|e| {
                    panic!("{pool_addr} exactOut {zero_for_one} {amount_out}: {e}")
                });
                let (q_in, q_out) = quoter_exact_out(
                    &provider,
                    &snapshot,
                    block,
                    pool_addr,
                    zero_for_one,
                    amount_out,
                )
                .await?;
                assert_eq!(
                    local.amount_in_effective, q_in,
                    "{pool_addr} exactOut zeroForOne={zero_for_one} amountOut={amount_out}"
                );
                assert_eq!(
                    local.amount_out, q_out,
                    "{pool_addr} exactOut actual out mismatch (requested={amount_out})"
                );
            }
        }
        return Ok(());
    }
    Err(eyre!(
        "no Titan Metric snapshot covered {:?} in 8 attempts",
        pool_addresses
    ))
}

#[tokio::test]
async fn chain_reconcile_populates_provider_state_without_titan() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!(
            "skip metric_prop chain reconcile test: set METRIC_FORK_RPC_URL/ETHEREUM_RPC_URL"
        );
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let head = provider.get_block_number().await?;
    let block_id = BlockId::Number(head.into());
    let pool_addresses = [WETH_USDC, ETHFI_USDC, CBBTC_USDC, USDC_USDT];
    let state = Arc::new(RwLock::new(StateSpace::default()));
    let mut pools = Vec::new();
    let mut before_freshness = Vec::new();
    for address in pool_addresses {
        let pool = MetricPropPool::new(address)
            .init(block_id, provider.clone())
            .await?;
        assert!(pool.oracle_readings.is_empty());
        before_freshness.push((
            address,
            pool.last_synced_block,
            pool.last_block_number,
            pool.target_block_time,
        ));
        pools.push(pool);
    }
    {
        let mut write = state.write().await;
        for pool in pools {
            write.insert_amm(AMM::MetricPropPool(pool));
        }
    }

    let stats = reconcile_metric_pools_once::<Ethereum, _>(&state, &provider).await?;
    assert_eq!(stats.pools, pool_addresses.len());
    assert_eq!(stats.errors, 0);
    assert!(
        stats.oracle_reading_changes > 0,
        "chain reconcile did not fetch any oracle reading"
    );
    let guard = state.read().await;
    for (address, last_synced, last_block_number, target_block_time) in before_freshness {
        let Some(AMM::MetricPropPool(pool)) = guard.get(&address) else {
            panic!("pool {address} missing")
        };
        assert!(
            !pool.oracle_readings.is_empty(),
            "{address}: chain reconcile fetched no oracle reading"
        );
        assert!(
            !pool.oracle_guards.is_empty(),
            "{address}: chain reconcile fetched no priceGuard"
        );
        assert_eq!(
            pool.last_synced_block, last_synced,
            "{address}: reconcile must not move last_synced_block"
        );
        assert_eq!(
            pool.last_block_number, last_block_number,
            "{address}: chain reconcile only refreshes provider/oracle fields; it must not promote pool-storage freshness"
        );
        assert_eq!(
            pool.target_block_time, target_block_time,
            "{address}: chain reconcile must not advance the quote target time without rereading slot0/bins"
        );
        assert!(
            pool.venue_sequences.is_empty(),
            "{address}: reconcile must not touch Titan venue sequences"
        );
    }
    Ok(())
}

#[tokio::test]
async fn metric_init_rejects_unsupported_provider() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric init rejection test: set ETHEREUM_RPC_URL");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let snapshot = fetch_metric_snapshot().await?;
    let block = snapshot
        .block_number
        .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
    wait_for_block(&provider, block).await?;

    let result = MetricPropPool::new(PREVIOUSLY_UNSUPPORTED_WETH_USDC)
        .init(BlockId::Number(block.into()), provider)
        .await;
    match result {
        Ok(pool) => {
            assert!(
                pool.provider.model.is_supported(),
                "init returned an unsupported provider"
            );
            eprintln!(
                "metric init: {PREVIOUSLY_UNSUPPORTED_WETH_USDC} is now supported; skip rejection assertion"
            );
            Ok(())
        }
        Err(AMMError::UnsupportedProvider { provider, reason }) => {
            eprintln!("metric init rejected unsupported provider {provider}: {reason}");
            Ok(())
        }
        Err(e) => Err(eyre!(
            "expected UnsupportedProvider for {PREVIOUSLY_UNSUPPORTED_WETH_USDC}, got: {e}"
        )),
    }
}

#[tokio::test]
async fn metric_init_batch_only_returns_supported_pools() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric init batch test: set ETHEREUM_RPC_URL");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let snapshot = fetch_metric_snapshot().await?;
    let block = snapshot
        .block_number
        .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
    wait_for_block(&provider, block).await?;

    let batch = vec![
        AMM::MetricPropPool(MetricPropPool::new(WETH_USDC)),
        AMM::MetricPropPool(MetricPropPool::new(PREVIOUSLY_UNSUPPORTED_WETH_USDC)),
    ];
    let out = amms::propamms::metric_prop::batch::init_batch::<Ethereum, _>(
        batch,
        BlockId::Number(block.into()),
        provider,
    )
    .await?;

    let mut saw_supported = false;
    for amm in out {
        let AMM::MetricPropPool(pool) = amm else {
            panic!("init_batch returned a non-Metric pool")
        };
        assert!(
            pool.provider.model.is_supported(),
            "init_batch returned unsupported provider for {}",
            pool.pool_address
        );
        if pool.pool_address == WETH_USDC {
            saw_supported = true;
        }
        if pool.pool_address == PREVIOUSLY_UNSUPPORTED_WETH_USDC {
            eprintln!(
                "metric init batch: {PREVIOUSLY_UNSUPPORTED_WETH_USDC} is now supported and included"
            );
        }
    }
    assert!(
        saw_supported,
        "init_batch did not return the supported WETH/USDC pool"
    );
    Ok(())
}

#[tokio::test]
async fn metric_batch_init_matches_single_init() -> Result<()> {
    let Some(rpc) = rpc_url() else {
        eprintln!("skip metric batch parity test: set ETHEREUM_RPC_URL");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc.parse()?);
    let snapshot = fetch_metric_snapshot().await?;
    let block = snapshot
        .block_number
        .ok_or_else(|| eyre!("Titan Metric snapshot has no block number"))?;
    wait_for_block(&provider, block).await?;
    let block_id = BlockId::Number(block.into());

    let addresses = [
        WETH_USDC,
        ETHFI_USDC,
        CBBTC_USDC,
        USDC_USDT,
        PREVIOUSLY_UNSUPPORTED_WETH_USDC,
    ];
    let batch_input: Vec<AMM> = addresses
        .iter()
        .map(|address| AMM::MetricPropPool(MetricPropPool::new(*address)))
        .collect();
    let batch = amms::propamms::metric_prop::batch::init_batch::<Ethereum, _>(
        batch_input,
        block_id,
        provider.clone(),
    )
    .await?;
    let batch_map: HashMap<Address, MetricPropPool> = batch
        .into_iter()
        .map(|amm| {
            let AMM::MetricPropPool(pool) = amm else {
                panic!("init_batch returned a non-Metric pool")
            };
            (pool.pool_address, pool)
        })
        .collect();

    let mut supported = 0usize;
    let mut unsupported = 0usize;
    for address in addresses {
        match MetricPropPool::new(address)
            .init(block_id, provider.clone())
            .await
        {
            Ok(single) => {
                supported += 1;
                let batch_pool = batch_map
                    .get(&address)
                    .ok_or_else(|| eyre!("batch init omitted supported pool {address}"))?;
                let single_json = serde_json::to_value(&single)?;
                let batch_json = serde_json::to_value(batch_pool)?;
                assert_eq!(
                    batch_json, single_json,
                    "{address}: batch init differs from single init"
                );
            }
            Err(AMMError::UnsupportedProvider { .. }) => {
                unsupported += 1;
                assert!(
                    !batch_map.contains_key(&address),
                    "{address}: unsupported pool must be skipped by batch init"
                );
            }
            Err(e) => return Err(eyre!("single init failed for {address}: {e}")),
        }
    }
    assert!(
        supported >= 4,
        "expected at least the four representative pools"
    );
    eprintln!(
        "metric batch init parity: pools={} supported={supported} unsupported={unsupported}",
        addresses.len()
    );
    Ok(())
}
