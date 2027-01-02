# Kipseli propAMM 协议机制（Ethereum 主网）

> 本文只描述 **Ethereum 主网** 的 Kipseli。Base / BNB / Robinhood 的
> `quote(tokenIn, amountIn, tokenOut, ts, signature)` + EIP-712 路径是另一套
> 合约，不属于本模块。
>
> 模块实现见 [`implementation.md`](implementation.md)，逆向证据与对拍见
> [`internal.md`](internal.md)。
> 跨协议版本指纹索引见 [`../propamm_versions.md`](../propamm_versions.md)。

## 1. 身份与调用链

Kipseli 在 Ethereum 主网没有 per-pair 池合约。一个 wrapper 覆盖所有 USDC 对，
定价状态写在共享的 `PrioUpdateRegistry`（PUR）里，并且**每次更新只覆盖同一个
venue 级 lane**。

| 角色 | 地址 |
|---|---|
| `KipseliPropAMMWrapper` / venue（`Swapped` emitter） | `0x71e790dd841c8A9061487cb3E78C288E75cE0B3d` |
| `propAMM`（实际执行 swap） | `0x5CDbE59400Cc2EFDCC2B54acca4a99FE00dD588c` |
| `quoteWrapper`（preSwapQuote 入口） | `0x054F0377e07d2F460151F935Dffc4D880017E63a` |
| `quoteEngine`（Titan quoteAddress、PUR lane target） | `0xC9A956B5196DFe110DEBE8781857Bc8B97d32091` |
| `adjustToBalance` | `0xAF09ADC07FF86a11F22ade44565F1E2C019e8B8C` |
| 共享库存 / `balanceOf(vault)` 的账户 | `0xBEEB9EEE061925CC6d2122f05a4e6536f0feb000` |
| `PrioUpdateRegistry` | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` |
| PropAMMRouter（可选） | `0x4ddf368080cd7946db5b459ad591c350158175e1` |

### 1.1 当前主网版本指纹（升级识别基线，2026-12-25）

上面的地址本身不足以发现实现升级。以下取 `keccak256(runtime bytecode)`，
在 block **26705255**（分析/对拍锚点）和 block **26705588**（2026-12-25 复核）
相同；`block 26700137` 的早期快照也相同。**任一 hash 变化都应视为潜在升级并
重跑本协议的逐位对拍。**

| 角色 | runtime codehash | 字节码长度 |
|---|---|---:|
| `KipseliPropAMMWrapper` `0x71e7…0B3d` | `0x0e49b5535b70ad8efcd7c0f074e9c3bb32807d1e3b0356989153610f2442edbd` | 3279 |
| `propAMM` `0x5CDb…588c` | `0xb3d3479518d17295da6eaec6a2f9c7adb6d4b68282068d5eeb797aa2b641ce4e` | 4440 |
| `quoteWrapper` `0x054F…E63a` | `0xee18e79b7313a76c796a74495a408eaef83d69a120dbb055901bde71b99151dd` | 5274 |
| `quoteEngine` `0xC9A9…2091` | `0x6e3812b45a8cea68bfc666a3bfaaff6b633c35368a57c643341d6f2427e508a3` | 11515 |
| `adjuster` `0xAF09…8B8C` | `0x5876cc10a8e2a9590b459805a2858324b45efcd11d8bfee3ff33be242cdd0b90` | 6515 |
| `vault` `0xBEEB…b000` | `0xd7d408ebcd99b2b70be43e20253d6d92a8ea8fab29bd3be7f55b10032331fb4c` | 171 |
| `PrioUpdateRegistry` `0xDa7A…6B81` | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` | 4085 |

- 上述 5 个核心逻辑合约（wrapper/propAMM/quoteWrapper/quoteEngine/adjuster）没有
  EIP-1967 implementation slot，是 direct contract；检查其自身 codehash 即可。
  可选 `PropAMMRouter` 是 proxy，须另查 implementation（见
  [`../propamm_versions.md`](../propamm_versions.md) §1）。
- **已验证源码**：wrapper（Sourcify exact_match，`matchId=34104025`，
  `verifiedAt=2026-06-22T15:58:59Z`，source `KipseliPropAMMWrapper.sol`，
  solc `0.8.28+commit.7893614a`，optimizer 200，EVM `prague`；deployment
  tx `0x398d749c422317d7f77e5bbe236dc8f8d3dd02e966d510e0d2b62529f19963c1`，
  block `25237982`）；PUR（Sourcify exact_match，
  `matchId=51121980`，`verifiedAt=2026-09-16T13:31:45Z`，solc 0.8.28）。
- `quoteEngine` / `quoteWrapper` / `adjuster` / `propAMM` 没有 verified source；
  wrapper/PUR 以外逻辑来自 bytecode trace 与逐位 `eth_call`。metadata 尾部可见
  quoteEngine/adjuster 编译器 0.8.30、propAMM/quoteWrapper 0.8.28（仅辅助）。

Wrapper 已由 Sourcify 验证（`KipseliPropAMMWrapper`）；PUR 也有源码。其余地址
是逆向的实测行为（没有可读源码）：

```text
Wrapper.quote(tokenIn, tokenOut, amountIn)
  └─ quoteWrapper.preSwapQuote(tokenIn, amountIn, tokenOut,
                               block.timestamp * 1000, address(0))
       └─ quoteEngine.0x051c09ea(tokenIn, amountIn, tokenOut, timestamp_ms)
            ├─ PUR.getState(0, timestamp, timestamp) ×2
            └─ 纯状态定价（含大小折扣 k）
       ├─ tokenIn.balanceOf(vault)       // 作为 adjuster 的 base-balance
       ├─ adjustToBalance(base, amountIn, stage1Out, baseBalance, isSell)
       └─ tokenOut.balanceOf(vault)      // 最终 min(adjusted, vault balance)
```

Wrapper 的 `quote` 是 `view`，但**要求 `block.timestamp` 与 PUR timestamp 完全
相等**；普通 `eth_call(..., "latest")` 通常会 revert `StaleUpdate()`。

`getPairs()` 只来自 `listedTokens`，主网当前只列了 WETH、WBTC；实际可报价的四
个 pair 是 WETH/WBTC/USDT/cbBTC 对 USDC，应使用 Titan `assetPairs` 发现。
Wrapper 的 `isActive` 还会因 `listedTokens` 检查对 USDT/cbBTC 返回 false，**不要
把 `isActive` 当作报价资格 gate**。

## 2. pair 与虚拟地址

Wrapper 的支持集合是 `base/USDC` 与 `USDC/base`，其中当前 base 为 WETH、WBTC、
USDT、cbBTC。约定：

```text
virtual_address = keccak256(abi.encode("KipseliProp", quoteEngine, sorted(tokenA, tokenB)))
```

这里第二个字段是 **quoteEngine `0xC9A956…`**（Titan quoteAddress），不是 wrapper。

## 3. PUR lane

```text
laneIndex  = 0
base       = keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"),
                                  quoteEngine, laneIndex))
slot0      = storage[base]
slot1      = storage[base + 1]
```

- `slot0`：高 32 bit `updateTimestamp`，接着 8 bit `numSlots`（主网为 2），低
  216 bit payload；payload 的语义尚未找到公开源码，报价不依赖它的位。
- `slot1`：**4 个 64-bit chunk**。按 `slot1 >> (64*i)` 从低位到高位取 i=0..3，
  engine `getListedTokens()` 的地址顺序是 `[WETH, WBTC, USDT, cbBTC]`。也就是
  数值上的低 chunk → 高 chunk；不要按字节从高到低把顺序读反。
- 每个 chunk：

```text
bits 63..50 : 14-bit spread (s)
bits 49..0  : 50-bit Q25 price numerator q
P           = q / 2^25                    // human USDC per base token
```

`P` 不是 mid 的另一种叫法：**base→USDC 的第一段价格直接使用 P**；
USDC→base 的基准价再在折扣里加 chunk 的 spread。

## 4. 第一阶段：纯状态报价

记 `q` 为本 pair 的 50-bit price numerator，`dec` 为 base token decimals，
`decQuote=6`。先把数量换算为 USDC 计价单位的整数：

```text
base→USDC:  raw0 = floor(amountIn * q / (2^25 * 10^dec))
USDC→base:  raw0 = floor(amountIn * 2^25 * 10^dec / q)
```

其中 `10^dec` 表示 `10^(dec-6)`（WETH 18→1e12、WBTC/cbBTC 8→1e2、USDT 6→1）。

### 4.1 大小折扣 k

Engine 为每个 token 保存四个 5-element 配置数组（`quoteEngine.0xd1b44148(token)`
返回 21 个 word：4×5 个元素 + 末尾 0）：

```text
A[5]  // USDC 名义金额阈值
B[5]  // USDC→base 方向的折扣参数
C[5]  // base token 金额阈值
D[5]  // base→USDC 方向的折扣参数
```

这一组数组是 **方向相对 USDC** 使用，不是按 token0/token1 排序使用：

- `base→USDC`（卖 base）用 `(C, D)`；
- `USDC→base`（买 base）用 `(A, B)`，并且最后把 chunk 的 `s` 加到折扣上。

把每对 `(threshold_i, param_i)` 变成折线函数 `g` 的控制点
`(threshold_i, 10*param_i)`，起点为 `(0,0)`；最后一个阈值之后 `g` 保持为
`10*param_4`。令

```text
k(amount) = floor( (1/amount) * ∫_0^amount g(t) dt )
```

等价地，`k` 是这条分段线性函数在 `[0, amount]` 上的平均值（向下取整）。卖 base
的 k 直接用于折扣；买 base 的 k 还要加 `spread s`。实测例如 WETH 的
`(C,D)` 点在 `0.01/2/5/10/...` 的 k 与链上整数逐位一致。

**整数实现**（与链上逐位一致）：逐段用梯形面积，段高 `g(amount)` 用整数除法
向下取整，每段面积也用向下取整；最后 `k = area / amount`。主网 snapshot 的
WETH `(C,D)` = `[9.7087…, 97.087…, 194.174…, 291.262…, 485.437…]` ×
`[1,2,9,17,30]`；WBTC `D=[1,2,12,22,33]`，cbBTC `D=[1,2,9,18,30]`，USDT
`D=[1,2,3,4,500]`。`k` 的最大值等于 `10*D[4]`（WETH 300 → 实测最大 299）。

### 4.2 按 tier 的折扣公式

```text
discount = k                         (base→USDC)
discount = spread + k                (USDC→base)

stage1Out = floor(raw0 * (100000 - discount) / 100000)
```

即 stage1 用 `A/B/C/D` 与 chunk 的 spread 完成。`k` 是离散整数；WETH 在
0.5/1/1.95/2/3/5/10/20/50/100/200/500 ETH 的 k 实测为
`0/0/1/1/1/2/5/7/10/14/36/138`，与上式一致。跨 token/方向的随机量对拍也一致。

### 4.3 同块累计输入 `used[tokenIn]`（quoteEngine 的隐藏状态）

quoteEngine 在 `0x051c09ea` 还会读取一个按 **block.number + tokenIn** 定位的
uint256，本文记为 `used[tokenIn]`。它等于本 block 内该 tokenIn 已成交的
`amountIn` 之和（block 26705386 有一笔 WBTC→USDC amountIn=2,585,727，随后
WBTC 的 quote 读到 used=2,585,727）。**每个 block 重新从 0 开始**；前一 block
的 mapping 槽不会被当前 block 读取。不同 tokenIn 的 accumulator 独立（sell 与
buy 分别看 base token / USDC），同一 tokenIn 的连续成交累加。

设 `Stage0(x; tokenIn)` 是上面没有同块用量时的整个 stage1 函数（含方向对应的
`k`、buy 的 spread、raw0 转换及**分别的整数 floor**），则实际报价为

```text
stage1(amount, used) = Stage0(used + amount; tokenIn) - Stage0(used; tokenIn)
```

两个 `Stage0` 必须各自做除法向下取整后再相减，不能用
`raw0(amount)*(1 - (F(used+amount)-F(used))/...)` 的合并公式——后者会差 1–2
wei。`used=0` 时自然退化为 `Stage0(amount)`。主网实测 5 个 amount × 6 个
used 的 sell 网格（28 个交叉点）及 2 个 amount × 4 个 used 的 buy 网格（8 个）
全部逐位一致。

因此同块顺序不可交换：一个已执行 swap 的 `amountIn` 会推进其 tokenIn 的 used，
后面的 quote / swap 用上面的差分公式；新的 block 自动清零。`simulate_swap_mut`
也必须推进同一 used 缓存，否则同块第二笔模拟会错。

## 5. 第二阶段：adjustToBalance（库存/规模偏斜）

第一阶段之后，`quoteWrapper` 把 **base token 的 vault 余额**传给
`adjustToBalance(base, amountIn, stage1Out, baseBalance, isSell)`；返回经过库存
偏斜后的 `adjusted`。`isSell=true` 表示 tokenIn 是 base（卖 base）。

设：

```text
x0 = baseBalance
x1 = baseBalance + amountIn                (isSell=true)
   = baseBalance - stage1Out               (isSell=false)
T  = tokenTargetBalance(base)
A  = slippageCurve(base).A
```

（`x1` 可以是负数；这是数学上的线性区域，不是 U256 下溢。）

对每一点的库存余额 `x` 定义一个相对价差（正为给 taker 的 bonus，负为 penalty）：

```text
卖 base (isSell=true):
  x < T:  g(x) = +(A/1e18) * 1bp     * (T-x)/T
  x > T:  g(x) = -(A/1e18) * 2.2bp   * (x-T)/T

买 base (isSell=false):
  x < T:  g(x) = -(A/1e18) * 2.2bp   * (T-x)/T
  x > T:  g(x) = +(A/1e18) * 1bp     * min(x-T, T)/T
```

这里 `1bp=1e-4`，bad 方向系数 `1bp + badPenaltyIn1M/1e10`
（主网 `badPenaltyIn1M` 是**动态参数**，由 adjuster 的 `BadPenaltySet` 事件更新；
10k 块内观测到 500k..7m，例如 block 26705333=1.4m、26705335=1.5m，绝不能当常量）。
`x>T` 的 **bonus 侧**把偏离量
钳制在 `T`（100% 偏离），否则 A 稍大时优惠会无界增长；bad 侧不钳制。

然后对**整条成交路径**积分，而不是只看当前余额或简单的中点：

```text
avg = (1 / |x1-x0|) * ∫_[min(x0,x1), max(x0,x1)] g(x) dx
```

`avg>0` 是 bonus，`avg<0` 是 penalty。合约在 1e10 精度上量化：

```text
s = floor(|avg| * 1e10)
adjusted = floor(stage1Out * (1e10 + s) / 1e10)   if avg > 0
         = floor(stage1Out * (1e10 - s) / 1e10)   if avg < 0
```

这正好解释了观测到的一个微妙现象：当成交路径跨过 target 时，不能用中点近似，
必须把 target 两侧的 bonus/penalty 分别积分（例如 WETH 在过高余额下的大额
买入）。对于不跨 target 的小额，积分退化为 `g(midBalance)`。

主网 block 26705255 的 per-token 静态配置示例（`tokenTargetBalance`, `caps`,
`slippageCurve.A`）。**A 是动态的**：adjuster 的 `CurveSet(token,A,B,sender)` 事件会
频繁修改 A（WETH 曾见 1.5/2.0/2.5/5.0e18，WBTC/cbBTC 1.5/2.0/2.5/3.0e18，USDT
未见变动）；B 观测始终为 0。`target` / `caps` 在该区间未见变动。

| base | target | caps | A |
|---|---:|---:|---:|
| WETH | 120 WETH | 250 WETH | 1.5e18 |
| WBTC | 1.5 WBTC | 3 WBTC | 2.5e18 |
| USDT | 300,000 USDT | 600,000 USDT | 1e18 |
| cbBTC | 1.5 cbBTC | 3 cbBTC | 2.5e18 |

`caps` 在卖 base 方向是硬门槛：若 `baseBalance + amountIn >= caps`，
`adjustToBalance` 直接返回 0。买 base 方向没有这个上界门槛（`x1<0` 的路径仍
可计算，只是会被后续 vault 余额 cap）。

## 6. 最终 vault cap

`quoteWrapper` 最后再次读 `tokenOut.balanceOf(vault)`，最终返回

```text
amountOut = min(adjusted, vault_balance(tokenOut))
```

所以极大额 USDC→WETH 会**封顶**为 vault 的 WETH 余额；卖 base 若 `caps` 门槛
触发则返回 0。两者都不是 revert。最终本地 `simulate_swap` 应如实反映这个 min。

## 7. 新鲜度、失效与同块状态

- PUR 的 `MAX_UPDATE_AGE` 与 `MAX_UPDATE_LEAD_TIME` 实测都是 0：`getState` 要求
  `updateTimestamp ∈ [target, target]`，target 是 block.timestamp。
- Titan 的 `slot` → `block.timestamp = 1606824023 + 12*slot`；snapshot 的
  `stateOverride` 是下一次（head+1）块的 prestate。本地要求：
  `lane_block == processed_head + 1`（实现里是严格相等），
  `lane_update_ts == block_time(slot)`。trait 默认路径只看这些链上状态；
  墙钟 guard 是显式可选的 `lane_is_fresh_at(now)` / `lane_is_clock_fresh()`
  （`calculate_price_at(now)` 也保留墙钟形式）。
- 没有 pause 开关；只有 USDC 计价对有效；`isActive` 因 listedTokens 不能作为
  所有 pair 的活性判断。
- Titan snapshot 的 stateDiff 里没有任何 laneFill / used 字段；但 quoteEngine
  另有链上 per-block `used[tokenIn]`（见 §4.3）。**同块后续成交的影响**除了
  vault balance（ERC20 `Transfer` 更新）外，还有该 used accumulator；quoteWrapper
  事件的 `amountIn` 推进它、换 block 清零。**adjuster 的 A / badPenaltyIn1M 也是动态参数**，由
  `CurveSet` / `BadPenaltySet` 事件更新；不监听这些事件会产生明显 quote 偏差。
- quote/swap 都在同一个 `block.timestamp` 下读取；状态被 stale 拒绝时不能“继续
  报旧价”。

## 8. 事件

Wrapper 发出与 IPropAMM 相同的 `Swapped(address indexed sender, address indexed
tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut, address
recipient)`（topic0 `0x1eeaa4ac…c02b1d`）。**但 `Swapped` 只覆盖 wrapper 入口**：
直接调用 propAMM / quoteWrapper 完成 swap 的交易不发它（26710000..26712244 窗口内
350 笔 quoteWrapper swap 交易中 96 笔没有 wrapper `Swapped`）。所以 `Swapped`
不能作为 vault 余额 / 同块 `used` 的账本来源。

`quoteWrapper` 在每次实际执行 Kipseli swap 时发出 topic0
`0xa441699e…27c5b0` 的事件（源码未验证，名称未知；无 indexed 参数）。其 `data`
的前 4 个 word 依次是 `tokenIn, tokenOut, amountIn, amountOut`（后接 timestamp、
recipient 等）。wrapper 入口和直接 propAMM/quoteWrapper 入口都会发它，因此它是
**覆盖全部 swap 入口的同块 `used[tokenIn]` 来源**（只用于 used，不再改 vault 余额）：

- 同块 `used[tokenIn]` 累加用该事件的 `amountIn`；换块清零。
- wrapper 路径同时发 `Swapped` 与该事件，**`Swapped` 不再参与状态更新**，避免
  双计数（`sync_events()` / query address / resolver 都不再订阅 wrapper `Swapped`）。

**vault 余额改用 ERC20 `Transfer` 账本**（topic0 `ddf252ad…23b3ef`，由 token 合约
emit）：只有 `from == vault || to == vault` 的 Transfer 才更新余额（按 `value`
加/减对应 token）。它同时覆盖全部 swap 结算（wrapper、直接 propAMM、直接
quoteWrapper）与非 swap 的直接转账，是 vault 余额的权威实时来源。初始/兜底余额
仍来自 `balanceOf(vault)`；`init_batch` 记快照块 `S=vault_snapshot_block`，
`block <= S` 的 Transfer 已包含在快照内、必须跳过（防同块晚到日志重放）。
**quoteWrapper 事件不能再改余额**（Transfer 已改一次，否则双计）；wrapper
`Swapped` 也不订阅。

因为 StateSpace 的 key 是虚拟地址，而 emitter 是 quoteWrapper / token 合约：
quoteWrapper 事件按 `log.address == pool.quote_wrapper` 路由到共用该
quoteWrapper 的全部 Kipseli 虚拟池（用于 used，命中 tokenIn 的池才记账）；vault
Transfer 按 `log.address == token0|token1` + from/to==vault 路由到所有持有该
token 的 Kipseli 池（共享 vault 的 USDC 变更必须 fan-out 到全部四个池）。
当前没有发现 Paused / Pause / lane update event；不能拿链上事件更新 lane。

Adjuster 还发出两个影响 quote 参数的事件（都在 `adjuster` 地址，StateSpace 必须
单独把它加入 topic address 集合）：

- `BadPenaltySet(uint256,address)`（topic0 `0xa270ea…a195e1`）：全局 new bad penalty，
  topic1 是 sender，data[0..32] 即 `badPenaltyIn1M`；路由到所有 Kipseli 池。
- `CurveSet(address,int256,int256,address)`（topic0 `0xab0159…c5253`）：topic1=base
  token，data=新 A、B，topic2=sender；只路由到 `base_token()==token` 的那个池。
  负 A/B 或 B!=0 属于当前模型不支持的状态：置 `curve_supported=false` 并让 quote
  fail-closed，不再静默保留旧 A 继续报价；后续合法 `(A,0)` 事件恢复。

`sync_events()` 因此返回 `[quoteWrapperSwap, ERC20Transfer, BadPenaltySet,
CurveSet]`，StateSpace 的 query chunk address 同时包含 `quote_wrapper`、
`token0`、`token1` 和 `adjuster`。

## 9. 尚未公开 / 已知边界

- `quoteEngine`、`quoteWrapper`、`adjuster` 未验证源码；本文所有数学来自
  `eth_call(stateOverride+blockOverrides)`、`debug_traceCall`、字节码与逐位对拍。
- `slot0` payload 的低 nibble / 215-bit 计数器语义未命名；仅用于验证 freshness，
  不参与报价。
- `slippageCurve` 的 B 参数在主网四个 token 均为 0；当前实现只支持 B=0。
- 未发现可信的周期性链上 fallback：主状态只能来自 Titan；ERC20 Transfer 只维护
  vault 余额，quoteWrapper swap 事件只维护 used，都不能重建 lane。断流时旧
  lane 会被 freshness gate 拒绝。
- `used[tokenIn]` 的 Solidity 存储键推导（mapping 的嵌套 keccak）未命名；我们按
  quoteWrapper swap 事件的 amountIn 与 block.number 在本地重建语义（block
  26705386、26705255 等已逐位验证）。引擎若有非 swap 事件途径修改 used 的情况
  尚未观测到。

## 10. 动态状态来源、事件覆盖与 reconcile 边界

**Titan 流本身只给报价 lane 及 metadata，远不足以覆盖本地 quote 的全部动态
输入。** 当前 quote 依赖与更新方式如下：

| 数据 | 谁提供 / 更新方式 | 当前是否覆盖 |
|---|---|---|
| `price_q25`, `spread`, `lane_update_ts`, `slot/block`, `pair_sequence` | Titan v2 stateOverride → `apply_titan_snapshot` | 是（主路径；唯一能提供下一块 lane 的来源） |
| `vault_balance0/1` | 初始 `balanceOf(vault)`；ERC20 `Transfer`（token 合约，from/to==vault）的 `value` 增量；maintenance `init_batch` 重读 `balanceOf` | 是（覆盖全部 swap 结算 + 非 swap 直接转账；quoteWrapper 事件不再改余额，防双计） |
| per-block `used[tokenIn]` | quoteWrapper swap 事件的 `amountIn` 累加；`simulate_swap_mut` 本地推进；换块清零 | 是（依赖 quoteWrapper 事件完整；无链上重读 API 已知） |
| `slippage_a/b` | init `slippageCurve(base)` + `CurveSet` 事件 | 是（事件；现观察 B=0） |
| `bad_penalty_in_1m` | init `badPenaltyIn1M()` + `BadPenaltySet` 事件 | 是（全局事件） |
| `target_balance`, `cap_balance`, `min_slippage_in_bps`, `curve_resolution` | init getter；maintenance reinit 重读 | init + 通用 maintenance（无单独事件） |
| engine `tier_buy/sell` 4×5 数组 | init `0xd1b44148(base)`；maintenance reinit 重读 | init + 通用 maintenance（无单独事件） |
| token decimals | init ERC20 decimals | 只在 init 读（正常不变） |
| `quote_wrapper` / `prop_amm` / `listedTokens` | init wrapper getter | 无事件（`setQuote`/`setPropAMM`/`setListedTokens` 不改内存）；只能靠 maintenance reinit 发现；`quote_wrapper` 是 used 事件源（vault 余额已由 token `Transfer` 维护），换地址到下次 maintenance 前会漏 used 事件 |

结论与建议：

1. **不是“完全通过 Titan 流即可”**。Titan 只解决 lane；vault 余额、used、
   adjuster A/badPenalty 必须由链上事件（ERC20 `Transfer` / quoteWrapper swap /
   `CurveSet` / `BadPenaltySet`）维护。`StateSpace` 的 `sync_events` 必须包含
   这四类 topic，地址必须包含 `token0`/`token1` + `quote_wrapper` + adjuster
   （不再订阅 wrapper `Swapped`）。
2. **本模块已经接入系统通用的兜底周期性更新（maintenance coverage），不需要
   另外写一套 Kipseli 专用 reconcile。**（此前文档写“无周期 reconcile”是遗漏了
   通用框架，已更正。）
   - `amms` 的 `StateSpaceBuilder` 默认 `maintenance_interval=None`；生产消费方
     `dex-arbitrage` 的 `SyncIntervals` 默认 `maintenance_interval_secs=360`，并在
     `arbitrage`/`monitor` 中调用 `.with_maintenance_interval(...)`。
   - `run_maintenance_coverage_scheduler` 定期把所有 state 池按
     `last_synced_block` 最旧优先入队 `Resync`，然后
     `drain_maintenance_coverage_batch` 调 `variant.sync_all_pools(...)`。Kipseli 在
     `Variant::KipseliPropPool` 的 `sync_all_pools` 分支已接到
     `kipseli_prop::batch::init_batch`（在 `src/dispatch/factory.rs`）。
   - 该 `init_batch` 在 canonical block 重读：engine tier 四个数组、adjuster
     `slippageCurve/caps/tokenTargetBalance/badPenaltyIn1M/CURVE_RESOLUTION/
     minSlippageInBps`、两个 ERC20 decimals、vault 两个 `balanceOf`，以及 PUR 的
     on-chain lane 原始值；因此它能修复漏事件/直接转账/admin 改参造成的 drift。
   - 但它是**状态重初始化，不是 lane recompute**：会把
     `lane_slot/lane_block=None`、`pair_sequence=0`，然后等下一份 Titan snapshot
     才有可报价 lane（因此兜底期间会短暂不报价，不会报旧价）。链上 PUR 也读不到
     next-block lane；这一点仍然只有 Titan 能给。
   - 剩余限制：`used[tokenIn]` 的 mapping 键未知，maintenance 不直接重读它；同块
     漏 quoteWrapper swap 事件的 used 缺口不能靠本机制补齐。`init_batch` 不重置已有的
     `block_used0/1`、`used_block`（clone 自现有池），下一份同块 snapshot 仍可
     复用；新块会自然视为 0。
3. **reconcile 不能替代 Titan lane**：PUR 的链上 `getState` 只反映已落块状态，
   无法给出下一块的 maker 报价；Titan snapshot 仍是 lane 的唯一实时源。周期
   reconcile 只能修复余额/参数等链上可读字段与“状态不一致”，不能用于生成
   next-block lane。
