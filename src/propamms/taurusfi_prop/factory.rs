//! TaurusFi propAMM Factory / 发现（Ethereum 主网）。
//!
//! TaurusFi 没有 pair 创建事件；`getPairs()` 返回 5 条（排序方向，不能用于
//! 定价方向）。发现时对每条调用 `getPool` 规范方向与确认 pair 存在，返回
//! 骨架；初始化由 `batch::init_batch` 按 `getPool` 返回的 base/quote 补齐。

use std::future::Future;

use alloy::{
    eips::BlockId,
    network::{Network, TransactionBuilder},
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
    ITaurusFiPricingEngine, TAURUSFI_CHAIN_ID, TAURUSFI_ORACLE_ADDRESS, TAURUSFI_REGISTRY_ADDRESS,
    TAURUSFI_VAULT_ADDRESS, TAURUSFI_VENUE_ADDRESS,
};
use super::TaurusFiPropPool;

/// TaurusFi 固定部署描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaurusFiPropFactory {
    pub venue: Address,
    pub oracle: Address,
    pub registry: Address,
    pub vault: Address,
    pub chain_id: u64,
    pub creation_block: u64,
}

impl TaurusFiPropFactory {
    pub fn new(
        venue: Address,
        oracle: Address,
        registry: Address,
        vault: Address,
        chain_id: u64,
        creation_block: u64,
    ) -> Self {
        Self {
            venue,
            oracle,
            registry,
            vault,
            chain_id,
            creation_block,
        }
    }

    pub fn new_default(chain_id: u64, creation_block: u64) -> Self {
        Self {
            venue: TAURUSFI_VENUE_ADDRESS,
            oracle: TAURUSFI_ORACLE_ADDRESS,
            registry: TAURUSFI_REGISTRY_ADDRESS,
            vault: TAURUSFI_VAULT_ADDRESS,
            chain_id,
            creation_block,
        }
    }

    pub fn skeleton(
        &self,
        token_a: Address,
        token_b: Address,
        created_block: u64,
    ) -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new_with(
            self.venue,
            self.oracle,
            self.registry,
            self.vault,
            token_a,
            token_b,
            created_block,
        );
        p.chain_id = self.chain_id;
        p
    }
}

impl Default for TaurusFiPropFactory {
    fn default() -> Self {
        Self::new_default(TAURUSFI_CHAIN_ID, 0)
    }
}

impl DiscoverySync for TaurusFiPropFactory {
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
            let oracle = ITaurusFiPricingEngine::new(factory.oracle, provider.clone());
            // `getPairs()` 是 **venue** 的 selector 0x767eb5ef（不是 oracle）；
            // 返回动态数组 (address,address)[]（排序方向，只用于发现）。
            let tx = N::TransactionRequest::default()
                .with_to(factory.venue)
                .with_input(alloy::primitives::Bytes::from_static(&[
                    0x76, 0x7e, 0xb5, 0xef,
                ]));
            let raw = provider
                .call(tx)
                .block(to_block)
                .await
                .map_err(|e| AMMError::Msg(format!("taurusfi: getPairs failed: {e}")))?;
            let pairs = decode_address_pairs(&raw)?;
            let mut amms = Vec::new();
            for (a, b) in pairs {
                // getPool 会规范化 base/quote 方向；不存在会 revert → 跳过。
                let Ok(p) = oracle.getPool(a, b).block(to_block).call().await else {
                    continue;
                };
                let mut pool = factory.skeleton(p.base, p.quote, factory.creation_block);
                pool.price_scale = p.priceScale;
                amms.push(AMM::TaurusFiPropPool(pool));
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

/// ABI decode `(address,address)[]`（getPairs 的返回）。
fn decode_address_pairs(raw: &[u8]) -> Result<Vec<(Address, Address)>, AMMError> {
    if raw.len() < 64 {
        return Err(AMMError::Msg(
            "taurusfi: getPairs returned short payload".to_string(),
        ));
    }
    let word = |i: usize| U256::from_be_slice(&raw[i * 32..(i + 1) * 32]);
    let offset = usize::try_from(word(0))
        .map_err(|_| AMMError::Msg("taurusfi: getPairs offset out of usize".to_string()))?;
    let data_start = offset
        .checked_add(32)
        .ok_or_else(|| AMMError::Msg("taurusfi: getPairs offset overflow".to_string()))?;
    if data_start > raw.len() {
        return Err(AMMError::Msg(
            "taurusfi: getPairs offset exceeds payload".to_string(),
        ));
    }
    let count = usize::try_from(U256::from_be_slice(&raw[offset..data_start]))
        .map_err(|_| AMMError::Msg("taurusfi: getPairs count out of usize".to_string()))?;
    let max_count = raw.len().saturating_sub(data_start) / 64;
    if count > max_count {
        return Err(AMMError::Msg(format!(
            "taurusfi: getPairs count {count} exceeds payload capacity {max_count}"
        )));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base =
            data_start
                .checked_add(i.checked_mul(64).ok_or_else(|| {
                    AMMError::Msg("taurusfi: getPairs index overflow".to_string())
                })?)
                .ok_or_else(|| AMMError::Msg("taurusfi: getPairs base overflow".to_string()))?;
        let a = Address::from_slice(&raw[base + 12..base + 32]);
        let b = Address::from_slice(&raw[base + 32 + 12..base + 32 + 32]);
        out.push((a, b));
    }
    Ok(out)
}

impl AutomatedMarketMakerFactory for TaurusFiPropFactory {
    type PoolVariant = TaurusFiPropPool;

    fn address(&self) -> Address {
        self.venue
    }

    fn create_pool(&self, _log: Log) -> Result<AMM, AMMError> {
        Err(AMMError::Msg(
            "taurusfi: no pool-creation event; use discover() (getPairs)".to_string(),
        ))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }

    fn pool_creation_event(&self) -> B256 {
        B256::ZERO
    }

    fn pool_events(&self) -> Vec<B256> {
        <TaurusFiPropPool as AutomatedMarketMaker>::sync_events(&TaurusFiPropPool::default())
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        TaurusFiPropPool::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(v: U256) -> [u8; 32] {
        v.to_be_bytes::<32>()
    }

    #[test]
    fn get_pairs_decode_rejects_unbounded_lengths() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&word(U256::from(32u64)));
        raw.extend_from_slice(&word(U256::MAX));
        assert!(decode_address_pairs(&raw).is_err());

        let mut raw = Vec::new();
        raw.extend_from_slice(&word(U256::MAX));
        raw.extend_from_slice(&[0u8; 32]);
        assert!(decode_address_pairs(&raw).is_err());
    }
}
