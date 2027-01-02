# Stelaxis PropAMM — 协议机制与模块设计

> 长期维护入口。分两部分：**A. 协议本身**（定价机制/状态/失效条件）；
> **B. amms 模块**（设计组织/数据流/同步兜底/测试）。
> 逐项逆向证据、对拍数字见 [`internal.md`](internal.md)；
> 与 Fermi/Caliber/BinaryFi/Elfomo 的横向关系见
> [`../propamm_protocols.md`](../propamm_protocols.md)。

---

# Part A — Stelaxis 协议机制

## A1. 一句话

Ethereum 主网的 propAMM。5 个 token pair **共享一份 treasury inventory**，没有
按 pair 的真实池子地址。maker 按 pair 发一个 **anchor + 双边各 5 档 discount/size**
的报价阶梯；调用方通过 venue 的 quote/swap view 读取并执行。报价阶梯只由
Titan v2 流（`stateOverride` 写 `PrioUpdateRegistry` lane）给出，链上没有
“新报价”事件。

| 角色 | 地址 |
|---|---|
| venue / router（quoteAddress、swap、Paused/Unpaused、outflow） | `0x77047af6cd8f7f84d96a020a2833d24916b75fde` |
| oracle（pair 配置、lane target、isActive） | `0x07f04d0346a8b8584d4c35d88b4af42de34d8e71` |
| PrioUpdateRegistry（lane storage） | `0xda7afeed021eafc1c1af9c362de477dad0396b81` |

### 合约版本指纹（2026-12-25 补录）

核对锚点 block **26697956**（验证块）与 block **26705588** 的 runtime codehash
一致。实现合约是 **proxy**：只检查 proxy 自身 hash 不够，必须同时看 implementation；
跨协议完整表见 [`../propamm_versions.md`](../propamm_versions.md)。

| 合约 | 地址 | runtime codehash |
|---|---|---|
| Venue proxy | `0x77047af6cd8f7f84d96a020a2833d24916b75fde` | `0x18f95d772587f01e910a390c7b48d767fbfa7726584405e8277da572b72f9386` |
| Venue implementation | `0x5922cad27c88e4d9d8701a2706229072768a707a` | `0x3c862f988d985ad57bace1d9d1d659ec37b946f7c8decf260ae5fb8865e95c79` |
| Oracle（pair 配置/定价） | `0x07f04d0346a8b8584d4c35d88b4af42de34d8e71` | `0x98ac3ce95feebea3451fa8e65986ff39f2bc54f72ead8e631d3565f64982d9ff` |
| PrioUpdateRegistry（shared） | `0xda7afeed021eafc1c1af9c362de477dad0396b81` | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` |

任一 hash 变化必须重跑 Stelaxis `cargo test --lib stelaxis_prop` 与
`tests/stelaxis_prop/` 的 fork/live 对拍；原文档只有地址和锚点，没有 codehash，
这是本次补录。实现源码未 verified（见 `internal.md` §8），因此 hash 是唯一
可靠的升级触发信号。

- `pairIdOf(tokenA, tokenB)` → `(exists, pairId)`，pairId 就是 laneIndex (0..4)。
  **不依赖 getPairs 的返回顺序**。
- `pair(lane)` → `(token0, price_scale a, size_unit b, decimals0 c, token1)`。
- 无真实 pool address；StateSpace key 用虚拟地址
  `keccak256(abi.encode("StelaxisProp", router, sorted(token0), token1))`
  （与 dex-arbitrage `pools_index/src/stelaxis.rs` 完全一致）。
- 当前 5 swap 事件：`Swapped(sender, tokenIn, tokenOut)`，data =
  `amountIn, amountOut, recipient`；`Paused(address)/Unpaused(address)`
  （topic 仅 1 个，address 在 data）。

## A2. Lane 状态布局

`PrioUpdateRegistry` 的每条 lane 存 2 个 word（所有 lane 同一 registry）：

```text
word0 = (updateTimestamp << 224) | (numSlots << 216) | payload (216 bit)
        numSlots 必须 == 2
        payload bits[0..64]  = anchor P
        payload bits[64..97] = blockTag = block.number + (1<<32)
word1 = 10 个 24-bit 档位：chunk_i = (word1 >> ((29-3*i)*8)) & 0xffffff
        discount_i = chunk_i >> 12; size_i = chunk_i & 0xfff
        i=0..4 token0→token1（sell token0）
        i=5..9 token1→token0（buy token0）
```

**`getState(lane, block.timestamp, block.timestamp)`** 的约束：
`updateTimestamp` 必须等于 `block.timestamp`，`blockTag` 低 32 位必须等于
`block.number`（=`block.number|1<<32`）。否则 `StaleBook()`（`0x9c3d724b`）。
因此它是**块内有效**的报价；slot deadline = `1606824023 + 12*(slot+1)`。

## A3. 报价数学

记 `P=anchor, a=price_scale, b=size_unit, c=decimals0`，`scale=10^c`。

**token0 → token1（zeroForOne）exact-in**

```text
rem = amountIn; out = 0
for i = 0..4:
    cap  = size_i * b                     // 输入 token0 容量
    take = min(rem, cap)
    out += take * (P - discount_i) * a / scale   // 整数向下取整
    rem -= take
    if rem == 0: return out
if 全部走完 rem > 0: revert InsufficientDepth(0xebcecec5)
```

**token1 → token0（buy token0）exact-in**

```text
rem = amountIn(token1); out = 0
for i = 0..4:
    price_i = (P + discount_i) * a
    capOut  = size_i * b                 // 输出 token0 容量
    cost    = capOut * price_i / scale
    if rem >= cost: out += capOut; rem -= cost
    else: return out + rem * scale / price_i
if 全部走完 rem > 0: revert InsufficientDepth(0xebcecec5)
```

exact-out 是同一阶梯的逆向（`ceil` 保证输入足够）。**超出总深度是全有/全无
revert，不会部分成交。** 本地 `quote_exact_in/out` 返回 `None`；
`simulate_swap*` 返回 Err。

## A4. 同块已用（used）—— 很重要

oracle 每 lane 还有一个辅助 storage 槽（实测 `slot 4+laneIndex`）：
低字包含 `blockTag`、anchor 的重复字段、以及**本块已经成交的 token0 数量**
（sell 侧：token0 输入；buy 侧：token0 输出）。仅当
`aux.block == block.number` 时参与 quote：

- zeroForOne：从 sell 侧容量前面逐档扣掉 sell_used（token0 输入单位）；
- buy：从 buy 侧输出容量前面扣掉 buy_used（token0 输出单位）。

实测 block 26693139 lane4：sell used=10e9 时 99,850 USDC→USDT 从
99,942,579,700 变成 99,942,469,700；buy used=10e9 反向从 99,755,391,290 变
99,755,241,433。逐档扣减模型与 stateOverride 全一致。

**对 amms 的意义**：

- 生产 quote 目标是 `processed_head + 1`，这个“下一块”视界里 `used` 应为 0；
  所以正常的 next-block 报价值不加同块 used。
- 但 `Swapped` 事件要本地维护 used（见 B3），在 `quote_target_block ==
  same_block_used_block` 时才能复现链上的同块余量。`simulate_swap_mut` 成功后
  会把本次 swap 记入 used；`simulate_swap` 只读。

辅助槽**不在 Titan snapshot 的 stateOverride 里**（Titan 只 override registry
的 lane 槽）；所以 used 的来源只能是链上 `Swapped` 事件/本地模拟。不要把测试
中“少了 used”的差异误判为阶梯公式错。

## A5. 失效 / 中断条件

| 条件 | 链上表现 | 本地 gate |
|---|---|---|
| venue `paused()` | `swap` 被 Pausable 拦；`isActive` false | `paused` + `simulate_swap` Err |
| lane 过期（timestamp/blockTag） | quote `StaleBook 0x9c3d724b` | `lane_is_fresh_at` |
| anchor == 0 | `isActive` false | `lane_is_fresh` 要求 anchor>0 |
| slot deadline 已过 | 块/timestamp 不匹配 | `lane_is_fresh_at(now)` + deadline |
| `outflow(tokenOut).cap == 0` | TokenNotEnabled | `cap_allows` → None |
| amountOut > cap | OutflowCapExceeded | `cap_allows` → None |
| 容量耗尽/超总深度 | InsufficientDepth 0xebcecec5 | quote None |

黑盒确认：`oracle.isActive` 与 fresh 条件一致（w1 全清空仍 true；anchor=0 或
stale 时 false）；venue.isActive 另外需要 `!paused`。`outflow.used` **不**参与
quote 的 cap 检查（只 cap 有效）；本地也不读 used 作 cap 门控。

---

# Part B — amms 模块设计

## B1. 文件与职责

```
src/propamms/stelaxis_prop/
  types.rs   常量 / Solidity ABI / lane slot / decode+encode / virtual_address
  batch.rs   init_one（单池）+ init_group（Multicall3 批处理）+ 公共 helper
  mod.rs     StelaxisPropPool 状态；quote 数学；AutomatedMarketMaker 实现
  titan.rs   apply_titan_snapshot（stateOverride -> lane, pairSeq 守卫）
  factory.rs StelaxisPropFactory / discover（辅助；生产初始化不走 discover）
```

接入点：

- `src/dispatch/amm.rs`：`AMM::StelaxisPropPool` 枚举
- `src/dispatch/factory.rs`：`Variant` / `Factory` 的 Stelaxis 分支
- `src/state_space/mod.rs`：`build_query_chunks`、`insert_amm` 绑定
  `processed_head`、`resolve_stelaxis_targets`（事件路由）
- `src/state_space/titan_consumer.rs`：`apply_snapshot_to_state` 的 Stelaxis 分支、
  `reconcile_stelaxis_lanes`（独立 300s interval）
- `src/state_space/filters/value.rs`：pool type

## B2. 初始化（with_amms 生产路径）

**loader 只调用** `StelaxisPropPool::new(venue, token0, token1)`（和 Fermi 的
`new(router, token_a, token_b)` 同形）并 `with_amms(vec![...])`。`new` 只设
定位键与虚拟地址；`oracle/registry/laneIndex/decimals/levels` 由
`Variant::init_batch` 在 builder 的 sync 里解析。

`batch.rs::init_batch` 按 venue 分组，对同组：
1. `venue.oracle()` → `oracle.REGISTRY()`；
2. Multicall3 **一次**：5 个 `pairIdOf` → laneIndex（不依赖 getPairs 顺序）；
3. Multicall3 **一次**：5 个 `pair(i)` → token 方向、a/b/c；
4. Multicall3 **一次**：5 个 token1 `decimals` + 1 个 `paused` + 10 个 `outflow.cap`；
5. **一次** bulk-SLOAD：全部 5×2 lane slot（`storage_slots_at_chunked`）；
6. 设置 `quote_slot=None`（链上 init 的 lane 不是 next-block 报价，需要等 Titan 快照）。
5 pool 合计约 **6 次 eth_call**（旧 `init_one` 串行 45 次）。单池 `init` 仍走
`init_one`。**不要把 factory.discover 当生产入口**；它只做测试/工具。

## B3. 运行时数据流

```
Titan v2 WS / titan_getPammVenues
   │  stateOverride（registry 5 lane × 2 word）
   ▼
titan_consumer::apply_snapshot_to_state
   └─ StelaxisPropPool::apply_titan_snapshot(pool, snapshot)  [titan.rs]
         venue 匹配 → pairSequences 单调 → 解码 lane → blockTag/slot time 校验
         sets: anchor/block_tag/update_timestamp/sell_levels/buy_levels/quote_slot
              + pair_sequence
   ▼
hooks.notify(affected)
```

**Freshness gate**（全部在 pool 内，无外部状态）：

- `block_tag == (processed_head+1) | 1<<32`（头来自 `StateSpace.realtime_head`）
- `update_timestamp == stelaxis_block_time(quote_slot)`
- `now < stelaxis_slot_deadline(quote_slot)`
- `anchor>0, price_scale>0, size_unit>0`
- `is_active_at(now) = !paused && lane_is_fresh_at(now)`

`simulate_swap` / `simulate_swap_mut` / `simulate_swap_exact_out` /
`calculate_price` / `has_sufficient_liquidity` 全部走这套 gate；旧 lane/旧 slot
不会输出可成交报价。

### 事件路径（StateSpace）

venue 是 log emitter，不是 StateSpace key；必须由 `StateSpace::resolve_stelaxis_targets`
显式路由，否则事件会被**静默丢弃**（已踩坑）：

- `Paused/Unpaused`（topic0 相同，data=owner）：路由到同 venue 全部 5 个子池；
  `StelaxisPropPool::sync` 翻 `paused`。
- `Swapped`：按 `topics[2]/[3]` = tokenIn/tokenOut 路由到唯一匹配 pair；
  `sync` 累计 `same_block_sell_used`（tokenIn=token0，amountIn）或
  `same_block_buy_used`（tokenIn=token1，amountOut），并记录 block；
  新 block 首条 swap 清零两侧。
- `Swapped` **只更新 used，不触发 Resync**（`SyncAction::None`）。返回
  Resync 意味着整池 reinit，不是此事件需要的。

### 周期兜底

- `titan_consumer::reconcile_stelaxis_lanes` 独立 `STELAXIS_RECONCILE_INTERVAL
  = 300s`：读 registry 2 slot + paused + 2 outflow；仅在链上 block 比本地新
  或同块字段不一致时短写锁内合并；不改 pair_sequence。
- 不把它塞进 Fermi 的 30s `reconcile_interval`（5 池 25 个 RPC/30s 太频）；
  同时把 Titan 默认 `reconcile_interval` 从 30s 降到 300s（仍可配置）。
- 链上 lane 往往是旧块；**reconcile 是一致性兜底，不是新鲜度来源**。流断时
  freshness gate 会拒绝旧报价，不会“继续报错价”。

## B4. StelaxisPropPool 字段（主要）

| 字段 | 含义 |
|---|---|
| venue/oracle/registry, lane_index, token0/1, decimals0/1, price_scale, size_unit | pair/部署配置（init 链上读） |
| anchor, block_tag, update_timestamp, quote_slot | 当前 lane 快照与 slot |
| sell_levels[5], buy_levels[5] | 两方向 discount/size 阶梯 |
| outflow_cap_token0/1 | venue tokenOut cap |
| pair_sequence | Titan pairSequences 单调守卫 |
| paused | venue paused（事件/init/reconcile） |
| same_block_sell_used / same_block_buy_used / same_block_used_block | Swapped 同块 used（仅 quote target==used_block 生效） |
| virtual_address, chain_id, created_block, last_synced_block | StateSpace key / 去重 |
| processed_head (skip) | 共享 `Arc<AtomicU64>`，StateSpace head；never cached |
| target_block (skip) | 非 StateSpace 的显式 quote target（测试/工具） |

## B5. 对外方法语义

- `quote_exact_in/out(token_in, token_out, amount)`：纯数学 + outflow cap，
  不做 freshness/paused 检查（与链上 `quote` 是 view 的语义一致；测试可用）。
- `simulate_swap` / `simulate_swap_exact_out`：freshness + paused gate → quote；
  失败 Err。
- `simulate_swap_mut`：先 `simulate_swap`，成功后记录 same-block used
  （block=quote_target_block），再返回 out。`simulate_swap` 不改状态。
- `calculate_price` / `spot_price`：**anchor 参考价**（不是首档折扣价）；
  `calculate_price_at(now)` 是测试友好的墙钟注入版本。
- `has_sufficient_liquidity`: is_active + 两边存在非零 size。
- `sync_events`: `[Swapped, Paused, Unpaused]`；`sync` 处理 paused 与 Swapped。
- `supported_chains`: 仅 chain 1。

## B6. 测试与验收（实际结果）

- `cargo test --lib stelaxis_prop`：**13 passed**（decode、边界、rounding、
  fresh/paused、used、virtual address、anchor price）
- `cargo test --lib stelaxis_event_routing_tests`：**3 passed**（paused 路由、
  Swapped 路由及 used 更新）
- mainnet fixed-block 对拍：**56 组通过**（5 pair×2 方向×exact-in/out×多个深度）
- 真实 swap：tx `0xfb6cdf5d…b1bb36e9` 的 venue.swap 返回
  `172015121852338636` 与本地一致（含同 tx 两个 quote 值）
- 真实 pause：主网 `debug_traceCall(from=owner, pause())` 的 Paused log；
  以及 anvil fork 上真实 pause 交易 receipt → StateSpace::sync → 5 池 paused
- 5 分钟 WS 最终通过：
  `snapshots=86 stelaxis_snapshots=85 lanes_applied=299 sequence_drops=91
   stale_rejected=0 malformed_rejected=0 samples=10 sample_skips=0
   quotes_checked=120 quote_mismatches=0 lane_mismatches=0`，323.88s，exit 0
- `with_amms` Multicall3 初始化路径：builder path 测试通过（约 9s）

## B7. 已知边界 / 维护注意

- 生产报价是 **next-block**（`processed_head+1`）语义；同块连续报价必须走
  Swapped used 机制；不要随意 `observe_target_block` 到已出块号当生产使用。
- `Swapped` 必须在 `resolve_stelaxis_targets` 中路由；只加 `sync_events` 不路由
  会被静默丢。
- `outflow.used` 不参与 cap gate；cap 的更新靠 init/reconcile，当前没有专门
  的 `outflowChanged` 事件订阅（靠 300s reconcile）。
- `isActive` 本地用 `!paused && lane_is_fresh` 推断，没有单独链上 read；黑盒
  tested 与 fresh 条件一致。
- 同块 used 是 oracle 内部 auxiliary slot 的经验复刻，不在 Titan snapshot 里。
- 全库 `cargo test --lib` 的 14 个失败是其他模块的历史问题，不属于本模块。

## B8. 阅读/文档位置

- 本文：`docs/stelaxis_prop/design.md`（协议 + 模块设计）
- 逆向证据/对拍详表：`docs/internal.md`
- 横向 propAMM 总览：`docs/../propamm_protocols.md`
- 通用同步原则：`docs/../dynamic_state_sync_principles.md`
