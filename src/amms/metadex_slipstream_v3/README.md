# MetaDEX03 Slipstream V3 Pools

> 模块状态：核心 CL swap 数学、事件同步、批量初始化和真实链上对拍已实现；
> 动态费采用“区块头只更新时间戳，`simulate_swap` 按需计算 fee”的方式，消费方调用方式不变；
> **配置地址切换后的日志订阅仍需生产接入时明确处理**（见“生产注意”）。
> `discover` 按要求未实现，池子地址由消费方批量传入。

## 1. 定位

`metadex_slipstream_v3` 是新一代 Aerodrome/MetaDEX03 **Slipstream V3** CL 池模块，
具有新的动态 swap-fee hook。它是**“新状态/新费率逻辑 + 复用旧 V3 数学内核”的混合实现**：

> **新状态/新费率逻辑 + 复用旧 V3 数学内核**
>
> 本模块维护新协议的池子状态、hook 费率和 observations；实际的 V3 tick 遍历、
> swap math、exact-in/out 算术复用旧
> [`AerodromeSlipstreamPool`](../aerodrome_slipstream/pool.rs)。

本模块维护的新协议差异：

- slot0（sqrtPrice/tick/observation index/cardinality）；
- liquidity、tickSpacing、tickBitmap、ticks（liquidityNet/initialized）；
- hook 地址及默认/覆盖关系；
- per-pool `DynamicFeeConfig`、hook 全局 defaults、`secondsAgo`；
- oracle observations ring（TWAP 计算所需）；
- hook 的 MEV module 地址/配置（默认不参与报价）。

Swap 数学委托给旧内核，避免复制 V3 的 tick 遍历、swap math 和溢出处理。
旧模块的既有 `simulate_swap` 行为保持不变；为支持按需 fee，旧内核新增了
`simulate_swap(_mut/_exact_out)_with_fee` 显式 fee 入口，原 trait 方法内部仍传入
`self.fee`，因此旧模块行为不变，新模块则可在调用时传入按当前区块时间算出的 fee。

## 2. 文件与公开 API

| 文件 | 说明 |
|---|---|
| [mod.rs](mod.rs) | 模块导出 |
| [pool.rs](pool.rs) | `MetadexSlipstreamV3Pool`、hook 费率、observation、批量初始化、同步 |
| [factory.rs](../factory.rs) | `Variant::MetadexSlipstreamV3Pool` 分支 |
| [amm.rs](../amm.rs) | `AMM` 枚举注册 |
| [state_space/mod.rs](../../state_space/mod.rs) | query chunks、factory/hook 事件路由 |
| [state_space/maintenance.rs](../../state_space/maintenance.rs) | `DriftProbeKind::MetadexSlipstreamV3` 探针 |
| [contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolDataBatchRequest.sol](../../../contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolDataBatchRequest.sol) | static/slot0/hook 配置批量读取 |
| [contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolTickDataBatchRequest.sol](../../../contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolTickDataBatchRequest.sol) | 新 Tick.Info 中取 liquidityGross/liquidityNet/initialized |
| [src/core/abi/GetMetadexSlipstreamV3PoolDataBatchRequest.json](../../core/abi/GetMetadexSlipstreamV3PoolDataBatchRequest.json) | 批量数据 ABI |
| [src/core/abi/GetMetadexSlipstreamV3PoolTickDataBatchRequest.json](../../core/abi/GetMetadexSlipstreamV3PoolTickDataBatchRequest.json) | tick data ABI |

主要入口：

```rust
MetadexSlipstreamV3Pool::new(address);
MetadexSlipstreamV3Pool::init_batch(amms, block, provider);
MetadexSlipstreamV3Pool::sync_all_pools(amms, block, provider);
MetadexSlipstreamV3Pool::refresh_first_swap_fee(block_timestamp);
MetadexSlipstreamV3Pool::probe_snapshot();
MetadexSlipstreamV3Pool::fetch_probe_snapshots_batch(provider, addresses, block);
```

批量数据合约返回嵌套 `Slot0Data` / `FeeConfigData`，避免 alloy 对 struct 元组字段数
（>24）的限制；tick data 合约只解码 swap 模拟需要的新 Tick.Info 字段。

## 3. 初始化（discover 为空）

`init_batch` 阶段：

1. 批量读取 static/slot0/hook 配置；
2. 读取 hook 的 per-pool 与全局费率参数，以及 `mevTaxModule`（存在时）；
3. 用 Multicall3 读取完整 active observations ring；
4. 读取 tickBitmap 与 tick data；
5. 计算 canonical next-block first-swap fee，写入 `inner.fee`；
6. 过滤 hook 配置无法解析的池（`fee_model_supported == false`）。

**observation ring**：初始化时按 `slot0.observationCardinality` 拉取完整 active ring，
不再做 1500 条截断。协议允许 `secondsAgo` 到 `uint16::MAX`，截断会让本地最老
observation 与链上不一致，TWAP 可用性判断可能错误。

支持链声明：
`Ethereum(1), Optimism(10), Arbitrum(42161), Base(8453), Ink(57073),
Robinhood(4663), Arc(5042/5042002)`。
**注意**：端到端 swap/漂移测试目前主要覆盖 Ethereum/Base；其他链需要目标 RPC
smoke test 后才能全量上线。

## 4. 汇率/费率模型

默认采用约定的 **next-block first-swap** canonical fee：

- `swap_hook == 0`：回退 factory `tickSpacingToFee`；
- `baseFee == ZERO_FEE_INDICATOR (0x00ffffff)`：回退 `tickSpacingToFee`；
- `baseFee == 0`：以 `tickSpacingToFee` 作为 base；
- `scalingFactor == 0`：**scaling factor 与 feeCap 同时使用 hook 全局默认值**；
- `dynamic = abs(currentTick - TWAP(secondsAgo)) * scalingFactor / 1e6`；
- `raw = min(base + dynamic, feeCap)`；
- `initialFeeEnabled`：
  - `initialFee == 0` → baseFee；
  - `initialFee == ZERO_FEE_INDICATOR` → tickSpacingToFee；
  - 否则使用 `initialFee`（绕过 fee cap）。

TWAP 的 rounding 与链上一致：最终除法对负数向负无穷取整；observation 插值采用
`(delta / observationTimeDelta) * targetDelta`。

**按需求明确不建模**：
- 同块 `blockFee`（第一笔之后的同块 swap 锁定费率）；
- caller discount（DiscountRegistry）；
- 每笔交易的 hook MEV tax；
- L2/Arbitrum 的 `arbBlockNumber` blockFee 语义（当前不读 blockFee）；
- 真实价格限制 `sqrtPriceLimitX96`（本地固定 MIN/MAX 无限制路径）。

### 动态费的时间依赖（重要）

动态费依赖 `block.timestamp` 与 TWAP。**事件只能把 fee 重算到事件所在块**；
池子静默一个块以上时，即使没有日志，fee 仍可能变化。

当前实现：

1. `StateSpace` 的区块头任务
   `start_metadex_slipstream_v3_head_timestamp_task` 订阅新区块头，把
   `header.timestamp` 写入每个新 Slipstream 池的共享原子字段；
2. 该任务只写时间戳，**不在每个块重算 fee、不做 TWAP、不触发 COW**；
3. 消费方调用 `simulate_swap`（或 exact-out/mut 版本）时，才用
   `max(head_timestamp, last_block_timestamp)` 按需计算该池 fee，并传给 V3 数学；
4. 如果池子没有经过 `StateSpace` 的 head 任务（例如离线/手工初始化），则回退到
   事件维护的 `inner.fee` 缓存；
5. `MetadexSlipstreamV3Pool::refresh_first_swap_fee(block_timestamp)` 仍保留为
   手工调试/测试 API，但消费方不需要调用。

`sync_events` 的 `Swap/Mint/Burn/...` 事件仍会更新 `inner.fee` 缓存和
`last_block_timestamp`，保证没有 head 任务时也有可用缓存。

## 5. 本地 swap 模拟

- 通过旧的 `AerodromeSlipstreamPool` 执行 V3 tick 遍历与 swap math；
- 本模块包装 FoT 输入/输出与 `ensure_supported` 检查；
- `simulate_swap` / `simulate_swap_mut` / `simulate_swap_exact_out` 在调用旧内核前，
  用当前链头时间戳（或无 head 时间时的最后事件时间）按需计算该池的 canonical
  first-swap fee，并通过旧内核的显式 fee 入口传入；
- 旧内核缓存字段 `inner.fee` 仍由初始化/事件路径维护，作为没有区块头时间时的
  回退值；报价的正确性不依赖它是最新值；
- pre-state 与 post-state 的真实日志/真实交易对拍覆盖：
  - Ethereum/Base 官方 Metarouter 无价格限制 swap；
  - Metaquoter `quoteExactInputSingleV3` / `quoteExactOutputSingleV3`
    （`eth_call` 内实际执行 `pool.swap`）；
  - 双向、多金额、多 tickSpacing。

真实交易测试**只取官方 Metarouter**：外部 limit-order/聚合器可能设置更紧的
`sqrtPriceLimitX96`，本地无限制模拟不能直接对拍。若消费方需要复刻限价单，必须给
simulate API 增加价格限制参数，并复刻对应循环。

## 6. 事件同步模型

`sync_events()` 注册：

| 类别 | 事件 | 本地动作 |
|---|---|---|
| Pool | `Swap` | 更新 sqrt/tick/liquidity；tick 变化时写 observation；重算 fee |
| Pool | `Mint` / `Burn` | 修改 ticks/tickBitmap/liquidity；在区间内时写 observation；重算 fee |
| Pool | `IncreaseObservationCardinalityNext` | 更新 cardinalityNext 并扩展 observation 缓存 |
| Hook per-pool | `CustomFeeSet`、`FeeCapSet`、`ScalingFactorSet`、`DynamicFeeReset`、`InitialFeeSet`、`InitialFeeDisabled` | 更新 per-pool fee config |
| Hook global | `DefaultScalingFactorSet`、`DefaultFeeCapSet`、`SecondsAgoSet`、`MevTaxModuleSet` | 更新全局默认；`MevTaxModuleSet` 返回 Resync |
| Factory | `DefaultSwapHookChanged`、`PoolSwapHookChanged` | 更新 hook 关系；effective hook 变化返回 Resync |

`state_space` 的 query chunks 注册 pool、factory、当前/default/pool override hook、
MEV module 地址；resolver 将非池地址事件路由到对应池。

### 已知订阅边界

query chunks 在初始化时静态生成。hook 地址切换会触发 `Resync` 修正当前快照，
但**新 hook 地址之后的配置事件不在原订阅里**。需要动态重订阅、预先加入已知官方
hook 地址，或接受周期 Resync/coverage 的最终一致性窗口。

## 7. 周期性兜底与运行时检查

- `DriftProbeKind::MetadexSlipstreamV3` 使用 `probe_snapshot`/批量 probe 对比：
  `sqrtPrice/tick/liquidity + fee config/defaults/secondsAgo/hook`；不一致入队 Resync；
- **probe 不对比 ticks、tickBitmap、observations 和 fee 数值**；
- 配置 `maintenance_interval` 后，coverage scheduler 做全量 Resync（可修正
  ticks/observations；当前默认未开启）；
- 本模块有专用的**区块头时间戳任务**（只写时间戳，不逐池重算 fee）；
- 本模块**没有专用周期 fee/config 刷新任务**；旧
  `start_slipstream_fee_config_sync_task` 只遍历旧 `AMM::AerodromeSlipstreamPool`，
  不包含本模块；
- `refresh_first_swap_fee` 仅作为手工 API/测试辅助；生产 `simulate_swap` 已按需
  计算 fee，不依赖外部手动调用。

这意味着：如果事件漏帧，`tickBitmap/ticks/observations` 的漂移可能不会立刻被
probe 发现；需要开启 coverage Resync，或扩展 probe 做完整对比。

## 8. 生产注意 / 已知缺口

按当前实现，若直接做全量生产，需要确认：

1. **区块头时间戳链路**：`StateSpace` 需能订阅 `newHeads`；当前 head 时间戳任务只
   在启动时已存在新 Slipstream 池时启动。脱离 `StateSpace` 的池子会回退到事件缓存。
2. **配置地址切换订阅**：解决新 fee module/hook 地址的事件订阅，或明确依赖周期
   coverage。
3. **caller discount / MEV tax / blockFee**：当前模型不包含；如果消费方 caller 有
   discount、hook 开启 MEV 参数、或同块多次 swap，本地 fee 可能与链上不同。
4. **价格限制**：限价单/路由带紧 `sqrtPriceLimitX96` 时不能使用当前 no-limit 报价。
5. **多链验证**：Ethereum/Base 已完成真实测试；其余声明支持链待 smoke test。
6. **observation 完整 ring 的性能**：cardinality 极大时初始化 RPC 流量会显著上升。
7. 未知 hook：当前按配置接口可解析性判定，不是地址白名单；若协议允许任意 hook，
   建议增加官方地址白名单。

## 9. 测试

RPC 测试需要 `ETHEREUM_PROVIDER` / `BASE_PROVIDER`；未设置时跳过。

```bash
cargo test --lib metadex_slipstream_v3
cargo test --test metadex_slipstream_v3
cargo test --test metadex_slipstream_v3_real_swap
cargo test --test metadex_slipstream_v3_drift
```

测试文件：

- [tests/metadex_slipstream_v3.rs](../../../tests/metadex_slipstream_v3.rs)：
  多池、多金额、多 tickSpacing 的 hook fee 与 Metaquoter exact-in/out 对拍；
- [tests/metadex_slipstream_v3_real_swap.rs](../../../tests/metadex_slipstream_v3_real_swap.rs)：
  真实 mined Swap（官方 Metarouter）对拍，含 pre-state 重建和 post
  sqrt/tick/liquidity 校验；
- [tests/metadex_slipstream_v3_drift.rs](../../../tests/metadex_slipstream_v3_drift.rs)：
  10,000 块真实日志回放、周期 probe/直接 state 对比、最终 ticks/bitmap/observations/
  fee/config 与 fresh init 对比；
- [pool.rs](pool.rs) 内单测覆盖 TWAP、fee fallback、initial fee、observation/
  cardinality、Mint/Burn、hook/factory 变更 Resync，以及 head timestamp 按需 fee 解析。

最近一次 10,000 块验证（2026-12-20）：

- Ethereum：tickSpacing=1 回放 119 events，tickSpacing=10 回放 4,048 events，drift 0；
- Base：tickSpacing=1 回放 7 events，tickSpacing=200 回放 961 events，drift 0。

## 10. 维护清单

新增 hook/pool 事件时：

1. `sync_events()` 注册；
2. `sync()` 实现状态更新/重算 fee，必要时返回 Resync；
3. 更新 `state_space` query chunks 和 resolver；
4. 增加单测与实际日志回放。

修改 fee 模型时：

- 对照 `DynamicSwapFeeHook._getFirstSwapFee/_getDynamicFee`；
- 检查 `ZERO_FEE_INDICATOR`、default fallback、initial fee、负数 TWAP rounding；
- 用真实池的 hook `getBeforeSwapFee` 和 Metaquoter 对拍；
- 同步更新 `refresh_first_swap_fee` 的时间语义。

新增 hook/fee module 地址时：

- 扩展 batch contract 读取；
- 明确是否需要白名单 fail-closed、动态重订阅；
- 若是新链/新 hook 类型（含 Arbitrum blockNumber 扩展），补真实交易与 drift 测试。

相关文档：
[2026-12-19_metadex03_modeling_notes.md](../../../docs/metadex03/2026-12-19_metadex03_modeling_notes.md)，
[2026-12-20_metadex03_sync_audit_and_drift_tests.md](../../../docs/metadex03/2026-12-20_metadex03_sync_audit_and_drift_tests.md)。
