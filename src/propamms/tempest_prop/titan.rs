//! Tempest Titan v2 stateOverride application.
//!
//! The venue's `stateOverride` contains the shared PrioUpdateRegistry account;
//! the stateDiff has exactly base/base+1 for each quoted lane. This function
//! only replaces the lane state; it never overwrites the full pair set (Titan
//! sends only the currently active 3–4 pairs per snapshot).

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{
    decode_tempest_lane, tempest_block_time, tempest_lane_slot,
};
use super::TempestPropPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TempestTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    pub lanes_applied: usize,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
    pub slot: Option<u64>,
}

fn pair_position(venue: &TitanVenue, pool: &TempestPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token0 && p.token_2 == pool.token1)
            || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
    })
}

fn slot_plus_one(slot: B256) -> B256 {
    let v = U256::from_be_slice(slot.as_slice()) + U256::from(1u8);
    let mut out = [0u8; 32];
    out.copy_from_slice(&v.to_be_bytes::<32>());
    B256::from(out)
}

pub fn apply_titan_snapshot(
    pool: &mut TempestPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> TempestTitanApplyOutcome {
    let mut outcome = TempestTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };

    for venue in &snapshot.venues {
        if venue.quote_address != pool.venue {
            continue;
        }
        outcome.venue_updates += 1;
        let Some(pos) = pair_position(venue, pool) else {
            continue;
        };
        let sequence = venue.pair_sequences.get(pos).copied();
        if let Some(seq) = sequence {
            if seq <= pool.pair_sequence {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        let base = tempest_lane_slot(pool.venue, pool.lane_index);
        let Some(account) = venue.accounts.get(&pool.oracle) else {
            continue;
        };
        let Some(word0) = account.state_diff.get(&base).copied() else {
            continue;
        };
        let Some(word1) = account.state_diff.get(&slot_plus_one(base)).copied() else {
            continue;
        };
        let Some(lane) = decode_tempest_lane(word0, word1) else {
            outcome.malformed_rejected += 1;
            continue;
        };

        if let Some(slot) = venue.slot {
            let target_time = tempest_block_time(slot);
            if lane.update_timestamp < target_time.saturating_sub(3)
                || lane.update_timestamp > target_time.saturating_add(12)
            {
                outcome.stale_rejected += 1;
                continue;
            }
        }
        pool.mid_scaled = lane.mid_scaled;
        pool.num_bands = lane.num_bands;
        pool.bands = lane.bands;
        pool.lane_update_ts = lane.update_timestamp;
        pool.lane_slot = venue.slot;
        pool.lane_block = venue.block_number;
        // New block: laneFill from the previous block is stale, so start fresh.
        pool.lane_fill_block = venue.block_number;
        pool.lane_fill0 = U256::ZERO;
        pool.lane_fill1 = U256::ZERO;
        if let Some(seq) = sequence {
            pool.pair_sequence = seq;
        }
        outcome.lanes_applied += 1;
        outcome.affected_pools.push(pool.virtual_address);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_space::titan_stream::{TitanAccountOverride, TitanAssetPair};
    use std::collections::HashMap;
    use std::str::FromStr;

    const USDC: Address = alloy::primitives::address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const WETH: Address = alloy::primitives::address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    fn fixture() -> (TempestPropPool, TitanOverridesSnapshot) {
        let mut p = TempestPropPool::new(super::super::TEMPEST_VENUE_ADDRESS, USDC, WETH);
        let lane = U256::from(294_026_306_246_183_137_698_644_029u128);
        p.lane_index = lane;
        p.oracle = super::super::TEMPEST_ORACLE_ADDRESS;
        let base = tempest_lane_slot(p.venue, lane);
        let s0 = U256::from_str(
            "0x6b2cbe3f020000017a024f805a016e022114790164014632bf0f969d546c1082",
        ).unwrap();
        let s1 = U256::from_str(
            "0x000001da043c131801ce039c373001c20355650601ad02bd1513018e0283048f",
        ).unwrap();
        let mut state_diff = HashMap::new();
        state_diff.insert(base, s0);
        state_diff.insert(slot_plus_one(base), s1);
        let accounts = HashMap::from([(p.oracle, TitanAccountOverride {
            state_diff,
            ..Default::default()
        })]);
        let venue = TitanVenue {
            quote_address: p.venue,
            asset_pairs: vec![TitanAssetPair { token_1: USDC, token_2: WETH }],
            pair_sequences: vec![U256::from(294_026_306_246_183_137_698_644_029u128)],
            slot: Some(15_939_198),
            block_number: Some(26_698_504),
            accounts,
            ..Default::default()
        };
        let snapshot = TitanOverridesSnapshot {
            slot: Some(15_939_198),
            block_number: Some(26_698_504),
            venues: vec![venue],
            ..Default::default()
        };
        (p, snapshot)
    }

    #[test]
    fn applies_lane_and_is_idempotent_by_pair_sequence() {
        let (mut p, snap) = fixture();
        let out = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out.lanes_applied, 1);
        assert_eq!(p.lane_slot, Some(15_939_198));
        assert_eq!(p.lane_block, Some(26_698_504));
        assert_eq!(p.lane_update_ts, 1_798_094_399);
        assert_eq!(p.bands[0].limit, U256::from(46_005_110u64));
        let out2 = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out2.lanes_applied, 0);
        assert_eq!(out2.sequence_drops, 1);
    }
}
