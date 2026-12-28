//! Titan pAMM 流消费者（M4）。
//!
//! 将 `titan_stream::subscribe_overrides_stream` 的 overrides 快照应用到
//! StateSpace 中的 Fermi pools，并触发下游变化检测；同时周期性用链上
//! `eth_getStorageAt` 校准 registry lane（断流/漏消息兜底）。
//!
//! 语义（详见 `docs/fermi_prop/internal.md` §6.4）：
//! - lane 报价：以 Titan v2 流为准（链上 latest 过时），slot 单调守卫在上游，
//!   per-pair `pairSequences` + `update_block` 守卫在应用层兜底；
//! - vault ERC20 余额：不来自 Titan 流（快照 balance 为原生 ETH），
//!   由链上事件账本（ERC20 Transfer）+ 通用 maintenance 快照校准；
//!   本任务只校准 lane（`reconcile_lanes`）；
//! - 变化检测：快照应用后 `hooks.notify(affected)`（与 realtime 路径一致）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use futures::StreamExt;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use crate::amms::amm::AMM;
use crate::amms::bopamm_prop::titan::{
    apply_titan_snapshot as apply_bopamm_titan_snapshot,
    apply_titan_snapshot_with_parent_words as apply_bopamm_titan_snapshot_with_parent_words,
};
use crate::amms::bopamm_prop::{bopamm_lane_base, bopamm_slot_plus, BOPAMM_VENUE_ADDRESS};
use crate::amms::fermi_prop::titan::apply_titan_snapshot;
use crate::amms::fermi_prop::{fermi_oracle_meta_slot, fermi_oracle_price_slot, FermiLane};
use crate::amms::goliath_prop::titan::apply_titan_snapshot as apply_goliath_titan_snapshot;
use crate::amms::jolt_prop::titan::apply_titan_snapshot as apply_jolt_titan_snapshot;
use crate::amms::kipseli_prop::titan::apply_titan_snapshot as apply_kipseli_titan_snapshot;
use crate::amms::stelaxis_prop::titan::apply_titan_snapshot as apply_stelaxis_titan_snapshot;
use crate::amms::stelaxis_prop::types::{
    decode_stelaxis_lane, stelaxis_lane_slot, IStelaxisVenue, STELAXIS_BEACON_GENESIS_TS,
    STELAXIS_SECS_PER_SLOT,
};
use crate::amms::taurusfi_prop::titan::apply_titan_snapshot as apply_taurusfi_titan_snapshot;
use crate::amms::tempest_prop::titan::apply_titan_snapshot as apply_tempest_titan_snapshot;

use super::hooks::HookRegistry;
use super::titan_stream::{
    subscribe_overrides_stream, TitanOverridesSnapshot, TitanPammStreamConfig,
    TitanQuoteStreamConfig,
};
use super::StateSpace;

/// Stelaxis 链上兜底独立于 Fermi 的 30s reconcile：其报价状态以 Titan
/// 流为主，缺失时 freshness gate 已拒绝旧 quote；链上 lane 通常也是旧块
/// 状态，只能做一致性兜底（不能恢复下一块）。且 5 条 lane 的 paused/cap/
/// 2×slot 读取代价不低，因此改为 5 分钟一次（与常见非事件同步同量级）。
const STELAXIS_RECONCILE_INTERVAL: Duration = Duration::from_secs(300);

/// 该 AMM 变体是否需要 Titan 实时流（链上看不到的高频报价）。
///
/// 目前：Fermi / Stelaxis / Tempest / Kipseli / Goliath（Titan v2 venues）。
pub(crate) fn pool_requires_titan_stream(amm: &AMM) -> bool {
    matches!(
        amm,
        AMM::FermiPropPool(_)
            | AMM::StelaxisPropPool(_)
            | AMM::TempestPropPool(_)
            | AMM::KipseliPropPool(_)
            | AMM::BopAmmPropPool(_)
            | AMM::JoltPropPool(_)
            | AMM::TaurusFiPropPool(_)
            | AMM::GoliathPropPool(_)
    )
}

/// 收集 StateSpace 中全部需要 Titan 流的 pool 地址。
async fn titan_pool_addresses(state: &Arc<RwLock<StateSpace>>) -> Vec<Address> {
    let guard = state.read().await;
    guard
        .state
        .iter()
        .filter_map(|(addr, amm)| match amm.as_ref() {
            AMM::FermiPropPool(_)
            | AMM::StelaxisPropPool(_)
            | AMM::TempestPropPool(_)
            | AMM::KipseliPropPool(_)
            | AMM::BopAmmPropPool(_)
            | AMM::JoltPropPool(_)
            | AMM::TaurusFiPropPool(_)
            | AMM::GoliathPropPool(_) => Some(*addr),
            _ => None,
        })
        .collect()
}

async fn bopamm_parent_word_map<N, P>(
    state: &Arc<RwLock<StateSpace>>,
    snapshot: &TitanOverridesSnapshot,
    provider: &P,
) -> HashMap<Address, Vec<U256>>
where
    N: Network,
    P: Provider<N>,
{
    type Info = (
        Address,
        Address,
        Address,
        Address,
        u8,
        Address,
        Address,
        Option<u64>,
        Option<Vec<U256>>,
    );
    let infos: Vec<Info> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::BopAmmPropPool(pool) => Some((
                    *addr,
                    pool.venue,
                    pool.pricing,
                    pool.registry,
                    pool.asset_id,
                    pool.token0,
                    pool.token1,
                    pool.lane_block,
                    pool.lane_base_words.clone(),
                )),
                _ => None,
            })
            .collect()
    };
    let mut parents = HashMap::new();
    // Group cache misses by (registry, parent block) so all assets of one block
    // share one bulk-SLOAD eth_call instead of 4-6 sequential getStorageAt calls.
    let mut groups: HashMap<(Address, u64), Vec<(Address, Address, u8)>> = HashMap::new();
    for (addr, venue, pricing, registry, asset_id, token0, token1, lane_block, cached) in infos {
        let Some(venue_snapshot) = snapshot.venues.iter().find(|v| v.quote_address == venue) else {
            continue;
        };
        let relevant = venue_snapshot.asset_pairs.iter().any(|p| {
            (p.token_1 == token0 && p.token_2 == token1)
                || (p.token_1 == token1 && p.token_2 == token0)
        });
        if !relevant {
            continue;
        }
        let Some(target) = venue_snapshot.block_number.or(snapshot.block_number) else {
            continue;
        };
        if lane_block == Some(target) {
            if let Some(words) = cached {
                parents.insert(addr, words);
            }
            continue;
        }
        let Some(parent) = target.checked_sub(1) else {
            continue;
        };
        groups
            .entry((registry, parent))
            .or_default()
            .push((addr, pricing, asset_id));
    }

    for ((registry, parent), group) in groups {
        let mut slots = Vec::with_capacity(group.len() * 6);
        for (_, pricing, asset_id) in &group {
            let base = bopamm_lane_base(*pricing, *asset_id);
            for i in 0..6u8 {
                slots.push(bopamm_slot_plus(base, i));
            }
        }
        let words = match super::super::amms::evm_storage::storage_slots_at::<N, P>(
            provider,
            registry,
            &slots,
            BlockId::from(parent),
        )
        .await
        {
            Ok(words) => words,
            Err(e) => {
                warn!(
                    error = %e,
                    parent,
                    registry = %registry,
                    "bopamm parent lane bulk read failed; keep fallback baseline"
                );
                continue;
            }
        };
        for (i, (addr, _, _)) in group.iter().enumerate() {
            let slice = &words[i * 6..i * 6 + 6];
            let num_slots = ((slice[0] >> 216usize) & U256::from(0xffu64)).to::<u64>();
            if (2..=6).contains(&num_slots) {
                parents.insert(*addr, slice[..num_slots as usize].to_vec());
            }
        }
    }
    parents
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BopAmmPass {
    All,
    NonBopAmmOnly,
    BopAmmOnly,
}

async fn apply_snapshot_to_state(
    state: &Arc<RwLock<StateSpace>>,
    snapshot: &Arc<TitanOverridesSnapshot>,
) -> Vec<Address> {
    apply_snapshot_to_state_with_parents(state, snapshot, None, BopAmmPass::All).await
}

async fn apply_snapshot_to_state_with_parents(
    state: &Arc<RwLock<StateSpace>>,
    snapshot: &Arc<TitanOverridesSnapshot>,
    bopamm_parents: Option<&HashMap<Address, Vec<U256>>>,
    bopamm_pass: BopAmmPass,
) -> Vec<Address> {
    let addresses = titan_pool_addresses(state).await;
    if addresses.is_empty() {
        return Vec::new();
    }

    let mut affected = Vec::new();
    let mut lanes = 0usize;
    let mut sequence_drops = 0usize;
    let mut stale_rejected = 0usize;
    let mut fermi_venues = 0usize;
    let mut stelaxis_lanes = 0usize;
    let mut stelaxis_sequence_drops = 0usize;
    let mut stelaxis_stale_rejected = 0usize;
    let mut tempest_lanes = 0usize;
    let mut tempest_sequence_drops = 0usize;
    let mut tempest_stale_rejected = 0usize;
    let mut tempest_malformed_rejected = 0usize;
    let mut kipseli_lanes = 0usize;
    let mut kipseli_sequence_drops = 0usize;
    let mut kipseli_stale_rejected = 0usize;
    let mut kipseli_malformed_rejected = 0usize;
    let mut kipseli_inactive = 0usize;
    let mut goliath_quotes = 0usize;
    let mut goliath_sequence_drops = 0usize;
    let mut goliath_stale_rejected = 0usize;
    let mut goliath_malformed_rejected = 0usize;
    let mut bopamm_lanes = 0usize;
    let mut bopamm_sequence_drops = 0usize;
    let mut bopamm_stale_rejected = 0usize;
    let mut bopamm_malformed_rejected = 0usize;
    let mut taurusfi_lanes = 0usize;
    let mut taurusfi_sequence_drops = 0usize;
    let mut taurusfi_stale_rejected = 0usize;
    let mut taurusfi_malformed_rejected = 0usize;
    {
        let mut guard = state.write().await;
        for addr in addresses {
            let Some(amm) = guard.get_mut_cow(&addr) else {
                continue;
            };
            let is_bopamm = matches!(amm, AMM::BopAmmPropPool(_));
            if (bopamm_pass == BopAmmPass::NonBopAmmOnly && is_bopamm)
                || (bopamm_pass == BopAmmPass::BopAmmOnly && !is_bopamm)
            {
                continue;
            }
            match amm {
                AMM::FermiPropPool(pool) => {
                    let outcome = apply_titan_snapshot(pool, snapshot);
                    lanes += outcome.lanes_applied;
                    sequence_drops += outcome.sequence_drops;
                    stale_rejected += outcome.stale_rejected;
                    fermi_venues += outcome.fermi_venue_updates;
                    affected.extend(outcome.affected_pools);
                }
                AMM::StelaxisPropPool(pool) => {
                    let outcome = apply_stelaxis_titan_snapshot(pool, snapshot);
                    stelaxis_lanes += outcome.lanes_applied;
                    stelaxis_sequence_drops += outcome.sequence_drops;
                    stelaxis_stale_rejected += outcome.stale_rejected;
                    affected.extend(outcome.affected_pools);
                }
                AMM::TempestPropPool(pool) => {
                    let outcome = apply_tempest_titan_snapshot(pool, snapshot);
                    tempest_lanes += outcome.lanes_applied;
                    tempest_sequence_drops += outcome.sequence_drops;
                    tempest_stale_rejected += outcome.stale_rejected;
                    tempest_malformed_rejected += outcome.malformed_rejected;
                    affected.extend(outcome.affected_pools);
                }
                AMM::KipseliPropPool(pool) => {
                    let outcome = apply_kipseli_titan_snapshot(pool, snapshot);
                    kipseli_lanes += outcome.lanes_applied;
                    kipseli_sequence_drops += outcome.sequence_drops;
                    kipseli_stale_rejected += outcome.stale_rejected;
                    kipseli_malformed_rejected += outcome.malformed_rejected;
                    kipseli_inactive += outcome.inactive_rejected;
                    affected.extend(outcome.affected_pools);
                }
                AMM::JoltPropPool(pool) => {
                    let outcome = apply_jolt_titan_snapshot(pool, snapshot);
                    affected.extend(outcome.affected_pools);
                }
                AMM::GoliathPropPool(pool) => {
                    let outcome = apply_goliath_titan_snapshot(pool, snapshot);
                    goliath_quotes += outcome.quotes_applied;
                    goliath_sequence_drops += outcome.sequence_drops;
                    goliath_stale_rejected += outcome.stale_rejected;
                    goliath_malformed_rejected += outcome.malformed_rejected;
                    affected.extend(outcome.affected_pools);
                }
                AMM::BopAmmPropPool(pool) => {
                    let parent = bopamm_parents
                        .and_then(|parents| parents.get(&addr))
                        .map(Vec::as_slice);
                    let outcome =
                        apply_bopamm_titan_snapshot_with_parent_words(pool, snapshot, parent);
                    bopamm_lanes += outcome.lanes_applied;
                    bopamm_sequence_drops += outcome.sequence_drops;
                    bopamm_stale_rejected += outcome.stale_rejected;
                    bopamm_malformed_rejected += outcome.malformed_rejected;
                    affected.extend(outcome.affected_pools);
                }
                AMM::TaurusFiPropPool(pool) => {
                    let outcome = apply_taurusfi_titan_snapshot(pool, snapshot);
                    taurusfi_lanes += outcome.lanes_applied;
                    taurusfi_sequence_drops += outcome.sequence_drops;
                    taurusfi_stale_rejected += outcome.stale_rejected;
                    taurusfi_malformed_rejected += outcome.malformed_rejected;
                    affected.extend(outcome.affected_pools);
                }
                _ => {}
            }
        }
    }

    if !affected.is_empty() {
        debug!(
            slot = ?snapshot.slot,
            block = ?snapshot.block_number,
            lanes,
            fermi_venues,
            sequence_drops,
            stale_rejected,
            stelaxis_lanes,
            stelaxis_sequence_drops,
            stelaxis_stale_rejected,
            tempest_lanes,
            tempest_sequence_drops,
            tempest_stale_rejected,
            tempest_malformed_rejected,
            kipseli_lanes,
            kipseli_sequence_drops,
            kipseli_stale_rejected,
            kipseli_malformed_rejected,
            kipseli_inactive,
            goliath_quotes,
            goliath_sequence_drops,
            goliath_stale_rejected,
            goliath_malformed_rejected,
            bopamm_lanes,
            bopamm_sequence_drops,
            bopamm_stale_rejected,
            bopamm_malformed_rejected,
            taurusfi_lanes,
            taurusfi_sequence_drops,
            taurusfi_stale_rejected,
            taurusfi_malformed_rejected,
            affected = affected.len(),
            "titan overrides applied to propamm pools"
        );
    }
    affected
}

/// 链上校准：读当前 Oracle lane 槽位（price/meta），链上比本地新则刷新
///（断流/漏消息兜底）。vault ERC20 余额不来自 Titan，走事件账本（ERC20 Transfer）
/// + 通用 maintenance 的 init_batch 快照；本函数只校准 lane。
async fn reconcile_lanes<N, P>(state: &Arc<RwLock<StateSpace>>, provider: &P)
where
    N: Network,
    P: Provider<N>,
{
    let pools: Vec<(Address, Address, Address, Address)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::FermiPropPool(p) => Some((*addr, p.oracle_address, p.token_a, p.token_b)),
                _ => None,
            })
            .collect()
    };
    if pools.is_empty() {
        return;
    }

    for (addr, oracle, token_a, token_b) in pools {
        let price_slot = fermi_oracle_price_slot(token_a, token_b);
        let meta_slot = fermi_oracle_meta_slot(token_a, token_b);
        let price_word = match provider
            .get_storage_at(oracle, U256::from_be_bytes(price_slot.0))
            .block_id(BlockId::latest())
            .await
        {
            Ok(word) => word,
            Err(e) => {
                warn!(
                    target: "state_space::titan_consumer",
                    pool = %addr,
                    error = %e,
                    "titan reconcile: oracle lane price read failed"
                );
                continue;
            }
        };
        let meta_word = provider
            .get_storage_at(oracle, U256::from_be_bytes(meta_slot.0))
            .block_id(BlockId::latest())
            .await
            .ok();
        let Some(lane) = FermiLane::from_v2_slots(price_word, meta_word, 1) else {
            continue;
        };

        let mut guard = state.write().await;
        let Some(AMM::FermiPropPool(pool)) = guard.get_mut_cow(&addr) else {
            continue;
        };
        if lane.update_block > pool.lane.update_block {
            // 链上比本地新：流可能断线/漏消息，以链上为准刷新。
            if pool.apply_titan_lane(lane, None) {
                info!(
                    target: "state_space::titan_consumer",
                    pool = %addr,
                    local_block = pool.lane.update_block,
                    chain_block = lane.update_block,
                    "titan reconcile: onchain lane newer, refreshed"
                );
            }
        } else if lane.update_block < pool.lane.update_block {
            // 流比链上新：正常（报价走私有流不上链），仅保留调试日志。
            debug!(
                target: "state_space::titan_consumer",
                pool = %addr,
                local_block = pool.lane.update_block,
                chain_block = lane.update_block,
                "titan reconcile: stream ahead of onchain (expected)"
            );
        }
    }
}

fn stelaxis_slot_from_timestamp(ts: u64) -> Option<u64> {
    if ts < STELAXIS_BEACON_GENESIS_TS {
        return None;
    }
    let delta = ts - STELAXIS_BEACON_GENESIS_TS;
    (delta % STELAXIS_SECS_PER_SLOT == 0).then_some(delta / STELAXIS_SECS_PER_SLOT)
}

/// Stelaxis 的兜底链上校准。
///
/// Titan 流是 Stelaxis 报价状态的唯一实时来源；registry `updateState` 没有
/// 事件，venue 的 Swapped/pause 事件也不携带新 book。流断/漏消息时本地 quote
/// 会被 freshness gate 拒绝，但不会被修复。这里周期性读 registry 的两 slot
/// （以及 venue 的 paused / outflow cap），在链上状态比本地新（或同块字段
/// 不同）时仅在短写锁内合并进 pool；**不整只覆盖**（pairSequences 也不动，
/// 下一份 Titan 快照仍按 sequence 正常更新）。
async fn reconcile_stelaxis_lanes<N, P>(state: &Arc<RwLock<StateSpace>>, provider: &P)
where
    N: Network,
    P: Provider<N> + Clone,
{
    let pools: Vec<(Address, Address, Address, Address, u16, Address, Address)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::StelaxisPropPool(p) => Some((
                    *addr,
                    p.venue,
                    p.oracle,
                    p.registry,
                    p.lane_index,
                    p.token0,
                    p.token1,
                )),
                _ => None,
            })
            .collect()
    };
    if pools.is_empty() {
        return;
    }
    let block_number = match provider.get_block_number().await {
        Ok(n) => n,
        Err(e) => {
            warn!(target: "state_space::titan_consumer", error = %e, "stelaxis reconcile: get_block_number failed");
            return;
        }
    };
    let block_id = BlockId::from(block_number);

    for (addr, venue_addr, oracle, registry, lane_index, token0, token1) in pools {
        let base = stelaxis_lane_slot(oracle, lane_index as u64);
        let slot1 = B256::from(U256::from_be_slice(base.as_slice()) + U256::from(1u8));
        let word0 = match provider
            .get_storage_at(registry, U256::from_be_bytes(base.0))
            .block_id(block_id)
            .await
        {
            Ok(w) => w,
            Err(e) => {
                warn!(target: "state_space::titan_consumer", pool = %addr, error = %e, "stelaxis reconcile: lane slot0 read failed");
                continue;
            }
        };
        let word1 = match provider
            .get_storage_at(registry, U256::from_be_bytes(slot1.0))
            .block_id(block_id)
            .await
        {
            Ok(w) => w,
            Err(e) => {
                warn!(target: "state_space::titan_consumer", pool = %addr, error = %e, "stelaxis reconcile: lane slot1 read failed");
                continue;
            }
        };
        let Some(lane) = decode_stelaxis_lane(word0, word1) else {
            continue;
        };

        // paused / outflow cap 不属于 lane，但 swap 执行同样依赖它们，一起刷新。
        let venue = IStelaxisVenue::new(venue_addr, provider.clone());
        let paused = match venue.paused().block(block_id).call().await {
            Ok(v) => v,
            Err(e) => {
                warn!(target: "state_space::titan_consumer", pool = %addr, error = %e, "stelaxis reconcile: paused() failed");
                continue;
            }
        };
        let mut caps = [U256::ZERO; 2];
        let mut cap_ok = true;
        for (i, token) in [token0, token1].into_iter().enumerate() {
            match venue.outflow(token).block(block_id).call().await {
                Ok(out) => caps[i] = out.cap,
                Err(e) => {
                    warn!(target: "state_space::titan_consumer", pool = %addr, error = %e, "stelaxis reconcile: outflow() failed");
                    cap_ok = false;
                    break;
                }
            }
        }
        if !cap_ok {
            continue;
        }

        let slot = stelaxis_slot_from_timestamp(lane.update_timestamp);
        let mut guard = state.write().await;
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::StelaxisPropPool(pool) = amm else {
            continue;
        };
        let local_block = pool.block_tag & 0xffff_ffff;
        let chain_block = lane.block_tag & 0xffff_ffff;
        let same_lane = pool.anchor == lane.anchor
            && pool.block_tag == lane.block_tag
            && pool.update_timestamp == lane.update_timestamp
            && pool.sell_levels == lane.sell_levels
            && pool.buy_levels == lane.buy_levels;
        if chain_block > local_block
            || (chain_block == local_block && (!same_lane || pool.quote_slot != slot))
        {
            let drift = chain_block == local_block && !same_lane;
            pool.anchor = lane.anchor;
            pool.block_tag = lane.block_tag;
            pool.update_timestamp = lane.update_timestamp;
            pool.sell_levels = lane.sell_levels;
            pool.buy_levels = lane.buy_levels;
            pool.quote_slot = slot;
            if drift {
                warn!(
                    target: "state_space::titan_consumer",
                    pool = %addr,
                    block = chain_block,
                    "stelaxis reconcile: same-block lane drifted from local; applied chain state"
                );
            }
        }
        if pool.paused != paused {
            pool.paused = paused;
            info!(target: "state_space::titan_consumer", pool = %addr, paused, "stelaxis reconcile: paused updated");
        }
        if pool.outflow_cap_token0 != caps[0] || pool.outflow_cap_token1 != caps[1] {
            pool.outflow_cap_token0 = caps[0];
            pool.outflow_cap_token1 = caps[1];
            info!(target: "state_space::titan_consumer", pool = %addr, "stelaxis reconcile: outflow caps updated");
        }
    }
}

/// Titan pAMM 流消费者主循环（挂载于 `ensure_background_tasks`）。
///
/// `tokio::select!` 双路：
/// - WS overrides 快照 → `apply_snapshot_to_state` → `hooks.notify(affected)`；
/// - 周期 reconcile（链上校准），间隔由 `TitanPammStreamConfig::reconcile_interval` 决定。
pub async fn run_titan_pamm_stream_task<N, P>(
    config: TitanPammStreamConfig,
    state: Arc<RwLock<StateSpace>>,
    hooks: HookRegistry<Vec<Address>>,
    provider: P,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let stream_config = TitanQuoteStreamConfig {
        ws_url: config.ws_url.clone(),
        rpc_url: config.rpc_url.clone(),
        idle_timeout: config.idle_timeout,
        reconnect_delay: config.reconnect_delay,
    };
    let mut stream = Box::pin(subscribe_overrides_stream(stream_config));
    let mut reconcile = tokio::time::interval(config.reconcile_interval);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 首个 tick 立即触发一次校准（冷启动对齐）。
    reconcile.tick().await;
    let mut stelaxis_reconcile = tokio::time::interval(STELAXIS_RECONCILE_INTERVAL);
    stelaxis_reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            item = stream.next() => {
                match item {
                    Some(Ok(snapshot)) => {
                        let has_bopamm = snapshot
                            .venues
                            .iter()
                            .any(|v| v.quote_address == BOPAMM_VENUE_ADDRESS);
                        if has_bopamm {
                            // Apply other propAMM venues first: BopAmm needs an
                            // async parent-baseline state read, and it must not
                            // delay the sibling protocols in this snapshot.
                            let affected = apply_snapshot_to_state_with_parents(
                                &state,
                                &snapshot,
                                None,
                                BopAmmPass::NonBopAmmOnly,
                            )
                            .await;
                            if !affected.is_empty() {
                                hooks.notify(&affected).await;
                            }
                            let parents =
                                bopamm_parent_word_map(&state, &snapshot, &provider).await;
                            let affected = apply_snapshot_to_state_with_parents(
                                &state,
                                &snapshot,
                                Some(&parents),
                                BopAmmPass::BopAmmOnly,
                            )
                            .await;
                            if !affected.is_empty() {
                                hooks.notify(&affected).await;
                            }
                        } else {
                            let affected = apply_snapshot_to_state(&state, &snapshot).await;
                            if !affected.is_empty() {
                                hooks.notify(&affected).await;
                            }
                        }
                    }
                    Some(Err(e)) => {
                        warn!(target: "state_space::titan_consumer", error = ?e, "titan stream item error");
                    }
                    None => {
                        warn!(target: "state_space::titan_consumer", "titan stream ended, waiting before restart");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
            _ = reconcile.tick() => {
                reconcile_lanes::<N, P>(&state, &provider).await;
            }
            _ = stelaxis_reconcile.tick() => {
                reconcile_stelaxis_lanes::<N, P>(&state, &provider).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, U256};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use crate::amms::fermi_prop::factory::FermiPropFactory;
    use crate::amms::fermi_prop::types::IFermiEngine::TokenPair;
    use crate::amms::fermi_prop::FermiPropPool;

    fn weth() -> Address {
        address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2")
    }
    fn usdc() -> Address {
        address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48")
    }

    fn pool() -> FermiPropPool {
        FermiPropFactory::new_default(1, 1).skeleton(
            TokenPair {
                token0: weth(),
                token1: usdc(),
                active: true,
            },
            1,
        )
    }

    fn state_with_pool(p: FermiPropPool) -> Arc<RwLock<StateSpace>> {
        let mut state = HashMap::new();
        state.insert(p.virtual_address, Arc::new(AMM::FermiPropPool(p)));
        Arc::new(RwLock::new(StateSpace {
            state,
            realtime_head: Arc::new(AtomicU64::new(0)),
            canonical_head: Arc::new(AtomicU64::new(0)),
            chain_id: 1,
        }))
    }

    fn real_snapshot(
        price_e8: u64,
        update_block: u64,
        sequence: u64,
    ) -> Arc<TitanOverridesSnapshot> {
        let price_slot = crate::amms::fermi_prop::fermi_oracle_price_slot(weth(), usdc());
        let meta_slot = crate::amms::fermi_prop::fermi_oracle_meta_slot(weth(), usdc());
        let meta = (U256::from(5000u64) << U256::from(192)) | U256::from(update_block);
        let payload = json!({
            "venues": [{
                "maker": "Fermi",
                "quoteAddress": crate::amms::fermi_prop::FERMI_ROUTER_ADDRESS.to_string(),
                "assetPairs": [{"token_1": weth().to_string(), "token_2": usdc().to_string()}],
                "pairSequences": [sequence.to_string()],
                "slot": 15058570u64,
                "blockNumber": update_block,
                "stateOverride": {
                    crate::amms::fermi_prop::FERMI_ORACLE_ADDRESS.to_string(): {
                        "stateDiff": {
                            price_slot.to_string(): format!("{:#x}", U256::from(price_e8)),
                            meta_slot.to_string(): format!("{meta:#x}")
                        }
                    }
                }
            }]
        });
        Arc::new(TitanOverridesSnapshot::parse(&payload).unwrap())
    }

    #[test]
    fn requires_titan_stream_only_for_fermi() {
        use crate::amms::uniswap_v2::UniswapV2Pool;
        let fermi = AMM::FermiPropPool(pool());
        let other = AMM::UniswapV2Pool(UniswapV2Pool::default());
        assert!(pool_requires_titan_stream(&fermi));
        assert!(!pool_requires_titan_stream(&other));
    }

    #[tokio::test]
    async fn applies_snapshot_and_reports_affected() {
        let state = state_with_pool(pool());
        let affected =
            apply_snapshot_to_state(&state, &real_snapshot(242374096470, 26677872, 1)).await;
        assert_eq!(affected.len(), 1);
        let guard = state.read().await;
        let pool_addr = affected[0];
        let AMM::FermiPropPool(p) = guard.get(&pool_addr).unwrap() else {
            panic!("not fermi");
        };
        assert_eq!(p.lane.fair_price_e8, 242374096470);
        assert_eq!(p.lane.update_block, 26677872);
    }

    #[tokio::test]
    async fn same_snapshot_is_idempotent_no_affected() {
        let state = state_with_pool(pool());
        let snapshot = real_snapshot(242374096470, 26677872, 1);
        let first = apply_snapshot_to_state(&state, &snapshot).await;
        assert_eq!(first.len(), 1);
        let second = apply_snapshot_to_state(&state, &snapshot).await;
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn no_fermi_pools_no_affected() {
        let state = Arc::new(RwLock::new(StateSpace {
            state: HashMap::new(),
            realtime_head: Arc::new(AtomicU64::new(0)),
            canonical_head: Arc::new(AtomicU64::new(0)),
            chain_id: 1,
        }));
        let affected =
            apply_snapshot_to_state(&state, &real_snapshot(242374096470, 26677872, 1)).await;
        assert!(affected.is_empty());
    }
}
