//! # Kipseli propAMM（Ethereum 主网）
//!
//! 一个 wrapper 服务四个 USDC 对；定价状态是共享 PUR 的一个 lane（两个
//! storage word），由 Titan v2 `stateOverride` 更新。本地报价由
//! 1) `quoteEngine` 的分段线性 tier-discount 积分，2) `adjustToBalance`
//! 的库存偏斜（沿成交前后余额路径积分），3) vault 余额 min cap 组成。
//!
//! 机制、整数取整与逆向证据见 `docs/kipseli_prop/`。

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
    vault_delta_ledger::{VaultDeltaLedger, VaultLedgerApply},
};

pub mod batch;
pub mod factory;
pub mod math;
pub mod titan;
pub mod types;

pub use types::{
    decode_kipseli_lane, decode_kipseli_lane_status, decode_kipseli_tier_config,
    kipseli_block_time, kipseli_lane_slot, kipseli_virtual_address, IKipseliAdjuster,
    IKipseliQuoteEngine, IKipseliToken, IKipseliWrapper, KipseliChunk, KipseliLaneDecode,
    KipseliLaneState, KipseliTierConfig, KIPSELI_ADJUSTER_ADDRESS, KIPSELI_BAD_PENALTY_SET_EVENT,
    KIPSELI_BEACON_GENESIS_TS, KIPSELI_CHAIN_ID, KIPSELI_CHUNK_COUNT, KIPSELI_CREATION_BLOCK,
    KIPSELI_CURVE_SET_EVENT, KIPSELI_ERC20_TRANSFER_EVENT, KIPSELI_KNOWN_BASES, KIPSELI_LANE_INDEX,
    KIPSELI_PROP_AMM_ADDRESS, KIPSELI_QUOTE_ENGINE_ADDRESS, KIPSELI_QUOTE_WRAPPER_ADDRESS,
    KIPSELI_QUOTE_WRAPPER_SWAP_EVENT, KIPSELI_REGISTRY_ADDRESS, KIPSELI_ROUTER_ADDRESS,
    KIPSELI_SECS_PER_SLOT, KIPSELI_SWAPPED_EVENT, KIPSELI_TIER_COUNT, KIPSELI_USDC,
    KIPSELI_VAULT_ADDRESS, KIPSELI_VENUE_ADDRESS,
};

fn kipseli_default_true() -> bool {
    true
}

/// Current Unix seconds (optional wall-clock guard for stale quotes).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Kipseli per-pair pool (wrapper-level venue shared by all pairs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KipseliPropPool {
    /// KipseliPropAMMWrapper（Swapped emitter and quote entrypoint）.
    pub venue: Address,
    /// Actual propAMM implementation (informational).
    pub prop_amm: Address,
    /// quoteWrapper (preSwapQuote).
    pub quote_wrapper: Address,
    /// quoteEngine: PUR lane target and Titan quoteAddress.
    pub quote_engine: Address,
    /// adjustToBalance contract.
    pub adjuster: Address,
    /// Shared settlement vault whose token balances bound the quote.
    pub vault: Address,
    /// Shared PrioUpdateRegistry.
    pub oracle: Address,
    /// Sorted token pair addresses (same convention as other AMM pools).
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// Index in quoteEngine.getListedTokens(), which is also the slot1 chunk index.
    #[serde(default)]
    pub chunk_index: u8,
    /// 50-bit Q25 price numerator from the current chunk; P = q / 2^25.
    pub price_q25: U256,
    pub spread: u16,
    /// Lane updateTimestamp from slot0 high 32 bits.
    pub lane_update_ts: u64,
    /// Beacon slot from the Titan snapshot that produced this lane.
    #[serde(default)]
    pub lane_slot: Option<u64>,
    /// Execution block covered by the Titan snapshot.
    #[serde(default)]
    pub lane_block: Option<u64>,
    /// Titan v2 per-pair pairSequences.
    pub pair_sequence: U256,
    /// Same-block cumulative input amount, keyed by tokenIn, as read by the
    /// quoteEngine `used` slot. Only valid when `used_block == lane_block`.
    #[serde(default)]
    pub block_used0: U256,
    #[serde(default)]
    pub block_used1: U256,
    #[serde(default)]
    pub used_block: Option<u64>,
    /// Engine A/B: USDC -> base tier thresholds / params.
    #[serde(default)]
    pub tier_buy_amounts: [U256; KIPSELI_TIER_COUNT],
    #[serde(default)]
    pub tier_buy_params: [U256; KIPSELI_TIER_COUNT],
    /// Engine C/D: base -> USDC tier thresholds / params.
    #[serde(default)]
    pub tier_sell_amounts: [U256; KIPSELI_TIER_COUNT],
    #[serde(default)]
    pub tier_sell_params: [U256; KIPSELI_TIER_COUNT],
    /// adjuster.slippageCurve(base).A / .B (current mainnet B == 0).
    pub slippage_a: U256,
    #[serde(default)]
    pub slippage_b: U256,
    /// Whether `slippage_a/b` are representable by the local model. A runtime
    /// `CurveSet` with negative A/B, or with B != 0 (the model only supports
    /// B=0), sets this false so quotes fail closed instead of silently keeping
    /// the previous curve. A later valid (A,0) event restores it.
    #[serde(default = "kipseli_default_true")]
    pub curve_supported: bool,
    /// adjuster.tokenTargetBalance(base) and caps(base).
    pub target_balance: U256,
    pub cap_balance: U256,
    /// adjuster.CURVE_RESOLUTION() (1e18 currently).
    pub curve_resolution: U256,
    /// adjuster.badPenaltyIn1M() (1_200_000 currently).
    pub bad_penalty_in_1m: U256,
    /// adjuster.minSlippageInBps() (signed; -3 currently). A bonus more
    /// favourable than this makes the chain revert "slippage too low".
    #[serde(default)]
    pub min_slippage_in_bps: i64,
    /// Vault balances, keyed by token0/token1.
    pub vault_balance0: U256,
    pub vault_balance1: U256,
    /// Block of the last `balanceOf(vault)` snapshot used to set
    /// `vault_balance0/1`. Transfers at or before this block are already
    /// included in that snapshot and must not be applied again (same-block
    /// late logs / maintenance race). The Transfer ledger is
    /// `snapshot(S) + Σ Transit(block > S)`.
    #[serde(default)]
    pub vault_snapshot_block: u64,
    /// vault 余额的 checkpoint + redo 账本。
    #[serde(default)]
    pub vault_ledger: VaultDeltaLedger,
    /// 最近一次链上 metadata 快照（listedTokens/chunk、caps/target/minSlippage/tier）的块。
    #[serde(default)]
    pub metadata_snapshot_block: u64,
    /// StateSpace key, aligned with dex-arbitrage pools_index.
    pub virtual_address: Address,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl KipseliPropPool {
    /// Production loader: only the wrapper and pair tokens are fixed here.
    pub fn new(venue: Address, token_a: Address, token_b: Address) -> Self {
        let (token0, token1) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        Self {
            venue,
            prop_amm: KIPSELI_PROP_AMM_ADDRESS,
            quote_wrapper: KIPSELI_QUOTE_WRAPPER_ADDRESS,
            quote_engine: KIPSELI_QUOTE_ENGINE_ADDRESS,
            adjuster: KIPSELI_ADJUSTER_ADDRESS,
            vault: KIPSELI_VAULT_ADDRESS,
            oracle: KIPSELI_REGISTRY_ADDRESS,
            token0,
            token1,
            decimals0: 0,
            decimals1: 0,
            chunk_index: 0,
            price_q25: U256::ZERO,
            spread: 0,
            lane_update_ts: 0,
            lane_slot: None,
            lane_block: None,
            pair_sequence: U256::ZERO,
            block_used0: U256::ZERO,
            block_used1: U256::ZERO,
            used_block: None,
            tier_buy_amounts: [U256::ZERO; KIPSELI_TIER_COUNT],
            tier_buy_params: [U256::ZERO; KIPSELI_TIER_COUNT],
            tier_sell_amounts: [U256::ZERO; KIPSELI_TIER_COUNT],
            tier_sell_params: [U256::ZERO; KIPSELI_TIER_COUNT],
            slippage_a: U256::ZERO,
            slippage_b: U256::ZERO,
            curve_supported: true,
            target_balance: U256::ZERO,
            cap_balance: U256::ZERO,
            curve_resolution: U256::from(10u128).pow(U256::from(18u8)),
            bad_penalty_in_1m: U256::from(1_200_000u64),
            min_slippage_in_bps: -3,
            vault_balance0: U256::ZERO,
            vault_balance1: U256::ZERO,
            vault_snapshot_block: 0,
            vault_ledger: VaultDeltaLedger::new(),
            metadata_snapshot_block: 0,
            virtual_address: kipseli_virtual_address(KIPSELI_QUOTE_ENGINE_ADDRESS, token0, token1),
            chain_id: KIPSELI_CHAIN_ID,
            created_block: 0,
            last_synced_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address = kipseli_virtual_address(self.quote_engine, self.token0, self.token1);
    }

    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    pub fn quote_target_block(&self) -> Option<u64> {
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            (processed != 0).then(|| processed.saturating_add(1))
        } else {
            let target = self.target_block.load(Ordering::Relaxed);
            (target != 0).then_some(target)
        }
    }

    pub fn base_token(&self) -> Address {
        if self.token0 == KIPSELI_USDC {
            self.token1
        } else if self.token1 == KIPSELI_USDC {
            self.token0
        } else {
            Address::ZERO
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

    pub fn base_decimals(&self) -> u8 {
        self.token_decimals(self.base_token())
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

    fn base_vault_balance(&self) -> U256 {
        self.vault_balance(self.base_token())
    }

    /// `10^(decBase-6)` as U256; None for unsupported decimals.
    fn base_decimal_scale(&self) -> Option<U256> {
        let dec = self.base_decimals();
        if dec < 6 {
            return None;
        }
        Some(U256::from(10u8).pow(U256::from(dec - 6)))
    }

    /// Chain-state freshness: the lane must target the next block and its
    /// timestamp must equal that slot's block time. This deliberately does not
    /// consult the local wall clock, so replay/backtests are deterministic (the
    /// chain conditions are the actual quote precondition).
    pub fn lane_is_fresh(&self) -> bool {
        let Some(slot) = self.lane_slot else {
            return false;
        };
        let Some(lane_block) = self.lane_block else {
            return false;
        };
        let Some(target) = self.quote_target_block() else {
            return false;
        };
        if lane_block != target {
            return false;
        }
        if self.lane_update_ts != kipseli_block_time(slot) {
            return false;
        }
        self.price_q25 != U256::ZERO && self.spread < 0x4000
    }

    /// Optional wall-clock guard layered on chain-state freshness: the lane is
    /// usable only through the target slot's timestamp. The trait path uses
    /// `lane_is_fresh()`; realtime callers that want a wall-clock safety guard
    /// can call this explicitly (or `lane_is_clock_fresh`).
    pub fn lane_is_fresh_at(&self, now_secs: u64) -> bool {
        let Some(slot) = self.lane_slot else {
            return false;
        };
        self.lane_is_fresh() && now_secs <= kipseli_block_time(slot)
    }

    /// Convenience wall-clock guard for realtime consumers that opt in.
    pub fn lane_is_clock_fresh(&self) -> bool {
        self.lane_is_fresh_at(unix_now())
    }

    pub fn is_active_at(&self, now_secs: u64) -> bool {
        self.lane_is_fresh_at(now_secs)
    }

    pub fn is_active(&self) -> bool {
        self.lane_is_fresh()
    }

    /// Tier-discounted stage-1 transform for a cumulative input `x`.
    ///
    /// With no prior same-block trade `stage1_out` is this function at
    /// `amount_in`. If the quoteEngine has a per-block `used[tokenIn]` amount,
    /// it returns `stage1_for_amount(used+amount) - stage1_for_amount(used)`
    /// (verified exactly on 28 sell + 8 buy grid points; the two floors are done
    /// separately, which matters by 1–2 wei).
    fn stage1_for_amount(&self, token_in: Address, x: U256) -> Option<U256> {
        if x.is_zero() {
            return Some(U256::ZERO);
        }
        if self.price_q25.is_zero() {
            return None;
        }
        let base = self.base_token();
        let q = self.price_q25;
        let fee_scale = U256::from(100_000u32);
        let pow25 = U256::from(1u8) << 25usize;

        let (raw0, discount) = if token_in == base {
            let scale = self.base_decimal_scale()?;
            let raw0 = x.checked_mul(q)?.checked_div(pow25.checked_mul(scale)?)?;
            let k = math::tier_discount(x, &self.tier_sell_amounts, &self.tier_sell_params)?;
            (raw0, k)
        } else if token_in == KIPSELI_USDC {
            let scale = self.base_decimal_scale()?;
            let raw0 = x.checked_mul(pow25)?.checked_mul(scale)?.checked_div(q)?;
            let k = math::tier_discount(x, &self.tier_buy_amounts, &self.tier_buy_params)?;
            (raw0, k.checked_add(U256::from(self.spread))?)
        } else {
            return None;
        };
        if discount >= fee_scale {
            return Some(U256::ZERO);
        }
        raw0.checked_mul(fee_scale.checked_sub(discount)?)?
            .checked_div(fee_scale)
    }

    /// Per-token same-block cumulative amount for the lane's block. The
    /// quoteEngine's `used` mapping is keyed by block.number + tokenIn, so
    /// stale values from another block are ignored (the map is empty in the
    /// new block).
    fn used_for_token(&self, token: Address) -> U256 {
        if self.lane_block.is_some() && self.used_block == self.lane_block {
            if token == self.token0 {
                self.block_used0
            } else if token == self.token1 {
                self.block_used1
            } else {
                U256::ZERO
            }
        } else {
            U256::ZERO
        }
    }

    /// Apply a same-block cumulative input amount (from Swapped amountIn or
    /// from `simulate_swap_mut`). Resets when a newer log block arrives.
    fn record_block_used(&mut self, token: Address, amount: U256, block: u64) {
        if let Some(prev) = self.used_block {
            if block < prev {
                return;
            }
            if block > prev {
                self.block_used0 = U256::ZERO;
                self.block_used1 = U256::ZERO;
            }
        }
        self.used_block = Some(block);
        if token == self.token0 {
            self.block_used0 = self.block_used0.saturating_add(amount);
        } else if token == self.token1 {
            self.block_used1 = self.block_used1.saturating_add(amount);
        }
    }

    /// Pure (ungated) stage-1 output for this pool. Returned in tokenOut units.
    fn stage1_out(&self, token_in: Address, amount_in: U256) -> Option<U256> {
        if !self.curve_supported || amount_in.is_zero() {
            return None;
        }
        let used = self.used_for_token(token_in);
        if used.is_zero() {
            return self.stage1_for_amount(token_in, amount_in);
        }
        let total = amount_in.checked_add(used)?;
        let total_out = self.stage1_for_amount(token_in, total)?;
        let used_out = self.stage1_for_amount(token_in, used)?;
        total_out.checked_sub(used_out)
    }

    /// Pure exact-in math using the current lane and vault balances. No
    /// freshness gate and no vault-balance min cap unless noted: callers use
    /// `quote_exact_in` for the full on-chain quote shape.
    pub fn quote_exact_in_pre_cap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        let base = self.base_token();
        if base == Address::ZERO {
            return None;
        }
        let amount_in_is_base = token_in == base;
        if amount_in_is_base != (token_out == KIPSELI_USDC) {
            return None;
        }
        let stage1 = self.stage1_out(token_in, amount_in)?;
        math::adjust_to_balance(
            stage1,
            amount_in,
            self.base_vault_balance(),
            amount_in_is_base,
            self.slippage_a,
            self.slippage_b,
            self.target_balance,
            self.cap_balance,
            self.curve_resolution,
            self.bad_penalty_in_1m,
            self.min_slippage_in_bps,
        )
    }

    /// On-chain wrapper `quote` shape: engine stage-1, adjuster, vault balance
    /// min. Returns Some(0) when the venue returns zero (e.g. cap gate).
    pub fn quote_exact_in(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        let adjusted = self.quote_exact_in_pre_cap(token_in, token_out, amount_in)?;
        let cap = self.vault_balance(token_out);
        Some(adjusted.min(cap))
    }

    /// Minimum exact-in whose wrapper `quote` reaches `amount_out`.
    ///
    /// Kipseli exposes no exact-out entrypoint; this is the same definition as
    /// a minimal monotone inverse and keeps the discrete tier/adjuster/cap
    /// semantics of `quote_exact_in`.
    ///
    /// Boundary semantics: when the sell-side inventory is already at/above
    /// `cap_balance`, `quote_exact_in` returns `Some(0)` (the venue returns 0),
    /// while any positive exact-out is unsatisfiable and this returns `None`.
    /// They are different questions, not an inconsistency.
    pub fn quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<U256> {
        if amount_out.is_zero() {
            return Some(U256::ZERO);
        }
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if amount_out > self.vault_balance(token_out) {
            return None;
        }
        let base = self.base_token();
        let is_sell = token_in == base;
        if is_sell != (token_out == KIPSELI_USDC) {
            return None;
        }

        let mut hi = if is_sell {
            // adjustToBalance returns 0 when balance + amount >= caps.
            let balance = self.base_vault_balance();
            if balance >= self.cap_balance {
                return None;
            }
            self.cap_balance
                .checked_sub(balance)?
                .checked_sub(U256::from(1u8))?
        } else {
            // Buy has no explicit amount cap. Double until quote reaches the
            // target; if it never does before overflow there is no such input.
            let mut hi = U256::from(1u8);
            loop {
                if self.quote_exact_in(token_in, token_out, hi)? >= amount_out {
                    break hi;
                }
                let next = hi.checked_mul(U256::from(2u8))?;
                if next == hi {
                    return None;
                }
                hi = next;
            }
        };
        if self.quote_exact_in(token_in, token_out, hi)? < amount_out {
            return None;
        }
        let mut lo = U256::from(1u8);
        while lo < hi {
            let mid = (lo + hi) / U256::from(2u8);
            match self.quote_exact_in(token_in, token_out, mid) {
                Some(out) if out >= amount_out => hi = mid,
                _ => lo = mid + U256::from(1u8),
            }
        }
        Some(lo)
    }

    /// Reference price in human units: `P = q/2^25` for base→USDC, `1/P` for
    /// USDC→base. **This is not an executable bid/ask** (tier discount, spread,
    /// inventory skew and vault cap are deliberately not included); use
    /// `quote_exact_in`/`quote_exact_out` for executable amounts.
    pub fn calculate_price_at(
        &self,
        base_token: Address,
        quote_token: Address,
        now_secs: u64,
    ) -> Result<f64, AMMError> {
        self.calculate_price_inner(base_token, quote_token, self.is_active_at(now_secs))
    }

    /// Deterministic trait-path reference price (chain-state freshness only).
    fn calculate_price_inner(
        &self,
        base_token: Address,
        quote_token: Address,
        fresh: bool,
    ) -> Result<f64, AMMError> {
        if !self.is_token(base_token) || !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if base_token == quote_token {
            return Ok(1.0);
        }
        if !fresh {
            return Err(AMMError::Msg("kipseli: stale lane".to_string()));
        }
        let p = self.price_q25.to::<u64>() as f64 / (1u64 << 25) as f64;
        if !p.is_finite() || p <= 0.0 {
            return Ok(0.0);
        }
        let out = if base_token == self.base_token() {
            p
        } else if base_token == KIPSELI_USDC {
            1.0 / p
        } else {
            return Ok(0.0);
        };
        Ok(if out.is_finite() { out } else { 0.0 })
    }

    /// Apply a `quoteWrapper` swap event (same-block `used[tokenIn]` only).
    ///
    /// The event has no indexed fields; data words 0..4 are
    /// `tokenIn, tokenOut, amountIn, amountOut`. It is emitted for every
    /// executed Kipseli swap, including swaps that bypass the wrapper and never
    /// emit `Swapped`; the wrapper path emits both, so the wrapper event must
    /// not be applied to the ledger a second time. Vault balances are NOT
    /// changed here: the authoritative source is the ERC20 `Transfer` log.
    fn apply_quote_wrapper_swap_log(&mut self, log: &Log) {
        let data = log.data().data.as_ref();
        if data.len() < 128 {
            return;
        }
        let token_in = Address::from_slice(&data[12..32]);
        let token_out = Address::from_slice(&data[44..64]);
        let amount_in = U256::from_be_slice(&data[64..96]);
        if token_in == token_out {
            return;
        }
        if let Some(block) = log.block_number {
            if token_in == self.token0 || token_in == self.token1 {
                self.record_block_used(token_in, amount_in, block);
            }
        }
    }

    /// Apply an ERC20 `Transfer` that touches the shared vault.
    ///
    /// The log address is the token contract; `from`/`to` are topic1/topic2 and
    /// the amount is data[0..32]. This covers swap settlement through every
    /// entrypoint and non-swap transfers alike, so it is the vault balance
    /// ledger. A vault→vault transfer is a no-op; neither direction is ignored.
    fn apply_vault_transfer_log(&mut self, log: &Log) {
        let topics = log.topics();
        if topics.len() < 3 {
            return;
        }
        let data = log.data().data.as_ref();
        if data.len() < 32 {
            return;
        }
        let from = Address::from_word(topics[1]);
        let to = Address::from_word(topics[2]);
        let from_vault = from == self.vault;
        let to_vault = to == self.vault;
        if from_vault == to_vault {
            return;
        }
        let amount = U256::from_be_slice(&data[..32]);
        let token = log.address();
        if let Some(block) = log.block_number {
            if block <= self.vault_snapshot_block {
                return;
            }
        }
        let balance = if token == self.token0 {
            &mut self.vault_balance0
        } else if token == self.token1 {
            &mut self.vault_balance1
        } else {
            return;
        };
        if to_vault {
            *balance = balance.saturating_add(amount);
        } else {
            *balance = balance.saturating_sub(amount);
        }
        if let Some(block) = log.block_number {
            if token == self.token0 {
                self.vault_ledger
                    .record_transfer(block, true, from, to, amount, self.vault);
            } else {
                self.vault_ledger
                    .record_transfer(block, false, from, to, amount, self.vault);
            }
        }
    }

    /// `BadPenaltySet(uint256,address)` is global for all bases. The value is
    /// in data[0..32] (topic1 is the indexed caller address).
    fn apply_bad_penalty_log(&mut self, log: &Log) {
        let data = log.data().data.as_ref();
        if data.len() < 32 {
            return;
        }
        self.bad_penalty_in_1m = U256::from_be_slice(&data[..32]);
    }

    /// `CurveSet(address,int256,int256,address)`: topic1=base token,
    /// topic2=caller, data=A,B. Only the pool whose base matches is affected.
    fn apply_curve_log(&mut self, log: &Log) {
        let topics = log.topics();
        if topics.len() < 2 {
            return;
        }
        if Address::from_word(topics[1]) != self.base_token() {
            return;
        }
        let data = log.data().data.as_ref();
        if data.len() < 64 {
            return;
        }
        let a_negative = (data[0] & 0x80) != 0;
        let b_negative = (data[32] & 0x80) != 0;
        if a_negative || b_negative {
            // Keep the unsupported state fail-closed (do not quote with the
            // previous curve); a later valid CurveSet can re-enable us.
            self.curve_supported = false;
            return;
        }
        self.slippage_a = U256::from_be_slice(&data[..32]);
        self.slippage_b = U256::from_be_slice(&data[32..64]);
        self.curve_supported = self.slippage_b.is_zero();
    }
}

impl KipseliPropPool {
    /// Merge a pinned chain metadata/balance snapshot into the live pool.
    ///
    /// This is the periodic-reconcile counterpart of the event paths:
    /// Reconcile owns only eventless chain parameters (listedTokens/chunk,
    /// target/caps/minSlippage/tier) and the cumulative vault balance. Titan
    /// lane, event-owned A/B/badPenalty/used, decimals and deployment addresses
    /// are never written here.
    pub fn merge_reconcile_snapshot(&mut self, refreshed: &Self, snapshot_block: u64) -> bool {
        let metadata_ok = snapshot_block >= self.metadata_snapshot_block;
        // Static deployment identity is not refreshed by reconcile; a changed
        // wrapper/engine/adjuster/vault must go through maintenance/restart.
        if self.venue != refreshed.venue
            || self.prop_amm != refreshed.prop_amm
            || self.quote_wrapper != refreshed.quote_wrapper
            || self.quote_engine != refreshed.quote_engine
            || self.adjuster != refreshed.adjuster
            || self.vault != refreshed.vault
            || self.oracle != refreshed.oracle
            || self.token0 != refreshed.token0
            || self.token1 != refreshed.token1
            || self.decimals0 != refreshed.decimals0
            || self.decimals1 != refreshed.decimals1
        {
            tracing::warn!(
                target: "amms::kipseli_prop::reconcile",
                pool = %self.virtual_address,
                snapshot_block,
                "kipseli reconcile: static identity changed; skipping merge"
            );
            return false;
        }
        let mut changed = false;
        let chunk_changed = metadata_ok && self.chunk_index != refreshed.chunk_index;

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        if metadata_ok {
            assign_if_changed!(chunk_index);
            assign_if_changed!(tier_buy_amounts);
            assign_if_changed!(tier_buy_params);
            assign_if_changed!(tier_sell_amounts);
            assign_if_changed!(tier_sell_params);
            assign_if_changed!(target_balance);
            assign_if_changed!(cap_balance);
            assign_if_changed!(min_slippage_in_bps);
        }

        if chunk_changed {
            if self.lane_slot.is_some()
                || self.lane_block.is_some()
                || self.price_q25 != U256::ZERO
                || self.pair_sequence != U256::ZERO
                || self.used_block.is_some()
                || self.block_used0 != U256::ZERO
                || self.block_used1 != U256::ZERO
            {
                changed = true;
            }
            self.lane_slot = None;
            self.lane_block = None;
            self.price_q25 = U256::ZERO;
            self.spread = 0;
            self.lane_update_ts = 0;
            self.pair_sequence = U256::ZERO;
            self.used_block = None;
            self.block_used0 = U256::ZERO;
            self.block_used1 = U256::ZERO;
        }

        let (cur0, cur1) = (self.vault_balance0, self.vault_balance1);
        let (snap0, snap1) = (refreshed.vault_balance0, refreshed.vault_balance1);
        if !self.vault_ledger.is_anchored() {
            if self.vault_snapshot_block == 0 {
                let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
                if !matches!(
                    apply,
                    VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
                ) {
                    let (b0, b1) = self.vault_ledger.current();
                    if self.vault_balance0 != b0 {
                        self.vault_balance0 = b0;
                        changed = true;
                    }
                    if self.vault_balance1 != b1 {
                        self.vault_balance1 = b1;
                        changed = true;
                    }
                    self.vault_snapshot_block = self.vault_ledger.anchor_block();
                }
            } else {
                let anchor_block = self.vault_snapshot_block.max(snapshot_block);
                self.vault_ledger.anchor_current(anchor_block, cur0, cur1);
                self.vault_snapshot_block = anchor_block;
            }
        } else {
            let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
            if !matches!(
                apply,
                VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
            ) {
                let (bal0, bal1) = self.vault_ledger.current();
                if self.vault_balance0 != bal0 {
                    self.vault_balance0 = bal0;
                    changed = true;
                }
                if self.vault_balance1 != bal1 {
                    self.vault_balance1 = bal1;
                    changed = true;
                }
                self.vault_snapshot_block = self.vault_ledger.anchor_block();
            }
        }

        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}

impl Default for KipseliPropPool {
    fn default() -> Self {
        Self::new(KIPSELI_VENUE_ADDRESS, Address::ZERO, Address::ZERO)
    }
}

impl AutomatedMarketMaker for KipseliPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![KIPSELI_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            KIPSELI_QUOTE_WRAPPER_SWAP_EVENT,
            KIPSELI_ERC20_TRANSFER_EVENT,
            KIPSELI_BAD_PENALTY_SET_EVENT,
            KIPSELI_CURVE_SET_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let topic0 = log.topics().first().copied();
        if topic0 == Some(KIPSELI_ERC20_TRANSFER_EVENT) {
            self.apply_vault_transfer_log(log);
        } else if log.address() == self.quote_wrapper
            && topic0 == Some(KIPSELI_QUOTE_WRAPPER_SWAP_EVENT)
        {
            self.apply_quote_wrapper_swap_log(log);
        } else if log.address() == self.adjuster {
            if topic0 == Some(KIPSELI_BAD_PENALTY_SET_EVENT) {
                self.apply_bad_penalty_log(log);
            } else if topic0 == Some(KIPSELI_CURVE_SET_EVENT) {
                self.apply_curve_log(log);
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
        self.calculate_price_inner(base_token, quote_token, self.lane_is_fresh())
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.is_active()
            && self.price_q25 != U256::ZERO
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
            return Err(AMMError::Msg("kipseli: stale lane".to_string()));
        }
        self.quote_exact_in(token_in, token_out, amount_in)
            .ok_or_else(|| AMMError::Msg("kipseli: no quote for pair".to_string()))
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        if out.is_zero() {
            // Zero output (e.g. cap gate) is a no-op: do not advance used or
            // mutate the simulated vault balances.
            return Ok(out);
        }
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
        if let Some(block) = self.lane_block {
            self.record_block_used(token_in, amount_in, block);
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
            return Err(AMMError::Msg("kipseli: stale lane".to_string()));
        }
        self.quote_exact_out(token_in, token_out, amount_out)
            .ok_or_else(|| AMMError::Msg("kipseli: no quote for exact out".to_string()))
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms = batch::init_batch::<N, P>(
            vec![crate::dispatch::amm::AMM::KipseliPropPool(self)],
            block_number,
            provider,
        )
        .await?;
        match amms.pop() {
            Some(crate::dispatch::amm::AMM::KipseliPropPool(p)) => Ok(p),
            _ => Err(AMMError::Msg("kipseli: init produced no pool".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, LogData};
    use std::str::FromStr;

    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const WBTC: Address = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
    const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
    const CBBTC: Address = address!("0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

    fn fixture() -> KipseliPropPool {
        let mut p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, WETH, USDC);
        // token0 is sorted by address: USDC (0xA0b...) < WETH (0xC02...).
        p.decimals0 = 6;
        p.decimals1 = 18;
        p.chunk_index = 0;
        p.price_q25 = U256::from_str("0x0c34e6b640").unwrap();
        p.spread = 7;
        p.lane_update_ts = 1_798_114_115;
        p.lane_slot = Some(15_940_841);
        p.lane_block = Some(26_700_137);
        p.target_block.store(26_700_137, Ordering::Relaxed);
        p.vault_balance0 = U256::from(763_376_571_841u64);
        p.vault_balance1 = U256::from_str("98815459451909087832").unwrap();
        p.tier_buy_amounts = [
            20_000_000_000u64,
            200_000_000_000,
            400_000_000_000,
            600_000_000_000,
            1_000_000_000_000,
        ]
        .map(U256::from);
        p.tier_buy_params = [1u64, 2, 9, 17, 30].map(U256::from);
        p.tier_sell_amounts = [
            U256::from_str("9708737864077669902").unwrap(),
            U256::from_str("97087378640776699029").unwrap(),
            U256::from_str("194174757281553398058").unwrap(),
            U256::from_str("291262135922330097087").unwrap(),
            U256::from_str("485436893203883495145").unwrap(),
        ];
        p.tier_sell_params = [1u64, 2, 9, 17, 30].map(U256::from);
        p.slippage_a = U256::from(15u128) * U256::from(10u128).pow(U256::from(17u8));
        p.target_balance = U256::from(120u128) * U256::from(10u128).pow(U256::from(18u8));
        p.cap_balance = U256::from(250u128) * U256::from(10u128).pow(U256::from(18u8));
        p
    }

    #[test]
    fn fresh_requires_exact_slot_timestamp_and_target_block() {
        let mut p = fixture();
        assert!(p.lane_is_fresh_at(p.lane_update_ts));
        let mut q = p.clone();
        q.lane_update_ts += 1;
        assert!(!q.lane_is_fresh_at(p.lane_update_ts));
        let mut q = p.clone();
        q.lane_block = Some(26_700_138);
        assert!(!q.lane_is_fresh_at(p.lane_update_ts));
        p.lane_slot = None;
        assert!(!p.lane_is_fresh_at(p.lane_update_ts));
    }

    #[test]
    fn freshness_is_chain_state_only_with_optional_wall_clock_guard() {
        // The fixture timestamp is in the past relative to wall clock; the
        // trait path must still be usable (deterministic/offline).
        let p = fixture();
        assert!(p.lane_is_fresh());
        assert!(p.is_active());
        assert!(p.calculate_price(WETH, USDC).is_ok());
        assert!(p
            .simulate_swap(WETH, USDC, U256::from(10u128.pow(17)))
            .is_ok());
        // The opt-in wall-clock form keeps the target-slot bound.
        assert!(p.lane_is_fresh_at(p.lane_update_ts));
        assert!(!p.lane_is_fresh_at(p.lane_update_ts + 1));
        assert!(!p.is_active_at(p.lane_update_ts + 1));
    }

    #[test]
    fn unsupported_curve_event_fails_closed_and_valid_event_restores() {
        let mut p = fixture();
        let amount = U256::from(10u128.pow(17));
        assert!(p.quote_exact_in(WETH, USDC, amount).is_some());

        // Negative A (int256 sign bit) must not silently keep the old curve.
        let mut data = Vec::new();
        data.extend_from_slice(&U256::MAX.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let neg_a = adjuster_log(
            KIPSELI_CURVE_SET_EVENT,
            vec![
                address_topic(WETH),
                address_topic(Address::from([0x22u8; 20])),
            ],
            data,
        );
        p.sync(&neg_a).unwrap();
        assert!(!p.curve_supported);
        assert!(p.quote_exact_in(WETH, USDC, amount).is_none());

        // Non-zero B is not modelled either (math already rejects it); the
        // explicit flag keeps the state fail-closed until a valid B=0 event.
        let mut data = Vec::new();
        data.extend_from_slice(
            &(U256::from(2u8) * U256::from(10u8).pow(U256::from(18u8))).to_be_bytes::<32>(),
        );
        data.extend_from_slice(&U256::from(1u8).to_be_bytes::<32>());
        let nonzero_b = adjuster_log(
            KIPSELI_CURVE_SET_EVENT,
            vec![
                address_topic(WETH),
                address_topic(Address::from([0x22u8; 20])),
            ],
            data,
        );
        p.sync(&nonzero_b).unwrap();
        assert!(!p.curve_supported);
        assert!(p.quote_exact_in(WETH, USDC, amount).is_none());

        // A later valid (A, 0) CurveSet restores quotability.
        let mut data = Vec::new();
        data.extend_from_slice(
            &(U256::from(2u8) * U256::from(10u8).pow(U256::from(18u8))).to_be_bytes::<32>(),
        );
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let valid = adjuster_log(
            KIPSELI_CURVE_SET_EVENT,
            vec![
                address_topic(WETH),
                address_topic(Address::from([0x22u8; 20])),
            ],
            data,
        );
        p.sync(&valid).unwrap();
        assert!(p.curve_supported);
        assert!(p.quote_exact_in(WETH, USDC, amount).is_some());
    }

    #[test]
    fn sell_side_at_cap_exact_in_zero_is_distinct_from_exact_out_none() {
        let mut p = fixture();
        p.vault_balance1 = p.cap_balance; // WETH is token1/base; sell side at cap.
        let amount_in = U256::from(10u128.pow(17));
        assert_eq!(p.quote_exact_in(WETH, USDC, amount_in), Some(U256::ZERO));
        assert_eq!(p.quote_exact_out(WETH, USDC, U256::from(1u8)), None);
    }

    #[test]
    fn zero_output_is_returned_when_no_lane() {
        let p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, WETH, USDC);
        assert!(p.quote_exact_in(WETH, USDC, U256::from(1u64)).is_none());
        assert!(p.simulate_swap(WETH, USDC, U256::from(1u64)).is_err());
    }

    #[test]
    fn quote_matches_snapshot_wrapper_quotes() {
        let p = fixture();
        // Pairs captured from block 26700137 (WETH/USDC chunk 0, q=0x0c34e6b640).
        for (token_in, token_out, amount, expected) in [
            (WETH, USDC, 10u128.pow(17), "156249187"),
            (WETH, USDC, 10u128.pow(18), "1562491007"),
            (WETH, USDC, 10u128.pow(19), "15624040943"),
            (WETH, USDC, 10u128.pow(20), "156210281279"),
            (USDC, WETH, 1_000_000_000u128, "639937583209104053"),
            (USDC, WETH, 10_000_000_000u128, "6399197153774218958"),
            (USDC, WETH, 100_000_000_000u128, "63981784363025622481"),
            (USDC, WETH, 500_000_000_000u128, "98815459451909087832"),
        ] {
            assert_eq!(
                p.quote_exact_in(token_in, token_out, U256::from(amount)),
                Some(U256::from_str(expected).unwrap()),
                "amount={amount}"
            );
        }
    }

    /// Current all-four-pair snapshot (block 26705255, 2026-12-24) captured
    /// from Titan, `getListedTokens`, on-chain tier/adjuster getters and
    /// `balanceOf(vault)`. q/spread are the four chunks in `slot1` low→high.
    fn current_snapshot_fixture(base: Address) -> KipseliPropPool {
        let mut p = KipseliPropPool::new(KIPSELI_VENUE_ADDRESS, base, USDC);
        let (
            base_dec,
            chunk_index,
            q25,
            spread,
            base_balance,
            a,
            target,
            cap,
            buy_amounts,
            sell_amounts,
            params,
        ): (
            u8,
            u8,
            u64,
            u16,
            &str,
            u128,
            &str,
            &str,
            [&str; 5],
            [&str; 5],
            [u64; 5],
        ) = match base {
            WETH => (
                18,
                0,
                52_703_915_610,
                12,
                "121517290599496392191",
                1_500_000_000_000_000_000,
                "120000000000000000000",
                "250000000000000000000",
                [
                    "20000000000",
                    "200000000000",
                    "400000000000",
                    "600000000000",
                    "1000000000000",
                ],
                [
                    "9708737864077669902",
                    "97087378640776699029",
                    "194174757281553398058",
                    "291262135922330097087",
                    "485436893203883495145",
                ],
                [1, 2, 9, 17, 30],
            ),
            WBTC => (
                8,
                1,
                1_666_620_664_139,
                13,
                "184000114",
                2_500_000_000_000_000_000,
                "150000000",
                "300000000",
                [
                    "15000000000",
                    "200000000000",
                    "400000000000",
                    "500000000000",
                    "600000000000",
                ],
                [
                    "20261254",
                    "270150053",
                    "540300106",
                    "675375133",
                    "810450160",
                ],
                [1, 2, 12, 22, 33],
            ),
            USDT => (
                6,
                2,
                33_538_164,
                10,
                "245993243103",
                1_000_000_000_000_000_000,
                "300000000000",
                "600000000000",
                [
                    "1500000000000",
                    "1500001000000",
                    "1500002000000",
                    "1500003000000",
                    "2500004000000",
                ],
                [
                    "1501275000000",
                    "1501276000850",
                    "1501277001700",
                    "1501278002550",
                    "2502129003400",
                ],
                [1, 2, 3, 4, 500],
            ),
            CBBTC => (
                8,
                3,
                1_666_584_367_474,
                8,
                "157195244",
                2_500_000_000_000_000_000,
                "150000000",
                "300000000",
                [
                    "20000000000",
                    "200000000000",
                    "400000000000",
                    "600000000000",
                    "1000000000000",
                ],
                [
                    "27011849",
                    "270118492",
                    "540236985",
                    "810355478",
                    "1350592464",
                ],
                [1, 2, 9, 18, 30],
            ),
            _ => panic!("not a Kipseli base token"),
        };
        if p.token0 == USDC {
            p.decimals0 = 6;
            p.decimals1 = base_dec;
            p.vault_balance0 = U256::from(777_425_480_017u64);
            p.vault_balance1 = U256::from_str(base_balance).unwrap();
        } else {
            p.decimals0 = base_dec;
            p.decimals1 = 6;
            p.vault_balance0 = U256::from_str(base_balance).unwrap();
            p.vault_balance1 = U256::from(777_425_480_017u64);
        }
        p.chunk_index = chunk_index;
        p.price_q25 = U256::from(q25);
        p.spread = spread;
        p.lane_update_ts = 1_798_175_999;
        p.lane_slot = Some(15_945_998);
        p.lane_block = Some(26_705_255);
        p.target_block.store(26_705_255, Ordering::Relaxed);
        p.tier_buy_amounts = buy_amounts.map(|s| U256::from_str(s).unwrap());
        p.tier_sell_amounts = sell_amounts.map(|s| U256::from_str(s).unwrap());
        p.tier_buy_params = params.map(U256::from);
        p.tier_sell_params = params.map(U256::from);
        p.slippage_a = U256::from(a);
        p.target_balance = U256::from_str(target).unwrap();
        p.cap_balance = U256::from_str(cap).unwrap();
        p.min_slippage_in_bps = -3;
        p
    }

    #[test]
    fn all_four_pairs_match_current_snapshot_quotes() {
        for (base, sell_expected, buy_expected) in [
            (
                WETH,
                vec![
                    (10u128.pow(16), "15706924"),
                    (10u128.pow(17), "157069231"),
                    (10u128.pow(18), "1570690370"),
                ],
                vec![
                    (100u128 * 10u128.pow(6), "63658396869068743"),
                    (1000u128 * 10u128.pow(6), "636583740730391531"),
                    (10000u128 * 10u128.pow(6), "6365669651804388534"),
                ],
            ),
            (
                WBTC,
                vec![
                    (10u128.pow(6), "496628831"),
                    (10u128.pow(7), "4966107037"),
                    (10u128.pow(8), "49648902819"),
                ],
                vec![
                    (100u128 * 10u128.pow(6), "201316"),
                    (1000u128 * 10u128.pow(6), "2013169"),
                    (10000u128 * 10u128.pow(6), "20130795"),
                ],
            ),
            (
                USDT,
                vec![
                    (100u128 * 10u128.pow(6), "99953314"),
                    (1000u128 * 10u128.pow(6), "999533001"),
                    (10000u128 * 10u128.pow(6), "9995315033"),
                    (100000u128 * 10u128.pow(6), "99951228211"),
                ],
                vec![
                    (100u128 * 10u128.pow(6), "100034534"),
                    (1000u128 * 10u128.pow(6), "1000345022"),
                    (10000u128 * 10u128.pow(6), "10003417210"),
                    (50000u128 * 10u128.pow(6), "50016352160"),
                ],
            ),
            (
                CBBTC,
                vec![
                    (10u128.pow(6), "496666831"),
                    (10u128.pow(7), "4966536698"),
                    (10u128.pow(8), "49653199232"),
                ],
                vec![
                    (100u128 * 10u128.pow(6), "201321"),
                    (1000u128 * 10u128.pow(6), "2013223"),
                    (10000u128 * 10u128.pow(6), "20131375"),
                ],
            ),
        ] {
            let p = current_snapshot_fixture(base);
            for (amount, expected) in sell_expected {
                assert_eq!(
                    p.quote_exact_in(base, USDC, U256::from(amount)),
                    Some(U256::from_str(expected).unwrap()),
                    "sell {base} amount={amount}"
                );
            }
            for (amount, expected) in buy_expected {
                assert_eq!(
                    p.quote_exact_in(USDC, base, U256::from(amount)),
                    Some(U256::from_str(expected).unwrap()),
                    "buy {base} amount={amount}"
                );
            }
        }
    }

    fn quote_wrapper_swap_log(
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        amount_out: U256,
        block: u64,
    ) -> Log {
        // Same 10-word layout as the real quoteWrapper event (only topic0,
        // no indexed fields): tokenIn, tokenOut, amountIn, amountOut,
        // timestamp, recipient, timestamp, offset, empty bytes.
        let mut data = Vec::new();
        data.extend_from_slice(address_topic(token_in).as_slice());
        data.extend_from_slice(address_topic(token_out).as_slice());
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&amount_out.to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]); // block timestamp
        data.extend_from_slice(address_topic(Address::from([0x47u8; 20])).as_slice());
        data.extend_from_slice(&[0u8; 32]); // deadline/timestamp
        data.extend_from_slice(&U256::from(288u64).to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 64]); // empty trailing bytes
        Log {
            inner: alloy::primitives::Log {
                address: KIPSELI_QUOTE_WRAPPER_ADDRESS,
                data: LogData::new_unchecked(vec![KIPSELI_QUOTE_WRAPPER_SWAP_EVENT], data.into()),
            },
            block_number: Some(block),
            log_index: Some(1072),
            ..Default::default()
        }
    }

    fn wrapper_swapped_log(
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        amount_out: U256,
        block: u64,
    ) -> Log {
        let topics = vec![
            KIPSELI_SWAPPED_EVENT,
            address_topic(Address::from([0x11u8; 20])),
            address_topic(token_in),
            address_topic(token_out),
        ];
        let mut data = Vec::new();
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&amount_out.to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]);
        Log {
            inner: alloy::primitives::Log {
                address: KIPSELI_VENUE_ADDRESS,
                data: LogData::new_unchecked(topics, data.into()),
            },
            block_number: Some(block),
            log_index: Some(1072),
            ..Default::default()
        }
    }

    fn vault_transfer_log(
        token: Address,
        from: Address,
        to: Address,
        amount: U256,
        block: u64,
    ) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: token,
                data: LogData::new_unchecked(
                    vec![
                        KIPSELI_ERC20_TRANSFER_EVENT,
                        address_topic(from),
                        address_topic(to),
                    ],
                    amount.to_be_bytes::<32>().to_vec().into(),
                ),
            },
            block_number: Some(block),
            log_index: Some(1),
            ..Default::default()
        }
    }

    /// Apply the ERC20 settlement transfers + the quoteWrapper swap event for
    /// one swap, in on-chain order.
    fn apply_swap_logs(
        p: &mut KipseliPropPool,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        amount_out: U256,
        block: u64,
    ) {
        let vault = p.vault;
        let sender = Address::from([0x11u8; 20]);
        let recipient = Address::from([0x47u8; 20]);
        p.sync(&vault_transfer_log(
            token_in, sender, vault, amount_in, block,
        ))
        .unwrap();
        p.sync(&vault_transfer_log(
            token_out, vault, recipient, amount_out, block,
        ))
        .unwrap();
        p.sync(&quote_wrapper_swap_log(
            token_in, token_out, amount_in, amount_out, block,
        ))
        .unwrap();
    }

    #[test]
    fn real_block_26705255_swaps_match_in_sequence() {
        // Two real Kipseli swaps in block 26705255 (quoteWrapper events at
        // logIndex 1072 then 1129). The first is cbBTC->USDC; the second is
        // WBTC->USDC and its quote must see the USDC vault balance already
        // reduced by the first.
        let mut cb = current_snapshot_fixture(CBBTC);
        assert_eq!(
            cb.quote_exact_in(CBBTC, USDC, U256::from(9_175_764u64)),
            Some(U256::from(4_557_183_750u64))
        );
        apply_swap_logs(
            &mut cb,
            CBBTC,
            USDC,
            U256::from(9_175_764u64),
            U256::from(4_557_183_750u64),
            26_705_255,
        );

        let mut wbtc = current_snapshot_fixture(WBTC);
        apply_swap_logs(
            &mut wbtc,
            CBBTC,
            USDC,
            U256::from(9_175_764u64),
            U256::from(4_557_183_750u64),
            26_705_255,
        );
        assert_eq!(
            wbtc.quote_exact_in(WBTC, USDC, U256::from(794_813u64)),
            Some(U256::from(394_727_199u64))
        );
    }

    #[test]
    fn exact_out_is_minimal_inverse_of_exact_in() {
        let p = fixture();
        for target in [100_000u64, 1_000_000, 50_000_000].map(U256::from) {
            let amount_in = p.quote_exact_out(USDC, WETH, target).unwrap();
            assert!(p.quote_exact_in(USDC, WETH, amount_in).unwrap() >= target);
            if amount_in > U256::from(1u8) {
                assert!(
                    p.quote_exact_in(USDC, WETH, amount_in - U256::from(1u8))
                        .unwrap()
                        < target
                );
            }
        }
        let amount_in = p
            .quote_exact_out(WETH, USDC, U256::from(100_000_000u64))
            .unwrap();
        assert!(p.quote_exact_in(WETH, USDC, amount_in).unwrap() >= U256::from(100_000_000u64));
        assert!(
            p.quote_exact_in(WETH, USDC, amount_in - U256::from(1u8))
                .unwrap()
                < U256::from(100_000_000u64)
        );
    }

    fn address_topic(a: Address) -> B256 {
        let mut b = [0u8; 32];
        b[12..].copy_from_slice(a.as_slice());
        B256::from(b)
    }

    #[test]
    fn swap_transfers_and_quote_wrapper_event_update_vault_and_used() {
        let mut p = fixture();
        let before0 = p.vault_balance0;
        let before1 = p.vault_balance1;
        apply_swap_logs(
            &mut p,
            WETH,
            USDC,
            U256::from(10u8),
            U256::from(20u8),
            26_700_137,
        );
        // token0=USDC, token1=WETH. tokenIn WETH adds to token1; tokenOut USDC
        // subtracts from token0. WETH is this fixture's token1, so used[WETH]
        // lives in block_used1.
        assert_eq!(p.vault_balance0, before0 - U256::from(20u8));
        assert_eq!(p.vault_balance1, before1 + U256::from(10u8));
        assert_eq!(p.used_block, Some(26_700_137));
        assert_eq!(p.block_used1, U256::from(10u8));
    }

    #[test]
    fn quote_wrapper_swap_event_alone_only_updates_used_not_vault_balance() {
        let mut p = current_snapshot_fixture(CBBTC);
        let before0 = p.vault_balance0;
        let before1 = p.vault_balance1;
        p.sync(&quote_wrapper_swap_log(
            USDC,
            CBBTC,
            U256::from(3_995_343_743u64),
            U256::from(8_168_442u64),
            26_712_241,
        ))
        .unwrap();
        assert_eq!(p.vault_balance0, before0);
        assert_eq!(p.vault_balance1, before1);
        assert_eq!(p.used_block, Some(26_712_241));
        assert_eq!(p.block_used0, U256::from(3_995_343_743u64));
    }

    #[test]
    fn transfer_at_or_before_vault_snapshot_block_is_not_replayed() {
        let mut p = current_snapshot_fixture(CBBTC);
        p.vault_snapshot_block = 100;
        let before = p.vault_balance0;
        let before1 = p.vault_balance1;
        p.vault_ledger.anchor(100, before, before1);
        let recipient = Address::from([0x55u8; 20]);
        // Block 100 is already included in the snapshot → must be ignored.
        p.sync(&vault_transfer_log(
            USDC,
            p.vault,
            recipient,
            U256::from(5u64),
            100,
        ))
        .unwrap();
        assert_eq!(p.vault_balance0, before);
        // Block 101 happened after the snapshot → applied once.
        p.sync(&vault_transfer_log(
            USDC,
            p.vault,
            recipient,
            U256::from(5u64),
            101,
        ))
        .unwrap();
        assert_eq!(p.vault_balance0, before - U256::from(5u64));
        assert_eq!(
            p.vault_ledger.current(),
            (before - U256::from(5u64), before1)
        );
    }

    #[test]
    fn non_swap_vault_transfer_updates_balance_without_touching_used() {
        let mut p = current_snapshot_fixture(CBBTC);
        let before0 = p.vault_balance0;
        let before1 = p.vault_balance1;
        p.sync(&vault_transfer_log(
            USDC,
            p.vault,
            Address::from([0x55u8; 20]),
            U256::from(123u64),
            26_712_241,
        ))
        .unwrap();
        assert_eq!(p.vault_balance0, before0 - U256::from(123u64));
        assert_eq!(p.vault_balance1, before1);
        assert_eq!(p.block_used0, U256::ZERO);
        assert_eq!(p.block_used1, U256::ZERO);
        assert_eq!(p.used_block, None);
    }

    #[test]
    fn quote_wrapper_only_swap_updates_vault_balance_and_same_block_used() {
        // Real quoteWrapper event from block 26712241: USDC 3,995,343,743 ->
        // cbBTC 8,168,442. This swap bypassed KipseliPropAMMWrapper and has no
        // wrapper `Swapped`; the vault cbBTC balance fell from 191,991,137 at
        // block 26712230 to 183,822,695 at block 26712244.
        let mut p = current_snapshot_fixture(CBBTC);
        p.lane_block = Some(26_712_241);
        p.vault_balance1 = U256::from(191_991_137u64);
        let before_usdc = p.vault_balance0;
        apply_swap_logs(
            &mut p,
            USDC,
            CBBTC,
            U256::from(3_995_343_743u64),
            U256::from(8_168_442u64),
            26_712_241,
        );
        assert_eq!(p.vault_balance1, U256::from(183_822_695u64));
        assert_eq!(p.vault_balance0, before_usdc + U256::from(3_995_343_743u64));
        assert_eq!(p.used_block, Some(26_712_241));
        assert_eq!(p.block_used0, U256::from(3_995_343_743u64));

        // The quote's vault cap now uses the refreshed cbBTC balance.
        let amount = U256::from(100_000_000_000u64); // 100,000 USDC
        assert!(p.quote_exact_in_pre_cap(USDC, CBBTC, amount).unwrap() > p.vault_balance1);
        assert_eq!(
            p.quote_exact_in(USDC, CBBTC, amount),
            Some(U256::from(183_822_695u64))
        );
    }

    #[test]
    fn wrapper_swapped_event_does_not_double_count_quote_wrapper_ledger() {
        let mut p = current_snapshot_fixture(CBBTC);
        p.vault_balance1 = U256::from(191_991_137u64);
        let before_usdc = p.vault_balance0;
        let amount_in = U256::from(3_995_343_743u64);
        let amount_out = U256::from(8_168_442u64);
        apply_swap_logs(&mut p, USDC, CBBTC, amount_in, amount_out, 26_712_241);
        let after_usdc = p.vault_balance0;
        let after_cbbtc = p.vault_balance1;
        assert_eq!(after_cbbtc, U256::from(183_822_695u64));

        // The wrapper path emits both events; the wrapper `Swapped` must only
        // be a duplicate and must not debit the vault a second time.
        p.sync(&wrapper_swapped_log(
            USDC, CBBTC, amount_in, amount_out, 26_712_241,
        ))
        .unwrap();
        assert_eq!(p.vault_balance0, after_usdc);
        assert_eq!(p.vault_balance1, after_cbbtc);
        assert_eq!(p.block_used0, amount_in);
        assert_eq!(before_usdc + amount_in, after_usdc);
    }

    fn adjuster_log(topic0: B256, extra_topics: Vec<B256>, data: Vec<u8>) -> Log {
        let mut topics = vec![topic0];
        topics.extend(extra_topics);
        Log {
            inner: alloy::primitives::Log {
                address: KIPSELI_ADJUSTER_ADDRESS,
                data: LogData::new_unchecked(topics, data.into()),
            },
            block_number: Some(26_705_333),
            log_index: Some(1),
            ..Default::default()
        }
    }

    #[test]
    fn adjuster_bad_penalty_event_updates_global_parameter() {
        let mut p = fixture();
        p.bad_penalty_in_1m = U256::from(1_200_000u64);
        let log = adjuster_log(
            KIPSELI_BAD_PENALTY_SET_EVENT,
            vec![address_topic(Address::from([0x22u8; 20]))],
            U256::from(1_400_000u64).to_be_bytes::<32>().to_vec(),
        );
        p.sync(&log).unwrap();
        assert_eq!(p.bad_penalty_in_1m, U256::from(1_400_000u64));
    }

    #[test]
    fn sync_events_use_quote_wrapper_swap_not_wrapper_swapped() {
        let events = fixture().sync_events();
        assert_eq!(events.len(), 4);
        assert!(events.contains(&KIPSELI_QUOTE_WRAPPER_SWAP_EVENT));
        assert!(events.contains(&KIPSELI_ERC20_TRANSFER_EVENT));
        assert!(!events.contains(&KIPSELI_SWAPPED_EVENT));
    }

    #[test]
    fn adjuster_curve_event_updates_only_matching_base() {
        let mut p = fixture();
        p.slippage_a = U256::from(15u128) * U256::from(10u128).pow(U256::from(17u8));
        let mut data = Vec::new();
        let new_a = U256::from(2u128) * U256::from(10u128).pow(U256::from(18u8));
        data.extend_from_slice(&new_a.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let log = adjuster_log(
            KIPSELI_CURVE_SET_EVENT,
            vec![
                address_topic(WETH),
                address_topic(Address::from([0x22u8; 20])),
            ],
            data,
        );
        p.sync(&log).unwrap();
        assert_eq!(p.slippage_a, new_a);
        p.slippage_a = U256::ZERO;
        let mut wrong = Vec::new();
        wrong.extend_from_slice(&U256::from(1u8).to_be_bytes::<32>());
        wrong.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let log = adjuster_log(
            KIPSELI_CURVE_SET_EVENT,
            vec![
                address_topic(WBTC),
                address_topic(Address::from([0x22u8; 20])),
            ],
            wrong,
        );
        p.sync(&log).unwrap();
        assert_eq!(p.slippage_a, U256::ZERO);
    }

    #[test]
    fn same_block_used_volume_matches_block_26705386_engine() {
        // Measured at block 26705386 after a WBTC->USDC swap of 2,585,727:
        // the second quote uses used[WBTC]=2585727.
        let mut p = current_snapshot_fixture(WBTC);
        p.price_q25 = U256::from(1_669_403_253_281u64);
        p.spread = 14;
        p.lane_block = Some(26_705_386);
        p.used_block = Some(26_705_386);
        p.block_used0 = U256::from(2_585_727u64);
        assert_eq!(
            p.stage1_out(WBTC, U256::from(10_000_000u64)),
            Some(U256::from(4_975_021_545u64))
        );

        // Buy side: used[USDC]=1,000,000,000 for a 10,000 USDC quote.
        p.block_used0 = U256::ZERO;
        p.block_used1 = U256::from(1_000_000_000u64);
        assert_eq!(
            p.stage1_out(KIPSELI_USDC, U256::from(10_000_000_000u64)),
            Some(U256::from(20_096_180u64))
        );

        // A used value from another block must be ignored.
        p.used_block = Some(26_705_385);
        assert_eq!(
            p.stage1_out(KIPSELI_USDC, U256::from(10_000_000_000u64)),
            Some(U256::from(20_096_239u64))
        );
    }

    #[test]
    fn same_block_used_volume_resets_per_block_and_accumulates() {
        let mut p = fixture();
        p.lane_block = Some(100);
        p.used_block = None;
        p.record_block_used(WETH, U256::from(5u8), 100);
        p.record_block_used(WETH, U256::from(7u8), 100);
        assert_eq!(p.used_for_token(WETH), U256::from(12u8));
        p.record_block_used(WETH, U256::from(9u8), 101);
        assert_eq!(p.used_for_token(WETH), U256::ZERO); // new block, lane still 100
        assert_eq!(p.block_used1, U256::from(9u8));
        p.record_block_used(WETH, U256::from(1u8), 100);
        assert_eq!(p.block_used1, U256::from(9u8)); // old block ignored
    }
}
