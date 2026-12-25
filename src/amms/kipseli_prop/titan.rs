//! Kipseli Titan v2 stateOverride application.
//!
//! Kipseli's lane lives at the shared PrioUpdateRegistry account. Titan sends
//! only the two lane slots (`base`, `base+1`); all pools sharing the lane read
//! their own 64-bit chunk from slot1. The snapshot may contain only currently
//! active pairs, so absence never means inactive.

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{decode_kipseli_lane, kipseli_block_time, kipseli_lane_slot};
use super::KipseliPropPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KipseliTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    pub lanes_applied: usize,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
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
        let Some(lane) = decode_kipseli_lane(word0, word1, usize::from(pool.chunk_index)) else {
            outcome.malformed_rejected += 1;
            continue;
        };

        // PUR MAX_UPDATE_AGE=MAX_UPDATE_LEAD_TIME=0: exact slot time only.
        let Some(slot) = venue.slot.or(snapshot.slot) else {
            continue;
        };
        let target_time = kipseli_block_time(slot);
        if lane.update_timestamp != target_time {
            outcome.stale_rejected += 1;
            continue;
        }

        pool.price_q25 = U256::from(lane.chunk.q25);
        pool.spread = lane.chunk.spread;
        pool.lane_update_ts = lane.update_timestamp;
        pool.lane_slot = Some(slot);
        pool.lane_block = venue.block_number;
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
}
