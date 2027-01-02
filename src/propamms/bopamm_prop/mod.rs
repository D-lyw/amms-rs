//! bopAMM (BopAmm) propAMM — Ethereum mainnet, one pool per asset/USDC pair.
//!
//! A `BopAmmPropPool` is a **two-token** pool: base asset ↔ USDC.  The
//! on-chain BopAmm (single contract, five asset lanes) is decomposed into five
//! direct StateSpace pools with virtual addresses.  Cross asset→asset quotes
//! are the composition of two such direct pools (or the pure helper
//! [`math::quote_cross`]); they are not a separate pool.
//!
//! Pricing state comes from the shared `PrioUpdateRegistry` lane carried by
//! Titan v2 `stateOverride`; the lane is multi-maker (see docs/bopamm_prop).
//! Same-block lot deduction uses `MakerFill` events (per maker, per leg).
//! Freshness is `lane_block == processed_head + 1` and
//! `updateTimestamp == block_time(slot)`; `last_synced_block` is never used
//! as a freshness signal.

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
pub mod math;
pub mod titan;
pub mod types;

pub use math::{
    apply_fills, apply_maker_fill, quote_cross, quote_direct, BopAmmLaneSpec, BopAmmLevelFill,
    BopAmmQuoteError, BopAmmSide, BopAmmWalk,
};
pub use types::{
    bopamm_block_time, bopamm_lane_base, bopamm_slot_plus, bopamm_virtual_address,
    decode_bopamm_book, encode_bopamm_lane, BopAmmBook, BopAmmLevel, BopAmmMaker,
    BOPAMM_BEACON_GENESIS_TS, BOPAMM_CHAIN_ID, BOPAMM_MAKER_FILL_EVENT, BOPAMM_PAUSED_EVENT,
    BOPAMM_PRICING_ADDRESS, BOPAMM_REGISTRY_ADDRESS, BOPAMM_ROUTER_ADDRESS, BOPAMM_SECS_PER_SLOT,
    BOPAMM_SWAPPED_EVENT, BOPAMM_UNPAUSED_EVENT, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS,
};

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One direct asset/USDC bopAMM pool (StateSpace entry).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BopAmmPropPool {
    /// BopAmm core contract (MakerFill / Paused emitter and Titan quoteAddress).
    pub venue: Address,
    pub pricing: Address,
    pub registry: Address,
    pub usdc: Address,
    /// Canonically sorted token addresses (one is USDC, one is the base asset).
    pub token0: Address,
    pub token1: Address,
    /// The non-USDC asset token.
    pub base_token: Address,
    pub asset_id: u8,
    pub decimals0: u8,
    pub decimals1: u8,
    pub tick_size: u32,
    pub lot_size: U256,
    pub asset_min_base: U256,
    #[serde(default)]
    pub book: Option<BopAmmBook>,
    #[serde(default)]
    pub lane_slot: Option<u64>,
    #[serde(default)]
    pub lane_block: Option<u64>,
    #[serde(default)]
    pub pair_sequence: U256,
    /// Block on which a MakerFill already mutated this lane (snapshot race guard).
    #[serde(default)]
    pub dirty_block: Option<u64>,
    /// Full lane words of the canonical parent state for the current target
    /// block.  Titan stateOverride is a delta over that parent: a missing lane
    /// word means "unchanged from parent" (not zero, not necessarily equal to
    /// our previous sequence's book).  Used only as merge base, never quoted.
    #[serde(default)]
    pub lane_base_words: Option<Vec<U256>>,
    #[serde(default)]
    pub paused: bool,
    /// 最近一次链上 metadata 快照（tick/lot/assetMinBase）的块。
    #[serde(default)]
    pub metadata_snapshot_block: u64,
    pub last_synced_block: u64,
    pub created_block: u64,
    pub virtual_address: Address,
    pub chain_id: u64,
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl BopAmmPropPool {
    pub fn new(venue: Address, token_a: Address, token_b: Address) -> Self {
        let (token0, token1) = types::sorted_bopamm_tokens(token_a, token_b);
        let usdc = BOPAMM_USDC_ADDRESS;
        let base_token = if token0 == usdc { token1 } else { token0 };
        Self {
            venue,
            pricing: BOPAMM_PRICING_ADDRESS,
            registry: BOPAMM_REGISTRY_ADDRESS,
            usdc,
            token0,
            token1,
            base_token,
            asset_id: 0,
            decimals0: 0,
            decimals1: 0,
            tick_size: 0,
            lot_size: U256::ZERO,
            asset_min_base: U256::ZERO,
            book: None,
            lane_slot: None,
            lane_block: None,
            pair_sequence: U256::ZERO,
            dirty_block: None,
            lane_base_words: None,
            paused: false,
            metadata_snapshot_block: 0,
            last_synced_block: 0,
            created_block: 0,
            virtual_address: types::bopamm_virtual_address(venue, token0, token1),
            chain_id: BOPAMM_CHAIN_ID,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address = types::bopamm_virtual_address(self.venue, self.token0, self.token1);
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

    pub fn lane_spec(&self) -> BopAmmLaneSpec {
        BopAmmLaneSpec {
            decimals: if self.base_token == self.token0 {
                self.decimals0
            } else {
                self.decimals1
            },
            tick_size: self.tick_size,
            lot_size: self.lot_size,
            asset_min_base: self.asset_min_base,
        }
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

    /// Titan-provided quote must belong to the next target block and its lane
    /// timestamp must equal that slot's block time (MAX_AGE/LEAD_TIME = 0).
    /// `now_secs` is passed explicitly for block-boundary tests / live sampling.
    pub fn quote_is_fresh_at(&self, now_secs: u64) -> bool {
        let (Some(book), Some(slot), Some(block)) = (&self.book, self.lane_slot, self.lane_block)
        else {
            return false;
        };
        let Some(target) = self.quote_target_block() else {
            return false;
        };
        if block != target {
            return false;
        }
        let slot_time = bopamm_block_time(slot);
        if book.update_timestamp as u64 != slot_time {
            return false;
        }
        now_secs <= slot_time
    }

    /// Wall-clock variant used by `simulate_swap`.
    pub fn quote_is_fresh(&self) -> bool {
        self.quote_is_fresh_at(unix_now())
    }

    /// `Some(true)` = without-USDC side.. Deprecated naming avoided: use
    /// [`Self::direct_side`].
    pub fn direct_side(&self, token_in: Address, token_out: Address) -> Option<BopAmmSide> {
        if token_in == token_out {
            return None;
        }
        if token_in == self.base_token && token_out == self.usdc {
            Some(BopAmmSide::SellBase)
        } else if token_in == self.usdc && token_out == self.base_token {
            Some(BopAmmSide::BuyBase)
        } else {
            None
        }
    }

    fn quote_error(e: BopAmmQuoteError) -> AMMError {
        AMMError::Msg(e.message().to_string())
    }

    /// Pure exact-in quote for this direct pair (no freshness / paused gate).
    /// Requires a decoded book (normally only after a fresh Titan snapshot).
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
        let Some(side) = self.direct_side(token_in, token_out) else {
            return Err(AMMError::Msg(
                "bopamm: token_in/token_out must be this pool's base and USDC".into(),
            ));
        };
        let Some(book) = self.book.as_ref() else {
            return Err(AMMError::Msg(
                "bopamm: no book (waiting Titan snapshot)".into(),
            ));
        };
        let walk = math::quote_direct(book, &self.lane_spec(), side, amount_in)
            .map_err(Self::quote_error)?;
        Ok(walk.amount_out)
    }

    fn walk_with_side(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<(BopAmmWalk, BopAmmSide), AMMError> {
        if token_in == token_out {
            return Err(AMMError::Msg("bopamm: token_in == token_out".into()));
        }
        let Some(side) = self.direct_side(token_in, token_out) else {
            return Err(AMMError::TokenNotFound(token_in));
        };
        if self.paused {
            return Err(AMMError::Msg("bopamm: paused".into()));
        }
        if !self.quote_is_fresh() {
            return Err(AMMError::Msg("bopamm: stale / no next-block quote".into()));
        }
        let Some(book) = self.book.as_ref() else {
            return Err(AMMError::Msg("bopamm: no book".into()));
        };
        let walk = math::quote_direct(book, &self.lane_spec(), side, amount_in)
            .map_err(Self::quote_error)?;
        Ok((walk, side))
    }

    pub fn has_any_level(&self, is_buy: bool) -> bool {
        let Some(book) = self.book.as_ref() else {
            return false;
        };
        book.makers.iter().any(|m| {
            let levels = if is_buy { &m.asks } else { &m.bids };
            levels.iter().any(|l| l.lots != 0)
        })
    }

    fn best_prices_ticks(&self) -> Option<(Option<u32>, Option<u32>)> {
        let book = self.book.as_ref()?;
        let mut best_bid: Option<u32> = None;
        let mut best_ask: Option<u32> = None;
        for maker in &book.makers {
            for i in 0..5 {
                let ask = maker.asks[i];
                if ask.lots != 0 {
                    let p = ask.price_ticks(maker.base_price_ticks, true)?;
                    best_ask = Some(best_ask.map_or(p, |x| x.min(p)));
                }
                let bid = maker.bids[i];
                if bid.lots != 0 {
                    let p = bid.price_ticks(maker.base_price_ticks, false)?;
                    best_bid = Some(best_bid.map_or(p, |x| x.max(p)));
                }
            }
        }
        Some((best_bid, best_ask))
    }
}

impl BopAmmPropPool {
    /// Merge a pinned config/paused snapshot into the live pool.
    ///
    /// The Titan book is the quote source, so it is never copied from this
    /// chain refresh. Only tick/lot/min-base are reconcile-owned; paused is an
    /// event field, and deployment identity/decimals are not rewritten here.
    pub fn merge_reconcile_snapshot(&mut self, refreshed: &Self, snapshot_block: u64) -> bool {
        if snapshot_block < self.metadata_snapshot_block {
            return false;
        }
        // Static deployment identity is not reconciled.
        if self.venue != refreshed.venue
            || self.pricing != refreshed.pricing
            || self.registry != refreshed.registry
            || self.usdc != refreshed.usdc
            || self.token0 != refreshed.token0
            || self.token1 != refreshed.token1
            || self.base_token != refreshed.base_token
            || self.asset_id != refreshed.asset_id
            || self.decimals0 != refreshed.decimals0
            || self.decimals1 != refreshed.decimals1
        {
            tracing::warn!(
                target: "amms::bopamm_prop::reconcile",
                pool = %self.virtual_address,
                snapshot_block,
                "bopamm reconcile: static identity changed; skipping merge"
            );
            return false;
        }
        let mut changed = false;
        let config_changed = self.tick_size != refreshed.tick_size
            || self.lot_size != refreshed.lot_size
            || self.asset_min_base != refreshed.asset_min_base;

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        assign_if_changed!(tick_size);
        assign_if_changed!(lot_size);
        assign_if_changed!(asset_min_base);

        if config_changed {
            if self.book.is_some()
                || self.lane_slot.is_some()
                || self.lane_block.is_some()
                || self.pair_sequence != U256::ZERO
                || self.dirty_block.is_some()
                || self.lane_base_words.is_some()
            {
                changed = true;
            }
            self.book = None;
            self.lane_slot = None;
            self.lane_block = None;
            self.pair_sequence = U256::ZERO;
            self.dirty_block = None;
            self.lane_base_words = None;
        }

        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}

impl Default for BopAmmPropPool {
    fn default() -> Self {
        Self::new(BOPAMM_VENUE_ADDRESS, BOPAMM_USDC_ADDRESS, Address::ZERO)
    }
}

impl AutomatedMarketMaker for BopAmmPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![BOPAMM_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            BOPAMM_MAKER_FILL_EVENT,
            BOPAMM_PAUSED_EVENT,
            BOPAMM_UNPAUSED_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let Some(topic0) = log.topics().first().copied() else {
            return Ok(SyncAction::None);
        };
        if log.address() != self.venue {
            return Ok(SyncAction::None);
        }
        if topic0 == BOPAMM_PAUSED_EVENT {
            self.paused = true;
            return Ok(SyncAction::None);
        }
        if topic0 == BOPAMM_UNPAUSED_EVENT {
            self.paused = false;
            return Ok(SyncAction::None);
        }
        if topic0 != BOPAMM_MAKER_FILL_EVENT {
            return Ok(SyncAction::None);
        }

        let topics = log.topics();
        let data = log.data().data.as_ref();
        if topics.len() < 4 || data.len() < 64 {
            return Ok(SyncAction::None);
        }
        let maker_id = match u8::try_from(U256::from_be_bytes(topics[1].0)) {
            Ok(id) => id,
            Err(_) => return Ok(SyncAction::Resync),
        };
        let token_in = Address::from_word(topics[2]);
        let token_out = Address::from_word(topics[3]);
        let amount_in = U256::from_be_slice(&data[..32]);
        let amount_out = U256::from_be_slice(&data[32..64]);

        let (side, consumed_base) = if token_in == self.base_token && token_out == self.usdc {
            (BopAmmSide::SellBase, amount_in)
        } else if token_in == self.usdc && token_out == self.base_token {
            (BopAmmSide::BuyBase, amount_out)
        } else {
            // For a cross swap the BopAmm source itself emits per-leg
            // MakerFill logs against USDC; other token pairs cannot mutate
            // this direct pool's lane.
            return Ok(SyncAction::None);
        };

        let Some(block) = log.block_number else {
            return Err(AMMError::Msg(
                "bopamm: MakerFill log missing block_number".into(),
            ));
        };
        if self.lane_block != Some(block) {
            return Ok(SyncAction::None);
        }
        let Some(mut book) = self.book.take() else {
            return Ok(SyncAction::Resync);
        };
        let Some(maker_index) = book.makers.iter().position(|m| m.maker_id == maker_id) else {
            self.book = Some(book);
            tracing::warn!(
                target: "amms::bopamm_prop",
                pool = %self.virtual_address,
                maker_id,
                block,
                "bopamm: MakerFill references unknown maker; requesting resync"
            );
            return Ok(SyncAction::Resync);
        };
        if !math::apply_maker_fill(&mut book, side, maker_index, consumed_base, self.lot_size) {
            // State drift: do not silently keep a book that no longer explains
            // chain events. Drop it until the next snapshot.
            return Ok(SyncAction::Resync);
        }
        self.book = Some(book);
        self.dirty_block = Some(block);
        self.set_last_synced_block(block);
        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token0, self.token1]
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token)
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        if !self.is_token(base_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(quote_token));
        }
        if base_token == quote_token {
            return Ok(1.0);
        }
        if !self.quote_is_fresh() {
            return Err(AMMError::Msg("bopamm: stale quote".into()));
        }
        let Some((best_bid, best_ask)) = self.best_prices_ticks() else {
            return Err(AMMError::Msg("bopamm: no book".into()));
        };
        let (bid, ask) = match (best_bid, best_ask) {
            (Some(b), Some(a)) => (b as f64, a as f64),
            (Some(b), None) => (b as f64, b as f64),
            (None, Some(a)) => (a as f64, a as f64),
            (None, None) => return Err(AMMError::Msg("bopamm: empty book".into())),
        };
        // Human USDC per 1 whole base: priceTicks * tickSize / 10^USDC_decimals.
        let mid = (bid + ask) * 0.5 * self.tick_size as f64 / 1_000_000.0;
        if !mid.is_finite() || mid <= 0.0 {
            return Err(AMMError::Msg("bopamm: invalid mid".into()));
        }
        if base_token == self.base_token {
            Ok(mid)
        } else {
            Ok(1.0 / mid)
        }
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.quote_is_fresh()
            && !self.paused
            && self.has_any_level(true)
            && self.has_any_level(false)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.is_token(base_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(quote_token));
        }
        let (walk, _) = self.walk_with_side(base_token, quote_token, amount_in)?;
        Ok(walk.amount_out)
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let (walk, side) = self.walk_with_side(base_token, quote_token, amount_in)?;
        let mut book = self
            .book
            .clone()
            .ok_or_else(|| AMMError::Msg("bopamm: no book".into()))?;
        math::apply_fills(&mut book, side, &walk.fills, self.lot_size);
        self.book = Some(book);
        self.dirty_block = self.lane_block;
        Ok(walk.amount_out)
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms =
            batch::init_batch::<N, P>(vec![AMM::BopAmmPropPool(self)], block_number, provider)
                .await?;
        match amms.pop() {
            Some(AMM::BopAmmPropPool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg("bopamm: init produced no pool".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::bopamm_prop::types::{
        BopAmmLevel, BopAmmMaker, BOPAMM_MAKER_FILL_EVENT, BOPAMM_PAUSED_EVENT,
        BOPAMM_UNPAUSED_EVENT, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS,
    };
    use alloy::primitives::{LogData, U256};

    const WETH: Address = alloy::primitives::address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    /// Future slot so the wall-clock guard in `quote_is_fresh` is satisfied.
    const SLOT: u64 = 16_500_000;

    fn simple_maker() -> BopAmmMaker {
        let mut m = BopAmmMaker::default();
        m.maker_id = 1;
        m.base_price_ticks = 100_000;
        m.asks[0] = BopAmmLevel {
            offset_ticks: 0,
            lots: 100,
        };
        m.bids[0] = BopAmmLevel {
            offset_ticks: 0,
            lots: 100,
        };
        m
    }

    fn simple_pool() -> BopAmmPropPool {
        let mut p = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, WETH, BOPAMM_USDC_ADDRESS);
        p.asset_id = 1;
        p.decimals0 = 6; // USDC is token0 (0xA0b8… < 0xC02a…)
        p.decimals1 = 18;
        p.tick_size = 10_000;
        p.lot_size = U256::from(1_000_000_000_000_000u64);
        p.book = Some(BopAmmBook {
            update_timestamp: bopamm_block_time(SLOT) as u32,
            num_slots: 2,
            makers: vec![simple_maker()],
        });
        p.lane_slot = Some(SLOT);
        p.lane_block = Some(1001);
        p.attach_processed_head(Arc::new(AtomicU64::new(1000)));
        p
    }

    fn addr_topic(a: Address) -> B256 {
        let mut out = [0u8; 32];
        out[12..].copy_from_slice(a.as_slice());
        B256::from(out)
    }

    fn maker_fill_log(
        maker_id: u8,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        amount_out: U256,
        block: u64,
    ) -> Log {
        let mut data = Vec::new();
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&amount_out.to_be_bytes::<32>());
        let topics = vec![
            BOPAMM_MAKER_FILL_EVENT,
            B256::from(U256::from(maker_id)),
            addr_topic(token_in),
            addr_topic(token_out),
        ];
        Log {
            inner: alloy::primitives::Log {
                address: BOPAMM_VENUE_ADDRESS,
                data: LogData::new_unchecked(topics, data.into()),
            },
            block_number: Some(block),
            log_index: Some(1),
            ..Default::default()
        }
    }

    fn pause_log(topic: B256) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: BOPAMM_VENUE_ADDRESS,
                data: LogData::new_unchecked(vec![topic], vec![0u8; 32].into()),
            },
            block_number: Some(1001),
            ..Default::default()
        }
    }

    #[test]
    fn pool_simulate_swap_and_swap_mut_direct() {
        let p = simple_pool();
        assert!(p.quote_is_fresh());
        assert_eq!(p.tokens(), vec![BOPAMM_USDC_ADDRESS, WETH]);
        // base=100000 ticks * 10000 = 1e9 raw USDC per 1 WETH (D=1e18)
        assert_eq!(
            p.simulate_swap(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
                .unwrap(),
            U256::from(1_000_000_000_000_000u128)
        );
        assert_eq!(
            p.simulate_swap(
                WETH,
                BOPAMM_USDC_ADDRESS,
                U256::from(1_000_000_000_000_000u64)
            )
            .unwrap(),
            U256::from(1_000_000u64)
        );

        let mut pm = simple_pool();
        let out = pm
            .simulate_swap_mut(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .unwrap();
        assert_eq!(out, U256::from(1_000_000_000_000_000u128));
        let book = pm.book.as_ref().unwrap();
        // 1 lot consumed, ceil(1e15/1e15)=1
        assert_eq!(book.makers[0].asks[0].lots, 99);
        assert_eq!(book.makers[0].bids[0].lots, 100);
        assert_eq!(pm.dirty_block, Some(1001));
        // second same-block call sees 99 lots; same price, still succeeds
        let out2 = pm
            .simulate_swap_mut(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .unwrap();
        assert_eq!(out2, out);
        assert_eq!(pm.book.as_ref().unwrap().makers[0].asks[0].lots, 98);
    }

    #[test]
    fn stale_and_paused_gate_the_pool() {
        let mut p = simple_pool();
        p.paused = true;
        assert!(p
            .simulate_swap(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .is_err());
        p.paused = false;
        p.lane_block = Some(1002);
        assert!(p
            .simulate_swap(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .is_err());
    }

    #[test]
    fn maker_fill_event_deducts_correct_asset_side_only() {
        let mut p = simple_pool();
        // UDS C -> WETH: buy base = ask side, amountOut (base) is the consumed base.
        let log = maker_fill_log(
            1,
            BOPAMM_USDC_ADDRESS,
            WETH,
            U256::from(1_000_000u64),
            U256::from(1_000_000_000_000_000u128),
            1001,
        );
        assert_eq!(p.sync(&log).unwrap(), SyncAction::None);
        let book = p.book.as_ref().unwrap();
        assert_eq!(book.makers[0].asks[0].lots, 99);
        assert_eq!(book.makers[0].bids[0].lots, 100);
        assert_eq!(p.dirty_block, Some(1001));

        // WETH -> USDC: sell base = bid side; amountIn (base) consumed.
        let log2 = maker_fill_log(
            1,
            WETH,
            BOPAMM_USDC_ADDRESS,
            U256::from(1_000_000_000_000_000u64),
            U256::from(1_000_000u64),
            1001,
        );
        assert_eq!(p.sync(&log2).unwrap(), SyncAction::None);
        assert_eq!(p.book.as_ref().unwrap().makers[0].bids[0].lots, 99);
        assert_eq!(p.book.as_ref().unwrap().makers[0].asks[0].lots, 99);
    }

    #[test]
    fn maker_fill_wrong_block_is_ignored() {
        let mut p = simple_pool();
        let log = maker_fill_log(
            1,
            BOPAMM_USDC_ADDRESS,
            WETH,
            U256::from(1_000_000u64),
            U256::from(1_000_000_000_000_000u128),
            1000, // not the lane block 1001
        );
        assert_eq!(p.sync(&log).unwrap(), SyncAction::None);
        assert_eq!(p.book.as_ref().unwrap().makers[0].asks[0].lots, 100);
    }

    #[test]
    fn pause_events_and_event_set() {
        let mut p = simple_pool();
        let ev = p.sync_events();
        assert_eq!(
            ev,
            vec![
                BOPAMM_MAKER_FILL_EVENT,
                BOPAMM_PAUSED_EVENT,
                BOPAMM_UNPAUSED_EVENT
            ]
        );
        assert!(!p.paused);
        p.sync(&pause_log(BOPAMM_PAUSED_EVENT)).unwrap();
        assert!(p.paused);
        assert!(p
            .simulate_swap(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .is_err());
        p.sync(&pause_log(BOPAMM_UNPAUSED_EVENT)).unwrap();
        assert!(!p.paused);
        assert!(p
            .simulate_swap(BOPAMM_USDC_ADDRESS, WETH, U256::from(1_000_000u64))
            .is_ok());
    }

    #[test]
    fn decode_wrong_direction_or_token_is_rejected() {
        let p = simple_pool();
        assert!(p
            .simulate_swap(WETH, WETH, U256::from(1_000_000u64))
            .is_err());
        let other = alloy::primitives::address!("0x0000000000000000000000000000000000000001");
        assert!(p
            .simulate_swap(other, WETH, U256::from(1_000_000u64))
            .is_err());
    }
}
