//! MetaDEX03 Slipstream V3 pool tests.
//!
//! RPC-gated parity tests: initialize a pool at a fixed block, verify the local
//! next-block first-swap dynamic fee against the swap hook view, then compare
//! local V3 swap simulation with the deployed Metaquoter.

use alloy::{
    eips::BlockId,
    primitives::{
        address,
        aliases::{I24, U160},
        Address, Bytes, I256, U256,
    },
    providers::{Provider, ProviderBuilder},
    sol,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::amms::metadex_slipstream_v3::MetadexSlipstreamV3Pool;
use eyre::Result;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexSlipstreamQuoter {
        function quoteExactInputSingleV3(
            address pool,
            address tokenIn,
            uint256 amountIn,
            uint160 sqrtPriceLimitX96
        ) external returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed);
        function quoteExactOutputSingleV3(
            address pool,
            address tokenIn,
            uint256 amountOut,
            uint160 sqrtPriceLimitX96
        ) external returns (uint256 amountIn, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexSlipstreamFeeHook {
        struct SwapParams {
            address caller;
            address recipient;
            bool zeroForOne;
            int256 amountSpecified;
            uint160 sqrtPriceLimitX96;
            bytes data;
            uint160 sqrtPriceX96;
            int24 tick;
        }
        function blockFee(address pool, uint256 blockNumber) external view returns (uint256);
        function getBeforeSwapFee(address pool, SwapParams memory swapParams) external view returns (uint24);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexSlipstreamFactoryView {
        function getPoolSwapHook(address pool) external view returns (address);
    }
}

const ETH_CL_FACTORY: Address = address!("F4Fd2E6c5B60c5b365cd1B96DD6245E6D60414c2");
const BASE_CL_FACTORY: Address = address!("9CB220581b91b0C83223012FE69688b92aD07a76");
const METAQUOTER: Address = address!("1dDfeC5058180C207F55BB77D95AcDd0d8227868");

async fn check_pool(
    provider: impl alloy::providers::Provider<alloy::network::Ethereum> + Clone + 'static,
    factory: Address,
    pool_address: Address,
    label: &str,
    multipliers: &[u64],
) -> Result<()> {
    let latest = provider.get_block_number().await?;
    let factory_view = IMetadexSlipstreamFactoryView::new(factory, provider.clone());
    let hook_address = factory_view
        .getPoolSwapHook(pool_address)
        .call()
        .block(BlockId::from(latest))
        .await?;

    // Pick a recent block where the pool has no locked blockFee yet; only then
    // the hook fee is the next-block first-swap canonical fee.
    let mut chosen = None;
    for block_num in (latest.saturating_sub(5)..=latest).rev() {
        let hook = IMetadexSlipstreamFeeHook::new(hook_address, provider.clone());
        let block_fee = hook
            .blockFee(pool_address, U256::from(block_num))
            .call()
            .block(BlockId::from(block_num))
            .await?;
        if block_fee.is_zero() {
            chosen = Some(block_num);
            break;
        }
    }
    let Some(block_num) = chosen else {
        eprintln!("Skipping {label}: no recent block without a locked blockFee");
        return Ok(());
    };
    let block = BlockId::from(block_num);

    let amms = vec![AMM::MetadexSlipstreamV3Pool(MetadexSlipstreamV3Pool::new(
        pool_address,
    ))];
    let inited = MetadexSlipstreamV3Pool::init_batch(amms, block, provider.clone()).await?;
    let Some(AMM::MetadexSlipstreamV3Pool(pool)) = inited.into_iter().next() else {
        eprintln!("Skipping {label}: pool init returned no pool");
        return Ok(());
    };
    assert!(pool.fee_model_supported, "{label}: hook config not parsed");
    assert_ne!(
        pool.inner.factory_tick_spacing_fee, 0,
        "{label}: missing tick spacing fee"
    );

    let hook = IMetadexSlipstreamFeeHook::new(hook_address, provider.clone());

    let swap_params = IMetadexSlipstreamFeeHook::SwapParams {
        caller: Address::ZERO,
        recipient: Address::ZERO,
        zeroForOne: true,
        amountSpecified: I256::ZERO,
        sqrtPriceLimitX96: U160::ZERO,
        data: Bytes::new(),
        sqrtPriceX96: U160::ZERO,
        tick: I24::try_from(pool.inner.tick)?,
    };
    let chain_fee = hook
        .getBeforeSwapFee(pool_address, swap_params)
        .call()
        .block(block)
        .await?
        .to::<u32>();
    assert_eq!(
        pool.inner.fee, chain_fee,
        "{label}: local next-block first-swap fee {} != chain hook fee {}",
        pool.inner.fee, chain_fee
    );

    let quoter = IMetadexSlipstreamQuoter::new(METAQUOTER, provider.clone());
    for (token_in, token_out, decimals_in) in [
        (
            pool.inner.token_a.address,
            pool.inner.token_b.address,
            pool.inner.token_a.decimals,
        ),
        (
            pool.inner.token_b.address,
            pool.inner.token_a.address,
            pool.inner.token_b.decimals,
        ),
    ] {
        let one_unit = U256::from(10u64).pow(U256::from(decimals_in));
        for &multiplier in multipliers {
            let amount_in = one_unit * U256::from(multiplier);
            let quoted = quoter
                .quoteExactInputSingleV3(pool_address, token_in, amount_in, U160::ZERO)
                .block(block)
                .call()
                .await?;
            let local_out = pool.simulate_swap(token_in, token_out, amount_in)?;
            assert_eq!(
                local_out, quoted.amountOut,
                "{label}: exact-in mismatch amount_in={amount_in}"
            );

            let quoted_out = quoter
                .quoteExactOutputSingleV3(pool_address, token_in, quoted.amountOut, U160::ZERO)
                .block(block)
                .call()
                .await?;
            let local_in = pool.simulate_swap_exact_out(token_in, token_out, quoted.amountOut)?;
            assert_eq!(
                local_in, quoted_out.amountIn,
                "{label}: exact-out mismatch amount_out={}",
                quoted.amountOut
            );
        }
    }

    println!("{label}: fee and exact-in/exact-out match at block {block_num}");
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_quotes_match_ethereum() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("ETHEREUM_PROVIDER") else {
        eprintln!("skipping metadex_slipstream_v3 Ethereum test: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    // USDC/WETH 0.01% with a non-zero per-pool scaling factor.
    check_pool(
        provider,
        ETH_CL_FACTORY,
        address!("1409cac1c462045a9b8439672e21f3e0c48170ad"),
        "Ethereum dynamic-fee pool",
        &[1, 10, 100],
    )
    .await
}

#[tokio::test]
async fn metadex_slipstream_v3_quotes_match_base() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("BASE_PROVIDER") else {
        eprintln!("skipping metadex_slipstream_v3 Base test: BASE_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    check_pool(
        provider,
        BASE_CL_FACTORY,
        address!("03bf20662f76312aec31ef28d4a024e1eca108af"),
        "Base dynamic-fee pool",
        &[1, 10, 100],
    )
    .await
}

#[tokio::test]
async fn metadex_slipstream_v3_more_tick_spacings_ethereum() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("ETHEREUM_PROVIDER") else {
        eprintln!("skipping additional Ethereum tick-spacing tests: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    for (address, label) in [
        (
            address!("ba9abfdfb7c28e232d853d85c619e4248971aa31"),
            "Ethereum CL tickSpacing=50",
        ),
        (
            address!("1f9e5e57caf5f19f5119e725643f4bd47325f844"),
            "Ethereum CL tickSpacing=250",
        ),
    ] {
        check_pool(provider.clone(), ETH_CL_FACTORY, address, label, &[1, 10]).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_more_tick_spacings_base() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("BASE_PROVIDER") else {
        eprintln!("skipping additional Base tick-spacing tests: BASE_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    for (address, label) in [
        (
            address!("422df9aa896e883c9cdcbad309c0785b7364a1cf"),
            "Base CL tickSpacing=100",
        ),
        (
            address!("c85d5cb72d1aad6f152a8decad228ae4a59ac9b3"),
            "Base CL tickSpacing=200",
        ),
    ] {
        check_pool(provider.clone(), BASE_CL_FACTORY, address, label, &[1, 10]).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_batch_init_multiple_ethereum_pools() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("ETHEREUM_PROVIDER") else {
        eprintln!("skipping metadex_slipstream_v3 multi-pool init test: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block_num = provider.get_block_number().await?;
    let block = BlockId::from(block_num);
    let pool_addresses = [
        address!("1409cac1c462045a9b8439672e21f3e0c48170ad"),
        address!("1281c215bd70bef88430d2000da193cab5e7f87a"),
    ];
    let amms = pool_addresses
        .iter()
        .map(|address| AMM::MetadexSlipstreamV3Pool(MetadexSlipstreamV3Pool::new(*address)))
        .collect();
    let inited = MetadexSlipstreamV3Pool::init_batch(amms, block, provider).await?;
    assert_eq!(inited.len(), pool_addresses.len());
    for address in pool_addresses {
        assert!(inited.iter().any(|amm| amm.address() == address));
    }
    Ok(())
}
