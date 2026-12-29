//! Metric 周期对账的链上读取与状态合并。
//!
//! 这个模块只处理**事件 / Titan 覆盖不到**的 provider 侧动态状态：
//! - oracle feed 读数（CompressedOracleV1 / PythOracle / ChainlinkOracle）；
//! - oracle `priceGuard(feedId)`；
//! - AnchoredPriceProvider 的 source pointer / per-pool paused；
//! - provider 参数（仅在 source 变化或 `MUTABLE_PARAMS` 为 true 时整体刷新）。
//!
//! 调度与锁在 `state_space::sync_services::start_metric_prop_sync_task`。
//! **本模块不读取/写回 slot0、bins、binTotals、fees、pause**，也不修改
//! `last_synced_block` 与 Titan 的 `venue_sequences`。

use std::collections::{HashMap, HashSet};

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::Provider;
use tracing::warn;

use crate::amms::error::AMMError;
use crate::amms::evm_storage::storage_slots_at_chunked;

use super::provider::{MetricPriceProvider, MetricPriceProviderModel, MetricSourceModel};
use super::types::{
    decode_compressed_oracle_word, decode_pyth_oracle_word, metric_compressed_feed_position,
    metric_compressed_oracle_slot, metric_pyth_oracle_data_slot, IMetricOffchainOracle,
    MetricOracleFamily, MetricOracleReading, MetricPriceGuard, METRIC_SLOT3_PRICE_PROVIDER,
};
use super::MetricPropPool;

/// 一条 oracle feed 的唯一标识（同一个 feedId 在不同 oracle 上是不同的输入）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MetricFeedKey {
    pub oracle: Address,
    pub feed_id: B256,
}

fn slot_word(slot: u64) -> B256 {
    B256::from(U256::from(slot).to_be_bytes::<32>())
}

/// 从链上按 canonical 块读取一组 oracle feed 读数。
///
/// - 按 oracle 地址分组，同一 oracle 的多个 feed 合并成一次 bulk-SLOAD
///   （CompressedOracle 一个 32-byte word 里可含 4 个 feed，只读一次）；
/// - 单个 oracle 读取失败不影响其它 oracle；
/// - 未初始化的 slot（timestamp == 0）不返回，避免把“没有数据”当成有效报价。
pub async fn fetch_oracle_readings<N, P>(
    provider: &P,
    block: BlockId,
    requests: &[MetricFeedKey],
) -> HashMap<MetricFeedKey, MetricOracleReading>
where
    N: Network,
    P: Provider<N>,
{
    let mut unique = HashSet::new();
    let mut by_oracle: HashMap<Address, Vec<MetricFeedKey>> = HashMap::new();
    for key in requests {
        if unique.insert(*key) {
            by_oracle.entry(key.oracle).or_default().push(*key);
        }
    }

    let mut out = HashMap::new();
    for (oracle, keys) in by_oracle {
        let family = MetricOracleFamily::from_address(oracle);
        if family == MetricOracleFamily::Unknown {
            continue;
        }

        let mut slots: Vec<B256> = Vec::new();
        let mut slot_indices: HashMap<B256, usize> = HashMap::new();
        let mut key_slots: Vec<(MetricFeedKey, usize)> = Vec::with_capacity(keys.len());
        for key in keys {
            let slot = match family {
                MetricOracleFamily::CompressedV1 => metric_compressed_oracle_slot(key.feed_id),
                MetricOracleFamily::PythOracle | MetricOracleFamily::ChainlinkOracle => {
                    metric_pyth_oracle_data_slot(key.feed_id)
                }
                MetricOracleFamily::Unknown => continue,
            };
            let idx = if let Some(idx) = slot_indices.get(&slot) {
                *idx
            } else {
                let idx = slots.len();
                slots.push(slot);
                slot_indices.insert(slot, idx);
                idx
            };
            key_slots.push((key, idx));
        }

        let words = match storage_slots_at_chunked(provider, oracle, &slots, block).await {
            Ok(words) => words,
            Err(e) => {
                warn!(
                    target: "amms::metric_prop::reconcile",
                    %oracle,
                    error = %e,
                    "metric reconcile: oracle storage read failed"
                );
                continue;
            }
        };

        for (key, idx) in key_slots {
            let reading = match family {
                MetricOracleFamily::CompressedV1 => {
                    let position = metric_compressed_feed_position(key.feed_id);
                    decode_compressed_oracle_word(words[idx], position)
                }
                MetricOracleFamily::PythOracle | MetricOracleFamily::ChainlinkOracle => {
                    Some(decode_pyth_oracle_word(words[idx]))
                }
                MetricOracleFamily::Unknown => None,
            };
            if let Some(reading) = reading {
                if reading.timestamp_ms != 0 {
                    out.insert(key, reading);
                }
            }
        }
    }
    out
}

/// 读取一组 feed 的 `priceGuard(feedId)`。
///
/// guard 在当前结构里按 feedId 存储（与 `oracle_guards` 的 key 一致）。
/// 同一 feedId 被多个 oracle 使用时取第一个 oracle；正常部署下 feedId
/// 在 Metric 的 oracle 家族内唯一。
pub async fn fetch_price_guards<N, P>(
    provider: &P,
    block: BlockId,
    requests: &[(Address, B256)],
) -> HashMap<B256, MetricPriceGuard>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut unique: HashMap<B256, Address> = HashMap::new();
    for (oracle, feed_id) in requests {
        unique.entry(*feed_id).or_insert(*oracle);
    }

    let mut out = HashMap::new();
    for (feed_id, oracle) in unique {
        match IMetricOffchainOracle::new(oracle, provider.clone())
            .priceGuard(feed_id)
            .block(block)
            .call()
            .await
        {
            Ok(ret) => {
                out.insert(
                    feed_id,
                    MetricPriceGuard {
                        min: ret.min,
                        max: ret.max,
                    },
                );
            }
            Err(e) => {
                warn!(
                    target: "amms::metric_prop::reconcile",
                    %oracle,
                    %feed_id,
                    error = %e,
                    "metric reconcile: priceGuard read failed"
                );
            }
        }
    }
    out
}

/// 读取 mutable 模式池 slot3 的当前 priceProvider 地址。
pub async fn fetch_mutable_price_provider<N, P>(
    provider: &P,
    pool_address: Address,
    block: BlockId,
) -> Result<Address, AMMError>
where
    N: Network,
    P: Provider<N>,
{
    let words = storage_slots_at_chunked(
        provider,
        pool_address,
        &[slot_word(METRIC_SLOT3_PRICE_PROVIDER)],
        block,
    )
    .await?;
    let word = words
        .first()
        .copied()
        .ok_or_else(|| AMMError::Msg("metric reconcile: slot3 read returned no value".into()))?;
    Ok(Address::from_word(B256::from(word)))
}

/// 合并 provider 参数。`stored_provider` 仅在 mutable 模式读取 slot3 时有值。
///
/// 返回是否有实际字段变化。块级水位只防回卷，**不会**推进
/// `last_synced_block`（池状态水位由事件/Titan 路径维护）。
pub fn merge_provider_config(
    pool: &mut MetricPropPool,
    new_provider: MetricPriceProvider,
    stored_provider: Option<Address>,
    block: u64,
) -> bool {
    if block < pool.provider_config_block {
        return false;
    }

    let mut changed = false;
    if let Some(active) = stored_provider {
        if pool.immutables.immutable_price_provider == Address::ZERO
            && pool.stored_price_provider != active
        {
            pool.stored_price_provider = active;
            changed = true;
        }
    }
    if pool.provider != new_provider {
        pool.provider = new_provider;
        changed = true;
    }
    // provider 参数 + source paused 一起构成 provider 侧状态。
    pool.provider_config_block = block;
    changed
}

/// 按 feed timestamp 单调合并 oracle 读数。
///
/// 只接受当前 provider 实际使用的 feed，且只在链上读数的 `timestamp_ms`
/// 严格更新时覆盖。这样：
/// - 旧块 RPC 读数不会覆盖更新的 Titan 读数；
/// - 同一份读数重复应用是幂等的。
pub fn merge_oracle_readings(
    pool: &mut MetricPropPool,
    readings: &HashMap<MetricFeedKey, MetricOracleReading>,
) -> usize {
    let inputs: HashSet<MetricFeedKey> = pool
        .provider
        .model
        .oracle_inputs()
        .into_iter()
        .map(|(oracle, feed_id)| MetricFeedKey { oracle, feed_id })
        .collect();

    let mut changed = 0usize;
    for (key, reading) in readings {
        if !inputs.contains(key) {
            continue;
        }
        let accept = match pool.oracle_readings.get(&key.feed_id) {
            None => true,
            Some(existing) => reading.timestamp_ms > existing.timestamp_ms,
        };
        if accept {
            if pool.oracle_readings.get(&key.feed_id) != Some(reading) {
                changed += 1;
            }
            pool.oracle_readings.insert(key.feed_id, *reading);
        }
    }
    changed
}

/// 合并 `priceGuard`（按块水位；不会用旧块结果覆盖新的事件 Resync 结果）。
pub fn merge_price_guards(
    pool: &mut MetricPropPool,
    guards: &HashMap<B256, MetricPriceGuard>,
    block: u64,
) -> usize {
    if block < pool.oracle_guard_block {
        return 0;
    }

    let inputs = pool.provider.model.feed_ids();
    let mut changed = 0usize;
    for feed_id in inputs {
        if let Some(guard) = guards.get(&feed_id) {
            if pool.oracle_guards.get(&feed_id) != Some(guard) {
                pool.oracle_guards.insert(feed_id, *guard);
                changed += 1;
            }
        }
    }
    pool.oracle_guard_block = block;
    changed
}

/// 合并 Anchored source 的 per-pool paused。
///
/// 仅当池当前 source 仍是 `source` 且 source 模型支持 paused guard 时生效。
/// 成功读取后推进 provider 侧水位（provider_config_block）。
pub fn merge_source_paused(
    pool: &mut MetricPropPool,
    source: Address,
    paused: bool,
    block: u64,
) -> bool {
    if block < pool.provider_config_block {
        return false;
    }
    let MetricPriceProviderModel::AnchoredPriceProvider(config) = &mut pool.provider.model else {
        return false;
    };
    let MetricSourceModel::CompressedOracleMidSpread(source_model) = &mut config.source_model
    else {
        return false;
    };
    if source_model.address != source || !source_model.paused_guard_supported {
        // 周期任务在 RPC 窗口内可能被事件 Resync 换了 source；丢弃旧 source 的结果。
        return false;
    }
    let changed = source_model.paused != paused;
    source_model.paused = paused;
    pool.provider_config_block = block;
    changed
}

/// 用 canonical 块时间推进 `target_block_time`（单调不回退）。
pub fn advance_target_block_time(pool: &mut MetricPropPool, block_timestamp: u64) -> bool {
    if block_timestamp > pool.target_block_time {
        pool.target_block_time = block_timestamp;
        true
    } else {
        false
    }
}

/// 链上 reconcile 同时记录 canonical 块号与时间：
/// - `target_block_time` 单调推进；
/// - `last_block_number` 单调推进，供 `quote_is_fresh` 的 processed_head 守卫使用。
///
/// 注意：链上 reconcile 读的是 canonical head 的池末状态，`last_block_number`
/// 记录的是该 head；它与 Titan next-block 目标块共用同一 freshness 校验。
pub fn advance_chain_freshness(
    pool: &mut MetricPropPool,
    block_number: u64,
    block_timestamp: u64,
) -> bool {
    let mut changed = advance_target_block_time(pool, block_timestamp);
    if block_number > pool.last_block_number.unwrap_or(0) {
        pool.last_block_number = Some(block_number);
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amms::metric_prop::provider::{
        MetricAnchoredPriceProviderConfig, MetricCompressedOracleMidSpreadSource,
        MetricPriceProviderV1Config, MetricUnsupportedProvider,
    };
    use crate::amms::metric_prop::types::{METRIC_COMPRESSED_ORACLE, METRIC_PYTH_ORACLE};

    fn feed_key() -> MetricFeedKey {
        MetricFeedKey {
            oracle: METRIC_COMPRESSED_ORACLE,
            feed_id: B256::repeat_byte(0x11),
        }
    }

    fn plain_provider(feed_id: B256) -> MetricPriceProvider {
        MetricPriceProvider {
            address: Address::repeat_byte(0xaa),
            version: Some("1.1.0".into()),
            model: MetricPriceProviderModel::PriceProviderV1(MetricPriceProviderV1Config {
                offchain_oracle: METRIC_COMPRESSED_ORACLE,
                offchain_feed_id: feed_id,
                max_time_delta: U256::from(60u64),
                margin_step: 0,
                confidence_param: U256::ZERO,
            }),
        }
    }

    fn anchored_provider(source: Address) -> MetricPriceProvider {
        MetricPriceProvider {
            address: Address::repeat_byte(0xaa),
            version: Some("1.1.0".into()),
            model: MetricPriceProviderModel::AnchoredPriceProvider(
                MetricAnchoredPriceProviderConfig {
                    offchain_oracle: METRIC_PYTH_ORACLE,
                    base_feed_id: B256::repeat_byte(0x22),
                    quote_feed_id: B256::ZERO,
                    min_margin: U256::ZERO,
                    max_ref_staleness: U256::ZERO,
                    max_spread_mult: U256::ZERO,
                    mutable_params: true,
                    source,
                    source_model: MetricSourceModel::CompressedOracleMidSpread(
                        MetricCompressedOracleMidSpreadSource {
                            address: source,
                            oracle: METRIC_COMPRESSED_ORACLE,
                            feed_id: B256::repeat_byte(0x33),
                            max_time_delta: U256::ZERO,
                            future_tolerance: U256::ZERO,
                            paused: false,
                            paused_guard_supported: true,
                        },
                    ),
                    confidence_param: U256::ZERO,
                    base_max_staleness: U256::ZERO,
                    quote_max_staleness: U256::ZERO,
                    base_spread_mult: U256::ZERO,
                    quote_spread_mult: U256::ZERO,
                    margin_step: 0,
                },
            ),
        }
    }

    #[test]
    fn oracle_reading_merge_is_monotonic_by_timestamp() {
        let key = feed_key();
        let mut pool = MetricPropPool::default();
        pool.provider = plain_provider(key.feed_id);
        pool.oracle_readings.insert(
            key.feed_id,
            MetricOracleReading {
                price_e8: 100,
                spread0: 1,
                spread1: 2,
                timestamp_ms: 1_000,
            },
        );

        let older = MetricOracleReading {
            price_e8: 200,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 900,
        };
        assert_eq!(
            merge_oracle_readings(&mut pool, &HashMap::from([(key, older)])),
            0
        );
        assert_eq!(pool.oracle_readings[&key.feed_id].price_e8, 100);

        let newer = MetricOracleReading {
            price_e8: 300,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_100,
        };
        assert_eq!(
            merge_oracle_readings(&mut pool, &HashMap::from([(key, newer)])),
            1
        );
        assert_eq!(pool.oracle_readings[&key.feed_id].price_e8, 300);
        // 幂等
        assert_eq!(
            merge_oracle_readings(&mut pool, &HashMap::from([(key, newer)])),
            0
        );
    }

    #[test]
    fn oracle_reading_merge_ignores_feeds_not_in_current_provider() {
        let mut pool = MetricPropPool::default();
        pool.provider = plain_provider(B256::repeat_byte(0x11));
        let other = MetricFeedKey {
            oracle: METRIC_COMPRESSED_ORACLE,
            feed_id: B256::repeat_byte(0x99),
        };
        let reading = MetricOracleReading {
            price_e8: 1,
            spread0: 1,
            spread1: 1,
            timestamp_ms: 1,
        };
        assert_eq!(
            merge_oracle_readings(&mut pool, &HashMap::from([(other, reading)])),
            0
        );
        assert!(pool.oracle_readings.is_empty());
    }

    #[test]
    fn price_guards_are_block_watermarked() {
        let key = feed_key();
        let mut pool = MetricPropPool::default();
        pool.provider = plain_provider(key.feed_id);
        pool.oracle_guard_block = 10;
        let guard = HashMap::from([(key.feed_id, MetricPriceGuard { min: 1, max: 2 })]);

        assert_eq!(merge_price_guards(&mut pool, &guard, 9), 0);
        assert!(pool.oracle_guards.is_empty());
        assert_eq!(merge_price_guards(&mut pool, &guard, 10), 1);
        assert_eq!(pool.oracle_guards[&key.feed_id].max, 2);
        assert_eq!(merge_price_guards(&mut pool, &guard, 10), 0);
    }

    #[test]
    fn provider_merge_is_block_watermarked_and_updates_stored_slot() {
        let mut pool = MetricPropPool::default();
        pool.provider = plain_provider(B256::repeat_byte(0x11));
        pool.immutables.immutable_price_provider = Address::ZERO;
        pool.provider_config_block = 10;

        let new_provider = plain_provider(B256::repeat_byte(0x22));
        let stored = Some(Address::repeat_byte(0xbb));
        // 旧块不覆盖
        assert!(!merge_provider_config(
            &mut pool,
            new_provider.clone(),
            stored,
            9
        ));
        assert_eq!(pool.provider.model.feed_ids()[0], B256::repeat_byte(0x11));
        assert_eq!(pool.stored_price_provider, Address::ZERO);

        assert!(merge_provider_config(&mut pool, new_provider, stored, 11));
        assert_eq!(pool.provider.address, Address::repeat_byte(0xaa));
        assert_eq!(pool.provider.model.feed_ids()[0], B256::repeat_byte(0x22));
        assert_eq!(pool.stored_price_provider, Address::repeat_byte(0xbb));
        assert_eq!(pool.provider_config_block, 11);
        assert_eq!(pool.last_synced_block, 0);
    }

    #[test]
    fn source_paused_merge_requires_matching_source_and_watermark() {
        let source = Address::repeat_byte(0x44);
        let mut pool = MetricPropPool::default();
        pool.provider = anchored_provider(source);
        pool.provider_config_block = 10;

        assert!(!merge_source_paused(&mut pool, source, true, 9));
        assert!(!merge_source_paused(
            &mut pool,
            Address::repeat_byte(0x45),
            true,
            11
        ));
        assert!(merge_source_paused(&mut pool, source, true, 11));
        let MetricPriceProviderModel::AnchoredPriceProvider(c) = &pool.provider.model else {
            panic!()
        };
        let MetricSourceModel::CompressedOracleMidSpread(s) = &c.source_model else {
            panic!()
        };
        assert!(s.paused);
        assert_eq!(pool.provider_config_block, 11);
    }

    #[test]
    fn target_block_time_only_advances() {
        let mut pool = MetricPropPool::default();
        assert!(advance_target_block_time(&mut pool, 100));
        assert!(!advance_target_block_time(&mut pool, 90));
        assert!(advance_target_block_time(&mut pool, 110));
        assert_eq!(pool.target_block_time, 110);
    }

    #[test]
    fn unsupported_provider_does_not_feed_merge() {
        // 编译期/运行时保护：unsupported 的 oracle_inputs 为空。
        let model = MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
            reason: "test".into(),
        });
        assert!(model.oracle_inputs().is_empty());
    }
}
