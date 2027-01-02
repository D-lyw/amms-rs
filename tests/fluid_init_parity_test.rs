//! Live-chain parity check: the single-pool `init` path and the batched
//! `init_batch` / `sync_all_pools` path must produce identical FluidDexPool state
//! at the same block (same fields, same values).
//!
//! This is the regression guard for the batch path having missed
//! is_smart_* / is_swap_paused / utilization limits / utilization / revenue_cut.

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::Address,
    providers::{Provider, ProviderBuilder},
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::amms::fluid_dex::{FluidDexFactory, FluidDexPool, FLUID_DEX_RESOLVER};
use std::str::FromStr;

const POOLS: [(&str, &str); 2] = [
    ("0x0B1a513ee24972DAEf112bC777a5610d4325C9e7", "wstETH/ETH"),
    ("0x667701e51B4D1Ca244F17C78F7aB8744B4C99F9B", "USDC/USDT"),
];

fn pool_json(amm: &AMM) -> serde_json::Value {
    match amm {
        AMM::FluidDexPool(pool) => serde_json::to_value(pool).unwrap(),
        _ => panic!("expected FluidDexPool"),
    }
}

#[tokio::test]
async fn fluid_init_batch_matches_single_pool_init() -> eyre::Result<()> {
    dotenv::dotenv().ok();
    let Ok(url) = std::env::var("ETHEREUM_PROVIDER") else {
        println!("Skipping test: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(url.parse()?);

    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);
    println!("parity check at block {block}");

    // Reference: single-pool trait init (the path that always set all fields).
    let mut singles: Vec<AMM> = Vec::with_capacity(POOLS.len());
    for (addr, _) in POOLS {
        let pool = FluidDexPool::new(Address::from_str(addr)?, FLUID_DEX_RESOLVER);
        singles.push(
            AMM::FluidDexPool(pool)
                .init::<Ethereum, _>(block_id, provider.clone())
                .await?,
        );
    }

    // Batched path: init_batch -> sync_all_pools.
    let placeholders: Vec<AMM> = POOLS
        .iter()
        .map(|(addr, _)| {
            AMM::FluidDexPool(FluidDexPool::new(
                Address::from_str(addr).unwrap(),
                FLUID_DEX_RESOLVER,
            ))
        })
        .collect();
    let batch =
        FluidDexFactory::sync_all_pools::<Ethereum, _>(placeholders, block_id, provider.clone())
            .await?;

    assert_eq!(
        singles.len(),
        batch.len(),
        "batch returned wrong pool count"
    );

    let mut diff_count = 0usize;
    for ((addr, label), single) in POOLS.iter().zip(singles.iter()) {
        let addr = Address::from_str(addr)?;
        let batched = batch
            .iter()
            .find(|amm| amm.address() == addr)
            .unwrap_or_else(|| panic!("[{label}] missing from init_batch output"));

        let init_json = pool_json(single);
        let batch_json = pool_json(batched);
        if init_json == batch_json {
            println!("[{label}] init == init_batch (all serialized fields)");
            continue;
        }

        diff_count += 1;
        let init_obj = init_json.as_object().unwrap();
        let batch_obj = batch_json.as_object().unwrap();
        let mut keys: Vec<&String> = init_obj.keys().chain(batch_obj.keys()).collect();
        keys.sort();
        keys.dedup();
        for k in keys {
            if init_obj.get(k) != batch_obj.get(k) {
                println!(
                    "[{label}] DIFF {k}: init={:?} init_batch={:?}",
                    init_obj.get(k),
                    batch_obj.get(k)
                );
            }
        }
    }
    assert_eq!(
        diff_count, 0,
        "init_batch output differs from single-pool init output"
    );
    Ok(())
}
