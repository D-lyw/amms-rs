//! Fermi propAMM Factory
//!
//! Fermi 是固定部署（engine 管理 pair 注册表，`PairRegistered` 事件驱动发现）。
//! - `discover()` 通过 engine `getPairs()` 枚举全部 pair 并返回骨架池
//! - `init_batch()` 按部署分组去重，每组只做一次链上 init，其余实例克隆

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256},
    providers::Provider,
    rpc::types::Log,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::amms::{
    amm::{AutomatedMarketMaker, AMM},
    error::AMMError,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
};

use super::types::{FermiDeployment, IFermiEngine, IFermiEngine::TokenPair};
use super::{fermi_lane_index, fermi_virtual_address, FermiPropPool};

// ============================================================================
// FermiPropFactory
// ============================================================================

/// Fermi propAMM 池子工厂
///
/// ## 发现机制
///
/// Fermi engine 持有全部 pair（`getPairs()`），pair 生命周期由
/// `PairRegistered`/`PairUnregistered`/`PairActiveSet` 事件驱动。
/// `discover()` 调用 `getPairs()` 返回全部 pair 骨架；单个 pair 的
/// 曲线参数/lane/余额在 `init` 时填充。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FermiPropFactory {
    /// 当前生产部署描述（Oracle / Router / vault / chain / creation block）
    pub deployment: FermiDeployment,
}

impl FermiPropFactory {
    /// 创建 Fermi 工厂实例（显式传入部署地址，便于 poolindex 从 DB 恢复）。
    pub fn new(
        oracle_address: Address,
        router_address: Address,
        vault_address: Address,
        chain_id: u64,
        creation_block: u64,
    ) -> Self {
        Self {
            deployment: FermiDeployment {
                oracle: oracle_address,
                router: router_address,
                vault: vault_address,
                chain_id,
                creation_block,
            },
        }
    }

    /// 从完整部署描述构造。
    pub fn from_deployment(deployment: FermiDeployment) -> Self {
        Self { deployment }
    }

    /// 当前 Ethereum 主网生产部署便捷构造（地址见 types.rs 常量）。
    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self {
            deployment: FermiDeployment {
                chain_id,
                creation_block,
                ..FermiDeployment::mainnet(creation_block)
            },
        }
    }

    /// 返回部署描述副本。
    pub fn deployment(&self) -> FermiDeployment {
        self.deployment.clone()
    }

    /// 构建池子骨架（曲线参数/lane/余额在 init 时填充）。
    pub fn skeleton(&self, pair: TokenPair, created_block: u64) -> FermiPropPool {
        // 当前 Oracle 的 getPairs() 直接返回 base/quote 报价方向，不再按地址排序。
        // token_a/token_b 保留该方向供 lane/quote 使用；virtual_address 内部
        // 按排序 token 对派生，与 poolindex 的 StateSpace key 一致。
        let (token_a, token_b) = (pair.token0, pair.token1);
        FermiPropPool {
            oracle_address: self.deployment.oracle,
            router_address: self.deployment.router,
            vault_address: self.deployment.vault,
            token_a,
            token_b,
            decimals_a: 18,
            decimals_b: 18,
            virtual_address: fermi_virtual_address(self.deployment.oracle, token_a, token_b),
            lane_index: fermi_lane_index(token_a, token_b),
            active: pair.active,
            chain_id: self.deployment.chain_id,
            created_block,
            last_synced_block: 0,
            ..Default::default()
        }
    }
}

// ============================================================================
// Discovery 实现
// ============================================================================

impl DiscoverySync for FermiPropFactory {
    fn discover<N, P>(
        &self,
        _to_block: BlockId,
        provider: P,
    ) -> impl std::future::Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let factory = self.clone();
        async move {
            let engine = IFermiEngine::new(factory.deployment.oracle, provider);
            let pairs = engine
                .getPairs()
                .block(BlockId::latest())
                .call()
                .await
                .map_err(|e| AMMError::Msg(format!("fermi: getPairs failed: {e}")))?;
            let mut amms = Vec::with_capacity(pairs.len());
            for pair in pairs {
                amms.push(AMM::FermiPropPool(
                    factory.skeleton(pair, factory.deployment.creation_block),
                ));
            }
            Ok(amms)
        }
    }

    fn sync<N, P>(
        &self,
        amms: Vec<AMM>,
        to_block: BlockId,
        provider: P,
    ) -> impl std::future::Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        async move { init_batch::<N, P>(amms, to_block, provider).await }
    }
}

impl AutomatedMarketMakerFactory for FermiPropFactory {
    type PoolVariant = FermiPropPool;

    fn address(&self) -> Address {
        self.deployment.oracle
    }

    fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
        // Fermi 的 pair 由 engine getPairs 发现；create_pool 仅支持
        // PairRegistered 事件驱动的创建（骨架由事件参数组装）。
        let topics = log.topics();
        if log.address() == self.deployment.oracle
            && topics.len() == 3
            && topics[0] == super::FERMI_PAIR_REGISTERED_EVENT
        {
            let base = Address::from_word(topics[1]);
            let quote = Address::from_word(topics[2]);
            let pair = TokenPair {
                token0: base,
                token1: quote,
                active: true,
            };
            return Ok(AMM::FermiPropPool(
                self.skeleton(pair, log.block_number.unwrap_or_default()),
            ));
        }
        Err(AMMError::Msg(
            "fermi: unsupported pool creation event".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.deployment.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        super::FERMI_PAIR_REGISTERED_EVENT
    }

    fn pool_events(&self) -> Vec<B256> {
        vec![
            super::FERMI_PAIR_REGISTERED_EVENT,
            super::FERMI_PAIR_UNREGISTERED_EVENT,
            super::FERMI_PAIR_ACTIVE_SET_EVENT,
            super::FERMI_SWAPPED_EVENT,
        ]
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        Default::default()
    }
}

// ============================================================================
// init_batch：批量初始化池子
// ============================================================================

/// 批量初始化 Fermi propAMM 池子。
///
/// 每个 pair 独立执行 init：pair_params、lane_index、virtual_address、lane、
/// last-trade、maxOutput、vault 余额都必须按各自 token pair 读取，不能克隆
/// seed pool 的 per-pair 状态。
pub async fn init_batch<N, P>(
    amms: Vec<AMM>,
    block_number: BlockId,
    provider: P,
) -> Result<Vec<AMM>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut initialized = Vec::with_capacity(amms.len());
    for amm in amms {
        let address = amm.address();
        match amm.init::<N, P>(block_number, provider.clone()).await {
            Ok(p) => initialized.push(p),
            Err(e) => {
                warn!(
                    target: "amms::fermi_prop",
                    pool = %address,
                    error = %e,
                    "fermi: failed to init pool"
                );
            }
        }
    }
    Ok(initialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_factory_default_addresses() {
        let factory = FermiPropFactory::new_default(1, 1);
        assert_eq!(
            factory.deployment.oracle,
            crate::amms::fermi_prop::FERMI_ORACLE_ADDRESS
        );
        assert_eq!(
            factory.deployment.router,
            crate::amms::fermi_prop::FERMI_ROUTER_ADDRESS
        );
        assert_eq!(
            factory.deployment.vault,
            crate::amms::fermi_prop::FERMI_VAULT_ADDRESS
        );
        assert_eq!(factory.deployment.creation_block, 1);
        assert_eq!(factory.deployment(), factory.deployment);
        assert_eq!(factory.pool_events().len(), 4);
        assert_eq!(
            factory.pool_creation_event(),
            crate::amms::fermi_prop::FERMI_PAIR_REGISTERED_EVENT
        );
    }

    #[test]
    fn test_skeleton_preserves_base_quote_direction() {
        let factory = FermiPropFactory::new_default(1, 42);
        let weth = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let usdc = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        // 当前 Oracle getPairs 返回 base/quote 方向（WETH/USDC），不再按地址排序。
        let pair = TokenPair {
            token0: weth,
            token1: usdc,
            active: true,
        };
        let pool = factory.skeleton(pair, 42);
        assert_eq!(pool.token_a, weth);
        assert_eq!(pool.token_b, usdc);
        assert_eq!(
            pool.virtual_address,
            fermi_virtual_address(
                crate::amms::fermi_prop::FERMI_ORACLE_ADDRESS,
                weth,
                usdc
            )
        );
        assert_eq!(pool.lane_index, fermi_lane_index(weth, usdc));
        assert!(pool.active);
        assert_eq!(pool.created_block, 42);
    }
}
