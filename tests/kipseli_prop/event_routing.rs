//! Kipseli wrapper `Swapped` 的 StateSpace 路由验证。
//!
//! 共享 vault 的 USDC 余额被任一 base/USDC 交换改变，因此 wrapper 的事件
//! 必须路由到全部 Kipseli 虚拟子池；只更新本交易 pair 的池会让另外三个
//! pair 的 quote cap 滞留在旧 USDC 余额上。

use alloy::primitives::{address, Address, LogData, U256};
use alloy::rpc::types::eth::Log;
use amms::{
    amms::{
        amm::{AutomatedMarketMaker, AMM},
        kipseli_prop::{
            KipseliPropPool, KIPSELI_ADJUSTER_ADDRESS, KIPSELI_BAD_PENALTY_SET_EVENT,
            KIPSELI_CURVE_SET_EVENT, KIPSELI_SWAPPED_EVENT, KIPSELI_VENUE_ADDRESS,
        },
    },
    state_space::StateSpace,
};

fn address_topic(a: Address) -> alloy::primitives::B256 {
    let mut b = [0u8; 32];
    b[12..].copy_from_slice(a.as_slice());
    b.into()
}

#[test]
fn adjuster_events_update_global_bad_penalty_and_single_base_curve() {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let cbbtc = address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
    let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

    let mut state = StateSpace::default();
    let mut addresses = Vec::new();
    let mut weth_addr = Address::ZERO;
    for base in [weth, wbtc, usdt, cbbtc] {
        let p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, base, usdc);
        let a = p.address();
        addresses.push(a);
        if base == weth {
            weth_addr = a;
        }
        state.insert_amm(AMM::KipseliPropPool(p));
    }

    let sender = address!("0x792031e3a96a35b57770442e2f709b65019a3545");
    let bad_log = Log {
        inner: alloy::primitives::Log {
            address: KIPSELI_ADJUSTER_ADDRESS,
            data: LogData::new_unchecked(
                vec![KIPSELI_BAD_PENALTY_SET_EVENT, address_topic(sender)],
                U256::from(1_400_000u64).to_be_bytes::<32>().to_vec().into(),
            ),
        },
        block_number: Some(26_705_333),
        block_timestamp: Some(1_798_175_999),
        log_index: Some(1),
        transaction_index: Some(0),
        ..Default::default()
    };
    let (affected, _, _) = state.sync(&[bad_log]).unwrap();
    assert_eq!(affected.len(), 4);
    for a in &addresses {
        let AMM::KipseliPropPool(p) = state.get(a).unwrap() else {
            unreachable!()
        };
        assert_eq!(p.bad_penalty_in_1m, U256::from(1_400_000u64));
    }

    let mut data = Vec::new();
    data.extend_from_slice(
        &(U256::from(2u8) * U256::from(10u8).pow(U256::from(18u8))).to_be_bytes::<32>(),
    );
    data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
    let curve_log = Log {
        inner: alloy::primitives::Log {
            address: KIPSELI_ADJUSTER_ADDRESS,
            data: LogData::new_unchecked(
                vec![
                    KIPSELI_CURVE_SET_EVENT,
                    address_topic(weth),
                    address_topic(sender),
                ],
                data.into(),
            ),
        },
        block_number: Some(26_705_334),
        block_timestamp: Some(1_798_175_999),
        log_index: Some(1),
        transaction_index: Some(0),
        ..Default::default()
    };
    let (affected, _, _) = state.sync(&[curve_log]).unwrap();
    assert_eq!(affected.len(), 1);
    assert!(affected.contains(&weth_addr));
    let AMM::KipseliPropPool(weth_pool) = state.get(&weth_addr).unwrap() else {
        unreachable!()
    };
    assert_eq!(
        weth_pool.slippage_a,
        U256::from(2u8) * U256::from(10u8).pow(U256::from(18u8))
    );
    for a in &addresses {
        if a == &weth_addr {
            continue;
        }
        let AMM::KipseliPropPool(p) = state.get(a).unwrap() else {
            unreachable!()
        };
        assert_eq!(p.slippage_a, U256::ZERO);
    }
}

fn pool_balance(pool: &AMM, token: Address) -> U256 {
    let AMM::KipseliPropPool(pool) = pool else {
        unreachable!()
    };
    pool.vault_balance(token)
}

#[test]
fn swapped_log_is_routed_to_all_four_shared_vault_pools() {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let cbbtc = address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
    let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

    let mut state = StateSpace::default();
    let mut addresses = Vec::new();
    for base in [weth, wbtc, usdt, cbbtc] {
        let mut p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, base, usdc);
        p.vault_balance0 = U256::from(1_000_000_000_000u64);
        p.vault_balance1 = U256::from(1_000_000_000_000u64);
        addresses.push(p.address());
        state.insert_amm(AMM::KipseliPropPool(p));
    }

    let amount_in = U256::from(10u128).pow(U256::from(18u8));
    let amount_out = U256::from(2_000_000_000u64);
    let topics = vec![
        KIPSELI_SWAPPED_EVENT,
        address_topic(address!("0x00000000000000000000000000000000000000A1")),
        address_topic(weth),
        address_topic(usdc),
    ];
    let mut data = Vec::new();
    data.extend_from_slice(&amount_in.to_be_bytes::<32>());
    data.extend_from_slice(&amount_out.to_be_bytes::<32>());
    data.extend_from_slice(&[0u8; 32]);
    let log = Log {
        inner: alloy::primitives::Log {
            address: KIPSELI_VENUE_ADDRESS,
            data: LogData::new_unchecked(topics, data.into()),
        },
        block_number: Some(26_705_255),
        block_timestamp: Some(1_798_175_999),
        log_index: Some(1072),
        transaction_index: Some(0),
        ..Default::default()
    };

    let (affected, _, _) = state.sync(&[log]).unwrap();
    for addr in &addresses {
        assert!(
            affected.contains(addr),
            "Swapped 未路由到 Kipseli 池 {addr}"
        );
        let pool = state.get(addr).unwrap();
        assert_eq!(
            pool_balance(pool, usdc),
            U256::from(998_000_000_000u64),
            "所有 Kipseli 池的共享 USDC 余额都要更新"
        );
    }
    let weth_pool_addr = addresses
        .iter()
        .copied()
        .find(|a| matches!(state.get(a), Some(AMM::KipseliPropPool(p)) if p.base_token() == weth))
        .unwrap();
    let weth_pool = state.get(&weth_pool_addr).unwrap();
    assert_eq!(
        pool_balance(weth_pool, weth),
        U256::from(1_000_000_000_000u64) + amount_in
    );
}
