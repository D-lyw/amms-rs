//! # Fermi propAMM（Ethereum 主网）
//!
//! 架构、数据流、同步与模拟逻辑详见 `docs/fermi_prop/internal.md`（长期维护必读）。
//!
//! Fermi 是 Ethereum 主网 PropAMM 中交易量最大的 venue：链下做市引擎经 Titan
//! 私有流高频更新 registry lane 报价（链上看不到），链上只保留"有吃单时才落块"
//! 的稀疏快照。本地实时同步采用**双数据源**：
//!
//! - Titan 流（`state_space::titan_stream`）：lane 报价 + 余额 override 实时快照，
//!   最新者胜（slot 单调守卫）；
//! - 链上事件（newHeads → logs）：pair 生命周期（PairRegistered/Unregistered/ActiveSet）、
//!   wrapper Swapped 成交对账、vault ERC20 Transfer 余额对账、registry 上链校准。
//!
//! 池实例粒度为 **per-pair**：一个 `FermiPropPool` = 一个有序 (tokenA, tokenB)，
//! `virtual_address` 为 StateSpace key；同一 engine 部署下多实例共享全局状态
//! （lane 报价、PairParams、vault 余额）。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, I256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tracing::instrument;

use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    error::AMMError,
    vault_delta_ledger::{VaultDeltaLedger, VaultLedgerApply},
};
use crate::dispatch::amm::AMM;

mod batch;
pub use batch::{fetch_reconcile_snapshot, FermiReconcileSnapshot};
pub mod factory;
pub mod titan;
pub mod types;

pub use types::{
    fermi_engine_last_trade_slot, fermi_lane_index, fermi_last_trade_slot, fermi_max_output_slot,
    fermi_oracle_decimals_slot, fermi_oracle_lane_base_slot, fermi_oracle_max_output_slot,
    fermi_oracle_meta_slot, fermi_oracle_price_slot, fermi_registry_lane_slot,
    fermi_virtual_address, sorted_tokens, FermiCurveSegment, FermiDeployment, FermiLane,
    FermiPairParams, IFermiERC20, IFermiEngine, IFermiRegistry, ERC20_TRANSFER_EVENT,
    FERMI_CHAIN_ID, FERMI_ORACLE_ADDRESS, FERMI_PAIR_ACTIVE_SET_EVENT, FERMI_PAIR_REGISTERED_EVENT,
    FERMI_PAIR_UNREGISTERED_EVENT, FERMI_ROUTER_ADDRESS, FERMI_SWAPPED_EVENT,
    FERMI_V1_ENGINE_ADDRESS, FERMI_V1_REGISTRY_ADDRESS, FERMI_V1_SWAPPER_ADDRESS,
    FERMI_V1_WRAPPER_ADDRESS, FERMI_VAULT_ADDRESS,
};

// ============================================================================
// 常量
// ============================================================================

/// 默认 swap gas 估计。
pub const DEFAULT_SWAP_GAS: u64 = 400_000;
/// lane 价格 E8 定点缩放基数。
pub const FERMI_PRICE_E8_SCALE: u128 = 100_000_000;

// ============================================================================
// FermiPropPool
// ============================================================================

/// Fermi propAMM 池子（per-pair 实例）。
///
/// 对外以"具体 token pair"呈现：StateSpace 中一个实例 = 一个可交易对，
/// `virtual_address` 为 StateSpace key（与 Caliber/BinaryFi 虚拟子池同款）。
/// 实例内部保存该 pair 的 lane 报价、曲线参数与共享金库余额。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FermiPropPool {
    /// Oracle / pricing engine 地址（pair 生命周期事件、lane 存储与 quote 核心）
    pub oracle_address: Address,
    /// Router / Titan quote address（执行层、Swapped 事件源）
    pub router_address: Address,
    /// trader vault 地址（全部 pair 共享流动性金库）
    pub vault_address: Address,
    /// 报价方向基准资产 token A（baseAsset；Oracle 报价方向）
    pub token_a: Address,
    /// 报价方向计价资产 token B（quoteAsset；1 token_a = lane.fair_price_e8/1e8 token_b）
    pub token_b: Address,
    /// token A 精度（decimals）
    pub decimals_a: u8,
    /// token B 精度
    pub decimals_b: u8,
    /// StateSpace key（虚拟子池地址）
    pub virtual_address: Address,
    /// lane 索引：`keccak256(abi.encode(tokenA, tokenB))`
    pub lane_index: B256,
    /// pair 曲线参数（engine `getPairParams`）
    pub pair_params: FermiPairParams,
    /// lane 报价状态（fair_price_e8 / update_block / flag + 打包 a/b）
    pub lane: FermiLane,
    /// Titan v2 的 per-pair quote sequence 单调守卫值。
    pub pair_sequence: U256,
    /// pair 是否活跃（engine isActive / PairActiveSet 事件）
    pub active: bool,
    /// 共享金库余额（token 地址 → 余额；全部 pair 共用同一金库）
    pub vault_balances: HashMap<Address, U256>,
    /// 最近一次以 `balanceOf(vault)` 快照覆盖余额的块。
    ///
    /// 快照块 S 的余额已经包含 `block <= S` 的全部 Transfer；迟到的同块日志
    /// 不能再叠加一次，否则会把余额重复计入。非零时才生效（旧快照反序列化
    /// 缺省为 0，保持兼容）。
    #[serde(default)]
    pub vault_snapshot_block: u64,
    /// vault 余额的 checkpoint + redo 账本；周期快照按
    /// `snapshot(S) + ΣTransfer(block > S)` rebase，不能用块级水位跳过快照。
    #[serde(default)]
    pub vault_ledger: VaultDeltaLedger,
    /// 最近一次链上 metadata 快照（pair_params/maxOutput 等）的块。
    /// 旧于该水位的通用 reconcile 快照必须整体跳过，不能用旧值回卷已应用的
    /// metadata；maintenance 全量重建也会把它推进到重建块。
    #[serde(default)]
    pub metadata_snapshot_block: u64,
    /// 当前 Oracle 全局 `maxOutput[token_a]`（slot 10：`keccak(token_a, 10)`）。
    /// IL 检查：正向 `vault(token_a) + amountIn > max_output` → revert `IL`。
    /// 0 = 未初始化/跳过。
    pub max_output: U256,
    /// 当前 Oracle 全局 `maxOutput[token_b]`（反向 IL 检查使用：
    /// `vault(token_b) + amountIn > max_output_b` → revert `IL`）。
    #[serde(default)]
    pub max_output_b: U256,
    /// Oracle 全局"最后成交"记录（sub_key=0，正向路径）。
    /// 布局 `(last_trade_x << 64) | last_trade_block`；当 `last_trade_block ==
    /// quote_target_block()`（同块成交）时，正向 `engine_quote` 把
    /// `last_trade_x` 加进 div1。
    pub last_trade_word: U256,
    /// Oracle 全局"最后成交"记录（sub_key=1，反向路径）。
    /// 布局同上；当 `last_trade_block == quote_target_block()`（同块成交）时，
    /// 反向 `engine_quote` 用 `a_norm = (A + last_trade_x)*1e18/D` 选档，
    /// 但 `a_eff` 保持原始 `amount_in`（只影响分档、不影响金额）。
    pub last_trade_rev_word: U256,
    /// 链 ID
    pub chain_id: u64,
    /// 创建区块号（StateSpace 扫描起点）
    pub created_block: u64,
    /// 最后同步区块号
    pub last_synced_block: u64,
    /// 绑定的 StateSpace 全局已处理链头 `N`。存在时，本地 quote 的目标块为
    /// `N + 1`（Titan 的 pending/next block 报价目标）。`serde(skip)`，恢复后由
    /// StateSpace 重新绑定。
    #[serde(skip)]
    pub processed_head: Option<Arc<AtomicU64>>,
    /// 外部/单测显式指定的模拟目标执行块（通常在 StateSpace 外使用）。
    /// 与 processed_head 同时存在时优先使用 processed_head + 1。
    #[serde(skip)]
    pub target_block: Arc<AtomicU64>,
}

impl FermiPropPool {
    /// 直接构造 Fermi 池子骨架（loader / StateSpace 初始化入口）。
    ///
    /// 只接收定位池子所需的三个关键参数：Router、base_asset、quote_asset。
    ///
    /// Oracle、vault 由 `init` / `init_batch` 通过 Router 的 `fermi()` /
    /// `traderVault()` 获取；`virtual_address` 在 Oracle 解析后派生；pair_params、
    /// lane、decimals、vault 余额、maxOutput、last-trade 均由初始化入口拉取。
    pub fn new(router_address: Address, token_a: Address, token_b: Address) -> Self {
        Self {
            oracle_address: Address::ZERO,
            router_address,
            vault_address: Address::ZERO,
            token_a,
            token_b,
            decimals_a: 18,
            decimals_b: 18,
            virtual_address: Address::ZERO,
            lane_index: fermi_lane_index(token_a, token_b),
            ..Default::default()
        }
    }

    /// 批量初始化（供 Variant::init_batch 调用）。
    pub async fn init_batch<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        factory::init_batch::<N, P>(amms, block_number, provider).await
    }

    /// 部署分组 key（Oracle / Router / vault）。
    pub fn deployment_key(&self) -> (Address, Address, Address) {
        (self.oracle_address, self.router_address, self.vault_address)
    }

    /// 当前 pool 的报价基准资产。
    pub fn base_asset(&self) -> Address {
        self.token_a
    }

    /// 当前 pool 的报价计价资产。
    pub fn quote_asset(&self) -> Address {
        self.token_b
    }

    /// token 是否属于本 pair。
    pub fn is_token(&self, token: Address) -> bool {
        token == self.token_a || token == self.token_b
    }

    /// 绑定 StateSpace 的全局已处理链头原子变量 `N`。
    /// 之后本地 quote 的目标块动态取 `N + 1`，即 Titan pending/next block 的目标块。
    pub fn attach_processed_head(&mut self, head: Arc<AtomicU64>) {
        self.processed_head = Some(head);
    }

    /// 单测/StateSpace 外调用方显式指定模拟目标块（如 N+1）。
    pub fn observe_target_block(&self, target: u64) {
        self.target_block.store(target, Ordering::Relaxed);
    }

    /// 当前模拟目标执行块：StateSpace 模式下为 processed_head + 1；
    /// 否则为显式 target_block。0/未建立时为 None（保守拒绝报价）。
    pub fn quote_target_block(&self) -> Option<u64> {
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            (processed != 0).then(|| processed.saturating_add(1))
        } else {
            let target = self.target_block.load(Ordering::Relaxed);
            (target != 0).then_some(target)
        }
    }

    /// 报价有效期块必须晚于 StateSpace 当前已处理的 realtime head（正常就是
    /// N+1）。若报价块 <= 已处理块，则说明链下已停止/未覆盖下一块，本地拒绝
    /// quote/swap；这里不模拟交易最终能否在 N+1 上链。
    pub fn lane_is_fresh(&self) -> bool {
        if let Some(head) = &self.processed_head {
            let processed = head.load(Ordering::Relaxed);
            processed != 0 && self.lane.update_block == processed.saturating_add(1)
        } else {
            let target = self.target_block.load(Ordering::Relaxed);
            target != 0 && self.lane.update_block == target
        }
    }

    /// 当前 Oracle 的 `PB`（Price Bounds）校验：lane 的 fairPriceE8 必须落在
    /// `pair_params.e ± pair_params.e * f / 10000` 内。`e` 是价格中心，`f` 是
    /// 万分比容许带宽（例如 f=5000 即 ±50%）。链上在 quote 时执行该校验；本地
    /// 必须一致，否则 Titan 给出越界报价时本地会误报可成交，而链上 revert PB。
    pub fn lane_price_within_pair_bounds(&self) -> bool {
        let e = U256::from(self.pair_params.e);
        if e.is_zero() {
            return false;
        }
        let f = U256::from(self.pair_params.f);
        let delta = e.saturating_mul(f) / U256::from(10_000u64);
        let price = U256::from(self.lane.fair_price_e8);
        price >= e.saturating_sub(delta) && price <= e.saturating_add(delta)
    }

    /// 返回 token 精度（未知 token 返回 0）。
    pub fn token_decimals(&self, token: Address) -> u8 {
        if token == self.token_a {
            self.decimals_a
        } else if token == self.token_b {
            self.decimals_b
        } else {
            0
        }
    }

    /// 应用 Titan v2 快照中的 lane 更新。
    ///
    /// 守卫：
    /// - `pair_sequence` 严格单调（同 slot 后续更新序列递增才接受）；
    /// - `update_block` 不回卷（当前 Oracle 以区块号作为报价新鲜度基准）；
    /// - 同值不触发下游变化。
    ///
    /// 返回 `true` 表示 lane 实际发生变化（需要触发下游通知）。
    pub fn apply_titan_lane(&mut self, lane: FermiLane, sequence: Option<U256>) -> bool {
        if let Some(seq) = sequence {
            if seq <= self.pair_sequence {
                return false;
            }
        }
        if lane.update_block == 0 {
            return false;
        }
        if lane.update_block < self.lane.update_block {
            return false;
        }
        // lane 的 packed a/b 与 PairParams 同步（当前 Oracle quote 使用 lane 中的值）。
        self.pair_params.a = lane.a as u128;
        self.pair_params.b = lane.b;
        if let Some(seq) = sequence {
            self.pair_sequence = seq;
        }
        if lane == self.lane {
            return false;
        }
        self.lane = lane;
        true
    }

    /// 应用 vault 余额 override（防御性；M4 实测 Titan 快照不含 ERC20 余额，
    /// `stateOverride.balance` 为原生 ETH 余额。权威 ERC20 账本 = init balanceOf
    /// + 链上事件对账 + reconcile `eth_getStorageAt` 校准，见 `docs/fermi_prop/internal.md` §6.4）。
    pub fn apply_vault_balances(&mut self, balances: &HashMap<Address, U256>) {
        for (token, balance) in balances {
            if self.is_token(*token) || balance.is_zero() {
                self.vault_balances.insert(*token, *balance);
            }
        }
    }

    /// 应用 engine 全局 last-trade 槽原始值（init / 对账 / 漂移测试共用入口）。
    ///
    /// 由调用方从 `eth_getStorageAt(engine, FERMI_ENGINE_LAST_TRADE_SLOT, block)`
    /// 读取；本地 `engine_quote` 仅在 `last_trade_block == quote_target_block()`
    /// 时使用其 `last_trade_x`（同块成交校正）。
    pub fn apply_last_trade_word(&mut self, word: U256) {
        self.last_trade_word = word;
    }

    /// 应用 engine 全局 last-trade 槽原始值（sub_key=1，反向路径；init / 对账 / 漂移测试共用）。
    pub fn apply_last_trade_rev_word(&mut self, word: U256) {
        self.last_trade_rev_word = word;
    }

    /// 输出截断兜底：out ≤ min(金库余额(tokenOut), pair 容量上限)。
    /// 余额未知时不截断。
    fn capped_out(&self, token_out: Address, out: U256) -> U256 {
        // 余额为 0 是有效状态（链上 vault 可能被提空），必须截断到 0；
        // 只有本地根本没有该 token 的记录时才视为“未知、不截断”。
        match self.vault_balances.get(&token_out).copied() {
            Some(balance) => out.min(balance),
            None => out,
        }
    }

    /// `10^(8 + decimals_a - decimals_b)` used by the v2 quote scale.
    /// Fail closed on reversed/oversized decimals instead of silently treating
    /// the exponent as 8 or wrapping `u128::pow`.
    fn engine_scale(&self) -> Option<U256> {
        let diff = self.decimals_a.checked_sub(self.decimals_b)?;
        let exponent = 8u32.checked_add(u32::from(diff))?;
        let scale = 10u128.checked_pow(exponent)?;
        Some(U256::from(scale))
    }
}

impl Default for FermiPropPool {
    fn default() -> Self {
        Self {
            oracle_address: FERMI_ORACLE_ADDRESS,
            router_address: FERMI_ROUTER_ADDRESS,
            vault_address: FERMI_VAULT_ADDRESS,
            token_a: Address::ZERO,
            token_b: Address::ZERO,
            decimals_a: 18,
            decimals_b: 18,
            virtual_address: Address::ZERO,
            lane_index: B256::ZERO,
            pair_params: FermiPairParams::default(),
            lane: FermiLane::default(),
            pair_sequence: U256::ZERO,
            active: false,
            vault_balances: HashMap::new(),
            vault_snapshot_block: 0,
            vault_ledger: VaultDeltaLedger::new(),
            metadata_snapshot_block: 0,
            max_output: U256::ZERO,
            max_output_b: U256::ZERO,
            last_trade_word: U256::ZERO,
            last_trade_rev_word: U256::ZERO,
            chain_id: FERMI_CHAIN_ID,
            created_block: 0,
            last_synced_block: 0,
            processed_head: None,
            target_block: Arc::new(AtomicU64::new(0)),
        }
    }
}

// ============================================================================
// 链上 quote 复刻（M3.1：trace/生产 eth_call 级逆向，与 engine 字节码逐位对齐）
// ============================================================================

impl FermiPropPool {
    /// 本地 quote 复刻（token_in → token_out，exact-in），已按当前 Oracle 的
    /// `eth_call` / anvil full trace 逐位对拍。
    ///
    /// 当前公式（v2，2026-12 逆向；与 v1 engine 数学不同，旧 §7 不再适用）：
    ///
    /// ```text
    /// scale  = 1e(8 + dec_a - dec_b)
    /// half   = A / 2
    /// 正向：baseMid = vault(a) + half；quoteMid = vault(b) - (half*lane/scale)
    /// 反向：quoteMid = vault(b) + half；baseMid = vault(a) - (half*scale/lane)
    /// L2 = baseMid*lane/scale；L1 = quoteMid；S = L1+L2
    /// M  = (L2 - S*b/1e4) * 1e18 / S
    ///
    /// c2：找段 y<=M<=x，p=(M-y)*1e18/(x-y)，delta2 = c*p/1e18 + d
    /// c1：D=pair_params.c
    ///     正向 div1 = A*lane/scale (+ 同块 last-trade x)，a_norm=div1*1e18/D
    ///     反向 a_norm=A*1e18/D (+ 同块 last-trade x 仅重选档)，超过末段上界时
    ///          a_norm 封顶为末段.x，A_eff = a_norm*D/1e18
    ///     找段 y<=a_norm<=x，p=(a_norm-y)*1e18/(x-y)，delta1=c*p/1e18+d
    /// base = delta1 + a
    /// X    = max(g, base - h, base * (1e18 ∓ delta2) / 1e18)   # 正向减、反向加
    /// price1 = lane*(1e22 - X)/1e22（正向）或 lane*(1e22 + X)/1e22（反向）
    /// 正向 out = A*price1/scale；反向 out = A_eff*scale/price1
    /// ```
    ///
    /// 边界：
    /// - 正向/反向 IL：`vault(tokenIn)+A > maxOutput[tokenIn]` → revert `IL`；
    ///   maxOutput 位于当前 Oracle 全局 slot 10 mapping：`keccak(abi.encode(token,10))`；
    /// - COR：c1 数量归一化低于/超出 c1 段范围（反向超过末段上界时改为封顶）；
    /// - 输出截断：`out = min(out, vault(tokenOut))`；
    /// - 同块 last-trade：`last_trade_block == quote_target_block()` 时生效；正向加到 div1，
    ///   反向只参与 a_norm 重新分档，不改变 A_eff。
    ///
    /// 本函数只覆盖 exact-in 正金额；exact-out 见 `engine_quote_signed` /
    /// `engine_quote_exact_out`。报价前会检查 Oracle SP 的本地模拟：
    /// `lane.update_block == quote_target_block()`。StateSpace 模式下目标块为
    /// 已处理链头 `N + 1`；外部调用方用 `observe_target_block` 指定。目标未知
    /// 或 lane 过期时返回 `None`。
    pub fn engine_quote(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if !self.lane_is_fresh() {
            return None;
        }
        // Oracle 对金额 0 直接 revert ZA（优先于 SP），本地同一行为：不报价。
        if amount_in.is_zero() {
            return None;
        }
        if !self.active
            || self.lane.fair_price_e8 == 0
            || !self.lane_price_within_pair_bounds()
            || self.pair_params.c1.is_empty()
            || self.pair_params.c2.is_empty()
        {
            return None;
        }
        let d = U256::from(self.pair_params.c);
        if d.is_zero() {
            return None;
        }
        let lane = U256::from(self.lane.fair_price_e8);
        let forward = token_in == self.token_a;
        let scale = self.engine_scale()?;
        let one_e18 = U256::from(1_000_000_000_000_000_000u128);
        let one_e22 = U256::from(10_000_000_000_000_000_000_000u128);

        // IL：输入侧库存上限。当前 Oracle 全局 slot 10 mapping：
        // 正向用 maxOutput[token_a]，反向用 maxOutput[token_b]。
        let max_out = if forward {
            self.max_output
        } else {
            self.max_output_b
        };
        if !max_out.is_zero() {
            if let Some(vault_in) = self.vault_balances.get(&token_in).copied() {
                if vault_in
                    .checked_add(amount_in)
                    .map_or(true, |s| s > max_out)
                {
                    return None;
                }
            }
        }

        let vault_a = self.vault_balances.get(&self.token_a).copied()?;
        let vault_b = self.vault_balances.get(&self.token_b).copied()?;
        let half = amount_in / U256::from(2);

        // c2 失衡度 M 使用"成交中点库存"（trace 实证）：
        // 正向 baseVault += amount/2, quoteVault -= notional(amount)/2；
        // 反向 quoteVault += amount/2, baseVault -= base(amount)/2。
        // 随后按与当前 Oracle 相同的整数顺序折算 L2 = base * lane / scale。
        let (base_mid, quote_mid) = if forward {
            let q_half = half.checked_mul(lane)? / scale;
            (vault_a.checked_add(half)?, vault_b.saturating_sub(q_half))
        } else {
            let b_half = half.checked_mul(scale)? / lane;
            (vault_a.saturating_sub(b_half), vault_b.checked_add(half)?)
        };
        let l2 = base_mid.checked_mul(lane)? / scale;
        let l1 = quote_mid;
        let s = l1.checked_add(l2)?;
        let m = imbalance_m(l1, l2, s, self.pair_params.b as u64, one_e18)?;
        let delta2 = c2_delta(m, &self.pair_params.c2)?;

        // c1 数量曲线归一化与同块 last-trade 校正。
        // 正向：div1 = amount*lane/scale (+ last_trade_x)，a_norm = div1*1e18/D；
        // 反向：a_norm = amount*1e18/D (+ last_trade_x 后重新分档)，a_eff = amount。
        // 反向超过 c1 末段上界时封顶（输出不再增长，eth_call 实证）。
        let c1 = &self.pair_params.c1;
        let last = c1.last()?;
        let last_x = U256::from(last.x as u128);
        let (a_eff, a_norm) = if forward {
            let mut div1 = amount_in.checked_mul(lane)? / scale;
            if let Some(x) = self.same_block_last_trade_x(self.last_trade_word) {
                div1 = div1.checked_add(x)?;
            }
            (amount_in, div1.checked_mul(one_e18)? / d)
        } else {
            let a_norm_raw = amount_in.checked_mul(one_e18)? / d;
            if a_norm_raw > last_x {
                (last_x.checked_mul(d)? / one_e18, last_x)
            } else {
                let mut a_norm = a_norm_raw;
                if let Some(x) = self.same_block_last_trade_x(self.last_trade_rev_word) {
                    a_norm = amount_in.checked_add(x)?.checked_mul(one_e18)? / d;
                }
                (amount_in, a_norm)
            }
        };

        // c1：y <= a_norm <= x，delta1 = c*p/1e18 + d。
        // 当前 Oracle 的区间下界是闭区间（a_norm == c1[0].y 时仍可报价；
        // a_norm < 下界 → COR）。
        let a_norm_i = i128::try_from(a_norm).ok()?;
        let seg1 = find_segment(c1, a_norm_i)?;
        let delta1 = segment_delta(seg1, a_norm_i)?;
        let base_val = delta1.checked_add(i128::try_from(self.pair_params.a).ok()?)?;

        let one_e18_i = 1_000_000_000_000_000_000i128;
        let factor_num = if forward {
            one_e18_i.checked_sub(delta2)?
        } else {
            one_e18_i.checked_add(delta2)?
        };
        let raw_x = base_val.checked_mul(factor_num)? / one_e18_i;
        // 当前 Oracle 的 X 取三个候选的最大值：
        //   g                                  （全局下限）
        //   (delta1+a) - h                     （base 较大时的下限；trace 实证）
        //   (delta1+a)*(1 ∓ delta2/1e18)       （曲线项；正向减、反向加）
        let g_i = i128::try_from(self.pair_params.g).ok()?;
        let h_i = i128::try_from(self.pair_params.h).ok()?;
        let floor_h = base_val.checked_sub(h_i)?;
        let x_i = raw_x.max(g_i).max(floor_h);
        if x_i < 0 {
            return None;
        }
        let x = U256::from(x_i as u128);

        let price1 = if forward {
            lane.checked_mul(one_e22.checked_sub(x)?)? / one_e22
        } else {
            lane.checked_mul(one_e22.checked_add(x)?)? / one_e22
        };
        let out = if forward {
            a_eff.checked_mul(price1)? / scale
        } else {
            a_eff.checked_mul(scale)? / price1
        };
        Some(self.capped_out(token_out, out))
    }

    /// 与 Oracle `quote(tokenIn,tokenOut,amountSpecified,sender)` 一致的 signed 入口：
    /// - `amountSpecified > 0`：exact-in，返回 `(amountIn, amountOut)`；
    /// - `amountSpecified < 0`：exact-out，返回 `(amountIn, amountOut_effective)`，
    ///   `amountOut_effective` 可能因 vault 余额或 c1 输出上限而小于请求值；
    /// - `0`：链上 revert `ZA`，本地返回 `None`。
    pub fn engine_quote_signed(
        &self,
        token_in: Address,
        token_out: Address,
        amount_specified: I256,
    ) -> Option<(U256, U256)> {
        if amount_specified.is_negative() {
            self.engine_quote_exact_out_amounts(
                token_in,
                token_out,
                amount_specified.unsigned_abs(),
            )
        } else {
            let amount_in = amount_specified.unsigned_abs();
            let amount_out = self.engine_quote(token_in, token_out, amount_in)?;
            Some((amount_in, amount_out))
        }
    }

    /// exact-out 便利入口：返回所需输入 `amountIn`（与 chain wrapper `quoteExactOut` 对应）。
    /// 若请求的输出超过 vault / c1 输出上限，调用方需要 `engine_quote_signed` 才能拿到
    /// 实际可成交的 `amountOut_effective`。
    pub fn engine_quote_exact_out(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<U256> {
        self.engine_quote_exact_out_amounts(token_in, token_out, amount_out)
            .map(|v| v.0)
    }

    /// exact-out 核心（exact-in 的逆向；trace/eth_call 对拍）：
    /// - 先取 `curve_target = min(target, c1_max_out)`，c1 归一化与 M/price 都用该值；
    /// - c1 归一化后再加同块 last-trade x；超过末段上界为 COR（不能在加 x 后再封顶）；
    /// - 输出上限 `min(target, vault(tokenOut), c1_max_out)`；
    /// - `price1` 的 X 取 `min(base+h, max(g, base-h, base*(1∓delta2)/1e18))`；
    /// - 最后按输出上限向上取整算 `amountIn`，并检查输入侧 maxOutput/IL。
    fn engine_quote_exact_out_amounts(
        &self,
        token_in: Address,
        token_out: Address,
        amount_out: U256,
    ) -> Option<(U256, U256)> {
        if !self.is_token(token_in) || !self.is_token(token_out) || token_in == token_out {
            return None;
        }
        if !self.lane_is_fresh() {
            return None;
        }
        // Oracle 对金额 0 直接 revert ZA（优先于 SP）。
        if amount_out.is_zero() {
            return None;
        }
        if !self.active
            || self.lane.fair_price_e8 == 0
            || !self.lane_price_within_pair_bounds()
            || self.pair_params.c1.is_empty()
            || self.pair_params.c2.is_empty()
        {
            return None;
        }
        let d = U256::from(self.pair_params.c);
        if d.is_zero() {
            return None;
        }
        let lane = U256::from(self.lane.fair_price_e8);
        let forward = token_in == self.token_a;
        let scale = self.engine_scale()?;
        let one_e18 = U256::from(1_000_000_000_000_000_000u128);
        let one_e22 = U256::from(10_000_000_000_000_000_000_000u128);

        let vault_a = self.vault_balances.get(&self.token_a).copied()?;
        let vault_b = self.vault_balances.get(&self.token_b).copied()?;
        let (vault_in, vault_out) = if forward {
            (vault_a, vault_b)
        } else {
            (vault_b, vault_a)
        };

        // c1 输出上限：a_norm=last_x 时的最大输出（forward 直接是 quote raw；
        // 反向先折算成 quote notional 再退回 base 单位）。
        let last = self.pair_params.c1.last()?;
        let last_x = U256::from(last.x as u128);
        let c1_max_quote = d.checked_mul(last_x)? / one_e18;
        let c1_max_out = if forward {
            c1_max_quote
        } else {
            c1_max_quote.checked_mul(scale)? / lane
        };
        let curve_target = amount_out.min(c1_max_out);
        let effective_out = amount_out.min(vault_out).min(c1_max_out);

        // c1 归一化（M/price 用 curve_target；last-trade 只在 c1 分档前累加，
        // 且加完后不再封顶，超过末段即 COR）。
        let mut c1_input = if forward {
            curve_target
        } else {
            curve_target.checked_mul(lane)? / scale
        };
        let last_trade_word = if forward {
            self.last_trade_word
        } else {
            self.last_trade_rev_word
        };
        if let Some(x) = self.same_block_last_trade_x(last_trade_word) {
            c1_input = c1_input.checked_add(x)?;
        }
        let a_norm = c1_input.checked_mul(one_e18)? / d;
        let a_norm_i = i128::try_from(a_norm).ok()?;
        let seg1 = find_segment(&self.pair_params.c1, a_norm_i)?;
        let delta1 = segment_delta(seg1, a_norm_i)?;
        let base_val = delta1.checked_add(i128::try_from(self.pair_params.a).ok()?)?;

        // c2 的中点库存使用 curve_target（不含 last-trade x）。
        let (base_mid, quote_mid) = if forward {
            let equiv_base = curve_target.checked_mul(scale)? / lane;
            (
                vault_a.checked_add(equiv_base / U256::from(2))?,
                vault_b.saturating_sub(curve_target / U256::from(2)),
            )
        } else {
            let equiv_quote = curve_target.checked_mul(lane)? / scale;
            (
                vault_a.saturating_sub(curve_target / U256::from(2)),
                vault_b.checked_add(equiv_quote / U256::from(2))?,
            )
        };
        let l2 = base_mid.checked_mul(lane)? / scale;
        let s = quote_mid.checked_add(l2)?;
        let m = imbalance_m(quote_mid, l2, s, self.pair_params.b as u64, one_e18)?;
        let delta2 = c2_delta(m, &self.pair_params.c2)?;

        let one_e18_i = 1_000_000_000_000_000_000i128;
        let factor_num = if forward {
            one_e18_i.checked_sub(delta2)?
        } else {
            one_e18_i.checked_add(delta2)?
        };
        let mult = base_val.checked_mul(factor_num)? / one_e18_i;
        let g_i = i128::try_from(self.pair_params.g).ok()?;
        let h_i = i128::try_from(self.pair_params.h).ok()?;
        let mut x_i = mult.max(g_i).max(base_val.checked_sub(h_i)?);
        x_i = x_i.min(base_val.checked_add(h_i)?);
        if x_i < 0 {
            return None;
        }
        let x = U256::from(x_i as u128);

        let price1 = if forward {
            lane.checked_mul(one_e22.checked_sub(x)?)? / one_e22
        } else {
            lane.checked_mul(one_e22.checked_add(x)?)? / one_e22
        };
        let amount_in = if forward {
            ceil_div(effective_out.checked_mul(scale)?, price1)?
        } else {
            ceil_div(effective_out.checked_mul(price1)?, scale)?
        };

        // exact-out 的 IL 同样检查最终计算出的输入量。
        let max_in = if forward {
            self.max_output
        } else {
            self.max_output_b
        };
        if !max_in.is_zero() {
            if vault_in.checked_add(amount_in).map_or(true, |v| v > max_in) {
                return None;
            }
        }
        Some((amount_in, effective_out))
    }

    /// 读取同块 last-trade 记录的 x；仅当记录块号等于当前模拟目标块时有效。
    fn same_block_last_trade_x(&self, word: U256) -> Option<U256> {
        if word.is_zero() {
            return None;
        }
        let trade_block = (word & U256::from(u64::MAX)).to::<u64>();
        if trade_block != self.quote_target_block()? {
            return None;
        }
        Some(word >> U256::from(64))
    }
}

/// 失衡度 `M = (L2 - S*b/1e4) * 1e18 / S`（int256 截断向零，trace 实证：`0x5953 SDIV`；
/// 失衡基准 = `S * pair_params.b / 10000`，M4.6 修正，非 S/2）。
/// `|M| <= 5e17` 恒成立（`0 <= L2 <= S`），返回 i128；超出 c2 曲线 x 范围（±1e18）
/// 由调用方经 `c2_delta` 判 None。
fn imbalance_m(l1: U256, l2: U256, s: U256, b: u64, one_e18: U256) -> Option<i128> {
    if s.is_zero() {
        return None;
    }
    // 失衡基准 = S * b / 10000（b = pair_params.b；WETH 系 5000 = S/2，WBTC 系 3333）。
    let half = s.checked_mul(U256::from(b))? / U256::from(10_000u64);
    let (abs_m, negative) = if l2 >= half {
        ((l2 - half).checked_mul(one_e18)? / s, false)
    } else {
        ((half - l2).checked_mul(one_e18)? / s, true)
    };
    let abs_m = u128::try_from(abs_m).ok()?;
    Some(if negative {
        -(abs_m as i128)
    } else {
        abs_m as i128
    })
}

/// 向上取整除法（exact-out 输入量）。
fn ceil_div(numer: U256, denom: U256) -> Option<U256> {
    if denom.is_zero() {
        return None;
    }
    let q = numer / denom;
    let r = numer % denom;
    Some(if r.is_zero() { q } else { q + U256::from(1) })
}

/// 区间查找：`y <= value <= x`（下界闭区间；边界处相邻段连续）。
fn find_segment<'a>(
    segments: &'a [FermiCurveSegment],
    value: i128,
) -> Option<&'a FermiCurveSegment> {
    segments.iter().find(|s| s.y <= value && value <= s.x)
}

/// 曲线段内 delta：`c * p / 1e18 + d`，`p = (value - y) * 1e18 / (x - y)`。
fn segment_delta(seg: &FermiCurveSegment, value: i128) -> Option<i128> {
    let one_e18: i128 = 1_000_000_000_000_000_000;
    let p = value.checked_sub(seg.y)?.checked_mul(one_e18)? / seg.x.checked_sub(seg.y)?;
    Some(seg.c.checked_mul(p)? / one_e18 + seg.d)
}

/// c2 曲线插值：段 `y <= m <= x`，`delta = c*p/1e18 + d`。
/// M 不在任何段（|M| > 1e18）时返回 None（防御性不报价）。
fn c2_delta(m: i128, c2: &[FermiCurveSegment]) -> Option<i128> {
    let seg = find_segment(c2, m)?;
    segment_delta(seg, m)
}

impl FermiPropPool {
    /// Merge one chain-anchored periodic reconcile snapshot into this live pool.
    ///
    /// The periodic reconcile owns only eventless chain parameters
    /// (`pair_params`, `max_output`) and the vault balance calibration.
    /// Titan lane/sequence, event-owned `active`/last-trade, decimals and
    /// deployment addresses are deliberately never written here.
    pub fn merge_reconcile_snapshot(&mut self, refreshed: &Self, snapshot_block: u64) -> bool {
        let metadata_ok = snapshot_block >= self.metadata_snapshot_block;
        // Deployment identity is fixed for a constructed pool; reconcile must
        // not apply params/balances fetched from a different oracle or vault.
        if self.router_address != refreshed.router_address
            || self.oracle_address != refreshed.oracle_address
            || self.vault_address != refreshed.vault_address
            || self.token_a != refreshed.token_a
            || self.token_b != refreshed.token_b
            || self.decimals_a != refreshed.decimals_a
            || self.decimals_b != refreshed.decimals_b
        {
            tracing::warn!(
                target: "amms::fermi_prop::reconcile",
                pool = %self.virtual_address,
                snapshot_block,
                "fermi reconcile: static identity changed; skipping merge"
            );
            return false;
        }
        let mut changed = false;

        macro_rules! assign_if_changed {
            ($field:ident) => {
                if self.$field != refreshed.$field {
                    self.$field = refreshed.$field.clone();
                    changed = true;
                }
            };
        }

        if metadata_ok {
            assign_if_changed!(pair_params);
            assign_if_changed!(max_output);
            assign_if_changed!(max_output_b);
        }

        // Vault is the cumulative exception: snapshot(S) is absolute truth and
        // Transfer deltas with block > S are preserved by the ledger.
        let cur0 = self
            .vault_balances
            .get(&self.token_a)
            .copied()
            .unwrap_or_default();
        let cur1 = self
            .vault_balances
            .get(&self.token_b)
            .copied()
            .unwrap_or_default();
        let snap0 = refreshed
            .vault_balances
            .get(&refreshed.token_a)
            .copied()
            .unwrap_or(cur0);
        let snap1 = refreshed
            .vault_balances
            .get(&refreshed.token_b)
            .copied()
            .unwrap_or(cur1);
        if !self.vault_ledger.is_anchored() {
            // Fresh pool: rebase the snapshot while preserving any already
            // recorded events after S. Migration from persisted pre-ledger
            // state adopts current local balances and skips this snapshot.
            if self.vault_snapshot_block == 0 {
                let apply = self.vault_ledger.rebase(snapshot_block, snap0, snap1);
                if matches!(
                    apply,
                    VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
                ) {
                    self.vault_snapshot_block = self.vault_snapshot_block.max(snapshot_block);
                } else {
                    let (b0, b1) = self.vault_ledger.current();
                    if self.vault_balances.get(&self.token_a).copied() != Some(b0) {
                        self.vault_balances.insert(self.token_a, b0);
                        changed = true;
                    }
                    if self.vault_balances.get(&self.token_b).copied() != Some(b1) {
                        self.vault_balances.insert(self.token_b, b1);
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
            if matches!(
                apply,
                VaultLedgerApply::SkippedStale | VaultLedgerApply::SkippedNoBlock
            ) {
                self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
                return changed;
            }
            let (bal0, bal1) = self.vault_ledger.current();
            if self.vault_balances.get(&self.token_a).copied() != Some(bal0) {
                self.vault_balances.insert(self.token_a, bal0);
                changed = true;
            }
            if self.vault_balances.get(&self.token_b).copied() != Some(bal1) {
                self.vault_balances.insert(self.token_b, bal1);
                changed = true;
            }
            self.vault_snapshot_block = self.vault_ledger.anchor_block();
            self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
            return changed;
        }
        self.metadata_snapshot_block = self.metadata_snapshot_block.max(snapshot_block);
        changed
    }
}
// ============================================================================
// AutomatedMarketMaker
// ============================================================================

impl AutomatedMarketMaker for FermiPropPool {
    fn address(&self) -> Address {
        self.virtual_address
    }

    fn supported_chains(&self) -> Option<Vec<u64>> {
        Some(vec![FERMI_CHAIN_ID])
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        // 单调不回退（trait 契约见 `amms::amm`）：事件按序到达时与赋值等价，
        // 乱序/更旧块号则不会被回卷。
        //
        // ⚠️ 本池 `last_synced_block` 是事件处理水位，不是报价目标块：
        // `engine_quote` 用 `trade_block == quote_target_block()` 判定同块成交
        // 校正（见本文件 `last_trade_word` 处理）。本池 `update()` 目前是
        // no-op，`sync()` 也从不返回 `AsyncUpdate`，所以 maintenance 的
        // AsyncUpdate 写回不会作用到它。
        // 若将来给本池接上 AsyncUpdate 周期刷新，必须让 `update()` 自己钉住实际
        // 读块，不能沿用 maintenance 的 canonical 兜底盖章。
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            FERMI_PAIR_ACTIVE_SET_EVENT,
            FERMI_PAIR_UNREGISTERED_EVENT,
            FERMI_SWAPPED_EVENT,
            ERC20_TRANSFER_EVENT,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let topics = log.topics();

        // L0: engine PairActiveSet / PairUnregistered → pair 启停
        if log.address() == self.oracle_address
            && topics.len() == 3
            && (topics[0] == FERMI_PAIR_ACTIVE_SET_EVENT
                || topics[0] == FERMI_PAIR_UNREGISTERED_EVENT)
        {
            let base = Address::from_word(topics[1]);
            let quote = Address::from_word(topics[2]);
            if (base == self.token_a && quote == self.token_b)
                || (base == self.token_b && quote == self.token_a)
            {
                let active = if topics[0] == FERMI_PAIR_UNREGISTERED_EVENT {
                    false
                } else {
                    let data = log.data().data.as_ref();
                    data.len() >= 32 && U256::from_be_slice(&data[..32]) == U256::from(1)
                };
                self.active = active;
                tracing::debug!(
                    pair = %self.virtual_address,
                    active,
                    block = log.block_number,
                    "fermi pair active set"
                );
            }
            return Ok(SyncAction::None);
        }

        // L1: wrapper Swapped → 成交信号（余额以 ERC20 Transfer 为权威账本）。
        // 2026-08-24 漂移测试实证：同一笔成交会同时 emit wrapper Swapped 与
        // token 合约 Transfer（tokenIn→vault / vault→tokenOut），若两者都增减
        // vault 余额会造成重复记账（余额随事件数线性漂移）。故此处不再变更
        // vault_balances，仅作为本 pair 成交信号返回；权威余额由 L2 的
        // Transfer 账本维护（含跨 pair 成交与其它 vault 收付）。
        if log.address() == self.router_address
            && topics.len() == 4
            && topics[0] == FERMI_SWAPPED_EVENT
        {
            // 同块成交校正源：当前 Oracle 在 swap 时写 last-trade：
            //   正向 sub_key=0：x = amountIn(base) * lane / scale（quote notional）
            //   反向 sub_key=1：x = amountIn(quote)
            //   布局 `(x << 64) | block`；见 engine_quote 的 same-block 逻辑。
            // 事件字段：amountIn 在 data[0..32]。
            let token_in = Address::from_word(topics[2]);
            let token_out = Address::from_word(topics[3]);
            if let Some(block) = log.block_number {
                let data = log.data().data.as_ref();
                if data.len() >= 32 {
                    let amount_in = U256::from_be_slice(&data[..32]);
                    let block_word = U256::from(block);
                    if token_in == self.token_a && token_out == self.token_b {
                        let Some(scale) = self.engine_scale() else {
                            return Ok(SyncAction::Resync);
                        };
                        let lane = U256::from(self.lane.fair_price_e8);
                        if let Some(notional) = amount_in.checked_mul(lane) {
                            let x = notional / scale;
                            self.last_trade_word = (x << U256::from(64)) | block_word;
                        }
                    } else if token_in == self.token_b && token_out == self.token_a {
                        self.last_trade_rev_word = (amount_in << U256::from(64)) | block_word;
                    }
                }
            }
            return Ok(SyncAction::None);
        }

        // L2: ERC20 Transfer 涉及 vault → 余额对账
        if topics.len() == 3 && topics[0] == ERC20_TRANSFER_EVENT {
            let from = Address::from_word(topics[1]);
            let to = Address::from_word(topics[2]);
            if from == self.vault_address || to == self.vault_address {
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
                if from == self.vault_address {
                    let bal = self.vault_balances.get(&token).copied().unwrap_or_default();
                    self.vault_balances
                        .insert(token, bal.saturating_sub(amount));
                } else {
                    let bal = self.vault_balances.get(&token).copied().unwrap_or_default();
                    self.vault_balances
                        .insert(token, bal.saturating_add(amount));
                }
                if let Some(block) = log.block_number {
                    if token == self.token_a {
                        self.vault_ledger.record_transfer(
                            block,
                            true,
                            from,
                            to,
                            amount,
                            self.vault_address,
                        );
                    } else if token == self.token_b {
                        self.vault_ledger.record_transfer(
                            block,
                            false,
                            from,
                            to,
                            amount,
                            self.vault_address,
                        );
                    }
                }
            }
            return Ok(SyncAction::None);
        }

        Ok(SyncAction::None)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_a, self.token_b]
    }

    fn decimals(&self, token: Address) -> u8 {
        self.token_decimals(token)
    }

    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        if !self.is_token(base_token) || !self.is_token(quote_token) {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if base_token == quote_token {
            return Ok(1.0);
        }
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("fermi: stale lane (SP)".to_string()));
        }
        if !self.lane_price_within_pair_bounds() {
            return Err(AMMError::Msg(
                "fermi: price outside pair bounds (PB)".to_string(),
            ));
        }
        let price_e8 = self.lane.fair_price_e8 as f64 / FERMI_PRICE_E8_SCALE as f64;
        let (p, dec_base, dec_quote) = if base_token == self.token_a {
            (price_e8, self.decimals_a, self.decimals_b)
        } else {
            (1.0 / price_e8, self.decimals_b, self.decimals_a)
        };
        if !p.is_finite() || p <= 0.0 {
            return Ok(0.0);
        }
        let scale = 10f64.powi(dec_base as i32 - dec_quote as i32);
        Ok(p * scale)
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.active
            && self.lane.fair_price_e8 != 0
            && self.lane_is_fresh()
            && self.lane_price_within_pair_bounds()
    }

    fn simulate_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if !self.lane_is_fresh() {
            return Err(AMMError::Msg("fermi: stale lane (SP)".to_string()));
        }
        self.engine_quote(token_in, token_out, amount_in)
            .ok_or_else(|| AMMError::Msg("fermi: no quote for pair".to_string()))
    }

    fn simulate_swap_mut(
        &mut self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let out = self.simulate_swap(token_in, token_out, amount_in)?;
        if !out.is_zero() {
            self.vault_balances
                .entry(token_in)
                .and_modify(|b| *b = b.saturating_add(amount_in))
                .or_insert(amount_in);
            let bal = self
                .vault_balances
                .get(&token_out)
                .copied()
                .unwrap_or_default();
            self.vault_balances
                .insert(token_out, bal.saturating_sub(out));
        }
        Ok(out)
    }

    #[instrument(skip_all, fields(pool = %self.router_address))]
    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        batch::init_one(self, block_number, provider).await
    }

    async fn update<N, P>(&mut self, _provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        // M4: 周期对账（vault 余额、pair 活跃状态、registry lane 校准）在此接入。
        Ok(())
    }
}

// ============================================================================
// 测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256};

    // ---- 当前 Oracle 实测量（anvil fork block 26678637）----
    // 夹具中的 lane.update_block / last_synced_block 均固定为 BLOCK；
    // 链上 eth_call 通过 stateOverride 把 lane meta 的 update_block 改成同一块。
    const BLOCK: u64 = 26_678_637;

    const WETH_USDT_LANE: u64 = 149_786_497_077;
    const WETH_USDT_A: u128 = 0;
    const WETH_USDT_B: u16 = 6000;
    const WETH_USDT_G: u128 = 600_000_000_000_000_000;
    const WETH_USDT_VAULT_WETH: u128 = 880_899_733_536_001_733;
    const WETH_USDT_VAULT_USDT: u128 = 3_435_494_577;
    const WETH_USDT_MAX_WETH: u128 = 1_000_000_000_000_000_000;
    const WETH_USDT_MAX_USDT: u128 = 4_000_000_000_000;

    const CBBTC_USDT_LANE: u64 = 4_517_611_331_832;
    const CBBTC_USDT_A: u128 = 500_000_000_000_000_000;
    const CBBTC_USDT_B: u16 = 2000;
    const CBBTC_USDT_G: u128 = 600_000_000_000_000_000;
    const CBBTC_USDT_VAULT_CBBTC: u128 = 9_651_982;
    const CBBTC_USDT_VAULT_USDT: u128 = 3_435_494_577;
    const CBBTC_USDT_MAX_CBBTC: u128 = 10_000_000;
    const CBBTC_USDT_MAX_USDT: u128 = 4_000_000_000_000;

    // exact-out 链上对拍夹具（anvil fork block 26678945；WETH/USDT 参数与
    // 上面的 26678637 夹具相同，lane/vault 为当下值）。
    const EXACT_OUT_BLOCK: u64 = 26_678_945;
    const EXACT_OUT_LANE: u64 = 149_202_171_896;
    const EXACT_OUT_VAULT_WETH: u128 = 267_137_437_920_637_046;
    const EXACT_OUT_VAULT_USDT: u128 = 70_360_004;

    fn weth_usdt_c1() -> Vec<FermiCurveSegment> {
        let raw: [(i128, i128, i128, i128, i128, i128); 7] = [
            (
                3_333_333_333_333_334,
                6_666_666_667,
                0,
                0,
                0,
                500_000_000_000_000_000,
            ),
            (
                33_333_333_333_333_332,
                3_333_333_333_333_334,
                0,
                0,
                500_000_000_000_000_000,
                500_000_000_000_000_000,
            ),
            (
                66_666_666_666_666_664,
                33_333_333_333_333_332,
                0,
                0,
                500_000_000_000_000_000,
                1_000_000_000_000_000_000,
            ),
            (
                200_000_000_000_000_000,
                66_666_666_666_666_664,
                0,
                0,
                1_000_000_000_000_000_000,
                1_500_000_000_000_000_000,
            ),
            (
                333_333_333_333_333_312,
                200_000_000_000_000_000,
                0,
                0,
                2_500_000_000_000_000_000,
                2_500_000_000_000_000_000,
            ),
            (
                666_666_666_666_666_624,
                333_333_333_333_333_312,
                0,
                0,
                3_000_000_000_000_000_000,
                5_000_000_000_000_000_000,
            ),
            (
                1_000_000_000_000_000_000,
                666_666_666_666_666_624,
                0,
                0,
                2_000_000_000_000_000_000,
                8_000_000_000_000_000_000,
            ),
        ];
        raw.iter()
            .map(|&(x, y, a, b, c, d)| FermiCurveSegment { x, y, a, b, c, d })
            .collect()
    }

    fn weth_usdt_c2() -> Vec<FermiCurveSegment> {
        let raw: [(i128, i128, i128, i128, i128, i128); 5] = [
            (
                -250_000_000_000_000_000,
                -1_000_000_000_000_000_000,
                0,
                0,
                0,
                900_000_000_000_000_000,
            ),
            (
                -100_000_000_000_000_000,
                -250_000_000_000_000_000,
                0,
                0,
                -900_000_000_000_000_000,
                900_000_000_000_000_000,
            ),
            (
                100_000_000_000_000_000,
                -100_000_000_000_000_000,
                0,
                0,
                0,
                0,
            ),
            (
                250_000_000_000_000_000,
                100_000_000_000_000_000,
                0,
                0,
                -900_000_000_000_000_000,
                0,
            ),
            (
                1_000_000_000_000_000_000,
                250_000_000_000_000_000,
                0,
                0,
                0,
                -900_000_000_000_000_000,
            ),
        ];
        raw.iter()
            .map(|&(x, y, a, b, c, d)| FermiCurveSegment { x, y, a, b, c, d })
            .collect()
    }

    fn cbbtc_usdt_c1() -> Vec<FermiCurveSegment> {
        let raw: [(i128, i128, i128, i128, i128, i128); 7] = [
            (
                5_000_000_000_000_000,
                10_000_000_000,
                0,
                0,
                0,
                1_000_000_000_000_000_000,
            ),
            (
                50_000_000_000_000_000,
                5_000_000_000_000_000,
                0,
                0,
                0,
                1_000_000_000_000_000_000,
            ),
            (
                100_000_000_000_000_000,
                50_000_000_000_000_000,
                0,
                0,
                500_000_000_000_000_000,
                1_000_000_000_000_000_000,
            ),
            (
                300_000_000_000_000_000,
                100_000_000_000_000_000,
                0,
                0,
                1_000_000_000_000_000_000,
                1_500_000_000_000_000_000,
            ),
            (
                500_000_000_000_000_000,
                300_000_000_000_000_000,
                0,
                0,
                2_500_000_000_000_000_000,
                2_500_000_000_000_000_000,
            ),
            (
                1_000_000_000_000_000_000,
                500_000_000_000_000_000,
                0,
                0,
                3_000_000_000_000_000_000,
                5_000_000_000_000_000_000,
            ),
            (
                1_500_000_000_000_000_000,
                1_000_000_000_000_000_000,
                0,
                0,
                2_000_000_000_000_000_000,
                8_000_000_000_000_000_000,
            ),
        ];
        raw.iter()
            .map(|&(x, y, a, b, c, d)| FermiCurveSegment { x, y, a, b, c, d })
            .collect()
    }

    fn cbbtc_usdt_c2() -> Vec<FermiCurveSegment> {
        let raw: [(i128, i128, i128, i128, i128, i128); 5] = [
            (
                -150_000_000_000_000_000,
                -1_000_000_000_000_000_000,
                0,
                0,
                0,
                900_000_000_000_000_000,
            ),
            (
                -60_000_000_000_000_000,
                -150_000_000_000_000_000,
                0,
                0,
                -900_000_000_000_000_000,
                900_000_000_000_000_000,
            ),
            (60_000_000_000_000_000, -60_000_000_000_000_000, 0, 0, 0, 0),
            (
                200_000_000_000_000_000,
                60_000_000_000_000_000,
                0,
                0,
                -900_000_000_000_000_000,
                0,
            ),
            (
                1_000_000_000_000_000_000,
                200_000_000_000_000_000,
                0,
                0,
                0,
                -900_000_000_000_000_000,
            ),
        ];
        raw.iter()
            .map(|&(x, y, a, b, c, d)| FermiCurveSegment { x, y, a, b, c, d })
            .collect()
    }

    fn weth_usdt_pool() -> FermiPropPool {
        let weth = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let usdt = address!("0xdac17f958d2ee523a2206206994597c13d831ec7");
        let mut pool = FermiPropPool {
            token_a: weth,
            token_b: usdt,
            decimals_a: 18,
            decimals_b: 6,
            lane_index: fermi_lane_index(weth, usdt),
            virtual_address: fermi_virtual_address(FERMI_ORACLE_ADDRESS, weth, usdt),
            active: true,
            max_output: U256::from(WETH_USDT_MAX_WETH),
            max_output_b: U256::from(WETH_USDT_MAX_USDT),
            last_synced_block: BLOCK,
            ..Default::default()
        };
        pool.observe_target_block(BLOCK);
        pool.lane = FermiLane {
            update_block: BLOCK,
            flag: 1,
            fair_price_e8: WETH_USDT_LANE,
            a: WETH_USDT_A as u64,
            b: WETH_USDT_B,
        };
        pool.pair_params.a = WETH_USDT_A;
        pool.pair_params.b = WETH_USDT_B;
        pool.pair_params.c = 1_500_000_000_000;
        pool.pair_params.d = 1_500_000_000_000;
        pool.pair_params.e = 240_000_000_000;
        pool.pair_params.f = 5000;
        pool.pair_params.g = WETH_USDT_G;
        pool.pair_params.h = 2_000_000_000_000_000_000;
        pool.pair_params.c1 = weth_usdt_c1();
        pool.pair_params.c2 = weth_usdt_c2();
        pool.vault_balances
            .insert(weth, U256::from(WETH_USDT_VAULT_WETH));
        pool.vault_balances
            .insert(usdt, U256::from(WETH_USDT_VAULT_USDT));
        pool
    }

    /// exact-out 夹具：与 26678945 链上状态一致（lane/vault），last-trade 置零。
    fn weth_usdt_exact_out_pool() -> FermiPropPool {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        pool.lane.fair_price_e8 = EXACT_OUT_LANE;
        pool.lane.update_block = EXACT_OUT_BLOCK;
        pool.last_synced_block = EXACT_OUT_BLOCK;
        pool.observe_target_block(EXACT_OUT_BLOCK);
        pool.vault_balances
            .insert(weth, U256::from(EXACT_OUT_VAULT_WETH));
        pool.vault_balances
            .insert(usdt, U256::from(EXACT_OUT_VAULT_USDT));
        pool.last_trade_word = U256::ZERO;
        pool.last_trade_rev_word = U256::ZERO;
        pool
    }

    fn signed_amount(amount_out: u128) -> I256 {
        I256::try_from(-(amount_out as i128)).expect("int256 amount")
    }

    fn cbbtc_usdt_pool() -> FermiPropPool {
        let cbbtc = address!("0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf");
        let usdt = address!("0xdac17f958d2ee523a2206206994597c13d831ec7");
        let mut pool = FermiPropPool {
            token_a: cbbtc,
            token_b: usdt,
            decimals_a: 8,
            decimals_b: 6,
            lane_index: fermi_lane_index(cbbtc, usdt),
            virtual_address: fermi_virtual_address(FERMI_ORACLE_ADDRESS, cbbtc, usdt),
            active: true,
            max_output: U256::from(CBBTC_USDT_MAX_CBBTC),
            max_output_b: U256::from(CBBTC_USDT_MAX_USDT),
            last_synced_block: BLOCK,
            ..Default::default()
        };
        pool.observe_target_block(BLOCK);
        pool.lane = FermiLane {
            update_block: BLOCK,
            flag: 1,
            fair_price_e8: CBBTC_USDT_LANE,
            a: CBBTC_USDT_A as u64,
            b: CBBTC_USDT_B,
        };
        pool.pair_params.a = CBBTC_USDT_A;
        pool.pair_params.b = CBBTC_USDT_B;
        pool.pair_params.c = 1_000_000_000_000;
        pool.pair_params.d = 1_000_000_000_000;
        pool.pair_params.e = 8_000_000_000_000;
        pool.pair_params.f = 5000;
        pool.pair_params.g = CBBTC_USDT_G;
        pool.pair_params.h = 2_000_000_000_000_000_000;
        pool.pair_params.c1 = cbbtc_usdt_c1();
        pool.pair_params.c2 = cbbtc_usdt_c2();
        pool.vault_balances
            .insert(cbbtc, U256::from(CBBTC_USDT_VAULT_CBBTC));
        pool.vault_balances
            .insert(usdt, U256::from(CBBTC_USDT_VAULT_USDT));
        pool
    }

    #[test]
    fn engine_quote_forward_weth_usdt_matches_chain() {
        let pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let cases: [(u128, u128); 3] = [
            (10_000_000_000_000, 14_977),
            (1_000_000_000_000_000, 1_497_775),
            (5_000_000_000_000_000, 7_488_875),
        ];
        for (a, expected) in cases {
            let out = pool
                .engine_quote(weth, usdt, U256::from(a))
                .unwrap_or_else(|| panic!("weth fwd A={a} returned None"));
            assert_eq!(out, U256::from(expected), "weth fwd A={a}");
        }
    }

    #[test]
    fn engine_quote_reverse_weth_usdt_matches_chain() {
        let pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let cases: [(u128, u128); 3] = [
            (100_000, 66_755_350_351_214),
            (1_000_000, 667_553_503_512_142),
            (10_000_000, 6_675_535_035_121_426),
        ];
        for (a, expected) in cases {
            let out = pool
                .engine_quote(usdt, weth, U256::from(a))
                .unwrap_or_else(|| panic!("weth rev A={a} returned None"));
            assert_eq!(out, U256::from(expected), "weth rev A={a}");
        }
    }

    #[test]
    fn engine_quote_forward_cbbtc_usdt_matches_chain() {
        let pool = cbbtc_usdt_pool();
        let (cbbtc, usdt) = (pool.token_a, pool.token_b);
        let cases: [(u128, u128); 3] =
            [(1_000, 451_632), (10_000, 4_516_323), (100_000, 45_163_238)];
        for (a, expected) in cases {
            let out = pool
                .engine_quote(cbbtc, usdt, U256::from(a))
                .unwrap_or_else(|| panic!("cbbtc fwd A={a} returned None"));
            assert_eq!(out, U256::from(expected), "cbbtc fwd A={a}");
        }
    }

    #[test]
    fn engine_quote_reverse_cbbtc_usdt_matches_chain() {
        let pool = cbbtc_usdt_pool();
        let (cbbtc, usdt) = (pool.token_a, pool.token_b);
        let cases: [(u128, u128); 5] = [
            (1_000_000, 2_213),
            (10_000_000, 22_134),
            (100_000_000, 221_342),
            (1_000_000_000, 2_213_426),
            (2_000_000_000, 4_426_852),
        ];
        for (a, expected) in cases {
            let out = pool
                .engine_quote(usdt, cbbtc, U256::from(a))
                .unwrap_or_else(|| panic!("cbbtc rev A={a} returned None"));
            assert_eq!(out, U256::from(expected), "cbbtc rev A={a}");
        }
    }

    #[test]
    fn engine_quote_zero_vault_caps_output_to_zero() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        pool.vault_balances.insert(usdt, U256::ZERO);
        assert_eq!(
            pool.engine_quote(weth, usdt, U256::from(10_000_000_000_000u128)),
            Some(U256::ZERO)
        );
        pool.vault_balances.insert(weth, U256::ZERO);
        assert_eq!(
            pool.engine_quote(usdt, weth, U256::from(1_000_000u128)),
            Some(U256::ZERO)
        );
    }

    #[test]
    fn state_space_attaches_processed_head_to_fermi_target() {
        use crate::propamms::fermi_prop::types::IFermiEngine::TokenPair;
        use crate::state_space::StateSpace;

        let factory = crate::propamms::fermi_prop::factory::FermiPropFactory::new_default(1, 1);
        let mut pool = factory.skeleton(
            TokenPair {
                token0: address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                token1: address!("0xdac17f958d2ee523a2206206994597c13d831ec7"),
                active: true,
            },
            1,
        );
        let address = pool.virtual_address;
        pool.lane.update_block = 101;
        let head = Arc::new(AtomicU64::new(100));
        let mut state = StateSpace::default();
        state.realtime_head = head.clone();
        state.insert_amm(AMM::FermiPropPool(pool));

        let target = {
            let AMM::FermiPropPool(pool) = state.get(&address).unwrap() else {
                panic!("expected Fermi pool");
            };
            assert_eq!(pool.quote_target_block(), Some(101));
            assert!(pool.lane_is_fresh());
            pool.quote_target_block()
        };
        assert_eq!(target, Some(101));

        // 已处理块推进到 101 后，101 的报价立即过期（目标块必须晚于 head）。
        head.store(101, Ordering::Relaxed);
        {
            let AMM::FermiPropPool(pool) = state.get(&address).unwrap() else {
                panic!("expected Fermi pool");
            };
            assert!(!pool.lane_is_fresh());
        }

        let AMM::FermiPropPool(pool) = state.get_mut(&address).unwrap() else {
            panic!("expected Fermi pool");
        };
        pool.lane.update_block = 102;
        assert!(pool.lane_is_fresh());
    }

    #[test]
    fn engine_quote_targets_processed_head_plus_one() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let head = Arc::new(AtomicU64::new(BLOCK));
        pool.attach_processed_head(head.clone());

        // AMMS 已处理 N=BLOCK 时，Titan pending 报价目标应是 N+1。
        assert_eq!(pool.quote_target_block(), Some(BLOCK + 1));
        assert!(!pool.lane_is_fresh());
        assert!(pool.lane.update_block == BLOCK);
        assert!(pool
            .engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
            .is_none());

        pool.lane.update_block = BLOCK + 1;
        assert!(pool.lane_is_fresh());
        assert!(pool
            .engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
            .is_some());

        // 链上状态推进到 N+1 后，原 N+1 lane 立即过期，目标变为 N+2。
        head.store(BLOCK + 1, Ordering::Relaxed);
        assert_eq!(pool.quote_target_block(), Some(BLOCK + 2));
        assert!(!pool.lane_is_fresh());
        assert!(pool
            .engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
            .is_none());
    }

    #[test]
    fn engine_quote_rejects_price_outside_pair_bounds_pb() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let e = pool.pair_params.e;
        let f = pool.pair_params.f as u128;
        let delta = e * f / 10_000;
        let amount = U256::from(10_000_000_000_000u128);

        assert!(pool.lane_price_within_pair_bounds());
        pool.lane.fair_price_e8 = (e - delta) as u64;
        assert!(pool.lane_price_within_pair_bounds());
        pool.lane.fair_price_e8 = (e - delta - 1) as u64;
        assert!(!pool.lane_price_within_pair_bounds());
        assert!(pool.engine_quote(weth, usdt, amount).is_none());

        pool.lane.fair_price_e8 = (e + delta) as u64;
        assert!(pool.lane_price_within_pair_bounds());
        pool.lane.fair_price_e8 = (e + delta + 1) as u64;
        assert!(!pool.lane_price_within_pair_bounds());
        assert!(pool.engine_quote(weth, usdt, amount).is_none());

        // exact-out 同样经过 PB 校验。
        assert!(pool
            .engine_quote_exact_out(weth, usdt, U256::from(1_000_000u64))
            .is_none());
    }

    #[test]
    fn engine_quote_rejects_zero_amounts_like_chain_za() {
        let pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        assert!(pool.engine_quote(weth, usdt, U256::ZERO).is_none());
        assert!(pool.engine_quote(usdt, weth, U256::ZERO).is_none());
        assert!(pool.engine_quote_signed(weth, usdt, I256::ZERO).is_none());
        assert!(pool
            .engine_quote_exact_out(weth, usdt, U256::ZERO)
            .is_none());
    }

    #[test]
    fn engine_quote_rejects_stale_or_unknown_lane() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let amount_in = U256::from(10_000_000_000_000u128);
        let exact_out = I256::try_from(-1_000_000i128).unwrap();

        assert!(pool.lane_is_fresh());
        assert!(pool.engine_quote(weth, usdt, amount_in).is_some());

        // 链头推进而 Titan lane 没有更新：Oracle 的 quote 会因为 SP 失败，
        // 本地也必须拒绝 exact-in/exact-out、swap 模拟、价格与流动性判断。
        pool.observe_target_block(BLOCK + 1);
        assert!(!pool.lane_is_fresh());
        assert!(pool.engine_quote(weth, usdt, amount_in).is_none());
        assert!(pool.engine_quote_signed(weth, usdt, exact_out).is_none());
        assert!(pool.simulate_swap(weth, usdt, amount_in).is_err());
        assert!(pool.calculate_price(weth, usdt).is_err());
        assert!(!pool.has_sufficient_liquidity());

        // lane 追上 head 后恢复可用；lane 走在 head 前面（未到块）同样拒绝。
        pool.lane.update_block = BLOCK + 1;
        assert!(pool.lane_is_fresh());
        assert!(pool.engine_quote(weth, usdt, amount_in).is_some());
        assert!(pool.has_sufficient_liquidity());
        pool.observe_target_block(BLOCK);
        assert!(pool.engine_quote(weth, usdt, amount_in).is_none());

        // head 尚未建立（0）时保守拒绝，避免“未知新鲜度”被当作有效报价。
        pool.observe_target_block(0);
        assert!(pool.engine_quote(weth, usdt, amount_in).is_none());
    }

    #[test]
    fn engine_quote_cor_boundaries() {
        let weth_pool = weth_usdt_pool();
        let (weth, usdt) = (weth_pool.token_a, weth_pool.token_b);
        // 正向低金额：div1=10000 → a_norm=6,666,666,666 < 下界 6,666,666,667。
        let a_min = 6_676_836_827_861u128;
        assert!(weth_pool
            .engine_quote(weth, usdt, U256::from(a_min - 1))
            .is_none());
        assert_eq!(
            weth_pool
                .engine_quote(weth, usdt, U256::from(a_min))
                .unwrap(),
            U256::from(10_000u128)
        );
        // 反向：A=10000 → a_norm=6,666,666,666 < 下界；A=10001 起可报价。
        assert!(weth_pool
            .engine_quote(usdt, weth, U256::from(10_000u128))
            .is_none());
        assert_eq!(
            weth_pool
                .engine_quote(usdt, weth, U256::from(10_001u128))
                .unwrap(),
            U256::from(6_676_202_588_624u128)
        );

        let cbbtc_pool = cbbtc_usdt_pool();
        let (cbbtc, usdt2) = (cbbtc_pool.token_a, cbbtc_pool.token_b);
        assert!(cbbtc_pool
            .engine_quote(cbbtc, usdt2, U256::from(22u128))
            .is_none());
        assert_eq!(
            cbbtc_pool
                .engine_quote(cbbtc, usdt2, U256::from(23u128))
                .unwrap(),
            U256::from(10_387u128)
        );
    }

    #[test]
    fn engine_quote_il_boundaries_use_global_slot10_max_output() {
        let pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);

        // 正向：maxOutput[WETH] = 1e18；vault(WETH)+A > 1e18 → IL。
        let fwd_ok = WETH_USDT_MAX_WETH - WETH_USDT_VAULT_WETH;
        assert!(pool.engine_quote(weth, usdt, U256::from(fwd_ok)).is_some());
        assert!(pool
            .engine_quote(weth, usdt, U256::from(fwd_ok + 1))
            .is_none());

        // 反向：maxOutput[USDT] = 4e12；vault(USDT)+A > 4e12 → IL。
        let rev_ok = WETH_USDT_MAX_USDT - WETH_USDT_VAULT_USDT;
        assert_eq!(
            pool.engine_quote(usdt, weth, U256::from(rev_ok)).unwrap(),
            U256::from(WETH_USDT_VAULT_WETH)
        );
        assert!(pool
            .engine_quote(usdt, weth, U256::from(rev_ok + 1))
            .is_none());

        // cbBTC/USDT：maxOutput[cbBTC] = 1e7；vault(cbBTC)=9,651,982。
        let cbbtc_pool = cbbtc_usdt_pool();
        let (cbbtc, usdt2) = (cbbtc_pool.token_a, cbbtc_pool.token_b);
        assert!(cbbtc_pool
            .engine_quote(cbbtc, usdt2, U256::from(348_018u128))
            .is_some());
        assert!(cbbtc_pool
            .engine_quote(cbbtc, usdt2, U256::from(348_019u128))
            .is_none());
    }

    #[test]
    fn engine_quote_vault_imbalance_sweep_matches_chain() {
        let base = weth_usdt_pool();
        let (weth, usdt) = (base.token_a, base.token_b);
        // 固定 base vault，改变 quote vault 使 M 落在 c2 各段；A=1e16 正向。
        let fwd_cases: [(u128, u128); 7] = [
            (100_000_000, 14_977_226),
            (200_000_000, 14_977_226),
            (300_000_000, 14_977_364),
            (400_000_000, 14_977_578),
            (600_000_000, 14_977_750),
            (1_500_000_000, 14_977_750),
            (2_000_000_000, 14_977_750),
        ];
        for (v, expected) in fwd_cases {
            let mut pool = base.clone();
            pool.vault_balances.insert(usdt, U256::from(v));
            let out = pool
                .engine_quote(weth, usdt, U256::from(10u128.pow(16)))
                .unwrap_or_else(|| panic!("fwd V={v} returned None"));
            assert_eq!(out, U256::from(expected), "fwd V={v}");
        }

        // 反向 A=1e6，V 跨 c2 段（含 c2.c 插值项）。
        let rev_cases: [(u128, u128); 4] = [
            (100_000_000, 667_576_866_485_671),
            (1_500_000_000, 667_576_866_485_671),
            (2_000_000_000, 667_562_984_010_259),
            (4_000_000_000, 667_553_503_512_142),
        ];
        for (v, expected) in rev_cases {
            let mut pool = base.clone();
            pool.vault_balances.insert(usdt, U256::from(v));
            let out = pool
                .engine_quote(usdt, weth, U256::from(1_000_000u128))
                .unwrap_or_else(|| panic!("rev V={v} returned None"));
            assert_eq!(out, U256::from(expected), "rev V={v}");
        }
    }

    #[test]
    fn engine_quote_cbbtc_imbalance_segment4_matches_chain() {
        let mut pool = cbbtc_usdt_pool();
        let (cbbtc, usdt) = (pool.token_a, pool.token_b);
        pool.vault_balances
            .insert(usdt, U256::from(10_000_000_000u128));
        // M 落入 c2 第 4 段（d=-0.9e18）；a=5e17 使 delta1+a 放大。
        let out = pool
            .engine_quote(cbbtc, usdt, U256::from(100_000u128))
            .unwrap();
        assert_eq!(out, U256::from(45_167_367u128));
    }

    #[test]
    fn engine_quote_last_trade_same_block_correction() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);

        // 正向：同块 last-trade x 加到 div1，改变 c1 分档。
        // 链上 stateOverride @block26678637: x=1e12 → out=14969；x=1.5e12 → COR。
        pool.last_trade_word =
            (U256::from(1_000_000_000_000u128) << U256::from(64)) | U256::from(BLOCK);
        assert_eq!(
            pool.engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
                .unwrap(),
            U256::from(14_969u128)
        );
        pool.last_trade_word =
            (U256::from(1_500_000_000_000u128) << U256::from(64)) | U256::from(BLOCK);
        assert!(pool
            .engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
            .is_none());

        // 反向：同块 last-trade x 只参与重新分档，a_eff 保持原输入。
        let mut pool = weth_usdt_pool();
        pool.last_trade_rev_word =
            (U256::from(10_000_000_000u128) << U256::from(64)) | U256::from(BLOCK);
        assert_eq!(
            pool.engine_quote(usdt, weth, U256::from(1_000_000u128))
                .unwrap(),
            U256::from(667_546_456_448_228u128)
        );

        // 块号不同则不触发（fixture 初始字为 0，本条验证显式非当前块）。
        let mut pool = weth_usdt_pool();
        pool.last_trade_word =
            (U256::from(1_000_000_000_000u128) << U256::from(64)) | U256::from(BLOCK - 1);
        assert_eq!(
            pool.engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
                .unwrap(),
            U256::from(14_977u128)
        );
    }

    #[test]
    fn engine_quote_reverse_c1_upper_cap_matches_chain() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        // 放大 base vault，避免输出被 vault 余额截断，观察 c1 上界封顶本身。
        pool.vault_balances.insert(
            weth,
            U256::from(1_000_000_000_000_000_000_000_000_000_000u128),
        );
        let a = 3_000_000_000_000u128;
        let out = pool.engine_quote(usdt, weth, U256::from(a)).unwrap();
        assert_eq!(out, U256::from(1_000_624_881_740_005_971_484u128));
        let out2 = pool.engine_quote(usdt, weth, U256::from(a + 1)).unwrap();
        assert_eq!(out2, out);
    }

    #[test]
    fn engine_quote_caps_at_vault_balance() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        pool.vault_balances.insert(usdt, U256::from(1_000_000u128));
        let out = pool
            .engine_quote(weth, usdt, U256::from(100_000_000_000_000_000u128))
            .unwrap();
        assert_eq!(out, U256::from(1_000_000u128));
    }

    #[test]
    fn lane_apply_guard() {
        let mut pool = weth_usdt_pool();
        let newer = FermiLane {
            update_block: BLOCK + 1,
            flag: 1,
            fair_price_e8: 123,
            a: 0,
            b: 6000,
        };
        let older = FermiLane {
            update_block: BLOCK,
            flag: 1,
            fair_price_e8: 456,
            a: 0,
            b: 6000,
        };
        assert!(pool.apply_titan_lane(newer, Some(U256::from(2))));
        assert!(!pool.apply_titan_lane(older, Some(U256::from(3))));
        assert_eq!(pool.lane.fair_price_e8, 123);
    }

    #[test]
    fn deployment_key_and_virtual_address() {
        let pool = weth_usdt_pool();
        assert_eq!(
            pool.deployment_key(),
            (
                FERMI_ORACLE_ADDRESS,
                FERMI_ROUTER_ADDRESS,
                FERMI_VAULT_ADDRESS
            )
        );
        assert_ne!(pool.virtual_address, Address::ZERO);
    }

    #[test]
    fn new_takes_router_and_records_key_fields() {
        let router = address!("0x00000000000000000000000000000000000000aa");
        let base = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let quote = address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

        let pool = FermiPropPool::new(router, base, quote);
        assert_eq!(pool.router_address, router);
        assert_eq!(pool.token_a, base);
        assert_eq!(pool.token_b, quote);
        assert_eq!(pool.lane_index, fermi_lane_index(base, quote));
        assert_eq!(pool.oracle_address, Address::ZERO);
        assert_eq!(pool.vault_address, Address::ZERO);
        assert_eq!(pool.virtual_address, Address::ZERO);
    }

    fn address_topic(addr: Address) -> B256 {
        let mut bytes = [0u8; 32];
        bytes[12..].copy_from_slice(addr.as_slice());
        B256::from(bytes)
    }

    fn swapped_log(token_in: Address, token_out: Address, amount_in: U256) -> Log {
        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        let topics = vec![
            FERMI_SWAPPED_EVENT,
            address_topic(Address::ZERO),
            address_topic(token_in),
            address_topic(token_out),
        ];
        let log_data =
            alloy::primitives::LogData::new(topics, alloy::primitives::Bytes::from(data))
                .expect("test log data");
        Log {
            inner: alloy::primitives::Log {
                address: FERMI_ROUTER_ADDRESS,
                data: log_data,
            },
            block_hash: None,
            block_number: Some(BLOCK),
            block_timestamp: Some(0),
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(0),
            removed: false,
        }
    }

    fn pair_event_log(topic0: B256, base: Address, quote: Address, active: Option<bool>) -> Log {
        let data = match active {
            Some(active) => U256::from(u8::from(active)).to_be_bytes::<32>().to_vec(),
            None => Vec::new(),
        };
        let topics = vec![topic0, address_topic(base), address_topic(quote)];
        let log_data =
            alloy::primitives::LogData::new(topics, alloy::primitives::Bytes::from(data))
                .expect("test log data");
        Log {
            inner: alloy::primitives::Log {
                address: FERMI_ORACLE_ADDRESS,
                data: log_data,
            },
            block_hash: None,
            block_number: Some(BLOCK),
            block_timestamp: Some(0),
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(0),
            removed: false,
        }
    }

    #[test]
    fn sync_updates_last_trade_from_router_swapped() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);

        // 正向：x = amountIn(base) * lane / scale。
        let amt = U256::from(1_000_000_000_000_000u128);
        let log = swapped_log(weth, usdt, amt);
        let _ = pool.sync(&log).unwrap();
        let x = (1_000_000_000_000_000u128 * WETH_USDT_LANE as u128) / 10u128.pow(20);
        assert_eq!(
            pool.last_trade_word,
            (U256::from(x) << U256::from(64)) | U256::from(BLOCK)
        );

        // 反向：x = amountIn(quote)，直接以 quote 原单位记录。
        let mut pool = weth_usdt_pool();
        let log = swapped_log(usdt, weth, U256::from(1_000_000u128));
        let _ = pool.sync(&log).unwrap();
        assert_eq!(
            pool.last_trade_rev_word,
            (U256::from(1_000_000u128) << U256::from(64)) | U256::from(BLOCK)
        );
    }

    #[test]
    fn max_output_slot_matches_trace() {
        let weth = address!("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        // v1 历史槽（slot 8），保留对照。
        assert_eq!(
            fermi_max_output_slot(weth),
            b256!("5cc08dfcef394bb3e1501dd9c602b313a910bc96e6e3b9f14c10c5608560cb26")
        );
        // 当前 Oracle：slot 10 mapping key，实测 eth_getStorageAt 即 IL 边界来源。
        assert_eq!(
            fermi_oracle_max_output_slot(weth),
            b256!("d0bcf4df132c65dad73803c5e5e1c826f151a3342680034a8a4c8e5f8eb0c13c")
        );
    }

    fn transfer_log(token: Address, from: Address, to: Address, amount: U256) -> Log {
        let data = amount.to_be_bytes::<32>().to_vec();
        let topics = vec![ERC20_TRANSFER_EVENT, address_topic(from), address_topic(to)];
        let log_data =
            alloy::primitives::LogData::new(topics, alloy::primitives::Bytes::from(data))
                .expect("test log data");
        Log {
            inner: alloy::primitives::Log {
                address: token,
                data: log_data,
            },
            block_hash: None,
            block_number: Some(BLOCK),
            block_timestamp: Some(0),
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(1),
            removed: false,
        }
    }

    #[test]
    fn sync_updates_vault_balances_from_erc20_transfer() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        let vault = pool.vault_address;
        let user = address!("0x00000000000000000000000000000000000000aa");
        let before_weth = pool.vault_balances[&weth];
        let before_usdt = pool.vault_balances[&usdt];
        let amount = U256::from(123_456_789u128);
        pool.vault_ledger
            .anchor(BLOCK.saturating_sub(1), before_weth, before_usdt);

        // token 转入 vault：增加余额；token 转出 vault：减少余额。
        let _ = pool.sync(&transfer_log(weth, user, vault, amount)).unwrap();
        assert_eq!(pool.vault_balances[&weth], before_weth + amount);
        assert_eq!(pool.vault_balances[&usdt], before_usdt);
        assert_eq!(
            pool.vault_ledger.current(),
            (before_weth + amount, before_usdt)
        );

        let _ = pool.sync(&transfer_log(weth, vault, user, amount)).unwrap();
        assert_eq!(pool.vault_balances[&weth], before_weth);
        assert_eq!(pool.vault_ledger.current(), (before_weth, before_usdt));

        // 其它 token 流入 vault 也加入本地账本（共享 vault 可能收取其它 token）。
        let other = address!("0x00000000000000000000000000000000000000bb");
        let _ = pool
            .sync(&transfer_log(other, user, vault, U256::from(7u64)))
            .unwrap();
        assert_eq!(pool.vault_balances[&other], U256::from(7u64));
        assert_eq!(pool.vault_ledger.current(), (before_weth, before_usdt));

        // 与 vault 无关的 Transfer 不改变余额。
        let _ = pool.sync(&transfer_log(weth, user, other, amount)).unwrap();
        assert_eq!(pool.vault_balances[&weth], before_weth);
    }

    #[test]
    fn transfer_at_vault_snapshot_block_is_not_double_counted() {
        let mut pool = weth_usdt_pool();
        let (weth, _usdt) = (pool.token_a, pool.token_b);
        let vault = pool.vault_address;
        let user = address!("0x00000000000000000000000000000000000000aa");
        pool.vault_snapshot_block = BLOCK;
        let before = pool.vault_balances[&weth];
        let _ = pool
            .sync(&transfer_log(weth, user, vault, U256::from(123u64)))
            .unwrap();
        assert_eq!(pool.vault_balances[&weth], before);
    }

    #[test]
    fn engine_quote_signed_exact_out_weth_usdt_matches_chain() {
        let pool = weth_usdt_exact_out_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);

        // 正向：请求 USDT 输出；部分目标被 vault / c1 上限截断。
        let fwd: [(u128, u128, u128); 6] = [
            (1_000_000, 670_295_208_388_425, 1_000_000),
            (100_000_000, 47_161_973_543_390_359, 70_360_004),
            (10_000_000_000, 47_162_471_416_834_166, 70_360_004),
            (1_000_000_000_000, 47_204_697_853_578_474, 70_360_004),
            (100_000_000_000_000, 47_214_150_136_084_652, 70_360_004),
            (10_000_000_000_000_000, 47_214_150_136_084_652, 70_360_004),
        ];
        for (target, expected_in, expected_out) in fwd {
            let got = pool
                .engine_quote_signed(weth, usdt, signed_amount(target))
                .unwrap_or_else(|| panic!("exact-out fwd target={target} returned None"));
            assert_eq!(
                got.0,
                U256::from(expected_in),
                "exact-out fwd in target={target}"
            );
            assert_eq!(
                got.1,
                U256::from(expected_out),
                "exact-out fwd out target={target}"
            );
            assert_eq!(
                pool.engine_quote_exact_out(weth, usdt, U256::from(target)),
                Some(U256::from(expected_in)),
                "exact-out convenience target={target}"
            );
        }

        // 反向：请求 WETH 输出；target<=V-1e12 为 COR；超过 vault 时返回 vault。
        let rev: [(u128, Option<(u128, u128)>); 7] = [
            (1_000_000_000_000, None),
            (100_000_000_000_000, Some((149_212, 100_000_000_000_000))),
            (
                1_000_000_000_000_000,
                Some((1_492_112, 1_000_000_000_000_000)),
            ),
            (
                10_000_000_000_000_000,
                Some((14_921_113, 10_000_000_000_000_000)),
            ),
            (
                100_000_000_000_000_000,
                Some((149_211_125, 100_000_000_000_000_000)),
            ),
            (
                1_000_000_000_000_000_000,
                Some((398_612_724, 267_137_437_920_637_046)),
            ),
            (
                100_000_000_000_000_000_000,
                Some((398_707_084, 267_137_437_920_637_046)),
            ),
        ];
        for (target, expected) in rev {
            let got = pool.engine_quote_signed(usdt, weth, signed_amount(target));
            match expected {
                None => assert!(got.is_none(), "exact-out rev target={target} should be COR"),
                Some((expected_in, expected_out)) => {
                    let got = got
                        .unwrap_or_else(|| panic!("exact-out rev target={target} returned None"));
                    assert_eq!(
                        got.0,
                        U256::from(expected_in),
                        "exact-out rev in target={target}"
                    );
                    assert_eq!(
                        got.1,
                        U256::from(expected_out),
                        "exact-out rev out target={target}"
                    );
                }
            }
        }
    }

    #[test]
    fn engine_quote_exact_out_last_trade_same_block() {
        let (weth, usdt) = {
            let p = weth_usdt_exact_out_pool();
            (p.token_a, p.token_b)
        };

        // 正向：x 在 c1 分档前累加到“输出目标”；加完后不封顶，超过末段即 COR。
        let cases: [(u128, Option<(u128, u128)>); 3] = [
            (10_000_000_000, Some((670_302_285_889_800, 1_000_000))),
            (1_000_000_000_000, Some((670_902_433_043_926, 1_000_000))),
            (1_500_000_000_000, None),
        ];
        for (x, expected) in cases {
            let mut pool = weth_usdt_exact_out_pool();
            pool.last_trade_word = (U256::from(x) << U256::from(64)) | U256::from(EXACT_OUT_BLOCK);
            let got = pool.engine_quote_signed(weth, usdt, signed_amount(1_000_000));
            match expected {
                None => assert!(got.is_none(), "fwd last-trade x={x} should be COR"),
                Some((expected_in, expected_out)) => {
                    let got = got.unwrap_or_else(|| panic!("fwd last-trade x={x} None"));
                    assert_eq!(got, (U256::from(expected_in), U256::from(expected_out)));
                }
            }
        }

        // 反向用 sub_key=1；同一 x 先折算成 quote notional 再加。
        let rev_cases: [(u128, Option<(u128, u128)>); 2] = [
            (1_000_000_000_000, Some((149_292, 100_000_000_000_000))),
            (100_000_000_000_000, None),
        ];
        for (x, expected) in rev_cases {
            let mut pool = weth_usdt_exact_out_pool();
            pool.last_trade_rev_word =
                (U256::from(x) << U256::from(64)) | U256::from(EXACT_OUT_BLOCK);
            let got = pool.engine_quote_signed(usdt, weth, signed_amount(100_000_000_000_000));
            match expected {
                None => assert!(got.is_none(), "rev last-trade x={x} should be COR"),
                Some((expected_in, expected_out)) => {
                    let got = got.unwrap_or_else(|| panic!("rev last-trade x={x} None"));
                    assert_eq!(got, (U256::from(expected_in), U256::from(expected_out)));
                }
            }
        }
    }

    #[test]
    fn engine_quote_exact_out_c1_and_vault_output_caps() {
        // WETH/USDT 参数下 c1 输出上限：forward=1.5e12 USDT raw。
        // 提高 USDT vault 使 vault 不再先截断，验证 c1 上限直接生效。
        let mut pool = weth_usdt_exact_out_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        pool.vault_balances
            .insert(usdt, U256::from(100_000_000_000_000_000_000u128));
        pool.max_output = U256::from(1_000_000_000_000_000_000_000_000_000_000u128);
        let got = pool
            .engine_quote_signed(weth, usdt, signed_amount(100_000_000_000_000))
            .expect("fwd c1 cap");
        assert_eq!(
            got,
            (
                U256::from(1_006_152_217_288_015_631_504u128),
                U256::from(1_500_000_000_000u128)
            )
        );

        // 反向：提高 WETH vault/maxOutput_b，允许请求超过 c1 上限；
        // 实际输出被 c1 上限折算到 base：1.5e12*scale/lane。
        let mut pool = weth_usdt_exact_out_pool();
        pool.vault_balances.insert(
            weth,
            U256::from(1_000_000_000_000_000_000_000_000_000_000u128),
        );
        pool.max_output_b = U256::from(1_000_000_000_000_000_000_000_000_000_000u128);
        let got = pool
            .engine_quote_signed(usdt, weth, signed_amount(2_000_000_000_000_000_000_000))
            .expect("rev c1 cap");
        assert_eq!(
            got,
            (
                U256::from(1_501_199_999_995u128),
                U256::from(1_005_347_295_510_926_735_926u128)
            )
        );
    }

    #[test]
    fn engine_quote_exact_out_c2_midpoint_uses_curve_target() {
        // target 超过 c1 上限时，M 使用 curve_target=min(target,c1_max_out)；
        // 用 vault USDT=1.5e12 让 "原 target" 与 "c1 截断 target" 的 M
        // 落在不同 c2 段（链上 target=1e14 的实测值）。
        let mut pool = weth_usdt_exact_out_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        pool.vault_balances
            .insert(usdt, U256::from(1_500_000_000_000u128));
        pool.max_output = U256::from(1_000_000_000_000_000_000_000_000_000_000u128);
        let got = pool
            .engine_quote_signed(weth, usdt, signed_amount(100_000_000_000_000))
            .expect("fwd c2 curve target");
        assert_eq!(
            got,
            (
                U256::from(1_006_353_649_160_788_994_466u128),
                U256::from(1_500_000_000_000u128)
            )
        );
    }

    #[test]
    fn engine_quote_exact_out_il_uses_computed_input() {
        let (weth, usdt) = {
            let p = weth_usdt_exact_out_pool();
            (p.token_a, p.token_b)
        };

        // 正向 target=1e6 USDT 需 670295208388425 wei WETH；IL 边界在
        // vaultWETH + amountIn。
        let mut pool = weth_usdt_exact_out_pool();
        let ain = 670_295_208_388_425u128;
        pool.max_output = U256::from(EXACT_OUT_VAULT_WETH + ain);
        assert!(pool
            .engine_quote_signed(weth, usdt, signed_amount(1_000_000))
            .is_some());
        pool.max_output = U256::from(EXACT_OUT_VAULT_WETH + ain - 1);
        assert!(pool
            .engine_quote_signed(weth, usdt, signed_amount(1_000_000))
            .is_none());

        // 反向 target=1e14 WETH 需 149212 raw USDT。
        let mut pool = weth_usdt_exact_out_pool();
        pool.max_output_b = U256::from(EXACT_OUT_VAULT_USDT + 149_212);
        assert!(pool
            .engine_quote_signed(usdt, weth, signed_amount(100_000_000_000_000))
            .is_some());
        pool.max_output_b = U256::from(EXACT_OUT_VAULT_USDT + 149_212 - 1);
        assert!(pool
            .engine_quote_signed(usdt, weth, signed_amount(100_000_000_000_000))
            .is_none());
    }

    #[test]
    fn imbalance_m_zero_vault_returns_none_without_panic() {
        assert!(imbalance_m(
            U256::ZERO,
            U256::ZERO,
            U256::ZERO,
            5000,
            U256::from(1_000_000_000_000_000_000u128)
        )
        .is_none());
    }

    #[test]
    fn lane_is_fresh_rejects_future_blocks_in_statespace() {
        let mut pool = weth_usdt_pool();
        let head = Arc::new(AtomicU64::new(BLOCK));
        pool.attach_processed_head(head);
        pool.lane.update_block = BLOCK + 1;
        assert!(pool.lane_is_fresh());
        pool.lane.update_block = BLOCK + 2;
        assert!(
            !pool.lane_is_fresh(),
            "N+2 lane must not be accepted as N+1 quote"
        );
    }

    #[test]
    fn same_block_last_trade_uses_quote_target_not_event_watermark() {
        let (weth, usdt) = {
            let p = weth_usdt_pool();
            (p.token_a, p.token_b)
        };
        let mut pool = weth_usdt_pool();
        pool.attach_processed_head(Arc::new(AtomicU64::new(BLOCK)));
        pool.lane.update_block = BLOCK + 1;
        pool.last_synced_block = BLOCK; // Swapped at N has been processed.
        pool.last_trade_word =
            (U256::from(1_000_000_000_000u128) << U256::from(64)) | U256::from(BLOCK);
        assert_eq!(
            pool.engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
                .unwrap(),
            U256::from(14_977u128),
            "trade at processed block N must not be treated as same-block for target N+1"
        );

        pool.last_trade_word =
            (U256::from(1_000_000_000_000u128) << U256::from(64)) | U256::from(BLOCK + 1);
        assert_eq!(
            pool.engine_quote(weth, usdt, U256::from(10_000_000_000_000u128))
                .unwrap(),
            U256::from(14_969u128),
            "trade at the quote target block must still apply same-block correction"
        );
    }

    #[test]
    fn pair_unregistered_deactivates_pool() {
        let mut pool = weth_usdt_pool();
        let (weth, usdt) = (pool.token_a, pool.token_b);
        assert!(pool.sync_events().contains(&FERMI_PAIR_UNREGISTERED_EVENT));
        assert!(pool.active);
        let log = pair_event_log(FERMI_PAIR_UNREGISTERED_EVENT, weth, usdt, None);
        assert!(matches!(pool.sync(&log).unwrap(), SyncAction::None));
        assert!(!pool.active);
    }

    #[test]
    fn engine_scale_rejects_reversed_or_oversized_decimals() {
        let mut pool = weth_usdt_pool();
        assert!(pool.engine_scale().is_some());
        pool.decimals_a = 6;
        pool.decimals_b = 18;
        assert!(pool.engine_scale().is_none());
        pool.decimals_a = 50;
        pool.decimals_b = 0;
        assert!(pool.engine_scale().is_none());
    }
}
