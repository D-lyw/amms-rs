//! CurveNG TwoCrypto `v3.0.0`（StableswapMath + POLICY 费率覆盖）回归。
//!
//! 背景见 `docs/reports/2027-01-01_curve_ng_twocrypto_v3_quote_gap.md`：
//! v3.0.0 池用 StableswapMath 不变量，且 `_fee` 优先取 `POLICY.get_fee(xp)`；
//! 这三只池的 policy 返回固定 2% 的 fallback_fee，而 amms 若用原生 mid_fee/out_fee
//! 曲线会系统性偏乐观 35~71bps。本测试在固定块 `26755848` 上逐 wei 对比链上 `get_dy`。

use alloy::{
    eips::BlockId,
    primitives::{Address, U256},
    providers::{Provider, ProviderBuilder},
};
use amms::core::amm::AutomatedMarketMaker;
use amms::amms::curve_ng::{CurveNGPool, CurveNGPoolType, CurveNGTwoCryptoVariant};
use eyre::Result;
use std::str::FromStr;

use crate::common::rpc::provider_url;

use super::support::ICurveCryptoPoolNG;

/// 探测 RPC 是否可用（带重试，规避公共节点偶发连接重置）
async fn rpc_ready<P: Provider>(provider: &P) -> bool {
    for _ in 0..5 {
        if provider.get_block_number().await.is_ok() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    }
    false
}

const REGRESSION_BLOCK: u64 = 26_755_848;

/// (label, pool, expected variant, expected policy fee, [(i, j, dx), ...])
const CASES: &[(
    &str,
    &str,
    CurveNGTwoCryptoVariant,
    Option<u64>,
    &[(usize, usize, &str)],
)] = &[
    (
        "crvUSD/WETH v3.0.0",
        "0x656341ef90b622c6634e0573772ffb7f3669b9f3",
        CurveNGTwoCryptoVariant::StableswapV300,
        Some(200_000_000),
        &[
            (0, 1, "143000000000000000000000"),
            (0, 1, "250000000000000000000000"),
            (0, 1, "350000000000000000000000"),
            (0, 1, "500000000000000000000000"),
        ],
    ),
    (
        "crvUSD/WBTC v3.0.0",
        "0x313698667d7fdd6789a9bc70821309ff891e729a",
        CurveNGTwoCryptoVariant::StableswapV300,
        Some(200_000_000),
        &[
            (0, 1, "250000000000000000000000"),
            (0, 1, "500000000000000000000000"),
        ],
    ),
    (
        "crvUSD/cbBTC v3.0.0",
        "0x862cb4e988fb66e72f128d1183829f8c05b6c6a0",
        CurveNGTwoCryptoVariant::StableswapV300,
        Some(200_000_000),
        &[(1, 0, "300000000")],
    ),
    (
        "crvUSD/cbBTC v2.1.0d (control)",
        "0x83f24023d15d835a213df24fd309c47dab5beb32",
        CurveNGTwoCryptoVariant::PeripheryV210d,
        None,
        &[(1, 0, "1500000000")],
    ),
];

async fn init_with_retry<P: Provider + Clone>(
    address: Address,
    block_id: BlockId,
    provider: &P,
) -> Result<CurveNGPool> {
    let mut last_err = String::new();
    for _ in 0..5 {
        let pool = CurveNGPool::new(address, CurveNGPoolType::TwoCrypto);
        match pool.init(block_id, provider.clone()).await {
            Ok(p) => return Ok(p),
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            }
        }
    }
    Err(eyre::eyre!("init failed after retries: {last_err}"))
}

#[tokio::test]
async fn test_ng_twocrypto_v3_policy_fee_quote_parity() -> Result<()> {
    let rpc_url = match provider_url() {
        Some(url) => url,
        None => {
            println!("Skipping test: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    if !rpc_ready(&provider).await {
        println!("Skipping test: Ethereum RPC unavailable");
        return Ok(());
    }
    let block_id = BlockId::number(REGRESSION_BLOCK);

    let mut failures = Vec::new();

    for (label, addr_str, expected_variant, expected_policy_fee, swaps) in CASES {
        let address = Address::from_str(addr_str)?;
        let pool = match init_with_retry(address, block_id, &provider).await {
            Ok(p) => p,
            Err(e) => {
                failures.push(format!("[{label}] {address} init failed: {e}"));
                continue;
            }
        };

        if pool.twocrypto_variant != *expected_variant {
            failures.push(format!(
                "[{label}] variant mismatch: got {:?}, want {:?}",
                pool.twocrypto_variant, expected_variant
            ));
        }
        let got_policy_fee = pool
            .twocrypto_policy_fee
            .as_ref()
            .map(|f| f.fallback_fee.to::<u64>());
        if got_policy_fee != *expected_policy_fee {
            failures.push(format!(
                "[{label}] policy fee mismatch: got {:?}, want {:?}",
                got_policy_fee, expected_policy_fee
            ));
        }

        let contract = ICurveCryptoPoolNG::new(address, provider.clone());
        for (i, j, dx_str) in swaps.iter() {
            let dx = U256::from_str(dx_str)?;
            let local = match pool.simulate_swap(pool.coins[*i], pool.coins[*j], dx) {
                Ok(v) => v,
                Err(e) => {
                    failures.push(format!(
                        "[{label}] simulate_swap failed {i}->{j} dx={dx}: {e}"
                    ));
                    continue;
                }
            };

            let chain = match contract
                .get_dy(U256::from(*i), U256::from(*j), dx)
                .block(block_id)
                .call()
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    failures.push(format!(
                        "[{label}] chain get_dy failed {i}->{j} dx={dx}: {e}"
                    ));
                    continue;
                }
            };

            if local != chain {
                failures.push(format!(
                    "[{label}] parity mismatch {i}->{j} dx={dx}: local={local} chain={chain}"
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "TwoCrypto v3.0.0 quote parity failed:\n{}",
        failures.join("\n")
    );

    Ok(())
}

/// 报告新鲜窗口（`age_us < relax_time`）：费率不是 2%，而是 `base_fee + capture * edge`
/// 按 `sqrt(age / relax_time)` 混合。块 26755600 上 0x6563… 的 Pyth 报告 `age = 0`：
/// `0 -> 1`（crvUSD → WETH，朝报告价移动）费率 0.6%，`1 -> 0` 仍为 2%。
/// 用"缓存一个 fallback 费率"的旧建模会少报 1.39%，这里逐 wei 对齐链上 `get_dy`。
#[tokio::test]
async fn test_ng_twocrypto_v3_policy_fee_fresh_report_parity() -> Result<()> {
    let rpc_url = match provider_url() {
        Some(url) => url,
        None => {
            println!("Skipping test: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    if !rpc_ready(&provider).await {
        println!("Skipping test: Ethereum RPC unavailable");
        return Ok(());
    }

    const FRESH_REPORT_BLOCK: u64 = 26_755_600;
    let block_id = BlockId::number(FRESH_REPORT_BLOCK);
    let address = Address::from_str("0x656341ef90b622c6634e0573772ffb7f3669b9f3")?;

    let pool = init_with_retry(address, block_id, &provider).await?;
    assert_eq!(
        pool.twocrypto_variant,
        CurveNGTwoCryptoVariant::StableswapV300
    );

    let policy = pool
        .twocrypto_policy_fee
        .as_ref()
        .expect("v3 pool must carry a policy fee model");
    assert_eq!(policy.fallback_fee, U256::from(200_000_000u64));
    assert_eq!(policy.base_fee, U256::from(60_000_000u64));
    assert_eq!(policy.synced_at_ts, U256::from(1_798_784_615u64));

    let contract = ICurveCryptoPoolNG::new(address, provider.clone());
    let mut failures = Vec::new();
    for (i, j, dx_str) in [
        (0usize, 1usize, "500000000000000000"),
        (1, 0, "500000000000000000"),
    ] {
        let dx = U256::from_str(dx_str)?;
        let local = pool
            .simulate_swap(pool.coins[i], pool.coins[j], dx)
            .map_err(|e| eyre::eyre!("simulate_swap failed {i}->{j} dx={dx}: {e}"))?;
        let chain = contract
            .get_dy(U256::from(i), U256::from(j), dx)
            .block(block_id)
            .call()
            .await?;
        if local != chain {
            failures.push(format!(
                "parity mismatch {i}->{j} dx={dx}: local={local} chain={chain}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "v3 fresh-report quote parity failed:\n{}",
        failures.join("\n")
    );
    Ok(())
}

/// `update()` 的 TwoCrypto multicall 必须把 policy 费率模型一起刷新
/// （`config/state/cached_A/get_report/is_killed` + 快照区块时间戳）。
#[tokio::test]
async fn test_ng_twocrypto_v3_update_refreshes_policy_model() -> Result<()> {
    let rpc_url = match provider_url() {
        Some(url) => url,
        None => {
            println!("Skipping test: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    if !rpc_ready(&provider).await {
        println!("Skipping test: Ethereum RPC unavailable");
        return Ok(());
    }

    let address = Address::from_str("0x656341ef90b622c6634e0573772ffb7f3669b9f3")?;
    let pool = init_with_retry(address, BlockId::latest(), &provider).await?;
    assert_eq!(pool.twocrypto_variant, CurveNGTwoCryptoVariant::StableswapV300);

    let before = pool
        .twocrypto_policy_fee
        .as_ref()
        .expect("init must attach policy fee model")
        .clone();

    let mut pool = pool;
    pool.update(provider.clone()).await?;
    let after = pool
        .twocrypto_policy_fee
        .as_ref()
        .expect("update must keep policy fee model");

    // 配置段（base/capture/fallback/relax）稳定；报告段随时间变化
    assert_eq!(after.base_fee, before.base_fee);
    assert_eq!(after.fallback_fee, U256::from(200_000_000u64));
    assert_eq!(after.relax_time, U256::from(90u64));
    assert!(after.synced_at_ts > U256::ZERO, "snapshot timestamp must be set");
    assert!(!after.state_xp[0].is_zero() && !after.state_xp[1].is_zero());
    assert!(!after.state_d.is_zero());
    assert!(!after.state_price_scale.is_zero());
    assert!(after.report_price > U256::ZERO, "report price should be present");
    assert!(after.report_obs_us > U256::ZERO);
    Ok(())
}
