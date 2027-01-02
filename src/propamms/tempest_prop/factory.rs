//! Tempest factory / discovery（Ethereum 主网）。
//!
//! Tempest 没有 pool-creation event；`venue.getPairs()` 是静态 pair 枚举来源。
//! 生产 loader 用 `TempestPropPool::new(venue, token0, token1)` + `with_amms`。

use std::future::Future;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256},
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
    ITempestVenue, TEMPEST_CHAIN_ID, TEMPEST_CREATION_BLOCK, TEMPEST_VENUE_ADDRESS,
};
use super::TempestPropPool;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TempestPropFactory {
    pub venue: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl TempestPropFactory {
    pub fn new(venue: Address, chain_id: u64, creation_block: u64) -> Self {
        Self { venue, chain_id, creation_block }
    }

    pub fn new_default() -> Self {
        Self {
            venue: TEMPEST_VENUE_ADDRESS,
            chain_id: TEMPEST_CHAIN_ID,
            creation_block: TEMPEST_CREATION_BLOCK,
        }
    }

    pub fn skeleton(&self, token_a: Address, token_b: Address) -> TempestPropPool {
        let mut pool = TempestPropPool::new(self.venue, token_a, token_b);
        pool.chain_id = self.chain_id;
        pool.created_block = self.creation_block;
        pool
    }
}

impl Default for TempestPropFactory {
    fn default() -> Self {
        Self::new_default()
    }
}

impl DiscoverySync for TempestPropFactory {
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
            let venue = ITempestVenue::new(factory.venue, provider);
            let pairs = venue
                .getPairs()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("tempest: getPairs failed: {e}")))?;
            let mut amms = Vec::with_capacity(pairs.len());
            for pair in pairs {
                amms.push(AMM::TempestPropPool(factory.skeleton(pair.token0, pair.token1)));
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

impl AutomatedMarketMakerFactory for TempestPropFactory {
    type PoolVariant = TempestPropPool;

    fn address(&self) -> Address {
        self.venue
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "tempest: no pool-creation event; use discover() (getPairs)".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn pool_events(&self) -> Vec<B256> {
        <TempestPropPool as AutomatedMarketMaker>::sync_events(&TempestPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        TempestPropPool::default()
    }
}
