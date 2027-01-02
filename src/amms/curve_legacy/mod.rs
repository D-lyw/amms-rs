//! # Curve Legacy AMM Module
//!
//! 本模块实现对 Curve Finance Legacy (V1/V2) 协议池的支持，包括：
//! - **3pool**: DAI/USDC/USDT 经典稳定币池 (~$167M TVL)
//! - **stETH/ETH**: Lido stETH 池
//! - **tricrypto2**: wBTC/ETH/USDT 波动资产池
//! - 其他早期部署的 Curve 池
//!
//! ## 与 curve_ng 的区别
//! - Legacy 池使用旧版合约接口
//! - 固定费率（无动态费率）
//! - 不支持 ERC-4626 和 Rebasing 代币
//! - 需要治理批准才能创建池子
//!
//! ## 主要池子地址 (Ethereum Mainnet)
//! - 3pool: `0xbEbc44782C7dB0a1A60Cb6fe97d0b483032FF1C7`
//! - stETH/ETH: `0xDC24316b9AE028F1497c275EB9192a3Ea0f67022`
//! - tricrypto2: `0xD51a44d3FaE010294C616388b506AcdA1bfAAE46`
//!
//! ## 模块结构
//! ```text
//! curve_legacy/
//! ├── mod.rs           # 本文件，CurveLegacyPool 及 trait 实现
//! ├── types.rs         # CurveLegacyPoolType 枚举及共享类型
//! ├── stableswap.rs    # Legacy StableSwap 池逻辑 (3pool, stETH 等)
//! ├── cryptoswap.rs    # Legacy CryptoSwap 池逻辑 (tricrypto2 等)
//! └── math/
//!     ├── mod.rs
//!     └── stableswap.rs  # 可复用 curve_ng 的数学模块
//! ```

pub mod factory;
pub mod math;
pub mod types;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{address, Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::SolEvent,
};
use eyre::Result;
use std::sync::Arc;

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
};
pub use types::{
    CurveLegacyBaseView, CurveLegacyBatchInitContext, CurveLegacyBatchInitHints,
    CurveLegacyBatchPrefetch, CurveLegacyPool, CurveLegacyPoolType, CurveLegacyPoolType::*,
    CurveLegacySwapRoute, LegacyStableSwapType,
};

// Multicall3 Address (Standard across chains)
const MULTICALL_ADDRESS: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
// Curve Registry bootstrap entry used only for old StableMeta fallback detection.
const CURVE_ADDRESS_PROVIDER: Address = address!("0000000022D53366457F9d5E68Ec105046FC4383");
const ETHEREUM_CHAIN_ID: u64 = 1;
const CURVE_LEGACY_FATAL_INIT_PREFIX: &str = "curve_legacy_fatal_init:";

#[derive(Debug, Clone, Copy)]
struct CurveLegacyCachedCryptoParams {
    d: U256,
    gamma: U256,
    mid_fee: U256,
    out_fee: U256,
    fee_gamma: U256,
}

#[derive(Debug, Clone, Copy)]
struct CurveLegacyFamilyClassification {
    family: CurveLegacyDetectedFamily,
    cached_crypto: Option<CurveLegacyCachedCryptoParams>,
}

// Multicall3 Structs and Interface
sol! {
    struct Call3 {
        address target;
        bool allowFailure;
        bytes callData;
    }
    struct MulticallResult {
        bool success;
        bytes returnData;
    }
    #[sol(rpc)]
    interface IMulticall3 {
        function aggregate3(Call3[] calldata calls) external payable returns (MulticallResult[] memory returnData);
    }
}

sol! {
    #[sol(rpc)]
    interface ICurveLegacyCryptoSwapUpdate {
        function D() external view returns (uint256);
        function balances(uint256 i) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyLendingUpdate {
        function stored_rates(uint256 i) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyMetaUpdate {
        function get_virtual_price() external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolPriceScaleNoArgs {
        function price_scale() external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolPriceScaleWithArgs {
        function price_scale(uint256 i) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyTotalSupplyUpdate {
        function totalSupply() external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolMetaProbe {
        function base_pool() external view returns (address);
        function lp_token() external view returns (address);
        function get_virtual_price() external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolUnderlyingProbe {
        function underlying_coins(uint256 i) external view returns (address);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolUnderlyingInt128Probe {
        function underlying_coins(int128 i) external view returns (address);
    }
    /// Probe to discover a Curve LP token's base pool via minter().
    /// Curve LP tokens (Vyper ERC20) expose minter() → the contract authorized to mint,
    /// which is the base pool address for meta pool LP tokens.
    #[sol(rpc)]
    interface ICurveLpTokenMinterProbe {
        function minter() external view returns (address);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolRatesProbe {
        function rates(int128 i) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyPoolStoredRatesArrayProbe {
        function stored_rates() external view returns (uint256[2] memory);
    }
    #[sol(rpc)]
    interface ICurveAddressProviderProbe {
        function get_registry() external view returns (address);
    }
    #[sol(rpc)]
    interface ICurveMainRegistryMetaProbe {
        function is_meta(address pool) external view returns (bool);
        function get_n_coins(address pool) external view returns (uint256[2] memory);
        function get_underlying_coins(address pool) external view returns (address[8] memory);
        function get_pool_from_lp_token(address lp_token) external view returns (address);
        function get_lp_token(address pool) external view returns (address);
    }
    #[sol(rpc)]
    interface ICurveLegacyInitPool {
        function coins(uint256 i) external view returns (address);
        function balances(uint256 i) external view returns (uint256);
        function A() external view returns (uint256);
        function A_precise() external view returns (uint256);
        function fee() external view returns (uint256);
        function admin_fee() external view returns (uint256);
        function stored_rates(uint256 i) external view returns (uint256);
        function D() external view returns (uint256);
        function gamma() external view returns (uint256);
        function mid_fee() external view returns (uint256);
        function out_fee() external view returns (uint256);
        function fee_gamma() external view returns (uint256);
        function allowed_extra_profit() external view returns (uint256);
        function adjustment_step() external view returns (uint256);
        function ma_half_time() external view returns (uint256);
        function price_scale(uint256 i) external view returns (uint256);
    }
    #[sol(rpc)]
    interface ICurveLegacyInitPoolInt128 {
        function coins(int128 i) external view returns (address);
        function balances(int128 i) external view returns (uint256);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurveLegacyDetectedFamily {
    StableSwap,
    CryptoSwap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaDetectionSource {
    DirectBasePoolMethod,
    LastCoinIsBasePool,
    LpTokenMinter,
    RegistryFallback,
}

#[derive(Debug, Clone)]
struct MetaTopology {
    source: MetaDetectionSource,
    base_pool_address: Address,
    base_lp_token: Option<Address>,
    base_token_index: usize,
    underlying_coins: Option<Vec<Address>>,
}

// Curve Legacy 池合约 ABI (事件定义)
sol! {
    #[allow(missing_docs)]
    interface ICurveLegacyPool {
        // === Swap Events ===
        // Legacy StableSwap (int128 indices)
        event TokenExchange(
            address indexed buyer,
            int128 sold_id,
            uint256 tokens_sold,
            int128 bought_id,
            uint256 tokens_bought
        );
        // Legacy CryptoSwap (uint256 indices)
        event TokenExchangeCrypto(
            address indexed buyer,
            uint256 sold_id,
            uint256 tokens_sold,
            uint256 bought_id,
            uint256 tokens_bought
        );
        // Underlying Swap (StableSwap only)
        event TokenExchangeUnderlying(
            address indexed buyer,
            int128 sold_id,
            uint256 tokens_sold,
            int128 bought_id,
            uint256 tokens_bought
        );

        // === Remove Liquidity One ===
        // Legacy Stable (Old)
        event RemoveLiquidityOne(
            address indexed provider,
            uint256 token_amount,
            uint256 coin_amount
        );

        // === Admin / Parameter Events ===
        event ClaimAdminFees(address indexed admin, uint256 amount);
        event NewParameters(
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_half_time
        );
        event CommitNewParameters(
            uint256 deadline,
            uint256 mid_fee,
            uint256 out_fee,
            uint256 fee_gamma,
            uint256 allowed_extra_profit,
            uint256 adjustment_step,
            uint256 ma_half_time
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
    }
}

// === StableSwap Liquidity Events (Correctly named 'AddLiquidity') ===
sol! {
    interface ICurveStableSwap2Event {
        event AddLiquidity(
            address indexed provider,
            uint256[2] token_amounts,
            uint256[2] fees,
            uint256 invariant,
            uint256 token_supply
        );
        event RemoveLiquidity(
            address indexed provider,
            uint256[2] token_amounts,
            uint256[2] fees,
            uint256 token_supply
        );
        event RemoveLiquidityImbalance(
            address indexed provider,
            uint256[2] token_amounts,
            uint256[2] fees,
            uint256 invariant,
            uint256 token_supply
        );
    }
    interface ICurveStableSwap3Event {
        event AddLiquidity(
            address indexed provider,
            uint256[3] token_amounts,
            uint256[3] fees,
            uint256 invariant,
            uint256 token_supply
        );
        event RemoveLiquidity(
            address indexed provider,
            uint256[3] token_amounts,
            uint256[3] fees,
            uint256 token_supply
        );
        event RemoveLiquidityImbalance(
            address indexed provider,
            uint256[3] token_amounts,
            uint256[3] fees,
            uint256 invariant,
            uint256 token_supply
        );
    }
    interface ICurveStableSwap4Event {
        event AddLiquidity(
            address indexed provider,
            uint256[4] token_amounts,
            uint256[4] fees,
            uint256 invariant,
            uint256 token_supply
        );
        event RemoveLiquidity(
            address indexed provider,
            uint256[4] token_amounts,
            uint256[4] fees,
            uint256 token_supply
        );
        event RemoveLiquidityImbalance(
            address indexed provider,
            uint256[4] token_amounts,
            uint256[4] fees,
            uint256 invariant,
            uint256 token_supply
        );
    }
}

sol! {
    #[allow(missing_docs)]
    interface ICurveLegacyCryptoEvent {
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
    }
}

// Tricrypto2 (Legacy V2) 使用的事件格式
// TokenExchange 事件名相同，但参数类型是 uint256（而非 int128 的 StableSwap 版本）
// 签名: 0xb2e76ae99761dc136e598d4a629bb347eccb9532a5f8bbd72e18467c3c34cc98
sol! {
    #[allow(missing_docs)]
    interface ICurveTricrypto2Event {
        event TokenExchange(
            address indexed buyer,
            uint256 sold_id,
            uint256 tokens_sold,
            uint256 bought_id,
            uint256 tokens_bought
        );
    }
}

// CryptoSwap (twocrypto/tricrypto) 特有的事件格式
// 这些事件与 StableSwap 版本不同
sol! {
    #[allow(missing_docs)]
    interface ICurveCryptoSwap2Event {
        // CryptoSwap 2-coin (no fees array)
        event AddLiquidity(
            address indexed provider,
            uint256[2] token_amounts,
            uint256 fee,
            uint256 token_supply
        );
        event RemoveLiquidity(
            address indexed provider,
            uint256[2] token_amounts,
            uint256 token_supply
        );
    }

    interface ICurveCryptoSwap3Event {
        // CryptoSwap 3-coin (no fees array)
        event AddLiquidity(
            address indexed provider,
            uint256[3] token_amounts,
            uint256 fee,
            uint256 token_supply
        );
        event RemoveLiquidity(
            address indexed provider,
            uint256[3] token_amounts,
            uint256 token_supply
        );
    }

    interface ICurveCryptoSwapEvent {
        // RemoveLiquidityOne - 包含 coin_index，可以精确更新余额
        // StableSwap 版本没有 coin_index
        event RemoveLiquidityOne(
            address indexed provider,
            uint256 token_amount,
            uint256 coin_index,
            uint256 coin_amount
        );

        // RampAgamma - CryptoSwap 用于同时调整 A 和 gamma
        // StableSwap 使用 RampA（只调整 A）
        event RampAgamma(
            uint256 initial_A,
            uint256 future_A,
            uint256 initial_gamma,
            uint256 future_gamma,
            uint256 initial_time,
            uint256 future_time
        );

        // StopRampA - CryptoSwap 版本包含 current_gamma
        // StableSwap 版本只有 (A, t)
        event StopRampA(
            uint256 current_A,
            uint256 current_gamma,
            uint256 time
        );
    }
}

sol! {
    /// Zap 合约 probe — 校验 zap_address 是否绑定到当前池子
    #[sol(rpc)]
    interface ICurveMetaZapProbe {
        function pool() external view returns (address);
        function base_pool() external view returns (address);
    }
}

impl AutomatedMarketMaker for CurveLegacyPool {
    fn address(&self) -> Address {
        self.address
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        // 单调不回退（trait 契约见 `amms::amm`）。本池的 update() 读 latest 但
        // 不钉读块，水位由调用方（日志回放 / AsyncUpdate）推进；普通赋值会让
        // 更旧的块号把水位拉回去 → 旧块日志被重新应用（重复消费/双计）。
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn tokens(&self) -> Vec<Address> {
        self.routeable_tokens().to_vec()
    }

    fn has_sufficient_liquidity(&self) -> bool {
        // Curve pools should have liquidity in all coins to be usable
        self.balances.iter().enumerate().all(|(i, &balance)| {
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
        })
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token).unwrap_or(0)
    }

    /// Curve Legacy pools are deployed on multiple EVM chains
    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![
            1,     // Ethereum
            42161, // Arbitrum
            137,   // Polygon
            10,    // Optimism
            8453,  // Base
            56,    // BSC
            250,   // Fantom
            43114, // Avalanche
            100,   // Gnosis
            42220, // Celo
            // X Layer：OkieStableSwap 是 Curve v1 StableSwap 两币分叉，链上
            // 部署于 196（此前该白名单遗漏，链过滤生效后会被静默丢弃）。
            196, // X Layer
        ])
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            // Swaps
            ICurveLegacyPool::TokenExchange::SIGNATURE_HASH,
            ICurveLegacyPool::TokenExchangeCrypto::SIGNATURE_HASH,
            ICurveLegacyPool::TokenExchangeUnderlying::SIGNATURE_HASH,
            ICurveLegacyCryptoEvent::TokenExchange::SIGNATURE_HASH,
            ICurveTricrypto2Event::TokenExchange::SIGNATURE_HASH, // Tricrypto2 (uint256, 5 params)
            ICurveLegacyCryptoEvent::AddLiquidity::SIGNATURE_HASH,
            // StableSwap Liquidity 2 coins
            ICurveStableSwap2Event::AddLiquidity::SIGNATURE_HASH,
            ICurveStableSwap2Event::RemoveLiquidity::SIGNATURE_HASH,
            ICurveStableSwap2Event::RemoveLiquidityImbalance::SIGNATURE_HASH,
            // StableSwap Liquidity 3 coins
            ICurveStableSwap3Event::AddLiquidity::SIGNATURE_HASH,
            ICurveStableSwap3Event::RemoveLiquidity::SIGNATURE_HASH,
            ICurveStableSwap3Event::RemoveLiquidityImbalance::SIGNATURE_HASH,
            // StableSwap Liquidity 4 coins
            ICurveStableSwap4Event::AddLiquidity::SIGNATURE_HASH,
            ICurveStableSwap4Event::RemoveLiquidity::SIGNATURE_HASH,
            ICurveStableSwap4Event::RemoveLiquidityImbalance::SIGNATURE_HASH,
            // CryptoSwap Liquidity (different format - no fees array)
            ICurveCryptoSwap2Event::AddLiquidity::SIGNATURE_HASH,
            ICurveCryptoSwap3Event::AddLiquidity::SIGNATURE_HASH,
            ICurveCryptoSwap2Event::RemoveLiquidity::SIGNATURE_HASH,
            ICurveCryptoSwap3Event::RemoveLiquidity::SIGNATURE_HASH,
            // Remove One
            ICurveLegacyPool::RemoveLiquidityOne::SIGNATURE_HASH, // StableSwap (no coin_index)
            ICurveCryptoSwapEvent::RemoveLiquidityOne::SIGNATURE_HASH, // CryptoSwap (with coin_index)
            // Admin / Parameters - StableSwap
            ICurveLegacyPool::ClaimAdminFees::SIGNATURE_HASH,
            ICurveLegacyPool::NewParameters::SIGNATURE_HASH,
            ICurveLegacyPool::CommitNewParameters::SIGNATURE_HASH,
            ICurveLegacyPool::RampA::SIGNATURE_HASH,
            ICurveLegacyPool::StopRampA::SIGNATURE_HASH,
            // Admin / Parameters - CryptoSwap (different from StableSwap)
            ICurveCryptoSwapEvent::RampAgamma::SIGNATURE_HASH,
            ICurveCryptoSwapEvent::StopRampA::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let topic0 = log.topics()[0];

        // === 1. Token Exchange (Stable) ===
        if topic0 == ICurveLegacyPool::TokenExchange::SIGNATURE_HASH {
            let event = ICurveLegacyPool::TokenExchange::decode_log(&log.inner)?;
            let i = event.sold_id as usize;
            let j = event.bought_id as usize;

            // 更新余额
            if i < self.balances.len() {
                self.balances[i] += event.tokens_sold;
            }
            if j < self.balances.len() {
                self.balances[j] = self.balances[j]
                    .checked_sub(event.tokens_bought)
                    .ok_or(AMMError::Msg("Balance underflow".into()))?;
            }

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                sold_id = i,
                bought_id = j,
                tokens_sold = ?event.tokens_sold,
                tokens_bought = ?event.tokens_bought,
                "TokenExchange (Stable)"
            );

            // CryptoSwap Check (Defensive: shouldn't happen for Crypto, but if it does...)
            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                self.recalculate_crypto_state()?;
                return Ok(SyncAction::AsyncUpdate);
            } else {
                self.update_spot_prices();
                return Ok(SyncAction::None);
            }

        // === 2. Token Exchange (Crypto, packed price_scale) ===
        } else if topic0 == ICurveLegacyCryptoEvent::TokenExchange::SIGNATURE_HASH {
            let event = ICurveLegacyCryptoEvent::TokenExchange::decode_log(&log.inner)?;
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
            // packed_price_scale format: price_scale[1] << 128 | price_scale[0]
            // low 128 bits = price_scale[0], high 128 bits = price_scale[1]
            let new_price_scale = if self.n_coins <= 2 {
                vec![event.packed_price_scale & mask]
            } else {
                vec![
                    event.packed_price_scale & mask, // low bits = price_scale[0]
                    event.packed_price_scale >> 128, // high bits = price_scale[1]
                ]
            };
            self.price_scale = Some(new_price_scale);
            // Keep post-event state self-consistent:
            // packed event carries updated price_scale, so D must be recalculated after applying it.
            self.recalculate_crypto_state()?;

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                sold_id = i,
                bought_id = j,
                tokens_sold = ?event.tokens_sold,
                tokens_bought = ?event.tokens_bought,
                "TokenExchange (Crypto packed)"
            );

            return Ok(SyncAction::AsyncUpdate);

        // === 3. Token Exchange (Crypto) ===
        } else if topic0 == ICurveLegacyPool::TokenExchangeCrypto::SIGNATURE_HASH {
            let event = ICurveLegacyPool::TokenExchangeCrypto::decode_log(&log.inner)?;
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

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                sold_id = i,
                bought_id = j,
                tokens_sold = ?event.tokens_sold,
                tokens_bought = ?event.tokens_bought,
                "TokenExchange (Crypto)"
            );

            self.recalculate_crypto_state()?;
            return Ok(SyncAction::AsyncUpdate);

        // === 4. Token Exchange (Tricrypto2 - uint256 indices, 5 params) ===
        // This is the original Tricrypto2 pool event format (signature: 0xb2e76ae9...)
        } else if topic0 == ICurveTricrypto2Event::TokenExchange::SIGNATURE_HASH {
            let event = ICurveTricrypto2Event::TokenExchange::decode_log(&log.inner)?;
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

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                sold_id = i,
                bought_id = j,
                tokens_sold = ?event.tokens_sold,
                tokens_bought = ?event.tokens_bought,
                "TokenExchange (Tricrypto2)"
            );

            // IMMEDIATELY recalculate D from updated balances via newton_d.
            // This eliminates the race condition between sync() and the async update:
            // D is now consistent with the updated balances, so any simulation that runs
            // before the pending sync worker calls update() will see a self-consistent state.
            // price_scale is still refreshed asynchronously via the pending sync worker.
            if self.pool_type == CryptoSwap {
                self.recalculate_crypto_state()?;
            }
            return Ok(SyncAction::AsyncUpdate);

        // === 5. Token Exchange Underlying ===
        } else if topic0 == ICurveLegacyPool::TokenExchangeUnderlying::SIGNATURE_HASH {
            let event = ICurveLegacyPool::TokenExchangeUnderlying::decode_log(&log.inner)?;
            if self.is_meta_pool() {
                tracing::info!(
                    target = "amms::curve_legacy::sync",
                    pool = ?self.address,
                    sold_id = event.sold_id,
                    bought_id = event.bought_id,
                    "TokenExchangeUnderlying on meta pool: forcing async refresh"
                );
                return Ok(SyncAction::AsyncUpdate);
            }

            let i = event.sold_id as usize;
            let j = event.bought_id as usize;

            if i < self.balances.len() {
                self.balances[i] += event.tokens_sold;
            }
            if j < self.balances.len() {
                self.balances[j] = self.balances[j]
                    .checked_sub(event.tokens_bought)
                    .ok_or(AMMError::Msg("Balance underflow".into()))?;
            }

            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                self.recalculate_crypto_state()?;
                return Ok(SyncAction::AsyncUpdate);
            }
            self.update_spot_prices();
            return Ok(SyncAction::None);

        // === 6. Add Liquidity (Crypto packed price_scale) ===
        } else if topic0 == ICurveLegacyCryptoEvent::AddLiquidity::SIGNATURE_HASH {
            let event = ICurveLegacyCryptoEvent::AddLiquidity::decode_log(&log.inner)?;
            for (i, &amount) in event.token_amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_add(amount);
                }
            }

            let mask = U256::from(2).pow(U256::from(128)) - U256::from(1);
            // packed_price_scale format: price_scale[1] << 128 | price_scale[0]
            // low 128 bits = price_scale[0], high 128 bits = price_scale[1]
            let new_price_scale = if self.n_coins <= 2 {
                vec![event.packed_price_scale & mask]
            } else {
                vec![
                    event.packed_price_scale & mask,
                    event.packed_price_scale >> 128,
                ]
            };
            self.price_scale = Some(new_price_scale);
            if self.pool_type == CryptoSwap {
                // Keep post-event state self-consistent:
                // packed event carries updated price_scale, so D must be recalculated after applying it.
                self.recalculate_crypto_state()?;
            }

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                "AddLiquidity (Crypto packed)"
            );

            return Ok(SyncAction::AsyncUpdate);

        // === 6. StableSwap Add Liquidity (2/3/4 Coins) ===
        } else if topic0 == ICurveStableSwap2Event::AddLiquidity::SIGNATURE_HASH
            || topic0 == ICurveStableSwap3Event::AddLiquidity::SIGNATURE_HASH
            || topic0 == ICurveStableSwap4Event::AddLiquidity::SIGNATURE_HASH
        {
            // Determine amounts and new token_supply based on signature
            let (amounts, token_supply): (Vec<U256>, U256) =
                if topic0 == ICurveStableSwap2Event::AddLiquidity::SIGNATURE_HASH {
                    let e = ICurveStableSwap2Event::AddLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                } else if topic0 == ICurveStableSwap3Event::AddLiquidity::SIGNATURE_HASH {
                    let e = ICurveStableSwap3Event::AddLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                } else {
                    let e = ICurveStableSwap4Event::AddLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                };

            for (i, &amount) in amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_add(amount);
                }
            }
            self.total_supply = Some(token_supply);

            tracing::info!(target = "amms::curve_legacy::sync", pool = ?self.address, "AddLiquidity (StableSwap)");

            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                self.recalculate_crypto_state()?;
                return Ok(SyncAction::AsyncUpdate);
            }
            self.update_spot_prices();
            return Ok(SyncAction::None);

        // === 7. StableSwap Remove Liquidity (2/3/4 Coins) ===
        } else if topic0 == ICurveStableSwap2Event::RemoveLiquidity::SIGNATURE_HASH
            || topic0 == ICurveStableSwap3Event::RemoveLiquidity::SIGNATURE_HASH
            || topic0 == ICurveStableSwap4Event::RemoveLiquidity::SIGNATURE_HASH
        {
            let (amounts, token_supply): (Vec<U256>, U256) =
                if topic0 == ICurveStableSwap2Event::RemoveLiquidity::SIGNATURE_HASH {
                    let e = ICurveStableSwap2Event::RemoveLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                } else if topic0 == ICurveStableSwap3Event::RemoveLiquidity::SIGNATURE_HASH {
                    let e = ICurveStableSwap3Event::RemoveLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                } else {
                    let e = ICurveStableSwap4Event::RemoveLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                };

            for (i, &amount) in amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_sub(amount);
                }
            }
            self.total_supply = Some(token_supply);

            tracing::info!(target = "amms::curve_legacy::sync", pool = ?self.address, "RemoveLiquidity (StableSwap)");

            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                self.recalculate_crypto_state()?;
                return Ok(SyncAction::AsyncUpdate);
            }
            self.update_spot_prices();
            return Ok(SyncAction::None);

        // === 8. StableSwap Remove Liquidity Imbalance (2/3/4 Coins) ===
        } else if topic0 == ICurveStableSwap2Event::RemoveLiquidityImbalance::SIGNATURE_HASH
            || topic0 == ICurveStableSwap3Event::RemoveLiquidityImbalance::SIGNATURE_HASH
            || topic0 == ICurveStableSwap4Event::RemoveLiquidityImbalance::SIGNATURE_HASH
        {
            let (amounts, token_supply): (Vec<U256>, U256) = if topic0
                == ICurveStableSwap2Event::RemoveLiquidityImbalance::SIGNATURE_HASH
            {
                let e = ICurveStableSwap2Event::RemoveLiquidityImbalance::decode_log(&log.inner)?;
                (e.token_amounts.to_vec(), e.token_supply)
            } else if topic0 == ICurveStableSwap3Event::RemoveLiquidityImbalance::SIGNATURE_HASH {
                let e = ICurveStableSwap3Event::RemoveLiquidityImbalance::decode_log(&log.inner)?;
                (e.token_amounts.to_vec(), e.token_supply)
            } else {
                let e = ICurveStableSwap4Event::RemoveLiquidityImbalance::decode_log(&log.inner)?;
                (e.token_amounts.to_vec(), e.token_supply)
            };

            for (i, &amount) in amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_sub(amount);
                }
            }
            self.total_supply = Some(token_supply);

            tracing::info!(target = "amms::curve_legacy::sync", pool = ?self.address, "RemoveLiquidityImbalance (StableSwap)");

            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                self.recalculate_crypto_state()?;
                return Ok(SyncAction::AsyncUpdate);
            }
            self.update_spot_prices();
            return Ok(SyncAction::None);

        // === 9. Remove Liquidity One (StableSwap - no coin_index) ===
        } else if topic0 == ICurveLegacyPool::RemoveLiquidityOne::SIGNATURE_HASH {
            // StableSwap RemoveLiquidityOne doesn't emit which coin was removed.
            // So we MUST Resync.
            tracing::warn!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                "RemoveLiquidityOne (StableSwap) - No coin_index, triggering re-sync"
            );
            if let Some(ts) = self.total_supply {
                self.total_supply = Some(ts.saturating_sub(
                    ICurveLegacyPool::RemoveLiquidityOne::decode_log(&log.inner)?.token_amount,
                ));
            }
            return Ok(SyncAction::Resync);

        // === 10. Remove Liquidity One (CryptoSwap - with coin_index) ===
        } else if topic0 == ICurveCryptoSwapEvent::RemoveLiquidityOne::SIGNATURE_HASH {
            let event = ICurveCryptoSwapEvent::RemoveLiquidityOne::decode_log(&log.inner)?;
            let coin_index = event.coin_index.try_into().unwrap_or(usize::MAX);

            if coin_index < self.balances.len() {
                self.balances[coin_index] =
                    self.balances[coin_index].saturating_sub(event.coin_amount);
            }
            if let Some(ts) = self.total_supply {
                self.total_supply = Some(ts.saturating_sub(event.token_amount));
            }

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                coin_index,
                coin_amount = ?event.coin_amount,
                "RemoveLiquidityOne (CryptoSwap)"
            );

            self.recalculate_crypto_state()?;
            return Ok(SyncAction::AsyncUpdate);

        // === 11. CryptoSwap AddLiquidity (2/3 coins, no fees array) ===
        } else if topic0 == ICurveCryptoSwap2Event::AddLiquidity::SIGNATURE_HASH
            || topic0 == ICurveCryptoSwap3Event::AddLiquidity::SIGNATURE_HASH
        {
            let (amounts, token_supply): (Vec<U256>, U256) =
                if topic0 == ICurveCryptoSwap2Event::AddLiquidity::SIGNATURE_HASH {
                    let e = ICurveCryptoSwap2Event::AddLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                } else {
                    let e = ICurveCryptoSwap3Event::AddLiquidity::decode_log(&log.inner)?;
                    (e.token_amounts.to_vec(), e.token_supply)
                };

            for (i, &amount) in amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_add(amount);
                }
            }
            self.total_supply = Some(token_supply);

            self.recalculate_crypto_state()?;

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                amounts = ?amounts,
                "AddLiquidity (CryptoSwap) - Balances updated, D recalculated locally"
            );
            return Ok(SyncAction::AsyncUpdate);

        // === 12. CryptoSwap RemoveLiquidity (2/3 coins, no fees array) ===
        } else if topic0 == ICurveCryptoSwap2Event::RemoveLiquidity::SIGNATURE_HASH
            || topic0 == ICurveCryptoSwap3Event::RemoveLiquidity::SIGNATURE_HASH
        {
            let amounts: Vec<U256> =
                if topic0 == ICurveCryptoSwap2Event::RemoveLiquidity::SIGNATURE_HASH {
                    let e = ICurveCryptoSwap2Event::RemoveLiquidity::decode_log(&log.inner)?;
                    e.token_amounts.to_vec()
                } else {
                    let e = ICurveCryptoSwap3Event::RemoveLiquidity::decode_log(&log.inner)?;
                    e.token_amounts.to_vec()
                };

            for (i, &amount) in amounts.iter().enumerate() {
                if i < self.balances.len() {
                    self.balances[i] = self.balances[i].saturating_sub(amount);
                }
            }

            self.recalculate_crypto_state()?;

            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                amounts = ?amounts,
                "RemoveLiquidity (CryptoSwap) - Balances updated, D recalculated locally"
            );
            return Ok(SyncAction::AsyncUpdate);

        // === 13. Admin / Parameter Events (StableSwap) ===
        } else if topic0 == ICurveLegacyPool::ClaimAdminFees::SIGNATURE_HASH
            || topic0 == ICurveLegacyPool::NewParameters::SIGNATURE_HASH
            || topic0 == ICurveLegacyPool::CommitNewParameters::SIGNATURE_HASH
            || topic0 == ICurveLegacyPool::RampA::SIGNATURE_HASH
            || topic0 == ICurveLegacyPool::StopRampA::SIGNATURE_HASH
        {
            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                "Admin/Parameter event (StableSwap) detected, triggering update"
            );

            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                return Ok(SyncAction::AsyncUpdate);
            } else {
                return Ok(SyncAction::Resync);
            }

        // === 14. Admin / Parameter Events (CryptoSwap) ===
        } else if topic0 == ICurveCryptoSwapEvent::RampAgamma::SIGNATURE_HASH
            || topic0 == ICurveCryptoSwapEvent::StopRampA::SIGNATURE_HASH
        {
            tracing::info!(
                target = "amms::curve_legacy::sync",
                pool = ?self.address,
                "RampAgamma/StopRampA (CryptoSwap) detected, triggering async update"
            );
            // CryptoSwap parameter changes need full refresh
            return Ok(SyncAction::AsyncUpdate);
        }

        // Unknown event
        Ok(SyncAction::None)
    }

    /// Update cached spot prices for all token pairs

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        let in_decimals = self
            .token_decimals(base_token)
            .ok_or(AMMError::TokenNotFound(base_token))?;
        let out_decimals = self
            .token_decimals(quote_token)
            .ok_or(AMMError::TokenNotFound(quote_token))?;

        let amount_in = U256::from(10).pow(U256::from(in_decimals));
        let amount_out = self.simulate_swap(base_token, quote_token, amount_in)?;

        use crate::core::float::u256_to_float;
        let amount_out_f = u256_to_float(amount_out)?;
        let precision_out = 10u64.pow(out_decimals as u32) as f64;
        // precision_out 是 f64，amount_out_f 是 rug::Float，需要先将 Float 转为 f64
        let price = amount_out_f.to_f64() / precision_out;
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
        match self
            .resolve_swap_route(base_token, quote_token)
            .ok_or(AMMError::TokenNotFound(quote_token))?
        {
            CurveLegacySwapRoute::Direct { i, j } => self.simulate_direct_swap(i, j, amount_in),
            CurveLegacySwapRoute::BaseToBase { i, j } => self
                .base_pool_view
                .as_ref()
                .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?
                .simulate_direct_swap(i, j, amount_in),
            CurveLegacySwapRoute::MetaToBase { meta_i, base_j } => {
                let lp_idx = self
                    .base_token_index
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_token_index".into()))?;
                let lp_out = self.simulate_direct_swap(meta_i, lp_idx, amount_in)?;
                self.base_pool_view
                    .as_ref()
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?
                    .simulate_remove_liquidity_one_coin(lp_out, base_j)
            }
            CurveLegacySwapRoute::BaseToMeta { base_i, meta_j } => {
                let base_view = self
                    .base_pool_view
                    .as_ref()
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?;
                let lp_out = if self.pool_type == CurveLegacyPoolType::StableSwap
                    && self.stable_type == LegacyStableSwapType::Meta
                {
                    let minted_lp =
                        base_view.simulate_calc_token_amount_one_coin(base_i, amount_in)?;
                    minted_lp.saturating_sub(
                        minted_lp * base_view.fee / (U256::from(2) * CURVE_FEE_DENOMINATOR),
                    )
                } else {
                    base_view.simulate_add_liquidity_one_coin(base_i, amount_in)?
                };
                let lp_idx = self
                    .base_token_index
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_token_index".into()))?;
                self.simulate_direct_swap(lp_idx, meta_j, lp_out)
            }
        }
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        match self
            .resolve_swap_route(base_token, quote_token)
            .ok_or(AMMError::TokenNotFound(quote_token))?
        {
            CurveLegacySwapRoute::Direct { i, j } => {
                let amount_out = self.simulate_direct_swap(i, j, amount_in)?;
                if i < self.balances.len() {
                    self.balances[i] += amount_in;
                }
                if j < self.balances.len() {
                    self.balances[j] =
                        self.balances[j]
                            .checked_sub(amount_out)
                            .ok_or(AMMError::Msg(
                                "Balance underflow in simulate_swap_mut".into(),
                            ))?;
                }
                // CryptoSwap：balances 已变更，重算存储 D 保持不变量与余额自洽（链上 exchange 同款），
                // 防止后续模拟用失配 D 产生虚假价格（tricrypto2 实测可放大 ~20%）。
                self.recalculate_crypto_state()?;
                // 刷新 spot price 缓存（balances 已更新为 swap 后状态）
                self.update_spot_prices();
                Ok(amount_out)
            }
            CurveLegacySwapRoute::BaseToBase { i, j } => {
                let view = self
                    .base_pool_view
                    .as_ref()
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?;
                let amount_out = view.simulate_direct_swap(i, j, amount_in)?;

                // 两阶段：先校验全部增量，再一次性写回，避免半修改状态
                let new_balance_i =
                    view.balances[i]
                        .checked_add(amount_in)
                        .ok_or(AMMError::Msg(
                            "Base view balance overflow in simulate_swap_mut".into(),
                        ))?;
                let new_balance_j =
                    view.balances[j]
                        .checked_sub(amount_out)
                        .ok_or(AMMError::Msg(
                            "Base view balance underflow in simulate_swap_mut".into(),
                        ))?;
                let mut new_view = (**view).clone();
                new_view.balances[i] = new_balance_i;
                new_view.balances[j] = new_balance_j;
                self.base_pool_view = Some(Arc::new(new_view));

                // 刷新 spot price 缓存（base 快照已更新为 swap 后状态）
                self.update_spot_prices();
                Ok(amount_out)
            }
            CurveLegacySwapRoute::MetaToBase { meta_i, base_j } => {
                let lp_idx = self
                    .base_token_index
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_token_index".into()))?;
                if lp_idx >= self.balances.len() {
                    return Err(AMMError::Msg(
                        "Meta pool base_token_index out of bounds in simulate_swap_mut".into(),
                    ));
                }
                let view = self
                    .base_pool_view
                    .as_ref()
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?;

                // 只读计算（与 simulate_swap 同款公式）
                let lp_out = self.simulate_direct_swap(meta_i, lp_idx, amount_in)?;
                let base_out = view.simulate_remove_liquidity_one_coin(lp_out, base_j)?;

                // 校验全部增量
                let new_meta_balance =
                    self.balances[meta_i]
                        .checked_add(amount_in)
                        .ok_or(AMMError::Msg(
                            "Balance overflow in simulate_swap_mut".into(),
                        ))?;
                let new_lp_balance =
                    self.balances[lp_idx]
                        .checked_sub(lp_out)
                        .ok_or(AMMError::Msg(
                            "Balance underflow in simulate_swap_mut".into(),
                        ))?;
                let new_base_j =
                    view.balances[base_j]
                        .checked_sub(base_out)
                        .ok_or(AMMError::Msg(
                            "Base view balance underflow in simulate_swap_mut".into(),
                        ))?;
                let new_base_supply = view.total_supply.checked_sub(lp_out).ok_or(
                    AMMError::Msg("Base view total_supply underflow in simulate_swap_mut".into()),
                )?;

                // 一次性写回（meta 表 + base 快照）
                self.balances[meta_i] = new_meta_balance;
                self.balances[lp_idx] = new_lp_balance;
                let mut new_view = (**view).clone();
                new_view.balances[base_j] = new_base_j;
                new_view.total_supply = new_base_supply;
                self.base_pool_view = Some(Arc::new(new_view));

                // CryptoSwap：balances 已变更，重算存储 D 保持不变量与余额自洽（链上 exchange 同款），
                // 防止后续模拟用失配 D 产生虚假价格（tricrypto2 实测可放大 ~20%）。
                self.recalculate_crypto_state()?;
                // 刷新 spot price 缓存
                self.update_spot_prices();
                Ok(base_out)
            }
            CurveLegacySwapRoute::BaseToMeta { base_i, meta_j } => {
                let lp_idx = self
                    .base_token_index
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_token_index".into()))?;
                if lp_idx >= self.balances.len() {
                    return Err(AMMError::Msg(
                        "Meta pool base_token_index out of bounds in simulate_swap_mut".into(),
                    ));
                }
                let view = self
                    .base_pool_view
                    .as_ref()
                    .ok_or_else(|| AMMError::Msg("Meta pool missing base_pool_view".into()))?;

                // 只读计算（与 simulate_swap 同款 fee 处理）
                let lp_out = if self.pool_type == CurveLegacyPoolType::StableSwap
                    && self.stable_type == LegacyStableSwapType::Meta
                {
                    let minted_lp = view.simulate_calc_token_amount_one_coin(base_i, amount_in)?;
                    minted_lp.saturating_sub(
                        minted_lp * view.fee / (U256::from(2) * CURVE_FEE_DENOMINATOR),
                    )
                } else {
                    view.simulate_add_liquidity_one_coin(base_i, amount_in)?
                };
                let meta_out = self.simulate_direct_swap(lp_idx, meta_j, lp_out)?;

                // 校验全部增量
                let new_base_i =
                    view.balances[base_i]
                        .checked_add(amount_in)
                        .ok_or(AMMError::Msg(
                            "Base view balance overflow in simulate_swap_mut".into(),
                        ))?;
                let new_base_supply = view.total_supply.checked_add(lp_out).ok_or(
                    AMMError::Msg("Base view total_supply overflow in simulate_swap_mut".into()),
                )?;
                let new_lp_balance =
                    self.balances[lp_idx]
                        .checked_add(lp_out)
                        .ok_or(AMMError::Msg(
                            "Balance overflow in simulate_swap_mut".into(),
                        ))?;
                let new_meta_j =
                    self.balances[meta_j]
                        .checked_sub(meta_out)
                        .ok_or(AMMError::Msg(
                            "Balance underflow in simulate_swap_mut".into(),
                        ))?;

                // 一次性写回（base 快照 + meta 表）
                let mut new_view = (**view).clone();
                new_view.balances[base_i] = new_base_i;
                new_view.total_supply = new_base_supply;
                self.base_pool_view = Some(Arc::new(new_view));
                self.balances[lp_idx] = new_lp_balance;
                self.balances[meta_j] = new_meta_j;

                // CryptoSwap：balances 已变更，重算存储 D 保持不变量与余额自洽（链上 exchange 同款），
                // 防止后续模拟用失配 D 产生虚假价格（tricrypto2 实测可放大 ~20%）。
                self.recalculate_crypto_state()?;
                // 刷新 spot price 缓存
                self.update_spot_prices();
                Ok(meta_out)
            }
        }
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        match self
            .resolve_swap_route(base_token, quote_token)
            .ok_or(AMMError::TokenNotFound(quote_token))?
        {
            CurveLegacySwapRoute::Direct { i, j } if !self.is_meta_pool() => match self.pool_type {
                StableSwap => self.simulate_stableswap_exact_out(i, j, amount_out),
                CryptoSwap => self.simulate_cryptoswap_exact_out(i, j, amount_out),
            },
            _ => self.simulate_swap_exact_out_via_search(base_token, quote_token, amount_out),
        }
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone,
    {
        // NOTE:
        // Any Curve Legacy meta-pool initialization fields added here must also be reflected by any
        // batch initialization path. The current codebase still uses this single-pool path during
        // Curve Legacy batch init, but a future dedicated batch path must preserve the same fields.
        let pool = ICurveLegacyInitPool::new(self.address, provider.clone());
        let pool_int = ICurveLegacyInitPoolInt128::new(self.address, provider.clone());

        if let Some(prefetch) = self.batch_prefetch().cloned() {
            self.apply_prefetched_common_fields(&prefetch);
        }

        // 1. Fetch Coins, Decimals, Balances
        // Assuming max 8 coins
        if self.coins.is_empty() || self.balances.is_empty() || self.decimals.is_empty() {
            self.coins.clear();
            self.balances.clear();
            self.decimals.clear();

            for i in 0..8 {
                // Try uint256 first, then int128
                let coin = match pool.coins(U256::from(i)).block(block_number).call().await {
                    Ok(c) => c,
                    Err(_) => match pool_int.coins(i as i128).block(block_number).call().await {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::debug!(
                                pool = ?self.address,
                                index = i,
                                error = %e,
                                "Stopped fetching coins (likely end of list)"
                            );
                            break;
                        }
                    },
                };

                if coin == Address::ZERO {
                    break;
                }

                // Check for duplicates (some pools wrap around or return same coin for out-of-bounds index)
                if self.coins.contains(&coin) {
                    tracing::debug!(
                        pool = ?self.address,
                        coin = ?coin,
                        "Duplicate coin detected in init loop, stopping"
                    );
                    break;
                }
                self.coins.push(coin);

                // Balance
                let balance = match pool
                    .balances(U256::from(i))
                    .block(block_number)
                    .call()
                    .await
                {
                    Ok(b) => b,
                    Err(_) => pool_int
                        .balances(i as i128)
                        .block(block_number)
                        .call()
                        .await
                        .map_err(|e| {
                            tracing::error!(
                                pool = ?self.address,
                                coin_index = i,
                                error = %e,
                                "Failed to fetch balance"
                            );
                            AMMError::SyncError(self.address)
                        })?,
                };
                self.balances.push(balance);

                // Decimals
                let decimals = if coin == Address::repeat_byte(0xee) {
                    18
                } else {
                    let token = crate::core::IERC20::new(coin, provider.clone());
                    token
                        .decimals()
                        .block(block_number)
                        .call()
                        .await
                        .map_err(|e| {
                            tracing::error!(
                                pool = ?self.address,
                                coin = ?coin,
                                error = %e,
                                "Failed to fetch decimals"
                            );
                            AMMError::SyncError(self.address)
                        })?
                };
                self.decimals.push(decimals);
            }
        }

        self.n_coins = self.coins.len() as u8;
        if self.n_coins == 0 {
            return Err(AMMError::SyncError(self.address));
        }

        // 新版池子 (Vyper 0.3.x) 有 A_precise() 方法，返回 A * 100
        // 旧版池子 (Vyper 0.2.x) 没有此方法
        // 检测方法：尝试调用 A_precise()，如果成功且返回值是 A() * 100，则是新版
        if self.amp.is_none() || self.amp == Some(U256::ZERO) {
            if let Ok(amp) = pool.A().block(block_number).call().await {
                self.amp = Some(amp);
            }
        }
        if let Some(amp) = self.amp {
            // 尝试调用 A_precise 检测版本
            if let Ok(amp_precise) = pool.A_precise().block(block_number).call().await {
                // 新版池子: A_precise() = A() * 100
                if amp_precise == amp * U256::from(100) {
                    self.uses_a_precision = true;
                    tracing::debug!(
                        pool = ?self.address,
                        "Detected new version pool (uses A_PRECISION=100)"
                    );
                }
            }
        }
        if let Ok(fee) = pool.fee().block(block_number).call().await {
            self.fee = fee;
        }
        if let Ok(admin_fee) = pool.admin_fee().block(block_number).call().await {
            self.admin_fee = admin_fee;
        }

        // === Initialization classification pipeline ===
        //
        // Keep the ordering here stable unless the whole detection design is revisited:
        //
        // 1. Family classification
        //    Decide whether the pool behaves like StableSwap or CryptoSwap from on-chain
        //    capabilities instead of trusting the constructor hint.
        //
        // 2. Underlying/meta topology detection
        //    First collect any directly exposed underlying coins, then try to materialize
        //    meta-pool topology (base pool address, LP token, expanded underlying space,
        //    local base-pool view) via the ordered fallback chain in `detect_meta_topology()`.
        //
        // 3. Subtype/supportability validation
        //    Stable pools are further classified into Plain / Lending / Meta, and any pool
        //    that looks like a MetaPool but cannot be simulated locally must fail closed.
        //
        // This ordering matters.  For example, the Ethereum old-factory StableMeta fallback
        // intentionally runs only after the family is known to be StableSwap.
        let detected_family = self
            .classify_pool_family::<N, _>(block_number, provider.clone())
            .await?;
        self.pool_type = match detected_family.family {
            CurveLegacyDetectedFamily::StableSwap => CurveLegacyPoolType::StableSwap,
            CurveLegacyDetectedFamily::CryptoSwap => CurveLegacyPoolType::CryptoSwap,
        };
        if let Some(cached_crypto) = detected_family.cached_crypto {
            self.d = Some(cached_crypto.d);
            self.gamma = Some(cached_crypto.gamma);
            self.mid_fee = Some(cached_crypto.mid_fee);
            self.out_fee = Some(cached_crypto.out_fee);
            self.fee_gamma = Some(cached_crypto.fee_gamma);
        }

        // === Meta / Underlying Detection ===
        self.load_underlying_coin_probes::<N, _>(block_number, provider.clone())
            .await;
        if let Some((topology, base_pool_state)) = self
            .detect_meta_topology::<N, _>(block_number, provider.clone())
            .await?
        {
            self.apply_meta_topology_state::<N, _>(
                topology,
                base_pool_state,
                block_number,
                provider.clone(),
            )
            .await?;
        }

        // === CryptoSwap Meta Pool 校验 ===
        // CryptoSwap meta pool 需要 zap_address 且链上验证通过。
        // 新版 zap (Arbitrum 等) 暴露 pool() → 应返回 meta pool 自身。
        // 旧版 zap (Ethereum mainnet 旧工厂) 暴露 base_pool() → 应返回 base pool，
        // 需与 meta detection 阶段设置的 base_pool_address 一致。
        if self.pool_type == CurveLegacyPoolType::CryptoSwap && self.is_meta_pool() {
            let zap = match self.zap_address {
                Some(z) if z != Address::ZERO => z,
                _ => {
                    return Err(AMMError::Msg(format!(
                        "CryptoSwap meta pool {:?} requires zap_address; set before sync()",
                        self.address
                    )));
                }
            };
            let probe = ICurveMetaZapProbe::new(zap, provider.clone());

            // Try pool() first (newer zaps, returns meta pool)
            if let Some(reported_pool) = probe
                .pool()
                .block(block_number)
                .call()
                .await
                .ok()
                .filter(|a| *a != Address::ZERO)
            {
                if reported_pool != self.address {
                    return Err(AMMError::Msg(format!(
                        "zap {:?} pool() returned {:?}, expected {:?}",
                        zap, reported_pool, self.address
                    )));
                }
            } else {
                // Fall back to base_pool() (older zaps, returns base pool)
                let reported_base =
                    probe
                        .base_pool()
                        .block(block_number)
                        .call()
                        .await
                        .map_err(|e| {
                            AMMError::Msg(format!(
                            "zap {:?}: both pool() and base_pool() probes failed for pool {:?}: {}",
                            zap, self.address, e
                        ))
                        })?;
                let expected_base = self.base_pool_address.ok_or_else(|| {
                    AMMError::Msg(format!(
                        "zap {:?} base_pool() returned {:?} but base_pool_address not set",
                        zap, reported_base
                    ))
                })?;
                if reported_base != expected_base {
                    return Err(AMMError::Msg(format!(
                        "zap {:?} base_pool() returned {:?}, expected {:?}",
                        zap, reported_base, expected_base
                    )));
                }
            }
            tracing::debug!(
                pool = ?self.address,
                zap = ?zap,
                "CryptoSwap meta pool zap_address verified on-chain"
            );
        }

        // === Subtype / Supportability Detection ===
        if self.pool_type == CurveLegacyPoolType::StableSwap {
            self.classify_stable_subtype();
        }
        self.validate_supported_topology()?;

        let total_supply_contract =
            ICurveLegacyTotalSupplyUpdate::new(self.address, provider.clone());
        if let Ok(ts) = total_supply_contract
            .totalSupply()
            .block(block_number)
            .call()
            .await
        {
            self.total_supply = Some(ts);
        } else if let Ok(lp_addr) = ICurveLegacyPoolMetaProbe::new(self.address, provider.clone())
            .lp_token()
            .block(block_number)
            .call()
            .await
        {
            let lp_contract = ICurveLegacyTotalSupplyUpdate::new(lp_addr, provider.clone());
            if let Ok(ts) = lp_contract.totalSupply().block(block_number).call().await {
                self.total_supply = Some(ts);
            }
        }

        // Some Legacy pools (Lending, Metapools, Factory Plain Pools, etc.) use custom rates.
        // We try different stored_rates signatures in order of preference:
        // 1. stored_rates() -> uint256[2] (Factory Plain Pool Vyper 0.3.7+)
        // 2. stored_rates(uint256) -> uint256 (Lending pools)
        // 3. rates(int128) -> uint256 (Metapools)
        // If none works, we keep the default rates (calculated from decimals).
        let mut custom_rates = Vec::new();

        // 1. Try stored_rates() -> uint256[2] first (Factory Plain Pools with LST)
        let pool_stored_rates_array =
            ICurveLegacyPoolStoredRatesArrayProbe::new(self.address, provider.clone());
        if let Ok(rates_array) = pool_stored_rates_array
            .stored_rates()
            .block(block_number)
            .call()
            .await
        {
            tracing::debug!(pool = ?self.address, rates = ?rates_array, "Got rates from stored_rates() array");
            custom_rates = rates_array
                .into_iter()
                .take(self.n_coins as usize)
                .collect();
        }

        // 2. If stored_rates() array failed, try stored_rates(uint256) (Lending pools)
        if custom_rates.is_empty() {
            if pool
                .stored_rates(U256::ZERO)
                .block(block_number)
                .call()
                .await
                .is_ok()
            {
                for i in 0..self.n_coins {
                    if let Ok(r) = pool
                        .stored_rates(U256::from(i))
                        .block(block_number)
                        .call()
                        .await
                    {
                        custom_rates.push(r);
                    }
                }
            }
        }

        // 3. If stored_rates failed or incomplete, try rates(int128) (Metapools)
        if custom_rates.len() != self.n_coins as usize {
            custom_rates.clear();
            let pool_rates = ICurveLegacyPoolRatesProbe::new(self.address, provider.clone());
            if pool_rates.rates(0).block(block_number).call().await.is_ok() {
                for i in 0..self.n_coins {
                    if let Ok(r) = pool_rates.rates(i as i128).block(block_number).call().await {
                        custom_rates.push(r);
                    }
                }
            }
        }

        // If custom rates found, use them
        if custom_rates.len() == self.n_coins as usize {
            tracing::debug!(pool = ?self.address, rates = ?custom_rates, "Using custom rates for pool");
            self.rates = custom_rates;
        }

        // 4. Fetch Crypto Params if applicable
        // CryptoSwap 池必须成功获取 d, gamma, mid_fee, out_fee, fee_gamma
        // 这些参数缺失会导致 simulate_cryptoswap 中 divide by zero
        if self.pool_type == CryptoSwap {
            // D 值 - 必须成功获取
            if self.d.is_none() {
                match pool.D().block(block_number).call().await {
                    Ok(d) => {
                        self.d = Some(d);
                    }
                    Err(e) => {
                        tracing::error!(
                            pool = ?self.address,
                            error = %e,
                            "CryptoSwap pool failed to fetch D(), cannot initialize"
                        );
                        return Err(AMMError::Msg(format!(
                            "CryptoSwap pool {:?} failed to fetch D(): {}",
                            self.address, e
                        )));
                    }
                }
            }
            if self.d == Some(U256::ZERO) {
                tracing::warn!(
                    pool = ?self.address,
                    "CryptoSwap pool D() returned zero, pool may be empty or invalid"
                );
            }

            // gamma 值 - 必须成功获取
            if self.gamma.is_none() {
                match pool.gamma().block(block_number).call().await {
                    Ok(gamma) => {
                        self.gamma = Some(gamma);
                    }
                    Err(e) => {
                        tracing::error!(
                            pool = ?self.address,
                            error = %e,
                            "CryptoSwap pool failed to fetch gamma(), cannot initialize"
                        );
                        return Err(AMMError::Msg(format!(
                            "CryptoSwap pool {:?} failed to fetch gamma(): {}",
                            self.address, e
                        )));
                    }
                }
            }
            if self.gamma == Some(U256::ZERO) {
                tracing::error!(
                    pool = ?self.address,
                    "CryptoSwap pool gamma() returned zero, this will cause divide by zero"
                );
                return Err(AMMError::Msg(format!(
                    "CryptoSwap pool {:?} has gamma=0, cannot initialize",
                    self.address
                )));
            }

            // mid_fee - 必须成功获取
            if self.mid_fee.is_none() {
                match pool.mid_fee().block(block_number).call().await {
                    Ok(v) => self.mid_fee = Some(v),
                    Err(e) => {
                        tracing::error!(
                            pool = ?self.address,
                            error = %e,
                            "CryptoSwap pool failed to fetch mid_fee()"
                        );
                        return Err(AMMError::Msg(format!(
                            "CryptoSwap pool {:?} failed to fetch mid_fee(): {}",
                            self.address, e
                        )));
                    }
                }
            }

            // out_fee - 必须成功获取
            if self.out_fee.is_none() {
                match pool.out_fee().block(block_number).call().await {
                    Ok(v) => self.out_fee = Some(v),
                    Err(e) => {
                        tracing::error!(
                            pool = ?self.address,
                            error = %e,
                            "CryptoSwap pool failed to fetch out_fee()"
                        );
                        return Err(AMMError::Msg(format!(
                            "CryptoSwap pool {:?} failed to fetch out_fee(): {}",
                            self.address, e
                        )));
                    }
                }
            }

            // fee_gamma - 必须成功获取
            if self.fee_gamma.is_none() {
                match pool.fee_gamma().block(block_number).call().await {
                    Ok(v) => self.fee_gamma = Some(v),
                    Err(e) => {
                        tracing::error!(
                            pool = ?self.address,
                            error = %e,
                            "CryptoSwap pool failed to fetch fee_gamma()"
                        );
                        return Err(AMMError::Msg(format!(
                            "CryptoSwap pool {:?} failed to fetch fee_gamma(): {}",
                            self.address, e
                        )));
                    }
                }
            }

            // 以下参数可选，静默忽略错误
            if self.allowed_extra_profit.is_none() {
                if let Ok(v) = pool.allowed_extra_profit().block(block_number).call().await {
                    self.allowed_extra_profit = Some(v);
                }
            }
            if self.adjustment_step.is_none() {
                if let Ok(v) = pool.adjustment_step().block(block_number).call().await {
                    self.adjustment_step = Some(v);
                }
            }
            if self.ma_half_time.is_none() {
                if let Ok(v) = pool.ma_half_time().block(block_number).call().await {
                    self.ma_half_time = Some(v);
                }
            }

            // Fetch price_scale
            // CryptoSwap pools have different signatures:
            // - Two-coin pools: price_scale() returns single uint256
            // - Three-coin pools: price_scale(uint256 i) returns price at index i

            // Try price_scale() without arguments first (two-coin pools)
            if self.price_scale.is_none() {
                let pool_ps_no_args =
                    ICurveLegacyPoolPriceScaleNoArgs::new(self.address, provider.clone());
                if let Ok(ps) = pool_ps_no_args
                    .price_scale()
                    .block(block_number)
                    .call()
                    .await
                {
                    self.price_scale = Some(vec![ps]);
                    tracing::debug!(pool = ?self.address, ps = ?ps, "Got price_scale() (no args)");
                }
            }

            // If price_scale() didn't work, try price_scale(uint256) (three-coin pools like Tricrypto2)
            if self.price_scale.is_none() {
                let mut scales = Vec::new();
                for k in 0..self.n_coins.saturating_sub(1) {
                    if let Ok(ps) = pool
                        .price_scale(U256::from(k))
                        .block(block_number)
                        .call()
                        .await
                    {
                        scales.push(ps);
                    }
                }
                if !scales.is_empty() {
                    self.price_scale = Some(scales);
                }
            }
        }

        self.last_synced_block = block_number.as_u64().unwrap_or(0);
        self.update_spot_prices();
        self.batch_init_hints = None;
        Ok(self)
    }

    /// 异步更新池状态 - 使用 Multicall 批量刷新 CryptoSwap (D, balances, price_scale) 或 StableSwap (stored_rates, virtual_price)
    async fn update<N, P>(&mut self, provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut calls = Vec::new();

        // Crypto Indices
        let mut crypto_d_idx = None;
        let mut crypto_balance_indices = Vec::new();
        let mut crypto_scale_no_args_idx = None;
        let mut crypto_scale_with_args_indices = Vec::new();

        // Stable Indices
        let mut stable_balance_indices = Vec::new();
        let mut stable_rate_indices = Vec::new();
        let mut meta_vp_idx = None;

        let address = self.address;

        use alloy::sol_types::SolCall;

        // === Construct Calls ===

        // CryptoSwap: D, Balances, PriceScale
        if self.pool_type == CurveLegacyPoolType::CryptoSwap {
            // 1. D
            calls.push(Call3 {
                target: address,
                allowFailure: true,
                callData: ICurveLegacyCryptoSwapUpdate::DCall {}.abi_encode().into(),
            });
            crypto_d_idx = Some(calls.len() - 1);

            // 2. Balances
            for i in 0..self.n_coins {
                calls.push(Call3 {
                    target: address,
                    allowFailure: true,
                    callData: ICurveLegacyCryptoSwapUpdate::balancesCall { i: U256::from(i) }
                        .abi_encode()
                        .into(),
                });
                crypto_balance_indices.push(calls.len() - 1);
            }

            // 3. Price Scale - try both signatures
            // First: price_scale() without arguments (two-coin pools)
            calls.push(Call3 {
                target: address,
                allowFailure: true,
                callData: ICurveLegacyPoolPriceScaleNoArgs::price_scaleCall {}
                    .abi_encode()
                    .into(),
            });
            crypto_scale_no_args_idx = Some(calls.len() - 1);

            // Then: price_scale(uint256) with arguments (three-coin pools)
            let n_scales = self.n_coins.saturating_sub(1) as usize;
            for k in 0..n_scales {
                calls.push(Call3 {
                    target: address,
                    allowFailure: true,
                    callData: ICurveLegacyPoolPriceScaleWithArgs::price_scaleCall {
                        i: U256::from(k),
                    }
                    .abi_encode()
                    .into(),
                });
                crypto_scale_with_args_indices.push(calls.len() - 1);
            }
        }

        // StableSwap: Balances, Stored Rates, Virtual Price
        if self.pool_type == CurveLegacyPoolType::StableSwap {
            // Balances (All StableSwap pools have balances)
            for i in 0..self.n_coins {
                calls.push(Call3 {
                    target: address,
                    allowFailure: true,
                    callData: ICurveLegacyCryptoSwapUpdate::balancesCall { i: U256::from(i) }
                        .abi_encode()
                        .into(),
                });
                stable_balance_indices.push(calls.len() - 1);
            }

            // Lending Pool: stored_rates
            if self.stable_type == LegacyStableSwapType::Lending {
                for i in 0..self.n_coins {
                    calls.push(Call3 {
                        target: address,
                        allowFailure: true,
                        callData: ICurveLegacyLendingUpdate::stored_ratesCall { i: U256::from(i) }
                            .abi_encode()
                            .into(),
                    });
                    stable_rate_indices.push(calls.len() - 1);
                }
            }
            // Metapool: base_virtual_price
            if self.base_pool_address.is_some() {
                if let Some(base_pool_addr) = self.base_pool_address {
                    calls.push(Call3 {
                        target: base_pool_addr,
                        allowFailure: true,
                        callData: ICurveLegacyMetaUpdate::get_virtual_priceCall {}
                            .abi_encode()
                            .into(),
                    });
                    meta_vp_idx = Some(calls.len() - 1);
                }
            }
        }

        if calls.is_empty() {
            self.update_spot_prices();
            return Ok(());
        }

        // === Execute Multicall ===
        let multicall = IMulticall3::new(MULTICALL_ADDRESS, provider.clone());

        if let Ok(results_struct) = multicall.aggregate3(calls).call().await {
            let results = results_struct;

            // === Parse CryptoSwap Results ===
            if self.pool_type == CurveLegacyPoolType::CryptoSwap {
                // D
                if let Some(idx) = crypto_d_idx {
                    if let Some(res) = results.get(idx).filter(|r| r.success) {
                        if let Ok(d) =
                            ICurveLegacyCryptoSwapUpdate::DCall::abi_decode_returns(&res.returnData)
                        {
                            self.d = Some(d);
                        }
                    }
                }

                // Balances
                let mut new_balances = self.balances.clone();
                let mut balance_updated = false;
                for (i, &idx) in crypto_balance_indices.iter().enumerate() {
                    if let Some(res) = results.get(idx).filter(|r| r.success) {
                        if let Ok(b) =
                            ICurveLegacyCryptoSwapUpdate::balancesCall::abi_decode_returns(
                                &res.returnData,
                            )
                        {
                            if i < new_balances.len() && new_balances[i] != b {
                                new_balances[i] = b;
                                balance_updated = true;
                            }
                        }
                    }
                }
                if balance_updated {
                    self.balances = new_balances;
                }

                // Price Scale - try no-args version first, then with-args version.
                // Important: fallback decision must be based on this round's decode result,
                // not previous self.price_scale value, otherwise 3-coin pools can stop refreshing.
                let mut parsed_no_args_this_round = false;

                // First: price_scale() without arguments (two-coin pools)
                if let Some(idx) = crypto_scale_no_args_idx {
                    if let Some(res) = results
                        .get(idx)
                        .filter(|r| r.success && r.returnData.len() == 32)
                    {
                        if let Ok(ps) =
                            ICurveLegacyPoolPriceScaleNoArgs::price_scaleCall::abi_decode_returns(
                                &res.returnData,
                            )
                        {
                            self.price_scale = Some(vec![ps]);
                            parsed_no_args_this_round = true;
                            tracing::debug!(pool = ?self.address, ps = ?ps, "Updated price_scale (no args) from multicall");
                        }
                    }
                }

                // If no-args didn't decode in this round, try with-args version (three-coin pools)
                if !parsed_no_args_this_round {
                    let mut new_scales = Vec::new();
                    for &idx in &crypto_scale_with_args_indices {
                        if let Some(res) = results
                            .get(idx)
                            .filter(|r| r.success && r.returnData.len() == 32)
                        {
                            if let Ok(ps) = ICurveLegacyPoolPriceScaleWithArgs::price_scaleCall::abi_decode_returns(&res.returnData) {
                                new_scales.push(ps);
                            }
                        }
                    }
                    if !new_scales.is_empty() {
                        tracing::debug!(pool = ?self.address, scales = ?new_scales, "Updated price_scale (with args) from multicall");
                        self.price_scale = Some(new_scales);
                    }
                }
            }

            // === Parse StableSwap Results ===
            if self.pool_type == CurveLegacyPoolType::StableSwap {
                // Balances
                let mut new_balances = self.balances.clone();
                let mut balance_updated = false;
                for (i, &idx) in stable_balance_indices.iter().enumerate() {
                    if let Some(res) = results.get(idx).filter(|r| r.success) {
                        if let Ok(b) =
                            ICurveLegacyCryptoSwapUpdate::balancesCall::abi_decode_returns(
                                &res.returnData,
                            )
                        {
                            if i < new_balances.len() && new_balances[i] != b {
                                new_balances[i] = b;
                                balance_updated = true;
                            }
                        }
                    }
                }
                if balance_updated {
                    self.balances = new_balances;
                    tracing::debug!(pool = ?self.address, "StableSwap balances updated (multicall)");
                }

                // Stored Rates
                if !stable_rate_indices.is_empty() {
                    let mut new_rates = Vec::new();
                    for &idx in &stable_rate_indices {
                        if let Some(res) = results.get(idx).filter(|r| r.success) {
                            if let Ok(r) =
                                ICurveLegacyLendingUpdate::stored_ratesCall::abi_decode_returns(
                                    &res.returnData,
                                )
                            {
                                new_rates.push(r);
                            }
                        }
                    }
                    if new_rates.len() == self.n_coins as usize {
                        self.rates = new_rates;
                        tracing::debug!(pool = ?self.address, "Updated stored_rates (multicall)");
                    }
                }

                // Virtual Price
                if let Some(idx) = meta_vp_idx {
                    if let Some(res) = results.get(idx).filter(|r| r.success) {
                        if let Ok(vp) =
                            ICurveLegacyMetaUpdate::get_virtual_priceCall::abi_decode_returns(
                                &res.returnData,
                            )
                        {
                            self.base_virtual_price = Some(vp);
                            tracing::debug!(pool = ?self.address, vp = ?vp, "Updated base_virtual_price (multicall)");
                        }
                    }
                }
            }
        }

        self.update_spot_prices();
        Ok(())
    }
}

impl CurveLegacyPool {
    fn fatal_init_error(message: impl Into<String>) -> AMMError {
        AMMError::Msg(format!(
            "{}{}",
            CURVE_LEGACY_FATAL_INIT_PREFIX,
            message.into()
        ))
    }

    pub(crate) fn is_fatal_init_error(error: &AMMError) -> bool {
        match error {
            AMMError::Msg(message) => message.starts_with(CURVE_LEGACY_FATAL_INIT_PREFIX),
            _ => false,
        }
    }

    pub fn is_meta_pool(&self) -> bool {
        self.is_meta || self.base_pool_address.is_some()
    }

    pub fn routeable_tokens(&self) -> &[Address] {
        if self.is_meta_pool() && !self.underlying_coins.is_empty() {
            &self.underlying_coins
        } else {
            &self.coins
        }
    }

    pub fn direct_tokens(&self) -> &[Address] {
        &self.coins
    }

    pub fn underlying_tokens(&self) -> &[Address] {
        &self.underlying_coins
    }

    pub fn direct_token_index(&self, token: Address) -> Option<usize> {
        self.coins.iter().position(|&t| t == token)
    }

    pub fn underlying_token_index(&self, token: Address) -> Option<usize> {
        self.underlying_coins.iter().position(|&t| t == token)
    }

    pub fn token_decimals(&self, token: Address) -> Option<u8> {
        if let Some(i) = self.direct_token_index(token) {
            return self.decimals.get(i).copied();
        }

        let view = self.base_pool_view.as_ref()?;
        let i = view.token_index(token)?;
        view.decimals.get(i).copied()
    }

    pub fn build_base_view(&self) -> Option<Arc<CurveLegacyBaseView>> {
        if self.pool_type != CurveLegacyPoolType::StableSwap || self.is_meta_pool() {
            return None;
        }

        let total_supply = self.total_supply?;
        Some(Arc::new(CurveLegacyBaseView {
            address: self.address,
            last_synced_block: self.last_synced_block,
            pool_type: self.pool_type,
            stable_type: self.stable_type,
            n_coins: self.n_coins,
            coins: self.coins.clone(),
            balances: self.balances.clone(),
            decimals: self.decimals.clone(),
            rates: self.rates.clone(),
            amp: self.amp,
            uses_a_precision: self.uses_a_precision,
            fee: self.fee,
            admin_fee: self.admin_fee,
            total_supply,
        }))
    }

    fn batch_init_context(&self) -> Option<&CurveLegacyBatchInitContext> {
        self.batch_init_hints.as_ref().map(|hints| &hints.context)
    }

    fn batch_prefetch(&self) -> Option<&CurveLegacyBatchPrefetch> {
        self.batch_init_hints
            .as_ref()
            .and_then(|hints| hints.prefetch.as_ref())
    }

    fn apply_prefetched_common_fields(&mut self, prefetch: &CurveLegacyBatchPrefetch) {
        if !prefetch.has_common_fields() {
            return;
        }

        self.n_coins = prefetch.n_coins;
        self.coins = prefetch.coins.clone();
        self.balances = prefetch.balances.clone();
        self.decimals = prefetch.decimals.clone();

        if let Some(amp) = prefetch.amp.filter(|amp| *amp != U256::ZERO) {
            self.amp = Some(amp);
        }
        if let Some(fee) = prefetch.fee {
            self.fee = fee;
        }
        if let Some(admin_fee) = prefetch.admin_fee {
            self.admin_fee = admin_fee;
        }
        if prefetch.has_complete_rates() {
            self.rates = prefetch.rates.clone();
        }
        if prefetch.has_complete_crypto_params() {
            self.d = prefetch.d;
            self.gamma = prefetch.gamma;
            self.mid_fee = prefetch.mid_fee;
            self.out_fee = prefetch.out_fee;
            self.fee_gamma = prefetch.fee_gamma;
        }
        if let Some(v) = prefetch.allowed_extra_profit {
            self.allowed_extra_profit = Some(v);
        }
        if let Some(v) = prefetch.adjustment_step {
            self.adjustment_step = Some(v);
        }
        if let Some(v) = prefetch.ma_half_time {
            self.ma_half_time = Some(v);
        }
        if let Some(price_scale) = prefetch.price_scale.as_ref().filter(|v| !v.is_empty()) {
            self.price_scale = Some(price_scale.clone());
        }
    }

    fn seed_curve_legacy_pool_from_batch_context(
        &self,
        address: Address,
        pool_type: CurveLegacyPoolType,
    ) -> Self {
        let mut pool = CurveLegacyPool::new(address, pool_type);
        if let Some(context) = self.batch_init_context().cloned() {
            let prefetch = context.get_prefetch(address);
            pool.batch_init_hints = Some(CurveLegacyBatchInitHints { context, prefetch });
        }
        pool
    }

    fn should_try_stable_meta_registry_fallback(&self) -> bool {
        if self.pool_type != CurveLegacyPoolType::StableSwap || self.is_meta_pool() {
            return false;
        }

        let Some(&last_coin) = self.coins.last() else {
            return false;
        };
        if last_coin == Address::ZERO || last_coin == self.address {
            return false;
        }

        self.underlying_coins.is_empty()
            || (self.underlying_coins.len() == self.coins.len()
                && self.underlying_coins == self.coins)
    }

    /// Determine whether the pool should be treated as Legacy StableSwap or Legacy CryptoSwap.
    ///
    /// We intentionally do *not* trust the constructor's `pool_type` hint here because
    /// registry/factory discovery paths can feed mixed or stale classifications.
    ///
    /// Current rule:
    /// - all 5 crypto capabilities present => CryptoSwap
    /// - any partial crypto capability set => fatal init error (fail closed)
    /// - otherwise, if `A()` exists => StableSwap
    ///
    /// The fail-closed branch is deliberate: a half-detected CryptoSwap is more dangerous than
    /// a skipped pool because local quote math would run with an incoherent parameter set.
    async fn classify_pool_family<N, P>(
        &self,
        block_number: BlockId,
        provider: P,
    ) -> Result<CurveLegacyFamilyClassification, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if let Some(prefetch) = self.batch_prefetch() {
            if prefetch.has_complete_crypto_params() {
                return Ok(CurveLegacyFamilyClassification {
                    family: CurveLegacyDetectedFamily::CryptoSwap,
                    cached_crypto: Some(CurveLegacyCachedCryptoParams {
                        d: prefetch.d.expect("prefetch checked"),
                        gamma: prefetch.gamma.expect("prefetch checked"),
                        mid_fee: prefetch.mid_fee.expect("prefetch checked"),
                        out_fee: prefetch.out_fee.expect("prefetch checked"),
                        fee_gamma: prefetch.fee_gamma.expect("prefetch checked"),
                    }),
                });
            }
        }

        let pool = ICurveLegacyInitPool::new(self.address, provider);
        let gamma = pool.gamma().block(block_number).call().await.ok();
        let d = pool.D().block(block_number).call().await.ok();
        let mid_fee = pool.mid_fee().block(block_number).call().await.ok();
        let out_fee = pool.out_fee().block(block_number).call().await.ok();
        let fee_gamma = pool.fee_gamma().block(block_number).call().await.ok();

        let crypto_capability_count = [
            gamma.is_some(),
            d.is_some(),
            mid_fee.is_some(),
            out_fee.is_some(),
            fee_gamma.is_some(),
        ]
        .into_iter()
        .filter(|supported| *supported)
        .count();

        if crypto_capability_count == 5 {
            return Ok(CurveLegacyFamilyClassification {
                family: CurveLegacyDetectedFamily::CryptoSwap,
                cached_crypto: Some(CurveLegacyCachedCryptoParams {
                    d: d.expect("count checked"),
                    gamma: gamma.expect("count checked"),
                    mid_fee: mid_fee.expect("count checked"),
                    out_fee: out_fee.expect("count checked"),
                    fee_gamma: fee_gamma.expect("count checked"),
                }),
            });
        }

        if crypto_capability_count > 0 {
            return Err(Self::fatal_init_error(format!(
                "pool {:?} exposes an ambiguous crypto capability set (gamma={}, D={}, mid_fee={}, out_fee={}, fee_gamma={})",
                self.address,
                gamma.is_some(),
                d.is_some(),
                mid_fee.is_some(),
                out_fee.is_some(),
                fee_gamma.is_some(),
            )));
        }

        if self.amp.is_some() {
            return Ok(CurveLegacyFamilyClassification {
                family: CurveLegacyDetectedFamily::StableSwap,
                cached_crypto: None,
            });
        }

        Err(Self::fatal_init_error(format!(
            "pool {:?} could not be classified as StableSwap or CryptoSwap from on-chain capabilities",
            self.address
        )))
    }

    async fn load_underlying_coin_probes<N, P>(&mut self, block_number: BlockId, provider: P)
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let pool_lending = ICurveLegacyPoolUnderlyingProbe::new(self.address, provider.clone());
        let pool_lending_int =
            ICurveLegacyPoolUnderlyingInt128Probe::new(self.address, provider.clone());

        let mut detected_underlying = Vec::new();
        for i in 0..8 {
            let u_coin = match pool_lending
                .underlying_coins(U256::from(i))
                .block(block_number)
                .call()
                .await
            {
                Ok(c) => c,
                Err(_) => match pool_lending_int
                    .underlying_coins(i as i128)
                    .block(block_number)
                    .call()
                    .await
                {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };

            if u_coin == Address::ZERO || detected_underlying.contains(&u_coin) {
                break;
            }
            detected_underlying.push(u_coin);
        }

        if !detected_underlying.is_empty() {
            self.underlying_coins = detected_underlying;
        }
    }

    fn classify_stable_subtype(&mut self) {
        if self.is_meta_pool() {
            self.stable_type = LegacyStableSwapType::Meta;
        } else if !self.underlying_coins.is_empty()
            && (self.underlying_coins.len() != self.coins.len()
                || self.underlying_coins != self.coins)
        {
            self.stable_type = LegacyStableSwapType::Lending;
        } else {
            self.stable_type = LegacyStableSwapType::Plain;
        }
    }

    fn validate_supported_topology(&self) -> Result<(), AMMError> {
        if !self.is_meta_pool() {
            return Ok(());
        }

        if self.base_pool_address.is_none()
            || self.base_lp_token.is_none()
            || self.base_token_index.is_none()
        {
            return Err(Self::fatal_init_error(format!(
                "meta pool {:?} is missing base-pool topology fields",
                self.address
            )));
        }

        if self.underlying_coins.len() <= self.coins.len() {
            return Err(Self::fatal_init_error(format!(
                "meta pool {:?} failed to materialize expanded underlying coins",
                self.address
            )));
        }

        let Some(base_view) = self.base_pool_view.as_ref() else {
            return Err(Self::fatal_init_error(format!(
                "meta pool {:?} is unsupported for local simulation because its base pool view could not be materialized as a StableSwap snapshot",
                self.address
            )));
        };

        if base_view.pool_type != CurveLegacyPoolType::StableSwap {
            return Err(Self::fatal_init_error(format!(
                "meta pool {:?} resolved to non-StableSwap base pool {:?}, which CurveLegacy local simulation does not support",
                self.address, base_view.address
            )));
        }

        Ok(())
    }

    async fn probe_base_pool_address<N, P>(
        &self,
        block_number: BlockId,
        provider: P,
    ) -> Option<Address>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let pool_meta = ICurveLegacyPoolMetaProbe::new(self.address, provider);
        pool_meta
            .base_pool()
            .block(block_number)
            .call()
            .await
            .ok()
            .filter(|addr| *addr != Address::ZERO)
    }

    /// Probe a Curve LP token to discover its base pool address.
    ///
    /// Old-factory Curve meta pools store the base LP token (not the pool) as the
    /// last coin.  Curve LP tokens expose `minter()` → the pool contract that mints
    /// them (a.k.a. the base pool).  We identify the token as a Curve LP via
    /// `get_virtual_price()` (present on newer Vyper LP tokens) or fall back to
    /// trying `minter()` directly for older Vyper versions.
    ///
    /// Returns `None` when the address is not a recognisable Curve LP token.
    async fn probe_lp_token_minter<N, P>(
        lp_token: Address,
        block_number: BlockId,
        provider: P,
    ) -> Option<Address>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        // Path 1: newer Vyper LP tokens have get_virtual_price()
        {
            let probe = ICurveLegacyPoolMetaProbe::new(lp_token, provider.clone());
            if probe
                .get_virtual_price()
                .block(block_number)
                .call()
                .await
                .is_ok()
            {
                let minter_probe = ICurveLpTokenMinterProbe::new(lp_token, provider.clone());
                if let Ok(addr) = minter_probe.minter().block(block_number).call().await {
                    if addr != Address::ZERO {
                        return Some(addr);
                    }
                }
            }
        }

        // Path 2: older Vyper LP tokens — try minter() directly.
        {
            let minter_probe = ICurveLpTokenMinterProbe::new(lp_token, provider);
            if let Ok(addr) = minter_probe.minter().block(block_number).call().await {
                if addr != Address::ZERO {
                    return Some(addr);
                }
            }
        }

        None
    }

    /// Ethereum old-factory StableMeta fallback.
    ///
    /// This path exists for the oldest StableMeta pools whose pool contracts do not expose
    /// modern `base_pool()` / `underlying_coins()` probes and whose last coin is an LP token
    /// rather than a base-pool contract.
    ///
    /// Important maintenance rules:
    /// - Only enabled on Ethereum mainnet.
    /// - This is a fail-fast path once entered: AddressProvider / Registry resolution errors
    ///   are treated as fatal init errors rather than silently downgrading the pool to plain.
    /// - The hardcoded AddressProvider is the canonical Curve bootstrap entry used only to
    ///   discover the main registry for this fallback case.
    async fn detect_stable_meta_via_registry_fallback<N, P>(
        &self,
        block_number: BlockId,
        provider: P,
    ) -> Result<Option<MetaTopology>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let Some(base_token_index) = self.coins.len().checked_sub(1) else {
            return Ok(None);
        };

        let chain_id = if let Some(context) = self.batch_init_context() {
            context.chain_id.ok_or_else(|| {
                Self::fatal_init_error(format!(
                    "pool {:?}: batch init context missing chain id before StableMeta registry fallback",
                    self.address
                ))
            })?
        } else {
            provider.get_chain_id().await.map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: failed to read chain id before StableMeta registry fallback: {}",
                    self.address, e
                ))
            })?
        };
        if chain_id != ETHEREUM_CHAIN_ID {
            return Ok(None);
        }

        let base_lp_token = self.coins[base_token_index];
        if base_lp_token == Address::ZERO || base_lp_token == self.address {
            return Ok(None);
        }

        let registry_addr = if let Some(context) = self.batch_init_context() {
            let registry_result = context
                .ethereum_main_registry
                .get_or_init(|| async {
                    let address_provider =
                        ICurveAddressProviderProbe::new(CURVE_ADDRESS_PROVIDER, provider.clone());
                    address_provider
                        .get_registry()
                        .block(block_number)
                        .call()
                        .await
                        .map_err(|e| e.to_string())
                })
                .await;
            match registry_result {
                Ok(addr) => *addr,
                Err(err) => {
                    return Err(Self::fatal_init_error(format!(
                        "pool {:?}: Curve AddressProvider {:?} get_registry() failed during StableMeta fallback: {}",
                        self.address, CURVE_ADDRESS_PROVIDER, err
                    )));
                }
            }
        } else {
            let address_provider =
                ICurveAddressProviderProbe::new(CURVE_ADDRESS_PROVIDER, provider.clone());
            address_provider
                .get_registry()
                .block(block_number)
                .call()
                .await
                .map_err(|e| {
                    Self::fatal_init_error(format!(
                        "pool {:?}: Curve AddressProvider {:?} get_registry() failed during StableMeta fallback: {}",
                        self.address, CURVE_ADDRESS_PROVIDER, e
                    ))
                })?
        };
        if registry_addr == Address::ZERO {
            return Err(Self::fatal_init_error(format!(
                "pool {:?}: Curve AddressProvider {:?} returned zero registry during StableMeta fallback",
                self.address, CURVE_ADDRESS_PROVIDER
            )));
        }

        let registry = ICurveMainRegistryMetaProbe::new(registry_addr, provider.clone());
        let is_meta = registry
            .is_meta(self.address)
            .block(block_number)
            .call()
            .await
            .map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: registry {:?} is_meta() probe failed during StableMeta fallback: {}",
                    self.address, registry_addr, e
                ))
            })?;
        if !is_meta {
            return Ok(None);
        }

        let n_coins = registry
            .get_n_coins(self.address)
            .block(block_number)
            .call()
            .await
            .map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: registry {:?} get_n_coins() failed: {}",
                    self.address, registry_addr, e
                ))
            })?;
        let wrapped_n = n_coins[0].to::<usize>();
        let underlying_n = n_coins[1].to::<usize>();
        if wrapped_n != self.coins.len() || underlying_n <= wrapped_n {
            return Err(Self::fatal_init_error(format!(
                "pool {:?}: registry fallback returned invalid coin counts wrapped={} underlying={} local_wrapped={}",
                self.address, wrapped_n, underlying_n, self.coins.len()
            )));
        }

        let underlying_raw = registry
            .get_underlying_coins(self.address)
            .block(block_number)
            .call()
            .await
            .map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: registry {:?} get_underlying_coins() failed: {}",
                    self.address, registry_addr, e
                ))
            })?;
        let underlying_coins: Vec<Address> = underlying_raw
            .into_iter()
            .take(underlying_n)
            .take_while(|coin| *coin != Address::ZERO)
            .collect();
        if underlying_coins.len() != underlying_n {
            return Err(Self::fatal_init_error(format!(
                "pool {:?}: registry fallback returned incomplete underlying coin list (expected {}, got {})",
                self.address, underlying_n, underlying_coins.len()
            )));
        }

        let base_pool_address = registry
            .get_pool_from_lp_token(base_lp_token)
            .block(block_number)
            .call()
            .await
            .map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: registry {:?} get_pool_from_lp_token({:?}) failed: {}",
                    self.address, registry_addr, base_lp_token, e
                ))
            })?;
        if base_pool_address == Address::ZERO {
            return Err(Self::fatal_init_error(format!(
                "pool {:?}: registry fallback could not resolve base pool from LP token {:?}",
                self.address, base_lp_token
            )));
        }

        let expected_lp_token = registry
            .get_lp_token(base_pool_address)
            .block(block_number)
            .call()
            .await
            .map_err(|e| {
                Self::fatal_init_error(format!(
                    "pool {:?}: registry {:?} get_lp_token({:?}) failed: {}",
                    self.address, registry_addr, base_pool_address, e
                ))
            })?;
        if expected_lp_token != Address::ZERO && expected_lp_token != base_lp_token {
            return Err(Self::fatal_init_error(format!(
                "pool {:?}: registry fallback LP mismatch, pool coin {:?} but base pool {:?} reports {:?}",
                self.address, base_lp_token, base_pool_address, expected_lp_token
            )));
        }

        Ok(Some(MetaTopology {
            source: MetaDetectionSource::RegistryFallback,
            base_pool_address,
            base_lp_token: Some(base_lp_token),
            base_token_index,
            underlying_coins: Some(underlying_coins),
        }))
    }

    async fn try_init_stable_base_pool_candidate<N, P>(
        candidate_pool: Self,
        block_number: BlockId,
        provider: P,
    ) -> Option<Self>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let candidate_result = Box::pin(candidate_pool.init(block_number, provider))
            .await
            .ok()?;

        if candidate_result.pool_type != CurveLegacyPoolType::StableSwap
            || candidate_result.n_coins == 0
            || candidate_result.coins.is_empty()
        {
            return None;
        }

        Some(candidate_result)
    }

    fn expand_underlying_with_base_pool(&mut self, base_idx: usize, base_pool_coins: &[Address]) {
        if !(self.underlying_coins.is_empty() || self.underlying_coins.len() <= self.coins.len()) {
            return;
        }
        if base_pool_coins.is_empty() {
            return;
        }

        let mut expanded =
            Vec::with_capacity(self.coins.len().saturating_sub(1) + base_pool_coins.len());
        for (idx, &coin) in self.coins.iter().enumerate() {
            if idx == base_idx {
                expanded.extend(base_pool_coins.iter().copied());
            } else {
                expanded.push(coin);
            }
        }
        self.underlying_coins = expanded;
    }

    async fn attach_base_pool_state<N, P>(
        &mut self,
        base_pool_addr: Address,
        base_token_index_hint: Option<usize>,
        base_lp_token_hint: Option<Address>,
        mut base_pool_state: Self,
        block_number: BlockId,
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let base_pool_contract = ICurveLegacyPoolMetaProbe::new(base_pool_addr, provider.clone());
        if let Ok(vp) = base_pool_contract
            .get_virtual_price()
            .block(block_number)
            .call()
            .await
        {
            self.base_virtual_price = Some(vp);
        } else {
            tracing::warn!(
                pool = ?self.address,
                base_pool = ?base_pool_addr,
                "Failed to fetch base pool virtual price"
            );
        }

        let probed_lp_token = base_pool_contract
            .lp_token()
            .block(block_number)
            .call()
            .await
            .ok()
            .filter(|lp| *lp != Address::ZERO);

        let resolved_base_lp_token = base_lp_token_hint.or(probed_lp_token);
        self.base_pool_address = Some(base_pool_addr);
        self.base_lp_token = resolved_base_lp_token;
        self.base_token_index = base_token_index_hint
            .or_else(|| self.coins.iter().position(|&c| c == base_pool_addr))
            .or_else(|| {
                self.base_lp_token
                    .and_then(|lp| self.coins.iter().position(|&c| c == lp))
            })
            .or_else(|| self.coins.len().checked_sub(1));
        if self.base_lp_token.is_none() {
            self.base_lp_token = self.base_token_index.map(|idx| self.coins[idx]);
        }

        if base_pool_state.total_supply.is_none() {
            if let Some(lp_token) = self.base_lp_token {
                let lp_contract = ICurveLegacyTotalSupplyUpdate::new(lp_token, provider.clone());
                if let Ok(total_supply) = lp_contract.totalSupply().block(block_number).call().await
                {
                    base_pool_state.total_supply = Some(total_supply);
                }
            }
        }

        self.base_n_coins = base_pool_state.n_coins;
        base_pool_state.base_pool_view = None;
        let base_pool_coins = base_pool_state.coins.clone();
        self.base_pool_view = base_pool_state.build_base_view();
        if let Some(base_idx) = self.base_token_index {
            self.expand_underlying_with_base_pool(base_idx, &base_pool_coins);
        }
        self.is_meta = true;

        Ok(())
    }

    /// Detect whether this pool is a MetaPool and, if so, materialize the base-pool topology.
    ///
    /// Ordered detection chain:
    /// 1. `base_pool()` on the pool itself
    /// 2. last coin is directly a base-pool contract
    /// 3. last coin is a Curve LP token, resolve base pool via `minter()`
    /// 4. Ethereum-only StableMeta registry fallback
    ///
    /// The order is intentional:
    /// - newer explicit probes are cheaper and less ambiguous;
    /// - the LP-token path is needed for old factory pools;
    /// - the registry fallback is the most special-case path and should remain last.
    ///
    /// Returned `MetaTopology` contains only detection output; attaching it to the live pool
    /// state is handled separately by `apply_meta_topology_state()`.
    async fn detect_meta_topology<N, P>(
        &self,
        block_number: BlockId,
        provider: P,
    ) -> Result<Option<(MetaTopology, Self)>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if let Some(base_pool_addr) = self
            .probe_base_pool_address::<N, _>(block_number, provider.clone())
            .await
        {
            let base_pool_state = Box::pin(
                self.seed_curve_legacy_pool_from_batch_context(
                    base_pool_addr,
                    CurveLegacyPoolType::StableSwap,
                )
                .init(block_number, provider.clone()),
            )
            .await?;
            return Ok(Some((
                MetaTopology {
                    source: MetaDetectionSource::DirectBasePoolMethod,
                    base_pool_address: base_pool_addr,
                    base_lp_token: None,
                    base_token_index: self.coins.len().saturating_sub(1),
                    underlying_coins: None,
                },
                base_pool_state,
            )));
        }

        let Some(base_token_index) = self.coins.len().checked_sub(1) else {
            return Ok(None);
        };
        let candidate_addr = self.coins[base_token_index];
        if candidate_addr == Address::ZERO || candidate_addr == self.address {
            return Ok(None);
        }

        if let Some(candidate_pool) = Self::try_init_stable_base_pool_candidate::<N, _>(
            self.seed_curve_legacy_pool_from_batch_context(
                candidate_addr,
                CurveLegacyPoolType::StableSwap,
            ),
            block_number,
            provider.clone(),
        )
        .await
        {
            return Ok(Some((
                MetaTopology {
                    source: MetaDetectionSource::LastCoinIsBasePool,
                    base_pool_address: candidate_addr,
                    base_lp_token: Some(candidate_addr),
                    base_token_index,
                    underlying_coins: None,
                },
                candidate_pool,
            )));
        }

        if let Some(base_pool_addr) =
            Self::probe_lp_token_minter::<N, _>(candidate_addr, block_number, provider.clone())
                .await
        {
            let base_pool_state = Box::pin(
                self.seed_curve_legacy_pool_from_batch_context(
                    base_pool_addr,
                    CurveLegacyPoolType::StableSwap,
                )
                .init(block_number, provider.clone()),
            )
            .await?;
            return Ok(Some((
                MetaTopology {
                    source: MetaDetectionSource::LpTokenMinter,
                    base_pool_address: base_pool_addr,
                    base_lp_token: Some(candidate_addr),
                    base_token_index,
                    underlying_coins: None,
                },
                base_pool_state,
            )));
        }

        if self.should_try_stable_meta_registry_fallback() {
            if let Some(topology) = self
                .detect_stable_meta_via_registry_fallback::<N, _>(block_number, provider.clone())
                .await?
            {
                let base_pool_state = Box::pin(
                    self.seed_curve_legacy_pool_from_batch_context(
                        topology.base_pool_address,
                        CurveLegacyPoolType::StableSwap,
                    )
                    .init(block_number, provider.clone()),
                )
                .await?;
                return Ok(Some((topology, base_pool_state)));
            }
        }

        Ok(None)
    }

    async fn apply_meta_topology_state<N, P>(
        &mut self,
        topology: MetaTopology,
        base_pool_state: Self,
        block_number: BlockId,
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        tracing::debug!(
            pool = ?self.address,
            source = ?topology.source,
            base_pool = ?topology.base_pool_address,
            base_lp_token = ?topology.base_lp_token,
            base_token_index = topology.base_token_index,
            "Applying detected Curve Legacy meta topology"
        );

        self.attach_base_pool_state::<N, _>(
            topology.base_pool_address,
            Some(topology.base_token_index),
            topology.base_lp_token,
            base_pool_state,
            block_number,
            provider,
        )
        .await?;

        if let Some(underlying_coins) = topology.underlying_coins {
            self.underlying_coins = underlying_coins;
        }

        Ok(())
    }

    pub fn simulate_direct_swap(
        &self,
        i: usize,
        j: usize,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        match self.pool_type {
            StableSwap => self.simulate_stableswap(i, j, amount_in),
            CryptoSwap => self.simulate_cryptoswap(i, j, amount_in),
        }
    }

    pub fn resolve_swap_route(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Option<CurveLegacySwapRoute> {
        if let (Some(i), Some(j)) = (
            self.direct_token_index(base_token),
            self.direct_token_index(quote_token),
        ) {
            return Some(CurveLegacySwapRoute::Direct { i, j });
        }

        let base_view = self.base_pool_view.as_ref()?;
        let base_i = base_view.token_index(base_token);
        let base_j = base_view.token_index(quote_token);

        if let (Some(i), Some(j)) = (base_i, base_j) {
            return Some(CurveLegacySwapRoute::BaseToBase { i, j });
        }

        if let (Some(meta_i), Some(base_j)) = (self.direct_token_index(base_token), base_j) {
            if Some(meta_i) != self.base_token_index {
                return Some(CurveLegacySwapRoute::MetaToBase { meta_i, base_j });
            }
        }

        if let (Some(base_i), Some(meta_j)) = (base_i, self.direct_token_index(quote_token)) {
            if Some(meta_j) != self.base_token_index {
                return Some(CurveLegacySwapRoute::BaseToMeta { base_i, meta_j });
            }
        }

        None
    }

    fn simulate_swap_exact_out_via_search(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }

        let in_decimals = self.decimals(base_token);
        if in_decimals == 0 {
            return Err(AMMError::TokenNotFound(base_token));
        }

        let mut low = U256::ZERO;
        let mut high = U256::from(10).pow(U256::from(in_decimals));

        for _ in 0..32 {
            let out = self.simulate_swap(base_token, quote_token, high)?;
            if out >= amount_out {
                break;
            }
            high = high.saturating_mul(U256::from(2));
        }

        for _ in 0..192 {
            if low >= high {
                break;
            }
            let mid = (low + high) / U256::from(2);
            let out = self.simulate_swap(base_token, quote_token, mid)?;
            if out >= amount_out {
                high = mid;
            } else {
                low = mid + U256::from(1);
            }
        }

        let final_out = self.simulate_swap(base_token, quote_token, high)?;
        if final_out < amount_out {
            return Err(AMMError::Msg(
                "Exact-out search failed to find sufficient input".into(),
            ));
        }

        Ok(high)
    }

    /// Update cached spot prices for all token pairs
    pub(crate) fn update_spot_prices(&mut self) {
        if self.routeable_tokens().len() < 2 {
            return;
        }

        // Skip if any balance is zero to avoid division by zero in math functions
        for (k, balance) in self.balances.iter().enumerate() {
            if *balance == U256::ZERO {
                tracing::debug!(
                    pool = ?self.address,
                    coin_index = k,
                    "Skipping spot price update: balance is zero"
                );
                return;
            }
        }

        let tokens = self.routeable_tokens().to_vec();
        for i in 0..tokens.len() {
            for j in 0..tokens.len() {
                if i == j {
                    continue;
                }
                let base = tokens[i];
                let quote = tokens[j];
                let Some(decimals_i) = self.token_decimals(base) else {
                    continue;
                };
                let Some(decimals_j) = self.token_decimals(quote) else {
                    continue;
                };
                let amount_in = U256::from(10).pow(U256::from(decimals_i));

                let amount_out_res = self.simulate_swap(base, quote, amount_in);

                if let Ok(amount_out) = amount_out_res {
                    let price = amount_out.to_string().parse::<f64>().unwrap_or(0.0)
                        / 10f64.powi(decimals_j as i32);
                    self.spot_prices.insert((base, quote), price);
                }
            }
        }
    }
    /// 获取用于计算 xp 的费率
    /// stored_rates (if available): 优先使用链上 stored_rates，适用于 Lending 池和有自定义 rate 的 Plain 池（如 LST）
    /// Plain: 10^(36-decimals)
    /// Meta: 10^(36-decimals) for others, but LP token uses virtual_price
    fn get_rates(&self) -> Result<Vec<U256>, AMMError> {
        let n = self.n_coins as usize;

        // 1. 优先使用 stored_rates（如果有）
        // 不仅是 Lending Pool，一些 Plain 池（如 ETHx/WETH）也使用 stored_rates 来表示 LST 的溢价
        if self.rates.len() == n {
            return Ok(self.rates.clone());
        }

        // 2. Metapool / Plain fallback
        // For Metapool, we need to substitute the rate for the LP token with virtual_price
        let mut rates = Vec::with_capacity(n);
        for i in 0..n {
            let mut rate = if self.decimals[i] > 18 {
                return Err(AMMError::Msg(format!("Decimals {} > 18", self.decimals[i])));
            } else {
                U256::from(10).pow(U256::from(36 - self.decimals[i] as u32))
            };

            // Metapool Special Handling
            if self.stable_type == LegacyStableSwapType::Meta {
                if let Some(lp_idx) = self.base_token_index {
                    if i == lp_idx {
                        if let Some(vp) = self.base_virtual_price {
                            // Rate for LP token = Virtual Price
                            // Assuming Virtual Price is 1e18 scaled.
                            // And assuming the LP token decimals usually 18.
                            // Standard rate is 1e18 (for 18 decimals).
                            // We replace it with VP.
                            rate = vp;
                        }
                    }
                }
            }

            rates.push(rate);
        }

        Ok(rates)
    }

    /// 模拟 Legacy StableSwap 交换
    pub fn simulate_stableswap(&self, i: usize, j: usize, dx: U256) -> Result<U256, AMMError> {
        let n = self.n_coins as usize;
        let amp = self.amp.ok_or(AMMError::Msg("Amp not set".into()))?;
        let precision = U256::from(10).pow(U256::from(18)); // 1e18

        // 1. 获取 Rates
        let rates = self.get_rates()?;
        // Guard: division by rate later
        if rates[i].is_zero() || rates[j].is_zero() {
            return Err(AMMError::Msg(
                "Zero rate detected in simulate_stableswap".into(),
            ));
        }

        // 2. 计算 xp (缩放后的余额)
        let mut xp: Vec<U256> = Vec::with_capacity(n);
        for (k, balance) in self.balances.iter().enumerate() {
            // xp = balance * rate / PRECISION
            let xp_k = balance * rates[k] / precision;
            xp.push(xp_k);
        }

        // 3. 缩放输入金额 dx
        // 合约: x = xp[i] + dx * rates[i] / PRECISION
        let dx_scaled = dx * rates[i] / precision;

        let fee = self.fee;

        // 4. 计算 dy_scaled (缩放域的输出，不含费用)
        let dy_scaled =
            math::stableswap::get_dy(&xp, amp, i, j, dx_scaled, fee, self.uses_a_precision)?;

        // 5. 在缩放域扣除费用 (与链上合约 get_dy 一致)
        // 合约: fee = self.fee * dy / FEE_DENOMINATOR
        let fee_denom = U256::from(10_000_000_000u64);
        let fee_scaled = self.fee * dy_scaled / fee_denom;
        let dy_after_fee_scaled = dy_scaled - fee_scaled;

        // 6. 反缩放到真实单位
        // 合约: return (dy - fee) * PRECISION / rates[j]
        let dy = dy_after_fee_scaled * precision / rates[j];

        Ok(dy)
    }

    /// 模拟 Legacy CryptoSwap (V2) 交换
    pub fn simulate_cryptoswap(&self, i: usize, j: usize, dx: U256) -> Result<U256, AMMError> {
        let n = self.n_coins as usize;
        let amp = self.amp.ok_or(AMMError::Msg("Amp not set".into()))?;
        let gamma = self.gamma.ok_or(AMMError::Msg("Gamma not set".into()))?;
        let d = self.d.ok_or(AMMError::Msg("D not set".into()))?;
        let price_scale = self
            .price_scale
            .as_ref()
            .ok_or(AMMError::Msg("Price scale not set".into()))?;

        // Check for zero price scale elements used in division
        for ps in price_scale {
            if ps.is_zero() {
                return Err(AMMError::Msg("Zero price scale detected".into()));
            }
        }

        // D 值范围检查 - 与 CurveNG 保持一致
        // 链上合约: assert _D > 10**17 - 1 and _D < 10**15 * 10**18 + 1
        let d_min = U256::from(10).pow(U256::from(17)); // 0.1 ETH
        let d_max = U256::from(10).pow(U256::from(33)); // 10^15 ETH
        if d < d_min {
            return Err(AMMError::Msg(format!(
                "Curve CryptoSwap: D value {} too small (min: {}). Pool has insufficient liquidity.",
                d, d_min
            )));
        }
        if d > d_max {
            return Err(AMMError::Msg(format!(
                "Curve CryptoSwap: D value {} exceeds maximum (max: {})",
                d, d_max
            )));
        }

        // Precisions
        let mut precisions = Vec::with_capacity(n);
        for dec in &self.decimals {
            if *dec > 18 {
                return Err(AMMError::Msg(format!(
                    "Decimals {} > 18 not supported",
                    dec
                )));
            }
            let prec = U256::from(10).pow(U256::from(18 - dec));
            if prec == U256::ZERO {
                return Err(AMMError::Msg("Precision is zero".into()));
            }
            precisions.push(prec);
        }

        let precision_const = U256::from(1_000_000_000_000_000_000u64);

        // 1. Calculate xp (scaled)
        let mut xp = Vec::with_capacity(n);
        xp.push(self.balances[0] * precisions[0]);
        for k in 1..n {
            xp.push(self.balances[k] * precisions[k] * price_scale[k - 1] / precision_const);
        }

        // 2. Scale DX
        let dx_scaled = if i == 0 {
            dx * precisions[0]
        } else {
            dx * precisions[i] * price_scale[i - 1] / precision_const
        };

        let mid_fee = self
            .mid_fee
            .ok_or(AMMError::Msg("Mid fee not set".into()))?;
        let out_fee = self
            .out_fee
            .ok_or(AMMError::Msg("Out fee not set".into()))?;
        let fee_gamma = self
            .fee_gamma
            .ok_or(AMMError::Msg("Fee gamma not set".into()))?;

        if n == 2 {
            return math::cryptoswap::get_dy_twocrypto_raw(
                &xp,
                amp,
                gamma,
                d,
                i,
                j,
                dx_scaled,
                mid_fee,
                out_fee,
                fee_gamma,
                precisions[j],
                price_scale[0],
            );
        }

        // 3. Call get_dy (Legacy 3-coin CryptoSwap)
        let dy_scaled = math::cryptoswap::get_dy(
            &xp,
            amp,
            gamma,
            d,
            i,
            j,
            dx_scaled,
            mid_fee,
            out_fee,
            fee_gamma,
            price_scale,
        )?;

        // 4. Downscale output: dy_scaled -> dy_raw
        let dy_raw = if j == 0 {
            dy_scaled / precisions[0]
        } else {
            dy_scaled * precision_const / (precisions[j] * price_scale[j - 1])
        };

        Ok(dy_raw)
    }

    /// Recalculate D and fee for CryptoSwap pools after balance update
    /// This should be called after sync_from_log updates balances
    pub fn recalculate_crypto_state(&mut self) -> Result<(), AMMError> {
        if self.pool_type != CryptoSwap {
            return Ok(());
        }

        let n = self.n_coins as usize;
        let amp = self.amp.ok_or(AMMError::Msg("Amp not set".into()))?;
        let gamma = self.gamma.ok_or(AMMError::Msg("Gamma not set".into()))?;
        let price_scale = self
            .price_scale
            .as_ref()
            .ok_or(AMMError::Msg("Price scale not set".into()))?
            .clone();

        // Dynamic fee parameters (should be set during init)
        let mid_fee = self
            .mid_fee
            .ok_or(AMMError::Msg("mid_fee not set".into()))?;
        let out_fee = self
            .out_fee
            .ok_or(AMMError::Msg("out_fee not set".into()))?;
        let fee_gamma = self
            .fee_gamma
            .ok_or(AMMError::Msg("fee_gamma not set".into()))?;

        // 1. Calculate xp (scaled balances)
        let mut precisions = Vec::with_capacity(n);
        for dec in &self.decimals {
            precisions.push(U256::from(10).pow(U256::from(18 - dec)));
        }

        let precision_const = U256::from(1_000_000_000_000_000_000u64);

        let mut xp = Vec::with_capacity(n);
        xp.push(self.balances[0] * precisions[0]);
        for k in 1..n {
            xp.push(self.balances[k] * precisions[k] * price_scale[k - 1] / precision_const);
        }

        // 2. Recalculate D using newton_d
        let new_d = math::cryptoswap::newton_d(amp, gamma, &xp)?;

        // D 值范围检查 - 确保新计算的 D 有效
        // 与 simulate_cryptoswap 中的检查保持一致
        let d_min = U256::from(10).pow(U256::from(17)); // 0.1 ETH
        if new_d < d_min {
            return Err(AMMError::Msg(format!(
                "recalculate_crypto_state: calculated D {} too small (min: {}). Pool may have insufficient liquidity after this event.",
                new_d, d_min
            )));
        }

        self.d = Some(new_d);

        // 3. Recalculate fee using fee_calc
        let new_fee = math::cryptoswap::fee_calc(&xp, new_d, mid_fee, out_fee, fee_gamma)?;
        self.fee = new_fee;

        Ok(())
    }
    /// StableSwap Exact-Out simulation (binary search on dx).
    /// Given a target output amount, find the minimal input amount required.
    pub fn simulate_stableswap_exact_out(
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
    /// Given a target output amount, find the minimal input amount required.
    pub fn simulate_cryptoswap_exact_out(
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

const CURVE_RATE_PRECISION: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const CURVE_FEE_DENOMINATOR: U256 = U256::from_limbs([10_000_000_000, 0, 0, 0]);

fn default_rates_from_decimals(decimals: &[u8]) -> Result<Vec<U256>, AMMError> {
    decimals
        .iter()
        .map(|&dec| {
            if dec > 18 {
                Err(AMMError::Msg(format!("Decimals {} > 18", dec)))
            } else {
                Ok(U256::from(10).pow(U256::from(36 - dec as u32)))
            }
        })
        .collect()
}

fn scale_balances_with_rates(balances: &[U256], rates: &[U256]) -> Result<Vec<U256>, AMMError> {
    if balances.len() != rates.len() {
        return Err(AMMError::Msg("Balances/rates length mismatch".into()));
    }

    Ok(balances
        .iter()
        .zip(rates.iter())
        .map(|(&balance, &rate)| balance * rate / CURVE_RATE_PRECISION)
        .collect())
}

impl CurveLegacyBaseView {
    pub fn token_index(&self, token: Address) -> Option<usize> {
        self.coins.iter().position(|&c| c == token)
    }

    fn rates_or_default(&self) -> Result<Vec<U256>, AMMError> {
        if self.rates.len() == self.n_coins as usize {
            Ok(self.rates.clone())
        } else {
            default_rates_from_decimals(&self.decimals)
        }
    }

    pub fn simulate_direct_swap(&self, i: usize, j: usize, dx: U256) -> Result<U256, AMMError> {
        if self.pool_type != CurveLegacyPoolType::StableSwap {
            return Err(AMMError::Msg(
                "Base view direct swap currently only supports StableSwap".into(),
            ));
        }

        let amp = self
            .amp
            .ok_or(AMMError::Msg("Base view amp not set".into()))?;
        let rates = self.rates_or_default()?;
        if i >= self.balances.len() || j >= self.balances.len() {
            return Err(AMMError::Msg("Base view token index out of bounds".into()));
        }

        let xp = scale_balances_with_rates(&self.balances, &rates)?;
        let dx_scaled = dx * rates[i] / CURVE_RATE_PRECISION;
        let dy_scaled =
            math::stableswap::get_dy(&xp, amp, i, j, dx_scaled, self.fee, self.uses_a_precision)?;
        let fee = dy_scaled * self.fee / CURVE_FEE_DENOMINATOR;
        Ok(dy_scaled
            .saturating_sub(fee)
            .saturating_mul(CURVE_RATE_PRECISION)
            / rates[j])
    }

    pub fn simulate_add_liquidity_one_coin(
        &self,
        coin_idx: usize,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if coin_idx >= self.balances.len() {
            return Err(AMMError::Msg("Base view token index out of bounds".into()));
        }
        if self.total_supply.is_zero() {
            return Err(AMMError::Msg("Base view total_supply is zero".into()));
        }

        let amp = self
            .amp
            .ok_or(AMMError::Msg("Base view amp not set".into()))?;
        let rates = self.rates_or_default()?;
        let old_balances = self.balances.clone();
        let mut new_balances = old_balances.clone();
        new_balances[coin_idx] = new_balances[coin_idx].saturating_add(amount_in);

        let xp_old = scale_balances_with_rates(&old_balances, &rates)?;
        let xp_new = scale_balances_with_rates(&new_balances, &rates)?;
        let d0 = math::stableswap::get_d(&xp_old, amp, self.uses_a_precision)?;
        let d1 = math::stableswap::get_d(&xp_new, amp, self.uses_a_precision)?;

        if d0.is_zero() {
            return Err(AMMError::Msg("Base view D0 is zero".into()));
        }

        let n = U256::from(self.n_coins as u64);
        let base_fee = self.fee * n / (U256::from(4) * (n - U256::from(1)));

        let mut reduced_balances = new_balances.clone();
        for k in 0..reduced_balances.len() {
            let ideal_balance = d1 * old_balances[k] / d0;
            let difference = if ideal_balance > reduced_balances[k] {
                ideal_balance - reduced_balances[k]
            } else {
                reduced_balances[k] - ideal_balance
            };
            let fee_amount = base_fee * difference / CURVE_FEE_DENOMINATOR;
            reduced_balances[k] = reduced_balances[k].saturating_sub(fee_amount);
        }

        let xp_reduced = scale_balances_with_rates(&reduced_balances, &rates)?;
        let d2 = math::stableswap::get_d(&xp_reduced, amp, self.uses_a_precision)?;
        Ok(self.total_supply * d2.saturating_sub(d0) / d0)
    }

    pub fn simulate_calc_token_amount_one_coin(
        &self,
        coin_idx: usize,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if coin_idx >= self.balances.len() {
            return Err(AMMError::Msg("Base view token index out of bounds".into()));
        }
        if self.total_supply.is_zero() {
            return Err(AMMError::Msg("Base view total_supply is zero".into()));
        }

        let amp = self
            .amp
            .ok_or(AMMError::Msg("Base view amp not set".into()))?;
        let rates = self.rates_or_default()?;
        let old_balances = self.balances.clone();
        let mut new_balances = old_balances.clone();
        new_balances[coin_idx] = new_balances[coin_idx].saturating_add(amount_in);

        let xp_old = scale_balances_with_rates(&old_balances, &rates)?;
        let xp_new = scale_balances_with_rates(&new_balances, &rates)?;
        let d0 = math::stableswap::get_d(&xp_old, amp, self.uses_a_precision)?;
        let d1 = math::stableswap::get_d(&xp_new, amp, self.uses_a_precision)?;

        if d0.is_zero() {
            return Err(AMMError::Msg("Base view D0 is zero".into()));
        }

        Ok(self.total_supply * d1.saturating_sub(d0) / d0)
    }

    pub fn simulate_remove_liquidity_one_coin(
        &self,
        lp_in: U256,
        coin_idx: usize,
    ) -> Result<U256, AMMError> {
        if coin_idx >= self.balances.len() {
            return Err(AMMError::Msg("Base view token index out of bounds".into()));
        }
        if self.total_supply.is_zero() {
            return Err(AMMError::Msg("Base view total_supply is zero".into()));
        }

        let amp = self
            .amp
            .ok_or(AMMError::Msg("Base view amp not set".into()))?;
        let rates = self.rates_or_default()?;
        let xp = scale_balances_with_rates(&self.balances, &rates)?;
        let d0 = math::stableswap::get_d(&xp, amp, self.uses_a_precision)?;
        let d1 = d0.saturating_sub(lp_in * d0 / self.total_supply);
        let new_y = math::stableswap::get_y_d(coin_idx, &xp, amp, d1, self.uses_a_precision)?;

        let n = U256::from(self.n_coins as u64);
        let base_fee = self.fee * n / (U256::from(4) * (n - U256::from(1)));
        let mut xp_reduced = xp.clone();

        for j in 0..xp.len() {
            let dx_expected = if j == coin_idx {
                xp[j] * d1 / d0 - new_y
            } else {
                xp[j] - xp[j] * d1 / d0
            };
            let fee_amount = base_fee * dx_expected / CURVE_FEE_DENOMINATOR;
            xp_reduced[j] = xp_reduced[j].saturating_sub(fee_amount);
        }

        let y_after_fees =
            math::stableswap::get_y_d(coin_idx, &xp_reduced, amp, d1, self.uses_a_precision)?;

        let dy_scaled = xp_reduced[coin_idx]
            .saturating_sub(y_after_fees)
            .saturating_sub(U256::from(1));
        Ok(dy_scaled * CURVE_RATE_PRECISION / rates[coin_idx])
    }
}
