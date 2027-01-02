# Jolt propAMM amms 模块设计


> 当前 exact-in 公式见 [`protocol.md`](protocol.md) §4–5。
> 本文是实现/验收设计。当前 exact-in v10 与 exact-out v2 已落地；
> `cargo test --lib propamms::jolt_prop` 13 passed，24+24 固定链上 fixture 通过。

## 1. 模块边界

```text
src/propamms/jolt_prop/
  mod.rs       JoltPropPool / AutomatedMarketMaker / quote + simulate
  types.rs     地址常量、ABI、slot0 字段解码、laneBase、虚拟地址、方向枚举
  math.rs      正/反向整数定价（U256、isqrt、ceil_sqrt；逐 opcode 保留 floor 顺序）
  ledger.rs    vault 两个 token 余额的 checkpoint + redo 账本
  batch.rs     init_one / init_batch / fetch_snapshot（只读无锁）
  titan.rs     Titan v2 stateOverride → registry lane word / pairSequence
  factory.rs   getPairs 发现、skeleton、Factory
```

接入点（与 Goliath/Fermi/Stelaxis 的 propAMM 一样）：

- `src/propamms/mod.rs`：`pub mod jolt_prop`
- `src/dispatch/amm.rs`：`AMM::JoltPropPool`
- `src/dispatch/factory.rs`：`Variant::JoltPropPool` 的 `init_batch` / `sync_all_pools`
- `src/state_space/filters/value.rs`：value filter 的 poolType
- `src/state_space/mod.rs`：query address、`Swapped`/ERC20 `Transfer` resolver、
  `processed_head` 绑定
- `src/state_space/titan_consumer.rs`：Jolt venue 分流 /
  `apply_titan_snapshot`
- `README.md` / `docs/propamm_protocols.md`：接入总览（实现阶段再补）

## 2. 池身份与虚拟地址

每个排序后的 `(token0,token1)` 一个池；`token0 < token1` 是协议 lane/公式
使用的排序，和 trait 的 `base_token`/`quote_token`（这里仅表示
tokenIn/tokenOut 方向）无关。

```text
virtual_address = keccak256(abi.encode(
    "JoltProp", jolt_venue_address, sorted(tokenA,tokenB)))
```

- 用字符串前缀区分其它 propAMM 虚拟池；StateSpace key 使用该地址。
- `jolt_venue_address` = `0xc72F21E158B62658fdCb745D786A43A205030f3c`（proxy）。
- `vault_address` = `0x43f3c2464359f30025fa0374a0f080a7e24aafa8`（全 pair 共享）；
  `registry_address` = `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`（共享）。
- `traits` 的 `tokens()` 返回 `[token0, token1]`；`decimals(token)` 初始化时用
  ERC20 `decimals()` 读入（Ethereum 主网，标准 ERC20）。
- **Titan assetPairs 只有当前 14 对**（getPairs 有 18 对）；不在 Titan venue
  的 4 对没有下一块报价。初始化时给它们建池也可，但 `quote_slot=None`，不能
  `simulate_swap`。不要用 getPairs 的 18 对反推 Titan 支持的 pair 集合。

## 3. `JoltPropPool` 字段

| 字段 | 来源 / 用途 |
|---|---|
| `venue_address`, `registry_address`, `vault_address` | 常量；查询与事件过滤 |
| `token0`, `token1` | 地址升序的 pair；lane 与公式方向都用它们 |
| `decimals0`, `decimals1` | ERC20 `decimals()`；只用于 `calculate_price` / 人读归一化 |
| `lane_base` | `keccak256(abi.encode(keccak("PrioUpdateRegistry.lane"), venue, laneIndex))`；读/覆盖 lane word 的 key |
| `slot0: JoltSlot0` | 216-bit 解包后的字段（见 protocol §3.2） |
| `update_timestamp: u32` | lane word 的 `updateTimestamp`（`== block.timestamp` 才有报价） |
| `max_balance0`, `max_balance1` | `maxBalance(token)`；影响 quote 的 limit 检查；`0=不设限` |
| `balance_ledger: JoltVaultLedger` | 两个 token 在 vault 的余额，Transfer/快照合并 |
| `quote_slot`, `quote_block` | Titan v2 `venue.slot` / `venue.blockNumber`；只有在这里的 slot0 可用于模拟 |
| `pair_sequence` | Titan `pairSequences[i]` 的 per-pair 单调守卫 |
| `pair_listed` | `getPairs()` 仍有这一对；删除/失效时拒绝 |
| `processed_head` | `Option<Arc<AtomicU64>>`；StateSpace 的实时 head |
| `last_synced_block` | 链上状态一致到的块；只做幂等/回卷，**不做价格新鲜度** |
| `virtual_address`, `chain_id`, `created_block` | StateSpace 身份 |

- **为什么同时存 `update_timestamp` 与 `quote_slot`**：
  `update_timestamp` 是 lane word 里 updater 写的时间；`quote_slot` 是 Titan
  快照的 beacon slot，转成目标块时间才可与它比较（见 §8）。
- 不存 `spot_prices` 缓存；`spot_price` 默认走 `calculate_price`（Jolt 的定价
  是若干次 U256 运算）。

## 4. 初始化

`batch::init_one` / `init_batch` 使用显式块号（非数字 BlockId 先解析成 head）：

1. `getPairs()` 解 `address[2][]`（18 对），校验目标 token 对；得到 `pair_listed`。
2. 读 `laneBase` 的 storage word（registry `eth_getStorageAt`）→
   `updateTimestamp`、`numSlots`、`slot0`。要求 `numSlots == 1`。
   不通过 `getState` 做 init（它要求当前 block timestamp 且可能 revert/要跨块）。
3. 读 `token0`/`token1` 的 `decimals()`、vault 上的 `balanceOf`。
4. 读 `maxBalance(token0)`、`maxBalance(token1)`；把 `tokenBudget` 可选存为
   诊断字段（不参与定价）。
5. `balance_ledger.anchor(block, bal0, bal1)`；`set_last_synced_block(block)`；
   填 `update_timestamp` / `slot0`。
6. **清空** `quote_slot / quote_block / pair_sequence`（0/None）→ 等下一份 Titan
   v2 快照；链上历史 lane word 不是 next-block 主源，不能直接 `simulate_swap`。
7. 对不在 Titan assetPairs 的 pair 可建池但永不会有 `quote_slot`；记录
   `titan_supported=false`（或 `None` 即可表达）。
8. 维护：`Factory::sync_all_pools` 也走 `init_batch`；修复 `slot0`、余额、
   decimals、maxBalance、pair 列表的链上 drift。`batch::fetch_snapshot_at`
   是只读无锁的读取，不在 state 写锁里执行 RPC。

## 5. 本地定价 / simulate

当前 exact-in 定价实现见 [`protocol.md`](protocol.md) §4–5（Rust: `math.rs` 的 `quote_v9`）。
旧的按 pre/j 公式设计已废弃，不再保留。

## 6. 库存账本（必须 rebase，不能覆盖）

Jolt 的定价输入是 vault 的 ERC20 余额（`token0.balanceOf(vault)`、
`token1.balanceOf(vault)`），不是 slot0 里的余额字段。余额同时被：

- 每次 swap 的 vault 结算（ERC20 `Transfer`，vault 作为 from/to）；
- 外部直接转账/admin 改动（**只能靠快照发现**）。

因此与 Goliath 的 ledger 相同，但事件源优先用 **ERC20 `Transfer`**（不是只用
`Swapped`；同范围实测 Transfer 78 条、Swapped 9 条，且两者不是一一对应）：

```text
current = anchor(块 S) + Σ_{block > S} 已记录 Transfer 对 vault 的净变化
```

- `record_transfer(block, token, from, to, amount)`：仅当 `from==vault` 或
  `to==vault` 且 token 是 pool.token0/token1 时记录；`block <= anchor` 丢弃
  （快照已包含）；否则按同块聚合 `(d0,d1)`（`i128` / 饱和策略与其它 ledger
  一致）。一个 Transfer 可能影响含该 token 的多个 pool，resolver 要全部命中。
- `rebase(block, snaphot_bal0, snaphot_bal1)`：`snapshot_block >= anchor` 时把
  snapshot 设为新 anchor，**保留 block > snapshot_block 的 redo 并重新加回**；
  旧快照 `SkippedStale` 不覆盖。`fold_overflow` 折叠最老条目而不是丢。
- 不要自建事件去重；去重/重放由 StateSpace 负责，ledger 用 block 锚点合并。
- 禁止直接 `balance = snapshot` 覆盖：快照与已到的 Transfer 会互相丢更新。
- 取 `balance_ledger.current()` 时负值截 0（诊断接口看 signed）。

`Swapped` 事件可用于成交诊断/验证，但**不要同时用 Swapped 和 Transfer 同时做
余额增量**（双计）。当前设计是 Transfer 作为余额账本，Swapped 仅 observable。

## 7. 事件与 StateSpace 路由

- `sync_events()` 至少包含 ERC20 `Transfer` topic
  `0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef`；
  可包含 venue 的 `Swapped` topic 以复用 resolver/诊断，但余额只用 Transfer。
- `sync(log)`：校验 token 地址是 token0/token1、from/to 至少一个为 vault；
  其它 log 忽略。按 `log.block_number` 调 ledger。不要检查 `log.address == venue`
  来过滤 Transfer（Transfer 的 address 是 token 合约）。
- StateSpace 需要注册：
  - `getPairs` 的 token 地址 + Transfer topic 的过滤；
  - venue 地址的 `Swapped`（如果要收）以及 `Swapped` 的
    `(tokenIn,tokenOut)`→虚拟池 resolver（按 token 对，不按 direct hit）；
  - 一个 Transfer 对应多个 Jolt 池（同 token 参与多个 pair）时返回多个目标，
    不能只取一个。
- `get_state`/`updateState` no event：**没有** 价格日志订阅；价格走 Titan（§8）。
- 管理事件：`MaxBalanceSet`、`TokenCapSet`、`UpdaterAdded/Removed`、
  `PairRemoved` 的 topic 已解析，但**当前 `sync_events` 只订阅 ERC20 `Transfer`，
  这些管理事件尚未接入**；`maxBalance`/pair 列表等目前只靠通用 maintenance 的
  `init_batch` 重读（没有确认的 pair 新增/重排 event 更是只能靠 maintenance）。
- **不要把 `Swapped` 当作 slot0 更新**：swap 不改 slot0。

## 8. 数据源与 StateSpace 接线（Titan v2 已确认）

2026-12-25 `titan_getPammVenues`（EU data endpoint）已有 `maker="Jolt"` venue
（`quoteAddress=venue`）：14 个 `assetPairs` / `pairSequences`，
`stateOverride[registry].stateDiff` 的 14 个 key **正好**是这些 pair 的 laneBase。
该 stateOverride 只改 lane word（其余账号只有 balance/nonce），不是 token 余额
storage；余额仍由 Transfer 快照维护。`getPairs` 有 18 对，Titan 只给 14 对；
另外 4 对没有 next-block 报价。

| 数据 | 主源 | 更新方式 |
|---|---|---|
| `slot0`/`updateTimestamp` | Titan v2 `stateOverride[registry].stateDiff[laneBase]` | 每个 WS 帧，按 `pairSequences` 守卫；`updateTimestamp == blockTime` gate |
| `quote_slot` / `quote_block` | Titan venue `slot` / `blockNumber` | 同一帧；`blockTime = 1606824023 + 12*slot` |
| `pair_sequence` | Titan `pairSequences[assetPairs.position]` | per-pair 严格单调；重复/旧 seq 丢弃 |
| vault token 余额 | ERC20 `Transfer` → ledger | 快照 `balanceOf` rebase 兜底 |
| `maxBalance`, `tokenCap` | venue getter + admin event（**事件尚未接入**） | 仅 maintenance 重读 |
| `getPairs` / pair 列表 | maintenance `getPairs` | pair 删除置 `pair_listed=false` |
| `tokenBudget` | venue getter | 仅诊断，不参与 math |

### 8.1 `jolt_prop/titan.rs`

`apply_titan_snapshot(pool, snapshot) -> JoltTitanApplyOutcome`：

1. 在 `snapshot.venues` 里按 `venue.quote_address == pool.venue_address` 找 venue
   （可同时要求 `maker == "Jolt"`）。
2. 在 `venue.asset_pairs` 中按 token 对（**无序**匹配 `pool.token0/token1`）
   找 position，取 `pairSequences[position]`；`seq <= pool.pair_sequence` 丢弃。
   `assetPairs` 顺序不是 token 地址排序，不能直接按下标当本地 pair 顺序。
3. 计算 `laneBase`（protocol §3.1），在
   `venue.accounts[registry_address].state_diff.get(laneBase)` 取 word；
   解 `updateTimestamp/numSlots/slot0`。要求 `numSlots==1`。
4. 必须有 `venue.slot` / `venue.block_number`。令
   `block_time = 1606824023 + 12*venue.slot`
   （`venue.timestamp` 是 ns，不是块时间！），
   仅当 `updateTimestamp == block_time` 才可把这个快照作为 fresh 报价；
   不等则记 stale_rejected / 保留数据但 `quote_is_fresh` 拒绝。
5. 写 `slot0/update_timestamp/quote_slot/quote_block/pair_sequence`；只 push
   `affected`（变化时）。不触碰 balance ledger。

### 8.2 `titan_consumer` / StateSpace

- `titan_pool_addresses` / `pool_requires_titan_stream` 包含 `AMM::JoltPropPool`；
  `apply_snapshot_to_state` 加 Jolt 分支调用 `apply_titan_snapshot` 并统计
  `jolt_quotes / sequence_drops / stale_rejected / malformed_rejected`；
  `affected.extend` 触发 hooks。
- `StateSpace::insert_amm` / `attach_processed_head` 绑定 Jolt 的
  `realtime_head`；目标块 `quote_block == processed_head + 1`。
- 与 Goliath 一样，**没有** Jolt slot0 轮询任务（Titan 是主源）；链上 lane
  storage 只在 `init_batch` / maintenance 用来重锚和修复 drift。
- 若某 pair 不在 Titan 的 14 对中，`quote_slot` 永远 none → 不 simulate；
  不要用链上 lane/旧 slot0 补位。
- Titan WS/RPC 断时 `quote_is_fresh=false`；**不允许**用链上旧 slot0 冒充下一块。

### 8.3 新鲜度 gate

```text
quote_is_fresh = pair_listed
              && quote_slot.is_some()
              && quote_block == processed_head + 1
              && update_timestamp == 1606824023 + 12 * quote_slot
```

不满足 → `simulate_swap` / `simulate_swap_mut` / `calculate_price` /
`has_sufficient_liquidity` 全部拒绝（`Err("jolt: stale quote")` / false）。
`quote_exact_in` 是纯数学入口，不做这个 gate。
`last_synced_block` 只做幂等/回卷，**不能**当作新鲜度（AGENTS 硬规则）。
实测 Titan 快照可能出现 `updateTimestamp` 比 slot 时间早 12s（本次观测
`0x6b2e66bf=1798203071` vs `block_time=1798203083`）→ 必须拒绝，不是等到
quote 自己 revert 才发现。`numSlots==1`、字段 overflow/非法也要拒绝。

## 9. 接入 checklist（实现阶段）

- [ ] `JoltPropPool` 实现 `AutomatedMarketMaker` 全部必需方法 + `update`。
- [ ] `types.rs` 的 `JoltSlot0` 解码逐位对拍（X/f160/f140/f120/f90/f82/f52/f44/f24/f4/f0）。
- [ ] `math.rs` 正/反向公式 + `u<w` / `p<0` 分支 + spread clamp + `ceil_sqrt`。
- [ ] `ledger.rs` Transfer checkpoint+redo/rebase，跨多个池的 Transfer resolver。
- [ ] `batch.rs` 只读 `fetch_snapshot_at`（无写锁），init/sync_all_pools 走它。
- [ ] `titan.rs` 14 pair laneBase 匹配、pairSequence 守卫、slot→blockTime gate。
- [ ] `StateSpace`：query chunks 加 token Transfer；`processed_head` 绑定；
      `titan_consumer` 分流；value filter poolType。
- [ ] 运行 `docs/jolt_prop` 的向量与 fork/stateOverride 对拍；更新 README/总览。

## 10. 校验与验收

- 单测：slot0 解码 / laneBase / virtual_address / `isqrt` 与 `ceil_sqrt`；
  L1 仓库内用 protocol §10 的旧向量 + 新状态向量；
  正反向公式逐位；`maxBalance=0` 不设限；spread clamp；反向 p 符号分支。
- 主网只读：固定 block 的 `eth_call quote` + stateOverride（改时间戳）对拍，
  覆盖 UNI/USDC、AAVE/USDC、WBTC/USDC、DAI/USDC、WETH/USDT 等；
  必须同时登记极小 amount 取整的失败向量；反向 `j` 的固定向量见 protocol §5。
- Titan：用公开 EU endpoint 的 14-pair 快照构造 `TitanOverridesSnapshot`，
  验证 laneBase 命中数=14、pairSequence 守卫、slot→blockTime、stale 拒绝、
  `quote_block==processed_head+1`。
- 事件/ledger：合成/实链 Transfer、快照 rebase、乱序/重放/reorg 语义。
- 运行命令/结果在实现后写进 [`README.md`](README.md)。

## 11. 范围 / 风险

- 只支持 Ethereum 主网当前 venue/deployment；实现常量地址与 lane 公式，
  地址/codehash 变化需重新验证（impl 无 verified source）。
- 18 getPairs 中只有 14 对在 Titan v2；4 对没有下一块报价，不能 simulate。
- **当前状态**：exact-in v10 与 exact-out v2（A–G、clamped-B G0–G3）已实现；
  `AutomatedMarketMaker::simulate_swap_exact_out` 已接入 Jolt（freshness gate）。
  24 exact-in + 24 exact-out 冻结 fixture、实时 matrix 与漂移验证已通过。
- 已知残余：review 指出的 exact-out clamped-B `ks≤0` 分支已按退化 `x0=0,d0=P`
  兜底；仍需合成 slot0 链上对拍确认常数项。早期随机集 reported 的极少 ±1 残余
  未在 mainnet fixtures 复现。
- `updateState` no event、Titan 是价格主源；Titan 无快照/过期时拒绝而不是
  使用链上旧 slot0。`last_synced_block` 不参与新鲜度判断。
- `maxBalance=0` 的行为按实测（不设输入上限）实现；quoteFillable 的精确
  截断搜索算法未对拍，不在 `simulate_swap` 路径里使用。
- 不在 state 写锁内做 RPC；所有 init/maintenance 快照用只读无锁读取后再短锁写回。
