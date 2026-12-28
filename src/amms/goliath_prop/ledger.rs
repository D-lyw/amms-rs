//! GoliathAMM vault 余额增量账本（checkpoint + redo log）。
//!
//! Goliath 的 vault 库存只体现在 ERC20 `balanceOf(vault)` 上，同时被两条
//! 通道修改：`Swapped` 事件与周期 `balanceOf` 快照。只用块级水位覆盖会把
//! 快照 RPC 窗口里已到达的成交丢掉；只靠事件又修不了直接转账/漏事件。
//!
//! 本账本给出与 `docs/dynamic_state_sync_principles.md` §3 规则 3 一致的合并：
//!
//! ```text
//! current = anchor(块 S) + Σ_{块 > S} Δ(块)
//! ```
//!
//! 快照落地时以快照为新锚点，并**保留 block > S 的条目**重新加回；事件到达时
//! 若 `block <= anchor` 则丢弃（快照的块末状态已包含它）。这样快照永远能纠错，
//! 又不会把事件已推进的增量回卷掉。

use alloy::primitives::U256;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

/// 账本块窗口（内存上限）。短间隔事件 + 慢速对账下远不会触达；超窗时把
/// 最老条目折叠进锚点（不丢真值），防止事件流长时间断供时内存无界。
pub const GOLIATH_LEDGER_BLOCK_WINDOW: usize = 1024;

/// 单块 vault 净变化（有符号；块内多笔 `Swapped` 聚合为块末净值）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoliathVaultDelta {
    pub d_base: i128,
    pub d_quote: i128,
}

/// [`GoliathVaultLedger::rebase`] 的落地结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoliathLedgerApply {
    /// 快照覆盖全部已记录事件（无 `(S, ·]` 增量）→ 直接锚定。
    Anchored,
    /// 快照与 `(S, ·]` 增量精确合并。
    Merged,
    /// 快照早于当前锚点块 → 无法重建 `(S, base]` 增量，丢弃（保留事件账本）。
    SkippedStale,
    /// 快照无块号（无法作为锚）→ 不做合并。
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

/// Goliath vault 的 base/quote 库存增量账本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoliathVaultLedger {
    /// 是否已有链上绝对值锚点（false = 尚未 init/落地过快照）。
    anchored: bool,
    /// 锚点块号（链上绝对值对应块的块末）。
    base_block: u64,
    /// 锚点处的 vault 余额（有符号，便于折叠/add）。
    base_base: i128,
    base_quote: i128,
    /// 按块升序、块内聚合的净变化。
    entries: BTreeMap<u64, GoliathVaultDelta>,
    /// 仅由 `simulate_swap_mut` 写入的模拟净变化。它是 overlay，**不是**
    /// 链上事实，绝不进入 `entries`（避免与未来真实 `Swapped` 撞块双计）。
    #[serde(default)]
    sim_base: i128,
    #[serde(default)]
    sim_quote: i128,
    /// 已记录事件的最高块（观测用）。
    last_event_block: u64,
}

impl Default for GoliathVaultLedger {
    fn default() -> Self {
        Self {
            anchored: false,
            base_block: 0,
            base_base: 0,
            base_quote: 0,
            entries: BTreeMap::new(),
            sim_base: 0,
            sim_quote: 0,
            last_event_block: 0,
        }
    }
}

impl GoliathVaultLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_anchored(&self) -> bool {
        self.anchored
    }

    /// 锚点块号（0 = 尚未锚定）。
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

    /// 当前在账的块条目数（观测用）。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 以块 `block` 的链上绝对值锚定（`init` / 快照落地）。
    ///
    /// 块 `block` 末的链上真值已包含该块及更早的全部成交，因此清掉
    /// `≤ block` 的条目，避免与锚点重复入账。
    pub fn anchor(&mut self, block: u64, vault_base: U256, vault_quote: U256) {
        self.clear_simulated();
        self.anchored = true;
        self.base_block = block;
        self.base_base = to_i128(vault_base);
        self.base_quote = to_i128(vault_quote);
        if block != 0 {
            self.entries = self.entries.split_off(&block.saturating_add(1));
        }
    }

    /// 记录一笔已实际应用到本地池子的 vault 净变化。
    ///
    /// 返回 `false` 表示该笔被块末快照锚点覆盖（`block <= anchor`），调用方
    /// 不得再改本地余额。账本自身不做日志级去重（由上游含 tx_hash 的
    /// dedup cache 负责），只保留锚点守卫。
    pub fn record(&mut self, block: u64, d_base: i128, d_quote: i128) -> bool {
        if self.anchored && self.base_block != 0 && block <= self.base_block {
            return false;
        }
        // A real accepted event is authoritative chain state; speculative
        // `simulate_swap_mut` deltas from before it must not survive into the
        // next quote. Stale/covered events (early return above) leave the
        // overlay untouched because they do not change committed state.
        self.clear_simulated();
        let entry = self.entries.entry(block).or_default();
        entry.d_base = entry.d_base.saturating_add(d_base);
        entry.d_quote = entry.d_quote.saturating_add(d_quote);
        if block > self.last_event_block {
            self.last_event_block = block;
        }
        self.fold_overflow();
        true
    }

    /// 记录 `simulate_swap_mut` 的模拟净变化：只叠加到 overlay，不写
    /// `entries`、不改 anchor / `last_event_block`。真实 `Swapped` 或成功
    /// `anchor` / `rebase` 会清空 overlay。
    pub fn record_simulated_swap(
        &mut self,
        base_to_quote: bool,
        amount_in: U256,
        amount_out: U256,
    ) {
        let (d_base, d_quote) = if base_to_quote {
            (to_i128(amount_in), -to_i128(amount_out))
        } else {
            (-to_i128(amount_out), to_i128(amount_in))
        };
        self.sim_base = self.sim_base.saturating_add(d_base);
        self.sim_quote = self.sim_quote.saturating_add(d_quote);
    }

    fn clear_simulated(&mut self) {
        self.sim_base = 0;
        self.sim_quote = 0;
    }

    /// 当前模拟 overlay（诊断/测试用）。
    pub fn simulated_delta(&self) -> (i128, i128) {
        (self.sim_base, self.sim_quote)
    }

    /// 记录一笔 `Swapped`（按 pair 方向给出正的 amount_in / amount_out）。
    ///
    /// `base_to_quote=true` 表示 tokenIn=base、tokenOut=quote。
    pub fn record_swap(
        &mut self,
        block: u64,
        base_to_quote: bool,
        amount_in: U256,
        amount_out: U256,
    ) -> bool {
        let (d_base, d_quote) = if base_to_quote {
            (to_i128(amount_in), -to_i128(amount_out))
        } else {
            (-to_i128(amount_out), to_i128(amount_in))
        };
        self.record(block, d_base, d_quote)
    }

    /// 超窗时把最老条目折叠进锚点（保持 `anchor + Σ entries` 恒等于真值）。
    fn fold_overflow(&mut self) {
        while self.entries.len() > GOLIATH_LEDGER_BLOCK_WINDOW {
            let Some((&block, &delta)) = self.entries.iter().next() else {
                break;
            };
            self.entries.remove(&block);
            self.base_base = self.base_base.saturating_add(delta.d_base);
            self.base_quote = self.base_quote.saturating_add(delta.d_quote);
            // 折叠后锚点语义 = "块 block 末的链上真值"
            self.base_block = self.base_block.max(block);
            self.anchored = true;
        }
    }

    /// 当前余额的有符号视图（负值说明本地账本与链上不一致，须 warn）。
    pub fn current_signed(&self) -> (i128, i128) {
        let mut base = if self.anchored { self.base_base } else { 0 };
        let mut quote = if self.anchored { self.base_quote } else { 0 };
        for delta in self.entries.values() {
            base = base.saturating_add(delta.d_base);
            quote = quote.saturating_add(delta.d_quote);
        }
        (
            base.saturating_add(self.sim_base),
            quote.saturating_add(self.sim_quote),
        )
    }

    /// 当前余额（负值截断为 0；诊断看 `current_signed`）。
    pub fn current(&self) -> (U256, U256) {
        let (base, quote) = self.current_signed();
        (from_i128(base), from_i128(quote))
    }

    /// 把块 `snap_block` 末的链上绝对值合并进账本：
    /// `current = 快照(S) + Σ_{块 > S} 增量`，并裁掉 `≤ S` 的条目。
    ///
    /// 唯一不落地的情况是快照早于当前锚点块（SkippedStale）——那时
    /// `(S, base]` 的增量已不在账本里，重建必然错，只能等更新的快照。
    pub fn rebase(
        &mut self,
        snap_block: u64,
        snap_base: U256,
        snap_quote: U256,
    ) -> GoliathLedgerApply {
        if snap_block == 0 {
            return GoliathLedgerApply::SkippedNoBlock;
        }
        if self.anchored && self.base_block != 0 && snap_block < self.base_block {
            return GoliathLedgerApply::SkippedStale;
        }
        let had_newer = self
            .entries
            .range((Excluded(snap_block), Unbounded))
            .next()
            .is_some();
        self.anchor(snap_block, snap_base, snap_quote);
        if had_newer {
            GoliathLedgerApply::Merged
        } else {
            GoliathLedgerApply::Anchored
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(v: u128) -> U256 {
        U256::from(v)
    }

    #[test]
    fn anchor_and_record_skip_covered_blocks() {
        let mut l = GoliathVaultLedger::new();
        l.anchor(100, u(10), u(20));
        assert!(!l.record_swap(100, true, u(5), u(7))); // 快照已含
        assert!(!l.record_swap(90, true, u(1), u(1)));
        assert!(l.record_swap(101, true, u(5), u(7)));
        assert_eq!(l.current_signed(), (15, 13));
        assert_eq!(l.anchor_block(), 100);
        assert_eq!(l.last_event_block(), 101);
    }

    #[test]
    fn snapshot_rebase_keeps_newer_event_deltas() {
        let mut l = GoliathVaultLedger::new();
        l.anchor(100, u(1_000), u(2_000));
        l.record_swap(101, true, u(10), u(20)); // base in +10, quote out -20
        l.record_swap(102, false, u(30), u(40)); // quote in +30, base out -40
        assert_eq!(l.current_signed(), (970, 2_010));

        // 块 101 的链上快照 = anchor + 101 的事件；102 的成交还在本地账里。
        let apply = l.rebase(101, u(1_010), u(1_980));
        assert_eq!(apply, GoliathLedgerApply::Merged);
        assert_eq!(l.anchor_block(), 101);
        assert_eq!(l.len(), 1);
        // 当前 = 快照(101) + 102 的 (-40,+30)，仍与 rebase 前一致。
        assert_eq!(l.current_signed(), (970, 2_010));
    }

    #[test]
    fn stale_snapshot_is_dropped_without_touching_events() {
        let mut l = GoliathVaultLedger::new();
        l.anchor(100, u(1_000), u(2_000));
        l.record_swap(101, true, u(10), u(20));
        let before = l.current_signed();
        assert_eq!(l.rebase(99, u(1), u(1)), GoliathLedgerApply::SkippedStale);
        assert_eq!(l.current_signed(), before);
        assert_eq!(l.anchor_block(), 100);
    }

    #[test]
    fn simulated_delta_is_overlay_and_cleared_by_real_updates() {
        let mut l = GoliathVaultLedger::new();
        l.anchor(100, u(1_000), u(2_000));
        l.record_simulated_swap(true, u(10), u(20));
        assert_eq!(l.len(), 0, "simulation must not create entries");
        assert_eq!(l.current_signed(), (1_010, 1_980));
        assert_eq!(l.simulated_delta(), (10, -20));

        // A real accepted Swapped supersedes the speculative overlay and is
        // recorded only once under its real block.
        assert!(l.record_swap(101, false, u(30), u(40)));
        assert_eq!(l.current_signed(), (960, 2_030));
        assert_eq!(l.simulated_delta(), (0, 0));
        assert_eq!(l.len(), 1);

        // A snapshot also clears the overlay.
        l.record_simulated_swap(true, u(5), u(7));
        assert_eq!(l.current_signed(), (965, 2_023));
        let applied = l.rebase(101, u(960), u(2_030));
        assert_eq!(applied, GoliathLedgerApply::Anchored);
        assert_eq!(l.simulated_delta(), (0, 0));
        assert_eq!(l.current_signed(), (960, 2_030));
    }

    #[test]
    fn snapshot_without_block_is_not_applied() {
        let mut l = GoliathVaultLedger::new();
        l.anchor(100, u(1_000), u(2_000));
        assert_eq!(l.rebase(0, u(1), u(1)), GoliathLedgerApply::SkippedNoBlock);
        assert_eq!(l.current(), (u(1_000), u(2_000)));
    }
}
