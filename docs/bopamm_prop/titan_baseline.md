# BopAmm 的 Titan 流 parent baseline（BopAmm 专属逻辑）

> 2026-12-27。本文只讲 BopAmm 在 Titan v2 `stateOverride` 流上的 baseline
> 补齐。其他 propAMM 当前没有这一步；对比见 §4。

## 1. 为什么需要 parent baseline

Titan v2 WS 的 `stateOverride` 是一个 **eth_call state override set**，不是
完整 book。对 BopAmm 的 Registry lane 来说：

- `stateDiff` 里出现的 word（slot）是覆盖值；
- 没出现的 word 表示 "不覆盖，使用 eth_call 所在区块的链上值"；
- **省略的 word 不能当 0**：实测 word2 在 canonical 仍为非零 `0x02d13d…`
  时被 stateDiff 省略（因为与 canonical 相同）；
- 同一 target block 后一条 sequence 如果把某 word 改回父块值，该 word 会从
  stateDiff 消失。

因此本地要还原完整 `BopAmmBook`，除了 stateDiff 之外必须知道 **同一 target
block 的 canonical parent (N−1) lane words**。这个 base 不是可选的：

- 拿省略的 word 当 0 → lane 解析错（numSlots / 档位错）；
- 拿我们上一份 snapshot 的本地 book 当 base → 不一定等于链上 parent（Titan
  发的是下一块候选 prestate，最终 block 可能采用不同 sequence；canonical
  parent lane 甚至可能仍是 stale）。A/B 实测：仅本地 baseline 的 300s live
  出现 1 条真实 quote mismatch（block 26719427，local=634123451153470，
  chain=634127472304482）；使用 canonical parent words 为 0 mismatch。

## 2. 当前方案（方案 A）

```text
Titan WS snapshot (target block N, stateDiff)
  ├─ 非 BopAmm venue：先按原逻辑 apply（不等 BopAmm 的 RPC）
  └─ BopAmm：
       1. 若 pool.lane_block != Some(N)：读 canonical block N−1 的
          laneBase..laneBase+5（6 个 word），按 word0 的 numSlots 截取；
          用 pool.lane_base_words 缓存；同一 target block 的后续 sequence
          复用这份缓存，不再读链。
       2. apply_titan_snapshot_with_parent_words(pool, snapshot, parent_words)
          → stateDiff 有的 word 用 override，缺的用 parent words → decode。
       3. 校验 timestamp/sequence；写 lane_block/lane_slot/lane_base_words；
          apply 在 StateSpace 的短 write lock 内完成。
```

- 代码入口：`state_space::titan_consumer::run_titan_pamm_stream_task` →
  `bopamm_parent_word_map` → `apply_snapshot_to_state_with_parents`；
- BopAmm 的 `apply_titan_snapshot` 纯函数仍保留（没有 provider 时用上一份
  `pool.book` 做 fallback；单元测试用）。生产路径走
  `apply_titan_snapshot_with_parent_words`；
- parent block = `target - 1`，不是 `latest` 动态标签，避免读取时块高漂移；
- `init_one` 仍读一次链上（可能 stale）lane 作 seed，但不置 `lane_slot`/
  `lane_block`，所以 `quote_is_fresh` 仍为 false。

### 2.1 读取时机与最小化（当前实现）

- **触发时机**：不是 block header/定时轮询；是 Titan WS 新 target block 的
  snapshot 到达时，且在 apply 该 snapshot 之前；
- **只读一次**：所有 BopAmm pool 按 `(registry, parent block)` 分组，用
  `crate::core::evm_storage::storage_slots_at` 做**一次 bulk-SLOAD eth_call**，一次
  读回每个 pool 的 6 个候选 slot（`storage_slots_at` 是已有 helper，内部用
  `eth_call` + stateOverride code 读多个 slot，不是逐 word `getStorageAt`）；
- 同一 target block 后续 sequence：`bopamm_parent_word_map` 检查
  `lane_block == Some(target)` 时直接复用 `lane_base_words`，不 RPC；
- **两阶段 apply**：`run_titan_pamm_stream_task` 先以
  `BopAmmPass::NonBopAmmOnly` apply 当前 snapshot 里的其他 propAMM，再对
  BopAmm 做 parent read + `BopAmmPass::BopAmmOnly` apply。其他协议在同一个
  snapshot 的更新不等 BopAmm RPC；
- **锁**：`bopamm_parent_word_map` 只短暂拿 `state.read()` 抓 pool metadata，
  RPC await 前已释放；`storage_slots_at` 期间不持 StateSpace 读写锁；apply
  阶段短 `state.write()` 内全是同步内存操作，没有跨 await 持锁。

### 2.2 实测延迟/推送频率（2026-12-27 样本）

- 66s Titan 公共 WS：7 条消息（约 0.11 msg/s），消息间隔
  min 5.38s / median 5.9s / p90 6.44s / max 6.44s；每条消息 12–14 个 venue
  （7/7 都包含 Bebop）。不是每种协议独立流；
- 同 `storage_slots_at` 形态的 bulk-SLOAD eth_call 5 次：
  0.329 / 0.364 / 0.378 / 0.433 / 0.711 s；
- 因此一个 block 一次 bulk 读取通常 < 消息间隔的 10% 左右。
- 2026-12-29 复测：本机直连 Titan WS 出现低频/陈旧推送（约 0.5 msg/s，block
  停在旧值），显式 HTTP 代理下同一流约 9–10 msg/s、block 紧跟链头。仓库 Titan
  WS 客户端已支持 `HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY`（HTTP CONNECT / SOCKS5
  无认证）。本机同一 7897 端口实测 HTTP CONNECT 推送约 162 条/19s、SOCKS5
  约 12 条/19s，Titan 侧优先用 `HTTPS_PROXY=http://...`。若只代理 Titan，请把
  Ethereum RPC host 加入 `NO_PROXY`，否则 Chainstack HTTP RPC 也会走代理、
  `eth_call` 延迟上升。

### 2.3 当前接受的简化与残留风险

- **没有独立 worker 队列**。`run_titan_pamm_stream_task` 仍是一个串行 WS
  任务：当前 snapshot 先 apply 非 BopAmm、再 await BopAmm parent bulk
  eth_call、再 apply BopAmm，之后才读取下一条 WS 消息。
- 所以 BopAmm 的 baseline RPC 仍可能延迟**后续队列中的其他协议 snapshot**
  （概率取决于 RPC latency vs 推送间隔）。它不持锁、不影响日志同步；但
  "不占锁" 不等于 "不占同一个分发任务"。
- 当前实测频率/延迟下概率较低，先接受；**改为独立 BopAmm worker 队列
  （分发器只入队不等 RPC）暂时不做**。生产运行一段时间后，结合实际
  queue lag / snapshot 延迟再评估。
- 没有做端到端 latency benchmark（上述只是单次 RPC 与消息间隔测量）。

## 3. 回退/替代方案（已评估，未采用）

1. **本地上一份 snapshot 作 base**：零额外 RPC，但 A/B 出现真实 quote
   mismatch（见 §1），不采用。
2. **Ethereum 交易 calldata**：查 block 26719018 发现
   `PrioUpdateRegistry` 有直接交易
   `batchUpdateStateWithSignature`（selector `0xe50de8ea`）写入完整 4-word lane，
   以及 `updateState`（`0xa9114b0f`）；**这些更新交易 receipt logs = 0**，
   log 渠道看不到。可改走 block full transactions 解码，但 Ethereum
   newHeads/logs 不提供 tx calldata，需要每块 full block + receipt RPC，
   当前未采用。
3. **Titan `pamm_price_levels_v2`/`titan_getPammBooks` 完整 book 流**：
   另一条流，字段精度/与 lane 逐位等价未验证，未采用。
4. **独立 BopAmm 异步 worker 队列**：能完全移除共享分发任务的 RPC 等待，
   但复杂度高，按 2026-12-27 决定暂缓。

## 4. 为什么其他 propAMM 目前不需要这一步

（以当前代码/数据为准）

- Goliath 的 quote 状态基本是单个 `slot0`（price/fee/expiry），每次更新都会
  变，stateDiff 里会出现；`apply_titan_snapshot` 缺这个 slot 就 `continue`
  丢帧，不做补齐；
- Kipseli 需要 word0/word1，两者每次 quote 更新一起变；缺任一则 `continue`
  丢帧；
- 它们的 vault balance、used、adjuster 等会被 swap/事件改变的 state 不在
  stateOverride 里，而是另走 `balanceOf`/logs 更新，所以不需要从稀疏
  stateOverride 还原整个池子。
- BopAmm 不同：4–6 word 的 lane 会被 Titan 稀疏省略，且 **MakerFill 直接
  扣减同一批 quote lane words**；缺 word 不能简单丢帧（会长期没 book）。
  这是 BopAmm 的 parent-baseline 逻辑要单独存在的原因。

如果其他模块未来也出现"必需的 quote word 被稀疏省略"，同样需要 this
baseline；目前它们的数据形态没有触发。

## 5. 当前验收

- `cargo test --lib bopamm` 24 passed；
- `cargo test --lib state_space::titan_consumer` 4 passed；
- fork：7 笔同 block swap、10 条 MakerFill、跨 maker 2/9/8，getBook+quote
  全量匹配；
- HTTP latest-snapshot live 300s：`quotes_checked=30, mismatches=0,
  pair_dirs=2`，并且 `maker_fill_logs_seen=3`（同 block 事件）；
- 详见 [`fork_validation.md`](fork_validation.md)。
