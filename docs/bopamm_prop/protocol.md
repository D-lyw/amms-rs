# bopAMM (BopAmm) PropAMM 协议机制（Ethereum 主网）

> 2026-12-26 协议机制与主网实测稿（实现已落地 `src/propamms/bopamm_prop/`）。对象：Ethereum Mainnet，chainId 1。
> 依据：前期 bopAMM 调研/实现级规范（用户提供，2026-12-24 版）、
> Sourcify verified source、`eth_call(stateOverride)`、Titan v2
> `titan_getPammVenues`、`debug_traceCall(callTracer)` 与链上随机对拍。
> 证据链、复现数据和被推翻的假设见 [`internal.md`](internal.md)。
> 模块实现设计见 [`implementation.md`](implementation.md)。
> 横向总览见 [`../propamm_protocols.md`](../propamm_protocols.md)。

## 0. 速览

bopAMM 不是池子、不是曲线，也不是一个连续定价公式。它的报价状态是
**PrioUpdateRegistry 里每个 asset 一条 lane 的「每块瞬时有效」离散阶梯订单簿**：

- 一条 lane = 1 个 216-bit header word 的 payload + 最多 5 个 maker 档位 word；
  每个 maker 有独立的锚点价 `basePriceTicks`、`minLots`，以及最多
  5 个 bid + 5 个 ask 的 `(offsetTicks, lots)`。
- 每个档位是固定价、固定量的限价档；**档内价格恒定**，跨档才跳价。
  不是 Uniswap 曲线，不能对 `amount` 做连续积分/求导。
- `quote` / `swap` 只有 **exact-in**；没有链上 exact-out 入口。
- 当前主网实现**不会按价格重新排序**档位：每个 maker 内部按 storage 顺序
  （跳过 `lots == 0`），跨 maker 按「每个 maker 当前 head 的价」做 k-way
  greedy merge；同价时优先 header 顺序靠前的 maker。
- `minLots` 是 **per-maker** 的：某 maker 本次成交对应的 lots 不足时，它会被
  跳过、整笔从剩余 maker 重算；不是整笔立即 revert。只有没有可行路径才
  `InsufficientLiquidity()`。
- 所有资产以 USDC 为中心；asset↔USDC 是单腿，任意 asset↔asset 是
  「先卖 tokenIn 换 USDC，再买 tokenOut」的两段串行，每段各自 floor。
- lane 的 `updateTimestamp` 必须**精确等于 `block.timestamp`**；跨块立即失效。
  下一次可报价状态只能来自 Bebop /state 或 Titan v2 stateOverride，不能用
  latest 链上 view 或事件重建。
- 非 USDC 的资产不计价、不建池；当前 **WETH** 活跃 lane 是多 maker（实测
  3–4 个 maker），其余 asset 的链上 lane 长期是旧块/单 maker 的 stale 数据。

### 0.1 对前期「单 maker」文档的勘误（2026-12-26 主网复核，必读）

前期文档的整数换算、`S/P/D` 公式、`minLots`/`assetMinBase` 的量纲仍正确；
但**关于 lane 形状、档位顺序、`bbbo` 和 `minLots` 作用域的几条结论是
单 maker lane（`numSlots == 2`）的特例，对当前 WETH 活跃 lane 不成立**：

| 前期结论（单 maker 视角） | 2026-12-26 主网实测 |
|---|---|
| `numSlots` 实测恒为 2 | `numSlots` = 1 + 本 lane 的 maker 档位 word 数，当前 WETH 为 4（3 maker）/历史为 5（4 maker）；旧 asset（2–5）为 2 是单 maker stale lane |
| `slots[0]` = 9-bit makerId + 24-bit basePriceTicks + 11-bit minLots，其余 172 bit 未用 | `slots[0]` = 1 个保留/未识别 bit + **5 × 43-bit maker record**：8-bit makerId、24-bit basePriceTicks、11-bit minLots。首个 record 在最高位前有 1 个 0，所以旧的 9-bit 读法在只有单 maker 且 id<128 时「碰巧」一致 |
| 只支持 `numSlots == 2`，>2 是非生产路径 | 多 maker 是现网生产形态；`numSlots` 2..6 都要支持（`numSlots-1 ≤ 5` 个 maker） |
| quote 按存储顺序线性吃档、不排序 | 跨 maker 不按存储顺序；按「每个 maker 当前 head」取最优价 k-way merge；**每个 maker 内部**仍按 storage 顺序（不按价格排序），档位乱序会如实地按乱序走 |
| 严格最优价格排序（前期补充实验的误解） | 不是全局按价排序。必须实现 k-way merge；`getBook()` 返回的顺序也不是 quote 的执行顺序 |
| `bbbo` = storage 第一个非空档价格 | `bbbo` 返回所有 maker 的 global best：max bid / min ask；空侧 0 / type(uint256).max |
| `minLots` 是「整本 book」的最小档数 | **每个 maker** 各自一个 `minLots`。某 maker 的成交 lots 不足时跳过该 maker 并重算；无可行路径才 InsufficientLiquidity |
| `isActive` 反映能否成交 | `isActive` 只检查两资产 lane 是否 fresh（内部 try `bbbo`）；空 book 也返回 true，**不检查 paused**，不是流动性 gate |
| `numSlots > 2` 下追加 word 被当作异常 | 每个 extra word 对应 header 里同序的 maker record（同一 index）；并非共用首个 maker 的 base |

> 上述每一条都由 block 26713641 / 26713665 的 Titan stateOverride、
> 26700465 的历史 lane、构造 lane 的 `eth_call` 与 84 组 4–5 maker 随机
> stateOverride 对拍确认。详细数据见 [`internal.md`](internal.md) §3–§5。
> 本文件以下内容全部以**当前多 maker 形态**为准。

## 1. 身份、地址与调用链

### 1.1 地址（Ethereum Mainnet）

| 角色 | 地址 | 说明 |
|---|---|---|
| `BopAmm`（核心交易/quote 入口，也是 Titan venue `quoteAddress`） | `0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a` | `quote` / `swap` / `swapWithCallback` / `bbbo` / `isActive` / `getPairs` / `paused`；`Swapped`、`MakerFill` emitter |
| `BopAmmRouter` | `0xB098881c587f623FAC85eAe60809bEE7A174CeE7` | 用户入口：`swapWithAllowance`、`swapWithFallback`；router fee、原生 ETH |
| `Pricing` | `0xb09999a44e3240193193be9dd99cc73c8cc945a6` | `BopAmm.pricing()`；持有 asset config、lane 解读与 walkBook*；PUR lane 的 target |
| `PrioUpdateRegistry` (V2) | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` | lane storage 所在合约；stateOverride 的 key 是它，不是 BopAmm/Pricing |
| USDC（quote/hub） | `0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48` | 唯一 quote 资产，`BopAmm.usdc()` immutable |
| 原生 ETH 哨兵 | `0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE` | **仅 Router 层**；核心 BopAmm 是纯 ERC-20 |

`BopAmm.pricing()`、`BopAmm.usdc()` 是 immutable 只读；init 时应从 BopAmm
重读并校验这些地址，不要只依赖常量猜测。

**旧部署不要用**：2026-08-23 调研文档里的
`0xB09AaA5614916d7AEb59C295C52c92ca82aDdD76`（BopAmm）和
`0xB0999914B3DE1be58Ef2416af09Bd2E7F8AaD03C`（Pricing）是**旧一代部署**，
当前仍在链上有代码但 codehash 不同；本文所有数字都针对上面 2026-09 的部署。
（Sourcify 对当前 BopAmm 的 exact_match 时间是 2026-09-16。）

### 1.2 当前版本指纹（升级识别基线，2026-12-26）

在 block **26700465** 与 **26713627** 两处 `eth_getCode` 完全相同；
记录 `keccak256(runtime code)`：

| 合约 | runtime bytes | runtime codehash |
|---|---:|---|
| `BopAmm` | 7453 | `0xbae2a8ec2d449ec965078332fda882eec8d2097ea034a177cc2860a7b43e46d0` |
| `BopAmmRouter` | 5404 | `0xde103bb02cee9fe6e60ead1a1d9d7d079d4ff0ba751afbd817fa74dd92da6417` |
| `Pricing` | 16621 | `0xbb16459ebfa29a02df6e294c624a56a5081e170a7f91c90650f04ca5b56b3dba` |
| `PrioUpdateRegistry` | 4085 | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026`（与 Kipseli/Fermi 等共享） |

- **已验证源码**：`BopAmm` Sourcify exact match（`matchId=51111361`，
  `verifiedAt=2026-09-16T09:45:03Z`，source `src/BopAmm.sol`，solc
  `0.8.24+commit.e11b9ed9`，viaIR=true，optimizer 200，evmVersion `cancun`）。
  `PrioUpdateRegistry` 也 verified（`matchId=51121980`）。
- **`Pricing`、`BopAmmRouter` 无 verified source**。本文所有 pricing 数学与
  lane 布局都来自 black-box 对拍（详见 internal.md）；任何 codehash 变化都应
  视为升级并重跑对拍。
- 读 `BopAmm` 源码可直接确认的顶层行为：`quote` 分发、`isActive` 的
  `_assetFresh`（try `bbbo`）、`swap/swapWithCallback` 的
  `whenNotPaused/nonReentrant`、deadline、`minAmountOut`、`Swapped` /
  `MakerFill` 事件；**`quote()`、`isActive()` 本身都不是 `whenNotPaused`**，
  也不做 deadline / minAmountOut 校验。

### 1.3 顶层调用链

```text
BopAmm.quote(tokenIn, tokenOut, amountIn)                       // view
  ├─ tokenIn == tokenOut  -> revert InvalidPair()
  ├─ tokenIn == USDC || tokenOut == USDC:
  │    base = (tokenIn == USDC ? tokenOut : tokenIn)
  │    return pricing.walkBookViewByToken(base, tokenIn == USDC, amountIn)
  └─ else (asset -> asset):
       usdcAmt = pricing.walkBookViewByToken(tokenIn, false, amountIn) // 卖 tokenIn
       return   pricing.walkBookViewByToken(tokenOut, true, usdcAmt)   // 买 tokenOut
```

- `isBuy = (tokenIn == USDC)`：买 base 是吃 **asks**；卖 base 是吃 **bids**。
  方向是相对 USDC 的，不是按 token0/token1 地址排序。
- `walkBookViewByToken` 先 `assetIdOfStrict(token)`（未注册 →
  `AssetNotRegistered(0)` / `0xf4f85db4`），再按 assetId 读 lane。
- `quote` 是 exact-in；调用者不提供 recipient、deadline、minAmountOut。
- `swap` / `swapWithCallback` 顶层还会做 `block.timestamp > deadline` 的
  `Expired()`、`InvalidPair()`、`whenNotPaused`、`nonReentrant` 和
  `minAmountOut` 的 `InsufficientOutput()` 检查。

`isActive(tokenIn, tokenOut)`（源码）：

```text
tokenIn == tokenOut -> false
若一边是 USDC: _assetFresh(另一个 token)
否则:          _assetFresh(tokenIn) && _assetFresh(tokenOut)

_assetFresh(token) = try assetIdOfStrict(token) 成功 &&
                     try pricing.bbbo(id) 不 revert
```

它**不判断 book 是否有量**（全 0 的 fresh book 也为 true），也**不判断
paused**；不能作为本地报价/成交的充分资格 gate。`bbbo` 成功只证明该 asset
lane 的 timestamp 通过（或至少 Pricing 的 view 没崩溃）。

## 2. 资产、pair 与拓扑

`Pricing.getAssetIds()` 返回 `[1,2,3,4,5]`；`getAssetConfig(assetId)` 返回
`(tokenAddress, decimals, tickSize, lotSize, assetMinBase)`。
block 26700465 与 26713627 两次读取一致：

| id | token | dec | tickSize (USDC raw) | lotSize (base raw) | lot 含义 | assetMinBase |
|---:|---|---:|---:|---:|---|---:|
| 1 | WETH `0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2` | 18 | 10000 (0.01 USDC) | `1e15` | 0.001 WETH | 0 |
| 2 | WBTC `0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599` | 8 | 100000 (0.1 USDC) | `1e5` | 0.001 WBTC | 0 |
| 3 | NVDAx `0xc845b2894dBddd03858fd2D643B4eF725fE0849d` | 18 | 1000 (0.001 USDC) | `1e16` | 0.01 NVDAx | 0 |
| 4 | AAVE `0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9` | 18 | 1000 (0.001 USDC) | `1e17` | 0.1 AAVE | `1e17` |
| 5 | USDT `0xdAC17F958D2ee523a2206206994597C13D831ec7` | 6 | 1 (1e-6 USDC) | `25000000` | 25 USDT | `25000000` |

- `getPairs()` 枚举：每个 asset 与 USDC 的 n 个 direct pair，再加
  n(n−1)/2 个 asset-asset cross pair，当前 n=5 → **15 pairs**，都按
  `token0 < token1` 规范化返回。**advisory enumeration**，不代表每条 lane 此刻
  有 fresh book。
- 当前实际可报价的通常只有 USDC 对 WETH（见 §8）；其他 asset lane 的
  `updateTimestamp` 是旧块（长期 stale），仍会在 `getPairs` 里出现。
- 任意 `asset→asset` 的 quote 是两段 USDC 串联（§5.5），不是单独一条 lane。
- 文件里有 `assetMinBase` 非 0 的只有 AAVE/USDT；它是「方向相关的 base 量」
  门槛（买是 output base，卖是 input base），详见 §5.4。

**符号约定**（全文一致）：

```text
D = 10^baseDecimals                       // WETH 1e18; WBTC 1e8; USDT 1e6
P = priceTicks * tickSize                 // USDC raw per 10^dec base（on-chain raw）
S = lots * lotSize                        // base raw
amountOut(base) = amountIn(USDC) * D / P  // floor，买 base
amountOut(USDC) = amountIn(base) * P / D  // floor，卖 base
```

`P` 与 `S` 都要用至少 u128/U256，乘法再除，不能先除后乘。`D` 是 **base 的
decimals**，不是永远 1e18（WBTC 的 `D=1e8` 已对拍）。

## 3. lane 的位级布局（当前多 maker 形态）

### 3.1 lane 定位

```text
LANE_STORAGE_NAMESPACE = keccak256("PrioUpdateRegistry.lane")
laneBase(assetId) = uint256(keccak256(abi.encode(
        LANE_STORAGE_NAMESPACE, Pricing, uint256(assetId))))
// Pricing.getLaneIndex(assetId) == assetId (pure)
```

- `target` 是 **Pricing**，不是 BopAmm；stateOverride 的账户 key 是
  **PrioUpdateRegistry**（`0xDa7A…6B81`）。三者不能混。
- lane 占 `laneBase .. laneBase+numSlots−1`。`laneBase` 用
  `cast keccak $(cast abi-encode ...)` 或 Rust `keccak256` 复算；
  当前 asset 1..5 的 base 见 internal.md。

### 3.2 word0

```text
word0 = (updateTimestamp << 224) | (numSlots << 216) | slots[0]
```

- `updateTimestamp` 32 bit，必须**严格等于** `block.timestamp`（±1 都 invalid：
  `StaleUpdate()` `0x666a2814` / pricing 层 `StaleBook(uint8)` `0x86fa3e43`）。
- `numSlots` 8 bit，`1 + maker 档位 word 数`。当前 WETH 实测 4（3 个 maker）；
  历史/其他快照 5（4 个 maker）；stale 的单 maker asset 为 2。
  header 的 216 bit 正好容纳 `1 + 5×43`，所以 **有效 numSlots ∈ [1,6]**；
  生产 lane 至少 2。实现应把 `numSlots > 6` / 0 当作 malformed，拒绝报价。
- `slots[0]` 的 **1 个最高 bit** 在全部观察样本为 0；实构造置 1 对
  getBook/quote 无影响 → 视为 reserved，不要用它编码任何字段。

### 3.3 `slots[0]`：5 个 maker header record

从最高位（216-bit 的 MSB）先跳过 1 个保留 bit，然后连续 **5 个 43-bit record**：

```text
rec_k = (slots0 >> (216 - (1 + 43*(k+1)))) & ((1<<43)-1)    // k = 0..4
maker_id_k         = rec_k >> 35                            // 8 bit
base_price_ticks_k = (rec_k >> 11) & 0xffffff             // 24 bit
min_lots_k         = rec_k & 0x7ff                        // 11 bit
```

- 只有前 `numSlots − 1` 个 record 对应实际 lane word；后面的 record 应忽略。
- `maker_id == 0` 是保留值；当前生产 record 都 >0。`base_price_ticks` 是
  **该 maker 自己的锚点**，不是整条 lane 共用一个；24-bit 上限 16,777,215。
- `min_lots` 范围 0..2047，语义见 §5.3；0 表示不限制。
- 第 k 个 maker 的档位就是 `slots[1+k]`（同 index 一一对应）。
- 用此公式对 Titan 实测 word 解码得到
  block 26713641：`(maker=2, base=156723, min=0)`、`(9,156717,0)`、
  `(8,156741,0)`；再后面两条为 0。对 `getBook` 的 makerId/价格/数量逐条一致。
  历史 block 26700465 的 5 个 record 为
  `(2,156735,0),(9,156760,0),(8,156790,0),(7,156695,0),(0,0,0)`。

### 3.4 `slots[1+k]`：一个 maker 的 5 bid + 5 ask

每个 word 256 bit；从 MSB 起依次 10 个 24-bit chunk，尾部 16 bit 未用
（实测置位无影响；生产为 0）：

```text
chunk_i = (word >> (256 - 24*(i+1))) & 0xffffff  // i=0..9
offset_i = chunk_i >> 12                          // 12 bit, 0..4095
lots_i   = chunk_i & 0xfff                        // 12 bit, 0..4095

i = 0..4 : bid,  priceTicks = base_price_ticks_k − offset_i
i = 5..9 : ask,  priceTicks = base_price_ticks_k + offset_i
```

- **每个 maker 用自己的 `base_price_ticks_k`**；`lots_i == 0` 表示该 chunk 空。
  档位遍历时跳过空 chunk；当前实现是按 makar 的 storage 顺序消费（§5.2），
  不是按价格排序。
- 若 bid 的 `offset_i > base_price_ticks_k`，减法会 Solidity Panic
  `0x4e487b71…11`（arithmetic underflow）。本地解析/校验必须挡住。
- 价格上限由 tickSize 与 24-bit base 共同决定：WETH 最高 `16,777,215 × 0.01
  = 167,772 USDC`；WBTC `1,677,721 USDC`；NVDAx/AAVE `16,777 USDC`；USDT
  `16.777 USDC`。
- 单档最大 4095 lots；每个 maker 每侧最多 5 档；一条 lane 最多 5 个 maker。
  因此一条 lane 每侧容量上限 = 5×4095 lots（如果 5 个 maker 都满）；
  当前 WETH 活跃 lane 的商品量远小于这个理论上限。

### 3.5 `getBook` 与 `bbbo`

- `Pricing.getBook(assetId, side)`：返回 `LevelView[]`
  `(makerId, priceTicks, lots)`，`side 0=bid,1=ask`。
  **顺序 = header record 顺序（maker k 的 5 档 storage 顺序），不是 quote
  执行顺序也不是价格序**；只返回 `lots != 0` 的档位，空档不出现。
  `getBook` 不暴露 `minLots`；要 minLots 必须解析 header。
- `BopAmm.bbbo(assetId)` → `(bestBid, bestAsk)`，单位是 **USDC raw**：
  实测是跨所有 maker 的 global best（bid 取最大、ask 取最小），不是
  storage 第一个非空档。空侧：`bestBid=0` / `bestAsk=type(uint256).max`
  （两者都空同理）。它不检查 minLots/成交量，也不等于可成交报价。
- 多个 maker 下 `getBook` 顺序与 `bbbo` 可能给出不同答案（例如
  block 26713641：getBook 第一个 bid 是 maker2 的 156641，而 bbbo 的
  bestBid 是 maker8 的 156725）。
- 旧文档「bbbo 取 storage 第一个非空档」只对单 maker（或刚好排序）成立；
  实现不要依赖它做排序。

### 3.6 与「前期单 maker 布局」的关系

旧文档的 9-bit makerId/24-bit base/11-bit minLots 读法，等价于把
`slots[0]` 最前面的 1 个 bit 并入 makerId：当 `slots[0]` 最高 bit 为 0 且
`numSlots == 2`（只有一个 maker）时，它和上述 `1-bit + 43-bit record` 得到的
makerId/base/minLots **数值上相同**，所以早期构造实验能通过。只要:
- maker id 的 9-bit 值最高位为 0（当前 id 均 <128）；
- 只有第一个 record 非零；
- 不把后 4 个 record 当成 base 0 的异常档位，
两种读法结果一致。当前多 maker 的 lane 里第二个 record 的 makerId 在旧
9-bit 对齐下会读成 `maker<<1`（如 9→18），所以旧公式不可用。

## 4. 单位与换算

记 base 为非 USDC 的 token；quote 恒为 USDC（6 decimals）。所有金额都是 raw
整数，不做 decimal 浮点。

```text
D = 10^decBase
P = priceTicks * tickSize
S = lots * lotSize
```

**买 base**（`tokenIn == USDC`，吃 asks，`i=5..9`）：

```text
if lots_i == 0: skip
S_i = lots_i * lotSize
P_i = (basePriceTicks_k + offset_i) * tickSize
capCost_i = floor(S_i * P_i / D)        // 吃光该档需要的 USDC raw
if rem >= capCost_i:  out += S_i; rem -= capCost_i
else: out += floor(rem * D / P_i); rem = 0; break
```

**卖 base**（`tokenIn == base`，吃 bids，`i=0..4`）：

```text
if lots_i == 0: skip
S_i = lots_i * lotSize
P_i = (basePriceTicks_k - offset_i) * tickSize
if rem >= S_i: out += floor(S_i * P_i / D); rem -= S_i
else: out += floor(rem * P_i / D); rem = 0; break
```

- 每个除法都 **floor**；永不 ceil、永不做 lot 对齐，也不做 sort 后的连续
  积分。输入可小于一个 lot（仍可成交，只要最后输出不为 0；见 §5.4）。
- `capCost` 是 floor 后的实际扣费；`rem >= capCost` 就整档消耗。这一细节
  与把 `S_i` 先乘除再比较等价但要注意顺序：先算整数 `capCost` 再比较。
- `D` 是 base decimals（不是 1e18）。WBTC 实测 `D=1e8`。
- 所有中间量用 U256（Solidity 0.8 checked arithmetic）：`S*P`、`rem*D`
  可能超过 u64/u128 的范围（尤其 `rem*D` 与 18-dec base）。

## 5. 精确 quote 算法（当前主网，2026-12-26）

### 5.1 顶层分发（与源码一致）

```text
if tokenIn == tokenOut: revert InvalidPair()
if tokenIn == USDC || tokenOut == USDC:
    base = tokenIn == USDC ? tokenOut : tokenIn
    out = walkBookViewByToken(base, tokenIn == USDC, amountIn)
else:
    usdcAmt = walkBookViewByToken(tokenIn, false, amountIn)
    out     = walkBookViewByToken(tokenOut, true, usdcAmt)
```

- 每一腿都会独立做 `assetIdOfStrict`、freshness（Stale）、depth / minLots 和
  `assetMinBase` 校验。因此跨 pair 的 assetMinBase 门槛分别作用在第一腿
  （tokenIn 卖出的 base 量）和第二腿（tokenOut 买到的 base 量）。
- 两腿各自 floor：`usdcAmt = floor(amountIn * P1 / D1)`，
  `out = floor(usdcAmt * D2 / P2)`；**不是**把中间量保持扩展精度最后只 floor
  一次。

### 5.2 单腿 `walkBookView`：per-maker storage 队列 + k-way merge

这是当前主网与前期单 maker 文档差别最大的部分。**不是全局价格排序**；
也不允许把每个 maker 的档位按价格重新排序。算法等价于：

1. 对每个有该方向非空档位的 maker `k`（`k = 0..numSlots−2`），把它该侧
   的 5 个 chunk **按 storage 顺序**（跳过 `lots==0`）放进队列 `Q_k`。
   价格用该 maker 自己的 base 计算（买/卖规则见 §4）。
2. 维护每个 maker 的队头指针 `pos[k]`。反复：
   - 在所有仍有队头的 maker 中，选 **当前队头价最优** 的那个：
     asks 取最小 `priceTicks`，bids 取最大 `priceTicks`。
     **同价时取 header record index 小的（先出现的）maker**。
   - 用 §4 的单档公式吃这个队头：能整档吃就 `out += S`、`rem -= capCost`
     （卖则是 `rem -= S`）并前进该 maker 的指针；剩余不足一档时做部分档：
     `out += floor(rem*D/P)`（卖是 `floor(rem*P/D)`），`rem=0`，结束。
   - 若所有队列都空而 `rem > 0` → `InsufficientLiquidity()`（整笔 revert，
     没有 partial 结果）。
3. 得到 `out` 后，检查**每个 maker 自身的** minLots（§5.3）。不满足的
   maker 会被**整个剔除**，然后用剩余 maker 的原始队列**从头重走**；
   重复直到没有违规 maker；若剔除后无法吃完全部 amount → revert。
4. 两个后置检查（见 §5.4）：`assetMinBase`、以及非零 amount 的零输出
   guard。两者按链上实际顺序如下：先零输出/深度（`0xf511b39f` 或
   `InsufficientLiquidity`），然后 `assetMinBase` 的 `BelowAssetMinimum`；
   §5.4 给出观测到 selector。

关键点：

- **每个 maker 自身的档位不会按价格排序**。若 maker 的 storage 是
  `[(offset 20,100),(offset 5,100)]`，当前链会按 20 的价先吃；用
  `eth_call(stateOverride)` 已实测（见 internal.md §4.2）。生产 maker 应该
  提交按优→劣的 ladder，但合约本身不校验也不排序。**本地实现不要擅自排序**。
- 跨 maker 的 head 选择是真正的价格优先；因为每个 maker 的下一档只有在它
  当前档被吃完后才暴露。不要先把所有 maker 的档位合在一起按价排序，
  这样会把某个 maker 后面的更优档「提前」；链上不会。
- 同价 tie 由 header order 决定（实测把 header `[2,1]`/`[1,2]` 对调，
  成交归到前者）。因为价格相同，amountOut 可能一样；但会影响哪个 maker
  被扣减、以及 minLots 跳过，所以本地要按 header 顺序实现 tie。
- 空 chunk 对队列直接跳过；不是 break 整个 book（旧文档这一条的早/晚期
  争议以当前「按 maker 队列」为准）。

伪代码（可直接翻译成 Rust）：

```text
fn walk(makers, side, amount):
    active = all maker indices                       // 初始全部；被 minLots 剔除后从这里重来
    loop:
        queues[k] = [(priceTicks, lots, level_idx)] in STORAGE ORDER,
                    skipping lots==0, for k in active
        pos[k] = 0; rem = amount; out = 0; fillBase[k] = 0
        while rem > 0:
            candidates = { k in active | pos[k] < len(queues[k]) }
            if candidates empty: revert InsufficientLiquidity
            k = argmin/argmax over candidates of head price
                (tie: smaller header index)
            (priceTicks, lots) = queues[k][pos[k]]
            ... §4 的单档公式；把该档的 base 消耗计入 fillBase[k] ...
            if 该档被整档消耗: pos[k] += 1
        if amount > 0 and out == 0: revert (zero-output guard)
        bad = [k in active | makerFillLots(k) > 0
                 && floor(fillBase[k] / lotSize) < minLots[k]]
        if bad empty:
            check assetMinBase ... ; return out
        active = active \ bad
        if active empty: revert InsufficientLiquidity

// 买: fillBase[k] = 该 maker 的 base 输出之和 -> floor(fillBase/lotSize)
// 卖: fillBase[k] = 该 maker 的 base 输入之和 -> floor(fillBase/lotSize)
// 注意：minLots 用 floor，不能用 ceil；每 maker 的 fillBase 是该 maker
//       所有被吃档位之和，而不是单个档位。
```

### 5.3 `minLots`（per-maker，跳过/重算）

- `minLots` 来自 header record，11-bit（0..2047）；**0 = 不限制**。
- 判定：对每个本次被分配到正成交量的 maker：
  - 买 base：`floor(该 maker 的总 base 输出 / lotSize) >= minLots_k`
  - 卖 base：`floor(该 maker 的总 base 输入 / lotSize) >= minLots_k`
- 不足不直接失败：**剔除该 maker，保留其余 maker，用原始 amount 从头重走**
  （包括重新选择队头、重新计算所有量）。可能连锁导致另一批 maker 也不足；
  继续迭代。最终没有可成交路径 → `InsufficientLiquidity()`。
- 被剔除的 maker 不产生 Fill、不扣 lots。未成交的 maker 的 minLots 不检查
  （例如它完全没有被选中）。
- 有 `minLots` 时，价格优先的选择可能被跳过：某 maker 的 head 价格更优，
  但若按该价格它只能成交到不足 minLots 的量，它会被整体跳过，改用下一个
  maker 的（更差）价。实测：M2 ask 100005 minLots=100、M1 ask 100020
  minLots=0，输入 50 USDC → 实际走 M1（不是 M2）；输入 100.005 USDC →
  恰好走 M2 的 100 lots；输入 101 USDC → M2 100 lots + M1 部分。
  详见 internal.md §4.3。
- 旧文档「整本 book 的唯一 minLots」只适用于单 maker lane；不能把多 maker
  的 minLots 取 min/max 或只检查第一个。

### 5.4 边界 / 零输出 / 校验顺序

- **amountIn == 0**：WETH 的 `quote(...,0)` 返回 0（即使 minLots>0，也
  不会进入成交循环；已实测）。但注意 `assetMinBase` 非 0 的 asset 对
  0 输入是否会 `BelowAssetMinimum` 未单独实测；本地不要无条件 assume。
- **非零 input 但整数 floor 输出为 0**：链上不返回 0，而是 revert。
  - 卖 WETH→USDC 的极小量（输出 USDC=0）实测 revert selector
    `0xf511b39f`，参数恒为 `1`（名称未在 IPricing 接口中给出；`eth_call`
    返回 `0xf511b39f000…001`）。
  - 构造 WBTC lane 后 `USDC→WBTC` amountIn=1（输出 WBTC=0）实测
    `InsufficientLiquidity()`（`0xbb55fd27`）。即**方向不同 selector 可能
    不同**，但两者都说明「非零入、零整数出」不可作为成交价。
  - 实现应统一返回 Err；不要返回 `Ok(0)`（非零 amount 时）。
- **深度不足**：遍历完所有可用档后 `rem > 0` → `InsufficientLiquidity()`。
  即使是「只差 1 wei」也不允许部分成交；`quote` 没有 partial 语义。
- **bid offset > basePriceTicks**：Solidity checked arithmetic underflow →
  Panic `0x4e487b71…11`；本地解析时按 malformed 拒绝，不报价。
- **校验顺序（观测/源码综合）**：
  1. `tokenIn == tokenOut` → `InvalidPair()`（`0x1e4f7d8c`）；
  2. token 未注册 → `AssetNotRegistered(uint8)`（`0xf4f85db4`）；
  3. lane stale → `StaleUpdate()`（`0x666a2814`）或 `StaleBook(uint8)`
     （`0x86fa3e43`）；
  4. 定点算术/Panic（越界）；
  5. walk 深度 / minLots 迭代 → `InsufficientLiquidity()`；
  6. 零输出 guard（`0xf511b39f`/`InsufficientLiquidity`，依方向）；
  7. `assetMinBase` → `BelowAssetMinimum(uint8,uint256,uint256)`
     （`0x17f45e0c`），其中 actual/required 均为 base raw。
  `minLots` 与 `assetMinBase` 的先后：旧 trace 与实测都支持「minLots 先，
  assetMinBase 后」；在同时失败时不要依赖 selector 来区分，按上述顺序实现即可。
- **assetMinBase**：卖 base 比 `amountIn`，买 base 比 `out`（不是中间 USDC）；
  0 时无门槛。例：asset4 AAVE 的 `assetMinBase=1e17`，卖 1e15 会
  `BelowAssetMinimum`（actual 1e15, required 1e17）。
- **quote 不吃 lot 取整**：输入可小于 1 lot，只要输出 >0；也不把输出按 lot
  对齐，只 floor。但 minLots 的 floor 计数量可能使小额被拒。

### 5.5 跨 pair（asset→asset）两段

跨 pair 不需要新状态源，就是两次单腿 `walkBookViewByToken`：

```text
usdcAmt = walkBookViewByToken(tokenIn,  false, amountIn)   // 卖 tokenIn，吃其 bids
out     = walkBookViewByToken(tokenOut, true,  usdcAmt)     // 买 tokenOut，吃其 asks
```

- 如果第一步 `usdcAmt` 无法吃完全部 amountIn → 整笔 revert（第二腿不会执行）。
- 第二步以第一步的 USDC raw 作为 exact input；每腿各自 floor。
- 每一腿都走 §5.2 的多 maker k-way，且各自执行 minLots / assetMinBase /
  zero-output 检查。例如第一腿的输出 USDC 不会受 assetMinBase 影响
  （assetMinBase 是 base 量；卖 base 检查 input，买 base 检查 output）。
- 本地建模：只建 asset/USDC 的 5 个 direct 池即可；跨 pair 由路由串这两条边
  （数学完全等价）。若需要单独对外暴露跨 pair，做纯函数 `quote_cross`。
  不要重复 grant 或把两段压缩成一个 floor。

### 5.6 当前链上例子（block 26713641 的 Titan 快照）

Titan venue "Bebop" 的 stateOverride 在 block 26713641（timestamp
1798277399，slot 15954448）给出 `numSlots=4`、3 个 maker：
`(id=2, base=156723, min=0)`、`(9,156717,0)`、`(8,156741,0)`；
asks 的 `getBook`（storage 顺序）例如：
maker 2 的 `156923,157080,157237,157708,158336`，maker 9 的 `156763`，
maker 8 的 `156757,156759,156797,156874,156992`（lots 略）。
`bbbo(1) = (1567250000, 1567570000)`，不是 getBook 的第一条
（第一 bid 为 maker2 1566410000）。几条 quote 实测：

| 调用 | amountIn | amountOut |
|---|---:|---:|
| `USDC→WETH` | 1,000,000 | 637,930,044,591,310 |
| `USDC→WETH` | 10,000,000 | 6,379,300,445,913,101 |
| `USDC→WETH` | 1,000,000,000 | 637,930,044,591,310,116 |
| `WETH→USDC` | 1e15 | 1,567,250 |
| `WETH→USDC` | 1e16 | 15,672,500 |
| `WETH→USDC` | 1e17 | 156,725,000 |

（完整 quote 序列、随机对拍与 state word 见 internal.md §3–§5。）

## 6. 同块多笔成交：book 的扣减规则

第一笔之后，`walkBookMutate` 会通过
`Pricing.persistDeduction(assetId, newSlots, updateTimestamp)` → 内部 self-call
`PrioUpdateRegistry.updateState(...)` 把扣减后的 slots 写回 lane；timestamp
仍是本块，所以同块后续 tx 继续用扣减后的 book。跨块全部失效。

**扣减规则**（对选中的每一个档位独立）：

```text
newLots = lots - ceil(consumedBase / lotSize)
consumedBase = 买：该档实际输出的 base raw（out）
               卖：该档实际输入的 base raw（in）
```

- `ceil(x / lotSize) = (x + lotSize - 1) / lotSize`；`consumedBase == 0`
  的档不动；整档吃完 `ceil(S/lotSize)=lots` → `newLots=0`，档位从
  getBook/后续 walk 中消失。
- `header`（makerId/basePriceTicks/minLots/保留 bits）不变；`numSlots` 不变。
- 同块可连续吃：`simulate_swap_mut` 必须按此更新本地 lots（并保留
  maker/header），让下一笔 quote 与链上一致。**not** 只是更新全局累计量；
  是逐档、按 maker word 的真实 lots 扣减。
- `walkBookMutate` 返回的 `Fill[]` 按 **maker 聚合**（一个 maker 所有被吃
  档位合成 1 个 Fill），顺序是 header record 顺序（不是执行顺序）；
  `inAmt/outAmt` 合计。每个 Fill 包含 makerId、maker 地址、inAmt、outAmt、
  hook flags。
- 因为扣减 per level 使用 ceil，`out` 虽可能小于 1 lot，也可能消耗 1 个
  lot 的容量；不要按「成交 lots 的精确小数」来扣，必须照上面 ceil 公式。
- 本地 `simulate_swap_mut` 只在同一 quote block 有意义；lane_block 不匹配
  / stale 时不得改动可报价状态（或直接返回 Err）。

## 7. 成交与结算路径（只说明与模拟器的关系）

- `BopAmm.swap`：**push-payment**。调用前必须先把 `amountIn` 的 tokenIn 转到
  BopAmm；合约不 `transferFrom` 调用者。检查 deadline / minAmountOut /
  whenNotPaused，发 `Swapped(...)`。
- `BopAmm.swapWithCallback`：flash 模式；先发 tokenOut，再回调
  `bopAmmSwapCallback(tokenIn, tokenOut, amountIn, amountOut, recipient, data)`
  让调用者补足 tokenIn；仍然 whenNotPaused/nonReentrant/deadline。
- `BopAmmRouter.swapWithAllowance`：普通用户入口，ERC20 先 approve Router；
  原生 ETH 用哨兵地址 + `msg.value`。`swapWithFallback`：先 try BopAMM 腿，
  该腿 revert 或扣费后不满足 minAmountOut → 白名单 adapter 的 Bebop RFQ；
  RFQ 腿不收 BopAmmRouter fee。
- **核心 BopAmm quote 没有 fee**：`walkBookView` 不做 fee 乘法，价差来自
  bid/ask offset。Router 的 integrator fee 是 router 层：
  `fee = (bps << 160) | feeRecipient`，bps 上限 1000；在成功 BopAmm 输出上
  先扣 `floor(amountOut * bps / 10000)` 再比较 `minAmountOut`；不能把它
  写进本地池 quote 数学。`/quote` API 返回的是扣费后的 router 输出。
- BopAmm 自身有 `paused()` / `pause()` / `unpause()`（Ownable、Pausable）：
  `swap`/`swapWithCallback` 带 `whenNotPaused`，但 **`quote`、`isActive`
  不检查 paused**。本地 `simulate_swap` 应把 `paused` 纳入可执行 gate，
  并在 `paused()` 返回 true 时拒绝；纯数学 `quote_exact_in` 可不 gate。
- 结算：`walkBookMutate` 得到 `Fill[]`（按 maker 聚合），BopAmm 让 maker
  `transferFrom(maker → recipient)` 出 tokenOut，把 tokenIn 转给 maker；
  emit `MakerFill`（每个 Fill）。跨 pair 是两个 walk/settle 腿，但整笔只发
  一个 `Swapped`。
- **事件**（全串）：
  - `Swapped(address indexed sender, address indexed tokenIn, address indexed
    tokenOut, uint256 amountIn, uint256 amountOut, address recipient)`
    topic0 `0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d`；
  - `MakerFill(uint8 indexed makerId, address indexed tokenIn, address indexed
    tokenOut, uint256 amountIn, uint256 amountOut)` topic0
    `0xea517215d352d6f050ff2edf87054f872fa70a812f2b81c555ad79f8a398d678`；
  - `Paused(address account)` topic0
    `0x62e78cea01bee320cd4e420270b5ea74000d11b0c9f74754ebdbfc544b05a258`、
    `Unpaused(address account)` topic0
    `0x5db9ee0a495bf2e6ff9c91a7834c1ba4fdd244a5e8aa4e537bd38aeae4b073aa`
    （两者 args 均非 indexed；`account` 是 caller/admin）；
  - `OwnershipTransferred(address,address)` 不影响报价。
- **lane 写入没有事件**（registry updater 管理事件之外）；不能靠日志重建
  next-block book。`Swapped` 也不足以重建跨 pair 的中间 USDC（它只给最终
  amountOut）；同块扣减请用 `MakerFill` 的每 maker、每腿 base 量（见
  implementation.md §7）。
- `BopAmm.getPairs()` 是 advisory；有 15 项并不代表 15 个都可报；`isActive`
  也不是流动性/paused gate。

## 8. 状态获取、freshness 与数据面

### 8.1 链上状态是「按块瞬时」的

- lane 的 `updateTimestamp` 必须等于当前 `block.timestamp`；`±1s` 全部
  `StaleUpdate`/`StaleBook`。普通 `eth_call(..., "latest")` 同块之后几乎总是
  stale；`Pricing.getBook` 也一样（在 block 26700465 canonical 上就是 stale）。
- 合法复现必须：
  - `eth_call` 的 `block_identifier` 钉在 lane 写入/目标块；
  - 用 `{registry: {stateDiff: state_overrides}}` 叠加该块的 lane；
  - 或同一块的 `blockOverrides.time` 与之对齐（Titan 方案）。
- 不能把上一块的 book 当作 current quote；StateSpace 要有 freshness gate：
  `lane_block == processed_head + 1`、`updateTimestamp == block_time(lane_slot)`，
  `now <= block_time`（与 Kipseli 相同口径；详细在 implementation.md）。
- `quote`/`isActive` 无 paused 检查；`swap` 有；所以「view 可报价」≠「可成交」。

### 8.2 主源：Titan v2 stateOverride（已实锤）

Titan 公网 pAMM stream / JSON-RPC 的 venues 中 **maker="Bebop"** 存在，
`quoteAddress = 0xB09AAA…`（= BopAmm），`pricedAddresses` 也为 BopAmm。
实采（2026-12-26）`titan_getPammVenues`（EU data host）：

```text
maker          = "Bebop"
quoteAddress   = 0xb09aaa8933626d7e4c48d65dad2d77021cfbca9a
pricedAddresses= [same]
assetPairs     = [ {WETH, USDC} ]   // 当前只有 WETH/USDC 在列
pairSequences  = [294307619093307208360788581]
slot           = 15954448
blockNumber    = 26713641
timestamp(ns)  = ...
stateOverride  = {
  registry(0xDa7A…): { stateDiff: {
     laneBase(asset1)+0 … +3 : 4 个 word
  }},
  another account …: {balance/nonce}  // 忽略
}
```

- venue 的 `slot` → `block_time = 1606824023 + 12*slot`；实测恰等于 lane 的
  `updateTimestamp`（1798277399），也等于 `timestamp``秒`部分。
  `venue.blockNumber` 即目标块号。
- stateOverride 的 account key 是 **PrioUpdateRegistry**；`stateDiff` 的 slot
  key 直接是 `laneBase(assetId)+i`。当前 WETH lane 出现 4 个 key
  （i=0..3，对应 numSlots=4）；`stateDiff` 里的其他账户只是 balance/nonce
  覆盖，忽略。
- 还有 `assetPairs` 里可能只列当前有活跃 book 的 pair；**不在列表 ≠ 没有
  流动性**。没有本 asset lane 的 venue 帧不要清空旧 book；只是不用它。
- Titan 的 `stateOverride` 对 BopAmm `/state` API 的 `state_overrides` 是同一
  语义（raw slot values）；不要把 `contract` 写成 BopAmm/Pricing。Bebop 官方
  quickstart 明确 `{contract: {"stateDiff": state_overrides}}` 的 `contract`
  来自响应（= registry）。
- **目前 Titan Bebop 只报 WETH/USDC**（assetPairs 1 条）。其他 4 个 asset
  的链上 lane 是旧块 stale；不能因为 `getPairs` 有 15 对就建 15 个可报池。
  若将来 assetPairs 增加/变成多 asset，按 laneBase(assetId) 动态对应即可。

### 8.3 Bebop 官方 API（REST / WS）

基础：`https://api.bebop.xyz/bopamm/ethereum/v1`，需要 Bearer API key。
官方文档：<https://docs.bebop.xyz/bopamm/quickstart>、
<https://docs.bebop.xyz/bopamm/introduction>。

| 面 | 内容 / 语义 |
|---|---|
| `GET /assets` | assetId、token、tickSize、lotSize、decimals、operator；可用作 asset 元数据 |
| `GET /state` | `stateBlock`、`stateBlockTimestamp`、`targetBlock`、`targetBlockTimestamp`、`contract`(= registry)、`state_overrides`（slot→value）、`books`（assetId→{bids,asks} 十进制） |
| `WS /state` | 与 REST 同构的 protobuf `StateSnapshot`；连上可能先发一个 metadata-only 帧（books 空），要等有 levels |
| `GET /quote` | 标准 Bebop quote 响应，返回 `swapWithFallback`/`swapWithAllowance` calldata（含 router fee；非本模块 quote 引擎用） |

官方 quickstart 的字段语义（按文档）：

- `stateBlock` = 该快照有效的块；用它作为 `eth_call` 的 `block_identifier`，
  并传入 `state_overrides`。
- `stateBlockTimestamp` = stateBlock 的 Unix 秒；
- `targetBlock` = signed books 指向的下一块（`targetBlockTimestamp` 是预期
  时间）。它作为元数据；官方示例的调用锚点仍是 `stateBlock`。
- `contract` = state override 的 target（= registry）。
- **使用前**应以 `updateTimestamp` 与所用块的 timestamp 复核；我们没能在
  无 API key 的条件下实测 official `/state`，这一条来自文档语义，实现时要
  记录 live 样本（见 internal.md §6）。

WS proto（官方 quickstart 给出；字段号）：

```proto
message Level { string price=1; string size=2; }     // USDC/base 与 base 数量
message AggregatedBook { repeated Level bids=1; repeated Level asks=2; }
message StateSnapshot {
  uint64 state_block = 1;
  uint64 target_block = 2;
  map<string, AggregatedBook> books = 6;     // assetId string -> book
  map<string, string> state_overrides = 7;   // slot hex -> value hex
  uint64 state_block_ts = 8;
  uint64 target_block_ts = 9;
}
```

- WS **没有 `contract`**；从 `GET /state` 读一次并复用 registry 地址。
- `books` 是展示口径（price 是 USDC per 1 base 的十进制字符串，size 是 base
  数量），**不能拿来做 maker-level 的 minLots**。若只用它：先按
  `pricing.getAssetConfig` 的 tickSize/lotSize 反算：
  `priceTicks = round(price*1e6/tickSize)`、`lots = round(size*10^dec/lotSize)`，
  再校验 `priceTicks*tickSize/1e6 == price`、`lots*lotSize/10^dec == size`；
  精度不齐就丢弃该条，**以 `state_overrides` 为准**（可还原 maker 级
  header/minLots）。`books` 只有聚合后的价格/数量（无法知道 makerId 与
  minLots），不可作为本地完整 book。
- `state_overrides` 是 slot→value 的 stateDiff；先按 laneBase(assetId)
  定位 `word0`、读 numSlots，再取同 asset 的后续 words；**不要假设只有
  WETH 一条 lane**。官方 quickstart 就是直接把整个 `state_overrides` 传
  `stateDiff`；实现仍要逐 lane 校验。
- `/assets` 可以替代 init 的部分 getAssetConfig；主实现以链上
  `pricing.getAssetConfig` 为准。

### 8.4 可信状态源总结

| 数据 | 来源 | 备注 |
|---|---|---|
| 价格 lane（header + maker ladders + minLots） | Titan v2 stateOverride（首选；已实测 venue `Bebop`）/ Bebop `/state` + WS | 只有 next-target 快照能证明下一块；latest 链上 view 只能验 old block |
| 本块内已成交扣减 | `MakerFill` 事件（见 implementation §7）/ 可在 anvil 里重放 | 不是 `Swapped` 的最终 amountOut；`MakerFill` 的 in/out 是 per-maker per-leg |
| `paused` | `BopAmm.paused()` init/维护 + `Paused`/`Unpaused` 日志 | quote/isActive 不 gate；swap 有 whenNotPaused |
| asset config（decimals/tickSize/lotSize/assetMinBase） | `Pricing.getAssetConfig(id)` init/维护 | 可能 admin 改；无事件必需 watch，可 maintenance |
| asset ids / getAssetIds | `Pricing.getAssetIds()` init | 当前 [1..5] |
| `makerAddress` | `Pricing.makerAddress(id)` | 只用于 Fill 归属/核验；报价不需要 |
| 当前 mainnet BopAmm/Titan 支持 | getPairs / venue assetPairs | 当前只有 WETH/USDC 有 next-block 状态 |

## 9. 已知边界 / 未公开事项

1. `Pricing` 和 `BopAmmRouter` 无 verified source；本文 pricing 位布局/算法
   由 stateOverride 对拍固定，升级必须重测。`Pricing` 的具体 error 名字对
   `0xf511b39f` 找不到 4byte 记录（只在 WETH sell 的零输出边界观测到）。
2. `slots[0]` 的最高 1 bit 与 `slots[1+k]` 低 16 bits 的语义未知（实测不
   影响报价，生产为 0）；不要依赖它们。
3. 多 maker 的算法（k-way per-maker storage queue + per-maker minLots 迭代）
   为 black-box 推得：对 1–3 maker（排序 ladder）240 组与 4–5 maker（乱序）
   84 组随机内容与链上 quote 逐步一致（见 internal.md）。仍需在实现后
   用自己的 Rust 版本跑 live 对拍；任何 codehash 变更要重跑。
4. 当前 Titan Bebop venue 只提供 WETH/USDC 一条 assetPair（asset1 lane）；
   其他 asset 有 getAssetConfig 和 getPairs 条目，但链上 lane 是旧块 stale。
   不要把「getPairs 15」或「getAssetIds 5」当成有 15/5 个可报池。
5. `quote()`/`isActive` 不看 paused；`isActive` 空 book 也 true。不要把
   isActive 当容量/暂停 gate。
6. 当前链上 `quote` 的 exact-out 不存在；本地 exact-out 只能自行反解，
   必须标注「本地近似，非链上入口」；不要伪装成链上已支持。
7. `targetBlock` 与 `stateBlock` 的官方字段语义按 Bebop quickstart 文档记录；
   无 API key 未实采；实现前用一次真实 `/state` 响应确认 timestamp 绑定。
8. 同块内若有**晚到的同一 target block 的第二份 Titan snapshot**，直接覆盖
   会丢掉已应用的 MakerFill 扣减；实现必须拒绝/重放（见 implementation §5.5）。
   现有生产是否会出现该情况尚未观测到。

## 10. 与预期开发流程的衔接

- 第 1 步：先按 §3 的 `parse_lane`、§5 的 `walk` 纯函数跑通本地单测与
  固定 stateOverride 对拍（先用 internal.md 的 block 26713641 真实 book）。
- 第 2 步：接 Titan `Bebop` venue → 3 个 maker 的 lane；再跑同一 block 的
  quote/多 maker 随机对拍。
- 第 3 步：接 `MakerFill` / `Paused` / `Unpaused` 事件与 `processed_head`
  freshness gate；用 anvil fork 做同块扣减与事件回放。
- 第 4 步：2026-12-26 已完成 `src/propamms/bopamm_prop/` 的 types/math/pool/
  titan/batch/factory 与 21 个 BopAmm 定向单测；后续扩展仍须按
  implementation.md §9 的验收清单补测试。
