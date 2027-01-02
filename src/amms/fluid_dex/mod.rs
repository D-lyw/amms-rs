use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    consts::{MIN_POOL_RESERVE, MPFR_T_PRECISION},
    error::AMMError,
    float::u256_to_float,
    get_token_decimals,
    Token,
    IERC20,
};
use crate::dispatch::{
    amm::AMM,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
};
use alloy::{
    consensus::BlockHeader,
    eips::BlockId,
    network::{BlockResponse, Network},
    primitives::{address, Address, B256, I256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::{SolCall, SolEvent, SolValue},
};
use eyre::Result;
use futures::{stream::FuturesUnordered, StreamExt};
use rug::ops::Pow;
use rug::Float;
use serde::{Deserialize, Serialize};
use std::{future::Future, hash::Hash};

// Addresses are consistent across Mainnet, Arbitrum, Base, Polygon, Plasma, etc. (Instadapp Fluid uses CREATE2)
// https://github.com/Instadapp/fluid-contracts-public/blob/main/deployments/deployments.md
pub const FLUID_LIQUIDITY_LAYER: Address = address!("52Aa899454998Be5b000Ad077a46Bbe360F4e497");
pub const FLUID_DEX_RESOLVER: Address = address!("05Bd8269A20C472b148246De20E6852091BF16Ff");
/// Official Fluid Liquidity Layer resolver (same CREATE2 address on mainnet,
/// Base, Arbitrum, BNB, Polygon and Plasma). It exposes layout-agnostic
/// accessors for the packed Liquidity storage words (`getTotalAmounts`,
/// `getUserSupply`, `getUserBorrow`, `getConfigs2`) so callers never need to
/// hardcode `LiquiditySlotsLink` mapping slot numbers. The resolver ships with
/// the Liquidity contract and is redeployed alongside layout upgrades.
pub const FLUID_LIQUIDITY_RESOLVER: Address = address!("ca13A15de31235A37134B4717021C35A3CF25C60");

pub const FLUID_NATIVE_ETH: Address = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

pub fn get_liquidity_layer(chain_id: u64) -> Option<Address> {
    match chain_id {
        1 | 8453 | 42161 | 137 | 9745 => Some(FLUID_LIQUIDITY_LAYER),
        _ => None,
    }
}

/// Signature hash of the Liquidity Layer
/// `LogOperate(user, token, supplyAmount, borrowAmount, withdrawTo, borrowTo,
/// totalAmounts, exchangePricesAndConfig)` event, emitted for every `operate()`
/// on the shared Liquidity Layer — by any user (DEX pools, lending, vaults) and
/// for any token. State space uses it to route each operate to every Fluid DEX
/// pool that holds the token, so global totals / utilization stay in sync in
/// real time.
pub fn liquidity_log_operate_signature() -> B256 {
    LogOperate::SIGNATURE_HASH
}

sol! {
    event LogOperate(
        address indexed user,
        address indexed token,
        int256 supplyAmount,
        int256 borrowAmount,
        address withdrawTo,
        address borrowTo,
        uint256 totalAmounts,
        uint256 exchangePricesAndConfig
    );

    struct TokenLimit {
        uint256 available;
        uint256 expandsTo;
        uint256 expandDuration;
    }

    struct DexLimits {
        TokenLimit withdrawableToken0;
        TokenLimit withdrawableToken1;
        TokenLimit borrowableToken0;
        TokenLimit borrowableToken1;
    }

    struct CollateralReserves {
        uint256 token0RealReserves;
        uint256 token1RealReserves;
        uint256 token0ImaginaryReserves;
        uint256 token1ImaginaryReserves;
    }

    struct DebtReserves {
        uint256 token0Debt;
        uint256 token1Debt;
        uint256 token0RealReserves;
        uint256 token1RealReserves;
        uint256 token0ImaginaryReserves;
        uint256 token1ImaginaryReserves;
    }

    struct PoolWithReserves {
        address pool;
        address token0;
        address token1;
        uint256 fee;
        uint256 centerPrice;
        CollateralReserves collateralReserves;
        DebtReserves debtReserves;
        DexLimits limits;
    }

    struct Implementations {
        address shift;
        address admin;
        address colOperations;
        address debtOperations;
        address perfectOperationsAndSwapOut;
    }

    struct ConstantViews {
        uint256 dexId;
        address liquidity;
        address factory;
        Implementations implementations;
        address deployerContract;
        address token0;
        address token1;
        bytes32 supplyToken0Slot;
        bytes32 borrowToken0Slot;
        bytes32 supplyToken1Slot;
        bytes32 borrowToken1Slot;
        bytes32 exchangePriceToken0Slot;
        bytes32 exchangePriceToken1Slot;
        uint256 oracleMapping;
    }

    struct ConstantViews2 {
        uint256 token0NumeratorPrecision;
        uint256 token0DenominatorPrecision;
        uint256 token1NumeratorPrecision;
        uint256 token1DenominatorPrecision;
    }

    #[sol(rpc)]
    contract DexReservesResolver {
        function getPoolAddress(uint256 poolId_) external view returns (address pool_);
        function getTotalPools() external view returns (uint256);
        function getAllPoolAddresses() external view returns (address[] pools_);
        function getPoolTokens(address pool_) external view returns (address token0_, address token1_);
        function getPoolFee(address pool_) external view returns (uint256 fee_);
        function getPoolReservesAdjusted(address pool_) external returns (PoolWithReserves poolReserves_);
        function getPoolsReservesAdjusted(address[] pools_) external returns (PoolWithReserves[] poolsReserves_);
    }

    #[sol(rpc)]
    contract FluidDexT1 {
        event Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to);
        function swap(bool swap0to1, uint256 amountIn, uint256 amountOutMin, address to, uint256 deadline) external returns (uint256 amountOut);
        function readFromStorage(bytes32 slot_) external view returns (uint256 result_);
        function constantsView() external view returns (ConstantViews memory constantsView_);
        function constantsView2() external view returns (ConstantViews2 memory constantsView2_);
    }

    #[sol(rpc)]
    contract ICenterPrice {
        function centerPrice() external returns (uint256 price);
    }

    #[sol(rpc)]
    contract FluidLiquidity {
        function readFromStorage(bytes32 slot_) external view returns (uint256 result_);
    }

    #[sol(rpc)]
    contract IFluidLiquidityResolver {
        function getTotalAmounts(address token_) external view returns (uint256);
        function getConfigs2(address token_) external view returns (uint256);
        function getUserSupply(address user_, address token_) external view returns (uint256);
        function getUserBorrow(address user_, address token_) external view returns (uint256);
    }
}

fn scale_to_1e12(amount: U256, decimals: u8) -> U256 {
    if decimals == 12 {
        return amount;
    }
    if decimals < 12 {
        let mul = U256::from(10u64).pow(U256::from((12 - decimals) as u64));
        return amount.saturating_mul(mul);
    }
    let div = U256::from(10u64).pow(U256::from((decimals - 12) as u64));
    amount / div
}

fn unscale_from_1e12(amount_1e12: U256, decimals: u8) -> U256 {
    if decimals == 12 {
        return amount_1e12;
    }
    if decimals < 12 {
        let div = U256::from(10u64).pow(U256::from((12 - decimals) as u64));
        return amount_1e12 / div;
    }
    let mul = U256::from(10u64).pow(U256::from((decimals - 12) as u64));
    amount_1e12.saturating_mul(mul)
}

fn address_calc(deployed_from: Address, nonce: U256) -> Address {
    if nonce.is_zero() {
        return Address::ZERO;
    }
    let nonce_u64 = nonce.to::<u64>();
    let mut data: Vec<u8> = Vec::with_capacity(30);
    let from_bytes = deployed_from.as_slice();
    if nonce_u64 <= 0x7f {
        data.extend_from_slice(&[0xd6, 0x94]);
        data.extend_from_slice(from_bytes);
        data.push(nonce_u64 as u8);
    } else if nonce_u64 <= 0xff {
        data.extend_from_slice(&[0xd7, 0x94]);
        data.extend_from_slice(from_bytes);
        data.extend_from_slice(&[0x81, nonce_u64 as u8]);
    } else if nonce_u64 <= 0xffff {
        data.extend_from_slice(&[0xd8, 0x94]);
        data.extend_from_slice(from_bytes);
        data.push(0x82);
        data.extend_from_slice(&(nonce_u64 as u16).to_be_bytes());
    } else if nonce_u64 <= 0xffffff {
        data.extend_from_slice(&[0xd9, 0x94]);
        data.extend_from_slice(from_bytes);
        data.push(0x83);
        let n = nonce_u64 as u32;
        data.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    } else {
        data.extend_from_slice(&[0xda, 0x94]);
        data.extend_from_slice(from_bytes);
        data.push(0x84);
        data.extend_from_slice(&(nonce_u64 as u32).to_be_bytes());
    }
    let hash = alloy::primitives::keccak256(data);
    Address::from_slice(&hash.as_slice()[12..])
}

async fn fetch_block_timestamp<N, P>(provider: P, block_id: BlockId) -> u64
where
    N: Network,
    N::BlockResponse: BlockResponse,
    <N::BlockResponse as BlockResponse>::Header: BlockHeader,
    P: Provider<N> + Clone,
{
    if let Ok(Some(block)) = provider.get_block(block_id).await {
        return block.header().timestamp();
    }
    // Never substitute the local wall clock here: quoting / limit expansion /
    // interest accrual must be driven by the simulated block's timestamp.
    // Falling back to 0 keeps expansion and accrual at zero (conservative)
    // until the next snapshot/event carries a real timestamp.
    tracing::warn!(
        target: "amms::fluid_dex",
        "failed to fetch block timestamp for {:?}; using 0 (conservative)",
        block_id
    );
    0
}

/// Fetch the Fluid Liquidity Layer state words for one token and build the
/// [`LiquidityTokenState`] snapshot via the official [`FLUID_LIQUIDITY_RESOLVER`]
/// (layout-agnostic accessors — no hardcoded mapping slots). Missing/failed
/// reads degrade to zero, matching the legacy `.unwrap_or(U256::ZERO)` behavior.
async fn fetch_liquidity_token_state<N, P>(
    provider: P,
    pool: Address,
    token: Address,
    exchange_price_word: U256,
    block_number: BlockId,
) -> LiquidityTokenState
where
    N: Network,
    P: Provider<N> + Clone,
{
    let resolver = IFluidLiquidityResolver::new(FLUID_LIQUIDITY_RESOLVER, provider);
    let total_amounts = resolver
        .getTotalAmounts(token)
        .block(block_number)
        .call()
        .await
        .unwrap_or(U256::ZERO);
    let user_supply = resolver
        .getUserSupply(pool, token)
        .block(block_number)
        .call()
        .await
        .unwrap_or(U256::ZERO);
    let user_borrow = resolver
        .getUserBorrow(pool, token)
        .block(block_number)
        .call()
        .await
        .unwrap_or(U256::ZERO);
    let configs2 = resolver
        .getConfigs2(token)
        .block(block_number)
        .call()
        .await
        .unwrap_or(U256::ZERO);
    LiquidityTokenState::from_words(
        exchange_price_word,
        total_amounts,
        user_supply,
        user_borrow,
        configs2,
    )
}

/// Multicall3 canonical deployment (same address on every Fluid DEX chain).
const FLUID_MULTICALL3_ADDRESS: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

sol! {
    #[sol(rpc)]
    interface IFluidMulticall3 {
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
}

/// Decode a `uint256` result from a Multicall3 sub-call; a failed/empty call
/// degrades to zero, matching the legacy per-call `.unwrap_or(U256::ZERO)`.
fn fluid_multicall_u256(result: &IFluidMulticall3::Result) -> U256 {
    if !result.success || result.returnData.len() < 32 {
        return U256::ZERO;
    }
    U256::from_be_slice(&result.returnData[..32])
}

fn calc_amount_out(amount_in: U256, reserve_in: U256, reserve_out: U256, fee_1e6: U256) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
        return U256::ZERO;
    }
    let one = U256::from(1_000_000u64);
    let fee_multiplier = one.saturating_sub(fee_1e6);
    let amount_in_with_fee = amount_in.saturating_mul(fee_multiplier) / one;
    (amount_in_with_fee.saturating_mul(reserve_out))
        / (reserve_in.saturating_add(amount_in_with_fee))
}

fn mask(bits: u32) -> U256 {
    if bits == 256 {
        return U256::MAX;
    }
    (U256::ONE << bits) - U256::ONE
}

fn from_big_number(value: U256) -> U256 {
    let exponent_mask = U256::from(0xFFu64);
    let exponent = (value & exponent_mask).to::<u64>();
    let coefficient = value >> 8;
    coefficient << exponent
}

fn decode_price_from_dex_variables(dex_variables: U256, shift: u32) -> U256 {
    let x40 = U256::MAX >> 216;
    let raw = (dex_variables >> shift) & x40;
    from_big_number(raw)
}

fn decode_liquidity_utilization(exchange_price_word: U256) -> U256 {
    (exchange_price_word >> 30u32) & mask(14)
}

fn price_diff_check(old_price: U256, new_price: U256) -> bool {
    if old_price.is_zero() || new_price.is_zero() {
        return false;
    }

    // Solidity: priceDiff_ = int(1e18) - int((oldPrice_ * 1e18) / newPrice_)
    let scale = U256::from(1_000_000_000_000_000_000u64);
    let ratio = old_price.saturating_mul(scale) / new_price;
    let price_diff = I256::from_raw(scale) - I256::from_raw(ratio);

    // Solidity check: if (priceDiff_ > 5e16 || priceDiff_ < -5e16)
    let limit = I256::from_raw(U256::from(50_000_000_000_000_000u64));
    price_diff <= limit && price_diff >= -limit
}

/// Integer square root using Newton's method
fn integer_sqrt(n: U256) -> U256 {
    if n.is_zero() {
        return U256::ZERO;
    }
    if n < U256::from(4) {
        return U256::ONE;
    }

    // Initial guess: 2^((log2(n) + 1) / 2)
    let mut x = n;
    let mut y = (x + U256::ONE) >> 1;

    while y < x {
        x = y;
        y = (x + n / x) >> 1;
    }

    x
}

/// Fluid DEX token limit data for borrowable/withdrawable checks
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenLimitData {
    /// Available amount at sync time (in token decimals)
    pub available: U256,
    /// Maximum amount after full expansion (in token decimals)
    pub expands_to: U256,
    /// Duration in seconds for full expansion
    pub expand_duration: u64,
}

impl TokenLimitData {
    /// Calculate the current available limit considering time expansion
    pub fn get_expanded_limit(&self, sync_time: u64, current_time: u64) -> U256 {
        if current_time <= sync_time {
            return self.available;
        }

        let elapsed = current_time.saturating_sub(sync_time);

        // If almost no time elapsed (<10s), return available
        if elapsed < 10 {
            return self.available;
        }

        // If duration passed, return max
        if self.expand_duration == 0 || elapsed >= self.expand_duration {
            return self.expands_to;
        }

        // Linear interpolation
        let diff = self.expands_to.saturating_sub(self.available);
        let expanded = diff * U256::from(elapsed) / U256::from(self.expand_duration);
        self.available.saturating_add(expanded)
    }
}

// ---------------------------------------------------------------------------
// Fluid Liquidity Layer state (utilization cap / operate guards)
// ---------------------------------------------------------------------------
//
// Liquidity Layer storage words (`totalAmounts`, `userSupplyData[user][token]`,
// `userBorrowData[user][token]`, `configs2[token]`) are read through the
// official `IFluidLiquidityResolver` (`FLUID_LIQUIDITY_RESOLVER`), whose
// getters wrap the `LiquiditySlotsLink` mapping slots. This avoids hardcoding
// slot numbers here: a Liquidity layout upgrade only requires the resolver
// (deployed by Fluid alongside the upgrade at the same CREATE2 address across
// chains) to be updated, not this crate.


/// Decode a BigMathMinified amount word (`coef << exponent`, 8-bit exponent).
fn decode_big_number(raw: U256) -> U256 {
    let exponent = (raw & U256::from(0xFFu64)).to::<usize>();
    let coefficient = raw >> 8;
    coefficient << exponent
}

/// Ceiling division (`FixedPointMathLib.mulDivUp` semantics for raw amounts).
fn ceil_div(numerator: U256, denominator: U256) -> U256 {
    if denominator.is_zero() {
        return U256::ZERO;
    }
    let quotient = numerator / denominator;
    if numerator % denominator == U256::ZERO {
        quotient
    } else {
        quotient + U256::ONE
    }
}

/// Snapshot of one token's Fluid Liquidity Layer state at the pool snapshot block.
///
/// `FluidDexT1._swapIn` calls `LIQUIDITY.operate()` for the output token
/// (withdraw collaterals / borrow debt) and then `_utilizationVerify`, which
/// reverts with `DexT1__LiquidityLayerTokenUtilizationCapReached` (51011) when
/// the stored utilization exceeds the configured limit. Reproducing that needs
/// the Liquidity Layer totals, exchange prices and update-threshold rules for
/// the token, plus the pool's own user mode (with/without interest).
///
/// `is_available()` is false for legacy serialized snapshots that never fetched
/// these words, so quoting falls back to the stored-utilization-only check.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiquidityTokenState {
    /// Decoded from `exchangePricesAndConfig`.
    #[serde(default)]
    pub borrow_rate: u16,
    #[serde(default)]
    pub fee: u16,
    #[serde(default)]
    pub utilization: u16,
    #[serde(default)]
    pub update_threshold: u16,
    #[serde(default)]
    pub last_update_timestamp: u64,
    #[serde(default)]
    pub supply_exchange_price: u64,
    #[serde(default)]
    pub borrow_exchange_price: u64,
    #[serde(default)]
    pub supply_ratio: u16,
    #[serde(default)]
    pub borrow_ratio: u16,
    #[serde(default)]
    pub uses_configs2: bool,
    /// `configs2 & 0x3fff` — max utilization cap (1e4 = 100%) when `uses_configs2`.
    #[serde(default)]
    pub max_utilization: u16,
    /// Decoded `totalAmounts` (raw amounts for with-interest buckets in token base units).
    #[serde(default)]
    pub supply_with_interest: U256,
    #[serde(default)]
    pub supply_interest_free: U256,
    #[serde(default)]
    pub borrow_with_interest: U256,
    #[serde(default)]
    pub borrow_interest_free: U256,
    /// Pool user mode bit in `_userSupplyData`/`_userBorrowData` (true = with interest).
    #[serde(default)]
    pub user_supply_with_interest: bool,
    #[serde(default)]
    pub user_borrow_with_interest: bool,
    /// True when the pool's own `_userSupplyData` / `_userBorrowData` word was
    /// non-zero (position defined in the Liquidity Layer). False for legacy
    /// serialized snapshots, where user-level limit checks are skipped.
    #[serde(default)]
    pub user_supply_available: bool,
    #[serde(default)]
    pub user_borrow_available: bool,
    // --- Pool's own supply position (`_userSupplyData[pool][token]`) ---
    #[serde(default)]
    pub user_supply_raw: U256,
    #[serde(default)]
    pub user_withdrawal_limit: U256,
    #[serde(default)]
    pub user_supply_last_update: u64,
    #[serde(default)]
    pub user_supply_expand_percent: u16,
    #[serde(default)]
    pub user_supply_expand_duration: u32,
    #[serde(default)]
    pub user_supply_base_limit: U256,
    #[serde(default)]
    pub user_decay_amount: U256,
    #[serde(default)]
    pub user_decay_duration_cps: u16,
    #[serde(default)]
    pub user_supply_pause_mode: u8,
    // --- Pool's own borrow position (`_userBorrowData[pool][token]`) ---
    #[serde(default)]
    pub user_borrow_raw: U256,
    #[serde(default)]
    pub user_borrow_limit: U256,
    #[serde(default)]
    pub user_borrow_last_update: u64,
    #[serde(default)]
    pub user_borrow_expand_percent: u16,
    #[serde(default)]
    pub user_borrow_expand_duration: u32,
    #[serde(default)]
    pub user_borrow_base_limit: U256,
    #[serde(default)]
    pub user_borrow_max_limit: U256,
    #[serde(default)]
    pub user_borrow_pause_mode: u8,
}

impl LiquidityTokenState {
    /// Build from the raw Liquidity Layer storage words.
    pub fn from_words(
        exchange_prices_and_config: U256,
        total_amounts: U256,
        user_supply_data: U256,
        user_borrow_data: U256,
        configs2: U256,
    ) -> Self {
        let bits = |word: U256, shift: u32, width: u32| -> U256 { (word >> shift) & mask(width) };
        let as_u16 = |value: U256| -> u16 { u16::try_from(value.to::<u64>()).unwrap_or(u16::MAX) };
        let as_u64 = |value: U256| -> u64 { value.to::<u64>() };
        Self {
            borrow_rate: as_u16(bits(exchange_prices_and_config, 0, 16)),
            fee: as_u16(bits(exchange_prices_and_config, 16, 14)),
            utilization: as_u16(bits(exchange_prices_and_config, 30, 14)),
            update_threshold: as_u16(bits(exchange_prices_and_config, 44, 14)),
            last_update_timestamp: as_u64(bits(exchange_prices_and_config, 58, 33)),
            supply_exchange_price: as_u64(bits(exchange_prices_and_config, 91, 64)),
            borrow_exchange_price: as_u64(bits(exchange_prices_and_config, 155, 64)),
            supply_ratio: as_u16(bits(exchange_prices_and_config, 219, 15)),
            borrow_ratio: as_u16(bits(exchange_prices_and_config, 234, 15)),
            uses_configs2: bits(exchange_prices_and_config, 249, 1) == U256::ONE,
            max_utilization: as_u16(bits(configs2, 0, 14)),
            supply_with_interest: decode_big_number(bits(total_amounts, 0, 64)),
            supply_interest_free: decode_big_number(bits(total_amounts, 64, 64)),
            borrow_with_interest: decode_big_number(bits(total_amounts, 128, 64)),
            borrow_interest_free: decode_big_number(bits(total_amounts, 192, 64)),
            user_supply_with_interest: (user_supply_data & U256::ONE) == U256::ONE,
            user_borrow_with_interest: (user_borrow_data & U256::ONE) == U256::ONE,
            user_supply_available: !user_supply_data.is_zero(),
            user_borrow_available: !user_borrow_data.is_zero(),
            user_supply_raw: decode_big_number(bits(user_supply_data, 1, 64)),
            user_withdrawal_limit: decode_big_number(bits(user_supply_data, 65, 64)),
            user_supply_last_update: as_u64(bits(user_supply_data, 129, 33)),
            user_supply_expand_percent: as_u16(bits(user_supply_data, 162, 14)),
            user_supply_expand_duration: bits(user_supply_data, 176, 24).to::<u32>(),
            user_supply_base_limit: decode_big_number(bits(user_supply_data, 200, 18)),
            user_decay_amount: decode_big_number(bits(user_supply_data, 218, 26)),
            user_decay_duration_cps: as_u16(bits(user_supply_data, 244, 10)),
            user_supply_pause_mode: bits(user_supply_data, 254, 2).to::<u8>(),
            user_borrow_raw: decode_big_number(bits(user_borrow_data, 1, 64)),
            user_borrow_limit: decode_big_number(bits(user_borrow_data, 65, 64)),
            user_borrow_last_update: as_u64(bits(user_borrow_data, 129, 33)),
            user_borrow_expand_percent: as_u16(bits(user_borrow_data, 162, 14)),
            user_borrow_expand_duration: bits(user_borrow_data, 176, 24).to::<u32>(),
            user_borrow_base_limit: decode_big_number(bits(user_borrow_data, 200, 18)),
            user_borrow_max_limit: decode_big_number(bits(user_borrow_data, 218, 18)),
            user_borrow_pause_mode: bits(user_borrow_data, 254, 2).to::<u8>(),
        }
    }

    /// Whether the state words were ever fetched (non-zero exchange prices).
    pub fn is_available(&self) -> bool {
        self.supply_exchange_price != 0 || self.borrow_exchange_price != 0
    }

    /// Mirrors `LiquidityCalcs.calcExchangePrices` at `block_timestamp`.
    fn accrued_exchange_prices(&self, block_timestamp: u64) -> (U256, U256) {
        const SECONDS_PER_YEAR: u64 = 365 * 86_400;
        const FOUR_DECIMALS: u64 = 10_000;

        let mut supply = U256::from(self.supply_exchange_price);
        let mut borrow = U256::from(self.borrow_exchange_price);
        if supply.is_zero() || borrow.is_zero() {
            return (supply, borrow);
        }
        let seconds = block_timestamp.saturating_sub(self.last_update_timestamp);
        if seconds == 0 || self.borrow_rate == 0 || self.borrow_ratio == 1 {
            return (supply, borrow);
        }

        let four = U256::from(FOUR_DECIMALS);
        let one_e27 = U256::from(10u64).pow(U256::from(27u64));
        let seconds_u = U256::from(seconds);
        let year_scaled = U256::from(SECONDS_PER_YEAR) * four;

        // Borrow exchange price accrues at the borrow rate (rounded up).
        borrow += (borrow * U256::from(self.borrow_rate) * seconds_u + year_scaled - U256::ONE)
            / year_scaled;

        // Supply exchange price earns borrow interest * supply/borrow ratios - fee.
        if self.supply_ratio == 1 {
            return (supply, borrow);
        }
        let utilization = U256::from(self.utilization);
        let supply_ratio_half = U256::from(self.supply_ratio >> 1);
        let mut ratio_supply_yield = if (self.supply_ratio & 1) == 1 {
            if supply_ratio_half.is_zero() {
                return (supply, borrow);
            }
            let inv = U256::from(10u64).pow(U256::from(31u64)) / supply_ratio_half;
            utilization * (one_e27 + inv) / four
        } else {
            (one_e27 * utilization * (four + supply_ratio_half)) / (four * four)
        };
        let borrow_ratio_half = U256::from(self.borrow_ratio >> 1);
        let borrow_ratio_yield = if (self.borrow_ratio & 1) == 1 {
            (borrow_ratio_half * one_e27) / (four + borrow_ratio_half)
        } else {
            one_e27 - (borrow_ratio_half * one_e27) / (four + borrow_ratio_half)
        };
        ratio_supply_yield =
            (four * ratio_supply_yield * borrow_ratio_yield) / U256::from(10u64).pow(U256::from(54u64));
        let fee = U256::from(self.fee);
        let rate_factor =
            U256::from(self.borrow_rate) * ratio_supply_yield * (four.saturating_sub(fee));
        let denominator = U256::from(SECONDS_PER_YEAR) * four * four * four;
        supply += (supply * rate_factor * seconds_u) / denominator;
        (supply, borrow)
    }

    /// Total supply / borrow scaled to the common precision used by
    /// `Liquidity.operate()` for utilization and ratio computation: the
    /// with-interest buckets are scaled by their exchange prices, the
    /// interest-free buckets by `EXCHANGE_PRICES_PRECISION` (1e12).
    fn scaled_totals(
        supply_with_interest: U256,
        supply_interest_free: U256,
        borrow_with_interest: U256,
        borrow_interest_free: U256,
        supply_ep: U256,
        borrow_ep: U256,
    ) -> (U256, U256) {
        let scale_1e12 = U256::from(10u64).pow(U256::from(12u64));
        let supply_total = supply_with_interest * supply_ep + supply_interest_free * scale_1e12;
        let borrow_total = borrow_with_interest * borrow_ep + borrow_interest_free * scale_1e12;
        (supply_total, borrow_total)
    }

    /// Utilization in 1e4 units (`borrow * 1e4 / supply`, 0 when no supply).
    fn utilization_from_totals(supply_total: U256, borrow_total: U256) -> U256 {
        if supply_total.is_zero() {
            U256::ZERO
        } else {
            borrow_total * U256::from(10_000u64) / supply_total
        }
    }

    /// Storage write decision for `exchangePricesAndConfig` inside
    /// `Liquidity.operate()`: persisted only when the last write is older than
    /// a day or utilization / supplyRatio / borrowRatio moved beyond the
    /// token's `updateThreshold` (a flipped ratio direction bit always writes).
    fn should_persist_config(
        &self,
        block_timestamp: u64,
        new_utilization: U256,
        new_supply_ratio: U256,
        new_borrow_ratio: U256,
    ) -> bool {
        if block_timestamp > self.last_update_timestamp.saturating_add(86_400) {
            return true;
        }
        let abs_diff = |a: U256, b: U256| if a > b { a - b } else { b - a };
        let threshold = U256::from(self.update_threshold);
        if abs_diff(new_utilization, U256::from(self.utilization)) > threshold {
            return true;
        }
        let ratio_changed = |new_ratio: U256, old_ratio: u16| -> bool {
            let old_ratio = U256::from(old_ratio);
            if (new_ratio & U256::ONE) == (old_ratio & U256::ONE) {
                abs_diff(new_ratio >> 1usize, old_ratio >> 1usize) > threshold
            } else {
                true
            }
        };
        ratio_changed(new_supply_ratio, self.supply_ratio)
            || ratio_changed(new_borrow_ratio, self.borrow_ratio)
    }

    /// Mirrors `LiquidityCalcs.calcWithdrawalLimitBeforeOperate` (including the
    /// decayed checkpoint part done in `_supplyOrWithdraw` before the call).
    /// Returns `(withdrawal_limit_before, decayed_decay_amount,
    /// leftover_decay_duration_cps)`, amounts in raw units for with-interest
    /// mode and normal units for interest-free mode.
    fn user_withdrawal_limit_before(&self, block_timestamp: u64) -> (U256, U256, u16) {
        const DECAY_CHECKPOINT_DURATION_SCALED_X10: u64 = 36;
        const FOUR_DECIMALS: u64 = 10_000;

        let mut decay_amount = self.user_decay_amount;
        let mut decay_cps_left = self.user_decay_duration_cps;
        if decay_amount > U256::ZERO && decay_cps_left > 0 {
            let now_cp = U256::from(block_timestamp) * U256::from(10u64)
                / U256::from(DECAY_CHECKPOINT_DURATION_SCALED_X10);
            let last_cp = U256::from(self.user_supply_last_update) * U256::from(10u64)
                / U256::from(DECAY_CHECKPOINT_DURATION_SCALED_X10);
            let decayed_cps = now_cp.saturating_sub(last_cp);
            let duration = U256::from(decay_cps_left);
            if decayed_cps < duration {
                decay_amount -= (decay_amount * decayed_cps) / duration;
                // leftover duration in checkpoints drives how fast the
                // remaining decay (and thus the pushed-down limit) recovers
                decay_cps_left = (duration - decayed_cps).to::<u16>();
            } else {
                decay_amount = U256::ZERO;
                decay_cps_left = 0;
            }
        }

        if self.user_withdrawal_limit.is_zero() {
            // withdrawal limit not activated -> max withdrawal allowed
            return (U256::ZERO, decay_amount, decay_cps_left);
        }

        let user_supply = self.user_supply_raw;
        let max_withdrawable = U256::from(self.user_supply_expand_percent) * user_supply
            / U256::from(FOUR_DECIMALS);
        let elapsed = block_timestamp.saturating_sub(self.user_supply_last_update);
        let expand_duration = U256::from(self.user_supply_expand_duration.max(1));
        let decrease = (max_withdrawable * U256::from(elapsed)) / expand_duration;
        let mut limit = self.user_withdrawal_limit.saturating_sub(decrease);
        let min_limit = user_supply.saturating_sub(max_withdrawable);
        if min_limit > limit {
            limit = min_limit;
        }
        (limit, decay_amount, decay_cps_left)
    }

    /// Mirrors `LiquidityCalcs.calcWithdrawalLimitAfterOperate`.
    fn user_withdrawal_limit_after(&self, new_user_supply: U256, before_limit: U256) -> U256 {
        if new_user_supply < self.user_supply_base_limit {
            return U256::ZERO;
        }
        let min_limit = new_user_supply
            - (new_user_supply * U256::from(self.user_supply_expand_percent)
                / U256::from(10_000u64));
        if min_limit > before_limit {
            min_limit
        } else {
            before_limit
        }
    }

    /// Mirrors `LiquidityCalcs.calcBorrowLimitBeforeOperate`.
    fn user_borrow_limit_before(&self, block_timestamp: u64) -> U256 {
        let four = U256::from(10_000u64);
        let borrow = self.user_borrow_raw;
        let max_expansion = borrow * U256::from(self.user_borrow_expand_percent) / four;
        let max_expanded = borrow + max_expansion;
        let elapsed = block_timestamp.saturating_sub(self.user_borrow_last_update);
        let expand_duration = U256::from(self.user_borrow_expand_duration.max(1));
        let mut limit = (max_expansion * U256::from(elapsed)) / expand_duration
            + self.user_borrow_limit;
        if limit > max_expanded {
            limit = max_expanded;
        }
        if limit < self.user_borrow_base_limit {
            return self.user_borrow_base_limit;
        }
        if limit > self.user_borrow_max_limit {
            return self.user_borrow_max_limit;
        }
        limit
    }

    /// Mirrors `LiquidityCalcs.calcBorrowLimitAfterOperate`.
    fn user_borrow_limit_after(&self, new_user_borrow: U256, before_limit: U256) -> U256 {
        let four = U256::from(10_000u64);
        let mut full =
            new_user_borrow + (new_user_borrow * U256::from(self.user_borrow_expand_percent)) / four;
        if full < self.user_borrow_base_limit {
            return self.user_borrow_base_limit;
        }
        if full > self.user_borrow_max_limit {
            full = self.user_borrow_max_limit;
        }
        if before_limit > full {
            full
        } else {
            before_limit
        }
    }

    /// `_isUserSupplyOperationPaused`: pause mode 1 = withdraw/payback,
    /// 2 = all, 3 = supply/borrow.
    fn user_supply_paused(&self, is_supply: bool) -> bool {
        let mode = self.user_supply_pause_mode;
        mode == 2 || (is_supply && mode == 3) || (!is_supply && mode == 1)
    }

    /// `_isUserBorrowOperationPaused`.
    fn user_borrow_paused(&self, is_borrow: bool) -> bool {
        let mode = self.user_borrow_pause_mode;
        mode == 2 || (is_borrow && mode == 3) || (!is_borrow && mode == 1)
    }

    /// Replays the `_userSupplyData` bookkeeping of `_supplyOrWithdraw` after
    /// an own-position operate: user supply amount, withdrawal limit
    /// (before/after expansion + decay push-down / excess-deposit decay), and
    /// last-update timestamp. Storage BigMath rounding is omitted (relative
    /// error < 2^-49), which is far below any limit granularity.
    fn apply_user_supply_operate(
        &mut self,
        supply_amount: I256,
        supply_ep: U256,
        block_timestamp: u64,
    ) {
        const TOTAL_DECAY_CHECKPOINTS: u64 = 1_000;
        const MIN_DECAY_DURATION_CHECKPOINTS: u64 = 80;

        let scale_1e12 = U256::from(10u64).pow(U256::from(12u64));
        let amount = supply_amount.unsigned_abs();
        let raw_delta = if self.user_supply_with_interest {
            if supply_amount.is_positive() {
                (amount * scale_1e12) / supply_ep
            } else {
                ceil_div(amount * scale_1e12, supply_ep)
            }
        } else {
            amount
        };

        let (mut limit_before, mut decay_amount, mut decay_cps) =
            self.user_withdrawal_limit_before(block_timestamp);
        let old_supply = self.user_supply_raw;
        let new_supply = if supply_amount.is_positive() {
            old_supply.saturating_add(raw_delta)
        } else {
            old_supply.saturating_sub(raw_delta)
        };

        let mut check_decay_expansion = false;
        if supply_amount.is_negative() && decay_amount > U256::ZERO {
            // Withdrawal covered by decaying excess deposit pushes the limit down.
            check_decay_expansion = true;
            if raw_delta > decay_amount {
                limit_before = limit_before.saturating_sub(decay_amount);
                decay_amount = U256::ZERO;
            } else {
                limit_before = limit_before.saturating_sub(raw_delta);
                decay_amount -= raw_delta;
            }
        }

        let limit_after = self.user_withdrawal_limit_after(new_supply, limit_before);
        if limit_after.is_zero() {
            decay_amount = U256::ZERO;
            decay_cps = 0;
        } else if limit_before != limit_after {
            if supply_amount.is_positive() {
                let mut reference = limit_before;
                if reference.is_zero() {
                    reference = self.user_supply_base_limit;
                }
                if limit_after > reference {
                    let new_decay = limit_after - reference;
                    let denom = decay_amount + new_decay;
                    let mut cps = (U256::from(decay_cps) * decay_amount
                        + U256::from(TOTAL_DECAY_CHECKPOINTS) * new_decay)
                        / denom;
                    if cps < U256::from(MIN_DECAY_DURATION_CHECKPOINTS) {
                        cps = U256::from(MIN_DECAY_DURATION_CHECKPOINTS);
                    }
                    decay_cps = cps.to::<u16>();
                    decay_amount += new_decay;
                } else {
                    decay_amount = U256::ZERO;
                    decay_cps = 0;
                }
            } else if check_decay_expansion {
                // Ref #43681765878: only a decay-covered withdrawal
                // (decayAmount > 0 before the operate) whose limit did not end
                // up at the pushed-down target gets the leftover added back.
                let not_pushed_down = limit_after.saturating_sub(limit_before);
                decay_amount += not_pushed_down;
            }
        }

        if decay_amount < U256::from(10u64) {
            decay_amount = U256::ZERO;
            decay_cps = 0;
        } else if decay_cps == 0 {
            decay_cps = 1;
        } else if decay_cps > TOTAL_DECAY_CHECKPOINTS as u16 {
            decay_cps = TOTAL_DECAY_CHECKPOINTS as u16;
        }

        self.user_supply_raw = new_supply;
        self.user_withdrawal_limit = limit_after;
        self.user_supply_last_update = block_timestamp;
        self.user_decay_amount = decay_amount;
        self.user_decay_duration_cps = decay_cps;
    }

    /// Replays the `_userBorrowData` bookkeeping of `_borrowOrPayback`.
    fn apply_user_borrow_operate(
        &mut self,
        borrow_amount: I256,
        borrow_ep: U256,
        block_timestamp: u64,
    ) {
        let scale_1e12 = U256::from(10u64).pow(U256::from(12u64));
        let amount = borrow_amount.unsigned_abs();
        let raw_delta = if self.user_borrow_with_interest {
            if borrow_amount.is_positive() {
                // borrow: normal -> raw, rounds up
                ceil_div(amount * scale_1e12, borrow_ep)
            } else {
                // payback: normal -> raw, rounds down
                (amount * scale_1e12) / borrow_ep
            }
        } else {
            amount
        };

        let limit_before = self.user_borrow_limit_before(block_timestamp);
        let old_borrow = self.user_borrow_raw;
        let new_borrow = if borrow_amount.is_positive() {
            old_borrow.saturating_add(raw_delta)
        } else {
            old_borrow.saturating_sub(raw_delta)
        };
        let limit_after = self.user_borrow_limit_after(new_borrow, limit_before);
        self.user_borrow_raw = new_borrow;
        self.user_borrow_limit = limit_after;
        self.user_borrow_last_update = block_timestamp;
    }

    /// Apply the authoritative packed storage words emitted by a Liquidity
    /// Layer `LogOperate` event:
    /// * `total_amounts` — the four 64-bit BigMath buckets (with/without
    ///   interest supply/borrow) written to `_totalAmounts[token]`;
    /// * `exchange_prices_and_config` — the updated `exchangePricesAndConfig`
    ///   word (exchange prices are always refreshed in the event; the config
    ///   fields reflect what is in storage after this operate: persisted values
    ///   when the storage-write rule fired, otherwise the previous stored ones).
    ///
    /// The event is emitted after every successful `operate()`, so these words
    /// are the exact token-global state at the block — no rounding/mode
    /// reconstruction needed. Own-position user bookkeeping is replayed
    /// separately by [`Self::apply_user_supply_operate`] /
    /// [`Self::apply_user_borrow_operate`].
    pub(crate) fn apply_event_words(
        &mut self,
        total_amounts: U256,
        exchange_prices_and_config: U256,
    ) {
        let bits = |word: U256, shift: u32, width: u32| -> U256 { (word >> shift) & mask(width) };
        let as_u16 = |value: U256| -> u16 { u16::try_from(value.to::<u64>()).unwrap_or(u16::MAX) };
        let as_u64 = |value: U256| -> u64 { value.to::<u64>() };

        self.supply_with_interest = decode_big_number(bits(total_amounts, 0, 64));
        self.supply_interest_free = decode_big_number(bits(total_amounts, 64, 64));
        self.borrow_with_interest = decode_big_number(bits(total_amounts, 128, 64));
        self.borrow_interest_free = decode_big_number(bits(total_amounts, 192, 64));

        self.borrow_rate = as_u16(bits(exchange_prices_and_config, 0, 16));
        self.fee = as_u16(bits(exchange_prices_and_config, 16, 14));
        self.utilization = as_u16(bits(exchange_prices_and_config, 30, 14));
        self.update_threshold = as_u16(bits(exchange_prices_and_config, 44, 14));
        self.last_update_timestamp = as_u64(bits(exchange_prices_and_config, 58, 33));
        self.supply_exchange_price = as_u64(bits(exchange_prices_and_config, 91, 64));
        self.borrow_exchange_price = as_u64(bits(exchange_prices_and_config, 155, 64));
        self.supply_ratio = as_u16(bits(exchange_prices_and_config, 219, 15));
        self.borrow_ratio = as_u16(bits(exchange_prices_and_config, 234, 15));
        self.uses_configs2 = bits(exchange_prices_and_config, 249, 1) == U256::ONE;
    }
}

/// Supply ratio stored in `exchangePricesAndConfig` (15 bits) — mirrors the
/// Liquidity `operate()` computation.
fn liquidity_supply_ratio(supply_with_interest: U256, supply_interest_free: U256) -> U256 {
    let four = U256::from(10_000u64);
    if supply_with_interest > supply_interest_free {
        (supply_interest_free * four / supply_with_interest) << 1usize
    } else if supply_with_interest < supply_interest_free {
        (((supply_with_interest * four + supply_interest_free - U256::ONE)
            / supply_interest_free)
            << 1usize)
            | U256::ONE
    } else if !supply_with_interest.is_zero() {
        four << 1usize
    } else {
        U256::ZERO
    }
}

/// Borrow ratio stored in `exchangePricesAndConfig` (15 bits).
fn liquidity_borrow_ratio(borrow_with_interest: U256, borrow_interest_free: U256) -> U256 {
    let four = U256::from(10_000u64);
    if borrow_with_interest > borrow_interest_free {
        (borrow_interest_free * four / borrow_with_interest) << 1usize
    } else if borrow_with_interest < borrow_interest_free {
        ((borrow_with_interest * four / borrow_interest_free) << 1usize) | U256::ONE
    } else if !borrow_with_interest.is_zero() {
        four << 1usize
    } else {
        U256::ZERO
    }
}

#[derive(Debug, Clone, Copy)]
struct SwapCalc {
    amount_out: U256,
    amount_out_1e12: U256,
    amount_in_col_net: U256,
    amount_out_col: U256,
    amount_in_debt_net: U256,
    amount_out_debt: U256,
    swap0to1: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FluidDexPool {
    pub address: Address,
    #[serde(default)]
    pub last_synced_block: u64,
    pub token_a: Token,
    pub token_b: Token,
    #[serde(default)]
    pub fee_1e6: u32,
    #[serde(default)]
    pub center_price_1e27: U256,
    #[serde(default)]
    pub last_stored_price_1e27: U256,
    #[serde(default)]
    pub upper_range_1e27: U256,
    #[serde(default)]
    pub lower_range_1e27: U256,
    #[serde(default)]
    pub upper_range_pct_1e6: U256,
    #[serde(default)]
    pub lower_range_pct_1e6: U256,
    #[serde(default)]
    pub upper_threshold_pct_1e3: U256,
    #[serde(default)]
    pub lower_threshold_pct_1e3: U256,
    #[serde(default)]
    pub token0_real_reserves_1e12: U256,
    #[serde(default)]
    pub token1_real_reserves_1e12: U256,
    #[serde(default)]
    pub token0_imag_reserves_1e12: U256,
    #[serde(default)]
    pub token1_imag_reserves_1e12: U256,
    /// Collateral pool reserves (for dual-pool routing)
    #[serde(default)]
    pub col_token0_real_1e12: U256,
    #[serde(default)]
    pub col_token1_real_1e12: U256,
    #[serde(default)]
    pub col_token0_imag_1e12: U256,
    #[serde(default)]
    pub col_token1_imag_1e12: U256,
    /// Debt pool reserves (for dual-pool routing)
    #[serde(default)]
    pub debt_token0_real_1e12: U256,
    #[serde(default)]
    pub debt_token1_real_1e12: U256,
    #[serde(default)]
    pub debt_token0_imag_1e12: U256,
    #[serde(default)]
    pub debt_token1_imag_1e12: U256,
    /// Actual token debt (for debt pool health checks)
    #[serde(default)]
    pub debt0_1e12: U256,
    #[serde(default)]
    pub debt1_1e12: U256,
    /// Borrowable limits (for output token)
    #[serde(default)]
    pub borrowable_token0: TokenLimitData,
    #[serde(default)]
    pub borrowable_token1: TokenLimitData,
    /// Withdrawable limits (for output token)
    #[serde(default)]
    pub withdrawable_token0: TokenLimitData,
    #[serde(default)]
    pub withdrawable_token1: TokenLimitData,
    /// Timestamp when limits were synced (Unix seconds)
    #[serde(default)]
    pub limits_sync_time: u64,
    #[serde(default)]
    pub token_a_price: f64,
    #[serde(default)]
    pub token_b_price: f64,
    #[serde(default)]
    pub revenue_cut_1e8: U256,
    #[serde(default)]
    pub is_swap_paused: bool,
    #[serde(default)]
    pub is_smart_collateral_enabled: bool,
    #[serde(default)]
    pub is_smart_debt_enabled: bool,
    #[serde(default)]
    pub liquidity_address: Address,
    #[serde(default)]
    pub deployer_contract: Address,
    #[serde(default)]
    pub exchange_price_token0_slot: B256,
    #[serde(default)]
    pub exchange_price_token1_slot: B256,
    #[serde(default)]
    pub token0_utilization: U256,
    #[serde(default)]
    pub token1_utilization: U256,
    #[serde(default)]
    pub utilization_limit_token0: U256,
    #[serde(default)]
    pub utilization_limit_token1: U256,
    /// Fluid Liquidity Layer state for token0 / token1 (utilization cap modeling).
    #[serde(default)]
    pub liquidity_token0: LiquidityTokenState,
    #[serde(default)]
    pub liquidity_token1: LiquidityTokenState,
    /// True while `liquidity_token0/1` carry un-anchored realtime deltas
    /// (`LogOperate` events applied since the last Liquidity Layer snapshot).
    /// While set, quoting keeps a conservative band below the utilization cap
    /// because global totals may have moved unseen by the tracked deltas.
    #[serde(default)]
    pub liquidity_state_dirty: bool,
    #[serde(default)]
    pub last_swap_timestamp: u64,
    #[serde(default)]
    pub last_synced_block_timestamp: u64,
    #[serde(default)]
    pub older_price_1e27: U256,
    #[serde(default)]
    pub last_center_price_1e27: U256,
    #[serde(default)]
    pub range_shift: U256,
    #[serde(default)]
    pub threshold_shift: U256,
    #[serde(default)]
    pub center_price_shift: U256,
    #[serde(skip)]
    pub reserves_resolver: Address,
}

impl FluidDexPool {
    pub fn new(address: Address, resolver: Address) -> Self {
        Self {
            address,
            token_a_price: 0.0,
            token_b_price: 0.0,
            reserves_resolver: resolver,
            ..Default::default()
        }
    }

    fn refresh_prices(&mut self) {
        let (r0_u256, r1_u256) = self.total_imag_reserves();
        let Ok(r0) = u256_to_float(r0_u256) else {
            return;
        };
        let Ok(r1) = u256_to_float(r1_u256) else {
            return;
        };

        if r0.is_zero() || r1.is_zero() {
            return;
        }

        self.token_a_price = (r1.clone() / r0.clone()).to_f64();
        self.token_b_price = (r0 / r1).to_f64();
    }

    fn total_imag_reserves(&self) -> (U256, U256) {
        if self.token0_imag_reserves_1e12.is_zero() || self.token1_imag_reserves_1e12.is_zero() {
            (
                self.token0_real_reserves_1e12,
                self.token1_real_reserves_1e12,
            )
        } else {
            (
                self.token0_imag_reserves_1e12,
                self.token1_imag_reserves_1e12,
            )
        }
    }

    fn calc_shifting_done(current: U256, old: U256, time_passed: u64, shift_duration: u64) -> U256 {
        if shift_duration == 0 {
            return current;
        }
        if time_passed >= shift_duration {
            return current;
        }
        if current >= old {
            let diff = current - old;
            old + (diff * U256::from(time_passed) / U256::from(shift_duration))
        } else {
            let diff = old - current;
            old - (diff * U256::from(time_passed) / U256::from(shift_duration))
        }
    }

    fn apply_range_shift(&self, upper_pct: U256, lower_pct: U256, now_ts: u64) -> (U256, U256) {
        let active = ((self.range_shift >> 60u32) & mask(33)).to::<u64>() != 0;
        if !active {
            return (upper_pct, lower_pct);
        }
        let old_upper = self.range_shift & mask(20);
        let old_lower = (self.range_shift >> 20u32) & mask(20);
        let duration = ((self.range_shift >> 40u32) & mask(20)).to::<u64>();
        let start = ((self.range_shift >> 60u32) & mask(33)).to::<u64>();
        if start.saturating_add(duration) < now_ts {
            return (upper_pct, lower_pct);
        }
        let time_passed = now_ts.saturating_sub(start);
        (
            Self::calc_shifting_done(upper_pct, old_upper, time_passed, duration),
            Self::calc_shifting_done(lower_pct, old_lower, time_passed, duration),
        )
    }

    fn apply_threshold_shift(
        &self,
        upper_threshold: U256,
        lower_threshold: U256,
        threshold_time: U256,
        now_ts: u64,
    ) -> (U256, U256, U256) {
        let active = ((self.threshold_shift >> 60u32) & mask(33)).to::<u64>() != 0;
        if !active {
            return (upper_threshold, lower_threshold, threshold_time);
        }
        let old_upper = self.threshold_shift & mask(10);
        let old_lower = (self.threshold_shift >> 20u32) & mask(10);
        let duration = ((self.threshold_shift >> 40u32) & mask(20)).to::<u64>();
        let start = ((self.threshold_shift >> 60u32) & mask(33)).to::<u64>();
        let old_threshold_time = (self.threshold_shift >> 93u32) & mask(24);
        if start.saturating_add(duration) < now_ts {
            return (upper_threshold, lower_threshold, threshold_time);
        }
        let time_passed = now_ts.saturating_sub(start);
        (
            Self::calc_shifting_done(upper_threshold, old_upper, time_passed, duration),
            Self::calc_shifting_done(lower_threshold, old_lower, time_passed, duration),
            Self::calc_shifting_done(threshold_time, old_threshold_time, time_passed, duration),
        )
    }

    /// Address whose `centerPrice()` should be queried for the given
    /// `dex_variables2`, if the refresh needs an external price. Preserves the
    /// legacy guard order: no nonce, no deployer contract or a zero hook
    /// address all mean "no external call".
    pub(crate) fn center_price_hook(&self, dex_variables2: U256) -> Option<Address> {
        let center_price_nonce = (dex_variables2 >> 112u32) & mask(30);
        if center_price_nonce.is_zero() {
            return None;
        }
        if self.deployer_contract.is_zero() {
            return None;
        }
        let hook_address = address_calc(self.deployer_contract, center_price_nonce);
        if hook_address.is_zero() {
            None
        } else {
            Some(hook_address)
        }
    }

    /// Pure center-price half of a refresh: the same logic as
    /// `update_center_price_from_chain`, but the `centerPrice()` word is passed
    /// in (batched beforehand). `U256::ZERO` means the word was not available
    /// (missing hook, failed call or zero return) and keeps the current price,
    /// exactly like the legacy `.unwrap_or(U256::ZERO)` path.
    ///
    /// Keeping this sync lets the periodic task apply a snapshot under a short
    /// state write lock without issuing RPC there.
    pub(crate) fn apply_center_price_word(
        &mut self,
        dex_variables: U256,
        dex_variables2: U256,
        external_price: U256,
        now_ts: u64,
    ) {
        let center_price_nonce = (dex_variables2 >> 112u32) & mask(30);
        let shift_active = ((dex_variables2 >> 248u32) & U256::ONE) == U256::ONE;
        let old_center = decode_price_from_dex_variables(dex_variables, 81);

        if center_price_nonce.is_zero() {
            if !shift_active && !old_center.is_zero() {
                self.center_price_1e27 = old_center;
            }
            return;
        }
        if self.deployer_contract.is_zero() {
            return;
        }
        if external_price.is_zero() {
            return;
        }

        if !shift_active {
            self.center_price_1e27 = external_price;
            return;
        }

        let start = (self.center_price_shift & mask(33)).to::<u64>();
        let percent = (self.center_price_shift >> 33u32) & mask(20);
        let shift_time = (self.center_price_shift >> 53u32) & mask(20);
        if shift_time.is_zero() {
            self.center_price_1e27 = external_price;
            return;
        }
        let from_ts = std::cmp::max(self.last_swap_timestamp, start);
        let elapsed = now_ts.saturating_sub(from_ts);
        let price_shift = old_center
            .saturating_mul(percent)
            .saturating_mul(U256::from(elapsed))
            / (shift_time.saturating_mul(U256::from(1_000_000u64)));

        let mut new_center = external_price;
        let mut shift_done = false;
        if external_price > old_center {
            let shifted = old_center.saturating_add(price_shift);
            if external_price > shifted {
                new_center = shifted;
            } else {
                shift_done = true;
            }
        } else {
            let shifted = old_center.saturating_sub(price_shift);
            if external_price < shifted {
                new_center = shifted;
            } else {
                shift_done = true;
            }
        }

        self.center_price_1e27 = new_center;
        if shift_done {
            self.center_price_shift = U256::ZERO;
        }
    }

    pub(crate) async fn update_center_price_from_chain<N, P>(
        &mut self,
        dex_variables: U256,
        dex_variables2: U256,
        provider: P,
        block_number: BlockId,
        now_ts: u64,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let external_price = match self.center_price_hook(dex_variables2) {
            Some(hook_address) => {
                let hook = ICenterPrice::new(hook_address, provider.clone());
                hook.centerPrice()
                    .block(block_number)
                    .call()
                    .await
                    .unwrap_or(U256::ZERO)
            }
            None => U256::ZERO,
        };
        self.apply_center_price_word(dex_variables, dex_variables2, external_price, now_ts);
        Ok(())
    }

    pub(crate) fn compute_ranges_from_dex(
        &mut self,
        _dex_variables: U256,
        dex_variables2: U256,
        now_ts: u64,
    ) {
        let six_decimals = U256::from(1_000_000u64);
        let three_decimals = U256::from(1_000u64);

        let mut center_price = self.center_price_1e27;
        let last_stored_price = self.last_stored_price_1e27;

        let upper_pct_raw = (dex_variables2 >> 27u32) & mask(20);
        let lower_pct_raw = (dex_variables2 >> 47u32) & mask(20);
        let mut upper_pct = upper_pct_raw;
        let mut lower_pct = lower_pct_raw;

        if ((dex_variables2 >> 26u32) & U256::ONE) == U256::ONE {
            let shifted = self.apply_range_shift(upper_pct, lower_pct, now_ts);
            upper_pct = shifted.0;
            lower_pct = shifted.1;
        }

        let mut upper_range = if upper_pct >= six_decimals {
            U256::ZERO
        } else {
            (center_price * six_decimals) / (six_decimals - upper_pct)
        };
        let mut lower_range = (center_price * (six_decimals - lower_pct)) / six_decimals;

        if ((dex_variables2 >> 68u32) & mask(20)) > U256::ZERO {
            let mut upper_threshold = (dex_variables2 >> 68u32) & mask(10);
            let mut lower_threshold = (dex_variables2 >> 78u32) & mask(10);
            let mut threshold_time = (dex_variables2 >> 88u32) & mask(24);

            if ((dex_variables2 >> 67u32) & U256::ONE) == U256::ONE {
                let shifted = self.apply_threshold_shift(
                    upper_threshold,
                    lower_threshold,
                    threshold_time,
                    now_ts,
                );
                upper_threshold = shifted.0;
                lower_threshold = shifted.1;
                threshold_time = shifted.2;
            }

            let time_elapsed = now_ts.saturating_sub(self.last_swap_timestamp);
            if last_stored_price
                > center_price
                    + ((upper_range - center_price) * (three_decimals - upper_threshold)
                        / three_decimals)
            {
                if threshold_time > U256::ZERO {
                    let shift_time = threshold_time.to::<u64>();
                    if time_elapsed < shift_time {
                        center_price = center_price
                            + ((upper_range - center_price) * U256::from(time_elapsed)
                                / U256::from(shift_time));
                    } else {
                        center_price = upper_range;
                    }
                }
            } else if last_stored_price
                < center_price
                    - ((center_price - lower_range) * (three_decimals - lower_threshold)
                        / three_decimals)
            {
                if threshold_time > U256::ZERO {
                    let shift_time = threshold_time.to::<u64>();
                    if time_elapsed < shift_time {
                        center_price = center_price
                            - ((center_price - lower_range) * U256::from(time_elapsed)
                                / U256::from(shift_time));
                    } else {
                        center_price = lower_range;
                    }
                }
            }

            let max_center_raw = (dex_variables2 >> 172u32) & mask(28);
            let max_center = from_big_number(max_center_raw);
            let mut changed = false;
            if !max_center.is_zero() && center_price > max_center {
                center_price = max_center;
                changed = true;
            } else {
                let min_center_raw = (dex_variables2 >> 200u32) & mask(28);
                let min_center = from_big_number(min_center_raw);
                if !min_center.is_zero() && center_price < min_center {
                    center_price = min_center;
                    changed = true;
                }
            }

            if changed {
                if ((dex_variables2 >> 26u32) & U256::ONE) == U256::ONE {
                    let shifted = self.apply_range_shift(upper_pct_raw, lower_pct_raw, now_ts);
                    upper_pct = shifted.0;
                    lower_pct = shifted.1;
                }
                upper_range = if upper_pct >= six_decimals {
                    U256::ZERO
                } else {
                    (center_price * six_decimals) / (six_decimals - upper_pct)
                };
                lower_range = (center_price * (six_decimals - lower_pct)) / six_decimals;
            }

            self.upper_threshold_pct_1e3 = upper_threshold;
            self.lower_threshold_pct_1e3 = lower_threshold;
        }

        self.center_price_1e27 = center_price;
        self.upper_range_pct_1e6 = upper_pct;
        self.lower_range_pct_1e6 = lower_pct;
        self.upper_range_1e27 = upper_range;
        self.lower_range_1e27 = lower_range;
    }

    fn apply_swap_1e12(&mut self, swap0to1: bool, amount_in_1e12: U256, amount_out_1e12: U256) {
        if swap0to1 {
            self.token0_real_reserves_1e12 = self
                .token0_real_reserves_1e12
                .saturating_add(amount_in_1e12);
            self.token1_real_reserves_1e12 = self
                .token1_real_reserves_1e12
                .saturating_sub(amount_out_1e12);
            self.token0_imag_reserves_1e12 = self
                .token0_imag_reserves_1e12
                .saturating_add(amount_in_1e12);
            self.token1_imag_reserves_1e12 = self
                .token1_imag_reserves_1e12
                .saturating_sub(amount_out_1e12);
        } else {
            self.token1_real_reserves_1e12 = self
                .token1_real_reserves_1e12
                .saturating_add(amount_in_1e12);
            self.token0_real_reserves_1e12 = self
                .token0_real_reserves_1e12
                .saturating_sub(amount_out_1e12);
            self.token1_imag_reserves_1e12 = self
                .token1_imag_reserves_1e12
                .saturating_add(amount_in_1e12);
            self.token0_imag_reserves_1e12 = self
                .token0_imag_reserves_1e12
                .saturating_sub(amount_out_1e12);
        }
        self.refresh_prices();
    }

    /// Calculate how much of a swap should go through the collateral pool.
    /// Returns positive I256 if col pool, negative if debt pool, or routing split amount.
    /// Based on Fluid DexMath: swapRoutingIn
    fn swap_routing_in(
        &self,
        t: U256,  // Total amount in
        x: U256,  // Imaginary reserves of token out of collateral
        y: U256,  // Imaginary reserves of token in of collateral
        x2: U256, // Imaginary reserves of token out of debt
        y2: U256, // Imaginary reserves of token in of debt
    ) -> I256 {
        if x.is_zero() || y.is_zero() || x2.is_zero() || y2.is_zero() {
            return I256::ZERO;
        }

        let scale_1e18 = U256::from(10u64).pow(U256::from(18u64));
        let xy = x.saturating_mul(y).saturating_mul(scale_1e18);
        let x2y2 = x2.saturating_mul(y2).saturating_mul(scale_1e18);

        let xy_root = integer_sqrt(xy);
        let x2y2_root = integer_sqrt(x2y2);

        if xy_root.is_zero() && x2y2_root.is_zero() {
            return I256::ZERO;
        }

        let numerator_pos = y2
            .saturating_mul(xy_root)
            .saturating_add(t.saturating_mul(xy_root));
        let numerator_neg = y.saturating_mul(x2y2_root);
        let denominator = xy_root.saturating_add(x2y2_root);

        if denominator.is_zero() {
            return I256::ZERO;
        }

        if numerator_pos >= numerator_neg {
            let a = (numerator_pos - numerator_neg) / denominator;
            I256::try_from(a).unwrap_or(I256::MAX)
        } else {
            let a = (numerator_neg - numerator_pos) / denominator;
            -I256::try_from(a).unwrap_or(I256::MAX)
        }
    }

    /// Verify reserves ratio to prevent extreme imbalance
    /// Based on Fluid DexMath: verifyToken0Reserves / verifyToken1Reserves
    fn verify_reserves_ratio(
        &self,
        swap0to1: bool,
        reserve_in: U256,
        reserve_out: U256,
        center_price: U256,
        min_swap_liquidity: U256,
    ) -> bool {
        if reserve_in.is_zero()
            || reserve_out.is_zero()
            || center_price.is_zero()
            || min_swap_liquidity.is_zero()
        {
            return false;
        }

        // For swap0to1 (token0 -> token1): verify token1 reserves
        // token1Reserves >= (token0Reserves * price) / (1e27 * MIN_SWAP_LIQUIDITY)
        //
        // For swap1to0 (token1 -> token0): verify token0 reserves
        // token0Reserves >= (token1Reserves * 1e27) / (price * MIN_SWAP_LIQUIDITY)

        let scale_1e27 = U256::from(10u64).pow(U256::from(27));

        if swap0to1 {
            let numerator = reserve_in.saturating_mul(center_price);
            let denominator = scale_1e27.saturating_mul(min_swap_liquidity);
            if denominator.is_zero() {
                return false;
            }
            let min_required = numerator / denominator;
            reserve_out >= min_required
        } else {
            let numerator = reserve_in.saturating_mul(scale_1e27);
            let denominator = center_price.saturating_mul(min_swap_liquidity);
            if denominator.is_zero() {
                return false;
            }
            let min_required = numerator / denominator;
            reserve_out >= min_required
        }
    }

    fn check_price_boundary(&self, new_price: U256) -> bool {
        if !self.lower_range_1e27.is_zero() && new_price < self.lower_range_1e27 {
            return false;
        }

        // upper_range_1e27 being 0 usually means upper_pct >= 100%, which is an on-chain revert condition.
        // However, we only enforce this if the pool is actually initialized (center_price > 0).
        if !self.center_price_1e27.is_zero()
            && (self.upper_range_1e27.is_zero() || new_price > self.upper_range_1e27)
        {
            return false;
        }

        true
    }

    fn validate_debt_pool_health(
        &self,
        geometric_mean: U256,
        upper_range: U256,
        lower_range: U256,
    ) -> Result<(), AMMError> {
        if !self.is_smart_debt_enabled {
            return Ok(());
        }

        let dx = self.debt0_1e12;
        let dy = self.debt1_1e12;

        if dx.is_zero() && dy.is_zero() {
            return Ok(());
        }

        let u27 = U256::from(10u64).pow(U256::from(27u64));
        let u54 = U256::from(10u64).pow(U256::from(54u64));

        let (gp_adj, pb_adj, dx_adj, dy_adj) = if geometric_mean < u27 {
            (geometric_mean, lower_range, dx, dy)
        } else {
            (u54 / geometric_mean, u54 / upper_range, dy, dx)
        };

        // part1 = ((dx * gp) - (dy * 1e27)) / (2 * 1e27)
        let term1 = dx_adj
            .checked_mul(gp_adj)
            .ok_or(AMMError::ArithmeticError)?;
        let term2 = dy_adj.checked_mul(u27).ok_or(AMMError::ArithmeticError)?;

        let p1 = if term1 >= term2 {
            I256::try_from((term1 - term2) / (U256::from(2u64) * u27)).unwrap_or(I256::MAX)
        } else {
            -I256::try_from((term2 - term1) / (U256::from(2u64) * u27)).unwrap_or(I256::MAX)
        };

        // p2 = (dx * dy * pb) / 1e27
        let dx_dy = dx_adj
            .checked_mul(dy_adj)
            .ok_or(AMMError::ArithmeticError)?;
        let p2 = if dx_dy.is_zero() {
            U256::ZERO
        } else if dx_dy < U256::from(10u64).pow(U256::from(50u64)) {
            // Mirror the contract branch exactly: dx*dy < 1e50 takes the
            // multiply-first path. The intermediate fits in U256 (the contract
            // does this in `unchecked`). Choosing the divide-first path by an
            // overflow heuristic loses precision and can flip the
            // `iry = ry*1e27 - dx*pb` health check.
            (dx_dy * pb_adj) / u27
        } else {
            (dx_dy / u27)
                .checked_mul(pb_adj)
                .ok_or(AMMError::ArithmeticError)?
        };

        // ry = p1 + sqrt(p2 + p1^2)
        let p1_sq = p1
            .checked_mul(p1)
            .ok_or(AMMError::ArithmeticError)?
            .into_raw();
        let sqrt_val = integer_sqrt(p2.checked_add(p1_sq).ok_or(AMMError::ArithmeticError)?);
        let ry = if p1 >= I256::ZERO {
            p1.into_raw()
                .checked_add(sqrt_val)
                .ok_or(AMMError::ArithmeticError)?
        } else {
            sqrt_val.saturating_sub(p1.abs().into_raw())
        };

        // iry_ = ((ry * 1e27) - (dx * pb))
        let ry_term = ry.checked_mul(u27).ok_or(AMMError::ArithmeticError)?;
        let dx_pb_term = dx_adj
            .checked_mul(pb_adj)
            .ok_or(AMMError::ArithmeticError)?;

        if ry_term < dx_pb_term {
            return Err(AMMError::ArithmeticError); // Panic point!
        }

        let iry_scaled = ry_term - dx_pb_term;
        if iry_scaled < U256::from(1_000_000u64) {
            return Err(AMMError::ArithmeticError); // DexT1__DebtReservesTooLow
        }

        Ok(())
    }

    /// Models the Liquidity Layer side of `FluidDexT1._swapIn` for the swap's
    /// output token: the `operate()` guards (operate amount ratio, max
    /// utilization on borrow) and `_utilizationVerify`, which reverts with
    /// `DexT1__LiquidityLayerTokenUtilizationCapReached` (51011) when the
    /// utilization persisted after the swap exceeds the configured limit.
    ///
    /// `out_col_wei` is the collateral leg withdrawn from the Liquidity Layer,
    /// `out_debt_wei` the debt leg borrowed (both in output token base units).
    ///
    /// Returns `None` if the Liquidity Layer state is unavailable (legacy
    /// snapshots), `Some(true)` when the swap passes, `Some(false)` when the
    /// Liquidity Layer / utilization verify would revert. While
    /// [`FluidDexPool::liquidity_state_dirty`] is set (realtime `LogOperate`
    /// deltas applied since the last snapshot) the check keeps one
    /// storage-update-threshold of headroom below the cap, because global
    /// totals may have moved unseen by the incrementally tracked state.
    fn post_swap_liquidity_executable(
        &self,
        swap0to1: bool,
        out_col_wei: U256,
        out_debt_wei: U256,
    ) -> Option<bool> {
        let (state, limit) = if swap0to1 {
            (&self.liquidity_token1, self.utilization_limit_token1)
        } else {
            (&self.liquidity_token0, self.utilization_limit_token0)
        };
        if !state.is_available() {
            return None;
        }
        let now = self.last_synced_block_timestamp;
        let (supply_ep, borrow_ep) = state.accrued_exchange_prices(now);
        if supply_ep.is_zero() || borrow_ep.is_zero() {
            return None;
        }

        let scale_1e12 = U256::from(10u64).pow(U256::from(12u64));
        // MAX_NEW_AMOUNT_WHEN_RATIO_CHECK = 2**80, deposit/borrow multiplier 10_000.
        let ratio_check_threshold = U256::ONE << 80usize;
        let max_operate_ratio = U256::from(10_000u64);

        let mut supply_with_interest = state.supply_with_interest;
        let mut supply_interest_free = state.supply_interest_free;
        let mut borrow_with_interest = state.borrow_with_interest;
        let mut borrow_interest_free = state.borrow_interest_free;

        // Output token operate: withdraw `out_col`, borrow `out_debt`.
        if !out_col_wei.is_zero() {
            if state.user_supply_with_interest {
                // Withdraw normal -> raw rounds up, then subtract.
                let delta = ceil_div(out_col_wei * scale_1e12, supply_ep);
                if delta > ratio_check_threshold
                    && delta > supply_with_interest / U256::from(2u64)
                {
                    return Some(false);
                }
                supply_with_interest = supply_with_interest.saturating_sub(delta);
            } else {
                if out_col_wei > ratio_check_threshold
                    && out_col_wei > supply_interest_free / U256::from(2u64)
                {
                    return Some(false);
                }
                supply_interest_free = supply_interest_free.saturating_sub(out_col_wei);
            }
        }
        if !out_debt_wei.is_zero() {
            if state.user_borrow_with_interest {
                // Borrow normal -> raw rounds up, then add.
                let delta = ceil_div(out_debt_wei * scale_1e12, borrow_ep);
                if delta > ratio_check_threshold
                    && delta > borrow_with_interest * max_operate_ratio
                {
                    return Some(false);
                }
                borrow_with_interest = borrow_with_interest.saturating_add(delta);
            } else {
                if out_debt_wei > ratio_check_threshold
                    && out_debt_wei > borrow_interest_free * max_operate_ratio
                {
                    return Some(false);
                }
                borrow_interest_free = borrow_interest_free.saturating_add(out_debt_wei);
            }
        }

        // Pool's own Liquidity user position checks (`_supplyOrWithdraw` /
        // `_borrowOrPayback`): withdrawing more than the pool's supply or below
        // its expanding withdrawal limit reverts WithdrawalLimitReached;
        // borrowing beyond its expanding borrow limit reverts BorrowLimitReached.
        if !out_col_wei.is_zero() {
            if !state.user_supply_available {
                // `_supplyOrWithdraw` reverts with UserModule__UserNotDefined
                // when `_userSupplyData[pool][token] == 0`.
                return Some(false);
            }
            if state.user_supply_paused(false) {
                return Some(false);
            }
            let raw_delta = if state.user_supply_with_interest {
                ceil_div(out_col_wei * scale_1e12, supply_ep)
            } else {
                out_col_wei
            };
            if raw_delta > state.user_supply_raw {
                // withdraw more than the pool supplied -> underflow revert
                return Some(false);
            }
            let (limit_before, _decay, _decay_cps) = state.user_withdrawal_limit_before(now);
            if !limit_before.is_zero() && state.user_supply_raw - raw_delta < limit_before {
                return Some(false);
            }
        }
        if !out_debt_wei.is_zero() {
            if !state.user_borrow_available {
                // `_borrowOrPayback` reverts with UserModule__UserNotDefined
                // when `_userBorrowData[pool][token] == 0`.
                return Some(false);
            }
            if state.user_borrow_paused(true) {
                return Some(false);
            }
            let raw_delta = if state.user_borrow_with_interest {
                ceil_div(out_debt_wei * scale_1e12, borrow_ep)
            } else {
                out_debt_wei
            };
            let new_user_borrow = state.user_borrow_raw.saturating_add(raw_delta);
            if new_user_borrow > state.user_borrow_limit_before(now) {
                return Some(false);
            }
        }

        let (supply_total, borrow_total) = LiquidityTokenState::scaled_totals(
            supply_with_interest,
            supply_interest_free,
            borrow_with_interest,
            borrow_interest_free,
            supply_ep,
            borrow_ep,
        );
        let new_utilization = LiquidityTokenState::utilization_from_totals(supply_total, borrow_total);

        // operate() guards borrows against the token's max utilization cap.
        if !out_debt_wei.is_zero() {
            let max_utilization = if state.uses_configs2 {
                U256::from(state.max_utilization)
            } else {
                U256::from(10_000u64)
            };
            if new_utilization > max_utilization {
                return Some(false);
            }
        }

        // Storage write decision in Liquidity.operate(): `_utilizationVerify`
        // reads the persisted utilization word, which is only updated when the
        // token has not been written for a day or a ratio/utilization moved
        // more than the configured storage update threshold.
        let new_supply_ratio = liquidity_supply_ratio(
            supply_with_interest * supply_ep,
            supply_interest_free * scale_1e12,
        );
        let new_borrow_ratio = liquidity_borrow_ratio(
            borrow_with_interest * borrow_ep,
            borrow_interest_free * scale_1e12,
        );
        let writes_storage =
            state.should_persist_config(now, new_utilization, new_supply_ratio, new_borrow_ratio);
        let persisted_utilization = if writes_storage {
            new_utilization
        } else {
            U256::from(state.utilization)
        };
        if limit < U256::from(1_000u64) {
            let cap = limit * U256::from(10u64);
            if persisted_utilization > cap {
                return Some(false);
            }
            if self.liquidity_state_dirty
                && persisted_utilization.saturating_add(U256::from(state.update_threshold)) > cap
            {
                return Some(false);
            }
        }
        Some(true)
    }

    fn simulate_swap_internal(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<SwapCalc, AMMError> {
        let swap0to1 = base_token == self.token_a.address && quote_token == self.token_b.address;
        let swap1to0 = base_token == self.token_b.address && quote_token == self.token_a.address;

        if !swap0to1 && !swap1to0 {
            return Err(AMMError::Msg("Token pair not in pool".to_string()));
        }

        let in_decimals = if swap0to1 {
            self.token_a.decimals
        } else {
            self.token_b.decimals
        };
        let out_decimals = if swap0to1 {
            self.token_b.decimals
        } else {
            self.token_a.decimals
        };

        let zero = || SwapCalc {
            amount_out: U256::ZERO,
            amount_out_1e12: U256::ZERO,
            amount_in_col_net: U256::ZERO,
            amount_out_col: U256::ZERO,
            amount_in_debt_net: U256::ZERO,
            amount_out_debt: U256::ZERO,
            swap0to1,
        };

        if self.is_swap_paused {
            return Ok(zero());
        }
        if !self.is_smart_collateral_enabled && !self.is_smart_debt_enabled {
            // Pool not initialized in-contract; return zero to signal non-executable swap
            return Ok(zero());
        }

        let amount_to_swap = scale_to_1e12(amount_in, in_decimals);
        if amount_to_swap.is_zero() {
            return Ok(zero());
        }

        let six_decimals = U256::from(1_000_000u64);
        let two_decimals = U256::from(100u64);
        let x96 = U256::MAX >> 160;
        let x128 = U256::MAX >> 128;
        if amount_to_swap < six_decimals
            || amount_to_swap > x96
            || amount_in < two_decimals
            || amount_in > x128
        {
            // Signal non-executable swap (mirrors on-chain revert semantics)
            return Ok(zero());
        }

        let utilization_limit = if swap0to1 {
            self.utilization_limit_token1
        } else {
            self.utilization_limit_token0
        };
        if utilization_limit < U256::from(1_000u64) {
            let utilization = if swap0to1 {
                self.token1_utilization
            } else {
                self.token0_utilization
            };
            if utilization > utilization_limit.saturating_mul(U256::from(10u64)) {
                return Ok(zero());
            }
        }

        let col_pool_enabled = self.is_smart_collateral_enabled
            && !self.col_token0_imag_1e12.is_zero()
            && !self.col_token1_imag_1e12.is_zero()
            && !self.col_token0_real_1e12.is_zero()
            && !self.col_token1_real_1e12.is_zero();

        let debt_pool_enabled = self.is_smart_debt_enabled
            && !self.debt_token0_imag_1e12.is_zero()
            && !self.debt_token1_imag_1e12.is_zero()
            && !self.debt_token0_real_1e12.is_zero()
            && !self.debt_token1_real_1e12.is_zero();

        // `DexT1__SwapInLimitingAmounts` (51045): `amtInAdjusted` must not
        // exceed 50% of `cs_.tokenInImaginaryReserves + ds_.tokenInImaginaryReserves`.
        // On-chain `cs_` is only populated when smart collateral is enabled
        // (`temp_ == 1`) and `ds_` only when smart debt is enabled
        // (`temp2_ == 1`), so only those pools contribute to the limit. The
        // check runs before routing and applies to every branch, including the
        // simple (single/legacy) fallback path.
        let mut in_imag_total = U256::ZERO;
        if self.is_smart_collateral_enabled {
            in_imag_total = in_imag_total.saturating_add(if swap0to1 {
                self.col_token0_imag_1e12
            } else {
                self.col_token1_imag_1e12
            });
        }
        if self.is_smart_debt_enabled {
            in_imag_total = in_imag_total.saturating_add(if swap0to1 {
                self.debt_token0_imag_1e12
            } else {
                self.debt_token1_imag_1e12
            });
        }
        let limit_amount = in_imag_total / U256::from(2u64);
        if amount_to_swap > limit_amount {
            return Err(AMMError::ArithmeticError);
        }

        if !col_pool_enabled && !debt_pool_enabled {
            let amount_out = self.simulate_swap_simple(base_token, quote_token, amount_in)?;
            let amount_out_1e12 = scale_to_1e12(amount_out, out_decimals);

            // Even for simple swaps, we should check boundaries if possible
            let scale_1e27 = U256::from(10u64).pow(U256::from(27u64));
            let r_in = if swap0to1 {
                self.token0_imag_reserves_1e12
            } else {
                self.token1_imag_reserves_1e12
            };
            let r_out = if swap0to1 {
                self.token1_imag_reserves_1e12
            } else {
                self.token0_imag_reserves_1e12
            };

            if !r_in.is_zero() && !r_out.is_zero() {
                let revenue_cut = self.revenue_cut_1e8;
                let amount_in_net =
                    amount_to_swap.saturating_mul(revenue_cut) / U256::from(100_000_000u64);
                let new_i_in = r_in.saturating_add(amount_in_net);
                let new_i_out = r_out.saturating_sub(amount_out_1e12);

                let new_price = if swap0to1 {
                    new_i_out.saturating_mul(scale_1e27) / new_i_in
                } else {
                    new_i_in.saturating_mul(scale_1e27) / new_i_out
                };

                if !self.check_price_boundary(new_price) {
                    return Ok(zero());
                }
            }

            // The swap still withdraws/borrows from the Liquidity Layer on-chain:
            // apply the utilization cap (51011) model to the simple path too.
            let out_wei = unscale_from_1e12(amount_out_1e12, out_decimals);
            let liquidity_blocked = if self.is_smart_collateral_enabled
                && self.is_smart_debt_enabled
            {
                // Routing leg data is incomplete, so the col/debt split is unknown:
                // reject if either extreme split would trip the Liquidity Layer.
                self.post_swap_liquidity_executable(swap0to1, out_wei, U256::ZERO)
                    == Some(false)
                    || self.post_swap_liquidity_executable(swap0to1, U256::ZERO, out_wei)
                        == Some(false)
            } else if self.is_smart_collateral_enabled {
                self.post_swap_liquidity_executable(swap0to1, out_wei, U256::ZERO) == Some(false)
            } else {
                self.post_swap_liquidity_executable(swap0to1, U256::ZERO, out_wei) == Some(false)
            };
            if liquidity_blocked {
                return Ok(zero());
            }

            return Ok(SwapCalc {
                amount_out,
                amount_out_1e12,
                amount_in_col_net: U256::ZERO,
                amount_out_col: U256::ZERO,
                amount_in_debt_net: U256::ZERO,
                amount_out_debt: U256::ZERO,
                swap0to1,
            });
        }

        let (col_reserve_in, col_reserve_out, col_i_reserve_in, col_i_reserve_out) = if swap0to1 {
            (
                self.col_token0_real_1e12,
                self.col_token1_real_1e12,
                self.col_token0_imag_1e12,
                self.col_token1_imag_1e12,
            )
        } else {
            (
                self.col_token1_real_1e12,
                self.col_token0_real_1e12,
                self.col_token1_imag_1e12,
                self.col_token0_imag_1e12,
            )
        };

        let (debt_reserve_in, debt_reserve_out, debt_i_reserve_in, debt_i_reserve_out) = if swap0to1
        {
            (
                self.debt_token0_real_1e12,
                self.debt_token1_real_1e12,
                self.debt_token0_imag_1e12,
                self.debt_token1_imag_1e12,
            )
        } else {
            (
                self.debt_token1_real_1e12,
                self.debt_token0_real_1e12,
                self.debt_token1_imag_1e12,
                self.debt_token0_imag_1e12,
            )
        };

        // Time-dependent limit expansion must use the timestamp of the block the
        // snapshot was taken at, not the wall clock (historical replay would
        // otherwise over-expand borrowable/withdrawable limits).
        let current_time = self.last_synced_block_timestamp;

        let (borrowable, withdrawable) = if swap0to1 {
            (
                self.borrowable_token1
                    .get_expanded_limit(self.limits_sync_time, current_time),
                self.withdrawable_token1
                    .get_expanded_limit(self.limits_sync_time, current_time),
            )
        } else {
            (
                self.borrowable_token0
                    .get_expanded_limit(self.limits_sync_time, current_time),
                self.withdrawable_token0
                    .get_expanded_limit(self.limits_sync_time, current_time),
            )
        };

        let borrowable_1e12 = scale_to_1e12(borrowable, out_decimals);
        let withdrawable_1e12 = scale_to_1e12(withdrawable, out_decimals);

        let a = if col_pool_enabled && debt_pool_enabled {
            self.swap_routing_in(
                amount_to_swap,
                col_i_reserve_out,
                col_i_reserve_in,
                debt_i_reserve_out,
                debt_i_reserve_in,
            )
        } else if debt_pool_enabled {
            I256::MINUS_ONE
        } else {
            I256::try_from(amount_to_swap).unwrap_or(I256::MAX) + I256::ONE
        };

        let (amount_in_col, amount_out_col, amount_in_debt, amount_out_debt) = if a <= I256::ZERO {
            let out = calc_amount_out(
                amount_to_swap,
                debt_i_reserve_in,
                debt_i_reserve_out,
                U256::from(self.fee_1e6),
            );
            (U256::ZERO, U256::ZERO, amount_to_swap, out)
        } else if a >= I256::try_from(amount_to_swap).unwrap_or(I256::MAX) {
            let out = calc_amount_out(
                amount_to_swap,
                col_i_reserve_in,
                col_i_reserve_out,
                U256::from(self.fee_1e6),
            );
            (amount_to_swap, out, U256::ZERO, U256::ZERO)
        } else {
            let a_u256 = a.into_raw();
            let out_col = calc_amount_out(
                a_u256,
                col_i_reserve_in,
                col_i_reserve_out,
                U256::from(self.fee_1e6),
            );
            let in_debt = amount_to_swap - a_u256;
            let out_debt = calc_amount_out(
                in_debt,
                debt_i_reserve_in,
                debt_i_reserve_out,
                U256::from(self.fee_1e6),
            );
            (a_u256, out_col, in_debt, out_debt)
        };

        if amount_out_debt > debt_reserve_out || amount_out_col > col_reserve_out {
            return Err(AMMError::ArithmeticError);
        }

        if amount_out_debt > borrowable_1e12 || amount_out_col > withdrawable_1e12 {
            return Ok(zero());
        }

        // Post-swap Liquidity Layer check: `_utilizationVerify` (51011) reads
        // the utilization persisted after the output-token `operate()` call.
        let out_col_wei = unscale_from_1e12(amount_out_col, out_decimals);
        let out_debt_wei = unscale_from_1e12(amount_out_debt, out_decimals);
        if self.post_swap_liquidity_executable(swap0to1, out_col_wei, out_debt_wei)
            == Some(false)
        {
            return Ok(zero());
        }

        let min_swap_liquidity = U256::from(10_000u64);
        let center_price = self.center_price_1e27;

        // Debt pool health check (The missing logic bias)
        if self.is_smart_debt_enabled {
            // Use the ranges already computed by `compute_ranges_from_dex`
            // (upper_range_1e27 / lower_range_1e27). Reconstructing them from
            // `range_shift` is wrong: that field is the packed shift state, so
            // when no range shift is active its percentage bits are zero and
            // upper_range == lower_range == center, silently producing the
            // wrong geometric mean and flipping the debt-health check.
            let upper_range = self.upper_range_1e27;
            let lower_range = self.lower_range_1e27;

            let u18 = U256::from(10u64).pow(U256::from(18u64));
            let geometric_mean = if upper_range < U256::from(10u64).pow(U256::from(38u64)) {
                integer_sqrt(upper_range * lower_range)
            } else {
                integer_sqrt((upper_range / u18) * (lower_range / u18)) * u18
            };

            self.validate_debt_pool_health(geometric_mean, upper_range, lower_range)?;
        }

        if !amount_in_col.is_zero() {
            let new_reserve_in = col_reserve_in
                .checked_add(amount_in_col)
                .ok_or(AMMError::ArithmeticError)?;
            let new_reserve_out = col_reserve_out
                .checked_sub(amount_out_col)
                .ok_or(AMMError::ArithmeticError)?;
            if !self.verify_reserves_ratio(
                swap0to1,
                new_reserve_in,
                new_reserve_out,
                center_price,
                min_swap_liquidity,
            ) {
                return Ok(zero());
            }
        }
        if !amount_in_debt.is_zero() {
            let new_reserve_in = debt_reserve_in
                .checked_add(amount_in_debt)
                .ok_or(AMMError::ArithmeticError)?;
            let new_reserve_out = debt_reserve_out
                .checked_sub(amount_out_debt)
                .ok_or(AMMError::ArithmeticError)?;
            if !self.verify_reserves_ratio(
                swap0to1,
                new_reserve_in,
                new_reserve_out,
                center_price,
                min_swap_liquidity,
            ) {
                return Ok(zero());
            }
        }

        let scale_1e27 = U256::from(10u64).pow(U256::from(27u64));
        let amount_in_col_net =
            amount_in_col.saturating_mul(self.revenue_cut_1e8) / U256::from(100_000_000u64);
        let amount_in_debt_net =
            amount_in_debt.saturating_mul(self.revenue_cut_1e8) / U256::from(100_000_000u64);

        let new_price = if amount_in_col > amount_in_debt {
            let new_i_in = col_i_reserve_in
                .checked_add(amount_in_col_net)
                .ok_or(AMMError::ArithmeticError)?;
            let new_i_out = col_i_reserve_out
                .checked_sub(amount_out_col)
                .ok_or(AMMError::ArithmeticError)?;
            if swap0to1 {
                new_i_out
                    .checked_mul(scale_1e27)
                    .ok_or(AMMError::ArithmeticError)?
                    / new_i_in
            } else {
                new_i_in
                    .checked_mul(scale_1e27)
                    .ok_or(AMMError::ArithmeticError)?
                    / new_i_out
            }
        } else {
            let new_i_in = debt_i_reserve_in
                .checked_add(amount_in_debt_net)
                .ok_or(AMMError::ArithmeticError)?;
            let new_i_out = debt_i_reserve_out
                .checked_sub(amount_out_debt)
                .ok_or(AMMError::ArithmeticError)?;
            if swap0to1 {
                new_i_out
                    .checked_mul(scale_1e27)
                    .ok_or(AMMError::ArithmeticError)?
                    / new_i_in
            } else {
                new_i_in
                    .checked_mul(scale_1e27)
                    .ok_or(AMMError::ArithmeticError)?
                    / new_i_out
            }
        };
        if !self.check_price_boundary(new_price) {
            return Ok(zero());
        }

        let current_timestamp = self.last_synced_block_timestamp;
        let time_diff = current_timestamp.saturating_sub(self.last_swap_timestamp);
        if time_diff == 0 {
            if !self.last_center_price_1e27.is_zero() {
                let scale_1e8 = U256::from(100_000_000u64);
                let lower = (self
                    .last_center_price_1e27
                    .saturating_mul(scale_1e8.saturating_sub(U256::ONE)))
                    / scale_1e8;
                let upper = (self
                    .last_center_price_1e27
                    .saturating_mul(scale_1e8.saturating_add(U256::ONE)))
                    / scale_1e8;
                if center_price < lower || center_price > upper {
                    return Ok(zero());
                }
            }
            let old_price = if self.older_price_1e27.is_zero() {
                new_price
            } else {
                self.older_price_1e27
            };
            if !price_diff_check(old_price, new_price) {
                return Ok(zero());
            }
        } else {
            let old_price = if self.last_stored_price_1e27.is_zero() {
                new_price
            } else {
                self.last_stored_price_1e27
            };
            if !price_diff_check(old_price, new_price) {
                return Ok(zero());
            }
        }

        let total_out_1e12 = amount_out_col + amount_out_debt;
        Ok(SwapCalc {
            amount_out: unscale_from_1e12(total_out_1e12, out_decimals),
            amount_out_1e12: total_out_1e12,
            amount_in_col_net,
            amount_out_col,
            amount_in_debt_net,
            amount_out_debt,
            swap0to1,
        })
    }

    /// Simple swap simulation (backward compatibility fallback)
    fn simulate_swap_simple(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let fee = U256::from(self.fee_1e6);
        let amount_in_1e12 = if base_token == self.token_a.address {
            scale_to_1e12(amount_in, self.token_a.decimals)
        } else if base_token == self.token_b.address {
            scale_to_1e12(amount_in, self.token_b.decimals)
        } else {
            return Err(AMMError::Msg("Token not in pool".to_string()));
        };

        // Dust protection and range checks
        let six_decimals = U256::from(1_000_000u64);
        let two_decimals = U256::from(100u64);
        let x96 = mask(96);
        let x128 = mask(128);

        if amount_in_1e12 < six_decimals
            || amount_in_1e12 > x96
            || amount_in < two_decimals
            || amount_in > x128
        {
            return Ok(U256::ZERO);
        }

        // Utilization limit check
        let swap0to1 = base_token == self.token_a.address;
        let utilization_limit = if swap0to1 {
            self.utilization_limit_token1
        } else {
            self.utilization_limit_token0
        };

        if utilization_limit < U256::from(1_000u64) {
            let utilization = if swap0to1 {
                self.token1_utilization
            } else {
                self.token0_utilization
            };
            if utilization > utilization_limit.saturating_mul(U256::from(10u64)) {
                return Ok(U256::ZERO);
            }
        }

        let (r0, r1) = self.total_imag_reserves();
        let amount_out_1e12 =
            if base_token == self.token_a.address && quote_token == self.token_b.address {
                calc_amount_out(amount_in_1e12, r0, r1, fee)
            } else if base_token == self.token_b.address && quote_token == self.token_a.address {
                calc_amount_out(amount_in_1e12, r1, r0, fee)
            } else {
                return Err(AMMError::Msg("Token pair not in pool".to_string()));
            };

        let out_decimals = if quote_token == self.token_a.address {
            self.token_a.decimals
        } else {
            self.token_b.decimals
        };
        Ok(unscale_from_1e12(amount_out_1e12, out_decimals))
    }

    /// Exact-Out simulation using binary search.
    /// Given a target output amount, find the minimal input amount required.
    pub fn simulate_swap_exact_out_internal(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        // 1. Zero amount check
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }

        // 2. Validate token pair and determine direction
        let swap0to1 = base_token == self.token_a.address && quote_token == self.token_b.address;
        let swap1to0 = base_token == self.token_b.address && quote_token == self.token_a.address;

        if !swap0to1 && !swap1to0 {
            return Err(AMMError::Msg("Token pair not in pool".to_string()));
        }

        // 3. Get decimals for scaling
        let in_decimals = if swap0to1 {
            self.token_a.decimals
        } else {
            self.token_b.decimals
        };
        let out_decimals = if swap0to1 {
            self.token_b.decimals
        } else {
            self.token_a.decimals
        };
        let amount_out_1e12 = scale_to_1e12(amount_out, out_decimals);

        // 4. Liquidity check - use imaginary reserves as upper bound
        // Real reserves may be split across col/debt pools, so we check against
        // imaginary reserves which represent the total trading capacity
        let (imag_reserve_out, real_reserve_out) = if swap0to1 {
            (
                self.token1_imag_reserves_1e12,
                self.token1_real_reserves_1e12,
            )
        } else {
            (
                self.token0_imag_reserves_1e12,
                self.token0_real_reserves_1e12,
            )
        };

        // Use imaginary reserves as the upper bound for available liquidity
        // This is more accurate than summing col/debt real reserves
        let total_available = imag_reserve_out.max(real_reserve_out);

        if amount_out_1e12 >= total_available {
            return Err(AMMError::Msg(
                "Insufficient liquidity for exact out".to_string(),
            ));
        }

        // 5. Set search bounds
        let (reserve_in_col, reserve_in_debt) = if swap0to1 {
            (self.col_token0_real_1e12, self.debt_token0_real_1e12)
        } else {
            (self.col_token1_real_1e12, self.debt_token1_real_1e12)
        };
        let total_reserve_in = reserve_in_col.saturating_add(reserve_in_debt);
        let max_high = total_reserve_in.saturating_mul(U256::from(1000u64));

        // 6. Exponential search for upper bound
        let mut low = U256::ZERO;
        let mut high = U256::from(1u8);

        loop {
            let high_original = unscale_from_1e12(high, in_decimals);
            let dy_1e12 = match self.simulate_swap_internal(base_token, quote_token, high_original)
            {
                Ok(calc) => calc.amount_out_1e12,
                Err(_) => U256::ZERO,
            };

            if dy_1e12 >= amount_out_1e12 {
                break;
            }

            if high >= max_high {
                return Err(AMMError::Msg(
                    "Exact out not reachable within max search bound".to_string(),
                ));
            }

            high = high.saturating_mul(U256::from(2u8));
            if high > max_high {
                high = max_high;
            }
        }

        // 7. Binary search for minimal input that yields output >= amount_out
        while high > low.saturating_add(U256::from(1u8)) {
            let mid = (low + high) / U256::from(2u8);
            let mid_original = unscale_from_1e12(mid, in_decimals);

            let dy_1e12 = match self.simulate_swap_internal(base_token, quote_token, mid_original) {
                Ok(calc) => calc.amount_out_1e12,
                Err(_) => U256::ZERO,
            };

            if dy_1e12 >= amount_out_1e12 {
                high = mid;
            } else {
                low = mid;
            }
        }

        // 8. Return result in original decimals
        Ok(unscale_from_1e12(high, in_decimals))
    }

    /// Apply the fields owned by the periodic limits/centerPrice refresh,
    /// using the same order and arithmetic as the legacy in-lock loop body.
    ///
    /// `self` must be the baseline clone taken before the RPC fetch. The result
    /// is then committed with [`Self::commit_periodic_snapshot`], which is what
    /// keeps concurrent realtime event updates intact.
    pub(crate) fn apply_periodic_snapshot(&mut self, snap: &FluidDexPeriodicSnapshot, now_ts: u64) {
        self.center_price_1e27 = snap.center_price;

        // Combined reserves (for backward compatibility)
        self.token0_real_reserves_1e12 =
            snap.collateral_reserves.token0RealReserves + snap.debt_reserves.token0RealReserves;
        self.token1_real_reserves_1e12 =
            snap.collateral_reserves.token1RealReserves + snap.debt_reserves.token1RealReserves;
        self.token0_imag_reserves_1e12 = snap.collateral_reserves.token0ImaginaryReserves
            + snap.debt_reserves.token0ImaginaryReserves;
        self.token1_imag_reserves_1e12 = snap.collateral_reserves.token1ImaginaryReserves
            + snap.debt_reserves.token1ImaginaryReserves;

        // Collateral pool reserves (for dual-pool routing)
        self.col_token0_real_1e12 = snap.collateral_reserves.token0RealReserves;
        self.col_token1_real_1e12 = snap.collateral_reserves.token1RealReserves;
        self.col_token0_imag_1e12 = snap.collateral_reserves.token0ImaginaryReserves;
        self.col_token1_imag_1e12 = snap.collateral_reserves.token1ImaginaryReserves;

        // Debt pool reserves (for dual-pool routing)
        self.debt_token0_real_1e12 = snap.debt_reserves.token0RealReserves;
        self.debt_token1_real_1e12 = snap.debt_reserves.token1RealReserves;
        self.debt_token0_imag_1e12 = snap.debt_reserves.token0ImaginaryReserves;
        self.debt_token1_imag_1e12 = snap.debt_reserves.token1ImaginaryReserves;

        // Limits
        self.withdrawable_token0 = TokenLimitData {
            available: snap.limits.withdrawableToken0.available,
            expands_to: snap.limits.withdrawableToken0.expandsTo,
            expand_duration: snap.limits.withdrawableToken0.expandDuration.to::<u64>(),
        };
        self.withdrawable_token1 = TokenLimitData {
            available: snap.limits.withdrawableToken1.available,
            expands_to: snap.limits.withdrawableToken1.expandsTo,
            expand_duration: snap.limits.withdrawableToken1.expandDuration.to::<u64>(),
        };
        self.borrowable_token0 = TokenLimitData {
            available: snap.limits.borrowableToken0.available,
            expands_to: snap.limits.borrowableToken0.expandsTo,
            expand_duration: snap.limits.borrowableToken0.expandDuration.to::<u64>(),
        };
        self.borrowable_token1 = TokenLimitData {
            available: snap.limits.borrowableToken1.available,
            expands_to: snap.limits.borrowableToken1.expandsTo,
            expand_duration: snap.limits.borrowableToken1.expandDuration.to::<u64>(),
        };

        self.range_shift = snap.range_shift;
        self.threshold_shift = snap.threshold_shift;
        self.center_price_shift = snap.center_price_shift;

        let fee_1e4 = u32::try_from((snap.dex_variables2 >> 2u32) & mask(17)).unwrap_or(0);
        let revenue_cut_percent: U256 = (snap.dex_variables2 >> 19u32) & mask(7);
        let revenue_cut = U256::from(100_000_000u64)
            .saturating_sub(revenue_cut_percent.saturating_mul(U256::from(fee_1e4)));
        self.fee_1e6 = fee_1e4;
        self.revenue_cut_1e8 = if revenue_cut.is_zero() {
            U256::from(100_000_000u64)
        } else {
            revenue_cut
        };
        self.is_swap_paused = ((snap.dex_variables2 >> 255) & U256::ONE) == U256::ONE;
        self.is_smart_collateral_enabled = (snap.dex_variables2 & U256::ONE) == U256::ONE;
        self.is_smart_debt_enabled = ((snap.dex_variables2 >> 1) & U256::ONE) == U256::ONE;
        self.utilization_limit_token0 = (snap.dex_variables2 >> 228u32) & mask(10);
        self.utilization_limit_token1 = (snap.dex_variables2 >> 238u32) & mask(10);
        self.older_price_1e27 = decode_price_from_dex_variables(snap.dex_variables, 1);
        self.last_stored_price_1e27 = decode_price_from_dex_variables(snap.dex_variables, 41);
        self.last_center_price_1e27 = decode_price_from_dex_variables(snap.dex_variables, 81);
        self.last_swap_timestamp = ((snap.dex_variables >> 121u32) & mask(33)).to::<u64>();
        self.last_synced_block_timestamp = now_ts;

        self.apply_center_price_word(
            snap.dex_variables,
            snap.dex_variables2,
            snap.external_center_price,
            now_ts,
        );
        self.compute_ranges_from_dex(snap.dex_variables, snap.dex_variables2, now_ts);

        self.liquidity_token0 = LiquidityTokenState::from_words(
            snap.exchange_price_token0,
            snap.total_amounts_token0,
            snap.user_supply_token0,
            snap.user_borrow_token0,
            snap.configs2_token0,
        );
        self.liquidity_token1 = LiquidityTokenState::from_words(
            snap.exchange_price_token1,
            snap.total_amounts_token1,
            snap.user_supply_token1,
            snap.user_borrow_token1,
            snap.configs2_token1,
        );
        if !self.liquidity_address.is_zero() {
            self.token0_utilization = decode_liquidity_utilization(snap.exchange_price_token0);
            self.token1_utilization = decode_liquidity_utilization(snap.exchange_price_token1);
        }
        // The snapshot is a fresh anchor for the Liquidity Layer words.
        self.liquidity_state_dirty = false;

        self.limits_sync_time = now_ts;
    }

    /// Whether realtime event handling (or quote simulation) mutated the
    /// reserve / spot-price fields since `baseline` was cloned.
    ///
    /// Note: `FluidDexPool::sync` for the Fluid Swap logs only touches the
    /// combined reserves + `refresh_prices`; LogOperate additionally touches
    /// collateral/debt reserves. Price watermarks (`last_*price_1e27`,
    /// `last_swap_timestamp`) are refreshed from slot0 by the periodic task and
    /// are not written by the event path.
    fn realtime_owned_fields_differ(&self, baseline: &FluidDexPool) -> bool {
        self.last_synced_block != baseline.last_synced_block
            || self.token0_real_reserves_1e12 != baseline.token0_real_reserves_1e12
            || self.token1_real_reserves_1e12 != baseline.token1_real_reserves_1e12
            || self.token0_imag_reserves_1e12 != baseline.token0_imag_reserves_1e12
            || self.token1_imag_reserves_1e12 != baseline.token1_imag_reserves_1e12
            || self.col_token0_real_1e12 != baseline.col_token0_real_1e12
            || self.col_token1_real_1e12 != baseline.col_token1_real_1e12
            || self.col_token0_imag_1e12 != baseline.col_token0_imag_1e12
            || self.col_token1_imag_1e12 != baseline.col_token1_imag_1e12
            || self.debt_token0_real_1e12 != baseline.debt_token0_real_1e12
            || self.debt_token1_real_1e12 != baseline.debt_token1_real_1e12
            || self.debt_token0_imag_1e12 != baseline.debt_token0_imag_1e12
            || self.debt_token1_imag_1e12 != baseline.debt_token1_imag_1e12
            || self.liquidity_token0 != baseline.liquidity_token0
            || self.liquidity_token1 != baseline.liquidity_token1
            || self.liquidity_state_dirty != baseline.liquidity_state_dirty
            || self.token_a_price.to_bits() != baseline.token_a_price.to_bits()
            || self.token_b_price.to_bits() != baseline.token_b_price.to_bits()
    }

    /// Commit a periodic snapshot result computed from `baseline` (candidate)
    /// into the live pool (`self`). Must be called under the state write lock
    /// and performs no I/O.
    ///
    /// All fields owned by the periodic refresh (limits, fee/flags, shifts,
    /// utilization, price watermarks, ranges, sync timestamps) always take the
    /// candidate value. The reserve fields are only taken from the candidate
    /// when nothing realtime-owned changed since `baseline` was cloned; if an
    /// event landed while the snapshot was being fetched, the live
    /// (event-derived) reserves and spot prices win until the next quiet round
    /// re-anchors them. This is the same "never let an older snapshot overwrite
    /// newer realtime state" rule used by the other periodic sync loops.
    ///
    /// `last_synced_block` (the log watermark), token metadata, static init
    /// fields and `debt0_1e12`/`debt1_1e12` are never touched here.
    pub(crate) fn commit_periodic_snapshot(
        &mut self,
        baseline: &FluidDexPool,
        candidate: &FluidDexPool,
    ) {
        let realtime_changed = self.realtime_owned_fields_differ(baseline);

        self.center_price_1e27 = candidate.center_price_1e27;
        self.withdrawable_token0 = candidate.withdrawable_token0.clone();
        self.withdrawable_token1 = candidate.withdrawable_token1.clone();
        self.borrowable_token0 = candidate.borrowable_token0.clone();
        self.borrowable_token1 = candidate.borrowable_token1.clone();
        self.range_shift = candidate.range_shift;
        self.threshold_shift = candidate.threshold_shift;
        self.center_price_shift = candidate.center_price_shift;
        self.fee_1e6 = candidate.fee_1e6;
        self.revenue_cut_1e8 = candidate.revenue_cut_1e8;
        self.is_swap_paused = candidate.is_swap_paused;
        self.is_smart_collateral_enabled = candidate.is_smart_collateral_enabled;
        self.is_smart_debt_enabled = candidate.is_smart_debt_enabled;
        self.utilization_limit_token0 = candidate.utilization_limit_token0;
        self.utilization_limit_token1 = candidate.utilization_limit_token1;
        self.older_price_1e27 = candidate.older_price_1e27;
        self.last_stored_price_1e27 = candidate.last_stored_price_1e27;
        self.last_center_price_1e27 = candidate.last_center_price_1e27;
        self.last_swap_timestamp = candidate.last_swap_timestamp;
        // Never let a periodic snapshot roll the pool clock back behind a
        // newer realtime Swap/LogOperate event that landed while the RPC was
        // in flight.
        self.last_synced_block_timestamp = self
            .last_synced_block_timestamp
            .max(candidate.last_synced_block_timestamp);
        self.upper_range_1e27 = candidate.upper_range_1e27;
        self.lower_range_1e27 = candidate.lower_range_1e27;
        self.upper_range_pct_1e6 = candidate.upper_range_pct_1e6;
        self.lower_range_pct_1e6 = candidate.lower_range_pct_1e6;
        self.upper_threshold_pct_1e3 = candidate.upper_threshold_pct_1e3;
        self.lower_threshold_pct_1e3 = candidate.lower_threshold_pct_1e3;
        self.limits_sync_time = candidate.limits_sync_time;

        if !realtime_changed {
            self.token0_utilization = candidate.token0_utilization;
            self.token1_utilization = candidate.token1_utilization;
            self.liquidity_token0 = candidate.liquidity_token0;
            self.liquidity_token1 = candidate.liquidity_token1;
            self.liquidity_state_dirty = false;
            self.token0_real_reserves_1e12 = candidate.token0_real_reserves_1e12;
            self.token1_real_reserves_1e12 = candidate.token1_real_reserves_1e12;
            self.token0_imag_reserves_1e12 = candidate.token0_imag_reserves_1e12;
            self.token1_imag_reserves_1e12 = candidate.token1_imag_reserves_1e12;
            self.col_token0_real_1e12 = candidate.col_token0_real_1e12;
            self.col_token1_real_1e12 = candidate.col_token1_real_1e12;
            self.col_token0_imag_1e12 = candidate.col_token0_imag_1e12;
            self.col_token1_imag_1e12 = candidate.col_token1_imag_1e12;
            self.debt_token0_real_1e12 = candidate.debt_token0_real_1e12;
            self.debt_token1_real_1e12 = candidate.debt_token1_real_1e12;
            self.debt_token0_imag_1e12 = candidate.debt_token0_imag_1e12;
            self.debt_token1_imag_1e12 = candidate.debt_token1_imag_1e12;
        }
    }
}

impl AutomatedMarketMaker for FluidDexPool {
    fn address(&self) -> Address {
        self.address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        // Mainnet, Base, Arbitrum, Polygon, Plasma
        Some(vec![1, 8453, 42161, 137, 9745])
    }

    fn has_sufficient_liquidity(&self) -> bool {
        // Check real reserves (ignoring imaginary for safety baseline)
        // Reserves are scaled to 1e12.
        // 1_000_000_000 (10^9) represents 0.001 unit of the token.
        self.token0_real_reserves_1e12 > U256::from(1_000_000_000)
            && self.token1_real_reserves_1e12 > U256::from(1_000_000_000)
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

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![FluidDexT1::Swap::SIGNATURE_HASH, LogOperate::SIGNATURE_HASH]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let signature = log.topics()[0];
        if signature == FluidDexT1::Swap::SIGNATURE_HASH {
            let event = FluidDexT1::Swap::decode_log(&log.inner)?;
            let amount_in_1e12 = if event.swap0to1 {
                scale_to_1e12(U256::from(event.amountIn), self.token_a.decimals)
            } else {
                scale_to_1e12(U256::from(event.amountIn), self.token_b.decimals)
            };
            let amount_out_1e12 = if event.swap0to1 {
                scale_to_1e12(U256::from(event.amountOut), self.token_b.decimals)
            } else {
                scale_to_1e12(U256::from(event.amountOut), self.token_a.decimals)
            };
            // Advance the pool clock to the event's block timestamp before
            // applying the swap, so center-price shifts, limit expansion and
            // Liquidity Layer interest accrual use chain time instead of
            // staying frozen at the last snapshot timestamp.
            if let Some(ts) = log.block_timestamp {
                if ts > self.last_synced_block_timestamp {
                    self.last_synced_block_timestamp = ts;
                }
            }
            self.apply_swap_1e12(event.swap0to1, amount_in_1e12, amount_out_1e12);

            tracing::info!(
                target = "amms::fluid_dex::sync",
                block_number = ?log.block_number,
                pool = ?self.address,
                swap0to1 = event.swap0to1,
                amount_in = ?event.amountIn,
                amount_out = ?event.amountOut,
                "Swap"
            );

            return Ok(SyncAction::None);
        } else if signature == LogOperate::SIGNATURE_HASH {
            let event = LogOperate::decode_log(&log.inner)?;
            let is_token0 = event.token == self.token_a.address;
            let is_token1 = event.token == self.token_b.address;
            if !is_token0 && !is_token1 {
                return Ok(SyncAction::None);
            }
            if let Some(ts) = log.block_timestamp {
                if ts > self.last_synced_block_timestamp {
                    self.last_synced_block_timestamp = ts;
                }
            }
            let is_own_position = event.user == self.address;

            // The pool's own reserves / spot price are updated by the pair's
            // `Swap` event, which is emitted in the same transaction right
            // after these `operate()` calls. Mutating reserves here as well
            // would double count every swap. `LogOperate` only updates the
            // pool's Liquidity user position (needed for withdrawal/borrow
            // limit checks) and the token-global Liquidity words below; the
            // col/debt split is re-anchored by the periodic snapshot.

            // Mirror the Liquidity Layer operate() on this token from the
            // event's authoritative packed storage words (`totalAmounts` and
            // `exchangePricesAndConfig`), emitted after every successful
            // operate() by any user/protocol sharing the token. Own-position
            // user bookkeeping (supply/borrow amounts and expanding limits) is
            // replayed from the event amounts using the event's post-accrual
            // exchange prices.
            let event_ts = log
                .block_timestamp
                .unwrap_or(self.last_synced_block_timestamp);
            let available_utilization = {
                let state = if is_token0 {
                    &mut self.liquidity_token0
                } else {
                    &mut self.liquidity_token1
                };
                if state.is_available() {
                    if is_own_position {
                        let supply_ep =
                            (event.exchangePricesAndConfig >> 91usize) & mask(64);
                        let borrow_ep =
                            (event.exchangePricesAndConfig >> 155usize) & mask(64);
                        if !event.supplyAmount.is_zero()
                            && state.user_supply_available
                            && !supply_ep.is_zero()
                        {
                            state.apply_user_supply_operate(
                                event.supplyAmount,
                                supply_ep,
                                event_ts,
                            );
                        }
                        if !event.borrowAmount.is_zero()
                            && state.user_borrow_available
                            && !borrow_ep.is_zero()
                        {
                            state.apply_user_borrow_operate(
                                event.borrowAmount,
                                borrow_ep,
                                event_ts,
                            );
                        }
                    }
                    state.apply_event_words(
                        event.totalAmounts,
                        event.exchangePricesAndConfig,
                    );
                    Some(U256::from(state.utilization))
                } else {
                    None
                }
            };
            if let Some(utilization) = available_utilization {
                if is_token0 {
                    self.token0_utilization = utilization;
                } else {
                    self.token1_utilization = utilization;
                }
                self.liquidity_state_dirty = true;
            }

            tracing::info!(
                target = "amms::fluid_dex::sync",
                block_number = ?log.block_number,
                pool = ?self.address,
                user = ?event.user,
                token = ?event.token,
                supply_amount = ?event.supplyAmount,
                borrow_amount = ?event.borrowAmount,
                "LogOperate"
            );

            return Ok(SyncAction::None);
        }
        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_a.address, self.token_b.address]
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        if self.tokens().len() != 2 {
            return Err(AMMError::Msg("FluidDexPool tokens != 2".to_string()));
        }

        let (r0_u256, r1_u256) = self.total_imag_reserves();
        if r0_u256 < U256::from(MIN_POOL_RESERVE) || r1_u256 < U256::from(MIN_POOL_RESERVE) {
            return Ok(0.0);
        }
        let r0 = u256_to_float(r0_u256)?;
        let r1 = u256_to_float(r1_u256)?;

        if r0.is_zero() || r1.is_zero() {
            return Ok(0.0);
        }

        let shift = self.token_a.decimals as i32 - self.token_b.decimals as i32;
        let scale_factor = Float::with_val(MPFR_T_PRECISION, 10).pow(shift);

        let price_a_f = (r1 / r0) * &scale_factor;
        let price_a = price_a_f.to_f64();

        if base_token == self.token_a.address && quote_token == self.token_b.address {
            return Ok(price_a);
        }
        if base_token == self.token_b.address && quote_token == self.token_a.address {
            if price_a == 0.0 {
                return Ok(0.0);
            }
            return Ok(1.0 / price_a);
        }
        Err(AMMError::Msg("Token not in pool".to_string()))
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // 必须验证 BOTH base_token AND quote_token 都存在于池子中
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

        // 价格有效性校验：0 或非有限值表示价格未初始化或计算失败
        if price <= 0.0 || !price.is_finite() {
            return Err(AMMError::Msg("Invalid cached spot price".to_string()));
        }

        Ok(price)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        Ok(self
            .simulate_swap_internal(base_token, quote_token, amount_in)?
            .amount_out)
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let calc = self.simulate_swap_internal(base_token, quote_token, amount_in)?;
        if calc.amount_out_1e12.is_zero() {
            return Ok(U256::ZERO);
        }

        if calc.swap0to1 {
            if calc.amount_in_col_net > U256::ZERO {
                self.col_token0_real_1e12 = self
                    .col_token0_real_1e12
                    .saturating_add(calc.amount_in_col_net);
                self.col_token1_real_1e12 = self
                    .col_token1_real_1e12
                    .checked_sub(calc.amount_out_col)
                    .ok_or(AMMError::ArithmeticError)?;
                self.col_token0_imag_1e12 = self
                    .col_token0_imag_1e12
                    .checked_add(calc.amount_in_col_net)
                    .ok_or(AMMError::ArithmeticError)?;
                self.col_token1_imag_1e12 = self
                    .col_token1_imag_1e12
                    .checked_sub(calc.amount_out_col)
                    .ok_or(AMMError::ArithmeticError)?;
            }
            if calc.amount_in_debt_net > U256::ZERO {
                self.debt_token0_real_1e12 = self
                    .debt_token0_real_1e12
                    .saturating_add(calc.amount_in_debt_net);
                self.debt_token1_real_1e12 = self
                    .debt_token1_real_1e12
                    .checked_sub(calc.amount_out_debt)
                    .ok_or(AMMError::ArithmeticError)?;
                self.debt_token0_imag_1e12 = self
                    .debt_token0_imag_1e12
                    .checked_add(calc.amount_in_debt_net)
                    .ok_or(AMMError::ArithmeticError)?;
                self.debt_token1_imag_1e12 = self
                    .debt_token1_imag_1e12
                    .checked_sub(calc.amount_out_debt)
                    .ok_or(AMMError::ArithmeticError)?;
            }
        } else {
            if calc.amount_in_col_net > U256::ZERO {
                self.col_token1_real_1e12 = self
                    .col_token1_real_1e12
                    .saturating_add(calc.amount_in_col_net);
                self.col_token0_real_1e12 = self
                    .col_token0_real_1e12
                    .checked_sub(calc.amount_out_col)
                    .ok_or(AMMError::ArithmeticError)?;
                self.col_token1_imag_1e12 = self
                    .col_token1_imag_1e12
                    .checked_add(calc.amount_in_col_net)
                    .ok_or(AMMError::ArithmeticError)?;
                self.col_token0_imag_1e12 = self
                    .col_token0_imag_1e12
                    .checked_sub(calc.amount_out_col)
                    .ok_or(AMMError::ArithmeticError)?;
            }
            if calc.amount_in_debt_net > U256::ZERO {
                self.debt_token1_real_1e12 = self
                    .debt_token1_real_1e12
                    .saturating_add(calc.amount_in_debt_net);
                self.debt_token0_real_1e12 = self
                    .debt_token0_real_1e12
                    .checked_sub(calc.amount_out_debt)
                    .ok_or(AMMError::ArithmeticError)?;
                self.debt_token1_imag_1e12 = self
                    .debt_token1_imag_1e12
                    .checked_add(calc.amount_in_debt_net)
                    .ok_or(AMMError::ArithmeticError)?;
                self.debt_token0_imag_1e12 = self
                    .debt_token0_imag_1e12
                    .checked_sub(calc.amount_out_debt)
                    .ok_or(AMMError::ArithmeticError)?;
            }
        }

        self.token0_real_reserves_1e12 = self.col_token0_real_1e12 + self.debt_token0_real_1e12;
        self.token1_real_reserves_1e12 = self.col_token1_real_1e12 + self.debt_token1_real_1e12;
        self.token0_imag_reserves_1e12 = self.col_token0_imag_1e12 + self.debt_token0_imag_1e12;
        self.token1_imag_reserves_1e12 = self.col_token1_imag_1e12 + self.debt_token1_imag_1e12;

        let scale_1e27 = U256::from(10u64).pow(U256::from(27u64));
        let new_price_1e27 = if calc.swap0to1 {
            (self.token1_imag_reserves_1e12 * scale_1e27) / self.token0_imag_reserves_1e12
        } else {
            (self.token0_imag_reserves_1e12 * scale_1e27) / self.token1_imag_reserves_1e12
        };

        let current_timestamp = self.last_synced_block_timestamp;
        let time_diff = current_timestamp.saturating_sub(self.last_swap_timestamp);
        if time_diff == 0 {
            self.last_stored_price_1e27 = new_price_1e27;
        } else {
            self.older_price_1e27 = if self.last_stored_price_1e27.is_zero() {
                new_price_1e27
            } else {
                self.last_stored_price_1e27
            };
            self.last_stored_price_1e27 = new_price_1e27;
            self.last_center_price_1e27 = self.center_price_1e27;
            self.last_swap_timestamp = current_timestamp;
        }

        self.refresh_prices();
        Ok(calc.amount_out)
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        self.simulate_swap_exact_out_internal(base_token, quote_token, amount_out)
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        N::BlockResponse: BlockResponse,
        <N::BlockResponse as BlockResponse>::Header: BlockHeader,
        P: Provider<N> + Clone,
    {
        let resolver = DexReservesResolver::new(self.reserves_resolver, provider.clone());
        let res = resolver
            .getPoolReservesAdjusted(self.address)
            .block(block_number)
            .call()
            .await?;

        let dex = FluidDexT1::new(self.address, provider.clone());
        let dex_variables = dex
            .readFromStorage(B256::from(U256::from(0u64)))
            .block(block_number)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        let dex_variables2 = dex
            .readFromStorage(B256::from(U256::from(1u64)))
            .block(block_number)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        let range_shift = dex
            .readFromStorage(B256::from(U256::from(7u64)))
            .block(block_number)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        let threshold_shift = dex
            .readFromStorage(B256::from(U256::from(8u64)))
            .block(block_number)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        let center_price_shift = dex
            .readFromStorage(B256::from(U256::from(9u64)))
            .block(block_number)
            .call()
            .await
            .unwrap_or(U256::ZERO);
        let constants_view = dex.constantsView().block(block_number).call().await;
        let constants_view2 = dex.constantsView2().block(block_number).call().await;
        let _ = constants_view2;
        if let Ok(cv) = constants_view {
            self.liquidity_address = cv.liquidity;
            self.exchange_price_token0_slot = cv.exchangePriceToken0Slot;
            self.exchange_price_token1_slot = cv.exchangePriceToken1Slot;
            self.deployer_contract = cv.deployerContract;
        }

        if !self.liquidity_address.is_zero() {
            let liquidity = FluidLiquidity::new(self.liquidity_address, provider.clone());
            let exchange_price_token0 = liquidity
                .readFromStorage(self.exchange_price_token0_slot)
                .block(block_number)
                .call()
                .await
                .unwrap_or(U256::ZERO);
            let exchange_price_token1 = liquidity
                .readFromStorage(self.exchange_price_token1_slot)
                .block(block_number)
                .call()
                .await
                .unwrap_or(U256::ZERO);
            self.token0_utilization = decode_liquidity_utilization(exchange_price_token0);
            self.token1_utilization = decode_liquidity_utilization(exchange_price_token1);

            let (liq0, liq1) = futures::future::join(
                fetch_liquidity_token_state::<N, _>(
                    provider.clone(),
                    self.address,
                    res.token0,
                    exchange_price_token0,
                    block_number,
                ),
                fetch_liquidity_token_state::<N, _>(
                    provider.clone(),
                    self.address,
                    res.token1,
                    exchange_price_token1,
                    block_number,
                ),
            )
            .await;
            self.liquidity_token0 = liq0;
            self.liquidity_token1 = liq1;
        }

        // Token mapping reverted: We store raw 0xEeeee... address.
        // Core engine handles the logical mapping to WETH.

        let token_decimals =
            get_token_decimals::<N, _>(vec![res.token0, res.token1], provider.clone()).await?;

        let d0 = match token_decimals.get(&res.token0).copied() {
            Some(d) if d != 0 => d,
            _ if res.token0 == FLUID_NATIVE_ETH => 18,
            _ => {
                let decimals = IERC20::new(res.token0, provider.clone())
                    .decimals()
                    .call()
                    .await
                    .unwrap_or(18);
                if decimals == 0 {
                    18
                } else {
                    decimals
                }
            }
        };
        let d1 = match token_decimals.get(&res.token1).copied() {
            Some(d) if d != 0 => d,
            _ if res.token1 == FLUID_NATIVE_ETH => 18,
            _ => {
                let decimals = IERC20::new(res.token1, provider.clone())
                    .decimals()
                    .call()
                    .await
                    .unwrap_or(18);
                if decimals == 0 {
                    18
                } else {
                    decimals
                }
            }
        };
        self.token_a = Token::new_with_decimals(res.token0, d0);
        self.token_b = Token::new_with_decimals(res.token1, d1);
        let fee_1e4 = u32::try_from((dex_variables2 >> 2u32) & mask(17)).unwrap_or(0);
        self.fee_1e6 = fee_1e4;
        let revenue_cut_percent: U256 = (dex_variables2 >> 19u32) & mask(7);
        let revenue_cut = U256::from(100_000_000u64)
            .saturating_sub(revenue_cut_percent.saturating_mul(U256::from(fee_1e4)));
        self.revenue_cut_1e8 = if revenue_cut.is_zero() {
            U256::from(100_000_000u64)
        } else {
            revenue_cut
        };
        self.is_swap_paused = ((dex_variables2 >> 255) & U256::ONE) == U256::ONE;
        self.is_smart_collateral_enabled = (dex_variables2 & U256::ONE) == U256::ONE;
        self.is_smart_debt_enabled = ((dex_variables2 >> 1) & U256::ONE) == U256::ONE;
        self.utilization_limit_token0 = (dex_variables2 >> 228u32) & mask(10);
        self.utilization_limit_token1 = (dex_variables2 >> 238u32) & mask(10);
        self.center_price_1e27 = res.centerPrice;
        self.older_price_1e27 = decode_price_from_dex_variables(dex_variables, 1);
        self.last_stored_price_1e27 = decode_price_from_dex_variables(dex_variables, 41);
        self.last_center_price_1e27 = decode_price_from_dex_variables(dex_variables, 81);
        self.last_swap_timestamp = ((dex_variables >> 121u32) & mask(33)).to::<u64>();

        self.last_synced_block_timestamp =
            fetch_block_timestamp::<N, _>(provider.clone(), block_number).await;
        self.range_shift = range_shift;
        self.threshold_shift = threshold_shift;
        self.center_price_shift = center_price_shift;

        // Combined reserves (for backward compatibility)
        self.token0_real_reserves_1e12 =
            res.collateralReserves.token0RealReserves + res.debtReserves.token0RealReserves;
        self.token1_real_reserves_1e12 =
            res.collateralReserves.token1RealReserves + res.debtReserves.token1RealReserves;
        self.token0_imag_reserves_1e12 = res.collateralReserves.token0ImaginaryReserves
            + res.debtReserves.token0ImaginaryReserves;
        self.token1_imag_reserves_1e12 = res.collateralReserves.token1ImaginaryReserves
            + res.debtReserves.token1ImaginaryReserves;

        // Collateral pool reserves (for dual-pool routing)
        self.col_token0_real_1e12 = res.collateralReserves.token0RealReserves;
        self.col_token1_real_1e12 = res.collateralReserves.token1RealReserves;
        self.col_token0_imag_1e12 = res.collateralReserves.token0ImaginaryReserves;
        self.col_token1_imag_1e12 = res.collateralReserves.token1ImaginaryReserves;

        // Debt pool reserves (for dual-pool routing)
        self.debt_token0_real_1e12 = res.debtReserves.token0RealReserves;
        self.debt_token1_real_1e12 = res.debtReserves.token1RealReserves;
        self.debt_token0_imag_1e12 = res.debtReserves.token0ImaginaryReserves;
        self.debt_token1_imag_1e12 = res.debtReserves.token1ImaginaryReserves;
        self.debt0_1e12 = res.debtReserves.token0Debt;
        self.debt1_1e12 = res.debtReserves.token1Debt;

        // Limits for borrowable/withdrawable checks
        self.withdrawable_token0 = TokenLimitData {
            available: res.limits.withdrawableToken0.available,
            expands_to: res.limits.withdrawableToken0.expandsTo,
            expand_duration: res.limits.withdrawableToken0.expandDuration.to::<u64>(),
        };
        self.withdrawable_token1 = TokenLimitData {
            available: res.limits.withdrawableToken1.available,
            expands_to: res.limits.withdrawableToken1.expandsTo,
            expand_duration: res.limits.withdrawableToken1.expandDuration.to::<u64>(),
        };
        self.borrowable_token0 = TokenLimitData {
            available: res.limits.borrowableToken0.available,
            expands_to: res.limits.borrowableToken0.expandsTo,
            expand_duration: res.limits.borrowableToken0.expandDuration.to::<u64>(),
        };
        self.borrowable_token1 = TokenLimitData {
            available: res.limits.borrowableToken1.available,
            expands_to: res.limits.borrowableToken1.expandsTo,
            expand_duration: res.limits.borrowableToken1.expandDuration.to::<u64>(),
        };

        // Record sync time for limit expansion calculation
        self.limits_sync_time = self.last_synced_block_timestamp;

        let _ = self
            .update_center_price_from_chain::<N, _>(
                dex_variables,
                dex_variables2,
                provider.clone(),
                block_number,
                self.last_synced_block_timestamp,
            )
            .await;
        self.compute_ranges_from_dex(
            dex_variables,
            dex_variables2,
            self.last_synced_block_timestamp,
        );
        self.refresh_prices();
        Ok(self)
    }
}

/// Raw chain words for one Fluid DEX periodic refresh (limits + centerPrice).
/// Fetched lock-free (batch resolver + Multicall3); never applied directly to
/// the live pool.
#[derive(Clone)]
pub(crate) struct FluidDexPeriodicSnapshot {
    pub center_price: U256,
    pub collateral_reserves: CollateralReserves,
    pub debt_reserves: DebtReserves,
    pub limits: DexLimits,
    pub dex_variables: U256,
    pub dex_variables2: U256,
    pub range_shift: U256,
    pub threshold_shift: U256,
    pub center_price_shift: U256,
    pub external_center_price: U256,
    pub exchange_price_token0: U256,
    pub exchange_price_token1: U256,
    /// Liquidity Layer `totalAmounts[token]` words.
    pub total_amounts_token0: U256,
    pub total_amounts_token1: U256,
    /// Liquidity Layer `_userSupplyData[pool][token]` words.
    pub user_supply_token0: U256,
    pub user_supply_token1: U256,
    /// Liquidity Layer `_userBorrowData[pool][token]` words.
    pub user_borrow_token0: U256,
    pub user_borrow_token1: U256,
    /// Liquidity Layer `_configs2[token]` words.
    pub configs2_token0: U256,
    pub configs2_token1: U256,
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct FluidDexFactory {
    pub address: Address,
    pub creation_block: u64,
    pub pools: Vec<Address>,
    pub resolver: Option<Address>,
}

impl FluidDexFactory {
    pub fn new(
        address: Address,
        creation_block: u64,
        pools: Vec<Address>,
        resolver: Option<Address>,
    ) -> Self {
        Self {
            address,
            creation_block,
            pools,
            resolver,
        }
    }

    /// Batch initialize / resync Fluid DEX pools.
    ///
    /// Per chunk (up to 80 pools, same boundary as before) this performs:
    ///   1. one `getPoolsReservesAdjusted` call + one batched token-decimals call;
    ///   2. one Multicall3 `aggregate3` for the per-pool storage words
    ///      (slots 0/1/7/8/9 + `constantsView()`);
    ///   3. one Multicall3 `aggregate3` for the liquidity exchange-price slots
    ///      and `centerPrice()` hooks (only when at least one sub-call is needed).
    ///
    /// The block timestamp is fetched once per batch instead of once per pool.
    /// The legacy per-pool field assignments are unchanged; only the data-fetch
    /// mechanism changed.
    pub async fn sync_all_pools<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        N::BlockResponse: BlockResponse,
        <N::BlockResponse as BlockResponse>::Header: BlockHeader,
        P: Provider<N> + Clone,
    {
        if amms.is_empty() {
            return Ok(vec![]);
        }

        let total = amms.len();

        let resolver_address = match &amms[0] {
            AMM::FluidDexPool(pool) => pool.reserves_resolver,
            _ => return Err(AMMError::Msg("Expected FluidDexPool".to_string())),
        };

        let resolver = DexReservesResolver::new(resolver_address, provider.clone());
        let multicall = IFluidMulticall3::new(FLUID_MULTICALL3_ADDRESS, provider.clone());

        // The block timestamp is identical for every pool in the batch; the
        // legacy loop called getBlock once per pool.
        let block_timestamp = fetch_block_timestamp::<N, _>(provider.clone(), block_number).await;

        let mut futures = FuturesUnordered::new();

        for chunk in amms.chunks(80) {
            let resolver = resolver.clone();
            let multicall = multicall.clone();
            let provider = provider.clone();
            let chunk_pools: Vec<Address> = chunk.iter().map(|amm| amm.address()).collect();

            futures.push(async move {
                let res = resolver
                    .getPoolsReservesAdjusted(chunk_pools)
                    .block(block_number)
                    .call()
                    .await?;

                let mut tokens = Vec::new();
                for pool_res in &res {
                    tokens.push(pool_res.token0);
                    tokens.push(pool_res.token1);
                }

                let token_decimals = get_token_decimals::<N, _>(tokens, provider).await?;

                // Round A: per-pool storage words + constantsView for the chunk.
                let mut calls: Vec<IFluidMulticall3::Call3> = Vec::with_capacity(res.len() * 6);
                for pr in &res {
                    for slot in [0u64, 1, 7, 8, 9] {
                        calls.push(IFluidMulticall3::Call3 {
                            target: pr.pool,
                            allowFailure: true,
                            callData: FluidDexT1::readFromStorageCall {
                                slot_: B256::from(U256::from(slot)),
                            }
                            .abi_encode()
                            .into(),
                        });
                    }
                    calls.push(IFluidMulticall3::Call3 {
                        target: pr.pool,
                        allowFailure: true,
                        callData: FluidDexT1::constantsViewCall {}.abi_encode().into(),
                    });
                }

                let slot_results = multicall
                    .aggregate3(calls)
                    .block(block_number)
                    .call()
                    .await?;
                if slot_results.len() != res.len() * 6 {
                    return Err(AMMError::Msg(format!(
                        "Fluid sync_all_pools: unexpected Multicall3 response length {} (expected {})",
                        slot_results.len(),
                        res.len() * 6
                    )));
                }

                let mut pools: Vec<FluidDexPool> = Vec::with_capacity(res.len());
                let mut dex_variables_list: Vec<U256> = Vec::with_capacity(res.len());
                let mut dex_variables2_list: Vec<U256> = Vec::with_capacity(res.len());

                for (i, pr) in res.iter().enumerate() {
                    let base = i * 6;
                    let dex_variables = fluid_multicall_u256(&slot_results[base]);
                    let dex_variables2 = fluid_multicall_u256(&slot_results[base + 1]);
                    let range_shift = fluid_multicall_u256(&slot_results[base + 2]);
                    let threshold_shift = fluid_multicall_u256(&slot_results[base + 3]);
                    let center_price_shift = fluid_multicall_u256(&slot_results[base + 4]);

                    let mut pool = FluidDexPool::new(pr.pool, resolver_address);
                    // Handle FLUID_NATIVE_ETH decimals explicitly
                    let d0 = if pr.token0 == FLUID_NATIVE_ETH {
                        18
                    } else {
                        *token_decimals.get(&pr.token0).unwrap_or(&18)
                    };
                    let d1 = if pr.token1 == FLUID_NATIVE_ETH {
                        18
                    } else {
                        *token_decimals.get(&pr.token1).unwrap_or(&18)
                    };

                    pool.token_a = Token::new_with_decimals(pr.token0, d0);
                    pool.token_b = Token::new_with_decimals(pr.token1, d1);
                    pool.fee_1e6 = pr.fee.to::<u32>();
                    pool.center_price_1e27 = pr.centerPrice;

                    // dex_variables2 (slot 1) also carries the fee / revenue-cut /
                    // pause / smart-pool / utilization-limit configuration. The old
                    // batch path read slot 1 but only used its range/price bits,
                    // leaving these fields at Default. That made `simulate_swap`
                    // hit the `!smart_collateral && !smart_debt` guard and return
                    // zero until the first periodic sync. Mirror single-pool `init`.
                    let fee_1e4 =
                        u32::try_from((dex_variables2 >> 2u32) & mask(17)).unwrap_or(0);
                    let revenue_cut_percent: U256 = (dex_variables2 >> 19u32) & mask(7);
                    let revenue_cut = U256::from(100_000_000u64)
                        .saturating_sub(revenue_cut_percent.saturating_mul(U256::from(fee_1e4)));
                    pool.fee_1e6 = fee_1e4;
                    pool.revenue_cut_1e8 = if revenue_cut.is_zero() {
                        U256::from(100_000_000u64)
                    } else {
                        revenue_cut
                    };
                    pool.is_swap_paused = ((dex_variables2 >> 255) & U256::ONE) == U256::ONE;
                    pool.is_smart_collateral_enabled = (dex_variables2 & U256::ONE) == U256::ONE;
                    pool.is_smart_debt_enabled =
                        ((dex_variables2 >> 1) & U256::ONE) == U256::ONE;
                    pool.utilization_limit_token0 = (dex_variables2 >> 228u32) & mask(10);
                    pool.utilization_limit_token1 = (dex_variables2 >> 238u32) & mask(10);

                    if slot_results[base + 5].success {
                        if let Ok(cv) = <FluidDexT1::constantsViewCall as SolCall>::abi_decode_returns(
                            &slot_results[base + 5].returnData,
                        ) {
                            pool.liquidity_address = cv.liquidity;
                            pool.exchange_price_token0_slot = cv.exchangePriceToken0Slot;
                            pool.exchange_price_token1_slot = cv.exchangePriceToken1Slot;
                            pool.deployer_contract = cv.deployerContract;
                        }
                    }

                    pool.older_price_1e27 = decode_price_from_dex_variables(dex_variables, 1);
                    pool.last_stored_price_1e27 =
                        decode_price_from_dex_variables(dex_variables, 41);
                    pool.last_center_price_1e27 =
                        decode_price_from_dex_variables(dex_variables, 81);
                    pool.last_swap_timestamp =
                        ((dex_variables >> 121u32) & mask(33)).to::<u64>();
                    pool.range_shift = range_shift;
                    pool.threshold_shift = threshold_shift;
                    pool.center_price_shift = center_price_shift;

                    // Combined reserves (for backward compatibility)
                    pool.token0_real_reserves_1e12 = pr.collateralReserves.token0RealReserves
                        + pr.debtReserves.token0RealReserves;
                    pool.token1_real_reserves_1e12 = pr.collateralReserves.token1RealReserves
                        + pr.debtReserves.token1RealReserves;
                    pool.token0_imag_reserves_1e12 = pr.collateralReserves.token0ImaginaryReserves
                        + pr.debtReserves.token0ImaginaryReserves;
                    pool.token1_imag_reserves_1e12 = pr.collateralReserves.token1ImaginaryReserves
                        + pr.debtReserves.token1ImaginaryReserves;

                    // Collateral pool reserves (for dual-pool routing)
                    pool.col_token0_real_1e12 = pr.collateralReserves.token0RealReserves;
                    pool.col_token1_real_1e12 = pr.collateralReserves.token1RealReserves;
                    pool.col_token0_imag_1e12 = pr.collateralReserves.token0ImaginaryReserves;
                    pool.col_token1_imag_1e12 = pr.collateralReserves.token1ImaginaryReserves;

                    // Debt pool reserves (for dual-pool routing)
                    pool.debt_token0_real_1e12 = pr.debtReserves.token0RealReserves;
                    pool.debt_token1_real_1e12 = pr.debtReserves.token1RealReserves;
                    pool.debt_token0_imag_1e12 = pr.debtReserves.token0ImaginaryReserves;
                    pool.debt_token1_imag_1e12 = pr.debtReserves.token1ImaginaryReserves;
                    pool.debt0_1e12 = pr.debtReserves.token0Debt;
                    pool.debt1_1e12 = pr.debtReserves.token1Debt;

                    // Limits for borrowable/withdrawable checks
                    pool.withdrawable_token0 = TokenLimitData {
                        available: pr.limits.withdrawableToken0.available,
                        expands_to: pr.limits.withdrawableToken0.expandsTo,
                        expand_duration: pr.limits.withdrawableToken0.expandDuration.to::<u64>(),
                    };
                    pool.withdrawable_token1 = TokenLimitData {
                        available: pr.limits.withdrawableToken1.available,
                        expands_to: pr.limits.withdrawableToken1.expandsTo,
                        expand_duration: pr.limits.withdrawableToken1.expandDuration.to::<u64>(),
                    };
                    pool.borrowable_token0 = TokenLimitData {
                        available: pr.limits.borrowableToken0.available,
                        expands_to: pr.limits.borrowableToken0.expandsTo,
                        expand_duration: pr.limits.borrowableToken0.expandDuration.to::<u64>(),
                    };
                    pool.borrowable_token1 = TokenLimitData {
                        available: pr.limits.borrowableToken1.available,
                        expands_to: pr.limits.borrowableToken1.expandsTo,
                        expand_duration: pr.limits.borrowableToken1.expandDuration.to::<u64>(),
                    };

                    // Record sync time for limit expansion calculation
                    pool.limits_sync_time = block_timestamp;
                    pool.last_synced_block_timestamp = block_timestamp;

                    pools.push(pool);
                    dex_variables_list.push(dex_variables);
                    dex_variables2_list.push(dex_variables2);
                }

                // Round B: Liquidity Layer words (exchange prices, total amounts,
                // user modes, configs2) + centerPrice() hooks. These must be
                // batched after constantsView() / slot 1 decode supplies the
                // target addresses and slots.
                #[derive(Clone, Copy)]
                struct LiquiditySlotIndex {
                    exchange0: usize,
                    exchange1: usize,
                    total0: usize,
                    user_supply0: usize,
                    user_borrow0: usize,
                    configs2_0: usize,
                    total1: usize,
                    user_supply1: usize,
                    user_borrow1: usize,
                    configs2_1: usize,
                }
                let mut b_calls: Vec<IFluidMulticall3::Call3> = Vec::new();
                let mut b_liq: Vec<Option<LiquiditySlotIndex>> = vec![None; pools.len()];
                let mut b_center: Vec<Option<usize>> = vec![None; pools.len()];
                for (i, pool) in pools.iter().enumerate() {
                    if !pool.liquidity_address.is_zero() {
                        let mut push_call = |target: Address, data: Vec<u8>| -> usize {
                            let idx = b_calls.len();
                            b_calls.push(IFluidMulticall3::Call3 {
                                target,
                                allowFailure: true,
                                callData: data.into(),
                            });
                            idx
                        };
                        // Exchange-price / config words live at pool-derived
                        // slots (`constantsView().exchangePriceTokenXSlot`).
                        let exchange0 = push_call(
                            pool.liquidity_address,
                            FluidLiquidity::readFromStorageCall {
                                slot_: pool.exchange_price_token0_slot,
                            }
                            .abi_encode(),
                        );
                        let exchange1 = push_call(
                            pool.liquidity_address,
                            FluidLiquidity::readFromStorageCall {
                                slot_: pool.exchange_price_token1_slot,
                            }
                            .abi_encode(),
                        );
                        // Totals / user position / configs2 go through the
                        // official Liquidity resolver (no hardcoded layout slots).
                        let read_total = |token: Address| {
                            IFluidLiquidityResolver::getTotalAmountsCall { token_: token }
                                .abi_encode()
                        };
                        let read_supply = |token: Address| {
                            IFluidLiquidityResolver::getUserSupplyCall {
                                user_: pool.address,
                                token_: token,
                            }
                            .abi_encode()
                        };
                        let read_borrow = |token: Address| {
                            IFluidLiquidityResolver::getUserBorrowCall {
                                user_: pool.address,
                                token_: token,
                            }
                            .abi_encode()
                        };
                        let read_configs2 = |token: Address| {
                            IFluidLiquidityResolver::getConfigs2Call { token_: token }.abi_encode()
                        };
                        let total0 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_total(pool.token_a.address));
                        let user_supply0 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_supply(pool.token_a.address));
                        let user_borrow0 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_borrow(pool.token_a.address));
                        let configs2_0 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_configs2(pool.token_a.address));
                        let total1 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_total(pool.token_b.address));
                        let user_supply1 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_supply(pool.token_b.address));
                        let user_borrow1 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_borrow(pool.token_b.address));
                        let configs2_1 =
                            push_call(FLUID_LIQUIDITY_RESOLVER, read_configs2(pool.token_b.address));
                        b_liq[i] = Some(LiquiditySlotIndex {
                            exchange0,
                            exchange1,
                            total0,
                            user_supply0,
                            user_borrow0,
                            configs2_0,
                            total1,
                            user_supply1,
                            user_borrow1,
                            configs2_1,
                        });
                    }
                    if let Some(hook) = pool.center_price_hook(dex_variables2_list[i]) {
                        b_center[i] = Some(b_calls.len());
                        b_calls.push(IFluidMulticall3::Call3 {
                            target: hook,
                            allowFailure: true,
                            callData: ICenterPrice::centerPriceCall {}.abi_encode().into(),
                        });
                    }
                }

                let b_results = if b_calls.is_empty() {
                    Vec::new()
                } else {
                    match multicall
                        .aggregate3(b_calls)
                        .block(block_number)
                        .call()
                        .await
                    {
                        Ok(results) => results,
                        Err(e) => {
                            // Optional word: keep the legacy per-call
                            // unwrap_or(ZERO) degradation instead of failing
                            // the whole chunk.
                            tracing::warn!(
                                target: "amms::fluid_dex::init_batch",
                                error = ?e,
                                "Fluid batch centerPrice Multicall3 round failed; degrading to zero"
                            );
                            Vec::new()
                        }
                    }
                };

                let mut out = Vec::with_capacity(pools.len());
                for (i, mut pool) in pools.into_iter().enumerate() {
                    let dex_variables = dex_variables_list[i];
                    let dex_variables2 = dex_variables2_list[i];

                    if let Some(idx) = b_liq[i] {
                        let word = |j: usize| -> U256 {
                            b_results
                                .get(j)
                                .map(fluid_multicall_u256)
                                .unwrap_or(U256::ZERO)
                        };
                        let exchange_price0 = word(idx.exchange0);
                        let exchange_price1 = word(idx.exchange1);
                        pool.token0_utilization = decode_liquidity_utilization(exchange_price0);
                        pool.token1_utilization = decode_liquidity_utilization(exchange_price1);
                        pool.liquidity_token0 = LiquidityTokenState::from_words(
                            exchange_price0,
                            word(idx.total0),
                            word(idx.user_supply0),
                            word(idx.user_borrow0),
                            word(idx.configs2_0),
                        );
                        pool.liquidity_token1 = LiquidityTokenState::from_words(
                            exchange_price1,
                            word(idx.total1),
                            word(idx.user_supply1),
                            word(idx.user_borrow1),
                            word(idx.configs2_1),
                        );
                    }

                    let external_center_price =
                        b_center[i].and_then(|j| b_results.get(j)).map(fluid_multicall_u256).unwrap_or(U256::ZERO);
                    pool.apply_center_price_word(
                        dex_variables,
                        dex_variables2,
                        external_center_price,
                        block_timestamp,
                    );
                    pool.compute_ranges_from_dex(dex_variables, dex_variables2, block_timestamp);
                    pool.refresh_prices();

                    if let BlockId::Number(n) = block_number {
                        if let Some(bn) = n.as_number() {
                            pool.last_synced_block = bn;
                        }
                    }
                    out.push(AMM::FluidDexPool(pool));
                }

                Ok::<Vec<AMM>, AMMError>(out)
            });
        }

        let mut out: Vec<AMM> = Vec::with_capacity(total);
        while let Some(res) = futures.next().await {
            match res {
                Ok(mut chunk_out) => out.append(&mut chunk_out),
                Err(e) => {
                    tracing::error!("Failed to sync Fluid pool batch: {:?}", e);
                }
            }
        }

        let valid = out.len();
        let invalid = total.saturating_sub(valid);
        tracing::info!(
            target: "amms::fluid_dex::init_batch",
            total = total,
            valid = valid,
            invalid = invalid,
            "Batch initialization complete"
        );

        Ok(out)
    }

    pub async fn init_batch<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        Self::sync_all_pools::<N, _>(amms, block_number, provider).await
    }
}

impl DiscoverySync for FluidDexFactory {
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        async move {
            let resolver_addr = self.resolver.ok_or_else(|| {
                AMMError::Msg("FluidDexFactory: resolver address not set".to_string())
            })?;

            let pools = if self.pools.is_empty() {
                let rr = DexReservesResolver::new(resolver_addr, provider);
                rr.getAllPoolAddresses().block(to_block).call().await?
            } else {
                self.pools.clone()
            };

            Ok(pools
                .into_iter()
                .map(|address| AMM::FluidDexPool(FluidDexPool::new(address, resolver_addr)))
                .collect())
        }
    }

    fn sync<N, P>(
        &self,
        amms: Vec<AMM>,
        to_block: BlockId,
        provider: P,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        async move { Self::sync_all_pools::<N, _>(amms, to_block, provider).await }
    }
}

#[async_trait::async_trait]
impl AutomatedMarketMakerFactory for FluidDexFactory {
    type PoolVariant = FluidDexPool;

    fn address(&self) -> Address {
        self.address
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "FluidDexFactory does not support create_pool from logs".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        eips::BlockId,
        primitives::{Address, U256},
        providers::Provider,
        providers::ProviderBuilder,
        rpc::types::Filter,
        sol_types::SolEvent,
    };
    use std::str::FromStr;

    use crate::core::amm::AutomatedMarketMaker;
    use crate::dispatch::{
        amm::AMM,
        factory::DiscoverySync,
    };
    use crate::amms::fluid_dex::{
            DexReservesResolver, FluidDexFactory, FluidDexPool, FluidDexT1, FLUID_DEX_RESOLVER,
            FLUID_NATIVE_ETH,
        };

    const WSTETH_ETH_POOL: &str = "0x0B1a513ee24972DAEf112bC777a5610d4325C9e7";
    const USDC_USDT_POOL: &str = "0x667701e51B4D1Ca244F17C78F7aB8744B4C99F9B";

    fn get_provider() -> Option<impl Provider<alloy::network::Ethereum> + Clone> {
        dotenv::dotenv().ok();
        match std::env::var("ETHEREUM_PROVIDER") {
            Ok(url) => Some(ProviderBuilder::new().connect_http(url.parse().ok()?)),
            Err(_) => None,
        }
    }

    #[tokio::test]
    async fn test_fluid_dex_discover_and_init_pool() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let factory = FluidDexFactory::new(Address::ZERO, 0, vec![], Some(FLUID_DEX_RESOLVER));
        let pools = factory
            .discover::<alloy::network::Ethereum, _>(BlockId::latest(), provider.clone())
            .await?;
        assert!(!pools.is_empty(), "Should discover at least one pool");

        let pool_addr = pools[0].address();
        let code = provider.get_code_at(pool_addr).await?;
        if code.is_empty() {
            println!("Skipping test: Pool contract not found at {pool_addr}");
            return Ok(());
        }

        let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
        pool = pool
            .init::<alloy::network::Ethereum, _>(BlockId::latest(), provider.clone())
            .await?;

        assert_eq!(pool.tokens().len(), 2, "Pool should have 2 tokens");
        assert!(pool.token_a.decimals > 0, "Token A decimals should be > 0");
        assert!(pool.token_b.decimals > 0, "Token B decimals should be > 0");
        assert!(
            pool.token0_real_reserves_1e12 > U256::ZERO,
            "Token0 reserves should be > 0"
        );
        assert!(
            pool.token1_real_reserves_1e12 > U256::ZERO,
            "Token1 reserves should be > 0"
        );

        let price = pool.calculate_price(pool.token_a.address, pool.token_b.address)?;
        assert!(price > 0.0, "Price should be > 0");

        let amount_in = U256::from(10u64).pow(U256::from(pool.token_a.decimals as u64));
        let out = pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)?;
        assert!(out > U256::ZERO, "Swap output should be > 0");

        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_native_eth_pool() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let pool_addr = Address::from_str(WSTETH_ETH_POOL)?;

        let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
        pool = pool
            .init::<alloy::network::Ethereum, _>(BlockId::latest(), provider.clone())
            .await?;

        let native_eth = FLUID_NATIVE_ETH;

        let has_native_eth =
            pool.token_a.address == native_eth || pool.token_b.address == native_eth;
        assert!(
            has_native_eth,
            "wstETH/ETH pool should contain Native ETH token (0xEeeee...)"
        );

        if pool.token_a.address == native_eth {
            assert_eq!(
                pool.token_a.decimals, 18,
                "Native ETH should have 18 decimals"
            );
        }
        if pool.token_b.address == native_eth {
            assert_eq!(
                pool.token_b.decimals, 18,
                "Native ETH should have 18 decimals"
            );
        }

        let amount_in = U256::from(10u64).pow(U256::from(18u64)); // 1 token
        let out = pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)?;
        assert!(out > U256::ZERO, "Native ETH swap output should be > 0");

        println!(
            "Native ETH pool test passed: {} -> {} for 1 unit input",
            pool.token_a.address, out
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_swap_simulation_accuracy() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let test_pools = vec![WSTETH_ETH_POOL, USDC_USDT_POOL];

        for pool_addr_str in test_pools {
            let pool_addr = Address::from_str(pool_addr_str)?;
            let current_block = provider.get_block_number().await?;
            let from_block = current_block.saturating_sub(5000);

            let filter = Filter::new()
                .address(pool_addr)
                .event_signature(FluidDexT1::Swap::SIGNATURE_HASH)
                .from_block(from_block);

            let logs = provider.get_logs(&filter).await?;

            if logs.is_empty() {
                println!(
                    "No swap events for pool {} in last 5000 blocks, skipping",
                    pool_addr
                );
                continue;
            }

            let test_count = logs.len().min(5);
            let mut passed = 0;
            let mut total_deviation_bps = 0u64;

            for log in logs.iter().rev().take(test_count) {
                let event = FluidDexT1::Swap::decode_log(&log.inner)?;
                let block_number = log.block_number.unwrap();
                let prev_block = block_number - 1;

                let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
                pool = pool
                    .init::<alloy::network::Ethereum, _>(
                        BlockId::from(prev_block),
                        provider.clone(),
                    )
                    .await?;

                let (token_in, token_out) = if event.swap0to1 {
                    (pool.token_a.address, pool.token_b.address)
                } else {
                    (pool.token_b.address, pool.token_a.address)
                };

                let amount_out_sim =
                    pool.simulate_swap(token_in, token_out, U256::from(event.amountIn))?;
                let amount_out_actual = U256::from(event.amountOut);

                let diff = if amount_out_sim > amount_out_actual {
                    amount_out_sim - amount_out_actual
                } else {
                    amount_out_actual - amount_out_sim
                };

                let deviation_bps = if !amount_out_actual.is_zero() {
                    (diff * U256::from(10000) / amount_out_actual).to::<u64>()
                } else {
                    0
                };

                total_deviation_bps += deviation_bps;

                if deviation_bps <= 50 {
                    passed += 1;
                } else {
                    println!(
                        "Pool {} Block {}: Sim={}, Actual={}, Deviation={}bps (FAIL)",
                        pool_addr, block_number, amount_out_sim, amount_out_actual, deviation_bps
                    );
                }
            }

            let avg_deviation = total_deviation_bps / test_count as u64;
            println!(
                "Pool {}: {}/{} swaps passed (avg deviation: {}bps)",
                pool_addr, passed, test_count, avg_deviation
            );

            assert!(
                passed >= test_count / 2,
                "At least half of swap simulations should be within tolerance for pool {}",
                pool_addr
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_resolver_consistency() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let pool_addr = Address::from_str(WSTETH_ETH_POOL)?;
        let resolver_addr: Address = "0xC93876C0EEd99645DD53937b25433e311881A27C".parse()?;

        // Pin one block for both the init snapshot and the resolver query:
        // using `latest` for each independently is flaky because Fluid reserves
        // accrue interest every block.
        let block_id = BlockId::from(provider.get_block_number().await?);

        let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
        pool = pool
            .init::<alloy::network::Ethereum, _>(block_id, provider.clone())
            .await?;

        let resolver = DexReservesResolver::new(resolver_addr, provider.clone());
        let res = resolver
            .getPoolReservesAdjusted(pool_addr)
            .block(block_id)
            .call()
            .await?;

        let expected_real_0 =
            res.collateralReserves.token0RealReserves + res.debtReserves.token0RealReserves;
        let expected_real_1 =
            res.collateralReserves.token1RealReserves + res.debtReserves.token1RealReserves;

        assert_eq!(
            pool.token0_real_reserves_1e12, expected_real_0,
            "Token0 real reserves mismatch"
        );
        assert_eq!(
            pool.token1_real_reserves_1e12, expected_real_1,
            "Token1 real reserves mismatch"
        );

        let expected_imag_0 = res.collateralReserves.token0ImaginaryReserves
            + res.debtReserves.token0ImaginaryReserves;
        let expected_imag_1 = res.collateralReserves.token1ImaginaryReserves
            + res.debtReserves.token1ImaginaryReserves;

        assert_eq!(
            pool.token0_imag_reserves_1e12, expected_imag_0,
            "Token0 imag reserves mismatch"
        );
        assert_eq!(
            pool.token1_imag_reserves_1e12, expected_imag_1,
            "Token1 imag reserves mismatch"
        );

        println!("Resolver consistency test passed for pool {}", pool_addr);
        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_factory_sync_all_pools() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let factory = FluidDexFactory::new(Address::ZERO, 0, vec![], Some(FLUID_DEX_RESOLVER));
        let discovered = factory
            .discover::<alloy::network::Ethereum, _>(BlockId::latest(), provider.clone())
            .await?;

        let amms = discovered.into_iter().take(10).collect::<Vec<AMM>>();
        let synced = FluidDexFactory::sync_all_pools::<alloy::network::Ethereum, _>(
            amms.clone(),
            BlockId::latest(),
            provider,
        )
        .await?;

        assert_eq!(synced.len(), amms.len(), "All pools should be synced");

        for amm in synced {
            if let AMM::FluidDexPool(p) = amm {
                assert!(
                    p.token_a.decimals > 0,
                    "Synced pool should have valid decimals"
                );
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_simulate_swap_mut() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let pool_addr = Address::from_str(WSTETH_ETH_POOL)?;
        let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
        pool = pool
            .init::<alloy::network::Ethereum, _>(BlockId::latest(), provider.clone())
            .await?;

        let initial_r0 = pool.token0_real_reserves_1e12;
        let initial_r1 = pool.token1_real_reserves_1e12;

        let amount_in = U256::from(10u64).pow(U256::from(pool.token_a.decimals as u64)); // 1 token
        let out = pool.simulate_swap_mut(pool.token_a.address, pool.token_b.address, amount_in)?;

        assert!(
            pool.token0_real_reserves_1e12 != initial_r0,
            "Token0 reserves should change after swap"
        );
        assert!(
            pool.token1_real_reserves_1e12 != initial_r1,
            "Token1 reserves should change after swap"
        );

        assert!(
            pool.token0_real_reserves_1e12 > initial_r0,
            "Token0 reserves should increase (input)"
        );
        assert!(
            pool.token1_real_reserves_1e12 < initial_r1,
            "Token1 reserves should decrease (output)"
        );

        println!("simulate_swap_mut test passed, output: {}", out);
        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_resolver_get_total_pools() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let reserves_resolver: Address = "0xC93876C0EEd99645DD53937b25433e311881A27C".parse()?;
        let rr = DexReservesResolver::new(reserves_resolver, provider);
        let total = rr.getTotalPools().call().await?;
        assert!(total > 0, "Should have at least one pool");
        println!("Total Fluid DEX pools: {}", total);
        Ok(())
    }

    #[tokio::test]
    async fn test_fluid_dex_swap_accuracy_amm_approach() -> eyre::Result<()> {
        let Some(provider) = get_provider() else {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        };

        let test_pools = vec![
            (WSTETH_ETH_POOL, "wstETH/ETH"),
            (USDC_USDT_POOL, "USDC/USDT"),
        ];

        for (pool_addr_str, label) in test_pools {
            let pool_addr = Address::from_str(pool_addr_str)?;
            println!("\n=== Testing {} pool ({}) ===", label, pool_addr);

            let current_block = provider.get_block_number().await?;
            let from_block = current_block.saturating_sub(10000);

            let filter = Filter::new()
                .address(pool_addr)
                .event_signature(FluidDexT1::Swap::SIGNATURE_HASH)
                .from_block(from_block);

            let logs = provider.get_logs(&filter).await?;

            if logs.is_empty() {
                println!(
                    "No swap events for {} in last 10000 blocks, skipping",
                    label
                );
                continue;
            }

            let test_event = logs.iter().rev().find(|log| {
                if let Ok(event) = FluidDexT1::Swap::decode_log(&log.inner) {
                    event.amountIn > 0 && event.amountOut > 0
                } else {
                    false
                }
            });

            let Some(test_log) = test_event else {
                println!("No valid swap event with non-zero amounts for {}", label);
                continue;
            };

            let event = FluidDexT1::Swap::decode_log(&test_log.inner)?;
            let block_number = test_log.block_number.unwrap();
            let prev_block = block_number - 1;

            let mut pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
            pool = pool
                .init::<alloy::network::Ethereum, _>(BlockId::from(prev_block), provider.clone())
                .await?;

            let (token_in, token_out) = if event.swap0to1 {
                (pool.token_a.address, pool.token_b.address)
            } else {
                (pool.token_b.address, pool.token_a.address)
            };

            let base_amount = U256::from(event.amountIn);
            let actual_amount_out = U256::from(event.amountOut);

            println!("\n  Base swap from event at block {}:", block_number);
            println!("    Amount In: {}", base_amount);
            println!("    Actual Amount Out (on-chain): {}", actual_amount_out);

            let test_amounts = vec![
                base_amount,
                base_amount / U256::from(10u64),
                base_amount * U256::from(10u64),
                base_amount / U256::from(100u64),
                base_amount * U256::from(5u64),
            ];

            let mut all_passed = true;
            let mut max_deviation_bps = 0u64;

            for (idx, amount_in) in test_amounts.iter().enumerate() {
                if amount_in.is_zero() {
                    continue;
                }

                let mut test_pool = FluidDexPool::new(pool_addr, FLUID_DEX_RESOLVER);
                test_pool = test_pool
                    .init::<alloy::network::Ethereum, _>(
                        BlockId::from(prev_block),
                        provider.clone(),
                    )
                    .await?;

                let amount_out_sim = match test_pool.simulate_swap(token_in, token_out, *amount_in)
                {
                    Ok(out) => out,
                    Err(e) => {
                        println!(
                            "    Test {}: Sim failed for amount {}: {:?}",
                            idx + 1,
                            amount_in,
                            e
                        );
                        all_passed = false;
                        continue;
                    }
                };

                let expected_out = if *amount_in == base_amount {
                    actual_amount_out
                } else {
                    let ratio = if !base_amount.is_zero() {
                        U256::from(1000000u64) * *amount_in / base_amount
                    } else {
                        U256::ZERO
                    };
                    actual_amount_out * ratio / U256::from(1000000u64)
                };

                let diff = if amount_out_sim > expected_out {
                    amount_out_sim - expected_out
                } else {
                    expected_out - amount_out_sim
                };

                let deviation_bps = if !expected_out.is_zero() {
                    (diff * U256::from(10000) / expected_out).to::<u64>()
                } else {
                    0
                };

                if deviation_bps > max_deviation_bps {
                    max_deviation_bps = deviation_bps;
                }

                let status = if deviation_bps <= 100 {
                    "✅"
                } else {
                    all_passed = false;
                    "❌"
                };

                println!(
                    "    Test {}: Amount In = {} -> Sim Out = {}, Expected Out = {}, Deviation = {} bps {}",
                    idx + 1,
                    amount_in,
                    amount_out_sim,
                    expected_out,
                    deviation_bps,
                    status
                );
            }

            println!(
                "\n  {} pool summary: Max deviation = {} bps, Overall = {}",
                label,
                max_deviation_bps,
                if all_passed {
                    "✅ PASSED"
                } else {
                    "❌ FAILED"
                }
            );

            if label == "wstETH/ETH" {
                assert!(
                    max_deviation_bps <= 200,
                    "wstETH/ETH pool max deviation should be <= 2% (200 bps)"
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod test_sync_drift;

#[cfg(test)]
mod test_swap_simulate;

#[cfg(test)]
mod periodic_snapshot_tests {
    use super::*;

    fn base_pool() -> FluidDexPool {
        let mut pool = FluidDexPool::new(
            alloy::primitives::address!("00000000000000000000000000000000000000aa"),
            FLUID_DEX_RESOLVER,
        );
        pool.last_synced_block = 100;
        pool.token0_real_reserves_1e12 = U256::from(1000u64);
        pool.token1_real_reserves_1e12 = U256::from(2000u64);
        pool.token0_imag_reserves_1e12 = U256::from(3000u64);
        pool.token1_imag_reserves_1e12 = U256::from(4000u64);
        pool.col_token0_real_1e12 = U256::from(1000u64);
        pool.col_token1_real_1e12 = U256::from(2000u64);
        pool.col_token0_imag_1e12 = U256::from(3000u64);
        pool.col_token1_imag_1e12 = U256::from(4000u64);
        pool.token_a_price = 1.0;
        pool.token_b_price = 1.0;
        pool
    }

    fn snapshot() -> FluidDexPeriodicSnapshot {
        FluidDexPeriodicSnapshot {
            center_price: U256::from(2_000_000_000u64),
            collateral_reserves: CollateralReserves {
                token0RealReserves: U256::from(11u64),
                token1RealReserves: U256::from(22u64),
                token0ImaginaryReserves: U256::from(33u64),
                token1ImaginaryReserves: U256::from(44u64),
            },
            debt_reserves: DebtReserves {
                token0Debt: U256::ZERO,
                token1Debt: U256::ZERO,
                token0RealReserves: U256::from(5u64),
                token1RealReserves: U256::from(6u64),
                token0ImaginaryReserves: U256::from(7u64),
                token1ImaginaryReserves: U256::from(8u64),
            },
            limits: DexLimits {
                withdrawableToken0: TokenLimit {
                    available: U256::from(101u64),
                    expandsTo: U256::from(201u64),
                    expandDuration: U256::from(301u64),
                },
                withdrawableToken1: TokenLimit {
                    available: U256::from(102u64),
                    expandsTo: U256::from(202u64),
                    expandDuration: U256::from(302u64),
                },
                borrowableToken0: TokenLimit {
                    available: U256::from(103u64),
                    expandsTo: U256::from(203u64),
                    expandDuration: U256::from(303u64),
                },
                borrowableToken1: TokenLimit {
                    available: U256::from(104u64),
                    expandsTo: U256::from(204u64),
                    expandDuration: U256::from(304u64),
                },
            },
            dex_variables: U256::ZERO,
            dex_variables2: U256::ZERO,
            range_shift: U256::ZERO,
            threshold_shift: U256::ZERO,
            center_price_shift: U256::ZERO,
            external_center_price: U256::ZERO,
            exchange_price_token0: U256::ZERO,
            exchange_price_token1: U256::ZERO,
            total_amounts_token0: U256::ZERO,
            total_amounts_token1: U256::ZERO,
            user_supply_token0: U256::ZERO,
            user_supply_token1: U256::ZERO,
            user_borrow_token0: U256::ZERO,
            user_borrow_token1: U256::ZERO,
            configs2_token0: U256::ZERO,
            configs2_token1: U256::ZERO,
        }
    }

    fn candidate_from_baseline() -> FluidDexPool {
        let mut candidate = base_pool();
        candidate.apply_periodic_snapshot(&snapshot(), 1_000);
        candidate
    }

    #[test]
    fn quiet_round_applies_snapshot_reserves_and_limits() {
        let baseline = base_pool();
        let candidate = candidate_from_baseline();
        let mut live = baseline.clone();

        live.commit_periodic_snapshot(&baseline, &candidate);

        assert_eq!(live.token0_real_reserves_1e12, U256::from(16u64));
        assert_eq!(live.token1_real_reserves_1e12, U256::from(28u64));
        assert_eq!(live.token0_imag_reserves_1e12, U256::from(40u64));
        assert_eq!(live.token1_imag_reserves_1e12, U256::from(52u64));
        assert_eq!(live.debt_token0_real_1e12, U256::from(5u64));
        assert_eq!(live.center_price_1e27, U256::from(2_000_000_000u64));
        assert_eq!(live.withdrawable_token0.available, U256::from(101u64));
        assert_eq!(live.borrowable_token1.expands_to, U256::from(204u64));
        assert_eq!(live.withdrawable_token0.expand_duration, 301);
        assert_eq!(live.last_synced_block_timestamp, 1_000);
        assert_eq!(live.limits_sync_time, 1_000);
        // Log watermark / static state is never touched by the periodic refresh.
        assert_eq!(live.last_synced_block, 100);
    }

    #[test]
    fn realtime_reserves_win_when_event_landed_during_fetch() {
        let baseline = base_pool();
        let candidate = candidate_from_baseline();
        let mut live = baseline.clone();

        // Swap / LogOperate landed while the snapshot RPC was in flight.
        live.last_synced_block = 101;
        live.token0_real_reserves_1e12 = baseline.token0_real_reserves_1e12 + U256::from(7u64);
        live.col_token0_real_1e12 = baseline.col_token0_real_1e12 + U256::from(7u64);
        live.token_a_price = 1.25;

        live.commit_periodic_snapshot(&baseline, &candidate);

        // Realtime-owned fields stay as the event left them.
        assert_eq!(live.last_synced_block, 101);
        assert_eq!(
            live.token0_real_reserves_1e12,
            baseline.token0_real_reserves_1e12 + U256::from(7u64)
        );
        assert_eq!(
            live.col_token0_real_1e12,
            baseline.col_token0_real_1e12 + U256::from(7u64)
        );
        assert_eq!(live.token_a_price, 1.25);
        assert_eq!(
            live.token1_real_reserves_1e12,
            baseline.token1_real_reserves_1e12
        );

        // Snapshot-owned fields still apply.
        assert_eq!(live.center_price_1e27, U256::from(2_000_000_000u64));
        assert_eq!(live.withdrawable_token0.available, U256::from(101u64));
        assert_eq!(live.borrowable_token1.expands_to, U256::from(204u64));
        assert_eq!(live.last_synced_block_timestamp, 1_000);
        assert_eq!(live.limits_sync_time, 1_000);
    }

    #[test]
    fn same_block_event_with_unchanged_watermark_still_detected() {
        let baseline = base_pool();
        let candidate = candidate_from_baseline();
        let mut live = baseline.clone();
        // A second log in the same block advances no watermark but does change reserves.
        live.token1_imag_reserves_1e12 = baseline.token1_imag_reserves_1e12 + U256::from(1u64);

        live.commit_periodic_snapshot(&baseline, &candidate);

        assert_eq!(
            live.token1_imag_reserves_1e12,
            baseline.token1_imag_reserves_1e12 + U256::from(1u64)
        );
        assert_eq!(live.center_price_1e27, U256::from(2_000_000_000u64));
    }

    #[test]
    fn realtime_liquidity_deltas_survive_in_flight_snapshot_and_reanchor_when_quiet() {
        let baseline = base_pool();
        let candidate = candidate_from_baseline();
        let mut live = baseline.clone();

        // An event landed while the snapshot RPC was in flight: the incremental
        // Liquidity Layer update marks the pool dirty.
        live.liquidity_state_dirty = true;
        live.liquidity_token1.supply_exchange_price = 2;
        live.liquidity_token1.borrow_exchange_price = 3;
        live.liquidity_token1.utilization = 4_000;

        live.commit_periodic_snapshot(&baseline, &candidate);

        // Realtime liquidity state wins; candidate's (zeroed) words are not
        // allowed to overwrite it until a quiet round re-anchors.
        assert!(live.liquidity_state_dirty);
        assert_eq!(live.liquidity_token1.supply_exchange_price, 2);
        assert_eq!(live.liquidity_token1.borrow_exchange_price, 3);
        assert_eq!(live.liquidity_token1.utilization, 4_000);

        // Quiet round: candidate snapshot (fresh anchor) replaces it and clears dirty.
        let baseline2 = live.clone();
        let mut candidate2 = baseline2.clone();
        candidate2.apply_periodic_snapshot(&snapshot(), 2_000);
        let mut live2 = baseline2.clone();
        live2.commit_periodic_snapshot(&baseline2, &candidate2);
        assert!(!live2.liquidity_state_dirty);
        assert_eq!(live2.liquidity_token1.supply_exchange_price, 0);
        assert_eq!(live2.liquidity_token1.utilization, 0);
    }

    #[test]
    fn commit_snapshot_never_rolls_back_realtime_clock() {
        let baseline = base_pool();
        let candidate = candidate_from_baseline();
        let mut live = baseline.clone();
        // A realtime event advanced the clock past the snapshot block while
        // the periodic RPC was in flight.
        live.last_synced_block_timestamp = 1_500;

        live.commit_periodic_snapshot(&baseline, &candidate);

        assert_eq!(live.last_synced_block_timestamp, 1_500);
        // Snapshot-owned fields still apply normally.
        assert_eq!(live.center_price_1e27, U256::from(2_000_000_000u64));
    }
}

#[cfg(test)]
mod liquidity_cap_tests {
    use super::*;

    /// Block 26755848 (the block of the reported revert).
    const BLOCK_TS: u64 = 1_798_787_615;

    fn h(s: &str) -> U256 {
        s.parse::<U256>().expect("valid uint")
    }

    fn i(v: i64) -> I256 {
        I256::try_from(v).expect("valid int")
    }

    /// Build the wstETH/ETH pool state of block 26755848 from the chain words
    /// captured in the issue report (resolver reserves/limits + storage slots).
    fn fixture_pool() -> FluidDexPool {
        let wsteth = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
        let eth = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
        let mut pool = FluidDexPool::new(
            address!("0B1a513ee24972DAEf112bC777a5610d4325C9e7"),
            FLUID_DEX_RESOLVER,
        );
        pool.token_a = Token::new_with_decimals(wsteth, 18);
        pool.token_b = Token::new_with_decimals(eth, 18);
        pool.liquidity_address = FLUID_LIQUIDITY_LAYER;
        pool.debt0_1e12 = h("7418626747505611");
        pool.debt1_1e12 = h("7657258323248145");

        let limit = |available: &str| TokenLimit {
            available: h(available),
            expandsTo: h(available),
            expandDuration: U256::ZERO,
        };
        let snap = FluidDexPeriodicSnapshot {
            center_price: h("1253460973919121374000000000"),
            collateral_reserves: CollateralReserves {
                token0RealReserves: h("6837677047368691"),
                token1RealReserves: h("10393468552088681"),
                token0ImaginaryReserves: h("20155408280923294349"),
                token1ImaginaryReserves: h("25246904325397239405"),
            },
            debt_reserves: DebtReserves {
                token0Debt: h("7418626747505611"),
                token1Debt: h("7657258323248145"),
                token0RealReserves: h("6110959505211242"),
                token1RealReserves: h("9288834631337429"),
                token0ImaginaryReserves: h("18013262105432551303"),
                token1ImaginaryReserves: h("22563626525843442184"),
            },
            limits: DexLimits {
                withdrawableToken0: limit("3418838523684345577537"),
                withdrawableToken1: limit("3184147320929439897804"),
                borrowableToken0: limit("3709313373752805551249"),
                borrowableToken1: limit("3024939954882967902913"),
            },
            dex_variables: h(
                "0x000000000000000000070000f0d66ea2d70335abe2770308b8d4770308ce1e76",
            ),
            dex_variables2: h(
                "0x00edbb6e379846813f44a000000000000030ffffff00000002ee000008c80193",
            ),
            range_shift: U256::ZERO,
            threshold_shift: U256::ZERO,
            center_price_shift: U256::ZERO,
            external_center_price: U256::ZERO,
            exchange_price_token0: h(
                "0x0200000000000007ca485a83680000079108745df9acdd30dc01234e03e8000d",
            ),
            exchange_price_token1: h(
                "0x00000000000000081d42b15be8000007e9072eb599acdd457c0128acc3e800f9",
            ),
            total_amounts_token0: h(
                "0x0000000000000000baea3906dfa92b1200000000000000008ea5f5bf57b30414",
            ),
            total_amounts_token1: h(
                "0x000000000000000085c7357a8b3a4b1400000000000000009a5fe25aa8ae8914",
            ),
            user_supply_token0: h(
                "0x38ee50c4bac43f000e104e20d66ea2d7646fb2d6183a1e21646fb2d6183a1e23",
            ),
            user_supply_token1: h(
                "0x00000000035a3f000e104e20d66ea2d703851ddc33d89a230320139c1c7f7e25",
            ),
            user_borrow_token0: h(
                "0x00000db903803f000e104e20d66ea2d719b6c9b5324f5c25779e6246edbf2823",
            ),
            user_borrow_token1: h(
                "0x0000086d062540000e104e20d66ea2d716a50f281a4cae257436c6bdcf820e23",
            ),
            configs2_token0: h(
                "0x000000000000000000000000000000000000000000000000000000000000251c",
            ),
            configs2_token1: U256::ZERO,
        };
        pool.apply_periodic_snapshot(&snap, BLOCK_TS);
        pool.refresh_prices();
        pool
    }

    #[test]
    fn decodes_liquidity_layer_words_from_fixture() {
        let pool = fixture_pool();
        let t0 = pool.liquidity_token0;
        let t1 = pool.liquidity_token1;
        assert!(t0.is_available() && t1.is_available());

        assert_eq!(t0.utilization, 3384);
        assert_eq!(t0.borrow_rate, 13);
        assert_eq!(t0.fee, 1000);
        assert_eq!(t0.update_threshold, 18);
        assert_eq!(t0.last_update_timestamp, 1_798_786_103);
        assert_eq!(t0.supply_exchange_price, 1_039_936_687_039);
        assert_eq!(t0.borrow_exchange_price, 1_070_672_334_957);
        assert!(t0.uses_configs2);
        assert_eq!(t0.max_utilization, 9500);
        assert!(t0.user_supply_with_interest && t0.user_borrow_with_interest);
        assert_eq!(t0.supply_with_interest, h("42102341331771119894528"));
        assert_eq!(t0.borrow_with_interest, h("13791887705384839544832"));
        assert_eq!(t0.supply_interest_free, U256::ZERO);
        assert_eq!(t0.borrow_interest_free, U256::ZERO);

        assert_eq!(t1.utilization, 8883);
        assert_eq!(t1.borrow_rate, 249);
        assert_eq!(t1.update_threshold, 18);
        assert_eq!(t1.last_update_timestamp, 1_798_787_423);
        assert_eq!(t1.supply_exchange_price, 1_087_178_659_507);
        assert_eq!(t1.borrow_exchange_price, 1_115_220_749_181);
        assert!(!t1.uses_configs2);
        assert_eq!(t1.supply_with_interest, h("45563324348962238889984"));
        assert_eq!(t1.borrow_with_interest, h("39484343614865291608064"));

        assert_eq!(pool.token0_utilization, U256::from(3384u64));
        assert_eq!(pool.token1_utilization, U256::from(8883u64));
        assert_eq!(pool.utilization_limit_token0, U256::from(950u64));
        assert_eq!(pool.utilization_limit_token1, U256::from(950u64));
        assert_eq!(pool.fee_1e6, 100);
        assert!(pool.is_smart_collateral_enabled && pool.is_smart_debt_enabled);
        assert!(!pool.liquidity_state_dirty);
    }

    #[test]
    fn accrued_exchange_prices_match_contract_calc() {
        let pool = fixture_pool();
        let (t0_supply, t0_borrow) = pool.liquidity_token0.accrued_exchange_prices(BLOCK_TS);
        assert_eq!(t0_supply, U256::from(1_039_936_706_779u64));
        assert_eq!(t0_borrow, U256::from(1_070_672_401_691u64));

        let t1 = pool.liquidity_token1;
        let (t1_supply, t1_borrow) = t1.accrued_exchange_prices(BLOCK_TS);
        assert_eq!(t1_supply, U256::from(1_087_178_791_271u64));
        assert_eq!(t1_borrow, U256::from(1_115_220_918_247u64));

        // No elapsed time -> stored prices are returned unchanged.
        assert_eq!(
            t1.accrued_exchange_prices(t1.last_update_timestamp),
            (
                U256::from(t1.supply_exchange_price),
                U256::from(t1.borrow_exchange_price)
            )
        );
        // A later timestamp only grows both prices.
        let (later_supply, later_borrow) = t1.accrued_exchange_prices(BLOCK_TS + 3_600);
        assert!(later_supply >= t1_supply && later_borrow > t1_borrow);
    }

    #[test]
    fn quote_matches_chain_utilization_cap_boundary() {
        let pool = fixture_pool();
        let wsteth = pool.token_a.address;
        let eth = pool.token_b.address;

        // 1 wstETH executable with the same output as the chain quote.
        let one = U256::from(10u64).pow(U256::from(18u64));
        assert_eq!(
            pool.simulate_swap(wsteth, eth, one).unwrap(),
            h("1252486609091000000")
        );

        // The reported swap (2810.105648326654977636 wstETH) reverts on-chain
        // with DexT1__LiquidityLayerTokenUtilizationCapReached (51011); the
        // model must report it as non-executable instead of returning a quote.
        let report_in = h("2810105648326654977636");
        assert_eq!(
            pool.simulate_swap(wsteth, eth, report_in).unwrap(),
            U256::ZERO
        );

        // Chain-verified window at block 26755848: last executable input and
        // the first input that reverts with 51011 (eth_call + stateDiff).
        let max_ok = h("2484733334409072995185");
        let first_fail = h("2484733334410004317759");
        assert!(pool.simulate_swap(wsteth, eth, max_ok).unwrap() > U256::ZERO);
        assert_eq!(
            pool.simulate_swap(wsteth, eth, first_fail).unwrap(),
            U256::ZERO
        );
    }

    /// Synthetic dual-pool state with huge reserves so no other guard is hit
    /// before the 51045 check (borrowable/withdrawable are left at zero, so a
    /// swap that passes 51045 simply returns Ok(0)).
    fn synthetic_pool() -> FluidDexPool {
        let mut pool = FluidDexPool::default();
        pool.address = address!("00000000000000000000000000000000000000bb");
        pool.token_a =
            Token::new_with_decimals(address!("0000000000000000000000000000000000000001"), 18);
        pool.token_b =
            Token::new_with_decimals(address!("0000000000000000000000000000000000000002"), 18);
        pool.is_swap_paused = false;
        pool.is_smart_collateral_enabled = true;
        pool.is_smart_debt_enabled = true;
        pool.fee_1e6 = 100;
        pool.revenue_cut_1e8 = U256::from(100_000_000u64);
        pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27u64));
        pool.upper_range_1e27 = pool.center_price_1e27 * U256::from(2u64);
        pool.lower_range_1e27 = pool.center_price_1e27 / U256::from(2u64);
        // in-side imag below 2**97 so `amount_to_swap <= x96` holds at the 51045 boundary.
        let in_imag = U256::from(10u64).pow(U256::from(28u64));
        let out_reserve = U256::from(10u64).pow(U256::from(30u64));
        pool.col_token0_imag_1e12 = in_imag;
        pool.debt_token0_imag_1e12 = in_imag;
        pool.col_token1_imag_1e12 = out_reserve;
        pool.debt_token1_imag_1e12 = out_reserve;
        pool.col_token0_real_1e12 = in_imag;
        pool.debt_token0_real_1e12 = in_imag;
        pool.col_token1_real_1e12 = out_reserve;
        pool.debt_token1_real_1e12 = out_reserve;
        pool.token0_real_reserves_1e12 = in_imag * U256::from(2u64);
        pool.token0_imag_reserves_1e12 = in_imag * U256::from(2u64);
        pool.token1_real_reserves_1e12 = out_reserve * U256::from(2u64);
        pool.token1_imag_reserves_1e12 = out_reserve * U256::from(2u64);
        pool
    }

    #[test]
    fn swap_in_limiting_amounts_uses_only_enabled_pools() {
        let mut pool = synthetic_pool();
        let token_a = pool.token_a.address;
        let token_b = pool.token_b.address;
        // 18 decimals: amount_in (wei) = amount_to_swap (1e12 units) * 1e6.
        let scale_in = U256::from(1_000_000u64);

        let col_only_limit = pool.col_token0_imag_1e12 / U256::from(2u64);
        let above_col_only = (col_only_limit + U256::ONE) * scale_in;

        // Smart debt disabled: on-chain `ds_` is not populated, so the 51045
        // limit is collateral imaginary / 2 only.
        pool.is_smart_debt_enabled = false;
        assert!(matches!(
            pool.simulate_swap(token_a, token_b, above_col_only),
            Err(AMMError::ArithmeticError)
        ));

        // Both pools enabled: limit is (col + debt) / 2, so the same input no
        // longer trips the 51045 guard.
        pool.is_smart_debt_enabled = true;
        assert!(!matches!(
            pool.simulate_swap(token_a, token_b, above_col_only),
            Err(AMMError::ArithmeticError)
        ));

        // Just above the combined limit -> 51045.
        let both_limit =
            (pool.col_token0_imag_1e12 + pool.debt_token0_imag_1e12) / U256::from(2u64);
        let above_both = (both_limit + U256::ONE) * scale_in;
        assert!(matches!(
            pool.simulate_swap(token_a, token_b, above_both),
            Err(AMMError::ArithmeticError)
        ));
    }

    /// BigMathMinified `toBigNumber(..., 56, 8, ROUND_DOWN)` packing used by
    /// `totalAmounts` event/storage fields in tests.
    fn pack_big(value: U256) -> U256 {
        if value.is_zero() {
            return U256::ZERO;
        }
        let mut exponent = 0usize;
        let mut coefficient = value;
        let max_coefficient = (U256::ONE << 56usize) - U256::ONE;
        while coefficient > max_coefficient {
            coefficient >>= 1usize;
            exponent += 1;
        }
        (coefficient << 8usize) | U256::from(exponent as u64)
    }

    fn pack_total_amounts(
        supply_with_interest: U256,
        supply_interest_free: U256,
        borrow_with_interest: U256,
        borrow_interest_free: U256,
    ) -> U256 {
        pack_big(supply_with_interest)
            | (pack_big(supply_interest_free) << 64usize)
            | (pack_big(borrow_with_interest) << 128usize)
            | (pack_big(borrow_interest_free) << 192usize)
    }

    fn pack_config_fields(state: &LiquidityTokenState) -> U256 {
        let mut word = U256::ZERO;
        word |= U256::from(state.borrow_rate);
        word |= U256::from(state.fee) << 16usize;
        word |= U256::from(state.utilization) << 30usize;
        word |= U256::from(state.update_threshold) << 44usize;
        word |= U256::from(state.last_update_timestamp) << 58usize;
        word |= U256::from(state.supply_exchange_price) << 91usize;
        word |= U256::from(state.borrow_exchange_price) << 155usize;
        word |= U256::from(state.supply_ratio) << 219usize;
        word |= U256::from(state.borrow_ratio) << 234usize;
        if state.uses_configs2 {
            word |= U256::ONE << 249usize;
        }
        word
    }

    fn operate_log(
        user: Address,
        token: Address,
        supply_amount: I256,
        borrow_amount: I256,
        total_amounts: U256,
        exchange_prices_and_config: U256,
        block: u64,
        block_ts: u64,
    ) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: FLUID_LIQUIDITY_LAYER,
                data: LogOperate {
                    user,
                    token,
                    supplyAmount: supply_amount,
                    borrowAmount: borrow_amount,
                    withdrawTo: Address::ZERO,
                    borrowTo: Address::ZERO,
                    totalAmounts: total_amounts,
                    exchangePricesAndConfig: exchange_prices_and_config,
                }
                .encode_log_data(),
            },
            block_number: Some(block),
            block_timestamp: Some(block_ts),
            ..Default::default()
        }
    }

    #[test]
    fn event_words_override_totals_and_config() {
        let mut s = LiquidityTokenState {
            uses_configs2: false,
            max_utilization: 9500,
            ..Default::default()
        };
        let source = LiquidityTokenState {
            borrow_rate: 775,
            fee: 1000,
            utilization: 9203,
            update_threshold: 134,
            last_update_timestamp: 1_798_750_115,
            supply_exchange_price: 1_182_673_713_507,
            borrow_exchange_price: 1_250_892_565_931,
            supply_ratio: 3,
            borrow_ratio: 5,
            uses_configs2: true,
            ..Default::default()
        };
        let totals = pack_total_amounts(
            U256::from(111u64),
            U256::from(222u64),
            U256::from(333u64),
            U256::from(444u64),
        );
        s.apply_event_words(totals, pack_config_fields(&source));

        assert_eq!(s.supply_with_interest, U256::from(111u64));
        assert_eq!(s.supply_interest_free, U256::from(222u64));
        assert_eq!(s.borrow_with_interest, U256::from(333u64));
        assert_eq!(s.borrow_interest_free, U256::from(444u64));
        assert_eq!(s.borrow_rate, 775);
        assert_eq!(s.fee, 1000);
        assert_eq!(s.utilization, 9203);
        assert_eq!(s.update_threshold, 134);
        assert_eq!(s.last_update_timestamp, 1_798_750_115);
        assert_eq!(s.supply_exchange_price, 1_182_673_713_507);
        assert_eq!(s.borrow_exchange_price, 1_250_892_565_931);
        assert_eq!(s.supply_ratio, 3);
        assert_eq!(s.borrow_ratio, 5);
        assert!(s.uses_configs2);
        // `max_utilization` lives in the separate configs2 mapping, not in
        // the event word, so it must be preserved.
        assert_eq!(s.max_utilization, 9500);
    }

    #[test]
    fn sync_log_operate_updates_liquidity_state_without_rpc() {
        let mut pool = fixture_pool();
        let wsteth = pool.token_a.address;
        let eth = pool.token_b.address;
        let before = pool.liquidity_token1;
        let before_col1_real = pool.col_token1_real_1e12;
        let before_token1_real = pool.token1_real_reserves_1e12;

        // Output-token side of a swap: withdraw 3700 ETH collateral and borrow
        // 100 ETH debt (amounts in token base units).
        let out_col = U256::from(3_700u64) * U256::from(10u64).pow(U256::from(18u64));
        let out_debt = U256::from(100u64) * U256::from(10u64).pow(U256::from(18u64));
        let (supply_ep, borrow_ep) = before.accrued_exchange_prices(BLOCK_TS);
        let scale = U256::from(10u64).pow(U256::from(12u64));
        let supply_raw = ceil_div(out_col * scale, supply_ep);
        let borrow_raw = ceil_div(out_debt * scale, borrow_ep);

        // The event carries the authoritative post-operate storage words.
        let new_supply = before.supply_with_interest - supply_raw;
        let new_borrow = before.borrow_with_interest + borrow_raw;
        let new_utilization = (new_borrow * borrow_ep * U256::from(10_000u64)
            / (new_supply * supply_ep))
            .to::<u64>() as u16;
        assert!(new_utilization > 9_500);
        let post_state = LiquidityTokenState {
            utilization: new_utilization,
            last_update_timestamp: BLOCK_TS,
            supply_exchange_price: supply_ep.to::<u64>(),
            borrow_exchange_price: borrow_ep.to::<u64>(),
            ..before
        };
        let total_amounts = pack_total_amounts(new_supply, U256::ZERO, new_borrow, U256::ZERO);
        let log = operate_log(
            pool.address,
            eth,
            -I256::try_from(out_col).unwrap(),
            I256::try_from(out_debt).unwrap(),
            total_amounts,
            pack_config_fields(&post_state),
            26_755_848,
            BLOCK_TS,
        );

        pool.sync(&log).expect("LogOperate must apply");

        // The pair's Swap event owns the reserve delta; own LogOperate must not
        // double-apply it.
        assert_eq!(pool.col_token1_real_1e12, before_col1_real);
        assert_eq!(pool.token1_real_reserves_1e12, before_token1_real);
        assert!(pool.liquidity_state_dirty);
        assert_eq!(
            pool.token1_utilization,
            U256::from(pool.liquidity_token1.utilization)
        );
        assert_eq!(pool.liquidity_token1.utilization, new_utilization);
        assert_eq!(
            pool.liquidity_token1.supply_with_interest,
            decode_big_number(total_amounts & mask(64))
        );
        assert_eq!(
            pool.liquidity_token1.borrow_with_interest,
            decode_big_number((total_amounts >> 128usize) & mask(64))
        );
        assert_eq!(
            pool.liquidity_token1.last_update_timestamp,
            BLOCK_TS
        );
        assert_eq!(
            pool.liquidity_token1.supply_exchange_price,
            supply_ep.to::<u64>()
        );
        assert_eq!(
            pool.liquidity_token1.borrow_exchange_price,
            borrow_ep.to::<u64>()
        );

        // Own-position bookkeeping replays the user supply/borrow data with
        // the event's post-accrual exchange prices.
        assert_eq!(
            pool.liquidity_token1.user_supply_raw,
            before.user_supply_raw - supply_raw
        );
        assert_eq!(
            pool.liquidity_token1.user_borrow_raw,
            before.user_borrow_raw + borrow_raw
        );

        // The token0 state is untouched by a token1 operate.
        assert_eq!(pool.liquidity_token0, fixture_pool().liquidity_token0);

        // With the utilization now pushed well above the 9500 cap, quoting
        // must reject as non-executable.
        let one = U256::from(10u64).pow(U256::from(18u64));
        assert_eq!(pool.simulate_swap(wsteth, eth, one).unwrap(), U256::ZERO);
    }

    #[test]
    fn dirty_state_keeps_conservative_band_below_utilization_cap() {
        let mut pool = fixture_pool();
        let state = pool.liquidity_token1;
        let (supply_ep, borrow_ep) = state.accrued_exchange_prices(BLOCK_TS);
        let supply_total = state.supply_with_interest * supply_ep;
        let borrow_total = state.borrow_with_interest * borrow_ep;

        // Scaled totals are `raw * exchange_price`; one wei is worth
        // `exchange_price / 1e12` scaled units, so wei = scaled / 1e12.
        let scale_1e12 = U256::from(10u64).pow(U256::from(12u64));

        // Withdraw collateral so post-swap utilization lands in (94.82%, 95.00%]:
        // below the 95.00% cap, but within one update_threshold (0.18%) of it.
        let target_util = U256::from(9_495u64);
        let target_supply_total = borrow_total * U256::from(10_000u64) / target_util;
        let near_cap_wei = (supply_total - target_supply_total) / scale_1e12;

        // Clean snapshot state: the model matches the chain boundary exactly.
        pool.liquidity_state_dirty = false;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, near_cap_wei, U256::ZERO),
            Some(true)
        );
        // Realtime (dirty) state: one-threshold headroom below the cap -> reject.
        pool.liquidity_state_dirty = true;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, near_cap_wei, U256::ZERO),
            Some(false)
        );

        // Well below the band still passes while dirty.
        let small_wei = near_cap_wei / U256::from(100u64);
        assert_eq!(
            pool.post_swap_liquidity_executable(true, small_wei, U256::ZERO),
            Some(true)
        );

        // Above the cap is rejected whether clean or dirty.
        let over_supply_total =
            borrow_total * U256::from(10_000u64) / U256::from(9_600u64);
        let over_cap_wei = (supply_total - over_supply_total) / scale_1e12;
        pool.liquidity_state_dirty = false;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, over_cap_wei, U256::ZERO),
            Some(false)
        );
        pool.liquidity_state_dirty = true;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, over_cap_wei, U256::ZERO),
            Some(false)
        );
    }

    #[test]
    fn external_operate_updates_global_totals_and_clock_only() {
        let mut pool = fixture_pool();
        let eth = pool.token_b.address;
        let before = pool.liquidity_token1;
        let before_reserves = pool.col_token1_real_1e12;
        let older_ts = BLOCK_TS - 120;
        pool.last_synced_block_timestamp = older_ts;

        // Another user (not the pool) deposits into the Liquidity Layer. The
        // event words carry the authoritative post-operate globals.
        let outsider = address!("9999999999999999999999999999999999999999");
        let post_state = LiquidityTokenState {
            utilization: 6_500,
            last_update_timestamp: BLOCK_TS,
            ..before
        };
        let total_amounts = pack_total_amounts(
            U256::from(9_000_000u64),
            U256::from(3_000_000u64),
            U256::from(4_000_000u64),
            U256::from(1_000_000u64),
        );
        let log = operate_log(
            outsider,
            eth,
            I256::try_from(10u64).unwrap(),
            I256::ZERO,
            total_amounts,
            pack_config_fields(&post_state),
            26_755_848,
            BLOCK_TS,
        );

        pool.sync(&log).expect("external LogOperate must apply");

        assert_eq!(pool.last_synced_block_timestamp, BLOCK_TS);
        assert!(pool.liquidity_state_dirty);
        // Own reserves and own Liquidity user position stay untouched by an
        // external operate; only token-global totals move.
        assert_eq!(pool.col_token1_real_1e12, before_reserves);
        assert_eq!(pool.liquidity_token1.user_supply_raw, before.user_supply_raw);
        assert_eq!(pool.liquidity_token1.user_borrow_raw, before.user_borrow_raw);
        assert_eq!(pool.liquidity_token1.supply_with_interest, U256::from(9_000_000u64));
        assert_eq!(
            pool.liquidity_token1.supply_interest_free,
            U256::from(3_000_000u64)
        );
        assert_eq!(pool.liquidity_token1.borrow_with_interest, U256::from(4_000_000u64));
        assert_eq!(
            pool.liquidity_token1.borrow_interest_free,
            U256::from(1_000_000u64)
        );
        assert_eq!(pool.liquidity_token1.utilization, 6_500);
        assert_eq!(pool.token1_utilization, U256::from(6_500u64));
        assert_eq!(pool.liquidity_token1.last_update_timestamp, BLOCK_TS);
        // Token0 side is untouched.
        assert_eq!(pool.liquidity_token0, fixture_pool().liquidity_token0);
    }

    /// Synthetic Liquidity state with deterministic user position limits
    /// (exchange prices 1e12, borrow rate 0 -> no interest accrual).
    fn limit_state() -> LiquidityTokenState {
        LiquidityTokenState {
            borrow_rate: 0,
            utilization: 1001,
            update_threshold: 18,
            last_update_timestamp: 5_000,
            supply_exchange_price: 1_000_000_000_000,
            borrow_exchange_price: 1_000_000_000_000,
            supply_ratio: 0,
            borrow_ratio: 0,
            uses_configs2: false,
            supply_with_interest: U256::from(1_000_000u64),
            borrow_with_interest: U256::from(100_000u64),
            user_supply_with_interest: true,
            user_borrow_with_interest: true,
            user_supply_available: true,
            user_borrow_available: true,
            user_supply_raw: U256::from(10_000u64),
            user_withdrawal_limit: U256::from(8_000u64),
            user_supply_last_update: 5_000,
            user_supply_expand_percent: 1_000,
            user_supply_expand_duration: 86_400,
            user_supply_base_limit: U256::ZERO,
            user_borrow_raw: U256::from(1_000u64),
            user_borrow_limit: U256::from(1_500u64),
            user_borrow_last_update: 5_000,
            user_borrow_expand_percent: 1_000,
            user_borrow_expand_duration: 86_400,
            user_borrow_base_limit: U256::ZERO,
            user_borrow_max_limit: U256::from(10_000u64),
            ..Default::default()
        }
    }

    #[test]
    fn own_user_position_limits_gate_output_withdraw_and_borrow() {
        let mut pool = fixture_pool();
        pool.liquidity_token1 = limit_state();
        pool.utilization_limit_token1 = U256::from(950u64);
        pool.last_synced_block_timestamp = 5_000;

        // Withdrawal limit before: supply - 10% = 9_000 (pushed-down floor),
        // so at most 1_000 raw can be withdrawn.
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::from(1_000u64), U256::ZERO),
            Some(true)
        );
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::from(1_001u64), U256::ZERO),
            Some(false)
        );
        // Withdrawing more than the pool supplied reverts with underflow.
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::from(20_000u64), U256::ZERO),
            Some(false)
        );

        // Borrow limit before: max expansion 1_000 + 10% = 1_100.
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::ZERO, U256::from(100u64)),
            Some(true)
        );
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::ZERO, U256::from(101u64)),
            Some(false)
        );
    }

    #[test]
    fn zero_user_word_reverts_operate_as_user_not_defined() {
        let mut pool = fixture_pool();

        // `_supplyOrWithdraw` / `_borrowOrPayback` revert with
        // UserModule__UserNotDefined when the pool's user storage word is 0.
        let mut state = pool.liquidity_token1;
        state.user_supply_available = false;
        pool.liquidity_token1 = state;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::from(1u64), U256::ZERO),
            Some(false)
        );

        let mut state = fixture_pool().liquidity_token1;
        state.user_borrow_available = false;
        pool.liquidity_token1 = state;
        assert_eq!(
            pool.post_swap_liquidity_executable(true, U256::ZERO, U256::from(1u64)),
            Some(false)
        );

        // No operate on the zero-word bucket -> check does not fire.
        assert_ne!(
            pool.post_swap_liquidity_executable(true, U256::ZERO, U256::ZERO),
            Some(false)
        );
    }

    #[test]
    fn decay_expansion_only_applies_when_withdrawal_used_decay() {
        let price = U256::from(1_000_000_000_000u64);
        let base = || LiquidityTokenState {
            borrow_rate: 0,
            supply_exchange_price: 1_000_000_000_000,
            borrow_exchange_price: 1_000_000_000_000,
            last_update_timestamp: 5_000,
            update_threshold: 18,
            user_supply_with_interest: true,
            user_supply_available: true,
            user_supply_raw: U256::from(10_000u64),
            user_supply_last_update: 5_000,
            user_supply_expand_percent: 1_000,
            user_supply_expand_duration: 86_400,
            ..LiquidityTokenState::default()
        };

        // No decay existed before the withdrawal: limit after starts from the
        // un-activated limit (0) and expands to 8_100, which must NOT be
        // recorded as decaying amount (checkDecayExpansion_ is false).
        let mut s = base();
        s.apply_user_supply_operate(-i(1_000), price, 5_000);
        assert_eq!(s.user_supply_raw, U256::from(9_000u64));
        assert_eq!(s.user_withdrawal_limit, U256::from(8_100u64));
        assert_eq!(s.user_decay_amount, U256::ZERO);
        assert_eq!(s.user_decay_duration_cps, 0);

        // Decay-covered withdrawal that cannot reach the pushed-down target
        // adds the leftover back to the decaying amount (Ref #43681765878).
        let mut s = base();
        s.user_withdrawal_limit = U256::from(9_000u64);
        s.user_decay_amount = U256::from(1_000u64);
        s.user_decay_duration_cps = 1_000;
        s.apply_user_supply_operate(-i(500), price, 5_000);
        assert_eq!(s.user_supply_raw, U256::from(9_500u64));
        assert_eq!(s.user_withdrawal_limit, U256::from(8_550u64));
        assert_eq!(s.user_decay_amount, U256::from(550u64));
        assert_eq!(s.user_decay_duration_cps, 1_000);
    }

    #[test]
    fn liquidity_log_operate_signature_matches_liquidity_layer_abi() {
        // keccak256("LogOperate(address,address,int256,int256,address,address,uint256,uint256)")
        let expected = B256::from_slice(
            &alloy::hex::decode("4d93b232a24e82b284ced7461bf4deacffe66759d5c24513e6f29e571ad78d15")
                .unwrap(),
        );
        assert_eq!(liquidity_log_operate_signature(), expected);
        assert_eq!(LogOperate::SIGNATURE_HASH, expected);
        let pool = fixture_pool();
        assert!(pool
            .sync_events()
            .contains(&crate::amms::fluid_dex::liquidity_log_operate_signature()));
    }

    /// Real mainnet `LogOperate` (tx 0x6c09f60e…, block 26_752_950, emitted by
    /// the Fluid USDC/USDT pool 0x6677…f9b operating USDC on the Liquidity
    /// Layer) captured from `eth_getLogs` with the 8-parameter signature.
    const REAL_LOGOPERATE_DATA: &str = "0000000000000000000000000000000000000000000000000000000000000000fffffffffffffffffffffffffffffffffffffffffffffffffffffffff3d4239000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000644e3b7fae7500000000000000000000735c459707c800000000000000000919f80e6d580000089ae6c5cb19acdafe8c0868fcc3e80307";

    #[test]
    fn real_mainnet_log_operate_decodes_and_syncs_from_storage_words() {
        let user = address!("667701e51B4D1Ca244F17C78F7aB8744B4C99F9B");
        let usdc = address!("A0b86991c6218b36C1d19D4a2e9Eb0cE3606eB48");
        let usdt = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        let data = alloy::primitives::Bytes::from(
            alloy::hex::decode(REAL_LOGOPERATE_DATA).expect("valid hex"),
        );
        let topics = vec![
            liquidity_log_operate_signature(),
            user.into_word(),
            usdc.into_word(),
        ];
        let log = Log {
            inner: alloy::primitives::Log {
                address: FLUID_LIQUIDITY_LAYER,
                data: alloy::primitives::LogData::new_unchecked(topics, data),
            },
            block_number: Some(26_752_950),
            block_timestamp: Some(1_798_752_587),
            ..Default::default()
        };

        let event = LogOperate::decode_log(&log.inner).expect("real LogOperate must decode");
        assert_eq!(event.user, user);
        assert_eq!(event.token, usdc);
        assert_eq!(event.supplyAmount, I256::ZERO);
        assert_eq!(event.borrowAmount, I256::try_from(-204_201_072i64).unwrap());
        assert_eq!(event.withdrawTo, Address::ZERO);
        assert_eq!(event.borrowTo, Address::ZERO);
        assert_eq!(
            event.totalAmounts,
            U256::from_be_slice(
                &alloy::hex::decode(
                    "644e3b7fae7500000000000000000000735c459707c800"
                )
                .unwrap()
            )
        );
        assert_eq!(
            event.exchangePricesAndConfig,
            U256::from_be_slice(
                &alloy::hex::decode(
                    "0919f80e6d580000089ae6c5cb19acdafe8c0868fcc3e80307"
                )
                .unwrap()
            )
        );

        let mut pool = FluidDexPool::new(user, FLUID_DEX_RESOLVER);
        pool.token_a = Token::new_with_decimals(usdc, 6);
        pool.token_b = Token::new_with_decimals(usdt, 6);
        pool.liquidity_address = FLUID_LIQUIDITY_LAYER;
        pool.liquidity_token0 = LiquidityTokenState {
            supply_exchange_price: 1,
            borrow_exchange_price: 1,
            ..LiquidityTokenState::default()
        };

        pool.sync(&log).expect("real LogOperate must sync");

        let state = pool.liquidity_token0;
        assert!(pool.liquidity_state_dirty);
        assert_eq!(pool.last_synced_block_timestamp, 1_798_752_587);
        assert_eq!(state.borrow_rate, 775);
        assert_eq!(state.fee, 1_000);
        assert_eq!(state.utilization, 9_203);
        assert_eq!(state.update_threshold, 134);
        assert_eq!(state.last_update_timestamp, 1_798_750_115);
        assert_eq!(state.supply_exchange_price, 1_182_673_713_507);
        assert_eq!(state.borrow_exchange_price, 1_250_892_565_931);
        assert!(!state.uses_configs2);
        assert_eq!(state.supply_with_interest, U256::from(126_840_141_711_304u64));
        assert_eq!(state.borrow_with_interest, U256::from(110_287_168_450_165u64));
        assert_eq!(state.supply_interest_free, U256::ZERO);
        assert_eq!(state.borrow_interest_free, U256::ZERO);
        assert_eq!(pool.token0_utilization, U256::from(9_203u64));
        // Token1 side never received a LogOperate.
        assert_eq!(pool.token1_utilization, U256::ZERO);
    }
}
