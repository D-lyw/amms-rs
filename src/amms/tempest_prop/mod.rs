//! # Tempest propAMM（Ethereum 主网）
//!
//! 一个 pair 一条 lane，lane 由 oracle/PrioUpdateRegistry 的两个 storage word
//! 组成，报价 state 由 Titan v2 stateOverride 提供。协议与对拍细节见
//! `docs/tempest_prop/protocol.md`。
//!
//! 本地报价公式与链上 `quote` 对拍；`quote` 依赖 msg.sender：allowedTaker
//! 返回 out0，其他 caller 返回 floor(out0*999/1000)（已在真实 swap + anvil fork
//! 上确认）。`TempestPropPool::taker_is_allowed` 选择要模拟的 caller 档位。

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

use crate::amms::{
    amm::{AutomatedMarketMaker, SyncAction},
    error::AMMError,
    vault_delta_ledger::{signed_amount, VaultDeltaLedger, VaultLedgerApply},
};

pub mod batch;
pub mod factory;
pub mod titan;
pub mod types;

pub use types::{
    decode_tempest_fill_word, decode_tempest_lane, encode_tempest_fill_word, tempest_block_time,
    tempest_lane_slot, tempest_virtual_address, ITempestVenue, TempestBand, TempestLaneState,
    TEMPEST_BEACON_GENESIS_TS, TEMPEST_CHAIN_ID, TEMPEST_CREATION_BLOCK, TEMPEST_NUM_BANDS,
    TEMPEST_OPEN_TAKER_ACCESS_EVENT, TEMPEST_ORACLE_ADDRESS, TEMPEST_PAUSED_EVENT,
    TEMPEST_ROUTER_ADDRESS, TEMPEST_SWAPPED_EVENT, TEMPEST_UNPAUSED_EVENT, TEMPEST_UPGRADED_EVENT,
    TEMPEST_VAULT_ADDRESS, TEMPEST_VENUE_ADDRESS,
};

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Tempest per-pair pool (one lane).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempestPropPool {
    pub venue: Address,
    pub vault: Address,
    /// PrioUpdateRegistry (also `venue.oracle()`).
    pub oracle: Address,
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// `laneFor(token0, token1)` (direction independent 256-bit hash).
    pub lane_index: U256,
    /// M = mantissa × 10^exponent (same scale as the contract's quote trace).
    pub mid_scaled: U256,
    #[serde(default)]
    pub num_bands: u8,
    pub bands: [TempestBand; TEMPEST_NUM_BANDS],
    /// lane updateTimestamp (uint32 in slot0 high bytes).
    pub lane_update_ts: u64,
    /// Beacon slot from the Titan snapshot that produced the lane.
    #[serde(default)]
    pub lane_slot: Option<u64>,
    /// Execution block covered by the Titan snapshot.
    #[serde(default)]
    pub lane_block: Option<u64>,
    /// Titan v2 per-pair pairSequences.
    pub pair_sequence: U256,
    pub paused: bool,
    #[serde(default)]
    pub open_taker_access: bool,
    /// Whether the simulated caller is Tempest `allowedTaker` (gets the
    /// higher, pre-0.999 quote). This is caller state: set it from the code
    /// using the taker address (the default is the public non-allowed quote).
    #[serde(default)]
    pub taker_is_allowed: bool,
    /// Whether the simulated caller is in the blacklist (`blockedTaker`):
    /// blocked callers revert even when `open_taker_access` is true.
    #[serde(default)]
    pub taker_is_blocked: bool,
    /// vault token balances (cached; updated by Swapped events and init).
    pub vault_balance0: U256,
    pub vault_balance1: U256,
    /// 最近一次以 `balanceOf(vault)` 快照覆盖余额的块；快照块 S 已包含
    /// `block <= S` 的 Swapped 结算，迟到的同块日志不能再叠加余额。
    #[serde(default)]
    pub vault_snapshot_block: u64,
    /// vault 余额的 checkpoint + redo 账本。
    #[serde(default)]
    pub vault_ledger: VaultDeltaLedger,
    /// Cumulative token0 amount filled in the current block on this lane,
    /// already decoded from laneFill (direction 0: token0->token1).
    #[serde(default)]
    pub lane_fill0: U256,
    /// Same for token1->token0; measured in token0 output (pre taker fee).
    #[serde(default)]
    pub lane_fill1: U256,
    /// Block those two lane-fill starts belong to. Only valid when equal to
    /// `lane_block` (i.e. the Titan quote target block).
    #[serde(default)]
    pub lane_fill_block: Option<u64>,
    pub virtual_address: Address,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl TempestPropPool {
    /// Production loader: only the venue and token pair are fixed here.
    pub fn new(venue: Address, token_a: Address, token_b: Address) -> Self {
        let (token0, token1) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        Self {
            venue,
            vault: TEMPEST_VAULT_ADDRESS,
            oracle: TEMPEST_ORACLE_ADDRESS,
            token0,
            token1,
            decimals0: 0,
            decimals1: 0,
            lane_index: U256::ZERO,
            mid_scaled: U256::ZERO,
            num_bands: 0,
            bands: [TempestBand::default(); TEMPEST_NUM_BANDS],
            lane_update_ts: 0,
            lane_slot: None,
            lane_block: None,
            pair_sequence: U256::ZERO,
            paused: false,
            open_taker_access: false,
            taker_is_allowed: false,
            taker_is_blocked: false,
            vault_balance0: U256::ZERO,
            vault_balance1: U256::ZERO,
            vault_snapshot_block: 0,
            vault_ledger: VaultDeltaLedger::new(),
            lane_fill0: U256::ZERO,
            lane_fill1: U256::ZERO,
            lane_fill_block: None,
            virtual_address: tempest_virtual_address(venue, token0, token1),
            chain_id: TEMPEST_CHAIN_ID,
            created_block: 0,
            last_synced_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address = tempest_virtual_address(self.venue, self.token0, self.token1);
    }

    /// Maintenance/init full field refresh. Keeps a live Titan lane when the
    /// lane identity is unchanged; otherwise chain lane data is bootstrap only.
    /// Vault balances use the shared ledger rebase rule.
    pub fn apply_chain_refresh(&mut self, refreshed: &TempestPropPool) -> bool {
        if refreshed.vault_snapshot_block < self.vault_snapshot_block {
            return false;
        }
        let identity_changed =
            self.oracle != refreshed.oracle || self.lane_index != refreshed.lane_index;
        let has_live_lane = self.lane_slot.is_some() && self.lane_block.is_some();
        let mut changed = false;

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        assign_if_changed!(vault);
        assign_if_changed!(oracle);
        assign_if_changed!(lane_index);
        assign_if_changed!(decimals0);
        assign_if_changed!(decimals1);
        assign_if_changed!(paused);
        assign_if_changed!(open_taker_access);
        changed |= self.rebase_vault(
            refreshed.vault_snapshot_block,
            refreshed.vault_balance0,
            refreshed.vault_balance1,
        );
        // A applied chain snapshot is also a block-level local watermark; it
        // prevents an older full-pool maintenance rebuild from replacing a
        // newer field-level refresh.
        self.last_synced_block = self.last_synced_block.max(refreshed.vault_snapshot_block);
        self.refresh_virtual_address();

        if identity_changed || !has_live_lane {
            assign_if_changed!(mid_scaled);
            assign_if_changed!(num_bands);
            assign_if_changed!(bands);
            assign_if_changed!(lane_update_ts);
            if self.lane_slot.is_some() || self.lane_block.is_some() {
                changed = true;
            }
            self.lane_slot = None;
            self.lane_block = None;
            if self.lane_fill0 != U256::ZERO || self.lane_fill1 != U256::ZERO {
                changed = true;
            }
            self.lane_fill0 = U256::ZERO;
            self.lane_fill1 = U256::ZERO;
            self.lane_fill_block = None;
            if identity_changed {
                if self.pair_sequence != U256::ZERO {
                    changed = true;
                }
                self.pair_sequence = U256::ZERO;
            }
        }
        changed
    }

    /// Periodic reconcile owns only the cumulative vault balance. Titan lane,
    /// event-owned paused/open_taker/lane_fill and deployment metadata are
    /// intentionally not touched here.
    pub fn merge_reconcile_snapshot(
        &mut self,
        refreshed: &TempestPropPool,
        snapshot_block: u64,
    ) -> bool {
        self.rebase_vault(
            snapshot_block,
            refreshed.vault_balance0,
            refreshed.vault_balance1,
        )
    }

    /// Narrow periodic-reconcile entry point: callers may fetch only the two
    /// `balanceOf(vault)` values at the pinned block.
    pub fn merge_reconcile_vault(
        &mut self,
        vault_balance0: U256,
        vault_balance1: U256,
        snapshot_block: u64,
    ) -> bool {
        self.rebase_vault(snapshot_block, vault_balance0, vault_balance1)
    }

    fn rebase_vault(&mut self, snapshot_block: u64, snap0: U256, snap1: U256) -> bool {
        if snapshot_block == 0 || snapshot_block < self.vault_snapshot_block {
            return false;
        }
        if !self.vault_ledger.is_anchored() {
            if self.vault_snapshot_block == 0 {
                let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
                if matches!(
                    apply,
                    VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
                ) {
                    self.vault_snapshot_block = self.vault_snapshot_block.max(snapshot_block);
                    return false;
                }
                let (bal0, bal1) = self.vault_ledger.current();
                let mut changed = false;
                if self.vault_balance0 != bal0 {
                    self.vault_balance0 = bal0;
                    changed = true;
                }
                if self.vault_balance1 != bal1 {
                    self.vault_balance1 = bal1;
                    changed = true;
                }
                self.vault_snapshot_block = self.vault_ledger.anchor_block();
                return changed;
            }
            let anchor_block = self.vault_snapshot_block.max(snapshot_block);
            self.vault_ledger.anchor_current(
                anchor_block,
                self.vault_balance0,
                self.vault_balance1,
            );
            self.vault_snapshot_block = anchor_block;
            return false;
        }
        let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
        if matches!(
            apply,
            VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
        ) {
            return false;
        }
        let (bal0, bal1) = self.vault_ledger.current();
        let mut changed = false;
        if self.vault_balance0 != bal0 {
            self.vault_balance0 = bal0;
            changed = true;
        }
        if self.vault_balance1 != bal1 {
            self.vault_balance1 = bal1;
            changed = true;
        }
        self.vault_snapshot_block = self.vault_ledger.anchor_block();
        changed
    }

    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    /// StateSpace mode: processed_head + 1; test/tool mode: explicit target.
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

    pub fn vault_balance(&self, token: Address) -> U256 {
        if token == self.token0 {
            self.vault_balance0
        } else if token == self.token1 {
            self.vault_balance1
        } else {
            U256::ZERO
        }
    }

    /// Lane is usable for `quote_target_block` and inside Tempest's time window.
    pub fn lane_is_fresh_at(&self, now_secs: u64) -> bool {
        let Some(slot) = self.lane_slot else {
            return false;
        };
        let Some(lane_block) = self.lane_block else {
            return false;
        };
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            if processed == 0 || lane_block <= processed {
                return false;
            }
        } else {
            let Some(target) = self.quote_target_block() else {
                return false;
            };
            if lane_block != target {
                return false;
            }
        }
        let target_time = tempest_block_time(slot);
        if self.lane_update_ts < target_time.saturating_sub(3)
            || self.lane_update_ts > target_time.saturating_add(12)
        {
            return false;
        }
        // Avoid stale lanes when the head is stuck but wall clock has moved on.
        if now_secs > target_time.saturating_add(12) {
            return false;
        }
        self.mid_scaled != U256::ZERO && self.bands[0].limit != U256::ZERO
    }

    pub fn lane_is_fresh(&self) -> bool {
        self.lane_is_fresh_at(unix_now())
    }

    pub fn is_active_at(&self, now_secs: u64) -> bool {
        !self.paused && self.lane_is_fresh_at(now_secs)
    }

    pub fn is_active(&self) -> bool {
        self.is_active_at(unix_now())
    }

    fn band_price_bid(&self, band: &TempestBand) -> Option<U256> {
        let one_m = U256::from(1_000_000u64);
        let factor = one_m.checked_sub(U256::from(band.spread))?;
        self.mid_scaled.checked_mul(factor)?.checked_div(one_m)
    }

    fn band_price_ask(&self, band: &TempestBand) -> Option<U256> {
        let one_m = U256::from(1_000_000u64);
        let factor = one_m.checked_add(U256::from(band.spread))?;
        self.mid_scaled.checked_mul(factor)?.checked_div(one_m)
    }

    fn active_bands(&self) -> &[TempestBand] {
        &self.bands[..usize::from(self.num_bands).min(TEMPEST_NUM_BANDS)]
    }

    fn last_band_limit(&self) -> Option<U256> {
        self.active_bands().last().map(|b| b.limit)
    }

    fn haircut(out: U256) -> Option<U256> {
        out.checked_mul(U256::from(999u64))?
            .checked_div(U256::from(1000u64))
    }

    fn current_fill_start(&self, zero_for_one: bool) -> U256 {
        if self.lane_block.is_some() && self.lane_fill_block == self.lane_block {
            if zero_for_one {
                self.lane_fill0
            } else {
                self.lane_fill1
            }
        } else {
            U256::ZERO
        }
    }

    /// Add the token0 quantity consumed by a successful same-block fill.
    /// The contract encodes the running total as (ceil(mantissa), decimal exp)
    /// and adds onto the previously decoded (rounded-up) value, not the exact
    /// raw sum; block 26698264's 4 fills uniquely matched that rounding.
    fn advance_lane_fill(&mut self, zero_for_one: bool, token0_consumed: U256) {
        if self.lane_block.is_none() {
            return;
        }
        if self.lane_fill_block != self.lane_block {
            self.lane_fill0 = U256::ZERO;
            self.lane_fill1 = U256::ZERO;
            self.lane_fill_block = self.lane_block;
        }
        let current = if zero_for_one {
            self.lane_fill0
        } else {
            self.lane_fill1
        };
        let total = current.saturating_add(token0_consumed);
        if let Some(field) = encode_tempest_fill_word(total) {
            let decoded = decode_tempest_fill_word(field);
            if zero_for_one {
                self.lane_fill0 = decoded
            } else {
                self.lane_fill1 = decoded
            }
        }
    }

    /// Pure bid exact-in (token0 -> token1) with laneFill start offset.
    /// `start` is the token0 amount already consumed in this block.
    fn bid_exact_in_pre_with_start(&self, amount_in: U256, start: U256) -> Option<U256> {
        if amount_in.is_zero() {
            return None;
        }
        let end = start.checked_add(amount_in)?;
        let last = self.last_band_limit()?;
        if end > last {
            return None;
        }
        let mut prev = U256::ZERO;
        let mut out_pre = U256::ZERO;
        for band in self.active_bands() {
            let limit = band.limit;
            if limit <= prev {
                return None;
            }
            if start >= limit {
                prev = limit;
                continue;
            }
            let lo = if start > prev { start } else { prev };
            let hi = if end < limit { end } else { limit };
            if hi > lo {
                let take = hi.checked_sub(lo)?;
                let price = self.band_price_bid(band)?;
                out_pre = out_pre.checked_add(
                    take.checked_mul(price)?
                        .checked_div(U256::from(10u64).pow(U256::from(18u8)))?,
                )?;
            }
            if end <= limit {
                return Some(out_pre);
            }
            prev = limit;
        }
        None
    }

    /// Pure ask exact-in (token1 -> token0) with laneFill start offset.
    ///
    /// The contract's full-band endpoint subtracts 1 from capacity only when
    /// the band starts at its own left boundary (pos == prev). Starting inside
    /// a band due to laneFill gets the remaining `limit - pos` units instead.
    fn ask_exact_in_pre_with_start(&self, amount_in: U256, start: U256) -> Option<U256> {
        if amount_in.is_zero() {
            return None;
        }
        let mut prev = U256::ZERO;
        let mut pos = start;
        let mut remaining = amount_in;
        let mut out_pre = U256::ZERO;
        for band in self.active_bands() {
            let limit = band.limit;
            if limit <= prev {
                return None;
            }
            if pos >= limit {
                prev = limit;
                continue;
            }
            let cap = limit.checked_sub(pos)?;
            let price = self.band_price_ask(band)?;
            if price.is_zero() {
                return None;
            }
            let cost = cap
                .checked_mul(price)?
                .checked_div(U256::from(10u64).pow(U256::from(18u8)))?;
            if remaining >= cost {
                let credit = if pos == prev {
                    cap.checked_sub(U256::from(1u8))?
                } else {
                    cap
                };
                out_pre = out_pre.checked_add(credit)?;
                remaining = remaining.checked_sub(cost)?;
                pos = limit;
            } else {
                out_pre = out_pre.checked_add(
                    remaining
                        .checked_mul(U256::from(10u64).pow(U256::from(18u8)))?
                        .checked_div(price)?,
                )?;
                remaining = U256::ZERO;
                break;
            }
            prev = limit;
            if remaining.is_zero() {
                break;
            }
        }
        if remaining != U256::ZERO {
            return None;
        }
        Some(out_pre)
    }

    fn pre_for_exact_in(&self, token_in: Address, amount_in: U256) -> Option<U256> {
        let zero_for_one = token_in == self.token0;
        let start = self.current_fill_start(zero_for_one);
        if zero_for_one {
            self.bid_exact_in_pre_with_start(amount_in, start)
        } else {
            self.ask_exact_in_pre_with_start(amount_in, start)
        }
    }

    fn max_input_for_direction(&self, zero_for_one: bool, start: U256) -> U256 {
        if zero_for_one {
            let last = self.last_band_limit().unwrap_or(U256::ZERO);
            return last.checked_sub(start).unwrap_or(U256::ZERO);
        }
        let mut prev = U256::ZERO;
        let mut pos = start;
        let mut sum = U256::ZERO;
        for band in self.active_bands() {
            if band.limit <= prev {
                break;
            }
            if pos >= band.limit {
                prev = band.limit;
                continue;
            }
            if let Some(cap) = band.limit.checked_sub(pos) {
                if let Some(price) = self.band_price_ask(band) {
                    if let Some(cost) = cap
                        .checked_mul(price)
                        .and_then(|x| x.checked_div(U256::from(10u64).pow(U256::from(18u8))))
                    {
                        sum = sum.saturating_add(cost);
                    }
                }
            }
            pos = band.limit;
            prev = band.limit;
        }
        sum
    }

    /// Exact-in amount with an explicit taker-access tier.
    ///
    /// Verified on-chain: an allowlisted taker (`allowedTaker(msg.sender)==true`)
    /// gets the pre-discount band output; all other callers get `pre*999/1000`.
    /// The on-chain `quote` itself is also caller-dependent for the same reason.
    pub fn quote_exact_in_for_taker(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        taker_is_allowed: bool,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if amount_in.is_zero() || self.mid_scaled.is_zero() {
            return None;
        }
        let pre = self.pre_for_exact_in(token_in, amount_in)?;
        let out = if taker_is_allowed {
            pre
        } else {
            Self::haircut(pre)?
        };
        (out <= self.vault_balance(token_out)).then_some(out)
    }

    /// On-chain `quote()` shape for the configured taker tier (`taker_is_allowed`).
    pub fn quote_exact_in(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        self.quote_exact_in_for_taker(token_in, token_out, amount_in, self.taker_is_allowed)
    }

    /// quoteExactOut == minimal amountIn whose exact-in quote clears `amount_out`.
    pub fn quote_exact_out_for_taker(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
        taker_is_allowed: bool,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if amount_out.is_zero() || amount_out > self.vault_balance(token_out) {
            return None;
        }
        let zero_for_one = token_in == self.token0;
        let start = self.current_fill_start(zero_for_one);
        let max_ladder_in = self.max_input_for_direction(zero_for_one, start);
        if max_ladder_in.is_zero() {
            return None;
        }
        // A quote above the vault's tokenOut balance returns None (not a
        // "too small" quote). Find the largest input that still has a quote,
        // otherwise valid small exact-out targets would be rejected whenever
        // max ladder input exceeds vault inventory (live drift regression).
        let mut hi = max_ladder_in;
        if self
            .quote_exact_in_for_taker(token_in, token_out, hi, taker_is_allowed)
            .is_none()
        {
            if self
                .quote_exact_in_for_taker(token_in, token_out, U256::from(1u8), taker_is_allowed)
                .is_none()
            {
                return None;
            }
            let mut lo = U256::from(1u8);
            let mut h = max_ladder_in;
            while lo < h {
                let mid = (lo + h + U256::from(1u8)) / U256::from(2u8);
                if self
                    .quote_exact_in_for_taker(token_in, token_out, mid, taker_is_allowed)
                    .is_some()
                {
                    lo = mid;
                } else {
                    h = mid - U256::from(1u8);
                }
            }
            hi = lo;
        }
        if self.quote_exact_in_for_taker(token_in, token_out, hi, taker_is_allowed)? < amount_out {
            return None;
        }
        let mut lo = U256::from(1u8);
        while lo < hi {
            let mid = (lo + hi) / U256::from(2u8);
            match self.quote_exact_in_for_taker(token_in, token_out, mid, taker_is_allowed) {
                Some(o) if o >= amount_out => hi = mid,
                _ => lo = mid + U256::from(1u8),
            }
        }
        Some(lo)
    }

    pub fn quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<U256> {
        self.quote_exact_out_for_taker(token_in, token_out, amount_out, self.taker_is_allowed)
    }

    fn mid_raw_f64(&self) -> f64 {
        let s = self.mid_scaled.to_string();
        s.parse::<f64>().unwrap_or(0.0) / 1e18
    }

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
            return Err(AMMError::Msg("tempest: paused".to_string()));
        }
        if !self.lane_is_fresh_at(now_secs) {
            return Err(AMMError::Msg("tempest: stale lane".to_string()));
        }
        let raw = self.mid_raw_f64();
        if !raw.is_finite() || raw <= 0.0 {
            return Ok(0.0);
        }
        let human = raw * 10f64.powi(self.decimals0 as i32 - self.decimals1 as i32);
        let out = if base_token == self.token0 {
            human
        } else {
            1.0 / human
        };
        Ok(if out.is_finite() { out } else { 0.0 })
    }

    /// Tempest `_checkTaker` equivalent for the configured simulated caller.
    fn check_taker_gate(&self) -> Result<(), AMMError> {
        if self.taker_is_blocked {
            return Err(AMMError::Msg("tempest: taker is blocked".to_string()));
        }
        if !self.open_taker_access && !self.taker_is_allowed {
            return Err(AMMError::Msg("tempest: taker is not allowed".to_string()));
        }
        Ok(())
    }
}

impl Default for TempestPropPool {
    fn default() -> Self {
        Self::new(TEMPEST_VENUE_ADDRESS, Address::ZERO, Address::ZERO)
    }
}

impl AutomatedMarketMaker for TempestPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![TEMPEST_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            TEMPEST_SWAPPED_EVENT,
            TEMPEST_PAUSED_EVENT,
            TEMPEST_UNPAUSED_EVENT,
            TEMPEST_UPGRADED_EVENT,
            TEMPEST_OPEN_TAKER_ACCESS_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        if log.address() != self.venue {
            return Ok(SyncAction::None);
        }
        let topics = log.topics();
        if topics.is_empty() {
            return Ok(SyncAction::None);
        }
        if topics[0] == TEMPEST_PAUSED_EVENT {
            self.paused = true;
        } else if topics[0] == TEMPEST_UNPAUSED_EVENT {
            self.paused = false;
        } else if topics[0] == TEMPEST_OPEN_TAKER_ACCESS_EVENT {
            let data = log.data().data.as_ref();
            if data.len() >= 32 {
                self.open_taker_access = !U256::from_be_slice(&data[..32]).is_zero();
            }
        } else if topics[0] == TEMPEST_UPGRADED_EVENT {
            // Proxy implementation changed: force a full state refresh.
            self.lane_block = None;
            self.lane_slot = None;
            return Ok(SyncAction::Resync);
        } else if topics[0] == TEMPEST_SWAPPED_EVENT && topics.len() >= 4 {
            let data = log.data().data.as_ref();
            if data.len() >= 64 {
                let token_in = Address::from_word(topics[2]);
                let token_out = Address::from_word(topics[3]);
                let amount_in = U256::from_be_slice(&data[..32]);
                let amount_out = U256::from_be_slice(&data[32..64]);

                // Replay the same-block laneFill state for the pair this event
                // actually matches (a venue-level event is also fanned out to
                // pools sharing one token, so token-in checks alone are not enough).
                // Only the lane from the current Titan target block may be
                // advanced; late events from an older block must not contaminate
                // the next block's fill.
                if self.lane_block.is_some_and(|b| log.block_number == Some(b)) {
                    let zero_for_one = token_in == self.token0 && token_out == self.token1;
                    let one_for_zero = token_in == self.token1 && token_out == self.token0;
                    let token0_consumed = if zero_for_one {
                        Some(amount_in)
                    } else if one_for_zero {
                        // `Swapped.amountOut` is post-0.999 for non-allowlisted
                        // takers; laneFill records pre-fee token0 output. The
                        // pre-fee value is determined by amountIn and the
                        // pre-event lane state (the taker tier only changes the
                        // final 0.999 step).
                        self.pre_for_exact_in(token_in, amount_in)
                    } else {
                        None
                    };
                    if let Some(token0_consumed) = token0_consumed {
                        self.advance_lane_fill(zero_for_one, token0_consumed);
                    }
                }

                // Every pool sharing the venue keeps its own copy of the shared
                // vault's two token balances (same standard as Fermi's vault ledger).
                // A snapshot at block S already contains block <= S transfers;
                // late logs must not double-count them.
                let balance_block_ok = log
                    .block_number
                    .is_none_or(|block| block > self.vault_snapshot_block);
                if balance_block_ok {
                    if token_in == self.token0 {
                        self.vault_balance0 = self.vault_balance0.saturating_add(amount_in);
                    } else if token_in == self.token1 {
                        self.vault_balance1 = self.vault_balance1.saturating_add(amount_in);
                    }
                    if token_out == self.token0 {
                        self.vault_balance0 = self.vault_balance0.saturating_sub(amount_out);
                    } else if token_out == self.token1 {
                        self.vault_balance1 = self.vault_balance1.saturating_sub(amount_out);
                    }
                    if let Some(block) = log.block_number {
                        let mut d0 = 0i128;
                        let mut d1 = 0i128;
                        if token_in == self.token0 {
                            d0 = d0.saturating_add(signed_amount(amount_in, true));
                        } else if token_in == self.token1 {
                            d1 = d1.saturating_add(signed_amount(amount_in, true));
                        }
                        if token_out == self.token0 {
                            d0 = d0.saturating_add(signed_amount(amount_out, false));
                        } else if token_out == self.token1 {
                            d1 = d1.saturating_add(signed_amount(amount_out, false));
                        }
                        if d0 != 0 || d1 != 0 {
                            self.vault_ledger.record(block, d0, d1);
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
            && self.mid_scaled != U256::ZERO
            && self.last_band_limit().is_some_and(|x| x != U256::ZERO)
            && self.vault_balance0 != U256::ZERO
            && self.vault_balance1 != U256::ZERO
    }

    fn simulate_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("tempest: stale lane".to_string()));
        }
        if self.paused {
            return Err(AMMError::Msg("tempest: paused".to_string()));
        }
        self.check_taker_gate()?;
        self.quote_exact_in(token_in, token_out, amount_in)
            .ok_or_else(|| AMMError::Msg("tempest: no quote for pair".to_string()))
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        let zero_for_one = token_in == self.token0;
        // laneFill records the token0 consumed by the ladder BEFORE the
        // non-allowlisted 0.999 taker fee (confirmed by block 26698472).
        let token0_consumed = if zero_for_one {
            amount_in
        } else {
            self.pre_for_exact_in(token_in, amount_in)
                .ok_or_else(|| AMMError::Msg("tempest: missing pre-fee fill amount".to_string()))?
        };
        self.advance_lane_fill(zero_for_one, token0_consumed);
        // Shared vault ledger: tokenIn goes to vault, tokenOut leaves it.
        if token_in == self.token0 {
            self.vault_balance0 = self.vault_balance0.saturating_add(amount_in);
        } else if token_in == self.token1 {
            self.vault_balance1 = self.vault_balance1.saturating_add(amount_in);
        }
        if token_out == self.token0 {
            self.vault_balance0 = self.vault_balance0.saturating_sub(out);
        } else if token_out == self.token1 {
            self.vault_balance1 = self.vault_balance1.saturating_sub(out);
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
            return Err(AMMError::Msg("tempest: stale lane".to_string()));
        }
        if self.paused {
            return Err(AMMError::Msg("tempest: paused".to_string()));
        }
        self.check_taker_gate()?;
        self.quote_exact_out(token_in, token_out, amount_out)
            .ok_or_else(|| AMMError::Msg("tempest: no quote for exact out".to_string()))
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms = batch::init_batch::<N, P>(
            vec![crate::amms::amm::AMM::TempestPropPool(self)],
            block_number,
            provider,
        )
        .await?;
        match amms.pop() {
            Some(crate::amms::amm::AMM::TempestPropPool(p)) => Ok(p),
            _ => Err(AMMError::Msg("tempest: init produced no pool".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, LogData, B256};
    use alloy::rpc::types::eth::Log;
    use std::str::FromStr;
    use std::sync::atomic::AtomicU64;

    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");

    fn fixture() -> TempestPropPool {
        // Lane captured from Titan snapshot slot 15939198 / block 26698504.
        let s0 =
            U256::from_str("0x6b2cbe3f020000017a024f805a016e022114790164014632bf0f969d546c1082")
                .unwrap();
        let s1 =
            U256::from_str("0x000001da043c131801ce039c373001c20355650601ad02bd1513018e0283048f")
                .unwrap();
        let lane = decode_tempest_lane(s0, s1).expect("decode fixture lane");
        let mut p = TempestPropPool::new(TEMPEST_VENUE_ADDRESS, USDC, WETH);
        p.decimals0 = 6;
        p.decimals1 = 18;
        p.mid_scaled = lane.mid_scaled;
        p.num_bands = lane.num_bands;
        p.bands = lane.bands;
        p.lane_update_ts = lane.update_timestamp;
        p.lane_slot = Some(15_939_198);
        p.lane_block = Some(26_698_504);
        p.vault_balance0 = U256::from(10u8).pow(U256::from(30u8));
        p.vault_balance1 = U256::from(10u8).pow(U256::from(30u8));
        p.attach_processed_head(Arc::new(AtomicU64::new(26_698_503)));
        p
    }

    #[test]
    fn decoded_fixture_matches_chain_lane() {
        let p = fixture();
        assert_eq!(p.lane_update_ts, 1_798_094_399);
        assert_eq!(p.num_bands, 8);
        assert_eq!(p.mid_scaled.to_string(), "646884650000000000000000000");
        assert_eq!(p.bands[0].limit, U256::from(46_005_110u64));
        assert_eq!(p.bands[0].spread, 356);
        assert_eq!(p.bands[7].limit, U256::from(39_370_480_000u64));
        assert_eq!(p.bands[7].spread, 474);
    }

    #[test]
    fn decodes_seven_band_live_lane() {
        let s0 =
            U256::from_str("0x6b2cfebf0200001482007af2f414700078f8ce1466007878b4096f9f979a9472")
                .unwrap();
        let s1 =
            U256::from_str("0x000000000000000014a7012ad72e14a2011dc599149700bba224148700bafc8d")
                .unwrap();
        let lane = decode_tempest_lane(s0, s1).expect("7-band lane must decode");
        assert_eq!(lane.num_bands, 7);
        assert_eq!(lane.bands[0].limit, U256::from(7_895_220u64));
        assert_eq!(lane.bands[6].limit, U256::from(28_075_980u64));
        assert_eq!(lane.bands[7].limit, U256::ZERO);
    }

    #[test]
    fn quote_bid_matches_chain_1000_points() {
        let p = fixture();
        let data = include_str!("../../../tests/tempest_prop/quote_1_1000.txt");
        let mut n = 0usize;
        for line in data.lines() {
            let (x, expected) = line.split_once('\t').unwrap();
            let x: u64 = x.parse().unwrap();
            let expected: u128 = expected.parse().unwrap();
            let got = p
                .quote_exact_in(USDC, WETH, U256::from(x) * U256::from(1_000_000u64))
                .expect("quote exists");
            assert_eq!(got, U256::from(expected), "USDC amount {x}");
            n += 1;
        }
        assert_eq!(n, 1000);
    }

    #[test]
    fn quote_ask_and_exact_out_match_chain() {
        let p = fixture();
        for (a, out) in [
            (10u64.pow(16), 15_437_751u64),
            (2 * 10u64.pow(16), 30_875_503),
            (3 * 10u64.pow(16), 46_313_251),
            (10u64.pow(17), 154_376_435),
            (2 * 10u64.pow(17), 308_751_305),
        ] {
            assert_eq!(
                p.quote_exact_in(WETH, USDC, U256::from(a)),
                Some(U256::from(out))
            );
        }
        assert_eq!(
            p.quote_exact_out(USDC, WETH, U256::from(1_000_000_000_000u128)),
            Some(U256::from(1_548u64))
        );
        assert_eq!(
            p.quote_exact_out(USDC, WETH, U256::from(1_000_000_000_000_000_000u128)),
            Some(U256::from(1_548_048_577u64))
        );
    }

    #[test]
    fn allowlisted_taker_matches_real_block_26698264_swap() {
        // Prestate-tracer lane actually read by the real tx; normal storage is stale.
        let s0 =
            U256::from_str("0x6b2cb2e7020000031e0c60f8af030b0b73d84002cd0a35f48000005c40caeb82")
                .unwrap();
        let s1 =
            U256::from_str("0x000004920d6aea9004370d25718003e30d1e93c003a40cd47ab003690c971ad0")
                .unwrap();
        let lane = decode_tempest_lane(s0, s1).unwrap();
        let mut p = TempestPropPool::new(TEMPEST_VENUE_ADDRESS, WETH, USDT);
        p.mid_scaled = lane.mid_scaled;
        p.num_bands = lane.num_bands;
        p.bands = lane.bands;
        p.lane_update_ts = lane.update_timestamp;
        p.lane_slot = Some(15_938_956);
        p.lane_block = Some(26_698_264);
        p.attach_processed_head(Arc::new(AtomicU64::new(26_698_263)));
        p.vault_balance0 = U256::from(10u8).pow(U256::from(30u8));
        p.vault_balance1 = U256::from(10u8).pow(U256::from(30u8));
        let amount = U256::from(3_075_794_350_017_633_917u128);

        p.taker_is_allowed = true;
        assert_eq!(
            p.quote_exact_in(WETH, USDT, amount),
            Some(U256::from(4_756_787_872u64))
        );
        p.taker_is_allowed = false;
        assert_eq!(
            p.quote_exact_in(WETH, USDT, amount),
            Some(U256::from(4_752_031_084u64))
        );
    }

    #[test]
    fn lane_fill_offset_reproduces_same_block_26698264_sequence() {
        let s0 =
            U256::from_str("0x6b2cb2e7020000031e0c60f8af030b0b73d84002cd0a35f48000005c40caeb82")
                .unwrap();
        let s1 =
            U256::from_str("0x000004920d6aea9004370d25718003e30d1e93c003a40cd47ab003690c971ad0")
                .unwrap();
        let lane = decode_tempest_lane(s0, s1).unwrap();
        let mut p = TempestPropPool::new(TEMPEST_VENUE_ADDRESS, WETH, USDT);
        p.mid_scaled = lane.mid_scaled;
        p.num_bands = lane.num_bands;
        p.bands = lane.bands;
        p.lane_slot = Some(15_938_956);
        p.lane_block = Some(26_698_264);
        p.lane_update_ts = lane.update_timestamp;
        p.vault_balance0 = U256::from(10u8).pow(U256::from(30u8));
        p.vault_balance1 = U256::from(10u8).pow(U256::from(30u8));
        p.taker_is_allowed = true;
        p.lane_fill0 = U256::ZERO;
        p.lane_fill1 = U256::ZERO;
        p.lane_fill_block = None;

        let amounts = [
            3_075_794_350_017_633_917u128,
            781_950_042_348_434_519,
            228_851_234_393_941_556,
            113_152_349_961_767_333,
        ];
        let actual = [4_756_787_872u128, 1_209_297_483, 353_921_870, 174_991_808];
        for (i, (amount, expected)) in amounts.iter().zip(actual).enumerate() {
            let got = p.quote_exact_in(WETH, USDT, U256::from(*amount)).unwrap();
            assert_eq!(got, U256::from(expected), "swap {i}");
            p.advance_lane_fill(true, U256::from(*amount));
            if i == 0 {
                assert_eq!(encode_tempest_fill_word(p.lane_fill0), Some(0x0c2eeed3));
                assert_eq!(p.lane_fill0, U256::from(3_075_795_000_000_000_000u128));
            }
        }
        assert_eq!(encode_tempest_fill_word(p.lane_fill0), Some(0x0c401547));
        assert_eq!(p.lane_fill0, U256::from(4_199_751_000_000_000_000u128));
    }

    #[test]
    fn swapped_sync_replays_same_block_lane_fill_bid_sequence() {
        let s0 =
            U256::from_str("0x6b2cb2e7020000031e0c60f8af030b0b73d84002cd0a35f48000005c40caeb82")
                .unwrap();
        let s1 =
            U256::from_str("0x000004920d6aea9004370d25718003e30d1e93c003a40cd47ab003690c971ad0")
                .unwrap();
        let lane = decode_tempest_lane(s0, s1).unwrap();
        let mut p = TempestPropPool::new(TEMPEST_VENUE_ADDRESS, WETH, USDT);
        p.mid_scaled = lane.mid_scaled;
        p.num_bands = lane.num_bands;
        p.bands = lane.bands;
        p.lane_update_ts = lane.update_timestamp;
        p.lane_slot = Some(15_938_956);
        p.lane_block = Some(26_698_264);
        p.vault_balance0 = U256::from(10u8).pow(U256::from(30u8));
        p.vault_balance1 = U256::from(10u8).pow(U256::from(30u8));
        p.taker_is_allowed = true;

        let amounts = [
            3_075_794_350_017_633_917u128,
            781_950_042_348_434_519,
            228_851_234_393_941_556,
            113_152_349_961_767_333,
        ];
        let actual = [4_756_787_872u128, 1_209_297_483, 353_921_870, 174_991_808];
        for (amount, expected) in amounts.iter().zip(actual) {
            let got = p.quote_exact_in(WETH, USDT, U256::from(*amount)).unwrap();
            assert_eq!(got, U256::from(expected), "quote state before swap");
            let mut log = swapped_log(WETH, USDT, *amount, expected);
            log.block_number = Some(26_698_264);
            p.sync(&log).unwrap();
        }
        assert_eq!(p.lane_fill_block, Some(26_698_264));
        assert_eq!(encode_tempest_fill_word(p.lane_fill0), Some(0x0c401547));
        assert_eq!(p.lane_fill0, U256::from(4_199_751_000_000_000_000u128));
    }

    #[test]
    fn swapped_sync_replays_ask_lane_fill_from_pre_fee_output() {
        let mut p = fixture();
        let amount = U256::from(10_000_000_000_000_000u128);
        let out = p.quote_exact_in(WETH, USDC, amount).unwrap();
        let pre = p
            .quote_exact_in_for_taker(WETH, USDC, amount, true)
            .unwrap();
        assert!(out < pre);
        let log = swapped_log(WETH, USDC, amount.to::<u128>(), out.to::<u128>());
        p.sync(&log).unwrap();
        assert_eq!(p.lane_fill_block, Some(26_698_504));
        assert_eq!(
            encode_tempest_fill_word(p.lane_fill1),
            encode_tempest_fill_word(pre)
        );
        assert_eq!(
            p.lane_fill1,
            decode_tempest_fill_word(encode_tempest_fill_word(pre).unwrap())
        );
    }

    #[test]
    fn old_block_swapped_does_not_touch_next_block_lane_fill() {
        let mut p = fixture();
        let before0 = p.lane_fill0;
        let before1 = p.lane_fill1;
        let mut log = swapped_log(USDC, WETH, 1_000_000, 646_000_000_000_000);
        log.block_number = Some(26_698_503);
        p.sync(&log).unwrap();
        assert_eq!(p.lane_fill0, before0);
        assert_eq!(p.lane_fill1, before1);
        assert_eq!(p.lane_fill_block, None);
    }

    #[test]
    fn chain_refresh_preserves_live_titan_lane_and_updates_chain_fields() {
        let mut p = fixture();
        p.pair_sequence = U256::from(9u8);
        p.lane_fill_block = p.lane_block;
        p.lane_fill0 = U256::from(123u128);
        p.lane_fill1 = U256::from(456u128);
        let kept = (
            p.mid_scaled,
            p.num_bands,
            p.bands,
            p.lane_update_ts,
            p.lane_slot,
            p.lane_block,
            p.pair_sequence,
            p.lane_fill0,
            p.lane_fill1,
            p.lane_fill_block,
        );

        let mut refreshed = p.clone();
        // Simulate chain-only values from a refresh: these are bootstrap lane
        // values and must NOT overwrite a live Titan lane.
        refreshed.mid_scaled = U256::from(1u8);
        refreshed.num_bands = 1;
        refreshed.bands = [TempestBand::default(); TEMPEST_NUM_BANDS];
        refreshed.lane_update_ts = 1;
        refreshed.lane_slot = None;
        refreshed.lane_block = None;
        refreshed.vault = Address::with_last_byte(0x77);
        refreshed.decimals0 = 6;
        refreshed.decimals1 = 18;
        refreshed.paused = true;
        refreshed.open_taker_access = true;
        refreshed.vault_balance0 = U256::from(7u128);
        refreshed.vault_balance1 = U256::from(9u128);
        refreshed.vault_snapshot_block = 100;

        p.apply_chain_refresh(&refreshed);

        assert_eq!(
            (
                p.mid_scaled,
                p.num_bands,
                p.bands,
                p.lane_update_ts,
                p.lane_slot,
                p.lane_block,
                p.pair_sequence,
                p.lane_fill0,
                p.lane_fill1,
                p.lane_fill_block,
            ),
            kept
        );
        assert_eq!(p.vault, refreshed.vault);
        assert_eq!(p.vault_balance0, U256::from(7u128));
        assert_eq!(p.vault_balance1, U256::from(9u128));
        assert!(p.paused);
        assert!(p.open_taker_access);
    }

    #[test]
    fn chain_refresh_without_live_lane_uses_chain_bootstrap_only() {
        let mut p = fixture();
        p.lane_slot = None;
        p.lane_block = None;
        p.mid_scaled = U256::from(1u8);
        p.pair_sequence = U256::from(5u8);

        let refreshed = fixture();
        p.apply_chain_refresh(&refreshed);

        assert_eq!(p.lane_slot, None);
        assert_eq!(p.lane_block, None);
        assert_eq!(p.mid_scaled, refreshed.mid_scaled);
        assert_eq!(p.bands, refreshed.bands);
        assert_eq!(p.pair_sequence, U256::from(5u8));
        assert_eq!(p.lane_fill0, U256::ZERO);
        assert_eq!(p.lane_fill1, U256::ZERO);
        assert_eq!(p.lane_fill_block, None);
    }

    #[test]
    fn chain_refresh_with_changed_lane_identity_invalidates_live_lane() {
        let mut p = fixture();
        p.pair_sequence = U256::from(5u8);
        let mut refreshed = fixture();
        refreshed.oracle = Address::with_last_byte(0x99);
        refreshed.mid_scaled = U256::from(123u8);

        p.apply_chain_refresh(&refreshed);

        assert_eq!(p.oracle, refreshed.oracle);
        assert_eq!(p.lane_slot, None);
        assert_eq!(p.lane_block, None);
        assert_eq!(p.lane_fill0, U256::ZERO);
        assert_eq!(p.lane_fill_block, None);
        assert_eq!(p.pair_sequence, U256::ZERO);
        assert_eq!(p.mid_scaled, refreshed.mid_scaled);
    }

    #[test]
    fn tempest_fill_float_encoding_examples() {
        assert_eq!(encode_tempest_fill_word(U256::ZERO), Some(0));
        assert_eq!(
            encode_tempest_fill_word(U256::from(3_095_066u64)),
            Some(0x002f3a1a)
        );
        assert_eq!(
            encode_tempest_fill_word(U256::from(3_075_794_350_017_633_917u128)),
            Some(0x0c2eeed3)
        );
        assert_eq!(
            decode_tempest_fill_word(0x0c2eeed3),
            U256::from(3_075_795_000_000_000_000u128)
        );
        assert_eq!(
            decode_tempest_fill_word(0x04e78f4c),
            U256::from(151_755_000_000u128)
        );
    }

    #[test]
    fn quote_exact_out_works_with_low_vault_cap() {
        let mut p = fixture();
        // cap WETH output far below full ladder max but above the target
        p.vault_balance1 = U256::from(1_000_000_000_000_000u128);
        assert_eq!(
            p.quote_exact_out(USDC, WETH, U256::from(1_000_000_000_000u128)),
            Some(U256::from(1_548u64))
        );
    }

    #[test]
    fn freshness_window_and_pause_gate() {
        let mut p = fixture();
        let t = tempest_block_time(15_939_198);
        assert_eq!(t, 1_798_094_399);
        assert!(p.lane_is_fresh_at(t));
        assert!(!p.lane_is_fresh_at(t + 13));
        p.paused = true;
        assert!(!p.is_active_at(t));
        p.paused = false;
        if let Some(head) = &p.processed_head {
            head.store(26_698_504, Ordering::Relaxed);
        }
        assert!(!p.lane_is_fresh_at(t));
    }

    #[test]
    fn mid_price_conversion_is_human_price() {
        let p = fixture();
        let t = tempest_block_time(15_939_198);
        let price = p.calculate_price_at(USDC, WETH, t).unwrap();
        assert!((price - 0.00064688465).abs() < 1e-15, "price={price}");
    }

    fn address_topic(a: Address) -> B256 {
        let mut b = [0u8; 32];
        b[12..].copy_from_slice(a.as_slice());
        B256::from(b)
    }

    fn swapped_log(
        token_in: Address,
        token_out: Address,
        amount_in: u128,
        amount_out: u128,
    ) -> Log {
        let topics = vec![
            TEMPEST_SWAPPED_EVENT,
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
                address: TEMPEST_VENUE_ADDRESS,
                data: LogData::new_unchecked(topics, data.into()),
            },
            block_number: Some(26_698_504),
            ..Default::default()
        }
    }

    #[test]
    fn swapped_log_updates_vault_ledger_and_pause_events() {
        let mut p = fixture();
        let b0 = p.vault_balance0;
        let b1 = p.vault_balance1;
        p.vault_ledger.anchor(26_698_503, b0, b1);
        p.vault_snapshot_block = 26_698_503;
        p.sync(&swapped_log(USDC, WETH, 1_000_000, 646_000_000_000_000))
            .unwrap();
        assert_eq!(p.vault_balance0, b0 + U256::from(1_000_000u64));
        assert_eq!(p.vault_balance1, b1 - U256::from(646_000_000_000_000u64));
        assert_eq!(
            p.vault_ledger.current(),
            (p.vault_balance0, p.vault_balance1)
        );
        let pause = Log {
            inner: alloy::primitives::Log {
                address: TEMPEST_VENUE_ADDRESS,
                data: LogData::new_unchecked(vec![TEMPEST_PAUSED_EVENT], Default::default()),
            },
            ..Default::default()
        };
        p.sync(&pause).unwrap();
        assert!(p.paused);
    }

    #[test]
    fn swapped_at_vault_snapshot_block_is_not_double_counted() {
        let mut p = fixture();
        p.vault_snapshot_block = 26_698_504;
        let b0 = p.vault_balance0;
        let b1 = p.vault_balance1;
        p.sync(&swapped_log(USDC, WETH, 1_000_000, 646_000_000_000_000))
            .unwrap();
        assert_eq!(p.vault_balance0, b0);
        assert_eq!(p.vault_balance1, b1);
    }
    #[test]
    fn open_taker_access_event_and_gate() {
        let mut p = fixture();
        p.open_taker_access = false;
        p.taker_is_allowed = false;
        p.taker_is_blocked = false;
        assert!(p.check_taker_gate().is_err()); // gate off + not allowlisted
        p.open_taker_access = true;
        assert!(p.check_taker_gate().is_ok()); // open access lets anyone in
        p.open_taker_access = false;
        p.taker_is_allowed = true;
        assert!(p.check_taker_gate().is_ok()); // allowlist bypasses closed gate
        p.taker_is_blocked = true;
        assert!(p.check_taker_gate().is_err()); // blacklist wins

        let mk = |on: bool| Log {
            inner: alloy::primitives::Log {
                address: TEMPEST_VENUE_ADDRESS,
                data: LogData::new_unchecked(
                    vec![TEMPEST_OPEN_TAKER_ACCESS_EVENT],
                    U256::from(on as u8).to_be_bytes::<32>().to_vec().into(),
                ),
            },
            ..Default::default()
        };
        let mut e = fixture();
        e.sync(&mk(false)).unwrap();
        assert!(!e.open_taker_access);
        e.sync(&mk(true)).unwrap();
        assert!(e.open_taker_access);
    }
}
