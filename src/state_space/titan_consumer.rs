//! Titan pAMM 流消费者（M4）。
//!
//! 将 `titan_stream::subscribe_overrides_stream` 的 overrides 快照应用到
//! StateSpace 中的 PropAMM pools，并触发下游变化检测。链上 lane 的周期性
//! 校准已迁到统一的 `propamm_reconcile` 任务。
//!
//! 语义（详见 `docs/fermi_prop/internal.md` §6.4）：
//! - lane 报价：以 Titan v2 流为准（链上 latest 过时），slot 单调守卫在上游，
//!   per-pair `pairSequences` + `update_block` 守卫在应用层兜底；
//! - vault ERC20 余额：不来自 Titan 流（快照 balance 为原生 ETH），
//!   由链上事件账本（ERC20 Transfer）+ PropAMM 周期 reconcile 校准；
//! - 变化检测：快照应用后 `hooks.notify(affected)`（与 realtime 路径一致）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use futures::StreamExt;
use tokio::sync::RwLock;
use tracing::{debug, warn};

use crate::dispatch::amm::AMM;
use crate::propamms::bopamm_prop::titan::apply_titan_snapshot_with_parent_words as apply_bopamm_titan_snapshot_with_parent_words;
use crate::propamms::bopamm_prop::{bopamm_lane_base, bopamm_slot_plus, BOPAMM_VENUE_ADDRESS};
use crate::propamms::fermi_prop::titan::apply_titan_snapshot;
use crate::propamms::goliath_prop::titan::apply_titan_snapshot as apply_goliath_titan_snapshot;
use crate::propamms::jolt_prop::titan::apply_titan_snapshot as apply_jolt_titan_snapshot;
use crate::propamms::kipseli_prop::titan::apply_titan_snapshot as apply_kipseli_titan_snapshot;
use crate::propamms::metric_prop::titan::apply_titan_snapshot as apply_metric_titan_snapshot;
use crate::propamms::stelaxis_prop::titan::apply_titan_snapshot as apply_stelaxis_titan_snapshot;
use crate::propamms::taurusfi_prop::titan::apply_titan_snapshot as apply_taurusfi_titan_snapshot;
use crate::propamms::tempest_prop::titan::apply_titan_snapshot as apply_tempest_titan_snapshot;

use super::hooks::HookRegistry;
use super::titan_stream::{
    subscribe_overrides_stream, TitanOverridesSnapshot, TitanPammStreamConfig,
    TitanQuoteStreamConfig,
};
use super::StateSpace;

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
            | AMM::MetricPropPool(_)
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
            | AMM::GoliathPropPool(_)
            | AMM::MetricPropPool(_) => Some(*addr),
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
        let words = match super::super::core::evm_storage::storage_slots_at::<N, P>(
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
    let mut metric_readings = 0usize;
    let mut metric_sequence_drops = 0usize;
    let mut metric_missing_readings = 0usize;
    let mut metric_venues = 0usize;
    let mut jolt_quotes = 0usize;
    let mut jolt_quotes_cleared = 0usize;
    let mut jolt_sequence_drops = 0usize;
    let mut jolt_stale_rejected = 0usize;
    let mut jolt_malformed_rejected = 0usize;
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
                AMM::MetricPropPool(pool) => {
                    let outcome = apply_metric_titan_snapshot(pool, snapshot);
                    metric_readings += outcome.readings_applied;
                    metric_sequence_drops += outcome.sequence_drops;
                    metric_missing_readings += outcome.missing_readings;
                    metric_venues += outcome.venue_updates;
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
                    jolt_quotes += outcome.quotes_applied;
                    jolt_quotes_cleared += outcome.quotes_cleared;
                    jolt_sequence_drops += outcome.sequence_drops;
                    jolt_stale_rejected += outcome.stale_rejected;
                    jolt_malformed_rejected += outcome.malformed_rejected;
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
            metric_readings,
            metric_sequence_drops,
            metric_missing_readings,
            metric_venues,
            jolt_quotes,
            jolt_quotes_cleared,
            jolt_sequence_drops,
            jolt_stale_rejected,
            jolt_malformed_rejected,
            affected = affected.len(),
            "titan overrides applied to propamm pools"
        );
    }
    affected
}

/// Titan pAMM 流消费者主循环（挂载于 `ensure_background_tasks`）。
///
/// 只负责 WS overrides 快照 → `apply_snapshot_to_state` → `hooks.notify(affected)`。
/// 链上 lane/余额/元数据的周期校准由统一 `propamm_reconcile` 任务负责。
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

    use crate::propamms::fermi_prop::factory::FermiPropFactory;
    use crate::propamms::fermi_prop::types::IFermiEngine::TokenPair;
    use crate::propamms::fermi_prop::FermiPropPool;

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
            chain_id: 1,
            ..Default::default()
        }))
    }

    fn real_snapshot(
        price_e8: u64,
        update_block: u64,
        sequence: u64,
    ) -> Arc<TitanOverridesSnapshot> {
        let price_slot = crate::propamms::fermi_prop::fermi_oracle_price_slot(weth(), usdc());
        let meta_slot = crate::propamms::fermi_prop::fermi_oracle_meta_slot(weth(), usdc());
        let meta = (U256::from(5000u64) << U256::from(192)) | U256::from(update_block);
        let payload = json!({
            "venues": [{
                "maker": "Fermi",
                "quoteAddress": crate::propamms::fermi_prop::FERMI_ROUTER_ADDRESS.to_string(),
                "assetPairs": [{"token_1": weth().to_string(), "token_2": usdc().to_string()}],
                "pairSequences": [sequence.to_string()],
                "slot": 15058570u64,
                "blockNumber": update_block,
                "stateOverride": {
                    crate::propamms::fermi_prop::FERMI_ORACLE_ADDRESS.to_string(): {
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
            chain_id: 1,
            ..Default::default()
        }));
        let affected =
            apply_snapshot_to_state(&state, &real_snapshot(242374096470, 26677872, 1)).await;
        assert!(affected.is_empty());
    }
}
