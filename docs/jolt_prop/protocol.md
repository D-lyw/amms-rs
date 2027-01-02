# Jolt propAMM 协议机制（Ethereum 主网）


> 本文 §4–5 是当前 exact-in v10 权威公式。
> 本文基于前期「Jolt propAMM — swap 规格说明（字节码逆向 v3，2026-12-25）」整理，
> 并做了 2026-12-25 的链上复核。链上证据/对拍记录见 [`internal.md`](internal.md)，
> `amms` 模块设计待协议确认后写 `implementation.md`。
>
> **状态**：机制已梳理。2026-12-25 晚用 anvil fork + `debug_traceCall` 进一步
> 确认 `f160/f82/f44` 是十进制缩放指数（`X/f90/f52` 各自的 10^e），并据此
> 修正了正/反向公式；大部分 pair 的 quote 已逐位对拍。剩余待确认项见 §9
> （极小 amount 的正向取整顺序、`f0` 等）。反向 `j` 已在 §5 闭合。实现尚未开始。

## 0. 速览

- 单 venue、18 个 token pair 的 propAMM；所有 pair 共用一个 vault。
- 每个 pair 一条 `PrioUpdateRegistry` lane；lane 内只有一个 216-bit `slot0`。
  `updateTimestamp` 必须**严格等于** `block.timestamp`，否则 quote/swap
  revert `Inactive`（`MAX_UPDATE_AGE = MAX_UPDATE_LEAD_TIME = 0`）。
- 报价状态不是 ladder/size table：是**连续、带平方根和库存反馈的整数冲击模型**
  （token0→token1 还有大额分支 B）。
- 定价输入：`slot0`（来自 registry lane 的 216 bit）+ vault 的 token0/token1
  ERC20 余额 + `maxBalance(tokenIn)`；`tokenBudget`、vault 的 `0x12d7435a`
  常量不参与定价。
- quote 系列是 **view 语义，越界是 revert 而不是返回 0**；swap 额外检查
  `minAmountOut`/`deadline`，成交后写 `tokenBudget` 并发 `Swapped`。
- 没有 verified source；下面的字段名/公式都来自 runtime bytecode 逆向 +
  链上 stateOverride 对拍。

## 1. 身份、版本指纹与交易对

| 角色 | 地址 |
|---|---|
| venue（ERC-1967 proxy） | `0xc72F21E158B62658fdCb745D786A43A205030f3c` |
| venue implementation | `0x105ea6d54b724890496a69948ed55636c721a140` |
| `PrioUpdateRegistry`（共享） | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` |
| vault | `0x43f3c2464359f30025fa0374a0f080a7e24aafa8` |
| owner / pendingOwner | `0x07e09541539bb4e88df697c14fe49e75e5a41037` / `0x12467a66b68791f4a7ad4e360d37d16f491ce6af` |

`venue` 的 EIP-1967 implementation slot 实测指向 `0x105e…a140`。
Jolt 合约无 verified source（impl 未验证）。

**runtime codehash 复核（block 26,707,280，2026-12-25）**
`keccak256(eth_getCode(address))`：

| 合约 | 长度（bytes） | runtime codehash |
|---|---:|---|
| venue proxy | 141 | `0x20d4812e3b9c2e85865d80e5ba49e5286a6c42a043e032d0f73d9777e05a233e` |
| venue impl | 23047 | `0x2a6739eab37f95c3162632c17053af1ab59341ee5dfae8d1fc7f1670d1d0461e` |
| `PrioUpdateRegistry` | 4085 | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` |
| vault | 24566 | `0x6cc0ac7c7ce798f2c10a333c81be31fb1c0ad8d0dff1143bc09fd3530af9be87` |

任一 hash / 长度变化都应视作潜在升级，重跑公式对拍。

Token（decimals 实测）：

| 符号 | 地址 | decimals |
|---|---|---:|
| USDC | `0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48` | 6 |
| WETH | `0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2` | 18 |
| USDT | `0xdAC17F958D2ee523a2206206994597C13D831ec7` | 6 |
| WBTC | `0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599` | 8 |
| AAVE | `0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9` | 18 |
| UNI | `0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984` | 18 |
| LINK | `0x514910771AF9Ca656af840dff83E8264EcF986CA` | 18 |
| cbBTC | `0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf` | 8 |
| DAI | `0x6B175474E89094C44Da98b954EedeAC495271d0F` | 18 |

`getPairs()` 返回 `address[2][]`（18 个 pair，已用 ABI 解码确认）：

```text
USDC/WETH   WETH/USDT   WBTC/USDC  WBTC/USDT  WBTC/WETH  AAVE/USDC
AAVE/USDT   UNI/USDC    UNI/USDT   USDC/USDT  LINK/USDT  LINK/USDC
USDC/cbBTC  cbBTC/USDT  DAI/USDC   DAI/USDT   DAI/WETH   WBTC/DAI
```

pair 以 `token0 < token1` 的地址排序进入 lane 计算；**协议语义的 base/quote
方向**与地址排序无关（例：USDC/WETH 的 token0 是 USDC，但 WETH 是 base）。
定价公式按排序后的 `token0/token1` 方向分两支，**不能**按"卖 base / 买 base"
去套。

## 2. 对外接口与权限

### 2.1 selector

| selector | 签名 | 作用 |
|---|---|---|
| `b6466384` | `quote(address,address,uint256)` | exact-in 报价，返回 `amountOut` |
| `7ae84825` | `quoteFillable(address,address,uint256)` | 返回 `(amountIn', amountOut)`；`amountIn` 截到上限 |
| `7020df95` | `quoteExactOut(address,address,uint256)` | 给定 out 求 in（见 §4.3） |
| `9908fc8b` | `swap(address,address,uint256,uint256,address,uint256)` | exact-in swap（tokenIn,tokenOut,amountIn,minAmountOut,recipient,deadline） |
| `2822bb06` | `swapExactOut(address,address,uint256,uint256,address,address,uint256)` | 给定 amountOut（见 §4.3） |
| `ae131deb` | `isActive(address,address)` | 活跃/存在性查询（确切语义待复核） |
| `767eb5ef` | `getPairs()` | `address[2][]`，当前 18 对 |
| `e1e212e1` | `pairOf(address,address)` | 返回 `(lane, 1)`；token 排序后算 lane |
| `386971cb` | `maxBalance(address)` | 单 token 配置上限（owner 可设） |
| `eb681e62` | `tokenBudget(address)` | 返回 `(uint32 blockNo, uint112 cap, uint112 amount)` |
| `1d47e4a3` / `8d56cc9c` | `setTokenCap(address,uint256)` / `setMaxBalance(address,uint256)` | owner-only |
| `7b103999` / `fbfa77cf` | `registry()` / `vault()` | 地址 getter |
| `a9114b0f` | `PrioUpdateRegistry.updateState(address target,uint256 lane,uint32 updateTimestamp,uint256[] slots)` | updater 写价格状态 |

`Swapped` 事件 topic0（已用 keccak 核对）：
`0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d`；
签名为 `Swapped(address sender,address tokenIn,address tokenOut,uint256 amountIn,uint256 amountOut,address recipient)`，
前三个地址字段为 indexed（调研 trace 观测）。

### 2.2 权限 / 管理面（已观察到的部分）

- `owner`/`pendingOwner` 两段式转移；owner 可 `setMaxBalance`、`setTokenCap`、
  `addUpdater`/`removeUpdater`；`updaters()`、`isUpdater` 可读。
- **价格状态只存在 `PrioUpdateRegistry`**：updater 调
  `updateState(venue, lane, block.timestamp, [slot0])` 覆盖；Jolt 自己不写
  slot0，swap 也不改写 slot0（swap 只改 vault 余额和 tokenBudget）。
- `quote`/`swap` 的货币结算走 vault；vault 的 `0x12d7435a` 是配置 getter，
  `0xff87daea` 是 swap 结算调用（§7）。
- 未发现/未验证 pause selector；`isActive` 语义待确认。updater 变更、
  `PairRemoved`、maxBalance/tokenCap 的事件已解析（见 §8）；
  pair 新增/重排的 event 尚未确认。**不能仅凭 `isActive` 做报价新鲜度 gate。**

## 3. 状态模型

### 3.1 `PrioUpdateRegistry` lane

```text
laneIndex = keccak256(abi.encode(token0, token1))          // token0 < token1
laneBase  = keccak256(abi.encode(
                keccak256("PrioUpdateRegistry.lane"), venue, laneIndex))
word      = (updateTimestamp << 224) | (numSlots << 216) | slot0
```

- `numSlots = 1`，`slot0` 占低 216 bit。
- 买卖两个方向共用同一条 lane（`pairOf` 双向同 lane；`pairOf` 的 lane
  与 `keccak256(abi.encode(USDC,WETH))` 一致，已实测）。
- `updateTimestamp` 是 32-bit 秒级时间戳。
- `PrioUpdateRegistry.MAX_UPDATE_AGE() == 0` 且
  `MAX_UPDATE_LEAD_TIME() == 0` ⇒ **`updateTimestamp` 必须等于
  `block.timestamp`**，否则 quote/swap revert `Inactive()` (`0x2e8acb0d`)。
- update 不是每块必然发生（本次检查时多条 lane 的 timestamp 落后当前块；
  直接 `eth_call quote` 返回 `0x2e8acb0d`）。**没有该块的新 update 时，
  不能用上一块的 slot0 充数。**
- quote 里的 registry 调用是 selector `16c83adc` 的
  `getState(bytes32 laneIndex,uint32 minTimestamp,uint32 maxTimestamp)`；
  trace 传入的是 `(lane, block.timestamp, block.timestamp)`，返回
  `(uint32 updateTimestamp, uint256[] slots)`（`slots[0]` 即 216-bit slot0）。
- quote 的固定外部读取顺序（trace）：
  1. `registry.getState(...)`（拿 lane word / 校验 timestamp）
  2. `tokenIn.balanceOf(vault)`
  3. `tokenOut.balanceOf(vault)`
  4. `vault.0x12d7435a(tokenIn,tokenOut)`（返回 40e18，见 §3.3）

### 3.2 slot0 的 216-bit 位域

字段名是逆向时的临时命名（非官方名）。**`f160/f82/f44` 是三个十进制缩放指数**
（`debug_traceCall` 里实际执行 `10^e`）：`X` 要乘 `10^f160`，`f90` 乘
`10^f82`，`f52` 乘 `10^f44`。下面 §4/§5 的公式已经按这个语义修正。

| bit | 宽 | 名称 | 含义 / 实测（前期样本 `0x00cb…`） |
|---|---:|---|---|
| 168..215 | 48 | `X` | 中间价键；`mid ≈ 1e21 / X`（1e18 标定约定）；样本 `223217672396540` |
| 160..167 | 8 | `f160` | `X` 的十进制缩放指数：`X_s = X * 10^f160`；样本 `33` |
| 140..159 | 20 | `f140` | 基础 delta / spread，×1e12；样本 `875` → `8.75e14` |
| 120..139 | 20 | `f120` | 冲击系数，×1e12；样本 `1105` |
| 90..119 | 30 | `f90` | 容量分子基数：`r = f90 * 10^f82`；样本 `758144845` |
| 82..89 | 8 | `f82` | `f90` 的十进制缩放指数；样本 `13` |
| 52..81 | 30 | `f52` | 容量分母基数，见 `q = X_s * f52 * 10^f44 // 1e36`；样本 `815872562` |
| 44..51 | 8 | `f44` | `f52` 的十进制缩放指数；样本 `3` |
| 24..43 | 20 | `f24` | 折扣：`B = 1e18 - f24 * 1e12`；样本 `300000` → `B = 0.7e18`；在 flavour B 家族使用（见 §4.2） |
| 4..23 | 20 | `f4` | spread 上限 `cap = f4 * 1e12`；样本 `1500` → `1.5e15` |
| 0..3 | 4 | `f0` | 模式位：三个稳定币 pair 为 8，只允许 flavour_B 方向报价，另一方向链上 revert 0xc7eb3784；其它 pair 为 0。**flavour_B 随库存/价格位变化，不是固定 token0→token1**：如块 26762913 DAI/USDC 只允许 USDC→DAI、USDC/USDT 只允许 USDC→USDT |

`slot0` 样本（hex，216 bit）：
`0x00cb03ea121efc210036b00451b4c17d34370a13a3203493e0005dc0`。
解出的字段值：`X=223217672396540, f160=33, f140=875, f120=1105,
f90=758144845, f82=13, f52=815872562, f44=3, f24=300000, f4=1500`。

> 同一时刻 updater 可以为不同 pair 写不同的 slot0 配置（实测 X/f120/f90/f52 等
> 各 pair 不同）；不要把某个 pair 的字段集当常量。字段取值合法性/配置切换规则
> 也没有完全逆向出来。

### 3.3 不参与报价的两个状态

**vault 常量 `0x12d7435a(tokenIn,tokenOut)`**：所有 pair 都返回 `40e18`。
quote 与 swap 都会读它，但 hook 试验把返回值改成 `0 / 1 / 1e24` 后
quote/swap 输出都不变。用途疑为容量/风控配置；**不要把它加入本地定价**。

**`tokenBudget(address)`**：storage word

```text
word = blockNo(uint32) | cap(uint112) | amount(uint112)
     = (amount << 144) | (cap << 32) | blockNo
```

- `quote / quoteFillable / quoteExactOut / swap` 的限额**不使用它**；
  实测 `amount` 已在 1.147e21 时仍能 swap(1e22)。
- swap 内会写两次：`blockNo ← block.number`，`amount ←` 成交后的金库余额快照
  （out 侧 `balOut − amountOut`，in 侧为旧 `balIn`，观测未加 amountIn）。
- `cap` 默认 `2^112−1`；owner 可 `setTokenCap`。它只是链上账本/告警字段。

**`maxBalance(token)`**：owner 可设的 token 上限；`maxBalance=0` 在实测中
**表现为不设上限**：`quoteFillable(USDC→WETH, 1e11)` 原样返回 `1e11`
（而 USDC 的 `maxBalance=0`）。`quoteFillable` 还会受 **tokenOut 的 vault
余额**约束（见 §6.4），不能只用 `maxBalance − vaultBalance` 解释。

## 4–5. exact-in 定价（v10）

### 4.1 公共定价量

```text
B = 1e18 - f24*1e12

forward:
  Z = Xs * bal1 // 1e36
  Bp = Z + bal0
  u = Z, w = bal0, outdiv = Xs

reverse:
  Z = bal0 * xi // 1e36
  Bp = bal1 + Z
  u = bal1, w = Z, outdiv = xi

t  = Bp * r // (q + r)      // floor
v_ = Bp * q // (q + r)      // floor
u1 = u + t;  w1 = w + v_
diff = u1 - w1              // signed，可负
P    = abs(diff) // 2       // 注意：先 abs 再整除 2
neg  = diff < 0

flavour_B = (forward and not neg) or ((not forward) and neg)

k        = P * f120 * 1e12 // Bp
spread   = f140 * 1e12 + k
cap      = f4 * 1e12
clamped  = cap > 0 and spread > cap     // f4=0 表示无 cap
```

`flavour_B` 是 B 折扣家族：forward 当 p≥0、reverse 当 p<0 时带 B；
另一支 flavour NB 无 B 折扣（用 `B=1e18` 等价）。

### 4.2 v10 统一 exact-in 公式（Rust `quote_v9(forward)`）

所有除法 floor；`ceil(a/b) = (a+b-1)//b`。`precision(x) = x // 1e5`。

#### 4.2.1 flavour B、非 clamped

```text
S1 = P * f140 * 1e12 // 1e18
S2 = P * (k + 1) // (2*1e18)
bpart = ceil( B * (S1 + S2 + 2) / 1e18 )
T = P + bpart + P//1e5 + 1

if amt <= T:                                          // B-low
    x0A = 1e18 + 1e13 + B*(f140*1e12 + k)//1e18
    ci  = 2 * (B*f120*1e12 // 1e18)
    D   = amt * ci * 1e18 // Bp
    if D < x0A*x0A:
        W = isqrt(x0A*x0A - D)
        x = amt * 2e18 // (x0A + W)
    else:
        x = amt * 1e18 // x0A
    loop(<=24):
        q2 = ceil(x*f120*1e12 / Bp)
        t1 = ceil(x*f140*1e12 / 1e18)
        t2 = ceil(q2*(2P - x)/2e18) if 2P > x else 0
        vv = x + ceil(B*(t1+t2)/1e18)
             + 2*(x-P) if x>P else 0
             + ceil(x*1e13/1e18)
        if vv <= amt: break
        x -= vv - amt
else:                                                 // B-high
    x0B = 1e18 + 1e13 + f140*1e12
    d   = (amt-T) * 2*f120*1e12*1e18 // Bp
    W   = isqrt(x0B*x0B + d)
    x   = P + 2*(amt-T)*1e18 // (x0B + W)
    loop(<=24):
        y = x - P
        q2y = ceil(y*f120*1e12 / Bp)
        vv = x + bpart
             + ceil(y*f140*1e12 / 1e18)
             + ceil(q2y*y / 2e18)
             + ceil(x*1e13 / 1e18)
        if vv <= amt: break
        x -= vv - amt
```

**注意**：v10 中 `bpart` 是 ceil，`T` 和 B-high `v` 不再额外 +1。
注意 +1 的写法会差 1 个内部单位。

#### 4.2.2 flavour NB、非 clamped

普通 NB（不满足下面的饱和分支时）：

```text
x0 = 1e18 + 1e13 + f140*1e12 + k
d  = amt * 2*f120*1e12*1e18 // Bp
W  = isqrt(x0*x0 + d)
x  = 2*amt*1e18 // (x0 + W)
loop(<=24):
    q2 = ceil(x*f120*1e12 / Bp)
    vv = x + ceil(x*f140*1e12 / 1e18)
         + ceil(q2*(2P + x) / 2e18)
         + ceil(x*1e13 / 1e18)
    if vv <= amt: break
    x -= vv - amt
```

v10 新增：**NB 的 cap 饱和点 X0 在 P 之外（X0>P）**：

```text
ks   = cap - f140*1e12                  // >0 时
X0   = ceil(ks * Bp / (f120*1e12))
if X0 > P:
    d0   = X0 - P
    Slin = ceil(d0*f140*1e12 / 1e18)
    Sq   = ceil(d0*(X0+P)*f120*1e12 / (2*Bp*1e18))
    Sfee = ceil(d0*1e13 / 1e18)
    Tn   = d0 + Slin + Sq + Sfee
    if amt > Tn:
        x = d0 + (amt-Tn)*1e18 // (1e18 + 1e13 + cap)
        return x*1e36 // outdiv
    // else 继续上面的普通 NB 二次式
```

#### 4.2.3 clamped 分支（cap>0 且 spread>cap，无 sqrt）

flavour B（`ks = cap - f140*1e12`）：

```text
if ks > 0:
    X0 = ceil(ks*Bp / (f120*1e12))
    D0 = P - X0
    S1c = D0*cap // 1e18
    A = B*(S1c + 1)//1e18 + 1
    T1 = D0 + A + D0//1e5 + 1
    if amt <= T1:   // low：嵌套 ceil
        x0 = 1e18 + 1e13 + B*cap//1e18
        x  = amt*1e18 // x0
        loop:
            vv = x + ceil(B*ceil(x*cap/1e18)/1e18)
                 + 2*(x-P) if x>P else 0
                 + ceil(x*1e13/1e18)
            if vv <= amt: break
            x -= vv-amt
    else:           // high：D0/X0 截断积分
        y = amt - T1
        x0 = 1e18 + 1e13 + B*cap//1e18
        ci = 2*(B*f120*1e12//1e18)
        d = y*ci*1e18 // Bp
        W = isqrt(x0*x0 - d)         // 减
        x = D0 + 2*y*1e18 // (x0 + W)
else:               // f140*1e12 > cap（ks<=0）
    A = B*(P*cap//1e18 + 1)//1e18 + 1
    T1 = P + A + P//1e5 + 1
    if amt <= T1:
        x = amt*1e18 // (1e18 + 1e13 + B*cap//1e18)
    else:
        x = P + (amt-T1)*1e18 // (1e18 + 1e13 + cap)
```

flavour NB：

```text
x0 = 1e18 + 1e13 + cap
x  = amt*1e18 // x0
loop:
    vv = x + ceil(x*cap/1e18) + ceil(x*1e13/1e18)
    if vv <= amt: break
    x -= vv - amt
```

#### 4.2.4 输出

```text
forward: out = x * 1e36 // Xs
reverse: out = x * 1e36 // xi
```

循环上限 24 次；判断是 `vv <= amt`，**不是 `==`**。


### 4.3 exact-out：`quoteExactOut` / `swapExactOut`（v2）

`quoteExactOut` **不是**反解 `quote(in)`。它直接把 `out` 换成内部坐标 `x`，
再调 exact-in 里同一个成本函数 `v(x)`：

```text
outdiv = Xs (forward) | xi (reverse)
x      = ceil_div(out * outdiv, 1e36)
amountIn = v(x)
```

因为 `x` 是 ceil、`v` 内部又用 ceil，所以返回的 in 可能比“满足 quote(in)>=out 的
最小 in”小 0~5 个 wei。不能改用二分反解 quote 去替代。

公共量走 §4.1 的同一份 ctx：`q/r`（按方向缩放后的整数）、`P=|diff|//2`、
`B/f140t/f120t/cap`、`flB`（flavour_B）以及 `clamped = cap>0 && (f140t+k)>cap`。
`fee(x)=ceil(x*1e13/1e18)`；`q2=ceil(x*f120t/Bp)`。

用 `X0 = ceil(ks*Bp/f120t)`（当 `ks=cap-f140t>0`）。`x` 的分段：

```text
A  flavour B, 未 clamped, x <= P:
   t2 = ceil(q2*(2P-x)/2e18) if 2P>x else 0
   v  = x + ceil(B*(ceil(x*f140t/1e18)+t2)/1e18) + fee(x)

B  flavour B, 未 clamped, x > P:
   S1=P*f140t//1e18; S2=P*(k+1)//(2e18); bpart=ceil(B*(S1+S2+2)/1e18)
   y=x-P; q2y=ceil(y*f120t/Bp)
   v=x+bpart+ceil(y*f140t/1e18)+ceil(q2y*y/2e18)+fee(x)

C  flavour NB, 未 clamped, 普通 (x<=d0 或 X0<=P):
   v=x+ceil(x*f140t/1e18)+ceil(q2*(2P+x)/2e18)+fee(x)

D  flavour NB, 未 clamped, X0>P 且 x>d0=X0-P:
   c1=ceil(d0*f140t/1e18); q2d=ceil(d0*f120t/Bp)
   c2=ceil(q2d*(P+X0)/2e18)
   v=x+c1+c2+ceil(cap*(P+x-X0)/1e18)+fee(x)

E  clamped, flavour NB:
   v=x+ceil(x*cap/1e18)+fee(x)

clamped flavour B（v2：按 w=x-D0 分四段）:
   D0 = P - X0
   w  = x - D0
   K0 = ceil(D0*cap/1e18)
   K  = ceil(X0*f140t/1e18)+ceil((ks+1)*X0/2e18)+K0
   ks = cap - f140t

   G0 | w <= 0 (x <= D0):
      v=x+ceil(B*ceil(x*cap/1e18)/1e18)+fee(x)

   G1 | 0 < w <= X0:
      t1=ceil(w*f140t/1e18); q2=ceil(w*f120t/Bp)
      t2=ceil(q2*(2X0-w)/2e18)
      v=x+ceil(B*(K0+t1+t2)/1e18)+fee(x)

   G2 | X0 < w <= 2X0 (P < x <= P+X0):
      y=x-P; t1y=ceil(y*f140t/1e18); q2y=ceil(y*f120t/Bp)
      t2y=ceil(q2y*y/2e18)
      v=x+ceil(B*K/1e18)+t1y+t2y+fee(x)       // B 只乘 K

   G3 | w > 2X0:
      v=x+ceil(B*K/1e18)+ceil(X0*f140t/1e18)
        +ceil((ks+1)*X0/2e18)+ceil(cap*(w-2X0)/1e18)+fee(x)
```

`quoteExactOut` 校验顺序（与 exact-in 不同）：

```text
out == 0                                   → ZeroAmount()
out > balOut                               → InsufficientBalance()
计算 amountIn = v(ceil(out*outdiv/1e36))
amountIn > maxBalance(tokenIn) - balIn     → MaxBalanceExceeded(limit, amountIn)
```

`swapExactOut` selector `2822bb06`，7 参：

```text
swapExactOut(tokenIn, tokenOut, amountOut, maxAmountIn, recipient, refundTo, deadline)
```

校验顺序（越靠前越先触发）：
1) deadline < block.timestamp → Expired() (203d82d8)
2) amountOut == 0 → ZeroAmount() (1f2a2005)
3) amountOut > balOut → InsufficientBalance() (f4d678b8)
4) amountIn > maxBalance−balIn → MaxBalanceExceeded (aa9aa28d, args: limit, amountIn)
5) maxAmountIn < amountIn → 0xce8c6762 (args: maxAmountIn, amountIn)
6) 结算

结算：vault.ff87daea(tokenIn,tokenOut,amountIn,amountOut,recipient) 后，
tokenIn.transfer(refundTo, maxAmountIn−amountIn)；写 tokenBudget（5 slots）、
emit Swapped。exact-in swap 没有这笔 refund。

验证：用 stateOverride 把 fixture 非稳定 pair 的 slot0.f0 改为 8 后，reverse 的 quote 与 quoteExactOut 都 revert `0xc7eb3784`（2026-12-28 synthetic 链上验证）。

2027-01-02 真实数据修正：`f0 & 8` 的门禁是**方向必须为 flavour_B**，不是「禁止 reverse」。块 26762913 的 Titan lane word：DAI/USDC 允许 USDC→DAI（1e6 USDC → 999964000000000000 DAI），DAI→USDC revert `0xc7eb3784`；USDC/USDT 允许 USDC→USDT（1e6 → 1000994），USDT→USDC revert `0xc7eb3784`。两侧与本地 `quote_exact_in` 逐 wei 相等。

2026-12-28 synthetic 验证：把 f4 改成 500（f140=875 → ks=cap−f140<0）后，链上 quoteExactOut(quoteExactIn(amt)) 在 4 个 amt 上完全回到原 amt；rust `quote_exact_out` 的 `ks<=0 → x0=0,d0=P` fallback 也逐点相等。

## 6. 约束、边界、失败顺序

### 6.1 quote 的检查顺序（trace）

```text
1. amt == 0                          → ZeroAmount()
2. amt > maxBalance(tokenIn) − vaultBalance(tokenIn)
                                      → MaxBalanceExceeded(limit, amt)
3. 计算 out；out == 0                → ZeroAmount()
4. out > vaultBalance(tokenOut)      → InsufficientBalance()
5. 返回 out
```

即 quote 也会 **revert**，不是返回 0（与 Goliath 的 view 语义不同）。
`swap()` 在此基础上追加：

```text
minAmountOut > out → InsufficientOutput(minAmountOut, out)
deadline < block.timestamp → Expired()
```

如果同时多个条件失败，准确的检查先后以 trace 为准（上为观察顺序）。

### 6.2 错误 selector

| selector | 错误 | 触发 |
|---|---|---|
| `2e8acb0d` | `Inactive()` | lane 的 `updateTimestamp != block.timestamp` |
| `1f2a2005` | `ZeroAmount()` | `amountIn == 0`，或算出的 `amountOut == 0` |
| `f4d678b8` | `InsufficientBalance()` | `out > vault tokenOut 余额` |
| `aa9aa28d` | `MaxBalanceExceeded(uint256,uint256)` | `amt > limit` |
| `a86b6512` | `InvalidParams()` | slot0 字段组合非法（如容量相关为 0） |
| `2c19b8b8` | `InsufficientOutput(uint256,uint256)` | swap 的 `minAmountOut > out` |
| `203d82d8` | `Expired()` | swap 的 `deadline < block.timestamp` |
| `8f51c8e6` | 未命名 | slot0 高位（X）为 0 等异常（待确认） |
| `666a2814` | `StaleUpdate()` | registry 内部时间窗不满足 |

### 6.3 `quoteFillable` / `quoteExactOut`

- `quoteFillable`: 返回 `(amountIn', amountOut)`，会截断 `amountIn`。
  它既受 `maxBalance(tokenIn) − vaultBalance(tokenIn)` 约束，也受
  **tokenOut vault 余额**约束。样本：`UNI→USDC,1e24` →
  `(48476695088823861135030, 216967563651)`（截到 maxBalance 上限）；
  `USDC→UNI,1e9` → `(18625950, 4090972249025681927)`（截到 vault 的 UNI
  余额附近）；`USDC→WETH,1e11`（maxBalance(USDC)=0）→ amountIn 原样 `1e11`。
  精确的截断/搜索算法未对拍；**不要按"只按 maxBalance 截断"实现。**
- `quoteExactOut`: 见 §4.3（`x=ceil(out*outdiv/1e36)` 后直接 `v(x)`；不是
  二分反解 quote，可能比严格最小 in 小 0~5 wei）。
- `swapExactOut`: 7 参，含 `maxAmountIn`/`refundTo` 退款语义，见 §4.3。

### 6.4 `maxBalance == 0` 与 quoteFillable

`maxBalance(UNI)=48480006903652556906883`，`maxBalance(USDC)=0`。
实测 `quoteFillable(USDC→WETH, amountIn=1e11)` 返回的 `amountIn` 仍是
`1e11`（没有被截断），说明 **0 在行为上就是不设 token 上限**（即使内部是
unchecked 回绕，对任何可行 amount 也等价）；**不要添加 "maxBalance==0 ⇒
禁止" 的 gate**。

另一个实测：`quoteFillable(USDC→UNI, 1e9)` 返回
`(18625950, 4090972249025681927)`；amount 被压到约 18.6 USDC，对应的 out
≈ vault 的 UNI 余额 4.09e18。也就是说 quoteFillable 还会按 **tokenOut 的
vault 余额**截断输入（不是只按 `maxBalance − vaultBalance`）。它的精确
截断/搜索算法仍未对拍；但 `maxBalance=0` 本身不再有歧义。

## 7. swap 执行路径

输入 `(tokenIn, tokenOut, amountIn, minAmountOut, recipient, deadline)`：

```text
1. registry.getState(...)                        // timestamp != now → Inactive
2. tokenIn.balanceOf(vault), tokenOut.balanceOf(vault)
3. vault.0x12d7435a(tokenIn, tokenOut)           // 40e18，占位读取
4. 按 §4 公式算 out（与 quote 一致）
5. 检查 ZeroAmount / MaxBalanceExceeded / InsufficientBalance /
   InsufficientOutput / Expired
6. vault.0xff87daea(tokenIn, tokenOut, amountIn, amountOut, recipient)
7. tokenBudget 写回（每个 token 两次 SSTORE）
8. emit Swapped(sender indexed, tokenIn indexed, tokenOut indexed,
                amountIn, amountOut, recipient)
```

- 结算全在 vault；trace 未见 swap 直接调 ERC20 `transfer`。
- **没有"同块第二次 swap 用旧价"的问题**：每次 swap 都会重新读取余额并重算
  （slot0 同块不变）；但 vault 余额变化本身是定价输入，所以同块后续 swap
  的报价会变（库存反馈）。
- swap 不会改 slot0；报价更新走 registry 的 `updateState`。
- `tokenBudget` 的写只是账本，不影响价格/限额。

## 8. 状态同步视角（给 AMMS 实现的范围）

| 量 | 来源 | 更新方式 / 备注 |
|---|---|---|
| `updateTimestamp` + `slot0` | `PrioUpdateRegistry` lane word（**Titan v2 stateOverride 主源**） | updater `updateState` 写；**tx 无日志（receipt logs=0）**；用 Titan `venue.stateOverride[registry].stateDiff[laneBase]` 取 lane word，**必须用目标块时间做 gate** |
| `bal0`, `bal1` | vault 的 ERC20 `balanceOf` | swap 会改；ERC20 `Transfer`（vault 作 from/to）可订阅；也读 `balanceOf` 做快照 |
| `tokenBudget` | venue getter | 只落库/监控，不参与定价 |
| `maxBalance(token)` | venue getter | owner 可改；有 `MaxBalanceSet(address,uint256)` event（topic `0x8bec…`） |
| `tokenBudget.cap` | venue getter | owner 可改；有 `TokenCapSet(address,uint256)` event（topic `0xb0e1…`） |
| updater 白名单 | venue 的管理函数 | `UpdaterAdded(address)` / `UpdaterRemoved(address)` event 已解析 |
| registry/vault 地址、pair 列表 | 初始化/维护 | `PairRemoved(address,address)` 已解析；pair 新增/重排的 event 尚未全部确认 |

- **新鲜度是时间戳等式，不是 `last_synced_block`**：
  `updateTimestamp == block.timestamp`；没有该块 update 时链上直接 `Inactive`。
  不能用上一块 slot0 或本地块水位降级报价。
- `quote`/`swap` 先做 `Inactive` 检查，再做数值计算；本地模型应把纯数学
  入口与"可执行报价 gate"分开。
- **`updateState` 没有 event**：已核对的 Jolt 更新 tx（block 26,707,166,
  tx `0x0b11d5f3…8186`）成功且 receipt **0 logs**；calldata 是
  `updateState(address target=venue, uint256 lane, uint32 updateTimestamp,
  uint256[] slots)`（最后 `slots=[slot0]`）。因此不能靠 event 监听价格：
  需要按块读 registry lane（`eth_getStorageAt` 批量）或消费 tx/块 trace。
- `Swapped` logs 与 ERC20 `Transfer` logs 都实际存在：在 block
  26,707,166..26,707,293 范围内查到 9 条 `Swapped`、78 条涉及 vault 的
  `Transfer`，可用于余额/成交事件通道。`MaxBalanceSet`/`TokenCapSet`/
  `UpdaterAdded`/`UpdaterRemoved`/`PairRemoved` 的 event topic 已解析；
  `setMaxBalance`/`setTokenCap` 的函数体确实 emit 对应事件。
- **已确认 Jolt 是 Titan v2 venue**（2026-12-25 `titan_getPammVenues`）：
  `maker="Jolt"`、`quoteAddress=0xc72F…`，`assetPairs` 14 对、`pairSequences` 14 个、
  `slot=15948255`、`blockNumber=26707488`；`stateOverride[registry].stateDiff`
  的 14 个 key 经计算正好是这 14 对的 laneBase（`keccak(abi.encode(namespace,venue,laneIndex))`）。
  因此价格主源应走 Titan v2 的 stateOverride，而不是轮询；14 对之外 getPairs 的 4 对
  没有 Titan 快照（不能报价）。该 stateOverride 只覆盖 lane word；vault 余额仍需
  ERC20 读取/Transfer+快照维护。
  注意这条快照里 word 的 `updateTimestamp=0x6b2e66bf=1798203071`，而
  `slot` 对应的块时间 `1606824023+12*slot=1798203083` 不相等 → 该 slot 下 quote
  会 `Inactive`；必须做时间相等 gate，不能见到 Titan 快照就当新鲜。
- **前期没有确认 Jolt 是否走 Titan v2 venue/stateOverride——已确认，见上。**
- slot0 的所有字段都是 updater 可写的动态配置；本次已观察到价格字段和
  `f160/f82/f44` 在上一次 update 之后变化。维护任务必须做链上 lane 的快照
  rebase/对比，不能只监听 swap。

## 9. 当前状态

当前 exact-in 公式与实现见 §4–5；exact-out (quoteExactOut) 的 v(x) 分段实现见 §4.3。
swapExactOut 的合约语义见 §4.3；vault 结算、tokenBudget 写回、事件发射等执行副作用属于 out-of-scope（amms-rs 只做报价/定价）。

## 10. 数值校验基线（前期样本）

样本常量：

```text
slot0             = 0x00cb03ea121efc210036b00451b4c17d34370a13a3203493e0005dc0
bal0(UNI)         = 3311814828695771853
bal1(USDC)        = 864920169342
maxBalance(UNI)   = 48480006903652556906883
```

| 调用 | 结果 |
|---|---:|
| `quote(UNI→USDC, 1e15..1e21)` | 4477 / 44770 / 447700 / 4477006 / 44770068 / 447700764 / 4477015708 |
| `quote(UNI→USDC, 7e21)` | 31339486142（分支 A） |
| `quote(UNI→USDC, 1e22)` | 44768170102（分支 B） |
| `quoteFillable(UNI→USDC, 1e24)` | `(48476695088823861135030, 216967563651)` |
| `quoteExactOut(UNI→USDC, 4477006)` | `999999830104345647` |
| `quote(USDC→UNI, 1e6)` | `223010079961211217` |
| `quote(USDC→UNI, 1..3)` | revert `ZeroAmount (1f2a2005)` |
| `swap(UNI→USDC, 1e18, min=4477006, dl=now+100)` | ok，out=4477006；写 2 个 tokenBudget |
| `swap(..., min=4477007)` | revert `InsufficientOutput(4477007,4477006)` |
| `swap(..., dl=now−1)` | revert `Expired()` |
| `swap(amt=maxBal−bal+1)` | revert `MaxBalanceExceeded(limit, amt)` |
| `swap(amt=0)` | revert `ZeroAmount()` |
| `quote(amt=maxBal−bal+1)` | revert `MaxBalanceExceeded(...)` |
| `quote(vault tokenOut 余额不足)` | revert `InsufficientBalance()` |
| `quote(slot0 时间戳=ts−12)` | revert `Inactive()` |

> 以上是**旧 slot0/旧余额**基线；可复现。一般化后的公式（含 `f160/f82/f44`
> 指数与 `u<w` 分支）见 §4/§5；本轮 13 个 pair 的对拍记录在
> [`internal.md`](internal.md) §2.7。剩余取整/`j` 问题见 §9。
> 本仓 `docs/` 暂未导入 jolt_evm.py / jolt_ref.py 等调研脚本（后续实现阶段
> 需把 fixture 和对拍脚本落进 `tests/jolt_prop/`）。
