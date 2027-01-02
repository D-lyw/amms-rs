//! 主网 Paused 事件实测：用主网最新状态的 `debug_traceCall(from=owner, pause())`
//! 抓真实 Stelaxis venue 发出的 Paused log，再走 `StateSpace::sync` 的完整
//! 事件分发/池 sync 路径，确认 5 个 Stelaxis 虚拟池都被置为 paused。
//!
//! 需要 `ETHEREUM_PROVIDER` / `ETHEREUM_RPC_URL`（archive/debug 支持）。
//! 这是 owner `pause()` 的 eth_call 仿真，**不发送交易**；它验证的是当前主网
//! 状态下的真实 ABI/log 形状和本地事件感知路径。若 venue 当下已经 paused，
//! 测试会跳过（否则 Pausable 会 revert）。

use alloy::{
    eips::BlockId,
    primitives::{address, Address, Bytes, B256},
    providers::{Provider, ProviderBuilder},
    rpc::types::eth::Log,
    sol,
    sol_types::SolCall,
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::amm::AMM;
use amms::propamms::stelaxis_prop::{
            StelaxisPropPool, STELAXIS_ORACLE_ADDRESS, STELAXIS_PAUSED_EVENT,
            STELAXIS_REGISTRY_ADDRESS, STELAXIS_VENUE_ADDRESS,
        };
use amms::state_space::StateSpace;
use serde_json::{json, Value};

use crate::common::rpc::provider_url;

sol! {
    #[sol(rpc)]
    interface IStelaxisPauseProbe {
        function owner() external view returns (address);
        function paused() external view returns (bool);
        function pause() external;
    }
}

fn find_paused_log(v: &Value) -> Option<&Value> {
    if let Some(logs) = v.get("logs").and_then(Value::as_array) {
        for log in logs {
            let topic0 = log
                .get("topics")
                .and_then(Value::as_array)
                .and_then(|t| t.first())
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<B256>().ok());
            if topic0 == Some(STELAXIS_PAUSED_EVENT) {
                return Some(log);
            }
        }
    }
    if let Some(calls) = v.get("calls").and_then(Value::as_array) {
        for call in calls {
            if let Some(found) = find_paused_log(call) {
                return Some(found);
            }
        }
    }
    None
}

fn new_stelaxis_state() -> (StateSpace, Vec<Address>) {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    let pairs = [
        (weth, usdc),
        (weth, usdt),
        (wbtc, usdc),
        (wbtc, usdt),
        (usdc, usdt),
    ];
    let mut state = StateSpace::default();
    let mut addresses = Vec::new();
    for (token0, token1) in pairs {
        let p = StelaxisPropPool::new_with_lane(
            STELAXIS_VENUE_ADDRESS,
            STELAXIS_ORACLE_ADDRESS,
            STELAXIS_REGISTRY_ADDRESS,
            0,
            token0,
            token1,
            0,
        );
        addresses.push(p.address());
        state.insert_amm(AMM::StelaxisPropPool(p));
    }
    (state, addresses)
}

fn assert_all_paused(state: &StateSpace, addresses: &[Address]) {
    assert_eq!(addresses.len(), 5);
    for addr in addresses {
        let AMM::StelaxisPropPool(pool) = state.get(addr).unwrap() else {
            panic!("not Stelaxis");
        };
        assert!(pool.paused, "paused 事件后 pool 仍为可报价状态");
    }
}

#[tokio::test]
async fn test_mainnet_pause_event_updates_state_space() -> eyre::Result<()> {
    let Some(rpc_url) = provider_url() else {
        println!("skip: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let venue = STELAXIS_VENUE_ADDRESS;
    let probe = IStelaxisPauseProbe::new(venue, provider.clone());

    if probe.paused().call().await? {
        println!("skip: Stelaxis venue is already paused at latest");
        return Ok(());
    }
    let owner = probe.owner().call().await?;

    // 用 owner 身份在当前主网状态上 eth_call pause()（只读仿真，不广播）。
    let call = json!({
        "from": owner,
        "to": venue,
        "data": format!("0x{}", alloy::hex::encode(IStelaxisPauseProbe::pauseCall {}.abi_encode())),
    });
    let opts = json!({"tracer": "callTracer", "tracerConfig": {"withLog": true}});
    let trace: Value = provider
        .client()
        .request("debug_traceCall", (call, "latest", opts))
        .await?;

    let raw = find_paused_log(&trace).ok_or_else(|| eyre::eyre!("no Paused log in trace"))?;
    let topics: Vec<B256> = raw["topics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(topics.first().copied(), Some(STELAXIS_PAUSED_EVENT));
    let data_hex = raw["data"].as_str().unwrap();
    let data = Bytes::from(alloy::hex::decode(data_hex.trim_start_matches("0x"))?);

    let block = provider.get_block_number().await?;
    let block_ts = provider
        .get_block(BlockId::from(block))
        .await?
        .map(|b| b.header.timestamp)
        .unwrap_or_default();
    let log = Log {
        inner: alloy::primitives::Log {
            address: venue,
            data: alloy::primitives::LogData::new_unchecked(topics, data),
        },
        block_number: Some(block),
        block_timestamp: Some(block_ts),
        log_index: Some(0),
        ..Default::default()
    };

    // 生产用 new(venue, token0, token1) + with_amms 构造；这里只关心事件路由。
    let (mut state, addresses) = new_stelaxis_state();
    let (affected, _, _) = state.sync(&[log])?;
    assert_eq!(affected.len(), 5, "Paused log 未路由到 5 个虚拟子池");
    assert_all_paused(&state, &addresses);
    Ok(())
}

/// 在 anvil mainnet fork 上真实发出 owner `pause()` 交易后，读取 receipt log
/// 并走 StateSpace 事件分发。运行前需：
///   `STELAXIS_ANVIL_RPC_URL=http://127.0.0.1:8549`（已执行 pause 交易）
#[tokio::test]
async fn test_anvil_fork_pause_event_updates_state_space() -> eyre::Result<()> {
    let Ok(url) = std::env::var("STELAXIS_ANVIL_RPC_URL") else {
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(url.parse()?);
    let latest = provider.get_block_number().await?;
    let filter = alloy::rpc::types::Filter::new()
        .address(STELAXIS_VENUE_ADDRESS)
        .from_block(latest.saturating_sub(3))
        .to_block(latest)
        .event_signature(STELAXIS_PAUSED_EVENT);
    let logs = provider.get_logs(&filter).await?;
    assert!(!logs.is_empty(), "anvil fork 上没有 Paused 事件 log");
    let (mut state, addresses) = new_stelaxis_state();
    let (affected, _, _) = state.sync(&logs)?;
    assert_eq!(affected.len(), 5);
    assert_all_paused(&state, &addresses);
    Ok(())
}
