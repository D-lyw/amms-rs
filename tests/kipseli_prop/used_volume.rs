//! 同块累计输入量（quoteEngine 的 per-block `used[tokenIn]`）的真实主网对比。
//!
//! block 26705386 先发生 WBTC->USDC 的 Swapped（amountIn=2,585,727），
//! 随后的 WBTC sell quote 会先读该 used 值。引擎的真实公式是：
//! `stage1(used+amount) - stage1(used)`，其中 `stage1` 本身（含 tier discount
//! 与 buy 的 spread）要先各自做整数 floor。
//!
//! 运行：`ETHEREUM_PROVIDER=<archive-rpc> cargo test --test kipseli_prop used_volume -- --nocapture`

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, Address, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::Filter,
};
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
};
use amms::propamms::kipseli_prop::{
        types::IKipseliWrapper, KipseliPropPool, KIPSELI_BEACON_GENESIS_TS, KIPSELI_SECS_PER_SLOT,
        KIPSELI_SWAPPED_EVENT, KIPSELI_USDC, KIPSELI_VENUE_ADDRESS,
    };
use eyre::Result;

const BLOCK: u64 = 26_705_386;
const TS: u64 = 1_798_177_595;
const USED_WBTC: u64 = 2_585_727;
const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

#[tokio::test]
#[ignore = "requires an archive Ethereum RPC"]
async fn test_same_block_used_volume_matches_block_26705386_quote() -> Result<()> {
    let Ok(url) = std::env::var("ETHEREUM_PROVIDER").or_else(|_| std::env::var("ETHEREUM_RPC_URL"))
    else {
        println!("SKIP: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(url.parse()?);
    let block_id = BlockId::from(BLOCK);
    let header = provider
        .get_block(block_id)
        .await?
        .ok_or_else(|| eyre::eyre!("block {BLOCK} missing"))?;
    assert_eq!(header.header.timestamp, TS);

    // Recover the used value from the real Swapped log, not just hardcode it.
    let logs = provider
        .get_logs(
            &Filter::new()
                .address(KIPSELI_VENUE_ADDRESS)
                .from_block(BLOCK)
                .to_block(BLOCK)
                .event_signature(KIPSELI_SWAPPED_EVENT),
        )
        .await?;
    let used_from_log: U256 = logs
        .iter()
        .filter(|l| {
            l.topics().len() >= 4
                && Address::from_word(l.topics()[2]) == WBTC
                && Address::from_word(l.topics()[3]) == KIPSELI_USDC
        })
        .map(|l| U256::from_be_slice(&l.data().data[..32]))
        .sum();
    assert_eq!(used_from_log, U256::from(USED_WBTC));

    let amms = vec![AMM::KipseliPropPool(KipseliPropPool::new(
        KIPSELI_VENUE_ADDRESS,
        WBTC,
        KIPSELI_USDC,
    ))];
    let out = Variant::KipseliPropPool
        .init_batch::<Ethereum, _>(amms, block_id, provider.clone())
        .await?;
    let AMM::KipseliPropPool(mut p) = out.into_iter().next().unwrap() else {
        unreachable!()
    };
    let slot = (TS - KIPSELI_BEACON_GENESIS_TS) / KIPSELI_SECS_PER_SLOT;
    p.lane_slot = Some(slot);
    p.lane_block = Some(BLOCK);
    p.observe_target_block(BLOCK);
    p.used_block = Some(BLOCK);
    if p.token0 == WBTC {
        p.block_used0 = used_from_log;
    } else {
        p.block_used1 = used_from_log;
    }
    assert!(p.lane_is_fresh_at(TS));

    let wrapper = IKipseliWrapper::new(KIPSELI_VENUE_ADDRESS, provider.clone());
    for (amount, expected) in [
        (1_000_000u64, 497_510_308u64),
        (10_000_000, 4_974_825_691),
        (100_000_000, 49_736_077_226),
    ] {
        let amount = U256::from(amount);
        let local = p
            .quote_exact_in(WBTC, KIPSELI_USDC, amount)
            .ok_or_else(|| eyre::eyre!("no local quote"))?;
        let chain = wrapper
            .quote(WBTC, KIPSELI_USDC, amount)
            .block(block_id)
            .call()
            .await?;
        assert_eq!(local, U256::from(expected));
        assert_eq!(local, chain);
    }
    println!("kipseli used-volume block {BLOCK}: 3 quotes match with used={USED_WBTC}");
    Ok(())
}
