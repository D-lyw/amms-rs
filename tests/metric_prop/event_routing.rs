//! Metric 池事件经过 `StateSpace::sync` 的接线验证。
//!
//! Metric 的所有池事件都应被 StateSpace 直连命中（state key == pool 地址），
//! 返回受影响池 + `needs_resync`，由通用 Resync 路径整池重读；未知 topic 或
//! 非本池地址不得误触发 Resync。

use alloy::primitives::{address, keccak256, Address, LogData, B256};
use alloy::rpc::types::eth::Log;
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::AMM,
    factory::AutomatedMarketMakerFactory,
};
use amms::propamms::metric_prop::{
            factory::MetricPropFactory,
            types::{
                METRIC_ASYMMETRY_UPDATED_EVENT, METRIC_BIN_FEES_UPDATED_EVENT,
                METRIC_BIN_SWAPPED_EVENT, METRIC_LIQUIDITY_ADDED_EVENT,
                METRIC_LIQUIDITY_REMOVED_EVENT, METRIC_NOTIONAL_FEE_UPDATED_EVENT,
                METRIC_PAUSE_LEVEL_UPDATED_EVENT, METRIC_POOL_CREATED_EVENT,
                METRIC_PRICE_PROVIDER_UPDATED_EVENT, METRIC_SPREAD_FEE_UPDATED_EVENT,
                METRIC_SWAP_EVENT,
            },
            MetricPropPool,
        };
use amms::state_space::StateSpace;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const POOL: Address = address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c");

fn metric_log(pool: Address, topic0: B256, block: u64) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address: pool,
            data: LogData::new_unchecked(vec![topic0], Vec::new().into()),
        },
        block_number: Some(block),
        block_timestamp: Some(1_798_453_643),
        log_index: Some(0),
        transaction_index: Some(0),
        ..Default::default()
    }
}

fn all_sync_topics() -> Vec<B256> {
    vec![
        METRIC_SWAP_EVENT,
        METRIC_BIN_SWAPPED_EVENT,
        METRIC_LIQUIDITY_ADDED_EVENT,
        METRIC_LIQUIDITY_REMOVED_EVENT,
        METRIC_SPREAD_FEE_UPDATED_EVENT,
        METRIC_NOTIONAL_FEE_UPDATED_EVENT,
        METRIC_PAUSE_LEVEL_UPDATED_EVENT,
        METRIC_PRICE_PROVIDER_UPDATED_EVENT,
        METRIC_BIN_FEES_UPDATED_EVENT,
        METRIC_ASYMMETRY_UPDATED_EVENT,
    ]
}

fn state_with_pool() -> StateSpace {
    let mut state = StateSpace::default();
    state.insert_amm(AMM::MetricPropPool(MetricPropPool::new(POOL)));
    state
}

#[test]
fn sync_events_and_factory_pool_events_match() {
    let pool = MetricPropPool::new(POOL);
    let topics = pool.sync_events();
    assert_eq!(topics, all_sync_topics());
    assert_eq!(topics.len(), 10);
    assert_eq!(
        topics
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        10,
        "event topics must be unique"
    );

    let factory = MetricPropFactory::default();
    assert_eq!(factory.pool_events(), topics);
    assert_eq!(factory.pool_creation_event(), METRIC_POOL_CREATED_EVENT);
}

#[test]
fn pool_event_topics_match_canonical_signatures() {
    let cases = [
        (
            "Swap(address,address,uint256,uint256,uint256)",
            METRIC_SWAP_EVENT,
        ),
        (
            "BinSwapped(int256,uint256,uint256)",
            METRIC_BIN_SWAPPED_EVENT,
        ),
        (
            "LiquidityAdded(address,uint80,int256[],(int256,int256)[],uint256[])",
            METRIC_LIQUIDITY_ADDED_EVENT,
        ),
        (
            "LiquidityRemoved(address,uint80,int256[],(int256,int256)[],uint256[])",
            METRIC_LIQUIDITY_REMOVED_EVENT,
        ),
        ("SpreadFeeUpdated(uint24)", METRIC_SPREAD_FEE_UPDATED_EVENT),
        (
            "NotionalFeeUpdated(uint24)",
            METRIC_NOTIONAL_FEE_UPDATED_EVENT,
        ),
        (
            "PauseLevelUpdated(uint8,uint8)",
            METRIC_PAUSE_LEVEL_UPDATED_EVENT,
        ),
        (
            "PriceProviderUpdated(address)",
            METRIC_PRICE_PROVIDER_UPDATED_EVENT,
        ),
        (
            "BinAdditionalFeesUpdated(int16,uint16,uint16)",
            METRIC_BIN_FEES_UPDATED_EVENT,
        ),
        (
            "BidAskRefAsymmetryUpdated(uint16)",
            METRIC_ASYMMETRY_UPDATED_EVENT,
        ),
    ];
    for (signature, topic) in cases {
        assert_eq!(
            keccak256(signature.as_bytes()),
            topic,
            "topic constant mismatch for {signature}"
        );
    }
}

#[test]
fn every_metric_pool_event_triggers_state_space_resync() {
    for (i, topic) in all_sync_topics().into_iter().enumerate() {
        let mut state = state_with_pool();
        let block = 26_728_000 + i as u64;
        let (affected, needs_resync, needs_async) =
            state.sync(&[metric_log(POOL, topic, block)]).unwrap();

        assert_eq!(affected, vec![POOL], "topic {topic:#x} not affected");
        assert_eq!(
            needs_resync,
            vec![POOL],
            "topic {topic:#x} must enqueue whole-pool Resync"
        );
        assert!(needs_async.is_empty());

        let AMM::MetricPropPool(pool) = state.get(&POOL).unwrap() else {
            unreachable!()
        };
        assert_eq!(pool.last_synced_block, block);
    }
}

#[test]
fn unknown_topic_from_pool_is_affected_but_not_resynced() {
    let mut state = state_with_pool();
    let unknown = B256::repeat_byte(0xab);
    let (affected, needs_resync, needs_async) = state
        .sync(&[metric_log(POOL, unknown, 26_728_100)])
        .unwrap();
    assert_eq!(affected, vec![POOL]);
    assert!(needs_resync.is_empty());
    assert!(needs_async.is_empty());
}

#[test]
fn event_from_another_address_does_not_route_to_metric_pool() {
    let mut state = state_with_pool();
    let other = address!("0x000000000000000000000000000000000000dEaD");
    let (affected, needs_resync, needs_async) = state
        .sync(&[metric_log(other, METRIC_SWAP_EVENT, 26_728_101)])
        .unwrap();
    assert!(affected.is_empty());
    assert!(needs_resync.is_empty());
    assert!(needs_async.is_empty());

    let AMM::MetricPropPool(pool) = state.get(&POOL).unwrap() else {
        unreachable!()
    };
    assert_eq!(pool.last_synced_block, 0);
}

#[test]
fn state_space_attaches_processed_head_to_metric_pool() {
    let mut state = state_with_pool();
    {
        let AMM::MetricPropPool(pool) = state.get(&POOL).unwrap() else {
            unreachable!()
        };
        assert!(
            pool.processed_head.is_some(),
            "StateSpace::insert_amm must bind Metric processed_head"
        );
    }
    let head = Arc::new(AtomicU64::new(26_728_000));
    state.attach_fermi_processed_head(head.clone());
    let AMM::MetricPropPool(pool) = state.get(&POOL).unwrap() else {
        unreachable!()
    };
    assert_eq!(
        pool.processed_head
            .as_ref()
            .unwrap()
            .load(Ordering::Relaxed),
        26_728_000
    );
}
