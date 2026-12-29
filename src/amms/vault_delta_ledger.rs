//! 通用 vault 余额增量账本。
//!
//! `vault` 余额的两个 token 由事件增量维护，同时由周期 `balanceOf(vault)`
//! 快照做绝对校准。正确合并规则是：
//!
//! ```text
//! current = snapshot(S) + Σ delta(block > S)
//! ```
//!
//! 快照是绝对锚点；事件账本保留快照块之后已经发生、但链上快照尚未包含的增量。
//! 不能用块级 `last_synced_block` 决定是否覆盖，也不能直接拿旧快照覆盖当前余额。

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

/// 内存中保留的事件块窗口；更老的增量折叠进锚点。
pub const VAULT_LEDGER_BLOCK_WINDOW: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultDelta {
    pub d0: i128,
    pub d1: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultLedgerApply {
    /// 快照覆盖全部已记录事件，直接重锚。
    Anchored,
    /// 快照与 `(S, ·]` 增量合并。
    Merged,
    /// 快照早于当前锚点块，丢弃该快照（保留事件账本）。
    SkippedStale,
    /// 快照无块号，无法作为锚。
    SkippedNoBlock,
}

/// U256 → i128；超过 i128 上限时饱和。余额/增量的实际数量远小于该上限。
pub fn to_i128(v: U256) -> i128 {
    let max = U256::from(i128::MAX as u128);
    if v > max {
        i128::MAX
    } else {
        v.to::<u128>() as i128
    }
}

fn from_i128(v: i128) -> U256 {
    if v <= 0 {
        U256::ZERO
    } else {
        U256::from(v as u128)
    }
}

pub fn signed_amount(amount: U256, positive: bool) -> i128 {
    let v = to_i128(amount);
    if positive {
        v
    } else {
        -v
    }
}

/// 固定两个 token 的 vault 增量账本。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VaultDeltaLedger {
    anchored: bool,
    base_block: u64,
    base0: i128,
    base1: i128,
    entries: BTreeMap<u64, VaultDelta>,
    last_event_block: u64,
}

impl VaultDeltaLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_anchored(&self) -> bool {
        self.anchored
    }

    pub fn anchor_block(&self) -> u64 {
        if self.anchored {
            self.base_block
        } else {
            0
        }
    }

    pub fn last_event_block(&self) -> u64 {
        self.last_event_block
    }

    /// 重锚到块末绝对快照；块 ≤ S 的增量已包含在快照内，删除。
    pub fn anchor(&mut self, block: u64, bal0: U256, bal1: U256) {
        self.anchored = true;
        self.base_block = block;
        self.base0 = to_i128(bal0);
        self.base1 = to_i128(bal1);
        if block != 0 {
            self.entries = self.entries.split_off(&block.saturating_add(1));
        }
    }

    /// 以当前本地余额为锚点并清空历史增量。仅用于“本地余额已经包含
    /// 全部已记录事件”的迁移/重锚场景；正常快照使用 [`Self::anchor`] 或
    /// [`Self::rebase`] 保留快照块之后的增量。
    pub fn anchor_current(&mut self, block: u64, bal0: U256, bal1: U256) {
        self.anchored = true;
        self.base_block = block;
        self.base0 = to_i128(bal0);
        self.base1 = to_i128(bal1);
        self.entries.clear();
    }

    /// 记录 token0/token1 的已入账增量。快照已覆盖的块会被拒绝。
    pub fn record(&mut self, block: u64, d0: i128, d1: i128) -> bool {
        if self.anchored && self.base_block != 0 && block <= self.base_block {
            return false;
        }
        let entry = self.entries.entry(block).or_default();
        entry.d0 = entry.d0.saturating_add(d0);
        entry.d1 = entry.d1.saturating_add(d1);
        if block > self.last_event_block {
            self.last_event_block = block;
        }
        self.fold_overflow();
        true
    }

    /// 记录一笔 ERC20 `Transfer`。返回 false 表示未触碰 vault、块已被覆盖或 token 不匹配。
    pub fn record_transfer(
        &mut self,
        block: u64,
        token_is_token0: bool,
        from: Address,
        to: Address,
        amount: U256,
        vault: Address,
    ) -> bool {
        let to_vault = to == vault;
        let from_vault = from == vault;
        if from_vault == to_vault {
            return false;
        }
        let signed = signed_amount(amount, to_vault);
        if token_is_token0 {
            self.record(block, signed, 0)
        } else {
            self.record(block, 0, signed)
        }
    }

    fn fold_overflow(&mut self) {
        while self.entries.len() > VAULT_LEDGER_BLOCK_WINDOW {
            let Some((&block, &delta)) = self.entries.iter().next() else {
                break;
            };
            self.entries.remove(&block);
            self.base0 = self.base0.saturating_add(delta.d0);
            self.base1 = self.base1.saturating_add(delta.d1);
            self.base_block = self.base_block.max(block);
            self.anchored = true;
        }
    }

    pub fn current_signed(&self) -> (i128, i128) {
        let mut v0 = if self.anchored { self.base0 } else { 0 };
        let mut v1 = if self.anchored { self.base1 } else { 0 };
        for delta in self.entries.values() {
            v0 = v0.saturating_add(delta.d0);
            v1 = v1.saturating_add(delta.d1);
        }
        (v0, v1)
    }

    pub fn current(&self) -> (U256, U256) {
        let (v0, v1) = self.current_signed();
        (from_i128(v0), from_i128(v1))
    }

    /// 锚点块末的绝对余额（不含 `(anchor, ·]` 增量）。
    pub fn anchor_balances(&self) -> (U256, U256) {
        (from_i128(self.base0), from_i128(self.base1))
    }

    /// 合并块末绝对余额快照，保留快照块之后的增量。
    pub fn rebase(
        &mut self,
        snapshot_block: u64,
        snapshot0: U256,
        snapshot1: U256,
    ) -> VaultLedgerApply {
        if snapshot_block == 0 {
            return VaultLedgerApply::SkippedNoBlock;
        }
        if self.anchored && self.base_block != 0 && snapshot_block < self.base_block {
            return VaultLedgerApply::SkippedStale;
        }
        let had_newer = self
            .entries
            .range((Excluded(snapshot_block), Unbounded))
            .next()
            .is_some();
        self.anchor(snapshot_block, snapshot0, snapshot1);
        if had_newer {
            VaultLedgerApply::Merged
        } else {
            VaultLedgerApply::Anchored
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    const VAULT: Address = address!("0x00000000000000000000000000000000000000aa");
    const OTHER: Address = address!("0x00000000000000000000000000000000000000bb");

    #[test]
    fn rebase_preserves_events_after_snapshot() {
        let mut l = VaultDeltaLedger::new();
        l.anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        assert!(l.record_transfer(101, true, OTHER, VAULT, U256::from(50u64), VAULT));
        assert!(l.record_transfer(101, false, VAULT, OTHER, U256::from(20u64), VAULT));
        assert_eq!(
            l.rebase(101, U256::from(1_050u64), U256::from(1_980u64)),
            VaultLedgerApply::Anchored
        );
        assert_eq!(l.current(), (U256::from(1_050u64), U256::from(1_980u64)));
        assert_eq!(l.anchor_block(), 101);
    }

    #[test]
    fn stale_snapshot_is_rejected() {
        let mut l = VaultDeltaLedger::new();
        l.anchor(100, U256::from(10u64), U256::from(20u64));
        assert!(l.record(101, 5, 0));
        assert_eq!(
            l.rebase(99, U256::from(1u64), U256::from(2u64)),
            VaultLedgerApply::SkippedStale
        );
        assert_eq!(l.current(), (U256::from(15u64), U256::from(20u64)));
    }

    #[test]
    fn rebase_keeps_newer_redo_deltas() {
        let mut l = VaultDeltaLedger::new();
        l.anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        assert!(l.record(105, 7, -3));
        assert_eq!(
            l.rebase(102, U256::from(1_010u64), U256::from(1_990u64)),
            VaultLedgerApply::Merged
        );
        assert_eq!(l.current_signed(), (1_010 + 7, 1_990 - 3));
        assert_eq!(
            l.anchor_balances(),
            (U256::from(1_010u64), U256::from(1_990u64))
        );
    }

    #[test]
    fn anchor_current_discards_history_already_in_local_balances() {
        let mut l = VaultDeltaLedger::new();
        l.anchor(100, U256::from(10u64), U256::from(20u64));
        assert!(l.record(101, 5, 7));
        l.anchor_current(102, U256::from(15u64), U256::from(27u64));
        assert_eq!(l.current(), (U256::from(15u64), U256::from(27u64)));
        assert!(!l.record(101, 1, 1));
    }
}
