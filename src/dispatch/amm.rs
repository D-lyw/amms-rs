use crate::amms::aerodrome_slipstream::AerodromeSlipstreamPool;
use crate::amms::aerodrome_v2::AerodromeV2Pool;
use crate::amms::algebra_integral::AlgebraIntegralPool;
use crate::amms::balancer_v2::BalancerV2Pool;
use crate::amms::balancer_v3::BalancerV3Pool;
use crate::propamms::binaryfi_prop::BinaryFiPropPool;
use crate::propamms::bopamm_prop::BopAmmPropPool;
use crate::propamms::caliber_prop::CaliberPropPool;
use crate::amms::curve_legacy::CurveLegacyPool;
use crate::amms::curve_ng::CurveNGPool;
use crate::amms::ekubo::EkuboPool;
use crate::propamms::elfomo_prop::ElfomoFiPropPool;
use crate::propamms::fermi_prop::FermiPropPool;
use crate::amms::fluid_dex::FluidDexPool;
use crate::propamms::goliath_prop::GoliathPropPool;
use crate::amms::metadex_basic::MetadexBasicPool;
use crate::amms::metadex_slipstream_v3::MetadexSlipstreamV3Pool;
use crate::propamms::metric_prop::MetricPropPool;
use crate::propamms::kipseli_prop::KipseliPropPool;
use crate::propamms::jolt_prop::JoltPropPool;
use crate::amms::pancake_infinity::PancakeInfinityPool;
use crate::amms::pancake_v2::PancakeV2Pool;
use crate::amms::pancake_v3::PancakeV3Pool;
use crate::amms::pendle::PendlePool;
use crate::amms::rocketpool::RocketPoolConverter;
use crate::amms::sky::SkyConverter;
use crate::propamms::stelaxis_prop::StelaxisPropPool;
use crate::propamms::taurusfi_prop::TaurusFiPropPool;
use crate::propamms::tempest_prop::TempestPropPool;
use crate::amms::sushi_v2::SushiV2Pool;
use crate::amms::uniswap_v4::UniswapV4Pool;

use crate::core::amm::{AutomatedMarketMaker, SyncAction};
use crate::core::error::AMMError;
use crate::amms::{erc_4626::ERC4626Vault, uniswap_v2::UniswapV2Pool, uniswap_v3::UniswapV3Pool};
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
