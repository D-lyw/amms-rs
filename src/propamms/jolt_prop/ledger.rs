//! Jolt vault token balance ledger.
//!
//! The Jolt venue has no balance-in-slot field: pricing reads
//! `token.balanceOf(vault)`.  ERC20 `Transfer` events are the realtime source;
//! periodic `balanceOf` values are absolute snapshots.  They are combined with
//! the same checkpoint + redo rebase rule as the other propAMMs:
//!
//! ```text
//! current = anchor(block S) + sum(delta(block > S))
//! ```

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

/// In-memory block window.  Long gaps are folded into the anchor rather than
/// dropping deltas.
pub const JOLT_LEDGER_BLOCK_WINDOW: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoltVaultDelta {
    pub d0: i128,
    pub d1: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoltLedgerApply {
    Anchored,
    Merged,
    SkippedStale,
    SkippedNoBlock,
}

fn to_i128(v: U256) -> i128 {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoltVaultLedger {
    anchored: bool,
    base_block: u64,
    base0: i128,
    base1: i128,
    entries: BTreeMap<u64, JoltVaultDelta>,
    last_event_block: u64,
}

impl Default for JoltVaultLedger {
    fn default() -> Self {
        Self {
            anchored: false,
            base_block: 0,
            base0: 0,
            base1: 0,
            entries: BTreeMap::new(),
            last_event_block: 0,
        }
    }
}

impl JoltVaultLedger {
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

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Anchor to a block-end `balanceOf(vault)` snapshot.  Entries at or before
    /// `block` are already included and are removed.
    pub fn anchor(&mut self, block: u64, bal0: U256, bal1: U256) {
        self.anchored = true;
        self.base_block = block;
        self.base0 = to_i128(bal0);
        self.base1 = to_i128(bal1);
        if block != 0 {
            self.entries = self.entries.split_off(&block.saturating_add(1));
        }
    }

    /// Add a signed token0/token1 delta.  Returns false when a block-end
    /// snapshot has already covered this block.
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

    /// Apply an ERC20 `Transfer` touching the vault.
    ///
    /// `token_is_token0` selects the ledger side.  Returns false for untracked
    /// transfers or when the block is covered by the anchor.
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
        let signed = if to_vault {
            to_i128(amount)
        } else {
            -to_i128(amount)
        };
        if token_is_token0 {
            self.record(block, signed, 0)
        } else {
            self.record(block, 0, signed)
        }
    }

    fn fold_overflow(&mut self) {
        while self.entries.len() > JOLT_LEDGER_BLOCK_WINDOW {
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

    /// The block-end balances captured when this ledger was last anchored,
    /// before redo entries with `block > anchor_block`.
    ///
    /// Periodic reconcile must use these absolute snapshot balances when it
    /// rebases the live ledger; using [`Self::current`] here would double-count
    /// those newer redo deltas because `rebase` preserves them on the live
    /// ledger as well.
    pub fn anchor_balances(&self) -> (U256, U256) {
        (from_i128(self.base0), from_i128(self.base1))
    }

    /// Merge a block-end absolute balance snapshot, preserving newer deltas.
    pub fn rebase(&mut self, snap_block: u64, snap0: U256, snap1: U256) -> JoltLedgerApply {
        if snap_block == 0 {
            return JoltLedgerApply::SkippedNoBlock;
        }
        if self.anchored && self.base_block != 0 && snap_block < self.base_block {
            return JoltLedgerApply::SkippedStale;
        }
        let had_newer = self
            .entries
            .range((Excluded(snap_block), Unbounded))
            .next()
            .is_some();
        self.anchor(snap_block, snap0, snap1);
        if had_newer {
            JoltLedgerApply::Merged
        } else {
            JoltLedgerApply::Anchored
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    const VAULT: Address = address!("0x43f3c2464359f30025fa0374a0f080a7e24aafa8");
    const OTHER: Address = address!("0x00000000000000000000000000000000000000aa");

    #[test]
    fn transfer_after_anchor_and_covered_blocks() {
        let mut l = JoltVaultLedger::new();
        l.anchor(100, U256::from(10u64), U256::from(20u64));
        assert!(!l.record_transfer(100, true, VAULT, OTHER, U256::from(5u64), VAULT));
        assert!(l.record_transfer(101, true, VAULT, OTHER, U256::from(5u64), VAULT));
        assert!(l.record_transfer(101, false, OTHER, VAULT, U256::from(7u64), VAULT));
        assert_eq!(l.current_signed(), (5, 27));
    }

    #[test]
    fn snapshot_rebase_keeps_newer_transfers() {
        let mut l = JoltVaultLedger::new();
        l.anchor(100, U256::from(1_000u64), U256::from(2_000u64));
        assert!(l.record_transfer(101, true, VAULT, OTHER, U256::from(10u64), VAULT));
        assert!(l.record_transfer(102, false, OTHER, VAULT, U256::from(30u64), VAULT));
        assert_eq!(l.current_signed(), (990, 2_030));
        assert_eq!(
            l.rebase(101, U256::from(990u64), U256::from(2_000u64)),
            JoltLedgerApply::Merged
        );
        assert_eq!(l.current_signed(), (990, 2_030));
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn stale_snapshot_and_zero_block_are_skipped() {
        let mut l = JoltVaultLedger::new();
        l.anchor(100, U256::from(10u64), U256::from(20u64));
        assert_eq!(
            l.rebase(99, U256::from(1u64), U256::from(1u64)),
            JoltLedgerApply::SkippedStale
        );
        assert_eq!(
            l.rebase(0, U256::from(1u64), U256::from(1u64)),
            JoltLedgerApply::SkippedNoBlock
        );
        assert_eq!(l.current(), (U256::from(10u64), U256::from(20u64)));
    }
}
