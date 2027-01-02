//! GoliathAMM Factory / 发现（Ethereum 主网）。
//!
//! GoliathAMM 没有 pair 创建事件；`getPairs()` 返回当前全部 pair（地址排序）。
//! `discover()` 只返回骨架（`vault/engine/price/余额` 由 `init_batch` 读链补齐）。
//! 删除 pair 时 `addPair(...,0)` 会 swap-pop `pairs[]`，顺序不可依赖。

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
use super::types::{IGoliathAmm, GOLIATH_AMM_ADDRESS, GOLIATH_CHAIN_ID};
use super::GoliathPropPool;

/// GoliathAMM 部署描述（Ethereum 主网）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoliathPropFactory {
    /// `GoliathAMM` router。
    pub goliath_address: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl GoliathPropFactory {
    pub fn new(goliath_address: Address, chain_id: u64, creation_block: u64) -> Self {
        Self {
            goliath_address,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self {
            goliath_address: GOLIATH_AMM_ADDRESS,
            chain_id,
            creation_block,
        }
    }

    pub fn skeleton(&self, token0: Address, token1: Address) -> GoliathPropPool {
        let mut p = GoliathPropPool::new(self.goliath_address, token0, token1);
        p.created_block = self.creation_block;
        p.chain_id = self.chain_id;
        p
    }
}

impl Default for GoliathPropFactory {
    fn default() -> Self {
        Self::new_default(GOLIATH_CHAIN_ID, 0)
    }
}

impl DiscoverySync for GoliathPropFactory {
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
            let amm = IGoliathAmm::new(factory.goliath_address, provider);
            let pairs = amm
                .getPairs()
                .block(to_block)
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("goliath: getPairs failed: {e}")))?;
            let mut out = Vec::with_capacity(pairs.len());
            for pair in pairs {
                // 当前协议的 quote 只可能是 USDC/USDT；未知 quote 无法确定
                // base/quote 语义（init 会以 engine 配置再校验），因此跳过。
                if super::types::infer_goliath_base_quote(pair.token0, pair.token1).is_none() {
                    continue;
                }
                out.push(AMM::GoliathPropPool(
                    factory.skeleton(pair.token0, pair.token1),
                ));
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

impl AutomatedMarketMakerFactory for GoliathPropFactory {
    type PoolVariant = GoliathPropPool;

    fn address(&self) -> Address {
        self.goliath_address
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "goliath: no pool-creation event; use discover() (getPairs)".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn pool_events(&self) -> Vec<B256> {
        <GoliathPropPool as AutomatedMarketMaker>::sync_events(&GoliathPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        GoliathPropPool::default()
    }
}
