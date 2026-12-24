//! Stelaxis 的 Titan v2 stateOverride 应用器。
//!
//! 当前 venue（`quoteAddress = 0x77047…`）的 stateDiff 只改
//! `PrioUpdateRegistry`：5 条 lane × 2 个 slot = 10 个槽。
//! 注意 Titan `assetPairs` 的顺序**不保证**等于 pair index/laneIndex
//! （实测 [0,1,4,3,2]），所以：
//! - `pairSequences` 用 assetPairs 里的命中位置；
//! - storage slot 用 pool 的 `lane_index`。

use alloy::primitives::{Address, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{
    decode_stelaxis_lane, stelaxis_block_time, stelaxis_lane_slot, StelaxisLevel,
    STELAXIS_LEVELS_PER_SIDE,
};
use super::StelaxisPropPool;

/// 单次快照应用到单池的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StelaxisTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    /// 实际应用的 lane 数（0 或 1）
    pub lanes_applied: usize,
    pub slot: Option<u64>,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
}

fn pair_position(venue: &TitanVenue, pool: &StelaxisPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token0 && p.token_2 == pool.token1)
            || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
    })
}

fn slot_plus_one(slot: alloy::primitives::B256) -> alloy::primitives::B256 {
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    alloy::primitives::B256::from(out)
}

fn same_lane(
    pool: &StelaxisPropPool,
    anchor: u64,
    block_tag: u64,
    update_timestamp: u64,
    sell: &[StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
    buy: &[StelaxisLevel; STELAXIS_LEVELS_PER_SIDE],
    slot: Option<u64>,
) -> bool {
    pool.anchor == anchor
        && pool.block_tag == block_tag
        && pool.update_timestamp == update_timestamp
        && pool.sell_levels == *sell
        && pool.buy_levels == *buy
        && pool.quote_slot == slot
}

/// 将 Titan v2 overrides 快照应用到单个 Stelaxis pool。
pub fn apply_titan_snapshot(
    pool: &mut StelaxisPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> StelaxisTitanApplyOutcome {
    let mut outcome = StelaxisTitanApplyOutcome {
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

        let base = stelaxis_lane_slot(pool.oracle, pool.lane_index as u64);
        let Some(registry_account) = venue.accounts.get(&pool.registry) else {
            continue;
        };
        let Some(word0) = registry_account.state_diff.get(&base).copied() else {
            continue;
        };
        let Some(word1) = registry_account
            .state_diff
            .get(&slot_plus_one(base))
            .copied()
        else {
            continue;
        };
        let Some(lane) = decode_stelaxis_lane(word0, word1) else {
            outcome.malformed_rejected += 1;
            continue;
        };

        // Titan 报的 slot/blockNumber 必须与 lane 自带的字段一致。
        if let Some(slot) = venue.slot {
            if lane.update_timestamp != stelaxis_block_time(slot) {
                outcome.stale_rejected += 1;
                continue;
            }
        }
        if let Some(block_number) = venue.block_number {
            if (lane.block_tag & 0xffff_ffff) != block_number {
                outcome.stale_rejected += 1;
                continue;
            }
        }

        let changed = !same_lane(
            pool,
            lane.anchor,
            lane.block_tag,
            lane.update_timestamp,
            &lane.sell_levels,
            &lane.buy_levels,
            venue.slot,
        );

        pool.anchor = lane.anchor;
        pool.block_tag = lane.block_tag;
        pool.update_timestamp = lane.update_timestamp;
        pool.sell_levels = lane.sell_levels;
        pool.buy_levels = lane.buy_levels;
        pool.quote_slot = venue.slot;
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
    use crate::state_space::titan_stream::TitanOverridesSnapshot;
    use alloy::primitives::{address, b256};
    use serde_json::json;

    #[test]
    fn applies_real_snapshot_and_guards_sequence() {
        let payload = json!({
            "venues": [
                {
                    "maker": "Stelaxis",
                    "quoteAddress": "0x77047af6cd8f7f84d96a020a2833d24916b75fde",
                    "pricedAddresses": ["0x77047af6cd8f7f84d96a020a2833d24916b75fde"],
                    "assetPairs": [
                        {"token_1": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "token_2": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"},
                        {"token_1": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "token_2": "0xdac17f958d2ee523a2206206994597c13d831ec7"},
                        {"token_1": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "token_2": "0xdac17f958d2ee523a2206206994597c13d831ec7"},
                        {"token_1": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", "token_2": "0xdac17f958d2ee523a2206206994597c13d831ec7"},
                        {"token_1": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", "token_2": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"}
                    ],
                    "pairSequences": ["1", "1", "1", "1", "1"],
                    "slot": 15932391u64,
                    "blockNumber": 26691752u64,
                    "stateOverride": {
                        "0xda7afeed021eafc1c1af9c362de477dad0396b81": {
                            "stateDiff": {
                                "0x464a04b53fba526568c83d545f707970d8cdb5a3d94aa5b4b0974a82778c23cb":
                                    "0x6b2b7f2b02000000000000000000000000000001019748a8000000000002546c",
                                "0x464a04b53fba526568c83d545f707970d8cdb5a3d94aa5b4b0974a82778c23cc":
                                    "0x04428f06aa3c07551e08128f00000004310606a189094a3c09f51e0b628f0000"
                            }
                        }
                    }
                }
            ]
        });
        let snapshot = TitanOverridesSnapshot::parse(&payload).unwrap();
        let mut p = StelaxisPropPool::new_with_lane(
            address!("0x77047af6cd8f7f84d96a020a2833d24916b75fde"),
            address!("0x07F04d0346A8B8584d4C35D88b4AF42de34D8e71"),
            address!("0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81"),
            0,
            address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
            address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
            0,
        );
        let o = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(o.lanes_applied, 1);
        assert_eq!(p.anchor, 152684);
        assert_eq!(p.quote_slot, Some(15932391));
        let p2 = p.clone();
        let o2 = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(o2.sequence_drops, 1);
        assert!(o2.affected_pools.is_empty());
        assert_eq!(p.anchor, p2.anchor);
    }
}
