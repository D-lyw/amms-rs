//! Kipseli mainnet-fork 真实 swap 路径验证。
//!
//! 前置（本地 fork，块 `26705255`，timestamp `1798175999`）：
//! ```text
//! anvil --fork-url <ETH_RPC> --fork-block-number 26705254 --port 8546
//! # 将实际区块 26705255 的 PUR lane（slot0/slot1）写入 registry；
//! # 再 `evm_setNextBlockTimestamp 1798175999` + `evm_mine`。
//! KIPSELI_FORK_RPC_URL=http://127.0.0.1:8546 \
//!   cargo test --test kipseli_prop fork_swap -- --nocapture
//! ```
//!
//! 该 fork 保留 block 26705255 的交易前 vault 余额与真实 lane。测试会：
//! 1. 用 production factory/discover + init_batch 读取全部四个池；
//! 2. 调用 `KipseliPropPool::quote_exact_in`；
//! 3. 对 fork 上**非 view** `KipseliPropAMMWrapper.swap(...)` 做 eth_call，
//!    通过 stateOverride 给 wrapper 充值 tokenIn（只影响 transfer，不改 quote）；
//! 4. 逐位比较 swap 返回值与本地 quote；同时断言 block26705255 两个真实
//!    `Swapped` 输出（cbBTC 4557183750、WBTC 394727199）。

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
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::kipseli_prop::{
        factory::KipseliPropFactory, types::IKipseliWrapper, KipseliPropPool,
        KIPSELI_BEACON_GENESIS_TS, KIPSELI_QUOTE_ENGINE_ADDRESS, KIPSELI_SECS_PER_SLOT,
        KIPSELI_VENUE_ADDRESS,
    };
use eyre::Result;

const BLOCK: u64 = 26_705_255;
const BLOCK_TS: u64 = 1_798_175_999;
const BLOCK_SLOT: u64 = 15_945_998;

const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
const CBBTC: Address = address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const RECIPIENT: Address = address!("0x000000000000000000000000000000000000bEEF");
const SENDER: Address = address!("0x00000000000000000000000000000000000000A1");

fn fork_url() -> Option<String> {
    std::env::var("KIPSELI_FORK_RPC_URL")
        .ok()
        .or_else(|| std::env::var("ETHEREUM_PROVIDER").ok())
        .or_else(|| std::env::var("ETHEREUM_RPC_URL").ok())
}

/// ERC20 balance mapping slot for `balanceOf(KIPSELI_VENUE_ADDRESS)` at this
/// fork block. Derived from debug_traceCall of balanceOf and verified by
/// stateOverride substitution. Kept explicit so this fork test needs only
/// `eth_call` overrides.
fn wrapper_balance_slot(token: Address) -> B256 {
    let raw = match token {
        WETH => "0x7c65417c72593ef5badd1766923b3f1af316605e3ecf7176c4b39462c828596c",
        WBTC => "0xda4ffb050ac1e044ceb88c803575ac2ca87471cad38f1970373ba291b738dcb3",
        USDT => "0xc9b5bac00a59d297d576a037fd867b7e8c39d4d2b64f3cd208292b725a3e8c39",
        USDC | CBBTC => "0xf199a4585e1f347cf9a671797f12afc3ab1a9f5357ec9d21ae9dfabfedb5bcac",
        _ => panic!("no wrapper balance slot for {token}"),
    };
    B256::from_str(raw).unwrap()
}

fn fund_wrapper_override(token: Address) -> StateOverride {
    let mut state_diff = B256HashMap::default();
    state_diff.insert(
        wrapper_balance_slot(token),
        B256::from(U256::from(10u128).pow(U256::from(30u8))),
    );
    let mut overrides = StateOverride::default();
    overrides.insert(
        token,
        AccountOverride {
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );
    overrides
}

async fn swap_on_fork<P: Provider + Clone>(
    provider: &P,
    block: BlockId,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
) -> Result<U256> {
    let data = IKipseliWrapper::swapCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount_in,
        minOutAmount: U256::ZERO,
        recipient: RECIPIENT,
        deadline: U256::from(BLOCK_TS),
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .to(KIPSELI_VENUE_ADDRESS)
        .from(SENDER)
        .input(data.into());
    let out = provider
        .call(tx)
        .overrides(fund_wrapper_override(token_in))
        .block(block)
        .await?;
    if out.len() < 32 {
        eyre::bail!("short swap return: {out:?}");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

#[tokio::test]
async fn test_kipseli_fork_real_swap_path() -> Result<()> {
    let Some(url) = fork_url() else {
        println!("SKIP: KIPSELI_FORK_RPC_URL not set");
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
        (BLOCK_TS - KIPSELI_BEACON_GENESIS_TS) / KIPSELI_SECS_PER_SLOT,
        BLOCK_SLOT
    );

    let start = BlockId::from(BLOCK);
    let factory = KipseliPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(start, provider.clone())
        .await?;
    assert_eq!(
        discovered.len(),
        4,
        "factory discovery should union 4 pairs"
    );
    let initialized = Variant::KipseliPropPool
        .init_batch::<Ethereum, _>(discovered, start, provider.clone())
        .await?;
    let mut pools: Vec<KipseliPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::KipseliPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    pools.sort_by_key(|p| p.chunk_index);
    assert_eq!(pools.len(), 4);

    // Lane read by init_batch from the real PUR storage at this fork block.
    let expected_q = [
        52_703_915_610u64,
        1_666_620_664_139,
        33_538_164,
        1_666_584_367_474,
    ];
    let expected_spread = [12u16, 13, 10, 8];
    for (i, p) in pools.iter_mut().enumerate() {
        assert_eq!(p.chunk_index as usize, i);
        assert_eq!(p.price_q25, U256::from(expected_q[i]));
        assert_eq!(p.spread, expected_spread[i]);
        assert_eq!(p.lane_update_ts, BLOCK_TS);
        assert_eq!(p.min_slippage_in_bps, -3);
        assert_eq!(p.quote_engine, KIPSELI_QUOTE_ENGINE_ADDRESS);
        // init_batch intentionally leaves lane_block/lane_slot empty because
        // a real update needs Titan sequence semantics. The fork already has
        // the mined lane, so set the equivalent block anchor for this test.
        p.lane_slot = Some(BLOCK_SLOT);
        p.lane_block = Some(BLOCK);
        p.observe_target_block(BLOCK);
        assert!(p.lane_is_fresh_at(BLOCK_TS));
    }

    // Full four-pair × both-directions matrix, plus the two real Swapped
    // outputs from block 26705255.
    let cases = [
        (WETH, USDC, "100000000000000000", "157069231"), // 0.1 WETH
        (USDC, WETH, "1000000000", "636583740730391531"), // 1000 USDC
        (WBTC, USDC, "10000000", "4966107037"),          // 0.1 WBTC
        (USDC, WBTC, "1000000000", "2013169"),
        (USDT, USDC, "1000000000", "999533001"), // 1000 USDT
        (USDC, USDT, "1000000000", "1000345022"),
        (CBBTC, USDC, "10000000", "4966536698"), // 0.1 cbBTC
        (USDC, CBBTC, "1000000000", "2013223"),
        (CBBTC, USDC, "9175764", "4557183750"), // real Swapped logIndex 1072
        (WBTC, USDC, "794813", "394727199"),    // real Swapped logIndex 1129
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
        let local = p
            .quote_exact_in(token_in, token_out, amount)
            .ok_or_else(|| eyre::eyre!("no local quote for {token_in}->{token_out}"))?;
        assert_eq!(
            local, expected,
            "local quote mismatch {token_in}->{token_out} {amount}"
        );
        let from_swap = swap_on_fork(&provider, start, token_in, token_out, amount).await?;
        assert_eq!(
            from_swap, local,
            "fork swap != local quote {token_in}->{token_out} {amount}"
        );
        println!("kipseli fork swap {token_in}->{token_out} amount={amount} out={from_swap}");
    }
    println!("kipseli fork: {} real swap cases matched", cases.len());
    assert_eq!(provider.get_block_number().await?, BLOCK);
    Ok(())
}
