# JoltProp 本地报价与链上执行不一致（单池 -23~-94bps，两跳放大到 -21.85%）

日期：2027-01-02
发现场景：dex-aggregator PropAMM 路由向量回放（`tests/fork_route_execution.rs` direct 模式：块 `26762913` 状态 + Titan `titanTargetBlock=26762914` 的 140 条 `stateDiff` + `eth_call` `blockOverrides(number/time)`）
影响：amms `JoltPropPool` 对部分交易对（DAI/USDC、DAI/WBTC、UNI/USDT、WBTC/DAI）给出的 `expected` 高于链上 `DexRouter.swap` 实际输出；单跳偏差 23~94bps，两跳（经 Goliath USDC→WBTC 再接 Jolt WBTC→DAI）放大到 **-2185bps**（预期 999 DAI，实际 780 DAI）。同一批回放中其余 8 个 PropAMM 协议基本 0~0.04bps（Metric 最大 2.65bps），127/127 路由均可执行。

## 1. 复现环境

- amms：`1.37.2`（rev `cec7e67f`）
- dex-aggregator 路由向量：`benchmarks/results/propamm_amms137_20270102/verification_routes.json`（由 `src/bin/generate_propamm_verification_routes.rs` 生成）
  - `snapshotBlock = 26762913`（amms `processed_head`，本地状态 = 块 26762913 后）
  - `titanTargetBlock = 26762914`、`titanTargetTimestamp = 1798873115`
  - `titanStateDiffCount = 140`
- DexRouter：`0x7c11dcf8f72e81d6a0ee44c33800641820c125f0`
- 回放：`ROUTES_JSON_PATH=... cargo test --test fork_route_execution -- --nocapture`
  （在 `snapshotBlock` 状态上执行 `router.swap(route)`，`eth_call` 第三参 `stateDiff` 注入 router 余额与 140 条 Titan override，第四参 `blockOverrides = {number: 0x1985ea2, time: 0x6b3a5c1b}`）

## 2. 失败/偏差明细（按路由向量编号）

Jolt 在池索引里是“每交易对一个虚拟池地址”，而 `SwapStep.pool` 填的是统一 venue 地址（`PoolInfo::execution_pool_address()` 取 `jolt_config.venue`）：

| 虚拟池（索引地址） | 交易对 | `SwapStep.pool`（venue） |
|---|---|---|
| `0xd4b3c92c79fb86ad271c1c8b12ee661f7951159a` | DAI / USDC | `0xc72f21e158b62658fdcb745d786a43a205030f3c` |
| `0x86b6fc4991e8851ad2b9904b9d45d8e3116706c5` | WBTC / DAI | 同上 |
| `0x2fd9ba5176391dc01cad4453c7d1ca75ee6a1c48` | UNI / USDT | 同上 |

单跳（均只走 Jolt 一步，`amountIn=0` 取 router 全部余额）：

| # | 方向 / 金额 | expected（amms 本地 quote） | 链上实际输出 | 偏差 |
|---|---|---|---|---|
| 37 | DAI→USDC 1 DAI（`1e18`） | 999,737（0.999737 USDC） | 995,238（0.995238 USDC） | **-45.00bps** |
| 24 | DAI→WBTC 1 DAI（`1e18`） | 2,127 sats | 2,107 sats | **-94.03bps** |
| 20 | UNI→USDT 1 UNI（`1e18`） | 4,493,255 | 4,482,681 | **-23.53bps** |

两跳（经 Goliath venue `0x4367985a63063fc970b009c6e599e9225181f551` 的第一跳单独对比误差 ≤0.04bps，误差全部在第二跳 Jolt WBTC→DAI）：

| # | 方向 / 金额 | expected | 链上实际输出 | 偏差 |
|---|---|---|---|---|
| 38 | USDC→WBTC（Goliath）+ WBTC→DAI（Jolt），1000 USDC | 999.252173181952755569 DAI | 780.868527163627087820 DAI | **-2185.47bps** |
| 35 | USDT→WBTC（Goliath）+ WBTC→DAI（Jolt），1000 USDT | 998.186049705254161435 DAI | 780.131676015245421174 DAI | **-2184.51bps** |

同一次回放的对照（同一 `snapshotBlock`、同一 `stateDiff` 注入方式）：

| 协议 | 路由数 | 最大 `|diff|` | 说明 |
|---|---|---|---|
| BopAmm / Goliath / Kipseli / Stelaxis / TaurusFi / Tempest | 32 | ≤0.04bps | 基本逐位一致 |
| Fermi | 10 | 1.41bps | 只有 2 条 >1bps |
| Metric | 63 | 2.65bps | 仅 `0x76a2ed86` 等个别池 |
| **Jolt** | 22 | **2185bps** | 15 条非 0，见上表 |

其它事实：

- `-45.00bps` 在 amms `1.35.1`（块 `26762537` 的另一次回放）与 `1.37.2`（块 `26762913`）**数值完全相同**，不随版本/区块变化；
- 与执行块高度无关：在 `snapshotBlock`（N 状态 + blockOverrides 到 N+1）与直接用 `N+1` 区块状态两种方式下，同一条路由的输出一致（例如 `[37]` 两次都是 `out=995238` vs `expected=999737`）；
- 这两跳路由的预期 999 DAI 与实际 780 DAI 差距 22%，不是舍入 / fee 的 bps 级偏差；第一跳 Goliath USDC→WBTC 单独验证为 0 误差。

## 3. 怀疑点（`src/propamms/jolt_prop`，供开发者定位）

1. **vault balance ledger 与链上不一致**（最可能解释两跳的 22%）：
   - `JoltPropPool.balance_ledger` 只从 `JOLT_TRANSFER_EVENT` 增量维护 `current()` 的 `(bal0, bal1)`；
   - 若漏了某类资金流（mint/burn、跨 pair 内部划转、fee/rebate、初始化时 ledger 起点与链上 `getState` 错位），`math::quote_exact_in(&slot0, bal0, bal1, ...)` 的价格冲击会明显偏小（本 local 报价系统性偏高，即本地认为余额比链上多/更均衡）；
   - 建议对比块 `26762912`/`26762913` 该 venue 各 pair 的链上余额（`getState` / vault token `balanceOf`）与本地 `balance_ledger.current()`。
2. **`slot0` / `max_balance` / `pair_listed` / `update_timestamp` 与链上 `getState` 不同步**：
   - `quote_is_fresh` 只校验 `quote_slot/quote_block == target` 且 `update_timestamp == jolt_block_time(slot)`，并不校验其他字段与链上 snapshot 对齐。
3. **`math::quote_exact_in` 的 fee/spread 与链上实现有偏差**：
   - 单跳 23~94bps 的偏差需要逐项对齐：`spread = f140s + k`、`clamp(cap)`、`sfee`、各分支（`x` 与 `D` 的取舍）以及 1e18 精度取整；
   - 同一池、同方向但不同 pair（DAI→USDC -45bps、DAI→WBTC -94bps、UNI→USDT -23.5bps）偏差幅度不同，说明大概率与余额/价格因子或 fee 侧的分支有关，而非固定常数。

## 4. 建议的最小对照用例

在块 `26762913`（archive RPC）对 `JoltPropPool`（虚拟池 `0x86b6fc49…` / venue `0xc72f21e1…`）做单池对照：

- DAI→USDC：`quote_exact_in(DAI, USDC, 1e18)` vs 链上 venue/`PropAMMRouter` 同参数换出（应为 `995238`）
- DAI→WBTC：`quote_exact_in(DAI, WBTC, 1e18)` vs 链上（应为 `2107`）
- UNI→USDT：`quote_exact_in(UNI, USDT, 1e18)` vs 链上（应为 `4482681`）
- WBTC→DAI：用 `0.0149 WBTC` 左右（由 1000 USDC 经 Goliath 换出的量）对照链上输出；本地会给出约 999 DAI，链上只有 780 DAI
- 同时打印本地 `slot0`、`balance_ledger.current()`、`max_balance*` 与链上 `getState` 的同名字段逐项比对。

## 5. 期望

修复后，`JoltPropPool::quote_exact_in` 对上述单跳应与链上 venue 输出逐 wei 一致（或误差仅来自明确的取整方向），两跳经 Goliath+Jolt 的预期与实际输出回到 ~0bps（与其它 PropAMM 协议同级）。

## 6. 定位结论（2027-01-02 修复）

不是数学公式错，是**两处状态/门禁问题叠加**，且链上回放被 DexRouter 的 UniV3 fallback 掩盖。Jolt 走 LambdaClass `PropAMMRouter.swapViaVenueV1`，**venue revert 时静默 fallback 到 Uniswap V3**，所以回放里的“链上实际输出”大部分根本不是 Jolt 成交（`795238`/`780 DAI` 等是 V3 价）。

### 6.1 `f0 & 8` 方向门禁建模反了（`math.rs`）

- 旧实现：f0 bit3 置位 → 只允许 `zero_for_one=true`（token0→token1），反方向返回 None。
- 实测（块 26762913 + Titan lane word，drpc archive）：
  - DAI/USDC：`DAI→USDC` revert `0xc7eb3784`，`USDC→DAI` 正常（1e6 → `999964000000000000`）；
  - USDC/USDT：`USDC→USDT` 正常（1e6 → `1000994`），`USDT→USDC` revert `0xc7eb3784`。
- 真实规则：**只允许 flavour_B 方向**（`flavour_b = (forward && !neg) || (!forward && neg)`，随库存/价格位变化，两个稳定币 pair 方向相反）。
- 后果：本地放行 DAI→USDC（999737），链上 venue 直接 revert，router fallback V3 得 995238 → #37 的 -45bps（与版本/区块无关，数值恒定）。

### 6.2 Titan 快照缺席 lane 时本地保留旧报价（`titan.rs`）

- 快照 `titanStateDiff` 的 Jolt 18 对里只有 11 对有 lane word；缺的正是 WBTC/DAI、UNI/USDT、DAI/USDT、WBTC/USDC、WBTC/WETH、USDC/cbBTC、cbBTC/USDT。
- 缺席 = 该 pair 链上 lane 的 `updateTimestamp != 目标 slot`，venue `quote` revert `Inactive`。
- 旧 `apply_titan_snapshot` 对缺席 pair 什么都不做 → 池子残留上一块 `slot0` 且 `quote_slot/quote_block` 仍匹配 target block，`quote_is_fresh()` 通过 → #24 / #38 / #35 用的是上一块的旧价格（WBTC/DAI 旧价 ~78k vs 新价 ~52k），两跳放大到 -2185bps。

### 6.3 已排除：数学本身正确

- 同用链上真实 `slot0` + vault 余额：WBTC/DAI `1490000 sats → 700859938327073056188`、DAI/USDC Titan word `1e18 → 999737`、UNI/USDT `1e18 → 4579771` 均与链上 `quote` 逐 wei 相等；`f0&8` 双向实测（见 6.1）也逐 wei 相等。

### 6.4 修复

1. `src/propamms/jolt_prop/math.rs`：抽出 `flavour_select` / `direction_allowed`；`f0 & 8` 时仅放行 flavour_B 方向（exact-in 与 exact-out 共用）。
2. `src/propamms/jolt_prop/titan.rs`：快照未带该 pair lane（含 registry account 缺失、asset_pairs 无此 pair、lane 解码失败、lane 时间戳过期）且块号不旧于当前 quote 时，清空 `quote_slot/quote_block` 并推进 `pair_sequence`（新增 `quotes_cleared` 计数）；`titan_consumer` 日志同步输出 jolt 计数。
3. 测试：`cargo test --lib jolt_prop`（20 passed，含 `f0_bit8_gates_on_flavour_b_not_direction`、`f0_bit8_exact_out_chain_vectors` 与 4 个缺席/过期 lane 清空用例）；`cargo test --test jolt_fixed_cases`（24+24 冻结向量 + 新增 `fixed_f0_flag_gate_cases` 8 条链上 f0&8 向量全过）。

### 6.5 冻结 fixture（防止同类回归）

新增 `tests/jolt_prop/fixtures/fixed_f0_flag_cases.json`，从块 26762913 链上（drpc archive + Titan lane word stateOverride，vault 余额取链上）抓取 8 条真实向量，覆盖 **两个方向 × exact-in / exact-out × 两个池**：

| 池 | 允许方向（flavour-B） | 拒绝方向（链上 revert `0xc7eb3784`） |
|---|---|---|
| DAI/USDC | token1→token0：1e6 USDC → `999964000000000000` DAI；exact-out 1 DAI → `1000036` USDC | token0→token1：exact-in / exact-out 均 revert |
| USDC/USDT | token0→token1：1e6 USDC → `1000994` USDT；exact-out 1e6 USDT → `999007` USDC | token1→token0：exact-in / exact-out 均 revert |

两个稳定币池允许方向相反，直接锁住"门禁按 flavour_B 而非固定 token0→token1"的结论；入口 `tests/jolt_fixed_cases.rs::fixed_f0_flag_gate_cases` 离线运行（无需 RPC），先断言每条 fixture 的 `slot0.f0 & 8 == 8`，再按 `revert` / `expected_out` / `expected_in` 逐条比对。

## 7. 复测与更正（2027-01-02，第二轮同版本回放）

> 注：本节是定位过程中的阶段性记录。Jolt 的根因已由 §6 给出（`f0 & 8` 门禁 + 快照缺席 lane 未清空），`[20]/[24]/[35]/[38]` 的大偏差不需要再归因于"生成器竞态"——它们正是缺席 lane 的池残留上一块旧价格所致；`[37]` 恒定的 -45bps 对应 §6.1 的 DAI→USDC 门禁错误。

同一份 amms 1.37.2，用 release 版生成器在下一个快照（块 `26763003`，`titanTargetBlock=26763004`，144 条 stateDiff，131 条路由）重跑后，逐条对比两次回放中完全相同的路由：

| # | 交易对/金额 | 第一轮（块 26762913） | 第二轮（块 26763003） | 是否稳定 |
|---|---|---|---|---|
| 37 | DAI→USDC 1 DAI | **-45.00bps**（expected 999737 / actual 995238） | **-45.00bps**（同样的 999737 / 995238） | **稳定复现** |
| 20 | UNI→USDT 1 UNI | -23.53bps | +0.21bps | 不稳定 |
| 24 | DAI→WBTC 1 DAI | -94.03bps | +0.00bps | 不稳定 |
| 32 | CRV→USDT? (`0x7Fc6→0xdAC1`) | +0.01bps | -33.97bps | 不稳定 |
| 35 | USDT→WBTC(Goliath)→DAI(Jolt) | -2184.51bps | +0.09bps | 不稳定 |
| 38 | USDC→WBTC(Goliath)→DAI(Jolt) | -2185.47bps | +0.09bps | 不稳定 |

结论更新：
- **稳定复现的 Jolt 问题只有 `[37]` DAI→USDC 1 DAI（池 `0xd4b3c92c…`）的 -45.00bps**，两轮不同块、不同 amms 版本（1.35.1 / 1.37.2）都是完全相同的 expected/actual 数值（999737 vs 995238），属于确定的本地报价/状态缺陷，建议优先按该单跳 case 定位。
- `[20]/[24]/[32]/[35]/[38]` 的大偏差只出现在单次运行中，换一个快照就变成 ~0：它们来自 dex-aggregator 生成器侧的**状态竞态**（抓取 Titan 快照并把 stateDiff 导出后，计算路由期间后台 Titan WS 流/订阅/异步 Resync 仍继续更新本地池状态，`expected` 用的状态比导出的 stateDiff 略新），不是 Jolt 模块的固定建模错误。
- 两轮里也都能观察到的稳定小偏差（非 Jolt）：
  - 池 `0x71e790dd`(Kipseli) + `0x167d631c`(Metric) 两跳：-1.41bps / -1.59bps
  - 池 `0x71e790dd`(Kipseli) + `0x4367985a`(Goliath) 两跳：-1.36bps / -1.24bps
  量级 1~1.6bps，建议另行核对两段组合时的取整或第二跳输入量（或其中某池本地状态与链上不一致）。
