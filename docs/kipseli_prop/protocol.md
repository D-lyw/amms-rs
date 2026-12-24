# Kipseli propAMM 协议机制（Ethereum 主网）

> 本文只描述 **Ethereum 主网** 的 Kipseli。Base / BNB / Robinhood 的
> `quote(tokenIn, amountIn, tokenOut, ts, signature)` + EIP-712 路径是另一套
> 合约，不属于本模块。
>
> 模块实现见 [`implementation.md`](implementation.md)，逆向证据与对拍见
> [`internal.md`](internal.md)。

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

这里 `1bp=1e-4`，bad 方向系数 `2.2bp = 1bp + badPenaltyIn1M/1e10`
（主网 `badPenaltyIn1M=1_200_000`，即 1.2bp）。`x>T` 的 **bonus 侧**把偏离量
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

主网当前 per-token 配置（`tokenTargetBalance`, `caps`, `slippageCurve.A`）：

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
  `lane_block == processed_head + 1`（或至少 `lane_block > processed_head`），
  `lane_update_ts == block_time(slot)` 并且当前墙钟没有越过该 slot。
- 没有 pause 开关；只有 USDC 计价对有效；`isActive` 因 listedTokens 不能作为
  所有 pair 的活性判断。
- 当前快照里没有任何 laneFill / used 字段；quote 只读 PUR 两槽、token decimals、
  vault 的 token balances 与 engine/config/adjuster 参数。**同块后续成交的
  影响**来自 vault balance 变化（`Swapped` 事件更新），而不是额外 slot。
- quote/swap 都在同一个 `block.timestamp` 下读取；状态被 stale 拒绝时不能“继续
  报旧价”。

## 8. 事件

Wrapper 发出与 IPropAMM 相同的 `Swapped(address indexed sender, address indexed
tokenIn, address indexed tokenOut, uint256 amountIn, uint256 amountOut, address
recipient)`（topic0 `0x1eeaa4ac…c02b1d`）。因为 StateSpace 的 key 是虚拟地址，
而 emitter 是 wrapper，必须按 `log.address == venue` 解析到对应 pair 的虚拟池。
当前没有发现 Paused / Pause / lane update event；不能拿链上事件更新 lane。

vault 余额记账：`Swapped` 的 `amountIn` 计入 tokenIn、`amountOut` 扣 tokenOut。
初始余额来自 `balanceOf(vault)`；不能把该账本当 lane 状态。

## 9. 尚未公开 / 已知边界

- `quoteEngine`、`quoteWrapper`、`adjuster` 未验证源码；本文所有数学来自
  `eth_call(stateOverride+blockOverrides)`、`debug_traceCall`、字节码与逐位对拍。
- `slot0` payload 的低 nibble / 215-bit 计数器语义未命名；仅用于验证 freshness，
  不参与报价。
- `slippageCurve` 的 B 参数在主网四个 token 均为 0；当前实现只支持 B=0。
- 未发现可信的周期性链上 fallback：主状态只能来自 Titan；`Swapped` 只维护
  vault 余额，不能重建 lane。断流时旧 lane 会被 freshness gate 拒绝。
