//! Jolt pair discovery factory.
//!
//! Jolt has no pair-creation event; `getPairs()` is the discovery source and
//! returns `address[2][]` (18 pairs at the current deployment).

use std::future::Future;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};

use crate::core::error::AMMError;
use crate::dispatch::{
    amm::AMM,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
};

use super::types::{IJoltVenue, JOLT_CHAIN_ID, JOLT_VENUE_ADDRESS};
use super::{batch, JoltPropPool};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoltPropFactory {
    pub venue_address: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl JoltPropFactory {
    pub fn new(venue_address: Address, chain_id: u64, creation_block: u64) -> Self {
        Self {
            venue_address,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self::new(JOLT_VENUE_ADDRESS, chain_id, creation_block)
    }

    pub fn skeleton(&self, token_a: Address, token_b: Address) -> JoltPropPool {
        let mut p = JoltPropPool::new(self.venue_address, token_a, token_b);
        p.created_block = self.creation_block;
        p.chain_id = self.chain_id;
        p
    }
}

impl Default for JoltPropFactory {
    fn default() -> Self {
        Self::new_default(JOLT_CHAIN_ID, 0)
    }
}

impl DiscoverySync for JoltPropFactory {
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
            let venue = IJoltVenue::new(factory.venue_address, provider);
            let pairs = venue
                .getPairs()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("jolt: getPairs failed: {e}")))?;
            let mut out = Vec::with_capacity(pairs.len());
            for pair in pairs {
                out.push(AMM::JoltPropPool(factory.skeleton(pair[0], pair[1])));
            }
            Ok(out)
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

impl AutomatedMarketMakerFactory for JoltPropFactory {
    type PoolVariant = JoltPropPool;

    fn address(&self) -> Address {
        self.venue_address
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "jolt: no pool-creation event; use discover() (getPairs)".into(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }
}
