//! Metric 本地 quote / swap 公共 API 回归（不依赖 RPC）。
//!
//! 用合成的 PriceProviderV1 + oracle reading + bins 构造池子，覆盖：
//! quote 可算、双向 exact-in、exact-out、连续 state-carrying swap、
//! pause/unsupported/缺 oracle 时的 fail-closed 行为。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::primitives::{address, Address, B256, U256};
use amms::core::amm::AutomatedMarketMaker;
use amms::propamms::metric_prop::{
        provider::{MetricPriceProvider, MetricPriceProviderModel, MetricPriceProviderV1Config},
        quote::quote_for_pool,
        reconcile::advance_target_block_time,
        swap::swap_exact_out_mut,
        types::{
            MetricBinState, MetricBinTotals, MetricOracleReading, MAX_POS_BIN,
            METRIC_COMPRESSED_ORACLE,
        },
        MetricPropPool,
    };

const POOL: Address = address!("0x2639728C2d03f382ef864CE8Af77A70A41956C6c");
const TOKEN0: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const TOKEN1: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const PROVIDER: Address = address!("0x00000000000000000000000000000000000000aA");
const INITIAL_BALANCE: u128 = 1_000_000_000_000_000_000;

fn feed() -> B256 {
    B256::repeat_byte(0x11)
}

fn synthetic_pool() -> MetricPropPool {
    let mut pool = MetricPropPool::new(POOL);
    pool.immutables.token0 = TOKEN0;
    pool.immutables.token1 = TOKEN1;
    pool.immutables.token0_scale_multiplier = U256::from(1u64);
    pool.immutables.token1_scale_multiplier = U256::from(1u64);
    pool.immutables.lowest_bin = -5;
    pool.immutables.highest_bin = 5;
    pool.slot0.cur_bin_idx = 0;
    pool.slot0.cur_pos_in_bin = MAX_POS_BIN;
    pool.slot0.cur_bin_dist_e6 = 0;
    pool.target_block_time = 1_000;
    pool.provider = MetricPriceProvider {
        address: PROVIDER,
        version: Some("1.1.0".into()),
        model: MetricPriceProviderModel::PriceProviderV1(MetricPriceProviderV1Config {
            offchain_oracle: METRIC_COMPRESSED_ORACLE,
            offchain_feed_id: feed(),
            max_time_delta: U256::from(60u64),
            margin_step: 0,
            confidence_param: U256::ZERO,
        }),
    };
    pool.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            // 2000e8 = token1/token0 价格 2000。
            price_e8: 200_000_000_000,
            spread0: 0,
            spread1: 0,
            timestamp_ms: 999_000,
        },
    );
    for idx in -5i16..=5 {
        pool.bin_states.insert(
            idx,
            MetricBinState {
                token0_balance_scaled: INITIAL_BALANCE,
                token1_balance_scaled: INITIAL_BALANCE,
                length_e6: 100,
                add_fee_buy_e6: 0,
                add_fee_sell_e6: 0,
            },
        );
    }
    pool.bin_totals = MetricBinTotals {
        scaled_token0: INITIAL_BALANCE * 11,
        scaled_token1: INITIAL_BALANCE * 11,
    };
    pool
}

fn amount() -> U256 {
    U256::from(1_000_000_000_000_000u128) // 1e15 token0
}

#[test]
fn quote_is_valid_and_bidirectional_exact_in_works_without_mutation() {
    let pool = synthetic_pool();
    let quote = quote_for_pool(&pool).expect("synthetic quote");
    assert!(quote.bid > 0);
    assert!(quote.bid < quote.ask, "quote bid/ask must not be inverted");
    assert!(quote.reference >= quote.bid && quote.reference <= quote.ask);

    let out01 = pool
        .simulate_swap(TOKEN0, TOKEN1, amount())
        .expect("token0->token1");
    let out10 = pool
        .simulate_swap(TOKEN1, TOKEN0, amount())
        .expect("token1->token0");
    assert!(out01 > U256::ZERO);
    assert!(out10 > U256::ZERO);
    // 价格约 2000 token1/token0：token0 进应得到明显更多的 token1，
    // 反向 token1 进则应得到更少的 token0。这个方向性断言专门防
    // `required_token1` 乘/除价格写反（曾导致反向输出暴涨几个数量级）。
    assert!(
        out01 > amount(),
        "token0->token1 must respect price 2000: in={} out={out01}",
        amount()
    );
    assert!(
        out10 < amount(),
        "token1->token0 must respect price 2000: in={} out={out10}",
        amount()
    );
    // 非 mutating 模拟不能改变池状态。
    assert_eq!(out01, pool.simulate_swap(TOKEN0, TOKEN1, amount()).unwrap());
    assert_eq!(pool.bin_totals.scaled_token0, INITIAL_BALANCE * 11);
    assert_eq!(pool.bin_totals.scaled_token1, INITIAL_BALANCE * 11);
}

#[test]
fn exact_out_returns_positive_input_and_round_trips() {
    let pool = synthetic_pool();
    let out_target = U256::from(1_000_000_000_000_000_000u128); // 1e18 token1
    let amount_in = pool
        .simulate_swap_exact_out(TOKEN0, TOKEN1, out_target)
        .expect("exact out amount in");
    assert!(amount_in > U256::ZERO);

    let actual_out = pool
        .simulate_swap(TOKEN0, TOKEN1, amount_in)
        .expect("exact in with exact-out input");
    assert!(
        actual_out >= out_target,
        "exact-out input must buy at least requested output: requested={out_target} actual={actual_out}"
    );

    let reverse_in = pool
        .simulate_swap_exact_out(TOKEN1, TOKEN0, U256::from(1_000_000_000_000_000u128))
        .expect("reverse exact out");
    assert!(reverse_in > U256::ZERO);
}

#[test]
fn sequential_mutating_swaps_carry_state_across_bins() {
    for zero_for_one in [true, false] {
        let (token_in, token_out) = if zero_for_one {
            (TOKEN0, TOKEN1)
        } else {
            (TOKEN1, TOKEN0)
        };
        // 价格 2000：token0 侧 1e15 能跨多个 bin；反向需要约 2e21 token1
        // 才能买入 1e18 token0，因此用更大的输入验证反向跨 bin。
        let swap_amount = if zero_for_one {
            amount()
        } else {
            U256::from(3_000_000_000_000_000_000_000u128)
        };
        let mut pool = synthetic_pool();
        let first = pool
            .simulate_swap_mut(token_in, token_out, swap_amount)
            .unwrap();
        let after_first = pool.clone();
        let second = pool
            .simulate_swap_mut(token_in, token_out, swap_amount)
            .unwrap();

        assert!(first > U256::ZERO);
        assert!(second > U256::ZERO);
        // 第二次状态与第一次之后的 snapshot 一致：不依赖“从原始池重新算”。
        assert_eq!(
            second,
            after_first
                .simulate_swap(token_in, token_out, swap_amount)
                .unwrap()
        );
        // 同方向同输入的后续成交价格更差，输出不应增加。
        assert!(second <= first, "zero_for_one={zero_for_one}");

        let changed_bins = pool
            .bin_states
            .values()
            .filter(|b| {
                if zero_for_one {
                    b.token1_balance_scaled < INITIAL_BALANCE
                } else {
                    b.token0_balance_scaled < INITIAL_BALANCE
                }
            })
            .count();
        assert!(
            changed_bins >= 2,
            "cross-bin swap must persist more than the final bin; zero_for_one={zero_for_one} changed={changed_bins}"
        );
        // 输出 token 从 binTotals 扣除。
        let (before_total, after_total) = if zero_for_one {
            (
                after_first.bin_totals.scaled_token1,
                pool.bin_totals.scaled_token1,
            )
        } else {
            (
                after_first.bin_totals.scaled_token0,
                pool.bin_totals.scaled_token0,
            )
        };
        assert_eq!(after_total, before_total - second.to::<u128>());
    }
}

#[test]
fn paused_or_unsupported_pools_fail_closed() {
    let mut paused = synthetic_pool();
    paused.slot0.pause_level = 1;
    assert!(quote_for_pool(&paused).is_err());
    assert!(paused.simulate_swap(TOKEN0, TOKEN1, amount()).is_err());

    let mut unsupported = synthetic_pool();
    unsupported.provider.model =
        MetricPriceProviderModel::Unsupported(amms::propamms::metric_prop::MetricUnsupportedProvider {
            reason: "test".into(),
        });
    assert!(quote_for_pool(&unsupported).is_err());
    assert!(unsupported.simulate_swap(TOKEN0, TOKEN1, amount()).is_err());

    let mut missing_oracle = synthetic_pool();
    missing_oracle.oracle_readings = HashMap::new();
    assert!(quote_for_pool(&missing_oracle).is_err());
    assert!(missing_oracle
        .simulate_swap(TOKEN0, TOKEN1, amount())
        .is_err());
}

#[test]
fn advancing_canonical_time_rejects_stale_oracle_reading() {
    let mut pool = synthetic_pool();
    assert!(quote_for_pool(&pool).is_ok());
    // reading ts=999s, target=1000s, maxTimeDelta=60s；推进到 1060s 后过期。
    assert!(advance_target_block_time(&mut pool, 1_060));
    assert!(quote_for_pool(&pool).is_err());
    assert!(pool.simulate_swap(TOKEN0, TOKEN1, amount()).is_err());
}

#[test]
fn processed_head_and_wall_clock_gate_stale_snapshots() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_secs();
    let mut pool = synthetic_pool();
    pool.target_block_time = now;
    pool.last_block_number = Some(100);
    let reading = *pool.oracle_readings.get(&feed()).unwrap();
    pool.oracle_readings.insert(
        feed(),
        MetricOracleReading {
            timestamp_ms: now.saturating_sub(1) * 1_000,
            ..reading
        },
    );
    let head = Arc::new(AtomicU64::new(100));
    pool.attach_processed_head(head.clone());

    // 目标块尚未被 processed head 越过，且墙钟在目标块 +12s 内：可报价。
    assert!(pool.quote_is_fresh_at(now));
    assert!(quote_for_pool(&pool).is_ok());

    // processed head 已推进到目标块之后：即使墙钟尚新也拒绝。
    head.store(101, Ordering::Relaxed);
    assert!(!pool.quote_is_fresh_at(now));
    assert!(quote_for_pool(&pool).is_err());

    // head 未动，但旧快照已超过一个 slot：墙钟兜底拒绝。
    head.store(100, Ordering::Relaxed);
    assert!(pool.quote_is_fresh_at(now + 12));
    assert!(!pool.quote_is_fresh_at(now + 13));

    // 独立回放/诊断（未绑定 processed head）不做外层实时 gate。
    let mut standalone = synthetic_pool();
    standalone.target_block_time = 1_000;
    standalone.last_block_number = Some(1);
    assert!(standalone.quote_is_fresh_at(999_999));
}

#[test]
fn calculate_price_uses_whole_token_reference_without_decimal_scaling() {
    let mut pool = synthetic_pool();
    pool.decimals0 = 18;
    pool.decimals1 = 6;
    let p = pool.calculate_price(TOKEN0, TOKEN1).unwrap();
    assert!(
        (p - 2000.0).abs() < 1e-6,
        "WETH/USDC-like reference must be ~2000, got {p}"
    );
    let inv = pool.calculate_price(TOKEN1, TOKEN0).unwrap();
    assert!((inv - 0.0005).abs() < 1e-10, "inverse price got {inv}");
}

#[test]
fn quote_handles_oversized_margin_and_confidence_without_panicking() {
    let mut pool = synthetic_pool();
    if let MetricPriceProviderModel::PriceProviderV1(c) = &mut pool.provider.model {
        c.margin_step = 1_000_000_000_000_000_001;
    }
    let msg = quote_for_pool(&pool).unwrap_err().to_string();
    assert!(msg.contains("marginStep"), "unexpected error: {msg}");

    if let MetricPriceProviderModel::PriceProviderV1(c) = &mut pool.provider.model {
        c.margin_step = i128::MIN;
    }
    let msg = quote_for_pool(&pool).unwrap_err().to_string();
    assert!(msg.contains("marginStep"), "unexpected error: {msg}");

    if let MetricPriceProviderModel::PriceProviderV1(c) = &mut pool.provider.model {
        c.margin_step = 0;
        c.confidence_param = U256::MAX;
    }
    pool.oracle_readings.get_mut(&feed()).unwrap().spread0 = 1;
    let msg = quote_for_pool(&pool).unwrap_err().to_string();
    assert!(
        msg.contains("overflow"),
        "confidence overflow must fail closed, got: {msg}"
    );
}

#[test]
fn exact_out_clamps_before_scaled_u128_limit() {
    let mut pool = synthetic_pool();
    pool.immutables.token1_scale_multiplier = U256::from(1_000_000_000_000u64);
    let requested = U256::from(1_000_000_000_000_000_000_000_000_000_000u128); // 1e30 raw token1
    let mut copy = pool.clone();
    let res = swap_exact_out_mut(&mut copy, TOKEN0, TOKEN1, requested)
        .expect("oversized exact-out must clamp to available output, not error");
    assert!(res.amount_in_effective > U256::ZERO);
    assert!(res.amount_out > U256::ZERO);
    assert!(
        res.amount_out < requested,
        "partial fill must return actual output, not requested"
    );
}
