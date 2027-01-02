# CurveNG TwoCryptoNG `v3.0.0` 池未接入：quote 系统性偏乐观（+35~71bps）

日期：2027-01-01
发现场景：dex-aggregator 路由向量回放（`tests/fork_route_execution.rs`，直连 `eth_call` + `stateDiff`）
影响：amms `CurveNGPool` 对 `version() == "v3.0.0"` 的 TwoCryptoNG 池按 v2.1.0 标准公式报价，输出比链上 `get_dy` 高 35~71bps；聚合器按此 quote 拆分/缩放大额路由，链上执行比预期少 3~10bps。

## 1. 问题定位：版本未被识别

`src/amms/curve_ng/mod.rs` 的 `detect_twocrypto_variant`（约 1400 行）只区分两种路径：

| `version()` | 分支 | 数学实现 |
|---|---|---|
| `v2.1.0d`（或 `VIEW() != 0`） | `PeripheryV210d` | `math/twocrypto_v210d.rs` |
| 其它所有值（含 `v3.0.0`） | `StandardV210` | `math/cryptoswap.rs` 的 v2.1.0 公式 |

链上实测（块 `26755848`，`version()(string)`）：

| 池 | version() | amms 报价 |
|---|---|---|
| `0x656341ef90b622c6634e0573772ffb7f3669b9f3`（crvUSD/WETH, TwoCryptoNG） | **v3.0.0** | 偏乐观 **+35~59bps** |
| `0x313698667d7fdd6789a9bc70821309ff891e729a`（crvUSD/WBTC, TwoCryptoNG） | **v3.0.0** | 偏乐观 **+71.43bps**（恒定） |
| `0x862cb4e988fb66e72f128d1183829f8c05b6c6a0`（crvUSD/cbBTC, TwoCryptoNG） | **v3.0.0** | 偏乐观 **+71.43bps**（恒定） |
| `0x83f24023d15d835a213df24fd309c47dab5beb32`（crvUSD/cbBTC, TwoCryptoNG, A=90000） | `v2.1.0d` | **0 偏差** |
| `0x390f3595bca2df7d23783dfd126427cceb997bf4`（USDT/crvUSD, StableSwapNG） | `v6.0.1` | **0 偏差** |

结论：三只出偏差的池子都是 **TwoCryptoNG v3.0.0**（标准新版本合约），amms 没有 v3.0.0 数学路径，
把它们当 v2.1.0 处理；`v2.1.0d` 与 StableSwapNG 有专门分支，因此 0 偏差。

## 2. 单池对照（块 26755848，amms `simulate_swap` vs 链上 `eth_call`）

同一池、同一方向、同一金额：

| 池 | 方向 / 金额 | 链上输出 | amms 输出 | 偏差 |
|---|---|---|---|---|
| `0x6563…` | crvUSD→WETH 143k | 87,597.150774755660810 WETH | 88,118.501825296327237 | **+59.5bps** |
| `0x6563…` | crvUSD→WETH 250k | 152,980.360335261217614 | 153,801.581169744352696 | **+53.7bps** |
| `0x6563…` | crvUSD→WETH 350k | 213,961.492241260561412 | 214,966.126507942848314 | **+47.0bps** |
| `0x6563…` | crvUSD→WETH 500k | 305,207.812989816421425 | 306,289.889233226154980 | **+35.5bps** |
| `0x3136…` | crvUSD→WBTC 250k | 493,031,784 (4.93031784 WBTC) | 496,553,440 | **+71.43bps** |
| `0x3136…` | crvUSD→WBTC 500k | 980,465,483 (9.80465483 WBTC) | 987,468,808 | **+71.43bps** |
| `0x862c…` | cbBTC→crvUSD 3 | 144,640.423575731439758983 crvUSD | 145,673.569458415235757262 | **+71.43bps** |

对照组全部 0 偏差（同块、同方法）：

| 池 | 方向 / 金额 | 结果 |
|---|---|---|
| `0x390f…` StableSwapNG v6.0.1 | USDT→crvUSD 250k / 500k；crvUSD→USDT 72,775 | 完全一致 |
| `0x83f2…` TwoCryptoNG v2.1.0d | cbBTC→crvUSD 1.5 | 完全一致 |
| `0xbebc4478…` Curve Legacy 3pool | USDT→DAI 500k | 完全一致 |
| `0xf6e72db5…` Sky | DAI→USDC 500k | 完全一致 |
| `0xba9abfdf…` Metadex Slipstream V3 | USDT→WETH 525k | 完全一致 |
| `0x4e68ccd3…` / `0x9db9e0e5…` UniV3 | USDT→WETH 700k / USDT→WBTC 350k | 完全一致 |

偏差形态（给定位用）：
- `0x3136` / `0x862c`：**恒定 1/140（0.7143%）的乘性偏高**，与金额无关；
- `0x6563`：随金额增大而收窄（143k 59.5bps → 500k 35.5bps），与上面两只的常系数形态不同；
- 三只都是 `v3.0.0`、都是 `crvUSD` 对，但 `0x83f2`（`v2.1.0d`）完全一致。

## 3. 对聚合器路由结果的影响（路由级偏差与腿级偏差严格吻合）

同一次回放（块 `26755848`）中 4 条路由出现 bps 偏差，全部由这些 v3.0.0 池腿造成：

| 路由（向量索引） | 参与腿 | 腿偏差 × 输入占比 | 推算 | 实测 |
|---|---|---|---|---|
| `[18] Mega USDT→WBTC 5M` | `0x6563` 250k(5%) + `0x3136` 500k(10%) | 53.7×5% + 71.4×10% | **9.8bps** | -9.71bps |
| `[19] Mega USDT→WETH 3.5M` | `0x6563` 350k(10%) | 47.0×10% | **4.7bps** | -4.64bps |
| `[20] Replay USDT→WETH 2.86M` | `0x6563` 143.1k(5%) | 59.5×5% | **2.98bps** | -2.94bps |
| `[24] Mega cbBTC→USDC 30 cbBTC` | `0x862c` 3 cbBTC(10%) | 71.43×10% | **7.14bps** | -7.05bps |

（另一份快照 26755085 同场景偏差 -4.29/-3.09/-0.00/-3.53bps，方向与量级一致。）

## 4. 需要 amms 侧做的事

1. `detect_twocrypto_variant`（`src/amms/curve_ng/mod.rs`）增加 `version() == "v3.0.0"` 识别
   （建议按 version 前缀/主版本号分流，而非只认 `v2.1.0d`；并保留 `VIEW() != 0` 的 periphery 判定）。
2. 按 Curve 官方 `twocrypto-ng` v3.0.0（对应部署仓库/分支）实现 `get_dy` 数学路径：
   逐项比对 v3.0.0 与 v2.1.0 的 `_fee`（mid_fee/out_fee/fee_gamma/offpeg_fee_multiplier 与 K 计算）、
   `newton_D` / `get_y`、`price_scale` 更新与 precisions/rates 缩放，注意上述
   “恒定 1/140” 与 “随金额收窄” 两种形态可能对应两个不同的差异点（fee 系数 vs 非线性项）。
3. 维护一个 v3.0.0 池回归：用第 2 节的池子 + 金额 + 方向对比链上 `get_dy`，
   断言 `mode = 0` 与 `dx` 的 `get_dy` 逐 wei 或 ≤ 1e-6 相对误差。

## 5. 如何复现本文数据

- 区块：`26755848`（0x1984308），Chainstack 主网 archive RPC。
- 链上参考值：直接对该池 `eth_call get_dy(i, j, dx)`（或经 `DexRouter.swap` 单步执行）。
- amms 参考值：在块 `26755848` 用 `StateSpaceBuilder::block(26755848)` 同步上述池子后调 `AMM::simulate_swap(base, quote, amount_in)`。
- 参数：`0x6563/0x3136/0x862c/0x83f2` 均为 TwoCryptoNG，A 分别 50000/50000/50000/90000；`0x390f` StableSwapNG A=2000。

> 相关但不相同的另一个问题（FluidDex 限额建模缺失）见
> [`2027-01-01_fluid_dex_swap_limit_quote_gap.md`](2027-01-01_fluid_dex_swap_limit_quote_gap.md)。

## 6. 补充结论（复核后，2027-01-02）

第 4 节的定位需要修正：**v3.0.0 的 `get_dy` 几何并没有新的数学**，不需要再实现一套
`newton_D/get_y`。实查链上合约（分支 `fynd-policy`）后确认：

1. **数学路径**：v3.0.0 与 v2.1.0d **共用 `StableswapMath`**（`gamma=0`），
   amms 早在 `VIEW() != 0 → PeripheryV210d` 时就已经走了这条路径；
   实测三只池的 nofee `dy` 与链上完全一致（几何部分没有差异）。
2. **真正缺的是费率**：v3.0.0 的池 `_fee(xp)` 在 `POLICY != 0` 时优先取
   `POLICY.get_fee(xp)`，非零即覆盖原生 `mid_fee/out_fee/fee_gamma` 曲线。
   三只池的 policy 都是 `YBOraclizedPolicy`（`0xc456…`/`0x8c8c…`/`0xe28a…`），
   其 `config().fee`：
   - `0x6563`（ETH）：`base_fee=0.6%`、`capture=0.8`、`fallback_fee=2%`、`relax_time=90s`
   - `0x3136`/`0x862c`（WBTC/cbBTC）：`base_fee=0.3%`、`capture=0.875`、`fallback_fee=2%`
   第 2 节那些 +35~71bps 的偏差就是"原生曲线费率 vs policy 的 `fallback_fee=2%`"，
   而不是 v3 数学缺失。
3. **`get_fee` 不是一个标量**，它是如下确定性函数（这才是之前"建模对不上"的原因）：
   ```text
   fee = clamp? 语义：返回 0 表示不覆盖（killed）→ 池回退原生曲线
   非 swap（不是一升一降）               -> fallback_fee
   报告缺失 / age_us >= relax_time       -> fallback_fee
   D 与 policy 快照 state.D 不相等       -> fallback_fee
   edge(swap 相对报告价) == 0            -> fallback_fee
   否则 fresh = base_fee + capture * max(edge - base_fee, 0)，<= fallback_fee
        fee   = fresh + isqrt((fallback - fresh)^2 * age_us / relax_us) + 1
        仅当边际价朝报告价移动且未越过（get_p before/after）时采用，否则 fallback_fee
   ```
   `xp` 是 **swap 之后、扣费之前** 的缩放余额；`age_us = block.timestamp*1e6 - obs_us`。
   因此"在 sync 时取一次 `fee()` 当常量"是错的：报告新鲜窗口（`relax_time=90s` 内）
   折扣档可以低到 `base_fee`，方向反了又回到 2%。
4. **实测证伪"恒定 2%"**：块 `26755600`（报告 `age=0`）上 `0x6563` 的 `0 -> 1`
   链上 `get_dy(0.5e18) = 311976070182101`，费率为 `0.6%`；
   固定 2% 会算出 `307582041024606`，少报 `4394029157495`（1.39%）。
   同块反方向 `1 -> 0` 仍是 2%。
5. **现在的实现**（`math/twocrypto_v210d::policy_fee_rate`）逐项复刻上述函数，
   输入全部来自链上 view：`config()` / `state()` / `cached_A()` / `get_report()` /
   `is_killed()`，再加上分配快照区块时间戳（`Multicall3.getCurrentBlockTimestamp()`）。
   `update()` 的 TwoCrypto multicall 会一起刷新这些字段，quote 时在 post-swap `xp` 上求费率。
   - 逐 wei 对齐：块 `26755848`（报告过期）4 个用例；块 `26755600`（报告新鲜、age=0）2 个用例；
     年龄混合项在 `age=12s`（费率 1.1112%）/`59s`（1.7335%）/`180s`（回落 2%）三档也与链上 `diff = 0`；
     以及 0x862c 反向（cbBTC→crvUSD）等，全部 `diff = 0`。
   - 回归：`tests/curve_ng/twocrypto_v3_policy_fee.rs`（固定块 + 新鲜报告块），
     离线算术单测在 `src/amms/curve_ng/math/twocrypto_v210d.rs::tests`。
6. **剩余的不确定性只有时间**：`age_us` 随区块推进单调增长，费率只会从折扣档
   单调走向 `fallback_fee`；`relax_time`（90s）之外退化为恒定 `fallback_fee`，与链上逐 wei 相等。
   - 年龄用 `now_ts = block.timestamp` 求值；默认取快照块时间戳 `synced_at_ts`（= 恰好在快照块上精确）。
   - 快照块之后每过 1 秒，折扣档都会往上走（`sqrt` 起步很陡：age=0→1s 就有 ~15bps），
     用快照时间报价是**单边乐观**（实际费更高、实际输出更低）；上限是 `fallback_fee - fresh`。
     调用方若知道即将执行的块时间，用 `CurveNGPool::set_twocrypto_quote_timestamp(ts)` 注入即可消除。
   - 仍不可知的只有"quote 与执行之间是否落了新报告"（观测为十几分钟~几十分钟一次）。
