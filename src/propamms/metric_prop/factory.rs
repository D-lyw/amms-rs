//! Metric propAMM 工厂 / 发现（Ethereum 主网）。
//!
//! 发现来源：`MetricOmmPoolFactory.PoolCreated` 事件（topic0 固定，
//! poolAddress / token0 / token1 都是 indexed，可直接从 topics 取）。
//! 完整池参数仍由 `init_batch` 从链上读出（`getImmutables` + 槽位 + provider）。

use std::future::Future;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256},
    providers::Provider,
    rpc::types::{Filter, Log},
};
use futures::StreamExt;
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
    METRIC_CHAIN_ID, METRIC_FIRST_POOL_BLOCK, METRIC_POOL_CREATED_EVENT, METRIC_POOL_FACTORY,
};
use super::MetricPropPool;

/// Metric propAMM 工厂描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricPropFactory {
    pub factory_address: Address,
    pub chain_id: u64,
    /// StateSpace 扫描起点（最早池的创建块）。
    pub creation_block: u64,
}

impl MetricPropFactory {
    pub fn new_default(creation_block: u64) -> Self {
        Self {
            factory_address: METRIC_POOL_FACTORY,
            chain_id: METRIC_CHAIN_ID,
            creation_block,
        }
    }

    pub fn new(factory_address: Address, chain_id: u64, creation_block: u64) -> Self {
        Self {
            factory_address,
            chain_id,
            creation_block,
        }
    }

    /// 从 `PoolCreated` log 的 topics 解析池骨架。
    ///
    /// topics: [sig, poolAddress, token0, token1]（后三者 indexed）。
    fn skeleton_from_log(&self, log: &Log) -> Option<MetricPropPool> {
        let topics = log.topics();
        if topics.len() < 4 || topics[0] != METRIC_POOL_CREATED_EVENT {
            return None;
        }
        let pool_address = Address::from_word(topics[1]);
        let token0 = Address::from_word(topics[2]);
        let token1 = Address::from_word(topics[3]);

        let mut pool = MetricPropPool::new(pool_address);
        pool.immutables.token0 = token0;
        pool.immutables.token1 = token1;
        pool.immutables.factory = self.factory_address;
        pool.chain_id = self.chain_id;
        pool.created_block = log.block_number.unwrap_or(self.creation_block);
        Some(pool)
    }
}

impl Default for MetricPropFactory {
    fn default() -> Self {
        Self::new_default(METRIC_FIRST_POOL_BLOCK)
    }
}

impl DiscoverySync for MetricPropFactory {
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
            // 解析 to_block：Number → 用数值；其余 tag → 链上 latest 高度。
            let head = match to_block.as_u64() {
                Some(n) => n,
                None => provider.get_block_number().await?,
            };
            if head < factory.creation_block {
                return Ok(Vec::new());
            }

            // 按 10k 块分片、限制并发取 factory logs。部分 RPC（例如 Chainstack）
            // 对 eth_getLogs 的区块范围上限是 10k；100k 分片会直接失败。只按
            // 地址过滤，topic0 在本地筛（避免签名写错时静默空结果）。
            const STEP: u64 = 10_000;
            // 10k 分片 + 并发 getLogs 容易触发节点限流；Metric 池发现只做一次，
            // 串行换取可预测的延迟（单次 600k 块约 60 个请求）。
            const CONCURRENCY: usize = 1;
            let mut chunks = Vec::new();
            let mut from = factory.creation_block;
            while from <= head {
                let to = (from + STEP - 1).min(head);
                chunks.push((from, to));
                from = to + 1;
            }
            let results: Vec<_> = futures::stream::iter(chunks.into_iter().map(|(from, to)| {
                let p = provider.clone();
                let factory_address = factory.factory_address;
                async move {
                    let filter = Filter::new()
                        .address(factory_address)
                        .from_block(from)
                        .to_block(to);
                    p.get_logs(&filter).await
                }
            }))
            .buffer_unordered(CONCURRENCY)
            .collect()
            .await;

            let mut pools = Vec::new();
            for res in results {
                let logs = res?;
                for log in logs {
                    if let Some(pool) = factory.skeleton_from_log(&log) {
                        pools.push(AMM::MetricPropPool(pool));
                    }
                }
            }

            Ok(pools)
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
        batch::init_batch::<N, P>(amms, to_block, provider)
    }
}

impl AutomatedMarketMakerFactory for MetricPropFactory {
    type PoolVariant = MetricPropPool;

    fn address(&self) -> Address {
        self.factory_address
    }

    fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
        let Some(pool) = self.skeleton_from_log(&log) else {
            return Err(AMMError::Msg(
                "metric: unsupported pool creation log".to_string(),
            ));
        };
        if pool.pool_address == Address::ZERO {
            return Err(AMMError::Msg(
                "metric: PoolCreated log with empty pool address".to_string(),
            ));
        }
        Ok(AMM::MetricPropPool(pool))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        METRIC_POOL_CREATED_EVENT
    }

    fn pool_events(&self) -> Vec<B256> {
        <MetricPropPool as AutomatedMarketMaker>::sync_events(&MetricPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        MetricPropPool::default()
    }
}

/// 检查 log 是否像 Metric PoolCreated（给外部诊断用）。
pub fn is_metric_pool_created_log(log: &Log) -> bool {
    log.address() == METRIC_POOL_FACTORY
        && log.topics().len() >= 4
        && log.topics()[0] == METRIC_POOL_CREATED_EVENT
}
