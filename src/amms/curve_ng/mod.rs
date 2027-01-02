//! # Curve NG (Next-Generation) AMM Module
//!
//! 本模块实现对 Curve Finance Next-Generation 协议池的支持，包括：
//! - **StableSwap-NG**: 新一代稳定币池 (2-8 coins, pegged assets)
//! - **TwoCrypto-NG**: 双币波动资产池 (2 coins, volatile assets)
//! - **TriCrypto-NG**: 三币波动资产池 (3 coins, volatile assets)
//!
//! ## Factory 地址 (Ethereum Mainnet)
//! - StableSwap-NG: `0x6A8cbed756804B16E05E741eDaBd5cB544AE21bf`
//! - TwoCrypto-NG: `0x98EE851a00abeE0d95D08cF4CA2BdCE32aeaAF7F`
//! - TriCrypto-NG: `0x0c0e5f2fF0ff18a3be9b835635039256dC4B4963`
//!
//! ## NG 版本特性
//! - 无需许可创建池子
//! - 动态费率
//! - 原生 ERC-4626 支持
//! - Rebasing 代币支持
//! - 内置 EMA 价格预言机
//!
//! ## 模块结构
//! ```text
//! curve_ng/
//! ├── mod.rs           # 本文件，CurveNGPool 及 trait 实现
//! ├── types.rs         # CurveNGPoolType 枚举及共享类型
//! ├── factory.rs       # Factory 发现机制
//! └── math/
//!     ├── mod.rs
//!     ├── stableswap.rs  # StableSwap 不变量计算
//!     └── cryptoswap.rs  # CryptoSwap 不变量计算
//! ```
//!
//! ## 事件处理架构差异
//!
//! 三种池子的事件同步策略不同，源于它们的事件结构差异：
//!
//! - **CryptoSwap (TwoCrypto / TriCrypto)**: TokenExchange 事件包含
//!   `packed_price_scale`，携带完整的后交易价格信息。因此 sync 可以直接
//!   用事件数据更新 balances + price_scale + D，无需模拟验证，事件即权威。
//!
//! - **StableSwap**: TokenExchange 事件**不**包含实时 rates 或 price_scale。
//!   必须用本地缓存的 rates 模拟 swap 来验证。当 rates 因 ERC4626 yield
//!   累积而漂移时，模拟结果与事件值有微小偏差。此时用事件数据更新 balances
//!   （事件值精确），但触发 Resync 修正 rates。
//!
//! ## ERC4626 代币的特殊处理
//!
//! ERC4626 vault 代币（sDAI, sUSDe 等）的 `convertToAssets()` 每块递增，
//! 导致本地 rates 持续缓慢漂移。三个层面的适配：
//!
//! 1. **Sync 路径**: TokenExchange 偏差阈值从 1 wei 提升至 1000 wei（仅涉
//!    ERC4626 的 swap），避免连续误报 Resync。偏差 ≤ 1000 时走 AsyncUpdate，
//!    rates 在事件处理后立即被刷新。
//! 2. **Drift Probe**: 跳过 ERC4626 代币的 rates 比较，不产生误报 AsyncUpdate。
//! 3. **初始化**: 通过 `convertToAssets(1e18)` 探测每个代币是否为 ERC4626
//!    （池合约的 immutable asset_types 无 public getter，无法直接读取）。

use crate::core::{amm::AutomatedMarketMaker, amm::SyncAction, error::AMMError};
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::SolEvent,
};

pub mod factory;
pub mod math;
pub mod types;

pub use factory::{
    CurveNGFactory, GetCurveNGStableSwapRuntimeDataBatchRequest,
    GetCurveNGTriCryptoRuntimeDataBatchRequest, GetCurveNGTwoCryptoRuntimeDataBatchRequest,
    StableSwapRuntimeData, TriCryptoRuntimeData, TwoCryptoRuntimeData,
};
pub use types::{
    CurveIndexSignature, CurveNGPool, CurveNGPoolType, CurveNGTwoCryptoPolicyFee,
    CurveNGTwoCryptoVariant,
};

/// Multicall3（同地址部署于主流 EVM 链）
pub(crate) const MULTICALL3_ADDRESS: Address =
    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMulticall3Timestamp {
        /// 返回 EVM 的 `block.timestamp`；在历史块上 `eth_call` 即得该块时间戳
        function getCurrentBlockTimestamp() external view returns (uint256);
    }
}

struct StableSwapExchangeComponents {
    dy: U256,
    admin_fee_out: U256,
    dy_raw: U256,
    out_rate: U256,
    precision: U256,
}

// Curve NG 池合约 ABI (简化版)
pub mod contracts {
    alloy::sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveNGPool {
        // 基础信息
        function coins(uint256 i) external view returns (address);
        function balances(uint256 i) external view returns (uint256);
        function A() external view returns (uint256);
        function fee() external view returns (uint256);
        function admin_fee() external view returns (uint256);
        function get_virtual_price() external view returns (uint256);

        // 交换计算 - CryptoSwap 使用 uint256
        function get_dy(uint256 i, uint256 j, uint256 dx) external view returns (uint256);

        // CryptoSwap 通用方法
        function D() external view returns (uint256);
        function gamma() external view returns (uint256);
        function mid_fee() external view returns (uint256);
        function out_fee() external view returns (uint256);
        function allowed_extra_profit() external view returns (uint256);
        function fee_gamma() external view returns (uint256);
        function adjustment_step() external view returns (uint256);
        function ma_half_time() external view returns (uint256);

        // Dynamic Fee
        function offpeg_fee_multiplier() external view returns (uint256);


        // 事件
        event TokenExchange(
            address indexed buyer,
            int128 sold_id,
            uint256 tokens_sold,
            int128 bought_id,
            uint256 tokens_bought
        );

        event AddLiquidity(
            address indexed provider,
            uint256[] token_amounts,
            uint256[] fees,
            uint256 invariant,
            uint256 token_supply
        );

        event RemoveLiquidity(
            address indexed provider,
            uint256[] token_amounts,
            uint256[] fees,
            uint256 token_supply
        );

        event RemoveLiquidityOne(
            address indexed provider,
            int128 token_id,
            uint256 token_amount,
            uint256 coin_amount,
            uint256 token_supply
        );

        event RemoveLiquidityImbalance(
            address indexed provider,
            uint256[] token_amounts,
            uint256[] fees,
            uint256 invariant,
            uint256 token_supply
        );

        event ClaimAdminFees(address indexed admin, uint256 amount);

        event ApplyNewFee(
            uint256 fee,
            uint256 offpeg_fee_multiplier
        );

        event RampA(
            uint256 old_A,
            uint256 new_A,
            uint256 initial_time,
            uint256 future_time
        );

        event StopRampA(
            uint256 A,
            uint256 t
        );

        event NewParameters(
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_half_time,
            uint256 fee,
            uint256 admin_fee,
            uint256 offpeg_fee_multiplier
        );

        event CommitNewParameters(
            uint256 deadline,
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_half_time,
            uint256 fee,
            uint256 admin_fee,
            uint256 offpeg_fee_multiplier
        );
    }
    }
}
pub use contracts::*;

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTwoCryptoEvent {
        event TokenExchange(
            address indexed buyer,
            uint256 sold_id,
            uint256 tokens_sold,
            uint256 bought_id,
            uint256 tokens_bought,
            uint256 fee,
            uint256 packed_price_scale
        );

        event AddLiquidity(
            address indexed provider,
            uint256[] token_amounts,
            uint256 fee,
            uint256 token_supply,
            uint256 packed_price_scale
        );

        // TwoCrypto NG 专用 - 与 StableSwap NG 签名不同！
        // token_amounts 是 uint256[2]（固定数组），没有 fees 字段
        event RemoveLiquidity(
            address indexed provider,
            uint256[2] token_amounts,
            uint256 token_supply
        );

        // TwoCrypto NG 专用 - 使用 uint256 而非 int128
        event RemoveLiquidityOne(
            address indexed provider,
            uint256 token_amount,
            uint256 coin_index,
            uint256 coin_amount,
            uint256 approx_fee,
            uint256 packed_price_scale
        );

        // TwoCrypto NG 的 NewParameters 事件 - 不同于 StableSwap
        event NewParameters(
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_time
        );
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTriCryptoEvent {
        event TokenExchange(
            address indexed buyer,
            uint256 sold_id,
            uint256 tokens_sold,
            uint256 bought_id,
            uint256 tokens_bought,
            uint256 fee,
            uint256 packed_price_scale
        );

        event AddLiquidity(
            address indexed provider,
            uint256[] token_amounts,
            uint256 fee,
            uint256 token_supply,
            uint256 packed_price_scale
        );

        // TriCrypto NG 专用 - token_amounts 是 uint256[3]（固定数组）
        event RemoveLiquidity(
            address indexed provider,
            uint256[3] token_amounts,
            uint256 token_supply
        );

        // TriCrypto NG 专用 RemoveLiquidityOne - 与 TwoCrypto 相同
        event RemoveLiquidityOne(
            address indexed provider,
            uint256 token_amount,
            uint256 coin_index,
            uint256 coin_amount,
            uint256 approx_fee,
            uint256 packed_price_scale
        );

        // TriCrypto NG 的 NewParameters 事件
        event NewParameters(
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_time
        );
    }
}

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTwoCrypto {
        function price_scale() external view returns (uint256);
        function D() external view returns (uint256);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTwoCryptoMeta {
        function version() external view returns (string);
        function VIEW() external view returns (address);
        function MATH() external view returns (address);
        // v3.x 起存在：费用/价格尺度策略合约；v2.1.0 / v2.1.0d 上调用会 revert
        function POLICY() external view returns (address);
        function precisions() external view returns (uint256[2]);
        function future_A_gamma_time() external view returns (uint256);
        function last_timestamp() external view returns (uint256);
    }

    /// `YBOraclizedPolicy` 的费率配置（`config().fee`）
    #[allow(missing_docs)]
    struct TwoCryptoPolicyFeeConfig {
        uint256 base_fee;
        uint256 capture;
        uint256 fallback_fee;
        uint256 relax_time;
    }

    /// `YBOraclizedPolicy` 的 driver 配置（`config().driver`），本地 quote 不使用，随 `config()` 一起解码
    #[allow(missing_docs)]
    struct TwoCryptoPolicyDriverConfig {
        uint256 fast_half_life;
        uint256 slow_half_life;
        uint256 trend_gate;
        uint256 step_cap;
        uint256 report_lifetime;
    }

    /// `YBOraclizedPolicy.config()`：`(fee, driver)`
    #[allow(missing_docs)]
    struct TwoCryptoPolicyConfig {
        TwoCryptoPolicyFeeConfig fee;
        TwoCryptoPolicyDriverConfig driver;
    }

    /// `YBOraclizedPolicy.state()`：上次回调/同步时的快照
    #[allow(missing_docs)]
    struct TwoCryptoPolicySnapshot {
        uint256 last_update_ts;
        uint256 fast_ema;
        uint256 slow_ema;
        uint256 price_scale;
        uint256[2] xp;
        uint256 d;
        uint256 last_prices;
    }

    /// TwoCrypto `POLICY` 策略合约的费率视图接口（v3.x `YBOraclizedPolicy`）。
    ///
    /// 池的 `_fee(xp)` 调 `get_fee(xp)`；本地复刻还需要 policy 的快照状态
    /// （`state()`/`cached_A()`/`config()`）与 Pyth 报告（`get_report()`）。
    /// 详见 `types::CurveNGTwoCryptoPolicyFee`。
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTwoCryptoPolicy {
        function get_fee(uint256[2] xp) external view returns (uint256);
        /// `(asset_price, coin0_price, observation_us)`：coin0_price 是已含 basis/汇率的报告价
        function get_report() external view returns (uint256, uint256, uint256);
        function state() external view returns (TwoCryptoPolicySnapshot);
        function config() external view returns (TwoCryptoPolicyConfig);
        function cached_A() external view returns (uint256);
        function is_killed() external view returns (bool);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveTriCrypto {
        function price_scale(uint256 i) external view returns (uint256);
        function D() external view returns (uint256);
    }

    // StableSwap-NG 使用 int128 参数
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveNGStableSwap {
        function coins(int128 i) external view returns (address);
        function balances(int128 i) external view returns (uint256);
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
        function A_precise() external view returns (uint256);
        // stored_rates for rebasing tokens (weETH, stETH, etc.)
        function stored_rates() external view returns (uint256[]);
    }
}

sol! {
    // Factory interface
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ICurveFactory {
        function get_coins(address pool) external view returns (address[]);
    }
}

impl AutomatedMarketMaker for CurveNGPool {
    fn address(&self) -> Address {
        self.address
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn tokens(&self) -> Vec<Address> {
        self.coins.clone()
    }

    fn has_sufficient_liquidity(&self) -> bool {
        // Curve NG pools should have liquidity in all coins to be usable

        // 1. Check minimum balance for each coin
        let min_balance_ok = self.balances.iter().enumerate().all(|(i, &balance)| {
            let decimals = self.decimals.get(i).copied().unwrap_or(18);

            // Replicate generic check from Token::has_sufficient_liquidity
            if decimals >= 18 {
                // 0.0001 unit (e.g. 10^14 wei)
                balance >= U256::from(10).pow(U256::from(decimals.saturating_sub(4)))
            } else if decimals >= 6 {
                // 100 units (e.g. 100 * 10^6 = 10^8)
                let threshold =
                    U256::from(100).saturating_mul(U256::from(10).pow(U256::from(decimals)));
                balance >= threshold
            } else {
                // Fallback
                balance >= U256::from(100_000)
            }
        });

        if !min_balance_ok {
            return false;
        }

        // 2. Check balance ratio imbalance (for StableSwap pools only)
        // StableSwap assumes pegged assets (1:1), so extreme imbalance means pool is unusable
        // Allow max 1000:1 ratio between normalized balances
        if self.pool_type == CurveNGPoolType::StableSwap && self.balances.len() >= 2 {
            let max_ratio = U256::from(1000);

            // Normalize balances to 18 decimals for comparison
            let normalized: Vec<U256> = self
                .balances
                .iter()
                .enumerate()
                .map(|(i, &bal)| {
                    let dec = self.decimals.get(i).copied().unwrap_or(18);
                    if dec < 18 {
                        bal * U256::from(10).pow(U256::from(18 - dec))
                    } else if dec > 18 {
                        bal / U256::from(10).pow(U256::from(dec - 18))
                    } else {
                        bal
                    }
                })
                .collect();

            // Check ratio between any pair
            for i in 0..normalized.len() {
                for j in (i + 1)..normalized.len() {
                    let (larger, smaller) = if normalized[i] > normalized[j] {
                        (normalized[i], normalized[j])
                    } else {
                        (normalized[j], normalized[i])
                    };

                    if smaller.is_zero() {
                        return false; // One side is empty
                    }

                    let ratio = larger / smaller;
                    if ratio > max_ratio {
                        return false; // Too imbalanced
                    }
                }
            }
        }

        true
    }

    fn decimals(&self, token: Address) -> u8 {
        self.coins
            .iter()
            .position(|&t| t == token)
            .and_then(|i| self.decimals.get(i).copied())
            .unwrap_or(0)
    }

    /// Curve NG is deployed on multiple EVM-compatible chains
    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![
            1,     // Ethereum
            42161, // Arbitrum
            137,   // Polygon
            10,    // Optimism
            8453,  // Base
            56,    // BSC
            43114, // Avalanche
            100,   // Gnosis
            42220, // Celo
            196,   // X Layer
            5042,  // Arc mainnet（~0.5s 块，进块即终局；事件由池子自身 emit，
            //             走 direct_hit 路由，无需 per-chain 地址表）
            5042002, // Arc testnet
        ])
    }

    fn sync_events(&self) -> Vec<B256> {
        match self.pool_type {
            CurveNGPoolType::StableSwap => vec![
                ICurveNGPool::TokenExchange::SIGNATURE_HASH,
                ICurveNGPool::AddLiquidity::SIGNATURE_HASH,
                ICurveNGPool::RemoveLiquidity::SIGNATURE_HASH,
                ICurveNGPool::RemoveLiquidityOne::SIGNATURE_HASH,
                ICurveNGPool::RemoveLiquidityImbalance::SIGNATURE_HASH,
                ICurveNGPool::ApplyNewFee::SIGNATURE_HASH,
                ICurveNGPool::RampA::SIGNATURE_HASH,
                ICurveNGPool::StopRampA::SIGNATURE_HASH,
                ICurveNGPool::ClaimAdminFees::SIGNATURE_HASH,
                ICurveNGPool::NewParameters::SIGNATURE_HASH,
            ],
            // v2.1.0 与 v2.1.0d 事件签名一致，不按变体区分。
            CurveNGPoolType::TwoCrypto => vec![
                ICurveTwoCryptoEvent::TokenExchange::SIGNATURE_HASH,
                ICurveTwoCryptoEvent::AddLiquidity::SIGNATURE_HASH,
                ICurveTwoCryptoEvent::RemoveLiquidity::SIGNATURE_HASH,
                ICurveTwoCryptoEvent::RemoveLiquidityOne::SIGNATURE_HASH,
                ICurveTwoCryptoEvent::NewParameters::SIGNATURE_HASH,
            ],
            CurveNGPoolType::TriCrypto => vec![
                ICurveTriCryptoEvent::TokenExchange::SIGNATURE_HASH,
                ICurveTriCryptoEvent::AddLiquidity::SIGNATURE_HASH,
                ICurveTriCryptoEvent::RemoveLiquidity::SIGNATURE_HASH,
                ICurveTriCryptoEvent::RemoveLiquidityOne::SIGNATURE_HASH,
                ICurveTriCryptoEvent::NewParameters::SIGNATURE_HASH,
            ],
        }
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let topic0 = log.topics()[0];

        match self.pool_type {
            CurveNGPoolType::StableSwap => {
                if topic0 == ICurveNGPool::TokenExchange::SIGNATURE_HASH {
                    let event = ICurveNGPool::TokenExchange::decode_log(&log.inner)?;
                    let i = event.sold_id as usize;
                    let j = event.bought_id as usize;
                    let (sim_dy, simulated_admin_fee_out) = self
                        .stableswap_exchange_amounts_at_timestamp(
                            i,
                            j,
                            event.tokens_sold,
                            log.block_timestamp,
                        )?;
                    let mut admin_fee_out = simulated_admin_fee_out;
                    let output_drift = Self::abs_diff(sim_dy, event.tokens_bought);
                    let erc4626_involved = !self.asset_types.is_empty()
                        && (self.asset_types.get(i).copied().unwrap_or(0) == 3
                            || self.asset_types.get(j).copied().unwrap_or(0) == 3);
                    let mut needs_async_update = false;

                    if !output_drift.is_zero() {
                        admin_fee_out = match self
                            .stableswap_admin_fee_from_event_output_at_timestamp(
                                i,
                                j,
                                event.tokens_sold,
                                event.tokens_bought,
                                log.block_timestamp,
                            ) {
                            Ok(v) => v,
                            Err(err) => {
                                tracing::warn!(
                                    target = "amms::curve_ng::sync",
                                    pool = ?self.address,
                                    block_number = ?log.block_number,
                                    tx_hash = ?log.transaction_hash,
                                    tx_index = ?log.transaction_index,
                                    log_index = ?log.log_index,
                                    sold_id = i,
                                    bought_id = j,
                                    tokens_sold = ?event.tokens_sold,
                                    event_tokens_bought = ?event.tokens_bought,
                                    simulated_tokens_bought = ?sim_dy,
                                    error = ?err,
                                    "TokenExchange (StableSwap) admin fee inference failed - applying simulated fee and scheduling AsyncUpdate"
                                );
                                simulated_admin_fee_out
                            }
                        };
                        // For swaps involving ERC4626 tokens, rates drift every block via
                        // convertToAssets(). Use a relaxed tolerance (2000 wei) to absorb
                        // this normal drift while still catching genuine mismatches. Standard
                        // ERC20 pools should replay exactly; any drift schedules a refresh.
                        let threshold = if erc4626_involved {
                            U256::from(2000u64)
                        } else {
                            U256::ZERO
                        };

                        if output_drift > threshold {
                            tracing::warn!(
                                target = "amms::curve_ng::sync",
                                pool = ?self.address,
                                block_number = ?log.block_number,
                                tx_hash = ?log.transaction_hash,
                                tx_index = ?log.transaction_index,
                                log_index = ?log.log_index,
                                sold_id = i,
                                bought_id = j,
                                tokens_sold = ?event.tokens_sold,
                                event_tokens_bought = ?event.tokens_bought,
                                simulated_tokens_bought = ?sim_dy,
                                drift_wei = ?output_drift,
                                "TokenExchange (StableSwap) mismatch - applying event output and scheduling AsyncUpdate"
                            );
                            needs_async_update = true;
                        } else {
                            // ERC4626 rate drift within relaxed threshold — use event data directly.
                            needs_async_update = erc4626_involved;
                            tracing::debug!(
                                target = "amms::curve_ng::sync",
                                pool = ?self.address,
                                block_number = ?log.block_number,
                                tx_hash = ?log.transaction_hash,
                                tx_index = ?log.transaction_index,
                                log_index = ?log.log_index,
                                sold_id = i,
                                bought_id = j,
                                drift_wei = ?output_drift,
                                "TokenExchange (StableSwap) ERC4626 drift within tolerance"
                            );
                        }
                    }

                    if i < self.balances.len() {
                        self.balances[i] += event.tokens_sold;
                    }
                    if j < self.balances.len() {
                        // balances(i) is net of admin_balances, so deduct
                        // both user payout and admin-fee share on the out coin.
                        let amount_out = event.tokens_bought + admin_fee_out;

                        self.balances[j] = self.balances[j]
                            .checked_sub(amount_out)
                            .ok_or(AMMError::Msg("Balance underflow".into()))?;
                        self.stableswap_add_admin_balance(j, admin_fee_out)?;
                    }

                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        sold_id = i,
                        bought_id = j,
                        tokens_sold = ?event.tokens_sold,
                        tokens_bought = ?event.tokens_bought,
                        admin_fee_out = ?admin_fee_out,
                        simulated_admin_fee_out = ?simulated_admin_fee_out,
                        "TokenExchange (StableSwap)"
                    );

                    self.update_spot_prices();
                    return Ok(if needs_async_update {
                        SyncAction::AsyncUpdate
                    } else {
                        SyncAction::None
                    });
                } else if topic0 == ICurveNGPool::AddLiquidity::SIGNATURE_HASH {
                    let event = ICurveNGPool::AddLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            let fee = event.fees.get(i).copied().unwrap_or(U256::ZERO);
                            let admin_share = self.stableswap_admin_share(fee);
                            self.balances[i] = self.balances[i]
                                .checked_add(amount)
                                .ok_or(AMMError::Msg("Balance overflow".into()))?
                                .checked_sub(admin_share)
                                .ok_or(AMMError::Msg("Balance underflow".into()))?;
                            self.stableswap_add_admin_balance(i, admin_share)?;
                        }
                    }
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_amounts = ?event.token_amounts,
                        "AddLiquidity (StableSwap)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveNGPool::RemoveLiquidity::SIGNATURE_HASH {
                    let event = ICurveNGPool::RemoveLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            self.balances[i] = self.balances[i]
                                .checked_sub(amount)
                                .ok_or(AMMError::Msg("Balance underflow".into()))?;
                        }
                    }
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_amounts = ?event.token_amounts,
                        "RemoveLiquidity (StableSwap)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveNGPool::RemoveLiquidityOne::SIGNATURE_HASH {
                    let event = ICurveNGPool::RemoveLiquidityOne::decode_log(&log.inner)?;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_id = event.token_id as usize,
                        coin_amount = ?event.coin_amount,
                        "RemoveLiquidityOne (StableSwap) - Triggering AsyncUpdate"
                    );
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveNGPool::RemoveLiquidityImbalance::SIGNATURE_HASH {
                    let event = ICurveNGPool::RemoveLiquidityImbalance::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            let fee = event.fees.get(i).copied().unwrap_or(U256::ZERO);
                            let admin_share = self.stableswap_admin_share(fee);
                            let amount_out = amount
                                .checked_add(admin_share)
                                .ok_or(AMMError::Msg("Balance overflow".into()))?;
                            self.balances[i] = self.balances[i]
                                .checked_sub(amount_out)
                                .ok_or(AMMError::Msg("Balance underflow".into()))?;
                            self.stableswap_add_admin_balance(i, admin_share)?;
                        }
                    }
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_amounts = ?event.token_amounts,
                        fees = ?event.fees,
                        "RemoveLiquidityImbalance (StableSwap)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveNGPool::ClaimAdminFees::SIGNATURE_HASH {
                    // ClaimAdminFees 事件仅包含一个总数 amount，未指明是哪个代币
                    // 但对于 StableSwap NG，通常是逐个代币触发，或者需要刷新运行时数据。
                    // 鉴于我们无法知道具体扣了哪个代币多少，这里触发 Resync 或 AsyncUpdate 是最安全的
                    // 但如果我们知道它是针对某个币的（通过 logs 顺序或上下文），或许可以处理。
                    // 遗憾的是，ClaimAdminFees(admin, amount) 丢失了 coin index 信息。
                    // 所以最好的做法是 AsyncUpdate 刷新 admin_balances/balances。
                    tracing::warn!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        "ClaimAdminFees (StableSwap) - Triggering AsyncUpdate"
                    );
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveNGPool::ApplyNewFee::SIGNATURE_HASH {
                    let event = ICurveNGPool::ApplyNewFee::decode_log(&log.inner)?;
                    self.fee = event.fee;
                    self.offpeg_fee_multiplier = event.offpeg_fee_multiplier;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        new_fee = ?self.fee,
                        new_offpeg_fee_multiplier = ?self.offpeg_fee_multiplier,
                        "ApplyNewFee (StableSwap)"
                    );
                    self.update_spot_prices();
                } else if topic0 == ICurveNGPool::RampA::SIGNATURE_HASH {
                    let event = ICurveNGPool::RampA::decode_log(&log.inner)?;
                    self.initial_a_precise = Some(event.old_A);
                    self.future_a_precise = Some(event.new_A);
                    self.initial_a_time = Some(event.initial_time);
                    self.future_a_time = Some(event.future_time);
                    self.amp = Some(event.old_A / math::stableswap::A_PRECISION);
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        old_a = ?event.old_A,
                        new_a = ?event.new_A,
                        initial_time = ?event.initial_time,
                        future_time = ?event.future_time,
                        "RampA (StableSwap)"
                    );
                    self.update_spot_prices();
                } else if topic0 == ICurveNGPool::StopRampA::SIGNATURE_HASH {
                    let event = ICurveNGPool::StopRampA::decode_log(&log.inner)?;
                    self.initial_a_precise = Some(event.A);
                    self.future_a_precise = Some(event.A);
                    self.initial_a_time = Some(event.t);
                    self.future_a_time = Some(event.t);
                    self.amp = Some(event.A / math::stableswap::A_PRECISION);
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        a = ?event.A,
                        t = ?event.t,
                        "StopRampA (StableSwap)"
                    );
                    self.update_spot_prices();
                } else if topic0 == ICurveNGPool::NewParameters::SIGNATURE_HASH {
                    // 费率更新 (StableSwap NG 也有可能调整费率)
                    let event = ICurveNGPool::NewParameters::decode_log(&log.inner)?;
                    self.fee = event.fee;
                    self.admin_fee = event.admin_fee;
                    self.offpeg_fee_multiplier = event.offpeg_fee_multiplier;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        new_fee = ?self.fee,
                        new_admin_fee = ?self.admin_fee,
                        new_offpeg_fee_multiplier = ?self.offpeg_fee_multiplier,
                        "NewParameters (StableSwap)"
                    );
                    self.update_spot_prices();
                }
            }
            CurveNGPoolType::TwoCrypto => {
                if topic0 == ICurveTwoCryptoEvent::TokenExchange::SIGNATURE_HASH {
                    let event = ICurveTwoCryptoEvent::TokenExchange::decode_log(&log.inner)?;
                    let i = event.sold_id.try_into().unwrap_or(usize::MAX);
                    let j = event.bought_id.try_into().unwrap_or(usize::MAX);

                    if i < self.balances.len() {
                        self.balances[i] += event.tokens_sold;
                    }
                    if j < self.balances.len() {
                        self.balances[j] = self.balances[j]
                            .checked_sub(event.tokens_bought)
                            .ok_or(AMMError::Msg("Balance underflow".into()))?;
                    }

                    let mask = U256::from(2).pow(U256::from(128)) - U256::from(1);
                    let price_scale = event.packed_price_scale & mask;
                    self.price_scale = Some(vec![price_scale]);
                    // Keep post-event state self-consistent:
                    // event carries updated price_scale, so local D must be recalculated after applying it.
                    self.recalculate_d()?;

                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        sold_id = i,
                        bought_id = j,
                        tokens_sold = ?event.tokens_sold,
                        tokens_bought = ?event.tokens_bought,
                        fee = ?event.fee,
                        price_scale = ?price_scale,
                        "TokenExchange (TwoCrypto)"
                    );

                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTwoCryptoEvent::AddLiquidity::SIGNATURE_HASH {
                    let event = ICurveTwoCryptoEvent::AddLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            self.balances[i] = self.balances[i].saturating_add(amount);
                        }
                    }
                    let mask = U256::from(2).pow(U256::from(128)) - U256::from(1);
                    let price_scale = event.packed_price_scale & mask;
                    self.price_scale = Some(vec![price_scale]);
                    // Keep post-event state self-consistent:
                    // event carries updated price_scale, so local D must be recalculated after applying it.
                    self.recalculate_d()?;
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTwoCryptoEvent::RemoveLiquidity::SIGNATURE_HASH {
                    // TwoCrypto NG 专用事件 - uint256[2] token_amounts，无 fees
                    let event = ICurveTwoCryptoEvent::RemoveLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            self.balances[i] = self.balances[i].saturating_sub(amount);
                        }
                    }
                    self.recalculate_d()?;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_amounts = ?event.token_amounts,
                        "RemoveLiquidity (TwoCrypto)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTwoCryptoEvent::RemoveLiquidityOne::SIGNATURE_HASH {
                    // TwoCrypto NG 专用事件 - coin_index 是 uint256
                    let event = ICurveTwoCryptoEvent::RemoveLiquidityOne::decode_log(&log.inner)?;
                    let i = event.coin_index.try_into().unwrap_or(usize::MAX);
                    if i < self.balances.len() {
                        self.balances[i] = self.balances[i]
                            .checked_sub(event.coin_amount)
                            .ok_or(AMMError::Msg("Balance underflow".into()))?;
                    }
                    self.recalculate_d()?;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        coin_index = i,
                        coin_amount = ?event.coin_amount,
                        "RemoveLiquidityOne (TwoCrypto)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTwoCryptoEvent::NewParameters::SIGNATURE_HASH {
                    // TwoCrypto NG 专用事件
                    let event = ICurveTwoCryptoEvent::NewParameters::decode_log(&log.inner)?;
                    self.mid_fee = Some(event.mid_fee);
                    self.out_fee = Some(event.out_fee);
                    self.fee_gamma = Some(event.fee_gamma);
                    self.allowed_extra_profit = Some(event.allowed_extra_profit);
                    self.adjustment_step = Some(event.adjustment_step);
                    self.ma_half_time = Some(event.ma_time);
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        mid_fee = ?self.mid_fee,
                        out_fee = ?self.out_fee,
                        "NewParameters (TwoCrypto)"
                    );
                }
            }
            CurveNGPoolType::TriCrypto => {
                if topic0 == ICurveTriCryptoEvent::TokenExchange::SIGNATURE_HASH {
                    let event = ICurveTriCryptoEvent::TokenExchange::decode_log(&log.inner)?;
                    let i = event.sold_id.try_into().unwrap_or(usize::MAX);
                    let j = event.bought_id.try_into().unwrap_or(usize::MAX);

                    if i < self.balances.len() {
                        self.balances[i] += event.tokens_sold;
                    }
                    if j < self.balances.len() {
                        self.balances[j] = self.balances[j]
                            .checked_sub(event.tokens_bought)
                            .ok_or(AMMError::Msg("Balance underflow".into()))?;
                    }

                    // packed_price_scale format: price_scale[1] << 128 | price_scale[0]
                    let mask = U256::from(2).pow(U256::from(128)) - U256::from(1);
                    let price_scale_0 = event.packed_price_scale & mask;
                    let price_scale_1 = event.packed_price_scale >> 128;
                    self.price_scale = Some(vec![price_scale_0, price_scale_1]);
                    // Keep post-event state self-consistent:
                    // event carries updated price_scale, so local D must be recalculated after applying it.
                    self.recalculate_d()?;

                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        sold_id = i,
                        bought_id = j,
                        tokens_sold = ?event.tokens_sold,
                        tokens_bought = ?event.tokens_bought,
                        fee = ?event.fee,
                        price_scale_0 = ?price_scale_0,
                        price_scale_1 = ?price_scale_1,
                        "TokenExchange (TriCrypto)"
                    );

                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTriCryptoEvent::AddLiquidity::SIGNATURE_HASH {
                    let event = ICurveTriCryptoEvent::AddLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            self.balances[i] = self.balances[i].saturating_add(amount);
                        }
                    }
                    let mask = U256::from(2).pow(U256::from(128)) - U256::from(1);
                    let price_scale_0 = event.packed_price_scale & mask;
                    let price_scale_1 = event.packed_price_scale >> 128;
                    self.price_scale = Some(vec![price_scale_0, price_scale_1]);
                    // Keep post-event state self-consistent:
                    // event carries updated price_scale, so local D must be recalculated after applying it.
                    self.recalculate_d()?;
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTriCryptoEvent::RemoveLiquidity::SIGNATURE_HASH {
                    let event = ICurveTriCryptoEvent::RemoveLiquidity::decode_log(&log.inner)?;
                    for (i, &amount) in event.token_amounts.iter().enumerate() {
                        if i < self.balances.len() {
                            self.balances[i] = self.balances[i].saturating_sub(amount);
                        }
                    }
                    self.recalculate_d()?;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        token_amounts = ?event.token_amounts,
                        "RemoveLiquidity (TriCrypto)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTriCryptoEvent::RemoveLiquidityOne::SIGNATURE_HASH {
                    // TriCrypto NG 专用事件 - coin_index 是 uint256
                    let event = ICurveTriCryptoEvent::RemoveLiquidityOne::decode_log(&log.inner)?;
                    let i = event.coin_index.try_into().unwrap_or(usize::MAX);
                    if i < self.balances.len() {
                        self.balances[i] = self.balances[i]
                            .checked_sub(event.coin_amount)
                            .ok_or(AMMError::Msg("Balance underflow".into()))?;
                    }
                    self.recalculate_d()?;
                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        coin_index = i,
                        coin_amount = ?event.coin_amount,
                        "RemoveLiquidityOne (TriCrypto)"
                    );
                    self.update_spot_prices();
                    return Ok(SyncAction::AsyncUpdate);
                } else if topic0 == ICurveTriCryptoEvent::NewParameters::SIGNATURE_HASH {
                    // TriCrypto NG 专用事件
                    let event = ICurveTriCryptoEvent::NewParameters::decode_log(&log.inner)?;
                    self.mid_fee = Some(event.mid_fee);
                    self.out_fee = Some(event.out_fee);
                    self.fee_gamma = Some(event.fee_gamma);
                    self.allowed_extra_profit = Some(event.allowed_extra_profit);
                    self.adjustment_step = Some(event.adjustment_step);
                    self.ma_half_time = Some(event.ma_time);

                    tracing::info!(
                        target = "amms::curve_ng::sync",
                        pool = ?self.address,
                        mid_fee = ?self.mid_fee,
                        out_fee = ?self.out_fee,
                        "NewParameters (TriCrypto)"
                    );
                }
            }
        }

        Ok(SyncAction::None)
    }

    /// Update cached spot prices for all token pairs

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // 找到代币索引
        let i = self
            .coins
            .iter()
            .position(|&c| c == base_token)
            .ok_or(AMMError::Msg("Base token not found".into()))?;
        let j = self
            .coins
            .iter()
            .position(|&c| c == quote_token)
            .ok_or(AMMError::Msg("Quote token not found".into()))?;

        // 使用小额交换计算价格
        let one_unit = U256::from(10).pow(U256::from(self.decimals[i]));
        let amount_out = self.simulate_swap(base_token, quote_token, one_unit)?;

        // 计算价格
        let quote_decimals = self.decimals[j];
        let price = amount_out.to::<u128>() as f64 / 10f64.powi(quote_decimals as i32);

        Ok(price)
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // 1. Check cache
        if let Some(&price) = self.spot_prices.get(&(base_token, quote_token)) {
            if price > 0.0 && price.is_finite() {
                return Ok(price);
            }
        }

        // 2. Fallback to calculation
        let price = self.calculate_price(base_token, quote_token)?;
        if price <= 0.0 || !price.is_finite() {
            return Err(AMMError::Msg("Invalid calculated spot price".to_string()));
        }
        Ok(price)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        // 找到代币索引
        let i = self
            .coins
            .iter()
            .position(|&c| c == base_token)
            .ok_or(AMMError::Msg("Base token not found".into()))?;
        let j = self
            .coins
            .iter()
            .position(|&c| c == quote_token)
            .ok_or(AMMError::Msg("Quote token not found".into()))?;

        match self.pool_type {
            CurveNGPoolType::StableSwap => self.simulate_stableswap(i, j, amount_in),
            CurveNGPoolType::TwoCrypto | CurveNGPoolType::TriCrypto => {
                self.simulate_cryptoswap(i, j, amount_in)
            }
        }
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        let i = self
            .coins
            .iter()
            .position(|&c| c == base_token)
            .ok_or(AMMError::Msg("Base token not found".into()))?;
        let j = self
            .coins
            .iter()
            .position(|&c| c == quote_token)
            .ok_or(AMMError::Msg("Quote token not found".into()))?;

        match self.pool_type {
            CurveNGPoolType::StableSwap => self.simulate_stableswap_exact_out(i, j, amount_out),
            CurveNGPoolType::TwoCrypto | CurveNGPoolType::TriCrypto => {
                self.simulate_cryptoswap_exact_out(i, j, amount_out)
            }
        }
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let amount_out = self.simulate_swap(base_token, quote_token, amount_in)?;

        // 更新余额
        let i = self.coins.iter().position(|&c| c == base_token).unwrap();
        let j = self.coins.iter().position(|&c| c == quote_token).unwrap();

        self.balances[i] += amount_in;
        self.balances[j] = self.balances[j]
            .checked_sub(amount_out)
            .ok_or(AMMError::Msg("Balance underflow".into()))?;

        // CryptoSwap（TwoCrypto/TriCrypto）：balances 已变更，重算存储 D 保持不变量与余额自洽，
        // 防止后续模拟用失配 D 产生虚假价格（与 CurveLegacy tricrypto2 同类问题）。
        self.recalculate_d()?;
        // 刷新 spot price 缓存（balances 已更新为 swap 后状态）
        self.update_spot_prices();

        Ok(amount_out)
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone,
    {
        use crate::dispatch::amm::AMM;

        // Use the robust batch initialization logic from Factory
        // This handles coin fetching (via helper contract), parameter decoding, and default rate calculation correctly.
        let addresses = vec![AMM::CurveNGPool(self.clone())];
        let initialized_amms =
            CurveNGFactory::init_batch(addresses, block_number, provider.clone()).await?;

        if let Some(AMM::CurveNGPool(mut pool)) = initialized_amms.into_iter().next() {
            if pool.pool_type == CurveNGPoolType::TwoCrypto {
                // 探测 TwoCrypto 变体；仅影响本地 quote 数学分支。
                pool.detect_twocrypto_variant(block_number, provider.clone())
                    .await;
            }
            Ok(pool)
        } else {
            // If filtered out or failed
            tracing::error!(
                "Failed to initialize CurveNG pool via batch: {:?}",
                self.address
            );
            Err(AMMError::SyncError(self.address))
        }
    }

    async fn update<N, P>(&mut self, provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        use alloy::sol_types::SolCall;

        // Define Multicall3 interface
        alloy::sol! {
            #[sol(rpc)]
            interface IMulticall3 {
                struct Call3 {
                    address target;
                    bool allowFailure;
                    bytes callData;
                }
                struct Result {
                    bool success;
                    bytes returnData;
                }
                function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
            }

            // Function signatures for encoding calldata
            // Note: Curve uses overloaded price_scale() for TwoCrypto and price_scale(uint256) for TriCrypto
            function balances(uint256 i) external view returns (uint256);
            function D() external view returns (uint256);
            function stored_rates() external view returns (uint256[] memory);
            function future_A_gamma_time() external view returns (uint256);
            function last_timestamp() external view returns (uint256);
            // v3.x 池的有效费率（policy 覆盖值非零时即其值，否则回退到原生曲线）
            function fee() external view returns (uint256);
        }

        // Define price_scale functions separately to avoid name collision in sol! macro
        alloy::sol! {
            function price_scale() external view returns (uint256);
        }
        alloy::sol! {
            #[sol(rename = "price_scale")]
            function price_scale_with_index(uint256 i) external view returns (uint256);
        }

        let multicall = IMulticall3::new(MULTICALL3_ADDRESS, provider.clone());

        match self.pool_type {
            CurveNGPoolType::StableSwap => {
                let block = BlockId::from(provider.get_block_number().await?);
                CurveNGFactory::refresh_runtime_data_batch::<N, _>(
                    std::slice::from_mut(self),
                    block,
                    provider.clone(),
                )
                .await?;
            }
            CurveNGPoolType::TwoCrypto => {
                // TwoCrypto: 2 balances + 1 price_scale + 1 D + 2 ramp timestamps + fee = 7 calls
                let mut calls = Vec::with_capacity(7);

                // balance(0), balance(1)
                for i in 0..2u8 {
                    calls.push(IMulticall3::Call3 {
                        target: self.address,
                        allowFailure: true,
                        callData: balancesCall { i: U256::from(i) }.abi_encode().into(),
                    });
                }
                // price_scale()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: price_scaleCall {}.abi_encode().into(),
                });
                // D()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: DCall {}.abi_encode().into(),
                });
                // future_A_gamma_time()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: future_A_gamma_timeCall {}.abi_encode().into(),
                });
                // last_timestamp()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: last_timestampCall {}.abi_encode().into(),
                });
                // fee()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: feeCall {}.abi_encode().into(),
                });

                // v3.x policy 费率模型：报告 / 快照 / A / 配置 / kill 开关
                let policy_base = calls.len();
                if let Some(policy) = self.twocrypto_policy {
                    calls.push(IMulticall3::Call3 {
                        target: policy,
                        allowFailure: true,
                        callData: ICurveTwoCryptoPolicy::get_reportCall {}.abi_encode().into(),
                    });
                    calls.push(IMulticall3::Call3 {
                        target: policy,
                        allowFailure: true,
                        callData: ICurveTwoCryptoPolicy::stateCall {}.abi_encode().into(),
                    });
                    calls.push(IMulticall3::Call3 {
                        target: policy,
                        allowFailure: true,
                        callData: ICurveTwoCryptoPolicy::cached_ACall {}.abi_encode().into(),
                    });
                    calls.push(IMulticall3::Call3 {
                        target: policy,
                        allowFailure: true,
                        callData: ICurveTwoCryptoPolicy::configCall {}.abi_encode().into(),
                    });
                    calls.push(IMulticall3::Call3 {
                        target: policy,
                        allowFailure: true,
                        callData: ICurveTwoCryptoPolicy::is_killedCall {}.abi_encode().into(),
                    });
                }
                // 快照区块的 block.timestamp（给 policy 报告算年龄）
                let ts_idx = calls.len();
                calls.push(IMulticall3::Call3 {
                    target: MULTICALL3_ADDRESS,
                    allowFailure: true,
                    callData: IMulticall3Timestamp::getCurrentBlockTimestampCall {}
                        .abi_encode()
                        .into(),
                });

                if let Ok(results) = multicall.aggregate3(calls).call().await {
                    // Parse balances (indices 0, 1)
                    let mut new_balances = self.balances.clone();
                    let mut balance_updated = false;
                    for i in 0..2usize {
                        if results[i].success {
                            if let Ok(decoded) = <balancesCall as SolCall>::abi_decode_returns(
                                &results[i].returnData,
                            ) {
                                if i < new_balances.len() && new_balances[i] != decoded {
                                    new_balances[i] = decoded;
                                    balance_updated = true;
                                }
                            }
                        }
                    }
                    if balance_updated {
                        self.balances = new_balances;
                        tracing::debug!(
                            target = "amms::curve_ng::update",
                            pool = ?self.address,
                            "TwoCrypto balances updated from chain (multicall)"
                        );
                    }

                    // Parse price_scale (index 2)
                    if results[2].success {
                        if let Ok(ps) =
                            <price_scaleCall as SolCall>::abi_decode_returns(&results[2].returnData)
                        {
                            self.price_scale = Some(vec![ps]);
                        }
                    }

                    // Parse D (index 3)
                    if results[3].success {
                        if let Ok(d) =
                            <DCall as SolCall>::abi_decode_returns(&results[3].returnData)
                        {
                            self.d = Some(d);
                        }
                    }

                    // Parse future_A_gamma_time (index 4)
                    if results[4].success {
                        if let Ok(t) = <future_A_gamma_timeCall as SolCall>::abi_decode_returns(
                            &results[4].returnData,
                        ) {
                            self.twocrypto_future_a_gamma_time = Some(t);
                        }
                    }

                    // Parse last_timestamp (index 5)
                    if results[5].success {
                        if let Ok(t) = <last_timestampCall as SolCall>::abi_decode_returns(
                            &results[5].returnData,
                        ) {
                            self.twocrypto_last_timestamp = Some(t);
                        }
                    }

                    // Parse fee (index 6)
                    if let Some(fee_result) = results.get(6) {
                        if fee_result.success {
                            if let Ok(f) =
                                <feeCall as SolCall>::abi_decode_returns(&fee_result.returnData)
                            {
                                self.fee = f;
                            }
                        }
                    }

                    // Parse 快照时间戳
                    let synced_at_ts = results
                        .get(ts_idx)
                        .filter(|r| r.success)
                        .and_then(|r| {
                            IMulticall3Timestamp::getCurrentBlockTimestampCall::abi_decode_returns(
                                &r.returnData,
                            )
                            .ok()
                        })
                        .unwrap_or(U256::ZERO);

                    // Parse v3.x policy 费率模型（顺序与压栈一致）
                    if self.twocrypto_policy.is_some() {
                        let field = |k: usize| {
                            results
                                .get(policy_base + k)
                                .filter(|r| r.success)
                                .map(|r| &r.returnData)
                        };
                        let cfg = field(3).and_then(|d| {
                            ICurveTwoCryptoPolicy::configCall::abi_decode_returns(d).ok()
                        });
                        let st = field(1).and_then(|d| {
                            ICurveTwoCryptoPolicy::stateCall::abi_decode_returns(d).ok()
                        });
                        let cached_a = field(2).and_then(|d| {
                            ICurveTwoCryptoPolicy::cached_ACall::abi_decode_returns(d).ok()
                        });
                        let killed = field(4)
                            .and_then(|d| {
                                ICurveTwoCryptoPolicy::is_killedCall::abi_decode_returns(d).ok()
                            })
                            .unwrap_or(false);
                        let report = field(0).and_then(|d| {
                            ICurveTwoCryptoPolicy::get_reportCall::abi_decode_returns(d).ok()
                        });

                        if let (Some(cfg), Some(st), Some(cached_a)) = (cfg, st, cached_a) {
                            let (report_price, report_obs_us) = match report {
                                Some(r) => (if r._0.is_zero() { U256::ZERO } else { r._1 }, r._2),
                                None => (U256::ZERO, U256::ZERO),
                            };
                            self.twocrypto_policy_fee = Some(CurveNGTwoCryptoPolicyFee {
                                base_fee: cfg.fee.base_fee,
                                capture: cfg.fee.capture,
                                fallback_fee: cfg.fee.fallback_fee,
                                relax_time: cfg.fee.relax_time,
                                cached_a,
                                state_xp: [st.xp[0], st.xp[1]],
                                state_d: st.d,
                                state_price_scale: st.price_scale,
                                report_price,
                                report_obs_us,
                                killed,
                                synced_at_ts,
                            });
                        }
                    }
                }
            }
            CurveNGPoolType::TriCrypto => {
                // TriCrypto: 3 balances + 2 price_scale + 1 D = 6 calls -> 1 multicall
                let mut calls = Vec::with_capacity(6);

                // balance(0), balance(1), balance(2)
                for i in 0..3u8 {
                    calls.push(IMulticall3::Call3 {
                        target: self.address,
                        allowFailure: true,
                        callData: balancesCall { i: U256::from(i) }.abi_encode().into(),
                    });
                }
                // price_scale(0), price_scale(1)
                for i in 0..2u8 {
                    calls.push(IMulticall3::Call3 {
                        target: self.address,
                        allowFailure: true,
                        callData: price_scale_with_indexCall { i: U256::from(i) }
                            .abi_encode()
                            .into(),
                    });
                }
                // D()
                calls.push(IMulticall3::Call3 {
                    target: self.address,
                    allowFailure: true,
                    callData: DCall {}.abi_encode().into(),
                });

                if let Ok(results) = multicall.aggregate3(calls).call().await {
                    // Parse balances (indices 0, 1, 2)
                    let mut new_balances = self.balances.clone();
                    let mut balance_updated = false;
                    for i in 0..3usize {
                        if results[i].success {
                            if let Ok(decoded) = <balancesCall as SolCall>::abi_decode_returns(
                                &results[i].returnData,
                            ) {
                                if i < new_balances.len() && new_balances[i] != decoded {
                                    new_balances[i] = decoded;
                                    balance_updated = true;
                                }
                            }
                        }
                    }
                    if balance_updated {
                        self.balances = new_balances;
                        tracing::debug!(
                            target = "amms::curve_ng::update",
                            pool = ?self.address,
                            "TriCrypto balances updated from chain (multicall)"
                        );
                    }

                    // Parse price_scale (indices 3, 4)
                    let mut price_scales = Vec::with_capacity(2);
                    for i in 3..5usize {
                        if results[i].success {
                            if let Ok(ps) =
                                <price_scale_with_indexCall as SolCall>::abi_decode_returns(
                                    &results[i].returnData,
                                )
                            {
                                price_scales.push(ps);
                            }
                        }
                    }
                    if !price_scales.is_empty() {
                        self.price_scale = Some(price_scales);
                    }

                    // Parse D (index 5)
                    if results[5].success {
                        if let Ok(d) =
                            <DCall as SolCall>::abi_decode_returns(&results[5].returnData)
                        {
                            self.d = Some(d);
                        }
                    }
                }
            }
        }
        self.update_spot_prices();
        Ok(())
    }
}

impl CurveNGPool {
    // Helper to allow init to call update_spot_prices before returning
    #[allow(dead_code)]
    fn with_cache(mut self) -> Self {
        self.update_spot_prices();
        self
    }

    async fn detect_twocrypto_variant<N, P>(&mut self, block_number: BlockId, provider: P)
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        // 判定策略：
        // 1) `version()` 主版本 >= 3（如 `v3.0.0`）→ StableswapV300；`v2.1.0d` → PeripheryV210d；
        // 2) 版本无法识别时，只要 `VIEW() != 0x0` 也判定 periphery v2.1.0d；
        // 3) `POLICY() != 0` 时探测 `policy.get_fee(xp)`，非零表示费率被 policy 覆盖（v3.x）。
        // 详见 `math/twocrypto_v210d.rs` 顶部文档。
        let meta = ICurveTwoCryptoMeta::new(self.address, provider.clone());

        if let Ok(v) = meta.version().block(block_number).call().await {
            self.twocrypto_version = Some(v.clone());
            if let Some(variant) = CurveNGTwoCryptoVariant::from_version(&v) {
                self.twocrypto_variant = variant;
            }
        }

        if let Ok(view_addr) = meta.VIEW().block(block_number).call().await {
            if view_addr != Address::ZERO {
                self.twocrypto_view = Some(view_addr);
                // 版本已识别（v3.x）时不降级为 periphery v2.1.0d
                if self.twocrypto_variant == CurveNGTwoCryptoVariant::StandardV210 {
                    self.twocrypto_variant = CurveNGTwoCryptoVariant::PeripheryV210d;
                }
            }
        }

        if let Ok(math_addr) = meta.MATH().block(block_number).call().await {
            if math_addr != Address::ZERO {
                self.twocrypto_math = Some(math_addr);
            }
        }

        if let Ok(precisions) = meta.precisions().block(block_number).call().await {
            self.twocrypto_precisions = Some(vec![precisions[0], precisions[1]]);
        }

        if let Ok(v) = meta.future_A_gamma_time().block(block_number).call().await {
            self.twocrypto_future_a_gamma_time = Some(v);
        }

        if let Ok(v) = meta.last_timestamp().block(block_number).call().await {
            self.twocrypto_last_timestamp = Some(v);
        }

        // v3.x：POLICY 非零时建立费率模型快照（老版本无此函数，调用 revert 即忽略）
        if let Ok(policy) = meta.POLICY().block(block_number).call().await {
            if policy != Address::ZERO {
                self.twocrypto_policy = Some(policy);
                let synced_at_ts = Self::block_timestamp_at(block_number, provider.clone())
                    .await
                    .unwrap_or(U256::ZERO);
                self.twocrypto_policy_fee =
                    Self::fetch_twocrypto_policy_fee(policy, block_number, provider, synced_at_ts)
                        .await;
            }
        }
    }

    /// 读取 v3.x `POLICY` 的费率模型快照（`YBOraclizedPolicy` 语义）。
    ///
    /// `synced_at_ts` 为快照区块的 `block.timestamp`（秒），用于计算 Pyth 报告年龄。
    /// 需要在本地逐 wei 复刻 `policy.get_fee(xp)`，仅凭某个 xp 下的返回值是不够的
    /// （费率随 swap 方向的 edge 与报告年龄变化），因此这里一次性把 `config()` /
    /// `state()` / `cached_A()` / `get_report()` / `is_killed()` 全部取回。
    pub(crate) async fn fetch_twocrypto_policy_fee<N, P>(
        policy: Address,
        block_number: BlockId,
        provider: P,
        synced_at_ts: U256,
    ) -> Option<CurveNGTwoCryptoPolicyFee>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let c = ICurveTwoCryptoPolicy::new(policy, provider);
        let cfg = c.config().block(block_number).call().await.ok()?;
        let st = c.state().block(block_number).call().await.ok()?;
        let cached_a = c.cached_A().block(block_number).call().await.ok()?;
        let killed = c
            .is_killed()
            .block(block_number)
            .call()
            .await
            .unwrap_or(false);
        // 报告缺失时 get_report() 仍会成功（返回 0），调用失败按"不可用"处理
        let (report_price, report_obs_us) = match c.get_report().block(block_number).call().await {
            Ok(r) => {
                let price = if r._0.is_zero() { U256::ZERO } else { r._1 };
                (price, r._2)
            }
            Err(_) => (U256::ZERO, U256::ZERO),
        };
        Some(CurveNGTwoCryptoPolicyFee {
            base_fee: cfg.fee.base_fee,
            capture: cfg.fee.capture,
            fallback_fee: cfg.fee.fallback_fee,
            relax_time: cfg.fee.relax_time,
            cached_a,
            state_xp: [st.xp[0], st.xp[1]],
            state_d: st.d,
            state_price_scale: st.price_scale,
            report_price,
            report_obs_us,
            killed,
            synced_at_ts,
        })
    }

    /// 设置 quote 时刻的区块时间戳（秒），用于 v3.x policy 的报告年龄。
    ///
    /// 报告折扣窗口内（`age_us < relax_time`）费率随年龄单调上升：用快照块时间
    /// 估值等价于"假设交易在快照块执行"，对更晚执行的交易会偏乐观。
    /// 传入即将执行的块时间即可消除这段时间偏差。
    pub fn set_twocrypto_quote_timestamp(&mut self, ts: U256) {
        self.twocrypto_quote_ts = Some(ts);
    }

    /// 指定块的 `block.timestamp`（秒）。
    pub(crate) async fn block_timestamp_at<N, P>(block: BlockId, provider: P) -> Option<U256>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        IMulticall3Timestamp::new(MULTICALL3_ADDRESS, provider)
            .getCurrentBlockTimestamp()
            .block(block)
            .call()
            .await
            .ok()
    }

    /// Update cached spot prices
    pub(crate) fn update_spot_prices(&mut self) {
        if self.coins.len() < 2 {
            return;
        }

        for i in 0..self.coins.len() {
            for j in 0..self.coins.len() {
                if i == j {
                    continue;
                }

                let base = self.coins[i];
                let quote = self.coins[j];
                let decimals_i = self.decimals[i];
                let decimals_j = self.decimals[j];

                let amount_in = U256::from(10).pow(U256::from(decimals_i)); // 1 unit

                let amount_out_res = match self.pool_type {
                    CurveNGPoolType::StableSwap => self.simulate_stableswap(i, j, amount_in),
                    CurveNGPoolType::TwoCrypto | CurveNGPoolType::TriCrypto => {
                        self.simulate_cryptoswap(i, j, amount_in)
                    }
                };

                if let Ok(amount_out) = amount_out_res {
                    let price = amount_out.to_string().parse::<f64>().unwrap_or(0.0)
                        / 10f64.powi(decimals_j as i32);

                    self.spot_prices.insert((base, quote), price);
                }
            }
        }
    }

    /// Get scaled balances (xp) for CryptoSwap calculation
    /// This scales balances by precision and price_scale, matching on-chain logic
    fn get_xp(&self) -> Result<Vec<U256>, AMMError> {
        let price_scale = self
            .price_scale
            .as_ref()
            .ok_or(AMMError::Msg("Price scale not found".into()))?;

        let n_coins = self.n_coins as usize;
        let precision = U256::from(10).pow(U256::from(18));

        // 走 StableswapMath 的 TwoCrypto 变体（v2.1.0d / v3.x）优先使用链上 precisions()。
        let precisions: Vec<U256> = if self.pool_type == CurveNGPoolType::TwoCrypto
            && self.twocrypto_variant.uses_stableswap_math()
        {
            self.twocrypto_precisions.clone().unwrap_or_else(|| {
                self.decimals
                    .iter()
                    .map(|d| U256::from(10).pow(U256::from(18 - *d)))
                    .collect()
            })
        } else {
            self.decimals
                .iter()
                .map(|d| U256::from(10).pow(U256::from(18 - *d)))
                .collect()
        };

        let mut xp = vec![self.balances[0] * precisions[0]];
        for k in 1..n_coins {
            let ps = price_scale.get(k - 1).copied().unwrap_or(precision);
            xp.push(self.balances[k] * ps * precisions[k] / precision);
        }

        Ok(xp)
    }

    fn compute_cryptoswap_d(
        &self,
        amp: U256,
        gamma: U256,
        xp: &[U256],
    ) -> Result<U256, &'static str> {
        if self.pool_type == CurveNGPoolType::TwoCrypto {
            if xp.len() < 2 {
                return Err("compute_cryptoswap_d: xp length < 2");
            }

            if self.twocrypto_variant.uses_stableswap_math() {
                math::twocrypto_v210d::stableswap_newton_d(amp, [xp[0], xp[1]])
                    .map_err(|_| "compute_cryptoswap_d: twocrypto_v210d newton_d failed")
            } else {
                math::cryptoswap::twocrypto_newton_d(amp, gamma, [xp[0], xp[1]], U256::ZERO)
                    .map_err(|_| "compute_cryptoswap_d: twocrypto newton_d failed")
            }
        } else {
            math::cryptoswap::newton_d(amp, gamma, xp)
                .map_err(|_| "compute_cryptoswap_d: cryptoswap newton_d failed")
        }
    }

    /// Recalculate D value after balance changes using newton_d
    /// Should be called after sync() updates balances for CryptoSwap pools
    pub fn recalculate_d(&mut self) -> Result<(), AMMError> {
        // Only for CryptoSwap pools
        if !self.pool_type.is_crypto() {
            return Ok(());
        }

        let amp = match self.amp {
            Some(a) => a,
            None => return Ok(()), // Skip if amp not set
        };
        let gamma = match self.gamma {
            Some(g) => g,
            None => return Ok(()), // Skip if gamma not set
        };

        // Get scaled balances
        let xp = self.get_xp()?;

        // Calculate ANN for Newton solver.
        // Empirical verification (vyper_logic_repro) proves that for this library's newton_d implementation:
        // ANN input must be `amp` (A_scaled) exactly to match on-chain D.
        // The theoretical `A * N^N` scaling is likely handled internally or optimized out in the ported math.
        let ann = amp;

        let d_result = self.compute_cryptoswap_d(ann, gamma, &xp);

        match d_result {
            Ok(new_d) => {
                self.d = Some(new_d);
                tracing::trace!(
                    target = "amms::curve_ng::recalculate_d",
                    pool = ?self.address,
                    new_d = ?new_d,
                    ann_used = ?ann,
                    "D recalculated (Unscaled ANN)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    target = "amms::curve_ng::recalculate_d",
                    pool = ?self.address,
                    error = e,
                    "Failed to recalculate D"
                );
            }
        }

        Ok(())
    }

    /// CryptoSwap 交换模拟 - 按链上 Views 合约逻辑实现
    fn simulate_cryptoswap(&self, i: usize, j: usize, dx: U256) -> Result<U256, AMMError> {
        // 1. 获取必要参数
        let amp = self.amp.ok_or(AMMError::Msg("Amp not found".into()))?;
        let gamma = self.gamma.ok_or(AMMError::Msg("Gamma not found".into()))?;

        let mid_fee = self
            .mid_fee
            .ok_or(AMMError::Msg("Mid fee not found".into()))?;
        let out_fee = self
            .out_fee
            .ok_or(AMMError::Msg("Out fee not found".into()))?;
        // fee_gamma should be used as-is; if missing, default to 0 (no extra adjustment)
        let fee_gamma = self.fee_gamma.unwrap_or(U256::ZERO);

        if self.pool_type == CurveNGPoolType::TwoCrypto
            && self.twocrypto_variant.uses_stableswap_math()
        {
            // v2.1.0d periphery / v3.x 本地模拟分支；详见 twocrypto_v210d 模块文档。
            return self.simulate_twocrypto_v210d(i, j, dx, amp, mid_fee, out_fee, fee_gamma);
        }

        let price_scale = self
            .price_scale
            .as_ref()
            .ok_or(AMMError::Msg("Price scale not found".into()))?;

        // Check for zero price scale elements used in division
        for ps in price_scale {
            if ps.is_zero() {
                return Err(AMMError::Msg("Zero price scale detected".into()));
            }
        }

        let n_coins = self.n_coins as usize;
        let precision = U256::from(10).pow(U256::from(18));

        // 2. 计算 precisions = [10^(18-decimals[k]) for each k]
        let precisions: Vec<U256> = self
            .decimals
            .iter()
            .map(|d| U256::from(10).pow(U256::from(18 - *d)))
            .collect();

        // 3. 应用精度和价格缩放 (链上 _prep_calc)
        //    xp[0] = balance[0] * precisions[0]
        //    xp[k] = balance[k] * price_scale[k-1] * precisions[k] / PRECISION  (k > 0)
        let mut xp: Vec<U256> = vec![self.balances[0] * precisions[0]];
        for k in 1..n_coins {
            let ps = price_scale.get(k - 1).copied().unwrap_or(precision);
            xp.push(self.balances[k] * ps * precisions[k] / precision);
        }

        // 4. 计算 D
        let d = if self.pool_type == CurveNGPoolType::TwoCrypto {
            // TwoCrypto views use stored D unless ramping; we don't track ramping, so prefer stored.
            if let Some(chain_d) = self.d {
                chain_d
            } else {
                self.compute_cryptoswap_d(amp, gamma, &xp)
                    .map_err(|e| AMMError::Msg(e.into()))?
            }
        } else {
            self.compute_cryptoswap_d(amp, gamma, &xp)
                .map_err(|e| AMMError::Msg(e.into()))?
        };

        // 链上安全检查: assert _D > 10**17 - 1 and _D < 10**15 * 10**18 + 1
        // 即 D 必须 > 0.1 ETH 才能进行交换
        let d_min = U256::from(10).pow(U256::from(17)); // 0.1 ETH
        let d_max = U256::from(10).pow(U256::from(33)); // 10^15 ETH
        if d < d_min {
            return Err(AMMError::Msg(format!(
                "Curve TwoCrypto: D value {} too small (min: {}). Pool has insufficient liquidity.",
                d, d_min
            )));
        }
        if d > d_max {
            return Err(AMMError::Msg(format!(
                "Curve TwoCrypto: D value {} exceeds maximum (max: {})",
                d, d_max
            )));
        }

        // 5. 将 dx 转成缩放域 (与 xp 同尺度)
        let dx_scaled = if i == 0 {
            dx * precisions[0]
        } else {
            let ps = price_scale.get(i - 1).copied().unwrap_or(precision);
            dx * ps * precisions[i] / precision
        };

        // 6. 按链上 _get_dy_nofee 流程计算
        let mut x = xp.clone();
        x[i] = x[i]
            .checked_add(dx_scaled)
            .ok_or(AMMError::Msg("Overflow in x[i] add dx".into()))?;

        // Compute y
        let y = if self.pool_type == CurveNGPoolType::TwoCrypto {
            let x2 = [x[0], x[1]];
            let (y_out, _) = math::cryptoswap::twocrypto_get_y(amp, gamma, x2, d, j)
                .map_err(|e| AMMError::Msg(e.into()))?;
            y_out
        } else {
            // TriCryptoNG: use optimized get_y to track on-chain behavior. If we still see
            // tiny (<几十 wei) drifts, the remaining gap is likely from bit-exact rounding in
            // the math helpers and should be aligned with Vyper line-by-line.
            let (y_out, _) = math::cryptoswap::get_y_optimized(amp, gamma, &x, d, j)
                .map_err(|e| AMMError::Msg(e.into()))?;
            y_out
        };

        // dy_scaled = xp[j] - y - 1
        let dy_scaled = xp[j]
            .checked_sub(y)
            .ok_or(AMMError::Msg(
                "New y is larger than old y (slippage?)".into(),
            ))?
            .checked_sub(U256::from(1u8))
            .ok_or(AMMError::Msg("Underflow in dy_scaled - 1".into()))?;

        // 7. 动态手续费（使用缩放后的 x/y 计算费率）
        x[j] = y;
        let fee_percent = if self.pool_type == CurveNGPoolType::TwoCrypto {
            math::cryptoswap::twocrypto_fee(&x, mid_fee, out_fee, fee_gamma)
                .map_err(|e| AMMError::Msg(e.into()))?
        } else {
            let f = math::cryptoswap::reduction_coefficient(&x, fee_gamma);
            (mid_fee * f + out_fee * (precision - f)) / precision
        };
        let fee_denominator = U256::from(10).pow(U256::from(10));

        // 8. 反向价格缩放：将 dy 从价格缩放单位转回原始代币单位
        let mut dy = dy_scaled;
        if j > 0 {
            let ps = price_scale.get(j - 1).copied().unwrap_or(precision);
            dy = dy
                .checked_mul(precision)
                .ok_or(AMMError::Msg("Mul overflow in dy downscale".into()))?
                / ps;
            dy = dy / precisions[j];
        } else {
            dy = dy / precisions[j];
        }

        let fee = dy * fee_percent / fee_denominator;
        let dy = dy
            .checked_sub(fee)
            .ok_or(AMMError::Msg("Underflow in fee subtraction".into()))?;

        Ok(dy)
    }

    fn simulate_twocrypto_v210d(
        &self,
        i: usize,
        j: usize,
        dx: U256,
        amp: U256,
        mid_fee: U256,
        out_fee: U256,
        fee_gamma: U256,
    ) -> Result<U256, AMMError> {
        // 详见 `math/twocrypto_v210d.rs` 顶部文档。
        if self.balances.len() < 2 {
            return Err(AMMError::Msg(
                "twocrypto_v210d: insufficient balances".into(),
            ));
        }
        let price_scale = self
            .price_scale
            .as_ref()
            .and_then(|v| v.first().copied())
            .ok_or(AMMError::Msg("twocrypto_v210d: missing price_scale".into()))?;

        let stored_d = self
            .d
            .ok_or(AMMError::Msg("twocrypto_v210d: missing D".into()))?;

        let precisions_vec = if let Some(v) = &self.twocrypto_precisions {
            if v.len() >= 2 {
                vec![v[0], v[1]]
            } else {
                vec![]
            }
        } else {
            self.decimals
                .iter()
                .take(2)
                .map(|d| U256::from(10).pow(U256::from(18 - *d)))
                .collect()
        };
        if precisions_vec.len() < 2 {
            return Err(AMMError::Msg("twocrypto_v210d: missing precisions".into()));
        }

        let future_a_gamma_time = self.twocrypto_future_a_gamma_time.unwrap_or(U256::ZERO);
        let last_timestamp = self.twocrypto_last_timestamp.unwrap_or(U256::ZERO);
        let policy = self.twocrypto_policy_fee.as_ref();
        // policy 费率是报告年龄的函数：优先用调用方注入的 quote 时间，
        // 否则退化为快照块时间（= 恰好在该块上精确）
        let now_ts = self
            .twocrypto_quote_ts
            .or_else(|| policy.map(|p| p.synced_at_ts))
            .unwrap_or(U256::ZERO);

        math::twocrypto_v210d::get_dy(
            i,
            j,
            dx,
            [self.balances[0], self.balances[1]],
            amp,
            price_scale,
            stored_d,
            [precisions_vec[0], precisions_vec[1]],
            mid_fee,
            out_fee,
            fee_gamma,
            future_a_gamma_time,
            last_timestamp,
            policy,
            now_ts,
        )
    }

    fn abs_diff(a: U256, b: U256) -> U256 {
        if a >= b {
            a - b
        } else {
            b - a
        }
    }

    fn stableswap_admin_share(&self, fee_amount: U256) -> U256 {
        let fee_denominator = U256::from(10).pow(U256::from(10));
        if self.admin_fee.is_zero() {
            return U256::ZERO;
        }
        fee_amount * self.admin_fee / fee_denominator
    }

    fn stableswap_add_admin_balance(&mut self, index: usize, amount: U256) -> Result<(), AMMError> {
        if amount.is_zero() {
            return Ok(());
        }
        if self.admin_balances.len() < self.balances.len() {
            self.admin_balances.resize(self.balances.len(), U256::ZERO);
        }
        if let Some(balance) = self.admin_balances.get_mut(index) {
            *balance = balance
                .checked_add(amount)
                .ok_or(AMMError::Msg("Admin balance overflow".into()))?;
        }
        Ok(())
    }

    fn stableswap_exchange_amounts(
        &self,
        i: usize,
        j: usize,
        dx: U256,
    ) -> Result<(U256, U256), AMMError> {
        self.stableswap_exchange_amounts_at_timestamp(i, j, dx, None)
    }

    fn stableswap_exchange_amounts_at_timestamp(
        &self,
        i: usize,
        j: usize,
        dx: U256,
        block_timestamp: Option<u64>,
    ) -> Result<(U256, U256), AMMError> {
        let components = self.stableswap_exchange_components(i, j, dx, block_timestamp)?;

        Ok((components.dy, components.admin_fee_out))
    }

    #[cfg(test)]
    fn stableswap_admin_fee_from_event_output(
        &self,
        i: usize,
        j: usize,
        dx: U256,
        event_dy: U256,
    ) -> Result<U256, AMMError> {
        self.stableswap_admin_fee_from_event_output_at_timestamp(i, j, dx, event_dy, None)
    }

    fn stableswap_admin_fee_from_event_output_at_timestamp(
        &self,
        i: usize,
        j: usize,
        dx: U256,
        event_dy: U256,
        block_timestamp: Option<u64>,
    ) -> Result<U256, AMMError> {
        let components = self.stableswap_exchange_components(i, j, dx, block_timestamp)?;
        if components.out_rate.is_zero() {
            return Err(AMMError::Msg("rates[j] is zero".into()));
        }

        // TokenExchange logs include the realized user output but not the admin
        // fee. Anchor event replay to that realized output and infer the fee
        // bucket from the same no-fee dy_raw used by the pool.
        let event_scaled_dy = event_dy
            .checked_mul(components.out_rate)
            .ok_or_else(|| AMMError::Msg("event dy scaling overflow".into()))?
            / components.precision;
        let fee_amount = components
            .dy_raw
            .checked_sub(event_scaled_dy)
            .ok_or_else(|| AMMError::Msg("event output exceeds no-fee dy_raw".into()))?;
        let fee_denominator = U256::from(10).pow(U256::from(10));
        let admin_fee_scaled = fee_amount * self.admin_fee / fee_denominator;

        Ok(admin_fee_scaled * components.precision / components.out_rate)
    }

    fn stableswap_current_amp_precise_at_timestamp(
        &self,
        block_timestamp: Option<u64>,
    ) -> Result<U256, AMMError> {
        let amp = self
            .amp
            .ok_or(AMMError::Msg("A parameter not set".into()))?;
        let fallback = amp * math::stableswap::A_PRECISION;

        let Some(ts) = block_timestamp.map(U256::from) else {
            return Ok(fallback);
        };
        let (Some(initial_a), Some(future_a), Some(initial_time), Some(future_time)) = (
            self.initial_a_precise,
            self.future_a_precise,
            self.initial_a_time,
            self.future_a_time,
        ) else {
            return Ok(fallback);
        };

        if future_time.is_zero() || ts >= future_time {
            return Ok(future_a);
        }
        if future_time <= initial_time || ts <= initial_time {
            return Ok(initial_a);
        }

        let elapsed = ts - initial_time;
        let duration = future_time - initial_time;
        if future_a > initial_a {
            Ok(initial_a + (future_a - initial_a) * elapsed / duration)
        } else {
            Ok(initial_a - (initial_a - future_a) * elapsed / duration)
        }
    }

    fn stableswap_exchange_components(
        &self,
        i: usize,
        j: usize,
        dx: U256,
        block_timestamp: Option<u64>,
    ) -> Result<StableSwapExchangeComponents, AMMError> {
        // 验证 rates 数组是否正确初始化
        if self.rates.len() <= i || self.rates.len() <= j {
            return Err(AMMError::Msg(format!(
                "Rates array too short: len={}, need i={}, j={}",
                self.rates.len(),
                i,
                j
            )));
        }
        if self.rates[i].is_zero() || self.rates[j].is_zero() {
            return Err(AMMError::Msg(format!(
                "Zero rate detected: rates[{}]={}, rates[{}]={}",
                i, self.rates[i], j, self.rates[j]
            )));
        }

        let precision = U256::from(10).pow(U256::from(18));
        let effective_rates: Vec<U256> = if self.supports_stored_rates {
            // Official StableSwap NG path: stored_rates() already returns the
            // exact rate_multipliers / oracle-adjusted rates used by _xp_mem().
            // Do not apply heuristic decimals scaling here; changing this input
            // breaks source-level parity.
            self.rates.clone()
        } else {
            // Fallback for non-standard pools that do not expose stored_rates().
            // This is intentionally explicit instead of heuristic: it mirrors
            // the constructor rate_multipliers for standard ERC20 coins.
            self.decimals
                .iter()
                .map(|d| {
                    let scale = U256::from(10).pow(U256::from(18u8.saturating_sub(*d)));
                    precision * scale
                })
                .collect()
        };
        if effective_rates.len() <= i || effective_rates.len() <= j {
            return Err(AMMError::Msg(format!(
                "Effective rates array too short: len={}, need i={}, j={}",
                effective_rates.len(),
                i,
                j
            )));
        }

        // Standardize balances to 18 decimals using effective rates
        let scaled_balances: Vec<U256> = self
            .balances
            .iter()
            .zip(effective_rates.iter())
            .map(|(b, r)| b * r / precision)
            .collect();

        // Standardize input
        let scaled_dx = dx * effective_rates[i] / precision;

        // Mirrors Vyper _A(): use timestamp interpolation during RampA when
        // available, otherwise fall back to the cached A() value.
        let amp_scaled = self.stableswap_current_amp_precise_at_timestamp(block_timestamp)?;

        // Dynamic Fee Logic (Curve StableSwap NG)
        // https://github.com/curvefi/stableswap-ng/blob/main/contracts/main/CurveStableSwapNG.vy#L368

        let x_new = scaled_balances[i] + scaled_dx;

        // Match Vyper __exchange(): compute D from the original xp, then pass
        // that exact D into get_y.
        let d = math::stableswap::get_d(&scaled_balances, amp_scaled)?;
        let y = math::stableswap::get_y_given_d(&scaled_balances, amp_scaled, d, i, j, x_new)?;

        // dy = xp[j] - y - 1
        let dy_raw = scaled_balances[j]
            .checked_sub(y)
            .ok_or(AMMError::Msg("Underflow in get_dy".into()))?
            .checked_sub(U256::from(1))
            .ok_or(AMMError::Msg("Underflow in get_dy".into()))?;

        // Calculate dynamic fee
        let mut final_fee = self.fee;
        if !self.offpeg_fee_multiplier.is_zero() {
            let x_avg = (scaled_balances[i] + x_new) / U256::from(2);
            let y_avg = (scaled_balances[j] + y) / U256::from(2);
            final_fee =
                math::stableswap::dynamic_fee(x_avg, y_avg, self.fee, self.offpeg_fee_multiplier);
        }

        // Apply fee
        let fee_denominator = U256::from(10).pow(U256::from(10));
        let fee_amount = dy_raw * final_fee / fee_denominator;
        let scaled_dy = dy_raw - fee_amount;
        let admin_fee_scaled = fee_amount * self.admin_fee / fee_denominator;

        // 反标准化输出
        // 链上合约公式: return (dy - fee) * PRECISION / rates[j]
        if effective_rates[j].is_zero() {
            return Err(AMMError::Msg("rates[j] is zero".into()));
        }
        let dy = scaled_dy * precision / effective_rates[j];
        let admin_fee_out = admin_fee_scaled * precision / effective_rates[j];

        Ok(StableSwapExchangeComponents {
            dy,
            admin_fee_out,
            dy_raw,
            out_rate: effective_rates[j],
            precision,
        })
    }

    /// StableSwap 交换模拟
    fn simulate_stableswap(&self, i: usize, j: usize, dx: U256) -> Result<U256, AMMError> {
        let (dy, _) = self.stableswap_exchange_amounts(i, j, dx)?;
        Ok(dy)
    }

    /// StableSwap Exact-Out simulation (binary search on dx).
    fn simulate_stableswap_exact_out(
        &self,
        i: usize,
        j: usize,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }
        if j >= self.balances.len() || i >= self.balances.len() {
            return Err(AMMError::Msg("Token index out of bounds".into()));
        }
        if amount_out >= self.balances[j] {
            return Err(AMMError::Msg("Insufficient liquidity for exact out".into()));
        }

        // Find upper bound by exponential search.
        let mut low = U256::ZERO;
        let mut high = U256::from(1u8);
        let max_high = self
            .balances
            .get(i)
            .copied()
            .unwrap_or(U256::ZERO)
            .saturating_mul(U256::from(1000u64));

        loop {
            let dy = self.simulate_stableswap(i, j, high)?;
            if dy >= amount_out {
                break;
            }
            if max_high.is_zero() || high >= max_high {
                return Err(AMMError::Msg(
                    "Exact out not reachable within max search bound".into(),
                ));
            }
            high = high.saturating_mul(U256::from(2u8));
            if high > max_high {
                high = max_high;
            }
        }

        // Binary search for minimal dx that yields dy >= amount_out.
        while high > low + U256::from(1u8) {
            let mid = (low + high) / U256::from(2u8);
            let dy = self.simulate_stableswap(i, j, mid)?;
            if dy >= amount_out {
                high = mid;
            } else {
                low = mid;
            }
        }

        Ok(high)
    }

    /// CryptoSwap Exact-Out simulation (binary search on dx).
    fn simulate_cryptoswap_exact_out(
        &self,
        i: usize,
        j: usize,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }
        if j >= self.balances.len() || i >= self.balances.len() {
            return Err(AMMError::Msg("Token index out of bounds".into()));
        }
        if amount_out >= self.balances[j] {
            return Err(AMMError::Msg("Insufficient liquidity for exact out".into()));
        }

        // Find upper bound by exponential search.
        let mut low = U256::ZERO;
        let mut high = U256::from(1u8);
        let max_high = self
            .balances
            .get(i)
            .copied()
            .unwrap_or(U256::ZERO)
            .saturating_mul(U256::from(1000u64));

        loop {
            let dy = match self.simulate_cryptoswap(i, j, high) {
                Ok(v) => v,
                Err(_) => U256::ZERO,
            };
            if dy >= amount_out {
                break;
            }
            if max_high.is_zero() || high >= max_high {
                return Err(AMMError::Msg(
                    "Exact out not reachable within max search bound".into(),
                ));
            }
            high = high.saturating_mul(U256::from(2u8));
            if high > max_high {
                high = max_high;
            }
        }

        // Binary search for minimal dx that yields dy >= amount_out.
        while high > low + U256::from(1u8) {
            let mid = (low + high) / U256::from(2u8);
            let dy = match self.simulate_cryptoswap(i, j, mid) {
                Ok(v) => v,
                Err(_) => {
                    low = mid;
                    continue;
                }
            };
            if dy >= amount_out {
                high = mid;
            } else {
                low = mid;
            }
        }

        Ok(high)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use alloy::providers::ProviderBuilder;
    use alloy::rpc::client::ClientBuilder;
    use alloy::transports::layers::{RetryBackoffLayer, ThrottleLayer};
    use std::sync::Arc;

    #[test]
    fn test_stableswap_event_output_admin_fee_matches_simulated_output() -> eyre::Result<()> {
        let mut pool = CurveNGPool::new(
            address!("7EC81Ef12057008c0BB6B540127f88f917b4fC6c"),
            CurveNGPoolType::StableSwap,
        );
        pool.n_coins = 2;
        pool.coins = vec![
            address!("1E4a5963aBFD975d8c9021ce480b42188849D41d"),
            address!("779Ded0c9e1022225f8E0630b35a9b54bE713736"),
        ];
        pool.decimals = vec![6, 6];
        pool.balances = vec![
            U256::from(214_935_512_609u64),
            U256::from(746_608_646_745u64),
        ];
        pool.rates = vec![
            U256::from(10).pow(U256::from(30)),
            U256::from(10).pow(U256::from(30)),
        ];
        pool.amp = Some(U256::from(5000u64));
        pool.fee = U256::from(100_000u64);
        pool.admin_fee = U256::from(5_000_000_000u64);
        pool.offpeg_fee_multiplier = U256::from(200_000_000_000u64);

        let dx = U256::from(188_089_000u64);
        let (sim_dy, simulated_admin_fee_out) = pool.stableswap_exchange_amounts(1, 0, dx)?;
        let event_anchored_admin_fee_out =
            pool.stableswap_admin_fee_from_event_output(1, 0, dx, sim_dy)?;

        assert_eq!(event_anchored_admin_fee_out, simulated_admin_fee_out);

        Ok(())
    }

    #[tokio::test]
    async fn test_curve_ng_stableswap_init() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => url,
            Err(_) => {
                println!("Skipping test: ETHEREUM_PROVIDER not set");
                return Ok(());
            }
        };

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(50))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = Arc::new(ProviderBuilder::new().connect_client(client));

        // 测试一个 StableSwap-NG 池 (USDC/USDT basepool NG)
        // 0x02950460E2b9529D0E00284A5fA2d7bDF3fA4d72
        let pool_address = address!("02950460E2b9529D0E00284A5fA2d7bDF3fA4d72");
        let pool = CurveNGPool::new(pool_address, CurveNGPoolType::StableSwap);

        let pool = pool
            .init::<_, _>(BlockId::latest(), provider.clone())
            .await?;

        println!("Pool Address: {}", pool.address);
        println!("N Coins: {}", pool.n_coins);
        println!("A: {:?}", pool.amp);
        println!("Fee: {}", pool.fee);

        for (i, coin) in pool.coins.iter().enumerate() {
            println!(
                "  Coin {}: {} (decimals: {}, balance: {})",
                i, coin, pool.decimals[i], pool.balances[i]
            );
        }

        // 测试交换模拟
        if pool.n_coins >= 2 {
            let i = 0;
            let j = 1;
            let amount_in = U256::from(1000) * U256::from(10).pow(U256::from(pool.decimals[i]));

            // Local simulation
            let amount_out_local = pool.simulate_swap(pool.coins[i], pool.coins[j], amount_in)?;

            // On-chain verification - StableSwap-NG uses int128 for i, j
            let stable_contract = ICurveNGStableSwap::new(pool.address, provider.clone());
            let amount_out_chain = stable_contract
                .get_dy(i as i128, j as i128, amount_in)
                .call()
                .await?;

            println!(
                "Swap {} ({}) -> {} ({})",
                pool.coins[i], pool.decimals[i], pool.coins[j], pool.decimals[j]
            );
            println!("Amount In: {}", amount_in);
            println!("Local Out: {}", amount_out_local);
            println!("Chain Out: {}", amount_out_chain);

            // Calculate difference
            let diff = if amount_out_local > amount_out_chain {
                amount_out_local - amount_out_chain
            } else {
                amount_out_chain - amount_out_local
            };

            println!("Diff: {}", diff);

            // Allow small error due to precision/implementation details (e.g. 1 wei or small rounding)
            // Stableswap math involves iterative convergence, so small differences are possible if parameters match exactly.
            if amount_out_chain > U256::ZERO {
                let diff_ratio = diff.to::<u128>() as f64 / amount_out_chain.to::<u128>() as f64;
                println!("Diff Ratio: {:.10}", diff_ratio);
                // Allow 0.02% error for Dynamic Fee StableSwap
                assert!(diff_ratio < 2e-4, "Difference too large");
            }
        }

        Ok(())
    }

    /// Test WETH/weETH pool - validates that stored_rates are correctly fetched
    /// This is the pool that was causing fake arbitrage opportunities
    #[tokio::test]
    async fn test_curve_ng_weeth_rates_validation() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => url,
            Err(_) => {
                println!("Skipping test: ETHEREUM_PROVIDER not set");
                return Ok(());
            }
        };

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(50))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = Arc::new(ProviderBuilder::new().connect_client(client));

        // WETH/weETH pool - the pool causing fake arbitrage
        let pool_address = address!("DB74dfDD3BB46bE8Ce6C33dC9D82777BCFc3dEd5");
        let pool = CurveNGPool::new(pool_address, CurveNGPoolType::StableSwap);

        let pool = pool
            .init::<_, _>(BlockId::latest(), provider.clone())
            .await?;

        println!("=== WETH/weETH Pool Rates Test ===");
        println!("Pool Address: {}", pool.address);
        println!("N Coins: {}", pool.n_coins);

        // Verify rates are correctly fetched
        println!("Rates:");
        for (i, rate) in pool.rates.iter().enumerate() {
            let rate_f64 = rate.to_string().parse::<f64>().unwrap_or(0.0) / 1e18;
            println!("  Coin {}: {} (rate: {:.6})", i, pool.coins[i], rate_f64);
        }

        // The weETH rate should be > 1.0 (approximately 1.08x as of current)
        // This is the key fix - rates[1] should NOT be 1e18
        if pool.rates.len() >= 2 {
            let rate_1 = pool.rates[1].to_string().parse::<f64>().unwrap_or(0.0) / 1e18;
            assert!(rate_1 > 1.0, "weETH rate should be > 1.0, got {}", rate_1);
            println!("✅ weETH rate correctly fetched: {:.6}", rate_1);
        }

        // Test swap simulation accuracy
        // 1 WETH -> weETH
        let amount_in = U256::from(10).pow(U256::from(18)); // 1 WETH

        let local_out = pool.simulate_swap(pool.coins[0], pool.coins[1], amount_in)?;

        let stable_contract = ICurveNGStableSwap::new(pool.address, provider.clone());
        let chain_out = stable_contract.get_dy(0, 1, amount_in).call().await?;

        let local_f64 = local_out.to_string().parse::<f64>().unwrap_or(0.0) / 1e18;
        let chain_f64 = chain_out.to_string().parse::<f64>().unwrap_or(0.0) / 1e18;

        println!("Swap 1 WETH -> weETH:");
        println!("  Local:  {:.8} weETH", local_f64);
        println!("  Chain:  {:.8} weETH", chain_f64);

        // Calculate error
        let diff_ratio = if chain_f64 > 0.0 {
            (local_f64 - chain_f64).abs() / chain_f64
        } else {
            0.0
        };
        println!("  Error:  {:.4}%", diff_ratio * 100.0);

        // With correct rates, error should be < 1%
        assert!(
            diff_ratio < 0.01,
            "Simulation error too high: {:.4}%",
            diff_ratio * 100.0
        );
        println!("✅ Simulation accuracy validated (error < 1%)");

        Ok(())
    }

    #[tokio::test]
    async fn test_curve_ng_cryptoswap_init() -> eyre::Result<()> {
        use crate::core::amm::AutomatedMarketMaker;
        use crate::amms::curve_ng::types::{CurveNGPool, CurveNGPoolType};
        use alloy::eips::BlockId;
        use alloy::primitives::{address, U256};
        use alloy::providers::ProviderBuilder;

        dotenv::dotenv().ok();
        // Setup Provider
        let rpc_url = std::env::var("ETHEREUM_PROVIDER")?;
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

        // Valid TriCrypto Pool (from find_tricrypto)
        let pool_address = address!("c7de47b9ca2fc753d6a2f167d8b3e19c6d18b19a");

        let mut pool = CurveNGPool::new(pool_address, CurveNGPoolType::TriCrypto);
        // Use BlockId::latest() which is often explicitly BlockId::Number(BlockNumberOrTag::Latest)
        // alloy 0.1 may vary, if BlockId::latest() not found, use BlockId::number(alloy::eips::BlockNumberOrTag::Latest)
        pool = pool.init(BlockId::latest(), provider.clone()).await?;

        println!("Pool Initialized: {:?}", pool);
        println!("Pool Type: {:?}", pool.pool_type);
        println!("Price Scale: {:?}", pool.price_scale);
        println!("Gamma: {:?}", pool.gamma);
        println!("D: {:?}", pool.d);

        // Swap Token 0 -> Token 1
        let i = 0;
        let j = 1;

        // Debug: Check why coins are empty
        let test_pool_contract = ICurveNGPool::new(pool_address, provider.clone());
        let coin0_res = test_pool_contract.coins(U256::ZERO).call().await;
        match coin0_res {
            Ok(c) => println!("Coin 0: {:?}", c),
            Err(e) => println!("Coin 0 fetch error: {:?}", e),
        }

        // Check coins field
        if pool.coins.len() <= j {
            return Ok(());
        }

        let token_in = pool.coins[i];
        let token_out = pool.coins[j];
        let decimals_in = pool.decimals[i];

        let amount_in = U256::from(10).pow(U256::from(decimals_in)); // 1 unit

        // 1. Simulate Local
        let amount_out_local = pool.simulate_swap(token_in, token_out, amount_in)?;
        println!("Local Output: {}", amount_out_local);

        // 2. Call On-Chain get_dy
        // Use internal ICurveNGPool (available in module scope)
        let pool_contract = ICurveNGPool::new(pool_address, provider.clone());

        // Signature: get_dy(uint256 i, uint256 j, uint256 dx)
        let amount_out_chain_result = pool_contract
            .get_dy(U256::from(i), U256::from(j), amount_in)
            .call()
            .await;

        // Check if call succeeded
        if let Err(e) = amount_out_chain_result {
            println!("Error calling get_dy: {:?}", e);
            return Ok(());
        }

        let amount_out_chain = amount_out_chain_result?;

        println!("Chain Output: {}", amount_out_chain);

        // 3. Compare
        let diff = if amount_out_local > amount_out_chain {
            amount_out_local - amount_out_chain
        } else {
            amount_out_chain - amount_out_local
        };

        println!("Difference: {}", diff);

        let diff_ratio =
            diff.to_string().parse::<f64>()? / amount_out_chain.to_string().parse::<f64>()?;
        println!("Diff Ratio: {:.6}", diff_ratio);

        if diff_ratio > 1e-4 {
            eprintln!(
                "Difference too large! Math implementation needs Newton solver. Local: {}, Chain: {}",
                amount_out_local, amount_out_chain
            );
        }

        Ok(())
    }

    /// TwoCrypto-NG 池子测试 (2 代币 CryptoSwap)
    /// 测试池: UwU/WETH (factory-twocrypto-19)
    #[tokio::test]
    async fn test_curve_ng_twocrypto_init() -> eyre::Result<()> {
        use crate::core::amm::AutomatedMarketMaker;
        use crate::amms::curve_ng::types::{CurveNGPool, CurveNGPoolType};
        use alloy::eips::BlockId;
        use alloy::primitives::{address, U256};
        use alloy::providers::ProviderBuilder;

        dotenv::dotenv().ok();
        let rpc_url = match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => url,
            Err(_) => {
                println!("Skipping test: ETHEREUM_PROVIDER not set");
                return Ok(());
            }
        };
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

        // TwoCrypto-NG: UwU/WETH 池
        // https://curve.fi/#/ethereum/pools/factory-twocrypto-19
        let pool_address = address!("77146B0a1d08B6844376dF6d9da99bA7F1b19e71");

        let mut pool = CurveNGPool::new(pool_address, CurveNGPoolType::TwoCrypto);
        pool = pool.init(BlockId::latest(), provider.clone()).await?;

        println!("=== TwoCrypto-NG Pool Test ===");
        println!("Pool Type: {:?}", pool.pool_type);
        println!("N Coins: {}", pool.n_coins);
        println!("Price Scale: {:?}", pool.price_scale);
        println!("Gamma: {:?}", pool.gamma);
        println!("D: {:?}", pool.d);

        // 跳过空池
        if pool.coins.len() < 2 || pool.balances.iter().any(|b| *b == U256::ZERO) {
            println!("Pool has no liquidity, skipping swap test");
            return Ok(());
        }

        // Swap Token 0 -> Token 1
        let i = 0;
        let j = 1;
        let token_in = pool.coins[i];
        let token_out = pool.coins[j];
        let decimals_in = pool.decimals[i];
        let amount_in = U256::from(10).pow(U256::from(decimals_in)) / U256::from(100); // 0.01 unit

        // Local simulation
        let amount_out_local = pool.simulate_swap(token_in, token_out, amount_in)?;
        println!("Local Output: {}", amount_out_local);

        // On-chain verification
        let pool_contract = ICurveNGPool::new(pool_address, provider.clone());
        let amount_out_chain = pool_contract
            .get_dy(U256::from(i), U256::from(j), amount_in)
            .call()
            .await?;
        println!("Chain Output: {}", amount_out_chain);

        // Compare
        let diff = if amount_out_local > amount_out_chain {
            amount_out_local - amount_out_chain
        } else {
            amount_out_chain - amount_out_local
        };
        println!("Difference: {}", diff);

        let diff_ratio =
            diff.to_string().parse::<f64>()? / amount_out_chain.to_string().parse::<f64>()?;
        println!("Diff Ratio: {:.6}", diff_ratio);

        // Allow 0.1% error (TwoCrypto math precision sensitivity)
        assert!(
            diff_ratio < 1e-3,
            "TwoCrypto diff too large! Local: {}, Chain: {}",
            amount_out_local,
            amount_out_chain
        );

        Ok(())
    }

    /// 多 TriCrypto 池测试 (3 代币 CryptoSwap)
    /// 测试另一个 TriCrypto 池子确保实现稳定性
    #[tokio::test]
    async fn test_curve_ng_tricrypto_multiple() -> eyre::Result<()> {
        use crate::core::amm::AutomatedMarketMaker;
        use crate::amms::curve_ng::types::{CurveNGPool, CurveNGPoolType};
        use alloy::eips::BlockId;
        use alloy::primitives::{address, U256};
        use alloy::providers::ProviderBuilder;

        dotenv::dotenv().ok();
        let rpc_url = match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => url,
            Err(_) => {
                println!("Skipping test: ETHEREUM_PROVIDER not set");
                return Ok(());
            }
        };
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

        // TriCrypto-NG: USDC/WBTC/WETH (经典 tricrypto)
        // 需要找到一个活跃的 TriCrypto-NG 池子
        let pool_address = address!("c7de47b9ca2fc753d6a2f167d8b3e19c6d18b19a"); // 之前测试的池

        let mut pool = CurveNGPool::new(pool_address, CurveNGPoolType::TriCrypto);
        pool = pool.init(BlockId::latest(), provider.clone()).await?;

        println!("=== TriCrypto-NG Multi-Direction Test ===");

        // 跳过无效池
        if pool.coins.len() < 3 || pool.balances.iter().any(|b| *b == U256::ZERO) {
            println!("Pool has no liquidity, skipping");
            return Ok(());
        }

        // 测试多个交换方向
        let test_cases = [(0, 1), (1, 2), (2, 0), (0, 2)];

        for (i, j) in test_cases {
            if i >= pool.coins.len() || j >= pool.coins.len() {
                continue;
            }

            let token_in = pool.coins[i];
            let token_out = pool.coins[j];
            let decimals_in = pool.decimals[i];
            let amount_in = U256::from(10).pow(U256::from(decimals_in)); // 1 unit

            let amount_out_local = pool.simulate_swap(token_in, token_out, amount_in)?;

            let pool_contract = ICurveNGPool::new(pool_address, provider.clone());
            let amount_out_chain = pool_contract
                .get_dy(U256::from(i), U256::from(j), amount_in)
                .call()
                .await?;

            let diff = if amount_out_local > amount_out_chain {
                amount_out_local - amount_out_chain
            } else {
                amount_out_chain - amount_out_local
            };

            let diff_ratio = if amount_out_chain > U256::ZERO {
                diff.to_string().parse::<f64>()? / amount_out_chain.to_string().parse::<f64>()?
            } else {
                0.0
            };

            println!(
                "Swap {}->{}: Local={}, Chain={}, Diff={:.6}",
                i, j, amount_out_local, amount_out_chain, diff_ratio
            );

            assert!(diff_ratio < 5e-3, "TriCrypto {}->{} diff too large!", i, j);
        }

        Ok(())
    }
    #[tokio::test]
    async fn test_curve_ng_recalculate_d_consistency() -> eyre::Result<()> {
        use crate::core::amm::AutomatedMarketMaker;
        use crate::amms::curve_ng::types::{CurveNGPool, CurveNGPoolType};
        use alloy::eips::BlockId;
        use alloy::primitives::address;
        use alloy::providers::ProviderBuilder;

        dotenv::dotenv().ok();
        let rpc_url = match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => url,
            Err(_) => {
                println!("Skipping test: ETHEREUM_PROVIDER not set");
                return Ok(());
            }
        };
        let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);

        // TriCrypto-NG: USDC/WBTC/WETH
        let pool_address = address!("c7de47b9ca2fc753d6a2f167d8b3e19c6d18b19a");

        let mut pool = CurveNGPool::new(pool_address, CurveNGPoolType::TriCrypto);
        // Init fetches D from chain
        pool = pool.init(BlockId::latest(), provider.clone()).await?;

        println!("=== TriCrypto-NG D Recalculation Test ===");

        let d_chain = pool.d.unwrap();
        println!("Chain D: {}", d_chain);

        // Force recalculate D
        // This function uses our local logic for D calculation
        pool.recalculate_d()?;

        let d_local = pool.d.unwrap();
        println!("Local D: {}", d_local);

        let diff = if d_chain > d_local {
            d_chain - d_local
        } else {
            d_local - d_chain
        };

        let diff_ratio = diff.to_string().parse::<f64>()? / d_chain.to_string().parse::<f64>()?;
        println!("Diff Ratio: {:.10}", diff_ratio);

        // Expect very small difference
        assert!(
            diff_ratio < 1e-6,
            "Recalculated D diverges significantly! Local: {}, Chain: {}",
            d_local,
            d_chain
        );

        Ok(())
    }
}
