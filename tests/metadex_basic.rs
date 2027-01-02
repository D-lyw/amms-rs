//! MetaDEX03 Basic pool tests.
//!
//! The quote parity test is RPC-gated by `ETHEREUM_PROVIDER`; it compares local
//! `simulate_swap` / `simulate_swap_exact_out` with the on-chain total-fee views at
//! the same block.

use alloy::{
    eips::BlockId,
    primitives::{address, Address, U256},
    providers::{Provider, ProviderBuilder},
    sol,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::amms::metadex_basic::MetadexBasicPool;
use eyre::Result;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexBasicQuote {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getAmountOutWithTotalFee(uint256 amountIn, address tokenIn) external view returns (uint256);
        function getAmountInWithTotalFee(uint256 amountOut, address tokenOut) external view returns (uint256);
    }
}

async fn init_pool(
    pool_address: Address,
    provider: impl alloy::providers::Provider<alloy::network::Ethereum> + Clone + 'static,
    block: BlockId,
) -> Result<AMM> {
    let amms = vec![AMM::MetadexBasicPool(MetadexBasicPool::new(pool_address))];
    let mut inited = MetadexBasicPool::init_batch(amms, block, provider).await?;
    inited
        .pop()
        .ok_or_else(|| eyre::eyre!("batch init returned no pool"))
}

#[tokio::test]
async fn metadex_basic_quotes_match_chain() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("ETHEREUM_PROVIDER") else {
        eprintln!("skipping metadex_basic quote test: ETHEREUM_PROVIDER is not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block_num = provider.get_block_number().await?;
    let block = BlockId::from(block_num);

    // Ethereum Basic pools: USDC/stei stable and DAI/SHIB volatile.
    let pools = [
        (
            address!("26E9a8313b62dB29c7aaC1715E6fFc91d1f756c9"),
            "USDC/stei stable",
        ),
        (
            address!("F08aB15625B16430521b81a17A8a08f396E03d47"),
            "DAI/SHIB volatile",
        ),
        (
            address!("160312D5B2378beB469aEa1675aF9fe26033e1f9"),
            "Ethereum active volatile 1",
        ),
        (
            address!("F1f7273E506C3589E6C1240aD3b817d89033259a"),
            "Ethereum active volatile 2",
        ),
    ];

    for (pool_address, label) in pools {
        let amm = init_pool(pool_address, provider.clone(), block).await?;
        let AMM::MetadexBasicPool(pool) = &amm else {
            unreachable!("expected MetadexBasicPool");
        };
        assert!(
            !pool.token_a.address.is_zero(),
            "{label}: token_a not initialized"
        );
        assert!(
            !pool.token_b.address.is_zero(),
            "{label}: token_b not initialized"
        );

        let quote = IMetadexBasicQuote::new(pool_address, provider.clone());
        let token0 = pool.token_a.address;
        let token1 = pool.token_b.address;

        let reserve0 = pool.reserve_0;
        let reserve1 = pool.reserve_1;
        let base0 = (reserve0 / U256::from(1000u64)).max(U256::from(10_000u64));
        let base1 = (reserve1 / U256::from(1000u64)).max(U256::from(10_000u64));
        for (token_in, token_out, base) in [(token0, token1, base0), (token1, token0, base1)] {
            for multiplier in [1u64, 10u64, 100u64] {
                let amount = base * U256::from(multiplier);
                let onchain_out = quote
                    .getAmountOutWithTotalFee(amount, token_in)
                    .call()
                    .block(block)
                    .await?;
                let local_out = pool.simulate_swap(token_in, token_out, amount)?;
                assert_eq!(
                    local_out, onchain_out,
                    "{label}: exact-in mismatch (token_in={token_in:?}, amount={amount})"
                );

                let onchain_in = quote
                    .getAmountInWithTotalFee(onchain_out, token_out)
                    .call()
                    .block(block)
                    .await?;
                let local_in = pool.simulate_swap_exact_out(token_in, token_out, onchain_out)?;
                assert_eq!(
                    local_in, onchain_in,
                    "{label}: exact-out mismatch (token_out={token_out:?}, amount_out={onchain_out})"
                );
            }
        }

        println!("{label}: exact-in/exact-out match at block {block_num}");
    }

    Ok(())
}

#[tokio::test]
async fn metadex_basic_quotes_match_chain_base() -> Result<()> {
    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("BASE_PROVIDER") else {
        eprintln!("skipping Base metadex_basic quote test: BASE_PROVIDER is not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block_num = provider.get_block_number().await?;
    let block = BlockId::from(block_num);

    // Base Basic pools: WETH/... stable and .../USDC volatile.
    let pools = [
        (
            address!("45ADCE4be5f602273c6E883a4C94133309aF1D09"),
            "Base stable",
            true,
        ),
        (
            address!("F634058dC94e6BF8e828E27621320C423bC8B18E"),
            "Base volatile",
            false,
        ),
        (
            address!("A5e16dC9A5cae37563116D9407D8C73927675674"),
            "Base active stable",
            true,
        ),
    ];

    for (pool_address, label, expect_stable) in pools {
        let amm = init_pool(pool_address, provider.clone(), block).await?;
        let AMM::MetadexBasicPool(pool) = &amm else {
            unreachable!("expected MetadexBasicPool");
        };
        assert_eq!(pool.stable, expect_stable, "{label}: stable flag mismatch");
        assert!(
            !pool.token_a.address.is_zero(),
            "{label}: token_a not initialized"
        );

        let quote = IMetadexBasicQuote::new(pool_address, provider.clone());
        let token0 = pool.token_a.address;
        let token1 = pool.token_b.address;
        let amount0 = (pool.reserve_0 / U256::from(1000u64)).max(U256::from(10_000u64));
        let amount1 = (pool.reserve_1 / U256::from(1000u64)).max(U256::from(10_000u64));

        for (token_in, token_out, base) in [(token0, token1, amount0), (token1, token0, amount1)] {
            for multiplier in [1u64, 10u64, 100u64] {
                let amount = base * U256::from(multiplier);
                let onchain_out = quote
                    .getAmountOutWithTotalFee(amount, token_in)
                    .call()
                    .block(block)
                    .await?;
                let local_out = pool.simulate_swap(token_in, token_out, amount)?;
                assert_eq!(
                    local_out, onchain_out,
                    "{label}: exact-in mismatch (token_in={token_in:?}, amount={amount})"
                );

                let onchain_in = quote
                    .getAmountInWithTotalFee(onchain_out, token_out)
                    .call()
                    .block(block)
                    .await?;
                let local_in = pool.simulate_swap_exact_out(token_in, token_out, onchain_out)?;
                assert_eq!(
                    local_in, onchain_in,
                    "{label}: exact-out mismatch (token_out={token_out:?}, amount_out={onchain_out})"
                );
            }
        }
        println!("{label}: exact-in/exact-out match at block {block_num}");
    }
    Ok(())
}
