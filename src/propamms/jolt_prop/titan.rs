//! Apply Titan v2 stateOverride snapshots to a Jolt pool.
//!
//! Jolt's Titan venue carries one `stateOverride[registry].stateDiff[laneBase]`
//! word per pair.  The lane word is `updateTimestamp | numSlots | slot0`.

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{decode_jolt_lane_word, jolt_block_time, jolt_lane_base, JOLT_REGISTRY_ADDRESS};
use super::JoltPropPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoltTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    pub quotes_applied: usize,
    pub quotes_cleared: usize,
    pub slot: Option<u64>,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
}

fn pair_position(venue: &TitanVenue, pool: &JoltPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token0 && p.token_2 == pool.token1)
            || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
    })
}

/// Drop a stale quote identity when the snapshot for the target block does
/// not carry this pair's lane.
///
/// Jolt's venue only quotes pairs whose lane `updateTimestamp` equals the
/// target slot; Titan sends exactly those lanes.  A lane missing from the
/// snapshot therefore means the pair is **not quotable** for the target block
/// (the chain lane is stale and `quote` reverts `Inactive`), even if the venue
/// still lists the pair in `asset_pairs`.  Keeping the previous block's
/// `slot0` + `quote_slot/quote_block` would let the pool hand out a
/// fresh-looking quote built on stale state.
fn clear_absent_lane_quote(
    pool: &mut JoltPropPool,
    snapshot_block: Option<u64>,
    outcome: &mut JoltTitanApplyOutcome,
) -> bool {
    if pool.quote_slot.is_none() && pool.quote_block.is_none() {
        return false;
    }
    // Never let a replayed / older snapshot clear a newer quote.
    if let (Some(qb), Some(sb)) = (pool.quote_block, snapshot_block) {
        if sb < qb {
            return false;
        }
    }
    pool.quote_slot = None;
    pool.quote_block = None;
    outcome.quotes_cleared += 1;
    outcome.affected_pools.push(pool.virtual_address);
    true
}

pub fn apply_titan_snapshot(
    pool: &mut JoltPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> JoltTitanApplyOutcome {
    let mut outcome = JoltTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };

    let lane_base = jolt_lane_base(pool.venue_address, pool.token0, pool.token1);

    for venue in &snapshot.venues {
        if venue.quote_address != pool.venue_address {
            continue;
        }
        outcome.venue_updates += 1;
        let venue_block = venue.block_number.or(snapshot.block_number);

        let Some(pair_pos) = pair_position(venue, pool) else {
            clear_absent_lane_quote(pool, venue_block, &mut outcome);
            continue;
        };
        let sequence = venue.pair_sequences.get(pair_pos).copied();
        if let Some(seq) = sequence {
            if seq <= pool.pair_sequence {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        macro_rules! clear_and_continue {
            () => {{
                if clear_absent_lane_quote(pool, venue_block, &mut outcome) {
                    if let Some(seq) = sequence {
                        pool.pair_sequence = seq;
                    }
                }
                continue;
            }};
        }

        let Some(account) = venue.accounts.get(&JOLT_REGISTRY_ADDRESS) else {
            outcome.malformed_rejected += 1;
            clear_and_continue!();
        };
        let Some(word) = account
            .state_diff
            .get(&lane_base)
            .or_else(|| account.state.get(&lane_base))
            .copied()
        else {
            // Absent lane is not malformed: Titan only ships lanes updated for
            // the target slot, so absence = not quotable this block.
            clear_and_continue!();
        };
        let Some((update_timestamp, slot0)) = decode_jolt_lane_word(word) else {
            outcome.malformed_rejected += 1;
            clear_and_continue!();
        };

        let slot = venue.slot.or(snapshot.slot);
        let block = venue.block_number.or(snapshot.block_number);
        let (Some(slot), Some(block)) = (slot, block) else {
            outcome.malformed_rejected += 1;
            clear_and_continue!();
        };
        if update_timestamp as u64 != jolt_block_time(slot) {
            outcome.stale_rejected += 1;
            clear_and_continue!();
        }

        let seq_changed = sequence.is_some_and(|seq| seq != pool.pair_sequence);
        let changed = pool.slot0 != slot0
            || pool.update_timestamp != update_timestamp
            || pool.quote_slot != Some(slot)
            || pool.quote_block != Some(block)
            || seq_changed;

        pool.slot0 = slot0;
        pool.update_timestamp = update_timestamp;
        pool.quote_slot = Some(slot);
        pool.quote_block = Some(block);
        if let Some(seq) = sequence {
            pool.pair_sequence = seq;
        }

        if changed {
            outcome.quotes_applied += 1;
            outcome.affected_pools.push(pool.virtual_address);
        }
        break;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::jolt_prop::types::{
        encode_jolt_lane_word, jolt_virtual_address, JoltSlot0, JOLT_VENUE_ADDRESS,
    };
    use crate::state_space::titan_stream::{
        TitanAccountOverride, TitanAssetPair, TitanOverridesSnapshot, TitanVenue,
    };
    use alloy::primitives::address;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    const A: Address = address!("0x1f9840a85d5af5bf1d1762f925bdaddc4201f984");
    const B: Address = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const SLOT: u64 = 15948255;

    fn snapshot(update_ts: u32, sequence: u64) -> TitanOverridesSnapshot {
        let mut accounts = HashMap::new();
        let mut state_diff = HashMap::new();
        state_diff.insert(
            jolt_lane_base(JOLT_VENUE_ADDRESS, A, B),
            encode_jolt_lane_word(update_ts, &JoltSlot0::default()),
        );
        accounts.insert(
            JOLT_REGISTRY_ADDRESS,
            TitanAccountOverride {
                state_diff,
                ..Default::default()
            },
        );
        TitanOverridesSnapshot {
            slot: Some(SLOT),
            block_number: Some(1001),
            venues: vec![TitanVenue {
                maker: Some("Jolt".into()),
                quote_address: JOLT_VENUE_ADDRESS,
                priced_addresses: vec![JOLT_VENUE_ADDRESS],
                asset_pairs: vec![TitanAssetPair {
                    token_1: A,
                    token_2: B,
                }],
                pair_sequences: vec![U256::from(sequence)],
                slot: Some(SLOT),
                block_number: Some(1001),
                timestamp_ns: None,
                accounts,
            }],
            ..Default::default()
        }
    }

    fn pool_with_head() -> JoltPropPool {
        let mut p = JoltPropPool::new(JOLT_VENUE_ADDRESS, A, B);
        p.attach_processed_head(Arc::new(AtomicU64::new(1000)));
        p
    }

    #[test]
    fn fresh_snapshot_sets_quote_identity() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        let out = apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert_eq!(out.quotes_applied, 1);
        assert!(pool.quote_is_fresh());
        assert_eq!(pool.quote_slot, Some(SLOT));
        assert_eq!(pool.quote_block, Some(1001));
        // same sequence is rejected
        let out2 = apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert_eq!(out2.sequence_drops, 1);
    }

    #[test]
    fn stale_update_timestamp_is_rejected() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32 - 12;
        let out = apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert_eq!(out.stale_rejected, 1);
        assert!(pool.quote_slot.is_none());
        assert!(!pool.quote_is_fresh());
    }

    /// Same venue / asset pair / block, but the registry account carries no
    /// lane entry for this pair (Titan only ships lanes updated for the target
    /// block).  Use `clear_accounts` to drop the whole account.
    fn snapshot_without_lane(
        update_ts: u32,
        sequence: u64,
        block: u64,
        clear_accounts: bool,
    ) -> TitanOverridesSnapshot {
        let mut s = snapshot(update_ts, sequence);
        s.block_number = Some(block);
        if let Some(v) = s.venues.first_mut() {
            v.block_number = Some(block);
            if clear_accounts {
                v.accounts.clear();
            } else {
                v.accounts
                    .insert(JOLT_REGISTRY_ADDRESS, TitanAccountOverride::default());
            }
        }
        s
    }

    #[test]
    fn absent_lane_clears_previous_block_quote() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        let out = apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert_eq!(out.quotes_applied, 1);
        assert!(pool.quote_is_fresh());

        // Next snapshot still lists the pair but ships no lane for it: the
        // venue would revert `Inactive`, so the local quote must disappear.
        let snap2 = snapshot_without_lane(ts, 2, 1001, false);
        let out2 = apply_titan_snapshot(&mut pool, &snap2);
        assert_eq!(out2.quotes_cleared, 1);
        assert_eq!(out2.quotes_applied, 0);
        assert!(pool.quote_slot.is_none());
        assert!(pool.quote_block.is_none());
        assert!(!pool.quote_is_fresh());
        assert!(out2.affected_pools.contains(&pool.virtual_address));
        assert_eq!(pool.pair_sequence, U256::from(2u64));

        // Replaying the same snapshot is a sequence drop, not a second clear.
        let out3 = apply_titan_snapshot(&mut pool, &snap2);
        assert_eq!(out3.sequence_drops, 1);
        assert_eq!(out3.quotes_cleared, 0);
    }

    #[test]
    fn snapshot_missing_registry_account_clears_quote() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert!(pool.quote_is_fresh());

        let out = apply_titan_snapshot(&mut pool, &snapshot_without_lane(ts, 2, 1001, true));
        assert_eq!(out.quotes_cleared, 1);
        assert!(!pool.quote_is_fresh());
    }

    #[test]
    fn stale_lane_clears_previous_quote() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert!(pool.quote_is_fresh());

        // Lane is present but its updateTimestamp belongs to an older slot.
        let out = apply_titan_snapshot(&mut pool, &snapshot(ts - 12, 2));
        assert_eq!(out.stale_rejected, 1);
        assert_eq!(out.quotes_cleared, 1);
        assert!(!pool.quote_is_fresh());
    }

    #[test]
    fn older_snapshot_never_clears_newer_quote() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert!(pool.quote_is_fresh());

        // Older block with a higher sequence: must not touch the quote.
        let out = apply_titan_snapshot(&mut pool, &snapshot_without_lane(ts, 5, 1000, false));
        assert_eq!(out.quotes_cleared, 0);
        assert!(pool.quote_is_fresh());
    }

    #[test]
    fn pair_absent_from_asset_pairs_clears_quote() {
        let mut pool = pool_with_head();
        let ts = jolt_block_time(SLOT) as u32;
        apply_titan_snapshot(&mut pool, &snapshot(ts, 1));
        assert!(pool.quote_is_fresh());

        let mut snap = snapshot(ts, 2);
        if let Some(v) = snap.venues.first_mut() {
            v.asset_pairs.clear();
            v.pair_sequences.clear();
        }
        let out = apply_titan_snapshot(&mut pool, &snap);
        assert_eq!(out.quotes_cleared, 1);
        assert!(!pool.quote_is_fresh());
    }

    #[test]
    fn lane_virtual_address_uses_sorted_tokens() {
        assert_eq!(
            pool_with_head().virtual_address,
            jolt_virtual_address(JOLT_VENUE_ADDRESS, A, B)
        );
    }
}
