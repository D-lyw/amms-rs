use crate::amms::aerodrome_slipstream::AerodromeSlipstreamPool;
use crate::amms::aerodrome_v2::AerodromeV2Pool;
use crate::amms::algebra_integral::AlgebraIntegralPool;
use crate::amms::balancer_v2::BalancerV2Pool;
use crate::amms::balancer_v3::BalancerV3Pool;
use crate::amms::binaryfi_prop::BinaryFiPropPool;
use crate::amms::bopamm_prop::BopAmmPropPool;
use crate::amms::caliber_prop::CaliberPropPool;
use crate::amms::curve_legacy::CurveLegacyPool;
use crate::amms::curve_ng::CurveNGPool;
use crate::amms::ekubo::EkuboPool;
use crate::amms::elfomo_prop::ElfomoFiPropPool;
use crate::amms::fermi_prop::FermiPropPool;
use crate::amms::fluid_dex::FluidDexPool;
use crate::amms::goliath_prop::GoliathPropPool;
use crate::amms::metadex_basic::MetadexBasicPool;
use crate::amms::metadex_slipstream_v3::MetadexSlipstreamV3Pool;
use crate::amms::metric_prop::MetricPropPool;
use crate::amms::kipseli_prop::KipseliPropPool;
use crate::amms::jolt_prop::JoltPropPool;
use crate::amms::pancake_infinity::PancakeInfinityPool;
use crate::amms::pancake_v2::PancakeV2Pool;
use crate::amms::pancake_v3::PancakeV3Pool;
use crate::amms::pendle::PendlePool;
use crate::amms::rocketpool::RocketPoolConverter;
use crate::amms::sky::SkyConverter;
use crate::amms::stelaxis_prop::StelaxisPropPool;
use crate::amms::taurusfi_prop::TaurusFiPropPool;
use crate::amms::tempest_prop::TempestPropPool;
use crate::amms::sushi_v2::SushiV2Pool;
use crate::amms::uniswap_v4::UniswapV4Pool;

use super::{
    erc_4626::ERC4626Vault, error::AMMError, uniswap_v2::UniswapV2Pool, uniswap_v3::UniswapV3Pool,
};
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
};
use eyre::Result;
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};

/// Action required after syncing a log
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    /// No further action needed
    None,
    /// Pool requires asynchronous update (e.g. fetching external price)
    AsyncUpdate,
    /// Pool state is invalid/incomplete, requires full re-sync
    Resync,
}

#[allow(async_fn_in_trait)]
pub trait AutomatedMarketMaker: Send + Sync + 'static {
    /// Address of the AMM
    fn address(&self) -> Address;

    /// Returns the list of supported chain IDs for this AMM.
    /// If None, it supports all chains (chain-agnostic).
    /// If Some(chains), it only supports the chains in the list.
    fn supported_chains(&self) -> Option<Vec<u64>> {
        None
    }

    /// 块级水位：本地状态**已一致到**的链上块号（不是“新鲜度”）。
    ///
    /// 消费者只用它做幂等去重、reorg/回卷保护与写回单调判断；不要用它判断
    /// “某个字段是否新鲜”（见 `docs/dynamic_state_sync_principles.md` 规则 2）。
    fn last_synced_block(&self) -> u64;

    /// 推进块级水位，**必须单调不回退**。实现一律写成：
    ///
    /// ```ignore
    /// self.last_synced_block = self.last_synced_block.max(block_number);
    /// ```
    ///
    /// 原因：写回路径（`state_space::maintenance` 的 AsyncUpdate / Resync、日志
    /// 回放）会拿它与本地已推进的水位做 max 再落地。若实现是普通赋值，传入更旧
    /// 的块号会把水位**回退**，导致后续旧块日志被重新应用（重复消费/双计），或
    /// 让 `DeferredStale` 新鲜度守卫失效（旧快照覆盖更新的实时状态）。
    fn set_last_synced_block(&mut self, block_number: u64);

    /// Event signatures that indicate when the AMM should be synced
    fn sync_events(&self) -> Vec<B256>;

    /// Syncs the AMM state
    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError>;

    /// Returns a list of token addresses used in the AMM
    fn tokens(&self) -> Vec<Address>;

    /// Calculates the price of `base_token` in terms of `quote_token`
    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError>;

    /// Returns the cached spot price of `base_token` in terms of `quote_token`
    /// This is an O(1) operation using pre-calculated values.
    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // Default implementation falls back to calculate_price for unoptimized AMMs
        self.calculate_price(base_token, quote_token)
    }

    /// Checks if the pool has sufficient liquidity to be considered for arbitrage.
    /// Used to filter out "zombie" or dust pools that distort price calculations.
    fn has_sufficient_liquidity(&self) -> bool {
        true
    }

    /// Returns the decimals of the token in the pool
    fn decimals(&self, token: Address) -> u8;

    /// Simulate a swap
    /// Returns the amount_out in `quote token` for a given `amount_in` of `base_token`
    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError>;

    /// Simulate a swap, mutating the AMM state
    /// Returns the amount_out in `quote token` for a given `amount_in` of `base_token`
    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError>;

    /// Simulate a swap with an exact output amount.
    /// Returns the amount_in in `base token` required to receive `amount_out` of `quote token`.
    fn simulate_swap_exact_out(
        &self,
        _base_token: Address,
        _quote_token: Address,
        _amount_out: U256,
    ) -> Result<U256, AMMError> {
        Err(AMMError::UnsupportedSwapExactOut)
    }

    /// Initializes an empty pool and syncs state up to `block_number`
    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone;

    /// Updates the AMM state asynchronously (e.g. fetching external parameters like Oracle prices)
    /// This is called after `sync` (log application) to allow for expensive/async updates.
    async fn update<N, P>(&mut self, _provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        Ok(())
    }
}

macro_rules! amm {
    ($($pool_type:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(tag = "type")]
        pub enum AMM {
            $($pool_type($pool_type),)+
        }

        impl AutomatedMarketMaker for AMM {
            fn address(&self) -> Address {
                match self {
                    $(AMM::$pool_type(pool) => pool.address(),)+
                }
            }

            fn supported_chains(&self) -> Option<Vec<u64>> {
                match self {
                    $(AMM::$pool_type(pool) => pool.supported_chains(),)+
                }
            }

            fn last_synced_block(&self) -> u64 {
                match self {
                    $(AMM::$pool_type(pool) => pool.last_synced_block(),)+
                }
            }

            fn set_last_synced_block(&mut self, block_number: u64) {
                match self {
                    $(AMM::$pool_type(pool) => pool.set_last_synced_block(block_number),)+
                }
            }

            fn sync_events(&self) -> Vec<B256> {
                match self {
                    $(AMM::$pool_type(pool) => pool.sync_events(),)+
                }
            }

            fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.sync(log),)+
                }
            }


            fn simulate_swap(&self, base_token: Address, quote_token: Address, amount_in: U256) -> Result<U256, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.simulate_swap(base_token, quote_token, amount_in),)+
                }
            }

            fn simulate_swap_mut(&mut self, base_token: Address, quote_token: Address, amount_in: U256) -> Result<U256, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.simulate_swap_mut(base_token, quote_token, amount_in),)+
                }
            }

            fn simulate_swap_exact_out(
                &self,
                base_token: Address,
                quote_token: Address,
                amount_out: U256,
            ) -> Result<U256, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.simulate_swap_exact_out(base_token, quote_token, amount_out),)+
                }
            }

            async fn update<N, P>(&mut self, provider: P) -> Result<(), AMMError>
            where
                N: Network,
                P: Provider<N> + Clone,
            {
                match self {
                    $(AMM::$pool_type(pool) => pool.update(provider).await,)+
                }
            }

            fn tokens(&self) -> Vec<Address> {
                match self {
                    $(AMM::$pool_type(pool) => pool.tokens(),)+
                }
            }

            fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.calculate_price(base_token, quote_token),)+
                }
            }

            fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
                match self {
                    $(AMM::$pool_type(pool) => pool.spot_price(base_token, quote_token),)+
                }
            }

            fn has_sufficient_liquidity(&self) -> bool {
                match self {
                    $(AMM::$pool_type(pool) => pool.has_sufficient_liquidity(),)+
                }
            }

            fn decimals(&self, token: Address) -> u8 {
                match self {
                    $(AMM::$pool_type(pool) => pool.decimals(token),)+
                }
            }

            async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
            where
                Self: Sized,
                N: Network,
                P: Provider<N> + Clone,
            {
                let block_u64 = block_number.as_u64();
                match self {
                    $(
                        AMM::$pool_type(pool) => {
                            let mut pool = pool.init(block_number, provider).await?;
                            if let Some(b) = block_u64 {
                                pool.set_last_synced_block(b);
                            }
                            Ok(AMM::$pool_type(pool))
                        }
                    )+
                }
            }
        }


        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum Variant {
            $($pool_type,)+
        }

        impl AMM {
            pub fn variant(&self) -> Variant {
                match self {
                    $(AMM::$pool_type(_) => Variant::$pool_type,)+
                }
            }
        }

        impl Hash for AMM {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.address().hash(state);
            }
        }

        impl PartialEq for AMM {
            fn eq(&self, other: &Self) -> bool {
                self.address() == other.address()
            }
        }

        impl Eq for AMM {}

        $(
            impl From<$pool_type> for AMM {
                fn from(amm: $pool_type) -> Self {
                    AMM::$pool_type(amm)
                }
            }
        )+
    };
}

amm!(
    UniswapV2Pool,
    UniswapV3Pool,
    UniswapV4Pool,
    PancakeInfinityPool,
    ERC4626Vault,
    BalancerV2Pool,
    BalancerV3Pool,
    SushiV2Pool,
    PancakeV3Pool,
    PancakeV2Pool,
    FluidDexPool,
    CurveNGPool,
    CurveLegacyPool,
    EkuboPool,
    AlgebraIntegralPool,
    AerodromeV2Pool,
    AerodromeSlipstreamPool,
    RocketPoolConverter,
    SkyConverter,
    PendlePool,
    CaliberPropPool,
    BinaryFiPropPool,
    BopAmmPropPool,
    FermiPropPool,
    ElfomoFiPropPool,
    GoliathPropPool,
    MetadexBasicPool,
    MetadexSlipstreamV3Pool,
    KipseliPropPool,
    JoltPropPool,
    StelaxisPropPool,
    TaurusFiPropPool,
    TempestPropPool,
    MetricPropPool,
);
