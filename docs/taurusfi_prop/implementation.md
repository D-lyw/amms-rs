# TaurusFi — amms-rs 模块设计与实现

> 状态：**已实现（2026-12-28）**；`AMMS_CODEGEN=0 cargo test --lib taurusfi` 20 passed。  
> 协议机制见 [`protocol.md`](protocol.md)，证据见 [`internal.md`](internal.md)。
> **v3/v4 已最终取代本文前部的 `mode4` / 20-bit `lo` / 旧 capacity / 权重方向待定等历史写法；冲突处以 protocol §10/§11 为准。**
> 源码：`src/propamms/taurusfi_prop/{types,mod,titan,batch,factory}.rs`。

---

## 1. 文件布局（照 `stelaxis_prop`）

```
src/propamms/taurusfi_prop/
  mod.rs       TaurusFiPropPool 状态；freshness gate；exact-in 五档数学；
               AutomatedMarketMaker 实现
  types.rs     地址常量 / ABI / lane slot / word decode+encode / virtual_address
  titan.rs     apply_titan_snapshot（Titan v2 → lane）
  batch.rs     init_one / init_batch（配置 + 余额；容量系数从 word 直接算，无需校准）
  factory.rs   TaurusFiPropFactory / discover（辅助）
```

接线点（与 Stelaxis / bopamm 相同）：

- `src/dispatch/amm.rs`：`AMM::TaurusFiPropPool`
- `src/propamms/mod.rs`：`pub mod taurusfi_prop;`
- `src/dispatch/factory.rs`：`Variant`、`init_batch` / `sync_all_pools`、`factory!`
- `src/state_space/mod.rs`：`build_query_chunks`（query address = venue,
  token 地址 = token0/token1，用于 Swapped）、`insert_amm` 绑定
  `processed_head`、`resolve_taurusfi_targets`（venue→虚拟子池 fan-out）
- `src/state_space/titan_consumer.rs`：`pool_requires_titan_stream`、
  `titan_pool_addresses`、`apply_snapshot_to_state` 的 TaurusFi 分支、
  可选的 `reconcile_taurusfi_lanes`（Registry 读 fallback）
- `src/state_space/filters/value.rs`：AMM 权重分支

---

## 2. 池字段

核心（与 v2 报告一致，略调整）：

```rust
pub struct TaurusFiPropPool {
    pub venue: Address,       // 0x2086…f953
    pub oracle: Address,      // PricingEngine 0xda75…02d2
    pub registry: Address,    // PrioUpdateRegistry
    pub vault: Address,       // 0x8b28…439e
    pub token_base: Address,  // getPool 的 base 方向（不是排序 token）
    pub token_quote: Address,

    pub decimals_base: u8,
    pub decimals_quote: u8,
    pub price_scale: U256,    // getPool()[2]

    pub weights: [u64; 5],    // getLiquidity 前 5 个
    pub weight_sum: u64,      // sum(weights)；不硬编码 params 语义
    pub params: [U256; 19],   // 备查，不参与计算
    pub liquidity_words: [U256; 16],

    // lane
    pub quote_word: U256,
    pub word_header_ts: u32,
    pub hi: u32,
    pub lo: u32,
    pub ts_ms: u64,
    pub up: u32,
    pub down: u32,
    pub mid: u64,
    pub quote_slot: Option<u64>,
    pub quote_block: Option<u64>,
    pub pair_sequence: U256,

    // capacity（从 lane word 直接派生，闭式；见 protocol §4.3）
    pub buy8: u8,             // (A >> 32) & 0xff / hi >> 12
    pub sell8: u8,            // (A >> 24) & 0xff / (hi >> 4) & 0xff
    pub mode4: u8,            // (A >> 20) & 0xf / hi & 0xf；live 恒 0
    pub f_buy_bps: u32,       // f(buy8) = buy8==0 ? 10000 : buy8*10000/255
    pub f_sell_bps: u32,      // f(sell8)= sell8==0 ? 10000 : sell8*10000/255

    // same-block consumed [sell_base, buy_base]，input raw
    pub consumed: [U256; 2],
    pub consumed_block: u64,

    // StateSpace
    pub virtual_address: Address,
    pub chain_id: u64,
    pub created_block: u64,
    pub last_synced_block: u64,
    pub processed_head: Option<Arc<AtomicU64>>, // 永不缓存
    pub target_block: Arc<AtomicU64>,           // 测试/显式目标
}
```

`virtual_address = keccak256(abi.encode("TaurusFiProp", venue, sorted(token_a, token_b)))`
（与其它 propAMM 的虚拟子池约定一致；consumer pools_index 需按同一描述派生）。

`quote_target_block() -> Option<u64>`：`target_block` 若非 0 用它，否则
`processed_head + 1`（与 Stelaxis 的 `quote_target_block` 相同）。
不要把 target 缓存到字段；只读 `AtomicU64`。

`attach_processed_head(Arc<AtomicU64>)`：与其它模块相同的接线。

---

## 3. 状态更新

### 3.1 Titan snapshot（`titan.rs`）

对每个 snapshot.venue：

1. `venue.quote_address == pool.venue` 才处理；
2. `assetPairs` 中按 token 地址匹配（`token_1/token_2` 可交换），取命中下标；
   用同下标的 `pairSequences[i]` 做单调 guard（`<= pool.pair_sequence` →
   sequence_drops；与 Stelaxis 相同）；
3. `stateOverride[registry].stateDiff[taurusfi_lane_slot(base,quote)]` 取 word；
   必须恰为 1 word、`numSlots==1`；
4. 解码 `headerTs/buy8/sell8/mode4/lo/tsMs/up/down/mid`；校验
   - `mode4 == 0`（live 恒成立；非 0 → 拒绝，语义未定）
   - `slot` 存在且 `headerTs == 1606824023 + 12*slot`
   - `blockNumber` 存在且（若处理 next-block）它是目标块（我们存 `quote_block`）
   - 不满足 → stale_rejected / malformed_rejected（不写）；
5. 通过后写 lane 字段、`quote_slot=venue.slot`、`quote_block=venue.block_number`，
   `pair_sequence = sequence`；返回 affected。

**注意**：stateDiff 是增量。消费端累积（同 `titan_stream` 的 venue 合并/上游逻辑）
——在模块内不能因为这一帧缺该 pair 的槽就清空本地 lane；缺失 → 不更新。

其它两个 pair 的槽可能在同一帧出现；每个 pool 只认自己的 slot。

### 3.2 同块 consumed

- `Swapped`（topic0、topics[2]/[3] tokenIn/tokenOut、data[0]=amountIn）：
  - `resolve_taurusfi_targets` 必须把 venue 上的事件 fan-out 到同 venue 的所有
    TaurusFi 虚拟池；pool.sync 再按 (tokenIn,tokenOut) 过滤；
  - 方向：
    - `tokenIn==base`（sell base）：`consumed[0] += amountIn`
    - `tokenIn==quote`（buy base）：`consumed[1] += amountIn`
  - 新块第一条事件：`if block != consumed_block { consumed=[0,0]; consumed_block=block }`；
  - 只记录 block_number 的 `Swapped`（status 已在 StateSpace 过滤）。
- `simulate_swap_mut`：`simulate_swap` 成功后，用 `quote_target_block()` 作为
  consumed block，按 input 累加；与事件路径**互斥**（不要同时计）。

### 3.3 周期 reconcile（可选，不建议放进 30s 高频任务）

- 读 Registry lane：`eth_getStorageAt(registry, laneSlot, block)`。
  链上 lane 一般落后 Titan（Titan 是 next-block），所以通常只能
  “链上比本地新才更新”，不能修 next-block 状态；作为断流时的模式自证。
- 配置（getPool/getLiquidity/getParams）和 vault 余额用 `batch::refresh` /
  低频任务刷新；vault 余额可由 ERC20 Transfer 账本或 `balanceOf(vault)` 读。
- `reconcile` 内不得在 state 写锁里发 RPC（三段式，见 principles §3 规则 5）。

---

## 4. 新鲜度 / quote 语义

```text
target_block = quote_target_block()              // processed_head + 1
target_ts    = 1606824023 + 12 * quote_slot     // quote_slot 来自最新快照
fresh := numSlots == 1
      && quote_block == target_block (若已知)
      && word_header_ts == target_ts
```

- `simulate_swap*` / `calculate_price` / `has_sufficient_liquidity` 都必须过 gate；
  旧 lane 返回 `Err(StaleQuote)` / None，不能“再报旧价”。
- 链上 `isActive`：stale → false；本地 gate 用它 + 余额 + amount>0。
- `quote` 纯函数（用于测试）不做 freshness，调用者负责 gate（与 Stelaxis 相同）。
  amount == 0：本地返回错（对应 `0x1f2a2005`），不要返回 0。
- `quote_exact_out`：同一 5 档阶梯反演（逐档 ceil），`simulate_swap_exact_out` 已 override。

### 4.1 exact-in 实现（v3/v4 + P1 consumed 修正）

```text
let sell_base = token_in == token_base;
let d = D();
let f_bps = capacity_bps(sell_base);       // F_bp 定点：byte==0?10000:floor(byte*10000/255)
let skip = consumed[idx];                 // 输入单位；只在同块生效
for i in 0..5 {
    let p_i = sell ? mid-down-i*step : mid+up+i*step;
    if i == 4 { p_i ∓= tail*step }        // tail=getParams()[11]+getParams()[12]
    if p_i <= 0 { break; }
    // v3 单一 fraction（不先 floor total_out）
    let cap_out_i = bal_out * f_bps * w_i / (10000 * weight_sum);
    let cap_in_i = sell ? ceil_div(cap_out_i*D, p_i) : ceil_div(cap_out_i*p_i, D);
    if skip >= cap_in_i { skip -= cap_in_i; continue; }
    let avail = cap_in_i - skip;
    let used_out = sell ? skip*p_i/D : skip*D/p_i;   // v4/P1：skip 已消耗的输出
    let avail_out = cap_out_i - used_out;             // 本档剩余输出预算
    skip = 0;
    let take = min(rem, avail);
    let out_i = if take == avail { avail_out }        // 满档直接给预算
                else { min(floor(take*factor), avail_out) };
    out += out_i; rem -= take;
    if rem == 0 { return out; }
}
Err(InsufficientLiquidity)   // 0xbb55fd27
```

- `p_i` 用 U256/u128 中间量；`i*step` 可超 u32；`step==0` 取 `default_step`。
- 余额：`bal_out` 是 vault 中 out-token 最新余额；容量 = `bal_out*F_bp*w_i/(10000*Σw)`。
- `f_bps` 用 `f(buy8)`/`f(sell8)`；不要用 `hi*10000 / 2^20`。

### 4.2 已确认的边界 / 测试向量

- `quote(0)` → Err(AmountZero / `0x1f2a2005`)，不是 0。
- 非零小额可返回 0（不 revert）。
- 超总量 → InsufficientLiquidity；不能先检查 global total 再输出。
- 首档边界与总容量见 `internal.md` §3.1/3.2；测试里用冻结快照的
  `f_bps` 值（0.7294、0.8 等）。

---

## 5. 数据源

- Titan v2 用现有 `state_space::titan_stream` / `titan_consumer`：
  `pool_requires_titan_stream` 加 TaurusFi 分支；
  `titan_pool_addresses` 也要加（虚拟池地址 → venue 映射）。
- `apply_snapshot_to_state` 在短写锁内调用 `apply_titan_snapshot`；affected 列表
  通过 `hooks.notify`。
- `assetPairs` 的顺序不稳定；必须按 token 地址匹配（Stelaxis 的 `pair_position`）。
- `getPool/getLiquidity/getParams` 低频，勿用 Titan stream 每帧重读。
- `balanceOf(vault)`：TaurusFi 的容量依赖它，不能用 Titan 的 ETH balance/nonce
  override；可以通过 ERC20 Transfer 事件账本（需要 resolve vault → 所有 pool）
  或低频 `eth_call`。若选择 Transfer，需覆盖 token 合约的 Transfer 日志并
  路由到共享同一 vault 的所有 TaurusFi 虚拟池（按 out-token 更新对应余额）。
- `Swapped` 从 venue 发，StateSpace key 是虚拟地址 → 必须
  `resolve_taurusfi_targets` 做 venue→pool fan-out（和 Stelaxis 一样；静态
  `build_query_chunks` 需要把 venue 加入 topic query 地址集合）。

---

## 6. 容量系数（已闭合）

### 6.1 公式

```text
buy8  = (A >> 32) & 0xff        // hi >> 12
sell8 = (A >> 24) & 0xff        // (hi >> 4) & 0xff
mode4 = (A >> 20) & 0xf         // hi & 0xf        （live 恒 0）

f(x) = x == 0 ? 10000 : (x * 10000) / 255         // 整数 floor

F_buy_bps  = f(buy8)
F_sell_bps = f(sell8)                              // mode4 == 0
total_cap_out = bal_out * F_bps / 10000
```

- 不是 `hi/2^20`；`hi = A>>20 = (buy8<<12)|(sell8<<4)|mode4`。
- `f(0)=10000`（0 与 255 都表示整仓；实测 buy8=0、sell8=0 时容量≈100% 余额）。
- `mode4 != 0` 在 live 中从未出现；实测它会改 buy 的阶梯分布（总 F_buy 不变）
  与 sell 的总容量。**实现遇到 `mode4 != 0` 拒绝报价**，不要猜。
- 容量系数不再需要 `eth_simulateV1` 校准、也不要作为配置项；从当前 lane word
  直接派生即可。`f_bps` 可以在 apply snapshot 时更新（或每次 quote 从字段算）。
- 档位分配：`cap_out_i = floor(total_cap_out*w_i/Σw)`（直接乘除）；
  `cap_in_i = ceil(...)`；`out_i = min(floor(...), cap_out_i)`（见 §4.1）。

### 6.2 已验证的样本（测试 fixture）

| pair | 方向 | hi | buy8 | sell8 | F |
|---|---:|---:|---:|---:|---:|
| WETH/USDC | buy | 765120 | 186 | 204 | 0.7294 |
| WETH/USDC | sell | 765120 | 186 | 204 | 0.8000 |
| WETH/USDC | buy | 781504 | 190 | 204 | 0.7450 |
| WETH/USDC | sell | 781504 | 190 | 204 | 0.8000 |
| WETH/USDC | buy | 900000 | 219 | 186 | 0.8588 |
| WETH/USDC | sell | 900000 | 219 | 186 | 0.7294 |
| WETH/USDT | buy | 4096 | 1 | 0 | 0.0039 |
| WETH/USDT | sell | 4096 | 1 | 0 | ≈1.0 (f(0)) |
| USDC/USDT | buy | 4096 | 1 | 0 | 0.0039 |
| USDC/USDT | sell | 4096 | 1 | 0 | ≈1.0 (f(0)) |

（old v2 report 的 0.8/1.0 固定值 / `hi/2^20` 都是巧合/近似。）

---

## 7. 测试 / 验收（计划）

单元（`cargo test --lib taurusfi_prop`）：

- word decode：live 3 个 word（`internal.md` §1.1）→ hi/lo/tsMs/up/down/mid；
  slot 计算对拍。
- exact-in 向量：旧/新快照 + 跨档 + 首档顶 + `0xbb55fd27` + `0x1f2a2005`；
- 容量：首档 `cap0`、总量（按 §6 闭式 F）、余额 ×2/×10、buy8/sell8=0 的满额 fallback；
- freshness：headerTs != target_ts → Err；numSlots !=1 拒绝；target=processed_head+1；
- `simulate_swap_mut` 同块 consumed：方向 / pair 独立 / 新块清零；
- `Swapped` 从 venue fan-out 到虚拟池并更新 consumed（StateSpace::sync 测试）；
- Titan snapshot：assetPairs 乱序 + pairSequences guard + stale/malformed 拒绝；
- `AUTOMATED_MARKET_MAKER` 接线（AMM 枚举、factory、query、resolver）。

fork / live（可选）：

- fixed block snapshot 下 quote 对拍（依赖 fork RPC + `eth_simulateV1`/anvil）；
- 300s Titan v2 live drift：对每帧 quote `WETH/USDC`、`USDC/USDT` 多个深度，
  检查与本地（按 §6 闭式 F）一致，含容量边界。
- 真实 swap 同块 consumed 复测（v2 报告只给过一个块）。

审计清单（来自 v2 报告，仍需执行）：

- [ ] lane slot 用 `keccak(abi.encode(ns, venue, keccak(packed(base,quote))))`；
- [ ] base/quote 用 getPool 方向；getPairs 的排序词不用；
- [ ] word bit 偏移（A 40 bit：hi 高 20 / lo 低 20；tsMs 48；up/down 32；mid 64）；
- [ ] `headerTs == block.timestamp`，`numSlots == 1`，`mode4 == 0`；
- [ ] D 整数、buy `take*D/p`、sell `take*p/D`，逐档 floor；
- [ ] 容量 `bal_out * F_bps/10000`、`w_i * U`；F 按 §6 闭式（含 f(0)=10000）；
- [ ] consumed 按 `(pair,dir)` 累加 input raw，每块清零；
- [ ] 超量 `0xbb55fd27`；未知 pair / stale 映射；
- [ ] stateDiff 增量累积，不整数覆盖；
- [ ] `eth_simulateV1` parent/time 正确（`eth_call(latest)` 不可用）。

---

## 8. 实现顺序建议

1. **先写 `types.rs`**：地址、ABI、lane slot、word decode/encode、虚拟地址。
   （纯函数，无网络依赖；先用 live word 做单测。）
2. `mod.rs` 的 exact-in 数学 + 容量：按 §6 闭式从 `buy8/sell8` 算 bps；测试边界用
   `internal.md` 的实测值。
3. `titan.rs` + `batch.rs` + `factory.rs` + 接线。
4. 全量对拍：旧/新快照 quote 向量 + 容量边界（`F=buy8/255` 等）。

> 当前仓库已有其它未提交的 bopamm_prop 工作；TaurusFi 的改动要独立成
> 一组文件/接线，避免与其混在一起。


---

## 9. 实际落地记录（2026-12-27）

- `types.rs`：地址/ABI、lane slot、word decode/encode、`buy8/sell8/mode4/lo` 拆分、
  `F_bps=f(byte)`；`taurusfi_capacity_bps(0)=10000`。
- `mod.rs`：`quote_exact_in`（**直接乘权重 + ceil 输入上限 + 逐档 clamp**，见
  protocol §4.3 的 2026-12-27 修正）、freshness gate（`quote_block == target` +
  `headerTs == block_time(slot)` + `numSlots==1` + `mode4==0` + slot deadline）、
  `Swapped`→consumed、ERC20 Transfer→vault 余额、同块 `simulate_swap_mut`。
- `titan.rs`：assetPairs 按 token 地址匹配、pairSequences 单调守卫、stateDiff
  lane word 读取、stale/malformed 计数；`quote_slot/quote_block` 来自 Titan。
- `batch.rs`：`venue.amm()/registry()/vault()`、`getPool` 规范 base/quote、
  decimals、vault balanceOf、getLiquidity(get 16 words)、getParams(19)、
  Registry lane 初始 word；链上 word 设 `quote_slot=None`（必须等 Titan）。
- `factory.rs`：getPairs 裸调用 + getPool 过滤/规范方向；`init_batch` 走
  `init_one`。
- StateSpace：query 地址含 venue + token_base + token_quote；
  `resolve_taurusfi_targets` 路由 Swapped；`resolve_vault_transfer_targets`
  扩展 TaurusFi 的 Transfer；`attach_processed_head` 已接。
- 测试：18 个（`cargo test --lib taurusfi`）。没有跑 live/fork（本轮只做建模
  支持）；后续可补 `tests/taurusfi_prop/`。
- 已知假设：`getLiquidity` 第 0 组 = sell 权重、第 1 组 = buy 权重；live 两组
  当前相同，尚未用非对称样本验证。`mode4!=0` 拒绝；exact-out 未实现。


---

## 10. v3 更新（2026-12-27）

- `mode4` 删除；`lo` 20-bit 改成 `step: u32`（24-bit），新增 `default_step`
  （`getParams()[0]`，step==0 使用）。
- `capacity_bps`/quote/freshness 不再 gate mode；`p_i<=0` 档 break。
- `cap_out_i = bal_out*F_bp*w_i/(10000*Σw)` 单一 fraction 实现。
- 权重方向已由反事实实验确认：`sell_weights=[0..5]`、`buy_weights=[8..13]`，
  sums 可直接取 params[6]/[7]（当前代码取权重求和，live 相等）。
- 单测 18 个；fork 94 checks 0 mismatch（其中 8 条 ≤5 wei tolerant），
  live 300s：20 snapshots / 340 checks / 0 mismatch。


---

## 11. v4 更新：尾档 tail 偏移

- 新增 `tail_step_units() = params[11] + params[12]`；i==4 时
  `p_i = mid ∓ offset ∓ (4+tail)*step`。`cap_out/Σw/ceil(cap_in)` 不变。
- USDC/USDT 的 fork 边界 mismatch 清零；单测新增 v4 向量。
- 单测 18 个；300s live drift 15 samples / 241 checks / 0 mismatch
  （11 条 ±1–2 wei boundary tolerated，v4 §11.3 已注明）。
