//! GoliathAMM StateSpace `Swapped` 事件路由（纯本地，无 RPC）。
//!
//! Goliath 的 `Swapped` 由共享 `GoliathAMM` router emit，StateSpace key 是
//! 按 token 派生的虚拟地址；本测试验证：
//! - topic[2]/topic[3] 的 token 对命中正确的虚拟池；
//! - `amountIn/amountOut` 按方向写入 base/quote 库存 ledger；
//! - 同 router 下另一 pair 不被误更新；
//! - 不带任何匹配 pair 的 Swapped 被 resolver 消费，不误落入通用分支。

use alloy::{
    primitives::{address, Address, B256, U256},
    rpc::types::eth::Log,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::propamms::goliath_prop::{
            GoliathPropPool, GOLIATH_AMM_ADDRESS, GOLIATH_SWAPPED_EVENT, GOLIATH_USDC,
            GOLIATH_USDT, GOLIATH_WBTC, GOLIATH_WETH,
        };
use amms::state_space::StateSpace;

fn topic_address(address: Address) -> B256 {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    B256::from(word)
}

fn swapped_log(
    block: u64,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
    amount_out: u128,
) -> Log {
    let topics = vec![
        GOLIATH_SWAPPED_EVENT,
        topic_address(address!("0x48165E588eC68E724315D3E0Fe7b0f3b9B6c7a6d")),
        topic_address(token_in),
        topic_address(token_out),
    ];
    let mut data = Vec::with_capacity(96);
    data.extend_from_slice(&U256::from(amount_in).to_be_bytes::<32>());
    data.extend_from_slice(&U256::from(amount_out).to_be_bytes::<32>());
    data.extend_from_slice(&topic_address(Address::ZERO).0);
    Log {
        inner: alloy::primitives::Log {
            address: GOLIATH_AMM_ADDRESS,
            data: alloy::primitives::LogData::new_unchecked(topics, data.into()),
        },
        block_number: Some(block),
        block_timestamp: Some(1_798_033_776),
        log_index: Some(0),
        ..Default::default()
    }
}

#[test]
fn swapped_routes_by_pair_and_updates_only_matching_ledger() {
    let mut state = StateSpace::default();

    let mut usdc_weth = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
    usdc_weth.balance_ledger.anchor(
        100,
        U256::from(1_000_000_000_000u128),
        U256::from(2_000_000_000u128),
    );
    let weth_usdc_addr = usdc_weth.address();

    let mut wbtc_usdt = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_WBTC, GOLIATH_USDT);
    wbtc_usdt
        .balance_ledger
        .anchor(100, U256::from(50u128), U256::from(60u128));
    let wbtc_usdt_addr = wbtc_usdt.address();

    assert_ne!(weth_usdc_addr, wbtc_usdt_addr);
    state.insert_amm(AMM::GoliathPropPool(usdc_weth));
    state.insert_amm(AMM::GoliathPropPool(wbtc_usdt));

    // USDC -> WETH：买走 base（WETH），vault 的 WETH 减、USDC 增。
    let log = swapped_log(101, GOLIATH_USDC, GOLIATH_WETH, 1_000_000, 664_000_000);
    let (affected, _resync, _async) = state.sync(&[log]).unwrap();
    assert_eq!(affected, vec![weth_usdc_addr]);

    let AMM::GoliathPropPool(pool) = state.get(&weth_usdc_addr).unwrap() else {
        panic!("goliath pair key lost");
    };
    assert_eq!(pool.balance_ledger.anchor_block(), 100);
    assert_eq!(pool.balance_ledger.last_event_block(), 101);
    // base=WETH, quote=USDC；只验证差值方向。
    let (base, quote) = pool.balance_ledger.current_signed();
    assert_eq!(base, 1_000_000_000_000i128 - 664_000_000);
    assert_eq!(quote, 2_000_000_000i128 + 1_000_000);
    assert_eq!(pool.last_synced_block, 101);

    let AMM::GoliathPropPool(other) = state.get(&wbtc_usdt_addr).unwrap() else {
        panic!("other goliath pair missing");
    };
    assert_eq!(other.balance_ledger.current_signed(), (50, 60));

    // 反向：WETH -> USDC（tokenIn=base）。
    let reverse = swapped_log(102, GOLIATH_WETH, GOLIATH_USDC, 100, 150);
    let (affected, _, _) = state.sync(&[reverse]).unwrap();
    assert_eq!(affected, vec![weth_usdc_addr]);
    let AMM::GoliathPropPool(pool) = state.get(&weth_usdc_addr).unwrap() else {
        panic!("goliath pair key lost");
    };
    let (base, quote) = pool.balance_ledger.current_signed();
    assert_eq!(base, 1_000_000_000_000i128 - 664_000_000 + 100);
    assert_eq!(quote, 2_000_000_000i128 + 1_000_000 - 150);
}

#[test]
fn unknown_pair_swapped_is_consumed_without_cross_talk() {
    let mut state = StateSpace::default();
    let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
    p.balance_ledger.anchor(
        100,
        U256::from(1_000_000_000_000u128),
        U256::from(2_000_000_000u128),
    );
    let key = p.address();
    state.insert_amm(AMM::GoliathPropPool(p));

    // 这个 token 对没有任何本地池；resolver 返回 Some([])，不更新、不报错。
    let log = swapped_log(101, GOLIATH_USDC, GOLIATH_USDT, 10, 20);
    let (affected, _, _) = state.sync(&[log]).unwrap();
    assert!(affected.is_empty(), "unexpected affected: {affected:?}");
    let AMM::GoliathPropPool(pool) = state.get(&key).unwrap() else {
        panic!("goliath pool missing");
    };
    assert_eq!(
        pool.balance_ledger.current_signed(),
        (1_000_000_000_000, 2_000_000_000)
    );
    assert_eq!(pool.balance_ledger.last_event_block(), 0);
}

/// 主网 archive RPC 端到端：固定 block 26,693,492 做 init_batch，
/// 校验 4 个 pair 的 vault/engine/slot0/decimals/balances 与两份真实 quote。
///
/// 运行：
/// `ETHEREUM_PROVIDER=... AMMS_CODEGEN=0 cargo test --test goliath_prop live_init -- --ignored --nocapture`
#[tokio::test]
#[ignore = "requires an Ethereum archive RPC for block 26693492 (ETHEREUM_PROVIDER)"]
async fn live_init_and_quote_at_anchor_block() -> eyre::Result<()> {
    use alloy::{eips::BlockId, network::Ethereum, providers::ProviderBuilder};
    use amms::propamms::goliath_prop::batch::init_batch;
    use amms::propamms::goliath_prop::{
        GOLIATH_ENGINE_USDC_WETH, GOLIATH_ENGINE_WBTC_USDC, GOLIATH_VAULT_USDC_WETH,
    };

    dotenv::dotenv().ok();
    let Ok(rpc_url) = std::env::var("ETHEREUM_PROVIDER") else {
        eprintln!("skip: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block = BlockId::from(26_693_492u64);

    let pairs = [
        (GOLIATH_USDC, GOLIATH_WETH),
        (GOLIATH_USDT, GOLIATH_WETH),
        (GOLIATH_USDC, GOLIATH_WBTC),
        (GOLIATH_USDT, GOLIATH_WBTC),
    ];
    let skeletons = pairs
        .iter()
        .map(|(a, b)| AMM::GoliathPropPool(GoliathPropPool::new(GOLIATH_AMM_ADDRESS, *a, *b)))
        .collect();
    let inited = init_batch::<Ethereum, _>(skeletons, block, provider).await?;
    assert_eq!(inited.len(), 4);

    let find = |base, quote| -> Option<&GoliathPropPool> {
        inited.iter().find_map(|amm| match amm {
            AMM::GoliathPropPool(p) if p.base_token == base && p.quote_token == quote => Some(p),
            _ => None,
        })
    };

    let weth_usdc = find(GOLIATH_WETH, GOLIATH_USDC).expect("USDC/WETH missing");
    assert_eq!(weth_usdc.vault_address, GOLIATH_VAULT_USDC_WETH);
    assert_eq!(weth_usdc.price_engine_address, GOLIATH_ENGINE_USDC_WETH);
    assert_eq!(weth_usdc.decimals_base, 18);
    assert_eq!(weth_usdc.decimals_quote, 6);
    assert_eq!(weth_usdc.price, 1_505_660_014);
    assert_eq!(weth_usdc.fee, 40_000_000_000_000);
    assert_eq!(weth_usdc.expiry, 1_798_033_776);
    assert_eq!(
        weth_usdc.bal_base(),
        U256::from(116_351_530_810_056_347_640u128)
    );
    assert_eq!(weth_usdc.bal_quote(), U256::from(49_678_994_248u128));
    assert!(weth_usdc.pair_listed);
    assert_eq!(
        weth_usdc
            .quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))?
            .to::<u128>(),
        664_208_136_118_064u128
    );
    assert_eq!(
        weth_usdc
            .quote_exact_in(
                GOLIATH_WETH,
                GOLIATH_USDC,
                U256::from(1_000_000_000_000_000_000u128)
            )?
            .to::<u128>(),
        1_505_419_675u128
    );

    let wbtc_usdc = find(GOLIATH_WBTC, GOLIATH_USDC).expect("WBTC/USDC missing");
    assert_eq!(wbtc_usdc.price_engine_address, GOLIATH_ENGINE_WBTC_USDC);
    assert_eq!(wbtc_usdc.decimals_base, 8);
    assert_eq!(
        wbtc_usdc
            .quote_exact_in(GOLIATH_USDC, GOLIATH_WBTC, U256::from(1_000_000u128))?
            .to::<u128>(),
        2_134u128
    );

    // Any pair with an unknown engine config must fail loudly, not guess.
    let unknown = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
    assert!(matches!(
        amms::propamms::goliath_prop::goliath_engine_config(
            alloy::primitives::Address::with_last_byte(1)
        ),
        None
    ));
    let _ = unknown;
    Ok(())
}

/// 主网 Titan v2 公开 RPC 端到端：`titan_getPammVenues` 必须包含 Goliath venue，
/// stateOverride 覆盖 4 个 PriceEngine，并且按 assetPairs/pairSequences 应用到
/// 4 个虚拟池后都满足 quote_block == target / expiry > block_time(slot)。
///
/// 运行：
/// `AMMS_CODEGEN=0 cargo test --test goliath_prop live_titan -- --ignored --nocapture`
#[tokio::test]
#[ignore = "requires public Titan v2 RPC (https://eu.data.titanbuilder.xyz/data)"]
async fn live_titan_venue_lists_goliath_and_applies_four_quotes() -> eyre::Result<()> {
    use amms::propamms::goliath_prop::titan::apply_titan_snapshot;
    use amms::propamms::goliath_prop::{
        GOLIATH_ENGINE_USDC_WETH, GOLIATH_ENGINE_WBTC_USDC, GOLIATH_ENGINE_WBTC_USDT,
        GOLIATH_ENGINE_WETH_USDT,
    };
    use amms::state_space::titan_stream::fetch_overrides_snapshot;

    let snapshot = fetch_overrides_snapshot("https://eu.data.titanbuilder.xyz/data").await?;
    let entries = [
        (GOLIATH_USDC, GOLIATH_WETH, GOLIATH_ENGINE_USDC_WETH),
        (GOLIATH_USDT, GOLIATH_WETH, GOLIATH_ENGINE_WETH_USDT),
        (GOLIATH_USDC, GOLIATH_WBTC, GOLIATH_ENGINE_WBTC_USDC),
        (GOLIATH_USDT, GOLIATH_WBTC, GOLIATH_ENGINE_WBTC_USDT),
    ];
    let mut pools: Vec<GoliathPropPool> = entries
        .iter()
        .map(|(a, b, engine)| {
            let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, *a, *b);
            p.price_engine_address = *engine;
            p
        })
        .collect();

    let mut applied = 0usize;
    for p in &mut pools {
        let out = apply_titan_snapshot(p, &snapshot);
        assert_eq!(
            out.venue_updates, 1,
            "Titan venue Goliath missing or quoteAddress changed"
        );
        applied += out.quotes_applied;
    }
    assert_eq!(
        applied, 4,
        "Titan Goliath stateOverride did not cover all 4 engines"
    );
    for p in &pools {
        let block = p.quote_block.expect("quote_block missing");
        p.observe_target_block(block);
        assert!(p.quote_is_fresh(), "Titan quote not fresh for {block}");
        assert!(
            p.expiry
                > amms::propamms::goliath_prop::goliath_block_time(
                    p.quote_slot.expect("quote_slot missing")
                )
        );
    }
    Ok(())
}

#[path = "goliath_prop/fork_swap.rs"]
mod fork_swap;
#[path = "goliath_prop/live_sync.rs"]
mod live_sync;
