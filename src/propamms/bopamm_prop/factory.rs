//! bopAMM direct-pair discovery.
//!
//! BopAmm is a hub: `getAssetIds()` gives the base assets and each one forms
//! one asset/USDC direct pool.  The 10 asset/asset cross pairs in
//! `BopAmm.getPairs()` are NOT separate pools: they are compositions of two
//! direct pools (or [`super::math::quote_cross`]) and share the same asset
//! lanes.  Do not use `getPairs()` to create 15 StateSpace objects.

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

use super::types::{IBopAmmPricing, IBopAmmVenue, BOPAMM_CHAIN_ID, BOPAMM_VENUE_ADDRESS};
use super::{batch, BopAmmPropPool};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BopAmmPropFactory {
    pub venue_address: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl BopAmmPropFactory {
    pub fn new(venue_address: Address, chain_id: u64, creation_block: u64) -> Self {
        Self {
            venue_address,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self::new(BOPAMM_VENUE_ADDRESS, chain_id, creation_block)
    }

    pub fn skeleton(&self, token_a: Address, token_b: Address) -> BopAmmPropPool {
        let mut p = BopAmmPropPool::new(self.venue_address, token_a, token_b);
        p.created_block = self.creation_block;
        p.chain_id = self.chain_id;
        p
    }
}

impl Default for BopAmmPropFactory {
    fn default() -> Self {
        Self::new_default(BOPAMM_CHAIN_ID, 0)
    }
}

impl DiscoverySync for BopAmmPropFactory {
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
            let venue = IBopAmmVenue::new(factory.venue_address, provider.clone());
            let usdc = venue
                .usdc()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("bopamm: usdc() failed: {e}")))?;
            let pricing_addr = venue
                .pricing()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("bopamm: pricing() failed: {e}")))?;
            let pricing = IBopAmmPricing::new(pricing_addr, provider);
            let ids = pricing
                .getAssetIds()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("bopamm: getAssetIds failed: {e}")))?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let cfg = pricing
                    .getAssetConfig(id)
                    .block(to_block)
                    .call()
                    .await
                    .map_err(|e| {
                        AMMError::Msg(format!("bopamm: getAssetConfig({id}) failed: {e}"))
                    })?;
                if cfg.tokenAddress == usdc || cfg.tokenAddress.is_zero() {
                    return Err(AMMError::Msg(format!(
                        "bopamm: invalid asset {id} token {}",
                        cfg.tokenAddress
                    )));
                }
                let mut pool = factory.skeleton(cfg.tokenAddress, usdc);
                pool.asset_id = id;
                out.push(AMM::BopAmmPropPool(pool));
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

impl AutomatedMarketMakerFactory for BopAmmPropFactory {
    type PoolVariant = BopAmmPropPool;

    fn address(&self) -> Address {
        self.venue_address
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "bopamm: no pool-creation event; use discover() (getAssetIds)".into(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }
}
