//! Periodic reconciliation for Ethereum Titan-v2 PropAMM pools.
//!
//! The Titan stream owns next-block quote state and events own their live
//! fields. This task reconciles only **eventless changing chain state**
//! (caps/params/asset config/listed-token mapping) plus the cumulative vault
//! balance calibration (`snapshot(S) + Σ events(block > S)` via a ledger).
//! It never writes Titan fields, event-owned fields, static deployment
//! identity/decimals, or the per-block used/consumed overlay. Field-level
//! merges are a hard requirement; whole-pool replacement is forbidden.
//!
//! The scheduler is one loop with **per-protocol policies**. It must not use
//! `last_synced_block` as its due timestamp: that watermark is advanced by
//! events, so busy pools would starve while quiet pools are refreshed. Due
//! times are wall-clock based and every pool of a variant is refreshed when its
//! variant is due; there is no fixed 80-pool global batch.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use tokio::sync::RwLock;
use tracing::{debug, warn};

use crate::core::amm::AutomatedMarketMaker;
use crate::dispatch::{amm::Variant, amm::AMM};
use crate::propamms::stelaxis_prop::types::IStelaxisVenue;

use super::hooks::HookRegistry;
use super::StateSpace;

/// Ethereum PropAMM variants managed by this task.
///
/// Metric is intentionally excluded: it has its own 30s provider/oracle
/// reconcile task (`start_metric_prop_sync_task`) with a separate field set.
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

/// Pin the chain read to a block whose logs have been processed. A raw
/// `eth_blockNumber` may be ahead of `StateSpace::realtime_head`; stale event
/// state must not be stamped by a newer chain snapshot.
fn reconcile_snapshot_block(chain_head: u64, processed_head: u64) -> u64 {
    if processed_head == 0 {
        chain_head
    } else {
        chain_head.min(processed_head)
    }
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
    let mut retry_failed: HashMap<Variant, HashSet<Address>> = HashMap::new();

    loop {
        let now = Instant::now();
        let due: Vec<Variant> = ETHEREUM_PROPAMM_VARIANTS
            .iter()
            .copied()
            .filter(|variant| next_due.get(variant).is_some_and(|due_at| *due_at <= now))
            .collect();

        for variant in due {
            let interval = config.interval_for(variant);
            let chain_head = match provider.get_block_number().await {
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
            let processed_head = {
                let guard = state.read().await;
                guard.realtime_head.load(Ordering::Relaxed)
            };
            let block = reconcile_snapshot_block(chain_head, processed_head);

            let retry_filter = retry_failed.get(&variant).cloned();
            let mut report =
                reconcile_variant(variant, block, &state, &provider, retry_filter.as_ref()).await;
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
                retry_failed.remove(&variant);
                next_due.insert(variant, Instant::now() + interval);
            } else {
                let (delay, next) = next_retry_delay(retry_delay.get(&variant).copied(), interval);
                warn!(
                    target: "state_space::propamm_reconcile",
                    ?variant,
                    block,
                    failed = report.failed.len(),
                    retry_in_s = delay.as_secs(),
                    "PropAMM partial reconcile failed; retrying failed pools with backoff"
                );
                retry_failed.insert(variant, report.failed.iter().copied().collect());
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
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    match variant {
        Variant::FermiPropPool => reconcile_fermi::<N, P>(block, state, provider, only).await,
        Variant::StelaxisPropPool => reconcile_stelaxis::<N, P>(block, state, provider, only).await,
        Variant::GoliathPropPool => reconcile_goliath::<N, P>(block, state, provider, only).await,
        Variant::TempestPropPool => {
            reconcile_tempest_vault::<N, P>(block, state, provider, only).await
        }
        Variant::KipseliPropPool => reconcile_kipseli::<N, P>(block, state, provider, only).await,
        Variant::TaurusFiPropPool => reconcile_taurusfi::<N, P>(block, state, provider, only).await,
        Variant::JoltPropPool => reconcile_jolt::<N, P>(block, state, provider, only).await,
        Variant::BopAmmPropPool => reconcile_bopamm::<N, P>(block, state, provider, only).await,
        _ => ReconcileReport::default(),
    }
}

async fn collect_variant_clones(
    state: &Arc<RwLock<StateSpace>>,
    variant: Variant,
    only: Option<&HashSet<Address>>,
) -> Vec<AMM> {
    let guard = state.read().await;
    guard
        .state
        .iter()
        .filter_map(|(address, amm)| {
            (amm.variant() == variant && only.is_none_or(|addresses| addresses.contains(address)))
                .then(|| amm.as_ref().clone())
        })
        .collect()
}

async fn reconcile_fermi<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();
    for amm in collect_variant_clones(state, Variant::FermiPropPool, only).await {
        let address = amm.address();
        let AMM::FermiPropPool(live) = amm else {
            continue;
        };
        match crate::propamms::fermi_prop::fetch_reconcile_snapshot::<N, P>(&live, block_id, provider)
            .await
        {
            Ok(snap) => {
                let mut fresh = live.clone();
                fresh.pair_params = snap.pair_params;
                fresh.max_output = snap.max_output;
                fresh.max_output_b = snap.max_output_b;
                fresh
                    .vault_balances
                    .insert(fresh.token_a, snap.vault_balance_a);
                fresh
                    .vault_balances
                    .insert(fresh.token_b, snap.vault_balance_b);
                upcoming.push((address, fresh));
            }
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %address,
                    error = %e,
                    "Fermi reconcile: narrow snapshot fetch failed"
                );
                failed.push(address);
            }
        }
    }
    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (address, fresh) in upcoming {
        let Some(amm) = guard.get_mut_cow(&address) else {
            continue;
        };
        let AMM::FermiPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_snapshot(&fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_kipseli<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();
    for amm in collect_variant_clones(state, Variant::KipseliPropPool, only).await {
        let address = amm.address();
        let AMM::KipseliPropPool(live) = amm else {
            continue;
        };
        match crate::propamms::kipseli_prop::batch::fetch_reconcile_snapshot::<N, P>(
            &live, block_id, provider,
        )
        .await
        {
            Ok(snap) => {
                let mut fresh = live.clone();
                fresh.chunk_index = snap.chunk_index;
                fresh.tier_buy_amounts = snap.tier_buy_amounts;
                fresh.tier_buy_params = snap.tier_buy_params;
                fresh.tier_sell_amounts = snap.tier_sell_amounts;
                fresh.tier_sell_params = snap.tier_sell_params;
                fresh.target_balance = snap.target_balance;
                fresh.cap_balance = snap.cap_balance;
                fresh.min_slippage_in_bps = snap.min_slippage_in_bps;
                fresh.vault_balance0 = snap.vault_balance0;
                fresh.vault_balance1 = snap.vault_balance1;
                upcoming.push((address, fresh));
            }
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %address,
                    error = %e,
                    "Kipseli reconcile: narrow snapshot fetch failed"
                );
                failed.push(address);
            }
        }
    }
    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (address, fresh) in upcoming {
        let Some(amm) = guard.get_mut_cow(&address) else {
            continue;
        };
        let AMM::KipseliPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_snapshot(&fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_taurusfi<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();
    for amm in collect_variant_clones(state, Variant::TaurusFiPropPool, only).await {
        let address = amm.address();
        let AMM::TaurusFiPropPool(live) = amm else {
            continue;
        };
        match crate::propamms::taurusfi_prop::batch::fetch_reconcile_snapshot::<N, P>(
            &live, block_id, provider,
        )
        .await
        {
            Ok(snap) => {
                let mut fresh = live.clone();
                fresh.token_base = snap.token_base;
                fresh.token_quote = snap.token_quote;
                fresh.price_scale = snap.price_scale;
                fresh.sell_weights = snap.sell_weights;
                fresh.buy_weights = snap.buy_weights;
                fresh.sell_weight_sum = snap.sell_weight_sum;
                fresh.buy_weight_sum = snap.buy_weight_sum;
                fresh.params = snap.params;
                fresh.default_step = snap.default_step;
                fresh.vault_balance_base = snap.vault_balance_base;
                fresh.vault_balance_quote = snap.vault_balance_quote;
                upcoming.push((address, fresh));
            }
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %address,
                    error = %e,
                    "TaurusFi reconcile: narrow snapshot fetch failed"
                );
                failed.push(address);
            }
        }
    }
    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (address, fresh) in upcoming {
        let Some(amm) = guard.get_mut_cow(&address) else {
            continue;
        };
        let AMM::TaurusFiPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_snapshot(&fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_jolt<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();
    for amm in collect_variant_clones(state, Variant::JoltPropPool, only).await {
        let address = amm.address();
        let AMM::JoltPropPool(live) = amm else {
            continue;
        };
        match crate::propamms::jolt_prop::batch::fetch_snapshot_at::<N, P>(&live, block_id, provider)
            .await
        {
            Ok(Some(snap)) => {
                let mut fresh = live.clone();
                fresh.pair_listed = true;
                fresh.max_balance0 = snap.max_balance0;
                fresh.max_balance1 = snap.max_balance1;
                fresh.balance_ledger = crate::propamms::jolt_prop::JoltVaultLedger::new();
                fresh.balance_ledger.anchor(block, snap.bal0, snap.bal1);
                upcoming.push((address, fresh));
            }
            Ok(None) => {
                let mut fresh = live.clone();
                fresh.pair_listed = false;
                upcoming.push((address, fresh));
            }
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %address,
                    error = %e,
                    "Jolt reconcile: narrow snapshot fetch failed"
                );
                failed.push(address);
            }
        }
    }
    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (address, fresh) in upcoming {
        let Some(amm) = guard.get_mut_cow(&address) else {
            continue;
        };
        let AMM::JoltPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_snapshot(&fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_bopamm<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let block_id = BlockId::from(block);
    let mut upcoming = Vec::new();
    let mut failed = Vec::new();
    for amm in collect_variant_clones(state, Variant::BopAmmPropPool, only).await {
        let address = amm.address();
        let AMM::BopAmmPropPool(live) = amm else {
            continue;
        };
        match crate::propamms::bopamm_prop::batch::fetch_reconcile_snapshot::<N, P>(
            &live, block_id, provider,
        )
        .await
        {
            Ok(snap) => {
                let mut fresh = live.clone();
                fresh.tick_size = snap.tick_size;
                fresh.lot_size = snap.lot_size;
                fresh.asset_min_base = snap.asset_min_base;
                upcoming.push((address, fresh));
            }
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %address,
                    error = %e,
                    "BopAmm reconcile: narrow snapshot fetch failed"
                );
                failed.push(address);
            }
        }
    }
    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (address, fresh) in upcoming {
        let Some(amm) = guard.get_mut_cow(&address) else {
            continue;
        };
        let AMM::BopAmmPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_snapshot(&fresh, block) {
            affected.push(address);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_stelaxis<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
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
                AMM::StelaxisPropPool(pool)
                    if only.is_none_or(|addresses| addresses.contains(addr)) =>
                {
                    Some((*addr, pool.venue, pool.token0, pool.token1))
                }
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
    for (addr, venue_addr, token0, token1) in pools {
        let venue = IStelaxisVenue::new(venue_addr, provider.clone());
        let mut caps = [U256::ZERO; 2];
        let mut ok = true;
        for (i, token) in [token0, token1].into_iter().enumerate() {
            match venue.outflow(token).block(block_id).call().await {
                Ok(out) => caps[i] = out.cap,
                Err(e) => {
                    warn!(
                        target: "state_space::propamm_reconcile",
                        pool = %addr,
                        error = %e,
                        "Stelaxis reconcile: outflow() failed"
                    );
                    failed.push(addr);
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            upcoming.push((addr, caps));
        }
    }

    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (addr, caps) in upcoming {
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::StelaxisPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_caps(caps, block) {
            affected.push(addr);
        }
    }
    ReconcileReport { affected, failed }
}

/// Tempest's reconcile scope is only the cumulative vault balance. Fetching
/// just `balanceOf(vault)` avoids the full `init_batch` path (lane/decimals/
/// paused/open_taker and deployment metadata are not reconcile-owned).
async fn reconcile_tempest_vault<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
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
                AMM::TempestPropPool(pool)
                    if only.is_none_or(|addresses| addresses.contains(addr)) =>
                {
                    Some((*addr, pool.vault, pool.token0, pool.token1))
                }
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
    for (addr, vault, token0, token1) in pools {
        let bal0 = match crate::propamms::tempest_prop::batch::fetch_vault_balance::<N, P>(
            token0, vault, block_id, provider,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %addr,
                    error = %e,
                    "Tempest reconcile: vault balance0 read failed"
                );
                failed.push(addr);
                continue;
            }
        };
        let bal1 = match crate::propamms::tempest_prop::batch::fetch_vault_balance::<N, P>(
            token1, vault, block_id, provider,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                warn!(
                    target: "state_space::propamm_reconcile",
                    pool = %addr,
                    error = %e,
                    "Tempest reconcile: vault balance1 read failed"
                );
                failed.push(addr);
                continue;
            }
        };
        upcoming.push((addr, bal0, bal1));
    }

    let mut guard = state.write().await;
    let mut affected = Vec::new();
    for (addr, bal0, bal1) in upcoming {
        let Some(amm) = guard.get_mut_cow(&addr) else {
            continue;
        };
        let AMM::TempestPropPool(pool) = amm else {
            continue;
        };
        if pool.merge_reconcile_vault(bal0, bal1, block) {
            affected.push(addr);
        }
    }
    ReconcileReport { affected, failed }
}

async fn reconcile_goliath<N, P>(
    block: u64,
    state: &Arc<RwLock<StateSpace>>,
    provider: &P,
    only: Option<&HashSet<Address>>,
) -> ReconcileReport
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let pools: Vec<(Address, crate::propamms::goliath_prop::GoliathPropPool)> = {
        let guard = state.read().await;
        guard
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::GoliathPropPool(pool)
                    if only.is_none_or(|addresses| addresses.contains(addr)) =>
                {
                    Some((*addr, pool.clone()))
                }
                _ => None,
            })
            .collect()
    };
    let block_id = BlockId::from(block);
    let mut affected = Vec::new();
    let mut failed = Vec::new();
    for (addr, probe) in pools {
        let snapshot = match crate::propamms::goliath_prop::batch::fetch_reconcile_snapshot_at::<N, P>(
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
            pool.apply_reconcile_snapshot(&snapshot)
        } else {
            let before = goliath_hook_stamp(pool);
            pool.apply_unlisted_snapshot(block);
            Ok(goliath_hook_stamp(pool) != before)
        };
        match result {
            Ok(true) => affected.push(addr),
            Ok(false) => {}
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

#[derive(PartialEq, Eq)]
struct GoliathHookStamp {
    pair_listed: bool,
    vault_address: Address,
    price_engine_address: Address,
    cap: Option<U256>,
    price_min: U256,
    price_max: U256,
    bal_base: i128,
    bal_quote: i128,
}

fn goliath_hook_stamp(pool: &crate::propamms::goliath_prop::GoliathPropPool) -> GoliathHookStamp {
    let (bal_base, bal_quote) = pool.balance_ledger.current_signed();
    GoliathHookStamp {
        pair_listed: pool.pair_listed,
        vault_address: pool.vault_address,
        price_engine_address: pool.price_engine_address,
        cap: pool.cap,
        price_min: pool.price_min,
        price_max: pool.price_max,
        bal_base,
        bal_quote,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::bopamm_prop::{BopAmmPropPool, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS};
    use crate::propamms::fermi_prop::{FermiLane, FermiPairParams, FermiPropPool};
    use crate::propamms::jolt_prop::JoltPropPool;
    use crate::propamms::kipseli_prop::{KipseliPropPool, KIPSELI_VENUE_ADDRESS};
    use crate::propamms::stelaxis_prop::StelaxisPropPool;
    use crate::propamms::taurusfi_prop::TaurusFiPropPool;
    use crate::propamms::tempest_prop::TempestPropPool;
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

    #[tokio::test]
    async fn retry_filter_reconciles_only_failed_pools() {
        let failed = address!("00000000000000000000000000000000000000f1");
        let healthy = address!("00000000000000000000000000000000000000f2");
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut failed_pool = StelaxisPropPool::new(Address::ZERO, token_a, token_b);
        failed_pool.virtual_address = failed;
        let mut healthy_pool = StelaxisPropPool::new(Address::ZERO, token_a, token_b);
        healthy_pool.virtual_address = healthy;

        let mut state = StateSpace::default();
        state
            .state
            .insert(failed, Arc::new(AMM::StelaxisPropPool(failed_pool)));
        state
            .state
            .insert(healthy, Arc::new(AMM::StelaxisPropPool(healthy_pool)));
        let state = Arc::new(RwLock::new(state));

        let only = HashSet::from([failed]);
        let selected = collect_variant_clones(&state, Variant::StelaxisPropPool, Some(&only)).await;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].address(), failed);

        let all = collect_variant_clones(&state, Variant::StelaxisPropPool, None).await;
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn snapshot_block_is_pinned_to_processed_head() {
        assert_eq!(reconcile_snapshot_block(200, 150), 150);
        assert_eq!(reconcile_snapshot_block(100, 150), 100);
        assert_eq!(reconcile_snapshot_block(200, 0), 200);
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
        assert_eq!(
            live.vault_address, vault,
            "vault address is static metadata"
        );
        assert_eq!(live.vault_snapshot_block, 100);
        assert_eq!(
            live.vault_balances.get(&token_a).copied(),
            Some(U256::from(11u64))
        );
        assert!(!live.active, "active is event-owned");
        assert_eq!(live.last_synced_block, 100);
        let last_trade_before = live.last_trade_word;

        // A Transfer after the snapshot is kept by the vault ledger; the next
        // snapshot must not double-count it.
        assert!(live.vault_ledger.record(101, 5, 0));
        live.vault_balances.insert(token_a, U256::from(16u64));
        let mut newer = fresh.clone();
        newer.vault_balances.insert(token_a, U256::from(16u64));
        newer.max_output = U256::from(88u64);
        newer.last_trade_word = U256::from(123_456u64);
        assert!(live.merge_reconcile_snapshot(&newer, 101));
        assert_eq!(
            live.vault_balances.get(&token_a).copied(),
            Some(U256::from(16u64))
        );
        assert_eq!(live.vault_snapshot_block, 101);
        assert_eq!(live.max_output, U256::from(88u64));
        assert_eq!(live.last_trade_word, last_trade_before);
        assert_eq!(live.last_synced_block, 100);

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
        live.last_synced_block = 101;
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
        assert_eq!(live.last_synced_block, 101);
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
        assert!(!live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.bal0(), U256::from(1_010u64));
        assert_eq!(live.bal1(), U256::from(2_000u64));
    }

    #[test]
    fn jolt_reconcile_same_value_snapshot_is_not_affected() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = JoltPropPool::new(
            address!("00000000000000000000000000000000000000f1"),
            token_a,
            token_b,
        );
        live.balance_ledger
            .anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        live.max_balance0 = U256::from(7u64);
        live.pair_listed = true;
        let mut fresh = live.clone();
        fresh
            .balance_ledger
            .anchor(100, U256::from(1_000u64), U256::from(2_000u64));

        assert!(!live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.bal0(), U256::from(1_000u64));
        assert_eq!(live.bal1(), U256::from(2_000u64));
        assert_eq!(live.max_balance0, U256::from(7u64));
        assert!(live.pair_listed);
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
        live.venue = Address::with_last_byte(0x11);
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
        assert_eq!(live.venue, Address::with_last_byte(0x11));
        assert_eq!(live.metadata_snapshot_block, 100);
        assert_eq!(live.last_synced_block, 101);
    }

    #[test]
    fn reconcile_decouples_vault_from_metadata_watermark() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, token_a, token_b);
        live.metadata_snapshot_block = 200;
        live.vault_snapshot_block = 100;
        live.vault_ledger
            .anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        live.vault_balance0 = U256::from(1_000u64);
        live.vault_balance1 = U256::from(2_000u64);
        live.cap_balance = U256::from(5u64);

        let mut fresh = live.clone();
        fresh.cap_balance = U256::from(999u64);
        fresh.vault_balance0 = U256::from(1_500u64);
        fresh.vault_balance1 = U256::from(2_000u64);
        fresh.vault_snapshot_block = 150;

        assert!(live.merge_reconcile_snapshot(&fresh, 150));
        assert_eq!(live.cap_balance, U256::from(5u64));
        assert_eq!(live.metadata_snapshot_block, 200);
        assert_eq!(live.vault_balance0, U256::from(1_500u64));
        assert_eq!(live.vault_snapshot_block, 150);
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
        live.oracle = Address::with_last_byte(0x33);
        live.last_synced_block = 101;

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
        assert_eq!(live.oracle, Address::with_last_byte(0x33));
        assert_eq!(live.last_synced_block, 101);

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
        live.decimals0 = 6;
        live.vault = Address::with_last_byte(0x55);
        let mut fresh = live.clone();
        fresh.mid_scaled = U256::from(999u64);
        fresh.paused = true;
        fresh.decimals0 = 18;
        fresh.vault = Address::with_last_byte(0x66);
        fresh.vault_balance0 = U256::from(11u64);
        fresh.vault_balance1 = U256::from(22u64);
        fresh.vault_snapshot_block = 100;

        assert!(live.merge_reconcile_vault(fresh.vault_balance0, fresh.vault_balance1, 100));
        assert_eq!(live.mid_scaled, U256::from(500u64));
        assert_eq!(live.vault_balance0, U256::from(11u64));
        assert_eq!(live.vault_balance1, U256::from(22u64));
        assert_eq!(live.vault_snapshot_block, 100);
        assert_eq!(live.last_synced_block, 0);
        assert!(!live.paused, "paused is event-owned");
        assert_eq!(live.decimals0, 6, "decimals is static metadata");
        assert_eq!(live.vault, Address::with_last_byte(0x55));

        let mut ancient = live.clone();
        ancient.vault_snapshot_block = 99;
        ancient.paused = !live.paused;
        assert!(!live.merge_reconcile_vault(ancient.vault_balance0, ancient.vault_balance1, 99));
        assert_eq!(live.vault_balance0, U256::from(11u64));
    }

    #[test]
    fn bopamm_paused_event_wins_over_older_chain_snapshot() {
        let base = address!("00000000000000000000000000000000000000a1");
        let mut live = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, base, BOPAMM_USDC_ADDRESS);
        live.last_synced_block = 101;
        live.venue = Address::with_last_byte(0x77);
        assert!(!live.paused);
        let mut fresh = live.clone();
        fresh.paused = true;

        let _ = live.merge_reconcile_snapshot(&fresh, 100);
        assert!(!live.paused);
        assert_eq!(live.venue, Address::with_last_byte(0x77));
        assert_eq!(live.metadata_snapshot_block, 100);
        assert_eq!(live.last_synced_block, 101);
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

    #[test]
    fn stelaxis_reconcile_only_updates_outflow_caps() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let mut live = StelaxisPropPool::new(Address::ZERO, token_a, token_b);
        live.paused = true;
        live.last_synced_block = 101;
        live.anchor = 7;
        live.block_tag = 8;
        live.quote_slot = Some(9);

        assert!(live.merge_reconcile_caps([U256::from(1u64), U256::from(2u64)], 100));
        assert_eq!(live.outflow_cap_token0, U256::from(1u64));
        assert_eq!(live.outflow_cap_token1, U256::from(2u64));
        assert!(live.paused, "paused is event-owned");
        assert_eq!(live.last_synced_block, 101);
        assert_eq!(live.anchor, 7);
        assert_eq!(live.block_tag, 8);
        assert_eq!(live.quote_slot, Some(9));
        assert_eq!(live.metadata_snapshot_block, 100);

        assert!(!live.merge_reconcile_caps([U256::from(3u64), U256::from(4u64)], 99));
        assert_eq!(live.outflow_cap_token0, U256::from(1u64));
    }

    #[test]
    fn reconcile_refuses_changed_static_identity() {
        let token_a = address!("00000000000000000000000000000000000000a1");
        let token_b = address!("00000000000000000000000000000000000000b2");
        let vault = address!("00000000000000000000000000000000000000c3");
        let mut live = FermiPropPool::default();
        live.token_a = token_a;
        live.token_b = token_b;
        live.vault_address = vault;
        live.oracle_address = Address::with_last_byte(0x11);
        live.router_address = Address::with_last_byte(0x22);
        live.pair_params.a = 5;
        live.decimals_a = 6;
        live.vault_balances.insert(token_a, U256::from(100u64));

        let mut fresh = live.clone();
        fresh.vault_address = Address::with_last_byte(0x99);
        fresh.pair_params.a = 9;
        fresh.vault_balances.insert(token_a, U256::from(999u64));

        assert!(!live.merge_reconcile_snapshot(&fresh, 100));
        assert_eq!(live.pair_params.a, 5);
        assert_eq!(
            live.vault_balances.get(&token_a).copied(),
            Some(U256::from(100u64))
        );

        let mut changed_decimals = live.clone();
        changed_decimals.decimals_a = 18;
        changed_decimals.pair_params.a = 9;
        assert!(!live.merge_reconcile_snapshot(&changed_decimals, 100));
        assert_eq!(live.pair_params.a, 5);
    }
}
