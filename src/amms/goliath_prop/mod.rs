//! # GoliathAMM propAMM（Ethereum 主网）
//!
//! GoliathAMM 是单做市商 propAMM：router 下每个 pair 一个 Vault（ERC20 库存）
//! 和一个 PriceEngine（slot0 打包 `price u128 | fee u64 | expiry u64`）。
//! `updatePrice` 没有事件、通常 `expiry = block.timestamp + 1`，所以链上
//! `isActive` 只在写入块内为 true；本模块保留最后一份 slot0 作为做市商指示
//! 报价，并用 `is_active_at` 供调用方做严格同块 gate。
//!
//! 精确整数定价与边界见 `docs/goliath_prop/protocol.md`；链上证据见
//! `docs/goliath_prop/internal.md`；模块设计见 `implementation.md`。
//!
//! ## 状态合并（必须）
//!
//! - 库存是 `ERC20.balanceOf(vault)`，同时由 `Swapped` 事件和周期快照修改：
//!   必须走 [`GoliathVaultLedger`] 的 checkpoint + redo rebase，不能直接覆盖。
//! - price/fee/expiry 用字段水位 `last_price_block` 保鲜；`last_synced_block`
//!   只是块级水位，不能当价格新鲜度。
//! - `start_goliath_prop_sync_task` 的快 tick（默认 12s）只读 slot0（没有事件）；
//!   每 5 轮（默认 60s）才全量读 vault slot1/balances 做 ledger rebase。余额主
//!   通道是 `Swapped` 事件；RPC 在写锁外，维护周期 reinit 再做全量重锚。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};

use crate::amms::{
    amm::{AutomatedMarketMaker, SyncAction},
    error::AMMError,
};

pub mod batch;
pub mod factory;
pub mod ledger;
pub mod types;

pub use ledger::{GoliathLedgerApply, GoliathVaultDelta, GoliathVaultLedger};
pub use types::{
    decode_goliath_slot0, encode_goliath_slot0, goliath_engine_config, goliath_virtual_address,
    infer_goliath_base_quote, sorted_goliath_tokens, GoliathEngineConfig, GoliathSlot0,
    GoliathSnapshot, GOLIATH_AMM_ADDRESS, GOLIATH_CHAIN_ID, GOLIATH_ENGINE_USDC_WETH,
    GOLIATH_ENGINE_WBTC_USDC, GOLIATH_ENGINE_WBTC_USDT, GOLIATH_ENGINE_WETH_USDT,
    GOLIATH_QUOTE_TOKENS, GOLIATH_SWAPPED_EVENT, GOLIATH_UPDATER_ADDRESS, GOLIATH_USDC,
    GOLIATH_USDT, GOLIATH_VAULT_USDC_WETH, GOLIATH_VAULT_WBTC_USDC, GOLIATH_VAULT_WBTC_USDT,
    GOLIATH_VAULT_WETH_USDT, GOLIATH_WBTC, GOLIATH_WETH,
};

/// 1e18 定点单位。
const ONE_1E18: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
/// `diff * 2e14 / mid` 中的 2e14（2e-4 的 1e18 定点）。
const SKEW_COEFF: U256 = U256::from_limbs([200_000_000_000_000, 0, 0, 0]);
/// 规模冲击里的 `q * 2e14`。
const IMPACT_COEFF: U256 = U256::from_limbs([200_000_000_000_000, 0, 0, 0]);

/// Goliath per-pair 池子（StateSpace key 为虚拟地址）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoliathPropPool {
    /// `GoliathAMM` router（getPairs/getVault、`Swapped` emitter）。
    pub goliath_address: Address,
    /// 当前 `getVault(token0,token1)` 返回的 vault（owner 可替换，无事件）。
    pub vault_address: Address,
    /// `vault.slot1`（PriceEngine）。
    pub price_engine_address: Address,
    /// 地址排序的 token0（仅 getVault / 虚拟地址 / 事件匹配使用）。
    pub token0: Address,
    /// 地址排序的 token1。
    pub token1: Address,
    /// 协议语义上的 base token（WETH/WBTC）；定价公式用。
    pub base_token: Address,
    /// 协议语义上的 quote token（USDC/USDT）；定价公式用。
    pub quote_token: Address,
    /// base token decimals。
    pub decimals_base: u8,
    /// quote token decimals。
    pub decimals_quote: u8,
    /// slot0 bits[0..127]：price。
    pub price: u128,
    /// slot0 bits[128..191]：1e18 定点 fee。
    pub fee: u64,
    /// slot0 bits[192..255]：expiry（Unix 秒）。
    pub expiry: u64,
    /// 该 engine 的规模冲击 denominator cap（编译期常量）。
    pub cap: Option<U256>,
    /// `p_final` 的严格下界。
    pub price_min: U256,
    /// `p_final` 的严格上界。
    pub price_max: U256,
    /// vault base/quote 库存的 checkpoint + redo 账本。
    pub balance_ledger: GoliathVaultLedger,
    /// 最近一次接受 slot0 快照的块（字段级水位）。
    pub last_price_block: u64,
    /// 块级水位（仅幂等/回卷；不是价格新鲜度）。
    pub last_synced_block: u64,
    /// 首次发现/创建块。
    pub created_block: u64,
    /// StateSpace key。
    pub virtual_address: Address,
    /// 链 ID。
    pub chain_id: u64,
    /// `getVault` 当前是否仍返回非零（pair 被删除/恢复）。
    #[serde(default = "default_true")]
    pub pair_listed: bool,
}

fn default_true() -> bool {
    true
}

impl GoliathPropPool {
    /// 生产入口：`(goliath, tokenA, tokenB)`，按已知 quote token（USDC/USDT）
    /// 推断 base/quote；未知 quote 的 pair 用 [`Self::new_with_base_quote`]。
    pub fn new(goliath_address: Address, token_a: Address, token_b: Address) -> Self {
        let (base_token, quote_token) =
            infer_goliath_base_quote(token_a, token_b).unwrap_or((token_a, token_b));
        Self::new_with_base_quote(goliath_address, base_token, quote_token)
    }

    /// 显式给出 base/quote（未知 quote 或测试用）。
    pub fn new_with_base_quote(
        goliath_address: Address,
        base_token: Address,
        quote_token: Address,
    ) -> Self {
        let (token0, token1) = sorted_goliath_tokens(base_token, quote_token);
        Self {
            goliath_address,
            vault_address: Address::ZERO,
            price_engine_address: Address::ZERO,
            token0,
            token1,
            base_token,
            quote_token,
            decimals_base: 0,
            decimals_quote: 0,
            price: 0,
            fee: 0,
            expiry: 0,
            cap: None,
            price_min: U256::ZERO,
            price_max: U256::ZERO,
            balance_ledger: GoliathVaultLedger::new(),
            last_price_block: 0,
            last_synced_block: 0,
            created_block: 0,
            virtual_address: goliath_virtual_address(goliath_address, token0, token1),
            chain_id: GOLIATH_CHAIN_ID,
            pair_listed: true,
        }
    }

    /// 初始化后刷新派生虚拟地址（token 方向固定后也保持幂等）。
    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address =
            goliath_virtual_address(self.goliath_address, self.token0, self.token1);
    }

    pub fn is_token(&self, token: Address) -> bool {
        token == self.base_token || token == self.quote_token
    }

    pub fn token_decimals(&self, token: Address) -> u8 {
        if token == self.base_token {
            self.decimals_base
        } else if token == self.quote_token {
            self.decimals_quote
        } else {
            0
        }
    }

    pub fn bal_base(&self) -> U256 {
        self.balance_ledger.current().0
    }

    pub fn bal_quote(&self) -> U256 {
        self.balance_ledger.current().1
    }

    /// 链上 `isActive` 的语义：`expiry > ts`（严格大于）。
    ///
    /// 默认 `simulate_swap` 不把这个硬门施加到"最后快照指示报价"上；需要严格
    /// 复刻链上同块可成交语义的调用方应使用本方法。
    pub fn is_active_at(&self, ts: u64) -> bool {
        self.expiry > ts
    }

    /// 方向：`Some(true)` 表示 base→quote（卖 base），`Some(false)` 表示
    /// quote→base（买 base），`None` = token 不属于本池或同 token。
    pub fn direction(&self, token_in: Address, token_out: Address) -> Option<bool> {
        if token_in == token_out || !self.is_token(token_in) || !self.is_token(token_out) {
            return None;
        }
        Some(token_in == self.base_token && token_out == self.quote_token)
    }

    /// 幂等/乱序序列化兜底：`pair_listed` 为 false 表示 `getVault==0`。
    pub fn mark_unlisted(&mut self) {
        self.pair_listed = false;
    }

    /// 合并一次锚定块 `snap.block` 的链上快照。
    ///
    /// - vault 被 owner 替换 → 立即重置库存账本（旧 vault 的余额不能混用）；
    /// - price/fee/expiry 只在 `snap.block >= last_price_block` 时写（字段水位）；
    /// - 未换 vault 时 balances 走 ledger `rebase`（保留 > snap.block 的事件增量）；
    /// - 未知 engine / 与池 base/quote 不匹配的配置 → 拒绝应用并返回错误。
    pub fn apply_snapshot(&mut self, snap: &GoliathSnapshot) -> Result<(), AMMError> {
        if snap.vault_address.is_zero() {
            self.mark_unlisted();
            self.last_synced_block = self.last_synced_block.max(snap.block);
            return Ok(());
        }
        let vault_changed = snap.vault_address != self.vault_address;
        if vault_changed && self.last_price_block != 0 && snap.block < self.last_price_block {
            // 比本地价格水位更旧的读取不接受 vault 变更（防 RPC 迟到回卷）。
            return Ok(());
        }

        // 先完成价格字段的校验再改任何状态：未知 engine / 方向不匹配的
        // snapshot 必须整次拒绝，不能留下"已清空 ledger 但价格没应用"的半状态。
        let apply_price =
            vault_changed || self.last_price_block == 0 || snap.block >= self.last_price_block;
        let new_cfg = if apply_price {
            Some(self.engine_config_checked(snap.price_engine_address)?)
        } else {
            None
        };

        if vault_changed {
            self.vault_address = snap.vault_address;
            self.balance_ledger = GoliathVaultLedger::new();
            self.last_price_block = 0;
        }

        if let Some(cfg) = new_cfg {
            self.price_engine_address = snap.price_engine_address;
            self.price = snap.price;
            self.fee = snap.fee;
            self.expiry = snap.expiry;
            self.cap = cfg.cap;
            self.price_min = cfg.price_min;
            self.price_max = cfg.price_max;
            self.last_price_block = snap.block;
        }

        if vault_changed {
            self.balance_ledger
                .anchor(snap.block, snap.bal_base, snap.bal_quote);
        } else {
            let _ = self
                .balance_ledger
                .rebase(snap.block, snap.bal_base, snap.bal_quote);
        }

        self.pair_listed = true;
        self.last_synced_block = self.last_synced_block.max(snap.block);
        Ok(())
    }

    /// 校验 engine 的 base/quote 与当前池一致；未知 engine 拒绝（表需维护）。
    fn engine_config_checked(
        &self,
        price_engine_address: Address,
    ) -> Result<GoliathEngineConfig, AMMError> {
        let cfg = goliath_engine_config(price_engine_address).ok_or_else(|| {
            AMMError::Msg(format!(
                "goliath: unknown price engine {} (update goliath_engine_config)",
                price_engine_address
            ))
        })?;
        if cfg.base_token != self.base_token || cfg.quote_token != self.quote_token {
            return Err(AMMError::Msg(format!(
                "goliath: engine {} is not for configured base/quote {} / {}",
                price_engine_address, self.base_token, self.quote_token
            )));
        }
        Ok(cfg)
    }

    /// 只合并 PriceEngine slot0 的快速路径（不动 vault / ledger）。
    ///
    /// `updatePrice` 没有事件；12s 的 slot0 轮询走这里，只读一个 storage word。
    /// 余额由 `Swapped` 事件即时更新、由每 5 轮（默认 60s）的全量快照修正。
    /// `price_engine_address` 必须仍是池记录的那个，block 不得早于字段水位；
    /// 否则返回 `Ok(false)` 由调用方等下一轮。
    pub fn apply_slot0(
        &mut self,
        block: u64,
        price_engine_address: Address,
        slot0: &GoliathSlot0,
    ) -> Result<bool, AMMError> {
        if price_engine_address != self.price_engine_address {
            return Ok(false);
        }
        if self.last_price_block != 0 && block < self.last_price_block {
            return Ok(false);
        }
        let cfg = self.engine_config_checked(price_engine_address)?;
        self.price = slot0.price;
        self.fee = slot0.fee;
        self.expiry = slot0.expiry;
        self.cap = cfg.cap;
        self.price_min = cfg.price_min;
        self.price_max = cfg.price_max;
        self.last_price_block = block;
        Ok(true)
    }

    /// 把一笔 `Swapped` 的库存净变化记入账本（已由解析层确认 token 方向）。
    pub fn apply_swapped(
        &mut self,
        block: u64,
        base_to_quote: bool,
        amount_in: U256,
        amount_out: U256,
    ) -> bool {
        let recorded = self
            .balance_ledger
            .record_swap(block, base_to_quote, amount_in, amount_out);
        if recorded {
            self.last_synced_block = self.last_synced_block.max(block);
        }
        recorded
    }

    /// 纯 exact-in 数学（不检查 expiry；`pair_listed` 必须为 true）。
    ///
    /// 返回 `Ok(0)` 表示链上 `Vault.quote` 正常返回 0（price=0/amount=0/
    /// out 大于库存）；返回 `Err` 表示链上会 revert（p_final 越护栏、checked
    /// 下溢等）。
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
        let Some(base_to_quote) = self.direction(token_in, token_out) else {
            return Err(AMMError::Msg(
                "goliath: token_in and token_out must differ".into(),
            ));
        };
        if !self.pair_listed {
            return Err(AMMError::Msg("goliath: pair is not listed".into()));
        }
        self.quote_exact_in_direction(base_to_quote, amount_in)
    }

    fn quote_exact_in_direction(
        &self,
        base_to_quote: bool,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if amount_in.is_zero() || self.price == 0 {
            return Ok(U256::ZERO);
        }
        let (bal_base, bal_quote) = self.balance_ledger.current();
        let p = U256::from(self.price);

        let y = bal_quote
            .checked_mul(ONE_1E18)
            .ok_or(AMMError::ArithmeticError)?
            .checked_div(p)
            .ok_or(AMMError::DivisionByZero)?;
        let sum = bal_base.checked_add(y).ok_or(AMMError::ArithmeticError)?;
        let mid = sum / U256::from(2u8);
        if mid.is_zero() {
            // Solidity 会在 skew 除法处 panic（两侧库存都为 0）。
            return Err(AMMError::DivisionByZero);
        }
        let abs_diff = if bal_base >= y {
            bal_base - y
        } else {
            y - bal_base
        };
        // ★ 链上是 ceil(abs/2)，不是 floor；奇数差异时会改变 p_final / guard。
        let diff = abs_diff
            .checked_add(U256::from(1u8))
            .ok_or(AMMError::ArithmeticError)?
            / U256::from(2u8);
        let skew = diff
            .checked_mul(SKEW_COEFF)
            .ok_or(AMMError::ArithmeticError)?
            / mid;

        let one_minus_skew = ONE_1E18
            .checked_sub(skew)
            .ok_or(AMMError::ArithmeticError)?;
        let p_adj = if bal_base >= y {
            p.checked_mul(one_minus_skew)
                .ok_or(AMMError::ArithmeticError)?
                / ONE_1E18
        } else {
            p.checked_mul(ONE_1E18).ok_or(AMMError::ArithmeticError)? / one_minus_skew
        };

        // base_to_quote = 卖 base（in_token == base）；否则买 base（in_token == quote）
        let q = if base_to_quote {
            amount_in
        } else {
            amount_in
                .checked_mul(ONE_1E18)
                .ok_or(AMMError::ArithmeticError)?
                / p
        };

        let mut denom = sum;
        if let Some(cap) = self.cap {
            if cap < denom {
                denom = cap;
            }
        }
        if denom.is_zero() {
            return Err(AMMError::DivisionByZero);
        }
        let add = q
            .checked_mul(IMPACT_COEFF)
            .ok_or(AMMError::ArithmeticError)?
            .checked_mul(U256::from(2u8))
            .ok_or(AMMError::ArithmeticError)?
            / denom;
        let b_adj = U256::from(self.fee)
            .checked_add(add)
            .ok_or(AMMError::ArithmeticError)?;
        let denom_fee = ONE_1E18
            .checked_sub(b_adj)
            .ok_or(AMMError::ArithmeticError)?;
        if denom_fee.is_zero() {
            return Err(AMMError::ArithmeticError);
        }

        let p_final = if base_to_quote {
            p_adj
                .checked_mul(denom_fee)
                .ok_or(AMMError::ArithmeticError)?
                / ONE_1E18
        } else {
            p_adj
                .checked_mul(ONE_1E18)
                .ok_or(AMMError::ArithmeticError)?
                / denom_fee
        };
        if p_final.is_zero() {
            return Err(AMMError::DivisionByZero);
        }
        // 护栏检查的是 p_final，且上下界都不含（实测严格区间）。
        if p_final <= self.price_min || p_final >= self.price_max {
            return Err(AMMError::Msg("goliath: price out of guard".to_string()));
        }

        let out = if base_to_quote {
            amount_in
                .checked_mul(p_final)
                .ok_or(AMMError::ArithmeticError)?
                / ONE_1E18
        } else {
            amount_in
                .checked_mul(ONE_1E18)
                .ok_or(AMMError::ArithmeticError)?
                / p_final
        };
        let bal_out = if base_to_quote { bal_quote } else { bal_base };
        if out > bal_out {
            return Ok(U256::ZERO);
        }
        Ok(out)
    }

    /// `calculate_price` 的参考价：slot0 的 `p` 换算 human quote per base。
    pub fn calculate_price_ref(&self, base: Address, quote: Address) -> Result<f64, AMMError> {
        if !self.is_token(base) {
            return Err(AMMError::TokenNotFound(base));
        }
        if !self.is_token(quote) {
            return Err(AMMError::TokenNotFound(quote));
        }
        if base == quote {
            return Ok(1.0);
        }
        if self.price == 0 {
            return Ok(0.0);
        }
        let exponent = 18i32 + self.decimals_quote as i32 - self.decimals_base as i32;
        let scale = 10f64.powi(exponent);
        let human = self.price as f64 / scale;
        if !human.is_finite() || human <= 0.0 {
            return Ok(0.0);
        }
        let out = if base == self.base_token {
            human
        } else {
            1.0 / human
        };
        Ok(if out.is_finite() { out } else { 0.0 })
    }
}

impl Default for GoliathPropPool {
    fn default() -> Self {
        Self::new(GOLIATH_AMM_ADDRESS, GOLIATH_WETH, GOLIATH_USDC)
    }
}

impl AutomatedMarketMaker for GoliathPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![GOLIATH_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![GOLIATH_SWAPPED_EVENT]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        if log.address() != self.goliath_address {
            return Ok(SyncAction::None);
        }
        let topics = log.topics();
        if topics.len() < 4 || topics[0] != GOLIATH_SWAPPED_EVENT {
            return Ok(SyncAction::None);
        }
        let data = log.data().data.as_ref();
        if data.len() < 64 {
            return Ok(SyncAction::None);
        }
        let token_in = Address::from_word(topics[2]);
        let token_out = Address::from_word(topics[3]);
        let Some(base_to_quote) = self.direction(token_in, token_out) else {
            return Ok(SyncAction::None);
        };
        let amount_in = U256::from_be_slice(&data[..32]);
        let amount_out = U256::from_be_slice(&data[32..64]);
        let block = log
            .block_number
            .unwrap_or(self.last_synced_block.max(self.last_price_block));
        self.apply_swapped(block, base_to_quote, amount_in, amount_out);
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

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.pair_listed
            && self.price != 0
            && self.expiry != 0
            && self.bal_base() > U256::ZERO
            && self.bal_quote() > U256::ZERO
    }

    fn simulate_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.quote_exact_in(token_in, token_out, amount_in)
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        if out.is_zero() {
            return Ok(out);
        }
        let Some(base_to_quote) = self.direction(token_in, token_out) else {
            return Ok(out);
        };
        // Goliath 没有额外的同块 used；库存变化就是下一笔报价的全部反馈。
        // 用合成块（严格大于当前锚点/水位）记录，后续真实快照 rebase 时按块
        // 语义吸收或覆盖；不是链上事件。
        let sim_block = self
            .last_synced_block
            .max(self.last_price_block)
            .max(self.balance_ledger.anchor_block())
            .saturating_add(1);
        self.balance_ledger
            .record_swap(sim_block, base_to_quote, amount_in, out);
        Ok(out)
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms = batch::init_batch::<N, P>(
            vec![crate::amms::amm::AMM::GoliathPropPool(self)],
            block_number,
            provider,
        )
        .await?;
        match amms.pop() {
            Some(crate::amms::amm::AMM::GoliathPropPool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg("goliath: init produced no pool".to_string())),
        }
    }

    async fn update<N, P>(&mut self, provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let block = provider
            .get_block_number()
            .await
            .map_err(|e| AMMError::Msg(format!("goliath: get_block_number failed: {e}")))?;
        let Some(snap) = batch::fetch_snapshot_at(self, BlockId::from(block), &provider).await?
        else {
            self.mark_unlisted();
            self.set_last_synced_block(block);
            return Ok(());
        };
        self.apply_snapshot(&snap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_pool() -> GoliathPropPool {
        let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
        p.vault_address = GOLIATH_VAULT_USDC_WETH;
        p.price_engine_address = GOLIATH_ENGINE_USDC_WETH;
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price = 1_505_660_014;
        p.fee = 40_000_000_000_000;
        p.expiry = 1_798_033_776;
        p.balance_ledger.anchor(
            26_693_492,
            U256::from(116_351_530_810_056_347_640u128),
            U256::from(49_678_994_248u128),
        );
        let cfg = goliath_engine_config(GOLIATH_ENGINE_USDC_WETH).unwrap();
        p.cap = cfg.cap;
        p.price_min = cfg.price_min;
        p.price_max = cfg.price_max;
        p.last_price_block = 26_693_492;
        p.last_synced_block = 26_693_492;
        p
    }

    #[test]
    fn anchor_quotes_match_chain() {
        let p = snapshot_pool();
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
                .unwrap(),
            U256::from(664_208_136_118_064u128)
        );
        assert_eq!(
            p.quote_exact_in(
                GOLIATH_WETH,
                GOLIATH_USDC,
                U256::from(1_000_000_000_000_000_000u128)
            )
            .unwrap(),
            U256::from(1_505_419_675u128)
        );
        assert!(p.is_active_at(1_798_033_775));
        assert!(!p.is_active_at(1_798_033_776));
    }

    #[test]
    fn wbtc_sample_matches_chain() {
        let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WBTC);
        p.decimals_base = 8;
        p.decimals_quote = 6;
        p.price = 468_533_235_378_135_326_373;
        p.fee = 100_000_000_000_000;
        p.expiry = 1_798_033_740;
        p.balance_ledger.anchor(
            26_693_489,
            U256::from(38_283_975u128),
            U256::from(16_414_895_026u128),
        );
        let cfg = goliath_engine_config(GOLIATH_ENGINE_WBTC_USDC).unwrap();
        p.cap = cfg.cap;
        p.price_min = cfg.price_min;
        p.price_max = cfg.price_max;
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WBTC, U256::from(1_000_000u128))
                .unwrap(),
            U256::from(2_134u128)
        );
        assert_eq!(
            p.quote_exact_in(GOLIATH_WBTC, GOLIATH_USDC, U256::from(100_000_000u128))
                .unwrap(),
            U256::ZERO
        );
    }

    #[test]
    fn wbtc_boundary_uses_ceil_diff_and_strict_guard() {
        let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WBTC);
        p.decimals_base = 8;
        p.decimals_quote = 6;
        p.fee = 100_000_000_000_000;
        p.expiry = 1_798_033_776;
        p.balance_ledger.anchor(
            26_693_492,
            U256::from(38_283_975u128),
            U256::from(16_414_895_026u128),
        );
        let cfg = goliath_engine_config(GOLIATH_ENGINE_WBTC_USDC).unwrap();
        p.cap = cfg.cap;
        p.price_min = cfg.price_min;
        p.price_max = cfg.price_max;

        // ceil diff：p_final = 1e20+1，quote = 9999。
        p.price = 99_977_560_639_070_120_653;
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WBTC, U256::from(1_000_000u128))
                .unwrap(),
            U256::from(9_999u128)
        );
        // p_final = 1e20 正好在下界：严格 interval -> revert(Err)。
        p.price = 99_977_560_639_070_120_652;
        assert!(p
            .quote_exact_in(GOLIATH_USDC, GOLIATH_WBTC, U256::from(1_000_000u128))
            .is_err());
    }

    #[test]
    fn weth_strict_guard_boundary() {
        let mut p = snapshot_pool();
        let cfg = goliath_engine_config(GOLIATH_ENGINE_USDC_WETH).unwrap();
        p.price_min = cfg.price_min;
        p.price_max = cfg.price_max;
        p.cap = cfg.cap;

        p.price = 499_987_077; // p_final == 5e8 -> guard reject
        assert!(p
            .quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(100_000_000u128))
            .is_err());
        p.price = 499_987_078; // p_final == 5e8+1 -> ok
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(100_000_000u128))
                .unwrap(),
            U256::from(199_999_999_600_000_000u128)
        );
    }

    #[test]
    fn truncation_and_overflow_are_errors() {
        let mut p = snapshot_pool();
        // 超大 amount 导致 B_adj >= 1e18：链上 panic，本地 Err。
        assert!(p
            .quote_exact_in(
                GOLIATH_USDC,
                GOLIATH_WETH,
                U256::from(1_000_000_000_000_000_000_000u128)
            )
            .is_err());
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::ZERO)
                .unwrap(),
            U256::ZERO
        );
        p.price = 0;
        assert_eq!(
            p.quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
                .unwrap(),
            U256::ZERO
        );
    }

    #[test]
    fn swapped_event_roundtrips_ledger() {
        let mut p = snapshot_pool();
        let base_before = p.bal_base();
        let quote_before = p.bal_quote();
        assert!(p.apply_swapped(
            26_693_493,
            true,
            U256::from(100_000_000u128),
            U256::from(66_000u128)
        ));
        assert_eq!(p.bal_base(), base_before + U256::from(100_000_000u128));
        assert_eq!(p.bal_quote(), quote_before - U256::from(66_000u128));
    }

    #[test]
    fn snapshot_rebase_preserves_newer_event_and_price_watermark() {
        let mut p = snapshot_pool();
        let anchor_base = p.bal_base();
        let anchor_quote = p.bal_quote();
        // 块 494 的成交已经在本地账本里。
        p.apply_swapped(26_693_494, true, U256::from(1_000u128), U256::from(2u128));
        let snap = GoliathSnapshot {
            block: 26_693_493,
            vault_address: p.vault_address,
            price_engine_address: p.price_engine_address,
            price: 1_505_660_020,
            fee: p.fee,
            expiry: 1_798_033_777,
            // 块 493 的链上快照不包含 494 的成交。
            bal_base: anchor_base,
            bal_quote: anchor_quote,
        };
        p.apply_snapshot(&snap).unwrap();
        assert_eq!(p.balance_ledger.anchor_block(), 26_693_493);
        assert_eq!(p.last_price_block, 26_693_493);
        assert_eq!(p.expiry, 1_798_033_777);
        assert_eq!(p.price, 1_505_660_020);
        // 494 的增量仍在 entries 中，rebase 没把它一起清掉。
        assert_eq!(
            p.balance_ledger.current_signed(),
            (
                anchor_base.to::<u128>() as i128 + 1_000,
                anchor_quote.to::<u128>() as i128 - 2
            )
        );

        // 比价格水位更旧的快照不改价格、也不把账本锚点打回去。
        let stale = GoliathSnapshot {
            block: 26_693_492,
            price: 1_505_660_014,
            expiry: 1_798_033_776,
            bal_base: anchor_base,
            bal_quote: anchor_quote,
            ..snap.clone()
        };
        p.apply_snapshot(&stale).unwrap();
        assert_eq!(p.price, 1_505_660_020);
        assert_eq!(p.last_price_block, 26_693_493);
        assert_eq!(p.balance_ledger.anchor_block(), 26_693_493);
    }

    #[test]
    fn slot0_fast_tick_updates_only_price_fields() {
        let mut p = snapshot_pool();
        let balances = p.balance_ledger.current_signed();
        let last_synced = p.last_synced_block;
        let slot0 = GoliathSlot0 {
            price: 1_505_660_020,
            fee: p.fee,
            expiry: 1_798_033_777,
        };
        assert!(p
            .apply_slot0(26_693_493, p.price_engine_address, &slot0)
            .unwrap());
        assert_eq!(p.price, 1_505_660_020);
        assert_eq!(p.expiry, 1_798_033_777);
        assert_eq!(p.last_price_block, 26_693_493);
        // 快 tick 不动库存/ledger，也不推进 maintenance 用的块级水位。
        assert_eq!(p.balance_ledger.current_signed(), balances);
        assert_eq!(p.last_synced_block, last_synced);

        // 旧块/非当前 engine 的快速结果不应用。
        assert!(!p
            .apply_slot0(26_693_492, p.price_engine_address, &slot0)
            .unwrap());
        assert!(!p
            .apply_slot0(26_693_494, GOLIATH_ENGINE_WETH_USDT, &slot0)
            .unwrap());
        assert_eq!(p.price, 1_505_660_020);
    }

    #[test]
    fn unknown_engine_is_rejected_without_partial_mutation() {
        let mut p = snapshot_pool();
        p.apply_swapped(26_693_494, true, U256::from(1_000u128), U256::from(2u128));
        let before = p.balance_ledger.current_signed();
        let bad = GoliathSnapshot {
            block: 26_693_495,
            vault_address: p.vault_address,
            price_engine_address: Address::with_last_byte(1),
            price: p.price,
            fee: p.fee,
            expiry: p.expiry,
            bal_base: p.bal_base(),
            bal_quote: p.bal_quote(),
        };
        assert!(p.apply_snapshot(&bad).is_err());
        assert_eq!(p.balance_ledger.current_signed(), before);
        assert_eq!(p.last_price_block, 26_693_492);
        assert_eq!(p.price_engine_address, GOLIATH_ENGINE_USDC_WETH);
    }

    #[test]
    fn vault_replacement_resets_ledger_to_new_snapshot() {
        let mut p = snapshot_pool();
        p.apply_swapped(26_693_494, true, U256::from(1_000u128), U256::from(2u128));
        let new_vault = Address::with_last_byte(0x77);
        let snap = GoliathSnapshot {
            block: 26_693_495,
            vault_address: new_vault,
            price_engine_address: p.price_engine_address,
            price: 1_505_660_020,
            fee: p.fee,
            expiry: 1_798_033_777,
            bal_base: U256::from(7u128),
            bal_quote: U256::from(9u128),
        };
        p.apply_snapshot(&snap).unwrap();
        assert_eq!(p.vault_address, new_vault);
        // 旧 vault 的 494 事件增量不能混进新 vault 的库存。
        assert_eq!(p.balance_ledger.current_signed(), (7, 9));
        assert_eq!(p.balance_ledger.anchor_block(), 26_693_495);
    }

    #[test]
    fn simulate_mut_updates_inventory_feedback() {
        let mut p = snapshot_pool();
        let out1 = p
            .simulate_swap_mut(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
            .unwrap();
        let out2 = p
            .simulate_swap(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
            .unwrap();
        assert_eq!(out1, U256::from(664_208_136_118_064u128));
        // 买走 base 后池子 base 变少 -> skew 调高价格 -> 同一 amount 的 out 变小。
        assert!(out2 < out1, "inventory changed by the first simulated swap");
        assert_ne!(p.bal_base(), snapshot_pool().bal_base());
    }

    #[test]
    fn listed_guard_and_unknown_tokens() {
        let mut p = snapshot_pool();
        p.mark_unlisted();
        assert!(p
            .quote_exact_in(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
            .is_err());
        p.pair_listed = true;
        assert!(p
            .quote_exact_in(GOLIATH_USDC, GOLIATH_USDT, U256::from(1_000_000u128))
            .is_err());
        assert!(p
            .quote_exact_in(GOLIATH_USDC, GOLIATH_USDC, U256::from(1_000_000u128))
            .is_err());
    }

    #[test]
    fn calculate_price_is_slot0_reference_price() {
        let p = snapshot_pool();
        let px = p.calculate_price(GOLIATH_WETH, GOLIATH_USDC).unwrap();
        assert!((px - 1_505.660014).abs() < 1e-9, "px={px}");
        let inv = p.calculate_price(GOLIATH_USDC, GOLIATH_WETH).unwrap();
        assert!((inv - 1.0 / 1_505.660014).abs() < 1e-12, "inv={inv}");
    }
}
