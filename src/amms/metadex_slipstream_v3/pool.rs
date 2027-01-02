//! MetaDEX03 Slipstream V3 pool wrapper.
//!
//! New contract facts (`.metadex-slipstream-public/contracts/core`):
//! - `CLPool` is a Uniswap V3 fork. Swap math is unchanged; only dynamic fee/hook
//!   accounting and peg/gauge fields changed. Gauge/staked-liquidity fields do not
//!   affect swap output and are intentionally not synchronized.
//! - `pool.fee()` now resolves a pluggable swap hook. Current deployments use
//!   `DynamicSwapFeeHook`: `fee = min(baseFee + dynamicFee, feeCap)`; the first swap
//!   of a block locks a block fee; `initialFee`, caller discounts and MEV tax are
//!   transaction/order-context dependent.
//! - We use the **next-block first-swap** canonical quote. Event-driven updates
//!   still refresh the cached fee, and `simulate_swap` also computes it on demand
//!   from the latest chain-head timestamp (kept by `StateSpace`) and passes it to
//!   the shared V3 math via its explicit-fee entry points.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{address, Address, Bytes, Signed, I256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::{SolCall, SolEvent, SolValue},
    transports::BoxFuture,
};
use futures::{stream::FuturesUnordered, StreamExt};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, Duration};

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
    fot,
    Token,
};
use crate::dispatch::amm::AMM;
use crate::amms::{
    aerodrome_slipstream::pool::{
        AerodromeSlipstreamPool, DynamicFeeConfig, Observation, TickInfo,
    },
    uniswap_v3::{tick_to_word, GetUniswapV3PoolTickBitmapBatchRequest},
};
use uniswap_v3_math::tick_math::{MAX_TICK, MIN_TICK};

const MULTICALL3_ADDRESS: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

const BATCH_RETRY_ATTEMPTS: u8 = 3;
const BATCH_RETRY_BASE_DELAY_MS: u64 = 400;
const INTER_BATCH_SLEEP_MS: u64 = 700;
const DATA_BATCH_STEP: usize = 25;
const OBSERVATIONS_MULTICALL_STEP: usize = 384;
const SCALING_PRECISION: u64 = 1_000_000;
/// New `DynamicSwapFeeHook.ZERO_FEE_INDICATOR = type(uint24).max`.
const ZERO_FEE_INDICATOR: u32 = 0x00ff_ffff;
/// `SwapHookLib._SWAP_FEE_CEIL`.
const SWAP_FEE_CEIL: u32 = 100_000;

fn retry_delay(attempt: u8) -> Duration {
    let exp = attempt.saturating_sub(1).min(5);
    Duration::from_millis(BATCH_RETRY_BASE_DELAY_MS.saturating_mul(1u64 << exp))
}

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    GetMetadexSlipstreamV3PoolDataBatchRequest,
    "src/core/abi/GetMetadexSlipstreamV3PoolDataBatchRequest.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    GetMetadexSlipstreamV3PoolTickDataBatchRequest,
    "src/core/abi/GetMetadexSlipstreamV3PoolTickDataBatchRequest.json"
);

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 { address target; bool allowFailure; bytes callData; }
        struct Result { bool success; bytes returnData; }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }

    #[derive(Debug)]
    #[sol(rpc)]
    contract ICLPoolFull {
        function observations(uint256 index) external view returns (
            uint32 blockTimestamp,
            int56 tickCumulative,
            uint160 secondsPerLiquidityCumulativeX128,
            bool initialized
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    contract IMetadexSlipstreamV3PoolEvents {
        event Mint(
            address sender,
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        event Burn(
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );
        event IncreaseObservationCardinalityNext(
            uint16 observationCardinalityNextOld,
            uint16 observationCardinalityNextNew
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    contract IMetadexSlipstreamV3HookEvents {
        event ScalingFactorSet(address indexed pool, uint256 scalingFactor);
        event FeeCapSet(address indexed pool, uint256 feeCap);
        event DynamicFeeReset(address indexed pool);
        event DefaultScalingFactorSet(uint256 defaultScalingFactor);
        event DefaultFeeCapSet(uint256 defaultFeeCap);
        event SecondsAgoSet(uint32 secondsAgo);
        event InitialFeeSet(address indexed pool, uint24 initialFee);
        event InitialFeeDisabled(address indexed pool);
        event CustomFeeSet(address indexed pool, uint24 fee);
        event MevTaxModuleSet(address indexed mevTaxModule);
    }

    #[derive(Debug, PartialEq, Eq)]
    contract IMetadexSlipstreamV3FactoryEvents {
        event DefaultSwapHookChanged(address indexed swapHook);
        event PoolSwapHookChanged(address indexed pool, address indexed swapHook);
    }

    struct MetadexSlipstreamV3Slot0Data {
        uint256 sqrtPriceX96;
        int256 tick;
        uint256 liquidity;
        uint256 observationIndex;
        uint256 observationCardinality;
        uint256 observationCardinalityNext;
    }

    struct MetadexSlipstreamV3FeeConfigData {
        bool hookConfigOk;
        uint256 baseFee;
        uint256 feeCap;
        uint256 scalingFactor;
        bool initialFeeEnabled;
        uint256 initialFee;
        uint256 defaultScalingFactor;
        uint256 defaultFeeCap;
        uint256 secondsAgo;
        address mevTaxModule;
        bool mevTaxParsed;
        uint256 mevPriorityFeeMultiplier;
        uint256 mevMinThreshold;
        uint256 mevBaseFeeFactor;
        uint256 mevTaxCap;
        uint256 mevPrecision;
    }

    struct MetadexSlipstreamV3PoolData {
        bool ok;
        address token0;
        address token1;
        uint256 decimals0;
        uint256 decimals1;
        address factory;
        int256 tickSpacing;
        MetadexSlipstreamV3Slot0Data slot0;
        uint256 tickSpacingFee;
        address defaultSwapHook;
        address poolSwapHook;
        address swapHook;
        MetadexSlipstreamV3FeeConfigData fee;
        uint256 blockTimestamp;
    }
}

/// Local copy of the known `PriorityFeeMevTaxModule` parameters.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PriorityFeeMevTaxConfig {
    pub priority_fee_multiplier: u64,
    pub min_threshold: U256,
    pub base_fee_factor: U256,
    pub mev_tax_cap: u32,
    pub precision: U256,
}

/// Snapshot used by the maintenance drift probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadexSlipstreamV3ProbeSnapshot {
    pub sqrt_price: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub base_fee: u32,
    pub fee_cap: u32,
    pub scaling_factor: u64,
    pub initial_fee_enabled: bool,
    pub initial_fee: u32,
    pub default_scaling_factor: u64,
    pub default_fee_cap: u32,
    pub seconds_ago: u32,
    pub swap_hook: Address,
    pub fee_model_supported: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadexSlipstreamV3Pool {
    /// Shared Uniswap V3 swap math/state engine (old module, unmodified).
    pub inner: AerodromeSlipstreamPool,
    #[serde(default)]
    pub factory: Address,
    /// Effective swap hook (factory.getPoolSwapHook(pool)).
    #[serde(default)]
    pub swap_hook: Address,
    #[serde(default)]
    pub default_swap_hook: Address,
    /// Per-pool override; zero means the factory default hook is used.
    #[serde(default)]
    pub pool_swap_hook: Address,
    /// False when an unknown hook's configuration could not be parsed.
    #[serde(default)]
    pub fee_model_supported: bool,
    #[serde(default)]
    pub default_scaling_factor: u64,
    #[serde(default)]
    pub default_fee_cap: u32,
    #[serde(default)]
    pub seconds_ago: u32,
    #[serde(default)]
    pub mev_tax_module: Address,
    #[serde(default)]
    pub mev_tax: Option<PriorityFeeMevTaxConfig>,
    /// Last block timestamp observed for this pool (used to recompute fee).
    #[serde(default)]
    pub last_block_timestamp: u32,
    /// Latest chain-head timestamp pushed by the StateSpace head task. Used by
    /// `simulate_swap` for on-demand fee calculation without per-block COW.
    #[serde(skip)]
    pub(crate) head_timestamp: Arc<AtomicU32>,
}

impl MetadexSlipstreamV3Pool {
    pub fn new(address: Address) -> Self {
        Self {
            inner: AerodromeSlipstreamPool::new(address),
            ..Default::default()
        }
    }

    /// Record a chain-head timestamp. Monotonic: a late/reorged head cannot move
    /// the clock backwards.
    pub(crate) fn observe_head_timestamp(&self, block_timestamp: u32) {
        self.head_timestamp
            .fetch_max(block_timestamp, Ordering::Relaxed);
    }

    /// Timestamp used for an on-demand quote. Prefer the latest head timestamp,
    /// but never go below the last event timestamp (pending/flashblock state can
    /// be ahead of the canonical head).
    fn fee_timestamp(&self) -> u32 {
        self.head_timestamp
            .load(Ordering::Relaxed)
            .max(self.last_block_timestamp)
    }

    /// Canonical first-swap fee for the current head timestamp. Falls back to the
    /// event-maintained cache when no head timestamp is available (e.g. pools
    /// initialized/quoted outside StateSpace).
    fn effective_first_swap_fee(&self) -> u32 {
        let timestamp = self.fee_timestamp();
        if timestamp == 0 {
            return self.inner.fee;
        }
        self.compute_first_swap_fee(timestamp)
            .unwrap_or(self.inner.fee)
    }

    fn ensure_supported(&self) -> Result<(), AMMError> {
        if !self.fee_model_supported {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Slipstream V3 pool {:?}: unsupported or unparsed swap hook",
                self.inner.address
            )));
        }
        Ok(())
    }

    fn oldest_observation_timestamp(&self) -> Option<u32> {
        let cache = &self.inner.observations_cache;
        if !cache.seeded || cache.cardinality == 0 {
            return None;
        }
        let card = cache.cardinality as usize;
        let idx = (cache.index as usize + 1) % card;
        let mut obs = cache.observations.get(idx);
        if obs.map(|o| !o.initialized).unwrap_or(true) {
            obs = cache.observations.first();
        }
        obs.filter(|o| o.initialized).map(|o| o.block_timestamp)
    }

    /// Mirror of Oracle.getSurroundingObservations + observeSingle tick-cumulative
    /// interpolation for a past timestamp.
    fn cumulative_at(&self, target_ts: u32) -> Result<i128, AMMError> {
        let cache = &self.inner.observations_cache;
        let entries = &cache.observations;
        let card = cache.cardinality as usize;
        if card == 0 || entries.is_empty() {
            return Err(AMMError::Msg("empty observations".into()));
        }
        let newest = entries
            .get(cache.index as usize)
            .ok_or_else(|| AMMError::Msg("missing newest observation".into()))?;
        if target_ts >= newest.block_timestamp {
            let delta = (target_ts - newest.block_timestamp) as i128;
            return Ok(newest
                .tick_cumulative
                .wrapping_add(self.inner.tick as i128 * delta));
        }

        let mut idx = cache.index as usize;
        let mut oldest_valid: Option<&Observation> = None;
        for _ in 0..card {
            if idx >= entries.len() {
                idx = if idx == 0 { card - 1 } else { idx - 1 };
                continue;
            }
            let entry = &entries[idx];
            if entry.initialized
                && (oldest_valid.is_none()
                    || entry.block_timestamp < oldest_valid.unwrap().block_timestamp)
            {
                oldest_valid = Some(entry);
            }
            if entry.initialized && entry.block_timestamp <= target_ts {
                let next_idx = (idx + 1) % card;
                if next_idx < entries.len() {
                    let next = &entries[next_idx];
                    if next.initialized
                        && next.block_timestamp > entry.block_timestamp
                        && target_ts > entry.block_timestamp
                    {
                        let dt = (next.block_timestamp - entry.block_timestamp) as i128;
                        let frac = (target_ts - entry.block_timestamp) as i128;
                        let interp = entry.tick_cumulative.wrapping_add(
                            (next.tick_cumulative.wrapping_sub(entry.tick_cumulative) / dt) * frac,
                        );
                        return Ok(interp);
                    }
                }
                return Ok(entry.tick_cumulative);
            }
            idx = if idx == 0 { card - 1 } else { idx - 1 };
        }

        if let Some(oldest) = oldest_valid {
            if target_ts < oldest.block_timestamp {
                return Err(AMMError::Msg("target observation too old".into()));
            }
        }
        Err(AMMError::Msg("observation not found".into()))
    }

    fn compute_twap_tick(&self, block_timestamp: u32, seconds_ago: u32) -> Result<i32, AMMError> {
        if seconds_ago == 0 {
            return Ok(0);
        }
        let cache = &self.inner.observations_cache;
        if !cache.seeded || cache.observations.is_empty() {
            return Err(AMMError::Msg("observations not seeded".into()));
        }
        let last = cache
            .last()
            .ok_or_else(|| AMMError::Msg("no newest observation".into()))?;
        let cumulative_now = if last.block_timestamp >= block_timestamp {
            last.tick_cumulative
        } else {
            let delta = (block_timestamp - last.block_timestamp) as i128;
            last.tick_cumulative
                .wrapping_add(self.inner.tick as i128 * delta)
        };
        let target_ts = block_timestamp
            .checked_sub(seconds_ago)
            .ok_or_else(|| AMMError::Msg("secondsAgo underflow".into()))?;
        let ago = self.cumulative_at(target_ts)?;
        let delta = cumulative_now.wrapping_sub(ago);
        let mut twap = (delta / seconds_ago as i128) as i32;
        if delta < 0 && delta % seconds_ago as i128 != 0 {
            twap = twap.wrapping_sub(1);
        }
        Ok(twap)
    }

    /// Dynamic component of the new hook's first-swap fee (pips).
    fn compute_dynamic_fee(&self, block_timestamp: u32, scaling_factor: u64) -> u64 {
        if scaling_factor == 0 {
            return 0;
        }
        let cache = &self.inner.observations_cache;
        if !cache.seeded || cache.cardinality == 0 {
            return 0;
        }
        let Some(oldest_ts) = self.oldest_observation_timestamp() else {
            return 0;
        };
        if block_timestamp < oldest_ts
            || self.seconds_ago > block_timestamp.saturating_sub(oldest_ts)
        {
            return 0;
        }
        let twap = match self.compute_twap_tick(block_timestamp, self.seconds_ago) {
            Ok(v) => v,
            Err(_) => return 0,
        };
        let tick_delta = (self.inner.tick as i64 - twap as i64).unsigned_abs();
        ((tick_delta as u128) * (scaling_factor as u128) / (SCALING_PRECISION as u128)) as u64
    }

    /// Next-block first-swap canonical fee (pips), mirroring `_getFirstSwapFee`
    /// without caller discount / MEV tax / same-block blockFee locking.
    fn compute_first_swap_fee(&self, block_timestamp: u32) -> Option<u32> {
        if !self.fee_model_supported {
            return None;
        }
        let tick_spacing_fee = self.inner.factory_tick_spacing_fee;
        if self.swap_hook.is_zero() {
            return Some(tick_spacing_fee.min(SWAP_FEE_CEIL));
        }
        let dfc = &self.inner.dynamic_fee_config;
        if dfc.base_fee == ZERO_FEE_INDICATOR {
            return Some(tick_spacing_fee.min(SWAP_FEE_CEIL));
        }
        let base_fee = if dfc.base_fee == 0 {
            tick_spacing_fee
        } else {
            dfc.base_fee
        };
        let (scaling_factor, fee_cap) = if dfc.scaling_factor == 0 {
            (self.default_scaling_factor, self.default_fee_cap)
        } else {
            (dfc.scaling_factor, dfc.fee_cap)
        };
        let dynamic = self.compute_dynamic_fee(block_timestamp, scaling_factor);
        let raw = (base_fee as u64)
            .saturating_add(dynamic)
            .min(fee_cap as u64)
            .min(SWAP_FEE_CEIL as u64);
        let fee_to_use = if dfc.initial_fee_enabled {
            let initial = dfc.initial_fee;
            if initial == 0 {
                base_fee
            } else if initial == ZERO_FEE_INDICATOR {
                tick_spacing_fee
            } else {
                initial
            }
        } else {
            raw as u32
        };
        Some(fee_to_use.min(SWAP_FEE_CEIL))
    }

    /// Recompute the canonical next-block first-swap fee for a prospective block
    /// timestamp.
    ///
    /// The dynamic component is a TWAP over `secondsAgo`, so it depends on wall
    /// time even when no pool event has been emitted. Call this on block-head
    /// advances (or before quoting a new block) to keep the cached `fee` current;
    /// all event-driven updates already call it internally.
    pub fn refresh_first_swap_fee(&mut self, block_timestamp: u32) -> Option<u32> {
        let fee = self.compute_first_swap_fee(block_timestamp)?;
        self.inner.fee = fee;
        self.last_block_timestamp = self.last_block_timestamp.max(block_timestamp);
        Some(fee)
    }

    fn recompute_after_event(&mut self, log: &Log) {
        if let Some(bt) = log.block_timestamp {
            self.last_block_timestamp = self.last_block_timestamp.max(bt as u32);
        }
        if let Some(fee) = self.compute_first_swap_fee(self.last_block_timestamp) {
            self.inner.fee = fee;
        }
        self.refresh_prices();
    }

    fn refresh_prices(&mut self) {
        if let Ok(price) = <AerodromeSlipstreamPool as AutomatedMarketMaker>::calculate_price(
            &self.inner,
            self.inner.token_a.address,
            self.inner.token_b.address,
        ) {
            self.inner.token_a_price = price;
            self.inner.token_b_price = if price != 0.0 { 1.0 / price } else { 0.0 };
        }
    }

    fn seed_observations(
        &mut self,
        observations: Vec<Observation>,
        index: u16,
        cardinality: u16,
        cardinality_next: u16,
    ) {
        let next = cardinality_next.max(cardinality).max(1);
        let mut obs = observations;
        obs.resize(next as usize, Observation::default());
        let cache = &mut self.inner.observations_cache;
        cache.observations = obs;
        cache.index = index;
        cache.cardinality = cardinality.max(1);
        cache.cardinality_next = next;
        cache.last_write_block = 0;
        cache.seeded = true;
        cache.tc_ago = 0;
    }

    /// Mirror of Oracle.write (including cardinality growth) for the observation
    /// cache used by the dynamic fee TWAP.
    fn write_observation(&mut self, block_timestamp: u32, tick: i32, block_number: u64) -> bool {
        let cache = &mut self.inner.observations_cache;
        if !cache.seeded || cache.cardinality == 0 {
            return false;
        }
        let Some(last) = cache.observations.get(cache.index as usize).copied() else {
            return false;
        };
        if last.block_timestamp == block_timestamp {
            return false;
        }
        let cardinality = cache.cardinality;
        let cardinality_next = cache.cardinality_next.max(cardinality);
        let cardinality_updated =
            if cardinality_next > cardinality && cache.index == cardinality.saturating_sub(1) {
                cardinality_next
            } else {
                cardinality
            };
        let index_updated = (cache.index + 1) % cardinality_updated;
        if cache.observations.len() < cardinality_updated as usize {
            cache
                .observations
                .resize(cardinality_updated as usize, Observation::default());
        }
        let delta = block_timestamp.wrapping_sub(last.block_timestamp) as i128;
        let new_cumulative = last.tick_cumulative.wrapping_add(tick as i128 * delta);
        cache.observations[index_updated as usize] = Observation {
            block_timestamp,
            tick_cumulative: new_cumulative,
            initialized: true,
        };
        cache.index = index_updated;
        cache.cardinality = cardinality_updated;
        cache.last_write_block = block_number;
        self.inner.slot0_observation_index = index_updated;
        self.inner.slot0_observation_cardinality = cardinality_updated;
        true
    }

    fn apply_batch_data(&mut self, data: MetadexSlipstreamV3PoolData) -> Result<(), AMMError> {
        if !data.ok || data.token0.is_zero() || data.token1.is_zero() {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Slipstream V3 pool {:?}: incomplete batch data",
                self.inner.address
            )));
        }
        let d0 = u8::try_from(data.decimals0)
            .map_err(|_| AMMError::Msg("invalid token0 decimals".into()))?;
        let d1 = u8::try_from(data.decimals1)
            .map_err(|_| AMMError::Msg("invalid token1 decimals".into()))?;

        self.inner.token_a = Token::new_with_decimals(data.token0, d0);
        self.inner.token_b = Token::new_with_decimals(data.token1, d1);
        fot::apply_to_token(&mut self.inner.token_a);
        fot::apply_to_token(&mut self.inner.token_b);
        self.inner.tick_spacing = data.tickSpacing.as_i32();
        self.inner.sqrt_price = data.slot0.sqrtPriceX96;
        self.inner.tick = data.slot0.tick.as_i32();
        self.inner.liquidity = u128::try_from(data.slot0.liquidity)
            .map_err(|_| AMMError::Msg("liquidity overflow".into()))?;
        self.inner.slot0_observation_index =
            u16::try_from(data.slot0.observationIndex).unwrap_or(u16::MAX);
        self.inner.slot0_observation_cardinality =
            u16::try_from(data.slot0.observationCardinality).unwrap_or(u16::MAX);
        self.inner.slot0_observation_cardinality_next =
            u16::try_from(data.slot0.observationCardinalityNext).unwrap_or(u16::MAX);
        self.inner.factory_tick_spacing_fee =
            u32::try_from(data.tickSpacingFee).unwrap_or(u32::MAX);
        self.inner.dynamic_fee_config = DynamicFeeConfig {
            base_fee: u32::try_from(data.fee.baseFee).unwrap_or(u32::MAX),
            fee_cap: u32::try_from(data.fee.feeCap).unwrap_or(u32::MAX),
            scaling_factor: u64::try_from(data.fee.scalingFactor).unwrap_or(u64::MAX),
            initial_fee_enabled: data.fee.initialFeeEnabled,
            initial_fee: u32::try_from(data.fee.initialFee).unwrap_or(u32::MAX),
        };
        self.factory = data.factory;
        self.default_swap_hook = data.defaultSwapHook;
        self.pool_swap_hook = data.poolSwapHook;
        self.swap_hook = data.swapHook;
        self.fee_model_supported = data.fee.hookConfigOk;
        self.default_scaling_factor =
            u64::try_from(data.fee.defaultScalingFactor).unwrap_or(u64::MAX);
        self.default_fee_cap = u32::try_from(data.fee.defaultFeeCap).unwrap_or(u32::MAX);
        self.seconds_ago = u32::try_from(data.fee.secondsAgo).unwrap_or(u32::MAX);
        self.mev_tax_module = data.fee.mevTaxModule;
        self.mev_tax = if data.fee.mevTaxParsed && !data.fee.mevTaxModule.is_zero() {
            Some(PriorityFeeMevTaxConfig {
                priority_fee_multiplier: u64::try_from(data.fee.mevPriorityFeeMultiplier)
                    .unwrap_or(u64::MAX),
                min_threshold: data.fee.mevMinThreshold,
                base_fee_factor: data.fee.mevBaseFeeFactor,
                mev_tax_cap: u32::try_from(data.fee.mevTaxCap).unwrap_or(u32::MAX),
                precision: data.fee.mevPrecision,
            })
        } else {
            None
        };
        self.last_block_timestamp = u32::try_from(data.blockTimestamp).unwrap_or(u32::MAX);
        self.inner.observations_cache = Default::default();
        Arc::make_mut(&mut self.inner.tick_bitmap).clear();
        Arc::make_mut(&mut self.inner.ticks).clear();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AutomatedMarketMaker
// ---------------------------------------------------------------------------

impl AutomatedMarketMaker for MetadexSlipstreamV3Pool {
    fn address(&self) -> Address {
        self.inner.address
    }

    fn last_synced_block(&self) -> u64 {
        self.inner.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.inner.last_synced_block = self.inner.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<alloy::primitives::FixedBytes<32>> {
        vec![
            IMetadexSlipstreamV3PoolEvents::Mint::SIGNATURE_HASH,
            IMetadexSlipstreamV3PoolEvents::Burn::SIGNATURE_HASH,
            IMetadexSlipstreamV3PoolEvents::Swap::SIGNATURE_HASH,
            IMetadexSlipstreamV3PoolEvents::IncreaseObservationCardinalityNext::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::ScalingFactorSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::FeeCapSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::DynamicFeeReset::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::DefaultScalingFactorSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::DefaultFeeCapSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::SecondsAgoSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::InitialFeeSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::InitialFeeDisabled::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::CustomFeeSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3HookEvents::MevTaxModuleSet::SIGNATURE_HASH,
            IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::SIGNATURE_HASH,
            IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let Some(signature) = log.topics().first().copied() else {
            return Ok(SyncAction::None);
        };

        if log.address() == self.inner.address {
            if signature == IMetadexSlipstreamV3PoolEvents::Swap::SIGNATURE_HASH {
                let event = IMetadexSlipstreamV3PoolEvents::Swap::decode_log(&log.inner)?;
                let tick_after = event.tick.as_i32();
                let pre_tick = self.inner.tick;
                if tick_after != pre_tick {
                    if let Some(bt) = log.block_timestamp {
                        let block_number = log.block_number.unwrap_or(0);
                        if block_number > self.inner.observations_cache.last_write_block {
                            self.write_observation(bt as u32, pre_tick, block_number);
                        }
                    }
                }
                self.inner.sqrt_price = event.sqrtPriceX96.to();
                self.inner.liquidity = event.liquidity;
                self.inner.tick = tick_after;
                self.recompute_after_event(log);
                return Ok(SyncAction::None);
            }

            if signature == IMetadexSlipstreamV3PoolEvents::Mint::SIGNATURE_HASH {
                let event = IMetadexSlipstreamV3PoolEvents::Mint::decode_log(&log.inner)?;
                let tl = event.tickLower.as_i32();
                let tu = event.tickUpper.as_i32();
                let should_write = event.amount != 0
                    && log.block_number.unwrap_or(0)
                        > self.inner.observations_cache.last_write_block
                    && self.inner.tick >= tl
                    && self.inner.tick < tu;
                if let Err(e) = self.inner.modify_position(tl, tu, event.amount as i128) {
                    tracing::warn!(
                        target: "amms::metadex_slipstream_v3::sync",
                        address = ?self.inner.address,
                        error = %e,
                        "Mint position update failed, scheduling resync"
                    );
                    return Ok(SyncAction::Resync);
                }
                if should_write {
                    if let Some(bt) = log.block_timestamp {
                        self.write_observation(
                            bt as u32,
                            self.inner.tick,
                            log.block_number.unwrap_or(0),
                        );
                    }
                }
                self.recompute_after_event(log);
                return Ok(SyncAction::None);
            }

            if signature == IMetadexSlipstreamV3PoolEvents::Burn::SIGNATURE_HASH {
                let event = IMetadexSlipstreamV3PoolEvents::Burn::decode_log(&log.inner)?;
                let tl = event.tickLower.as_i32();
                let tu = event.tickUpper.as_i32();
                let should_write = event.amount != 0
                    && log.block_number.unwrap_or(0)
                        > self.inner.observations_cache.last_write_block
                    && self.inner.tick >= tl
                    && self.inner.tick < tu;
                if let Err(e) = self.inner.modify_position(tl, tu, -(event.amount as i128)) {
                    tracing::warn!(
                        target: "amms::metadex_slipstream_v3::sync",
                        address = ?self.inner.address,
                        error = %e,
                        "Burn position update failed, scheduling resync"
                    );
                    return Ok(SyncAction::Resync);
                }
                if should_write {
                    if let Some(bt) = log.block_timestamp {
                        self.write_observation(
                            bt as u32,
                            self.inner.tick,
                            log.block_number.unwrap_or(0),
                        );
                    }
                }
                self.recompute_after_event(log);
                return Ok(SyncAction::None);
            }

            if signature
                == IMetadexSlipstreamV3PoolEvents::IncreaseObservationCardinalityNext::SIGNATURE_HASH
            {
                let event =
                    IMetadexSlipstreamV3PoolEvents::IncreaseObservationCardinalityNext::decode_log(
                        &log.inner,
                    )?;
                let new_next = event.observationCardinalityNextNew;
                self.inner.slot0_observation_cardinality_next = new_next;
                let cache = &mut self.inner.observations_cache;
                cache.cardinality_next = new_next.max(cache.cardinality);
                if cache.seeded {
                    let want = cache.cardinality_next as usize;
                    if cache.observations.len() < want {
                        cache.observations.resize(want, Observation::default());
                    }
                }
                self.recompute_after_event(log);
                return Ok(SyncAction::None);
            }

            return Ok(SyncAction::None);
        }

        // Hook per-pool config events.
        if log.address() == self.swap_hook {
            let matches_pool = |event_pool: Address| event_pool == self.inner.address;
            match signature {
                IMetadexSlipstreamV3HookEvents::CustomFeeSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::CustomFeeSet::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config.base_fee = event.fee.to::<u32>();
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::FeeCapSet::SIGNATURE_HASH => {
                    let event = IMetadexSlipstreamV3HookEvents::FeeCapSet::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config.fee_cap = event.feeCap.to::<u32>();
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::ScalingFactorSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::ScalingFactorSet::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config.scaling_factor =
                            event.scalingFactor.to::<u64>();
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::DynamicFeeReset::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::DynamicFeeReset::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config = DynamicFeeConfig::default();
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::InitialFeeSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::InitialFeeSet::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config.initial_fee_enabled = true;
                        self.inner.dynamic_fee_config.initial_fee = event.initialFee.to::<u32>();
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::InitialFeeDisabled::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::InitialFeeDisabled::decode_log(&log.inner)?;
                    if matches_pool(event.pool) {
                        self.inner.dynamic_fee_config.initial_fee_enabled = false;
                        self.inner.dynamic_fee_config.initial_fee = 0;
                        self.recompute_after_event(log);
                    }
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::DefaultScalingFactorSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::DefaultScalingFactorSet::decode_log(
                            &log.inner,
                        )?;
                    self.default_scaling_factor = event.defaultScalingFactor.to::<u64>();
                    self.recompute_after_event(log);
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::DefaultFeeCapSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::DefaultFeeCapSet::decode_log(&log.inner)?;
                    self.default_fee_cap = event.defaultFeeCap.to::<u32>();
                    self.recompute_after_event(log);
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::SecondsAgoSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::SecondsAgoSet::decode_log(&log.inner)?;
                    self.seconds_ago = event.secondsAgo;
                    self.recompute_after_event(log);
                    return Ok(SyncAction::None);
                }
                IMetadexSlipstreamV3HookEvents::MevTaxModuleSet::SIGNATURE_HASH => {
                    let event =
                        IMetadexSlipstreamV3HookEvents::MevTaxModuleSet::decode_log(&log.inner)?;
                    self.mev_tax_module = event.mevTaxModule;
                    self.mev_tax = None;
                    return Ok(SyncAction::Resync);
                }
                _ => {}
            }
            return Ok(SyncAction::None);
        }

        // Factory hook-config events.
        if log.address() == self.factory {
            if signature
                == IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::SIGNATURE_HASH
            {
                let event = IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::decode_log(
                    &log.inner,
                )?;
                self.default_swap_hook = event.swapHook;
                if self.pool_swap_hook.is_zero() {
                    self.swap_hook = event.swapHook;
                    self.fee_model_supported = false;
                    return Ok(SyncAction::Resync);
                }
                return Ok(SyncAction::None);
            }
            if signature == IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged::SIGNATURE_HASH {
                let event =
                    IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged::decode_log(&log.inner)?;
                if event.pool == self.inner.address {
                    self.pool_swap_hook = event.swapHook;
                    self.swap_hook = if event.swapHook.is_zero() {
                        self.default_swap_hook
                    } else {
                        event.swapHook
                    };
                    self.fee_model_supported = false;
                    return Ok(SyncAction::Resync);
                }
                return Ok(SyncAction::None);
            }
            return Ok(SyncAction::None);
        }

        Ok(SyncAction::None)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_supported()?;
        let input_token = if base_token == self.inner.token_a.address {
            &self.inner.token_a
        } else if base_token == self.inner.token_b.address {
            &self.inner.token_b
        } else {
            return Err(AMMError::TokenNotFound(base_token));
        };
        let output_token = if base_token == self.inner.token_a.address {
            &self.inner.token_b
        } else {
            &self.inner.token_a
        };
        let nominal_in = input_token.fot_input_nominal_for_balance(self.inner.address, amount_in);
        if nominal_in.is_zero() {
            return Ok(U256::ZERO);
        }
        let fee = self.effective_first_swap_fee();
        let gross_out =
            self.inner
                .simulate_swap_with_fee(base_token, quote_token, nominal_in, fee)?;
        Ok(output_token.fot_net_for(self.inner.address, gross_out))
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_supported()?;
        let input_token = if base_token == self.inner.token_a.address {
            self.inner.token_a.clone()
        } else if base_token == self.inner.token_b.address {
            self.inner.token_b.clone()
        } else {
            return Err(AMMError::TokenNotFound(base_token));
        };
        let output_token = if base_token == self.inner.token_a.address {
            self.inner.token_b.clone()
        } else {
            self.inner.token_a.clone()
        };
        let nominal_in = input_token.fot_input_nominal_for_balance(self.inner.address, amount_in);
        if nominal_in.is_zero() {
            return Ok(U256::ZERO);
        }
        let fee = self.effective_first_swap_fee();
        let gross_out =
            self.inner
                .simulate_swap_mut_with_fee(base_token, quote_token, nominal_in, fee)?;
        Ok(output_token.fot_net_for(self.inner.address, gross_out))
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_supported()?;
        let input_token = if base_token == self.inner.token_a.address {
            &self.inner.token_a
        } else if base_token == self.inner.token_b.address {
            &self.inner.token_b
        } else {
            return Err(AMMError::TokenNotFound(base_token));
        };
        let output_token = if base_token == self.inner.token_a.address {
            &self.inner.token_b
        } else {
            &self.inner.token_a
        };
        let gross_out = output_token.fot_gross_up_for(self.inner.address, amount_out);
        let fee = self.effective_first_swap_fee();
        let nominal_in =
            self.inner
                .simulate_swap_exact_out_with_fee(base_token, quote_token, gross_out, fee)?;
        Ok(input_token.fot_input_cost_for(self.inner.address, nominal_in))
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.inner.token_a.address, self.inner.token_b.address]
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        <AerodromeSlipstreamPool as AutomatedMarketMaker>::calculate_price(
            &self.inner,
            base_token,
            quote_token,
        )
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        <AerodromeSlipstreamPool as AutomatedMarketMaker>::spot_price(
            &self.inner,
            base_token,
            quote_token,
        )
    }

    fn has_sufficient_liquidity(&self) -> bool {
        <AerodromeSlipstreamPool as AutomatedMarketMaker>::has_sufficient_liquidity(&self.inner)
    }

    fn decimals(&self, token: Address) -> u8 {
        if token == self.inner.token_a.address {
            self.inner.token_a.decimals
        } else if token == self.inner.token_b.address {
            self.inner.token_b.decimals
        } else {
            0
        }
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![1, 10, 42161, 8453, 57073, 4663, 5042, 5042002])
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut result = Self::init_batch(
            vec![AMM::MetadexSlipstreamV3Pool(self)],
            block_number,
            provider,
        )
        .await?;
        match result.pop() {
            Some(AMM::MetadexSlipstreamV3Pool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg(
                "MetaDEX03 Slipstream V3 single-pool init returned no pool".into(),
            )),
        }
    }
}

impl MetadexSlipstreamV3Pool {
    pub async fn sync_tick_bitmaps<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        use crate::amms::uniswap_v3::GetUniswapV3PoolTickBitmapBatchRequest::TickBitmapInfo;

        let max_range = 200;
        let max_in_flight = 3;
        let mut group_range = 0;
        let mut group = vec![];
        let mut jobs: Vec<(Vec<Address>, Vec<TickBitmapInfo>)> = Vec::new();

        for pool in pools.iter() {
            let AMM::MetadexSlipstreamV3Pool(slipstream_pool) = pool else {
                continue;
            };

            let mut min_word = tick_to_word(MIN_TICK, slipstream_pool.inner.tick_spacing);
            let max_word = tick_to_word(MAX_TICK, slipstream_pool.inner.tick_spacing);

            while min_word <= max_word {
                let remaining_range = max_range - group_range;
                let word_range = max_word - min_word + 1;
                let range = word_range.min(remaining_range);

                let start = min_word;
                let end = start + range - 1;

                group.push(TickBitmapInfo {
                    pool: slipstream_pool.inner.address,
                    minWord: start as i16,
                    maxWord: end as i16,
                });

                min_word = end + 1;
                group_range += range;

                if group_range >= max_range {
                    let pool_info = group.iter().map(|info| info.pool).collect::<Vec<_>>();
                    let calldata = std::mem::take(&mut group);
                    jobs.push((pool_info, calldata));
                    group_range = 0;
                }
            }
        }

        if !group.is_empty() {
            let pool_info = group.iter().map(|info| info.pool).collect::<Vec<_>>();
            let calldata = std::mem::take(&mut group);
            jobs.push((pool_info, calldata));
        }

        let mut pool_index = HashMap::new();
        for (idx, pool) in pools.iter().enumerate() {
            pool_index.insert(pool.address(), idx);
        }

        let mut futures: FuturesUnordered<BoxFuture<'_, _>> = FuturesUnordered::new();

        for (pool_info, calldata) in jobs {
            let provider = provider.clone();
            futures.push(Box::pin(async move {
                let mut attempt = 1u8;
                loop {
                    match GetUniswapV3PoolTickBitmapBatchRequest::deploy_builder(
                        provider.clone(),
                        calldata.clone(),
                    )
                    .call_raw()
                    .block(block_number)
                    .await
                    {
                        Ok(return_data) => {
                            break Ok::<(Vec<Address>, Bytes), AMMError>((pool_info, return_data));
                        }
                        Err(e) if attempt < BATCH_RETRY_ATTEMPTS => {
                            let delay = retry_delay(attempt);
                            tracing::warn!(
                                target = "amms::aerodrome_slipstream::sync_tick_bitmaps",
                                attempt,
                                max_attempts = BATCH_RETRY_ATTEMPTS,
                                error = ?e,
                                "Batch tick bitmap call failed, retrying"
                            );
                            sleep(delay).await;
                            attempt = attempt.saturating_add(1);
                        }
                        Err(e) => break Err(e.into()),
                    }
                }
            }));

            if futures.len() >= max_in_flight {
                if let Some(res) = futures.next().await {
                    let (pools_addrs, return_data) = res.map_err(|e| {
                        AMMError::Msg(format!(
                            "Slipstream tick bitmap batch failed after retries: {}",
                            e
                        ))
                    })?;
                    let return_data = match <Vec<Vec<U256>> as SolValue>::abi_decode(&return_data) {
                        Ok(data) => data,
                        Err(e) => {
                            tracing::warn!(
                                target = "amms::aerodrome_slipstream::sync_tick_bitmaps",
                                error = ?e,
                                return_data_len = return_data.len(),
                                "Failed to decode tick bitmap data"
                            );
                            return Err(AMMError::Msg(format!(
                                "Slipstream tick bitmap decode failed: {}",
                                e
                            )));
                        }
                    };

                    for (tick_bitmaps, pool_address) in return_data.iter().zip(pools_addrs.iter()) {
                        let Some(pool_idx) = pool_index.get(pool_address).copied() else {
                            continue;
                        };
                        let AMM::MetadexSlipstreamV3Pool(ref mut slipstream_pool) = pools[pool_idx]
                        else {
                            continue;
                        };

                        for chunk in tick_bitmaps.chunks_exact(2) {
                            let word_pos = I256::from_raw(chunk[0]).as_i16();
                            let tick_bitmap = chunk[1];
                            Arc::make_mut(&mut slipstream_pool.inner.tick_bitmap)
                                .insert(word_pos, tick_bitmap);
                        }
                    }

                    sleep(Duration::from_millis(2)).await;
                }
            }
        }

        while let Some(res) = futures.next().await {
            let (pools_addrs, return_data) = res.map_err(|e| {
                AMMError::Msg(format!(
                    "Slipstream tick bitmap batch failed after retries: {}",
                    e
                ))
            })?;
            let return_data = match <Vec<Vec<U256>> as SolValue>::abi_decode(&return_data) {
                Ok(data) => data,
                Err(e) => {
                    tracing::warn!(
                        target = "amms::aerodrome_slipstream::sync_tick_bitmaps",
                        error = ?e,
                        return_data_len = return_data.len(),
                        "Failed to decode tick bitmap data"
                    );
                    return Err(AMMError::Msg(format!(
                        "Slipstream tick bitmap decode failed: {}",
                        e
                    )));
                }
            };

            for (tick_bitmaps, pool_address) in return_data.iter().zip(pools_addrs.iter()) {
                let Some(pool_idx) = pool_index.get(pool_address).copied() else {
                    continue;
                };
                let AMM::MetadexSlipstreamV3Pool(ref mut slipstream_pool) = pools[pool_idx] else {
                    continue;
                };

                for chunk in tick_bitmaps.chunks_exact(2) {
                    let word_pos = I256::from_raw(chunk[0]).as_i16();
                    let tick_bitmap = chunk[1];
                    Arc::make_mut(&mut slipstream_pool.inner.tick_bitmap)
                        .insert(word_pos, tick_bitmap);
                }
            }

            sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }

    /// Batch sync tick data using the same batch contract as UniswapV3.
    /// Aerodrome Slipstream ticks() interface is ABI-compatible with UniswapV3.
    pub async fn sync_tick_data<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        use GetMetadexSlipstreamV3PoolTickDataBatchRequest::TickDataInfo;

        let pool_ticks = pools
            .par_iter()
            .filter_map(|pool| {
                if let AMM::MetadexSlipstreamV3Pool(slipstream_pool) = pool {
                    let min_word = tick_to_word(MIN_TICK, slipstream_pool.inner.tick_spacing);
                    let max_word = tick_to_word(MAX_TICK, slipstream_pool.inner.tick_spacing);

                    let initialized_ticks: Vec<Signed<24, 1>> = (min_word..=max_word)
                        .filter_map(|word_pos| {
                            slipstream_pool
                                .inner
                                .tick_bitmap
                                .get(&(word_pos as i16))
                                .filter(|&bitmap| *bitmap != U256::ZERO)
                                .map(|&bitmap| (word_pos, bitmap))
                        })
                        .flat_map(|(word_pos, bitmap)| {
                            (0..256)
                                .filter(move |i| {
                                    (bitmap & (U256::from(1) << U256::from(*i))) != U256::ZERO
                                })
                                .filter_map(move |i| {
                                    let tick_index =
                                        (word_pos * 256 + i) * slipstream_pool.inner.tick_spacing;
                                    Signed::<24, 1>::try_from(tick_index).ok()
                                })
                        })
                        .collect();

                    if !initialized_ticks.is_empty() {
                        Some((slipstream_pool.inner.address, initialized_ticks))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<(Address, Vec<Signed<24, 1>>)>>();

        let max_in_flight = 3;
        let max_ticks = 40;
        let mut group_ticks = 0;
        let mut group = vec![];
        let mut jobs: Vec<Vec<TickDataInfo>> = Vec::new();

        for (pool_address, mut ticks) in pool_ticks {
            while !ticks.is_empty() {
                let remaining_ticks = max_ticks - group_ticks;
                let selected_ticks = ticks.drain(0..remaining_ticks.min(ticks.len()));
                group_ticks += selected_ticks.len();

                group.push(TickDataInfo {
                    pool: pool_address,
                    ticks: selected_ticks.collect(),
                });

                if group_ticks >= max_ticks {
                    let calldata = std::mem::take(&mut group);
                    jobs.push(calldata);
                    group_ticks = 0;
                    group.clear();
                }
            }
        }

        if !group.is_empty() {
            let calldata = std::mem::take(&mut group);
            jobs.push(calldata);
        }

        let mut pool_index = HashMap::new();
        for (idx, pool) in pools.iter().enumerate() {
            pool_index.insert(pool.address(), idx);
        }

        let mut futures: FuturesUnordered<BoxFuture<'_, _>> = FuturesUnordered::new();

        for calldata in jobs {
            let provider = provider.clone();
            let calldata_clone = calldata.clone();
            futures.push(Box::pin(async move {
                let mut attempt = 1u8;
                loop {
                    match GetMetadexSlipstreamV3PoolTickDataBatchRequest::deploy_builder(
                        provider.clone(),
                        calldata.clone(),
                    )
                    .call_raw()
                    .block(block_number)
                    .await
                    {
                        Ok(return_data) => {
                            break Ok::<(Vec<TickDataInfo>, Bytes), AMMError>((
                                calldata_clone,
                                return_data,
                            ));
                        }
                        Err(e) if attempt < BATCH_RETRY_ATTEMPTS => {
                            let delay = retry_delay(attempt);
                            tracing::warn!(
                                target = "amms::aerodrome_slipstream::sync_tick_data",
                                attempt,
                                max_attempts = BATCH_RETRY_ATTEMPTS,
                                error = ?e,
                                "Batch tick data call failed, retrying"
                            );
                            sleep(delay).await;
                            attempt = attempt.saturating_add(1);
                        }
                        Err(e) => break Err(e.into()),
                    }
                }
            }));

            if futures.len() >= max_in_flight {
                if let Some(res) = futures.next().await {
                    let (tick_info, return_data) = res.map_err(|e| {
                        AMMError::Msg(format!(
                            "Slipstream tick data batch failed after retries: {}",
                            e
                        ))
                    })?;
                    let return_data = match <Vec<Vec<(u128, i128, bool)>> as SolValue>::abi_decode(
                        &return_data,
                    ) {
                        Ok(data) => data,
                        Err(e) => {
                            tracing::warn!(
                                target = "amms::aerodrome_slipstream::sync_tick_data",
                                error = ?e,
                                return_data_len = return_data.len(),
                                "Failed to decode tick data"
                            );
                            return Err(AMMError::Msg(format!(
                                "Slipstream tick data decode failed: {}",
                                e
                            )));
                        }
                    };

                    for (tick_results, tick_info_item) in return_data.iter().zip(tick_info.iter()) {
                        let Some(pool_idx) = pool_index.get(&tick_info_item.pool).copied() else {
                            continue;
                        };
                        let AMM::MetadexSlipstreamV3Pool(ref mut slipstream_pool) = pools[pool_idx]
                        else {
                            continue;
                        };

                        for (tick, tick_idx) in tick_results.iter().zip(tick_info_item.ticks.iter())
                        {
                            let info = TickInfo {
                                liquidity_gross: tick.0,
                                liquidity_net: tick.1,
                                initialized: tick.2,
                            };
                            Arc::make_mut(&mut slipstream_pool.inner.ticks)
                                .insert(tick_idx.as_i32(), info);
                        }
                    }

                    sleep(Duration::from_millis(2)).await;
                }
            }
        }

        while let Some(res) = futures.next().await {
            let (tick_info, return_data) = res.map_err(|e| {
                AMMError::Msg(format!(
                    "Slipstream tick data batch failed after retries: {}",
                    e
                ))
            })?;
            let return_data =
                match <Vec<Vec<(u128, i128, bool)>> as SolValue>::abi_decode(&return_data) {
                    Ok(data) => data,
                    Err(e) => {
                        tracing::warn!(
                            target = "amms::aerodrome_slipstream::sync_tick_data",
                            error = ?e,
                            return_data_len = return_data.len(),
                            "Failed to decode tick data"
                        );
                        return Err(AMMError::Msg(format!(
                            "Slipstream tick data decode failed: {}",
                            e
                        )));
                    }
                };

            for (tick_results, tick_info_item) in return_data.iter().zip(tick_info.iter()) {
                let Some(pool_idx) = pool_index.get(&tick_info_item.pool).copied() else {
                    continue;
                };
                let AMM::MetadexSlipstreamV3Pool(ref mut slipstream_pool) = pools[pool_idx] else {
                    continue;
                };

                for (tick, tick_idx) in tick_results.iter().zip(tick_info_item.ticks.iter()) {
                    let info = TickInfo {
                        liquidity_gross: tick.0,
                        liquidity_net: tick.1,
                        initialized: tick.2,
                    };
                    Arc::make_mut(&mut slipstream_pool.inner.ticks).insert(tick_idx.as_i32(), info);
                }
            }

            sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }
}

type ObservationMeta = (Address, usize, u16, u16);

async fn run_observation_group<N, P>(
    provider: P,
    block_number: BlockId,
    calls: Vec<IMulticall3::Call3>,
    meta: Vec<ObservationMeta>,
) -> Result<(Vec<ObservationMeta>, Vec<IMulticall3::Result>), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let results = IMulticall3::new(MULTICALL3_ADDRESS, provider)
        .aggregate3(calls)
        .block(block_number)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("Multicall3 aggregate3 failed: {e:?}")))?;
    Ok((meta, results))
}

fn merge_observation_results(
    pool_obs: &mut HashMap<Address, (u16, u16, Vec<Observation>)>,
    meta: Vec<ObservationMeta>,
    results: Vec<IMulticall3::Result>,
) {
    for (i, res) in results.iter().enumerate() {
        let Some((addr, sidx, card, card_next)) = meta.get(i).copied() else {
            break;
        };
        if res.returnData.is_empty() {
            continue;
        }
        let Ok(dec) =
            <ICLPoolFull::observationsCall as SolCall>::abi_decode_returns(&res.returnData)
        else {
            continue;
        };
        if !dec.initialized || dec.blockTimestamp == 0 {
            continue;
        }
        let observation = Observation {
            block_timestamp: dec.blockTimestamp,
            tick_cumulative: dec.tickCumulative.unchecked_into::<i64>() as i128,
            initialized: true,
        };
        let entry = pool_obs
            .entry(addr)
            .or_insert_with(|| (card, card_next, vec![Observation::default(); card as usize]));
        if sidx < entry.2.len() {
            entry.2[sidx] = observation;
        }
        entry.0 = card;
        entry.1 = card_next;
    }
}

impl MetadexSlipstreamV3Pool {
    /// Batch-initialize / full-refresh MetaDEX03 Slipstream V3 pools.
    ///
    /// `discover` is intentionally not implemented; consumers provide the pool
    /// addresses and this is invoked through `Variant::init_batch`.
    pub async fn init_batch<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if amms.is_empty() {
            return Ok(amms);
        }

        let mut map: HashMap<Address, AMM> =
            amms.into_iter().map(|amm| (amm.address(), amm)).collect();
        let addresses: Vec<Address> = map.keys().copied().collect();
        let mut applied: HashSet<Address> = HashSet::new();

        for chunk in addresses.chunks(DATA_BATCH_STEP) {
            let chunk = chunk.to_vec();
            let mut attempt = 1u8;
            loop {
                match Self::fetch_pool_data(provider.clone(), chunk.clone(), block_number).await {
                    Ok(data) => {
                        for (address, row) in chunk.iter().copied().zip(data.into_iter()) {
                            let Some(amm) = map.get_mut(&address) else {
                                continue;
                            };
                            let AMM::MetadexSlipstreamV3Pool(pool) = amm else {
                                continue;
                            };
                            match pool.apply_batch_data(row) {
                                Ok(()) => {
                                    applied.insert(address);
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        target: "amms::metadex_slipstream_v3::init_batch",
                                        ?address,
                                        error = %e,
                                        "Skipping MetaDEX03 Slipstream V3 pool with invalid data"
                                    );
                                }
                            }
                        }
                        break;
                    }
                    Err(e) if attempt < BATCH_RETRY_ATTEMPTS => {
                        tracing::warn!(
                            target: "amms::metadex_slipstream_v3::init_batch",
                            attempt,
                            error = %e,
                            "Pool data batch failed, retrying"
                        );
                        sleep(retry_delay(attempt)).await;
                        attempt = attempt.saturating_add(1);
                    }
                    Err(e) => {
                        return Err(AMMError::Msg(format!(
                            "MetaDEX03 Slipstream V3 pool data batch failed after retries: {e}"
                        )));
                    }
                }
            }
            sleep(Duration::from_millis(INTER_BATCH_SLEEP_MS)).await;
        }

        let mut valid: Vec<AMM> = map
            .into_iter()
            .filter_map(|(address, amm)| {
                if !applied.contains(&address) {
                    return None;
                }
                let AMM::MetadexSlipstreamV3Pool(pool) = &amm else {
                    return None;
                };
                if pool.inner.token_a.address.is_zero()
                    || pool.inner.token_b.address.is_zero()
                    || pool.inner.tick_spacing == 0
                {
                    return None;
                }
                if !pool.fee_model_supported {
                    tracing::warn!(
                        target: "amms::metadex_slipstream_v3::init_batch",
                        ?address,
                        "Filtering out MetaDEX03 Slipstream V3 pool with unsupported swap hook"
                    );
                    return None;
                }
                Some(amm)
            })
            .collect();

        Self::sync_observations(&mut valid, block_number, provider.clone()).await?;
        sleep(Duration::from_millis(INTER_BATCH_SLEEP_MS)).await;
        Self::sync_tick_bitmaps(&mut valid, block_number, provider.clone()).await?;
        sleep(Duration::from_millis(INTER_BATCH_SLEEP_MS)).await;
        Self::sync_tick_data(&mut valid, block_number, provider.clone()).await?;

        for amm in valid.iter_mut() {
            let AMM::MetadexSlipstreamV3Pool(pool) = amm else {
                continue;
            };
            if let Some(fee) = pool.compute_first_swap_fee(pool.last_block_timestamp) {
                pool.inner.fee = fee;
            }
            pool.refresh_prices();
        }

        tracing::info!(
            target: "amms::metadex_slipstream_v3::init_batch",
            valid = valid.len(),
            "MetaDEX03 Slipstream V3 batch initialization complete"
        );
        Ok(valid)
    }

    pub async fn sync_all_pools<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        Self::init_batch(amms, block_number, provider).await
    }

    async fn fetch_pool_data<N, P>(
        provider: P,
        addresses: Vec<Address>,
        block_number: BlockId,
    ) -> Result<Vec<MetadexSlipstreamV3PoolData>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let return_data =
            GetMetadexSlipstreamV3PoolDataBatchRequest::deploy_builder(provider, addresses.clone())
                .call_raw()
                .block(block_number)
                .await?;
        let data = <Vec<MetadexSlipstreamV3PoolData> as SolValue>::abi_decode(&return_data)
            .map_err(|e| {
                AMMError::Msg(format!(
                    "MetaDEX03 Slipstream V3 pool data batch decode failed (len={}): {e}",
                    return_data.len()
                ))
            })?;
        if data.len() != addresses.len() {
            tracing::warn!(
                target: "amms::metadex_slipstream_v3::fetch_pool_data",
                expected = addresses.len(),
                decoded = data.len(),
                "MetaDEX03 Slipstream V3 pool data batch length mismatch"
            );
        }
        Ok(data)
    }

    async fn sync_observations<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut pool_obs: HashMap<Address, (u16, u16, Vec<Observation>)> = HashMap::new();
        let mut calls: Vec<IMulticall3::Call3> = Vec::new();
        let mut meta: Vec<ObservationMeta> = Vec::new();
        let mut futures = FuturesUnordered::new();
        let max_in_flight = 3usize;

        for amm in pools.iter() {
            let AMM::MetadexSlipstreamV3Pool(pool) = amm else {
                continue;
            };
            let card = pool.inner.slot0_observation_cardinality;
            let card_next = pool.inner.slot0_observation_cardinality_next.max(card);
            let ridx = pool.inner.slot0_observation_index;
            if card == 0 {
                continue;
            }
            // Fetch the full currently-active ring. `secondsAgo` is a
            // governance-controlled value up to u16::MAX and the dynamic-fee
            // guard depends on the oldest initialized observation; truncating
            // the ring would make local TWAP availability differ from chain.
            let count = card as usize;
            for j in 0..count {
                if calls.len() >= OBSERVATIONS_MULTICALL_STEP {
                    let group_calls = std::mem::take(&mut calls);
                    let group_meta = std::mem::take(&mut meta);
                    futures.push(run_observation_group(
                        provider.clone(),
                        block_number,
                        group_calls,
                        group_meta,
                    ));
                    if futures.len() >= max_in_flight {
                        if let Some(res) = futures.next().await {
                            let (m, r) = res?;
                            merge_observation_results(&mut pool_obs, m, r);
                        }
                    }
                }
                let sidx = ((ridx as u64 + card as u64 - j as u64) % card as u64) as usize;
                let call_data = ICLPoolFull::observationsCall {
                    index: U256::from(sidx),
                }
                .abi_encode();
                calls.push(IMulticall3::Call3 {
                    target: pool.inner.address,
                    allowFailure: true,
                    callData: call_data.into(),
                });
                meta.push((pool.inner.address, sidx, card, card_next));
            }
        }
        if !calls.is_empty() {
            futures.push(run_observation_group(
                provider.clone(),
                block_number,
                std::mem::take(&mut calls),
                std::mem::take(&mut meta),
            ));
        }
        while let Some(res) = futures.next().await {
            let (m, r) = res?;
            merge_observation_results(&mut pool_obs, m, r);
        }

        for amm in pools.iter_mut() {
            let AMM::MetadexSlipstreamV3Pool(pool) = amm else {
                continue;
            };
            let Some((card, card_next, obs)) = pool_obs.remove(&pool.inner.address) else {
                continue;
            };
            let mut index = pool.inner.slot0_observation_index;
            if index >= card {
                let mut best = 0u16;
                let mut best_ts = 0u32;
                for (i, o) in obs.iter().enumerate() {
                    if o.initialized && o.block_timestamp > best_ts {
                        best_ts = o.block_timestamp;
                        best = i as u16;
                    }
                }
                index = best;
            }
            pool.seed_observations(obs, index, card, card_next);
        }

        Ok(())
    }

    /// Snapshot used by the maintenance drift probe.
    pub fn probe_snapshot(&self) -> MetadexSlipstreamV3ProbeSnapshot {
        let dfc = &self.inner.dynamic_fee_config;
        MetadexSlipstreamV3ProbeSnapshot {
            sqrt_price: self.inner.sqrt_price,
            tick: self.inner.tick,
            liquidity: self.inner.liquidity,
            base_fee: dfc.base_fee,
            fee_cap: dfc.fee_cap,
            scaling_factor: dfc.scaling_factor,
            initial_fee_enabled: dfc.initial_fee_enabled,
            initial_fee: dfc.initial_fee,
            default_scaling_factor: self.default_scaling_factor,
            default_fee_cap: self.default_fee_cap,
            seconds_ago: self.seconds_ago,
            swap_hook: self.swap_hook,
            fee_model_supported: self.fee_model_supported,
        }
    }

    pub async fn fetch_probe_snapshots_batch<N, P>(
        provider: P,
        addresses: Vec<Address>,
        block_number: BlockId,
    ) -> Result<HashMap<Address, MetadexSlipstreamV3ProbeSnapshot>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut snapshots = HashMap::with_capacity(addresses.len());
        for chunk in addresses.chunks(DATA_BATCH_STEP) {
            let chunk = chunk.to_vec();
            let data = Self::fetch_pool_data(provider.clone(), chunk.clone(), block_number).await?;
            for (address, row) in chunk.into_iter().zip(data.into_iter()) {
                if !row.ok {
                    continue;
                }
                snapshots.insert(
                    address,
                    MetadexSlipstreamV3ProbeSnapshot {
                        sqrt_price: row.slot0.sqrtPriceX96,
                        tick: row.slot0.tick.as_i32(),
                        liquidity: u128::try_from(row.slot0.liquidity).unwrap_or(u128::MAX),
                        base_fee: u32::try_from(row.fee.baseFee).unwrap_or(u32::MAX),
                        fee_cap: u32::try_from(row.fee.feeCap).unwrap_or(u32::MAX),
                        scaling_factor: u64::try_from(row.fee.scalingFactor).unwrap_or(u64::MAX),
                        initial_fee_enabled: row.fee.initialFeeEnabled,
                        initial_fee: u32::try_from(row.fee.initialFee).unwrap_or(u32::MAX),
                        default_scaling_factor: u64::try_from(row.fee.defaultScalingFactor)
                            .unwrap_or(u64::MAX),
                        default_fee_cap: u32::try_from(row.fee.defaultFeeCap).unwrap_or(u32::MAX),
                        seconds_ago: u32::try_from(row.fee.secondsAgo).unwrap_or(u32::MAX),
                        swap_hook: row.swapHook,
                        fee_model_supported: row.fee.hookConfigOk,
                    },
                );
            }
            sleep(Duration::from_millis(2)).await;
        }
        Ok(snapshots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{
        address,
        aliases::{I24, U160, U24},
    };
    use alloy::rpc::types::Log;

    fn test_pool() -> MetadexSlipstreamV3Pool {
        let mut pool =
            MetadexSlipstreamV3Pool::new(address!("1111111111111111111111111111111111111111"));
        pool.inner.token_a =
            Token::new_with_decimals(address!("2222222222222222222222222222222222222222"), 18);
        pool.inner.token_b =
            Token::new_with_decimals(address!("3333333333333333333333333333333333333333"), 6);
        pool.inner.sqrt_price = U256::from(1u128 << 96);
        pool.inner.tick = 100;
        pool.inner.liquidity = 1_000_000;
        pool.inner.tick_spacing = 1;
        pool.inner.factory_tick_spacing_fee = 500;
        pool.inner.dynamic_fee_config = DynamicFeeConfig {
            base_fee: 100,
            fee_cap: 50_000,
            scaling_factor: 0,
            initial_fee_enabled: false,
            initial_fee: 0,
        };
        pool.swap_hook = address!("4444444444444444444444444444444444444444");
        pool.fee_model_supported = true;
        pool.seconds_ago = 100;
        pool.default_fee_cap = 50_000;
        pool.default_scaling_factor = 0;
        pool
    }

    fn make_log(address: Address, data: alloy::primitives::LogData) -> Log {
        Log {
            inner: alloy::primitives::Log { address, data },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: Some(1000),
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        }
    }

    #[test]
    fn first_swap_fee_uses_twap() {
        let mut pool = test_pool();
        pool.inner.dynamic_fee_config.scaling_factor = 1_000_000;
        pool.inner.tick = 200;
        pool.inner.observations_cache.observations = vec![
            Observation {
                block_timestamp: 900,
                tick_cumulative: 0,
                initialized: true,
            },
            Observation {
                block_timestamp: 1000,
                tick_cumulative: 10_000,
                initialized: true,
            },
        ];
        pool.inner.observations_cache.index = 1;
        pool.inner.observations_cache.cardinality = 2;
        pool.inner.observations_cache.cardinality_next = 2;
        pool.inner.observations_cache.seeded = true;
        // cumulative now = 10000 + 200*(1050-1000)=20000
        // cumulative at 950 = 0 + (10000/100)*50 = 5000
        // twap = (20000-5000)/100 = 150, tick delta = 50 => dynamic = 50
        assert_eq!(pool.compute_first_swap_fee(1050), Some(150));
    }

    #[test]
    fn first_swap_fee_fallback_and_initial_fee_branches() {
        let mut pool = test_pool();
        pool.inner.dynamic_fee_config.base_fee = 0;
        pool.inner.dynamic_fee_config.scaling_factor = 0;
        pool.inner.factory_tick_spacing_fee = 500;
        assert_eq!(pool.compute_first_swap_fee(1000), Some(500));

        pool.inner.dynamic_fee_config.base_fee = ZERO_FEE_INDICATOR;
        assert_eq!(pool.compute_first_swap_fee(1000), Some(500));

        pool.inner.dynamic_fee_config.base_fee = 100;
        pool.inner.dynamic_fee_config.initial_fee_enabled = true;
        pool.inner.dynamic_fee_config.initial_fee = 7;
        assert_eq!(pool.compute_first_swap_fee(1000), Some(7));
    }

    #[test]
    fn swap_event_updates_state_and_observation() {
        let mut pool = test_pool();
        pool.inner.tick = 100;
        pool.inner.observations_cache.observations = vec![
            Observation {
                block_timestamp: 900,
                tick_cumulative: 0,
                initialized: true,
            },
            Observation::default(),
        ];
        pool.inner.observations_cache.index = 0;
        pool.inner.observations_cache.cardinality = 1;
        pool.inner.observations_cache.cardinality_next = 2;
        pool.inner.observations_cache.seeded = true;

        let event = IMetadexSlipstreamV3PoolEvents::Swap {
            sender: address!("5555555555555555555555555555555555555555"),
            recipient: address!("5555555555555555555555555555555555555555"),
            amount0: I256::ZERO,
            amount1: I256::ZERO,
            sqrtPriceX96: U160::from(1u128 << 96),
            liquidity: 123_456,
            tick: I24::try_from(110).unwrap(),
        };
        let log = make_log(pool.inner.address, event.encode_log_data());
        pool.sync(&log).unwrap();

        assert_eq!(pool.inner.tick, 110);
        assert_eq!(pool.inner.liquidity, 123_456);
        // cardinality grew from 1 to 2, index advances to 1, cumulative uses pre-swap tick 100
        assert_eq!(pool.inner.observations_cache.cardinality, 2);
        assert_eq!(pool.inner.observations_cache.index, 1);
        assert_eq!(
            pool.inner.observations_cache.observations[1].tick_cumulative,
            10_000
        );
    }

    #[test]
    fn increase_cardinality_event_grows_observation_cache() {
        let mut pool = test_pool();
        pool.inner.observations_cache.observations = vec![Observation::default()];
        pool.inner.observations_cache.index = 0;
        pool.inner.observations_cache.cardinality = 1;
        pool.inner.observations_cache.cardinality_next = 1;
        pool.inner.observations_cache.seeded = true;

        let event = IMetadexSlipstreamV3PoolEvents::IncreaseObservationCardinalityNext {
            observationCardinalityNextOld: 1,
            observationCardinalityNextNew: 4,
        };
        let log = make_log(pool.inner.address, event.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.inner.slot0_observation_cardinality_next, 4);
        assert_eq!(pool.inner.observations_cache.cardinality_next, 4);
        assert_eq!(pool.inner.observations_cache.observations.len(), 4);
    }

    #[test]
    fn refresh_first_swap_fee_uses_new_block_timestamp() {
        let mut pool = test_pool();
        pool.inner.dynamic_fee_config.scaling_factor = 1_000_000;
        pool.inner.tick = 200;
        pool.inner.observations_cache.observations = vec![
            Observation {
                block_timestamp: 900,
                tick_cumulative: 0,
                initialized: true,
            },
            Observation {
                block_timestamp: 1000,
                tick_cumulative: 10_000,
                initialized: true,
            },
        ];
        pool.inner.observations_cache.index = 1;
        pool.inner.observations_cache.cardinality = 2;
        pool.inner.observations_cache.cardinality_next = 2;
        pool.inner.observations_cache.seeded = true;
        assert_eq!(pool.refresh_first_swap_fee(1050), Some(150));
        assert_eq!(pool.inner.fee, 150);
        assert_eq!(pool.last_block_timestamp, 1050);
    }

    #[test]
    fn head_timestamp_updates_effective_fee_on_demand() {
        let mut pool = test_pool();
        pool.inner.dynamic_fee_config.scaling_factor = 1_000_000;
        pool.inner.tick = 200;
        pool.inner.observations_cache.observations = vec![
            Observation {
                block_timestamp: 900,
                tick_cumulative: 0,
                initialized: true,
            },
            Observation {
                block_timestamp: 1000,
                tick_cumulative: 10_000,
                initialized: true,
            },
        ];
        pool.inner.observations_cache.index = 1;
        pool.inner.observations_cache.cardinality = 2;
        pool.inner.observations_cache.cardinality_next = 2;
        pool.inner.observations_cache.seeded = true;
        pool.inner.fee = 999;

        // No head timestamp yet: fall back to the event-maintained cache.
        assert_eq!(pool.effective_first_swap_fee(), 999);

        pool.observe_head_timestamp(1050);
        assert_eq!(pool.effective_first_swap_fee(), 150);

        // Head timestamps are monotonic; a late older head must not roll back.
        pool.observe_head_timestamp(1000);
        assert_eq!(pool.head_timestamp.load(Ordering::Relaxed), 1050);
    }

    #[test]
    fn mint_and_burn_events_update_ticks_and_liquidity() {
        let mut pool = test_pool();
        pool.inner.liquidity = 1_000_000;
        pool.inner.observations_cache.observations = vec![
            Observation {
                block_timestamp: 900,
                tick_cumulative: 0,
                initialized: true,
            },
            Observation::default(),
        ];
        pool.inner.observations_cache.index = 0;
        pool.inner.observations_cache.cardinality = 1;
        pool.inner.observations_cache.cardinality_next = 2;
        pool.inner.observations_cache.seeded = true;

        let mint = IMetadexSlipstreamV3PoolEvents::Mint {
            sender: address!("5555555555555555555555555555555555555555"),
            owner: address!("5555555555555555555555555555555555555555"),
            tickLower: I24::try_from(90).unwrap(),
            tickUpper: I24::try_from(110).unwrap(),
            amount: 1_000,
            amount0: U256::ZERO,
            amount1: U256::ZERO,
        };
        let log = make_log(pool.inner.address, mint.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.inner.liquidity, 1_001_000);
        assert_eq!(pool.inner.ticks.get(&90).unwrap().liquidity_net, 1_000);
        assert_eq!(pool.inner.ticks.get(&110).unwrap().liquidity_net, -1_000);
        assert_eq!(pool.inner.observations_cache.index, 1);

        let burn = IMetadexSlipstreamV3PoolEvents::Burn {
            owner: address!("5555555555555555555555555555555555555555"),
            tickLower: I24::try_from(90).unwrap(),
            tickUpper: I24::try_from(110).unwrap(),
            amount: 1_000,
            amount0: U256::ZERO,
            amount1: U256::ZERO,
        };
        let log = make_log(pool.inner.address, burn.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.inner.liquidity, 1_000_000);
        assert!(!pool.inner.ticks.contains_key(&90));
        assert!(!pool.inner.ticks.contains_key(&110));
    }

    #[test]
    fn hook_fee_config_events_update_local_config() {
        let mut pool = test_pool();
        let hook = pool.swap_hook;
        let custom = IMetadexSlipstreamV3HookEvents::CustomFeeSet {
            pool: pool.inner.address,
            fee: U24::from(7u64),
        };
        let log = make_log(hook, custom.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.inner.dynamic_fee_config.base_fee, 7);

        let seconds = IMetadexSlipstreamV3HookEvents::SecondsAgoSet { secondsAgo: 120 };
        let log = make_log(hook, seconds.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.seconds_ago, 120);

        let reset = IMetadexSlipstreamV3HookEvents::DynamicFeeReset {
            pool: pool.inner.address,
        };
        let log = make_log(hook, reset.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.inner.dynamic_fee_config.base_fee, 0);
    }

    #[test]
    fn factory_hook_changes_require_resync() {
        let mut pool = test_pool();
        pool.factory = address!("6666666666666666666666666666666666666666");
        pool.default_swap_hook = pool.swap_hook;
        pool.pool_swap_hook = Address::ZERO;

        let new_hook = address!("7777777777777777777777777777777777777777");
        let event =
            IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged { swapHook: new_hook };
        let log = make_log(pool.factory, event.encode_log_data());
        assert!(matches!(pool.sync(&log).unwrap(), SyncAction::Resync));
        assert_eq!(pool.default_swap_hook, new_hook);
        assert_eq!(pool.swap_hook, new_hook);
        assert!(!pool.fee_model_supported);

        let override_hook = address!("8888888888888888888888888888888888888888");
        let event = IMetadexSlipstreamV3FactoryEvents::PoolSwapHookChanged {
            pool: pool.inner.address,
            swapHook: override_hook,
        };
        let log = make_log(pool.factory, event.encode_log_data());
        assert!(matches!(pool.sync(&log).unwrap(), SyncAction::Resync));
        assert_eq!(pool.pool_swap_hook, override_hook);
        assert_eq!(pool.swap_hook, override_hook);
        assert!(!pool.fee_model_supported);
    }

    #[test]
    fn unsupported_hook_refuses_quotes() {
        let mut pool = test_pool();
        pool.fee_model_supported = false;
        assert!(pool
            .simulate_swap(
                pool.inner.token_a.address,
                pool.inner.token_b.address,
                U256::from(1u64),
            )
            .is_err());
    }
}
