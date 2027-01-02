//! GoliathAMM mainnet-fork 真实 swap 路径验证。
//!
//! 所有四个 pair 在 block `26,693,489` 都是 active（expiry = ts+1），所以这个
//! fork 可以一次性覆盖 4 对 × 双向。测试用 `eth_call` 模拟真实非 view 的
//! `GoliathAMM.swap(...)`，只通过 stateOverride 给 router 补 tokenIn 余额
//! （push-payment 语义），不改 slot0/expiry。
//!
//! 前置（本地 anvil，fork block 26,693,489）：
//! ```text
//! anvil --fork-url <ETH_RPC> --fork-block-number 26693489 --port 8549
//! GOLIATH_FORK_RPC_URL=http://127.0.0.1:8549 \
//!   AMMS_CODEGEN=0 cargo test --test goliath_prop fork_swap -- --nocapture
//! ```
//!
//! 同时校验 `GoliathAMM.quote()`（无 override）、本地 `simulate_swap` 与
//! `swap` 返回值逐 wei 一致，并保留 8 个活跃方向样本的预期值。

use std::str::FromStr;

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, map::B256HashMap, Address, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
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
        factory::GoliathPropFactory, IGoliathAmm, GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_USDT,
        GOLIATH_WBTC, GOLIATH_WETH,
    };
use eyre::Result;

const BLOCK: u64 = 26_693_489;
const BLOCK_TS: u64 = 1_798_033_739;
const BLOCK_SLOT: u64 = 15_934_143;

const RECIPIENT: Address = address!("0x000000000000000000000000000000000000bEEF");
const SENDER: Address = address!("0x00000000000000000000000000000000000000A1");

fn fork_url() -> Option<String> {
    std::env::var("GOLIATH_FORK_RPC_URL").ok()
}

/// ERC20 `balanceOf(GOLIATH_AMM_ADDRESS)` 的 storage slot，来自 fork block
/// 26,693,489 上 `debug_traceCall(balanceOf, router)` 的最后一次 SLOAD。
/// 用 stateOverride 给 router 余额充值（swap 的 push-payment 需要 tokenIn
/// 已在 router），只影响 transfer，不改 slot0 / vault 余额。
fn router_balance_slot(token: Address) -> B256 {
    let raw = match token {
        GOLIATH_USDC => "0xc344a2005df3289286da8a03f1210046c64307205238187d2492d93d244b60e9",
        GOLIATH_WETH => "0x7c4acfa4296d1358600981f01dc24141498719dbd6bc230b8abb11281abb8cd2",
        GOLIATH_USDT => "0x3e34184bcb3e88afe620c66c51fa073fccf1c9c98d1c2d8d59f41712a7690284",
        GOLIATH_WBTC => "0x2bc492796cca319e37a641f294d11e00d224f0264815214a3bfaf7d3fc2747e6",
        _ => panic!("no router balance slot for {token}"),
    };
    B256::from_str(raw).unwrap()
}

fn fund_router_override(token_in: Address) -> StateOverride {
    let mut state_diff = B256HashMap::default();
    state_diff.insert(
        router_balance_slot(token_in),
        B256::from(U256::from(10u128).pow(U256::from(30u8))),
    );
    let mut overrides = StateOverride::default();
    overrides.insert(
        token_in,
        AccountOverride {
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );
    overrides
}

async fn quote_on_fork<P: Provider + Clone>(
    provider: &P,
    block: BlockId,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Result<U256> {
    let data = IGoliathAmm::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount_in,
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .to(GOLIATH_AMM_ADDRESS)
        .from(SENDER)
        .input(data.into());
    let out = provider.call(tx).block(block).await?;
    if out.len() < 32 {
        eyre::bail!("short quote return: {out:?}");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn swap_on_fork<P: Provider + Clone>(
    provider: &P,
    block: BlockId,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Result<U256> {
    let data = IGoliathAmm::swapCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount_in,
        minAmountOut: U256::ZERO,
        recipient: RECIPIENT,
        deadline: U256::from(BLOCK_TS),
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .to(GOLIATH_AMM_ADDRESS)
        .from(SENDER)
        .input(data.into());
    let out = provider
        .call(tx)
        .overrides(fund_router_override(token_in))
        .block(block)
        .await?;
    if out.len() < 32 {
        eyre::bail!("short swap return: {out:?}");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

#[tokio::test]
async fn test_goliath_fork_real_swap_path() -> Result<()> {
    let Some(url) = fork_url() else {
        println!("SKIP: GOLIATH_FORK_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(url.parse()?);
    let head = provider.get_block_number().await?;
    if head != BLOCK {
        println!("SKIP: expected fork block {BLOCK}, got {head}");
        return Ok(());
    }
    let header = provider
        .get_block(BlockId::from(BLOCK))
        .await?
        .ok_or_else(|| eyre::eyre!("fork block {BLOCK} missing"))?;
    assert_eq!(header.header.timestamp, BLOCK_TS);
    assert_eq!(
        (BLOCK_TS - amms::propamms::goliath_prop::GOLIATH_BEACON_GENESIS_TS)
            / amms::propamms::goliath_prop::GOLIATH_SECS_PER_SLOT,
        BLOCK_SLOT
    );

    let start = BlockId::from(BLOCK);
    let factory = GoliathPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start, provider.clone())
        .await?;
    assert_eq!(discovered.len(), 4, "factory discovery should find 4 pairs");
    let initialized = Variant::GoliathPropPool
        .init_batch::<Ethereum, _>(discovered, start, provider.clone())
        .await?;
    let mut pools: Vec<_> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::GoliathPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 4);

    for p in &mut pools {
        // init_batch 是链上 bootstrap，按设计清空 Titan quote 身份；fork 上真实的
        // active slot0 可作为"目标块 == BLOCK"的报价快照。这里显式补上身份，
        // 复刻 Titan 已应用后的语义（并测试 freshness gate 本身）。
        assert!(p.expiry > BLOCK_TS, "pair not active at fork block");
        p.quote_slot = Some(BLOCK_SLOT);
        p.quote_block = Some(BLOCK);
        p.pair_sequence = U256::from(1);
        p.observe_target_block(BLOCK);
        assert!(p.quote_is_fresh());
    }

    // 4 对 × 双向；金额与预期输出来自 fork block 的链上 quote。
    let cases = [
        (GOLIATH_USDC, GOLIATH_WETH, "1000000", "663845093999077"),
        (
            GOLIATH_WETH,
            GOLIATH_USDC,
            "100000000000000000",
            "150625380",
        ),
        (
            GOLIATH_WETH,
            GOLIATH_USDT,
            "100000000000000000",
            "150773527",
        ),
        (GOLIATH_USDT, GOLIATH_WETH, "1000000", "663166408488136"),
        (GOLIATH_WBTC, GOLIATH_USDC, "10000000", "4684566683"),
        (GOLIATH_USDC, GOLIATH_WBTC, "1000000", "2134"),
        (GOLIATH_WBTC, GOLIATH_USDT, "10000000", "4689236279"),
        (GOLIATH_USDT, GOLIATH_WBTC, "1000000", "2132"),
    ];

    for (token_in, token_out, amount, expected) in cases {
        let amount = U256::from_str(amount)?;
        let expected = U256::from_str(expected)?;
        let p = pools
            .iter()
            .find(|p| {
                (p.token0 == token_in && p.token1 == token_out)
                    || (p.token0 == token_out && p.token1 == token_in)
            })
            .ok_or_else(|| eyre::eyre!("no pool for {token_in}/{token_out}"))?;
        let local = p.simulate_swap(token_in, token_out, amount)?;
        assert_eq!(
            local, expected,
            "local quote mismatch {token_in}->{token_out} amount={amount}"
        );
        let chain_quote = quote_on_fork(&provider, start, token_in, token_out, amount).await?;
        assert_eq!(
            chain_quote, local,
            "fork quote != local {token_in}->{token_out} amount={amount}"
        );
        let from_swap = swap_on_fork(&provider, start, token_in, token_out, amount).await?;
        assert_eq!(
            from_swap, local,
            "fork swap != local quote {token_in}->{token_out} amount={amount}"
        );
        println!("goliath fork swap {token_in}->{token_out} amount={amount} out={from_swap}");
    }
    println!("goliath fork: {} real swap cases matched", cases.len());

    // 超过实际库存容量的边界：USDC→WETH 的最大非零输入为 187,231,702,116
    // raw（187,231.7 USDC），`out=124169264400170725317` 仍 <= vault WETH
    // 余额 124169264400410973472；下一 wei 的 quote 为 0、swap revert
    // "insufficient output"，没有 partial fill，也不是 Ok(0)。
    let usdc_weth = pools
        .iter()
        .find(|p| p.token0 == GOLIATH_USDC && p.token1 == GOLIATH_WETH)
        .expect("USDC/WETH missing");
    let max_ok = U256::from(187_231_702_116u128);
    let expected_max = U256::from(124_169_264_400_170_725_317u128);
    assert_eq!(
        usdc_weth.simulate_swap(GOLIATH_USDC, GOLIATH_WETH, max_ok)?,
        expected_max
    );
    assert_eq!(
        quote_on_fork(&provider, start, GOLIATH_USDC, GOLIATH_WETH, max_ok).await?,
        expected_max
    );
    assert_eq!(
        swap_on_fork(&provider, start, GOLIATH_USDC, GOLIATH_WETH, max_ok).await?,
        expected_max
    );

    let too_big = U256::from(187_231_702_117u128);
    assert_eq!(
        quote_on_fork(&provider, start, GOLIATH_USDC, GOLIATH_WETH, too_big).await?,
        U256::ZERO,
        "quote above vault capacity must be view-zero"
    );
    assert!(
        usdc_weth
            .simulate_swap(GOLIATH_USDC, GOLIATH_WETH, too_big)
            .is_err(),
        "simulate_swap must mirror swap revert, not Ok(0)"
    );
    assert!(
        swap_on_fork(&provider, start, GOLIATH_USDC, GOLIATH_WETH, too_big)
            .await
            .is_err(),
        "swap above vault capacity must revert"
    );
    println!("goliath fork: capacity boundary matched (max nonzero / next revert)");

    assert_eq!(provider.get_block_number().await?, BLOCK);
    Ok(())
}
