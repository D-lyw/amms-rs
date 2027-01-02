use alloy::{eips::BlockId, primitives::Address, providers::ProviderBuilder};
use amms::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use amms::dispatch::amm::AMM;
use amms::amms::balancer_v3::{BalancerV3Error, BalancerV3Factory, BalancerV3Pool, BalancerV3PoolType};
use std::str::FromStr;

#[tokio::test]
async fn test_balancer_v3_pause_at_fixed_ethereum_block() -> eyre::Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_endpoint) = std::env::var("ETHEREUM_PROVIDER") else {
        println!("Skipping test: ETHEREUM_PROVIDER not set");
        return Ok(());
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);
    let block = BlockId::from(26_676_624u64);
    let vault = Address::from_str("0xbA1333333333a1BA1108E8412f11850A5C319bA9")?;
    let pool_address = Address::from_str("0x57c23c58b1d8c3292c15becf07c62c5c52457a42")?;

    let pool = BalancerV3Pool::new(pool_address, vault, BalancerV3PoolType::Weighted)
        .init(block, provider.clone())
        .await?;

    assert!(pool.vault_paused);
    assert!(pool.pool_paused);
    assert!(pool.is_paused());

    let token_in = pool.token_list[0];
    let token_out = pool.token_list[1];
    assert!(matches!(
        pool.simulate_swap(token_in, token_out, alloy::primitives::U256::from(1))
            .unwrap_err(),
        AMMError::BalancerV3Error(BalancerV3Error::VaultPaused)
    ));
    assert!(pool.spot_price(token_in, token_out).is_err());
    assert!(pool.calculate_price(token_in, token_out).is_err());
    assert!(!pool.has_sufficient_liquidity());

    let batch = BalancerV3Factory::init_batch(
        vec![AMM::BalancerV3Pool(BalancerV3Pool::new(
            pool_address,
            vault,
            BalancerV3PoolType::Weighted,
        ))],
        block,
        provider,
    )
    .await?;
    let initialized = batch
        .into_iter()
        .find_map(|amm| match amm {
            AMM::BalancerV3Pool(pool) => Some(pool),
            _ => None,
        })
        .ok_or_else(|| eyre::eyre!("paused pool was filtered out"))?;
    assert!(initialized.vault_paused);
    assert!(initialized.pool_paused);

    Ok(())
}
