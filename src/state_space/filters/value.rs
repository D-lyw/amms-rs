use std::{collections::HashMap, marker::PhantomData};

use super::{AMMFilter, FilterStage};
use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use crate::dispatch::amm::AMM;
use alloy::{
    network::Network,
    primitives::{Address, U256},
    providers::Provider,
    sol,
    sol_types::SolValue,
};
use async_trait::async_trait;
use WethValueInPools::{PoolInfo, PoolInfoReturn};

sol! {
    #[sol(rpc)]
    WethValueInPoolsBatchRequest,
    "src/core/abi/WethValueInPoolsBatchRequest.json"
}

pub struct ValueFilter<const CHUNK_SIZE: usize, N, P>
where
    N: Network,
    P: Provider<N> + Clone,
{
    pub uniswap_v2_factory: Address,
    pub uniswap_v3_factory: Address,
    pub weth: Address,
    pub min_weth_threshold: U256,
    pub provider: P,
    phantom: PhantomData<N>,
}

impl<const CHUNK_SIZE: usize, N, P> ValueFilter<CHUNK_SIZE, N, P>
where
    N: Network,
    P: Provider<N> + Clone,
{
    pub fn new(
        uniswap_v2_factory: Address,
        uniswap_v3_factory: Address,
        weth: Address,
        min_weth_threshold: U256,
        provider: P,
    ) -> Self {
        Self {
            uniswap_v2_factory,
            uniswap_v3_factory,
            weth,
            min_weth_threshold,
            provider,
            phantom: PhantomData,
        }
    }

    pub async fn get_weth_value_in_pools(
        &self,
        pools: Vec<PoolInfo>,
    ) -> Result<HashMap<Address, PoolInfoReturn>, AMMError> {
        let deployer = WethValueInPoolsBatchRequest::deploy_builder(
            self.provider.clone(),
            self.uniswap_v2_factory,
            self.uniswap_v3_factory,
            self.weth,
            pools,
        );

        let res = deployer.call_raw().await?;
        let return_data = <Vec<PoolInfoReturn> as SolValue>::abi_decode(&res)?;

        Ok(return_data
            .into_iter()
            .map(|pool_info| (pool_info.poolAddress, pool_info))
            .collect())
    }
}

#[async_trait]
impl<const CHUNK_SIZE: usize, N, P> AMMFilter for ValueFilter<CHUNK_SIZE, N, P>
where
    N: Network,
    P: Provider<N> + Clone,
{
    async fn filter(&self, amms: Vec<AMM>) -> Result<Vec<AMM>, AMMError> {
        let pool_infos = amms
            .iter()
            .map(|amm| {
                let pool_address = amm.address();
                let pool_type = match amm {
                    AMM::BalancerV2Pool(_) => 0, // Treating Balancer V2 same as Balancer V1 for now or 0
                    AMM::BalancerV3Pool(_) => 0,
                    AMM::UniswapV2Pool(_) => 1,
                    AMM::UniswapV3Pool(_) => 2,
                    AMM::UniswapV4Pool(_) => 3,
                    AMM::PancakeInfinityPool(_) => 3,
                    AMM::SushiV2Pool(_) => 1,
                    AMM::PancakeV2Pool(_) => 1,
                    AMM::PancakeV3Pool(_) => 2,
                    AMM::FluidDexPool(_) => 1, // Fluid uses x*y=k like V2
                    AMM::ERC4626Vault(_) => 0, // Skip vaults in value filter
                    AMM::CurveNGPool(_) => 0,  // Curve uses custom invariant
                    AMM::CurveLegacyPool(_) => 0,
                    AMM::EkuboPool(_) => 2, // Ekubo uses concentrated liquidity like V3
                    AMM::AlgebraIntegralPool(_) => 2, // Algebra Integral uses concentrated liquidity
                    AMM::AerodromeV2Pool(_) => 1,     // Aerodrome V2 uses x*y=k like V2
                    AMM::AerodromeSlipstreamPool(_) => 2, // Aerodrome Slipstream uses CL like V3
                    AMM::RocketPoolConverter(_) => 0, // Protocol redemption edge, skip in pool value filter
                    AMM::SkyConverter(_) => 0, // SKY converters use fixed rates, skip in value filter
                    AMM::PendlePool(_) => 2,   // Pendle uses PT/SY AMM like concentrated liquidity
                    AMM::CaliberPropPool(_) => 1, // Caliber propAMM uses Ladder pricing, similar to CPMM
                    AMM::BinaryFiPropPool(_) => 1, // BinaryFi propAMM uses linear pricing, similar to CPMM
                    AMM::FermiPropPool(_) => 1, // Fermi propAMM uses lane pricing, similar to CPMM
                    AMM::GoliathPropPool(_) => 1, // Goliath propAMM uses inventory-skewed integer pricing
                    AMM::StelaxisPropPool(_) => 1, // Stelaxis propAMM uses a piecewise-linear 5-level book
                    AMM::TaurusFiPropPool(_) => 1, // TaurusFi propAMM uses a discrete 5-level ladder
                    AMM::TempestPropPool(_) => 1, // Tempest propAMM uses a cumulative spread ladder
                    AMM::KipseliPropPool(_) => 1, // Kipseli propAMM uses an integrated tier discount + inventory skew
                    AMM::BopAmmPropPool(_) => 1, // BopAmm propAMM uses a discrete multi-maker ladder
                    AMM::JoltPropPool(_) => 1, // Jolt propAMM uses a continuous square-root impact model
                    AMM::MetricPropPool(_) => 1, // Metric propAMM uses bins around reference, similar to CPMM
                    AMM::ElfomoFiPropPool(_) => 1, // ElfomoFi propAMM uses orderbook ladder pricing, similar to CPMM
                    AMM::MetadexBasicPool(_) => 1, // MetaDEX03 Basic uses x*y=k / stable curve (V2-like)
                    AMM::MetadexSlipstreamV3Pool(_) => 2, // MetaDEX03 Slipstream V3 uses CL like V3
                };

                PoolInfo {
                    poolType: pool_type,
                    poolAddress: pool_address,
                }
            })
            .collect::<Vec<_>>();

        let mut pool_info_returns = HashMap::new();
        let futs = pool_infos
            .chunks(CHUNK_SIZE)
            .map(|chunk| async { self.get_weth_value_in_pools(chunk.to_vec()).await })
            .collect::<Vec<_>>();

        let results = futures::future::join_all(futs).await;
        for result in results {
            pool_info_returns.extend(result?);
        }

        let filtered_amms = amms
            .into_iter()
            .filter(|amm| {
                let pool_address = amm.address();
                pool_info_returns
                    .get(&pool_address)
                    .is_some_and(|pool_info_return| {
                        pool_info_return.wethValue > self.min_weth_threshold
                    })
            })
            .collect::<Vec<_>>();
        Ok(filtered_amms)
    }

    fn stage(&self) -> FilterStage {
        FilterStage::Sync
    }
}
