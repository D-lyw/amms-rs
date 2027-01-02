# MetaDEX03（Basic / Slipstream V3）建模结论与实现口径

> 日期：2026-12-19
> 对应需求：`docs/metadex03/2026-12-02_metadex03_basic_slipstream_v3_requirements.md`
> 参考源码（本地）：`.metadex-public/`、`.metadex-slipstream-public/`
> 状态：Basic 与 Slipstream V3 均已实现并通过链上对拍

---

## 0. 已确认的范围决定

1. `discover` **不实现**（可为空）。池子由消费方通过批量传入池子数据的方式初始化；不走 amms 内部的工厂发现链。
2. 支持链：MetaDEX03 官方 `deployment-addresses` 已部署的链
   （Ethereum、Base、Arbitrum、Optimism、Ink、Arc、Robinhood）。
   `supported_chains()` 按实际部署链列出。
3. 只同步**本地 swap 模拟计算需要**的池子数据；gauge / stakedLiquidity / rewards /
   unstakedFee / poolTape 等不影响 swap 输出的字段不同步。
4. 动态费率的默认模拟口径：**next-block first-swap**（按当前状态重算 first-swap 动态费）。
   `blockFee`（同块首笔锁定费率）的精确回放本阶段**不做**，字段/接口预留（见 §2.3）。
5. 旧 `AerodromeV2Pool`、`AerodromeSlipstreamPool` 保持不动。

---

## 1. Basic 池（新版本）

### 1.1 合约事实

- 两个独立 factory：StablePoolFactory / VolatilePoolFactory；
  构造函数默认费 `DEFAULT_FEE` = 5 bps（Stable）/ 30 bps（Volatile）。
- 费率分母：`_MAX_BPS = 10_000`（bps），不是 pips。
- 实际基费：`PoolFactory.getBaseFee(pool, caller, ...)`：
  - 调用 `feeModule.getFee(...)`，对当前部署即 `CustomFeeModule`：
    - `customFee[pool] == ZERO_FEE_INDICATOR(420)` → 返回 `0`（即 0 费）
    - `customFee[pool] != 0` → 返回该 customFee
    - 否则 `getFee` revert → factory 回退 `defaultFee`
  - `getFee` 失败/超 `MAX_BASE_FEE`（1000 bps）时也回退 `defaultFee`
  - `CustomFeeModule` 忽略 caller / amount / reserves（当前是**静态**费）
- 实际总费：`PoolFactory.getFee(pool, msg.sender, a0In, a1In, r0, r1)`：
  - 先取 base fee；
  - 若 `mevTaxModule == 0` → `(fee, 0, false)`；
  - 否则调 `IMevTaxModule.getMevTax()`，成功返回 `(dataTax, dataToxic)`（**pips**，1e6）：
    - `mevFee = min(ceil(dataTax / 100), MAX_FEE - fee)`（MAX_FEE = 2000 bps = 20%）
    - `fee += mevFee`，`toxic = dataToxic == 1`
  - **总费率含 MEV tax**；`_mevFee` 单独只为 tape 统计。
- 实际 `swap()`：
  - `amountIn` 从余额差计算（FoT 后池子实收值）；
  - `feeAmount = amountIn * totalFee / 10000`，从池子转出到 `poolFees`；
  - 用扣费后的池子余额做 `_k` 校验并更新 reserves；
  - 发出 `Sync(reserve0, reserve1)`（每次 `_update` 都发，包括 mint/burn/sync/swap）。
- 视图口径：
  - `getAmountOut()` / `getAmountOut(amountIn, tokenIn, r0, r1)` **只扣 base fee**
    （不扣 MEV tax）；
  - `getAmountOutWithTotalFee()` 扣总费；`getAmountInWithTotalFee()` 用
    `exactOutFeeQuoter` 取总费后按
    `amountInAfterFee + mulDiv(fee, amountInAfterFee - 1, 10000 - fee)` 反推。
- 数学：
  - Volatile：`out = netIn * reserveOut / (reserveIn + netIn)`；
  - Stable：`x³y + y³x = k`，`_getAmountOut` 先把 reserves/amount 按
    `1e18 / (10**decimals)` 归一化，再 `_getY`（最多 255 次 Newton 迭代，revert
    `CannotCalculateY`）；
  - `_getAmountIn`：Volatile `mulDiv(reserveIn, amountOut, reserveOut - amountOut, Ceil)`；
    Stable 用 `_getY(reserveOut - amountOut, k, reserveIn)` 后 `ceilDiv`。
  - **必须用 512 位 `Math.mulDiv` 语义**；不能沿用旧 Rust 稳定池实现里的
    “overflow 时返回近似值”兜底（合约没有该逻辑）。
  - 旧 Rust 稳定池 `get_amount_in_stable` 是 binary search，旧合约/新合约现在都有
    直接 `_getAmountIn`，新模块用直接公式。
- 其他接口差异：
  - `metadata()` 新返回 `(dec0, dec1, r0, r1, t0, t1)`，其中 `dec0/dec1` 是
    **10**decimals 精度值**，不是 decimals 计数；旧 batch 合约（7 项）不能复用；
  - `reserve0/reserve1` 是 `uint256`（旧 Rust 模块用 u128 存储）；
  - `POOL_TYPE` = `bytes32("V2_STABLE")` / `bytes32("V2_VOLATILE")`；
  - `PoolCreated` 新签名为
    `PoolCreated(address indexed token0, address indexed token1, address pool, uint256)`，
    第 4 个参数不再是旧版的 `bool stable`，**事件签名已变**；
  - `tokens()` 返回 `(address, address)`；`getK()` 等。

### 1.2 事件（与本地模拟相关）

| 事件 | 来源 | 用途 |
|---|---|---|
| `Sync(uint256,uint256)` | pool | 更新 reserves（swap/mint/burn/sync 都会发） |
| `Swap(...)` | pool | 可选；reserve 以 Sync 为准 |
| `SetCustomFee(address indexed pool, uint256 indexed fee)` | CustomFeeModule | 更新单池 base fee（注意 fee 是 indexed） |
| `SetDefaultFee(uint256)` | factory | 全局默认费变更 |
| `SetFeeModule(address indexed,uint32)` | factory | 更换 fee module |
| `SetMevTaxModule(address indexed,uint32)` | factory | 启用/更换/关闭 MEV tax module |
| `SetPauseState(bool indexed)` | factory | 暂停/恢复 |
| `SetExactOutFeeQuoter(address indexed)` | factory | exact-out 费率来源变更 |
| `MultiplierSet/MinThresholdSet/BaseFeeFactorSet` | PriorityFeeMevTaxModule | MEV 参数（若建模上下文） |

> feeModule / factory / mevTaxModule 地址不在 StateSpace 的 pool key 里；
> 若走事件驱动更新，需要在 `StateSpace::sync` 增加路由，并在
> `build_query_chunks` 把这些地址加入查询地址集。

### 1.3 本地模拟口径（Basic）

- `simulate_swap` / `simulate_swap_mut`：
  - 输入 `amount_in` 视为**名义**金额；先按池过滤 `fot_input_net_for` 得到池子实收；
  - 按当前**每池 base fee** 扣输入费：`math_in = net_in - floor(net_in*fee/10000)`；
  - 调用曲线 math 得到 gross out；输出按 `fot_net_for` 给到手 net；
  - `simulate_swap_mut`：reserve_in += `math_in`，reserve_out -= gross out；
  - **不扣 MEV tax**（canonical 口径 = priority fee 0；当前 Ethereum/Base 实际配置下 tax 也为 0）。
- `simulate_swap_exact_out`：
  - 先把目标 net out 按 `fot_gross_up_for` 还原成 gross out；
  - 用新合约直接 `_getAmountIn` 得到 math_in（扣费后）；
  - 用合约同式 gross-up 输入：`net_in = math_in + mulDiv(fee, math_in - 1, 10000 - fee)`；
  - 最后按 `fot_input_gross_up_for` 得到用户需支付的名义输入。
- `paused == true` 时本地不应给出可成交报价（文档可后续加检查）。
- `fee` 字段只存 base fee；MEV tax 的模块参数如需保留，作为可选的模拟上下文扩展，
  不进入热路径默认值。

### 1.4 实查配置（2026-12-19）

- Ethereum：Stable factory 2 池 / Volatile factory 13 池；defaultFee=5/30 bps；
  `mevTaxModule = 0`；fee module = CustomFeeModule。
- Base：Stable 30 / Volatile 340；defaultFee=5/30；`mevTaxModule = 0`
  （官方 `pools-base.json` 曾列非零 module，但链上当前已为 0）。
- Ethereum/Base 的 custom fee 分布已核对：绝大多数为 0（回退 default），
  个别池有 1 bps、2700 bps 等 customFee。

### 1.5 Basic 模块实现结果（已完成）

- 模块：`src/amms/metadex_basic/{mod.rs,pool.rs}`，导出 `MetadexBasicPool`。
- 批量初始化合约：`contracts/src/MetadexBasic/GetMetadexBasicPoolDataBatchRequest.sol`
  （ABI 入 `src/amms/abi/`，并加入 `build.rs` `TARGET_CONTRACTS`）。
  读取 token0/token1、reserves、token decimals、factory、POOL_TYPE、base fee、
  default fee、custom fee、fee module、mevTax module（及参数）、paused。
- 注册：`amms/mod.rs`、`amm.rs` 的 `amm!` 宏、`factory.rs` 的
  `Variant::init_batch` / `sync_all_pools`、`state_space/filters/value.rs`、
  `state_space/maintenance.rs` 的 drift probe、`state_space/mod.rs` 的事件路由与
  query chunks 地址注册。
- **未实现 `discover`/工厂发现**：按用户要求，消费方批量传入池子地址后走
  `Variant::init_batch`。
- 状态同步事件：`Sync`、`SetCustomFee`、`SetDefaultFee`、`SetFeeModule`、
  `SetMevTaxModule`、`SetPauseState`、`SetExactOutFeeQuoter`、MEV 模块参数事件。
  非池地址事件通过 `StateSpace::resolve_metadex_basic_targets` 路由。
- 费率：`fee` 存 base fee（bps，1e4 分母）；`total_fee_bps(tx_gasprice, basefee)`
  可按 `PriorityFeeMevTaxModule` 计算含 MEV 的总费率，默认模拟仍用 base fee。
- 数学：Volatile 常数乘积 + Stable `x³y+y³x`（512 位 mulDiv、直接 `_getAmountIn`）；
  FoT 输入/输出按池过滤；`simulate_swap_mut` 按链上净输入（扣费后）更新 reserves。
- 测试：
  - `tests/metadex_basic.rs`：Ethereum（USDC/stei stable、DAI/SHIB volatile）与
    Base（stable、volatile）上的 `simulate_swap` / `simulate_swap_exact_out`
    对 `getAmountOutWithTotalFee` / `getAmountInWithTotalFee` 逐位一致
    （最近验证块：Ethereum 26663887、Base 72433166；由
    `ETHEREUM_PROVIDER` / `BASE_PROVIDER` 控制，未设置时跳过）。
  - `cargo test --lib metadex_basic`：数学、事件回放、fee 事件、暂停、零输入/超限边界、reserve 更新、MEV 公式、模块切换 Resync、路由测试 11 项通过。
  - `supported_chains()`：1, 10, 42161, 8453, 57073, 4663, 5042, 5042002。

---

## 2. Slipstream V3 池（新版本）

### 2.1 合约事实

- CLPool 仍是 Uniswap V3 风格的 `slot0` / `liquidity` / `ticks` / `tickBitmap` /
  `observations`；但：
  - `Tick.Info` 新增 `stakedLiquidityNet`、`rewardGrowthOutsideX128` 等字段
    （报价只需 `liquidityGross`、`liquidityNet`、`initialized`）；
  - 新增 `stakedLiquidity`、`gaugeFees`、`rewardGrowthGlobalX128`、`rollover`、
    `lastUpdated`、`secondsPerStakedLiquidityCumulativeX128` 等 gauge/奖励字段；
    **不影响 swap 输出，不需要同步**；
  - `slot0` 仍为 6 字段；
  - `Swap` 事件签名与旧版一致。
- `CLPool.fee()` 不再直接读 `fee` 存储，而是调用当前 swap hook 的
  `getBeforeSwapFee`（caller = msg.sender）。
- `CLFactory`：
  - `defaultSwapHook`、`getPoolSwapHook(pool)`、`poolSwapHook`；
  - `tickSpacingToFee` 映射（当前 Ethereum：1→100、10→500、50→3000、100→10000、
    150→15000、200→20000、250→25000；**与旧版不同**）；
  - 事件：`DefaultSwapHookChanged`、`PoolSwapHookChanged`、`DiscountRegistryChanged`、
    `TickSpacingEnabled` 等。
- 当前所有池子使用的 hook = `0xC0ed888AfE87ed1AcF01D9f19bB850159e3ce434`
  （`DynamicSwapFeeHook`），Ethereum/Base 相同地址；Arbitrum 有
  `ArbDynamicSwapFeeHook`（`_blockNumber()` 用 `arbBlockNumber()`）。

### 2.2 动态费率完整流程（重要）

**每池配置** `dynamicFeeConfig[pool]`：`baseFee`、`feeCap`、`scalingFactor`、
`initialFeeEnabled`、`initialFee`。
**全局**：`defaultScalingFactor`、`defaultFeeCap`、`secondsAgo`、`mevTaxModule`。

first swap in block（`blockFee[pool][block] == 0`）：

1. `scalingFactor == 0` → 用全局默认 `defaultScalingFactor` 和 `defaultFeeCap`。
2. `baseFee == ZERO_FEE_INDICATOR(0xffffff)` → 返回 `tickSpacingToFee`（first swap 与
   blockFee 都用该值），**不再走动态费/initialFee**。
3. `baseFee == 0` → baseFee 取 `tickSpacingToFee(tickSpacing)`。
4. `dynamicFee = abs(currentTick - TWAPTick(secondsAgo)) * scalingFactor / 1e6`
   - TWAP 用 `observe([secondsAgo, 0])`；
   - `_getDynamicFee` 先用最早 observation 时间戳检查
     `secondsAgo <= block.timestamp - oldestTs`，不满足则 dynamicFee = 0；
   - tickCumulative 为负且有余数时，TWAP 商向负无穷减 1。
5. `rawFee = min(baseFee + dynamicFee, feeCap)`，写入 `blockFee[pool][block]`。
6. 本笔实际费率：
   - 若 `initialFeeEnabled`：本块第一笔 tx 内所有 swap 用 initialFee
     （`initialFee == 0` → baseFee；`== ZERO_FEE_INDICATOR` → tickSpacingToFee；
     其他 → initialFee；**绕过 feeCap 与 discount**）；
   - 否则：`applyDiscount(rawFee)`。
7. 后续 swap（同块已有 blockFee）：
   - 若还在 first tx 且 initialFeeEnabled → 用 transient 的 initialFee；
   - 否则 `applyDiscount(blockFee)`。
8. 所有 swap 另加 `mevTax`（pips，`getMevTax()`，由 `tx.gasprice` 和
   `block.basefee` 算），最后由 `SwapHookLib` 把总费率 cap 在 `100000 pips (10%)`。
9. discount：`DiscountRegistry.getDiscount(pool, caller)`，先 caller 专属再 tx.origin，
   最高 80%，乘在 raw fee / blockFee 上（MEV 不参与 discount）；initialFee 不参与
   discount。

> 结论：**动态费是当前真实生效的复杂点；MEV tax 目前在 Ethereum（module=0）与
> Base（module 存在但参数全 0）下数值为 0，toxic 只影响 tape 统计，不影响报价。**

### 2.3 关于 blockFee / 同块精确回放（本阶段口径）

- 默认采用 **next-block first-swap**：每次模拟按当前 tick/observations/config 重算
  first-swap 费率，不读取 `blockFee`。
- `blockFee` 只影响“同一个块内该池已经发生过 swap 后的后续 swap 费率”。
  若要做精确回放，需要新增每池 `block_fee` + `block_fee_block`，在第一次看到该块
  Swap 时获取/重算该块 raw fee，并在模拟时区分同块/下一块。
- 完整交易级精确还需 initialFee（当前全部关闭）、discount（caller/tx.origin）、
  MEV tax（gasPrice/baseFee），这些属于交易上下文，需要扩展模拟接口上下文。
- **本阶段不做 blockFee 精确回放**，只保留扩展点。

### 2.4 实查配置（2026-12-19）

| 项 | Ethereum | Base |
|---|---|---|
| CL 池数 / liquidity>0 | 150 / 89 | 836 / 516 |
| 非零 scalingFactor 的活跃池 | 21 | 143 |
| hook defaultScalingFactor | 0 | 0 |
| hook secondsAgo | 600 | 120 |
| hook mevTaxModule | 0 | 非零，但 multiplier/minThreshold/baseFeeFactor 全 0 → 实际 tax 0 |
| initialFeeEnabled | 全部 false | 全部 false |
| 当前块 blockFee 非零的活跃池 | 3 | 2 |

### 2.5 Slipstream V3 实现结果（已完成）

- 模块：`src/amms/metadex_slipstream_v3/{mod.rs,pool.rs}`，导出
  `MetadexSlipstreamV3Pool`。
- **Swap 数学复用**：新模块持有旧 `AerodromeSlipstreamPool`（不动旧模块）作为
  V3 swap/tick 数学内核；新模块只维护新一代协议差异：
  - `slot0` / `liquidity` / `tickSpacing` / `tickBitmap` / `ticks`
  - 新 hook 的 per-pool `DynamicFeeConfig`、全局 defaults、`secondsAgo`
  - observation/Ring 缓存（用于 TWAP）及 `cardinalityNext` 增长语义
  - MEV tax module 地址/参数（当前仅保存，默认不参与 canonical fee）
- 批量合约：
  - `contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolDataBatchRequest.sol`
    （static meta + slot0 + tickSpacingToFee + hook config；为绕过 alloy 24 字段
    tuple 限制，返回结构使用 `Slot0Data` / `FeeConfigData` 嵌套结构）
  - `contracts/src/MetadexSlipstreamV3/GetMetadexSlipstreamV3PoolTickDataBatchRequest.sol`
    （新 10 字段 `Tick.Info` 中只取 `liquidityGross/liquidityNet/initialized`）
  - 复用旧 `GetUniswapV3PoolTickBitmapBatchRequest` 与 Multicall3 observations 读取。
- **费率口径**：默认 next-block first-swap；在 init 及每次 Swap/Mint/Burn/配置事件
  后重算 canonical first-swap fee 并写入 inner.fee。实现了：
  - `baseFee==ZERO_FEE_INDICATOR(0xFFFFFF)` / `baseFee==0` 回退 tickSpacingToFee
  - `scalingFactor==0` 时用全局 default scaling/feeCap
  - `abs(currentTick - TWAP)*scaling/1e6` 动态费；`secondsAgo` 最早 observation 时间戳守卫
  - 负数 tickCumulative 的向负无穷取整
  - `initialFeeEnabled` 的 initial fee 分支
  - 不实现 blockFee 同块锁定、caller discount、tx priority-fee MEV（按约定）
- 事件：Pool `Swap/Mint/Burn/IncreaseObservationCardinalityNext`；hook
  per-pool `CustomFeeSet/FeeCapSet/ScalingFactorSet/DynamicFeeReset/InitialFeeSet/
  InitialFeeDisabled`；hook 全局 `DefaultScalingFactorSet/DefaultFeeCapSet/
  SecondsAgoSet/MevTaxModuleSet`；CLFactory `DefaultSwapHookChanged/
  PoolSwapHookChanged`。非池事件由
  `StateSpace::resolve_metadex_slipstream_v3_targets` 路由，hook/factory 地址注册进
  query chunks。
- 未知 hook：批量合约无法解析 `dynamicFeeConfig`/全局配置时
  `fee_model_supported=false`，init 时过滤，模拟直接返回错误（fail-closed）。
- 漂移探针：`StateSpace::maintenance` 新增 `DriftProbeKind::MetadexSlipstreamV3`，
  用批量合约对比 `sqrtPrice/tick/liquidity + fee 配置 + hook`；不一致入队 Resync。
- 测试：
  - `tests/metadex_slipstream_v3.rs`（RPC-gated）：
    - Ethereum `0x1409...`（USDC/WETH 0.01% 动态费池）与 Base `0x03bf...` 池：
      本地 next-block fee == hook `getBeforeSwapFee`，且 `simulate_swap` /
      `simulate_swap_exact_out` 在 1/10/100 个 token 三种金额上与
      Metaquoter `quoteExactInputSingleV3` / `quoteExactOutputSingleV3` 一致。
    - 最近验证块：Ethereum 26663891、Base 72433428。
    - 多池批量初始化（Ethereum 2 池）通过。
  - `cargo test --lib metadex`：23 项通过（Basic 11、Slipstream 9、事件路由 3），其中
    Slipstream 覆盖 TWAP fee 公式、baseFee 回退/initialFee 分支、区块时间 fee 刷新、
    cardinality 增长、Swap/Mint/Burn 事件与 observation 写、factory hook 变更 Resync、
    unsupported hook 拒绝报价。
  - state_space 路由测试覆盖 hook/factory 事件。

### 2.6 真实 swap 事件对拍与长时间漂移验证（2026-12-20 补强）

- 新增公共 API：`MetadexSlipstreamV3Pool::refresh_first_swap_fee(block_timestamp)`（手工/测试辅助）。
- 后续生产化：`StateSpace` 区块头任务把最新 `header.timestamp` 写入新 Slipstream 池；
  `simulate_swap` 按需计算 fee，并通过旧 V3 数学的显式 fee 入口传入，消费方仍只需调用
  `simulate_swap`；不需要每个块逐池重算 fee 或 COW。旧 `AerodromeSlipstreamPool` 的既有
  trait 行为不变，仅新增显式 fee 参数入口。
  dynamic fee 的 TWAP 目标随区块时间移动，事件只能把 fee 重算到事件所在块；
  时间静默变化不属于事件，需要区块头/报价前显式刷新。详见
  `docs/metadex03/2026-12-20_metadex03_sync_audit_and_drift_tests.md`。
- 修复 observation 初始化截断：原来只拉最近 1500 个 observation；
  当 `cardinality > 1500` 时新建/Resync 快照会缺最老槽位，而 `secondsAgo`
  可治理到 `uint16::MAX`。现在按 `cardinality` 拉完整 active ring。
- 真实 swap 对拍（不是 view）：
  - `tests/metadex_basic_real_swap.rs`：从 block N-1 快照 + 同块先前 tx 日志重建
    pre-tx 状态，对拍真实 mined `Swap` 的 amountIn/Out 和同笔交易 `Sync` reserves。
  - `tests/metadex_slipstream_v3_real_swap.rs`：首笔块内 swap（无 blockFee 锁定），
    对拍真实 mined swap 的 exact-in / exact-out 结果和 post sqrt/tick/liquidity。
  - 两者均覆盖 Ethereum/Base 共 4 池 × 2 笔。
- 真实日志回放漂移：
  - `tests/metadex_basic_drift.rs`：回放 `Sync` + fee 配置/暂停/MEV 事件，
    周期 reserves/fee/paused checkpoint，最终与 fresh batch init 对比。
  - `tests/metadex_slipstream_v3_drift.rs`：回放 Swap/Mint/Burn/cardinality + hook/factory
    配置事件，周期 probe/直接 slot0 对比，最终与 fresh init 对比 ticks/tickBitmap/
    observations/fee。
  - 两者都支持 `METADEX_DRIFT_BLOCKS` 与 `METADEX_DRIFT_CHECK_INTERVAL`，处理 Resync
    并在同块跳过已由快照覆盖的后续事件。
- 旧 view 对拍扩展：Basic 多池 3 档金额；Slipstream 扩展 tickSpacing 1/10/50/100/200/250。
- 最终结果：
  - Basic drift 10k：Base 24/1 events、Ethereum 4/10 events，checkpoint drift 0；
  - Slipstream drift 10k：Base 7/961 events、Ethereum 119/4048 events，checkpoint drift 0，
    最终 ticks/tickBitmap/observations/fee/config 与 fresh init 一致；
  - Slipstream 真实 swap 测试只选官方 Metarouter 无价格限制路径（外部限价/聚合器
    `sqrtPriceLimitX96` 会截断 swap，本地未参数化价格限制，见审计文档）。

---

## 3. 待定/后续

- Slipstream 是否需要在后续补 blockFee 同块精确回放；
- Basic 的 `paused` 是否在 `simulate_swap` 里直接返回错误；
- MEV tax 是否需要提供 caller/gasPrice 模拟上下文接口；
- 链列表与 chain_id 的最终确认（Arc 的主网/测试网 ID 需要按官方部署确认）。
