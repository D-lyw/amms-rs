//! Metric 周期对账的公开合并语义回归（不依赖 RPC）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alloy::primitives::{address, Address, B256, U256};
use amms::amms::metric_prop::{
    provider::{
        MetricAnchoredPriceProviderConfig, MetricCompressedOracleMidSpreadSource,
        MetricPriceProvider, MetricPriceProviderModel, MetricPriceProviderV1Config,
        MetricSourceModel,
    },
    reconcile::{
        advance_chain_freshness, advance_target_block_time, merge_oracle_readings,
        merge_price_guards, merge_provider_config, merge_source_paused, MetricFeedKey,
    },
    types::{MetricOracleReading, MetricPriceGuard, METRIC_COMPRESSED_ORACLE, METRIC_PYTH_ORACLE},
    MetricPropPool,
};

fn feed() -> B256 {
    B256::repeat_byte(0x11)
}

fn plain_provider() -> MetricPriceProvider {
    MetricPriceProvider {
        address: address!("0x00000000000000000000000000000000000000aA"),
        version: Some("1.1.0".into()),
        model: MetricPriceProviderModel::PriceProviderV1(MetricPriceProviderV1Config {
            offchain_oracle: METRIC_COMPRESSED_ORACLE,
            offchain_feed_id: feed(),
            max_time_delta: U256::from(60u64),
            margin_step: 0,
            confidence_param: U256::ZERO,
        }),
    }
}

fn anchored_provider(source: Address) -> MetricPriceProvider {
    MetricPriceProvider {
        address: address!("0x00000000000000000000000000000000000000aA"),
        version: Some("1.1.0".into()),
        model: MetricPriceProviderModel::AnchoredPriceProvider(MetricAnchoredPriceProviderConfig {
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
        }),
    }
}

#[test]
fn chain_oracle_reading_cannot_roll_back_newer_titan_reading() {
    let key = MetricFeedKey {
        oracle: METRIC_COMPRESSED_ORACLE,
        feed_id: feed(),
    };
    let mut pool = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    pool.provider = plain_provider();
    let newer = MetricOracleReading {
        price_e8: 200_000_000_000,
        spread0: 0,
        spread1: 0,
        timestamp_ms: 1_000_000,
    };
    pool.oracle_readings.insert(feed(), newer);

    let older = MetricOracleReading {
        price_e8: 100_000_000_000,
        timestamp_ms: 900_000,
        ..newer
    };
    assert_eq!(
        merge_oracle_readings(&mut pool, &HashMap::from([(key, older)])),
        0
    );
    assert_eq!(pool.oracle_readings[&feed()], newer);

    let fresh = MetricOracleReading {
        price_e8: 300_000_000_000,
        timestamp_ms: 1_100_000,
        ..newer
    };
    assert_eq!(
        merge_oracle_readings(&mut pool, &HashMap::from([(key, fresh)])),
        1
    );
    assert_eq!(pool.oracle_readings[&feed()], fresh);
}

#[test]
fn provider_guard_and_target_time_merges_use_independent_watermarks() {
    let mut pool = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    pool.provider = plain_provider();
    pool.provider_config_block = 100;
    pool.oracle_guard_block = 100;
    pool.last_synced_block = 150;
    let original_provider = pool.provider.clone();

    let newer_provider = plain_provider_with_feed(B256::repeat_byte(0x44));
    assert!(!merge_provider_config(
        &mut pool,
        newer_provider.clone(),
        None,
        99
    ));
    assert_eq!(pool.provider, original_provider);
    assert!(merge_provider_config(&mut pool, newer_provider, None, 101));
    assert_eq!(pool.provider_config_block, 101);
    assert_eq!(pool.last_synced_block, 150);

    let guard = MetricPriceGuard { min: 1, max: 2 };
    let active_feed = B256::repeat_byte(0x44);
    let guards = HashMap::from([(active_feed, guard)]);
    assert_eq!(merge_price_guards(&mut pool, &guards, 100), 1);
    assert_eq!(pool.oracle_guard_block, 100);
    assert_eq!(merge_price_guards(&mut pool, &guards, 100), 0);

    assert!(advance_target_block_time(&mut pool, 1_000));
    assert!(!advance_target_block_time(&mut pool, 999));
    assert_eq!(pool.target_block_time, 1_000);
}

fn plain_provider_with_feed(feed_id: B256) -> MetricPriceProvider {
    let mut p = plain_provider();
    if let MetricPriceProviderModel::PriceProviderV1(config) = &mut p.model {
        config.offchain_feed_id = feed_id;
    }
    p
}

#[test]
fn source_paused_merge_only_applies_to_matching_source() {
    let source = address!("0x0000000000000000000000000000000000000044");
    let mut pool = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    pool.provider = anchored_provider(source);
    pool.provider_config_block = 10;

    assert!(!merge_source_paused(&mut pool, source, true, 9));
    assert!(!merge_source_paused(
        &mut pool,
        Address::repeat_byte(0x55),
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
    assert_eq!(pool.last_synced_block, 0);
}

#[test]
fn merge_realtime_keeps_newer_quote_state_and_fresh_chain_storage() {
    let venue_a = address!("0x00000000000000000000000000000000000000A1");
    let venue_b = address!("0x00000000000000000000000000000000000000B2");
    let mut fresh = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    fresh.provider = plain_provider();
    fresh.slot0.cur_bin_idx = 1;
    fresh.bin_totals.scaled_token0 = 123;
    fresh.oracle_guards = HashMap::from([(feed(), MetricPriceGuard { min: 1, max: 2 })]);
    fresh.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            price_e8: 100,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_000,
        },
    );
    fresh.provider_config_block = 100;
    fresh.oracle_guard_block = 100;
    fresh.target_block_time = 100;
    fresh.last_block_number = Some(100);
    fresh.last_slot = Some(1);
    fresh.pair_sequence = U256::from(1u64);
    fresh.venue_sequences.insert(venue_a, U256::from(1u64));
    fresh.last_synced_block = 100;

    let head = Arc::new(AtomicU64::new(500));
    let mut existing = fresh.clone();
    existing.provider = plain_provider_with_feed(B256::repeat_byte(0x44));
    existing.stored_price_provider = address!("0x00000000000000000000000000000000000000bb");
    existing.provider_config_block = 200;
    existing.oracle_guards.clear();
    existing
        .oracle_guards
        .insert(B256::repeat_byte(0x44), MetricPriceGuard { min: 3, max: 4 });
    existing.oracle_guard_block = 200;
    existing.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            price_e8: 300,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_200,
        },
    );
    existing.oracle_readings.insert(
        B256::repeat_byte(0x55),
        MetricOracleReading {
            price_e8: 400,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_500,
        },
    );
    existing.target_block_time = 300;
    existing.last_block_number = Some(300);
    existing.last_slot = Some(25);
    existing.pair_sequence = U256::from(5u64);
    existing.venue_sequences.insert(venue_a, U256::from(4u64));
    existing.venue_sequences.insert(venue_b, U256::from(7u64));
    existing.last_synced_block = 150;
    existing.processed_head = Some(head.clone());
    // 这些是池 storage 字段，必须保留 fresh（链上新读）的值。
    existing.slot0.cur_bin_idx = 9;
    existing.bin_totals.scaled_token0 = 999;

    fresh.merge_realtime(&existing);

    assert_eq!(fresh.slot0.cur_bin_idx, 1, "chain storage must win");
    assert_eq!(fresh.bin_totals.scaled_token0, 123);
    assert_eq!(fresh.provider, existing.provider);
    assert_eq!(fresh.stored_price_provider, existing.stored_price_provider);
    assert_eq!(fresh.provider_config_block, 200);
    assert_eq!(fresh.oracle_guards, existing.oracle_guards);
    assert_eq!(fresh.oracle_guard_block, 200);
    assert_eq!(fresh.oracle_readings[&feed()].timestamp_ms, 1_200);
    assert_eq!(
        fresh.oracle_readings[&B256::repeat_byte(0x55)].timestamp_ms,
        1_500
    );
    assert_eq!(fresh.target_block_time, 300);
    assert_eq!(fresh.last_block_number, Some(300));
    assert_eq!(fresh.last_slot, Some(25));
    assert_eq!(fresh.pair_sequence, U256::from(5u64));
    assert_eq!(fresh.venue_sequences[&venue_a], U256::from(4u64));
    assert_eq!(fresh.venue_sequences[&venue_b], U256::from(7u64));
    assert_eq!(fresh.last_synced_block, 150);
    assert_eq!(
        fresh
            .processed_head
            .as_ref()
            .unwrap()
            .load(Ordering::Relaxed),
        500
    );
}

#[test]
fn merge_realtime_does_not_roll_back_with_older_existing() {
    let mut fresh = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    fresh.provider = plain_provider_with_feed(B256::repeat_byte(0x44));
    fresh.provider_config_block = 200;
    fresh.oracle_guard_block = 200;
    fresh
        .oracle_guards
        .insert(B256::repeat_byte(0x44), MetricPriceGuard { min: 3, max: 4 });
    fresh.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            price_e8: 300,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_200,
        },
    );
    fresh.target_block_time = 300;
    fresh.last_block_number = Some(300);
    fresh.last_slot = Some(25);
    fresh.pair_sequence = U256::from(5u64);
    fresh.last_synced_block = 150;

    let mut older = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    older.provider = plain_provider();
    older.provider_config_block = 100;
    older
        .oracle_guards
        .insert(feed(), MetricPriceGuard { min: 1, max: 2 });
    older.oracle_guard_block = 100;
    older.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            price_e8: 100,
            spread0: 1,
            spread1: 2,
            timestamp_ms: 1_000,
        },
    );
    older.target_block_time = 100;
    older.last_block_number = Some(100);
    older.last_slot = Some(1);
    older.pair_sequence = U256::from(1u64);
    older.last_synced_block = 100;

    fresh.merge_realtime(&older);
    assert_eq!(fresh.provider_config_block, 200);
    assert_eq!(fresh.oracle_guard_block, 200);
    assert_eq!(fresh.oracle_guards[&B256::repeat_byte(0x44)].max, 4);
    assert_eq!(fresh.oracle_readings[&feed()].timestamp_ms, 1_200);
    assert_eq!(fresh.target_block_time, 300);
    assert_eq!(fresh.last_block_number, Some(300));
    assert_eq!(fresh.last_slot, Some(25));
    assert_eq!(fresh.pair_sequence, U256::from(5u64));
    assert_eq!(fresh.last_synced_block, 150);
}

#[test]
fn chain_freshness_advances_block_and_time_monotonically() {
    let mut pool = MetricPropPool::new(address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c"));
    assert!(advance_chain_freshness(&mut pool, 100, 1_000));
    assert_eq!(pool.last_block_number, Some(100));
    assert_eq!(pool.target_block_time, 1_000);
    assert!(!advance_chain_freshness(&mut pool, 99, 999));
    assert_eq!(pool.last_block_number, Some(100));
    assert_eq!(pool.target_block_time, 1_000);
    assert!(advance_chain_freshness(&mut pool, 101, 1_012));
    assert_eq!(pool.last_block_number, Some(101));
    assert_eq!(pool.target_block_time, 1_012);
}
