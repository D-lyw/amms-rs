# GoliathAMM propAMM amms 模块设计

> 协议机制见 [`protocol.md`](protocol.md)，链上证据/对拍见 [`internal.md`](internal.md)。
> 本文与实现保持同步。

## 1. 模块边界

```text
src/propamms/goliath_prop/
  mod.rs       GoliathPropPool / AutomatedMarketMaker / quote + simulate
  types.rs     地址常量、ABI、slot0 编解码、价格护栏/库存 cap 配置、虚拟地址
  ledger.rs    vault 库存的 checkpoint + redo 账本（事件与快照 rebase 合并）
  batch.rs     init_one / init_batch / fetch_snapshot（init/maintenance bootstrap）
  titan.rs     Titan v2 stateOverride → PriceEngine slot0 / pairSequences / quote 身份
  factory.rs   发现（getPairs）、skeleton、Factory
```

接入点（与 Stelaxis 等 propAMM 相同）：

- `src/propamms/mod.rs`：`pub mod goliath_prop`
- `src/dispatch/amm.rs`：`AMM::GoliathPropPool`
- `src/dispatch/factory.rs`：`Variant::GoliathPropPool` 的 `init_batch` / `sync_all_pools`
- `src/state_space/filters/value.rs`：value filter 的 poolType
- `src/state_space/mod.rs`：query address、`Swapped` 事件 resolver
- `src/state_space/titan_consumer.rs`：Titan v2 venue 分流 / `apply_titan_snapshot`
- `src/state_space/mod.rs`：`processed_head` 绑定、query address、`Swapped` resolver
- `docs/propamm_protocols.md` / `README.md`：总览索引

## 2. 池身份与虚拟地址

每对 `(tokenA,tokenB)` 一个池。物理解析字段是 `vault_address` / `price_engine_address`；
StateSpace key 使用按 token 排序的虚拟地址（与 Kipseli/Fermi 约定一致）：

```text
virtual_address = keccak256(abi.encode("GoliathProp", goliath_address,
                                        sorted(tokenA,tokenB)))
```

- token 排序只用于 StateSpace key 和 `getVault(token0,token1)`；
  `base_token` / `quote_token` 保持协议语义（base=WETH/WBTC，quote=USDC/USDT），
  不能从地址排序推导。
- `new(goliath, token_a, token_b)` 会按已知 quote token 集合（USDC/USDT）推断
  base/quote；未知 quote 的 pair 用 `new_with_base_quote` 显式构造。
- 当前 4 个 pair 的 `base`/`quote`、vault、engine、cap、价格护栏均来自
  `goliath_engine_config(engine)` 的编译期登记；**未知 engine 的初始化/刷新
  返回错误，不靠猜 cap/guard 报价**。新增部署需更新该表。

## 3. `GoliathPropPool` 字段

| 字段 | 来源/用途 |
|---|---|
| `goliath_address` | router（`getPairs/getVault`、`Swapped` emitter） |
| `vault_address` | 当前 `getVault(token0,token1)`；owner 可换（无事件） |
| `price_engine_address` | `vault.slot1`（owner 可 `setPriceEngine`，无事件） |
| `token0`, `token1` | 地址排序的 pair（与 getVault 入参一致） |
| `base_token`, `quote_token` | 协议语义方向；定价公式分支依赖它 |
| `decimals_base`, `decimals_quote` | ERC20 `decimals()`；只用于 `calculate_price` |
| `price` (`u128`), `fee` (`u64`), `expiry` (`u64`) | PriceEngine slot0 解包 |
| `cap: Option<U256>`, `price_min`, `price_max` | 该 engine 的编译期常量（§5.3） |
| `balance_ledger` | base/quote vault 库存的 checkpoint + redo ledger |
| `quote_slot` | Titan v2 `venue.slot`；`None` = 无 Titan 报价（不可 simulate） |
| `quote_block` | Titan v2 `venue.blockNumber`；必须 == `processed_head + 1` |
| `pair_sequence` | Titan `pairSequences` 的 per-pair 单调守卫 |
| `processed_head` / `target_block` | StateSpace head 原子（或单测显式目标块） |
| `last_synced_block` | 事件块级水位；只做幂等/回卷，**不能**判断价格是否新鲜 |
| `chain_snapshot_block` | 链上 bootstrap 元数据（vault/engine/cap/guard/pair_listed）的最近快照块；旧快照不能回卷它 |
| `pair_listed` | `getVault` 是否仍返回非零；删除 pair 时置 false，拒绝报价 |
| `virtual_address`, `chain_id`, `created_block` | StateSpace 身份 |
| `simulate_swap_mut` 的库存更新 | ledger 的 **sim overlay**（不写 `entries`）；真实 `Swapped` / 成功 rebase/anchor 清空 |

不存 `spot_prices` 缓存；`spot_price` 默认走 `calculate_price`（Goliath 的价格
计算是几十次整数运算，足够便宜）。

## 4. 初始化

`batch::init_one` / `init_batch` 用显式块号（BlockId 非数字时先解析成
`BlockId::Number(head)`，避免各次读取跨块）：

1. `GoliathAMM.getVault(token0,token1)`（token 已排序）→ `vault_address`。
   `getVault==0` 时把池标记 `pair_listed=false` 并把 `last_synced_block` 推进到
   读取块（不返回错误，避免 maintenance 对一个被删 pair 永久重试）。
2. 读 vault **slot1**（`storage_slots_at_chunked`）→ `price_engine_address`。
3. 读 engine **slot0** → `(price,fee,expiry)`；要求 `price_engine_address` 非零。
4. 读 base/quote 的 `decimals()` 和 vault 的两个 `balanceOf()`。
5. 用 `goliath_engine_config(price_engine_address)` 填 `cap/price_min/price_max`，
   并校验配置里的 base/quote 与池一致（防写错表）。
6. 校验通过后调用 `apply_snapshot`：`chain_snapshot_block=block`；
   `balance_ledger` anchor/rebase；`pair_listed=true`；**字段级 merge**：
   - 同一 vault/同一 engine、quote 仍 fresh 且 `quote_block > snap.block`：
     保留 `price/fee/expiry/quote_slot/quote_block/pair_sequence`（不动 Titan 报价）；
   - 否则用链上 slot0 做 bootstrap 并清空 quote 身份（等下一份 Titan 快照）；
   - `snap.block < chain_snapshot_block` 的旧快照只允许 ledger rebase，不能回卷
     vault/engine/cap/guard/pair_listed 或清空 Titan 报价。

`GoliathPropPool::init()`（trait）与 `Factory::sync` 都走 `init_batch`。
`Factory::sync_all_pools` 也走 `init_batch`，因此维护周期可以修复
slot0/余额/decimals/vault/engine 的链上 drift。`init_batch` 按池隔离错误：
单个未知 engine/读取失败的 pool warn 后被跳过，其他健康 Goliath 池仍返回。

`batch::fetch_snapshot_at(pool, block, provider)` 是 **只读无锁** 的读取：
`getVault` → vault slot1 → engine slot0 → 两个 `balanceOf`。它只用于
init / maintenance 的链上 bootstrap，不是价格主源，也不在任何 state 写锁内
执行 RPC。

## 5. 本地定价 / simulate

`quote_exact_in(token_in, token_out, amount_in) -> Result<U256, AMMError>` 是
纯数学入口（不检查 expiry/freshness；供测试/回放使用）：

1. 校验 token 是本池 base/quote 且 `pair_listed`；
2. `price==0` 或 `amount==0` → `Ok(0)`；
3. 按 protocol §5.1 的整数顺序（**`diff=(abs+1)//2` 向上取整**）计算
   `p_adj` / `q` / `add` / `B_adj` / `p_final` / `out`；全部 floor；
4. `p_final` 不在 `(price_min, price_max)` 严格区间 → `Err`（链上是空 revert）；
   `B_adj >= 1e18` 等 checked 溢出 → `Err`（链上 panic）；
5. `out > bal_out` → `Ok(0)`（view 语义）；否则 `Ok(out)`。

**view 与 swap / simulate 的差异**：`GoliathAMM.swap` 在 `out == 0`（包括
`amount==0`、极小取整为 0、`out > vault tokenOut 余额`）时会让 Vault.swap
revert `"insufficient output"`（fork 实测），没有 partial fill。因此
`simulate_swap` 在 `quote_exact_in` 返回 0 时返回
`Err("goliath: insufficient output (swap reverts; quote=0)")`，不是 `Ok(0)`；
`quote_exact_in` 仍保持 view 的 `Ok(0)` 以便和 `Vault.quote` 对拍。
`simulate_swap_exact_out` **不实现**：
链上只有 exact-in 的 `quote/swap`。且 `out(amount)` 是二次型（`add` 随 amount 线性，
`B_adj` 又进入 `p_final` 的乘子），在到达峰值后递减，加 `out>balance→0` 后**不是
全局单调**；朴素二分不能保证找到"最小输入"。本模块不伪造这个反解，调用返回
trait 的 `UnsupportedSwapExactOut`。如未来需要 off-chain 反解，应把 increasing
branch、guard 边界和 vault cap 一起建模，并明确标注非链上语义。

`simulate_swap_mut` 在成功报价后把成交写进 ledger 的 **sim overlay**
（`record_simulated_swap`），不进入按真实块聚合的 `entries`，不改 anchor/
`last_event_block`；`current()` 会把 overlay 叠加，所以同一池后续模拟看到
库存反馈。接受真实 `Swapped`（`record`）或成功 `anchor`/`rebase` 会清空
overlay，避免下一次同块真实增量与模拟增量双计。旧的“合成块 entries”会与
真实 `Swapped` 撞块，已淘汰。

`calculate_price` 用 slot0 的 `p` 换算 human 价格：

```text
human = p / 10^(18 + d_quote - d_base)         // quote per base
base 为 quote 时取倒数
```

它是做市商基准价（不是扣掉 skew/fee 后的首笔成交价）；精确可成交输出用
`simulate_swap`。`has_sufficient_liquidity` 要求 `quote_is_fresh() && price != 0
&& bal_base > 0 && bal_quote > 0`（没有 fresh Titan 快照同样返回 false）。

`is_active_at(ts)` = `expiry > ts` 是链上原始语义；**报价 gate 是
`quote_is_fresh()`**：`quote_block == processed_head+1` 且
`expiry > goliath_block_time(quote_slot)` 且 `pair_listed`。没有 Titan 快照 /
过期 / 目标块不匹配时 `simulate_swap`、`calculate_price`、`has_sufficient_liquidity`
均拒绝；`quote_exact_in` 仍是给测试/回放的纯数学入口。

## 6. 库存账本（必须 rebase，不能直接覆盖）

Goliath 的 vault 没有存储余额字段，库存是 `token.balanceOf(vault)`。它同时被
两条通道修改：

- `Swapped` 的 `amountIn`/`amountOut`（高频、事件；`Swapped` 可能漏/重放由上游
  `StateSpace` dedup 负责）；
- 周期 snapshot 的 `balanceOf`（低频、绝对值；直接转账 / admin 变动只能靠它）。

因此 `balance_ledger` 采用与 `Elfomo` 相同的 checkpoint+redo 语义：

```text
current = anchor(块 S) + Σ_{块 > S} 已记录的 Swapped 净变化
```

- `record_swap(block, base_to_quote, amount_in, amount_out)`：若 `block <= anchor`
  丢弃（快照已含该块及更早）；否则记入 `(d_base,d_quote)` 同块聚合。
- `rebase(snap_block, snap_base, snap_quote)`：`snap_block >= anchor` 时以快照为
  新锚点，**保留 block > snap_block 的条目**并重新加回 → 快照永远能纠错，同时
  不丢 RPC 窗口内已到的成交；`snap_block < anchor` 返回 `SkippedStale`（不覆盖）。
- `fold_overflow`：超窗时把最老条目折叠进锚点而不是丢弃（保持真值）。
- 账本不自建日志去重；锚点块用快照块号，`Swapped` 用 `log.block_number`。

`Swapped` 的方向：

```text
tokenIn=base,tokenOut=quote -> d_base=+amountIn,  d_quote=-amountOut
tokenIn=quote,tokenOut=base -> d_quote=+amountIn, d_base=-amountOut
```

负值由 `i128` 表示，`current()` 输出前截到 0（诊断看 `current_signed()`）；
超过 `i128` 的历史量级不现实，必要时按 repos 的 `to_i128` 饱和策略。

## 7. 事件与 `Swapped` 路由

- `sync_events()` 只返回 `GOLIATH_SWAPPED_EVENT`（topic0 见 protocol §7）。
- `sync` 校验 `log.address == goliath_address`、topic0、topics≥4、data≥64，
  按 topics[2]/topics[3] 识别方向；`amountIn= data[0..32]`，
  `amountOut=data[32..64]`，用 `record_swap` 更新账本，返回 `SyncAction::None`。
- 不做 `transferFrom`、不检查 maker 签名；`sender` 是 router 的调用者（可能
  是聚合器），不影响余额变化。
- StateSpace 的 `resolve_goliath_targets(log_address, topics)`：只有当
  `log_address == 某个 pool.goliath_address` 且 topic0/Swapped 时，按
  `topics[2]/topics[3]` 找匹配 token 对的虚拟池（**不能只按地址 direct_hit**）。
  `build_query_chunks` 必须把 `p.goliath_address` 加入 topic address 集合，
  否则 `Swapped` 根本不会被拉取。

## 8. 数据源与 StateSpace 接线（Titan v2 主源）

2026-12-25 复核 Titan v2 `titan_getPammVenues`：**Goliath 已经是 Titan venue**
（`maker="Goliath"`，`quoteAddress=0x4367…`）。之前"Goliath 不需要 Titan 流"的
调研结论已作废；价格同步不是 slot0 轮询，而是 Titan 的 stateOverride：

| 数据 | 主源 | 更新方式 |
|---|---|---|
| `price/fee/expiry` | Titan v2 `venue.stateOverride[priceEngine].stateDiff[slot0]` | 每个 WS 快照，按 `pairSequences` 守卫；用 `quote_block == processed_head+1` + `expiry > block_time(slot)` gate |
| `quote_slot/quote_block` | Titan venue `slot` / `blockNumber` | 同一快照；`quote_is_fresh` 使用 |
| `pair_sequence` | Titan `pairSequences[assetPairs position]` | per-pair 严格单调；相同 sequence 的重复消息丢弃（同 slot 可多次报价） |
| vault base/quote 余额 | router `Swapped`（`amountIn/amountOut`）→ `GoliathVaultLedger` | 事件即时更新；`init_batch`/maintenance 的 `balanceOf` snapshot 走 ledger rebase 兜底 |
| `vault.slot1`（priceEngine 地址） | `init_batch` / maintenance 的 vault storage 读取 | 低频重锚（无事件） |
| `getVault` / pair 列表 | `init_batch` / maintenance | 无事件；`getVault==0` → `pair_listed=false` |
| `cap / price_min / price_max` | `goliath_engine_config` 编译期表 | 不轮询；新 engine 需更新表 |
| base/quote decimals | `decimals()` 仅 init | 不轮询 |

### 8.1 `goliath_prop/titan.rs`

`apply_titan_snapshot(pool, snapshot) -> GoliathTitanApplyOutcome`：

1. 遍历 `snapshot.venues`，只匹配 `venue.quote_address == pool.goliath_address`；
2. 在 `venue.asset_pairs` 中按 token 对（**无序**匹配 `pool.token0/token1`）找
   position，取 `pairSequences[position]`；`seq <= pool.pair_sequence` 丢弃；
3. 从 `venue.accounts[pool.price_engine_address].state_diff[slot0]` 取 word
   （`0x0` slot）→ `decode_goliath_slot0`；
4. 必须同时有 `venue.slot` / `venue.block_number`（或 snapshot 顶层对应值）；
   `slot0.expiry <= goliath_block_time(slot)` 视为 stale（目标块上 `isActive=false`）；
5. 写 `price/fee/expiry/quote_slot/quote_block/pair_sequence`；只 push
   `affected`（变化时），不触碰 balances/ledger。

`TitanOverridesSnapshot` 来自 `state_space/titan_stream.rs` 的 v2 WS / RPC。
`assetPairs` 的顺序不保证等于 token 地址排序，pair 必须按 token 对匹配后取 sequence。

### 8.2 `titan_consumer` / StateSpace

- `pool_requires_titan_stream` 与 `titan_pool_addresses` 包含
  `AMM::GoliathPropPool`；
- `apply_snapshot_to_state` 的 match 增加 `GoliathPropPool` 分支，调用
  `apply_titan_snapshot`，增加 `goliath_quotes/sequence_drops/stale_rejected/
  malformed_rejected` 计数器并 `affected.extend` → 触发 hooks；
- `StateSpace::insert_amm` 和 `attach_fermi_processed_head` 为 Goliath 绑定
  `realtime_head`（`processed_head`），`quote_target_block = processed_head+1`；
- `StateSpace::insert_amm` 不改 `Swapped` 的 query chunk 注册（
  `build_query_chunks` 仍把 `p.goliath_address` 加进 topic address）；
  `resolve_goliath_targets` 按 token 对路由 `Swapped` 到虚拟池。
- **没有** Goliath 专用 slot0 轮询任务，也没有 `with_goliath_sync_interval`：
  价格来自 Titan；余额主通道是 `Swapped`；链上 `getVault`/slot1/余额只在
  `init_batch`/maintenance 读。注意：**amms-rs 的 `StateSpaceBuilder` 默认
  `maintenance_interval=None`**；生产消费方 `dex-arbitrage` 的 `SyncIntervals`
  默认 `maintenance_interval_secs=360` 会调用 `.with_maintenance_interval`
（当前其 loader 是否已接 Goliath 需单独确认）。运行时新 pair 仍需 factory
`discover` + `with_amms` 重载。

### 8.3 新鲜度 gate

```text
quote_is_fresh = pair_listed
              && quote_block == processed_head + 1
              && expiry > (1606824023 + 12 * quote_slot)
```

不满足 → `simulate_swap` / `simulate_swap_mut` / `calculate_price` /
`has_sufficient_liquidity` 全部拒绝（`Err("goliath: stale quote")` 或 false）。
`quote_exact_in` 是纯数学入口，保留给测试/回放，不做这个 gate。
`is_active_at(ts)` 是链上原始 `expiry > ts`（诊断用），不是 Titan 报价 gate。
Titan 流断/快照过期时**不能**用链上旧 slot0 顶上——链上 slot0 在下一块已过期。

### 8.4 字段级 maintenance merge 与 Goliath reconcile

Goliath 的状态分三套独立水位，不能用 `last_synced_block` 一刀切：

| 字段组 | 水位 |
|---|---|
| `price/fee/expiry/quote_*` | Titan `quote_block` |
| vault 余额 | `balance_ledger.anchor_block()` + redo entries |
| vault/engine/cap/guard/pair_listed | `chain_snapshot_block` |

- `apply_snapshot` 按上表判断：旧于 `chain_snapshot_block` 的 metadata 不回卷；
  `quote_block > snap.block` 且 vault/engine 不变且 quote fresh 时保留 Titan
  报价；余额/元数据照常合并。
- maintenance coverage 原来在 `drain_maintenance_coverage_batch` 有独立的
  `last_synced_block > canonical` 前置/后置闸门，且会走 `sync_all_pools` 的
  整池替换；Goliath 现在在这条路径**特判**为
  `execute_goliath_snapshot_reconcile`：锁外按 canonical 块 `fetch_snapshot_at`
  → 短写锁内对 current existing 调 `apply_snapshot`（不替换、不回退 `last_synced`）。
- `execute_pending_task` 的 Resync 分支同样把 Goliath 加进
  `resync_skips_block_watermark_gate` 并走这个 helper；因此
  `last_synced_block` 被 `Swapped` 推到 target 之后不会饿死 reconcile。
- `Swapped` 事件、Titan quote 和链上 metadata 分别按各自水位推进；回卷/重复
  快照不会覆盖更新字段。

## 9. 校验与验收

- 本地单测：slot0 解码、虚拟地址、USDC/WETH 与 WBTC 样本逐 wei、
  ceil-diff 修正、严格价格护栏边界、ledger rebase/record 幂等、
  `Swapped` 事件更新、mutate 库存反馈、Titan venue slot0 应用 / sequence
  幂等 / stale expiry 拒绝 / freshness gate。
- 主网只读：`eth_call` at fixed block 对比 `quote`；`debug_traceCall`
  取 guard 操作数确认 `p_final` 与 ceil 差异；`tests/goliath_prop` 路由
  测试用合成 `Swapped` log 跑 `StateSpace::sync`。
- 运行命令与当前结果见 [`README.md`](README.md)。

## 10. 范围 / 风险

- 只支持 Ethereum 主网当前四对；新增 pair/部署先更新 `goliath_engine_config`
  （cap/guard 是编译期字节码常量，不能从 ABI 读）。
- `cap`/guard 是硬编码表，不是动态链上读取；引擎升级/换部署时必须在测试中
  重新提取并更新 codehash/配置。
- 价格主源是 Titan v2 stateOverride（不是链上 canonical slot0）；没有可用
  Titan 快照时 `quote_is_fresh=false`，不用旧链上价充数。
- `pair_listed` 只通过 maintenance 的 `getVault` 检测；新 pair 的运行时发现仍需
  factory `discover` + `with_amms` 重新加载（本模块不自己做全局 getPairs 热发现）。
- `Vault`/`PriceEngine` 未验证源码；`0xe61cfa2f` mapping、flag 语义、部分
  公共地址角色未探明（不进入本地 quote 路径）。
- exact-out 不支持（链上没有）。
