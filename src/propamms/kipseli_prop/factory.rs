//! Kipseli factory / discovery (Ethereum mainnet).
//!
//! Kipseli has no per-pool creation event. `wrapper.getPairs()` is incomplete
//! (the wrapper's `listedTokens` only contains WETH/WBTC), so discovery unions
//! it with the current Titan asset bases (WETH/WBTC/USDT/cbBTC) and dedupes by
//! virtual address. Production loaders may also call `KipseliPropPool::new`
//! directly for the trades they load from Titan assetPairs.

use std::{collections::HashSet, future::Future};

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
    IKipseliWrapper, KIPSELI_CHAIN_ID, KIPSELI_CREATION_BLOCK, KIPSELI_KNOWN_BASES, KIPSELI_USDC,
    KIPSELI_VENUE_ADDRESS,
};
use super::KipseliPropPool;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KipseliPropFactory {
    pub venue: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl KipseliPropFactory {
    pub fn new(venue: Address, chain_id: u64, creation_block: u64) -> Self {
        Self {
            venue,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default() -> Self {
        Self {
            venue: KIPSELI_VENUE_ADDRESS,
            chain_id: KIPSELI_CHAIN_ID,
            creation_block: KIPSELI_CREATION_BLOCK,
        }
    }

    pub fn skeleton(&self, token_a: Address, token_b: Address) -> KipseliPropPool {
        let mut pool = KipseliPropPool::new(self.venue, token_a, token_b);
        pool.chain_id = self.chain_id;
        pool.created_block = self.creation_block;
        pool
    }
}

impl Default for KipseliPropFactory {
    fn default() -> Self {
        Self::new_default()
    }
}

fn pair_key(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

impl DiscoverySync for KipseliPropFactory {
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
            let wrapper = IKipseliWrapper::new(factory.venue, provider);
            let quote_token = wrapper
                .QUOTE_TOKEN()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("kipseli: QUOTE_TOKEN failed: {e}")))?;
            if quote_token != KIPSELI_USDC {
                return Err(AMMError::Msg(format!(
                    "kipseli: only USDC pairs are supported, got quote token {quote_token}"
                )));
            }
            let pairs = wrapper
                .getPairs()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("kipseli: getPairs failed: {e}")))?;

            let mut seen = HashSet::new();
            let mut add = |a: Address, b: Address| -> Option<AMM> {
                let key = pair_key(a, b);
                if seen.insert(key) {
                    Some(AMM::KipseliPropPool(factory.skeleton(key.0, key.1)))
                } else {
                    None
                }
            };
            let mut amms = Vec::new();
            for pair in pairs {
                if pair.token0 == quote_token || pair.token1 == quote_token {
                    if let Some(amm) = add(pair.token0, pair.token1) {
                        amms.push(amm);
                    }
                }
            }
            // Wrapper.getPairs() under-reports: USDT and cbBTC are valid
            // quoteEngine pairs even though they are not in listedTokens.
            for base in KIPSELI_KNOWN_BASES {
                if let Some(amm) = add(base, quote_token) {
                    amms.push(amm);
                }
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

impl AutomatedMarketMakerFactory for KipseliPropFactory {
    type PoolVariant = KipseliPropPool;

    fn address(&self) -> Address {
        self.venue
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "kipseli: no pool-creation event; use discover()/Titan assetPairs".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn pool_events(&self) -> Vec<B256> {
        <KipseliPropPool as AutomatedMarketMaker>::sync_events(&KipseliPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        KipseliPropPool::default()
    }
}
