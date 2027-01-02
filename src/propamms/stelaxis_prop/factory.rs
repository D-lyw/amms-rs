//! Stelaxis propAMM Factory / 发现（Ethereum 主网）。
//!
//! Stelaxis 没有池子创建事件；oracle `getPairs()` 返回 5 个 pair，其 index
//! 就是 laneIndex（0..4）。`discover()` 用它返回骨架；所有参数由 init_batch
//! 通过 `pair(i)` + registry lane + venue outflow cap 补齐。

use std::future::Future;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
};
use serde::{Deserialize, Serialize};

use crate::core::{
    amm::AutomatedMarketMaker,
    error::AMMError,
};
use crate::dispatch::{
    amm::AMM,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
};

use super::batch;
use super::types::{
    IStelaxisOracle, STELAXIS_CHAIN_ID, STELAXIS_ORACLE_ADDRESS, STELAXIS_REGISTRY_ADDRESS,
    STELAXIS_VENUE_ADDRESS,
};
use super::StelaxisPropPool;

/// Stelaxis 固定部署描述（Ethereum 主网）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StelaxisPropFactory {
    /// venue / Titan quoteAddress
    pub venue: Address,
    /// oracle（pair 配置 + lane target）
    pub oracle: Address,
    /// PrioUpdateRegistry
    pub registry: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl StelaxisPropFactory {
    pub fn new(
        venue: Address,
        oracle: Address,
        registry: Address,
        chain_id: u64,
        creation_block: u64,
    ) -> Self {
        Self {
            venue,
            oracle,
            registry,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self {
            venue: STELAXIS_VENUE_ADDRESS,
            oracle: STELAXIS_ORACLE_ADDRESS,
            registry: STELAXIS_REGISTRY_ADDRESS,
            chain_id,
            creation_block,
        }
    }

    pub fn skeleton(
        &self,
        lane_index: u16,
        token0: Address,
        token1: Address,
        created_block: u64,
    ) -> StelaxisPropPool {
        let mut p = StelaxisPropPool::new_with_lane(
            self.venue,
            self.oracle,
            self.registry,
            lane_index,
            token0,
            token1,
            created_block,
        );
        p.chain_id = self.chain_id;
        p
    }
}

impl Default for StelaxisPropFactory {
    fn default() -> Self {
        Self::new_default(STELAXIS_CHAIN_ID, 0)
    }
}

impl DiscoverySync for StelaxisPropFactory {
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let factory = self.clone();
        async move {
            let oracle = IStelaxisOracle::new(factory.oracle, provider);
            let pairs = oracle
                .getPairs()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("stelaxis: getPairs failed: {e}")))?;
            let mut amms = Vec::with_capacity(pairs.len());
            for pair in pairs {
                // 不依赖 getPairs() 的返回顺序：laneIndex 以 pairIdOf 为准。
                let pid = oracle
                    .pairIdOf(pair.token0, pair.token1)
                    .block(to_block)
                    .call()
                    .await
                    .map_err(|e| AMMError::Msg(format!("stelaxis: pairIdOf failed: {e}")))?;
                if !pid.exists || pid.pairId > U256::from(u16::MAX) {
                    continue;
                }
                amms.push(AMM::StelaxisPropPool(factory.skeleton(
                    pid.pairId.to::<u16>(),
                    pair.token0,
                    pair.token1,
                    factory.creation_block,
                )));
            }
            Ok(amms)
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
        async move { batch::init_batch::<N, P>(amms, to_block, provider).await }
    }
}

impl AutomatedMarketMakerFactory for StelaxisPropFactory {
    type PoolVariant = StelaxisPropPool;

    fn address(&self) -> Address {
        self.venue
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "stelaxis: no pool-creation event; use discover() (getPairs)".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn pool_events(&self) -> Vec<B256> {
        <StelaxisPropPool as AutomatedMarketMaker>::sync_events(&StelaxisPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        StelaxisPropPool::default()
    }
}
