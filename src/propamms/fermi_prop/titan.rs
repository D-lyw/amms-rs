//! Fermi Titan v2 快照应用器。
//!
//! 将 `state_space::titan_stream` 的 overrides 快照应用到 `FermiPropPool`：
//!
//! - **venue 识别**：v2 `quoteAddress == router_address`（当前为 Router `0xF6d5…`）；
//! - **lane**：在当前 Oracle 账户的 `stateDiff` 中读取 lane `base+1`（价格）与
//!   `base+2`（meta: a/b/update_block），经 per-pair `pairSequences` 单调守卫和
//!   `update_block` 守卫后更新；
//! - **余额**：Titan 快照账户的 `balance` 是**原生 ETH 余额**（stateOverride 语义），
//!   不是 ERC20 金库余额；ERC20 余额需从 token 合约 `stateDiff`（balance 槽位）解码，
//!   Titan 实测快照不含。故 vault ERC20 余额**不来自 Titan 流**，完全依赖
//!   链上事件账本（init balanceOf + Transfer/Swapped 对账）+ reconcile
//!   `eth_getStorageAt` 校准（见 M4.4）。
//! - **输出**：实际变化的 pool `virtual_address` 列表，供 state_space 触发下游
//!   变化检测（复用 HookRegistry affected pools 通知）。
//!
//! 版本守卫双层：上游 `accept_snapshot` 的 slot 单调（同 slot 接受）+ 此处 per-pair
//! `pairSequences` 严格单调 / `update_block` 不回卷。

use alloy::primitives::Address;

use crate::state_space::titan_stream::{TitanOverridesSnapshot, TitanVenue};

use super::{fermi_oracle_meta_slot, fermi_oracle_price_slot, FermiLane, FermiPropPool};

/// 单次快照应用到单池的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FermiTitanApplyOutcome {
    /// 实际发生变化的 pool 地址（virtual_address；无变化为空）。
    pub affected_pools: Vec<Address>,
    /// 应用成功的 lane 更新数（0 或 1，单池单 lane）。
    pub lanes_applied: usize,
    /// 快照 beacon slot（透传，便于日志）。
    pub slot: Option<u64>,
    /// 本条快照解析到的 venue 数。
    pub venues_seen: usize,
    /// 命中本 Fermi pool 的 venue 更新数。
    pub fermi_venue_updates: usize,
    /// 因 pair sequence 非单调被丢弃的更新数。
    pub sequence_drops: usize,
    /// 因 update_block 回卷/过期被拒绝的更新数。
    pub stale_rejected: usize,
}

/// 找到当前 pool 在 v2 venue 中对应的 pair 序号（用于 pairSequences）。
fn pair_index(venue: &TitanVenue, pool: &FermiPropPool) -> Option<usize> {
    venue.asset_pairs.iter().position(|p| {
        (p.token_1 == pool.token_a && p.token_2 == pool.token_b)
            || (p.token_1 == pool.token_b && p.token_2 == pool.token_a)
    })
}

/// 将 Titan overrides 快照应用到单个 Fermi pool。
///
/// - 快照不含当前 Fermi Router venue → 无操作；
/// - 当前 Oracle `stateDiff` 不含本 pair 槽位 → 该 pair 无新报价，跳过；
/// - lane 经 `apply_titan_lane` 守卫后实际变化 → 计入 `affected_pools`。
pub fn apply_titan_snapshot(
    pool: &mut FermiPropPool,
    snapshot: &TitanOverridesSnapshot,
) -> FermiTitanApplyOutcome {
    let mut outcome = FermiTitanApplyOutcome {
        slot: snapshot.slot,
        venues_seen: snapshot.venues.len(),
        ..Default::default()
    };

    for venue in &snapshot.venues {
        // 当前 Fermi venue 顶层身份是 Router（quoteAddress），不再匹配旧 swapper/wrapper。
        if venue.quote_address != pool.router_address {
            continue;
        }
        outcome.fermi_venue_updates += 1;

        // pair sequence：与 assetPairs 一一对应；同 slot 多次更新靠它单调推进。
        let sequence =
            pair_index(venue, pool).and_then(|idx| venue.pair_sequences.get(idx).copied());
        if let Some(seq) = sequence {
            if seq <= pool.pair_sequence {
                outcome.sequence_drops += 1;
                continue;
            }
        }

        // 当前 Oracle 账户的 stateDiff 才是 lane 报价来源。
        let Some(oracle_account) = venue.accounts.get(&pool.oracle_address) else {
            continue;
        };
        let price_slot = fermi_oracle_price_slot(pool.token_a, pool.token_b);
        let meta_slot = fermi_oracle_meta_slot(pool.token_a, pool.token_b);
        let price_word = oracle_account.state_diff.get(&price_slot).copied();
        let meta_word = oracle_account.state_diff.get(&meta_slot).copied();
        if price_word.is_none() && meta_word.is_none() {
            continue;
        }

        let fair_price_e8 = price_word
            .map(|w| (w & alloy::primitives::U256::from(u64::MAX)).to::<u64>())
            .unwrap_or(pool.lane.fair_price_e8);
        let lane = match meta_word {
            Some(meta) => FermiLane::from_v2_slots(price_word.unwrap_or_default(), Some(meta), 1)
                .map(|mut lane| {
                    lane.fair_price_e8 = fair_price_e8;
                    lane
                }),
            None => Some(FermiLane {
                update_block: venue.block_number.unwrap_or(pool.lane.update_block),
                flag: 1,
                fair_price_e8,
                a: pool.pair_params.a as u64,
                b: pool.pair_params.b,
            }),
        };
        let Some(lane) = lane else {
            continue;
        };
        if lane.update_block != 0 && lane.update_block < pool.lane.update_block {
            outcome.stale_rejected += 1;
            continue;
        }
        if pool.apply_titan_lane(lane, sequence) {
            outcome.lanes_applied += 1;
            outcome.affected_pools.push(pool.virtual_address);
        }
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, U256};
    use serde_json::json;

    use crate::state_space::titan_stream::TitanOverridesSnapshot;

    fn weth() -> Address {
        address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2")
    }
    fn usdc() -> Address {
        address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48")
    }

    fn pool_fixture() -> FermiPropPool {
        crate::propamms::fermi_prop::factory::FermiPropFactory::new_default(1, 1).skeleton(
            crate::propamms::fermi_prop::types::IFermiEngine::TokenPair {
                token0: weth(),
                token1: usdc(),
                active: true,
            },
            1,
        )
    }

    fn meta_word(a: u64, b: u16, update_block: u64) -> U256 {
        (U256::from(b) << U256::from(192))
            | (U256::from(a) << U256::from(64))
            | U256::from(update_block)
    }

    fn snapshot_with_lane(
        price_e8: u64,
        update_block: u64,
        sequence: u64,
    ) -> TitanOverridesSnapshot {
        let price_slot = crate::propamms::fermi_prop::fermi_oracle_price_slot(weth(), usdc());
        let meta_slot = crate::propamms::fermi_prop::fermi_oracle_meta_slot(weth(), usdc());
        let payload = json!({
            "venues": [{
                "maker": "Fermi",
                "quoteAddress": crate::propamms::fermi_prop::FERMI_ROUTER_ADDRESS.to_string(),
                "pricedAddresses": [crate::propamms::fermi_prop::FERMI_ROUTER_ADDRESS.to_string()],
                "assetPairs": [{"token_1": weth().to_string(), "token_2": usdc().to_string()}],
                "pairSequences": [sequence.to_string()],
                "slot": 15918450u64,
                "blockNumber": update_block,
                "timestamp": 1797845423999102305u64,
                "stateOverride": {
                    crate::propamms::fermi_prop::FERMI_ORACLE_ADDRESS.to_string(): {
                        "stateDiff": {
                            price_slot.to_string(): format!("{:#x}", U256::from(price_e8)),
                            meta_slot.to_string(): format!("{:#x}", meta_word(0, 5000, update_block)),
                        }
                    }
                }
            }]
        });
        TitanOverridesSnapshot::parse(&payload).unwrap()
    }

    #[test]
    fn applies_lane_from_v2_snapshot() {
        let mut pool = pool_fixture();
        let price_e8 = 242374096470u64;
        let outcome = apply_titan_snapshot(&mut pool, &snapshot_with_lane(price_e8, 26677872, 1));
        assert_eq!(outcome.lanes_applied, 1);
        assert_eq!(outcome.fermi_venue_updates, 1);
        assert_eq!(outcome.affected_pools, vec![pool.virtual_address]);
        assert_eq!(pool.lane.fair_price_e8, price_e8);
        assert_eq!(pool.lane.update_block, 26677872);
        assert_eq!(pool.lane.flag, 1);
        assert_eq!(pool.pair_sequence, U256::from(1));
    }

    #[test]
    fn same_value_and_sequence_is_idempotent() {
        let mut pool = pool_fixture();
        let snapshot = snapshot_with_lane(242374096470, 26677872, 1);
        let first = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(first.lanes_applied, 1);
        let second = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(second.lanes_applied, 0);
        assert_eq!(second.sequence_drops, 1);
        assert!(second.affected_pools.is_empty());
    }

    #[test]
    fn newer_block_updates_same_slot() {
        let mut pool = pool_fixture();
        apply_titan_snapshot(&mut pool, &snapshot_with_lane(242374096470, 26677872, 1));
        let outcome =
            apply_titan_snapshot(&mut pool, &snapshot_with_lane(242375000000, 26677873, 2));
        assert_eq!(outcome.lanes_applied, 1);
        assert_eq!(pool.lane.fair_price_e8, 242375000000);
        assert_eq!(pool.lane.update_block, 26677873);
    }

    #[test]
    fn older_block_is_rejected_but_sequence_is_checked_first() {
        let mut pool = pool_fixture();
        apply_titan_snapshot(&mut pool, &snapshot_with_lane(242375000000, 26677874, 2));
        let outcome =
            apply_titan_snapshot(&mut pool, &snapshot_with_lane(242374096470, 26677873, 3));
        assert_eq!(outcome.lanes_applied, 0);
        assert_eq!(outcome.stale_rejected, 1);
        assert_eq!(pool.lane.fair_price_e8, 242375000000);
    }

    #[test]
    fn same_slot_sequence_updates_are_applied_in_order() {
        let mut pool = pool_fixture();
        let first = apply_titan_snapshot(&mut pool, &snapshot_with_lane(242374096470, 26677872, 1));
        let second =
            apply_titan_snapshot(&mut pool, &snapshot_with_lane(242374096471, 26677872, 2));
        assert_eq!(first.lanes_applied, 1);
        assert_eq!(second.lanes_applied, 1);
        assert_eq!(pool.lane.fair_price_e8, 242374096471);
        // 同一 sequence 的迟到更新必须被丢弃。
        let stale = apply_titan_snapshot(&mut pool, &snapshot_with_lane(242374096472, 26677872, 2));
        assert_eq!(stale.lanes_applied, 0);
        assert_eq!(stale.sequence_drops, 1);
    }

    #[test]
    fn missing_pair_slot_is_skipped() {
        let payload = json!({
            "venues": [{
                "maker": "Fermi",
                "quoteAddress": crate::propamms::fermi_prop::FERMI_ROUTER_ADDRESS.to_string(),
                "assetPairs": [{"token_1": weth().to_string(), "token_2": usdc().to_string()}],
                "pairSequences": ["1"],
                "slot": 15918450u64,
                "blockNumber": 26677872u64,
                "stateOverride": {
                    crate::propamms::fermi_prop::FERMI_ORACLE_ADDRESS.to_string(): {
                        "stateDiff": {
                            "0x1111111111111111111111111111111111111111111111111111111111111111": "0x1"
                        }
                    }
                }
            }]
        });
        let snapshot = TitanOverridesSnapshot::parse(&payload).unwrap();
        let mut pool = pool_fixture();
        let outcome = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(outcome.lanes_applied, 0);
        assert!(outcome.affected_pools.is_empty());
        assert_eq!(pool.lane.fair_price_e8, 0);
    }

    #[test]
    fn unknown_venue_is_ignored() {
        let payload = json!({
            "venues": [{
                "maker": "Bebop",
                "quoteAddress": "0xb09aaa8933626d7e4c48d65dad2d77021cfbca9a",
                "assetPairs": [],
                "pairSequences": [],
                "slot": 15918450u64,
                "blockNumber": 26677872u64,
                "stateOverride": {
                    crate::propamms::fermi_prop::FERMI_ORACLE_ADDRESS.to_string(): {
                        "stateDiff": {}
                    }
                }
            }]
        });
        let snapshot = TitanOverridesSnapshot::parse(&payload).unwrap();
        let mut pool = pool_fixture();
        let outcome = apply_titan_snapshot(&mut pool, &snapshot);
        assert_eq!(outcome.lanes_applied, 0);
        assert_eq!(outcome.fermi_venue_updates, 0);
    }
}
