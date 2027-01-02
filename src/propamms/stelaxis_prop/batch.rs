//! Stelaxis 批量初始化。
//!
//! 每个 pool 读取：
//! - Oracle `pair(i)` → token0/token1、price_scale(a)、size_unit(b)、decimals0(c)
//! - token1 的 `decimals()`（token0 的 decimals 已在 pair.c 里）
//! - `PrioUpdateRegistry` 的 lane 2 个 slot（一次 bulk-SLOAD）
//! - venue `outflow(token)` 的 cap（token0/token1）

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    sol,
    sol_types::SolCall,
};
use std::collections::HashMap;
use tracing::warn;

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
    evm_storage::storage_slots_at_chunked,
    IERC20,
};
use crate::dispatch::amm::AMM;

use super::types::{
    decode_stelaxis_lane, stelaxis_lane_slot, IStelaxisOracle, IStelaxisVenue, StelaxisLaneState,
};
use super::StelaxisPropPool;

const MULTICALL3_ADDRESS: Address =
    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls)
            external
            payable
            returns (Result[] memory returnData);
    }
}

fn next_slot(slot: B256) -> B256 {
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    B256::from(out)
}

/// 初始化单个 Stelaxis pool（按 block 读取配置 + lane + outflow cap）。
pub async fn init_one<N, P>(
    pool: &mut StelaxisPropPool,
    block: BlockId,
    provider: &P,
) -> Result<(), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let venue = IStelaxisVenue::new(pool.venue, provider.clone());
    // venue.oracle() → oracle.REGISTRY()：生产 loader 只调 new(venue, token0, token1)，
    // 等价于 Fermi 在 init 里用 Router.fermi() / traderVault() 解析部署字段。
    let oracle_addr = venue
        .oracle()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: venue.oracle() failed: {e}")))?;
    pool.oracle = oracle_addr;
    let oracle = IStelaxisOracle::new(oracle_addr, provider.clone());
    pool.registry = oracle
        .REGISTRY()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: oracle.REGISTRY() failed: {e}")))?;

    // loader 的 new(venue, token0, token1) 不要求预先知道 laneIndex/pair 方向；
    // pairIdOf 是 token-pair 的不变标识（方向无关）→ laneIndex。
    let pid = oracle
        .pairIdOf(pool.token0, pool.token1)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: pairIdOf failed: {e}")))?;
    if !pid.exists {
        return Err(AMMError::Msg(format!(
            "stelaxis: unknown pair {}/{}",
            pool.token0, pool.token1
        )));
    }
    if pid.pairId > U256::from(u16::MAX) {
        return Err(AMMError::Msg(format!(
            "stelaxis: pairId {} out of range",
            pid.pairId
        )));
    }
    pool.lane_index = pid.pairId.to::<u16>();

    let cfg = oracle
        .pair(U256::from(pool.lane_index))
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: pair({}) failed: {e}", pool.lane_index)))?;

    pool.token0 = cfg.token0;
    pool.token1 = cfg.token1;
    pool.refresh_virtual_address();
    pool.price_scale = u64::try_from(cfg.priceScale).map_err(|_| {
        AMMError::Msg(format!(
            "stelaxis: priceScale {} out of u64",
            cfg.priceScale
        ))
    })?;
    pool.size_unit = u64::try_from(cfg.sizeUnit)
        .map_err(|_| AMMError::Msg(format!("stelaxis: sizeUnit {} out of u64", cfg.sizeUnit)))?;
    pool.decimals0 = cfg.decimals0;

    let token1 = IERC20::new(pool.token1, provider.clone());
    pool.decimals1 = token1
        .decimals()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: token1 decimals failed: {e}")))?;
    if pool.decimals0 > 30 || pool.decimals1 > 30 {
        return Err(AMMError::Msg(format!(
            "stelaxis: unsupported token decimals ({}, {})",
            pool.decimals0, pool.decimals1
        )));
    }

    // 一次 bulk-SLOAD 读 lane 的 2 个 slot。
    let base = stelaxis_lane_slot(pool.oracle, pool.lane_index as u64);
    let words =
        storage_slots_at_chunked::<N, P>(provider, pool.registry, &[base, next_slot(base)], block)
            .await?;
    if words.len() != 2 {
        return Err(AMMError::Msg(format!(
            "stelaxis: expected 2 lane words, got {}",
            words.len()
        )));
    }
    let lane: StelaxisLaneState = decode_stelaxis_lane(words[0], words[1]).ok_or_else(|| {
        AMMError::Msg(format!(
            "stelaxis: malformed lane state for lane {}",
            pool.lane_index
        ))
    })?;
    pool.anchor = lane.anchor;
    pool.block_tag = lane.block_tag;
    pool.update_timestamp = lane.update_timestamp;
    pool.sell_levels = lane.sell_levels;
    pool.buy_levels = lane.buy_levels;
    // 链上初始化拿到的不是 Titan "下一块" 的报价；必须等下一份 Titan 快照才可报价。
    pool.quote_slot = None;

    pool.paused = venue
        .paused()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: paused() failed: {e}")))?;

    for token in [pool.token0, pool.token1] {
        let out = venue
            .outflow(token)
            .block(block)
            .call()
            .await
            .map_err(|e| AMMError::Msg(format!("stelaxis: outflow({token}) failed: {e}")))?;
        let cap: U256 = out.cap;
        if token == pool.token0 {
            pool.outflow_cap_token0 = cap;
        } else {
            pool.outflow_cap_token1 = cap;
        }
    }
    if let Some(block_num) = block.as_u64() {
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
    }

    Ok(())
}

/// 批量初始化 Stelaxis 池子。
pub async fn init_batch<N, P>(
    amms: Vec<AMM>,
    block_number: BlockId,
    provider: P,
) -> Result<Vec<AMM>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let block_num = match block_number.as_u64() {
        Some(n) => n,
        None => provider
            .get_block_number()
            .await
            .map_err(|e| AMMError::Msg(format!("stelaxis: get_block_number failed: {e}")))?,
    };
    let fixed_block = BlockId::from(block_num);

    let mut pools: Vec<StelaxisPropPool> = amms
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::StelaxisPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    if pools.is_empty() {
        return Ok(Vec::new());
    }

    let mut groups: HashMap<Address, Vec<usize>> = HashMap::new();
    for (i, pool) in pools.iter().enumerate() {
        groups.entry(pool.venue).or_default().push(i);
    }
    let mut failed = vec![false; pools.len()];
    let mut last_error: Option<AMMError> = None;
    for (venue, indices) in &groups {
        if let Err(group_err) =
            init_group::<N, P>(&mut pools, indices, *venue, fixed_block, &provider).await
        {
            warn!(
                target: "amms::stelaxis_prop",
                venue = %venue,
                error = %group_err,
                "stelaxis: venue batch failed; retrying pools individually"
            );
            for &i in indices {
                let pool_address = pools[i].virtual_address;
                if let Err(e) = init_one::<N, P>(&mut pools[i], fixed_block, &provider).await {
                    warn!(
                        target: "amms::stelaxis_prop",
                        pool = %pool_address,
                        error = %e,
                        "stelaxis: single-pool fallback init failed; skipping pool"
                    );
                    failed[i] = true;
                    last_error = Some(e);
                }
            }
        }
    }

    let mut out = Vec::with_capacity(pools.len());
    for (i, mut pool) in pools.into_iter().enumerate() {
        if failed[i] {
            continue;
        }
        pool.set_last_synced_block(block_num);
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block_num);
        out.push(AMM::StelaxisPropPool(pool));
    }
    if out.is_empty() {
        if let Some(e) = last_error {
            return Err(e);
        }
    }
    Ok(out)
}

/// 多pool共享同一个 venue/oracle/registry 时的批处理初始化。
///
/// 原 `init_one` 每 pool 9 次 RPC（5 pool=45 次，全串行）。这里用 Multicall3
/// aggregate3 把 pairIdOf、pair、decimals、paused、outflow 合并为 3 次 eth_call，
/// 再把 5×2 个 lane slot 用一次 bulk-SLOAD 读回；整批约 5-6 次 RPC。
async fn init_group<N, P>(
    pools: &mut [StelaxisPropPool],
    indices: &[usize],
    venue_addr: Address,
    block: BlockId,
    provider: &P,
) -> Result<(), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let venue = IStelaxisVenue::new(venue_addr, provider.clone());
    let oracle_addr = venue
        .oracle()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: venue.oracle() failed: {e}")))?;
    let oracle = IStelaxisOracle::new(oracle_addr, provider.clone());
    let registry = oracle
        .REGISTRY()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: oracle.REGISTRY() failed: {e}")))?;
    for &i in indices {
        pools[i].oracle = oracle_addr;
        pools[i].registry = registry;
    }

    let mc = IMulticall3::new(MULTICALL3_ADDRESS, provider.clone());
    let call3 = |target: Address, data: Vec<u8>| IMulticall3::Call3 {
        target,
        allowFailure: false,
        callData: data.into(),
    };

    // (1) pairIdOf：得到每个 pool 的 laneIndex（不能依赖 getPairs 顺序）。
    let calls: Vec<_> = indices
        .iter()
        .map(|&i| {
            call3(
                oracle_addr,
                IStelaxisOracle::pairIdOfCall {
                    tokenA: pools[i].token0,
                    tokenB: pools[i].token1,
                }
                .abi_encode(),
            )
        })
        .collect();
    let results = mc
        .aggregate3(calls)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: pairIdOf multicall failed: {e}")))?;
    for (j, &i) in indices.iter().enumerate() {
        let pid =
            <IStelaxisOracle::pairIdOfCall as SolCall>::abi_decode_returns(&results[j].returnData)
                .map_err(|e| AMMError::Msg(format!("stelaxis: pairIdOf decode failed: {e}")))?;
        if !pid.exists {
            return Err(AMMError::Msg(format!(
                "stelaxis: unknown pair {}/{}",
                pools[i].token0, pools[i].token1
            )));
        }
        if pid.pairId > U256::from(u16::MAX) {
            return Err(AMMError::Msg(format!(
                "stelaxis: pairId {} out of range",
                pid.pairId
            )));
        }
        pools[i].lane_index = pid.pairId.to::<u16>();
    }

    // (2) pair(lane)：token 方向、a/b/c、token1。
    let calls: Vec<_> = indices
        .iter()
        .map(|&i| {
            call3(
                oracle_addr,
                IStelaxisOracle::pairCall {
                    index: U256::from(pools[i].lane_index),
                }
                .abi_encode(),
            )
        })
        .collect();
    let results = mc
        .aggregate3(calls)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: pair() multicall failed: {e}")))?;
    for (j, &i) in indices.iter().enumerate() {
        let cfg =
            <IStelaxisOracle::pairCall as SolCall>::abi_decode_returns(&results[j].returnData)
                .map_err(|e| AMMError::Msg(format!("stelaxis: pair() decode failed: {e}")))?;
        pools[i].token0 = cfg.token0;
        pools[i].token1 = cfg.token1;
        pools[i].refresh_virtual_address();
        pools[i].price_scale = u64::try_from(cfg.priceScale).map_err(|_| {
            AMMError::Msg(format!(
                "stelaxis: priceScale {} out of u64",
                cfg.priceScale
            ))
        })?;
        pools[i].size_unit = u64::try_from(cfg.sizeUnit).map_err(|_| {
            AMMError::Msg(format!("stelaxis: sizeUnit {} out of u64", cfg.sizeUnit))
        })?;
        pools[i].decimals0 = cfg.decimals0;
    }

    // (3) token1 decimals + venue.paused + outflow(token0/token1) 合并一次。
    let mut calls = Vec::new();
    for &i in indices {
        calls.push(call3(pools[i].token1, IERC20::decimalsCall {}.abi_encode()));
    }
    let paused_index = calls.len();
    calls.push(call3(
        venue_addr,
        IStelaxisVenue::pausedCall {}.abi_encode(),
    ));
    let cap_start = calls.len();
    for &i in indices {
        calls.push(call3(
            venue_addr,
            IStelaxisVenue::outflowCall {
                token: pools[i].token0,
            }
            .abi_encode(),
        ));
        calls.push(call3(
            venue_addr,
            IStelaxisVenue::outflowCall {
                token: pools[i].token1,
            }
            .abi_encode(),
        ));
    }
    let results = mc
        .aggregate3(calls)
        .block(block)
        .call()
        .await
        .map_err(|e| {
            AMMError::Msg(format!(
                "stelaxis: decimals/paused/outflow multicall failed: {e}"
            ))
        })?;
    let paused = <IStelaxisVenue::pausedCall as SolCall>::abi_decode_returns(
        &results[paused_index].returnData,
    )
    .map_err(|e| AMMError::Msg(format!("stelaxis: paused decode failed: {e}")))?;
    for (j, &i) in indices.iter().enumerate() {
        pools[i].decimals1 =
            <IERC20::decimalsCall as SolCall>::abi_decode_returns(&results[j].returnData)
                .map_err(|e| AMMError::Msg(format!("stelaxis: decimals decode failed: {e}")))?;
        if pools[i].decimals0 > 30 || pools[i].decimals1 > 30 {
            return Err(AMMError::Msg(format!(
                "stelaxis: unsupported token decimals ({}, {}) for {}",
                pools[i].decimals0, pools[i].decimals1, pools[i].virtual_address
            )));
        }
        pools[i].paused = paused;
        let cap0 = <IStelaxisVenue::outflowCall as SolCall>::abi_decode_returns(
            &results[cap_start + 2 * j].returnData,
        )
        .map_err(|e| AMMError::Msg(format!("stelaxis: outflow decode failed: {e}")))?
        .cap;
        let cap1 = <IStelaxisVenue::outflowCall as SolCall>::abi_decode_returns(
            &results[cap_start + 2 * j + 1].returnData,
        )
        .map_err(|e| AMMError::Msg(format!("stelaxis: outflow decode failed: {e}")))?
        .cap;
        pools[i].outflow_cap_token0 = cap0;
        pools[i].outflow_cap_token1 = cap1;
    }

    // (4) 整组 lane 2 slot 一次 bulk-SLOAD。
    let mut slots = Vec::with_capacity(indices.len() * 2);
    for &i in indices {
        let base = stelaxis_lane_slot(oracle_addr, pools[i].lane_index as u64);
        slots.push(base);
        slots.push(next_slot(base));
    }
    let words = storage_slots_at_chunked::<N, P>(provider, registry, &slots, block).await?;
    if words.len() != slots.len() {
        return Err(AMMError::Msg(format!(
            "stelaxis: expected {} lane words, got {}",
            slots.len(),
            words.len()
        )));
    }
    for (j, &i) in indices.iter().enumerate() {
        let lane: StelaxisLaneState = decode_stelaxis_lane(words[2 * j], words[2 * j + 1])
            .ok_or_else(|| {
                AMMError::Msg(format!(
                    "stelaxis: malformed lane state for lane {}",
                    pools[i].lane_index
                ))
            })?;
        pools[i].anchor = lane.anchor;
        pools[i].block_tag = lane.block_tag;
        pools[i].update_timestamp = lane.update_timestamp;
        pools[i].sell_levels = lane.sell_levels;
        pools[i].buy_levels = lane.buy_levels;
        pools[i].quote_slot = None;
    }
    Ok(())
}

/// 供外部 probe 用：读某 block 的 `outflow(token).cap`。
pub async fn fetch_outflow_cap<N, P>(
    venue: Address,
    token: Address,
    block: BlockId,
    provider: &P,
) -> Result<U256, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let v = IStelaxisVenue::new(venue, provider.clone());
    Ok(v.outflow(token)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("stelaxis: outflow failed: {e}")))?
        .cap)
}
