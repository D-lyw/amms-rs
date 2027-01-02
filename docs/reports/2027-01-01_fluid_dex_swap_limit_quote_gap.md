# FluidDex 模型缺少链上限额约束：quote 在链上必然 revert（SwapInLimitingAmounts / LiquidityLayerTokenUtilizationCapReached）

日期：2027-01-01
发现场景：dex-aggregator 路由向量回放（`tests/fork_route_execution.rs`，直连 `eth_call` + `stateDiff`）
影响：amms `FluidDexPool` 在超出链上限额的金额上仍返回可执行 quote，聚合器据此选出链上必然 revert 的路由；下游（清算输入缩放）还会被这个失真的 quote 放大成必挂的大额输入。

## 1. 现象

主网块 `26755848`（0x1984308），router `0x7c11dcf8f72e81d6a0ee44c33800641820c125f0`，路由向量：

- 文件：`dex-aggregator/benchmarks/results/comparison_local_20270101/verification_routes.json`，索引 `[48]`
- 名称：`Extreme Mega wstETH -> WETH (100k wstETH)`
- `amountIn`：`3306.007033466898044276 wstETH`
- 步骤（`SwapRoute.steps`，`DexRouter._executeStep` 语义：`amountIn == 0` 表示用 router 该 token 的完整余额）：

```
step0  UniswapV3  pool=0x109830a1aaad605bbf02a9dfa7b0b92ec2fb7daa
       wstETH -> WETH, amountIn=495.901055020034706640 wstETH, extraData=(bool true)
step1  FluidDex   pool=0x0b1a513ee24972daef112bc777a5610d4325c9e7
       wstETH -> WETH, amountIn=0  (= 剩余 2810.105648326654977636 wstETH)
       extraData = abi.encode(bool swap0to1=true, bool isNativeEthInput=false)
```

`DexRouter.swap` 在块 `26755848` 上执行结果：

```
eth_call -> execution reverted
data = 0x2fee3e0e
       000000000000000000000000000000000000000000000000000000000000c743
```

- `0x2fee3e0e` = `FluidDexError(uint256)`（Fluid DEX abstract Error）
- `0xc743` = **51011** = `DexT1__LiquidityLayerTokenUtilizationCapReached`
  （对照 Fluid 官方 `contracts/protocols/dex/errorTypes.sol`：DexT1 错误区间 51001–51999）

即链上在 FluidDex `swapIn` 里因为**流动性层（Liquidity Layer）代币利用率上限**直接拒绝：

- 该池 `token0 = wstETH (0x7f39c581…)`，`token1 = native ETH (0xEeee…)`，swap0to1 = wstETH → WETH；
- 2810.1056 wstETH 的规模使 Liquidity Layer 需要借出/取出超过限额的 token，`swapIn` revert。

## 2. amms 的建模偏差

同一条路由向量里，amms 的模拟给出的输出与链上不一致：

| 项目 | 数值 |
|---|---|
| 生成时记录的 `expectedAmountOut`（amms 模拟全路由） | `1698.500677186416739386 WETH` |
| step0（UniV3 495.901 wstETH）链上实测输出 | `621.049860832356371235 WETH` |
| 反推 amms 对 step1（FluidDex 2810.1056 wstETH）的模拟输出 | ≈ `1077.450816354060368151 WETH`（≈ **0.3834 WETH/wstETH**） |
| 同块市场价 `wstETH.stEthPerToken()` | `1.2528… WETH/wstETH` |
| 全路由隐含均价 | `0.5138 WETH/wstETH` |

即：amms 认为把剩余 2810 wstETH 全部砸进该 FluidDex 池是可以成交的（均价低于市价约 69%），
而链上这个规模的 swap 根本不会成交（`DexT1__LiquidityLayerTokenUtilizationCapReached`）。
也就是说 **`FluidDexPool::simulate_swap_internal` 对链上限额约束 enforcement 不完整**，
在不可执行金额上仍然返回了 quote（而不是零/错误），聚合器因此把它选进路由。

下游放大效应（供参考）：该场景是清算输入缩放（`downgrade_info.new_input_amount`）模式，
目标输出固定 `1698.5007 WETH`；因为这条失真的 FluidDex 报价（0.51 vs 市价 1.25），
缩放把输入放大到 `3306.007 wstETH`（正常市价只需 ~1372 wstETH），正好压进 Fluid 的限额区，
导致最终路由必 revert。

## 3. 对应 FluidDexT1 链上约束（应建模的两处）

参照 Instadapp `fluid-contracts-public`：

1. `contracts/protocols/dex/poolT1/coreModule/core/main.sol::_swapIn`

   ```solidity
   // limiting amtInAdjusted to be not more than 50% of both (collateral & debt) imaginary
   // tokenIn reserves combined
   if (s_.amtInAdjusted > ((cs_.tokenInImaginaryReserves + ds_.tokenInImaginaryReserves) / 2))
       revert FluidDexError(ErrorTypes.DexT1__SwapInLimitingAmounts); // 51045
   ```

   其中 `cs_`/`ds_` 来自 `_getCollateralReserves(geometricMean, upperRange, lowerRange,
   supplyToken0ExchangePrice, supplyToken1ExchangePrice)` 与 `_getDebtReserves(...)`，
   且仅在 `dexVariables2 & 1`（smart collateral）/ `(dexVariables2 >> 1) & 1`（smart debt）启用时才填充。

2. Liquidity Layer 代币利用率上限：`DexT1__LiquidityLayerTokenUtilizationCapReached = 51011`，
   在 `swapIn` 走 Liquidity Layer `operate`（withdraw / borrow）时抛出；
   约束是 **swap 之后该 token 在 Liquidity Layer 的 utilization ≤ 配置的 utilization limit**。

## 4. 怀疑点（amms 侧，代码位置为当前 `src/amms/fluid_dex/mod.rs`）

以下按可疑程度排列，请作者核对：

1. **简单池分支完全跳过 swap-in 限额检查**
   `simulate_swap_internal` 中 `if !col_pool_enabled && !debt_pool_enabled { ... simulate_swap_simple ... return ... }`
   的提前返回路径只做了 `check_price_boundary`，没有
   `amtInAdjusted > (col_i_in + debt_i_in) / 2` 的检查（该检查只在后面的双池分支里，
   `let limit_amount = (col_i_reserve_in + debt_i_reserve_in) / 2; if amount_to_swap > limit_amount { return Err(ArithmeticError); }`，
   约 1245 行）。如果该池的 `is_smart_collateral_enabled / is_smart_debt_enabled` 同步为 false、
   或 col/debt reserves 有一侧为 0，就会落入简单分支而无任何 swap-in 限额，任何金额都能出 quote。

2. **双池分支的限额检查可能被高估的 imaginary reserves 绕过**
   链上 `cs_/ds_` 依赖 `pex.geometricMean / upperRange / lowerRange / supplyToken*ExchangePrice`，
   如果 amms 计算的 col/debt imaginary reserves 与链上不一致（exchange price 取错、range 未按
   `_calcCenterPrice/_calcRangeShifting` 展开、token1 为 native `0xEeee…` 时的 decimals/缩放差异），
   `(col_i_in + debt_i_in)/2` 就会被算大，导致限额检查失效。本 case 池子 TVL ≈ 78.9M USD，
   而链上 2810 wstETH 就触发限额，建议核对这个池子的 col/debt imaginary reserves 与链上
   `getSwapLimitingAmounts`（或直接对 `swapIn` 做 `eth_call` / trace）对照。

3. **Liquidity Layer utilization cap 未建模**
   amms 对 utilization 只做了一个启发式判断（约 1116–1127 行）：
   `if utilization_limit < 1000 { if utilization > utilization_limit * 10 { return zero } }`，
   读取的是 `decode_liquidity_utilization(exchangePriceToken)`（池内 exchange price 字里打包的
   utilization，`dexVariables2 >> 228 & mask(10)` 为上限）。链上的 51011 是
   **swap 后 Liquidity Layer 该 token 的 utilization 与配置上限比较**，与这里的静态读值语义不同，
   无法捕获 "swap 前合法、swap 后越限" 的情况。本 case 命中 51011 而非 51045，说明这一路径是实际的
   第一道拦截，需要按 Liquidity Layer 的 token 配置（supply/borrow、utilizationLimit）建模。

4. **限额用 `SystemTime::now()` 而非区块时间**
   `get_expanded_limit(self.limits_sync_time, current_time)` 的 `current_time` 取自
   `SystemTime::now()`（约 1200 行附近）。borrowable/withdrawable 限额随时间线性扩张，
   在回放历史区块（本 case：块 26755848，真实时间与生成时间差很多）时会高估限额。
   应使用被模拟区块的 timestamp（`last_synced_block_timestamp` / 调用方传入的 block timestamp）。

5. **超限时的返回值语义**
   `if amount_out_debt > borrowable_1e12 || amount_out_col > withdrawable_1e12 { return Ok(zero()); }`
   以及多处 `return Ok(zero())`：返回 0 输出而不是 `Err`，上层若把 0 当作“无效路径”还好，
   但若参与比例/拆分计算要确保与“不可执行”一致语义。

## 5. 复现（最小步骤）

1. 取 `dex-aggregator/benchmarks/results/comparison_local_20270101/verification_routes.json`
   第 49 条（index 48），`snapshotBlock = 26755848`，router `0x7c11dcf8f72e81d6a0ee44c33800641820c125f0`。
2. 在块 `26755848` 上对 router 发 `eth_call swap(route)`，用 `stateDiff` 把 router 的
   wstETH 余额覆盖为 `amountIn`（`3306.007… wstETH`），其余状态保持主网原状：
   - 链路：`step0` UniV3 成功返回 `621.049860832356371235 WETH`；
   - `step1` FluidDex 池 `0x0b1a513e…` 以 `2810.105648326654977636 wstETH` 调用 `swapIn` →
     revert `FluidDexError(51011)`（`0x2fee3e0e…c743`）。
3. amms 侧对照：同块、同池、同输入下 `FluidDexPool::simulate_swap_internal` 应当返回
   “不可执行”（零或错误），当前返回了 quote（反推 step1 输出 ≈ 1077.45 WETH，均价 0.3834 WETH/wstETH，
   市价 1.2528）。

## 6. 期望行为

- `FluidDexPool` 的 quote 必须与链上 `swapIn` 的可执行域一致：
  - `amtInAdjusted > (col_tokenIn_imag + debt_tokenIn_imag) / 2` → 视为不可执行（对应 51045）；
  - swap 后 Liquidity Layer 该 token utilization 超过配置上限 → 视为不可执行（对应 51011）；
  - 限额随时间扩张用**被模拟区块的 timestamp**，不要用本机墙上时钟。
- 返回“不可执行”时用明确的错误/零值语义，保证聚合器不会把该池选进可执行路由。

## 7. 相关但独立的问题（另见单独文档）

同一次路由回放里另有 4 条路由出现 3~10bps 偏差，根因是 CurveNG TwoCryptoNG `v3.0.0` 池未接入
（amms 按 v2.1.0 公式报价，偏乐观 +35~71bps），与本文 FluidDex 限额问题无关，详见
[`2027-01-01_curve_ng_twocrypto_v3_quote_gap.md`](2027-01-01_curve_ng_twocrypto_v3_quote_gap.md)。
