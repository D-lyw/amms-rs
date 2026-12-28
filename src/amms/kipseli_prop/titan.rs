//! Kipseli Titan v2 stateOverride application.
//!
//! Kipseli's lane lives at the shared PrioUpdateRegistry account. Titan sends
//! only the two lane slots (`base`, `base+1`); all pools sharing the lane read
//! their own 64-bit chunk from slot1. The snapshot may contain only currently
//! active pairs, so absence never means inactive.

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{
    decode_kipseli_lane_status, kipseli_block_time, kipseli_lane_slot, KipseliLaneDecode,
};
use super::KipseliPropPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KipseliTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    pub lanes_applied: usize,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
    /// Valid q25 == 0 lane: pair inactive/quotes zero (not malformed).
    pub inactive_rejected: usize,
    pub slot: Option<u64>,
}

fn pair_position(venue: &TitanVenue, pool: &KipseliPropPool) -> Option<usize> {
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
    pool: &mut KipseliPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> KipseliTitanApplyOutcome {
    let mut outcome = KipseliTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };

    for venue in &snapshot.venues {
        if venue.quote_address != pool.quote_engine {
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

        let base = kipseli_lane_slot(pool.quote_engine, U256::ZERO);
        // Titan's stateOverride account is the shared PrioUpdateRegistry, not
        // quoteEngine: quoteEngine is only the lane namespace target.
        let Some(account) = venue.accounts.get(&pool.oracle) else {
            continue;
        };
        let Some(word0) = account.state_diff.get(&base).copied() else {
            continue;
        };
        let Some(word1) = account.state_diff.get(&slot_plus_one(base)).copied() else {
            continue;
        };
        let lane = match decode_kipseli_lane_status(word0, word1, usize::from(pool.chunk_index)) {
            KipseliLaneDecode::Active(lane) => Some(lane),
            KipseliLaneDecode::Inactive => None,
            KipseliLaneDecode::Unsupported => {
                outcome.malformed_rejected += 1;
                continue;
            }
        };

        // PUR MAX_UPDATE_AGE=MAX_UPDATE_LEAD_TIME=0: exact slot time only.
        let Some(slot) = venue.slot.or(snapshot.slot) else {
            continue;
        };
        let target_time = kipseli_block_time(slot);
        let update_timestamp = match &lane {
            Some(lane) => lane.update_timestamp,
            None => {
                // q25 == 0: still a real lane state, but only if its timestamp
                // is the target slot; keep the pool explicitly non-quotable.
                (word0 >> 224usize).to::<u64>()
            }
        };
        if update_timestamp != target_time {
            outcome.stale_rejected += 1;
            continue;
        }

        match lane {
            Some(lane) => {
                pool.price_q25 = U256::from(lane.chunk.q25);
                pool.spread = lane.chunk.spread;
                outcome.lanes_applied += 1;
            }
            None => {
                // Inactive: clear the price so lane_is_fresh() rejects while
                // keeping the slot/pair_sequence identity current.
                pool.price_q25 = U256::ZERO;
                pool.spread = 0;
                outcome.inactive_rejected += 1;
            }
        }
        pool.lane_update_ts = update_timestamp;
        pool.lane_slot = Some(slot);
        pool.lane_block = venue.block_number;
        if let Some(seq) = sequence {
            pool.pair_sequence = seq;
        }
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

    use alloy::primitives::address;

    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");

    fn fixture() -> (KipseliPropPool, TitanOverridesSnapshot) {
        let mut p = KipseliPropPool::new(super::super::KIPSELI_VENUE_ADDRESS, USDC, WETH);
        p.chunk_index = 0;
        let base = kipseli_lane_slot(p.quote_engine, U256::ZERO);
        let s0 =
            U256::from_str("0x6b2d072f020000000000000000000000000000000000000200000b72973c6191")
                .unwrap();
        let s1 =
            U256::from_str("0x0020017905391d6c0024000001ff8c170034017906ad4928001c000c31176e8a")
                .unwrap();
        let mut state_diff = HashMap::new();
        state_diff.insert(base, s0);
        state_diff.insert(slot_plus_one(base), s1);
        let accounts = HashMap::from([(
            p.oracle,
            TitanAccountOverride {
                state_diff,
                ..Default::default()
            },
        )]);
        let venue = TitanVenue {
            quote_address: p.quote_engine,
            asset_pairs: vec![TitanAssetPair {
                token_1: WETH,
                token_2: USDC,
            }],
            pair_sequences: vec![U256::from(42u8)],
            slot: Some(15_940_754),
            block_number: Some(26_700_050),
            accounts,
            ..Default::default()
        };
        let snapshot = TitanOverridesSnapshot {
            slot: Some(15_940_754),
            block_number: Some(26_700_050),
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
        assert_eq!(out.stale_rejected, 0);
        assert_eq!(p.spread, 7);
        assert_eq!(p.lane_slot, Some(15_940_754));
        assert_eq!(p.lane_block, Some(26_700_050));
        assert!(out.affected_pools.contains(&p.virtual_address));
        let out2 = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out2.lanes_applied, 0);
        assert_eq!(out2.sequence_drops, 1);
    }

    #[test]
    fn wrong_timestamp_is_rejected_without_overwriting() {
        let (mut p, mut snap) = fixture();
        snap.venues[0].slot = Some(15_940_755);
        let out = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out.lanes_applied, 0);
        assert_eq!(out.stale_rejected, 1);
        assert_eq!(p.lane_slot, None);
    }

    #[test]
    fn snapshot_missing_pair_does_not_touch_pool() {
        let (mut p, mut snap) = fixture();
        snap.venues[0].asset_pairs.clear();
        let out = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out.venue_updates, 1);
        assert_eq!(out.lanes_applied, 0);
        assert_eq!(p.lane_slot, None);
    }

    #[test]
    fn zero_q25_lane_is_counted_inactive_not_malformed() {
        let (mut p, mut snap) = fixture();
        let base = kipseli_lane_slot(p.quote_engine, U256::ZERO);
        let account = snap.venues[0].accounts.get_mut(&p.oracle).unwrap();
        account.state_diff.insert(slot_plus_one(base), U256::ZERO);
        let out = apply_titan_snapshot(&mut p, &snap);
        assert_eq!(out.inactive_rejected, 1);
        assert_eq!(out.malformed_rejected, 0);
        assert_eq!(out.lanes_applied, 0);
        assert_eq!(p.price_q25, U256::ZERO);
        assert_eq!(p.lane_block, Some(26_700_050));
        assert_eq!(p.lane_slot, Some(15_940_754));
        assert_eq!(p.pair_sequence, U256::from(42u8));
        assert!(!p.lane_is_fresh());
    }
}
