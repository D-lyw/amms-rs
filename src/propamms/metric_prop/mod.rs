//! # Metric propAMM（Ethereum 主网）
//!
//! 机制、storage 布局、provider 分层与 Titan 解码见 `docs/metric_prop_internal.md`。
//!
//! **当前状态（M2，2026-12-23）**：
//! - 池结构 `MetricPropPool`：per-pool 实例，key 为 pool 地址；
//! - 初始化从链上读 `getImmutables()` + `extsload` slot0 / binTotals / 全部
//!   `_binStates[lowest..=highest]` + `token.decimals()`；
//! - Provider 子层：`PriceProviderV1` / `AnchoredPriceProvider`（anchor band +
//!   source_model）/ `NoExpiryHalfSpread`（USDC/USDT），其余明确 `Unsupported`；
//! - Titan oracle stateDiff 解码：`titan::apply_titan_snapshot` 把
//!   CompressedOracleV1 / PythOracle / ChainlinkOracle 解成 `MetricOracleReading`；
//! - `quote::quote_for_pool`：本地复刻 provider getQuote（含 source 的
//!   CompressedOracle mid±spread 模型 + clamp）；
//! - `swap::swap_exact_in_mut` / `swap::swap_exact_out_mut`：exact-in / exact-out
//!   bin-walk 数学（`SwapMath` + `FeeMath`），与 `MetricOmmSwapQuoter` 逐位对拍通过
//!   （WETH/USDC、CBBTC/USDC、ETHFI/USDC、USDC/USDT）。
//!
//! - exact-out `simulate_swap_exact_out` 已对拍；池事件（Swap/BinSwapped/
//!   Liquidity…）在 `sync()` 里返回 `Resync`，由 state_space 在事件块整池重读。
//!
//! - provider/oracle 周期对账：`state_space::sync_services::start_metric_prop_sync_task`
//!   （默认 30s，独立于通用 maintenance）；链上读取与合并见 `reconcile.rs`。
//!
//! 独立回归测试在 `tests/metric_prop*`；尚待 native 建模的 provider 类型见
//! `docs/metric_prop_internal.md` §6.4 / §8。

mod arith;
pub mod batch;
pub mod factory;
mod multicall;
pub mod provider;
mod provider_batch;
pub mod quote;
pub mod reconcile;
pub mod swap;
pub mod titan;
pub mod types;

pub use provider::{
    MetricAnchoredPriceProviderConfig, MetricPriceProvider, MetricPriceProviderModel,
    MetricPriceProviderV1Config, MetricUnsupportedProvider,
};
pub use types::{
    MetricBinState, MetricBinTotals, MetricOracleFamily, MetricOracleReading, MetricPoolImmutables,
    MetricPriceGuard, MetricSlot0, METRIC_CHAIN_ID,
};

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};

use crate::core::{amm::AutomatedMarketMaker, amm::SyncAction};
use crate::core::error::AMMError;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 每个 MetricOmmPool 的本地模型（key 为 pool 地址）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricPropPool {
    /// 池子合约地址（= StateSpace key）。
    pub pool_address: Address,
    /// 构造期不可变量（`getImmutables()`）。
    pub immutables: MetricPoolImmutables,
    /// token0 / token1 精度（链上 `decimals()`）。
    pub decimals0: u8,
    pub decimals1: u8,
    /// slot 3 的 priceProvider（mutable 模式下用；immutable 模式下为 0 或旧值）。
    pub stored_price_provider: Address,
    /// slot 0 的当前状态（pause、curBinIdx/curPosInBin/curBinDistE6、费率、不对称限制）。
    pub slot0: MetricSlot0,
    /// slot 1 的 bin totals。
    pub bin_totals: MetricBinTotals,
    /// slot 4 `_binStates[binIdx]`，初始化时按 lowest..=highest 全量读回。
    pub bin_states: BTreeMap<i16, MetricBinState>,
    /// Provider 子层（分类 + 静态参数）。
    pub provider: MetricPriceProvider,
    /// Titan 最近一次给出的 oracle feed 读数（feedId → reading）。
    pub oracle_readings: HashMap<B256, MetricOracleReading>,
    /// 初始化时从 oracle 读到的 `priceGuard(feedId)`。
    #[serde(default)]
    pub oracle_guards: HashMap<B256, MetricPriceGuard>,
    /// Titan per-pair `pairSequences` 单调守卫（U256，可超过 u64）。
    pub pair_sequence: U256,
    /// per-venue（quoteAddress）`pairSequences` 守卫。Metric 同一个池会同时出现在
    /// 多条 venue（anchor oracle venue + source/compressed venue）里，它们共享同一
    /// 个 pairSequence；不能只用一个全局 pair_sequence（否则第二条 venue 会被误丢）。
    #[serde(default)]
    pub venue_sequences: HashMap<Address, U256>,
    /// 最近一次 Titan venue 的 beacon slot / blockNumber。
    pub last_slot: Option<u64>,
    pub last_block_number: Option<u64>,
    /// 最近一次 Titan venue 对应的目标块时间（`1606824023 + 12*slot`，秒）。
    /// Provider 的 staleness 检查要用这个时间作为 `block.timestamp`。
    pub target_block_time: u64,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    /// 最近一次读取 provider 合约参数（含 source pointer / source paused）的块号。
    /// 仅用于周期对账的字段级单调守卫，**不表示**池 slot0/bins 的水位。
    #[serde(default)]
    pub provider_config_block: u64,
    /// 最近一次读取 oracle `priceGuard(feedId)` 的块号。
    #[serde(default)]
    pub oracle_guard_block: u64,
    /// StateSpace 全局已处理链头（`realtime_head`），用于 quote freshness。
    /// 反序列化后为 None，由 `StateSpace::insert_amm` / attach 重新绑定。
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
}

impl Default for MetricPropPool {
    fn default() -> Self {
        Self {
            pool_address: Address::ZERO,
            immutables: MetricPoolImmutables::default(),
            decimals0: 18,
            decimals1: 18,
            stored_price_provider: Address::ZERO,
            slot0: MetricSlot0::default(),
            bin_totals: MetricBinTotals::default(),
            bin_states: BTreeMap::new(),
            provider: MetricPriceProvider {
                address: Address::ZERO,
                version: None,
                model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
                    reason: "not initialized".into(),
                }),
            },
            oracle_readings: HashMap::new(),
            oracle_guards: HashMap::new(),
            pair_sequence: U256::ZERO,
            venue_sequences: HashMap::new(),
            last_slot: None,
            last_block_number: None,
            target_block_time: 0,
            chain_id: METRIC_CHAIN_ID,
            created_block: 0,
            last_synced_block: 0,
            provider_config_block: 0,
            oracle_guard_block: 0,
            processed_head: None,
        }
    }
}

impl MetricPropPool {
    /// 用 pool 地址构建骨架；token 等字段在 `init` 中由 `getImmutables()` 填充。
    pub fn new(pool_address: Address) -> Self {
        Self {
            pool_address,
            ..Default::default()
        }
    }

    /// 绑定 StateSpace 的全局已处理链头 `N`。
    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    /// quote 是否仍然新鲜。
    ///
    /// StateSpace 模式（`processed_head` 已绑定）下同时检查：
    /// - 快照目标块不得落后于已处理链头（`last_block_number >= processed`）；
    /// - 实际墙钟不得超过目标块时间 + 一个 slot（防止 head 停滞时旧快照一直新鲜）。
    ///
    /// 独立诊断/回放模式（未绑定 processed_head）不施加外层 gate，调用方可用
    /// `quote_is_fresh_at(now_secs)` 显式检查历史时刻；真正的运行时由 StateSpace
    /// 自动绑定 processed_head。
    pub fn quote_is_fresh_at(&self, now_secs: u64) -> bool {
        let Some(head) = &self.processed_head else {
            return true;
        };
        let processed = head.load(Ordering::Relaxed);
        if processed == 0 {
            return false;
        }
        let Some(snapshot_block) = self.last_block_number else {
            return false;
        };
        // 允许等于 processed：链上 reconcile 读的就是当前 canonical head，
        // 代表“该块末状态”；快照落后一个块或 processed head 继续前进即失效。
        if snapshot_block < processed {
            return false;
        }
        if self.target_block_time == 0 {
            return false;
        }
        // target_block_time 是快照目标块（Titan next block 或 reconcile canonical）
        // 的 block.timestamp；超过一个 slot 后即使 processed head 未动也判 stale。
        now_secs <= self.target_block_time.saturating_add(12)
    }

    pub fn quote_is_fresh(&self) -> bool {
        self.quote_is_fresh_at(unix_now())
    }

    /// 把 RPC 窗口内已经落到 live pool 的较新 provider/oracle/Titan 状态合并回
    /// 一个刚由 init_batch 重读出的链上快照。
    ///
    /// `self` 保留本次链上重读的池状态（slot0 / bins / binTotals）；`existing`
    /// 只提供按字段水位更新的报价侧状态：
    /// - oracle_readings 按 feed timestamp 取新；
    /// - provider / stored provider / source paused 按 provider_config_block 取新；
    /// - oracle_guards 按 oracle_guard_block 取新；
    /// - 两条 Titan 序列、last_slot/last_block_number/target_block_time 取 max。
    pub fn merge_realtime(&mut self, existing: &MetricPropPool) {
        if existing.processed_head.is_some() {
            self.processed_head = existing.processed_head.clone();
        }
        if existing.provider_config_block > self.provider_config_block {
            self.provider = existing.provider.clone();
            self.stored_price_provider = existing.stored_price_provider;
            self.provider_config_block = existing.provider_config_block;
        }
        if existing.oracle_guard_block > self.oracle_guard_block {
            self.oracle_guards = existing.oracle_guards.clone();
            self.oracle_guard_block = existing.oracle_guard_block;
        }
        for (feed, reading) in &existing.oracle_readings {
            match self.oracle_readings.get(feed) {
                Some(current) if current.timestamp_ms >= reading.timestamp_ms => {}
                _ => {
                    self.oracle_readings.insert(*feed, *reading);
                }
            }
        }
        for (venue, sequence) in &existing.venue_sequences {
            match self.venue_sequences.get(venue) {
                Some(current) if *current >= *sequence => {}
                _ => {
                    self.venue_sequences.insert(*venue, *sequence);
                }
            }
        }
        self.pair_sequence = self.pair_sequence.max(existing.pair_sequence);
        if existing.last_slot > self.last_slot {
            self.last_slot = existing.last_slot;
        }
        if existing.last_block_number > self.last_block_number {
            self.last_block_number = existing.last_block_number;
        }
        if existing.target_block_time > self.target_block_time {
            self.target_block_time = existing.target_block_time;
        }
        self.last_synced_block = self.last_synced_block.max(existing.last_synced_block);
    }

    pub fn token0(&self) -> Address {
        self.immutables.token0
    }

    pub fn token1(&self) -> Address {
        self.immutables.token1
    }

    pub fn is_token(&self, token: Address) -> bool {
        token == self.immutables.token0 || token == self.immutables.token1
    }

    pub fn token_decimals(&self, token: Address) -> u8 {
        if token == self.immutables.token0 {
            self.decimals0
        } else if token == self.immutables.token1 {
            self.decimals1
        } else {
            0
        }
    }

    /// 当前实际生效的 price provider 地址（`_resolvedPriceProvider`）：
    /// immutable 非零用 immutable，否则用 slot3 的 mutable priceProvider。
    pub fn active_price_provider(&self) -> Address {
        if self.immutables.immutable_price_provider != Address::ZERO {
            self.immutables.immutable_price_provider
        } else {
            self.stored_price_provider
        }
    }

    /// 当前 active bin 的状态（如果已读入）。
    pub fn active_bin_state(&self) -> Option<&MetricBinState> {
        self.bin_states.get(&self.slot0.cur_bin_idx)
    }

    /// 是否已经有完整的 pool 初始化和 provider 分类。
    pub fn is_initialized(&self) -> bool {
        self.pool_address != Address::ZERO
            && self.immutables.token0 != Address::ZERO
            && !self.bin_states.is_empty()
    }

    /// 是否支持本地报价（当前：标准 1.1.0 provider 且已读到 oracle 快照）。
    pub fn is_routable(&self) -> bool {
        self.is_initialized()
            && !self.slot0.is_paused()
            && self.provider.model.is_supported()
            && !self.oracle_readings.is_empty()
    }
}

impl AutomatedMarketMaker for MetricPropPool {
    fn address(&self) -> Address {
        self.pool_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![METRIC_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        // 单调不回退（trait 契约）。
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            types::METRIC_SWAP_EVENT,
            types::METRIC_BIN_SWAPPED_EVENT,
            types::METRIC_LIQUIDITY_ADDED_EVENT,
            types::METRIC_LIQUIDITY_REMOVED_EVENT,
            types::METRIC_SPREAD_FEE_UPDATED_EVENT,
            types::METRIC_NOTIONAL_FEE_UPDATED_EVENT,
            types::METRIC_PAUSE_LEVEL_UPDATED_EVENT,
            types::METRIC_PRICE_PROVIDER_UPDATED_EVENT,
            types::METRIC_BIN_FEES_UPDATED_EVENT,
            types::METRIC_ASYMMETRY_UPDATED_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        if log.address() != self.pool_address {
            return Ok(SyncAction::None);
        }
        let Some(topic0) = log.topics().first().copied() else {
            return Ok(SyncAction::None);
        };
        // 这些事件会改 slot0 / bin balances / 费率 / pause / provider；本地不做
        // 增量记账（bin 数学在链上多写路径复杂），统一让 state_space 在事件块做
        // 一次 `sync_all_pools` → `batch::init_batch` 的整池重读。
        let triggers = [
            types::METRIC_SWAP_EVENT,
            types::METRIC_BIN_SWAPPED_EVENT,
            types::METRIC_LIQUIDITY_ADDED_EVENT,
            types::METRIC_LIQUIDITY_REMOVED_EVENT,
            types::METRIC_SPREAD_FEE_UPDATED_EVENT,
            types::METRIC_NOTIONAL_FEE_UPDATED_EVENT,
            types::METRIC_PAUSE_LEVEL_UPDATED_EVENT,
            types::METRIC_PRICE_PROVIDER_UPDATED_EVENT,
            types::METRIC_BIN_FEES_UPDATED_EVENT,
            types::METRIC_ASYMMETRY_UPDATED_EVENT,
        ];
        if triggers.contains(&topic0) {
            Ok(SyncAction::Resync)
        } else {
            Ok(SyncAction::None)
        }
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.immutables.token0, self.immutables.token1]
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token)
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        if base_token == quote_token {
            return Ok(1.0);
        }
        let quote = quote::quote_for_pool(self)?;
        let price = quote.reference as f64 / (1u128 << 64) as f64;
        // Provider reference is already "whole token1 per whole token0"
        // (docs/metric_prop_internal.md §4); do NOT apply token-decimal scaling
        // here. WETH/USDC must report ~3000, not ~3e15.
        if base_token == self.token0() && quote_token == self.token1() {
            Ok(price)
        } else if base_token == self.token1() && quote_token == self.token0() {
            Ok(1.0 / price)
        } else {
            Err(AMMError::TokenNotFound(base_token))
        }
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.is_routable() && quote::quote_for_pool(self).is_ok()
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let mut copy = self.clone();
        let res = swap::swap_exact_in_mut(&mut copy, base_token, quote_token, amount_in)?;
        Ok(res.amount_out)
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let res = swap::swap_exact_in_mut(self, base_token, quote_token, amount_in)?;
        Ok(res.amount_out)
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        let mut copy = self.clone();
        let res = swap::swap_exact_out_mut(&mut copy, base_token, quote_token, amount_out)?;
        Ok(res.amount_in_effective)
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        batch::init_one(self, block_number, provider).await
    }
}
