//! Apply Titan v2 stateOverride snapshots to a direct BopAmm pool.
//!
//! The stateOverride account is the shared `PrioUpdateRegistry`; each asset
//! lane is `laneBase(pricing, assetId) .. +numSlots-1`.  Current production
//! lanes are multi-maker — parse the full book via [`decode_bopamm_book`].

use alloy::primitives::{Address, B256, U256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{
    bopamm_block_time, bopamm_lane_base, bopamm_slot_plus, decode_bopamm_book, encode_bopamm_lane,
};
use super::BopAmmPropPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BopAmmTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    pub lanes_applied: usize,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
    pub slot: Option<u64>,
}

fn pair_position(venue: &TitanVenue, pool: &BopAmmPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token0 && p.token_2 == pool.token1)
            || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
    })
}

/// Apply one snapshot to one direct pool.  Only that pair's asset lane is
/// decoded; other asset lanes in the same venue override belong to other pools.
pub fn apply_titan_snapshot(
    pool: &mut BopAmmPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> BopAmmTitanApplyOutcome {
    apply_titan_snapshot_with_parent_words(pool, snapshot, None)
}

/// Like [`apply_titan_snapshot`], but `parent_words` are the complete lane
/// words read from the **canonical parent block** (`target_block - 1`).
/// Titan's stateOverride is a delta over that state.
pub fn apply_titan_snapshot_with_parent_words(
    pool: &mut BopAmmPropPool,
    snapshot: &TitanOverridesSnapshot,
    parent_words: Option<&[U256]>,
) -> BopAmmTitanApplyOutcome {
    let mut outcome = BopAmmTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };
    let lane_base = bopamm_lane_base(pool.pricing, pool.asset_id);

    for venue in &snapshot.venues {
        if venue.quote_address != pool.venue {
            continue;
        }
        outcome.venue_updates += 1;

        let Some(pair_pos) = pair_position(venue, pool) else {
            continue; // this snapshot does not carry this direct pair
        };
        let sequence = venue.pair_sequences.get(pair_pos).copied();
        if let Some(seq) = sequence {
            if seq <= pool.pair_sequence {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        let Some(account) = venue.accounts.get(&pool.registry) else {
            outcome.malformed_rejected += 1;
            continue;
        };
        let Some(block) = venue.block_number.or(snapshot.block_number) else {
            outcome.malformed_rejected += 1;
            continue;
        };
        let same_block = pool.lane_block == Some(block);
        // Titan's `stateOverride` is a **delta over the canonical parent
        // state**, NOT over our previous sequence's book.  The parent state is
        // fixed for all sequence updates of the same target block and can
        // differ from the previous sequence book when a later update reverts a
        // word to its parent value (word then disappears from stateDiff).  So
        // freeze the parent words on the first update of a block and always
        // merge missing words from that baseline.
        let base_words = if let Some(words) = parent_words {
            Some(words.to_vec())
        } else if same_block {
            pool.lane_base_words.clone().or_else(|| {
                pool.book
                    .as_ref()
                    .map(|book| encode_bopamm_lane(book.update_timestamp, &book.makers))
            })
        } else {
            pool.book
                .as_ref()
                .map(|book| encode_bopamm_lane(book.update_timestamp, &book.makers))
        };
        let read = |slot: B256| {
            account
                .state_diff
                .get(&slot)
                .or_else(|| account.state.get(&slot))
                .copied()
        };
        let Some(word0) = read(lane_base)
            .or_else(|| base_words.as_ref().and_then(|words| words.first().copied()))
        else {
            outcome.malformed_rejected += 1;
            continue;
        };
        let num_slots = ((word0 >> 216usize) & U256::from(0xffu64)).to::<u64>();
        if !(2..=6).contains(&num_slots) {
            outcome.malformed_rejected += 1;
            continue;
        }
        let mut words = Vec::with_capacity(num_slots as usize);
        words.push(word0);
        let mut missing = false;
        for i in 1..num_slots {
            match read(bopamm_slot_plus(lane_base, i as u8)).or_else(|| {
                base_words
                    .as_ref()
                    .and_then(|words| words.get(i as usize).copied())
            }) {
                Some(w) => words.push(w),
                None => {
                    missing = true;
                    break;
                }
            }
        }
        if missing {
            outcome.malformed_rejected += 1;
            continue;
        }
        let Some(book) = decode_bopamm_book(&words) else {
            outcome.malformed_rejected += 1;
            continue;
        };

        let Some(slot) = venue.slot.or(snapshot.slot) else {
            outcome.malformed_rejected += 1;
            continue;
        };
        // PUR MAX_UPDATE_AGE = MAX_UPDATE_LEAD_TIME = 0: exact slot time.
        if book.update_timestamp as u64 != bopamm_block_time(slot) {
            outcome.stale_rejected += 1;
            continue;
        }
        // A snapshot of the same target block is pre-block state.  If a
        // MakerFill already applied for this block, do not overwrite the
        // deducted book (unsafe stale overwrite; wait for a higher block).
        if pool.dirty_block == Some(block) && pool.lane_block == Some(block) {
            outcome.stale_rejected += 1;
            continue;
        }

        let changed = pool.book.as_ref() != Some(&book)
            || pool.lane_slot != Some(slot)
            || pool.lane_block != Some(block)
            || sequence.is_some_and(|s| s != pool.pair_sequence);
        pool.book = Some(book);
        pool.lane_slot = Some(slot);
        pool.lane_block = Some(block);
        pool.dirty_block = None;
        if parent_words.is_some() || !same_block || pool.lane_base_words.is_none() {
            pool.lane_base_words = base_words;
        }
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
    use crate::propamms::bopamm_prop::types::{
        encode_bopamm_lane, BopAmmLevel, BopAmmMaker, BOPAMM_REGISTRY_ADDRESS, BOPAMM_USDC_ADDRESS,
        BOPAMM_VENUE_ADDRESS,
    };
    use crate::state_space::titan_stream::{
        TitanAccountOverride, TitanAssetPair, TitanOverridesSnapshot, TitanVenue,
    };
    use alloy::primitives::address;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    // Any future beacon slot (block_time >= wall clock) works for the freshness test.
    const SLOT: u64 = 16_500_000;

    fn maker() -> BopAmmMaker {
        BopAmmMaker {
            maker_id: 2,
            base_price_ticks: 156_723,
            min_lots: 0,
            bids: [BopAmmLevel {
                offset_ticks: 82,
                lots: 12,
            }; 5],
            asks: [BopAmmLevel {
                offset_ticks: 200,
                lots: 57,
            }; 5],
        }
    }

    fn snapshot(ts: u32, seq: u64) -> TitanOverridesSnapshot {
        let mut state_diff = HashMap::new();
        for (i, word) in encode_bopamm_lane(ts, &[maker()]).into_iter().enumerate() {
            state_diff.insert(
                bopamm_slot_plus(
                    bopamm_lane_base(crate::propamms::bopamm_prop::BOPAMM_PRICING_ADDRESS, 1),
                    i as u8,
                ),
                word,
            );
        }
        let mut accounts = HashMap::new();
        accounts.insert(
            BOPAMM_REGISTRY_ADDRESS,
            TitanAccountOverride {
                state_diff,
                ..Default::default()
            },
        );
        TitanOverridesSnapshot {
            slot: Some(SLOT),
            block_number: Some(1001),
            venues: vec![TitanVenue {
                maker: Some("Bebop".into()),
                quote_address: BOPAMM_VENUE_ADDRESS,
                priced_addresses: vec![BOPAMM_VENUE_ADDRESS],
                asset_pairs: vec![TitanAssetPair {
                    token_1: WETH,
                    token_2: BOPAMM_USDC_ADDRESS,
                }],
                pair_sequences: vec![U256::from(seq)],
                slot: Some(SLOT),
                block_number: Some(1001),
                timestamp_ns: None,
                accounts,
            }],
            ..Default::default()
        }
    }

    fn pool() -> BopAmmPropPool {
        let mut p = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, WETH, BOPAMM_USDC_ADDRESS);
        p.asset_id = 1;
        p.attach_processed_head(Arc::new(AtomicU64::new(1000)));
        p
    }

    #[test]
    fn fresh_snapshot_sets_quote_identity() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32;
        let out = apply_titan_snapshot(&mut p, &snapshot(ts, 1));
        assert_eq!(out.malformed_rejected, 0);
        assert_eq!(out.lanes_applied, 1);
        assert!(p.quote_is_fresh());
        assert_eq!(p.lane_slot, Some(SLOT));
        assert_eq!(p.lane_block, Some(1001));
        assert_eq!(p.book.as_ref().unwrap().makers.len(), 1);
        // repeating the same sequence is dropped
        let out2 = apply_titan_snapshot(&mut p, &snapshot(ts, 1));
        assert_eq!(out2.sequence_drops, 1);
    }

    #[test]
    fn stale_timestamp_is_rejected() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32 - 12;
        let out = apply_titan_snapshot(&mut p, &snapshot(ts, 1));
        assert_eq!(out.stale_rejected, 1);
        assert!(p.book.is_none());
        assert!(!p.quote_is_fresh());
    }

    #[test]
    fn dirty_block_blocks_same_block_overwrite() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32;
        assert_eq!(
            apply_titan_snapshot(&mut p, &snapshot(ts, 1)).lanes_applied,
            1
        );
        p.dirty_block = Some(1001);
        let out = apply_titan_snapshot(&mut p, &snapshot(ts, 2));
        assert_eq!(out.stale_rejected, 1);
        assert_eq!(p.pair_sequence, U256::from(1u64));
    }
    #[test]
    fn sparse_state_diff_reuses_previous_lane_words() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32;
        assert_eq!(
            apply_titan_snapshot(&mut p, &snapshot(ts, 1)).lanes_applied,
            1
        );

        let ts2 = bopamm_block_time(SLOT + 1) as u32;
        let mut s = snapshot(ts2, 2);
        s.slot = Some(SLOT + 1);
        s.block_number = Some(1002);
        s.venues[0].slot = Some(SLOT + 1);
        s.venues[0].block_number = Some(1002);
        // Titan omits a lane word when it is unchanged from the latest chain
        // state (stateOverride is a delta).  The next state must reuse the
        // previous book's word rather than treat this as malformed.
        let base = bopamm_lane_base(crate::propamms::bopamm_prop::BOPAMM_PRICING_ADDRESS, 1);
        let word1 = bopamm_slot_plus(base, 1);
        s.venues[0]
            .accounts
            .get_mut(&BOPAMM_REGISTRY_ADDRESS)
            .unwrap()
            .state_diff
            .remove(&word1);
        assert!(!s.venues[0].accounts[&BOPAMM_REGISTRY_ADDRESS]
            .state_diff
            .contains_key(&word1));

        let out = apply_titan_snapshot(&mut p, &s);
        assert_eq!(out.malformed_rejected, 0);
        assert_eq!(out.lanes_applied, 1);
        assert_eq!(p.lane_block, Some(1002));
        let book = p.book.as_ref().unwrap();
        assert_eq!(book.update_timestamp, ts2);
        assert_eq!(book.makers.len(), 1);
    }

    #[test]
    fn sparse_state_diff_without_previous_book_is_malformed() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32;
        let mut s = snapshot(ts, 1);
        let base = bopamm_lane_base(crate::propamms::bopamm_prop::BOPAMM_PRICING_ADDRESS, 1);
        let word1 = bopamm_slot_plus(base, 1);
        s.venues[0]
            .accounts
            .get_mut(&BOPAMM_REGISTRY_ADDRESS)
            .unwrap()
            .state_diff
            .remove(&word1);
        let out = apply_titan_snapshot(&mut p, &s);
        assert_eq!(out.malformed_rejected, 1);
        assert_eq!(out.lanes_applied, 0);
        assert!(p.book.is_none());
    }
    #[test]
    fn same_block_reversion_uses_frozen_parent_words() {
        let mut p = pool();
        let ts = bopamm_block_time(SLOT) as u32;
        let parent_words = encode_bopamm_lane(ts, &[maker()]);
        p.book = decode_bopamm_book(&parent_words);
        assert!(p.book.is_some());

        // seq1: a changed maker word differs from the parent state.
        let m1 = BopAmmMaker {
            base_price_ticks: 156_800,
            ..maker()
        };
        let changed_words = encode_bopamm_lane(ts, &[m1]);
        let mut s1 = snapshot(ts, 1);
        {
            let sd = &mut s1.venues[0]
                .accounts
                .get_mut(&BOPAMM_REGISTRY_ADDRESS)
                .unwrap()
                .state_diff;
            sd.clear();
            let base = bopamm_lane_base(crate::propamms::bopamm_prop::BOPAMM_PRICING_ADDRESS, 1);
            for (i, word) in changed_words.iter().enumerate() {
                sd.insert(bopamm_slot_plus(base, i as u8), *word);
            }
        }
        assert_eq!(apply_titan_snapshot(&mut p, &s1).lanes_applied, 1);
        assert_eq!(p.book.as_ref().unwrap().makers[0].base_price_ticks, 156_800);

        // seq2 same block: the word reverts to the parent value.  A complete
        // delta over the parent is empty.  We must use the frozen parent
        // baseline, else we'd keep the seq1 price.
        let mut s2 = snapshot(ts, 2);
        s2.venues[0]
            .accounts
            .get_mut(&BOPAMM_REGISTRY_ADDRESS)
            .unwrap()
            .state_diff
            .clear();
        let out = apply_titan_snapshot(&mut p, &s2);
        assert_eq!(out.malformed_rejected, 0);
        assert_eq!(out.lanes_applied, 1);
        assert_eq!(p.book.as_ref().unwrap().makers[0].base_price_ticks, 156_723);
    }
}
