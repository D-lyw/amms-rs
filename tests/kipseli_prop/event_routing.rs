//! Kipseli 事件 StateSpace 路由验证。
//!
//! * quoteWrapper swap 事件只推进同块 `used[tokenIn]`（按 tokenIn 命中），
//!   覆盖 wrapper / 直接 propAMM / 直接 quoteWrapper 全部入口；
//! * vault 余额由 ERC20 `Transfer` 权威账本维护：token 合约 emit，共享 vault
//!   的 USDC 转账要 fan-out 到全部四个 Kipseli 池，非共享 base token 只更新
//!   对应池；非 swap 的直接转账同样生效；
//! * wrapper 自己的 `Swapped` 不完整（绕过 wrapper 的 swap 不发它），已不再
//!   订阅，避免与 Transfer/quoteWrapper 双计。

use alloy::primitives::{address, Address, LogData, U256};
use alloy::rpc::types::eth::Log;
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::propamms::kipseli_prop::{
            KipseliPropPool, KIPSELI_ADJUSTER_ADDRESS, KIPSELI_BAD_PENALTY_SET_EVENT,
            KIPSELI_CURVE_SET_EVENT, KIPSELI_ERC20_TRANSFER_EVENT, KIPSELI_QUOTE_WRAPPER_ADDRESS,
            KIPSELI_QUOTE_WRAPPER_SWAP_EVENT, KIPSELI_SWAPPED_EVENT, KIPSELI_VAULT_ADDRESS,
            KIPSELI_VENUE_ADDRESS,
        };
use amms::state_space::StateSpace;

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

fn erc20_transfer_log(
    token: Address,
    from: Address,
    to: Address,
    amount: U256,
    block: u64,
    log_index: u64,
) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address: token,
            data: LogData::new_unchecked(
                vec![
                    KIPSELI_ERC20_TRANSFER_EVENT,
                    address_topic(from),
                    address_topic(to),
                ],
                amount.to_be_bytes::<32>().to_vec().into(),
            ),
        },
        block_number: Some(block),
        block_timestamp: Some(1_798_175_999),
        log_index: Some(log_index),
        transaction_index: Some(0),
        ..Default::default()
    }
}

#[test]
fn kipseli_swap_event_routes_used_and_vault_transfers_update_shared_vault() {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let cbbtc = address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
    let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let sender = address!("0x00000000000000000000000000000000000000A1");
    let recipient = address!("0x00000000000000000000000000000000000000B2");

    let mut state = StateSpace::default();
    let mut addresses = Vec::new();
    for base in [weth, wbtc, usdt, cbbtc] {
        let mut p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, base, usdc);
        p.vault_balance0 = U256::from(1_000_000_000_000u64);
        p.vault_balance1 = U256::from(1_000_000_000_000u64);
        addresses.push(p.address());
        state.insert_amm(AMM::KipseliPropPool(p));
    }
    let weth_pool_addr = addresses
        .iter()
        .copied()
        .find(|a| matches!(state.get(a), Some(AMM::KipseliPropPool(p)) if p.base_token() == weth))
        .unwrap();

    let amount_in = U256::from(10u128).pow(U256::from(18u8));
    let amount_out = U256::from(2_000_000_000u64);
    let block = 26_705_255u64;
    let mut data = Vec::new();
    data.extend_from_slice(address_topic(weth).as_slice());
    data.extend_from_slice(address_topic(usdc).as_slice());
    data.extend_from_slice(&amount_in.to_be_bytes::<32>());
    data.extend_from_slice(&amount_out.to_be_bytes::<32>());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(address_topic(recipient).as_slice());
    data.extend_from_slice(&[0u8; 32]);
    data.extend_from_slice(&U256::from(288u64).to_be_bytes::<32>());
    data.extend_from_slice(&[0u8; 64]);
    let qw_log = Log {
        inner: alloy::primitives::Log {
            address: KIPSELI_QUOTE_WRAPPER_ADDRESS,
            data: LogData::new_unchecked(vec![KIPSELI_QUOTE_WRAPPER_SWAP_EVENT], data.into()),
        },
        block_number: Some(block),
        block_timestamp: Some(1_798_175_999),
        log_index: Some(1072),
        transaction_index: Some(0),
        ..Default::default()
    };

    // quoteWrapper event alone: used is recorded for WETH (the matching pair
    // only), vault balances are NOT touched (they come from Transfer).
    let (affected, _, _) = state.sync(&[qw_log]).unwrap();
    for addr in &addresses {
        assert!(
            affected.contains(addr),
            "quoteWrapper 事件未 fan-out 到 {addr}"
        );
        let pool = state.get(addr).unwrap();
        assert_eq!(pool_balance(pool, usdc), U256::from(1_000_000_000_000u64));
        if addr == &weth_pool_addr {
            assert_eq!(pool_balance(pool, weth), U256::from(1_000_000_000_000u64));
        }
    }
    let Some(AMM::KipseliPropPool(weth_pool)) = state.get(&weth_pool_addr) else {
        unreachable!()
    };
    assert_eq!(weth_pool.block_used1, amount_in);
    assert_eq!(weth_pool.used_block, Some(block));
    for addr in &addresses {
        if addr == &weth_pool_addr {
            continue;
        }
        let Some(AMM::KipseliPropPool(p)) = state.get(addr) else {
            unreachable!()
        };
        assert_eq!(p.block_used0, U256::ZERO);
        assert_eq!(p.block_used1, U256::ZERO);
    }

    // ERC20 Transfer of the shared USDC: vault → recipient. Every Kipseli pool
    // holding USDC must see it (its quote cap depends on the shared balance).
    let usdc_out = erc20_transfer_log(
        usdc,
        KIPSELI_VAULT_ADDRESS,
        recipient,
        amount_out,
        block,
        1073,
    );
    let (affected, _, _) = state.sync(&[usdc_out]).unwrap();
    for addr in &addresses {
        assert!(
            affected.contains(addr),
            "shared USDC Transfer 未路由到 Kipseli 池 {addr}"
        );
        let pool = state.get(addr).unwrap();
        assert_eq!(
            pool_balance(pool, usdc),
            U256::from(1_000_000_000_000u64) - amount_out,
            "所有 Kipseli 池的共享 USDC 余额都要更新"
        );
    }

    // ERC20 Transfer of the per-base WETH: sender → vault. Only WETH's pool
    // holds this token; the other three must not change their WETH (absent).
    let weth_in = erc20_transfer_log(weth, sender, KIPSELI_VAULT_ADDRESS, amount_in, block, 1074);
    let (affected, _, _) = state.sync(&[weth_in]).unwrap();
    assert_eq!(affected.len(), 1);
    assert!(affected.contains(&weth_pool_addr));
    let Some(AMM::KipseliPropPool(weth_pool)) = state.get(&weth_pool_addr) else {
        unreachable!()
    };
    assert_eq!(
        weth_pool.vault_balance(weth),
        U256::from(1_000_000_000_000u64) + amount_in
    );

    // The wrapper path also emits `Swapped`; it must NOT be applied (would
    // double-count the Transfer ledger or used).
    let wrapper_log = Log {
        inner: alloy::primitives::Log {
            address: KIPSELI_VENUE_ADDRESS,
            data: LogData::new_unchecked(
                vec![
                    KIPSELI_SWAPPED_EVENT,
                    address_topic(sender),
                    address_topic(weth),
                    address_topic(usdc),
                ],
                {
                    let mut d = Vec::new();
                    d.extend_from_slice(&amount_in.to_be_bytes::<32>());
                    d.extend_from_slice(&amount_out.to_be_bytes::<32>());
                    d.extend_from_slice(&[0u8; 32]);
                    d.into()
                },
            ),
        },
        block_number: Some(block),
        log_index: Some(1075),
        ..Default::default()
    };
    let (affected, _, _) = state.sync(&[wrapper_log]).unwrap();
    assert!(
        affected.is_empty(),
        "wrapper Swapped 不应再进入 Kipseli 账本"
    );
    let Some(AMM::KipseliPropPool(weth_pool)) = state.get(&weth_pool_addr) else {
        unreachable!()
    };
    assert_eq!(
        weth_pool.vault_balance(usdc),
        U256::from(1_000_000_000_000u64) - amount_out
    );
    assert_eq!(
        weth_pool.vault_balance(weth),
        U256::from(1_000_000_000_000u64) + amount_in
    );
}
