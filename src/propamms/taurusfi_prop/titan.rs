//! TaurusFi 的 Titan v2 stateOverride 应用器。
//!
//! stateDiff 只在共享 PrioUpdateRegistry：每个 pair 一个 lane word，key 是
//! `taurusfi_lane_slot(venue, base, quote)`（getPool 方向）。Titan 的
//! `assetPairs` 是排序/服务端顺序，**不能**按数组下标取 lane；必须按
//! token 地址匹配。`pairSequences[i]` 用命中的下标做单调守卫。
//!
//! snapshot 的 `blockNumber` 是 next block；
//! `headerTs == 1606824023 + 12*slot` 是新鲜度的第一道校验，`quote_block ==
//! processed_head + 1` 由 pool 的 gate 再校验。

use alloy::primitives::Address;

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{decode_taurusfi_lane, taurusfi_block_time, taurusfi_lane_slot};
use super::TaurusFiPropPool;

/// 单次快照应用到单池的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaurusFiTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    /// 实际写入的 lane 数（0 或 1）。
    pub lanes_applied: usize,
    pub slot: Option<u64>,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
}

fn pair_position(venue: &TitanVenue, pool: &TaurusFiPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token_base && p.token_2 == pool.token_quote)
            || (p.token_1 == pool.token_quote && p.token_2 == pool.token_base)
    })
}

fn same_lane(pool: &TaurusFiPropPool, lane: &super::types::TaurusFiLaneState) -> bool {
    pool.word == lane.word
        && pool.word_header_ts == lane.header_ts
        && pool.buy8 == lane.buy8
        && pool.sell8 == lane.sell8
        && pool.step == lane.step
        && pool.ts_ms == lane.ts_ms
        && pool.up == lane.up
        && pool.down == lane.down
        && pool.mid == lane.mid
}

/// 将 Titan v2 overrides 快照应用到单个 TaurusFi pool。
pub fn apply_titan_snapshot(
    pool: &mut TaurusFiPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> TaurusFiTitanApplyOutcome {
    let mut outcome = TaurusFiTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };

    for venue in &snapshot.venues {
        if venue.quote_address != pool.venue {
            continue;
        }
        outcome.venue_updates += 1;

        let Some(pair_pos) = pair_position(venue, pool) else {
            continue;
        };
        let sequence = venue.pair_sequences.get(pair_pos).copied();
        if let Some(seq) = sequence {
            if seq <= pool.pair_sequence {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        let slot_key = taurusfi_lane_slot(pool.venue, pool.token_base, pool.token_quote);
        let Some(registry_account) = venue.accounts.get(&pool.registry) else {
            continue;
        };
        let Some(word) = registry_account.state_diff.get(&slot_key).copied() else {
            continue;
        };
        let Some(lane) = decode_taurusfi_lane(word) else {
            outcome.malformed_rejected += 1;
            continue;
        };

        // headerTs 必须与 Titan slot 的目标块时间一致；slot 缺失则不能证明。
        let Some(slot) = venue.slot else {
            outcome.stale_rejected += 1;
            continue;
        };
        if lane.header_ts != taurusfi_block_time(slot) {
            outcome.stale_rejected += 1;
            continue;
        }
        let Some(block_number) = venue.block_number else {
            outcome.stale_rejected += 1;
            continue;
        };

        let changed = !same_lane(pool, &lane)
            || pool.quote_slot != Some(slot)
            || pool.quote_block != Some(block_number);
        pool.apply_lane_state(&lane, Some(slot), Some(block_number));
        if let Some(seq) = sequence {
            pool.pair_sequence = seq;
        }

        if changed {
            outcome.lanes_applied += 1;
            outcome.affected_pools.push(pool.virtual_address);
        }
        break;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::taurusfi_prop::types::{
        encode_taurusfi_lane, TaurusFiLaneState, TAURUSFI_REGISTRY_ADDRESS, TAURUSFI_VENUE_ADDRESS,
    };
    use crate::propamms::taurusfi_prop::TaurusFiPropPool;
    use crate::state_space::titan_stream::TitanOverridesSnapshot;
    use alloy::primitives::{address, U256};
    use serde_json::json;

    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

    fn make_snapshot(block: u64, slot: u64, sequence: &str) -> TitanOverridesSnapshot {
        let lane = TaurusFiLaneState {
            header_ts: taurusfi_block_time(slot),
            buy8: 190,
            sell8: 204,
            step: 315,
            ts_ms: 1_798_252_655_006,
            up: 394,
            down: 157,
            mid: 1_574_767,
            word: U256::ZERO,
        };
        let word = encode_taurusfi_lane(&lane);
        let slot_key = taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        let payload = json!({
            "venues": [{
                "maker": "TaurusFi",
                "quoteAddress": TAURUSFI_VENUE_ADDRESS.to_string(),
                "assetPairs": [
                    {"token_1": USDC.to_string(), "token_2": WETH.to_string()},
                    {"token_1": WETH.to_string(), "token_2": USDC.to_string()}
                ],
                "pairSequences": ["1", sequence],
                "slot": slot,
                "blockNumber": block,
                "stateOverride": {
                    TAURUSFI_REGISTRY_ADDRESS.to_string(): {
                        "stateDiff": { slot_key.to_string(): format!("{:#x}", word) }
                    }
                }
            }]
        });
        TitanOverridesSnapshot::parse(&payload).unwrap()
    }

    #[test]
    fn applies_real_lane_despite_unordered_pairs_and_guards_sequence() {
        let slot = 15_955_325u64;
        let block = 26714510u64;
        let mut pool = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        let snapshot = make_snapshot(block, slot, "1");
        let out = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(out.lanes_applied, 1);
        assert_eq!(out.sequence_drops, 0);
        assert_eq!(pool.buy8, 190);
        assert_eq!(pool.sell8, 204);
        assert_eq!(pool.step, 315);
        assert_eq!(pool.quote_slot, Some(slot));
        assert_eq!(pool.quote_block, Some(block));
        assert_eq!(pool.word_header_ts, taurusfi_block_time(slot));
        assert_eq!(out.affected_pools, vec![pool.virtual_address]);

        let out2 = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(out2.sequence_drops, 1);
        assert!(out2.affected_pools.is_empty());
    }

    #[test]
    fn rejects_stale_header_and_accepts_next_sequence() {
        let slot = 15_955_325u64;
        let mut pool = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        // A wrong headerTs (slot-1 time) must be rejected.
        let wrong = make_snapshot(26714510, slot, "1");
        let mut wrong = wrong;
        let lane = TaurusFiLaneState {
            header_ts: taurusfi_block_time(slot - 1),
            ..decode_taurusfi_lane(
                *wrong.venues[0]
                    .accounts
                    .get(&TAURUSFI_REGISTRY_ADDRESS)
                    .unwrap()
                    .state_diff
                    .values()
                    .next()
                    .unwrap(),
            )
            .unwrap()
        };
        let w = encode_taurusfi_lane(&lane);
        let key = taurusfi_lane_slot(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        wrong.venues[0]
            .accounts
            .get_mut(&TAURUSFI_REGISTRY_ADDRESS)
            .unwrap()
            .state_diff
            .insert(key, w);
        let o = apply_titan_snapshot(&mut pool, &wrong);
        assert_eq!(o.stale_rejected, 1);
        assert_eq!(o.lanes_applied, 0);

        let o = apply_titan_snapshot(&mut pool, &make_snapshot(26714510, slot, "2"));
        assert_eq!(o.lanes_applied, 1);
    }
}
