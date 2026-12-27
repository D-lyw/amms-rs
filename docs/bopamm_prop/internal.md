# bopAMM 机制逆向与对拍记录

> 时间：2026-12-26。对象：Ethereum Mainnet，chainId 1。
> 结论（当前多 maker 形态）见 [`protocol.md`](protocol.md)；
> 实现设计见 [`implementation.md`](implementation.md)。
> 本文保留 2026-12-24 版前期分析之后的**复核证据、被推翻的假设与陷阱**。
> 只保留对后续实现有约束力的原始数据；辅助脚本不在仓库内。

## 1. 源码、地址、版本指纹

### 1.1 Sourcify / verified source

- **BopAmm** `0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a`：Sourcify
  `exact_match`，`matchId=51111361`，`verifiedAt=2026-09-16T09:45:03Z`；
  source `src/BopAmm.sol`；solc `0.8.24+commit.e11b9ed9`，viaIR=true，
  optimizer runs 200，evmVersion `cancun`。metadata/source 可直接查：
  `https://sourcify.dev/server/v2/contract/1/<addr>?fields=compilation,metadata,sources`。
- **PrioUpdateRegistry** `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`：
  `exact_match`，`matchId=51121980`（与 Kipseli/Fermi 同一共享合约）。
- **Pricing** `0xb09999a44e3240193193be9dd99cc73c8cc945a6` 与
  **BopAmmRouter** `0xB098881c587f623FAC85eAe60809bEE7A174CeE7`：Sourcify
  `match=null`，没有 verified source；pricing 数学与 lane 布局都是 black-box
  对拍得出。
- 从 verified `BopAmm.sol` 直接确认的行为（不需猜）：
  - `quote` 的 USDC 单腿 / asset-asset 两腿分发；
  - `isActive` 调 `_assetFresh`，其内部 try `assetIdOfStrict` 与 `pricing.bbbo(id)`；
  - `swap` / `swapWithCallback` 带 `whenNotPaused`、`nonReentrant`、deadline、
    `minAmountOut`；`quote` / `isActive` / `paused` 这些 view 不 gate paused；
  - `Swapped` 在成功 swap 后发射；`MakerFill` 在 `_settle` 每个 Fill 发一次；
  - BopAmm 有 OZ `Pausable`，事件 `Paused(address)` / `Unpaused(address)`；
  - 跨 pair 走 `_swapCross` 的两条 `walkBookMutateByToken` 与两次 `_settle`，
    每次 settle 发该腿的 MakerFill；最终只发一个 `Swapped`。

### 1.2 codehash （block 26700465 与 26713627 均相同）

| 合约 | bytes | runtime keccak |
|---|---:|---|
| BopAmm | 7453 | `0xbae2a8ec2d449ec965078332fda882eec8d2097ea034a177cc2860a7b43e46d0` |
| BopAmmRouter | 5404 | `0xde103bb02cee9fe6e60ead1a1d9d7d079d4ff0ba751afbd817fa74dd92da6417` |
| Pricing | 16621 | `0xbb16459ebfa29a02df6e294c624a56a5081e170a7f91c90650f04ca5b56b3dba` |
| PrioUpdateRegistry | 4085 | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` |

**旧部署**（2026-08-23 调研里写的地址）：
`0xB09AaA5614916d7AEb59C295C52c92ca82aDdD76`（BopAmm）与
`0xB0999914B3DE1be58Ef2416af09Bd2E7F8AaD03C`（Pricing）也仍有 code，
但 codehash 分别为 `0x0d2a9135…` / `0x05e215d7…`，是旧一代，不能用本篇的
数字（且旧一代 lane 布局不同）。当前部署是 2026-09 的这组五个地址。

## 2. 复核起点：前期（2026-12-24）分析中保留与需修正的部分

**保留（与本次一致，仍按原式使用）**：

- laneBase = `keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), Pricing,
  uint256(assetId)))`；laneIndex = assetId。
- `word0 = (updateTimestamp << 224) | (numSlots << 216) | slots[0]`。
- `updateTimestamp == block.timestamp` 严格（±1 → stale）。
- 4 个方向/整数公式：`P = priceTicks*tickSize`、`S = lots*lotSize`、
  `D = 10^baseDecimals`，buy 的 `capCost = floor(S*P/D)`，卖/买分支的
  floor 规则，`assetMinBase` 的方向，`ceil(consumed/lotSize)` 的扣减。
- asset config 表（2026-12-26 在 26700465 / 26713627 重读仍一致）。
- 多 maker 聚合在 off-chain 完成后由 builder 每块写入；lane 是 each-block
  瞬时状态。builders 约束与余额结算路径不属 quote 数学。

**必须改正（前期→当前主网实测）**：

| 前期写法 | 实测（2026-12-26） |
|---|---|
| `numSlots` 恒 2；>2 是非生产 | 当前 WETH lane `numSlots=4`（3 maker）；历史 26700465 `numSlots=5`（4 maker）；stale assets 2–5 仍为 2（单 maker） |
| 单 maker 的 9-bit makerId 布局，其余 172 bit unread | `slots[0]`: 1 个保留 bit + 5×43-bit record (makerId 8 / basePrice 24 / minLots 11)。旧读法在单 maker（高位 0）时恰好相同 |
| quote 按 storage 线性遍历，不排序 | 跨 maker 为 **k-way merge**（每 maker 只看当前 head 的最优价），**每 maker 内部仍是 storage 顺序**，不按价排序；`getBook` 返回顺序不是执行顺序 |
| 档位须由生产方按优→劣（合约不强制） | 合约确实不排序也不校验；乱序时按 storage 顺序走。本地不要为其排序（否则 phantom quote） |
| `bbbo` 取 storage 第一个非空档 | global best：所有 maker 的 max bid / min ask；空侧 0 / max |
| minLots 是整本 book 的最小档数 | **per-maker**；某 maker 实际 fill lots 不足 → 剔除该 maker 并重算，不是整笔直接 revert |
| 追加 word 视为异常/non-production | 每个 additional word 对应同 index 的 header maker record |
| `isActive` 语义暗示可成交 | 只 try `bbbo`；空 book 也 true，不 gate paused；只能当 lane-fresh 的弱提示 |

## 3. 2026-12-26 现场：多 maker 状态与位布局

### 3.1 Titan v2 venue `Bebop` 的实际快照

`POST https://eu.data.titanbuilder.xyz/data`，
`{"method":"titan_getPammVenues","params":[]}`，返回 venues 中
maker=`Bebop` 的 entry（2026-12-26 首次采样）：

```text
quoteAddress = 0xb09aaa8933626d7e4c48d65dad2d77021cfbca9a  (BopAmm)
pricedAddresses = [same]
assetPairs = [{token_1: WETH, token_2: USDC}]           // 当前仅 1 对
pairSequences = [294307619093307208360788581]
slot = 15954448, blockNumber = 26713641, timestamp(ns)=1798277399…
```

`stateOverride` 有两个 account：

- `0xDa7A…6B81`（registry）的 `stateDiff`：4 个 slot，key 是
  `laneBase(asset1)+0..3`。值（完整 32-byte）:
  - `…da73`: `0x6b2f891704010132198000902642d0001004c88a000000000000000000000000`
  - `…da74`: `0x05200c0ef01818c02136302e5d702e0c803916507320209f3d90d964d0d90000`
  - `…da75`: `0x02d13f00000000000000000000000002e13f0000000000000000000000000000`
  - `…da76`: `0x0104fc033fff080fff0f5fff00000001027e01227e038fff085fff0fbfff0000`
- 另一 account（`0x75d0…`）只有 balance/nonce，忽略。

laneBase(asset1)=
`0x1fd1c7879134a4dcfaf535985d68faba9674dc184b05b94e167efbe9c2b3da73`。
`slot_time = 1606824023 + 12*15954448 = 1798277399`，等于
`word0 >> 224`，也等于 `venue.timestamp` 的秒部分。

解码 word0：`updateTimestamp=1798277399`，`numSlots=4`。用
`1 个保留 bit + 5×43-bit record` 的公式（protocol §3.3）：

```text
record 0: makerId=2, basePriceTicks=156723, minLots=0
record 1: makerId=9, basePriceTicks=156717, minLots=0
record 2: makerId=8, basePriceTicks=156741, minLots=0
record 3/4: 0
```

level word 0..2（即 base+1..+3）按 10×24-bit 解码后，与 `getBook` 逐项一致：

`getBook(1,0)`（bids，storage/header 顺序）：

```text
(2,156641,12) (2,156484,24) (2,156327,33) (2,155856,46) (2,155228,46)
(9,156672,319)
(8,156725,1276) (8,156690,4095) (8,156613,4095) (8,156496,4095)
```

`getBook(1,1)`（asks）：

```text
(2,156923,57) (2,157080,115) (2,157237,159) (2,157708,217) (2,158336,217)
(9,156763,319)
(8,156757,638) (8,156759,638) (8,156797,4095) (8,156874,4095) (8,156992,4095)
```

`bbbo(1)` = `(1567250000, 1567570000)`。注意：
`getBook(1,0)` 第一个 bid 是 maker2 的 `156641`，而 `bbbo` 的 bestBid 是
maker8 的 `156725`；`getBook(1,1)` 第一个 ask 是 maker2 的 `156923`，
bbbo 的 bestAsk 是 maker8 的 `156757`。→ bbbo 不是「storage 第一个」。

同一 block/time 的 `BopAmm.quote`（`eth_call` + stateOverride）与本地
`walk2` 模型在全部非零输出样本上逐位；值：

```text
USDC→WETH amountIn: 1, 100000, 1000000, 10000000, 100000000, 1000000000
out:                637930044, 63793004459131, 637930044591310,
                    6379300445913101, 63793004459131011,
                    637930044591310116
WETH→USDC amountIn: 1e15, 1e16, 1e17
out:                1567250, 15672500, 156725000
```

（WETH→USDC 极小 amount 1..5e8 的输出 floor 为 0 → 链上 revert；
见 §4.4。）

用最终 walk2 + 零输出 guard 在真实快照上对 13 个买/卖金额共 26 点，
26/26 逐位一致。

### 3.2 历史 26700465：numSlots=5、4 个 maker

从 block 26700465 的 canonical registry storage 读出 5 个 word（`laneBase+0..4`）：

```text
word0 0x6b2d1a4f050101321f800090264580001004c8ec0001c09905c0000000000000
word1 0x0530060f000d18d0123640185d80180c903f16607e2030ae3da0ed64e0ed0000
word2 0x03413e00000000000000000000000003513e0000000000000000000000000000
word3 0x0124fc00000000000000000000000001227e01327e03afff087fff0fcfff0000
word4 0x00503f00617a0000000000000000000060000000000000000000000000000000
```

- word0：ts `1798117967`、numSlots=5。
- record 解码：`(2,156735,0) (9,156760,0) (8,156790,0) (7,156695,0) (0,0,0)`；
  4 个有效 maker。
- 因为 updateTimestamp=`1798117967`，用 `block_identifier=26700454`
  （该块 timestamp 正好 1798117967）+ stateDiff（这 5 个 word）调
  getBook，得到 9 条 bid / 11 条 ask，与解码逐项一致：
  - 2: bids 156652/156495/156338/155867/155239（offset 83/240/397/868/1496），
    asks 156936/157093/157250/157721/158349；
  - 9: bid 156708，ask 156813；
  - 8: bid 156772（及…见前）、ask 156808/156809/156848/156925/157042；
  - 7: bid 156690/156689。
- 这条快照里 **4 个 maker 各自 base 不同**（156735/156760/156790/156695），
  每个都用自己的 base 与 offset 对出 getBook 的绝对 priceTicks。
- 结论：多 maker 不是 26713641 的偶发现象；当前 codehash 期间一直存在，
  `numSlots` 随着本块参与报价的 maker 数量变化（4 或 5 个 word 等）。

### 3.3 assets 2–5 的 stale lane 与「前期单 maker 文档为什么看起来对」

block 26713641 的 canonical storage（latest 附近）：

| asset | ts | numSlots | maker(s) |
|---:|---:|---:|---|
| 1 WETH | 1798277303（stale 88s） | 4 | 2,9,8 |
| 2 WBTC | 1798261091 | 2 | 7, base=490111, minLots=1 |
| 3 NVDAx | 1794909035 | 2 | 2, base=155920 |
| 4 AAVE | 1798191611 | 2 | 7, base=96705, minLots=1 |
| 5 USDT | 1798221863 | 2 | 7, base=999599 |

（asset1 的 `updateTimestamp` 比最新块旧；只有 block 内刚写的 lane 才是
current。block 26713641 的 Titan stateOverride 把 asset1 的 4 个 word 替换
成 ts=1798277399 的活跃 book。）

assets 2–5 是 **单 maker 的历史 lane**：numSlots=2。把它们的 `slots[0]`
用旧 9-bit makerId / 24-bit base / 11-bit minLots 读，`top9=maker` 与用
1-bit-reserved + 43-bit record 读的 `maker8` 得到相同数值（因为前导 bit
为 0），base/minLots 完全同位置。因此前期的构造实验只碰 numSlots=2、
单 record 时，9-bit 读法也「对」。

## 4. 报价行为的关键实验（构造 lane，`eth_call(stateOverride)`）

除特别说明外，用 WETH asset1，base=100000（tickSize=10000 → P=1e9）、
lotSize=1e15、D=1e18；构造 maker book 后在该块 timestamp 下验证。
"只取前 n 个 maker" 的 lane 由同一 header 编码器生成；**lane 的 word 结构
与真实快照完全一致**。

### 4.1 同一 maker 内：不按价格排序

单 maker，asks 的 storage 顺序为 `(offset 20,lots 100),(offset 5,lots 100)`：

- `getBook` 原样：`[(1,100020,100),(1,100005,100)]`；
- `quote(USDC→WETH, 1e6)` = `999800039992001`（= 1000000·1e18/1.0002e9；
  用 100020 的价），**不是** 999950002499875（100005 的价）。
- 把 storage 改成 `(5,100),(20,100)` → quote 得 999950002499875
  （100005 的价）。
- 结论：合约没有为 maker 内部排序。`getBook` 的显示顺序就是 storage 顺序。

双 maker 交叉也会体现：`m1` 的 storage 是 `[(20,100),(5,100)]`，m2 只有
`[(10,100)]`：
- 50 USDC → 走 m2 的 100010（不是 m1 的 100005）；
- 150 USDC → m2 吃 100010000 USDC、m1 吃 49990000 USDC（**都是 100020**），
  不是给 m1 的 100005 档。
- 250 USDC → m1 总 in 149,990,000、m2 100,010,000；m1 的 100020 档吃一部分。
  说明每 maker 保持自己的队列；跨 maker 是 head 比价。

### 4.2 跨 maker 是 k-way merge（不是全局排序）

实测 block 26713706 的 4-maker 随机构造（后文 §5 的 fuzz case 0）：
m1/m2/m3 各有若干乱序档；链上 `walkBookMutate(1,true,1_173_403_478)` 的
maker8 fill 只吃其 **storage 第一个 ask（offset 342 → 100280）**，
没有吃它后面价格更优的 100218/100245；只有把 loop 换成「每个 maker 取
自己的当前 head，在所有 head 中选最优」才能复现 chain。
此前我把所有 maker 所有档位做全局按价格排序，在 1–3 maker（我生成时
恰好每 maker 排序）对拍都通过，但 4–5 maker 的随机 fuzz 出现大批
mismatch；用 `debug_traceCall` 的 `persistDeduction` newSlots 才发现
选中了 100280 而不是 100218。这是本次最重要的一次假设修正。

**同价 tie**：两个 maker 相同 price 100005、各 100 lots（minLots=0）：
- header `[1,2]` 时成交落到 maker1；header `[2,1]` 时落到 maker2。
- 所以 tie 不是 makerId 小优先，是 **header record 顺序**。
- 同价且第一个 maker minLots 不满足时，会跳过它落到第二个（见 4.3）。

**bbbo**：在多 maker 真实 book 上已见 `bbbo` = global best（§3.1）；
构造空 book 时 `bbbo(1)=(0, type(uint256).max)`。`isActive` 对空 book 的
fresh lane 返回 true（已实测），不是流动性 gate。

### 4.3 minLots 是 per-maker 的跳过重算

构造：

```text
M2: base=100000, ask offset5 (price100005), lots=100, minLots=100
M1: base=100000, ask offset20(price100020), lots=100, minLots=0
```

链上 `quote(USDC→WETH)` 实测（`walkBookMutate` 的 fills 同时确认是哪家）：

| amountIn (USDC raw) | 结果 |
|---:|---|
| 50,000,000 | out 49,990,001,999,600,079 → 实际走 M1 的 100020（M2 被跳过） |
| 100,000,000 | out 99,980,003,999,200,159 → 仍走 M1 |
| 100,004,000 | out 99,984,003,199,360,127 → 仍走 M1 |
| 100,005,000 | out 100,000,000,000,000,000 → 恰好 M2 100 lots，M2 通过 |
| 100,005,001 | out 100,000,000,999,800,039 → M2 100 lots + M1 余量 |
| 101,000,000 | out 100,994,801,039,792,041 → M2 100 lots + M1 部分 |

另一组 `both minLots=50`、两 maker 各 100 lots ask（M2 更优）：
- 100 USDC → 99,995,000,249,987,500，成功（M2 100 lots，≥50）；
- 110 USDC → revert（M2 满 100 后，M1 只剩 ~9.99 lots < 50 → 剔除 M1 → 无法填满）；
- 200 USDC → 199,975,004,999,000,199，成功（M2+M1 各 100 lots）。

机制：每轮 walk 计算每 maker 的 fill base；`floor(fillBase/lotSize) <
minLots` 的 maker 全删，用剩余队列从原始 amount 重新 walk；直到稳定。
未成交的 maker 不检查 minLots；不是「全 book 一个 minLots」。

### 4.4 零输出 guard / amount 0 / assetMin

在真实的 block 26713641 快照上：

| 调用 | 结果 |
|---|---|
| `WETH→USDC` amount=0 | 0（返回） |
| `WETH→USDC` amount=1 | revert data `0xf511b39f…0001`（uint256 参数恒 1） |
| `WETH→USDC` amount=500,000,000 | 同上 revert（floor 输出 0） |
| `WETH→USDC` amount=999,999,999 | out=1（通过） |
| `USDC→WETH` amount=1 | out=637,930,044（通过，买方向 D 大不会为 0） |
| 构造 WBTC lane 后 `USDC→WBTC` amount=1 | revert `0xbb55fd27` = InsufficientLiquidity（floor 输出 0） |
| 构造 WBTC lane，`USDC→WBTC` amount=100 | out=1（通过） |
| `quote(USDC→WETH, amount=0)` 且 minLots=5，构造 single-maker | 0（返回） |

结论：**amount>0 但整数输出为 0 不得返回 0**；两种方向 selector 可能不同
（WETH 卖 → `0xf511b39f`；WBTC 买 → InsufficientLiquidity）。`0xf511b39f`
未在 4byte.directory 收录，也未见 IPricing ABI，是开放项。实现返回 Err 即可。

另外 `assetMinBase`：AAVE asset4 `min=1e17`，`WETH` asset1 min=0；
旧 trace 的「minLots 先、assetMinBase 后」保留为口径（本次未重测混合边界）。

### 4.5 numSlots / 头部保留位

- 自造 3 个 maker，header 正确填了 3 个 record；分别把 word0 的
  `numSlots` 改成 1..7：
  - 1 → getBook `[]`；
  - 2 → 只返回 maker1 的档；
  - 3 → maker1 + maker2；
  - 4 → 3 个 maker 全部；
  - 5 → 返回 3 个（第4个空 record）；6 → 额外读到了后续（缺失的）word 的
    垃圾值；7 → underflow revert。
  → **numSlots 就是「header + 要读的 book word 数」，不是固定 2**；
  parse 必须用 `numSlots-1` 限制 record/word。
- 置 `slots[0]` 最前面的保留 bit（`1<<215`）=1：getBook/quote 不变 →
  不承担语义，实现置 0/忽略。
- 把 word0 的 `numSlots` 留下、header 的 5 record 都填上，numSlots=6 是
  理论上限（1+5×43=216 bits 正好）。
- level word 低 16 bit 置位对 quote 无影响（旧结论保留；生产为 0）。

### 4.6 跨 pair 两腿

构造 asset1（WETH）bid leg：base 100000、bid offset0 lots100 →
`WETH→USDC` 可卖 0.1 WETH 得 100 USDC；asset2（WBTC）ask leg：base
100000、ask offset0 lots100（tick=1e5, lot=1e5, D=1e8）→
`USDC→WBTC` 100 USDC 得 1e6 raw WBTC。
在同一 timestamp 下同时 override 两条 lane，调用
`quote(WETH,WBTC,1e17)` 得 **1,000,000**（0.01 WBTC）；与
`floor(floor(1e17 * 1e9 / 1e18) * 1e8 / 1e10) = 1,000,000` 的两腿
floor 一致（0.1 WETH → 100 USDC → 1e6 WBTC raw）。说明
cross 是两次独立 walk，不能少做一次 floor，也不能全局混合两个 lane 的
价格来排序（每个 lane 各自 k-way）。

## 5. 模型对拍（fuzz）

最终 Python 模型（对应 implementation.md 的 walk）：

```text
active = all makers
repeat:
  for each active maker: queue = non-empty levels of chosen side in STORAGE order
  while rem>0:
      k = argbest(current head price among active queues), tie -> smaller header index
      consume current head by §4 integer math; advance k's head when full
      if no head: revert
  out==0 and amount>0 -> revert
  bad = makers with floor(their fillBase/lotSize) < their minLots (fill>0)
  if bad: active -= bad; restart whole walk with same amount
  else: return out
```

- **第一轮 1–3 maker、各 maker 内档位按 offset 升序（所以恰是价格序）**：
  40 scenarios × 6 amount（含不足/超出） = **240 次，0 mismatch**。
  该轮两种模型（先前的 global sort 假设，与最终的 k-way）在此数据上
  等价，不能区分。
- **4–5 maker、乱序档位、随机 minLots**：
  14 scenarios × 6 amount = 84 次。先用 global-sort 模型 → 24 mismatch；
  改用 k-way → 只剩 5 个，全部是 `model ok(0)` vs 链 `revert`（零输出
  guard）；加入 `amount>0 && out==0 -> Err` 后 **84/84 0 mismatch**。
- 最终 k-way 模型重跑 1–3 maker 的 240 次也 **0 mismatch**。
- 总计 324 次随机构造对比全过（注意：这是 Python 参考模型对
  `eth_call(walkBookMutate)`/quote 的对比，不是 Rust 实现；实现后需重跑）。
- 所有随机 fixture 都是 32-bit 量级的价格/offset、lots ≤500、1–5 maker、
  有/无 minLots、乱序 level；未覆盖交易中所有边界（如极端 4095、
  完美相等 capCost 的每档边界、所有 asset decimals），实现时用固定向量补。

## 6. 同块扣减的 anvil trace（新增证据）

在 block 26713706（timestamp 1798278179）的 fork 上，用 `anvil_setStorageAt`
写入 fuzz case 0 的 4-maker lane（`numSlots=5`，makers 8/9/3/5；其中 8 的
asks 乱序 `(342,500),(280,100),(307,20)`），对
`walkBookMutate(1,true,1_173_403_478)` 做 `debug_traceCall(callTracer)`。

调用树：

```text
CALL BopAmm -> Pricing.walkBookMutate
  STATICCALL Pricing -> PrioUpdateRegistry.getState
  CALL Pricing -> Pricing.persistDeduction
    CALL Pricing -> PrioUpdateRegistry.updateState
```

返回的 `amountOut=1,171,053,189,070,602,313`。fills 与 `persistDeduction`
的 newSlots 解码：

| maker | 输入 USDC | 输出 WETH | 发生的档位变化 |
|---:|---:|---:|---|
| 8 | 170,529,338 | 170.053189070602313 WETH | ask (offset342,lots500) → **lots 329**；别的 ask 档 (280,100),(307,20) 不动 |
| 9 | 501,949,140 | 501 WETH | 两个 ask 档 1→0、500→0（全吃） |
| 3 | 500,925,000 | 500 WETH | 唯一 ask 500→0 |

- maker8 的 fill 170.053189… WETH → base lots 170.053…，ceil=171，
  `500-171=329`：与 `ceil` 扣减公式逐位吻合。
- 它先用的是 storage 第一档 (offset342=100280)，没有用更优的
  (280=100218) → 再次确认「每 maker 内部不排序」。
- newSlots 的 header word0 与 timestamp 均未变（`newSlots` 的第 0 个
  216-bit header 只是去掉 timestamp 的 payload；`updateState` 会重建
  完整 word0）。后续 `getBook` 反映扣减后的 lots。
- Fill 数组是按 maker 聚合、header 顺序返回（8,9,3），不是按成交顺序。

## 7. 其他确认 / 未完成事项

- **isActive**：构造 fresh 但全空 book 时 `BopAmm.isActive(USDC,WETH)=true`
  （只 try `bbbo` 成功）；空 book `bbbo=(0, type(uint256).max)`。源码也
  印证它不查 `paused`。→ 不要把 isActive 当流动性/暂停 gate。
- **BopAmm paused**：当前 `paused()=false`。源码有 `whenNotPaused` 在
  swap 与 swapWithCallback；`quote`视图无；未发真实暂停 tx。
- **事件**：verified source 确认 `MakerFill` 在 `_settle` 每 Fill 发一次，
  `Swapped` 在成功 swap 末发。`_swapCross` 的两腿分别 emit
  `MakerFill(...,tokenIn,usdc,...)` 和 `MakerFill(...,usdc,tokenOut,...)`。
  这也是实现用 MakerFill 做同块扣减（不用 Swapped）的依据。需在实现后用
  anvil 真实 swap 的 receipt 再确认日志顺序/解码一次。
- **当前 maker 列表**：block 26713627 读 `makerAddress(1..9)` 有 9 个非零
  maker（1..9）；`makerAddress(10)=0`。maker 仅做 Fill 归属，输入定价只用
  record 的 makerId/base/minLots。当前 WETH 活跃 lane 的 id 是 2,9,8。
- **API**：没有 Bebop API key，未实际调用 `/state` / `/assets` / `/quote`；
  官方 quickstart 的字段解释（stateBlock 是 valid block、targetBlock 是
  next signed target、contract=registry、WS proto 字段号）记录在
  protocol.md §8.3。`books`→ticks/lots 的换算须以 state_overrides 交叉校验。
- **`0xf511b39f`**：4byte 无结果；仅知道 `uint256` 参数为 1。保留为未命名。
- **Titan venue 覆盖**：采样时 Bebop venue 只有 WETH/USDC 一个 assetPair，
  stateOverride 4 个 lane slot；其他 asset 无 next-block lane。不要把
  getPairs 的 15 个或 getAssetIds 的 5 个当作可用池数。
- **待确认**：同一 target block 后续 snapshot 是否会覆盖（现在无数据）；
  WS/ REST 的 targetBlock 边界；`0xf511b39f` 名称；是否有非 `MakerFill`
  途径改 lane（verified source 看只有 BopAmm swap 的 walkBookMutate 路径）。

## 8. 复现提示

- `LANE_STORAGE_NAMESPACE =
  keccak256("PrioUpdateRegistry.lane") =
  0x6b195b2d952343a8e39d936a24a3503be381d44ba11bc4f8b322eba2f872300b`。
- laneBase(asset 1..5)（2026-12-26）：

```text
1 0x1fd1c7879134a4dcfaf535985d68faba9674dc184b05b94e167efbe9c2b3da73
2 0x96f3bc10f70a4a4ae811490206234bbb01a94216a88cfc5af7321f8def6c51f3
3 0xd5d74ed7c0d1184d512b247734a86a786f39ac82c76e00b62c0734af4910e05b
4 0xf24ef8d3e4b94869b80d3295c5f40532c614f24b99bd7504f4057db0851bf247
5 0xf4227539013fbceed974cf02b01f7974a6648ae2ea9f1569c7f266f9ebaa1c5b
```

- 取 Titan venue：`curl -s -X POST https://eu.data.titanbuilder.xyz/data
  -H 'content-type: application/json' -d '{"jsonrpc":"2.0","id":1,
  "method":"titan_getPammVenues","params":[]}'`（EU host 当时可用；US/AP
  在那个时刻连接失败）。
- 验证时把 stateOverride 作为 `eth_call` 的第 3 参数、block 用
  `hex(venue.blockNumber)`；block timestamp 与 lane `updateTimestamp`
  必须一致。所有 2026-12-26 采样用 `https://eth.drpc.org`（publicnode 会对
  archive 请求返回 403）。
- `getBook` ABI：`getBook(uint8,uint8) returns ((uint8,uint32,uint16)[])`；
  `bbbo(uint8) returns (uint256,uint256)`；`quote(address,address,uint256)
  returns (uint256)`；`walkBookMutate(uint8,bool,uint256) returns
  (uint256,(uint8,address,uint256,uint256,bool,bool)[])`（用于拿 per-maker
  fills / trace 验证）。
- 关键事实的两个关键 block：`26713641`（Titan stateOverride 3 maker，
  ts=1798277399）；`26700465`（canonical 4 maker numSlots=5，ts=1798117967，
  需要以 block 26700454 的 timestamp 做 eth_call）。
