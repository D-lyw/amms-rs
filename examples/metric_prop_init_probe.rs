//! Metric propAMM M1 探针：`getImmutables` + slot0/bins + provider 分类 + Titan stateDiff 解码。
//!
//! 用法：
//!   ETH_RPC_URL=https://... cargo run --example metric_prop_init_probe -- [pool]
//!
//! 默认验证 WETH/USDC 池 `0x2639…56C6c`（AnchoredPriceProvider 1.1.0）与
//! ETHFI/USDC 池 `0x4f06…9781`（PriceProvider 1.1.0）。

use alloy::providers::Provider;
use alloy::{
    eips::BlockId,
    primitives::{address, Address},
    providers::ProviderBuilder,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::propamms::metric_prop::{
        provider::MetricPriceProviderModel,
        titan::{decode_reading_from_snapshot, metric_venue_quote_addresses},
        MetricPropPool,
    };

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

    let arg = std::env::args().nth(1);
    let pools: Vec<Address> = if let Some(p) = arg {
        vec![p.parse()?]
    } else {
        vec![
            address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"), // WETH/USDC anchored 1.1.0
            address!("0x4f061B8E26eb762ed593d76c7567d54F320B9781"), // ETHFI/USDC regular 1.1.0
        ]
    };

    for pool_addr in pools {
        println!("\n===== pool {pool_addr} =====");
        let block = BlockId::latest();
        let pool = MetricPropPool::new(pool_addr)
            .init(block, provider.clone())
            .await?;

        println!(
            "tokens: {} / {} (decimals {} / {})",
            pool.token0(),
            pool.token1(),
            pool.decimals0,
            pool.decimals1
        );
        println!(
            "bins range: {}..={} ({} bins loaded), curBinIdx={} curPos={} distE6={}",
            pool.immutables.lowest_bin,
            pool.immutables.highest_bin,
            pool.bin_states.len(),
            pool.slot0.cur_bin_idx,
            pool.slot0.cur_pos_in_bin,
            pool.slot0.cur_bin_dist_e6,
        );
        println!(
            "slot0: pause={} spreadFeeE6={} notionalE8={} asymX8={}",
            pool.slot0.pause_level,
            pool.slot0.spread_fee_e6,
            pool.slot0.notional_fee_e8,
            pool.slot0.bid_ask_ref_asymmetry_x8,
        );
        println!(
            "binTotals: t0={} t1={}; provider={} version={:?} supported={}",
            pool.bin_totals.scaled_token0,
            pool.bin_totals.scaled_token1,
            pool.provider.address,
            pool.provider.version,
            pool.provider.model.is_supported(),
        );
        match &pool.provider.model {
            MetricPriceProviderModel::PriceProviderV1(c) => println!(
                "  PriceProviderV1 oracle={} feed={} maxTimeDelta={} marginStep={} confidence={}",
                c.offchain_oracle,
                c.offchain_feed_id,
                c.max_time_delta,
                c.margin_step,
                c.confidence_param
            ),
            MetricPriceProviderModel::AnchoredPriceProvider(c) => println!(
                "  AnchoredPriceProvider oracle={} base={} quote={} source={} staleness={}/{}",
                c.offchain_oracle,
                c.base_feed_id,
                c.quote_feed_id,
                c.source,
                c.base_max_staleness,
                c.quote_max_staleness
            ),
            MetricPriceProviderModel::NoExpiryHalfSpread(c) => println!(
                "  NoExpiryHalfSpread oracle={} feed={} confidence={}",
                c.offchain_oracle, c.offchain_feed_id, c.confidence_param
            ),
            MetricPriceProviderModel::Unsupported(u) => println!("  Unsupported: {}", u.reason),
        }
        if let Some(active) = pool.active_bin_state() {
            println!(
                "active bin state: t0={} t1={} lenE6={} addBuyE6={} addSellE6={}",
                active.token0_balance_scaled,
                active.token1_balance_scaled,
                active.length_e6,
                active.add_fee_buy_e6,
                active.add_fee_sell_e6
            );
        }

        // Titan: 用 RPC 拿一次 venues，看这个池的 feed 是否能解码（不写入池，仅诊断）。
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
        let snap = amms::state_space::titan_stream::TitanOverridesSnapshot::parse(
            resp.get("result")
                .ok_or_else(|| eyre::eyre!("no titan result"))?,
        )?;
        println!(
            "Titan Metric quote addresses: {:?}",
            metric_venue_quote_addresses(&snap)
        );
        for feed in pool.provider.model.feed_ids() {
            match decode_reading_from_snapshot(&snap, feed) {
                Some(r) => println!(
                    "  feed {feed} -> price_e8={} spread0={} spread1={} tsMs={}",
                    r.price_e8, r.spread0, r.spread1, r.timestamp_ms
                ),
                None => println!("  feed {feed} -> no reading in this snapshot"),
            }
        }
    }

    Ok(())
}
