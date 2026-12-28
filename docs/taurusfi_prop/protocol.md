> **v3/v4 最终口径**：前部关于 `mode4` / 20-bit `lo` / 旧 capacity / 权重方向未验证 的段落是 v2 历史记录；冲突以 protocol §10/§11 与代码为准。

# TaurusFi (Tokka) propAMM — 协议机制（Ethereum 主网）

> 状态：**机制复核完成；模块已实现（2026-12-27）**。
> 本文是 `taurusfi_prop` 的协议主文档；实测方法与全部数字见
> [`internal.md`](internal.md)，模块设计见 [`implementation.md`](implementation.md)。
>
> 复核时间 2026-12-26，锚点集合：Titan v2 live snapshot block 26714402–26715345。
> 下文所有“实测”均为 **eth_simulateV1（parent=N-1, blockOverrides.number=N,
> blockOverrides.time=genesis+12*slot, Registry stateOverride）+ 二分** 的结果，
> 不是 `eth_call(latest)`。

---

## 0. 一页速查

| 角色 | 地址 | 备注 |
|---|---|---|
| Venue / Entry（`SwapWrapperRegistry`，ERC-1967 proxy） | `0x20861433D9119B866EEB398cb1AD46652A3cF953` | `quote/quoteExactOut/isActive/swap/getPairs` |
| Venue implementation | `0xd38dcbd8d6bf595aabb07351c5e4e26167a2e649` | 17,641 B，未 verified，`UPGRADE_INTERFACE_VERSION()="5.0.0"` |
| PricingEngine（源码里 `amm()` 返回它） | `0xda757fcb5c2bb22a2ff88f2b50c3792f26c702d2` | `getPool/getParams/getLiquidity`；`poolId` 等 |
| PrioUpdateRegistry（共享） | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` | lane storage；Titan stateOverride 账户 |
| Vault（同时是做市库存） | `0x8b2833425d751c1fbfb5c6d43d209ff9b366439e` | `balanceOf(vault)` 实时决定容量 |
| Router（共享 PropAMMRouter） | `0x4ddf368080cd7946db5b459ad591c350158175e1` | 不参与报价建模 |
| Admin | `0x8687b08b3db0bbedca02d8c6a4c28aa5094393ad` | venue.admin() |

- **lane 只有 1 个 word**。`pairSequences` 与 `assetPairs` 一一对应（按 token 地址匹配，
  不要按数组顺序），slot 取 `keccak256(abi.encode(
  keccak256("PrioUpdateRegistry.lane"), venue, keccak256(abi.encodePacked(base, quote))))`。
- **base/quote 是 PricingEngine `getPool` 返回的第一/第二个地址**，不是 `getPairs`
  的排序方向（两者常相反）。
- 唯一新鲜度：`word.headerTs == block.timestamp`，`numSlots==1`。`tsMs` 只是发布时刻。
- 5 档全有或全无的 exact-in：
  - sell base：`p_i = mid - down - i*lo`，`out_i = floor(take_i * p_i / D)`
  - buy base： `p_i = mid + up + i*lo`，`out_i = floor(take_i * D / p_i)`
  - `D = 10^(6 + d_base - d_quote) / priceScale`
- 总容量是**输出 token**计：`bal_out * F_bps / 10000`。每档权重来自 `getLiquidity`：
  `cap_out_i = floor(total_cap_out * w_i / Σw)`（**不是**先 `u=total/Σw` 再乘）。
  **F 的闭式（2026-12-27 解出）**：`hi`（`A>>20`）不是
  一个数，而是 `buy8<<12 | sell8<<4 | mode4` 三个字段：
  `F_buy_bps = f(buy8)`，`F_sell_bps = f(sell8)`（mode4==0），
  `f(x) = x==0 ? 10000 : floor(x*10000/255)`。**不是 `hi/2^20`**。
- `quote(0)` **revert `0x1f2a2005`**（不是返回 0）；非零小额可以输出 0。
  超容量 `0xbb55fd27`，stale `0x666a2814`，未知 pair `0x1e4f7d8c`。
- **`quoteExactOut(address,address,uint256)`（`0x7020df95`）已建模**：同一 5 档
  阶梯的反演，逐档 ceil（见 §4.5）；`simulate_swap_exact_out` 已 override。
- 生产报价是 **next-block**：Titan `blockNumber = current head + 1`，snapshot 的
  `slot` 映射出的时间就是目标块的 `block.timestamp`。`titan.timestamp` 是纳秒墙钟，
  不是块时间。

---

## 1. 调用拓扑

```
外部 / Router
   │  quote(tokenIn, tokenOut, amountIn)  /  swap(...)
   ▼
Venue proxy 0x2086…f953  ──(delegatecall)──►  impl 0xd38d…e649
   │  amm()/registry()/vault()
   ├─► PricingEngine 0xda75…02d2   getPool / getParams / getLiquidity
   ├─► PrioUpdateRegistry 0xda7a…6b81  lane word（Titan stateOverride）
   └─► Vault 0x8b28…439e  erase20 balanceOf(out token)（容量）
```

**PricingEngine 是 `0xda757fcb…`**（Eureka 文档也把它叫 PricingEngine）。
Venue 上有一个常量 view `0x794dfa50` 返回 `0x335b5ed40240e407fb610e63df899d26eede7f7b`；
它的 code size（13087 B）与 PricingEngine 相同，`poolId` 也对得上，但 `getPool`
调用会 revert。目前已确认报价读的是 `amm()` 返回的 `0xda757…`，不依赖这个地址。
未知 selector/view 见 `internal.md` §6。

### 1.1 已确认 selector

| selector | 签名 / 含义 | 关键返回 |
|---|---|---|
| `0xb6466384` | `quote(address tokenIn, address tokenOut, uint256 amountIn)` | `amountOut` |
| `0x7020df95` | `quoteExactOut(address,address,uint256 amountOut)` | 需要的 `amountIn` |
| `0x9908fc8b` | `swap(address tokenIn,address tokenOut,uint256 amountIn,uint256 minOut,address recipient,uint256 deadline)` | `amountOut`；emit `Swapped` |
| `0xae131deb` | `isActive(address,address)` | `bool` |
| `0x767eb5ef` | `getPairs()` | 5 条（排序方向，不用来定价） |
| `0xa5679d33` | `pairKeyOf(address,address)` | 排序后的 packed keccak；**不是 lane key** |
| `0x1a5778bb` | `(tokenA,tokenB) -> (amm,vault)` | |
| `0x2a943945` | `amm()` | PricingEngine |
| `0x7b103999` | `registry()` | PrioUpdateRegistry |
| `0xfbfa77cf` | `vault()` | 做市库存 vault |
| `0x8e130386` | `vault2()` | `0x7166963c9dcf14920c742f96435f6845c8f0e0cc`；语义未知 |
| `0x52d1902d` | `PROXY` 相关 | revert（本仓库不依赖） |

PricingEngine 侧：`getPool(address,address) -> (base,quote,priceScale)`（`0x531aa03e`）、
`getParams`（`0x12203d79`，19 words）、`getLiquidity`（`0xea526de7`，16 words）、`getFlow`
（`0xae570615`，3 words，语义未确认）。

---

## 2. 报价状态：PrioUpdateRegistry lane

### 2.1 slot

```text
ns      = keccak256("PrioUpdateRegistry.lane")
pairKey = keccak256(abi.encodePacked(base, quote))   // base/quote = getPool 方向
slot    = keccak256(abi.encode(ns, venue, pairKey))
```

注意：

- target 是 **venue**（`0x2086…`），不是 PricingEngine，也不是 oracle；
- 第三个参数是 **`abi.encodePacked(base,quote)` 的 keccak**，不是排序版；
- `venue.pairKeyOf()` 返回排序版 keccak，**不能**当 lane key。

三个 lane 在当前 snapshot 的 stateDiff 里都出现（1 个 word/槽）。

### 2.2 word 解码（`numSlots == 1`）

```text
word(256) = headerTs(uint32) | numSlots(uint8) | payload(216 bit)
payload   = A(uint40) | tsMs(uint48) | up(uint32) | down(uint32) | mid(uint64)
A         = buy8(uint8) | sell8(uint8) | mode4(uint4) | lo(uint20)
```

> v2 报告把 `A` 写成 `hi(20) | lo(20)`；这里的 `hi = A >> 20 =
> (buy8<<12)|(sell8<<4)|mode4`。**2026-12-27 已解出它不是单一容量标量**。

- `buy8 = (A>>32)&0xff = hi>>12`，`sell8 = (A>>24)&0xff = (hi>>4)&0xff`，
  `mode4 = (A>>20)&0xf = hi&0xf`，`lo = A & 0xfffff`。
- **当前 live 所有 TaurusFi word 的 `mode4` 都是 0**（hi 都是 16 的倍数）。非 0 模式的
  语义尚未定死（见 §4.3）。
- `tsMs` 是发布时刻，不参与新鲜度校验。
- `headerTs` 是 **目标块的 `block.timestamp`**（不是 `block.number`）。
- `numSlots` 必须 == 1；不等直接判格式错误（链上未知）。

### 2.3 当前/最近实测 word

| block | pair (getPool 方向) | hi | lo | up | down | mid | tsMs |
|---|---|---|---|---|---|---|---|
| 26714416 | WETH/USDC | 765120 | 315 | 394 | 157 | 1574767 | 1798286765338 |
| 26714416 | WETH/USDT | 4096 | 79 | 788039 | 126 | 1576079 | 1798286765338 |
| 26714416 | USDC/USDT | 4096 | 3 | 500406 | 3 | 1000813 | 1798286761651 |

> `headerTs` 与 `block.timestamp` 对齐（例如 block 26714416 的 headerTs=1798286771）。
> 该表用来说明解码；**每次报价必须以当前 Titan `blockNumber`/`slot` 对应的时间做 gate**，
> 不能把这张表的数字写死。

### 2.4 配置（低频）

- `getLiquidity(base,quote)` 返回 16 words = 两个方向各 8 words，前 5 个是档位权重
  `w[0..4]`，后 3 个当前恒 0。当前两方向都是
  - WETH/USDC、WETH/USDT：`[4,5,5,3,3,0,0,0]`
  - USDC/USDT：`[15,1,1,1,1,0,0,0]`
  - 方向数组映射（哪 8 个属于 base→quote）目前数值相同，未能用非对称样本区分；模块
    缓存两组并保留这个歧义，待非对称快照出现再对拍。
- `getParams` 19 words，**不要硬编码语义**，只使用：
  - word3/word4 = 5,5（两方向档数）
  - word6/word7 = `Σw`（20 / 20 / 19，与 weights 求和一致）
  - word17/word18（仅 WETH 对非零）：`40 WETH`、`82500 USDC`（疑似库存/风控上限，
    未观察到约束 quote）
  - word11/word12（仅 USDC/USDT 非零）= 2,8（语义未知）
  - word0：WETH 对 48，USDC/USDT 5（语义未知）
- `getFlow` 返回 `(uint48,uint104,uint256)`：实测 `(最近毫秒时间, 一个非零量, 0)`；
  可能和 flow/风控有关，**current quote 路径不依赖它**，本阶段不建模。

---

## 3. 新鲜度与目标块

### 3.1 判据

```text
fresh(block_ts) := word.numSlots == 1 && word.headerTs == block_ts
```

- `headerTs != block.timestamp` → 链上 `quote` revert **`0x666a2814`**（`StaleUpdate` 类）。
  `venue.isActive` 此时返回 false（不 revert）。
- `tsMs` ±20s 不影响；不要再拿 `last_synced_block` 当新鲜度。
- `quote` 是 per-block 报价：**目标块一换，旧 word 立刻失效**；没有“宽限期”。

### 3.2 目标块

Titan v2 的 `blockNumber` 是 **当前 head 的下一个块**（在本轮观测里
`blockNumber == eth_blockNumber + 1` 时快照才可用；等于 head 的快照对该块 stale）。
用 `slot` 换算：

```text
block_time(slot) = 1_606_824_023 + 12 * slot        // 主网
```

`titan.timestamp` 是生成时刻的纳秒墙钟（如 `1798288604813982224`），**不是**块时间。

因此生产 gate：

```text
target_block = processed_head + 1
target_ts    = 1606824023 + 12 * snapshot.slot
fresh        = word.headerTs == target_ts && numSlots == 1
```

用 `eth_simulateV1` 对拍时必须：

```text
parent              = frame.blockNumber - 1
blockOverrides.number = frame.blockNumber
blockOverrides.time   = 1606824023 + 12 * frame.slot
stateOverrides        = 累积后的 Titan stateOverride（仅 Registry.stateDiff 与 quote 有关）
```

`eth_call(latest)` 在 TaurusFi 上几乎必然 stale：lane 是下一块的 word，最新块的
`block.timestamp` 与它不等。

### 3.3 错误 selector（实测/已见）

| selector | 触发 |
|---|---|
| `0x666a2814` | stale / 该块没有该 pair 报价 |
| `0x1e4f7d8c` | 未知 pair（不在 getPairs / getPool 无配置 / token 方向不对） |
| `0xbb55fd27` | 超阶梯总容量 |
| `0x00bfc921` | 参数非法（合成/篡改 payload 才见） |
| `0x1f2a2005` | **`quote(0)` 实测 revert**（之前 v2 文档写“返回 0”，已勘误） |

`quote` 在非零小额不 revert，可以返回 0（逐档 floor）。
`quoteExactOut(…,0)` 同样 revert（空 revert data，`status=0x0`，至少我们的模拟）。
其他反编译中出现的 `0x19abf40e`、`0x2072f0a9` 等未确认。

---

## 4. 定价

### 4.1 标度

```text
X = getPool(...)[2]                     // priceScale: WETH 对 1000; USDC/USDT 1
D = 10^(6 + d_base - d_quote) / X       // 整数
human_mid = mid * X / 1e6               // quote per base（人类价）
```

| pair | base | quote | d_base | d_quote | X | D |
|---|---|---|---|---|---|---|
| WETH/USDC | WETH | USDC | 18 | 6 | 1000 | 1e15 |
| WETH/USDT | WETH | USDT | 18 | 6 | 1000 | 1e15 |
| USDC/USDT | USDC | USDT | 6 | 6 | 1 | 1e6 |

方向固定为 `getPool` 的 base→quote（“sell base”）或 quote→base（“buy base”）。

### 4.2 exact-in 五档阶梯

`sell_base = (tokenIn == base)`；`buy_base = (tokenIn == quote)`。

```text
sell base:  p_i = mid - down - i*lo
            out_i = floor(take_i * p_i / D)
buy base:   p_i = mid + up + i*lo
            out_i = floor(take_i * D / p_i)

take_i = min(remaining_in, level_cap_i)
```

- 每档**单独**做整数除法再相加，不能先合并；向下取整。
- 5 档走完后 `remaining > 0` → `0xbb55fd27`（all-or-nothing）。
- `mid ± off ± i*lo` 用 u128/U256 中间量；`i*lo` 可能超过 u32。
- `quote(amount)` 不处理 pending consumed 以外的状态；它是 view。

### 4.3 容量：`bal_out * F_bps / 10000`，F 的闭式（2026-12-27 定案）

容量是**输出 token**的量：

```text
total_cap_out = floor(bal_out * F_bps / 10000)
cap_out_i     = floor(total_cap_out * w_i / Σw)         // 直接乘/除，逐档 floor

// 占满该档所需输入 (ceil)：
buy base（out=base） : cap_in_i = ceil(cap_out_i * p_i / D)
sell base（out=quote）: cap_in_i = ceil(cap_out_i * D / p_i)

take_i = min(rem, cap_in_i)
out_i  = min(floor(take_i * D / p_i 或 take_i * p_i / D), cap_out_i)
```

> 2026-12-27 实现时纠正了 v2 报告的 `u=total/Σw; cap_i=w_i*u` 口径：
> 实测（maxIn/maxOut 逐 wei 对拍）链上是 **先按权重直接乘除**，且输入上限用
> **ceil**、逐档输出再用 `cap_out_i` 截断。`u` 的写法会少 0.000x% 的容量并
> 导致 maxIn 差数千 raw units。

容量只取决于 **out token 的 vault 余额**。实测：

- 把 out-token balance ×2、×10，总容量严格线性（WETH/USDC 两方向都验证）；
- 改 input-token balance 不影响容量；
- 改 `up/down/lo/mid`（只改 quoted price）不改变 `total_cap_out`；
- 改 `hi` 会改变 `F`；`hi` 实际是三个字段（见 §2.2）。

#### 4.3.1 精确公式（已闭合）

```text
buy8  = (A >> 32) & 0xff        // hi >> 12
sell8 = (A >> 24) & 0xff        // (hi >> 4) & 0xff
mode4 = (A >> 20) & 0xf         // hi & 0xf
f(x)  = x == 0 ? 10000 : (x * 10000) / 255     // 整数除法，floor

F_buy_bps  = f(buy8)                 // 对 mode4 == 0（当前 live 恒成立）
F_sell_bps = f(sell8)                // 对 mode4 == 0
total_cap_out = bal_out * F_bps / 10000         // 再 floor
```

- **`f(0) = 10000`（0 视为满额）**：buy8=0、sell8=0 都实测到总容量≈100% 的余额。
  255/255 也是 10000；所以 0 和 255 都表示整仓。
- **不是 `hi/2^20`**。之前的 V2 结论文档把 `hi` 20 bit 当成单一数；实际是
  `buy8 | sell8 | mode4`。`hi/2^20` 只在某些 hi 数值上巧合接近。
- `mode4 = hi & 0xf`：当前 live 的快照全部为 0。非 0 是我们构造出来的模式，实测
  会改容量分布/卖侧容量（buy 的总量不变、buy 的 maxIn 分布改变；sell 的例子：
  buy8=190,sell8=192 时 mode1 的 F_sell≈.3388、mode≥2≈.1506；sell8=0 时
  mode0→1.0、mode1→.45）。**非 0 mode 的语义没有定死；实现应作为不支持并拒绝**
  （正常 live 不会出现）。
- `lo` 是 20-bit 的档位价差 (price step)，仍按 §4.2 公式使用。

**逐个验证样本**（同一冻结快照；`F` = out/bal 后按 4 位小数）：

| hi | buy8 | sell8 | F_buy 公式→实测 | F_sell 公式→实测 |
|---:|---:|---:|---|---|
| 500000 | 122 | 18 | .4784 → .4784 | .0706 → .0705 |
| 600000 | 146 | 124 | .5725 → .5725 | .4863 → .4862 |
| 781504 | 190 | 204 | .7451 → .7450 | .8000 → .8000 |
| 785600 | 191 | 204 | .7490 → .7490 | .8000 → .8000 |
| 900000 | 219 | 186 | .8588 → .8588 | .7294 → .7294 |
| 765120 | 186 | 204 | .7294 → .7294 | .8000 → (未测) |
| 800000 | 195 | 80 | .7647 → .7647 | .3137 → (未测) |
| 4096 | 1 | 0 | .0039 → .0039 | 1.0 (f(0)) → 1.0 |

- 实测 `out == bal_out * F_bps / 10000` 只差 0~3 wei（逐档整数取整），例如
  bal=2,419,346,959,157,342,544、buy8=190 → F_bps=7450 → 预测
  1,802,413,484,572,220,193，实测同值（差 2 wei 内）。
- 每档 cap 与 `w_i * total / Σw` 吻合（首档边界见 `internal.md`）；`total_cap_out`
  的 bps 由上式精确给出，`cap_i` 的分配向后用整数除。

#### 4.3.2 `mode4 != 0`（当前 live 不出现）

- 同一 `hi` 的 buy 总容量不变，但 maxIn/阶梯分布会变（low4 扫描：q=763 时
  mode0 的 maxIn≈2.8e9，mode15≈5.39e10，总 out 完全相同）。
- sell 总容量会变：与 q=763、sell8=192 时，mode0→.7529、mode1→.3388、
  mode≥2→.1506；sell8=0 时 mode0→1.0、mode1→.45。
- 尚未给出非 0 mode 的闭式；实盘 maker 的 hi 都是 16 的倍数（mode=0）。实现层
  **遇到 mode≠0 应拒绝报价**，不要把 mode 当成 hi 的一部分去乘。

### 4.4 校验向量（v2 报告，已再次对照当前链）

旧快照 block 26707789（`WETH/USDC`: mid=1587288, up=403, down=161, lo=323;
`USDC/USDT`: mid=1000338, up=500169, down=3, lo=3）：

| 调用 | 结果 |
|---|---:|
| `quote(WETH,USDC,1e16)` | 15871270 |
| `quote(USDC,WETH,1e6)` | 629845480008389 |
| `quote(USDC,USDT,1e6)` | 1000335 |
| `quote(USDT,USDC,1e6)` | 666441 |
| `quote(USDT,WETH,1e5)` | 41980259202912 |
| `quote(WETH,USDC,3e17)` | 476057413 |
| `quote(WETH,USDC,5e17)` | 793300393 |
| `quote(WETH,USDC,1e18)` | revert `0xbb55fd27` |

当前代码验证了公式在这些向量上逐位一致；容量边界的精确值见 §4.3 与
[`internal.md`](internal.md)。

当前实测的边界（block 26714510，直接 `quote(maxIn)`）：

| pair+方向 | maxIn（raw） | quote(maxIn) = 总输出容量 |
|---|---:|---:|
| WETH→USDC | 592,100,845,258,432,640 | 930,806,147 |
| USDC→WETH | 1,994,954,990 | 1,267,665,097,603,082,015 |
| WETH→USDT | 876,613,383,320,315 | 1,379,635 |
| USDT→WETH | 16,004,827 | 6,778,028,352,964,105 |
| USDC→USDT | 1,378,529 | 1,379,635 |
| USDT→USDC | 6,812,048 | 4,537,678 |

### 4.5 quoteExactOut（已实现，2026-12-27）

- selector `0x7020df95`，`quoteExactOut(tokenIn, tokenOut, amountOut) -> amountIn`。
- 同一 5 档阶梯的**反演**（逐档 ceil）：
  ```text
  rem = amountOut; totalIn = 0
  for i in 0..5:
      take_out = min(rem, cap_out_i)             // cap_out_i 同 §4.3
      need_in  = ceil(take_out * p_i / D)        // buy base
               = ceil(take_out * D / p_i)        // sell base
      totalIn += need_in; rem -= take_out
      if rem == 0 return totalIn
  None   // amountOut > Σcap_out 或 0
  ```
  `amountOut==0` 与超总量都是空 revert（status 0x0, returnData 0x）；
  有同块 consumed 时先用与 exact-in 相同的 skip 扣可用 input 预算。
- 对拍：block 26719149（buy8=96,sell8=102,mid=1579320,up=1974,down=790,lo=1579）：
  USDC→WETH `1e15 → 1581294`、`183828724072185976 → 290687259`、
  `919143620360929880 → 1456048684`；WETH→USDC
  `1 → 633500789`、`20640947 → 13099665741649615` 等 12 条。
- 代码：`TaurusFiPropPool::quote_exact_out`；trait 的
  `simulate_swap_exact_out` 已覆盖（freshness gate 同 exact-in）。
- 另见 `swapExactOut` 系列 selector（`0x00d6166b`、`0x2822bb06` 等）。
- 同块 consumed 已实测：block 26719173 的同块 `swap(WETH→USDC,1e16)` 后，
  `quote` 与 `quoteExactOut` 的数值都逐位对上（见 internal §9）。

### 4.6 同块 consumed

- `swap` 会写本块内 `(pair, direction)` 的已消耗 **input raw**；之后的同块 `quote`
  会把阶梯整体前移，等于先跳过已消耗的 input 容量。
- 方向独立、pair 独立；每块清零。它是 arena 内部 storage，不是 lane word，
  不在 Titan snapshot 中；只能通过同块 `Swapped` 的 `amountIn` 累加推断。
- 生产 quote 目标是下一块，正常情况下目标块消耗为 0；只有同块再报价/对账时才需要非零。
- 本轮用 `eth_simulateV1` 做了同块 `swap(WETH→USDC,1e16)` → `quote` /
  `quoteExactOut` 的联合对拍：exact-in 与 exact-out（含 consumed 的
  `cap_out - floor(skip*factor)` 规则）均逐位匹配。

---

## 5. 执行 / 事件

- `swap` 参数（selector `0x9908fc8b`）：
  `swap(tokenIn, tokenOut, amountIn, minOut, recipient, deadline)`；返回 amountOut。
- 只有 `Swapped(address indexed sender, address indexed tokenIn,
  address indexed tokenOut, uint256 amountIn, uint256 amountOut, address recipient)`
  一种业务事件；topic0 =
  `0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d`。
  `[sig,sender,tokenIn,tokenOut]` + data 三个 word。
- venue 没有 `paused()` getter / Pause 事件（前期报告结论；本轮未发现）。
  用 `isActive(tokenIn,tokenOut)`（stale → false、无 pair → false、无余额 → false）+
  本地 gate 表达“活跃”。
- `isActive` 的本地等价 gate（生产实现）：pair 已配置 + `headerTs==target_ts` +
  `numSlots==1` + 两端 vault 余额 >0（或按 quote 时 out 余额判断） +
  `amount>0`。
- 事件 `Swapped` 的用途：
  - 维护同块 `consumed`（本块累加 amountIn）用于同块后续 quote；
  - 对账，不提供新 lane（lane 无事件，靠 Titan stream / storage）。
- `swap` 不会改 lane word / 权重 / 参数；只可能改 vault 余额（由 ERC20 Transfer
  或下一份 snapshot 反映）。

---

## 6. 数据源（Titan v2）

- JSON-RPC `https://{eu,us,ap}.data.titanbuilder.xyz/data`,
  `titan_getPammVenues`；WS `wss://{eu,us,ap}.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`。
- 筛 `maker == "TaurusFi"` 或 `quoteAddress == 0x2086…f953`。
- 一条 venue snapshot 字段：
  - `assetPairs[]`（`token_1/token_2`，顺序 **不是** lane 顺序；必须按 token 地址匹配）
  - `pairSequences[]`（与 assetPairs 一一对应；单调 guard）
  - `slot`、`blockNumber`、`timestamp`（ns）
  - `stateOverride`：Registry 的 3 个 lane word（`stateDiff`）+ 3 个 EOAs 的
    `balance/nonce`（与 quote 无关）。
- **stateDiff 是增量**：一帧可能只带 1 个槽；本地必须按 slot 累积最新 word，
  不能整份替换清空其它 pair。新旧用 `tsMs` / `pairSequence` 判断。
- 目前（2026-12-26）TaurusFi 的 Titan assetPairs 是 3 条：WETH/USDC、WETH/USDT、
  USDC/USDT；`getPairs` 有 5 条，`getPool` 配了 4 条（另一条为未配置/未活跃）。
  可报价以 Titan 列出的 3 条为准。
- snapshot 的 `blockNumber` 是 **next block**；`slot` 决定目标块时间。不要用 Titan
  `timestamp` 当 block timestamp。
- 断流/过期：freshness gate 直接拒绝旧报价，不缓存旧价继续报；链上 `getStorageAt`
  reconcile 只能做一致性修复（链上 lane 往往也落后 head 一块），不能作为新鲜度来源。

---

## 7. 前期 v2 报告的勘误 / 本轮新增

| 项 | v2 报告 | 本轮复核 |
|---|---|---|
| `quote(0)` | 返回 0 | **revert `0x1f2a2005`** |
| WETH/USDT 卖 base | “恒 revert 0xbb55fd27，实际只报买侧” | 不是恒 revert；容量很小（vault USDT≈1.38，maxIn≈8.75e14 wei WETH），小额可以成交 |
| `F_buy` | `= hi/2^20` 闭式 | **已解**：`buy8=hi>>12`，`F_buy_bps=f(buy8)`，`f(x)=x==0?10000:floor(x*10000/255)`；不是 `hi/2^20` |
| `F_sell` | 只是 `hi` 之外的未知标量，0.8 / 1.0 | **已解**：`sell8=(hi>>4)&0xff`，`F_sell_bps=f(sell8)`（mode4==0；sell8=0→满额） |
| word 的 `hi` | 单一 20-bit 容量标量 | 实际是 `buy8(8) | sell8(8) | mode4(4)`；live 全部 mode4=0 |
| exact-out | 未提 | `quoteExactOut`（0x7020df95）已建模；逐档 ceil 反演，12 条 live 向量对拍 |
| 其它 | — | `getFlow` view 存在；`getParams` 仍有未解释字段；PricingEngine 的 `amm()` 与 0x335b helper 的关系未知 |

---

## 8. 结论（给模块实现的最小语义集合）

要把 TaurusFi 接进 amms-rs，以下语义已经足够写代码：

1. 状态：`word`（仅最新）、`headerTs/numSlots/buy8/sell8/mode4/lo/tsMs/up/down/mid`
   （或保存原 `hi` 再解码）；配置：`base/quote/decimals/X/weights/Σw`；容量：
   `bal_out`（Titan 快照没有，需 `balanceOf(vault)` 低频/事件刷新）；
   `F_buy_bps=F(buy8)`、`F_sell_bps=F(sell8)` 由公式直接算（见 §4.3）；不是校准字段。
2. gate：`target_block == processed_head+1`，`target_ts = genesis+12*slot`，
   `headerTs==target_ts`，`numSlots==1`；`isActive` 通过 pair 配置 + 上述 +
   输出余额 + amount>0 判定。
3. 纯函数：exact-in 五档公式；容量 `bal_out*F_bps/10000`；逐档 floor；
   超容量全部失败；amount==0 → error（按链上 `0x1f2a2005`）；非零小额可能返回 0；
   mode4!=0 → 拒绝（live 不出现）。
4. 状态写入：`simulate_swap_mut` 记录同块 consumed（按 input raw、方向、pair）；
   block 切换清零；`Swapped` 事件更新 consumed；Titan 更新 lane/序列。
5. 外部：Titan v2 stateOverride；`Swapped`；`getPool/getLiquidity/getParams` 低频；
   `balanceOf(vault)` 余额；`getStorageAt(lane)` 可做 reconcile。
6. **已闭合**：`F` 的闭式、五档公式、新鲜度、容量口径。剩余（不阻塞主路径）：
   `mode4!=0` 的语义；`getParams` 剩余字段；`getFlow` 用途；
   同块 consumed 已用 swap→quote / quoteExactOut 验证；剩余仅是 fork/live 回归。


---

## 10. v3 追加（2026-12-27 最终结论）

前文把 `A` 拆成 `buy8|sell8|mode4|lo` 的写法作废，**以本节为准**：

```text
A = buy8(8) | sell8(8) | step(24)
buy8 = A>>32; sell8=(A>>24)&0xff; step=A & 0xFFFFFF
step == 0 → 取 getParams()[0]（WETH 对 48，USDC/USDT 5）
p_i(sell base) = mid-down-i*step; p_i(buy base)=mid+up+i*step
p_i <= 0 的档 break/丢弃（链上 p==0 被用到时 empty revert）
```

- `hi & 0xF` 是 24-bit step 的高 nibble，不是 mode。step 变大会让 sell 的
  `p_i<=0` 档被丢弃，所以看起来像“卖侧容量变小”，容量本身口径没变。
- 权重方向：`getLiquidity()[0..8]` = sell base，`[8..16]` = buy base
  （反事实改 oracle 存储槽验证）。Σw：低字节 sell、高字节 buy。
- 容量口径：`F_bp = byte==0 ? 10000 : byte*10000/255`；
  `cap_out_i = bal_out*F_bp*w_i / (10000*Σw)`（单一 fraction，不先 floor total_out）。
  代码按此实现；`cap_in` 最后 ≤ 数 wei 的取整残差在 v3 报告里归为可忽略。
- 单元向量见 §10.5；`v3_step_is_24bit_and_weight_asymmetry_vectors` 已覆盖
  step>2^20、非对称权重、step=0 默认步长。
- 实测：300s live Titan drift（20 snapshots / 340 quote checks）0 mismatch，
  仅每 snapshot 4 条处于 USDC/USDT 容量最后 ≤5 wei 的 tolerant 边界。


---

## 11. v4 追加（2026-12-27 晚）：tail 偏移

`getParams()[11] + getParams()[12]` 是 **尾档 (index 4)** 的额外价格步长，
单位是 step（USDC/USDT = 2+8=10；WETH 两对 =0）：

```text
tail = params[11] + params[12]
i<4: p_i = mid - down - i*step        (sell base)
     p_i = mid + up   + i*step        (buy base)
i==4: p_4(sell) = mid - down - (4+tail)*step
      p_4(buy)  = mid + up   + (4+tail)*step
```

cap_out、Σw、ceil(cap_in) 其余口径不变。USDC/USDT 的 fork 边界差
4 (sell) /1 (buy) 即来自这个偏移：5 档价差变小后 cap_in_4 增大。

- 已实现：`TaurusFiPropPool::tail_step_units()`；两个 quote 循环的 i==4 加
  `(4 + tail)*step`。
- 单测 `v4_tail_field_matches_usdc_usdt_boundary_vectors`：
  (w11,w12)=(0,0)/(2,8) 的 live-exact 边界；另验证 (255,0)/(0,255)/(255,255)
  仍为有效 quote。
- v4 §11.3 的合成值 ±1 边角与 live 极少数 1 wei 边界差异保留为 tolerance
  （test 里 2 wei）；其余均逐位相等。
