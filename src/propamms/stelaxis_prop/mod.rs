//! # Stelaxis propAMM（Ethereum 主网）
//!
//! Stelaxis（原名 Park）的定价状态只有一个 oracle 的 5 条 lane，每 lane 2 个
//! storage word。`slots[0]` 给 anchor/blockTag，`slots[1]` 给两侧各 5 档的
//! `(discount, size)`。本地 `simulate_swap` 就是沿这 5 档分段线性走一遍。
//!
//! 机制、公式与对拍记录见 `docs/stelaxis_prop/internal.md`。
//!
//! ## 时效性（必须）
//!
//! Stelaxis 的 oracle 以 `getState(lane, block.timestamp, block.timestamp)`
//! 读 lane：`updateTimestamp == block.timestamp` 且 blockTag == block.number。
//! 所以和 Fermi 一样要绑定 StateSpace 的 `realtime_head`（`processed_head`），
//! 但判据**不是** `update_block > head`，而是：
//!
//! - `block_tag == (processed_head + 1) | (1 << 32)`
//! - `update_timestamp == 1606824023 + 12 * quote_slot`
//! - 且当前时间仍在该 slot 内（防 missed slot / 停流后 head 没动但报价已过期）
//!
//! 任何不满足 → `simulate_swap` 返回 Err（不输出过期报价）。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
};

pub mod batch;
pub mod factory;
pub mod titan;
pub mod types;

pub use types::{
    decode_stelaxis_lane, encode_stelaxis_lane, stelaxis_block_time, stelaxis_lane_slot,
    stelaxis_slot_deadline, stelaxis_virtual_address, StelaxisLaneState, StelaxisLevel,
    STELAXIS_BEACON_GENESIS_TS, STELAXIS_BLOCK_TAG_FLAG, STELAXIS_CHAIN_ID,
    STELAXIS_LEVELS_PER_SIDE, STELAXIS_ORACLE_ADDRESS, STELAXIS_PAUSED_EVENT,
    STELAXIS_REGISTRY_ADDRESS, STELAXIS_SWAPPED_EVENT, STELAXIS_UNPAUSED_EVENT,
    STELAXIS_VENUE_ADDRESS,
};

/// 当前 Unix 秒（与 Caliber 相同的墙钟近似；用于 slot 过期兜底）。
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Stelaxis per-pair 池子（一条 lane）。
///
/// 同一 venue 的 5 条 lane 共享 venue/oracle/registry，但每个 lane 是一个独立的
/// StateSpace 子池；`virtual_address` 为派生 key。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StelaxisPropPool {
    /// venue / proxy（也是 Titan 的 quoteAddress 和 Swapped 事件 emitter）
    pub venue: Address,
    /// oracle（lane target、pair config 所在）
    pub oracle: Address,
    /// PrioUpdateRegistry（lane 状态所在）
    pub registry: Address,
    /// pairIdOf / pair(i) 的 index（0..4），也是 laneIndex
    pub lane_index: u16,
    /// token0（pair() 返回的第一个 token；卖 --> token1）
    pub token0: Address,
    /// token1
    pub token1: Address,
    /// token0 decimals（pair() 的 c 字段）
    pub decimals0: u8,
    /// token1 decimals（ERC20 decimals()）
    pub decimals1: u8,
    /// pair() 的 a：价格缩放
    pub price_scale: u64,
    /// pair() 的 b：size 单位（raw token0）
    pub size_unit: u64,
    /// slots[0] 低 64 位：anchor P
    pub anchor: u64,
    /// slots[0] 的 33-bit blockTag（= block.number + 2^32）
    pub block_tag: u64,
    /// lane updateTimestamp（秒钟；必须等于 block.timestamp）
    pub update_timestamp: u64,
    /// 产出这份 lane 的 Titan beacon slot；来自链上初始化时 None（不可报价）
    pub quote_slot: Option<u64>,
    /// token0 -> token1 的 5 档
    pub sell_levels: [StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
    /// token1 -> token0 的 5 档
    pub buy_levels: [StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
    /// venue `outflow(token0).cap`（quote 的硬上限；0 = token 未启用）
    pub outflow_cap_token0: U256,
    /// venue `outflow(token1).cap`
    pub outflow_cap_token1: U256,
    /// Titan per-pair `pairSequences` 单调守卫
    pub pair_sequence: U256,
    /// venue `paused()` 状态（`pause()/unpause()` 事件更新；swap 会 revert）。
    #[serde(default)]
    pub paused: bool,
    /// 同块已用数量：token0→token1 方向（token0 输入）的累计。
    #[serde(default)]
    pub same_block_sell_used: U256,
    /// 同块已用数量：token1→token0 方向（token0 输出）的累计。
    #[serde(default)]
    pub same_block_buy_used: U256,
    /// 上述 used 所属的区块号（只有 quote 目标块 == 它时才生效）。
    #[serde(default)]
    pub same_block_used_block: u64,
    /// StateSpace key
    pub virtual_address: Address,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    /// 最近一次链上 metadata 快照（outflow caps）的块；旧快照必须跳过。
    #[serde(default)]
    pub metadata_snapshot_block: u64,
    /// 绑定的 StateSpace 已处理链头 N；读时现取，不缓存。
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    /// 非 StateSpace 场景的显式目标块（单测/外部工具）。
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl StelaxisPropPool {
    /// 生产入口：和 Fermi 一样，loader 只需给出定位键 `(venue, token0, token1)`。
    /// oracle / registry / laneIndex / decimals / 档位等在 `init_batch` 内从链上
    /// 解析（`with_amms(...)` 之后 `StateSpaceBuilder` 会触发该初始化）。
    pub fn new(venue: Address, token0: Address, token1: Address) -> Self {
        Self::new_with_lane(
            venue,
            STELAXIS_ORACLE_ADDRESS,
            STELAXIS_REGISTRY_ADDRESS,
            0,
            token0,
            token1,
            0,
        )
    }

    /// 显式给全部署字段（factory skeleton / 单测；生产 loader 用 [`Self::new`]）。
    pub fn new_with_lane(
        venue: Address,
        oracle: Address,
        registry: Address,
        lane_index: u16,
        token0: Address,
        token1: Address,
        created_block: u64,
    ) -> Self {
        Self {
            venue,
            oracle,
            registry,
            lane_index,
            token0,
            token1,
            decimals0: 0,
            decimals1: 0,
            price_scale: 0,
            size_unit: 0,
            anchor: 0,
            block_tag: 0,
            update_timestamp: 0,
            quote_slot: None,
            sell_levels: [StelaxisLevel::default(); STELAXIS_LEVELS_PER_SIDE],
            buy_levels: [StelaxisLevel::default(); STELAXIS_LEVELS_PER_SIDE],
            outflow_cap_token0: U256::ZERO,
            outflow_cap_token1: U256::ZERO,
            pair_sequence: U256::ZERO,
            paused: false,
            same_block_sell_used: U256::ZERO,
            same_block_buy_used: U256::ZERO,
            same_block_used_block: 0,
            virtual_address: stelaxis_virtual_address(venue, token0, token1),
            chain_id: STELAXIS_CHAIN_ID,
            created_block,
            last_synced_block: 0,
            metadata_snapshot_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 初始化后刷新派生键（token 被 init 读取后若顺序与骨架不同）。
    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address = stelaxis_virtual_address(self.venue, self.token0, self.token1);
    }

    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    /// 当前模拟目标块：StateSpace 模式为 processed_head + 1，否则显式 target_block。
    pub fn quote_target_block(&self) -> Option<u64> {
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            (processed != 0).then(|| processed.saturating_add(1))
        } else {
            let target = self.target_block.load(Ordering::Relaxed);
            (target != 0).then_some(target)
        }
    }

    pub fn is_token(&self, token: Address) -> bool {
        token == self.token0 || token == self.token1
    }

    pub fn token_decimals(&self, token: Address) -> u8 {
        if token == self.token0 {
            self.decimals0
        } else if token == self.token1 {
            self.decimals1
        } else {
            0
        }
    }

    fn outflow_cap(&self, token: Address) -> U256 {
        if token == self.token0 {
            self.outflow_cap_token0
        } else if token == self.token1 {
            self.outflow_cap_token1
        } else {
            U256::ZERO
        }
    }

    /// 时效性判定（给定 now 秒，便于测试）。
    ///
    /// 必须是给「下一个块」的 Titan 快照，并且该 slot 还没过去：
    /// - `block_tag == (target | 1<<32)`，target 来自 processed_head + 1
    /// - `update_timestamp == 1606824023 + 12*quote_slot`
    /// - `now < 1606824023 + 12*(quote_slot+1)`（missed slot 兜底）
    pub fn lane_is_fresh_at(&self, now_secs: u64) -> bool {
        let Some(slot) = self.quote_slot else {
            return false;
        };
        let Some(target) = self.quote_target_block() else {
            return false;
        };
        if target >= (1u64 << 32) {
            return false;
        }
        if self.block_tag != (target | STELAXIS_BLOCK_TAG_FLAG) {
            return false;
        }
        if self.update_timestamp != stelaxis_block_time(slot) {
            return false;
        }
        if self.anchor == 0 || self.price_scale == 0 || self.size_unit == 0 {
            return false;
        }
        if now_secs >= stelaxis_slot_deadline(slot) {
            return false;
        }
        true
    }

    /// 当前时刻是否新鲜。StateSpace 的 `realtime_head` 一推进，旧 quote 自动失效。
    pub fn lane_is_fresh(&self) -> bool {
        self.lane_is_fresh_at(unix_now())
    }

    /// 本地对齐 `venue.isActive(tokenIn, tokenOut)`：
    /// venue 侧是 `!paused && oracle.isActive(...)`，oracle 侧要求本书当前块
    /// active（即上面 freshness gate 的条件）。不能只看 paused。
    pub fn is_active_at(&self, now_secs: u64) -> bool {
        !self.paused && self.lane_is_fresh_at(now_secs)
    }

    pub fn is_active(&self) -> bool {
        self.is_active_at(unix_now())
    }

    /// 仅当「报价目标块 == used 所属块」时，同块已用数量才生效（链上条件为
    /// `aux.block == block.number`；next-block quote 必须为 0）。
    fn same_block_used_for(&self, zero_for_one: bool) -> U256 {
        if self.same_block_used_block != 0
            && self.quote_target_block() == Some(self.same_block_used_block)
        {
            if zero_for_one {
                self.same_block_sell_used
            } else {
                self.same_block_buy_used
            }
        } else {
            U256::ZERO
        }
    }

    /// Fermi 同款：从 Swapped 事件（或 simulate_swap_mut）记录同块已用量。
    fn record_same_block_usage(&mut self, block: u64, zero_for_one: bool, token0_amount: U256) {
        if self.same_block_used_block != block {
            self.same_block_used_block = block;
            self.same_block_sell_used = U256::ZERO;
            self.same_block_buy_used = U256::ZERO;
        }
        if zero_for_one {
            self.same_block_sell_used = self.same_block_sell_used.saturating_add(token0_amount);
        } else {
            self.same_block_buy_used = self.same_block_buy_used.saturating_add(token0_amount);
        }
    }

    /// 给定 token 方向做 exact-in 报价（纯数学，不含 freshness / cap 检查）。
    fn quote_exact_in_direction(&self, zero_for_one: bool, amount_in: U256) -> Option<U256> {
        if amount_in.is_zero() || self.price_scale == 0 || self.size_unit == 0 {
            return None;
        }
        let scale = U256::from(10u8).pow(U256::from(self.decimals0));
        let a = U256::from(self.price_scale);
        let b = U256::from(self.size_unit);
        let mut used = self.same_block_used_for(zero_for_one);

        if zero_for_one {
            let mut rem = amount_in;
            let mut out = U256::ZERO;
            for lvl in &self.sell_levels {
                if lvl.size == 0 {
                    break;
                }
                let price = U256::from(self.anchor)
                    .checked_sub(U256::from(lvl.discount))?
                    .checked_mul(a)?;
                let mut cap = U256::from(lvl.size).checked_mul(b)?;
                if !used.is_zero() {
                    if used >= cap {
                        used = used.checked_sub(cap)?;
                        continue;
                    }
                    cap = cap.checked_sub(used)?;
                    used = U256::ZERO;
                }
                let take = rem.min(cap);
                out = out.checked_add(take.checked_mul(price)?.checked_div(scale)?)?;
                rem = rem.checked_sub(take)?;
                if rem.is_zero() {
                    return Some(out);
                }
            }
            None
        } else {
            let mut rem = amount_in;
            let mut out = U256::ZERO;
            for lvl in &self.buy_levels {
                if lvl.size == 0 {
                    break;
                }
                let price = U256::from(self.anchor)
                    .checked_add(U256::from(lvl.discount))?
                    .checked_mul(a)?;
                if price.is_zero() {
                    return None;
                }
                let mut cap_out = U256::from(lvl.size).checked_mul(b)?;
                if !used.is_zero() {
                    if used >= cap_out {
                        used = used.checked_sub(cap_out)?;
                        continue;
                    }
                    cap_out = cap_out.checked_sub(used)?;
                    used = U256::ZERO;
                }
                let cost = cap_out.checked_mul(price)?.checked_div(scale)?;
                if cost.is_zero() {
                    return None;
                }
                if rem >= cost {
                    out = out.checked_add(cap_out)?;
                    rem = rem.checked_sub(cost)?;
                    if rem.is_zero() {
                        return Some(out);
                    }
                } else {
                    return out.checked_add(rem.checked_mul(scale)?.checked_div(price)?);
                }
            }
            None
        }
    }

    /// 给定 token 方向做 exact-out 报价（纯数学，不含 freshness / cap 检查）。
    fn quote_exact_out_direction(&self, zero_for_one: bool, amount_out: U256) -> Option<U256> {
        if amount_out.is_zero() || self.price_scale == 0 || self.size_unit == 0 {
            return None;
        }
        let scale = U256::from(10u8).pow(U256::from(self.decimals0));
        let a = U256::from(self.price_scale);
        let b = U256::from(self.size_unit);
        let mut used = self.same_block_used_for(zero_for_one);

        if zero_for_one {
            let mut rem = amount_out;
            let mut input = U256::ZERO;
            for lvl in &self.sell_levels {
                if lvl.size == 0 {
                    break;
                }
                let price = U256::from(self.anchor)
                    .checked_sub(U256::from(lvl.discount))?
                    .checked_mul(a)?;
                if price.is_zero() {
                    return None;
                }
                let mut size0 = U256::from(lvl.size).checked_mul(b)?;
                if !used.is_zero() {
                    if used >= size0 {
                        used = used.checked_sub(size0)?;
                        continue;
                    }
                    size0 = size0.checked_sub(used)?;
                    used = U256::ZERO;
                }
                let cap_out = size0.checked_mul(price)?.checked_div(scale)?;
                if rem <= cap_out {
                    let need = ceil_div(rem.checked_mul(scale)?, price)?;
                    return input.checked_add(need);
                }
                rem = rem.checked_sub(cap_out)?;
                input = input.checked_add(size0)?;
            }
            None
        } else {
            let mut rem = amount_out;
            let mut input = U256::ZERO;
            for lvl in &self.buy_levels {
                if lvl.size == 0 {
                    break;
                }
                let price = U256::from(self.anchor)
                    .checked_add(U256::from(lvl.discount))?
                    .checked_mul(a)?;
                let mut cap_out = U256::from(lvl.size).checked_mul(b)?;
                if !used.is_zero() {
                    if used >= cap_out {
                        used = used.checked_sub(cap_out)?;
                        continue;
                    }
                    cap_out = cap_out.checked_sub(used)?;
                    used = U256::ZERO;
                }
                if rem <= cap_out {
                    let need = ceil_div(rem.checked_mul(price)?, scale)?;
                    return input.checked_add(need);
                }
                rem = rem.checked_sub(cap_out)?;
                input = input.checked_add(ceil_div(cap_out.checked_mul(price)?, scale)?)?;
            }
            None
        }
    }

    fn cap_allows(&self, token_out: Address, amount_out: U256) -> bool {
        let cap = self.outflow_cap(token_out);
        !cap.is_zero() && amount_out <= cap
    }

    /// exact-in 对外入口（含 cap 检查，不含 freshness）。
    pub fn quote_exact_in(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        let out = self.quote_exact_in_direction(token_in == self.token0, amount_in)?;
        self.cap_allows(token_out, out).then_some(out)
    }

    /// exact-out 对外入口（含 cap 检查，不含 freshness）。
    pub fn quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if !self.cap_allows(token_out, amount_out) {
            return None;
        }
        self.quote_exact_out_direction(token_in == self.token0, amount_out)
    }
}

impl Default for StelaxisPropPool {
    fn default() -> Self {
        Self::new(STELAXIS_VENUE_ADDRESS, Address::ZERO, Address::ZERO)
    }
}

fn ceil_div(n: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    if n.is_zero() {
        return Some(U256::ZERO);
    }
    Some(
        n.checked_sub(U256::from(1u8))?
            .checked_div(d)?
            .checked_add(U256::from(1u8))?,
    )
}

impl StelaxisPropPool {
    /// `calculate_price` 的可注入墙钟版本（测试用）；返回 anchor 参考价，
    /// 不是首档可成交价。
    pub fn calculate_price_at(
        &self,
        base_token: Address,
        quote_token: Address,
        now_secs: u64,
    ) -> Result<f64, AMMError> {
        if !self.is_token(base_token) || !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if base_token == quote_token {
            return Ok(1.0);
        }
        if self.paused {
            return Err(AMMError::Msg("stelaxis: paused".to_string()));
        }
        if !self.lane_is_fresh_at(now_secs) {
            return Err(AMMError::Msg("stelaxis: stale lane".to_string()));
        }
        // `calculate_price` 是参考价（anchor），不是首档可成交价。Fermi 的
        // calculate_price 同样返回 lane fair price；真正的滑点/档位由
        // simulate_swap 的阶梯计算处理。首档价可用 quote_exact_in 得到。
        let a = self.price_scale as f64;
        let scale = 10f64.powi(self.decimals0 as i32);
        let price_raw = self.anchor as f64 * a / scale;
        if !price_raw.is_finite() || price_raw <= 0.0 {
            return Ok(0.0);
        }
        let human0_in_1 = price_raw * 10f64.powi(self.decimals0 as i32 - self.decimals1 as i32);
        let out = if base_token == self.token0 {
            human0_in_1
        } else {
            1.0 / human0_in_1
        };
        if out.is_finite() {
            Ok(out)
        } else {
            Ok(0.0)
        }
    }

    /// Periodic reconcile owns only the two venue outflow caps. Titan lane,
    /// event-owned paused state, same-block used and deployment metadata are
    /// intentionally not refreshed here.
    pub fn merge_reconcile_caps(&mut self, caps: [U256; 2], snapshot_block: u64) -> bool {
        if snapshot_block < self.metadata_snapshot_block {
            return false;
        }
        let mut changed = false;
        if self.outflow_cap_token0 != caps[0] || self.outflow_cap_token1 != caps[1] {
            self.outflow_cap_token0 = caps[0];
            self.outflow_cap_token1 = caps[1];
            changed = true;
        }
        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}

impl AutomatedMarketMaker for StelaxisPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![STELAXIS_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            STELAXIS_SWAPPED_EVENT,
            STELAXIS_PAUSED_EVENT,
            STELAXIS_UNPAUSED_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        // 报价状态源是 Titan lane 快照；Swapped 只作为成交信号，不改状态。
        // pause/unpause 事件由 venue 自身 emit（全局 topic 订阅已包含），
        // 需要立刻反映到本地的可报价判定里。
        if log.address() == self.venue {
            let topics = log.topics();
            if !topics.is_empty() {
                if topics[0] == STELAXIS_PAUSED_EVENT {
                    self.paused = true;
                } else if topics[0] == STELAXIS_UNPAUSED_EVENT {
                    self.paused = false;
                } else if topics[0] == STELAXIS_SWAPPED_EVENT && topics.len() >= 4 {
                    // Swapped(sender indexed, tokenIn indexed, tokenOut indexed)：
                    // data = amountIn | amountOut | recipient。记为同块已用 token0。
                    let data = log.data().data.as_ref();
                    if data.len() >= 64 {
                        let token_in = Address::from_word(topics[2]);
                        let token_out = Address::from_word(topics[3]);
                        if let Some(block) = log.block_number {
                            if token_in == self.token0 && token_out == self.token1 {
                                let amount_in = U256::from_be_slice(&data[..32]);
                                self.record_same_block_usage(block, true, amount_in);
                            } else if token_in == self.token1 && token_out == self.token0 {
                                let amount_out = U256::from_be_slice(&data[32..64]);
                                self.record_same_block_usage(block, false, amount_out);
                            }
                        }
                    }
                }
            }
        }
        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token0, self.token1]
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token)
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price_at(base_token, quote_token, unix_now())
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token)
    }
    fn has_sufficient_liquidity(&self) -> bool {
        self.is_active()
            && self.anchor != 0
            && self.sell_levels.iter().any(|l| l.size > 0)
            && self.buy_levels.iter().any(|l| l.size > 0)
    }

    fn simulate_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("stelaxis: stale lane".to_string()));
        }
        if self.paused {
            return Err(AMMError::Msg("stelaxis: paused".to_string()));
        }
        self.quote_exact_in(token_in, token_out, amount_in)
            .ok_or_else(|| AMMError::Msg("stelaxis: no quote for pair".to_string()))
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        // 与 Fermi 的 vault 账本更新同构：一次同块成交会占用随后 quote 的阶梯
        // 容量。用 quote_target_block 作为该成交所属块，下一次同块调用即可
        // 看到同一 used；链头推进后用 block 不再相等而自动失效。
        if let Some(block) = self.quote_target_block() {
            if token_in == self.token0 && token_out == self.token1 {
                self.record_same_block_usage(block, true, amount_in);
            } else if token_in == self.token1 && token_out == self.token0 {
                self.record_same_block_usage(block, false, out);
            }
        }
        Ok(out)
    }

    fn simulate_swap_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("stelaxis: stale lane".to_string()));
        }
        if self.paused {
            return Err(AMMError::Msg("stelaxis: paused".to_string()));
        }
        self.quote_exact_out(token_in, token_out, amount_out)
            .ok_or_else(|| AMMError::Msg("stelaxis: no quote for pair".to_string()))
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms = batch::init_batch::<N, P>(
            vec![crate::dispatch::amm::AMM::StelaxisPropPool(self)],
            block_number,
            provider,
        )
        .await?;
        match amms.pop() {
            Some(crate::dispatch::amm::AMM::StelaxisPropPool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg("stelaxis: init produced no pool".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_pool() -> StelaxisPropPool {
        let mut p = StelaxisPropPool::new(
            STELAXIS_VENUE_ADDRESS,
            alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
            alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
        );
        p.decimals0 = 18;
        p.decimals1 = 6;
        p.price_scale = 10_000;
        p.size_unit = 5 * 10u64.pow(16);
        p.anchor = 152_684;
        p.block_tag = STELAXIS_BLOCK_TAG_FLAG | 26_691_752;
        p.update_timestamp = 1_798_012_715;
        p.quote_slot = Some(15_932_391);
        p.sell_levels = [
            StelaxisLevel {
                discount: 68,
                size: 655,
            },
            StelaxisLevel {
                discount: 106,
                size: 2620,
            },
            StelaxisLevel {
                discount: 117,
                size: 1310,
            },
            StelaxisLevel {
                discount: 129,
                size: 655,
            },
            StelaxisLevel::default(),
        ];
        p.buy_levels = [
            StelaxisLevel {
                discount: 67,
                size: 262,
            },
            StelaxisLevel {
                discount: 106,
                size: 393,
            },
            StelaxisLevel {
                discount: 148,
                size: 2620,
            },
            StelaxisLevel {
                discount: 159,
                size: 1310,
            },
            StelaxisLevel {
                discount: 182,
                size: 655,
            },
        ];
        p.outflow_cap_token0 = U256::from(270u64) * U256::from(10u64).pow(U256::from(18u8));
        p.outflow_cap_token1 = U256::from(400_000u64) * U256::from(10u64).pow(U256::from(6u8));
        p
    }

    #[test]
    fn exact_in_matches_chain_samples() {
        let p = snapshot_pool();
        let weth = p.token0;
        let usdc = p.token1;
        for (amt, out) in [
            (10u128.pow(14), 152_616u128),
            (10u128.pow(18), 1_526_160_000),
            (33 * 10u128.pow(18), 50_363_185_000),
            (50 * 10u128.pow(18), 76_301_445_000),
            (100 * 10u128.pow(18), 152_590_445_000),
            (200 * 10u128.pow(18), 305_164_457_500),
        ] {
            assert_eq!(
                p.quote_exact_in(weth, usdc, U256::from(amt)),
                Some(U256::from(out)),
                "exact-in WETH->USDC amount={amt}"
            );
        }
    }

    #[test]
    fn exact_in_reverse_matches_chain_samples() {
        let p = snapshot_pool();
        let usdc = p.token1;
        let weth = p.token0;
        assert_eq!(
            p.quote_exact_in(usdc, weth, U256::from(10u128.pow(6))),
            Some(U256::from(654_660_198_623_904u128))
        );
        assert_eq!(
            p.quote_exact_in(usdc, weth, U256::from(5 * 10u128.pow(10))),
            Some(U256::from(32_727_998_560_115_190_784u128))
        );
    }

    #[test]
    fn exact_out_matches_chain_samples() {
        let p = snapshot_pool();
        let weth = p.token0;
        let usdc = p.token1;
        assert_eq!(
            p.quote_exact_out(weth, usdc, U256::from(1_000_000_000u128)),
            Some(U256::from(655_239_293_389_946_009u128))
        );
    }

    #[test]
    fn fresh_requires_next_block_and_live_slot() {
        let now = STELAXIS_BEACON_GENESIS_TS + 12 * 15_932_391;
        let mut p = snapshot_pool();
        let head = Arc::new(AtomicU64::new(26_691_751));
        p.attach_processed_head(head.clone());
        // processed_head = 26691751 → target = 26691752，匹配 block_tag。
        assert!(p.lane_is_fresh_at(now));
        // 链头推进后旧快照立刻 stale（共享 atomic 不需要重绑）。
        head.store(26_691_752, Ordering::Relaxed);
        assert!(!p.lane_is_fresh_at(now));
        // slot 结束后 stale（即使 head 没动，missed slot 兜底）。
        let mut r = snapshot_pool();
        r.attach_processed_head(Arc::new(AtomicU64::new(26_691_751)));
        assert!(!r.lane_is_fresh_at(stelaxis_slot_deadline(15_932_391)));
    }

    #[test]
    fn paused_makes_is_active_false() {
        let now = STELAXIS_BEACON_GENESIS_TS + 12 * 15_932_391;
        let mut p = snapshot_pool();
        p.attach_processed_head(Arc::new(AtomicU64::new(26_691_751)));
        assert!(p.is_active_at(now));
        p.paused = true;
        assert!(!p.is_active_at(now));
        // quote 纯数学函数与链上 quote view 一样不查 paused（只有 swap 才 whenNotPaused）。
        let weth = p.token0;
        assert!(p
            .quote_exact_in(weth, p.token1, U256::from(10u128.pow(18)))
            .is_some());
        p.paused = false;
        assert!(p.is_active_at(now));
    }

    #[test]
    fn pause_and_unpause_events_update_local_state() {
        let mut p = snapshot_pool();
        let make_log = |address, topic| Log {
            inner: alloy::primitives::Log {
                address,
                data: alloy::primitives::LogData::new_unchecked(
                    vec![topic],
                    alloy::primitives::Bytes::new(),
                ),
            },
            ..Default::default()
        };
        p.sync(&make_log(p.venue, STELAXIS_PAUSED_EVENT)).unwrap();
        assert!(p.paused);
        p.sync(&make_log(p.venue, STELAXIS_UNPAUSED_EVENT)).unwrap();
        assert!(!p.paused);
    }

    fn used_lane4_pool() -> StelaxisPropPool {
        let usdc = alloy::primitives::address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let usdt = alloy::primitives::address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
        let mut p = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, usdc, usdt);
        p.decimals0 = 6;
        p.decimals1 = 6;
        p.price_scale = 1;
        p.size_unit = 100_000_000;
        p.anchor = 1_000_936;
        p.block_tag = STELAXIS_BLOCK_TAG_FLAG | 26_693_139;
        p.update_timestamp = 1_798_029_491;
        p.sell_levels = [
            StelaxisLevel {
                discount: 5,
                size: 299,
            },
            StelaxisLevel {
                discount: 9,
                size: 199,
            },
            StelaxisLevel {
                discount: 11,
                size: 499,
            },
            StelaxisLevel {
                discount: 16,
                size: 2997,
            },
            StelaxisLevel::default(),
        ];
        p.buy_levels = [
            StelaxisLevel {
                discount: 6,
                size: 299,
            },
            StelaxisLevel {
                discount: 13,
                size: 199,
            },
            StelaxisLevel {
                discount: 16,
                size: 499,
            },
            StelaxisLevel {
                discount: 21,
                size: 2997,
            },
            StelaxisLevel::default(),
        ];
        p.outflow_cap_token0 = U256::MAX;
        p.outflow_cap_token1 = U256::MAX;
        p.observe_target_block(26_693_139);
        p
    }

    #[test]
    fn same_block_used_deducts_front_of_ladder() {
        let mut p = used_lane4_pool();
        let usdc = p.token0;
        let usdt = p.token1;
        let amt = U256::from(99_850_000_000u128);
        assert_eq!(
            p.quote_exact_in(usdc, usdt, amt),
            Some(U256::from(99_942_579_700u128))
        );
        p.same_block_used_block = 26_693_139;
        p.same_block_sell_used = U256::from(10_000_000_000u128);
        assert_eq!(
            p.quote_exact_in(usdc, usdt, amt),
            Some(U256::from(99_942_469_700u128))
        );

        let mut q = used_lane4_pool();
        q.same_block_used_block = 26_693_139;
        q.same_block_buy_used = U256::from(10_000_000_000u128);
        assert_eq!(
            q.quote_exact_in(usdt, usdc, amt),
            Some(U256::from(99_755_241_433u128))
        );

        // used 只对同一 quote 目标块生效。
        p.observe_target_block(26_693_140);
        q.observe_target_block(26_693_140);
        assert_eq!(
            p.quote_exact_in(usdc, usdt, amt),
            Some(U256::from(99_942_579_700u128))
        );
        assert_eq!(
            q.quote_exact_in(usdt, usdc, amt),
            Some(U256::from(99_755_391_290u128))
        );
    }

    fn address_topic(a: Address) -> B256 {
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(a.as_slice());
        B256::from(w)
    }

    fn swapped_log(
        block: u64,
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        amount_out: u128,
    ) -> Log {
        let topics = vec![
            STELAXIS_SWAPPED_EVENT,
            address_topic(Address::ZERO),
            address_topic(token_in),
            address_topic(token_out),
        ];
        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&U256::from(amount_in).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(amount_out).to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]);
        Log {
            inner: alloy::primitives::Log {
                address: STELAXIS_VENUE_ADDRESS,
                data: alloy::primitives::LogData::new_unchecked(topics, data.into()),
            },
            block_number: Some(block),
            ..Default::default()
        }
    }

    #[test]
    fn swapped_events_maintain_same_block_used() {
        let mut p = used_lane4_pool();
        let usdc = p.token0;
        let usdt = p.token1;
        p.sync(&swapped_log(
            26_693_139,
            usdc,
            usdt,
            10_000_000_000,
            10_009_310_000,
        ))
        .unwrap();
        assert_eq!(p.same_block_used_block, 26_693_139);
        assert_eq!(p.same_block_sell_used, U256::from(10_000_000_000u128));
        // 同块反向成交：记的是 token0 的 amountOut，不清掉 sell 侧 used。
        p.sync(&swapped_log(
            26_693_139,
            usdt,
            usdc,
            5_000_000_000,
            1_000_000_000,
        ))
        .unwrap();
        assert_eq!(p.same_block_sell_used, U256::from(10_000_000_000u128));
        assert_eq!(p.same_block_buy_used, U256::from(1_000_000_000u128));
        // 新块第一条 swap：两边都重置。
        p.sync(&swapped_log(26_693_140, usdc, usdt, 123, 456))
            .unwrap();
        assert_eq!(p.same_block_used_block, 26_693_140);
        assert_eq!(p.same_block_sell_used, U256::from(123u32));
        assert_eq!(p.same_block_buy_used, U256::ZERO);
    }

    #[test]
    fn calculate_price_uses_anchor_reference_price() {
        let now = STELAXIS_BEACON_GENESIS_TS + 12 * 15_932_391;
        let mut p = snapshot_pool();
        p.attach_processed_head(Arc::new(AtomicU64::new(26_691_751)));
        // anchor=152684, a=10000, c=18, d0=18,d1=6 → 1526.84 USDC / WETH
        // （不是首档 discount 后的 1526.16）
        let px = p.calculate_price_at(p.token0, p.token1, now).unwrap();
        assert!((px - 1526.84).abs() < 1e-9, "px={px}");
        let inv = p.calculate_price_at(p.token1, p.token0, now).unwrap();
        assert!((inv - 1.0 / 1526.84).abs() < 1e-12, "inv={inv}");
    }
}
