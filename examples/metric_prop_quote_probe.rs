//! Metric propAMM 本地 quote / simulate 对拍探针。
//!
//! 用法：`ETH_RPC_URL=... cargo run --example metric_prop_quote_probe -- [pool] [amount] [zeroForOne]`
//!
//! 流程：init 池 → 拉一份 Titan 快照 → apply → 本地 quote / simulate →
//! 等快照的 blockNumber 出块后，用同一份 stateOverride 调 `MetricOmmSwapQuoter`
//! 做 on-chain 对拍。

use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    network::TransactionBuilder,
    primitives::map::B256HashMap,
    primitives::{Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::state::{AccountOverride, StateOverride},
    sol,
    sol_types::{SolCall, SolValue},
};
use amms::core::amm::AutomatedMarketMaker;
use amms::propamms::metric_prop::{
        quote::quote_for_pool,
        titan::{apply_titan_snapshot, metric_venue_quote_addresses},
        types::METRIC_SWAP_QUOTER,
        MetricPropPool,
    };
use amms::state_space::titan_stream::TitanOverridesSnapshot;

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

fn build_state_override(snapshot: &TitanOverridesSnapshot) -> StateOverride {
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
    let amount: U256 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| U256::from(1_000_000_000_000_000_000u128)); // 1e18
    let zero_for_one = std::env::args()
        .nth(3)
        .map(|s| s != "false")
        .unwrap_or(true);

    println!("pool={pool_addr} amount={amount} zeroForOne={zero_for_one}");

    // 先取快照（要保证 snapshot 的 block 还没出块 / 或正好是下一个块）。
    let client = reqwest::Client::new();
    let resp: serde_json::Value = client
        .post("https://eu.data.titanbuilder.xyz/data")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "method": "titan_getPammVenues", "params": []
        }))
        .send()
        .await?
        .json()
        .await?;
    let snapshot = TitanOverridesSnapshot::parse(
        resp.get("result")
            .ok_or_else(|| eyre::eyre!("no titan result"))?,
    )?;
    println!(
        "snapshot: slot={:?} block={:?} metric_venues={:?}",
        snapshot.slot,
        snapshot.block_number,
        metric_venue_quote_addresses(&snapshot)
    );

    let mut pool = MetricPropPool::new(pool_addr)
        .init(BlockId::latest(), provider.clone())
        .await?;
    println!(
        "init: bins={} curBin={} provider_supported={}",
        pool.bin_states.len(),
        pool.slot0.cur_bin_idx,
        pool.provider.model.is_supported()
    );
    match &pool.provider.model {
        amms::propamms::metric_prop::MetricPriceProviderModel::PriceProviderV1(_) => {
            println!("provider: PriceProviderV1")
        }
        amms::propamms::metric_prop::MetricPriceProviderModel::AnchoredPriceProvider(c) => {
            println!(
                "provider: AnchoredPriceProvider source={} source_model_supported={}",
                c.source,
                c.source_model.is_supported()
            );
        }
        amms::propamms::metric_prop::MetricPriceProviderModel::NoExpiryHalfSpread(c) => {
            println!(
                "provider: NoExpiryHalfSpread feed={} confidence={}",
                c.offchain_feed_id, c.confidence_param
            );
        }
        amms::propamms::metric_prop::MetricPriceProviderModel::Unsupported(u) => {
            println!("provider: Unsupported: {}", u.reason)
        }
    }

    let outcome = apply_titan_snapshot(&mut pool, &snapshot);
    println!(
        "apply: readings={} seq_drops={} missing={} affected={:?}",
        outcome.readings_applied,
        outcome.sequence_drops,
        outcome.missing_readings,
        outcome.affected_pools
    );
    println!(
        "oracle_readings: {} (anchor+source), target_block_time={}",
        pool.oracle_readings.len(),
        pool.target_block_time
    );

    match quote_for_pool(&pool) {
        Ok(q) => println!(
            "local quote: bid={} ask={} ref={}  (float ref={})",
            q.bid,
            q.ask,
            q.reference,
            q.reference as f64 / (1u128 << 64) as f64
        ),
        Err(e) => println!("local quote ERROR: {e}"),
    }

    match pool.simulate_swap(
        if zero_for_one {
            pool.token0()
        } else {
            pool.token1()
        },
        if zero_for_one {
            pool.token1()
        } else {
            pool.token0()
        },
        amount,
    ) {
        Ok(out) => println!("local simulate_swap: amount_out={out}"),
        Err(e) => println!("local simulate_swap ERROR: {e}"),
    }
    match pool.simulate_swap_exact_out(
        if zero_for_one {
            pool.token0()
        } else {
            pool.token1()
        },
        if zero_for_one {
            pool.token1()
        } else {
            pool.token0()
        },
        amount,
    ) {
        Ok(amount_in) => println!("local simulate_swap_exact_out: amount_in={amount_in}"),
        Err(e) => println!("local simulate_swap_exact_out ERROR: {e}"),
    }

    // 等 snapshot.blockNumber 出块，再带同样的 stateOverride 调 quoter。
    if let Some(bn) = snapshot.block_number {
        loop {
            let head = provider.get_block_number().await?;
            if head >= bn {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        let so = build_state_override(&snapshot);
        let sender = pool_addr;
        let price_limit: u128 = if zero_for_one { 0 } else { u128::MAX };
        let amount_u128: u128 = amount.try_into().unwrap_or(u128::MAX);
        let call = IMetricSwapQuoterProbe::quoteLiveExactInSingleCall {
            pool: pool_addr,
            sender,
            zeroForOne: zero_for_one,
            amountIn: amount_u128,
            priceLimitX64: price_limit,
        };
        let tx = alloy::rpc::types::TransactionRequest::default()
            .with_to(METRIC_SWAP_QUOTER)
            .with_input(Bytes::from(call.abi_encode()));
        match provider
            .call(tx)
            .block(BlockId::Number(BlockNumberOrTag::Number(bn)))
            .overrides(so)
            .await
        {
            Ok(out) => {
                let (q_in, q_out): (U256, U256) = SolValue::abi_decode(&out)?;
                println!("quoter amountIn={} amountOut={}", q_in, q_out)
            }
            Err(e) => println!("quoter ERROR: {e}"),
        }

        let call_out = IMetricSwapQuoterProbe::quoteLiveExactOutSingleCall {
            pool: pool_addr,
            sender,
            zeroForOne: zero_for_one,
            amountOutDesired: amount_u128,
            priceLimitX64: price_limit,
        };
        let tx_out = alloy::rpc::types::TransactionRequest::default()
            .with_to(METRIC_SWAP_QUOTER)
            .with_input(Bytes::from(call_out.abi_encode()));
        match provider
            .call(tx_out)
            .block(BlockId::Number(BlockNumberOrTag::Number(bn)))
            .overrides(build_state_override(&snapshot))
            .await
        {
            Ok(out) => {
                let (q_in, q_out): (U256, U256) = SolValue::abi_decode(&out)?;
                println!("quoter exactOut amountIn={} amountOut={}", q_in, q_out)
            }
            Err(e) => println!("quoter exactOut ERROR: {e}"),
        }
    }

    Ok(())
}
