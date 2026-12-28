//! Periodic reconciliation for Ethereum Titan-v2 PropAMM pools.
//!
//! The Titan stream owns next-block quote state. This task owns the *other*
//! chain-derived dynamic fields that are either eventless (caps, params,
//! listed tokens, asset config) or event-primary but need a periodic repair
//! path (vault balances after a missed Transfer/Swapped). It deliberately
//! performs field-level merges: it never replaces a live Titan lane, the
//! per-block used/consumed overlay, or a protocol's quote identity unless the
//! protocol identity itself changed.
//!
//! The scheduler is one loop with **per-protocol policies**. It must not use
//! `last_synced_block` as its due timestamp: that watermark is advanced by
//! events, so busy pools would starve while quiet pools are refreshed. Due
//! times are wall-clock based and every pool of a variant is refreshed when its
//! variant is due; there is no fixed 80-pool global batch.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use tokio::sync::RwLock;
use tracing::{debug, warn};

use crate::amms::amm::{AutomatedMarketMaker, Variant, AMM};
use crate::amms::fermi_prop::{fermi_oracle_meta_slot, fermi_oracle_price_slot, FermiLane};
use crate::amms::stelaxis_prop::types::{
    decode_stelaxis_lane, stelaxis_lane_slot, IStelaxisVenue, STELAXIS_BEACON_GENESIS_TS,
    STELAXIS_SECS_PER_SLOT,
};

use super::hooks::HookRegistry;
use super::StateSpace;

/// Ethereum PropAMM variants managed by this task.
pub const ETHEREUM_PROPAMM_VARIANTS: [Variant; 8] = [
    Variant::FermiPropPool,
    Variant::StelaxisPropPool,
    Variant::GoliathPropPool,
    Variant::TempestPropPool,
    Variant::KipseliPropPool,
    Variant::TaurusFiPropPool,
    Variant::JoltPropPool,
    Variant::BopAmmPropPool,
];

const DEFAULT_INTERVAL: Duration = Duration::from_secs(300);
const RECONCILE_TICK: Duration = Duration::from_secs(5);
const RECONCILE_RETRY: Duration = Duration::from_secs(15);

/// Per-protocol periodic-reconcile policy for the Ethereum PropAMM family.
///
/// All eight families default to 300s. High-frequency quote/vault/used state is
/// on Titan/events; the periodic path only repairs sparse admin metadata and
/// missed event ledgers. 300s is a bounded-staleness upper bound, not a claim
/// that these fields change every five minutes. Production can override any
/// variant independently.
#[derive(Debug, Clone)]
pub struct PropAmmReconcileConfig {
    pub default_interval: Duration,
    pub intervals: HashMap<Variant, Duration>,
    pub tick_interval: Duration,
}

#[derive(Debug, Default)]
struct ReconcileReport {
    affected: Vec<Address>,
    failed: Vec<Address>,
}

/// Next retry delay for a variant that still has failed pools. Starts at
/// `RECONCILE_RETRY`, doubles each consecutive failure, and never exceeds the
/// variant's own interval. `current == None` means the previous attempt was
/// clean, so the backoff restarts from the initial delay.
fn next_retry_delay(current: Option<Duration>, interval: Duration) -> (Duration, Duration) {
    let delay = current.unwrap_or(RECONCILE_RETRY).min(interval);
    let next = delay.saturating_mul(2).min(interval);
    (delay, next)
}

impl Default for PropAmmReconcileConfig {
    fn default() -> Self {
        let mut intervals = HashMap::new();
        for variant in ETHEREUM_PROPAMM_VARIANTS {
            intervals.insert(variant, DEFAULT_INTERVAL);
        }
        Self {
            default_interval: DEFAULT_INTERVAL,
            intervals,
            tick_interval: RECONCILE_TICK,
        }
    }
}

impl PropAmmReconcileConfig {
    pub fn interval_for(&self, variant: Variant) -> Duration {
        self.intervals
            .get(&variant)
            .copied()
            .unwrap_or(self.default_interval)
    }

    pub fn set_interval(&mut self, variant: Variant, interval: Duration) {
        self.intervals
            .insert(variant, interval.max(Duration::from_secs(1)));
    }

    pub fn with_interval(mut self, variant: Variant, interval: Duration) -> Self {
        self.set_interval(variant, interval);
        self
    }
}

/// One reconcile loop shared by all Ethereum PropAMM variants.
pub async fn run_propamm_reconcile_task<N, P>(
    config: PropAmmReconcileConfig,
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    hooks: HookRegistry<Vec<Address>>,
) where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut next_due: HashMap<Variant, Instant> = ETHEREUM_PROPAMM_VARIANTS
        .iter()
        .copied()
        .map(|variant| (variant, Instant::now()))
        .collect();
    let mut retry_delay: HashMap<Variant, Duration> = HashMap::new();

    loop {
        let now = Instant::now();
        let due: Vec<Variant> = ETHEREUM_PROPAMM_VARIANTS
            .iter()
            .copied()
            .filter(|variant| next_due.get(variant).is_some_and(|due_at| *due_at <= now))
            .collect();

        for variant in due {
            let interval = config.interval_for(variant);
            let block = match provider.get_block_number().await {
                Ok(block) => block,
                Err(e) => {
                    warn!(
                        target: "state_space::propamm_reconcile",
                        ?variant,
                        error = %e,
                        "PropAMM reconcile: get_block_number failed"
                    );
                    let (delay, next) =
                        next_retry_delay(retry_delay.get(&variant).copied(), interval);
                    retry_delay.insert(variant, next);
                    next_due.insert(variant, Instant::now() + delay);
                    continue;
                }
            };

            let mut report = reconcile_variant(variant, block, &state, &provider).await;
            report.affected.sort();
            report.affected.dedup();
            report.failed.sort();
            report.failed.dedup();
            if !report.affected.is_empty() {
                hooks.notify(&report.affected).await;
                debug!(
                    target: "state_space::propamm_reconcile",
                    ?variant,
                    block,
                    affected = report.affected.len(),
                    "PropAMM reconcile applied"
                );
            }
            if report.failed.is_empty() {
                retry_delay.remove(&variant);
                next_due.insert(variant, Instant::now() + interval);
            } else {
                let (delay, next) = next_retry_delay(retry_delay.get(&variant).copied(), interval);
                warn!(
                    target: "state_space::propamm_reconcile",
                    ?variant,
                    block,
                    failed = report.failed.len(),
                    retry_in_s = delay.as_secs(),
                    "PropAMM partial reconcile failed; retrying failed family with backoff"
                );
                next_due.insert(variant, Instant::now() + delay);
                retry_delay.insert(variant, next);
            }
        }

        let now = Instant::now();
        let next = next_due
            .values()
            .min()
            .copied()
            .unwrap_or(now + config.tick_interval);
        let sleep_for = next
            .saturating_duration_since(now)
            .min(config.tick_interval)
            .max(Duration::from_millis(50));
        tokio::time::sleep(sleep_for).await;
    }
}

async fn reconcile_variant<N, P>(
    variant: Variant,
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    match variant {
        Variant::FermiPropPool => {
            let mut report = reconcile_via_batch::<N, P>(variant, block, state, provider).await;
            let lane = reconcile_fermi_lanes::<N, P>(block, state, provider).await;
            report.affected.extend(lane.0);
            report.failed.extend(lane.1);
            report
        }
        Variant::StelaxisPropPool => reconcile_stelaxis::<N, P>(block, state, provider).await,
        Variant::GoliathPropPool => reconcile_goliath::<N, P>(block, state, provider).await,
        Variant::TempestPropPool
        | Variant::KipseliPropPool
        | Variant::TaurusFiPropPool
        | Variant::JoltPropPool
        | Variant::BopAmmPropPool => {
            reconcile_via_batch::<N, P>(variant, block, state, provider).await
        }
        _ => ReconcileReport::default(),
    }
}

async fn collect_variant_clones(state: &Arc<RwLock<StateSpace>>, variant: Variant) -> Vec<AMM> {
    let guard = state.read().await;
    guard
        .state
        .values()
        .filter_map(|amm| (amm.variant() == variant).then(|| amm.as_ref().clone()))
        .collect()
}

async fn reconcile_via_batch<N, P>(
    variant: Variant,
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let pools = collect_variant_clones(state, variant).await;
    if pools.is_empty() {
        return ReconcileReport::default();
    }
    let input_addresses: Vec<Address> = pools.iter().map(|pool| pool.address()).collect();
    let mut refreshed = Vec::new();
    let mut failed = Vec::new();
    match variant
        .init_batch::<N, P>(pools.clone(), BlockId::from(block), provider.clone())
        .await
    {
        Ok(pools) => refreshed = pools,
        Err(batch_error) => {
            warn!(
                target: "state_space::propamm_reconcile",
                ?variant,
                error = %batch_error,
                "PropAMM batch refresh failed; retrying pools independently"
            );
            for pool in pools {
                let address = pool.address();
                match variant
                    .init_batch::<N, P>(vec![pool], BlockId::from(block), provider.clone())
                    .await
                {
                    Ok(mut one) if !one.is_empty() => refreshed.append(&mut one),
                    Ok(_) => failed.push(address),
                    Err(e) => {
                        warn!(
                            target: "state_space::propamm_reconcile",
                            ?variant,
                            pool = %address,
                            error = %e,
                            "PropAMM per-pool refresh failed"
                        );
                        failed.push(address);
                    }
                }
            }
        }
    }
    let returned: HashSet<Address> = refreshed.iter().map(|amm| amm.address()).collect();
    failed.extend(
        input_addresses
            .into_iter()
            .filter(|address| !returned.contains(address)),
    );

    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for fresh in refreshed {
        let address = fresh.address();
        let Some(existing) = guard.get_mut_cow(&address) else {
            continue;
        };
        if merge_batch_refreshed(existing, &fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

fn merge_batch_refreshed(existing: &mut AMM, refreshed: &AMM, block: u64) -> bool {
    match (existing, refreshed) {
        (AMM::FermiPropPool(pool), AMM::FermiPropPool(fresh)) => {
            pool.merge_reconcile_snapshot(fresh, block)
        }
        (AMM::TempestPropPool(pool), AMM::TempestPropPool(fresh)) => {
            // A chain snapshot older than a local event must not roll back
            // vault/paused/openTaker state.
            if pool.last_synced_block() > block {
                false
            } else {
                pool.apply_chain_refresh(fresh)
            }
        }
        (AMM::KipseliPropPool(pool), AMM::KipseliPropPool(fresh)) => {
            pool.merge_reconcile_snapshot(fresh, block)
        }
        (AMM::TaurusFiPropPool(pool), AMM::TaurusFiPropPool(fresh)) => {
            pool.merge_reconcile_snapshot(fresh, block)
        }
        (AMM::JoltPropPool(pool), AMM::JoltPropPool(fresh)) => {
            pool.merge_reconcile_snapshot(fresh, block)
        }
        (AMM::BopAmmPropPool(pool), AMM::BopAmmPropPool(fresh)) => {
            pool.merge_reconcile_snapshot(fresh, block)
        }
        _ => false,
    }
}

async fn reconcile_fermi_lanes<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> (Vec<Address>, Vec<Address>)
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let pools: Vec<(Address, Address, Address, Address)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::FermiPropPool(pool) => {
                    Some((*addr, pool.oracle_address, pool.token_a, pool.token_b))
                }
                _ => None,
            })
            .collect()
    };
    if pools.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let block_id = BlockId::from(block);
    let mut lanes = HashMap::new();
    let mut failed = Vec::new();
    for (addr, oracle, token_a, token_b) in pools {
        let price_slot = fermi_oracle_price_slot(token_a, token_b);
        let meta_slot = fermi_oracle_meta_slot(token_a, token_b);
        let price_word = match provider
            .get_storage_at(oracle, U256::from_be_bytes(price_slot.0))
            .block_id(block_id)
            .await
        {
            Ok(word) => word,
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %addr,
                    error = %e,
                    "Fermi reconcile: oracle lane price read failed"
                );
                failed.push(addr);
                continue;
            }
        };
        let meta_word = provider
            .get_storage_at(oracle, U256::from_be_bytes(meta_slot.0))
            .block_id(block_id)
            .await
            .ok();
        if let Some(lane) = FermiLane::from_v2_slots(price_word, meta_word, 1) {
            lanes.insert(addr, lane);
        }
    }

    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (addr, lane) in lanes {
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::FermiPropPool(pool) = amm else {
            continue;
        };
        if lane.update_block > pool.lane.update_block && pool.apply_titan_lane(lane, None) {
            affected.push(addr);
        }
    }
    (affected, failed)
}

fn stelaxis_slot_from_timestamp(ts: u64) -> Option<u64> {
    if ts < STELAXIS_BEACON_GENESIS_TS {
        return None;
    }
    let delta = ts - STELAXIS_BEACON_GENESIS_TS;
    (delta % STELAXIS_SECS_PER_SLOT == 0).then_some(delta / STELAXIS_SECS_PER_SLOT)
}

async fn reconcile_stelaxis<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let pools: Vec<(Address, Address, Address, Address, u16, Address, Address)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::StelaxisPropPool(pool) => Some((
                    *addr,
                    pool.venue,
                    pool.oracle,
                    pool.registry,
                    pool.lane_index,
                    pool.token0,
                    pool.token1,
                )),
                _ => None,
            })
            .collect()
    };
    if pools.is_empty() {
        return ReconcileReport::default();
    }
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();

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
                warn!(target: "state_space::propamm_reconcile", pool = %addr, error = %e, "Stelaxis reconcile: lane slot0 read failed");
                failed.push(addr);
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
                warn!(target: "state_space::propamm_reconcile", pool = %addr, error = %e, "Stelaxis reconcile: lane slot1 read failed");
                failed.push(addr);
                continue;
            }
        };
        let Some(lane) = decode_stelaxis_lane(word0, word1) else {
            failed.push(addr);
            continue;
        };
        let venue = IStelaxisVenue::new(venue_addr, provider.clone());
        let paused = match venue.paused().block(block_id).call().await {
            Ok(v) => v,
            Err(e) => {
                warn!(target: "state_space::propamm_reconcile", pool = %addr, error = %e, "Stelaxis reconcile: paused() failed");
                failed.push(addr);
                continue;
            }
        };
        let mut caps = [U256::ZERO; 2];
        let mut cap_ok = true;
        for (i, token) in [token0, token1].into_iter().enumerate() {
            match venue.outflow(token).block(block_id).call().await {
                Ok(out) => caps[i] = out.cap,
                Err(e) => {
                    warn!(target: "state_space::propamm_reconcile", pool = %addr, error = %e, "Stelaxis reconcile: outflow() failed");
                    failed.push(addr);
                    cap_ok = false;
                    break;
                }
            }
        }
        if cap_ok {
            upcoming.push((addr, lane, paused, caps));
        }
    }

    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (addr, lane, paused, caps) in upcoming {
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::StelaxisPropPool(pool) = amm else {
            continue;
        };
        // Older chain metadata must not overwrite a newer snapshot/full rebuild;
        // an event newer than the pinned block also wins over this snapshot.
        if block < pool.metadata_snapshot_block || pool.last_synced_block > block {
            continue;
        }
        let slot = stelaxis_slot_from_timestamp(lane.update_timestamp);
        let local_block = pool.block_tag & 0xffff_ffff;
        let chain_block = lane.block_tag & 0xffff_ffff;
        let same_lane = pool.anchor == lane.anchor
            && pool.block_tag == lane.block_tag
            && pool.update_timestamp == lane.update_timestamp
            && pool.sell_levels == lane.sell_levels
            && pool.buy_levels == lane.buy_levels;
        let mut changed = false;
        if chain_block > local_block
            || (chain_block == local_block && (!same_lane || pool.quote_slot != slot))
        {
            pool.anchor = lane.anchor;
            pool.block_tag = lane.block_tag;
            pool.update_timestamp = lane.update_timestamp;
            pool.sell_levels = lane.sell_levels;
            pool.buy_levels = lane.buy_levels;
            pool.quote_slot = slot;
            changed = true;
        }
        if pool.paused != paused {
            pool.paused = paused;
            changed = true;
        }
        if pool.outflow_cap_token0 != caps[0] || pool.outflow_cap_token1 != caps[1] {
            pool.outflow_cap_token0 = caps[0];
            pool.outflow_cap_token1 = caps[1];
            changed = true;
        }
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(block);
        // Make the chain snapshot a block-level watermark too, so a later
        // maintenance rebuild targeting an older block defers instead of
        // clobbering this newer field-level refresh.
        pool.last_synced_block = pool.last_synced_block.max(block);
        if changed {
            affected.push(addr);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_goliath<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let pools: Vec<(Address, crate::amms::goliath_prop::GoliathPropPool)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::GoliathPropPool(pool) => Some((*addr, pool.clone())),
                _ => None,
            })
            .collect()
    };
    let block_id = BlockId::from(block);
    let mut affected = Vec::new();
    let mut failed = Vec::new();
    for (addr, probe) in pools {
        let snapshot = match crate::amms::goliath_prop::batch::fetch_snapshot_at::<N, P>(
            &probe, block_id, provider,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %addr,
                    error = %e,
                    "Goliath reconcile: snapshot fetch failed"
                );
                failed.push(addr);
                continue;
            }
        };
        let mut guard = state.write().await;
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::GoliathPropPool(pool) = amm else {
            continue;
        };
        let result = if let Some(snapshot) = snapshot {
            pool.apply_snapshot(&snapshot)
        } else {
            pool.apply_unlisted_snapshot(block);
            Ok(())
        };
        match result {
            Ok(()) => affected.push(addr),
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %addr,
                    error = %e,
                    "Goliath reconcile: snapshot merge failed"
                );
                failed.push(addr);
            }
        }
    }
    ReconcileReport { affected, failed }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amms::bopamm_prop::{BopAmmPropPool, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS};
    use crate::amms::fermi_prop::{FermiLane, FermiPairParams, FermiPropPool};
    use crate::amms::jolt_prop::JoltPropPool;
    use crate::amms::kipseli_prop::{KipseliPropPool, KIPSELI_VENUE_ADDRESS};
    use crate::amms::taurusfi_prop::TaurusFiPropPool;
    use crate::amms::tempest_prop::TempestPropPool;
    use alloy::primitives::address;

    #[test]
    fn default_schedule_is_per_variant_and_overrideable() {
        let config = PropAmmReconcileConfig::default();
        assert_eq!(
            config.interval_for(Variant::FermiPropPool),
            Duration::from_secs(300)
        );
        assert_eq!(
            config.interval_for(Variant::StelaxisPropPool),
            Duration::from_secs(300)
        );
        assert_eq!(
            config.interval_for(Variant::KipseliPropPool),
            Duration::from_secs(300)
        );
        assert_eq!(
            config.interval_for(Variant::TempestPropPool),
            Duration::from_secs(300)
        );
        let config = config.with_interval(Variant::JoltPropPool, Duration::from_secs(120));
        assert_eq!(
            config.interval_for(Variant::JoltPropPool),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn failed_family_retries_with_bounded_exponential_backoff() {
        let interval = Duration::from_secs(300);
        let (delay, next) = next_retry_delay(None, interval);
        assert_eq!(
            (delay, next),
            (Duration::from_secs(15), Duration::from_secs(30))
        );
        let (delay, next) = next_retry_delay(Some(next), interval);
        assert_eq!(
            (delay, next),
            (Duration::from_secs(30), Duration::from_secs(60))
        );
        let (delay, next) = next_retry_delay(Some(next), interval);
        assert_eq!(
            (delay, next),
            (Duration::from_secs(60), Duration::from_secs(120))
        );
        // The cap is the variant's own interval, and a short interval cannot
        // turn into a hot retry loop.
        assert_eq!(
            next_retry_delay(None, Duration::from_secs(10)),
            (Duration::from_secs(10), Duration::from_secs(10))
        );
        assert_eq!(
            next_retry_delay(Some(Duration::from_secs(300)), interval),
            (Duration::from_secs(300), Duration::from_secs(300))
        );
    }

    #[test]
    fn fermi_merge_preserves_titan_lane_and_older_event_state() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let vault = address!("00000000000000000000000000000000000000c3");
        let mut live = FermiPropPool::default();
        live.token_a = token_a;
        live.token_b = token_b;
        live.vault_address = vault;
        live.lane = FermiLane {
            update_block: 101,
            fair_price_e8: 123,
            flag: 1,
            a: 1,
            b: 2,
        };
        live.pair_sequence = U256::from(7u64);
        live.pair_params = FermiPairParams::default();
        live.pair_params.a = 1;
        live.last_synced_block = 100;
        live.vault_balances.insert(token_a, U256::from(1_000u64));
        live.vault_balances.insert(token_b, U256::from(2_000u64));

        let mut fresh = live.clone();
        fresh.lane.update_block = 999;
        fresh.pair_sequence = U256::from(99u64);
        fresh.pair_params.a = 42;
        fresh.max_output = U256::from(77u64);
        fresh.active = true;
        fresh.vault_balances.insert(token_a, U256::from(11u64));
        fresh.vault_balances.insert(token_b, U256::from(22u64));

        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.lane.update_block, 101, "Titan lane must be preserved");
        assert_eq!(live.pair_sequence, U256::from(7u64));
        assert_eq!(live.pair_params.a, 42);
        assert_eq!(live.max_output, U256::from(77u64));
        assert_eq!(live.vault_snapshot_block, 100);
        assert_eq!(
            live.vault_balances.get(&token_a).copied(),
            Some(U256::from(11u64))
        );
        assert!(live.active);

        // A later local event must win over an older anchored snapshot.
        live.last_synced_block = 101;
        live.vault_balances.insert(token_a, U256::from(5u64));
        let mut older = fresh.clone();
        older.vault_balances.insert(token_a, U256::from(999u64));
        older.max_output = U256::from(88u64);
        assert!(live.merge_reconcile_snapshot(&older, 100));
        assert_eq!(
            live.vault_balances.get(&token_a).copied(),
            Some(U256::from(5u64))
        );
        assert_eq!(live.max_output, U256::from(88u64));

        // A metadata snapshot older than the accepted watermark is ignored,
        // even for fields that have no event watermark of their own.
        let mut ancient = fresh.clone();
        ancient.pair_params.a = 999;
        ancient.max_output = U256::from(999u64);
        assert!(!live.merge_reconcile_snapshot(&ancient, 99));
        assert_eq!(live.pair_params.a, 42);
        assert_eq!(live.max_output, U256::from(88u64));
    }

    #[test]
    fn jolt_reconcile_can_reactivate_an_unlisted_pair_and_rebase_balances() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = JoltPropPool::new(
            address!("00000000000000000000000000000000000000f1"),
            token_a,
            token_b,
        );
        live.pair_listed = false;
        let mut fresh = live.clone();
        fresh.pair_listed = true;
        fresh.max_balance0 = U256::from(123u64);
        fresh.max_balance1 = U256::from(456u64);
        fresh
            .balance_ledger
            .anchor(100, U256::from(1_000u64), U256::from(2_000u64));

        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert!(live.pair_listed);
        assert_eq!(live.max_balance0, U256::from(123u64));
        assert_eq!(live.bal0(), U256::from(1_000u64));
        assert_eq!(live.bal1(), U256::from(2_000u64));

        let mut ancient = fresh.clone();
        ancient.max_balance0 = U256::from(999u64);
        assert!(!live.merge_reconcile_snapshot(&ancient, 99));
        assert_eq!(live.max_balance0, U256::from(123u64));
    }

    #[test]
    fn jolt_reconcile_does_not_double_count_transfers_after_snapshot_block() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = JoltPropPool::new(
            address!("00000000000000000000000000000000000000f1"),
            token_a,
            token_b,
        );
        live.balance_ledger
            .anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        assert!(live.balance_ledger.record(101, 10, 0));
        live.last_synced_block = 101;

        // The refresh is anchored at block 100. init_batch's fresh clone also
        // retained the block-101 redo delta; the live pool must not apply that
        // same delta twice when merging the snapshot.
        let mut fresh = live.clone();
        let _ = fresh
            .balance_ledger
            .rebase(100, U256::from(1_000u64), U256::from(2_000u64));
        assert_eq!(fresh.bal0(), U256::from(1_010u64));
        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.bal0(), U256::from(1_010u64));
        assert_eq!(live.bal1(), U256::from(2_000u64));
    }

    #[test]
    fn kipseli_chunk_identity_change_invalidates_lane_and_used() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, token_a, token_b);
        live.lane_slot = Some(10);
        live.lane_block = Some(100);
        live.price_q25 = U256::from(123u64);
        live.pair_sequence = U256::from(9u64);
        live.used_block = Some(100);
        live.block_used0 = U256::from(7u64);

        let mut fresh = live.clone();
        fresh.chunk_index = live.chunk_index.saturating_add(1);
        fresh.cap_balance = U256::from(999u64);
        fresh.vault_balance0 = U256::from(321u64);
        fresh.vault_snapshot_block = 100;

        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert!(live.lane_slot.is_none());
        assert!(live.lane_block.is_none());
        assert_eq!(live.price_q25, U256::ZERO);
        assert_eq!(live.pair_sequence, U256::ZERO);
        assert_eq!(live.used_block, None);
        assert_eq!(live.block_used0, U256::ZERO);
        assert_eq!(live.cap_balance, U256::from(999u64));
        assert_eq!(live.vault_balance0, U256::from(321u64));
        assert_eq!(live.vault_snapshot_block, 100);

        let mut ancient = fresh.clone();
        ancient.cap_balance = U256::from(777u64);
        assert!(!live.merge_reconcile_snapshot(&ancient, 99));
        assert_eq!(live.cap_balance, U256::from(999u64));
    }

    #[test]
    fn kipseli_event_primary_adjuster_fields_are_not_rolled_back() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, token_a, token_b);
        live.slippage_a = U256::from(5u64);
        live.curve_supported = false;
        live.bad_penalty_in_1m = U256::from(11u64);
        live.cap_balance = U256::from(100u64);
        live.last_synced_block = 101;

        let mut fresh = live.clone();
        fresh.slippage_a = U256::from(99u64);
        fresh.curve_supported = true;
        fresh.bad_penalty_in_1m = U256::from(22u64);
        fresh.cap_balance = U256::from(200u64);

        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.slippage_a, U256::from(5u64));
        assert!(!live.curve_supported);
        assert_eq!(live.bad_penalty_in_1m, U256::from(11u64));
        assert_eq!(live.cap_balance, U256::from(200u64));
        assert_eq!(live.metadata_snapshot_block, 100);
    }

    #[test]
    fn taurusfi_metadata_merge_keeps_live_quote_and_consumed_overlay() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = TaurusFiPropPool::new(
            address!("00000000000000000000000000000000000000f1"),
            token_a,
            token_b,
        );
        live.quote_slot = Some(7);
        live.quote_block = Some(100);
        live.pair_sequence = U256::from(5u64);
        live.consumed = [U256::from(11u64), U256::ZERO];
        live.consumed_block = 100;
        live.vault_balance_base = U256::from(1_000u64);
        live.vault_balance_quote = U256::from(2_000u64);

        let mut fresh = live.clone();
        fresh.sell_weights = [9u64; 5];
        fresh.default_step = 77;
        fresh.quote_slot = None;
        fresh.quote_block = None;
        fresh.consumed = [U256::ZERO; 2];
        fresh.consumed_block = 0;
        fresh.vault_balance_base = U256::from(111u64);
        fresh.vault_balance_quote = U256::from(222u64);
        fresh.vault_snapshot_block = 100;

        assert!(live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.quote_slot, Some(7));
        assert_eq!(live.quote_block, Some(100));
        assert_eq!(live.pair_sequence, U256::from(5u64));
        assert_eq!(live.consumed, [U256::from(11u64), U256::ZERO]);
        assert_eq!(live.consumed_block, 100);
        assert_eq!(live.sell_weights, [9u64; 5]);
        assert_eq!(live.default_step, 77);
        assert_eq!(live.vault_balance_base, U256::from(111u64));
        assert_eq!(live.vault_balance_quote, U256::from(222u64));
        assert_eq!(live.vault_snapshot_block, 100);

        let mut ancient = fresh.clone();
        ancient.sell_weights = [1u64; 5];
        assert!(!live.merge_reconcile_snapshot(&ancient, 99));
        assert_eq!(live.sell_weights, [9u64; 5]);
    }

    #[test]
    fn tempest_refresh_preserves_live_lane_and_copies_snapshot_watermark() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = TempestPropPool::new(
            address!("00000000000000000000000000000000000000f1"),
            token_a,
            token_b,
        );
        live.lane_slot = Some(1);
        live.lane_block = Some(100);
        live.mid_scaled = U256::from(500u64);
        let mut fresh = live.clone();
        fresh.mid_scaled = U256::from(999u64);
        fresh.vault_balance0 = U256::from(11u64);
        fresh.vault_balance1 = U256::from(22u64);
        fresh.vault_snapshot_block = 100;

        assert!(live.apply_chain_refresh(&fresh));
        assert_eq!(live.mid_scaled, U256::from(500u64));
        assert_eq!(live.vault_balance0, U256::from(11u64));
        assert_eq!(live.vault_balance1, U256::from(22u64));
        assert_eq!(live.vault_snapshot_block, 100);
        assert_eq!(live.last_synced_block, 100);

        let mut ancient = live.clone();
        ancient.vault_snapshot_block = 99;
        ancient.paused = !live.paused;
        assert!(!live.apply_chain_refresh(&ancient));
        assert_eq!(live.vault_balance0, U256::from(11u64));
    }

    #[test]
    fn bopamm_paused_event_wins_over_older_chain_snapshot() {
        let base = address!("00000000000000000000000000000000000000a1");
        let mut live = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, base, BOPAMM_USDC_ADDRESS);
        live.last_synced_block = 101;
        assert!(!live.paused);
        let mut fresh = live.clone();
        fresh.paused = true;

        let _ = live.merge_reconcile_snapshot(&fresh, 100);
        assert!(!live.paused);
        assert_eq!(live.metadata_snapshot_block, 100);
    }

    #[test]
    fn bopamm_asset_config_change_drops_stale_titan_book() {
        let base = address!("00000000000000000000000000000000000000a1");
        let mut live = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, base, BOPAMM_USDC_ADDRESS);
        live.lane_slot = Some(1);
        live.lane_block = Some(100);
        live.pair_sequence = U256::from(3u64);
        live.tick_size = live.tick_size.max(1);

        let no_config_change = live.clone();
        assert!(!live.merge_reconcile_snapshot(&no_config_change, 100));
        assert_eq!(live.lane_block, Some(100));

        let mut changed = live.clone();
        changed.tick_size = live.tick_size.saturating_add(1);
        assert!(live.merge_reconcile_snapshot(&changed, 100));
        assert!(live.lane_slot.is_none());
        assert!(live.lane_block.is_none());
        assert_eq!(live.pair_sequence, U256::ZERO);

        let mut ancient = changed.clone();
        ancient.tick_size = live.tick_size.saturating_add(99);
        assert!(!live.merge_reconcile_snapshot(&ancient, 99));
    }
}
