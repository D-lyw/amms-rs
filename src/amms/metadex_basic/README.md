# MetaDEX03 Basic Pools

> 模块状态：核心 swap 模拟、初始化和事件同步已实现；Ethereum/Base 已完成真实链上对拍与 10,000 块日志回放验证。
> `discover` 按要求未实现，池子地址由消费方批量传入。

## 1. 定位

`metadex_basic` 是新一代 Aerodrome/MetaDEX03 **Basic** 池模块（Stable / Volatile），
采用 StableSwap / 恒定乘积曲线，与旧的 `aerodrome_v2` 是两个独立实现。

本模块只维护本地 swap 模拟所需状态：

- token 地址/decimals、`stable` 标志、factory；
- `reserve_0 / reserve_1`；
- 当前有效费率 `fee`（bps，分母 10,000）；
- `default_fee`、`custom_fee`、`fee_module`、`fee_module_supported`；
- `mev_tax_module` 与可解析的 MEV tax 参数；
- `paused`、价格缓存和 `last_synced_block`。

默认模型使用 `CustomFeeModule` 的固定 bps 费率；MEV tax 仅在显式传入交易
gas 上下文时通过 `total_fee_bps` 计算，默认 `simulate_swap` 使用 `self.fee`。

## 2. 文件与公开 API

| 文件 | 说明 |
|---|---|
| [mod.rs](mod.rs) | 模块导出 |
| [pool.rs](pool.rs) | `MetadexBasicPool`、数学、批量初始化、事件同步、模拟 |
| [factory.rs](../factory.rs) | `Variant::MetadexBasicPool` 的 `init_batch` / `sync_all_pools` 分支 |
| [amm.rs](../amm.rs) | `AMM` 枚举注册 |
| [state_space/mod.rs](../../state_space/mod.rs) | 日志 query chunks、非池事件路由 |
| [state_space/maintenance.rs](../../state_space/maintenance.rs) | `DriftProbeKind::MetadexBasic` 探针 |
| [contracts/src/MetadexBasic/GetMetadexBasicPoolDataBatchRequest.sol](../../../contracts/src/MetadexBasic/GetMetadexBasicPoolDataBatchRequest.sol) | 批量读取以太合约 |
| [src/core/abi/GetMetadexBasicPoolDataBatchRequest.json](../../core/abi/GetMetadexBasicPoolDataBatchRequest.json) | Rust `sol!` 使用的 ABI |

主要入口：

```rust
MetadexBasicPool::new(address);
MetadexBasicPool::init_batch(amms, block, provider);      // Variant::init_batch 调用
MetadexBasicPool::sync_all_pools(amms, block, provider);  // Resync / coverage 使用
```

主要逻辑字段和 API 见 [pool.rs](pool.rs)。费率单位均为 **bps（1e-4）**；
`customFee == 420` 是 `CustomFeeModule.ZERO_FEE_INDICATOR`，表示 0 费率；
`customFee == 0` 表示回退 factory `defaultFee`。`MAX_BASE_FEE = 1000`、
`MAX_FEE = 2000` 与合约常量一致。

## 3. 初始化（discover 为空）

消费方通过 `Variant::init_batch` 或 `MetadexBasicPool::init_batch` 传入地址列表。
批量合约读取：

- `metadata()`（token、reserves、decimals）；
- `POOL_TYPE()`（`bytes32("V2_STABLE")`）；
- factory / `getBaseFee` / `defaultFee` / `feeModule` / custom fee /
  `mevTaxModule` / `isPaused`；
- MEV module 的 `priorityFeeMultiplier`、`minThreshold`、`baseFeeFactor`、
  `MEV_TAX_CAP`、`PRECISION`。

初始化锚定在显式 `BlockId`。**fee module 校验是 fail-closed 的**：
如果 factory 配了非零 fee module 但 `customFee(pool)` 读不到，`apply_batch_data`
返回错误，`init_batch` 跳过该池；模拟接口也会在执行时再次检查
`fee_module_supported`，绝不会拿旧缓存费率继续报价。`feeModule == 0` 按
factory `defaultFee` 模型处理。

支持链声明：
`Ethereum(1), Optimism(10), Arbitrum(42161), Base(8453), Ink(57073),
Robinhood(4663), Arc(5042/5042002)`。
**注意**：端到端 swap/漂移测试目前主要覆盖 Ethereum/Base；其余链需要在目标 RPC 上
做初始化、真实池报价/真实 swap、短范围回放测试后再全量上线。

## 4. 本地 swap 模拟

- exact-in：扣除总费率后走 Stable / constant-product 曲线；
- exact-out：`getAmountInWithTotalFee` 的对拍路径，按 `_MAX_BPS` 做 gross-up；
- stable 曲线使用 512 位 multiply-divide，避免旧实现的 overflow 近似分支；
- FoT 输入/输出接入 `Token` 的 FoT 规则（本模块按需求未做 FoT 专项测试）；
- `paused == true` 时 simulate 返回错误；
- `simulate_swap_mut` 使用**扣费后的净输入**更新 reserves，行为与链上 `Sync` 对应。

### MEV tax 边界

`total_fee_bps(tx_gasprice, block_basefee)` 已实现，包含：

- `threshold = max(baseFeeFactor * basefee, minThreshold)`；
- `priorityFee > threshold` 后的 `divUp` 计算；
- `divUp(taxPips, 100)` 转 bps；
- `MAX_FEE - fee` 封顶。

但默认 `simulate_swap` **不接收交易 gas 上下文**，所以只使用 `self.fee`（base fee）。
当前检查到的 Ethereum/Base/Arbitrum factory `mevTaxModule` 为 0；如果未来治理启用
MEV module，消费方必须使用能传入 `tx_gasprice/basefee` 的估值路径，否则报价会偏高。

此外：

- `feeModuleGasLimit` / `mevTaxModuleGasLimit` 对应的 low-gas 回退语义未建模；
- exact-out 的链上 `getFeeForAmountIn` / `exactOutFeeQuoter` 语义未完全建模；
  当前 `CustomFeeModule` 固定费率下真实对拍一致，切换到 amount/caller 相关 fee module
  后必须重新评估；
- FoT 未测试。

## 5. 事件同步模型

池同步源在 `MetadexBasicPool::sync_events()` 注册：

| 事件 | 来源 | 本地动作 |
|---|---|---|
| `Sync(reserve0,reserve1)` | pool | 直接更新 reserves |
| `SetCustomFee(pool, fee)` | fee module | 校验 `event.pool`，更新 custom fee 并重算 |
| `SetDefaultFee` | factory | 有需要时重算 fee |
| `SetFeeModule` | factory | 更新地址、置 unsupported、返回 `Resync` |
| `SetMevTaxModule` | factory | 更新地址、清空 MEV config、返回 `Resync` |
| `SetPauseState` | factory | 更新 `paused` |
| `SetExactOutFeeQuoter` | factory | 当前不处理（固定费率模型不受影响；保留扩展点） |
| MEV module 参数事件 | mev module | 更新已解析的 MEV tax 参数 |

`state_space` 的 query chunks 会注册 pool、factory、fee module、MEV module 地址；
`resolve_metadex_basic_targets` 对非池地址事件做路由。

### 已知订阅边界

query chunks 是初始化时静态生成的。若 `SetFeeModule` / `SetMevTaxModule` 把地址切到
一个新模块，事件本身能触发 `Resync` 修正当前快照，但**新地址之后的配置事件不在原订阅里**。
需要：
- 加入已知官方模块地址白名单；或
- 地址变更后重建 query chunks / 重新订阅；或
- 接受周期 Resync / coverage 的最终一致性（有窗口期）。

## 6. 周期性兜底与运行时检查

- `DriftProbeKind::MetadexBasic`（默认 `drift_probe_interval = 120s`）：
  读取 Basic snapshot 对比 `reserves / fee / paused / stable`，不一致入队 `Resync`；
- `maintenance_interval` 配置后，`run_maintenance_coverage_scheduler` 会对最老池做
  全量 Resync；
- `pending_sync_worker` 每 2s 执行已入队任务；
- **本模块没有专用周期费率任务**；完整字段（如 fee module 语义、MEV 参数）依赖
  Resync/coverage 全量初始化修正。

`init_batch` 批量 RPC 失败时会按组重试；仍失败则跳过该组并记录 warning。消费方应检查
初始化后的池数量，不要把“批量返回成功”当成所有输入池都已初始化。

## 7. 测试

RPC 测试需要 `ETHEREUM_PROVIDER` / `BASE_PROVIDER`；未设置时跳过。

```bash
cargo test --lib metadex_basic
cargo test --test metadex_basic
cargo test --test metadex_basic_real_swap
cargo test --test metadex_basic_drift
```

测试文件：

- [tests/metadex_basic.rs](../../../tests/metadex_basic.rs)：多池、3 档金额、双向
  exact-in/out 与链上 `getAmountOut/InWithTotalFee` 对拍；
- [tests/metadex_basic_real_swap.rs](../../../tests/metadex_basic_real_swap.rs)：
  真实 mined `Swap` 对拍，重建 pre-tx 状态并核对输出与同笔交易 `Sync` reserves；
- [tests/metadex_basic_drift.rs](../../../tests/metadex_basic_drift.rs)：10,000 块
  真实日志回放，周期 checkpoint 与 final full-state 对比；
- [pool.rs](pool.rs) 内单测覆盖数学、事件、fee、暂停、MEV 公式和 fail-closed。

最近一次验证（2026-12-20）：

- Ethereum/Base 真实池的 quote 对拍通过（Ethereum 4 池 + Base 3 池），
  真实 swap 对拍通过（4 池 × 2 笔）；
- 10,000 块 drift：Ethereum 两池 4/10 events、Base 两池 24/1 events，drift 0。

## 8. 维护清单

新增/修改事件时：

1. 在 `sync_events()` 注册签名；
2. 在 `sync()` 实现状态变更，必要时返回 `SyncAction::Resync`；
3. 更新 `state_space` 的 `build_query_chunks` 和 `resolve_metadex_basic_targets`；
4. 增加单测 + 路由测试；如果是真实可观测事件，补日志回放测试。

新 fee module 接入时：必须定义其 fee 上下文语义，否则保持 fail-closed；不要只靠
`baseFee` 缓存继续模拟。新链接入时：补 `supported_chains()`、初始化 smoke test、
真实池 exact-in/out 对拍和至少短范围 drift。

更完整的建模结论见：
[2026-12-19_metadex03_modeling_notes.md](../../../docs/metadex03/2026-12-19_metadex03_modeling_notes.md)，
事件覆盖/非事件审计见：
[2026-12-20_metadex03_sync_audit_and_drift_tests.md](../../../docs/metadex03/2026-12-20_metadex03_sync_audit_and_drift_tests.md)。
