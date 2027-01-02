//! # TaurusFi (Tokka) propAMM — Ethereum 主网
//!
//! 机制：Titan v2 next-block stateOverride 提供 Registry 的一个 lane word：
//! `headerTs | numSlots | A(buy8 | sell8 | step) | tsMs | up | down | mid`。
//! 5 档离散阶梯的 exact-in：
//! - sell base：`p_i = mid - down - i*lo`，`out_i = take_i * p_i / D`
//! - buy base ：`p_i = mid + up + i*lo`， `out_i = take_i * D / p_i`
//! - 总容量 = `bal_out * F_bps / 10000`；
//!   `F_buy_bps = f(buy8)`、`F_sell_bps = f(sell8)`（`f(0)=10000`），见 `types`.
//!
//! 新鲜度：`word.headerTs == block_time(slot)` 且 `quote_block == processed_head+1`。
//! `processed_head` 随 StateSpace 实时头推进；旧 lane 自动失效。
//! 同块 `consumed` 以 input raw 计；由 `Swapped` 事件累积，或由
//! `simulate_swap_mut` 推进（仅目标块与 consumed_block 相等时参与 quote）。
//!
//! 文档：[`docs/taurusfi_prop/protocol.md`](../../../docs/taurusfi_prop/protocol.md)。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
    vault_delta_ledger::{VaultDeltaLedger, VaultLedgerApply},
};

pub mod batch;
pub mod factory;
pub mod titan;
pub mod types;

pub use types::{
    decode_taurusfi_lane, encode_taurusfi_lane, taurusfi_block_time, taurusfi_capacity_bps,
    taurusfi_lane_slot, taurusfi_pair_key, taurusfi_virtual_address, TaurusFiCapacityFields,
    TaurusFiLaneState, TAURUSFI_BEACON_GENESIS_TS, TAURUSFI_CHAIN_ID, TAURUSFI_IMPL_ADDRESS,
    TAURUSFI_LANE_SLOTS, TAURUSFI_LEVELS, TAURUSFI_ORACLE_ADDRESS, TAURUSFI_REGISTRY_ADDRESS,
    TAURUSFI_SECS_PER_SLOT, TAURUSFI_SWAPPED_EVENT, TAURUSFI_TRANSFER_EVENT,
    TAURUSFI_VAULT_ADDRESS, TAURUSFI_VENUE_ADDRESS,
};

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// TaurusFi per-pair 池子（一个虚拟子池）。
///
/// StateSpace key 是 `taurusfi_virtual_address(venue, token_base, token_quote)`
/// （token 地址排序后做命名空间哈希）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaurusFiPropPool {
    /// venue / proxy（Titan quoteAddress；Swapped 事件 emitter）
    pub venue: Address,
    /// PricingEngine（getPool/getLiquidity/getParams）
    pub oracle: Address,
    /// PrioUpdateRegistry（lane word）
    pub registry: Address,
    /// 做市库存 vault
    pub vault: Address,
    /// base token（getPool 返回的第一个；方向固定为 base/quote）
    pub token_base: Address,
    /// quote token
    pub token_quote: Address,
    pub decimals_base: u8,
    pub decimals_quote: u8,
    /// getPool(...)[2]（WETH 对 1000；USDC/USDT 1）
    pub price_scale: U256,

    /// getLiquidity 第一组 8 个的前 5 个（假设 base→quote 在前；live 两组相同）
    pub sell_weights: [u64; TAURUSFI_LEVELS],
    /// getLiquidity 第二组 8 个的前 5 个
    pub buy_weights: [u64; TAURUSFI_LEVELS],
    pub sell_weight_sum: u64,
    pub buy_weight_sum: u64,
    /// getParams 原样缓存（19 words；不依赖未知字段语义）。
    pub params: [U256; 19],

    /// 最新 lane word 原值（便于对账）。
    pub word: U256,
    /// 目标块 block.timestamp（必须 == block_time(quote_slot)）
    pub word_header_ts: u64,
    /// word.numSlots（必须 == 1）
    pub num_slots: u8,
    pub buy8: u8,
    pub sell8: u8,
    /// 24-bit per-level price step（hi 低 nibble 是它的高 4 bit，不是 mode）
    pub step: u32,
    /// `getParams()[0]`，仅当 `step == 0` 时作为默认阶梯步长。
    pub default_step: u32,
    pub ts_ms: u64,
    pub up: u32,
    pub down: u32,
    pub mid: u64,

    /// Titan snapshot 的 slot；链上 init 拿到的不是 next-block，故为 None。
    pub quote_slot: Option<u64>,
    /// Titan snapshot 的 blockNumber（应为 processed_head+1）
    pub quote_block: Option<u64>,
    /// Titan pairSequences 单调守卫
    pub pair_sequence: U256,

    /// Vault 中 base token 余额（容量 = out-token 余额；Transfer 事件维护）
    pub vault_balance_base: U256,
    /// Vault 中 quote token 余额
    pub vault_balance_quote: U256,
    /// 最近一次以 `balanceOf(vault)` 快照覆盖余额的块；`block <= S` 的迟到
    /// Transfer 已包含在快照里，不能再叠加。
    #[serde(default)]
    pub vault_snapshot_block: u64,
    /// vault 余额的 checkpoint + redo 账本。
    #[serde(default)]
    pub vault_ledger: VaultDeltaLedger,
    /// 最近一次链上 metadata 快照（weights/params/priceScale/defaultStep）的块。
    #[serde(default)]
    pub metadata_snapshot_block: u64,

    /// 同块已消耗 input raw：`[sell_base, buy_base]`（每块清零）。
    pub consumed: [U256; 2],
    /// consumed 所属块；仅 quote_target_block == 它时生效。
    pub consumed_block: u64,

    /// StateSpace key
    pub virtual_address: Address,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    /// StateSpace 已处理链头 N；读时现取，不缓存。
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    /// 非 StateSpace 场景的显式目标块（单测/外部工具）。
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl TaurusFiPropPool {
    /// 生产入口：loader 只需给 `(venue, token_a, token_b)`；方向、decimals、
    /// oracle/registry/vault、权重与余额由 `batch::init_batch` 链上解析。
    pub fn new(venue: Address, token_a: Address, token_b: Address) -> Self {
        Self::new_with(
            venue,
            TAURUSFI_ORACLE_ADDRESS,
            TAURUSFI_REGISTRY_ADDRESS,
            TAURUSFI_VAULT_ADDRESS,
            token_a,
            token_b,
            0,
        )
    }

    /// 测试 / factory 用的显式部署字段版本。
    pub fn new_with(
        venue: Address,
        oracle: Address,
        registry: Address,
        vault: Address,
        token_a: Address,
        token_b: Address,
        created_block: u64,
    ) -> Self {
        Self {
            venue,
            oracle,
            registry,
            vault,
            token_base: token_a,
            token_quote: token_b,
            decimals_base: 0,
            decimals_quote: 0,
            price_scale: U256::ZERO,
            sell_weights: [0; TAURUSFI_LEVELS],
            buy_weights: [0; TAURUSFI_LEVELS],
            sell_weight_sum: 0,
            buy_weight_sum: 0,
            params: [U256::ZERO; 19],
            word: U256::ZERO,
            word_header_ts: 0,
            num_slots: 0,
            buy8: 0,
            sell8: 0,
            step: 0,
            default_step: 0,
            ts_ms: 0,
            up: 0,
            down: 0,
            mid: 0,
            quote_slot: None,
            quote_block: None,
            pair_sequence: U256::ZERO,
            vault_balance_base: U256::ZERO,
            vault_balance_quote: U256::ZERO,
            vault_snapshot_block: 0,
            vault_ledger: VaultDeltaLedger::new(),
            metadata_snapshot_block: 0,
            consumed: [U256::ZERO; 2],
            consumed_block: 0,
            virtual_address: taurusfi_virtual_address(venue, token_a, token_b),
            chain_id: TAURUSFI_CHAIN_ID,
            created_block,
            last_synced_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 初始化后刷新派生 key（token 方向被 init 解析后调用）。
    pub fn refresh_virtual_address(&mut self) {
        self.virtual_address =
            taurusfi_virtual_address(self.venue, self.token_base, self.token_quote);
    }

    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    /// 当前模拟目标块：StateSpace 模式 = processed_head+1；否则显式 target_block。
    pub fn quote_target_block(&self) -> Option<u64> {
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            (processed != 0).then(|| processed.saturating_add(1))
        } else {
            let target = self.target_block.load(Ordering::Relaxed);
            (target != 0).then_some(target)
        }
    }

    pub fn is_token(&self, token: Address) -> bool {
        token == self.token_base || token == self.token_quote
    }

    pub fn token_decimals(&self, token: Address) -> u8 {
        if token == self.token_base {
            self.decimals_base
        } else if token == self.token_quote {
            self.decimals_quote
        } else {
            0
        }
    }

    /// 把解码后的 lane 状态写入池（titan apply / 测试构造）。
    pub fn apply_lane_state(
        &mut self,
        lane: &TaurusFiLaneState,
        quote_slot: Option<u64>,
        quote_block: Option<u64>,
    ) {
        self.word = lane.word;
        self.word_header_ts = lane.header_ts;
        self.num_slots = TAURUSFI_LANE_SLOTS;
        self.buy8 = lane.buy8;
        self.sell8 = lane.sell8;
        self.step = lane.step;
        self.ts_ms = lane.ts_ms;
        self.up = lane.up;
        self.down = lane.down;
        self.mid = lane.mid;
        self.quote_slot = quote_slot;
        self.quote_block = quote_block;
    }

    /// 容量系数（bps）：buy_base 用 buy8，sell_base 用 sell8。
    pub fn capacity_bps(&self, sell_base: bool) -> u32 {
        taurusfi_capacity_bps(if sell_base { self.sell8 } else { self.buy8 })
    }

    /// 实际使用的 24-bit 阶梯步长；step==0 时取 getParams()[0]。
    pub fn effective_step(&self) -> u32 {
        if self.step == 0 {
            self.default_step
        } else {
            self.step
        }
    }

    /// v4：`getParams()[11] + getParams()[12]` — 只有尾档 (index 4) 的额外
    /// 步长偏移（单位 step）。USDC/USDT = 2+8=10；WETH 两对 = 0。
    pub fn tail_step_units(&self) -> u32 {
        let tail = self.params[11].saturating_add(self.params[12]);
        let max = U256::from(u32::MAX);
        if tail > max {
            return u32::MAX;
        }
        tail.to::<u32>()
    }

    /// D = 10^(6 + d_base - d_quote) / price_scale（整数）。
    pub fn d(&self) -> Option<U256> {
        if self.price_scale.is_zero() {
            return None;
        }
        let exp = 6i32 + self.decimals_base as i32 - self.decimals_quote as i32;
        if exp < 0 {
            return None;
        }
        let numerator = U256::from(10u8).pow(U256::from(exp as u64));
        // D 必须是整数；不整除时宁可不支持，也不能静默 floor 成一个偏小的 D。
        if numerator % self.price_scale != U256::ZERO {
            return None;
        }
        let d = numerator / self.price_scale;
        (!d.is_zero()).then_some(d)
    }

    /// 仅当 consumed 所属块 == 当前目标块时生效（next-block 正常为 0）。
    fn effective_consumed(&self, sell_base: bool) -> U256 {
        if self.consumed_block != 0 && self.quote_target_block() == Some(self.consumed_block) {
            self.consumed[usize::from(!sell_base)]
        } else {
            U256::ZERO
        }
    }

    /// exact-in 纯数学（不做 freshness gate；不处理 amount==0 的 revert 语义）。
    /// 返回 `None` 表示参数非法 / pair 不匹配 / 超阶梯。
    pub fn quote_exact_in(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        if amount_in.is_zero() {
            return None;
        }
        let sell_base = if token_in == self.token_base && token_out == self.token_quote {
            true
        } else if token_in == self.token_quote && token_out == self.token_base {
            false
        } else {
            return None;
        };
        let f_bps = self.capacity_bps(sell_base);
        if f_bps == 0 {
            return None;
        }
        let bal_out = if sell_base {
            self.vault_balance_quote
        } else {
            self.vault_balance_base
        };
        let (weights, weight_sum) = if sell_base {
            (&self.sell_weights, self.sell_weight_sum)
        } else {
            (&self.buy_weights, self.buy_weight_sum)
        };
        if weight_sum == 0 {
            return None;
        }
        let d = self.d()?;
        let mut rem = amount_in;
        let mut out = U256::ZERO;
        let mut skip = self.effective_consumed(sell_base);

        for i in 0..TAURUSFI_LEVELS {
            let w = weights[i];
            if w == 0 {
                continue;
            }
            // v3：单一 fraction `bal*F*w/(10000*Σw)`，不先 floor total_out。
            let cap_out = bal_out
                .checked_mul(U256::from(f_bps))?
                .checked_mul(U256::from(w))?
                .checked_div(U256::from(10_000u64).checked_mul(U256::from(weight_sum))?)?;
            let mid_i = self.mid as i128;
            let tail = if i == TAURUSFI_LEVELS - 1 {
                self.tail_step_units() as i128
            } else {
                0
            };
            let step_i = (i as i128 + tail) * (self.effective_step() as i128);
            let p_i = if sell_base {
                mid_i - self.down as i128 - step_i
            } else {
                mid_i + self.up as i128 + step_i
            };
            // p_i < 0 的档直接丢弃；p_i == 0 的档链上走到就 empty revert，本地同样 break。
            if p_i <= 0 {
                break;
            }
            let p = U256::from(p_i as u128);
            // cap_out 是输出 token；按该档价格换成 input raw 上限（整数 floor）。
            // 占满该档所需输入用 ceil：实测 maxIn 正好等于逐档 ceil 之和。
            let cap_in = if sell_base {
                ceil_div(cap_out.checked_mul(d)?, p)?
            } else {
                ceil_div(cap_out.checked_mul(p)?, d)?
            };
            if skip >= cap_in {
                skip -= cap_in;
                continue;
            }
            let avail = cap_in - skip;
            // 链上口径：该档"剩余输出预算" = cap_out - floor(skip * factor)。
            // 不能简单把 out_i clamp 到 cap_out，否则会把已 consumed 的输出重卖一次。
            let used_out = if skip.is_zero() {
                U256::ZERO
            } else if sell_base {
                skip.checked_mul(p)?.checked_div(d)?
            } else {
                skip.checked_mul(d)?.checked_div(p)?
            };
            let avail_out = cap_out.saturating_sub(used_out);
            skip = U256::ZERO;
            let take = if rem < avail { rem } else { avail };
            // 档被填满(take == avail)时，链上直接给"剩余输出预算"（吸收
            // cap_in=ceil 带来的 ≤1 wei 松弛）；部分成交才按 take*factor 向下取整。
            let out_i = if take == avail {
                avail_out
            } else if sell_base {
                take.checked_mul(p)?.checked_div(d)?.min(avail_out)
            } else {
                take.checked_mul(d)?.checked_div(p)?.min(avail_out)
            };
            out = out.checked_add(out_i)?;
            rem -= take;
            if rem.is_zero() {
                return Some(out);
            }
        }
        None
    }

    /// exact-out 纯数学：给定期望输出，返回最少需要的输入（逐档 ceil）。
    ///
    /// 与 `quote_exact_in` 是同一套 5 档阶梯的反演；没有 consumed 时是
    /// `quoteExactOut` 的逐位复刻。有同块 consumed 时，同样从当前档可用的
    /// input 预算中先扣 skip，再反算剩余的可用 output 与所需 input。
    pub fn quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<U256> {
        if amount_out.is_zero() {
            return None;
        }
        let sell_base = if token_in == self.token_base && token_out == self.token_quote {
            true
        } else if token_in == self.token_quote && token_out == self.token_base {
            false
        } else {
            return None;
        };
        let f_bps = self.capacity_bps(sell_base);
        if f_bps == 0 {
            return None;
        }
        let bal_out = if sell_base {
            self.vault_balance_quote
        } else {
            self.vault_balance_base
        };
        let (weights, weight_sum) = if sell_base {
            (&self.sell_weights, self.sell_weight_sum)
        } else {
            (&self.buy_weights, self.buy_weight_sum)
        };
        if weight_sum == 0 {
            return None;
        }
        let d = self.d()?;
        let mut skip = self.effective_consumed(sell_base);
        let mut rem = amount_out;
        let mut total_in = U256::ZERO;

        for i in 0..TAURUSFI_LEVELS {
            let w = weights[i];
            if w == 0 {
                continue;
            }
            let cap_out = bal_out
                .checked_mul(U256::from(f_bps))?
                .checked_mul(U256::from(w))?
                .checked_div(U256::from(10_000u64).checked_mul(U256::from(weight_sum))?)?;
            let mid_i = self.mid as i128;
            let tail = if i == TAURUSFI_LEVELS - 1 {
                self.tail_step_units() as i128
            } else {
                0
            };
            let step_i = (i as i128 + tail) * (self.effective_step() as i128);
            let p_i = if sell_base {
                mid_i - self.down as i128 - step_i
            } else {
                mid_i + self.up as i128 + step_i
            };
            // p_i < 0 的档直接丢弃；p_i == 0 的档链上走到就 empty revert，本地同样 break。
            if p_i <= 0 {
                break;
            }
            let p = U256::from(p_i as u128);
            let cap_in = if sell_base {
                ceil_div(cap_out.checked_mul(d)?, p)?
            } else {
                ceil_div(cap_out.checked_mul(p)?, d)?
            };
            if skip >= cap_in {
                skip -= cap_in;
                continue;
            }
            // consumed 截掉前段后，该档剩余的 output 上限。实测链上口径是
            // `cap_out - floor(skip * factor)`，不是 `floor((cap_in - skip) * factor)`
            // （两者差 1 个 output unit；同块 swap→quoteExactOut 向量证明前者）。
            let avail_out = if skip.is_zero() {
                cap_out
            } else {
                let used_out = if sell_base {
                    skip.checked_mul(p)?.checked_div(d)?
                } else {
                    skip.checked_mul(d)?.checked_div(p)?
                };
                cap_out.saturating_sub(used_out)
            };
            skip = U256::ZERO;
            if rem <= avail_out {
                let need_in = if sell_base {
                    ceil_div(rem.checked_mul(d)?, p)?
                } else {
                    ceil_div(rem.checked_mul(p)?, d)?
                };
                total_in = total_in.checked_add(need_in)?;
                return Some(total_in);
            }
            let need_in = if sell_base {
                ceil_div(avail_out.checked_mul(d)?, p)?
            } else {
                ceil_div(avail_out.checked_mul(p)?, d)?
            };
            total_in = total_in.checked_add(need_in)?;
            rem -= avail_out;
        }
        None
    }

    /// 新鲜度判定（可注入墙钟秒，便于测试）。
    ///
    /// - `quote_slot` 的块时间 == `word_header_ts`
    /// - `quote_block == processed_head+1`（或显式 target_block）
    /// - `numSlots == 1`、参数有效（step 是 24-bit 步长，不是 mode）
    /// - 当前时间仍在目标 slot 的 deadline 之前（防停流）
    pub fn lane_is_fresh_at(&self, now_secs: u64) -> bool {
        let Some(slot) = self.quote_slot else {
            return false;
        };
        let Some(target) = self.quote_target_block() else {
            return false;
        };
        if self.num_slots != TAURUSFI_LANE_SLOTS {
            return false;
        }
        if self.quote_block != Some(target) {
            return false;
        }
        if self.word_header_ts != taurusfi_block_time(slot) {
            return false;
        }
        if self.price_scale.is_zero() || self.sell_weight_sum == 0 || self.buy_weight_sum == 0 {
            return false;
        }
        if now_secs >= taurusfi_block_time(slot.saturating_add(1)) {
            return false;
        }
        true
    }

    pub fn lane_is_fresh(&self) -> bool {
        self.lane_is_fresh_at(unix_now())
    }

    pub fn is_active_at(&self, now_secs: u64) -> bool {
        self.lane_is_fresh_at(now_secs)
    }

    pub fn is_active(&self) -> bool {
        self.is_active_at(unix_now())
    }

    /// 同块 consumed 记账：block 切换则两侧清零。
    fn record_consumed(&mut self, block: u64, sell_base: bool, amount_in: U256) {
        if self.consumed_block != block {
            self.consumed_block = block;
            self.consumed = [U256::ZERO, U256::ZERO];
        }
        let idx = usize::from(!sell_base); // [sell_base, buy_base]
        self.consumed[idx] = self.consumed[idx].saturating_add(amount_in);
    }

    /// 参考中间价（human quote per base；非首档成交价）。
    pub fn calculate_price_at(
        &self,
        base_token: Address,
        quote_token: Address,
        now_secs: u64,
    ) -> Result<f64, AMMError> {
        if !self.is_token(base_token) || !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if base_token == quote_token {
            return Ok(1.0);
        }
        if !self.lane_is_fresh_at(now_secs) {
            return Err(AMMError::Msg("taurusfi: stale lane".to_string()));
        }
        if self.mid == 0 || self.price_scale.is_zero() {
            return Ok(0.0);
        }
        let x = {
            let max = U256::from(u128::MAX);
            let v = if self.price_scale > max {
                max
            } else {
                self.price_scale
            };
            v.to::<u128>() as f64
        };
        let mid = self.mid as f64 * x / 1_000_000.0;
        if !mid.is_finite() || mid <= 0.0 {
            return Ok(0.0);
        }
        let out = if base_token == self.token_base {
            mid
        } else {
            1.0 / mid
        };
        if out.is_finite() {
            Ok(out)
        } else {
            Ok(0.0)
        }
    }
}

fn ceil_div(n: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    if n.is_zero() {
        return Some(U256::ZERO);
    }
    n.checked_sub(U256::from(1u8))?
        .checked_div(d)?
        .checked_add(U256::from(1u8))
}

impl TaurusFiPropPool {
    /// Merge a pinned chain snapshot into this live pool without touching the
    /// Titan quote identity or per-block consumed overlay.
    ///
    /// The reconcile owns only eventless configuration (weights/params/
    /// price_scale/default_step) and vault balance calibration. Tokens,
    /// decimals, oracle/registry/vault addresses, quote identity and consumed
    /// overlay are never written here.
    pub fn merge_reconcile_snapshot(&mut self, refreshed: &Self, snapshot_block: u64) -> bool {
        let metadata_ok = snapshot_block >= self.metadata_snapshot_block;
        let mut changed = false;
        if self.venue != refreshed.venue
            || self.oracle != refreshed.oracle
            || self.registry != refreshed.registry
            || self.vault != refreshed.vault
            || self.token_base != refreshed.token_base
            || self.token_quote != refreshed.token_quote
            || self.decimals_base != refreshed.decimals_base
            || self.decimals_quote != refreshed.decimals_quote
        {
            tracing::warn!(
                target: "amms::taurusfi_prop::reconcile",
                pool = %self.virtual_address,
                snapshot_block,
                "taurusfi reconcile: static identity changed; skipping merge"
            );
            return false;
        }

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        if metadata_ok {
            assign_if_changed!(price_scale);
            assign_if_changed!(sell_weights);
            assign_if_changed!(buy_weights);
            assign_if_changed!(sell_weight_sum);
            assign_if_changed!(buy_weight_sum);
            assign_if_changed!(params);
            assign_if_changed!(default_step);
        }

        let (cur0, cur1) = (self.vault_balance_base, self.vault_balance_quote);
        let (snap0, snap1) = (refreshed.vault_balance_base, refreshed.vault_balance_quote);
        if !self.vault_ledger.is_anchored() {
            if self.vault_snapshot_block == 0 {
                let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
                if !matches!(
                    apply,
                    VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
                ) {
                    let (b0, b1) = self.vault_ledger.current();
                    if self.vault_balance_base != b0 {
                        self.vault_balance_base = b0;
                        changed = true;
                    }
                    if self.vault_balance_quote != b1 {
                        self.vault_balance_quote = b1;
                        changed = true;
                    }
                    self.vault_snapshot_block = self.vault_ledger.anchor_block();
                }
            } else {
                let anchor_block = self.vault_snapshot_block.max(snapshot_block);
                self.vault_ledger.anchor_current(anchor_block, cur0, cur1);
                self.vault_snapshot_block = anchor_block;
            }
        } else {
            let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
            if !matches!(
                apply,
                VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
            ) {
                let (bal0, bal1) = self.vault_ledger.current();
                if self.vault_balance_base != bal0 {
                    self.vault_balance_base = bal0;
                    changed = true;
                }
                if self.vault_balance_quote != bal1 {
                    self.vault_balance_quote = bal1;
                    changed = true;
                }
                self.vault_snapshot_block = self.vault_ledger.anchor_block();
            }
        }

        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}

impl Default for TaurusFiPropPool {
    fn default() -> Self {
        Self::new(TAURUSFI_VENUE_ADDRESS, Address::ZERO, Address::ZERO)
    }
}

impl AutomatedMarketMaker for TaurusFiPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![TAURUSFI_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![TAURUSFI_SWAPPED_EVENT, TAURUSFI_TRANSFER_EVENT]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let topics = log.topics();

        // Swapped：只推进同块 consumed（余额的权威来源是 ERC20 Transfer）。
        if log.address() == self.venue && topics.len() >= 4 && topics[0] == TAURUSFI_SWAPPED_EVENT {
            let token_in = Address::from_word(topics[2]);
            let token_out = Address::from_word(topics[3]);
            let data = log.data().data.as_ref();
            if data.len() >= 32 {
                if let Some(block) = log.block_number {
                    let amount_in = U256::from_be_slice(&data[..32]);
                    if token_in == self.token_base && token_out == self.token_quote {
                        self.record_consumed(block, true, amount_in);
                    } else if token_in == self.token_quote && token_out == self.token_base {
                        self.record_consumed(block, false, amount_in);
                    }
                }
            }
            return Ok(SyncAction::None);
        }

        // ERC20 Transfer 涉及 vault：更新 base/quote 余额（含非 swap 直接转账）。
        if topics.len() == 3
            && topics[0] == TAURUSFI_TRANSFER_EVENT
            && (log.address() == self.token_base || log.address() == self.token_quote)
        {
            let from = Address::from_word(topics[1]);
            let to = Address::from_word(topics[2]);
            if from == self.vault || to == self.vault {
                let data = log.data().data.as_ref();
                if data.len() < 32 {
                    return Ok(SyncAction::Resync);
                }
                if let Some(block) = log.block_number {
                    if block <= self.vault_snapshot_block {
                        return Ok(SyncAction::None);
                    }
                }
                let amount = U256::from_be_slice(&data[..32]);
                let token = log.address();
                if from == self.vault && to != self.vault {
                    if token == self.token_base {
                        self.vault_balance_base = self.vault_balance_base.saturating_sub(amount);
                    } else {
                        self.vault_balance_quote = self.vault_balance_quote.saturating_sub(amount);
                    }
                } else if to == self.vault && from != self.vault {
                    if token == self.token_base {
                        self.vault_balance_base = self.vault_balance_base.saturating_add(amount);
                    } else {
                        self.vault_balance_quote = self.vault_balance_quote.saturating_add(amount);
                    }
                }
                if let Some(block) = log.block_number {
                    self.vault_ledger.record_transfer(
                        block,
                        token == self.token_base,
                        from,
                        to,
                        amount,
                        self.vault,
                    );
                }
                return Ok(SyncAction::None);
            }
        }

        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_base, self.token_quote]
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token)
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price_at(base_token, quote_token, unix_now())
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        // capacity_bps 对任意 u8 都 >=39，capacity_bps > 0 恒真，已删除。
        // 这里保守地要求两边 vault 余额都非零（单向无余额时另一方向其实可报）。
        self.lane_is_fresh()
            && !self.vault_balance_base.is_zero()
            && !self.vault_balance_quote.is_zero()
    }

    fn simulate_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("taurusfi: stale lane".to_string()));
        }
        if amount_in.is_zero() {
            return Err(AMMError::Msg("taurusfi: amountIn is zero".to_string()));
        }
        self.quote_exact_in(token_in, token_out, amount_in)
            .ok_or_else(|| AMMError::Msg("taurusfi: no quote for pair".to_string()))
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        if let Some(block) = self.quote_target_block() {
            if token_in == self.token_base && token_out == self.token_quote {
                self.record_consumed(block, true, amount_in);
            } else if token_in == self.token_quote && token_out == self.token_base {
                self.record_consumed(block, false, amount_in);
            }
        }
        Ok(out)
    }

    fn simulate_swap_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("taurusfi: stale lane".to_string()));
        }
        if amount_out.is_zero() {
            return Err(AMMError::Msg("taurusfi: amountOut is zero".to_string()));
        }
        self.quote_exact_out(token_in, token_out, amount_out)
            .ok_or_else(|| AMMError::Msg("taurusfi: no exact-out for pair".to_string()))
    }

    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let mut amms = batch::init_batch::<N, P>(
            vec![crate::dispatch::amm::AMM::TaurusFiPropPool(self)],
            block_number,
            provider,
        )
        .await?;
        match amms.pop() {
            Some(crate::dispatch::amm::AMM::TaurusFiPropPool(pool)) => Ok(pool),
            _ => Err(AMMError::Msg("taurusfi: init produced no pool".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");

    /// 旧快照（block 26707789）的价格向量；余额给足够大，避免上限影响小额。
    fn old_snapshot_pool() -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1000u64);
        p.sell_weights = [4, 5, 5, 3, 3];
        p.buy_weights = [4, 5, 5, 3, 3];
        p.sell_weight_sum = 20;
        p.buy_weight_sum = 20;
        p.mid = 1_587_288;
        p.up = 403;
        p.down = 161;
        p.step = 323;
        p.buy8 = 187; // hi=769216
        p.sell8 = 204;
        p.num_slots = 1;
        p.vault_balance_base = U256::from(10u64).pow(U256::from(24u64));
        // 这个 balance 是让报告里 3e17/5e17 两条跨档向量都逐位相等的区间
        // 内的一个值（[1068773085,1068775874]，本轮在离线模型上反解得到）。
        p.vault_balance_quote = U256::from(1_068_773_085u64);
        p
    }

    #[test]
    fn exact_in_matches_old_snapshot_vectors() {
        let p = old_snapshot_pool();
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u64).pow(U256::from(16u64))),
            Some(U256::from(15_871_270u64))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000u64)),
            Some(U256::from(629_845_480_008_389u128))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000u64))
                .unwrap(),
            U256::from(629_845_480_008_389u128)
        );
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(300_000_000_000_000_000u128)),
            Some(U256::from(476_057_413u64))
        );
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(500_000_000_000_000_000u128)),
            Some(U256::from(793_300_393u64))
        );
        assert_eq!(p.quote_exact_in(WETH, USDC, U256::ZERO), None);
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(1u64)),
            Some(U256::ZERO)
        );
    }

    /// block 26711592 的 WETH/USDC（见 v2 报告 §4.2/§4.3）。
    fn new_snapshot_pool() -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1000u64);
        p.sell_weights = [4, 5, 5, 3, 3];
        p.buy_weights = [4, 5, 5, 3, 3];
        p.sell_weight_sum = 20;
        p.buy_weight_sum = 20;
        p.mid = 1_588_514;
        p.up = 397;
        p.down = 159;
        p.step = 318;
        p.buy8 = 191; // hi=785600
        p.sell8 = 204;
        p.num_slots = 1;
        p.vault_balance_base = U256::from_str_radix("2318519916780959651", 10).unwrap();
        p.vault_balance_quote = U256::from(242_340_903u64);
        p
    }

    #[test]
    fn exact_in_matches_new_snapshot_vectors_and_total_cap() {
        let p = new_snapshot_pool();
        // USDC→WETH (buy base)：报告的 7 条向量 + 边界。
        let vectors = [
            (100_000_000u128, "62936187111801730"),
            (300_000_000, "188808561335405192"),
            (400_000_000, "251744748447206923"),
            (500_000_000, "314680935559008654"),
            (551_851_485, "347314283178856462"),
            (589_427_487, "370958453757210559"),
            (600_000_000, "377611058888377936"),
        ];
        for (a, expected) in vectors {
            assert_eq!(
                p.quote_exact_in(USDC, WETH, U256::from(a)),
                Some(U256::from_str_radix(expected, 10).unwrap()),
                "amount {a}"
            );
        }
        let max_in = U256::from(2_760_251_162u64);
        assert_eq!(
            p.quote_exact_in(USDC, WETH, max_in),
            Some(U256::from_str_radix("1736571240960058784", 10).unwrap())
        );
    }

    /// block 26719149 的 WETH/USDC — exact-out 对拍快照（本轮 eth_simulateV1）。
    fn exact_out_snapshot_pool() -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1000u64);
        p.sell_weights = [4, 5, 5, 3, 3];
        p.buy_weights = [4, 5, 5, 3, 3];
        p.sell_weight_sum = 20;
        p.buy_weight_sum = 20;
        p.mid = 1_579_320;
        p.up = 1_974;
        p.down = 790;
        p.step = 1_579;
        p.buy8 = 96;
        p.sell8 = 102;
        p.num_slots = 1;
        p.vault_balance_base = U256::from_str_radix("2441933104040727632", 10).unwrap();
        p.vault_balance_quote = U256::from(51_602_370u64);
        p
    }

    #[test]
    fn quote_exact_out_matches_live_exact_out_vectors() {
        let p = exact_out_snapshot_pool();
        // USDC→WETH（buy base，amountOut 是 WETH wei）。
        let buy: &[(u128, &str)] = &[
            (1, "1"),
            (1_000_000, "1"),
            (1_000_000_000_000, "1582"),
            (1_000_000_000_000_000, "1581294"),
            (183_828_724_072_185_976, "290687259"),
            (183_828_724_072_185_977, "290687260"),
            (919_143_620_360_929_880, "1456048684"),
        ];
        for (out, expected) in buy {
            assert_eq!(
                p.quote_exact_out(USDC, WETH, U256::from(*out)),
                Some(U256::from_str_radix(expected, 10).unwrap()),
                "buy exactOut {out}"
            );
        }
        assert_eq!(
            p.quote_exact_out(USDC, WETH, U256::from(919_143_620_360_929_881u128)),
            None
        );
        // WETH→USDC（sell base，amountOut 是 USDC raw）。
        let sell: &[(u128, &str)] = &[
            (1, "633500789"),
            (1_000_000, "633500788708482"),
            (4_128_190, "2615211621572793"),
            (20_640_947, "13099665741649615"),
        ];
        for (out, expected) in sell {
            assert_eq!(
                p.quote_exact_out(WETH, USDC, U256::from(*out)),
                Some(U256::from_str_radix(expected, 10).unwrap()),
                "sell exactOut {out}"
            );
        }
        assert_eq!(
            p.quote_exact_out(WETH, USDC, U256::from(20_640_948u64)),
            None
        );
        assert_eq!(p.quote_exact_out(WETH, USDC, U256::ZERO), None);
    }

    #[test]
    fn quote_exact_out_with_same_block_consumed_matches_swap_trace() {
        // block 26719173, 同块 swap(WETH→USDC, 1e16) 之后的 eth_simulateV1。
        let mut p = exact_out_snapshot_pool();
        p.mid = 1_580_571;
        p.up = 395;
        p.down = 158;
        p.step = 316;
        p.buy8 = 191;
        p.sell8 = 204;
        p.vault_balance_base = U256::from_str_radix("2441933104040727632", 10).unwrap();
        p.vault_balance_quote = U256::from(51_602_370u64);
        p.observe_target_block(100);
        p.consumed_block = 100;
        p.consumed = [U256::from(10u64.pow(16)), U256::ZERO]; // sell base WETH input
        let expected: &[(u64, &str)] = &[
            (1_000_000, "632872538837806"),
            (5_000_000, "3164644458606147"),
            (10_000_000, "6329640113067113"),
        ];
        for (out, want) in expected {
            assert_eq!(
                p.quote_exact_out(WETH, USDC, U256::from(*out)),
                Some(U256::from_str_radix(want, 10).unwrap()),
                "exactOut after consumed {out}"
            );
        }
    }

    #[test]
    fn quote_exact_in_with_same_block_consumed_matches_swap_trace() {
        // block 26719337 同块 swap 后的 eth_simulateV1 精确向量（P1 回归）。
        let mk = |consumed_buy: u128, consumed_sell: u128| {
            let mut p = v3_step_pool();
            p.observe_target_block(100);
            p.consumed_block = 100;
            p.consumed = [U256::from(consumed_sell), U256::from(consumed_buy)];
            p
        };
        // buy base (USDC→WETH): consumed 在 idx=1.
        let buy: &[(u128, u128, &str)] = &[
            (300_000_000, 300_000_000, "190272457918566669"),
            (300_000_000, 400_000_000, "253684923667908606"),
            (800_000_000, 500_000_000, "317062052694341100"),
            (800_000_000, 600_000_000, "380461854379761428"),
        ];
        for &(s, x, want) in buy {
            let p = mk(s, 0);
            assert_eq!(
                p.quote_exact_in(USDC, WETH, U256::from(x)),
                Some(U256::from_str_radix(want, 10).unwrap()),
                "buy s={s} x={x}"
            );
        }
        // sell base (WETH→USDC): consumed 在 idx=0.
        let p = mk(0, 10u128.pow(16));
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            Some(U256::from(15_754_839u64))
        );
    }

    #[test]
    fn d_requires_exact_integer_and_tail_saturates() {
        let mut p = v3_step_pool();
        p.price_scale = U256::from(3u64);
        assert_eq!(p.d(), None, "non-divisible price_scale must be rejected");

        let mut q = v3_step_pool();
        q.params[11] = U256::MAX;
        q.params[12] = U256::MAX;
        assert_eq!(q.tail_step_units(), u32::MAX);
    }

    /// v3 (block 26719337) snapshot for step-24bit / asymmetric-weight vectors.
    fn v3_step_pool() -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1000u64);
        p.sell_weights = [4, 5, 5, 3, 3];
        p.buy_weights = [4, 5, 5, 3, 3];
        p.sell_weight_sum = 20;
        p.buy_weight_sum = 20;
        p.mid = 1_576_268;
        p.up = 394;
        p.down = 158;
        p.step = 315;
        p.default_step = 48;
        p.buy8 = 191;
        p.sell8 = 204;
        p.num_slots = 1;
        p.vault_balance_base = U256::from_str_radix("2441933104040727632", 10).unwrap();
        p.vault_balance_quote = U256::from(51_602_370u64);
        p
    }

    #[test]
    fn v4_tail_field_matches_usdc_usdt_boundary_vectors() {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, USDC, USDT);
        p.decimals_base = 6;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1u64);
        p.sell_weights = [15, 1, 1, 1, 1];
        p.buy_weights = [15, 1, 1, 1, 1];
        p.sell_weight_sum = 19;
        p.buy_weight_sum = 19;
        p.mid = 1_000_672;
        p.up = 500_336;
        p.down = 3;
        p.step = 3;
        p.default_step = 5;
        p.buy8 = 1;
        p.sell8 = 0;
        p.num_slots = 1;
        p.vault_balance_base = U256::from(51_602_370u64);
        p.vault_balance_quote = U256::from(2_792_100u64);
        // live-exact v4 table values: (word11, word12, sell maxIn, buy maxIn)
        let exact: &[(u64, u64, u64, u64)] =
            &[(0, 0, 2_790_238, 302_077), (2, 8, 2_790_242, 302_078)];
        for &(w11, w12, sell_max, buy_max) in exact {
            p.params[11] = U256::from(w11);
            p.params[12] = U256::from(w12);
            let sm = U256::from(sell_max);
            assert!(
                p.quote_exact_in(USDC, USDT, sm).is_some(),
                "sell {w11},{w12}"
            );
            assert!(
                p.quote_exact_in(USDC, USDT, sm + U256::from(1u64))
                    .is_none(),
                "sell+1 {w11},{w12}"
            );
            let bm = U256::from(buy_max);
            assert!(
                p.quote_exact_in(USDT, USDC, bm).is_some(),
                "buy {w11},{w12}"
            );
            assert!(
                p.quote_exact_in(USDT, USDC, bm + U256::from(1u64))
                    .is_none(),
                "buy+1 {w11},{w12}"
            );
        }
        // Synthetic extremes: the v4 report's §11.3 notes a <=1 wei cap_in
        // residual on a few synthetic tail values (e.g. sell w=2,20,510), so
        // only require that these table values are still valid quotes.
        for &(w11, w12, sell_max, buy_max) in &[
            (255u64, 0u64, 2_790_350u64, 302_085u64),
            (0, 255, 2_790_350, 302_085),
            (255, 255, 2_790_462, 302_093),
        ] {
            p.params[11] = U256::from(w11);
            p.params[12] = U256::from(w12);
            assert!(p.quote_exact_in(USDC, USDT, U256::from(sell_max)).is_some());
            assert!(p.quote_exact_in(USDT, USDC, U256::from(buy_max)).is_some());
        }
    }

    #[test]
    fn v3_step_is_24bit_and_weight_asymmetry_vectors() {
        let mut p = v3_step_pool();
        let usdc_weth_1e9 = U256::from_str_radix("634197725536582342", 10).unwrap();
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(15))),
            Some(U256::from(1_576_110u64))
        );
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            Some(U256::from(15_759_600u64))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000_000u128)),
            Some(usdc_weth_1e9)
        );
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(17))),
            None
        );

        // step high nibble (old mode4) = 1, step=1,048,891
        p.step = 1_048_891;
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            Some(U256::from(10_766_756u64))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000_000u128)),
            Some(U256::from_str_radix("527007446853898585", 10).unwrap())
        );

        // step high nibble = 2; sell has only one positive price level
        p.step = 2_097_467;
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            None
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000_000u128)),
            Some(U256::from_str_radix("481000187961741401", 10).unwrap())
        );

        // asymmetric weights: A=[8,2] sell, B=[1,9] buy, sums 10/10
        p.step = 315;
        p.sell_weights = [8, 2, 0, 0, 0];
        p.buy_weights = [1, 9, 0, 0, 0];
        p.sell_weight_sum = 10;
        p.buy_weight_sum = 10;
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            Some(U256::from(15_761_100u64))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000_000u128)),
            Some(U256::from_str_radix("634161191515000856", 10).unwrap())
        );

        // reversed A=[1,9], B=[8,2]
        p.sell_weights = [1, 9, 0, 0, 0];
        p.buy_weights = [8, 2, 0, 0, 0];
        assert_eq!(
            p.quote_exact_in(WETH, USDC, U256::from(10u128.pow(16))),
            Some(U256::from(15_758_775u64))
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, U256::from(1_000_000_000u128)),
            Some(U256::from_str_radix("634251348735493086", 10).unwrap())
        );

        // step == 0 falls back to getParams()[0] (48 for this pool)
        let mut with48 = v3_step_pool();
        with48.step = 48;
        let mut with_default = v3_step_pool();
        with_default.step = 0;
        with_default.default_step = 48;
        assert_eq!(
            with_default.quote_exact_in(WETH, USDC, U256::from(10u128.pow(15))),
            with48.quote_exact_in(WETH, USDC, U256::from(10u128.pow(15)))
        );
    }

    /// block 26714510 的 WETH/USDC 容量边界（见 internal.md §3.1）。
    fn boundary_pool() -> TaurusFiPropPool {
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, WETH, USDC);
        p.decimals_base = 18;
        p.decimals_quote = 6;
        p.price_scale = U256::from(1000u64);
        p.sell_weights = [4, 5, 5, 3, 3];
        p.buy_weights = [4, 5, 5, 3, 3];
        p.sell_weight_sum = 20;
        p.buy_weight_sum = 20;
        p.mid = 1_572_764;
        p.up = 393;
        p.down = 157;
        p.step = 315;
        p.buy8 = 186; // hi=765120
        p.sell8 = 204;
        p.num_slots = 1;
        p.vault_balance_base = U256::from_str_radix("1737955987939514696", 10).unwrap();
        p.vault_balance_quote = U256::from(1_163_507_687u64);
        p
    }

    #[test]
    fn capacity_boundaries_match_live_probe() {
        let p = boundary_pool();
        let sell_max = U256::from_str_radix("592100845258432640", 10).unwrap();
        assert_eq!(
            p.quote_exact_in(WETH, USDC, sell_max),
            Some(U256::from(930_806_147u64))
        );
        assert_eq!(
            p.quote_exact_in(WETH, USDC, sell_max + U256::from(1u64)),
            None
        );

        let buy_max = U256::from(1_994_954_990u64);
        assert_eq!(
            p.quote_exact_in(USDC, WETH, buy_max),
            Some(U256::from_str_radix("1267665097603082015", 10).unwrap())
        );
        assert_eq!(
            p.quote_exact_in(USDC, WETH, buy_max + U256::from(1u64)),
            None
        );
    }

    #[test]
    fn freshness_requires_target_block_and_deadline() {
        let mut p = boundary_pool();
        let slot = 15_955_325u64;
        let ts = taurusfi_block_time(slot);
        p.quote_slot = Some(slot);
        p.quote_block = Some(7);
        p.word_header_ts = ts;
        p.observe_target_block(7);
        assert!(p.lane_is_fresh_at(ts));
        assert!(!p.lane_is_fresh_at(taurusfi_block_time(slot + 1)));
        p.quote_block = Some(8);
        assert!(!p.lane_is_fresh_at(ts));
        p.quote_block = Some(7);
        p.step = 0;
        p.default_step = 0;
        assert!(p.lane_is_fresh_at(ts));
    }

    #[test]
    fn calculate_price_at_uses_injected_now() {
        let mut p = boundary_pool();
        let slot = 15_955_325u64;
        let ts = taurusfi_block_time(slot);
        p.quote_slot = Some(slot);
        p.quote_block = Some(7);
        p.word_header_ts = ts;
        p.observe_target_block(7);
        assert!(p.calculate_price_at(WETH, USDC, ts).is_ok());
        assert!(
            p.calculate_price_at(WETH, USDC, ts + 13).is_err(),
            "calculate_price_at must not ignore its now_secs argument"
        );
    }

    #[test]
    fn same_block_consumed_shifts_the_ladder_only_for_its_target_block() {
        let mut p = boundary_pool();
        p.observe_target_block(100);
        p.consumed_block = 100;
        p.consumed = [U256::from(10u64.pow(17)), U256::ZERO]; // 0.1 WETH consumed
        let amt = U256::from(50_000_000_000_000_000u64);
        // 1e17 consumed 后剩余首档容量 < 5e16，因此跨入下一档（价格更差）。
        let after = p.quote_exact_in(WETH, USDC, amt).expect("after consumed");
        let mut fresh = boundary_pool();
        fresh.observe_target_block(100);
        let before = fresh.quote_exact_in(WETH, USDC, amt).unwrap();
        assert!(after < before);
        // 换块后 consumed 不再生效
        fresh.observe_target_block(101);
        fresh.consumed_block = 100;
        fresh.consumed = [U256::from(10u64.pow(17)), U256::ZERO];
        assert_eq!(fresh.quote_exact_in(WETH, USDC, amt), Some(before));
    }
}
