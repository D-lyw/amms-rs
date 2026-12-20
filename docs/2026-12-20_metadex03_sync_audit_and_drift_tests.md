# MetaDEX03 Basic / Slipstream V3 —— 事件同步覆盖与漂移验证审计

> 日期：2026-12-20
> 范围：`metadex_basic`、`metadex_slipstream_v3` 新增模块
> 目标：回答“本地 swap 模拟依赖的数据，哪些能由事件驱动，哪些不能，不能的如何补偿”，
> 并记录真实交易对拍与真实日志回放漂移测试的做法和结果。

---

## 1. 结论摘要

1. **池子 swap 核心状态基本都能由事件驱动**：
   - Basic：`Sync`、`SetCustomFee`、factory 费率/暂停/模块切换事件。
   - Slipstream V3：`Swap/Mint/Burn/IncreaseObservationCardinalityNext`，hook 10 类配置事件，
     factory 的 `DefaultSwapHookChanged/PoolSwapHookChanged`。
2. **存在不能仅靠事件同步的关键数据**，必须显式补偿：
   - **Slipstream 动态费是时间的函数**。TWAP 目标时间随 `block.timestamp` 移动；
     即使没有新事件，canonical first-swap fee 也可能变化。事件只把 fee 重算到事件所在块。
     当前实现：`StateSpace` 的区块头任务把最新 `header.timestamp` 写入每个新 Slipstream
     池；`simulate_swap` 报价时按需用该时间戳计算 fee 并传给旧 V3 数学的显式 fee 入口。
     因此每个块只更新原子时间戳，不逐池重算/COW；消费方仍只需调用 `simulate_swap`。
     脱离 `StateSpace` 的池子回退到事件维护的 fee 缓存。
   - **Basic 的 MEV tax 依赖 `tx.gasprice` / `block.basefee`**，不是池子状态，也没有事件。
     当前 Ethereum/Base 的 Basic factory `mevTaxModule == 0`，所以默认按 base fee 模拟不受影响；
     若未来模块非零，报价方必须把 `tx_gasprice/basefee` 传进来（`total_fee_bps` 已实现），
     默认 `simulate_swap` 使用 `self.fee`，不包含 tx priority-fee MEV。
   - **gasLimit 语义**：Basic factory 的 `feeModuleGasLimit` / `mevTaxModuleGasLimit`
     会决定外部 staticcall 是否因 gas 不足回退到 defaultFee/0。事件里带 gasLimit，
     但本地模型没有保存/模拟 `gasleft()`，因此“低 gas 导致回退”的边界不建模。
   - **未知 fee module / 未知 hook**：不是已知实现时不能假设其公式；当前通过批量配置
     接口探测可解释性，解析失败则拒绝模拟（fail-closed）。
     Basic 已在初始化阶段校验 `CustomFeeModule.customFee`，不满足时拒绝该池；模拟层检查
     `fee_module_supported`，Resync 窗口内也不会使用旧缓存继续报价。
     未知实现即使接口相似，也可能有自定义 caller/amount 语义，需显式接入或保持 fail-closed。
3. **实现/校验能力增强**：
   - Slipstream 初始化 observations 时原来只取最近 1500 个；`cardinality > 1500` 时
     刷新/新建快照会缺最老槽位。`secondsAgo` 可治理到 `uint16::MAX`，不能截断；
     已改为拉取完整 active ring。
   - 新增 `refresh_first_swap_fee(block_timestamp)` 手工 API/测试辅助；生产路径改为
     区块头时间戳 + `simulate_swap` 按需计算，不依赖消费方手动调用。
4. **真实数据验证已完成**：
   - 真实 mined `Swap` 事件对拍（非 view），覆盖 Basic 4 池 8 笔、Slipstream 4 池 8 笔，
     Slipstream 同时覆盖 exact-in 与 exact-out。
   - 真实日志回放漂移测试（Basic 4 池、Slipstream 4 池），支持长区块范围、周期 checkpoint、
     最终与链上 fresh batch init 全量对拍。
   - FoT 按要求不纳入测试。

---

## 2. Basic：字段、事件与补偿

| 数据/行为 | 事件是否覆盖 | 本地同步/补偿 | 备注 |
|---|---|---|---|
| `reserve_0/reserve_1` | 是：`Sync` | `sync` 直接应用；init/ Resync 批量读 | Swap/Mint/Burn 最终都会 emit `Sync` |
| token0/token1/decimals/stable/POOL_TYPE | 静态 | `init_batch` | 不在事件流中变化 |
| `customFee` | 是：`SetCustomFee` | 监听 fee module，校验 `event.pool` | 仅 `CustomFeeModule` 语义 |
| `defaultFee` | 是：`SetDefaultFee` | 更新 `default_fee`，无 custom 时重算 | 全局事件 |
| `feeModule` | 是：`SetFeeModule` | 触发 `SyncAction::Resync` | 新模块需重新批量读 |
| `mevTaxModule` | 是：`SetMevTaxModule` | 触发 `SyncAction::Resync` | 新模块需重新批量读 |
| MEV 参数 | 是：`MultiplierSet/MinThresholdSet/BaseFeeFactorSet` | 由 MEV module 地址过滤后更新 | 只有 native priority-fee tax，不是池子事件 |
| `paused` | 是：`SetPauseState` | 更新 `paused`；paused 时拒绝模拟 | 全局事件 |
| `exactOutFeeQuoter` | 是：`SetExactOutFeeQuoter` | 记录但不使用 | 当前 fee module 固定 fee；见下 |
| `feeModuleGasLimit` / `mevTaxModuleGasLimit` | 事件参数包含 | **未建模** | 只影响外部调用 gas 不足时的回退，需 tx gas 上下文 |
| `tx.gasprice - block.basefee`（MEV tax） | **无事件** | `total_fee_bps(tx_gasprice, basefee)`；但默认 simulate 用 `self.fee` | 当前 mev module 为 0 |
| 精确 out 的 `getFeeForAmountIn` | **无状态事件** | 当前按 `self.fee` gross-up | 若 fee 依赖 amountIn（MEV 或新 fee module），需调用 quoter/扩展模型 |
| fee module 具体语义 | 只有地址事件 | 初始化校验 `customFee(pool)`；未知/非 CustomFeeModule 直接拒绝该池；模拟层也 fail-closed | 已实现；当前仍需白名单化进一步收紧 |

### Basic 的关键结论

- 当前 deployed Ethereum/Base：
  - factory `mevTaxModule == 0`，所以 MEV tax 不参与；
  - `feeModule` 是固定 `CustomFeeModule`，caller/amount 无关；
  - 因此 `Sync` + fee 配置事件 + paused + Resync 足以支撑当前 swap 模拟。
- 若未来启用非零 MEV module，或更换为 amount/caller 相关 fee module，
  **local simulate 的默认 fee 不再完整**；必须携带交易 gas 上下文或切换到对应 fee 计算路径。
- 目前 runtime `MetadexBasicProbeSnapshot` 比较 `reserves/fee/paused/stable`；
  fee module/mev module/gasLimit 等字段由 `Resync`/coverage 全量刷新覆盖，不在每次 probe 中。
  请在消费方确认周期 Resync/coverage 开启。

---

## 3. Slipstream V3：字段、事件与补偿

| 数据/行为 | 事件是否覆盖 | 本地同步/补偿 | 备注 |
|---|---|---|---|
| `sqrtPriceX96/tick/liquidity` | 是：`Swap/Mint/Burn` | 事件更新；init/Resync 批量读 | Mint/Burn 的 liquidity 变化需按 in-range 处理 |
| tickBitmap / ticks(liquidityNet) | 是：`Mint/Burn` | 复刻 position 修改；init/Resync 读链 | 需 full tick 数据 |
| observations ring / index/cardinality | 是：`Swap`（tick 变化时）、`Mint/Burn`（在区间内）、`IncreaseObservationCardinalityNext` | 复刻 Oracle.write / grow；init 拉完整 active ring | **本次修复：不再截断 1500** |
| `observationCardinalityNext` | 是：`IncreaseObservationCardinalityNext` | 事件更新 | 增长按 Oracle.grow |
| per-pool `baseFee/feeCap/scalingFactor/initialFee` | 是：hook 的 6 个 per-pool 事件 | 事件更新；hook 地址过滤 | 未知 hook fail-closed |
| 全局 `defaultScalingFactor/defaultFeeCap/secondsAgo` | 是：hook 全局事件 | 事件更新 | 当前 secondsAgo Ethereum 600 / Base 120，可治理 |
| `swapHook`（默认/池覆盖） | 是：factory 两个事件 | 地址变更触发 Resync | 新 hook 地址的后续事件需订阅地址覆盖 |
| `tickSpacingToFee` | 静态（`enableTickSpacing` 只能从 0 设置一次） | init 缓存 | 现有池的 tickSpacing fee 不会后续改变 |
| **canonical first-swap fee 数值** | **部分：事件触发重算 + 区块头时间** | 状态空间 head 任务更新时间戳；`simulate_swap` 按需 `compute_first_swap_fee`，经显式 fee 入口传给旧 V3 数学 | **时间/TWAP 依赖；已改为按需计算，不逐块重算 fee** |
| 同块 `blockFee` | 无事件（由首笔 swap 写入） | 不建模（按需求只做 next-block first-swap） | 已知不覆盖 |
| caller discount | discount registry 事件（未订阅） | 不建模 | 已知不覆盖；真实交易对拍会跳过有折扣 caller |
| 每 tx MEV tax | hook 的 mev module 参数可能变化 | 不建模；`MevTaxModuleSet` 只触发 Resync | 当前 Base hook mev 参数为 0，Ethereum hook 无 module |
| `SetFeeProtocol` 等 | 有事件 | 当前 swap 输出不计 protocol fee（未参与 swap loop） | 只影响协议费/金库侧 |
| pool gauge/staked liquidity | gauge 事件 | 不建模；swap 数学用总 liquidity | 按需求只同步模拟所需字段 |
| 新池发现/初始化 | factory 事件 | `discover` 置空；由调用方提供地址 + `init_batch` | 按需求 |

### Slipstream 的关键结论

- 除动态费的时间函数外，swap 计算依赖的状态都有直接事件（或静态数据 + 初始化）。
- **fee 数值不能仅由事件保证**：即使没有新事件，`block.timestamp` 变化会改变 TWAP 目标，
  从而改变 first-swap fee。事件路径只保证“事件所在块之后的重算”，不能保证静默时段。
  - 当前实现：`StateSpace` 的区块头时间戳任务更新每池原子字段；
    `simulate_swap` 报价时按需计算 fee，经旧 V3 数学的显式 fee 参数入口使用。
  - `refresh_first_swap_fee(block_timestamp)` 保留为手工调试/测试 API。
  - 当前 runtime `probe_snapshot` 比较 state + fee config + hook + defaults，
    **不比较 fee 数值**；`Resync` 会在块内重算一次缓存。
- observations 存储/读取的修复是本次审计发现的实际问题：
  - 旧截断（1500）在 `cardinality > 1500` 时，初始/Resync 快照会缺失最老 observation；
  - `secondsAgo` 可达 `uint16::MAX`，无法保证截断后仍覆盖 TWAP 窗口；
  - 现改为按 `cardinality` 拉完整 active ring，真实漂移测试已验证最终 observations
    与 fresh init 逐项一致。


### 3.5 依赖“区块上下文”而不是事件字段的数据

以下数据不是合约状态，但本地计算需要；它们没有事件，必须由框架/调用方提供：

- **`block.timestamp`（Slipstream 必需）**：observation 写入使用 `log.block_timestamp`，
  dynamic fee 的 TWAP 也按区块时间计算。事件日志本身可能不带这个字段：
  - 不能依赖所有 RPC/WS 都返回 `blockTimestamp`；标准 `eth_getLogs`/`eth_subscribe(logs)`
    不保证包含；flashblocks/XLayer 路径已有时间戳补全。
  - **已修复（公共日志入口）**：`apply_logs_for_block_timed` 在发现任一日志缺少
    `block_timestamp` 时，用 `eth_getBlockByNumber` 取块头时间戳并批量补齐（每块最多一次
    RPC，且仅缺失时触发）。这样 canonical WS/HTTP 日志即使不带 timestamp，Slipstream
    observation/TWAP 更新仍能拿到正确区块时间。该补齐路径尚未做专门的 RPC 故障测试。
- **`tx.gasprice` / `block.basefee`（Basic 可选）**：Basic MEV tax 依赖该交易上下文；
  当前 deployed mev module 为 0，默认模型不受影响；开启后必须由报价方传入。
- **`block.number` / 区块头水位**：用于 Resync 锚定与重复事件防护，由框架维护，不是池子事件。

### 3.6 可订阅地址是静态白名单（配置地址变化）

`StateSpaceBuilder::build_query_chunks` 在初始化时把当前池子/工厂/fee module/hook 地址
写入日志订阅白名单。若之后发生：

- Basic：`SetFeeModule` / `SetMevTaxModule` 切换到新地址；
- Slipstream：`PoolSwapHookChanged` / `DefaultSwapHookChanged` 切换到新 hook；

事件本身能被收到并触发 `Resync`，但**新地址的后续事件不在原有 query chunks/subscription 中**，
直到重新构建订阅/重启/动态刷新 filter。新模块目前没有动态重订阅 API；`Resync` 或
coverage/periodic 任务能修正一次状态，但不能自动订阅新 emitter 的后续事件。
当前 `build_query_chunks` 已尽量包含 Slipstream 的 default/pool/effective hook
和 Basic 的当前 fee module/mev module；仍建议：
1. 把已知官方 hook/fee-module 地址提前加入白名单；或
2. 在配置地址变更事件后触发 query-chunks 重建/重订阅；或
3. 至少保留周期 Resync/coverage 作为最终纠正（会有窗口期）。

注意：这是本库实时订阅框架的通用限制，旧协议同样受影响；这里只对新增模块做了明确审计标记。

---

## 4. 补偿链路总览

| 场景 | 补偿动作 |
|---|---|
| 事件流漏帧 / 本地状态偏离 | `maintenance` drift probe 检出后 enqueue `Resync`；canonical coverage scheduler 对最老池全量 Resync |
| 事件里只有“变更”但本地无法从事件恢复 | `SyncAction::Resync`（例如 Basic fee/mev module 切换、Slipstream hook 地址变更） |
| 初始化/静态字段/无事件治理参数 | `init_batch` / `sync_all_pools` 显式锚定区块快照 |
| Slipstream fee 的时间依赖 | `StateSpace` head timestamp 任务 + `simulate_swap` 按需计算 fee；无 head 时回退事件缓存 |
| Basic tx MEV tax | 消费方传入 `tx_gasprice/basefee` 用 `total_fee_bps`，或保持 mev module 为 0 |
| gasLimit 回退语义 | 当前不建模；如需要，必须携带 `gasleft` 上下文并复刻 staticcall 失败回退 |

---

## 5. 测试覆盖

### 5.1 真实 swap 事件对拍（非 view）

- `tests/metadex_basic_real_swap.rs`
  - 选取真实 mined `Swap`，从 block N-1 起 + 同块先前 tx 的 `Sync`/配置事件重建 pre-tx 状态；
  - 用 local `simulate_swap` 对比 `Swap` 事件实际 `amountIn/out`；
  - 用 `simulate_swap_mut` 对比同笔交易 `Sync` 的 post reserves。
  - 覆盖 4 个池 × 2 笔：Ethereum `0xF1f7…`、`0x1603…`；Base `0xF634…`、`0xA5e1…`。
- `tests/metadex_slipstream_v3_real_swap.rs`
  - 首笔块内 swap（保证无 blockFee 锁定）；
  - 从 block N-1 + 同块先前 tx 日志重建 pre-tx 状态，用区块时间刷新 fee；
  - 校验 exact-in 或 exact-out（真实 mined 交易中按 exact-in/out 自动判别；本次选到的官方
    Metarouter 样本均为 exact-in）；
  - exact-in 时同时对比 post `sqrtPriceX96/liquidity/tick`。
  - **只取官方 Metarouter 的 swap**：Ethereum `0x2d90…`（tickSpacing 1）、`0x941d…`
    （tickSpacing 10），Base `0x4760…`（tickSpacing 1）、`0xc85d…`（tickSpacing 200），
    每池 2 笔。早期测试曾选到外部 limit-order/聚合器交易：其 `sqrtPriceLimitX96` 会提前
    截断 swap，导致本地无价格限制模拟的 post sqrt 与链上不同；这属于测试样本不适用，
    现已排除。
  - exact-out 的真实 swap 路径由 Metaquoter（`eth_call` 内实际 pool.swap）与本地
    exact-out 报价覆盖；Metaquoter 对多池多金额 exact-in/out 均通过。
  - 跳过有 caller discount、非零 MEV tax、blockFee 已锁定的块（按默认模型范围）。
- 既有 view 对拍扩展为多池多金额/多 tickSpacing：
  - Basic：4 个 Ethereum 池 + 3 个 Base 池，1/10/100 倍基准金额，双向 exact-in/out。
  - Slipstream 报价测试：Ethereum tickSpacing 1/50/250，Base tickSpacing 1/100/200，
    多金额双向，fee 对比 hook `getBeforeSwapFee`（选无 blockFee 块）。
  - Slipstream 真实 swap 测试另覆盖 tickSpacing 1/10/200。

### 5.2 真实日志回放漂移

- `tests/metadex_basic_drift.rs`
  - 起点 batch init 后校验初始 reserves/fee/paused；
  - 回放 `Sync` + fee module/factory/MEV 配置事件；
  - 每 50 块检查 reserves，每 250 块检查 fee/paused；
  - `SyncAction::Resync` 时在对应块刷新并跳过该块其余事件（避免重复应用）；
  - 最终与链上视图及 fresh batch init 对比，要求 checkpoint 0 失败。
- `tests/metadex_slipstream_v3_drift.rs`
  - 回放 Swap/Mint/Burn/IncreaseObservationCardinalityNext + hook/factory 配置；
  - 每 50 块用 probe 快照对比 state + fee config + hook/default；再用直接 slot0/liquidity 独立校验；
  - 使用日志 blockTimestamp；测试 RPC 自带该字段，公共日志入口另有“缺失时按块头补齐”逻辑（本次未单独注入该分支测试）；
  - 最终按 captured head 时间 `refresh_first_swap_fee` 后与 fresh init 对比：
    sqrt/tick/liquidity、fee、tickBitmap、ticks、observations（index/cardinality/cardinalityNext/逐项）。
  - 同样处理 Resync 与同块事件跳过。
  - `METADEX_DRIFT_BLOCKS`、`METADEX_DRIFT_CHECK_INTERVAL` 可配置。

### 5.3 结果（截至本次）

- Basic real swap：Ethereum/Base 通过（4 池 × 2 笔）。
- Slipstream real swap：Ethereum/Base 通过（4 池 × 2 笔，均为官方 Metarouter 无价格限制路径；
  本次选到的 mined 样本均为 exact-in；exact-out 由 Metaquoter 的 eth_call 实际 pool.swap 与本地
  exact-out 报价覆盖）。
- **Basic drift Base 10,000 块通过**：
  - volatile `0xF634…`：`72790698..=72800698`，回放 24 个事件，checkpoint 0 失败；
  - stable `0xA5e16…`：`72790805..=72800805`，回放 1 个事件；
  - max reserves drift 0%，最终 reserves/fee/paused/stable/feeModule/MEV config 与 fresh init 一致。
- **Slipstream drift Base 10,000 块通过**：
  - tickSpacing=1 `0x03bf…`：`72787896..=72797896`，回放 7 个事件；
  - tickSpacing=200 `0xc85d…`：`72788195..=72798195`，回放 961 个事件；
  - 每 50 块 checkpoint，max sqrt/liquidity/tick drift 0，最终 tickBitmap/ticks/observations/
    fee/config 与 fresh init 一致。
- **Slipstream drift Ethereum 10,000 块通过**：
  - tickSpacing=1 `0x1409…`：`26659995..=26669995`，回放 119 个事件；
  - tickSpacing=10 `0x941d…`：`26660010..=26670010`，回放 4,048 个事件；
  - 每 50 块 checkpoint，max sqrt/liquidity/tick drift 0，最终 full state 与 fresh init 一致。
- **Basic drift Ethereum 10,000 块通过**：
  - volatile `0xF1f7…`：`26660076..=26670076`，回放 4 个事件；
  - volatile `0x1603…`：`26660077..=26670077`，回放 10 个事件；
  - checkpoint 失败 0，最终 reserves/fee/paused/stable/feeModule/MEV config 与 fresh init 一致。
- `cargo test --lib metadex`：23 项通过（Basic 11、Slipstream 9、路由 3）；`cargo test --lib state_space::tests`：33 项通过。
- 说明：上述 10,000 块窗口的真实日志以 Swap/Mint/Burn/Sync 等状态事件为主；Base 窗口内
  hook 的 per-pool/全局配置事件为 0。配置文件/地址变更处理的真实覆盖由单元测试与路由测试
  提供（`hook_fee_config_events_update_local_config`、`factory_hook_changes_require_resync`、
  `fee_and_mev_module_changes_require_resync`、state_space 路由测试），真实回放未专门挑选含配置
  变更的历史窗口。

---

## 5.4 覆盖边界（诚实声明）

- 回放测试假设日志完整、顺序正确、区块时间戳可用；它们验证的是**事件同步算法**，不是：
  - reorg / 深层回滚；
  - WebSocket 丢帧、重复推送、错误顺序；
  - 事件流与并发 Resync/AsyncUpdate 的竞态；
  - provider 不返回 `blockTimestamp` 的日志流（公共入口已有块头补齐，但本次回放 RPC
    本身带 timestamp，没有单独测试补齐分支）。
- 上述运行时问题由框架的 `AppliedLogDedupCache`、pending sync queue、drift probe、
  coverage Resync 负责；本次没有做故障注入/并发竞态测试。若要验证“长期运行 + 丢帧”
  的最终一致性，需要额外做故障注入 or 真实 WS 长跑（不在当前 10k 回放范围内）。
- 配置地址切换后的动态重订阅问题见 §3.6，未在回放测试中覆盖。

## 6. 仍需注意/后续建议

1. **Slipstream time-dependent fee 自动时间戳**：已接入 `StateSpace` 的区块头时间戳任务，
   并在 `simulate_swap` 按需计算 fee（不逐块重算/COW）。需要保证：
   - `StateSpace` 启动时已存在新 Slipstream 池，且 provider 支持 `newHeads` 订阅；
   - 没有 head 任务的离线/手工池子会回退到事件缓存。
2. **Basic 非零 MEV / 新 fee module**：需要 transaction gas 上下文和 quoter 语义接入；
   当前 deploy 配置为 0/固定 fee，测试覆盖的是该配置。
3. **gasLimit 回退、caller discount、同块 blockFee**：按约定不建模；真实交易对拍测试会跳过这些条件。
3b. **价格限制 `sqrtPriceLimitX96` 未参数化**：本地 CL `simulate_swap` 使用 MIN/MAX 无限制路径；
   外部 limit-order/聚合器若设了更紧的价格限制，实际 swap 会提前停止，本地无限制模拟可能输出更多
   或 post sqrt 不同。真实交易测试因此只选官方 Metarouter（其 `_clSwap` 固定使用 MIN/MAX）。
   如消费方需复刻限价单，需要给模拟 API 增加 `sqrtPriceLimitX96` 参数并复刻对应循环。
4. **runtime probe 覆盖范围**：Basic/Slipstream 的 probe 是快速一致性检查，不是完整状态镜像；
   完整字段修复依赖 `Resync`/coverage。请确认消费方开启合适的 `maintenance_interval` / coverage。
5. **FoT**：按本次要求不展开测试。
