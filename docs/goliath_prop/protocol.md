# GoliathAMM propAMM 协议机制（Ethereum 主网）

> 本文描述 **Ethereum 主网** 的 GoliathAMM。模块实现见
> [`implementation.md`](implementation.md)，逆向与对拍证据见
> [`internal.md`](internal.md)。横向索引见 [`../propamm_protocols.md`](../propamm_protocols.md)。

## 1. 身份、调用链与版本指纹

GoliathAMM 是单做市商 propAMM。顶层 `GoliathAMM` 只是路由/注册表；
**每个交易对**有一个独立 `Vault`（持有库存、只允许 router 调用 swap）和一个
独立 `PriceEngine`（slot0 存"本区块有效"的报价快照）。`Vault` 和 `PriceEngine`
没有公开源码；`GoliathAMM` 本身经 Sourcify 验证。

| 角色 | 地址 |
|---|---|
| `GoliathAMM`（router、`getPairs/getVault/quote/swap`、`Swapped` emitter） | `0x4367985A63063fc970b009c6E599e9225181f551` |
| `Updater`（调用 `PriceEngine.updatePrice` 的白名单合约） | `0x3bfd45d8b30948beea1610f8338a4076c88cba62` |
| USDC/WETH vault | `0x93bf01ce743579f928d30d05695824886bd5f37a` |
| USDC/WETH priceEngine | `0x5f16633c2a621e22ca7eb3e77458fa748b14fab4` |
| WETH/USDT vault | `0x0251960c811980893bae0ae4a144cfd7c509c569` |
| WETH/USDT priceEngine | `0xb0b0c665e91c77caf6c593552392ca0de7f31c79` |
| WBTC/USDC vault | `0x0c6282be8b475e8c13a81c32a7dae00c4f79c92a` |
| WBTC/USDC priceEngine | `0xf7a7f3ddf45460ecc8d84a5b55547c8abd6656e0` |
| WBTC/USDT vault | `0x17167ac4dbf5577bad9751b8a5a3c29c9ba04285` |
| WBTC/USDT priceEngine | `0x1ed30d91ba249d922146ef725f723480c480dd94` |

> 早期调研记录中的 WBTC/USDT priceEngine 写成 `…dd940`（多一位）；链上
> `vault.slot1` 指向 `0x1ed30d91ba249d922146ef725f723480c480dd94`，该地址
> 才有代码与 slot0。本仓库一律使用后者。

Token：

| 符号 | 地址 | decimals |
|---|---|---:|
| USDC | `0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48` | 6 |
| USDT | `0xdac17f958d2ee523a2206206994597c13d831ec7` | 6 |
| WETH | `0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2` | 18 |
| WBTC | `0x2260fac5e5542a773aa44fbcfedf7c193bc2c599` | 8 |

`getPairs()` 返回的 pair 为地址排序 `token0 < token1`；**协议语义上的 base / quote
不是地址排序**：base 是 WETH/WBTC，quote 是 USDC/USDT。当前四对：

```text
USDC/WETH  -> token0=USDC, token1=WETH, base=WETH, quote=USDC
WETH/USDT  -> token0=WETH, token1=USDT, base=WETH, quote=USDT
WBTC/USDC  -> token0=USDC, token1=WBTC, base=WBTC, quote=USDC
WBTC/USDT  -> token0=USDT, token1=WBTC, base=WBTC, quote=USDT
```

### 1.1 源码验证与升级指纹（2026-12-25 复核）

`GoliathAMM` 经 Sourcify 验证：

- `contracts/propamm/Main_PropAmmV2.sol:GoliathAMM`，solc `0.8.37+commit.f401782d`，
  optimizer(runs=200, enabled=false)，`IPropAMM` 事件/接口来自同一验证包；
- 部署逻辑是 direct contract（无 proxy implementation slot），读自身 codehash 即可。

**Titan v2**：`titan_getPammVenues` 返回 `maker="Goliath"`，
`quoteAddress=0x4367985a63063fc970b009c6e599e9225181f551`；`stateOverride`
包含四个 PriceEngine 的 slot0 `stateDiff`，以及 `assetPairs` / `pairSequences`
/ `slot` / `blockNumber`。价格主源就是这份 stateOverride。

以下为 `keccak256(runtime bytecode)`，在分析锚点 block **26,693,492** 与复核
head block **26,705,743** 完全相同。任一 hash / 字节码长度变化都应视为潜在升级，
重跑本地公式对比与 `Swapped`/slot0 夹具。

| 角色 | runtime codehash | 长度（bytes） |
|---|---|---:|
| `GoliathAMM` router | `0xe3dfb475308cc6f75387b72e95be6eb958849ca79ac6df51ba0f49f6455b3b7c` | 8562 |
| `Updater` | `0x0c9a87f7bff09f0bd0f535cac599f31ca50d52684bdc72dbc483092bd5a831d2` | 936 |
| USDC/WETH vault | `0x6ebb800cea5aabdd95935c1045899a656d02f21090bd9ff774853596432e6f61` | 4579 |
| WETH/USDT vault | `0xffa0f1d262e51565ca39faf358d626ef03a7b053cb3a42af832c34fe61c58a3e` | 4579 |
| WBTC/USDC vault | `0xc16eb89cacedd439b36b763d8a5111fa115bff35140141526efd873e889762d4` | 4579 |
| WBTC/USDT vault | `0x86c7dfaebf6fd0bda2e556c47f608e61916add75603adde3fdc297b64f412319` | 4579 |
| USDC/WETH engine | `0xbc5f37fb3e892dce631af6fbc9e3dfdd5986d4b0282c45dc896efd2d77b6a110` | 4622 |
| WETH/USDT engine | `0x7302514d0ec0e85bc246578ea87d002e3e787f3a670f98492f962c43b6b72b76` | 4582 |
| WBTC/USDC engine | `0xc8985a3ec24035f1fd79aac896bc497028ad23613af84a402cfaf9aa135eb093` | 4630 |
| WBTC/USDT engine | `0x115a1add1fbd34376487f95435b3cb697b20b19ebd97e066b1a80a62da9b3727` | 4630 |

四个 vault 字节码完全相同（泛用型）；四个 PriceEngine 因编译期常量不同而
字节码长度不同（见 §5 的 cap / 护栏）。

## 2. 调用链

```text
用户/聚合器
  │  (先 transfer tokenIn 给 GoliathAMM —— push-payment)
  ▼
GoliathAMM.quote(tokenIn,tokenOut,amountIn)   view
  ├─ getVault(sorted(token0,token1)) != 0 ?   // 否则 "invalid pair"
  ├─ vault.isActive() ?                       // 否则 "inactive pair"
  └─ vault.quote(tokenIn,tokenOut,msg.sender,amountIn)
       ├─ priceEngine.isActive() == false → return 0
       ├─ price == 0 → return 0
       └─ 本地整数定价 → out > balanceOf(vault, tokenOut) ? 0 : out

GoliathAMM.swap(tokenIn,tokenOut,amountIn,minAmountOut,recipient,deadline)
  ├─ block.timestamp <= deadline
  ├─ vault 存在且 vault.isActive()
  ├─ recipient = recipient==0 ? msg.sender : recipient
  ├─ tokenIn.safeTransfer(vault, amountIn)    // 从 GoliathAMM 自身余额转出
  ├─ balanceBefore = tokenOut.balanceOf(recipient)
  ├─ vault.swap(...)                          // 只允许 GoliathAMM 调用；从 vault 转 tokenOut
  ├─ amountOut = tokenOut.balanceOf(recipient) - balanceBefore
  ├─ require(amountOut >= minAmountOut)
  └─ emit Swapped(sender=msg.sender, tokenIn, tokenOut, amountIn, amountOut, recipient)
```

Vault 的 `swap` 只允许 `GoliathAMM`（否则 `"invalid caller"`）；`quote` 多一个
`sender` 参数但**实测不参与计算**。`swapWithExtraFee` 只在 IVault 接口里声明，
当前四个 vault 的 dispatcher 都没有这个 selector。

`GoliathAMM.quote` 是 view，但会在 vault 不活跃时 revert；直接调用
`Vault.quote` 才会返回 0。这个区别影响链上调用者：走 router 的 quote 在
`expiry <= block.timestamp` 时直接失败，而不是 0。

## 3. 存储布局

### 3.1 Vault（只有两个槽）

| slot | 内容 |
|---|---|
| 0 | `owner`（address） |
| 1 | `priceEngine`（address） |

Vault 没有别的状态：库存就是 ERC20 `balanceOf(vault)`。因此每次成交后
下一次 quote 的库存偏斜/规模冲击会自然变化（同块也串行、无额外缓存）。
owner 可 `setPriceEngine(address)` 热替换；`withdrawToken`、`OWNER()` 同为管理面。
Vault 的 `isActive()` 直接转发 `priceEngine.isActive()`。

### 3.2 PriceEngine slot0（关键打包）

```text
bits [0..127]    A = price   (uint128)
bits [128..191]  B = fee     (uint64, 1e18 定点)
bits [192..255]  C = expiry  (uint64, Unix 秒)
```

`updatePrice(uint256 packed)` 是 `(A << 128) | (B << 64) | C`，只允许 Updater
合约或 owner（`tx.origin` 也检查）调用；**不发事件**。实测更新通常写
`expiry = block.timestamp + 1`，所以 `isActive` 只在写入的那个块内为 true：

```text
PriceEngine.isActive() = expiry > block.timestamp     // 严格大于；expiry == ts 为 false
```

更新是稀疏的（不是每块都有）。`price == 0` 时 `isActive` 仍可能为 true，但
quote 返回 0。

PriceEngine 另有 `updatePrice`、`0xe61cfa2f(address,uint256)`（owner-only
mapping setter，值必须 < 1e17，**不在 quote 路径上**，用途未确认）、
`rescueToken`。`0xac8b0bb9` 的报价主体以 `(tokenIn,tokenOut,amountIn,flagA,
flagB,flagC)` 调用：Vault.quote 用 `(0,1,0)`，Vault.swap 用 `(1,1,1)`；后者
在 amountIn 已经 push 进 vault 后，需要把读到的 `balanceOf(vault)` 减去
amountIn 才等于成交前库存。对本地模拟来说，直接用**成交前余额**即可。

`isActive()` 是本块有效；对于 off-chain 同步，链上 `eth_call` 在下一个区块
读到的几乎必然是过期快照。这是协议特性，不是没有流动性。

## 4. 权限与管理面

- `GoliathAMM`：`OWNER`/`pendingOwner` 两段转移，`addPair(tokenA,tokenB,vault)`
  owner-only。`vault==0` 删除 pair；删除时把 `pairs[]` 最后一个元素搬到被删
  位置再 pop（**顺序会变，不能依赖 getPairs 的顺序**）。`addPair`/删除均
  **不发事件**。
- `GoliathAMM.addPair` 地址排序后写 `getVault[token0][token1]`；替换已有 vault
  时不会重复 push pair。
- `GoliathAMM.recoverToken` owner-only；`swap` 的 `tokenIn` 来自 GoliathAMM
  自身余额，调用者必须先转账，不要求 ERC20 allowance。
- Vault：`OWNER()`、`withdrawToken`、`setPriceEngine` owner-only。
- PriceEngine：`updatePrice` 只接 Updater 或 owner；owner 还可调用 `0xe61cfa2f`
  setter 与 `rescueToken`。
- 没有 pause 开关；活性由 `expiry`/价格决定；不是所有 pair 同时活跃。

## 5. 定价公式（精确整数版）

记号：

```text
base   = WETH 或 WBTC
quote  = USDC 或 USDT
p      = slot0.price (A)        // raw 定点价
B      = slot0.fee   (B)        // 1e18 定点
expiry = slot0.expiry(C)
cap    = 该 PriceEngine 编译期常量（可能不存在）
bal_base, bal_quote = vault 的当前 ERC20 余额 (raw)
amount = amountIn (raw, tokenIn 的最小单位)
```

价格标度：

```text
p = price_human * 10^(18 + d_quote - d_base)
```

例：USDC/WETH（d_base=18,d_quote=6）乘 1e6；WBTC/USDC（d_base=8,d_quote=6）
乘 1e16。所以下面 `Y = bal_quote * 1e18 / p` 落在 base raw 单位上。

### 5.1 逐步整数运算（每一步向下截断）

```text
Y    = bal_quote * 1e18 // p
mid  = (bal_base + Y) // 2
diff = (abs(bal_base - Y) + 1) // 2          // ★ 向上取整的一半（见 §5.4）
skew = diff * 2e14 // mid                    // 2e14 = 2e-4 (1e18 定点)

若 bal_base >= Y:
    p_adj = p * (1e18 - skew) // 1e18
否则:
    p_adj = p * 1e18 // (1e18 - skew)        // 与上面不是同一个乘性因子

q = amount * 1e18 // p  若 tokenIn == quote
  = amount                     若 tokenIn == base

denom = bal_base + Y
若 cap 存在: denom = min(denom, cap)

add   = 2 * (q * 2e14) // denom              // == q * 4e14 / denom 的整数版
B_adj = B + add

若 tokenIn == quote（买 base）:
    p_final = p_adj * 1e18 // (1e18 - B_adj)
    out     = amount * 1e18 // p_final
否则（卖 base）:
    p_final = p_adj * (1e18 - B_adj) // 1e18
    out     = amount * p_final // 1e18
```

**`p_final` 是有效成交价，也是价格护栏的检查对象**（不是 slot0 的原始 `p`）。
本地必须按上面的顺序逐项 floor；把两个方向的 `p_final` 当成"互为倒数"的同一
个数，或把 skew 写成同一个乘性因子，都会产生偏差。

### 5.2 库存偏斜与规模冲击的直觉

- `skew ∈ [0, 2e14]`：base 相对 quote 富余（`bal_base >= Y`）时按
  `(1e18 - skew)/1e18` 调低 base 的价格；base 不足时用
  `p * 1e18/(1e18 - skew)` 调高。两侧互为倒数形式，**不能合并**。
- `add`：同方向 amount 越大、`min(bal_base + Y, cap)` 越小，冲击越大。
  `cap` 把"冲击分母"固定住；超过后冲击随 amount 线性增长（不再被库存稀释）。
  **`cap` 不是最大可成交数量，也不是库存/输出上限**：它只出现在 `denom` 的
  `min(...)` 中，公式里没有 `amount <= cap` 之类的检查。
- `B` 是随每次 `updatePrice` 打包进来的基础费（1e18 定点）；不是独立存储。
  实测：USDC/WETH 0.4 bps（4e13），WETH/USDT 0.6 bps（6e13），WBTC 两对
  1 bp（1e14）。

### 5.3 cap、价格护栏（编译期常量）

| 引擎 | cap | `price_min` | `price_max` |
|---|---:|---:|---:|
| USDC/WETH | `5e19`（50 WETH） | `5e8` | `5e9` |
| WETH/USDT | 无 | `5e8` | `5e9` |
| WBTC/USDC | `1e8`（1 WBTC） | `1e20` | `2.5e21` |
| WBTC/USDT | `1e8`（1 WBTC） | `1e20` | `2.5e21` |

**护栏检查的是 `p_final`，且是严格区间**：

```text
若 !(price_min < p_final && p_final < price_max) → revert（空 revert data）
```

**cap 也不是"容量上限"**：USDC/WETH 的 cap 是 50 WETH，但 block 26,693,489
的实测最大非零成交是 187,231.702116 USDC → 124.169264400170725317 WETH
（超过 50 WETH 仍成交）。真正的硬边界是下面这些：
- `out > vault tokenOut 余额`：`Vault.quote`/`GoliathAMM.quote` 返回 0，
  但 `GoliathAMM.swap` **revert `"insufficient output"`**（无 partial fill）；
- `p_final` 越严格护栏：revert；
- `B_adj >= 1e18`（大额导致 `1e18-B_adj` 下溢）：arithmetic panic。
`cap` 只是在第一个边界之前决定规模冲击曲线的斜率何时固定。

实测（state override 后 `eth_call`）：USDC/WETH 在 amount=1e8 USDC 时，
`p_final == 5e8`  revert；`p_final == 5e8 + 1` 成功；`p_final == 5e9` revert；
`p_final == 5e9 - 1` 成功。WBTC/USDC 同理（1e20、2.5e21 为严格下/上界）。
因此护栏边界会随 amount、库存、skew 变化：它不是对 slot0 原始 `p` 的固定
范围检查。价格护栏越界是**异常 revert**（配置/价格异常），应与 quote 返回
0 的"不可成交"区分。

### 5.4 关键修正：`diff` 是向上取整

初始调研稿写的是 `diff = abs(bal_base - Y) // 2`。对差异为偶数的快照两者
完全一致（USDC/WETH 的 block 26693492 就是偶数），所以初始样本没有暴露它。
用 `debug_traceCall` 在 WBTC/USDC 的奇数差异状态跟踪后确认：链上在
`bal_base < Y` 分支实际用的是 **`(abs + 1) // 2`（ceil）**；例如 state
`bal_base=38283975, bal_quote=16414895026, p=99977560639070120653,
amount=1e6 USDC` 时，地道的 `p_final` 是 `100000000000000000001`（floor 会
得到 `99999999999802415028`，并把 `quote` 预算成 10000 而不是链上的 9999）。
`(abs+1)/2` 只影响奇数差异；但会决定是否越过 price guard，不能省略。
`internal.md` §4 有 stack 证据。

### 5.5 短路/失败语义与顺序（**quote view 与 swap 执行要分开**）

`Vault.quote` / `GoliathAMM.quote` 是 view，本地 `quote_exact_in` 对齐它：

1. `amount == 0` → 0；
2. `price == 0` → 0；
3. 计算 `p_final`；若 `p_final` 越护栏 → revert（本地 `Err`）；
4. 计算 `out`；若 `out > bal_out` → 0（**view**；不是部分成交）；
5. `out == 0` → 0。

`GoliathAMM.swap` 是执行路径。fork 实测（block 26,693,489，fund router）：
`out == 0` 时 **`Vault.swap` 直接 revert `"insufficient output"`**，不会返回
`Ok(0)`、也不会 partial fill。这个问题在三种情况下都发生：
`amount == 0`、金额极小但 out 取整为 0、`out > vault tokenOut 余额`（超过实际
库存容量）。`p_final`/overflow 也是 revert。

所以本库：
- `quote_exact_in` 保持 view 语义：`Ok(0)`；
- `simulate_swap` 模型的是**可执行 swap**：`quote_exact_in` 得 0 时返回
  `Err("goliath: insufficient output (swap reverts; quote=0)")`；正输出则返回
  同一整数。`simulate_swap_mut` 同样拒绝零输出。

`B_adj >= 1e18`（大额导致 `1e18 - B_adj` 下溢）链上是 arithmetic panic；
本库用 checked 运算返回 `Err`。`amount == 0` 在 router 上仍会先过
`vault.isActive()` 的 require（见 §2）；本地纯数学入口不做这道 require。
`GoliathAMM.swap` 另有 `amountOut >= minAmountOut` 的 `"output too little"`
检查（在 vault 执行之后），模拟器以 `minAmountOut=0` 的可执行语义为准。

### 5.6 数值示例（block 26,693,492）

`p=1505660014, B=4e13, expiry=1798033776, cap=5e19`，
`bal_base(WETH)=116351530810056347640`，
`bal_quote(USDC)=49678994248`：

```text
Y    = 32994828703739488428
mid  = 74673179756897918034
diff = 41678351053158429606   （偶数，故与 floor 相同）
skew = 111628703073430
p_adj= 1505491939
q    = 664160561283259        （amount=1e6 USDC）
add  = 5313284490
B_adj= 40005313284490
p_final = 1505552169
out  = 664208136118064        与链上 quote 逐 wei 一致
```

反向 `1e18 WETH -> USDC`：`out = 1505419675`（同一快照，与链上一致）。

WBTC/USDC（block 26,693,489，当时 active）：

```text
p=468533235378135326373, B=1e14, expiry=1798033740
bal_base(WBTC)=38283975, bal_quote(USDC)=16414895026, cap=1e8
amount=1e6 USDC -> 2134
amount=1e8 WBTC -> 0  （out > vault USDC 库存）
```

### 5.7 为什么不做 exact-out 反解

固定状态下，`add` 随 `amount` 线性增长，`B_adj=B+add` 又进入 `p_final` 的分母/乘子，
所以 `out(amount)` 是开口向下的二次型（不是仿射函数）：在到达某个峰值前递增，之后
递减；再加上 `out > bal_out` 的 view-0 / swap-revert 与 `p_final` 护栏 revert，`out(amount)` 在
全定义域**不是单调**的。直接对 `amount` 做朴素二分，可能跳过可达区间或选到价格
冲击过大的一侧，不能保证"最小输入"。链上 `quote/swap` 本来也只有 exact-in；本模块
因此不实现 `simulate_swap_exact_out`（沿用 trait 的 `UnsupportedSwapExactOut`），
不做这个不精确的本地反解。需要 exact-in 报价时调用 `simulate_swap`。

## 6. 库存反馈与同块多次成交

Vault 没有额外状态。价格状态只有 `slot0`，但**每次成交会改变 vault 的
ERC20 余额**，所以同一块内后续 quote 的 `skew`、`denom`、`out > balance`
都会变化；同块多笔是串行的。本地 `Swapped` 事件或模拟后的库存变化必须
进入下一次 `simulate_swap`。没有像 Kipseli `used[tokenIn]` 那样的同块累计
输入字段；Goliath 的"已用"就是库存余额本身。

push-payment 顺序：`GoliathAMM.swap` 先把 `amountIn` 转到 vault，再调用
`vault.swap`；Vault 传给 PriceEngine 的库存是"已收到 amountIn 之后"的余额，
PriceEngine 因此用 `balanceOf(vault) - amountIn` 还原成交前值。本地模拟用
成交前余额即可（本模块的 `Swapped` 账本也是先按成交前状态报价，再记
`+amountIn / -amountOut`）。

## 7. 事件与同步视角

唯一事件：

```solidity
event Swapped(
    address indexed sender,
    address indexed tokenIn,
    address indexed tokenOut,
    uint256 amountIn,
    uint256 amountOut,
    address recipient
);
// topic0 = 0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d
```

- emitter 是 **GoliathAMM router**，不是 vault，也不是虚拟池地址；
  `StateSpace` 的 key 是模块派生的虚拟地址，因此必须在 `resolve_*_targets`
  里按 `topics[2]/topics[3]` 的 token 对路由到具体池，不能只靠 `direct_hit`。
- `amountIn` 是实际 push 给 GoliathAMM 的 tokenIn；`amountOut` 是 recipient
  的 tokenOut 余额差（标准 ERC20 上等于 vault 付出量）。
- 事件**只更新库存**：`vault` 的 base/quote 两条余额。
- `updatePrice` 没有事件 → 下一块价格使用 **Titan v2 `stateOverride`** 的
  `stateOverride[priceEngine].stateDiff[slot0]`（`quoteAddress = GoliathAMM`）；
  不是靠链上 `getStorageAt` 的旧 slot0。
- `addPair` / 删除 / `setPriceEngine` 都没有事件 → pair 发现与引擎地址由
  `getPairs/getVault`、vault slot1 的**维护初始化**发现。
- 已有 `Swapped` 只影响库存，不会改变 `price/fee/expiry`。

## 8. Titan v2 主源、新鲜度与边界

2026-12-25 复核 Titan v2 `titan_getPammVenues` 后确认：**Goliath 也在 Titan
venue 列表里**（`maker="Goliath"`，`quoteAddress=0x4367…`），此前"Goliath 不
需要 Titan 流"的调研结论已作废。当前帧的 `stateOverride` 直接给出四个
PriceEngine 的 slot0 `stateDiff`，并带 `assetPairs` / `pairSequences` /
`slot` / `blockNumber`；这是链上 canonical storage 看不到的**下一目标块报价**。

```text
titan_getPammVenues → venues[maker="Goliath"]
  quoteAddress = 0x4367… (GoliathAMM)
  assetPairs[] / pairSequences[]   // 按 token 对匹配，顺序不保证
  slot, blockNumber                // 目标块身份
  stateOverride[priceEngine].stateDiff[slot0] = price|fee|expiry
```

本地字段与 gate：

- `quote_slot: Option<u64>` / `quote_block: Option<u64>`：Titan 快照给的
  beacon slot 与目标块号；
- `pair_sequence: U256`：per-pair `pairSequences` 严格单调守卫（同一 slot 可
  有多次报价，不能只按 slot 去重）；
- `processed_head: Arc<AtomicU64>`：StateSpace 当前已处理链头 `N`；
  `simulate_swap` 只在 `quote_block == N + 1` 且
  `expiry > 1606824023 + 12*quote_slot`（即目标块上链上 `isActive` 为 true）
  时可用。任何不满足 → `Err("goliath: stale quote")`，**不再以最后链上快照
  作为可报价格**；
- `is_active_at(ts)` 保留为原始 `expiry > ts` 的链上判定，用于诊断/调用方
  额外观测；`quote_is_fresh()` 才是 Titan 报价的 gate；
- 链上 `init_batch` 读到的 slot0 只用于 bootstrap。`apply_snapshot` 按字段级
  水位合并：同 vault/engine 且现有 Titan quote 仍 fresh 并 `quote_block >
  snap.block` 时保留 `price/fee/expiry/quote_slot/quote_block/pair_sequence`；
  否则才用链上 slot0 bootstrap 并清空 quote 等下一份 Titan 快照。maintenance
  不会无条件制造报价空窗（见 implementation §8.4）。

为什么必须这样：`updatePrice` 把 `expiry` 写成 `block.timestamp + 1`，链上
canonical 读到的 slot0 在下个块已过期；普通 RPC 轮询永远只能看到过去块。
Titan 的 stateOverride 是下一个目标块的 prestate，本地必须用
`block_time(slot)`（而不是当前 wall clock）校验 `expiry`，并用
`processed_head+1` 绑定目标块（与 Fermi/Stelaxis/Kipseli 的 Titan 语义一致）。

余额不走 Titan：`Swapped` 事件（`amountIn/amountOut`）更新
`GoliathVaultLedger`；`init_batch`/maintenance 的 `balanceOf` 快照只做 ledger
rebase 与直接转账/漏事件兜底。`vault.slot1`（priceEngine 地址）、
`getVault`、decimals 也都只在 init/maintenance 读。

**执行层提醒**：链上 `GoliathAMM.quote` 在 inactive 时会 revert；`swap` 也
需要同一块的 `updatePrice`。本地 `simulate_swap` 依赖 Titan 给的目标块快照；
Titan 流断/快照过期时用 `quote_is_fresh` 拒绝，绝不能用链上旧 slot0 顶上。

## 9. 尚未探明 / 已知边界

- `PriceEngine 0xe61cfa2f(address,uint256)` 的 owner-only mapping setter
  （值 < 1e17）未命名，未进入 quote 路径；可能是 per-address 附加费/限额。
- `0xac8b0bb9` 的 `(flagA,flagB,flagC)` 语义只确认了 quote/swap 两种调用
  组合；本地用成交前余额展开，不依赖 flag 的其他取值。
- `0x276bf434…` 出现在 engine 字节码中的公共地址未确认角色（疑似
  treasury/fee recipient）；不使用。
- `cap` / 价格护栏是各引擎编译期常量，新部署/新 pair 必须重新提取并更新
  `goliath_engine_config`，不能假设所有 pair 相同。
- 当前只有 Ethereum 主网、四个 pair；没有回调、没有 LP、没有 exact-out，
  没有 pause 开关。
- Vault owner 可 `setPriceEngine`；`GoliathAMM` owner 可换 vault/删 pair。
  这些都没有事件；本模块通过维护 `init_batch` 重读 `getVault` / vault slot1 /
  vault 余额来发现（见 implementation §8）。
- `quote` 的 `sender` 参数不参与计算。当前四个 vault 均无 `swapWithExtraFee`
  实现。
