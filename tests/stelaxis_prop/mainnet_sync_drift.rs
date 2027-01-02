//! Stelaxis PropAMM 主网对拍 / 同步漂移测试。
//!
//! 需要 `ETHEREUM_PROVIDER` 或 `ETHEREUM_RPC_URL`；未设置时跳过。
//!
//! 覆盖：
//! 1. `getPairs()/pair(i)` → 5 个 lane 的初始化（anchor/levels/decimals/price_scale）；
//! 2. 把当前链上 lane 的 timestamp/blockTag 对齐到固定块（与 Fermi 的
//!    `fresh_meta_override` 同理，隔离 freshness），5 pair × 2 方向 ×
//!    exact-in/exact-out × 多金额，本地 quote 与链上 `eth_call` 逐位对拍；
//! 3. 拉一次 Titan v2 快照 → 应用到 5 个 pool → lane 新鲜度切换
//!    （head = snapshot.blockNumber - 1 时 fresh；head = blockNumber 时 stale）；
//! 4. `lane_is_fresh` 的 missed-slot (slot deadline) 分支。

use alloy::{
    eips::BlockId,
    network::{Ethereum, TransactionBuilder},
    primitives::{map::B256HashMap, Address, Bytes, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    },
    sol,
    sol_types::SolCall,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
};
use amms::propamms::stelaxis_prop::{
            encode_stelaxis_lane, stelaxis_block_time, stelaxis_lane_slot, stelaxis_slot_deadline,
            titan::apply_titan_snapshot, types::StelaxisLaneState, StelaxisPropPool,
            STELAXIS_BLOCK_TAG_FLAG, STELAXIS_VENUE_ADDRESS,
        };
use amms::state_space::{
        titan_stream::{fetch_overrides_snapshot, DEFAULT_OVERRIDES_RPC_URL},
        StateSpaceBuilder,
    };
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;

use crate::common::rpc::provider_url;

sol! {
    interface IStelaxisQuoter {
        function quote(address tokenIn, address tokenOut, uint256 amountIn)
            external
            view
            returns (uint256);
        function quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut)
            external
            view
            returns (uint256);
        function isActive(address tokenIn, address tokenOut) external view returns (bool);
    }
}

fn slot_plus_one(slot: alloy::primitives::B256) -> alloy::primitives::B256 {
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    alloy::primitives::B256::from(out)
}

/// 把当前 lane 的 anchor/levels 保留，只把 updateTimestamp / blockTag 改成
/// 固定测试块。这样 quote 数学对拍不会被"链上 lane 只在上次成交块有效"干扰。
fn fresh_override_for_block(
    pool: &StelaxisPropPool,
    block_number: u64,
    block_ts: u64,
) -> StateOverride {
    let lane = StelaxisLaneState {
        update_timestamp: block_ts,
        anchor: pool.anchor,
        block_tag: STELAXIS_BLOCK_TAG_FLAG | block_number,
        sell_levels: pool.sell_levels,
        buy_levels: pool.buy_levels,
    };
    let (w0, w1) = encode_stelaxis_lane(&lane);
    let base = stelaxis_lane_slot(pool.oracle, pool.lane_index as u64);
    let mut state_diff = B256HashMap::default();
    state_diff.insert(base, alloy::primitives::B256::from(w0.to_be_bytes::<32>()));
    state_diff.insert(
        slot_plus_one(base),
        alloy::primitives::B256::from(w1.to_be_bytes::<32>()),
    );
    let mut overrides = StateOverride::default();
    overrides.insert(
        pool.registry,
        AccountOverride {
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );
    // Oracle 的 per-lane `same-block used` 辅助槽（slot = 4 + laneIndex）：
    // 只有当它记录的 block == 被 quote 的 block.number 时，oracle 才会把同一块
    // 已经消耗掉的 input 数量从阶梯容量最前面扣掉。我们这里做的是“下一块”的
    // quote 对拍（blockNumber 尚未出块、used 应为 0），所以必须把这槽清零/置旧；
    // 否则若该块链上刚好有成交，会把同块已成交数量也带进来，产生假漂移。
    let aux_slot = B256::from(U256::from(4u64 + pool.lane_index as u64));
    overrides
        .entry(pool.oracle)
        .or_default()
        .state_diff
        .get_or_insert_with(Default::default)
        .insert(aux_slot, B256::ZERO);
    overrides
}

async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    venue: Address,
    token_in: Address,
    token_out: Address,
    amount: U256,
    exact_out: bool,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data: Bytes = if exact_out {
        IStelaxisQuoter::quoteExactOutCall {
            tokenIn: token_in,
            tokenOut: token_out,
            amountOut: amount,
        }
        .abi_encode()
        .into()
    } else {
        IStelaxisQuoter::quoteCall {
            tokenIn: token_in,
            tokenOut: token_out,
            amountIn: amount,
        }
        .abi_encode()
        .into()
    };
    let tx = TransactionRequest::default()
        .with_to(venue)
        .with_input(data);
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await
        .map_err(|e| e.to_string())?;
    if out.len() < 32 {
        return Err(format!("short return: {out:?}"));
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn chain_is_active<P: Provider + Clone>(
    provider: &P,
    venue: Address,
    token_in: Address,
    token_out: Address,
    block: BlockId,
    overrides: StateOverride,
) -> Result<bool, String> {
    let data: Bytes = IStelaxisQuoter::isActiveCall {
        tokenIn: token_in,
        tokenOut: token_out,
    }
    .abi_encode()
    .into();
    let tx = TransactionRequest::default()
        .with_to(venue)
        .with_input(data);
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await
        .map_err(|e| e.to_string())?;
    Ok(!out.is_empty() && out[..32].iter().any(|b| *b != 0))
}

fn denom(pool: &StelaxisPropPool) -> U256 {
    U256::from(10u8).pow(U256::from(pool.decimals0))
}

fn depth_in(pool: &StelaxisPropPool, zero_for_one: bool) -> U256 {
    let a = U256::from(pool.price_scale);
    let b = U256::from(pool.size_unit);
    let d = denom(pool);
    if zero_for_one {
        pool.sell_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| U256::from(l.size) * b)
            .sum()
    } else {
        pool.buy_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| {
                let out = U256::from(l.size) * b;
                let price = (U256::from(pool.anchor) + U256::from(l.discount)) * a;
                out * price / d
            })
            .sum()
    }
}

fn depth_out(pool: &StelaxisPropPool, zero_for_one: bool) -> U256 {
    let a = U256::from(pool.price_scale);
    let b = U256::from(pool.size_unit);
    let d = denom(pool);
    if zero_for_one {
        pool.sell_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| {
                let inp = U256::from(l.size) * b;
                let price = (U256::from(pool.anchor) - U256::from(l.discount)) * a;
                inp * price / d
            })
            .sum()
    } else {
        pool.buy_levels
            .iter()
            .filter(|l| l.size > 0)
            .map(|l| U256::from(l.size) * b)
            .sum()
    }
}

fn sample_amounts(depth: U256) -> Vec<U256> {
    let mut v = Vec::new();
    for n in [1u64, 2, 3] {
        if depth > U256::from(n) {
            v.push(depth * U256::from(n) / U256::from(4u64));
        }
    }
    v
}

#[tokio::test]
async fn test_stelaxis_mainnet_init_quote_parity_and_titan_drift() -> eyre::Result<()> {
    let Some(rpc_url) = provider_url() else {
        println!("skip: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);
    let block_ts = provider
        .get_block(block_id)
        .await?
        .map(|b| b.header.timestamp)
        .unwrap_or_default();

    // 1. 生产路径：loader 用 new(venue, token0, token1) 构造，with_amms 的运行时
    //    `Variant::init_batch` 补齐 oracle/registry/laneIndex/levels/outflow。
    let weth = alloy::primitives::address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = alloy::primitives::address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = alloy::primitives::address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let wbtc = alloy::primitives::address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let amms = [
        (weth, usdc),
        (weth, usdt),
        (wbtc, usdc),
        (wbtc, usdt),
        (usdc, usdt),
    ]
    .into_iter()
    .map(|(token0, token1)| {
        AMM::StelaxisPropPool(StelaxisPropPool::new(
            STELAXIS_VENUE_ADDRESS,
            token0,
            token1,
        ))
    })
    .collect();
    let initialized = Variant::StelaxisPropPool
        .init_batch::<Ethereum, _>(amms, block_id, provider.clone())
        .await?;
    assert_eq!(initialized.len(), 5);

    let mut pools: Vec<StelaxisPropPool> = Vec::new();
    let mut quote_checks = 0usize;
    for amm in initialized {
        let AMM::StelaxisPropPool(pool) = amm else {
            panic!("expected Stelaxis pool");
        };
        assert!(pool.anchor > 0, "anchor zero for lane {}", pool.lane_index);
        assert!(pool.price_scale > 0 && pool.size_unit > 0);
        assert!(pool.decimals0 > 0);
        assert_eq!(pool.virtual_address, pool.address());
        assert!(
            pool.sell_levels.iter().any(|l| l.size > 0)
                && pool.buy_levels.iter().any(|l| l.size > 0)
        );
        assert!(
            !pool.lane_is_fresh(),
            "chain init is not a next-block quote"
        );

        let overrides = fresh_override_for_block(&pool, block, block_ts);
        for zero_for_one in [true, false] {
            let (token_in, token_out) = if zero_for_one {
                (pool.token0, pool.token1)
            } else {
                (pool.token1, pool.token0)
            };
            // 与 venue.isActive 对齐：fresh 状态应为 true；paused 时本地 gate 也 false。
            assert_eq!(
                chain_is_active(
                    &provider,
                    pool.venue,
                    token_in,
                    token_out,
                    block_id,
                    overrides.clone(),
                )
                .await
                .map_err(|e| eyre::eyre!(e))?,
                true,
                "venue.isActive should be true for fresh lane"
            );

            for amt in sample_amounts(depth_in(&pool, zero_for_one)) {
                let local = pool.quote_exact_in(token_in, token_out, amt);
                let chain = chain_quote(
                    &provider,
                    pool.venue,
                    token_in,
                    token_out,
                    amt,
                    false,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local, chain) {
                    (Some(l), Ok(c)) => {
                        assert_eq!(
                            l, c,
                            "exact-in mismatch lane={} dir={zero_for_one} amt={amt} block={block} ts={block_ts} anchor={} a={} b={} c={} sell={:?} buy={:?}",
                            pool.lane_index,
                            pool.anchor,
                            pool.price_scale,
                            pool.size_unit,
                            pool.decimals0,
                            pool.sell_levels,
                            pool.buy_levels,
                        );
                        quote_checks += 1;
                    }
                    (None, Err(_)) => {}
                    other => panic!(
                        "exact-in parity mismatch lane={} dir={zero_for_one} amt={amt}: {other:?}",
                        pool.lane_index
                    ),
                }
            }

            for amt in sample_amounts(depth_out(&pool, zero_for_one)) {
                let local = pool.quote_exact_out(token_in, token_out, amt);
                let chain = chain_quote(
                    &provider,
                    pool.venue,
                    token_in,
                    token_out,
                    amt,
                    true,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local, chain) {
                    (Some(l), Ok(c)) => {
                        assert_eq!(
                            l, c,
                            "exact-out mismatch lane={} dir={zero_for_one} amt={amt}",
                            pool.lane_index
                        );
                        quote_checks += 1;
                    }
                    (None, Err(_)) => {}
                    other => panic!(
                        "exact-out parity mismatch lane={} dir={zero_for_one} amt={amt}: {other:?}",
                        pool.lane_index
                    ),
                }
            }
        }
        pools.push(pool);
    }
    assert!(quote_checks > 0, "no successful quote comparisons");
    println!("Stelaxis mainnet quote parity: {quote_checks} comparisons OK");

    // 2. Titan v2 快照 → apply → freshness 切换。
    let snapshot = fetch_overrides_snapshot(DEFAULT_OVERRIDES_RPC_URL)
        .await
        .expect("titan v2 snapshot");
    let mut applied = 0usize;
    for pool in &mut pools {
        let outcome = apply_titan_snapshot(pool, &snapshot);
        if outcome.lanes_applied > 0 {
            applied += 1;
        }
    }
    assert!(applied > 0, "no Stelaxis lane applied from Titan snapshot");

    for pool in &mut pools {
        let Some(slot) = pool.quote_slot else {
            continue;
        };
        let quote_block = pool.block_tag & 0xffff_ffff;
        assert_eq!(pool.update_timestamp, stelaxis_block_time(slot));

        // head = quote_block - 1 → 这份快照正好是"下一块"，在 slot 内 fresh。
        let head = Arc::new(AtomicU64::new(quote_block - 1));
        pool.attach_processed_head(head.clone());
        assert!(
            pool.lane_is_fresh_at(stelaxis_block_time(slot)),
            "snapshot should be fresh for the next block"
        );

        // 链头推进到 quote_block 本身 → 旧快照立即 stale。
        head.store(quote_block, Ordering::Relaxed);
        assert!(!pool.lane_is_fresh_at(stelaxis_block_time(slot)));

        // missed slot：同 head 不变但已经过了 slot deadline → stale。
        head.store(quote_block - 1, Ordering::Relaxed);
        assert!(!pool.lane_is_fresh_at(stelaxis_slot_deadline(slot)));
        // 恢复到 fresh 供 simulate/has_sufficient_liquidity 的 freshness gate。
        pool.observe_target_block(quote_block);
        // 注意：此处没有 attach head，只用显式 target_block 验证 quote_target_block。
        assert_eq!(pool.quote_target_block(), Some(quote_block));
    }

    println!(
        "Stelaxis mainnet Titan snapshot applied to {applied} pools; freshness transitions OK"
    );
    Ok(())
}

/// 用户实际使用的 `StateSpaceBuilder::with_amms(...).sync()` 路径：
/// loader 的 `StelaxisPropPool::new(venue, token0, token1)` → builder 内
/// `Variant::init_batch` → `insert_amm` 绑定 processed_head。
#[tokio::test]
async fn test_stelaxis_with_amms_builder_path() -> eyre::Result<()> {
    let Some(rpc_url) = provider_url() else {
        println!("skip: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let start_block = provider.get_block_number().await?;
    let weth = alloy::primitives::address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = alloy::primitives::address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = alloy::primitives::address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let wbtc = alloy::primitives::address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let amms = [
        (weth, usdc),
        (weth, usdt),
        (wbtc, usdc),
        (wbtc, usdt),
        (usdc, usdt),
    ]
    .into_iter()
    .map(|(token0, token1)| {
        AMM::StelaxisPropPool(StelaxisPropPool::new(
            STELAXIS_VENUE_ADDRESS,
            token0,
            token1,
        ))
    })
    .collect::<Vec<_>>();

    let manager = StateSpaceBuilder::new(provider)
        .with_amms(amms)
        .with_non_event_sync_interval(Duration::from_secs(3600))
        .with_maintenance_interval(Duration::from_secs(3600))
        .with_drift_probe_interval(Duration::from_secs(3600))
        .sync()
        .await?;
    let state = manager.state.read().await;
    let mut found = 0;
    for (_, amm) in &state.state {
        let AMM::StelaxisPropPool(pool) = amm.as_ref() else {
            continue;
        };
        found += 1;
        assert!(pool.anchor > 0, "anchor zero after with_amms init");
        assert!(pool.decimals0 > 0 && pool.decimals1 > 0);
        assert!(pool.lane_index < 5);
        assert_eq!(pool.last_synced_block, start_block);
        assert!(pool.processed_head.is_some(), "processed_head not bound");
        assert!(!pool.paused);
    }
    assert_eq!(
        found, 5,
        "with_amms path did not initialize all 5 Stelaxis pools"
    );
    Ok(())
}
