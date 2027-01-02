//! GoliathAMM 的 Titan v2 stateOverride 应用器。
//!
//! 2026-12-25 复核 `titan_getPammVenues` 后确认：Goliath 是一个 Titan v2
//! venue（`maker="Goliath"`, `quoteAddress=0x4367…`）。状态通道为：
//! - `venue.quoteAddress` = `GoliathAMM` router；
//! - `venue.stateOverride[priceEngine].stateDiff[slot0]` = 下一目标块的
//!   `price|fee|expiry`；
//! - `venue.assetPairs` / `pairSequences` / `slot` / `blockNumber` 给 per-pair
//!   单调守卫与目标块身份（`assetPairs` 顺序不保证等于任何地址排序）。
//!
//! `apply_titan_snapshot` 只做内存合并；`processed_head` / freshness 由
//! `StateSpace` 的 `titan_consumer` 调度，`quote_is_fresh` 要求
//! `quote_block == processed_head + 1` 且 `expiry > block_time(slot)`。

use alloy::primitives::{Address, B256};

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::types::{decode_goliath_slot0, goliath_block_time};
use super::GoliathPropPool;

/// 单次 Titan 快照应用到单池的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoliathTitanApplyOutcome {
    pub affected_pools: Vec<Address>,
    /// 实际应用的报价快照数（0 或 1）。
    pub quotes_applied: usize,
    pub slot: Option<u64>,
    pub venue_updates: usize,
    pub sequence_drops: usize,
    pub stale_rejected: usize,
    pub malformed_rejected: usize,
}

fn pair_position(venue: &TitanVenue, pool: &GoliathPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token0 && p.token_2 == pool.token1)
            || (p.token_1 == pool.token1 && p.token_2 == pool.token0)
    })
}

/// 将 Titan v2 overrides 快照应用到单个 Goliath pool。
pub fn apply_titan_snapshot(
    pool: &mut GoliathPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> GoliathTitanApplyOutcome {
    let mut outcome = GoliathTitanApplyOutcome {
        slot: snapshot.slot,
        ..Default::default()
    };

    for venue in &snapshot.venues {
        if venue.quote_address != pool.goliath_address {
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

        let Some(account) = venue.accounts.get(&pool.price_engine_address) else {
            continue;
        };
        let Some(word) = account
            .state_diff
            .get(&B256::ZERO)
            .or_else(|| account.state.get(&B256::ZERO))
            .copied()
        else {
            continue;
        };
        let slot0 = decode_goliath_slot0(word);

        let slot = venue.slot.or(snapshot.slot);
        let block = venue.block_number.or(snapshot.block_number);
        let (Some(slot), Some(block)) = (slot, block) else {
            outcome.malformed_rejected += 1;
            continue;
        };
        // 目标块 `slot_time = block_timestamp`；链上 isActive 必须为 true
        // （expiry > block time）。expiry==0 / 已过期都是旧快照，不应用。
        if slot0.expiry <= goliath_block_time(slot) {
            outcome.stale_rejected += 1;
            continue;
        }

        let changed = pool.price != slot0.price
            || pool.fee != slot0.fee
            || pool.expiry != slot0.expiry
            || pool.quote_slot != Some(slot)
            || pool.quote_block != Some(block)
            || sequence.is_some_and(|seq| seq != pool.pair_sequence);

        pool.price = slot0.price;
        pool.fee = slot0.fee;
        pool.expiry = slot0.expiry;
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
    use crate::core::amm::AutomatedMarketMaker;
    use crate::propamms::goliath_prop::{
        GOLIATH_AMM_ADDRESS, GOLIATH_ENGINE_USDC_WETH, GOLIATH_USDC, GOLIATH_WETH,
    };
    use alloy::primitives::U256;
    use serde_json::json;

    const USDC_WETH_SLOT0: &str =
        "0x000000006b2e21c00000246139ca80000000000000000000000000005e39c1e3";

    fn venue_payload() -> serde_json::Value {
        json!({
            "venues": [{
                "maker": "Goliath",
                "quoteAddress": "0x4367985a63063fc970b009c6e599e9225181f551",
                "pricedAddresses": ["0x4367985a63063fc970b009c6e599e9225181f551"],
                "assetPairs": [
                    {"token_1": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
                     "token_2": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"}
                ],
                "pairSequences": ["123"],
                "slot": 15946782u64,
                "blockNumber": 26706033u64,
                "stateOverride": {
                    "0x5f16633c2a621e22ca7eb3e77458fa748b14fab4": {
                        "stateDiff": {
                            "0x0000000000000000000000000000000000000000000000000000000000000000":
                                USDC_WETH_SLOT0
                        }
                    }
                }
            }]
        })
    }

    fn fixture() -> GoliathPropPool {
        let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_USDC, GOLIATH_WETH);
        p.vault_address = crate::propamms::goliath_prop::GOLIATH_VAULT_USDC_WETH;
        p.price_engine_address = GOLIATH_ENGINE_USDC_WETH;
        p.observe_target_block(26_706_033);
        p
    }

    #[test]
    fn applies_real_venue_slot0_and_guards_sequence() {
        let snapshot = TitanOverridesSnapshot::parse(&venue_payload()).unwrap();
        let mut p = fixture();
        let out = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(out.quotes_applied, 1);
        assert_eq!(out.venue_updates, 1);
        assert_eq!(p.price, 1_580_843_491);
        assert_eq!(p.fee, 40_000_000_000_000);
        assert_eq!(p.expiry, 1_798_185_408);
        assert_eq!(p.quote_slot, Some(15_946_782));
        assert_eq!(p.quote_block, Some(26_706_033));
        assert_eq!(p.pair_sequence, U256::from(123u64));
        assert!(p.quote_is_fresh());

        // 相同 pairSequence 的重复消息必须被丢弃（同一 slot 可有多次报价）。
        let out2 = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(out2.sequence_drops, 1);
        assert_eq!(out2.quotes_applied, 0);
        assert!(out2.affected_pools.is_empty());

        // processed_head 推进后旧 quote_block != target，freshness gate 拒绝。
        p.observe_target_block(26_706_034);
        assert!(!p.quote_is_fresh());
        assert!(p
            .simulate_swap(GOLIATH_USDC, GOLIATH_WETH, U256::from(1_000_000u128))
            .is_err());
    }

    #[test]
    fn stale_expiry_snapshot_is_rejected() {
        let mut payload = venue_payload();
        // 把 expiry 改到目标块 timestamp 之前：isActive 在 target 为 false。
        payload["venues"][0]["stateOverride"]["0x5f16633c2a621e22ca7eb3e77458fa748b14fab4"]
            ["stateDiff"]["0x0000000000000000000000000000000000000000000000000000000000000000"] =
            json!("0x000000006b2e21bf0000246139ca80000000000000000000000000005e39c1e3");
        let snapshot = TitanOverridesSnapshot::parse(&payload).unwrap();
        let mut p = fixture();
        let out = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(out.stale_rejected, 1);
        assert_eq!(out.quotes_applied, 0);
        assert!(p.quote_slot.is_none());
    }

    #[test]
    fn venue_mismatch_does_not_touch_other_goliath_pools() {
        let snapshot = TitanOverridesSnapshot::parse(&venue_payload()).unwrap();
        let mut p = GoliathPropPool::new(GOLIATH_AMM_ADDRESS, GOLIATH_WETH, GOLIATH_USDC);
        // 故意换一个 engine：stateDiff 里没有该账户，不应应用。
        p.price_engine_address = crate::propamms::goliath_prop::GOLIATH_ENGINE_WETH_USDT;
        p.observe_target_block(26_706_033);
        let out = apply_titan_snapshot(&mut p, &snapshot);
        assert_eq!(out.quotes_applied, 0);
        assert!(p.quote_slot.is_none());
    }
}
