# MetaDEX03 新池子建模需求说明：MetadexBasicPool & MetadexSlipstreamV3Pool

> 日期：2026-12-02
> 目标仓库：`amms-rs`
> 读者：负责在 `amms-rs` 中实现 MetaDEX03 两个新池子模块的开发者（AI / 人工）
> 状态：需求已对齐，等待实现
> 相关文档：`AGENTS.md`、`docs/dynamic_state_sync_principles.md`（**动手前必读**）、`docs/dynamic-state-sync-audit.md`、`docs/aerodrome/analysis.md`

---

## 0. 一句话目标

在 `amms-rs` 新增两个**独立**的池子模块，用于建模 Dromos/Aero **MetaDEX03**（2026-10-21 上线）的新版本两类池子：

1. `MetadexBasicPool` —— 新版 Basic Pools（Stable / Volatile，V2 曲线）
2. `MetadexSlipstreamV3Pool` —— 新版 Slipstream V3（集中流动性，Uniswap V3 fork + 动态费率/钩子）

要求实现**完整的状态同步 + 本地 swap 模拟**，swap 结果与链上 `swap()` 实际输出一致（目标零偏差），并通过定向测试。
**旧的 `AerodromeV2Pool` / `AerodromeSlipstreamPool` 模块保持不动**，不要改动其行为或数据结构。

本阶段**只做 `amms-rs` 库内建模与测试**；下游 `dex-arbitrage` 的 poolindex 索引、`aave-liquidation` 消费端接入不在本次范围内（由后续任务单独完成）。

---

## 1. 背景

- 我们生产环境在 Ethereum 上运行 Aave V3 清算系统，报价/路径计算依赖 `amms-rs` 的本地池子状态与 `simulate_swap`。
- Aerodrome 与 Velodrome 已合并为 **Aero**，由 Dromos Labs 开发。新版协议 **MetaDEX03** 于 **2026-10-21** 上线，并已部署到 Ethereum、Base、Arbitrum、OP、Ink 等多条链。
- 旧版 `amms-rs` 中的 `AerodromeV2Pool` 与 `AerodromeSlipstreamPool` 是针对 Base 旧合约建模的，**不能直接读取/模拟新版本池子**：factory 地址、fee 机制、pool 合约、hook/MEV tax 等都发生了变化。
- 生产上 Aave 清算竞争者的路由已大量使用新版 Aero 池子，我们当前无法识别/正确报价，因此需要补齐这两个模块。

---

## 2. 已核实的链上事实（Ethereum 主网）

版本数据来自官方仓库 `VERSIONS`：池子部署版本 **1.1.0**，首次分发 **2026-10-21**。
（`metadex-public` 的 1.2.0 仅新增 Relay 相关部署，**没有新的池子 factory**，无需关心。）

### 2.1 Ethereum 部署地址

| 组件 | 地址 | 备注 |
|---|---|---|
| Basic StablePoolFactory | `0x78589E876edcEbdce72ee3436ab3c9AD3a7cEF2D` | 约 2 个池 |
| Basic VolatilePoolFactory | `0x8E6a9FCd1d638CC760Ffba397605Fe3355dE76D2` | 约 13 个池 |
| Basic StablePoolImplementation | `0xf525988f88B7D8b64631D86070FEC5BFDc50C174` | |
| Basic VolatilePoolImplementation | `0x0526cF035C1156b5C598b0d3c2445e38af2e8bDE` | |
| Slipstream CLFactory | `0xF4Fd2E6c5B60c5b365cd1B96DD6245E6D60414c2` | 约 150 个池 |
| Slipstream CLPoolImplementation | `0x1642634C8CB1C9f1B84c9a1a08534F8c3F4E89f8` | 与 Base 实现字节码 hash 一致 |

### 2.2 重要差异

- **Basic 池子拆成了两个独立 factory**（Stable / Volatile），不是旧版那样一个 factory + `stable` 标志位。发现池子时必须同时支持两个 factory，或以配置形式传入。
- **Ethereum 的 Basic factory `mevTaxModule` 为零地址**（未启用 MEV tax）；**Base 已配置非零 MEV tax module**。
- 旧 `AerodromeV2Pool` 的 fee 分母为 `10000`；新合约的费率精度 / 分母**必须从新合约源码确认**，不要直接照搬。
- 旧 `AerodromeSlipstreamPool` 的 `factory.tickSpacingToFee` / `DynamicSwapFeeModule` 结构需要与新版 Slipstream 合约逐项比对后再决定复用程度。

---

## 3. 官方资料（实现前必须先读）

### 3.1 合约源码（权威，最终以源码为准）
- Basic Pools：https://github.com/dromos-labs/metadex-public （`V3/` 目录）
- Slipstream V3：https://github.com/dromos-labs/metadex-slipstream-public （`contracts/` 目录）
- 审计报告目录：`metadex-public/audits/reports/`
  - `ChainSecurityApplicationLayer.pdf` —— Basic Pools / fee modules / gauge / rewards / Metarouter
  - `ChainSecurityApplicationLayerSlipstream.pdf` —— Slipstream（2026-08-29），明确说明是 Uniswap V3 fork，增加 per-tick staked liquidity / gauge，可插拔 hook 设置 swap fee
  - `SherlockContest.pdf` —— 包含 MEV tax 精度、动态费用 TWAP、`SwapHookLib.afterSwap` gauge fee 等行为细节，非常有参考价值
  - `audit.md` —— 官方“已知接受行为”

### 3.2 协议文档
- Aero Docs 总入口：https://app.aero.xyz/docs/
- Basic Pools：https://app.aero.xyz/docs/features/basic-pools/
- Slipstream：https://app.aero.xyz/docs/features/slipstream/
- Trading（**费率规则必读**）：https://app.aero.xyz/docs/products/trading/
- Liquidity：https://app.aero.xyz/docs/products/liquidity/
- 审计/合约地址：https://app.aero.xyz/docs/security/
- Dromos 发布博文：https://blog.dromos.xyz/introducing-metadex03 （偏规划性描述，最终以实现合约和审计为准）

### 3.3 已确认的协议规则摘要（仍需对照源码逐条核实实现）

**Basic Pools**
- 两条曲线：
  - Volatile：`x * y = k`
  - Stable：`x³y + x*y³ = k`
- 手续费为**静态**费率，由 fee module 按池设置（不是随 tick 波动）。
- 交易费在**输入侧**扣除。
- 高 priority fee 交易可能被额外收取 MEV Capture / MEV tax（Ethereum Basic 当前为 0）。
- Stable / Volatile 使用不同的 implementation 和 factory。

**Slipstream V3**
- 集中流动性：tick / range，`x * y = L²`，LP 头寸 ERC-721。
- 动态费率：`dynamic_fee = min(base_fee + volatility_fee, fee_cap)`，其中波动率分量与当前 tick 相对 TWAP tick 的偏离有关。
- **同一区块内第一笔 swap 确定该区块费率，同区块后续交易共享该费率**（按源码确认）。
- 交易费在**输入侧**扣除。
- MEV capture / MEV tax 单独叠加。
- 存在可插拔 fee hook / gauge 相关逻辑（`SwapHookLib.afterSwap` 等）。
- 有 `observe` / observations（TWAP）数据结构。
- 旧版 Slipstream 模块已有的 `ObservationsCache`、`DynamicFeeConfig`、`compute_fee` 思路可参考，但必须按新合约重新核对公式、常量、精度和调用顺序。

---

## 4. 代码库现状（可直接参考/复用的本地实现）

| 文件/目录 | 用途 |
|---|---|
| `src/amms/aerodrome_v2/pool.rs` | 旧 Basic 池子建模：Stable/Volatile 同一结构体 + `stable: bool`；stable 的 Newton 迭代实现、fee 在输入侧扣除；factory `PoolCreated` 解析、批初始化 |
| `src/amms/aerodrome_slipstream/pool.rs` | 旧 Slipstream 建模：CL tick/bitmap/liquidity、`ObservationsCache`、`DynamicFeeConfig`、`compute_fee`、`compute_twap_tick`、batch slot0/tick/fee-config 读取、drift probe |
| `src/amms/uniswap_v3/mod.rs` | 共享 V3 tick 数学、`tick_to_word`、tick bitmap 批处理 ABI 等 |
| `src/amms/pancake_v2/mod.rs` | V2-style 固定费率池实现参考 |
| `src/core/amm.rs`、`src/dispatch/amm.rs` | `AutomatedMarketMaker` trait 定义（core）、`amm!` 宏生成的 `AMM`/`Variant` 枚举（dispatch） |
| `src/dispatch/factory.rs` | `AutomatedMarketMakerFactory`、`DiscoverySync`、`Variant::init_batch` / `sync_all_pools` 匹配分支 |
| `src/core/abi/` + `contracts/src/` + `build.rs` | 批初始化 Solidity 合约与 ABI 生成流程（新增 batch 合约需加入 `build.rs` 的 `TARGET_CONTRACTS`） |
| `src/state_space/maintenance.rs` | 周期 drift probe 的 `ClProbeSnapshot` / `V2LikeProbeSnapshot`、`DriftProbeKind`、`Variant` 分支 |
| `src/state_space/mod.rs`、`sync_services.rs`、`filters/value.rs` | 按 `AMM::XxxPool` / `Variant::XxxPool` 分发的状态同步、探针、估值分支 |

> **必读**：`docs/dynamic_state_sync_principles.md` 规定了本库状态同步的主线设计原则（实时事件 vs 异步快照、快照锚定块、字段级水位、累积量 rebase、`last_synced_block` 只做幂等/回卷水位不做新鲜度判断）。新增协议必须遵守 `AGENTS.md` 的接入 checklist 与四条硬性约定。

---

## 5. 需求与交付物

### 5.1 新增模块

在 `src/amms/` 下新增：

```
src/amms/metadex_basic/        # 或按仓库命名习惯命名，需在 amms/mod.rs 导出
  mod.rs
  factory.rs
  pool.rs
  tests（可选独立文件）

src/amms/metadex_slipstream_v3/
  mod.rs
  factory.rs
  pool.rs
  tests
```

并在 `src/dispatch/amm.rs` 的 `amm!` 宏列表中注册两个新类型，确保 `AMM` 枚举与 `Variant` 自动生成对应分支。
（命名建议：`MetadexBasicPool`、`MetadexSlipstreamV3Pool`、`MetadexBasicFactory`、`MetadexSlipstreamV3Factory`；如仓库有更贴合的命名规范可按规范调整，但需在 PR/说明中写清。）

### 5.2 `AutomatedMarketMaker` trait 实现（每个新池子）

必须实现/覆盖（以 `src/core/amm.rs` 当前 trait 为准）：

- `address()`、`tokens()`、`decimals()`
- `sync_events()`、`sync(&mut self, log)`（含 `SyncAction` 的 `None/AsyncUpdate/Resync` 语义）
- `simulate_swap` / `simulate_swap_mut` / `simulate_swap_exact_out`
- `calculate_price`、`spot_price`（可复用默认实现）
- `has_sufficient_liquidity`
- `last_synced_block` / `set_last_synced_block`（**必须单调不回退**：`max`）
- `supported_chains()`（按实际部署链配置，至少含 Ethereum `1` 与 Base `8453`；如其它链已部署可一并列出）
- 该协议与状态空间交互所需的 snapshot / resync / probe 支持（参考旧模块实现方式）

### 5.3 Factory 与发现能力

- `AutomatedMarketMakerFactory` + `DiscoverySync` 实现：
  - 从 `PoolCreated`（或新合约实际事件）解析池地址、token0/token1、pool 类型/fee 等；
  - `discover`：按 factory 的创建区块到 `to_block` 拉取创建日志；
  - `sync`：批量初始化已发现池子的完整状态（slot0/reserves/ticks/tick_bitmap/liquidity/fee 配置等）。
- **Basic**：同时支持 Stable 与 Volatile 两个 factory（通过配置/参数区分，或在 factory 配置里提供两个地址并在 discover 中分别处理）。
- **Slipstream**：支持 CLFactory 池子发现与批量初始化。
- `Variant::init_batch`、`Variant::sync_all_pools`、`state_space` 中所有按 `AMM::...` / `Variant::...` 枚举分发的 match 分支必须补齐（编译期会强制检查，注意 `maintenance.rs` 的探针分类与 `filters/value.rs` 的池子类型分类）。

### 5.4 状态初始化与同步（精确性要求）

- 使用链上批量读取（参考 `contracts/src` + `build.rs` 的 batch-request 模式）完成冷启动/全量 resync，避免逐池 N 次 RPC。
- 事件驱动增量更新：
  - 必须覆盖所有会改变 swap 结果的状态事件（swap、mint/burn、sync/flash、fee 配置变更、gauge/staked liquidity 相关事件、observation 写入等，按新合约实际事件核对）。
  - 注意 `docs/dynamic_state_sync_principles.md` 的“实时事件 vs 异步快照”合并语义与字段水位，禁止块级水位当新鲜度判断。
- 周期 drift probe / maintenance：为新类型接入既有探针框架，保证本地状态与链上不漂移；探针需能发现 fee 参数、流动性、tick 等变化。

### 5.5 数值计算正确性

- **所有公式必须逐行对照新合约 Solidity 实现**，包括：
  - 手续费扣除位置（输入侧）、分母/精度、取整方向；
  - Stable 曲线的 `_k`、Newton 迭代、`get_y` 收敛与边界；
  - Slipstream 的 tick 穿越、liquidity_net、tick bitmap、sqrtPriceX96 限价、amountSpecified 正负（exact in/out）；
  - 动态费率的计算顺序：base fee → 区块首笔费率锁定 → 波动率分量 → fee cap → discount → MEV tax 叠加（以源码/审计为准）；
  - exact-out 的输入反推与向上取整。
- 手续费 / MEV tax / discount 等若与调用者（tx.origin / priority fee）相关，需明确说明本地模拟采用的规范口径（本库既有做法：以池级 canonical fee 模拟，不建模 caller-specific discount），并保证链上普通 swap 场景下误差最小。
- 参考 `uniswap_v3_math` 及旧模块中已通过零偏差验证的实现，但**不得假设新合约与旧合约完全一致**。

### 5.6 测试要求

- 每个模块至少包含：
  1. 视图/初始化测试：对新部署 factory 的池子批量初始化，字段与链上 `eth_call` 一致；
  2. swap 模拟一致性测试：用链上真实 swap 交易（或 fork 状态下的 `eth_call` 对照）验证 `simulate_swap` / `simulate_swap_mut` / exact-out 输出一致；
  3. 事件回放测试：构造/回放真实日志，验证 `sync` 后状态等于链上状态；
  4. 边界测试：零流动性、未初始化 tick、极端价格、零输入、超限、不同 decimals 的 Stable 池；
  5. 旧模块回归不受影响（至少保证编译与旧模块既有测试通过）。
- 测试应可离线运行（fixture/录制数据）或有明确 RPC 环境变量开关；优先定向测试 `cargo test --lib metadex_...`。

---

## 6. 动手前必须从新合约源码确认的清单（不要凭旧模块臆测）

1. Basic 新合约的费率分母、fee 取值方式（factory/pool/feeModule 哪个函数）、`getAmountOut` 精确顺序与取整。
2. Basic 新 `PoolCreated` 事件字段与 `getPool`/`allPools` 等查询接口；Stable 与 Volatile factory 的 ABI 是否一致。
3. Basic 的 MEV tax 计算逻辑及其在 Ethereum（`mevTaxModule == 0`）上的短路行为；是否影响 `getAmountOut` 视图与 swap 模拟。
4. Slipstream 新 `slot0` / `liquidity` / `ticks` / `tickBitmap` / `observations` 的返回结构与旧版差异。
5. Slipstream 动态费率公式、常量（`SCALING_PRECISION`、`secondsAgo`、`feeCap`、`initialFee` 等）、区块首笔 locking 逻辑、gauge/hook 对 fee 的影响是否在 swap 路径内。
6. 新合约的 tick spacing / fee tier 初始化映射、`tickSpacingToFee` 是否仍存在。
7. 事件签名全集（Swap/Mint/Burn/Flash/Sync/Initialize/SetFee/…）以及哪些字段是增量同步必需。
8. MEV tax 在 Base 等非零链上是否需要建模，以及对本阶段 Ethereum 主网模拟的影响（如仅 Ethereum 需要，可先实现 0 行为并留出字段与接口）。

---

## 7. 约束与非目标

- **不修改** `AerodromeV2Pool`、`AerodromeSlipstreamPool` 的既有行为和序列化结构（避免破坏生产环境已缓存的池子快照）。
- 不新增不必要的重型依赖；沿用仓库现有 `alloy`、`uniswap_v3_math`、`rug`、`rayon` 等。
- 不实现下游 `poolindex` 索引与 `aave-liquidation` 接入。
- 不提交/推送 git，除非明确要求。
- 注意本仓库主消费方 `dex-arbitrage` 通过 `Cargo.lock` 锁定版本；改动 `amms` 后由消费方 `cargo update -p amms`（不在本次任务内执行）。
- 遵守本库硬性约定：`last_synced_block` 只增不减；快照锚定块与字段水位；RPC 不在 state 写锁内执行；新协议过 principles 文档 §7 接入 checklist。

---

## 8. 验收标准（Definition of Done）

- [ ] `MetadexBasicPool` 与 `MetadexSlipstreamV3Pool` 均已注册进 `AMM` / `Variant`，`cargo check` 通过。
- [ ] 两个新 factory 均支持 `discover` + `sync`，Ethereum 上可批量初始化对应池子（Basic 含 Stable/Volatile 两个 factory；Slipstream 含 CLFactory）。
- [ ] 池子状态（reserves/sqrtPrice/liquidity/tick/ticks/bitmap/fee 配置）与链上视图一致。
- [ ] 事件增量同步正确，周期 drift probe / resync / maintenance 分支已接入。
- [ ] `simulate_swap` / `simulate_swap_mut` / `simulate_swap_exact_out` 对链上真实交易结果零偏差（或给出可解释的仅限 caller-specific 项）。
- [ ] 新增定向测试覆盖初始化、swap 一致性、事件回放、边界场景；旧模块测试不回归。
- [ ] 实现说明中明确列出第 6 节各核对项的结论（公式、常量、事件、与旧模块的差异点）。
