# Fermi PropAMM — 协议机制与模块设计

> 长期维护入口。完整逆向与逐位对拍证据见 [`internal.md`](internal.md)；
> 旧版 v2 迁移需求见 [`titan_v2_upgrade_requirements.md`](titan_v2_upgrade_requirements.md)；
> propAMM 横向总览见 [`../propamm_protocols.md`](../propamm_protocols.md)。
> 本文件只摘“当前生产 (v2)”事实；`internal.md` §1~§9 的 v1 内容只作历史参考。

## Part A — 当前生产状态（v2）

| 角色 | 地址 |
|---|---|
| Oracle / pricing engine | `0x10e1A2b624e14ac59426199E520320313a98b0bE` |
| Router / quoteAddress / Swapped 源 | `0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977` |
| trader vault (8 pair 共享) | `0x585d44727129B9C69791B10238Ca605932938B4F` |

### 合约版本指纹（2026-12-25 补录）

核对锚点 block **26678637**（当前生产 v2 的验证块）与 block **26705588** 的
runtime codehash 一致。完整索引见 [`../propamm_versions.md`](../propamm_versions.md)。

| 合约 | runtime codehash | len |
|---|---|---:|
| Oracle `0x10e1A2b624e14ac59426199E520320313a98b0bE` | `0x4187f702363d2fdf0bdb41e09cbce6a80a2c1c5444f3f7dd506dd7e4cc45f0dc` | 21746 |
| Router `0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977` | `0x7b309d240875f4c0767cb5834a8c580f74de2f0b509068c3e83aa65321f39a54` | 9195 |
| Vault `0x585d44727129B9C69791B10238Ca605932938B4F` | `0xaceaafcc9b2510c0679c18e1890fe76774d80021af1d4079bc4f792358108896` | 5914 |

`Oracle`/`Router`/`Vault` 均无 EIP-1967 proxy（direct）；任一 codehash 变化都
必须触发 Fermi 全量对拍/长测。Oracle 当前 unverified（见 `internal.md` 0.6），
所以 hash 是识别定价引擎升级的关键；原文档只有地址/锚点，没有 codehash，
这是本次补录。

- Titan v2：`wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`；
  `https://eu.data.titanbuilder.xyz/data` → `titan_getPammVenues`。
- 价格状态 (lane / fairPrice / meta / c1,c2 / pair_params / vault / last-trade) 主要来自
  **Titan v2 stateOverride**；链上事件是补充/对账。
- `laneIndex = keccak256(abi.encode(token_a, token_b))`；
  `laneBase = keccak256(abi.encode(laneIndex, uint256(6)))`；
  `base+1 = fairPriceE8`，`base+2 = meta`（高64=b、中64=a、低64=update_block）。
- **新鲜度**：链上要求 `lane.update_block == block.number`；本地 state_space 用
  `realtime_head=N`、Titan 给的是 pending 目标块 (通常 N+1)：判断
  `lane.update_block == processed_head + 1`，**不能**用 `last_synced_block` 当新鲜度。
- lane 读取还有 `maxOutput = keccak(abi.encode(token, 10))` 的全局 mapping。
- 事件：`PairActiveSet` 控制 active；`Router.Swapped` 更新同块 last-trade；
  ERC20 Transfer/WETH Deposit/Withdrawal 维护 vault 账本；旧 `updateState` 是
  稀疏链上提交（可做断线校准）。
- **quote 数学（当前 v2）**：以 lane fair_price + pair_params(a..h) + c1/c2 曲线
  + vault 容量 + maxOutput + last-trade 同块校正计算；exact-in/exact-out 均由
  `engine_quote` 复刻。公式、边界、常数项以 `internal.md` §0.5、§7.1.1、§9.6 为准
  （§7 的“v1 100% 对齐”不可直接套到 v2）。
- **同块 last-trade**：`last_trade_word`/`last_trade_rev_word` 的布局
  `(x << 64) | block`，由 Swapped 事件更新；仅当 `last_trade_block == quote_target_block()`
  时参与 quote。正/反向 x 语义不同（正向 quote notional，反向 amountIn quote）。

### 失效条件

- `lane_is_fresh`（`update_block == processed_head + 1`；无 processed_head 时用
  `target_block == update_block`）
- 价格 bounds (`lane_price_within_pair_bounds`)；active；vault/maxOutput 容量；
  以及 quote 数学边界（COR/IL 等）回 None/Err
- 不要把 `last_synced_block` 当新鲜度，也不要在 chain 旧 lane 上绕过 SP gate。

## Part B — amms 模块设计

### 文件结构

```
src/propamms/fermi_prop/
  mod.rs      FermiPropPool；AutomatedMarketMaker；engine_quote；apply_titan_lane
  types.rs    ABI / lane / pair_params / 槽位公式（含 v1 历史常量）
  factory.rs  factory/discover/init_batch/周期同步（生产发现辅助）
  titan.rs    Titan v2 快照应用（venue 过滤、pairSequences 单调）
```

外部：`src/state_space/titan_stream.rs`（v2 订阅/解析/RPC 快照）、
`titan_consumer.rs`（应用到 state、hooks、`reconcile_lanes`）、`amm.rs`/`factory.rs`/
`filters` 的枚举与接入。

### 初始化

- 生产 loader 用 `FermiPropPool::new(router, token_a, token_b)` 传入定位键，
  `with_amms(vec)` 进 StateSpace；Oracle/vault 在 `init`/`init_batch` 内通过
  `Router.fermi()` / `traderVault()` 解析。Factory discover 仅是测试/兼容路径。
- `init_batch` 逐 pair 独立读（不再克隆 seed pool）：`GetFermiPropStateBatchRequest`
  批量读 pair_params/active/decimals/vault；`crate::core::evm_storage` bulk-SLOAD 读
  lane / maxOutput / lastTrade。
- 产出字段：lane(update_block, fair_price_e8, a,b,flag)、pair_params(a..h)、
  vault_balances、max_output、last_trade words、active、decimals、virtual_address。

### 运行时数据流

1. **Titan v2**：`titan_consumer` 将 snapshot 应用到全部 Fermi pools；
   `apply_titan_snapshot` 校验 quoteAddress / pairSequences 单调，再写 `base+1/+2`
   lane，更新 outcome 诊断计数。
2. **Swapped**：更新 last_trade words（同块校正）；**不**做 vault 余额的重复记账
   （余额权威来自 ERC20 Transfer；否则双记）。
3. **PairActiveSet**：更新 active。
4. **ERC20 Transfer**：维护 vault_balances 台账；`vault` 的余额是 swap 模拟/容量
   的关键输入。
   **StateSpace 接线（2026-12-26 review 修复）**：Fermi 的 key 是虚拟子池地址，
   而 Transfer 由 token 合约 emit、`Swapped` 由 Router emit、`PairActiveSet` 由
   Oracle emit。必须同时在 `build_query_chunks` 注册
   `token_a/token_b/router_address/oracle_address`，并有 `resolve_fermi_targets`
   （Swapped/PairActiveSet）与共享的 `resolve_vault_transfer_targets`
   （Fermi + Kipseli 并集，`else if` 链不能只命中一个）。此前只有 `sync_events`、
   地址与 resolver 都缺失 → 三类事件从未到达池子，vault/active/last_trade 只能靠
   init/maintenance（`reconcile_lanes` 只读 lane）。回归见
   `tests/fermi_prop/event_routing.rs`。
5. **链上 reconcile**：`titan_consumer::reconcile_lanes` 每 `reconcile_interval`
   (默认现在 300s，可配) 读每个 Fermi pair 的 price/meta 2 个 storage slot；
   `lane.update_block > local` 才 `apply_titan_lane`。它只是状态一致性兜底；
   Titan 流缺失时 freshness gate 会拒绝旧报价。它**不读 vault 余额 / active /
   last_trade**，这些靠上面的 Transfer / Swapped / PairActiveSet 事件账本与
   maintenance 的 `init_batch` 快照。
6. **hooks**：snapshot 应用后 `hooks.notify(affected)` 与实时路径一致。

### 已实现验证

- 单测：lane/pair params/quote 公式/同块 last-trade/边界/价格 bounds 等（见 mod.rs 测试）
- 主网固定块 quote 对拍：5 分钟 WS 长跑（`tests/fermi_prop/ws_live_verify.rs`）
  与 4-pair/1800 块漂移测试通过（`internal.md` §0.7、§9.7）
- 主要测试：`cargo test --lib fermi_prop`；`cargo test --test fermi_prop`（主要net）
- 文档化风险：v1 历史结论不得覆盖 v2；Titan price-levels 仅辅助、不入状态；真实
  swap 回放校验是 M5 的未决项（见 `internal.md` §9 末）。

### 阅读索引

- [`internal.md`](internal.md)：完整状态布局、公式逆向、对拍证据、历史演进
- [`titan_v2_upgrade_requirements.md`](titan_v2_upgrade_requirements.md)：v2 upgrades
- [`../propamm_protocols.md`](../propamm_protocols.md)：与其他 propAMM 的状态/兜底对照
- [`../dynamic_state_sync_principles.md`](../dynamic_state_sync_principles.md)：同步原则
