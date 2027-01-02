//! Metric × Titan v2 oracle stateDiff 解码。
//!
//! Titan 的 Metric venue 与 Fermi 完全不同：
//! - Fermi 的 stateDiff 打在 Fermi Oracle 的 lane 槽上（`price`/`meta`）；
//! - Metric 的 stateDiff 打在 **oracle 合约** 上：
//!   - `CompressedOracleV1`：`creator<<96 | slotIndex` 一个 word 塞 4 个 feed
//!     （每 feed 48 bit：`p(32) | s0(8) | s1(8)`）+ 56-bit 毫秒时间戳；
//!   - `PythOracle`：slot 1 的 `mapping(bytes32 => OracleData)`，
//!     键 = `keccak256(abi.encode(feedId, 1))`，值 = `price|s0|s1|ts`。
//! - venue 的 `quoteAddress` 可能是 oracle（`0xe844…` / `0x30a8…`）也可能是
//!   个别 pool 地址（`0xc189…` / `0x133f…`）；识别池子要看 `pricedAddresses`。
//!
//! 本文件只负责把 stateDiff 解成 `MetricOracleReading` 并写入 pool；**不做
//! provider quote 计算**（那是 provider 模型的事）。

use std::collections::HashMap;

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{
    TitanOverridesSnapshot, TitanVenue, BEACON_GENESIS_TS, SECS_PER_SLOT,
};

use super::provider::MetricPriceProviderModel;
use super::types::{
    decode_compressed_oracle_word, decode_pyth_oracle_word, metric_compressed_feed_position,
    metric_compressed_oracle_slot, metric_pyth_oracle_data_slot, MetricOracleFamily,
    MetricOracleReading,
};
use super::MetricPropPool;

/// `apply_titan_snapshot` 的单次结果（诊断计数）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricTitanApplyOutcome {
    /// 实际发生了读数变化的池地址（一般只有一个）。
    pub affected_pools: Vec<Address>,
    /// 被接受的 reading 数（多 feed provider 可能 1 或 2）。
    pub readings_applied: usize,
    /// venue 命中但 pairSequences 非单调，被丢弃。
    pub sequence_drops: usize,
    /// venue 命中但没有解出任何 feed（缺槽 / 未知 oracle family）。
    pub missing_readings: usize,
    pub venue_updates: usize,
    pub slot: Option<u64>,
    pub block_number: Option<u64>,
}

impl MetricTitanApplyOutcome {
    pub fn is_affected(&self) -> bool {
        !self.affected_pools.is_empty()
    }
}

fn find_state_word(venue: &TitanVenue, oracle: Address, slot: &B256) -> Option<U256> {
    let acct = venue.accounts.get(&oracle)?;
    acct.state_diff
        .get(slot)
        .copied()
        .or_else(|| acct.state.get(slot).copied())
}

/// 从 venue 的 stateOverride 里读一个 feed 的 oracle 读数。
///
/// 已核实的三类：
/// - CompressedOracleV1（`creator<<96 | slotIndex`）；
/// - PythOracle（`keccak(feedId, 1)`，`OracleData` 打包格式）；
/// - ChainlinkOracle（与 PythOracle 同为 OracleBase 的
///   `mapping(bytes32 => OracleData) oracleData`，slot 1；2026-12-23 用
///   `eth_getStorageAt` 对 feed `0x1003cb4f…` 核实过同一字布局）。
pub fn read_feed_reading(
    venue: &TitanVenue,
    oracle: Address,
    family: MetricOracleFamily,
    feed_id: B256,
) -> Option<MetricOracleReading> {
    match family {
        MetricOracleFamily::CompressedV1 => {
            let slot = metric_compressed_oracle_slot(feed_id);
            let word = find_state_word(venue, oracle, &slot)?;
            decode_compressed_oracle_word(word, metric_compressed_feed_position(feed_id))
        }
        MetricOracleFamily::PythOracle => {
            let slot = metric_pyth_oracle_data_slot(feed_id);
            let word = find_state_word(venue, oracle, &slot)?;
            Some(decode_pyth_oracle_word(word))
        }
        MetricOracleFamily::ChainlinkOracle => {
            // OracleBase.oracleData 的 mapping slot 与 PythOracle 一致（slot 1）。
            let slot = metric_pyth_oracle_data_slot(feed_id);
            let word = find_state_word(venue, oracle, &slot)?;
            Some(decode_pyth_oracle_word(word))
        }
        MetricOracleFamily::Unknown => None,
    }
}

/// 对 pool 的 provider 需要的所有 feed 读取 stateDiff。
pub fn read_provider_readings(
    pool: &MetricPropPool,
    venue: &TitanVenue,
) -> Vec<(B256, MetricOracleReading)> {
    let mut out = Vec::new();
    for (oracle, feed_id) in pool.provider.model.oracle_inputs() {
        let family = MetricOracleFamily::from_address(oracle);
        if let Some(reading) = read_feed_reading(venue, oracle, family, feed_id) {
            out.push((feed_id, reading));
        }
    }
    out
}

pub(crate) fn venue_matches_pool(venue: &TitanVenue, pool: &MetricPropPool) -> bool {
    venue
        .priced_addresses
        .iter()
        .any(|a| *a == pool.pool_address)
        || venue.quote_address == pool.pool_address
}

pub(crate) fn pair_index_for_pool(venue: &TitanVenue, pool: &MetricPropPool) -> Option<usize> {
    let t0 = pool.immutables.token0;
    let t1 = pool.immutables.token1;
    venue
        .asset_pairs
        .iter()
        .position(|p| (p.token_1 == t0 && p.token_2 == t1) || (p.token_1 == t1 && p.token_2 == t0))
}

pub(crate) fn slot_to_block_time(slot: u64) -> u64 {
    BEACON_GENESIS_TS.saturating_add(slot.saturating_mul(SECS_PER_SLOT))
}

/// 把一条 Titan v2 快照中的 Metric oracle stateDiff 应用到单个 pool。
///
/// 行为语义：
/// - 只处理 `maker == "Metric"`（兼容旧快照无 maker 字段）；
/// - 用 `pricedAddresses.contains(pool.pool_address)` 或
///   `quoteAddress == pool.pool_address` 匹配 venue；
/// - `pairSequences` 严格单调守卫（和 Fermi 一样，U256）；
/// - 读取 provider 声明的 feed 对应的 oracle stateDiff，写入
///   `pool.oracle_readings`；读到至少一个 feed 才推进 sequence / slot；
/// - 读数有变化时返回 affected pool 地址，供 hooks 通知。
pub fn apply_titan_snapshot(
    pool: &mut MetricPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> MetricTitanApplyOutcome {
    let mut outcome = MetricTitanApplyOutcome {
        slot: snapshot.slot,
        block_number: snapshot.block_number,
        ..Default::default()
    };

    for venue in &snapshot.venues {
        if let Some(maker) = venue.maker.as_deref() {
            if !maker.eq_ignore_ascii_case("Metric") {
                continue;
            }
        }
        if !venue_matches_pool(venue, pool) {
            continue;
        }
        outcome.venue_updates += 1;

        let sequence =
            pair_index_for_pool(venue, pool).and_then(|idx| venue.pair_sequences.get(idx).copied());
        if let Some(seq) = sequence {
            let seen = pool
                .venue_sequences
                .get(&venue.quote_address)
                .copied()
                .unwrap_or(U256::ZERO);
            if seq <= seen {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        let readings = read_provider_readings(pool, venue);
        if readings.is_empty() {
            outcome.missing_readings += 1;
            continue;
        }

        let mut changed = false;
        for (feed_id, reading) in readings {
            if pool.oracle_readings.get(&feed_id) != Some(&reading) {
                changed = true;
            }
            pool.oracle_readings.insert(feed_id, reading);
            outcome.readings_applied += 1;
        }

        if let Some(seq) = sequence {
            pool.venue_sequences.insert(venue.quote_address, seq);
            pool.pair_sequence = std::cmp::max(pool.pair_sequence, seq);
        }
        // 优先用这个 venue 自己的 slot；缺失时退回 snapshot 的聚合 slot。
        let slot = venue.slot.or(snapshot.slot);
        if let Some(s) = slot {
            pool.last_slot = Some(pool.last_slot.map_or(s, |current| current.max(s)));
            pool.target_block_time = pool.target_block_time.max(slot_to_block_time(s));
        }
        if let Some(block) = venue.block_number.or(snapshot.block_number) {
            pool.last_block_number = Some(
                pool.last_block_number
                    .map_or(block, |current| current.max(block)),
            );
        }
        outcome.slot = pool.last_slot;
        outcome.block_number = pool.last_block_number;

        if changed {
            outcome.affected_pools.push(pool.pool_address);
        }
    }

    outcome
}

/// 调试/测试辅助：从快照里找某个池命中的 venue（不修改状态）。
pub fn find_venue<'a>(
    snapshot: &'a TitanOverridesSnapshot,
    pool_address: Address,
) -> Option<&'a TitanVenue> {
    snapshot.venues.iter().find(|v| {
        v.priced_addresses.iter().any(|a| *a == pool_address) || v.quote_address == pool_address
    })
}

/// 简化测试辅助：给定池的 feed id，直接在所有 venue 的 stateDiff 中尝试解码
/// （不依赖 provider 分类；用于对拍/诊断）。
pub fn decode_reading_from_snapshot(
    snapshot: &TitanOverridesSnapshot,
    feed_id: B256,
) -> Option<MetricOracleReading> {
    for venue in &snapshot.venues {
        let cslot = metric_compressed_oracle_slot(feed_id);
        for acct in venue.accounts.values() {
            if let Some(word) = acct
                .state_diff
                .get(&cslot)
                .copied()
                .or_else(|| acct.state.get(&cslot).copied())
            {
                if let Some(r) =
                    decode_compressed_oracle_word(word, metric_compressed_feed_position(feed_id))
                {
                    return Some(r);
                }
            }
        }
        let pslot = metric_pyth_oracle_data_slot(feed_id);
        for acct in venue.accounts.values() {
            if let Some(word) = acct
                .state_diff
                .get(&pslot)
                .copied()
                .or_else(|| acct.state.get(&pslot).copied())
            {
                return Some(decode_pyth_oracle_word(word));
            }
        }
    }
    None
}

/// 从 snapshot 的 venue 集合中取出 Metric 的所有顶层 quoteAddress（诊断用）。
pub fn metric_venue_quote_addresses(snapshot: &TitanOverridesSnapshot) -> Vec<Address> {
    snapshot
        .venues
        .iter()
        .filter(|v| {
            v.maker
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("Metric"))
                .unwrap_or(false)
        })
        .map(|v| v.quote_address)
        .collect()
}

/// 把 provider 配置转换成最简 hash map 便于诊断日志（可选）。
pub fn provider_summary(pool: &MetricPropPool) -> HashMap<&'static str, String> {
    let mut m = HashMap::new();
    m.insert("provider", pool.provider.address.to_string());
    m.insert(
        "version",
        pool.provider
            .version
            .clone()
            .unwrap_or_else(|| "<revert>".into()),
    );
    m.insert("supported", pool.provider.model.is_supported().to_string());
    match &pool.provider.model {
        MetricPriceProviderModel::Unsupported(u) => {
            m.insert("reason", u.reason.clone());
        }
        MetricPriceProviderModel::PriceProviderV1(_) => {
            m.insert("kind", "price_provider_v1".into());
        }
        MetricPriceProviderModel::AnchoredPriceProvider(_) => {
            m.insert("kind", "anchored_price_provider".into());
        }
        MetricPriceProviderModel::NoExpiryHalfSpread(_) => {
            m.insert("kind", "no_expiry_half_spread".into());
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::metric_prop::provider::{
        MetricPriceProvider, MetricPriceProviderModel, MetricPriceProviderV1Config,
    };
    use crate::propamms::metric_prop::types::{
        IMetricOmmPool, MetricPoolImmutables, METRIC_COMPRESSED_ORACLE,
    };
    use serde_json::json;

    const WETH: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const USDC: Address = alloy::primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

    fn fixture_pool() -> MetricPropPool {
        let feed = "0x772f521838283d8103ec7d22701ca26d93045555000000000000000000010000"
            .parse::<B256>()
            .unwrap();
        MetricPropPool {
            pool_address: alloy::primitives::address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"),
            immutables: MetricPoolImmutables {
                token0: WETH,
                token1: USDC,
                ..Default::default()
            },
            provider: MetricPriceProvider {
                address: Address::ZERO,
                version: Some("1.1.0".into()),
                model: MetricPriceProviderModel::PriceProviderV1(MetricPriceProviderV1Config {
                    offchain_oracle: METRIC_COMPRESSED_ORACLE,
                    offchain_feed_id: feed,
                    max_time_delta: U256::from(8u64),
                    margin_step: 0,
                    confidence_param: U256::from(10_000u64),
                }),
            },
            ..Default::default()
        }
    }

    fn snapshot_with_feed(sequence: u64) -> TitanOverridesSnapshot {
        let pool = fixture_pool();
        let feed = pool.provider.model.feed_ids()[0];
        let cslot = metric_compressed_oracle_slot(feed);
        let word = "0x02025c64c0c000000000ffff00000000ffff00000000ffff0001a2a123e95800";
        let value = json!({
            "venues": [{
                "maker": "Metric",
                "quoteAddress": METRIC_COMPRESSED_ORACLE.to_string(),
                "pricedAddresses": [pool.pool_address.to_string()],
                "assetPairs": [{"token_1": WETH.to_string(), "token_2": USDC.to_string()}],
                "pairSequences": [sequence.to_string()],
                "slot": 15931316u64,
                "blockNumber": 26690691u64,
                "stateOverride": {
                    METRIC_COMPRESSED_ORACLE.to_string(): {
                        "stateDiff": {
                            cslot.to_string(): word
                        }
                    }
                }
            }]
        });
        TitanOverridesSnapshot::parse(&value).unwrap()
    }

    #[test]
    fn applies_metric_oracle_state_diff_reading() {
        let mut pool = fixture_pool();
        let snapshot = snapshot_with_feed(1);
        let out = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(out.readings_applied, 1);
        assert_eq!(out.sequence_drops, 0);
        assert_eq!(out.affected_pools, vec![pool.pool_address]);
        assert_eq!(pool.pair_sequence, U256::from(1u64));
        assert_eq!(pool.last_slot, Some(15931316));
        assert_eq!(pool.last_block_number, Some(26690691));
        assert_eq!(pool.target_block_time, 1_606_824_023 + 12 * 15_931_316);

        let feed = pool.provider.model.feed_ids()[0];
        let r = pool.oracle_readings.get(&feed).unwrap();
        assert_eq!(r.price_e8, 33_709_156);
        assert_eq!(r.spread0, 1228);
        assert_eq!(r.timestamp_ms, 1_797_999_815_000);
    }

    #[test]
    fn same_or_lower_sequence_is_dropped() {
        let mut pool = fixture_pool();
        apply_titan_snapshot(&mut pool, &snapshot_with_feed(1));
        let out = apply_titan_snapshot(&mut pool, &snapshot_with_feed(1));
        assert_eq!(out.sequence_drops, 1);
        assert_eq!(out.readings_applied, 0);
        assert!(out.affected_pools.is_empty());
    }

    #[test]
    fn idempotent_same_reading_is_not_affected() {
        let mut pool = fixture_pool();
        apply_titan_snapshot(&mut pool, &snapshot_with_feed(1));
        let out = apply_titan_snapshot(&mut pool, &snapshot_with_feed(2));
        assert_eq!(out.readings_applied, 1);
        assert!(out.affected_pools.is_empty());
        assert_eq!(pool.pair_sequence, U256::from(2u64));
    }

    #[test]
    fn later_venue_cannot_roll_back_titan_slot_or_block() {
        let mut pool = fixture_pool();
        let feed = pool.provider.model.feed_ids()[0];
        let cslot = metric_compressed_oracle_slot(feed);
        let word = "0x02025c64c0c000000000ffff00000000ffff00000000ffff0001a2a123e95800";
        let other_quote = Address::repeat_byte(0xA1);
        let venue = |quote: Address, sequence: u64, slot: u64, block: u64| {
            json!({
                "maker": "Metric",
                "quoteAddress": quote.to_string(),
                "pricedAddresses": [pool.pool_address.to_string()],
                "assetPairs": [{"token_1": WETH.to_string(), "token_2": USDC.to_string()}],
                "pairSequences": [sequence.to_string()],
                "slot": slot,
                "blockNumber": block,
                "stateOverride": {
                    METRIC_COMPRESSED_ORACLE.to_string(): {
                        "stateDiff": { cslot.to_string(): word }
                    }
                }
            })
        };
        let value = json!({
            "venues": [
                venue(METRIC_COMPRESSED_ORACLE, 1, 15_931_317, 26_690_692),
                venue(other_quote, 1, 15_931_316, 26_690_691)
            ]
        });
        let snapshot = TitanOverridesSnapshot::parse(&value).unwrap();
        let out = apply_titan_snapshot(&mut pool, &snapshot);

        assert_eq!(pool.venue_sequences.len(), 2);
        assert_eq!(pool.last_slot, Some(15_931_317));
        assert_eq!(pool.last_block_number, Some(26_690_692));
        assert_eq!(pool.target_block_time, 1_606_824_023 + 12 * 15_931_317);
        assert_eq!(out.slot, Some(15_931_317));
        assert_eq!(out.block_number, Some(26_690_692));
    }

    #[test]
    fn venue_matching_uses_priced_addresses() {
        let pool = fixture_pool();
        let snapshot = snapshot_with_feed(1);
        assert!(find_venue(&snapshot, pool.pool_address).is_some());
    }

    #[test]
    fn reads_feed_via_snapshot_diagnostic() {
        let snapshot = snapshot_with_feed(1);
        let feed = fixture_pool().provider.model.feed_ids()[0];
        let r = decode_reading_from_snapshot(&snapshot, feed).unwrap();
        assert_eq!(r.price_e8, 33_709_156);
    }
}
