//! Fermi 非池地址事件的 StateSpace 路由验证。
//!
//! Fermi 的报价 lane 来自 Titan，但 vault 余额来自 token 合约的 ERC20
//! `Transfer`，同块 last-trade 来自 Router `Swapped`，active 来自 Oracle
//! `PairActiveSet`。这些 emitter 都不是虚拟子池 key：只把 topic 加进
//! `sync_events` 不够，地址必须进入 query chunk，resolver 还要把它映射回池子。

use alloy::primitives::{address, Address, LogData, U256};
use alloy::rpc::types::eth::Log;
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::propamms::fermi_prop::{
            FermiPropPool, ERC20_TRANSFER_EVENT, FERMI_ORACLE_ADDRESS, FERMI_PAIR_ACTIVE_SET_EVENT,
            FERMI_ROUTER_ADDRESS, FERMI_SWAPPED_EVENT, FERMI_VAULT_ADDRESS,
        };
use amms::state_space::StateSpace;

const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
const WETH_USDT_POOL: Address = address!("0x000000000000000000000000000000000000A001");
const WBTC_USDT_POOL: Address = address!("0x000000000000000000000000000000000000A002");

fn address_topic(a: Address) -> alloy::primitives::B256 {
    let mut b = [0u8; 32];
    b[12..].copy_from_slice(a.as_slice());
    b.into()
}

fn pool(token_a: Address, virtual_address: Address) -> FermiPropPool {
    let mut p = FermiPropPool::new(FERMI_ROUTER_ADDRESS, token_a, USDT);
    p.oracle_address = FERMI_ORACLE_ADDRESS;
    p.vault_address = FERMI_VAULT_ADDRESS;
    p.virtual_address = virtual_address;
    p.active = true;
    p.vault_balances.insert(USDT, U256::from(1_000_000_000u64));
    p.vault_balances
        .insert(token_a, U256::from(1_000_000_000u64));
    p
}

fn log(address: Address, topics: Vec<alloy::primitives::B256>, data: Vec<u8>, block: u64) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address,
            data: LogData::new_unchecked(topics, data.into()),
        },
        block_number: Some(block),
        log_index: Some(1),
        transaction_index: Some(0),
        ..Default::default()
    }
}

#[test]
fn fermi_non_pool_events_route_to_virtual_pools() {
    let mut state = StateSpace::default();
    state.insert_amm(AMM::FermiPropPool(pool(WETH, WETH_USDT_POOL)));
    state.insert_amm(AMM::FermiPropPool(pool(WBTC, WBTC_USDT_POOL)));
    let router = FERMI_ROUTER_ADDRESS;

    // ERC20 Transfer: token contract emitter → both Fermi pools containing
    // USDT see the shared vault balance change.
    let transfer = log(
        USDT,
        vec![
            ERC20_TRANSFER_EVENT,
            address_topic(FERMI_VAULT_ADDRESS),
            address_topic(address!("0x00000000000000000000000000000000000000b0")),
        ],
        U256::from(100u64).to_be_bytes::<32>().to_vec(),
        100,
    );
    let (affected, _, _) = state.sync(&[transfer]).unwrap();
    assert!(affected.contains(&WETH_USDT_POOL));
    assert!(affected.contains(&WBTC_USDT_POOL));
    for addr in [WETH_USDT_POOL, WBTC_USDT_POOL] {
        let Some(AMM::FermiPropPool(p)) = state.get(&addr) else {
            unreachable!()
        };
        assert_eq!(p.vault_balances[&USDT], U256::from(999_999_900u64));
    }

    // Router Swapped: only the token pair matching the event is affected;
    // the other pool must not have its last-trade word touched.
    let swapped = log(
        router,
        vec![
            FERMI_SWAPPED_EVENT,
            address_topic(address!("0x00000000000000000000000000000000000000c0")),
            address_topic(WETH),
            address_topic(USDT),
        ],
        {
            let mut d = Vec::new();
            d.extend_from_slice(&U256::from(1_000u64).to_be_bytes::<32>());
            d.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
            d.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
            d
        },
        101,
    );
    let (affected, _, _) = state.sync(&[swapped]).unwrap();
    assert!(affected.contains(&WETH_USDT_POOL));
    assert!(!affected.contains(&WBTC_USDT_POOL));
    let Some(AMM::FermiPropPool(weth_pool)) = state.get(&WETH_USDT_POOL) else {
        unreachable!()
    };
    let Some(AMM::FermiPropPool(wbtc_pool)) = state.get(&WBTC_USDT_POOL) else {
        unreachable!()
    };
    assert_ne!(weth_pool.last_trade_word, U256::ZERO);
    assert_eq!(wbtc_pool.last_trade_word, U256::ZERO);

    // Oracle PairActiveSet: active flips only on the listed pair.
    let set_inactive = log(
        FERMI_ORACLE_ADDRESS,
        vec![
            FERMI_PAIR_ACTIVE_SET_EVENT,
            address_topic(WETH),
            address_topic(USDT),
        ],
        U256::ZERO.to_be_bytes::<32>().to_vec(),
        102,
    );
    let (affected, _, _) = state.sync(&[set_inactive]).unwrap();
    assert!(affected.contains(&WETH_USDT_POOL));
    assert!(!affected.contains(&WBTC_USDT_POOL));
    let Some(AMM::FermiPropPool(weth_pool)) = state.get(&WETH_USDT_POOL) else {
        unreachable!()
    };
    let Some(AMM::FermiPropPool(wbtc_pool)) = state.get(&WBTC_USDT_POOL) else {
        unreachable!()
    };
    assert!(!weth_pool.active);
    assert!(wbtc_pool.active);
}

#[test]
fn fermi_sync_events_cover_transfer_swapped_and_active() {
    let p = pool(WETH, WETH_USDT_POOL);
    let events = p.sync_events();
    assert!(events.contains(&ERC20_TRANSFER_EVENT));
    assert!(events.contains(&FERMI_SWAPPED_EVENT));
    assert!(events.contains(&FERMI_PAIR_ACTIVE_SET_EVENT));
}
