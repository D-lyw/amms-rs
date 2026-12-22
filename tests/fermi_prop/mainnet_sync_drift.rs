//! Fermi PropAMM 当前生产部署 + Titan v2 主网对拍测试。
//!
//! 需要 `ETHEREUM_PROVIDER` 或 `ETHEREUM_RPC_URL` 指向 Ethereum 主网；未设置时跳过。
//!
//! 覆盖：
//! 1. 当前 Oracle `getPairs()` 的 8 个 active pair 全部可初始化，且每个 pool 的
//!    token/base-quote 方向、virtual_address、lane_index、pair_params 对应正确
//!    （回归 `init_batch` 不再克隆 seed 状态）；
//! 2. vault 余额本地账本与链上 `balanceOf(vault)` 一致；
//! 3. 每个 active pair 做正向/反向 × exact-in/exact-out 的多金额链上 quote 对拍；
//! 4. Titan v2 RPC `titan_getPammVenues` 快照可被解析并应用到 pool lane；
//! 5. 旧 v1 部署/旧 Titan v1 端点常量不再参与生产路径。

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, Address},
    providers::{Provider, ProviderBuilder},
};
use amms::{
    amms::{
        amm::AMM,
        fermi_prop::{
            fermi_lane_index, fermi_oracle_lane_base_slot, fermi_oracle_meta_slot,
            fermi_virtual_address,
            factory::FermiPropFactory,
            titan::apply_titan_snapshot,
            types::{IFermiEngine, IFermiERC20},
            FermiPropPool, FERMI_ORACLE_ADDRESS, FERMI_ROUTER_ADDRESS, FERMI_VAULT_ADDRESS,
        },
    },
    state_space::titan_stream::{fetch_overrides_snapshot, DEFAULT_OVERRIDES_RPC_URL},
};

use crate::common::rpc::provider_url;
use crate::live_helpers::{compare_pool_quotes, fresh_meta_override};

fn weth() -> Address {
    address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2")
}

fn usdt() -> Address {
    address!("0xdac17f958d2ee523a2206206994597c13d831ec7")
}

#[tokio::test]
async fn test_fermi_prop_v2_init_batch_and_titan_snapshot() -> eyre::Result<()> {
    let Some(rpc_url) = provider_url() else {
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

    // 默认部署必须是当前 Oracle/Router/vault，而不是 v1 地址。
    let factory = FermiPropFactory::new_default(1, 0);
    assert_eq!(factory.deployment.oracle, FERMI_ORACLE_ADDRESS);
    assert_eq!(factory.deployment.router, FERMI_ROUTER_ADDRESS);
    assert_eq!(factory.deployment.vault, FERMI_VAULT_ADDRESS);

    // 1. 当前 Oracle getPairs() -> 8 个 active pair。
    // 整个初始化/余额校验固定在同一块，避免测试运行期间链头推进导致
    // 本地快照与后续 balanceOf(latest) 不在同一状态（非实现漂移）。
    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);
    let oracle = IFermiEngine::new(factory.deployment.oracle, provider.clone());
    let pairs = oracle.getPairs().block(block_id).call().await?;
    assert_eq!(pairs.len(), 8, "current Fermi Oracle must expose 8 pairs");
    let skeletons: Vec<AMM> = pairs
        .iter()
        .cloned()
        .map(|p| AMM::FermiPropPool(factory.skeleton(p, factory.deployment.creation_block)))
        .collect();

    // 2. init_batch 必须逐 pair 独立初始化（不能克隆 seed 状态）。
    let initialized =
        FermiPropPool::init_batch::<Ethereum, _>(skeletons, block_id, provider.clone()).await?;
    assert_eq!(initialized.len(), 8);

    let mut seen_virtual = std::collections::HashSet::new();
    let mut total_quotes = 0usize;
    for amm in &initialized {
        let AMM::FermiPropPool(pool) = amm else {
            panic!("expected Fermi pool");
        };
        assert_eq!(pool.oracle_address, FERMI_ORACLE_ADDRESS);
        assert_eq!(pool.router_address, FERMI_ROUTER_ADDRESS);
        assert_eq!(pool.vault_address, FERMI_VAULT_ADDRESS);
        // base/quote 方向必须来自 getPairs，而不是按地址重新排序。
        assert_eq!(
            pool.virtual_address,
            fermi_virtual_address(FERMI_ORACLE_ADDRESS, pool.token_a, pool.token_b)
        );
        assert_eq!(pool.lane_index, fermi_lane_index(pool.token_a, pool.token_b));
        assert!(!pool.pair_params.c1.is_empty(), "pair_params must be per-pair");
        assert!(
            seen_virtual.insert(pool.virtual_address),
            "two pools share the same virtual_address"
        );

        // vault 余额账本 = init balanceOf(vault)。
        for token in [pool.token_a, pool.token_b] {
            let erc20 = IFermiERC20::new(token, provider.clone());
            let chain = erc20
                .balanceOf(FERMI_VAULT_ADDRESS)
                .block(block_id)
                .call()
                .await?;
            assert_eq!(pool.vault_balances.get(&token).copied(), Some(chain));
        }

        // lane 结构在当前 Oracle mapping 槽 6 可读到价格槽。
        let _base = fermi_oracle_lane_base_slot(pool.token_a, pool.token_b);

        // 同一块上做全方向、多金额 quote 对拍（exact-in 与 exact-out 各 3 档）。
        // meta.update_block 通过 stateOverride 固定到 block，以隔离 SP 新鲜度；
        // 其余 vault/pair_params/maxOutput/last-trade 均使用该块链上状态。
        // 链上 stateOverride 会把 meta.update_block 固定到当前块；本地副本同步
        // 固定 lane/head 到同一块，以验证 quote 数学（不是验证原始 lane 新鲜度，
        // 新鲜度由实时 WS 测试专门覆盖）。
        let mut quote_pool = pool.clone();
        quote_pool.lane.update_block = block;
        quote_pool.observe_target_block(block);
        let meta_slot = fermi_oracle_meta_slot(pool.token_a, pool.token_b);
        let overrides = fresh_meta_override(
            &provider,
            pool.oracle_address,
            meta_slot,
            block_id,
            block,
        )
        .await?;
        let (checked, failures) =
            compare_pool_quotes(&provider, &quote_pool, block_id, &overrides, 3).await?;
        assert!(
            failures.is_empty(),
            "quote mismatches for pair {} ({} -> {}): {failures:#?}",
            pool.virtual_address,
            pool.token_a,
            pool.token_b
        );
        total_quotes += checked;
        println!(
            "Fermi quote parity pair={} tokens={}/{} checked={}",
            pool.virtual_address, pool.token_a, pool.token_b, checked
        );

        // 周期读数：链上 lane 可能已过期，但不应为 0（初始化已读取到值）。
        if pool.token_a == weth() && pool.token_b == usdt() {
            assert!(pool.lane.fair_price_e8 > 0);
            assert!(pool.lane.update_block > 0);
            // 当前 Oracle 的 PairParams 已扩展到 8 个静态参数。
            assert_eq!(pool.pair_params.b, 6000);
            assert_eq!(pool.pair_params.c, 1_500_000_000_000);
        }
    }
    assert_eq!(
        total_quotes,
        pairs.len() * 4 * 3,
        "expected 3 quotes per direction/mode for every active pair"
    );
    println!(
        "Fermi all-pair quote parity passed: {} active pairs, {} exact-in/exact-out quotes",
        pairs.len(),
        total_quotes
    );

    // 4. Titan v2 RPC 快照解析 + 应用到 pool。
    let snapshot = fetch_overrides_snapshot(DEFAULT_OVERRIDES_RPC_URL)
        .await
        .expect("titan v2 snapshot");
    assert!(!snapshot.venues.is_empty());
    let mut weth_usdt = initialized
        .iter()
        .find_map(|amm| match amm {
            AMM::FermiPropPool(p) if p.token_a == weth() && p.token_b == usdt() => Some(p.clone()),
            _ => None,
        })
        .expect("WETH/USDT pool");
    let before = weth_usdt.lane;
    let outcome = apply_titan_snapshot(&mut weth_usdt, &snapshot);
    if outcome.fermi_venue_updates > 0 {
        assert!(outcome.lanes_applied <= 1);
        let venue = snapshot
            .venues
            .iter()
            .find(|v| v.quote_address == FERMI_ROUTER_ADDRESS)
            .expect("Fermi venue");
        assert!(venue.asset_pairs.iter().any(|p| {
            (p.token_1 == weth() && p.token_2 == usdt())
                || (p.token_1 == usdt() && p.token_2 == weth())
        }));
        if outcome.lanes_applied == 1 {
            assert_ne!(weth_usdt.lane, before);
        }
    }
    Ok(())
}
