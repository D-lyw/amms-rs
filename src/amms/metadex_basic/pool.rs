//! MetaDEX03 Basic pool implementation.
//!
//! Contract facts mirrored here (`.metadex-public/V3/src`):
//! - `Pool.sol`: `_MAX_BPS = 10_000`; fee is taken on the input side by transferring
//!   the fee out before the invariant check, so the curve receives `amountIn - fee`.
//! - `StablePool.sol` / `VolatilePool.sol`: the new stable quadratic/cubic invariant and
//!   direct `_getAmountIn` inverse.
//! - `PoolFactory.sol`: base fee comes from `feeModule.getFee` (CustomFeeModule in current
//!   deployments) or `defaultFee`; optional MEV tax module adds a pips tax converted to bps.
//! - `Sync(reserve0, reserve1)` is emitted on every balance update (swap/mint/burn/sync).

use std::collections::{HashMap, HashSet};

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, FixedBytes, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::{SolEvent, SolValue},
};
use futures::{stream::FuturesUnordered, StreamExt};
use rug::{ops::Pow, Float};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, Duration};

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    consts::{MIN_POOL_RESERVE, MPFR_T_PRECISION},
    error::AMMError,
    fot,
    Token,
};
use crate::dispatch::amm::AMM;
use crate::amms::ekubo::math::muldiv;

// ---------------------------------------------------------------------------
// Solidity interfaces / events
// ---------------------------------------------------------------------------

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    IGetMetadexBasicPoolDataBatchRequest,
    "src/core/abi/GetMetadexBasicPoolDataBatchRequest.json"
);
pub use IGetMetadexBasicPoolDataBatchRequest::IGetMetadexBasicPoolDataBatchRequestInstance;

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexBasicPool {
        event Sync(uint256 reserve0, uint256 reserve1);
        event Swap(
            address indexed sender,
            address indexed to,
            uint256 amount0In,
            uint256 amount1In,
            uint256 amount0Out,
            uint256 amount1Out
        );

        function token0() external view returns (address);
        function token1() external view returns (address);
        function metadata()
            external
            view
            returns (
                uint256 dec0,
                uint256 dec1,
                uint256 r0,
                uint256 r1,
                address t0,
                address t1
            );
        function factory() external view returns (address);
        function POOL_TYPE() external view returns (bytes32);
        function getReserves()
            external
            view
            returns (uint256 reserve0, uint256 reserve1, uint256 blockTimestampLast);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IMetadexBasicFactory {
        event SetDefaultFee(uint256 defaultFee);
        event SetFeeModule(address indexed feeModule, uint32 gasLimit);
        event SetMevTaxModule(address indexed mevTaxModule, uint32 gasLimit);
        event SetPauseState(bool indexed state);
        event SetExactOutFeeQuoter(address indexed exactOutFeeQuoter);

        function getBaseFee(
            address _pool,
            address _caller,
            uint256 _amount0In,
            uint256 _amount1In,
            uint256 _reserve0,
            uint256 _reserve1
        ) external view returns (uint256);
        function defaultFee() external view returns (uint256);
        function feeModule() external view returns (address);
        function mevTaxModule() external view returns (address);
        function isPaused() external view returns (bool);
    }

    #[derive(Debug, PartialEq, Eq)]
    contract ICustomFeeModule {
        /// `fee` is indexed in the real contract (`ICustomFeeModule.sol`).
        event SetCustomFee(address indexed pool, uint256 indexed fee);
        function customFee(address pool) external view returns (uint24);
    }

    #[derive(Debug, PartialEq, Eq)]
    contract IMetadexBasicFeeModule {
        function customFee(address pool) external view returns (uint24);
    }

    #[derive(Debug, PartialEq, Eq)]
    contract IMetadexBasicMevTaxModule {
        event MultiplierSet(uint64 priorityFeeMultiplier);
        event MinThresholdSet(uint96 minThreshold);
        event BaseFeeFactorSet(uint96 baseFeeFactor);

        function priorityFeeMultiplier() external view returns (uint64);
        function minThreshold() external view returns (uint96);
        function baseFeeFactor() external view returns (uint96);
        function MEV_TAX_CAP() external view returns (uint24);
        function PRECISION() external view returns (uint256);
    }

    /// ABI mirror of `GetMetadexBasicPoolDataBatchRequest.PoolData`.
    struct MetadexBasicPoolData {
        bool ok;
        address token0;
        address token1;
        uint256 reserve0;
        uint256 reserve1;
        uint256 decimals0;
        uint256 decimals1;
        address factory;
        uint256 baseFee;
        uint256 defaultFee;
        uint256 customFee;
        bool customFeeOk;
        address feeModule;
        address mevTaxModule;
        bool paused;
        bool stable;
        bool mevTaxParsed;
        uint256 mevPriorityFeeMultiplier;
        uint256 mevMinThreshold;
        uint256 mevBaseFeeFactor;
        uint256 mevTaxCap;
        uint256 mevPrecision;
    }
}

// ---------------------------------------------------------------------------
// Constants / fee configuration
// ---------------------------------------------------------------------------

const PRECISION: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const MAX_BPS: u64 = 10_000;
const MAX_BASE_FEE: u32 = 1_000; // PoolFactory.MAX_BASE_FEE (10%)
const MAX_FEE: u32 = 2_000; // PoolFactory.MAX_FEE (20%)
const ZERO_FEE_INDICATOR: u32 = 420; // CustomFeeModule.ZERO_FEE_INDICATOR

/// Parameters of the known `PriorityFeeMevTaxModule` (optional transaction context).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PriorityFeeMevTaxConfig {
    pub priority_fee_multiplier: u64,
    pub min_threshold: U256,
    pub base_fee_factor: U256,
    pub mev_tax_cap: u32,
    pub precision: U256,
}

// ---------------------------------------------------------------------------
// Pool state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadexBasicPool {
    /// Pool address
    pub address: Address,
    /// Block-level watermark (monotonic; only for idempotency/reorg protection)
    #[serde(default)]
    pub last_synced_block: u64,
    pub token_a: Token,
    pub token_b: Token,
    pub reserve_0: U256,
    pub reserve_1: U256,
    /// Effective base swap fee in bps (1e4), excluding MEV tax.
    #[serde(default)]
    pub fee: u32,
    /// Raw custom fee from the fee module: 0 = no override, 420 = zero-fee override.
    #[serde(default)]
    pub custom_fee: u32,
    /// Factory default fee in bps.
    #[serde(default)]
    pub default_fee: u32,
    /// Stable curve flag (new pools have no on-chain `stable()` bool; derived from POOL_TYPE).
    #[serde(default)]
    pub stable: bool,
    /// Factory address
    #[serde(default)]
    pub factory: Address,
    /// Current fee module address (CustomFeeModule in current deployments)
    #[serde(default)]
    pub fee_module: Address,
    /// True when the fee module exposes the expected `customFee(pool)` interface
    #[serde(default)]
    pub fee_module_supported: bool,
    /// Current MEV tax module address (zero if disabled)
    #[serde(default)]
    pub mev_tax_module: Address,
    /// Parsed parameters when the MEV tax module is the known priority-fee module
    #[serde(default)]
    pub mev_tax: Option<PriorityFeeMevTaxConfig>,
    /// Factory pause state (`swap` reverts while paused)
    #[serde(default)]
    pub paused: bool,
    /// Cached price of token A in terms of token B
    #[serde(default)]
    pub token_a_price: f64,
    /// Cached price of token B in terms of token A
    #[serde(default)]
    pub token_b_price: f64,
}

impl MetadexBasicPool {
    pub fn new(address: Address) -> Self {
        Self {
            address,
            ..Default::default()
        }
    }

    /// Effective base fee in bps from the current custom/default fee state.
    fn recompute_fee(&mut self) {
        if !self.fee_module_supported {
            return;
        }
        self.fee = if self.custom_fee == ZERO_FEE_INDICATOR {
            0
        } else if self.custom_fee != 0 && self.custom_fee <= MAX_BASE_FEE {
            self.custom_fee
        } else {
            self.default_fee
        };
    }

    /// Total fee (bps) for an actual swap with the given transaction gas price and
    /// block base fee. Default `simulate_swap` uses the base fee only (canonical
    /// next-swap quote; current Ethereum/Base MEV modules are disabled or all-zero).
    pub fn total_fee_bps(&self, tx_gasprice: U256, block_basefee: U256) -> u32 {
        let Some(cfg) = self.mev_tax else {
            return self.fee;
        };
        if self.mev_tax_module.is_zero()
            || cfg.precision.is_zero()
            || self.fee >= MAX_FEE
            || tx_gasprice <= block_basefee
        {
            return self.fee;
        }

        let priority_fee = tx_gasprice - block_basefee;
        let threshold = cfg
            .base_fee_factor
            .checked_mul(block_basefee)
            .map(|v| v.max(cfg.min_threshold))
            .unwrap_or(U256::MAX);
        if priority_fee <= threshold {
            return self.fee;
        }

        let excess = priority_fee - threshold;
        let tax_pips = match muldiv(
            excess,
            U256::from(cfg.priority_fee_multiplier),
            cfg.precision,
            true,
        ) {
            Ok(v) => v.min(U256::from(cfg.mev_tax_cap)),
            Err(_) => return self.fee,
        };
        // PoolFactory: _mevFee = min(divUp(dataTax, 100), MAX_FEE - _fee)
        let tax_bps = tax_pips
            .div_ceil(U256::from(100u64))
            .min(U256::from(MAX_FEE));
        let tax_bps = u32::try_from(tax_bps).unwrap_or(MAX_FEE);
        let room = MAX_FEE.saturating_sub(self.fee);
        self.fee.saturating_add(tax_bps.min(room))
    }

    fn decimals_scale(decimals: u8) -> U256 {
        U256::from(10u64).pow(U256::from(decimals))
    }

    fn token_in(&self, base_token: Address) -> Result<&Token, AMMError> {
        if base_token == self.token_a.address {
            Ok(&self.token_a)
        } else if base_token == self.token_b.address {
            Ok(&self.token_b)
        } else {
            Err(AMMError::TokenNotFound(base_token))
        }
    }

    fn output_token(&self, base_token: Address, quote_token: Address) -> &Token {
        if quote_token != base_token && quote_token == self.token_a.address {
            &self.token_a
        } else if quote_token != base_token && quote_token == self.token_b.address {
            &self.token_b
        } else if self.token_a.address == base_token {
            &self.token_b
        } else {
            &self.token_a
        }
    }

    // ---- volatile curve ----

    fn get_amount_out_volatile(
        &self,
        amount_in: U256,
        reserve_in: U256,
        reserve_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
            return Ok(U256::ZERO);
        }
        let denominator = reserve_in
            .checked_add(amount_in)
            .ok_or(AMMError::ArithmeticError)?;
        let numerator = amount_in
            .checked_mul(reserve_out)
            .ok_or(AMMError::ArithmeticError)?;
        Ok(numerator / denominator)
    }

    fn get_amount_in_volatile(
        &self,
        amount_out: U256,
        reserve_in: U256,
        reserve_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out >= reserve_out {
            return Err(AMMError::Msg("insufficient liquidity".into()));
        }
        muldiv(reserve_in, amount_out, reserve_out - amount_out, true)
            .map_err(|e| AMMError::Msg(format!("metadex_basic exact-out: {e}")))
    }

    // ---- stable curve ----

    fn scale_to_18(value: U256, decimals_scale: U256) -> Result<U256, AMMError> {
        value
            .checked_mul(PRECISION)
            .map(|v| v / decimals_scale)
            .ok_or(AMMError::ArithmeticError)
    }

    fn scale_from_18(value: U256, decimals_scale: U256) -> Result<U256, AMMError> {
        value
            .checked_mul(decimals_scale)
            .map(|v| v / PRECISION)
            .ok_or(AMMError::ArithmeticError)
    }

    /// `StablePool._k`: x^3*y + y^3*x (scaled to 18 decimals).
    fn k_stable(&self, x: U256, y: U256) -> Result<U256, AMMError> {
        let sx = Self::scale_to_18(x, Self::decimals_scale(self.token_a.decimals))?;
        let sy = Self::scale_to_18(y, Self::decimals_scale(self.token_b.decimals))?;
        let a = muldiv(sx, sy, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable k: {e}")))?;
        let xx = muldiv(sx, sx, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable k: {e}")))?;
        let yy = muldiv(sy, sy, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable k: {e}")))?;
        let b = xx.checked_add(yy).ok_or(AMMError::ArithmeticError)?;
        muldiv(a, b, PRECISION, false).map_err(|e| AMMError::Msg(format!("stable k: {e}")))
    }

    fn f_stable(x0: U256, y: U256) -> Result<U256, AMMError> {
        let a =
            muldiv(x0, y, PRECISION, false).map_err(|e| AMMError::Msg(format!("stable f: {e}")))?;
        let xx = muldiv(x0, x0, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable f: {e}")))?;
        let yy =
            muldiv(y, y, PRECISION, false).map_err(|e| AMMError::Msg(format!("stable f: {e}")))?;
        let b = xx.checked_add(yy).ok_or(AMMError::ArithmeticError)?;
        muldiv(a, b, PRECISION, false).map_err(|e| AMMError::Msg(format!("stable f: {e}")))
    }

    fn d_stable(x0: U256, y: U256) -> Result<U256, AMMError> {
        let y_squared =
            muldiv(y, y, PRECISION, false).map_err(|e| AMMError::Msg(format!("stable d: {e}")))?;
        let x_squared = muldiv(x0, x0, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable d: {e}")))?;
        let three_x = U256::from(3u64)
            .checked_mul(x0)
            .ok_or(AMMError::ArithmeticError)?;
        let term1 = muldiv(three_x, y_squared, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable d: {e}")))?;
        let term2 = muldiv(x_squared, x0, PRECISION, false)
            .map_err(|e| AMMError::Msg(format!("stable d: {e}")))?;
        term1.checked_add(term2).ok_or(AMMError::ArithmeticError)
    }

    /// `StablePool._getY`, exactly as the Solidity loop (255 iterations, revert on non-convergence).
    fn get_y_stable(x0: U256, target_k: U256, mut y: U256) -> Result<U256, AMMError> {
        for _ in 0..255 {
            let current_k = Self::f_stable(x0, y)?;
            if current_k < target_k {
                let dy = muldiv(
                    target_k - current_k,
                    PRECISION,
                    Self::d_stable(x0, y)?,
                    false,
                )
                .map_err(|e| AMMError::Msg(format!("stable get_y: {e}")))?;
                let dy = if dy.is_zero() {
                    let next_y = y
                        .checked_add(U256::from(1u8))
                        .ok_or(AMMError::ArithmeticError)?;
                    if Self::f_stable(x0, next_y)? > target_k {
                        return Ok(next_y);
                    }
                    U256::from(1u8)
                } else {
                    dy
                };
                y = y.checked_add(dy).ok_or(AMMError::ArithmeticError)?;
            } else {
                let dy = muldiv(
                    current_k - target_k,
                    PRECISION,
                    Self::d_stable(x0, y)?,
                    false,
                )
                .map_err(|e| AMMError::Msg(format!("stable get_y: {e}")))?;
                let dy = if dy.is_zero() {
                    if current_k == target_k
                        || Self::f_stable(
                            x0,
                            y.checked_sub(U256::from(1u8))
                                .ok_or(AMMError::ArithmeticError)?,
                        )? < target_k
                    {
                        return Ok(y);
                    }
                    U256::from(1u8)
                } else {
                    dy
                };
                y = y
                    .checked_sub(dy)
                    .ok_or(AMMError::Msg("stable get_y underflow".into()))?;
            }
        }
        Err(AMMError::Msg("stable get_y: did not converge".into()))
    }

    fn get_amount_out_stable(
        &self,
        token_in_is_a: bool,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if amount_in.is_zero() || self.reserve_0.is_zero() || self.reserve_1.is_zero() {
            return Ok(U256::ZERO);
        }
        // Contract computes targetK from the original token0/token1 reserves.
        let target_k = self.k_stable(self.reserve_0, self.reserve_1)?;
        let dec0 = Self::decimals_scale(self.token_a.decimals);
        let dec1 = Self::decimals_scale(self.token_b.decimals);
        let (reserve_in, reserve_out, dec_in, dec_out) = if token_in_is_a {
            (
                Self::scale_to_18(self.reserve_0, dec0)?,
                Self::scale_to_18(self.reserve_1, dec1)?,
                dec0,
                dec1,
            )
        } else {
            (
                Self::scale_to_18(self.reserve_1, dec1)?,
                Self::scale_to_18(self.reserve_0, dec0)?,
                dec1,
                dec0,
            )
        };
        let amount_in_scaled = Self::scale_to_18(amount_in, dec_in)?;
        let new_y = Self::get_y_stable(
            amount_in_scaled
                .checked_add(reserve_in)
                .ok_or(AMMError::ArithmeticError)?,
            target_k,
            reserve_out,
        )?;
        let amount_out = reserve_out
            .checked_sub(new_y)
            .ok_or(AMMError::ArithmeticError)?;
        Self::scale_from_18(amount_out, dec_out)
    }

    fn get_amount_in_stable(
        &self,
        token_in_is_a: bool,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }
        let target_k = self.k_stable(self.reserve_0, self.reserve_1)?;
        let dec0 = Self::decimals_scale(self.token_a.decimals);
        let dec1 = Self::decimals_scale(self.token_b.decimals);
        let (reserve_in, reserve_out, dec_in, dec_out) = if token_in_is_a {
            (
                Self::scale_to_18(self.reserve_0, dec0)?,
                Self::scale_to_18(self.reserve_1, dec1)?,
                dec0,
                dec1,
            )
        } else {
            (
                Self::scale_to_18(self.reserve_1, dec1)?,
                Self::scale_to_18(self.reserve_0, dec0)?,
                dec1,
                dec0,
            )
        };
        let amount_out_18 = muldiv(amount_out, PRECISION, dec_out, true)
            .map_err(|e| AMMError::Msg(format!("stable get_amount_in: {e}")))?;
        if amount_out_18 >= reserve_out {
            return Err(AMMError::Msg("insufficient liquidity".into()));
        }
        let new_reserve_in = Self::get_y_stable(reserve_out - amount_out_18, target_k, reserve_in)?;
        let delta = new_reserve_in
            .checked_sub(reserve_in)
            .ok_or(AMMError::ArithmeticError)?;
        delta
            .checked_mul(dec_in)
            .ok_or(AMMError::ArithmeticError)
            .map(|v| v.div_ceil(PRECISION))
    }

    fn curve_amount_out(&self, token_in_is_a: bool, amount_in: U256) -> Result<U256, AMMError> {
        if self.stable {
            self.get_amount_out_stable(token_in_is_a, amount_in)
        } else {
            let (reserve_in, reserve_out) = if token_in_is_a {
                (self.reserve_0, self.reserve_1)
            } else {
                (self.reserve_1, self.reserve_0)
            };
            self.get_amount_out_volatile(amount_in, reserve_in, reserve_out)
        }
    }

    fn curve_amount_in(&self, token_in_is_a: bool, amount_out: U256) -> Result<U256, AMMError> {
        if self.stable {
            self.get_amount_in_stable(token_in_is_a, amount_out)
        } else {
            let (reserve_in, reserve_out) = if token_in_is_a {
                (self.reserve_0, self.reserve_1)
            } else {
                (self.reserve_1, self.reserve_0)
            };
            self.get_amount_in_volatile(amount_out, reserve_in, reserve_out)
        }
    }

    /// PoolFactory / Pool.swap fee deduction on the input amount.
    fn amount_after_fee(amount_in: U256, fee_bps: u32) -> Result<U256, AMMError> {
        let fee = amount_in
            .checked_mul(U256::from(fee_bps))
            .ok_or(AMMError::ArithmeticError)?
            / U256::from(MAX_BPS);
        amount_in.checked_sub(fee).ok_or(AMMError::ArithmeticError)
    }

    /// `Pool.getAmountOutWithTotalFee` equivalent: deduct fee then apply curve.
    fn amount_out_with_fee(
        &self,
        token_in_is_a: bool,
        amount_in: U256,
        fee_bps: u32,
    ) -> Result<U256, AMMError> {
        let net_in = Self::amount_after_fee(amount_in, fee_bps)?;
        self.curve_amount_out(token_in_is_a, net_in)
    }

    /// `Pool.getAmountInWithTotalFee` equivalent: inverse curve then fee gross-up.
    fn amount_in_with_fee(
        &self,
        token_in_is_a: bool,
        amount_out: U256,
        fee_bps: u32,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }
        let after_fee = self.curve_amount_in(token_in_is_a, amount_out)?;
        if after_fee.is_zero() {
            return Ok(U256::ZERO);
        }
        if fee_bps == 0 {
            return Ok(after_fee);
        }
        if fee_bps >= MAX_BPS as u32 {
            return Err(AMMError::Msg("invalid fee".into()));
        }
        let extra = muldiv(
            U256::from(fee_bps),
            after_fee - U256::from(1u8),
            U256::from(MAX_BPS as u32 - fee_bps),
            false,
        )
        .map_err(|e| AMMError::Msg(format!("metadex_basic fee gross-up: {e}")))?;
        after_fee
            .checked_add(extra)
            .ok_or(AMMError::ArithmeticError)
    }

    fn refresh_prices(&mut self) {
        if let Ok(p) = self.calculate_price(self.token_a.address, self.token_b.address) {
            self.token_a_price = p;
            self.token_b_price = if p != 0.0 { 1.0 / p } else { 0.0 };
        }
    }

    fn ensure_not_paused(&self) -> Result<(), AMMError> {
        if self.paused {
            return Err(AMMError::Msg("MetaDEX03 Basic pool is paused".to_string()));
        }
        Ok(())
    }

    /// Current deployments use `CustomFeeModule`. If a pool is switched to an
    /// unknown fee module we cannot safely infer its caller/amount-dependent fee
    /// from the cached `baseFee`, so refuse to quote until a Resync resolves it.
    fn ensure_fee_module_supported(&self) -> Result<(), AMMError> {
        if !self.fee_module_supported {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Basic pool {:?}: unsupported fee module {:?}",
                self.address, self.fee_module
            )));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AutomatedMarketMaker
// ---------------------------------------------------------------------------

impl AutomatedMarketMaker for MetadexBasicPool {
    fn address(&self) -> Address {
        self.address
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<FixedBytes<32>> {
        vec![
            IMetadexBasicPool::Sync::SIGNATURE_HASH,
            ICustomFeeModule::SetCustomFee::SIGNATURE_HASH,
            IMetadexBasicFactory::SetDefaultFee::SIGNATURE_HASH,
            IMetadexBasicFactory::SetFeeModule::SIGNATURE_HASH,
            IMetadexBasicFactory::SetMevTaxModule::SIGNATURE_HASH,
            IMetadexBasicFactory::SetPauseState::SIGNATURE_HASH,
            IMetadexBasicFactory::SetExactOutFeeQuoter::SIGNATURE_HASH,
            IMetadexBasicMevTaxModule::MultiplierSet::SIGNATURE_HASH,
            IMetadexBasicMevTaxModule::MinThresholdSet::SIGNATURE_HASH,
            IMetadexBasicMevTaxModule::BaseFeeFactorSet::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let Some(signature) = log.topics().first().copied() else {
            return Ok(SyncAction::None);
        };

        if signature == IMetadexBasicPool::Sync::SIGNATURE_HASH {
            let event = IMetadexBasicPool::Sync::decode_log(&log.inner)?;
            self.reserve_0 = event.reserve0;
            self.reserve_1 = event.reserve1;
            self.refresh_prices();
            return Ok(SyncAction::None);
        }

        if signature == ICustomFeeModule::SetCustomFee::SIGNATURE_HASH {
            if log.address() != self.fee_module {
                return Ok(SyncAction::None);
            }
            let event = ICustomFeeModule::SetCustomFee::decode_log(&log.inner)?;
            if event.pool == self.address {
                self.custom_fee = u32::try_from(event.fee).unwrap_or(u32::MAX);
                self.fee_module_supported = true;
                self.recompute_fee();
            }
            return Ok(SyncAction::None);
        }

        if log.address() != self.factory {
            // MEV module parameter events are emitted by the module itself.
            if signature == IMetadexBasicMevTaxModule::MultiplierSet::SIGNATURE_HASH
                && log.address() == self.mev_tax_module
            {
                let e = IMetadexBasicMevTaxModule::MultiplierSet::decode_log(&log.inner)?;
                if let Some(cfg) = self.mev_tax.as_mut() {
                    cfg.priority_fee_multiplier = e.priorityFeeMultiplier;
                }
            } else if signature == IMetadexBasicMevTaxModule::MinThresholdSet::SIGNATURE_HASH
                && log.address() == self.mev_tax_module
            {
                let e = IMetadexBasicMevTaxModule::MinThresholdSet::decode_log(&log.inner)?;
                if let Some(cfg) = self.mev_tax.as_mut() {
                    cfg.min_threshold = U256::from(e.minThreshold);
                }
            } else if signature == IMetadexBasicMevTaxModule::BaseFeeFactorSet::SIGNATURE_HASH
                && log.address() == self.mev_tax_module
            {
                let e = IMetadexBasicMevTaxModule::BaseFeeFactorSet::decode_log(&log.inner)?;
                if let Some(cfg) = self.mev_tax.as_mut() {
                    cfg.base_fee_factor = U256::from(e.baseFeeFactor);
                }
            }
            return Ok(SyncAction::None);
        }

        match signature {
            IMetadexBasicFactory::SetDefaultFee::SIGNATURE_HASH => {
                let e = IMetadexBasicFactory::SetDefaultFee::decode_log(&log.inner)?;
                self.default_fee = u32::try_from(e.defaultFee).unwrap_or(u32::MAX);
                if self.custom_fee == 0 {
                    self.recompute_fee();
                }
            }
            IMetadexBasicFactory::SetPauseState::SIGNATURE_HASH => {
                let e = IMetadexBasicFactory::SetPauseState::decode_log(&log.inner)?;
                self.paused = e.state;
            }
            IMetadexBasicFactory::SetFeeModule::SIGNATURE_HASH => {
                let e = IMetadexBasicFactory::SetFeeModule::decode_log(&log.inner)?;
                self.fee_module = e.feeModule;
                self.fee_module_supported = false;
                // The new module may expose a different fee interface; refresh the
                // full pool snapshot through the stable resync path.
                return Ok(SyncAction::Resync);
            }
            IMetadexBasicFactory::SetMevTaxModule::SIGNATURE_HASH => {
                let e = IMetadexBasicFactory::SetMevTaxModule::decode_log(&log.inner)?;
                self.mev_tax_module = e.mevTaxModule;
                self.mev_tax = None;
                return Ok(SyncAction::Resync);
            }
            IMetadexBasicFactory::SetExactOutFeeQuoter::SIGNATURE_HASH => {
                // Exact-out fee for the current static fee module is pool-level and
                // unaffected by the quoter address.
            }
            _ => {}
        }

        Ok(SyncAction::None)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        self.ensure_fee_module_supported()?;
        let input_token = self.token_in(base_token)?;
        let output_token = self.output_token(base_token, quote_token);
        let token_in_is_a = input_token.address == self.token_a.address;
        let net_in = input_token.fot_input_net_for(self.address, amount_in);
        let gross_out = self.amount_out_with_fee(token_in_is_a, net_in, self.fee)?;
        Ok(output_token.fot_net_for(self.address, gross_out))
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        self.ensure_fee_module_supported()?;
        let input_token = self.token_in(base_token)?.clone();
        let output_token = self.output_token(base_token, quote_token).clone();
        let token_in_is_a = input_token.address == self.token_a.address;
        let net_in = input_token.fot_input_net_for(self.address, amount_in);
        let math_in = Self::amount_after_fee(net_in, self.fee)?;
        let gross_out = self.curve_amount_out(token_in_is_a, math_in)?;

        if token_in_is_a {
            self.reserve_0 = self
                .reserve_0
                .checked_add(math_in)
                .ok_or(AMMError::ArithmeticError)?;
            self.reserve_1 = self
                .reserve_1
                .checked_sub(gross_out)
                .ok_or(AMMError::ArithmeticError)?;
        } else {
            self.reserve_1 = self
                .reserve_1
                .checked_add(math_in)
                .ok_or(AMMError::ArithmeticError)?;
            self.reserve_0 = self
                .reserve_0
                .checked_sub(gross_out)
                .ok_or(AMMError::ArithmeticError)?;
        }
        self.refresh_prices();
        Ok(output_token.fot_net_for(self.address, gross_out))
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        self.ensure_fee_module_supported()?;
        let output_token = self.output_token(base_token, quote_token);
        let input_token = self.token_in(base_token)?;
        let token_in_is_a = input_token.address == self.token_a.address;
        let gross_out = output_token.fot_gross_up_for(self.address, amount_out);
        let net_in = self.amount_in_with_fee(token_in_is_a, gross_out, self.fee)?;
        Ok(input_token.fot_input_gross_up_for(self.address, net_in))
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_a.address, self.token_b.address]
    }

    fn calculate_price(&self, base_token: Address, _quote_token: Address) -> Result<f64, AMMError> {
        if self.reserve_0 < U256::from(MIN_POOL_RESERVE)
            || self.reserve_1 < U256::from(MIN_POOL_RESERVE)
        {
            return Ok(0.0);
        }

        let r0_str = self.reserve_0.to_string();
        let r0_val = Float::parse_radix(&r0_str, 10)
            .map_err(|e| AMMError::Msg(format!("Float parse error: {e}")))?;
        let r0 = Float::with_val(MPFR_T_PRECISION, r0_val);

        let r1_str = self.reserve_1.to_string();
        let r1_val = Float::parse_radix(&r1_str, 10)
            .map_err(|e| AMMError::Msg(format!("Float parse error: {e}")))?;
        let r1 = Float::with_val(MPFR_T_PRECISION, r1_val);

        let shift = self.token_a.decimals as i32 - self.token_b.decimals as i32;
        let scale_factor = Float::with_val(MPFR_T_PRECISION, 10).pow(shift);
        let price_a = (r1 / r0) * scale_factor;
        let price_a_f64 = price_a.to_f64();

        if base_token == self.token_a.address {
            Ok(price_a_f64)
        } else if price_a_f64 == 0.0 {
            Ok(0.0)
        } else {
            Ok(1.0 / price_a_f64)
        }
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        let base_is_a = base_token == self.token_a.address;
        let base_is_b = base_token == self.token_b.address;
        let quote_is_a = quote_token == self.token_a.address;
        let quote_is_b = quote_token == self.token_b.address;
        if !base_is_a && !base_is_b {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if !quote_is_a && !quote_is_b {
            return Err(AMMError::TokenNotFound(quote_token));
        }
        if base_token == quote_token {
            return Err(AMMError::Msg(
                "base and quote tokens are the same".to_string(),
            ));
        }
        let price = if base_is_a {
            self.token_a_price
        } else {
            self.token_b_price
        };
        if price <= 0.0 || !price.is_finite() {
            return Err(AMMError::Msg("Invalid cached spot price".to_string()));
        }
        Ok(price)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        let r0 = u128::try_from(self.reserve_0).unwrap_or(u128::MAX);
        let r1 = u128::try_from(self.reserve_1).unwrap_or(u128::MAX);
        self.token_a.has_sufficient_liquidity(r0) && self.token_b.has_sufficient_liquidity(r1)
    }

    fn decimals(&self, token: Address) -> u8 {
        if token == self.token_a.address {
            self.token_a.decimals
        } else if token == self.token_b.address {
            self.token_b.decimals
        } else {
            0
        }
    }

    /// MetaDEX03 Basic pools are deployed on Ethereum, Base, Arbitrum, Optimism,
    /// Ink, Arc and Robinhood. Arc mainnet/testnet ids are both accepted.
    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![1, 10, 42161, 8453, 57073, 4663, 5042, 5042002])
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let addresses = vec![self.address];
        let datas = Self::fetch_batch(provider, addresses, block_number).await?;
        let Some(data) = datas.into_iter().next() else {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Basic pool {:?}: batch returned no row",
                self.address
            )));
        };
        if !data.ok {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Basic pool {:?}: failed to read on-chain state",
                self.address
            )));
        }
        self.apply_batch_data(data)?;
        Ok(self)
    }
}

// ---------------------------------------------------------------------------
// Batch initialization
// ---------------------------------------------------------------------------

impl MetadexBasicPool {
    const BATCH_STEP: usize = 30;

    async fn fetch_batch<N, P>(
        provider: P,
        addresses: Vec<Address>,
        block_number: BlockId,
    ) -> Result<Vec<MetadexBasicPoolData>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let return_data = IGetMetadexBasicPoolDataBatchRequestInstance::deploy_builder(
            provider,
            addresses.clone(),
        )
        .call_raw()
        .block(block_number)
        .await?;
        let data =
            <Vec<MetadexBasicPoolData> as SolValue>::abi_decode(&return_data).map_err(|e| {
                AMMError::Msg(format!(
                    "MetaDEX03 Basic batch decode failed (len={}): {e}",
                    return_data.len()
                ))
            })?;
        if data.len() != addresses.len() {
            tracing::warn!(
                target: "amms::metadex_basic::fetch_batch",
                expected = addresses.len(),
                decoded = data.len(),
                "MetaDEX03 Basic batch decode length mismatch"
            );
        }
        Ok(data)
    }

    fn apply_batch_data(&mut self, data: MetadexBasicPoolData) -> Result<(), AMMError> {
        if !data.ok || data.token0.is_zero() || data.token1.is_zero() {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Basic pool {:?}: incomplete batch data",
                self.address
            )));
        }
        if !data.feeModule.is_zero() && !data.customFeeOk {
            return Err(AMMError::Msg(format!(
                "MetaDEX03 Basic pool {:?}: unsupported fee module {:?} (expected CustomFeeModule.customFee)",
                self.address, data.feeModule
            )));
        }
        let d0 = u8::try_from(data.decimals0)
            .map_err(|_| AMMError::Msg("invalid token0 decimals".into()))?;
        let d1 = u8::try_from(data.decimals1)
            .map_err(|_| AMMError::Msg("invalid token1 decimals".into()))?;

        self.token_a = Token::new_with_decimals(data.token0, d0);
        self.token_b = Token::new_with_decimals(data.token1, d1);
        fot::apply_to_token(&mut self.token_a);
        fot::apply_to_token(&mut self.token_b);
        self.reserve_0 = data.reserve0;
        self.reserve_1 = data.reserve1;
        self.stable = data.stable;
        self.factory = data.factory;
        self.fee_module = data.feeModule;
        self.fee_module_supported = data.feeModule.is_zero() || data.customFeeOk;
        self.custom_fee = u32::try_from(data.customFee).unwrap_or(u32::MAX);
        self.default_fee = u32::try_from(data.defaultFee).unwrap_or(u32::MAX);
        self.fee = u32::try_from(data.baseFee).unwrap_or(u32::MAX);
        self.mev_tax_module = data.mevTaxModule;
        self.paused = data.paused;
        self.mev_tax = if data.mevTaxParsed && !data.mevTaxModule.is_zero() {
            Some(PriorityFeeMevTaxConfig {
                priority_fee_multiplier: u64::try_from(data.mevPriorityFeeMultiplier)
                    .unwrap_or(u64::MAX),
                min_threshold: data.mevMinThreshold,
                base_fee_factor: data.mevBaseFeeFactor,
                mev_tax_cap: u32::try_from(data.mevTaxCap).unwrap_or(u32::MAX),
                precision: data.mevPrecision,
            })
        } else {
            None
        };
        self.refresh_prices();
        Ok(())
    }

    /// Batch-initialize MetaDEX03 Basic pools from consumer-supplied pool addresses.
    ///
    /// `discover` is intentionally not implemented for this module; this is the
    /// initialization entry used by `Variant::init_batch`.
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
        let mut futures = FuturesUnordered::new();

        for group in addresses.chunks(Self::BATCH_STEP) {
            let provider = provider.clone();
            let group = group.to_vec();
            futures.push(async move {
                let mut last_err = None;
                for attempt in 0..3u8 {
                    match Self::fetch_batch(provider.clone(), group.clone(), block_number).await {
                        Ok(data) => {
                            return Ok::<(Vec<Address>, Vec<MetadexBasicPoolData>), AMMError>((
                                group, data,
                            ))
                        }
                        Err(e) => {
                            last_err = Some(e);
                            if attempt < 2 {
                                sleep(Duration::from_millis(400 * (1 + attempt as u64))).await;
                            }
                        }
                    }
                }
                Err(last_err
                    .unwrap_or_else(|| AMMError::Msg("MetaDEX03 Basic batch fetch failed".into())))
            });
        }

        while let Some(result) = futures.next().await {
            match result {
                Ok((group, datas)) => {
                    for (address, data) in group.into_iter().zip(datas.into_iter()) {
                        let Some(amm) = map.get_mut(&address) else {
                            continue;
                        };
                        let AMM::MetadexBasicPool(pool) = amm else {
                            continue;
                        };
                        if let Err(e) = pool.apply_batch_data(data) {
                            tracing::warn!(
                                target: "amms::metadex_basic::init_batch",
                                ?address,
                                error = %e,
                                "Skipping MetaDEX03 Basic pool with invalid batch data"
                            );
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        target: "amms::metadex_basic::init_batch",
                        error = %e,
                        "MetaDEX03 Basic batch contract call failed, skipping batch"
                    );
                }
            }
        }

        let valid: Vec<AMM> = map
            .into_values()
            .filter(|amm| match amm {
                AMM::MetadexBasicPool(p) => {
                    !p.token_a.address.is_zero()
                        && !p.token_b.address.is_zero()
                        && p.fee_module_supported
                }
                _ => false,
            })
            .collect();

        tracing::info!(
            target: "amms::metadex_basic::init_batch",
            valid = valid.len(),
            "MetaDEX03 Basic batch initialization complete"
        );
        Ok(valid)
    }

    /// Refresh the full Basic pool state (used by Resync / maintenance coverage).
    pub async fn sync_all_pools<N, P>(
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

        for group in addresses.chunks(Self::BATCH_STEP) {
            let group = group.to_vec();
            let datas = Self::fetch_batch(provider.clone(), group.clone(), block_number).await?;
            for (address, data) in group.into_iter().zip(datas.into_iter()) {
                let Some(amm) = map.get_mut(&address) else {
                    continue;
                };
                let AMM::MetadexBasicPool(pool) = amm else {
                    continue;
                };
                match pool.apply_batch_data(data) {
                    Ok(()) => {
                        applied.insert(address);
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "amms::metadex_basic::sync_all_pools",
                            ?address,
                            error = %e,
                            "MetaDEX03 Basic sync skipped an incomplete pool row"
                        );
                    }
                }
            }
        }

        // Only return pools that were actually refreshed; the maintenance resync
        // caller would otherwise mark a failed read as synced.
        Ok(map
            .into_iter()
            .filter(|(address, _)| applied.contains(address))
            .map(|(_, amm)| amm)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use alloy::rpc::types::Log;

    fn token(address: Address, decimals: u8) -> Token {
        Token::new_with_decimals(address, decimals)
    }

    fn test_pool(stable: bool) -> MetadexBasicPool {
        let mut pool = MetadexBasicPool {
            address: address!("1111111111111111111111111111111111111111"),
            token_a: token(address!("2222222222222222222222222222222222222222"), 18),
            token_b: token(address!("3333333333333333333333333333333333333333"), 6),
            reserve_0: U256::from(1_000_000_000_000_000_000u128),
            reserve_1: U256::from(1_000_000_000u128),
            fee: 30,
            default_fee: 30,
            fee_module_supported: true,
            stable,
            ..Default::default()
        };
        pool.refresh_prices();
        pool
    }

    fn make_log(address: Address, data: alloy::primitives::LogData) -> Log {
        Log {
            inner: alloy::primitives::Log { address, data },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        }
    }

    #[test]
    fn volatile_exact_out_is_minimal() {
        let pool = test_pool(false);
        let target_out = U256::from(1_000_000u64);
        let amount_in = pool
            .simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, target_out)
            .unwrap();
        let out = pool
            .simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)
            .unwrap();
        assert!(out >= target_out);
    }

    #[test]
    fn stable_exact_out_is_minimal() {
        let pool = test_pool(true);
        let target_out = U256::from(1_000_000u64);
        let amount_in = pool
            .simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, target_out)
            .unwrap();
        let out = pool.get_amount_out_stable(true, amount_in).unwrap();
        assert!(out >= target_out);
    }

    #[test]
    fn sync_event_updates_reserves() {
        let mut pool = test_pool(false);
        let event = IMetadexBasicPool::Sync {
            reserve0: U256::from(42u64),
            reserve1: U256::from(99u64),
        };
        let log = make_log(pool.address, event.encode_log_data());
        let action = pool.sync(&log).unwrap();
        assert_eq!(action, SyncAction::None);
        assert_eq!(pool.reserve_0, U256::from(42u64));
        assert_eq!(pool.reserve_1, U256::from(99u64));
    }

    #[test]
    fn custom_and_default_fee_events_are_applied() {
        let mut pool = test_pool(false);
        pool.factory = address!("4444444444444444444444444444444444444444");
        pool.fee_module = address!("5555555555555555555555555555555555555555");

        let custom = ICustomFeeModule::SetCustomFee {
            pool: pool.address,
            fee: U256::from(5u8),
        };
        let log = make_log(pool.fee_module, custom.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.custom_fee, 5);
        assert_eq!(pool.fee, 5);

        let default = IMetadexBasicFactory::SetDefaultFee {
            defaultFee: U256::from(10u8),
        };
        let log = make_log(pool.factory, default.encode_log_data());
        pool.sync(&log).unwrap();
        assert_eq!(pool.default_fee, 10);
        // custom fee still overrides the default
        assert_eq!(pool.fee, 5);
    }

    #[test]
    fn zero_input_returns_zero() {
        let pool = test_pool(true);
        assert_eq!(
            pool.simulate_swap(pool.token_a.address, pool.token_b.address, U256::ZERO)
                .unwrap(),
            U256::ZERO
        );
        assert_eq!(
            pool.simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, U256::ZERO)
                .unwrap(),
            U256::ZERO
        );
    }

    #[test]
    fn exact_out_above_reserve_errors() {
        let pool = test_pool(false);
        assert!(pool
            .simulate_swap_exact_out(
                pool.token_a.address,
                pool.token_b.address,
                pool.reserve_1 + U256::from(1u8),
            )
            .is_err());
    }

    #[test]
    fn fee_and_mev_module_changes_require_resync() {
        let mut pool = test_pool(false);
        pool.factory = address!("4444444444444444444444444444444444444444");
        pool.fee_module = address!("5555555555555555555555555555555555555555");

        let new_fee_module = address!("6666666666666666666666666666666666666666");
        let event = IMetadexBasicFactory::SetFeeModule {
            feeModule: new_fee_module,
            gasLimit: 50_000,
        };
        let log = make_log(pool.factory, event.encode_log_data());
        assert!(matches!(pool.sync(&log).unwrap(), SyncAction::Resync));
        assert_eq!(pool.fee_module, new_fee_module);
        assert!(!pool.fee_module_supported);
        assert!(pool
            .simulate_swap(pool.token_a.address, pool.token_b.address, U256::from(1u64))
            .is_err());

        let new_mev_module = address!("7777777777777777777777777777777777777777");
        let event = IMetadexBasicFactory::SetMevTaxModule {
            mevTaxModule: new_mev_module,
            gasLimit: 50_000,
        };
        let log = make_log(pool.factory, event.encode_log_data());
        assert!(matches!(pool.sync(&log).unwrap(), SyncAction::Resync));
        assert_eq!(pool.mev_tax_module, new_mev_module);
        assert!(pool.mev_tax.is_none());
    }

    #[test]
    fn zero_fee_indicator_means_zero_fee() {
        let mut pool = test_pool(false);
        pool.custom_fee = ZERO_FEE_INDICATOR;
        pool.recompute_fee();
        assert_eq!(pool.fee, 0);
    }

    #[test]
    fn simulate_swap_mut_updates_reserves_net_of_fee() {
        let mut pool = test_pool(false);
        let reserve_0 = pool.reserve_0;
        let reserve_1 = pool.reserve_1;
        let amount_in = U256::from(1_000_000_000_000_000u128); // 0.001 token A (18 dec)
        let net_in = MetadexBasicPool::amount_after_fee(amount_in, pool.fee).unwrap();
        let gross_out = pool
            .get_amount_out_volatile(net_in, reserve_0, reserve_1)
            .unwrap();
        let out = pool
            .simulate_swap_mut(pool.token_a.address, pool.token_b.address, amount_in)
            .unwrap();
        assert_eq!(out, gross_out);
        assert_eq!(pool.reserve_0, reserve_0 + net_in);
        assert_eq!(pool.reserve_1, reserve_1 - gross_out);
    }

    #[test]
    fn total_fee_includes_priority_fee_mev_tax() {
        let mut pool = test_pool(false);
        pool.mev_tax_module = address!("6666666666666666666666666666666666666666");
        pool.mev_tax = Some(PriorityFeeMevTaxConfig {
            priority_fee_multiplier: 1_000_000,
            min_threshold: U256::ZERO,
            base_fee_factor: U256::ZERO,
            mev_tax_cap: 100_000,
            precision: U256::from(1_000_000_000_000u64),
        });
        // priority fee = 1 gwei -> 1000 pips -> 10 bps (ceil(1000/100)) + base 30
        let gasprice = U256::from(1_000_000_000u64);
        assert_eq!(pool.total_fee_bps(gasprice, U256::ZERO), 40);
        // at/below basefee -> no MEV tax
        assert_eq!(pool.total_fee_bps(gasprice, gasprice), 30);
    }

    #[test]
    fn paused_pool_refuses_quotes() {
        let pool = {
            let mut p = test_pool(false);
            p.paused = true;
            p
        };
        assert!(pool
            .simulate_swap(pool.token_a.address, pool.token_b.address, U256::from(1u64),)
            .is_err());
    }
}
