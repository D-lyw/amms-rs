//! Jolt propAMM (Ethereum mainnet).
//!
//! Pricing comes from the `PrioUpdateRegistry` lane word carried by Titan v2
//! stateOverride; vault balances come from ERC20 `Transfer` + `balanceOf`
//! snapshots. `last_synced_block` is only an idempotency watermark, never a
//! freshness signal.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
};
use crate::dispatch::amm::AMM;

pub mod batch;
pub mod factory;
pub mod ledger;
pub mod math;
pub mod titan;
pub mod types;

pub use ledger::{JoltLedgerApply, JoltVaultDelta, JoltVaultLedger};
pub use types::{
    decode_jolt_lane_word, decode_jolt_slot0, encode_jolt_lane_word, encode_jolt_slot0,
    jolt_block_time, jolt_lane_base, jolt_lane_index, jolt_virtual_address, JoltSlot0,
    JoltSnapshot, JOLT_CHAIN_ID, JOLT_IMPLEMENTATION_ADDRESS, JOLT_REGISTRY_ADDRESS,
    JOLT_VAULT_ADDRESS, JOLT_VENUE_ADDRESS,
};

/// ERC20 Transfer(address,address,uint256) topic.
pub const JOLT_TRANSFER_EVENT: B256 =
    alloy::primitives::b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoltPropPool {
    pub venue_address: Address,
    pub vault_address: Address,
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    pub slot0: JoltSlot0,
    pub update_timestamp: u32,
    pub max_balance0: U256,
    pub max_balance1: U256,
    pub balance_ledger: JoltVaultLedger,
    #[serde(default)]
    pub quote_slot: Option<u64>,
    #[serde(default)]
    pub quote_block: Option<u64>,
    #[serde(default)]
    pub pair_sequence: U256,
    pub last_synced_block: u64,
    pub created_block: u64,
    pub virtual_address: Address,
    pub chain_id: u64,
    #[serde(default = "default_true")]
    pub pair_listed: bool,
    /// 最近一次链上 metadata 快照（maxBalance/pair_listed）的块。
    #[serde(default)]
    pub metadata_snapshot_block: u64,
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl JoltPropPool {
    pub fn new(venue_address: Address, token_a: Address, token_b: Address) -> Self {
        let (token0, token1) = types::sorted_jolt_tokens(token_a, token_b);
        Self {
            venue_address,
            vault_address: JOLT_VAULT_ADDRESS,
            token0,
            token1,
            decimals0: 0,
            decimals1: 0,
            slot0: JoltSlot0::default(),
            update_timestamp: 0,
            max_balance0: U256::ZERO,
            max_balance1: U256::ZERO,
            balance_ledger: JoltVaultLedger::new(),
            quote_slot: None,
            quote_block: None,
            pair_sequence: U256::ZERO,
            last_synced_block: 0,
            created_block: 0,
            virtual_address: jolt_virtual_address(venue_address, token0, token1),
            chain_id: JOLT_CHAIN_ID,
            pair_listed: true,
            metadata_snapshot_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address = jolt_virtual_address(self.venue_address, self.token0, self.token1);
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

    pub fn bal0(&self) -> U256 {
        self.balance_ledger.current().0
    }

    pub fn bal1(&self) -> U256 {
        self.balance_ledger.current().1
    }

    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    pub fn quote_target_block(&self) -> Option<u64> {
        if let Some(head) = &self.processed_head {
            let h = head.load(Ordering::Relaxed);
            (h != 0).then(|| h.saturating_add(1))
        } else {
            let t = self.target_block.load(Ordering::Relaxed);
            (t != 0).then_some(t)
        }
    }

    /// Titan-provided quote must belong to the next block and the lane's
    /// updateTimestamp must equal that slot's block time.
    pub fn quote_is_fresh(&self) -> bool {
        if !self.pair_listed {
            return false;
        }
        let (Some(slot), Some(block)) = (self.quote_slot, self.quote_block) else {
            return false;
        };
        let Some(target) = self.quote_target_block() else {
            return false;
        };
        block == target && self.update_timestamp == jolt_block_time(slot) as u32
    }

    /// `Some(true)` means token0 -> token1.
    pub fn direction(&self, token_in: Address, token_out: Address) -> Option<bool> {
        if token_in == token_out {
            return None;
        }
        if token_in == self.token0 && token_out == self.token1 {
            Some(true)
        } else if token_in == self.token1 && token_out == self.token0 {
            Some(false)
        } else {
            None
        }
    }

    /// Apply a block-anchored on-chain bootstrap snapshot.
    ///
    /// This clears the Titan quote identity: an old chain slot0 is not a
    /// next-block quote.
    pub fn apply_snapshot(&mut self, snap: &JoltSnapshot) -> Result<(), AMMError> {
        if snap.block == 0 {
            return Err(AMMError::Msg("jolt: snapshot block is zero".into()));
        }
        self.slot0 = snap.slot0;
        self.update_timestamp = snap.update_timestamp;
        self.max_balance0 = snap.max_balance0;
        self.max_balance1 = snap.max_balance1;
        self.quote_slot = None;
        self.quote_block = None;
        self.pair_sequence = U256::ZERO;
        let _ = self.balance_ledger.rebase(snap.block, snap.bal0, snap.bal1);
        self.last_synced_block = self.last_synced_block.max(snap.block);
        self.pair_listed = true;
        Ok(())
    }

    pub fn mark_unlisted(&mut self) {
        self.pair_listed = false;
    }

    /// Pure math quote with chain `quote`'s revert conditions (no freshness).
    pub fn quote_exact_in(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.is_token(token_in) {
            return Err(AMMError::TokenNotFound(token_in));
        }
        if !self.is_token(token_out) {
            return Err(AMMError::TokenNotFound(token_out));
        }
        if !self.pair_listed {
            return Err(AMMError::Msg("jolt: pair is not listed".into()));
        }
        let zero_for_one = self
            .direction(token_in, token_out)
            .ok_or_else(|| AMMError::Msg("jolt: token_in and token_out must differ".into()))?;
        if amount_in.is_zero() {
            return Err(AMMError::Msg("jolt: ZeroAmount".into()));
        }
        let (bal0, bal1) = self.balance_ledger.current();
        let (bal_in, bal_out, max_in) = if zero_for_one {
            (bal0, bal1, self.max_balance0)
        } else {
            (bal1, bal0, self.max_balance1)
        };
        if !max_in.is_zero() {
            let limit = max_in.saturating_sub(bal_in);
            if amount_in > limit {
                return Err(AMMError::Msg("jolt: MaxBalanceExceeded".into()));
            }
        }
        let out = math::quote_exact_in(&self.slot0, bal0, bal1, amount_in, zero_for_one)
            .ok_or_else(|| AMMError::Msg("jolt: invalid state / arithmetic overflow".into()))?;
        if out.is_zero() {
            return Err(AMMError::Msg("jolt: ZeroAmount".into()));
        }
        if out > bal_out {
            return Err(AMMError::Msg("jolt: InsufficientBalance".into()));
        }
        Ok(out)
    }

    /// Pure math quoteExactOut with chain `quoteExactOut`'s revert order:
    /// ZeroAmount -> InsufficientBalance -> compute amountIn -> MaxBalanceExceeded.
    pub fn quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if !self.is_token(token_in) {
            return Err(AMMError::TokenNotFound(token_in));
        }
        if !self.is_token(token_out) {
            return Err(AMMError::TokenNotFound(token_out));
        }
        if !self.pair_listed {
            return Err(AMMError::Msg("jolt: pair is not listed".into()));
        }
        let zero_for_one = self
            .direction(token_in, token_out)
            .ok_or_else(|| AMMError::Msg("jolt: token_in and token_out must differ".into()))?;
        if amount_out.is_zero() {
            return Err(AMMError::Msg("jolt: ZeroAmount".into()));
        }
        let (bal0, bal1) = self.balance_ledger.current();
        let (bal_in, bal_out, max_in) = if zero_for_one {
            (bal0, bal1, self.max_balance0)
        } else {
            (bal1, bal0, self.max_balance1)
        };
        if amount_out > bal_out {
            return Err(AMMError::Msg("jolt: InsufficientBalance".into()));
        }
        let amount_in = math::quote_exact_out(&self.slot0, bal0, bal1, amount_out, zero_for_one)
            .ok_or_else(|| AMMError::Msg("jolt: invalid state / arithmetic overflow".into()))?;
        if !max_in.is_zero() {
            let limit = max_in.saturating_sub(bal_in);
            if amount_in > limit {
                return Err(AMMError::Msg("jolt: MaxBalanceExceeded".into()));
            }
        }
        Ok(amount_in)
    }

    fn unit_value(decimals: u8) -> Option<U256> {
        let mut v = U256::from(1u64);
        for _ in 0..decimals {
            v = v.checked_mul(U256::from(10u64))?;
        }
        Some(v)
    }

    fn u256_to_f64(v: U256) -> Result<f64, AMMError> {
        v.to_string()
            .parse::<f64>()
            .map_err(|_| AMMError::Msg("jolt: f64 conversion failed".into()))
    }

    pub fn calculate_price_ref(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Result<f64, AMMError> {
        if !self.quote_is_fresh() {
            return Err(AMMError::Msg("jolt: stale quote".into()));
        }
        if !(base_token == self.token0 && quote_token == self.token1)
            && !(base_token == self.token1 && quote_token == self.token0)
        {
            return Err(AMMError::TokenNotFound(base_token));
        }
        let dec_in = self.token_decimals(base_token);
        let dec_out = self.token_decimals(quote_token);
        let probe = Self::unit_value(dec_in).ok_or(AMMError::ArithmeticError)?;
        let out = self.quote_exact_in(base_token, quote_token, probe)?;
        let out_f = Self::u256_to_f64(out)?;
        let mut scale = 1.0f64;
        for _ in 0..dec_out {
            scale /= 10.0;
        }
        Ok(out_f * scale)
    }

    /// Merge a pinned chain snapshot refresh into this pool.
    ///
    /// The Titan lane (`slot0` / `quote_*` / `pair_sequence`) is preserved.
    /// `maxBalance`, vault balances and the pair-active flag are the periodic
    /// fields. A valid chain lane from the refresh can reactivate a pair that
    /// was initially unlisted, which Titan snapshots alone cannot do because
    /// they do not own `pair_listed`.
    pub fn merge_reconcile_snapshot(&mut self, refreshed: &Self, snapshot_block: u64) -> bool {
        let metadata_ok = snapshot_block >= self.metadata_snapshot_block;
        // Static identity is not a reconcile responsibility.
        if self.venue_address != refreshed.venue_address
            || self.vault_address != refreshed.vault_address
            || self.token0 != refreshed.token0
            || self.token1 != refreshed.token1
            || self.decimals0 != refreshed.decimals0
            || self.decimals1 != refreshed.decimals1
        {
            tracing::warn!(
                target: "amms::jolt_prop::reconcile",
                pool = %self.virtual_address,
                snapshot_block,
                "jolt reconcile: static identity changed; skipping merge"
            );
            return false;
        }
        let mut changed = false;

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        if metadata_ok {
            assign_if_changed!(max_balance0);
            assign_if_changed!(max_balance1);
        }

        // The refreshed pool was produced by init_batch at this exact block and
        // its ledger may already carry redo entries newer than snapshot_block.
        // Rebase with the **anchor** balances, not the refreshed current
        // balance, otherwise the live ledger preserves the same newer entries
        // a second time.
        if refreshed.balance_ledger.anchor_block() == snapshot_block {
            let (snap0, snap1) = refreshed.balance_ledger.anchor_balances();
            let before = self.balance_ledger.current();
            let apply = self.balance_ledger.rebase(snapshot_block, snap0, snap1);
            if !matches!(
                apply,
                JoltLedgerApply::SkippedStale | JoltLedgerApply::SkippedNoBlock
            ) && self.balance_ledger.current() != before
            {
                changed = true;
            }
        }

        // A chain lane present at the pinned block proves the pair is active.
        // If the chain lane is absent, only clear the flag when there is no
        // already-fresh Titan quote to preserve.
        if metadata_ok {
            if refreshed.pair_listed {
                if !self.pair_listed {
                    self.pair_listed = true;
                    changed = true;
                }
            } else if self.pair_listed && !self.quote_is_fresh() {
                self.pair_listed = false;
                changed = true;
            }
        }

        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}

impl Default for JoltPropPool {
    fn default() -> Self {
        Self::new(JOLT_VENUE_ADDRESS, Address::ZERO, Address::ZERO)
    }
}

impl AutomatedMarketMaker for JoltPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![JOLT_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![JOLT_TRANSFER_EVENT]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let Some(topic0) = log.topics().first().copied() else {
            return Ok(SyncAction::None);
        };
        if topic0 != JOLT_TRANSFER_EVENT {
            return Ok(SyncAction::None);
        }
        let topics = log.topics();
        if topics.len() < 3 {
            return Ok(SyncAction::None);
        }
        let token = log.address();
        let token_is_token0 = if token == self.token0 {
            true
        } else if token == self.token1 {
            false
        } else {
            return Ok(SyncAction::None);
        };
        let data = log.data().data.as_ref();
        if data.len() < 32 {
            return Ok(SyncAction::None);
        }
        let from = Address::from_word(topics[1]);
        let to = Address::from_word(topics[2]);
        let amount = U256::from_be_slice(&data[..32]);
        let Some(block) = log.block_number else {
            return Err(AMMError::Msg(
                "jolt: Transfer log missing block_number".into(),
            ));
        };
        if self.balance_ledger.record_transfer(
            block,
            token_is_token0,
            from,
            to,
            amount,
            self.vault_address,
        ) {
            self.set_last_synced_block(block);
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
        self.calculate_price_ref(base_token, quote_token)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.quote_is_fresh()
            && self.slot0.x != 0
            && self.bal0() > U256::ZERO
            && self.bal1() > U256::ZERO
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.quote_is_fresh() {
            return Err(AMMError::Msg("jolt: stale quote".into()));
        }
        let out = self.quote_exact_in(base_token, quote_token, amount_in)?;
        if out.is_zero() {
            return Err(AMMError::Msg("jolt: ZeroAmount".into()));
        }
        Ok(out)
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if !self.quote_is_fresh() {
            return Err(AMMError::Msg("jolt: stale quote".into()));
        }
        self.quote_exact_out(base_token, quote_token, amount_out)
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(base_token, quote_token, amount_in)?;
        let zero_for_one = self
            .direction(base_token, quote_token)
            .ok_or_else(|| AMMError::Msg("jolt: invalid direction".into()))?;
        let sim_block = self
            .last_synced_block
            .max(self.balance_ledger.anchor_block())
            .saturating_add(1);
        let amount_in_i = i128::try_from(amount_in)
            .map_err(|_| AMMError::Msg("jolt: simulate amount_in exceeds i128".into()))?;
        let out_i = i128::try_from(out)
            .map_err(|_| AMMError::Msg("jolt: simulate amount_out exceeds i128".into()))?;
        if zero_for_one {
            self.balance_ledger.record(sim_block, amount_in_i, -out_i);
        } else {
            self.balance_ledger.record(sim_block, -out_i, amount_in_i);
        }
        Ok(out)
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms =
            batch::init_batch::<N, P>(vec![AMM::JoltPropPool(self)], block_number, provider)
                .await?;
        match amms.pop() {
            Some(AMM::JoltPropPool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg("jolt: init produced no pool".into())),
        }
    }
}
