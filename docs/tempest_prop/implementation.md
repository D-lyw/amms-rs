# Tempest PropAMM amms 模块设计（草稿，待协议定稿后实现）

> 与 [`protocol.md`](protocol.md) 分离：本文只写 amms 模块如何落地，不重复
> 协议逆向；证据见 [`internal.md`](internal.md)。

## 1. 模块边界

```
src/propamms/tempest_prop/
  mod.rs      TempestPropPool / AutomatedMarketMaker / quote 与 simulate
  types.rs    常量、Sol ABI、lane/band 解码、虚拟地址
  batch.rs    init_batch / init 链上读取
  titan.rs    Titan v2 snapshot -> pool 的 state override 应用
  factory.rs  discover / pair 枚举（辅助，生产用 with_amms）
```

接入点：

- `src/dispatch/amm.rs`：`AMM::TempestPropPool`
- `src/propamms/mod.rs`：`pub mod tempest_prop`
- `src/dispatch/factory.rs`：`Variant::TempestPropPool` init_batch / sync_all
- `src/state_space/filters/value.rs`
- `src/state_space/mod.rs`：查询地址、resolver、`processed_head` 绑定
- `src/state_space/titan_consumer.rs`：`pool_requires_titan_stream`、
  `apply_snapshot_to_state` 分支

## 2. 池身份

虚拟地址必须与下游 `dex-arbitrage/crates/pools_index/src/tempest.rs` 一致：

```text
virtual_address = keccak256(abi.encode("TempestProp", venue, token0, token1))
token0 < token1（排序后）
```

- 一个 pair 一个 StateSpace key，方向由 quote 参数决定。
- 同 `getPairs()` 的每个 pair 都建一个池（14 对，不能只建当前 Titan 里的 3–4 对）。
- 常量：`TEMPEST_CHAIN_ID=1`，venue/vault/oracle 见 protocol.md。

## 3. TempestPropPool 字段

| 字段 | 作用 / 来源 |
|---|---|
| venue, vault, oracle(registry), token0, token1 | 地址；vault()/oracle() 初始读取 |
| decimals0/1 | ERC20 decimals |
| lane_index | `laneFor(token0,token1)`（方向无关） |
| `mid_scaled: U256` | `mantissa × 10^exp` |
| `num_bands` | data0 高 nibble（1..=8；live 实测7/8） |
| `bands: [TempestBand; 8]` | `size_limit_raw: U256`（累计上界）与 `spread: u16`；只用前 num_bands |
| `lane_update_ts: u32` | slot0 高32位 |
| `lane_block` / `lane_slot` | Titan snapshot 的 blockNumber / slot |
| `pair_sequence: U256` | Titan v2 pairSequences 对应下标 |
| `paused: bool` | venue.paused() / 事件 |
| `open_taker_access: bool` | venue.openTakerAccess() / `OpenTakerAccessSet(bool)` 事件 |
| `taker_is_allowed` / `taker_is_blocked` | 模拟 caller 的 allowedTaker / blockedTaker 状态（调用方配置） |
| `vault_balance_token0/1` | vault 余额（或共享 venue 层面 ledger） |
| `lane_fill0/1` | laneFill 两个方向的累计 token0 起点（24-bit mantissa × 10^exp 解码） |
| `lane_fill_block` | fill 所属块；与 lane_block 相等时生效，Titan 新 snapshot 归零 |
| `taker_is_allowed` | 模拟 caller 的 allowedTaker 档位（默认 false = 0.999 档） |
| `virtual_address` | 上述派生 |
| `last_synced_block` | 幂等/去重；**不得当 freshness** |
| `processed_head: Option<Arc<AtomicU64>>` | StateSpace 共享 head；serde skip |

freshness 使用：

```text
T = target block 的 block.timestamp（由 Titan venue.slot 推 / 或已记录 target）
window: T - 3 <= lane_update_ts <= T + 12
同时要求 lane 的 block 水位相对 processed_head 仍为 next-block
```

不能把 `last_synced_block` 当 freshness。

## 4. 初始化（新池）

生产 loader 只给定位信息：`TempestPropPool::new(venue, token0, token1)`。  
`init_batch` 读取（可 Multicall）：
- `venue.getPairs()`（factory 发现时）
- `venue.vault()` / `venue.oracle()`
- `venue.laneFor(token0,token1)`
- registry `getState(lane, wideMin, wideMax)` from=venue，或直接 storage 读
  `base/base+1`（slot 0/1）
- `venue.isActive(token0,token1)`（初始；一般旧块会是 false）
- `venue.paused()`、`openTakerAccess()`（默认），token decimals
- vault `balanceOf` 对 token0/token1

初始化得到的 lane 仅是链上旧状态：冷启动的 `lane_slot/lane_block` 标 None（不可报价），
等第一份 Titan snapshot 才变 fresh（与 Fermi/Stelaxis 一致）。
`init_one`/`init_batch` 同时承担 maintenance 刷新：若已有 live lane
（`lane_slot + lane_block` 都在）且 oracle / lane_index 未变，只刷新 vault/oracle/
lane_index/decimals/paused/openTakerAccess/余额，**不清 lane，不覆盖** mid/bands/
lane_update_ts/lane_slot/lane_block/pair_sequence/lane_fill*；若无 live lane 或
lane identity 变化才回到链上 bootstrap 并清 lane。maintenance coverage 与
pending Resync 走专用 `execute_tempest_snapshot_reconcile`：锁外
`init_one` → 写锁内对 current existing `apply_chain_refresh`，并再次检查
`last_synced_block > target`（并发事件不会被旧快照覆盖）。`init_batch` 应支持一次
把多 pool 的 laneFor / getState / 账户读取合并；不要每个池 N 次串行 eth_call。

## 5. Titan snapshot 应用（核心）

`titan_consumer` 过滤 `venue.quote_address == pool.venue`，按 assetPairs
找到当前 token0/token1 对应下标 → `pairSequences[i]`。

`stateOverride` 内层账户是 **registry**（不是 venue）。需要：
1. 校验/推进 pair_sequence（旧值不覆盖；按 per-pair 下标）；
2. `stateDiff` 同时包含 base 和 base+1 → 解码为 `TempestLane`；
3. 校验 lane 元数据：`num_bands==8`、boundary 单调、size 不越界等；
4. 写 `mid_scaled`, `bands`, `lane_update_ts`；
5. 记录 `lane_slot = venue.slot`, `lane_block = venue.block_number`；
6. 返回 outcome 的诊断计数（lanes_applied, sequence_drops, stale_rejected…）。

注意：
- **snapshot 的 assetPairs 只有当前活跃的 3–4 对**，不能拿它覆盖全量池；
  没有出现在 snapshot 的 pair 不改变其旧 lane（其 freshness 自己会过期）。
- 不能按 slot 去重；同一 slot 可以有多份报价，按 pair_sequence 守卫。
- blockOverrides 不在生产同步里用；state override 只拿来读 lane。
- 新 snapshot 的 lane 只有在 `lane_update_ts` 落入目标时间窗才可报价。

## 6. 事件 / 缓存层

- `OpenTakerAccessSet(bool)`：更新 open_taker_access。
- `Swapped`：更新 vault 余额账本（tokenIn 增加、tokenOut 减少），并按事件顺序重放
  同块 laneFill：bid（token0→token1）累加 `amountIn`；ask（token1→token0）先以
  `amountIn` 在当前 lane/fill 状态上求 pre-fee token0 out，再累加（`amountOut` 对
  非 allowed caller 已打过 999 折，不能直接反推）。只对 token 对完全匹配的池、且
  `log.block == lane_block` 的当前 lane 生效；旧块/重复事件不得污染下一块 fill。
  `simulate_swap_mut` 仍维护本地模拟的 fill 状态。
- venue 不在 StateSpace key（key 是虚拟地址），需要
  `resolve_tempest_targets(venue, topics)`：
    - `Swapped` topic：`topics[2]` tokenIn、`topics[3]` tokenOut 匹配唯一 pair
    - `Paused/Unpaused` 若存在：路由到同 venue 全部池
    - 不路由会被通用 dispatch 静默丢弃（Stelaxis 已踩过）。
- `Upgraded(address)`（proxy）：Resync / 清空 lane 解析缓存。
- `PairRegistered`（若用动态发现）：可考虑 Resync 或低频 re-init，不在 v1 必需。
- 没有 update 事件；`updateState` 只写 calldata，不能进 sync_events。
- transfer ledger 若要加，需避免与 Swapped 双记余额；v1 可先用 Swapped 的
  amountIn/amountOut 做 vault delta，初始化 balanceOf 为锚。

## 7. quote / simulate 语义

- `quote_exact_in` 纯数学（不查 freshness/paused，不查 vault cap 可选）：
  按 protocol.md 公式，从 bands 累计边界取 take_i；先做 full band 的
  输入→输出；非 allowedTaker 调用者再乘 999/1000，allowedTaker 不乘。
  `TempestPropPool::taker_is_allowed` 选择档位。bid/ask 的方向由 tokenIn 是否
  token0 决定。
- `simulate_swap`：先 gates（freshness/paused/vault cap）→ quote；
  任何失败 Err。
- `simulate_swap_exact_out`：同 exact-in 的最小输入反解（可直接逆序走 band
  或对 raw amount 二分；需验证边界 rounding）。
- `simulate_swap_mut`：成功后更新 vault 余额，同时推进 laneFill：
  bid 加 amountIn；ask 加 pre-fee token0 out。累加按 `decode(old) + delta`，
  再选最小 decimal exponent 做 24-bit mantissa ceil 编码；下一笔 quote 起始
  用该值偏移 ladder。新 Titan snapshot 时 fill 归零。
- `calculate_price`：参考价取 `mid` 对应的 human price（并非首档/成交价）；
  首档 ex 价由 quote_exact_in 获得。
- `has_sufficient_liquidity`：is_active + fresh + vault 余额允许 + band 非空。

**当前不把 bid/ask 的 1–2 wei 取整缺口藏起来**：实现时先按已对拍公式，
测试必须列入 rounding 用例；没有逐 wei 对齐前，不能宣称 zero-deviation。

## 8. 失效 / 安全 gate

- freshness window（T-3..T+12）+ processed_head 水位
- paused
- taker gate（simulate_swap）：blockedTaker 先拒绝；openTakerAccess=false 且
  allowedTaker=false 拒绝；quote 的 999 档位由 allowedTaker 单独决定
- vault 余额 < 请求输出 / <0 → 不可 quote / cap
- **quote 依赖 msg.sender**：allowedTaker 走 out0，非 allowed 走 999/1000；swap 与同 caller 的 quote 一致。taker access 仍然 gate swap。
- proxy `Upgraded`：清空 lane 缓存并等下一份 snapshot
- snapshot 缺 pair（assetPairs 部分集）不当 inactive，只是没有新 lane

## 9. StateSpace 接线

- `insert_amm`/`StateSpace` 绑定 `processed_head`
- `build_query_chunks`：插入 `venue` 的地址（Swapped/Paused/Upgraded 等）
- `resolve_tempest_targets`: 在 direct_hit 之后的 dispatch 链里加
- `titan_consumer`:
  - `pool_requires_titan_stream` 加 `TempestPropPool`
  - `titan_pool_addresses` 收 Tempest 虚拟地址
  - `apply_snapshot_to_state` 分支调用 `apply_titan_snapshot` 并累计 outcome
- `sync_events` 至少包含 `Swapped`（以及 pause/upgrade 若确实有日志）
- maintenance fallback：复用通用 `with_maintenance_interval`（消费方默认 360s），
  不新增 Tempest 专用 timer；coverage / pending Resync 对 Tempest 走
  `execute_tempest_snapshot_reconcile` 的字段级 merge，live lane 不会被清空。

## 10. 测试计划

1. **纯 Rust 单测**：真实 snapshot payload 解码；`num_bands` 个 band 字段（含 7/8）；边界/exp 递增；
   mid 18-decimal 换算；bid exact-in 使用截图 1000 点（存档 fixture）全一致；
   ask band 内 + 跨 boundary；exact-out 最小值反解。
2. **状态测试**：Titan stateDiff -> pool 字段；pair_sequence 守卫；同 slot 两次
   更新；assetPairs 部分集不覆盖其他 pair；freshness window 边界；paused/taker。
3. **主线集成**：`with_amms` -> `TempestPropPool::new` -> init -> Titan snapshot
   -> quote vs eth_call stateOverride+blockOverrides 精确一致。
4. **真实 swap**：拿 Tempest 真实 tx 回放，至少验证入/出 token + amount。
5. **失败边界**：vault余额不足、超 band 最大、stale lane、paused、taker 关闭。
6. **跨 band ask**：用 USDC balance stateOverride 调大 vault（仅测试）验证
   0.03~0.2 WETH 输出；无需在链上发交易。

## 11. 暂不实现 / 风险

- `laneFill` 同块偏移已实现（24-bit mantissa×10^exp；bid 消耗 amountIn，ask
  消耗 pre-fee token0 out；从旧 decoded 值累加，ceil 重新编码），并已接到真实
  `Swapped` 事件的顺序 replay。block26698264 四笔真实成交及 block26698472
  non-allowed ask 均作为回归测试。
- ask 跨 band 的 1–2 wei rounding 需要 trace 最终确认。
- lane payload 是黑盒逆向（bytecode 未验证）：proxy upgrade 后可能变。
- `stateOverride` 读 lane 时的 pair_sequences 与 snapshot 非全量，需要按 pair 合并。
- taker access 目前 open=true；若关闭，quote 不变但 swap 会 revert。
- 不能用 Fermi 公式/Stelaxis slot 结构；Tempest 的 lane 是 1..8 个 48-bit band（live 实测出现 7-band）。
