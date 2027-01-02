use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    consts::BONE,
    error::AMMError,
    float::u256_to_float,
};
use crate::amms::{
    balancer_v2::BalancerV2Error,
    balancer_v3::math::{stable_math, weighted_math},
};
use alloy::primitives::address;
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::{SolEvent, SolValue},
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub mod math;

pub fn get_vault_address(_chain_id: u64) -> Option<Address> {
    // Balancer V3 Vault is deployed using Create2 at the same address on all supported chains.
    // Ref: https://docs.balancer.fi/developer-reference/contracts/deployment-addresses/
    Some(address!("ba1333333333a1BA1108E8412f11850A5C319bA9"))
}

/// Returns the list of chain IDs where Balancer V3 is deployed
pub fn get_supported_chains() -> Vec<u64> {
    vec![
        1,     // Ethereum
        42161, // Arbitrum
        8453,  // Base
        100,   // Gnosis
        43114, // Avalanche
        10,    // Optimism
        196,   // X Layer
    ]
}

/// Returns the VaultExplorer contract address for a given chain ID
/// Ref: https://docs.balancer.fi/developer-reference/contracts/deployment-addresses/
pub fn get_vault_explorer_address(chain_id: u64) -> Option<Address> {
    match chain_id {
        1 => Some(address!("Fc2986feAB34713E659da84F3B1FA32c1da95832")), // Ethereum Mainnet
        42161 => Some(address!("B9d01CA61b9C181dA1051bFDd28e1097e920AB14")), // Arbitrum
        8453 => Some(address!("aD89051bEd8d96f045E8912aE1672c6C0bF8a85E")), // Base
        100 => Some(address!("7f4C133e44381D05129F9B81bAD8Fa9F3345D29B")), // Gnosis
        43114 => Some(address!("4Cb42fc3b5fb9392Ce0772C3A540E4AE4da4Ac4d")), // Avalanche
        10 => Some(address!("EAedc32a51c510d35ebC11088fD5fF2b47aACF2E")), // Optimism
        196 => Some(address!("7Ba29fE8E83dd6097A7298075C4AFfdBda3121cC")), // X Layer
        _ => None,
    }
}
use thiserror::Error;

pub mod factory;
pub use factory::BalancerV3Factory;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BalancerV3Error {
    #[error("Token In Does Not Exist")]
    TokenInDoesNotExist,
    #[error("Token Out Does Not Exist")]
    TokenOutDoesNotExist,
    #[error("Initialization Error")]
    InitializationError,
    #[error("Not Supported: {0}")]
    NotSupported(String),
    #[error("Math Error: {0}")]
    MathError(String),
    #[error("Balancer V3 Vault is paused")]
    VaultPaused,
    #[error("Balancer V3 pool is paused")]
    PoolPaused,
}

impl From<BalancerV2Error> for BalancerV3Error {
    fn from(e: BalancerV2Error) -> Self {
        BalancerV3Error::MathError(e.to_string())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum BalancerV3PoolType {
    #[default]
    Weighted,
    Stable,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BalancerV3Pool {
    pub address: Address,
    pub last_synced_block: u64,
    pub vault_address: Address,
    pub pool_type: BalancerV3PoolType,
    #[serde(default)]
    pub vault_paused: bool,
    #[serde(default)]
    pub pool_paused: bool,
    pub tokens: HashMap<Address, V3TokenState>,
    pub token_list: Vec<Address>,
    pub swap_fee: U256,
    // Pool specific data
    pub amp: Option<U256>,          // For Stable pools
    pub weights: Option<Vec<U256>>, // For Weighted pools
    #[serde(skip)]
    pub spot_prices: std::collections::HashMap<(Address, Address), f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V3TokenState {
    pub address: Address,
    pub decimals: u8,
    pub index: usize,         // Index in the pool
    pub balance: U256,        // Raw balance in Vault
    pub scaling_factor: U256, // 10^(18-decimals) usually
    pub rate: U256,           // Rate provider rate, default 1e18
    pub rate_provider: Option<Address>,
}

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    IGetBalancerV3RatesBatchRequest,
    "src/core/abi/GetBalancerV3RatesBatchRequest.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    IGetBalancerV3PoolDataBatchRequest,
    "src/core/abi/GetBalancerV3PoolDataBatchRequest.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IBalancerV3Router {
        function querySwapSingleTokenExactIn(
            address pool,
            address tokenIn,
            address tokenOut,
            uint256 exactAmountIn,
            address sender,
            bytes memory userData
        ) external returns (uint256 amountOut);
    }

    // Balancer V3 Pool Contract
    #[sol(rpc)]
    interface IBalancerV3PoolContract {
        function getTokens() external view returns (address[] memory);
        function getRateProviders() external view returns (address[] memory);
        function totalSupply() external view returns (uint256);
        function getSwapFeePercentage() external view returns (uint256);
        // Some pools might use static fee
        function getStaticSwapFeePercentage() external view returns (uint256);
        // Stable Pool
        function getAmplificationParameter() external view returns (uint256 value, bool isUpdating, uint256 precision);
        // Weighted Pool
        function getNormalizedWeights() external view returns (uint256[] memory);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IVaultV3 {
        function isVaultPaused() external view returns (bool);

        event Swap(
            address indexed pool,
            address indexed tokenIn,
            address indexed tokenOut,
            uint256 amountIn,
            uint256 amountOut,
            uint256 swapFeeAmount,
            uint256 protocolSwapFeeAmount
        );

        event PoolBalanceChanged(
            address indexed pool,
            address indexed liquidityProvider,
            address[] tokens,
            int256[] deltas,
            uint256[] protocolFeeAmounts
        );

        event VaultPausedStateChanged(bool paused);
        event PoolPausedStateChanged(address indexed pool, bool paused);

        // ERC4626 buffer events emitted by the Vault (not relevant to pool state sync)
        event Wrap(
            address pool,
            uint256 amountIn,
            uint256 amountOut,
            bytes32 bufferId
        );

        event Unwrap(
            address pool,
            uint256 amountIn,
            uint256 amountOut,
            bytes32 bufferId
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    struct TokenInfo {
        uint8 tokenType;
        address rateProvider;
        bool paysYieldFees;
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    struct LiquidityManagement {
        bool disableUnbalancedLiquidity;
        bool enableAddLiquidityCustom;
        bool enableRemoveLiquidityCustom;
        bool enableDonation;
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    struct PoolConfig {
        LiquidityManagement liquidityManagement;
        uint256 staticSwapFeePercentage;
        uint256 aggregateSwapFeePercentage;
        uint256 aggregateYieldFeePercentage;
        uint40 tokenDecimalDiffs;
        uint32 pauseWindowEndTime;
        bool isPoolRegistered;
        bool isPoolInitialized;
        bool isPoolPaused;
        bool isPoolInRecoveryMode;
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IVaultExplorer {
        function getPoolTokenInfo(address pool) external view returns (
            address[] memory tokens,
            TokenInfo[] memory tokenInfo,
            uint256[] memory balancesRaw,
            uint256[] memory lastLiveBalances
        );
        function isPoolPaused(address pool) external view returns (bool);
        function getPoolConfig(address pool) external view returns (PoolConfig memory poolConfig);
    }

    #[sol(rpc)]
    interface IERC20 {
        function decimals() external view returns (uint8);
    }

    #[sol(rpc)]
    interface IRateProvider {
        function getRate() external view returns (uint256);
    }
);

pub const VAULT_PAUSED_STATE_CHANGED_SIGNATURE: B256 =
    IVaultV3::VaultPausedStateChanged::SIGNATURE_HASH;
pub const POOL_PAUSED_STATE_CHANGED_SIGNATURE: B256 =
    IVaultV3::PoolPausedStateChanged::SIGNATURE_HASH;

impl BalancerV3Pool {
    pub fn new(address: Address, vault_address: Address, pool_type: BalancerV3PoolType) -> Self {
        Self {
            address,
            last_synced_block: 0,
            vault_address,
            pool_type,
            vault_paused: false,
            pool_paused: false,
            tokens: HashMap::new(),
            token_list: Vec::new(),
            swap_fee: U256::ZERO,
            amp: None,
            weights: None,
            spot_prices: HashMap::new(),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.vault_paused || self.pool_paused
    }

    fn ensure_not_paused(&self) -> Result<(), BalancerV3Error> {
        if self.vault_paused {
            return Err(BalancerV3Error::VaultPaused);
        }
        if self.pool_paused {
            return Err(BalancerV3Error::PoolPaused);
        }
        Ok(())
    }

    pub(crate) fn update_spot_prices(&mut self) {
        if self.is_paused() {
            self.spot_prices.clear();
            return;
        }
        if self.token_list.len() < 2 {
            return;
        }

        for i in 0..self.token_list.len() {
            for j in 0..self.token_list.len() {
                if i == j {
                    continue;
                }
                let base = self.token_list[i];
                let quote = self.token_list[j];

                if let Ok(price) = self.calculate_price(base, quote) {
                    self.spot_prices.insert((base, quote), price);
                }
            }
        }
    }

    pub async fn batch_update_rates<N, P>(pools: &mut [Self], provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        // ... (implementation same as before, omitted for brevity if not changed, but I'll keep it if I'm replacing the whole block or careful with SearchReplace)
        // Actually I should just replace the init function mostly.
        // But I need to insert the interfaces.

        // I will keep the original implementation of batch_update_rates and other methods.
        // I will only use SearchReplace for the sol! block and init function.
        if pools.is_empty() {
            return Ok(());
        }

        // Collect all unique rate providers
        let mut providers = Vec::new();
        for pool in pools.iter() {
            for token_state in pool.tokens.values() {
                if let Some(rp) = token_state.rate_provider {
                    providers.push(rp);
                }
            }
        }

        // Dedup
        providers.sort();
        providers.dedup();

        if providers.is_empty() {
            return Ok(());
        }

        // Batch call
        let deployer = IGetBalancerV3RatesBatchRequest::deploy_builder(provider, providers.clone());
        let res = deployer.call_raw().await?;
        let rates = <Vec<U256> as SolValue>::abi_decode(&res)?;

        // Map back to pools
        let rates_map: HashMap<Address, U256> =
            providers.into_iter().zip(rates.into_iter()).collect();

        for pool in pools.iter_mut() {
            for token_state in pool.tokens.values_mut() {
                if let Some(rp) = token_state.rate_provider {
                    if let Some(rate) = rates_map.get(&rp) {
                        token_state.rate = *rate;
                    }
                }
            }
        }

        for pool in pools.iter_mut() {
            pool.update_spot_prices();
        }

        Ok(())
    }

    /// Batch update swap fees for multiple pools.
    /// This is necessary because swap fees can be updated by governance and are not emitted as events.
    pub async fn batch_update_swap_fees<N, P>(
        pools: &mut [Self],
        provider: P,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        use futures::{stream::FuturesUnordered, StreamExt};

        if pools.is_empty() {
            return Ok(());
        }

        // Create concurrent requests for each pool's swap fee
        let mut futures = FuturesUnordered::new();

        for pool in pools.iter() {
            let pool_address = pool.address;
            let provider = provider.clone();

            futures.push(async move {
                let pool_contract = IBalancerV3PoolContract::new(pool_address, provider.clone());

                // Try getSwapFeePercentage first
                if let Ok(fee) = pool_contract.getSwapFeePercentage().call().await {
                    return (pool_address, Some(fee));
                }

                // Fallback to getStaticSwapFeePercentage
                if let Ok(fee) = pool_contract.getStaticSwapFeePercentage().call().await {
                    return (pool_address, Some(fee));
                }

                (pool_address, None)
            });
        }

        // Collect results
        let mut fee_map: HashMap<Address, U256> = HashMap::new();
        while let Some((addr, fee_opt)) = futures.next().await {
            if let Some(fee) = fee_opt {
                fee_map.insert(addr, fee);
            }
        }

        // Apply updates
        let mut updated_count = 0;
        for pool in pools.iter_mut() {
            if let Some(&fee) = fee_map.get(&pool.address) {
                if pool.swap_fee != fee {
                    pool.swap_fee = fee;
                    updated_count += 1;
                }
            }
        }

        if updated_count > 0 {
            tracing::info!("Updated swap_fee for {} Balancer V3 pools", updated_count);
        }

        Ok(())
    }

    // Scale up using Rate Provider logic
    // Scale up using Rate Provider logic
    // Balancer V3 standardized scaling: Amount * ScalingFactor * Rate / 1e18
    fn scale_up(&self, amount: U256, token_state: &V3TokenState) -> Result<U256, BalancerV3Error> {
        // 1. Scale decimals (ScalingFactor = 10^(18-decimals))
        let decimal_scaled =
            amount
                .checked_mul(token_state.scaling_factor)
                .ok_or(BalancerV3Error::MathError(
                    "Mul overflow (decimals)".to_string(),
                ))?;

        // 2. Apply Rate (Rate is 18 decimals)
        // Scaled = (DecimalScaled * Rate) / 1e18
        let final_scaled = decimal_scaled
            .checked_mul(token_state.rate)
            .ok_or(BalancerV3Error::MathError(
                "Mul overflow (rate)".to_string(),
            ))?
            .checked_div(U256::from(1000000000000000000u128)) // 1e18
            .ok_or(BalancerV3Error::MathError("Div zero".to_string()))?;

        Ok(final_scaled)
    }

    #[inline]
    fn fixed_mul_down(a: U256, b: U256) -> Result<U256, BalancerV3Error> {
        let product = a
            .checked_mul(b)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Ok(product / BONE)
    }

    #[inline]
    fn fixed_mul_up(a: U256, b: U256) -> Result<U256, BalancerV3Error> {
        let product = a
            .checked_mul(b)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        if product.is_zero() {
            Ok(U256::ZERO)
        } else {
            Ok((product - U256::from(1u8)) / BONE + U256::from(1u8))
        }
    }

    #[inline]
    fn fixed_div_down(a: U256, b: U256) -> Result<U256, BalancerV3Error> {
        if b.is_zero() {
            return Err(BalancerV3Error::MathError("div zero".to_string()));
        }
        let inflated = a
            .checked_mul(BONE)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Ok(inflated / b)
    }

    #[inline]
    fn fixed_mul_div_up(a: U256, b: U256, c: U256) -> Result<U256, BalancerV3Error> {
        if c.is_zero() {
            return Err(BalancerV3Error::MathError("div zero".to_string()));
        }
        let product = a
            .checked_mul(b)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        if product.is_zero() {
            Ok(U256::ZERO)
        } else {
            Ok((product - U256::from(1u8)) / c + U256::from(1u8))
        }
    }

    #[inline]
    fn fixed_div_up(a: U256, b: U256) -> Result<U256, BalancerV3Error> {
        Self::fixed_mul_div_up(a, BONE, b)
    }

    #[inline]
    fn compute_rate_round_up(rate: U256) -> U256 {
        let rounded = (rate / BONE) * BONE;
        if rounded == rate {
            rate
        } else {
            rate + U256::from(1u8)
        }
    }

    fn to_scaled_18_apply_rate_round_down(
        &self,
        amount_raw: U256,
        token_state: &V3TokenState,
    ) -> Result<U256, BalancerV3Error> {
        let scaled = amount_raw
            .checked_mul(token_state.scaling_factor)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Self::fixed_mul_down(scaled, token_state.rate)
    }

    fn to_scaled_18_apply_rate_round_up(
        &self,
        amount_raw: U256,
        token_state: &V3TokenState,
        rate_override: U256,
    ) -> Result<U256, BalancerV3Error> {
        let scaled = amount_raw
            .checked_mul(token_state.scaling_factor)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Self::fixed_mul_up(scaled, rate_override)
    }

    fn to_raw_undo_rate_round_down(
        &self,
        amount_scaled: U256,
        token_state: &V3TokenState,
        rate_override: U256,
    ) -> Result<U256, BalancerV3Error> {
        let denom = token_state
            .scaling_factor
            .checked_mul(rate_override)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Self::fixed_div_down(amount_scaled, denom)
    }

    fn to_raw_undo_rate_round_up(
        &self,
        amount_scaled: U256,
        token_state: &V3TokenState,
        rate_override: U256,
    ) -> Result<U256, BalancerV3Error> {
        let denom = token_state
            .scaling_factor
            .checked_mul(rate_override)
            .ok_or(BalancerV3Error::MathError("mul overflow".to_string()))?;
        Self::fixed_div_up(amount_scaled, denom)
    }

    // NOTE: legacy scale_down / scale_down_up / add_swap_fee_amount / normalize_exact_out_amount_in
    // helpers removed after bit-exact Vault alignment. The new FixedPoint+ScalingHelpers path is used instead.
}

impl AutomatedMarketMaker for BalancerV3Pool {
    fn address(&self) -> Address {
        self.address
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            IVaultV3::Swap::SIGNATURE_HASH,
            IVaultV3::PoolBalanceChanged::SIGNATURE_HASH,
            IVaultV3::VaultPausedStateChanged::SIGNATURE_HASH,
            IVaultV3::PoolPausedStateChanged::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        if log.topics().is_empty() {
            return Ok(SyncAction::None);
        }

        let topic0 = log.topics()[0];

        // Ignore ERC4626 buffer Wrap/Unwrap events emitted by the Vault
        if topic0 == IVaultV3::Wrap::SIGNATURE_HASH || topic0 == IVaultV3::Unwrap::SIGNATURE_HASH {
            return Ok(SyncAction::None);
        }

        if topic0 == IVaultV3::Swap::SIGNATURE_HASH {
            let swap = IVaultV3::Swap::decode_raw_log(log.topics(), log.data().data.as_ref())?;
            if swap.pool != self.address {
                return Ok(SyncAction::None);
            }

            // Update balances
            if let Some(token_in) = self.tokens.get_mut(&swap.tokenIn) {
                // Protocol fees are taken from the input amount for exactIn swaps (or output for exactOut, but denominated in In usually).
                // The amountIn log includes the fee, so we must subtract it to get the net amount added to the pool.
                let net_amount_in = swap.amountIn.saturating_sub(swap.protocolSwapFeeAmount);
                token_in.balance = token_in
                    .balance
                    .checked_add(net_amount_in)
                    .unwrap_or(token_in.balance);
            }

            if let Some(token_out) = self.tokens.get_mut(&swap.tokenOut) {
                token_out.balance = token_out
                    .balance
                    .checked_sub(swap.amountOut)
                    .unwrap_or(token_out.balance);
            }

            tracing::info!(
                target = "amms::balancer_v3::sync",
                block_number = ?log.block_number,
                pool = ?self.address,
                token_in = ?swap.tokenIn,
                token_out = ?swap.tokenOut,
                amount_in = ?swap.amountIn,
                amount_out = ?swap.amountOut,
                "Swap"
            );
        } else if topic0 == IVaultV3::PoolBalanceChanged::SIGNATURE_HASH {
            let pbc = IVaultV3::PoolBalanceChanged::decode_raw_log(
                log.topics(),
                log.data().data.as_ref(),
            )?;
            if pbc.pool != self.address {
                return Ok(SyncAction::None);
            }

            for (i, token_addr) in pbc.tokens.iter().enumerate() {
                if let Some(token_state) = self.tokens.get_mut(token_addr) {
                    let delta = pbc.deltas[i];
                    let protocol_fee = pbc.protocolFeeAmounts[i];

                    if delta.is_positive() {
                        // Delta is positive: Vault balance increases (user deposits / pays).
                        // Protocol fee is taken from this amount.
                        // Balance += (Delta - ProtocolFee)
                        let abs_delta = delta.into_raw();
                        let net_delta = abs_delta.saturating_sub(protocol_fee);

                        token_state.balance = token_state
                            .balance
                            .checked_add(net_delta)
                            .unwrap_or(token_state.balance);
                    } else {
                        // Delta is negative: Vault balance decreases (user withdraws).
                        // Protocol fee (if any) is ALSO removed from the pool balance.
                        // Typically protocol fees accumulate and are withdrawn.
                        // If checking out PoolBalanceChanged, it represents net changes to vault cache.
                        // Logic: Balance_New = Balance_Old + Delta - ProtocolFee
                        // If Delta < 0: Balance_New = Balance_Old - Abs(Delta) - ProtocolFee

                        let abs_delta = delta.abs().into_raw();
                        let total_deduction = abs_delta.saturating_add(protocol_fee);

                        token_state.balance = token_state
                            .balance
                            .checked_sub(total_deduction)
                            .unwrap_or(token_state.balance);
                    }
                }
            }

            tracing::info!(
                target = "amms::balancer_v3::sync",
                block_number = ?log.block_number,
                pool = ?self.address,
                liquidity_provider = ?pbc.liquidityProvider,
                "PoolBalanceChanged"
            );
        } else if topic0 == IVaultV3::VaultPausedStateChanged::SIGNATURE_HASH {
            if !self.vault_address.is_zero() && log.address() != self.vault_address {
                return Ok(SyncAction::None);
            }
            let event = IVaultV3::VaultPausedStateChanged::decode_raw_log(
                log.topics(),
                log.data().data.as_ref(),
            )?;
            self.vault_paused = event.paused;
            self.spot_prices.clear();
            tracing::warn!(
                target = "amms::balancer_v3::sync",
                pool = ?self.address,
                vault_paused = self.vault_paused,
                "VaultPausedStateChanged"
            );
        } else if topic0 == IVaultV3::PoolPausedStateChanged::SIGNATURE_HASH {
            if !self.vault_address.is_zero() && log.address() != self.vault_address {
                return Ok(SyncAction::None);
            }
            let event = IVaultV3::PoolPausedStateChanged::decode_raw_log(
                log.topics(),
                log.data().data.as_ref(),
            )?;
            if event.pool == self.address {
                self.pool_paused = event.paused;
                self.spot_prices.clear();
                tracing::warn!(
                    target = "amms::balancer_v3::sync",
                    pool = ?self.address,
                    pool_paused = self.pool_paused,
                    "PoolPausedStateChanged"
                );
            }
        }

        self.update_spot_prices();
        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        self.token_list.clone()
    }

    fn has_sufficient_liquidity(&self) -> bool {
        if self.is_paused() {
            return false;
        }
        // Simple heuristic: check if at least 2 tokens have meaningful balance
        let mut meaningful_tokens = 0;
        for token_state in self.tokens.values() {
            let reserve = token_state.balance;
            let decimals = token_state.decimals;

            let is_sufficient = if decimals >= 18 {
                // 0.0001 unit (e.g. 10^14 wei)
                reserve >= U256::from(10).pow(U256::from(decimals.saturating_sub(4)))
            } else if decimals >= 6 {
                // 100 units (e.g. 100 * 10^6 = 10^8)
                let threshold =
                    U256::from(100).saturating_mul(U256::from(10).pow(U256::from(decimals)));
                reserve >= threshold
            } else {
                // Fallback
                reserve >= U256::from(100_000)
            };

            if is_sufficient {
                meaningful_tokens += 1;
            }
        }
        meaningful_tokens >= 2
    }

    fn decimals(&self, token: Address) -> u8 {
        self.tokens.get(&token).map(|t| t.decimals).unwrap_or(0)
    }

    /// Balancer V3 is deployed on multiple EVM-compatible chains
    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(get_supported_chains())
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.ensure_not_paused()?;
        // Try cache first
        if let Some(&price) = self.spot_prices.get(&(base_token, quote_token)) {
            // 价格有效性校验
            if price > 0.0 && price.is_finite() {
                return Ok(price);
            }
        }

        // Fallback - 计算价格
        // 注意：计算价格会自动处理 rate 和 decimal，之前已经修复了 double-rate 问题
        let price = self.calculate_price(base_token, quote_token)?;
        // 校验计算结果
        if price <= 0.0 || !price.is_finite() {
            return Err(AMMError::Msg("Invalid calculated spot price".to_string()));
        }
        return Ok(price);
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.ensure_not_paused()?;
        let token_in_state = self
            .tokens
            .get(&base_token)
            .ok_or(BalancerV3Error::TokenInDoesNotExist)?;
        let token_out_state = self
            .tokens
            .get(&quote_token)
            .ok_or(BalancerV3Error::TokenOutDoesNotExist)?;

        match self.pool_type {
            BalancerV3PoolType::Weighted => {
                let weights = self
                    .weights
                    .as_ref()
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_in = weights
                    .get(token_in_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_out = weights
                    .get(token_out_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;

                // Spot Price = (Bo / Wo) / (Bi / Wi)
                // This gives: how many token_out you get for 1 token_in
                let bi = self.scale_up(token_in_state.balance, token_in_state)?;
                let bo = self.scale_up(token_out_state.balance, token_out_state)?;

                let bi_f = u256_to_float(bi)?;
                let bo_f = u256_to_float(bo)?;
                let wi_f = u256_to_float(*w_in)?;
                let wo_f = u256_to_float(*w_out)?;

                if bi_f.is_zero() || wo_f.is_zero() {
                    return Ok(0.0);
                }

                // Correct formula: (Bo * Wi) / (Bi * Wo)
                // Correct formula: (Bo * Wi) / (Bi * Wo)
                let price_norm = (bo_f / wo_f) / (bi_f / wi_f);

                // NOTE: No rate adjustment needed here!
                // scale_up() already applies rate: Amount * ScalingFactor * Rate / 1e18
                // Applying rate ratio again would cause double-rate-adjustment.

                Ok(price_norm.to_f64())
            }
            BalancerV3PoolType::Stable => {
                let amount_in = U256::from(10).pow(U256::from(token_in_state.decimals));
                let amount_out = self.simulate_swap(base_token, quote_token, amount_in)?;

                let amount_out_f = u256_to_float(amount_out)?;
                // simulate_swap takes Raw In and returns Raw Out.
                // Price = Raw Out / Raw In
                // amount_in was 1 unit (1 * 10^decimals)
                // P = amount_out / amount_in

                let amount_in_f = u256_to_float(amount_in)?;
                let price = amount_out_f / amount_in_f;
                Ok(price.to_f64())
            }
        }
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        let token_in_state = self
            .tokens
            .get(&base_token)
            .ok_or(BalancerV3Error::TokenInDoesNotExist)?;
        let token_out_state = self
            .tokens
            .get(&quote_token)
            .ok_or(BalancerV3Error::TokenOutDoesNotExist)?;

        // Exact-In scaling (Vault rules)
        let balance_in_scaled =
            self.to_scaled_18_apply_rate_round_down(token_in_state.balance, token_in_state)?;
        let balance_out_scaled =
            self.to_scaled_18_apply_rate_round_down(token_out_state.balance, token_out_state)?;
        let amount_in_scaled =
            self.to_scaled_18_apply_rate_round_down(amount_in, token_in_state)?;

        let fee_amount_scaled = Self::fixed_mul_up(amount_in_scaled, self.swap_fee)?;
        let amount_in_after_fee_scaled = amount_in_scaled
            .checked_sub(fee_amount_scaled)
            .ok_or(BalancerV3Error::MathError("sub underflow".to_string()))?;

        match self.pool_type {
            BalancerV3PoolType::Weighted => {
                let weights = self
                    .weights
                    .as_ref()
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_in = weights
                    .get(token_in_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_out = weights
                    .get(token_out_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;

                let amount_out_scaled = weighted_math::calculate_out_given_in(
                    balance_in_scaled,
                    *w_in,
                    balance_out_scaled,
                    *w_out,
                    amount_in_after_fee_scaled,
                )
                .map_err(BalancerV3Error::from)?;
                let rate_out_up = Self::compute_rate_round_up(token_out_state.rate);
                let amount_out = self.to_raw_undo_rate_round_down(
                    amount_out_scaled,
                    token_out_state,
                    rate_out_up,
                )?;
                Ok(amount_out)
            }
            BalancerV3PoolType::Stable => {
                let amp = self.amp.ok_or(BalancerV3Error::InitializationError)?;

                // For stable pools, we need all balances scaled
                let mut scaled_balances = Vec::with_capacity(self.token_list.len());
                let mut index_in = 0;
                let mut index_out = 0;

                for (i, token_addr) in self.token_list.iter().enumerate() {
                    let state = self
                        .tokens
                        .get(token_addr)
                        .ok_or(BalancerV3Error::InitializationError)?;
                    let scaled = self.to_scaled_18_apply_rate_round_down(state.balance, state)?;
                    scaled_balances.push(scaled);

                    if *token_addr == base_token {
                        index_in = i;
                    }
                    if *token_addr == quote_token {
                        index_out = i;
                    }
                }

                let amount_out_scaled = stable_math::calculate_out_given_in(
                    amp,
                    &scaled_balances,
                    index_in,
                    index_out,
                    amount_in_after_fee_scaled,
                )
                .map_err(BalancerV3Error::from)?;
                let rate_out_up = Self::compute_rate_round_up(token_out_state.rate);
                let amount_out = self.to_raw_undo_rate_round_down(
                    amount_out_scaled,
                    token_out_state,
                    rate_out_up,
                )?;
                Ok(amount_out)
            }
        }
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }

        let token_in_state = self
            .tokens
            .get(&base_token)
            .ok_or(BalancerV3Error::TokenInDoesNotExist)?;
        let token_out_state = self
            .tokens
            .get(&quote_token)
            .ok_or(BalancerV3Error::TokenOutDoesNotExist)?;

        if amount_out >= token_out_state.balance {
            return Err(AMMError::Msg(
                "insufficient liquidity for BalancerV3 exact out".to_string(),
            ));
        }

        match self.pool_type {
            BalancerV3PoolType::Weighted => {
                let weights = self
                    .weights
                    .as_ref()
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_in = weights
                    .get(token_in_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;
                let w_out = weights
                    .get(token_out_state.index)
                    .ok_or(BalancerV3Error::InitializationError)?;

                let balance_in_scaled = self
                    .to_scaled_18_apply_rate_round_down(token_in_state.balance, token_in_state)?;
                let balance_out_scaled = self
                    .to_scaled_18_apply_rate_round_down(token_out_state.balance, token_out_state)?;
                let rate_out_up = Self::compute_rate_round_up(token_out_state.rate);
                let amount_out_scaled = self.to_scaled_18_apply_rate_round_up(
                    amount_out,
                    token_out_state,
                    rate_out_up,
                )?;

                let amount_in_scaled = weighted_math::calculate_in_given_out(
                    balance_in_scaled,
                    *w_in,
                    balance_out_scaled,
                    *w_out,
                    amount_out_scaled,
                )
                .map_err(BalancerV3Error::from)?;

                let fee_scaled = Self::fixed_mul_div_up(
                    amount_in_scaled,
                    self.swap_fee,
                    BONE.checked_sub(self.swap_fee)
                        .ok_or(BalancerV3Error::MathError("sub overflow".to_string()))?,
                )?;
                let amount_in_scaled = amount_in_scaled
                    .checked_add(fee_scaled)
                    .ok_or(BalancerV3Error::MathError("add overflow".to_string()))?;
                let raw_in = self.to_raw_undo_rate_round_up(
                    amount_in_scaled,
                    token_in_state,
                    token_in_state.rate,
                )?;

                Ok(raw_in)
            }
            BalancerV3PoolType::Stable => {
                let amp = self.amp.ok_or(BalancerV3Error::InitializationError)?;

                let mut scaled_balances = Vec::with_capacity(self.token_list.len());
                let mut index_in = 0usize;
                let mut index_out = 0usize;

                for (i, token_addr) in self.token_list.iter().enumerate() {
                    let state = self
                        .tokens
                        .get(token_addr)
                        .ok_or(BalancerV3Error::InitializationError)?;
                    let scaled = self.to_scaled_18_apply_rate_round_down(state.balance, state)?;
                    scaled_balances.push(scaled);

                    if *token_addr == base_token {
                        index_in = i;
                    }
                    if *token_addr == quote_token {
                        index_out = i;
                    }
                }

                let rate_out_up = Self::compute_rate_round_up(token_out_state.rate);
                let amount_out_scaled = self.to_scaled_18_apply_rate_round_up(
                    amount_out,
                    token_out_state,
                    rate_out_up,
                )?;
                let amount_in_scaled = stable_math::calculate_in_given_out(
                    amp,
                    &scaled_balances,
                    index_in,
                    index_out,
                    amount_out_scaled,
                )
                .map_err(BalancerV3Error::from)?;
                let fee_scaled = Self::fixed_mul_div_up(
                    amount_in_scaled,
                    self.swap_fee,
                    BONE.checked_sub(self.swap_fee)
                        .ok_or(BalancerV3Error::MathError("sub overflow".to_string()))?,
                )?;
                let amount_in_scaled = amount_in_scaled
                    .checked_add(fee_scaled)
                    .ok_or(BalancerV3Error::MathError("add overflow".to_string()))?;
                let raw_in = self.to_raw_undo_rate_round_up(
                    amount_in_scaled,
                    token_in_state,
                    token_in_state.rate,
                )?;

                Ok(raw_in)
            }
        }
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        self.ensure_not_paused()?;
        let amount_out = self.simulate_swap(base_token, quote_token, amount_in)?;

        // Update balances
        let token_in_state = self
            .tokens
            .get_mut(&base_token)
            .ok_or(BalancerV3Error::TokenInDoesNotExist)?;
        token_in_state.balance = token_in_state
            .balance
            .checked_add(amount_in)
            .ok_or(AMMError::Msg("BalancerV3 balance overflow".into()))?;

        let token_out_state = self
            .tokens
            .get_mut(&quote_token)
            .ok_or(BalancerV3Error::TokenOutDoesNotExist)?;
        token_out_state.balance = token_out_state
            .balance
            .checked_sub(amount_out)
            .ok_or(AMMError::Msg("BalancerV3 balance underflow".into()))?;

        // 刷新 spot price 缓存（balances 已更新为 swap 后状态）
        self.update_spot_prices();

        Ok(amount_out)
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone,
    {
        // 1. Get Pool Specifics First (Weights/Amp/SwapFee)
        // This helps confirm connection and pool type before fetching balances
        let pool_contract = IBalancerV3PoolContract::new(self.address, provider.clone());

        // Get Swap Fee
        if let Ok(fee) = pool_contract
            .getSwapFeePercentage()
            .block(block_number)
            .call()
            .await
        {
            self.swap_fee = fee;
        }

        if self.swap_fee.is_zero() {
            // Try fallback (Static Fee)
            if let Ok(fee) = pool_contract
                .getStaticSwapFeePercentage()
                .block(block_number)
                .call()
                .await
            {
                self.swap_fee = fee;
            }
        }

        if self.pool_type == BalancerV3PoolType::Stable {
            // Try getAmplificationParameter
            let amp_res = pool_contract
                .getAmplificationParameter()
                .block(block_number)
                .call()
                .await;
            if let Ok(amp_data) = amp_res {
                self.amp = Some(amp_data.value);
            }
        } else if self.pool_type == BalancerV3PoolType::Weighted {
            let weights_res = pool_contract
                .getNormalizedWeights()
                .block(block_number)
                .call()
                .await;
            if let Ok(weights) = weights_res {
                self.weights = Some(weights);
            }
        }

        // 2. Get Tokens and Balances
        // Use VaultExplorer to fetch pool token info
        let chain_id = provider.get_chain_id().await?;
        let vault_explorer_address = get_vault_explorer_address(chain_id)
            .ok_or_else(|| AMMError::Msg(format!("Unsupported chain id: {}", chain_id)))?;
        let vault_explorer = IVaultExplorer::new(vault_explorer_address, provider.clone());

        // Check if VaultExplorer exists
        let code = provider
            .get_code_at(vault_explorer_address)
            .block_id(block_number)
            .await
            .unwrap_or_default();

        let mut explorer_failed = code.is_empty();
        let mut tokens_data = None;

        if !explorer_failed {
            let pool_tokens_res = vault_explorer
                .getPoolTokenInfo(self.address)
                .block(block_number)
                .call()
                .await;
            match pool_tokens_res {
                Ok(data) => {
                    tokens_data = Some((
                        data.tokens,
                        data.balancesRaw,
                        data.tokenInfo,
                        data.lastLiveBalances,
                    ));
                }
                Err(_) => {
                    // Fail silently or log at debug level if needed, but for now just mark flag
                    explorer_failed = true;
                }
            }
        }

        let (tokens, balances, token_infos, last_live_balances) = if let Some(data) = tokens_data {
            data
        } else {
            // Fallback: Try fetching tokens from Pool directly
            // Note: Pool contract typically only returns tokens, not balances (unless we query each token)
            // But weighted pools expose getNormalizedWeights which we already tried.
            // getTokens() is standard.
            match pool_contract.getTokens().block(block_number).call().await {
                Ok(t) => (t, vec![], vec![], vec![]),
                Err(_) => {
                    return Err(AMMError::BalancerV3Error(
                        BalancerV3Error::InitializationError,
                    ));
                }
            }
        };

        self.token_list = tokens.clone();

        // Pause state is fail-closed: an unreadable Vault/Pool pause view blocks
        // quotes rather than assuming the pool is tradable.
        let vault_contract = IVaultV3::new(self.vault_address, provider.clone());
        self.vault_paused = match vault_contract
            .isVaultPaused()
            .block(block_number)
            .call()
            .await
        {
            Ok(paused) => paused,
            Err(e) => {
                tracing::warn!(
                    target: "amms::balancer_v3::init",
                    pool = ?self.address,
                    error = %e,
                    "Failed to read Vault pause state; treating Vault as paused"
                );
                true
            }
        };
        self.pool_paused = match vault_explorer
            .isPoolPaused(self.address)
            .block(block_number)
            .call()
            .await
        {
            Ok(paused) => paused,
            Err(e) => {
                tracing::warn!(
                    target: "amms::balancer_v3::init",
                    pool = ?self.address,
                    error = %e,
                    "Failed to read pool pause state; treating pool as paused"
                );
                true
            }
        };

        let mut aggregate_yield_fee_percentage = U256::ZERO;
        let mut pool_subject_to_yield_fees = false;
        if !explorer_failed {
            if let Ok(cfg) = vault_explorer
                .getPoolConfig(self.address)
                .block(block_number)
                .call()
                .await
            {
                aggregate_yield_fee_percentage = cfg.aggregateYieldFeePercentage;
                pool_subject_to_yield_fees = cfg.isPoolInitialized
                    && !cfg.isPoolInRecoveryMode
                    && !aggregate_yield_fee_percentage.is_zero();
            }
        }

        // 4. Populate Token State
        for (i, token_addr) in tokens.iter().enumerate() {
            let balance = if i < balances.len() {
                balances[i]
            } else {
                U256::ZERO
            };
            let last_live_balance = if i < last_live_balances.len() {
                last_live_balances[i]
            } else {
                U256::ZERO
            };

            // Use raw balance (not scaled) - live_balance is already scaled to 18 decimals
            // which would cause double-scaling in simulate_swap if we used it here.
            // So we stick to `balance` (which is raw) and ignore `live_balance` for storage.

            // If balance is zero, we might have hit fallback logic where balances are empty.
            if balance.is_zero() && explorer_failed {
                // Nothing much to do without working VaultExplorer for now
            }

            // Get Decimals
            let token_contract = IERC20::new(*token_addr, provider.clone());
            let decimals = token_contract.decimals().block(block_number).call().await?;
            // .map_err(|e| AMMError::from(e))?; // If needed to convert error

            // Calculate Scaling Factor
            let scaling_factor = if decimals <= 18 {
                U256::from(10).pow(U256::from(18 - decimals))
            } else {
                U256::from(1)
            };

            // Rate and Rate Provider
            let mut rate = U256::from(1000000000000000000u128); // Default 1e18
            let mut rate_provider_addr = None;

            if i < token_infos.len() {
                let info = &token_infos[i];
                if info.rateProvider != Address::ZERO {
                    rate_provider_addr = Some(info.rateProvider);
                    // Fetch rate
                    let rp_contract = IRateProvider::new(info.rateProvider, provider.clone());
                    if let Ok(res) = rp_contract.getRate().block(block_number).call().await {
                        rate = res;
                    }
                }
            }
            // If fallback was used, try fetching rate providers from pool if Stable
            else if self.pool_type == BalancerV3PoolType::Stable {
                // Try legacy/pool method if struct info is missing
                match pool_contract
                    .getRateProviders()
                    .block(block_number)
                    .call()
                    .await
                {
                    Ok(rps) => {
                        if i < rps.len() && rps[i] != Address::ZERO {
                            rate_provider_addr = Some(rps[i]);
                            let rp_contract = IRateProvider::new(rps[i], provider.clone());
                            if let Ok(res) = rp_contract.getRate().block(block_number).call().await
                            {
                                rate = res;
                            }
                        }
                    }
                    Err(_) => {}
                }
            }

            let mut balance_adj = balance;
            if pool_subject_to_yield_fees && i < token_infos.len() {
                let info = &token_infos[i];
                // TokenType::WITH_RATE == 1
                if info.paysYieldFees && info.tokenType == 1u8 && !last_live_balance.is_zero() {
                    let temp_state = V3TokenState {
                        address: *token_addr,
                        decimals,
                        index: i,
                        balance: balance_adj,
                        scaling_factor,
                        rate,
                        rate_provider: rate_provider_addr,
                    };

                    let current_live =
                        self.to_scaled_18_apply_rate_round_down(balance_adj, &temp_state)?;

                    if current_live > last_live_balance {
                        let delta = current_live - last_live_balance;
                        let fee_scaled = Self::fixed_mul_up(delta, aggregate_yield_fee_percentage)?;
                        let fee_raw =
                            self.to_raw_undo_rate_round_down(fee_scaled, &temp_state, rate)?;
                        if fee_raw > U256::ZERO {
                            balance_adj = balance_adj
                                .checked_sub(fee_raw)
                                .ok_or(AMMError::Msg("BalancerV3 yield fee underflow".into()))?;
                        }
                    }
                }
            }

            let token_state = V3TokenState {
                address: *token_addr,
                decimals,
                index: i,
                balance: balance_adj,
                scaling_factor,
                rate,
                rate_provider: rate_provider_addr,
            };

            self.tokens.insert(*token_addr, token_state);
        }

        self.update_spot_prices();
        Ok(self)
    }
}

#[cfg(test)]
mod pause_tests {
    use super::*;
    use crate::core::amm::AutomatedMarketMaker;
    use alloy::primitives::{address, Log as PrimitiveLog};
    use alloy::rpc::types::Log;
    use alloy::sol_types::SolEvent;

    fn pool(vault: Address) -> BalancerV3Pool {
        BalancerV3Pool::new(
            address!("1111111111111111111111111111111111111111"),
            vault,
            BalancerV3PoolType::Weighted,
        )
    }

    fn log(vault: Address, data: alloy::primitives::LogData) -> Log {
        Log {
            inner: PrimitiveLog {
                address: vault,
                data,
            },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: Some(1),
            transaction_hash: None,
            transaction_index: None,
            log_index: None,
            removed: false,
        }
    }

    #[test]
    fn paused_pool_refuses_quotes_and_clears_spot_cache() {
        let vault = address!("2222222222222222222222222222222222222222");
        let token_a = address!("3333333333333333333333333333333333333333");
        let token_b = address!("4444444444444444444444444444444444444444");

        for (vault_paused, pool_paused, expected) in [
            (true, false, BalancerV3Error::VaultPaused),
            (false, true, BalancerV3Error::PoolPaused),
        ] {
            let mut p = pool(vault);
            p.vault_paused = vault_paused;
            p.pool_paused = pool_paused;
            p.spot_prices.insert((token_a, token_b), 123.0);

            assert!(matches!(
                p.simulate_swap(token_a, token_b, U256::from(1)).unwrap_err(),
                AMMError::BalancerV3Error(e) if e == expected
            ));
            assert!(matches!(
                p.simulate_swap_exact_out(token_a, token_b, U256::from(1))
                    .unwrap_err(),
                AMMError::BalancerV3Error(e) if e == expected
            ));
            assert!(matches!(
                p.spot_price(token_a, token_b).unwrap_err(),
                AMMError::BalancerV3Error(e) if e == expected
            ));
            assert!(matches!(
                p.calculate_price(token_a, token_b).unwrap_err(),
                AMMError::BalancerV3Error(e) if e == expected
            ));
            assert!(!p.has_sufficient_liquidity());
        }
    }

    #[test]
    fn pause_events_update_flags_and_clear_cache() {
        let vault = address!("2222222222222222222222222222222222222222");
        let mut p = pool(vault);
        let token_a = address!("3333333333333333333333333333333333333333");
        let token_b = address!("4444444444444444444444444444444444444444");
        p.spot_prices.insert((token_a, token_b), 123.0);

        let vault_log = log(
            vault,
            IVaultV3::VaultPausedStateChanged { paused: true }.encode_log_data(),
        );
        p.sync(&vault_log).unwrap();
        assert!(p.vault_paused);
        assert!(!p.pool_paused);
        assert!(p.spot_prices.is_empty());

        p.spot_prices.insert((token_a, token_b), 123.0);
        let pool_log = log(
            vault,
            IVaultV3::PoolPausedStateChanged {
                pool: p.address,
                paused: true,
            }
            .encode_log_data(),
        );
        p.sync(&pool_log).unwrap();
        assert!(p.pool_paused);
        assert!(p.spot_prices.is_empty());
    }
}
