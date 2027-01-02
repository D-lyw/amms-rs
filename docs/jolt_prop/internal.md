# Jolt propAMM 逆向 / 对拍记录（内部）


> 当前 exact-in 公式见 [`protocol.md`](protocol.md) §4–5。本文记录链上证据、逆向过程与验证结果。
> 时间：2026-12-25。状态：协议快速调研稿 + 独立的链上复核；代码尚未实现。

## 1. 来源与方法

- 前期输入：Jolt propAMM（Ethereum）swap 规格说明 v3（2026-12-25），
  来自本地 EVM 解释器对 impl 字节码的离线复现 + 链上 `eth_call` 采样。
  相关脚本（`jolt_evm.py` / `jolt_ref.py` / `jolt_model.py` 等）在调研环境，
  **不在本仓**；实现阶段需把样本和对拍脚本落进 `tests/jolt_prop/`。
- 本次复核：使用公共 mainnet RPC，在固定块号上做
  `eth_getCode` / `eth_getStorageAt` / `eth_call`，并用 Ethereum `eth_call`
  的 stateOverride 把 registry lane 的 `updateTimestamp` 改成该块时间戳
  （低 216-bit `slot0` 不动），从而让已过期的 lane 可以在 quote 中生效。
  **没有做完整 trace/decompile**；flag 的语义仅按黑盒扰动推断。
- 公共 RPC：`https://ethereum-rpc.publicnode.com`（仅调研用）。
  下面块号/数值是当时的快照，不保证长期不变。

## 2. 链上复核

### 2.1 code、proxy、registry

block **26,707,280** 左右核对：

| 合约 | 长度 | runtime codehash |
|---|---:|---|
| venue proxy `0xc72F…f3c` | 141 | `0x20d4812e3b9c2e85865d80e5ba49e5286a6c42a043e032d0f73d9777e05a233e` |
| impl `0x105e…a140` | 23047 | `0x2a6739eab37f95c3162632c17053af1ab59341ee5dfae8d1fc7f1670d1d0461e` |
| registry `0xDa7A…6B81` | 4085 | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` |
| vault `0x43f3…aafa8` | 24566 | `0x6cc0ac7c7ce798f2c10a333c81be31fb1c0ad8d0dff1143bc09fd3530af9be87` |

EIP-1967 implementation slot `0x3608…2bbc` 读到的值 =
`0x105ea6d54b724890496a69948ed55636c721a140`，与 impl 一致。
Jolt impl 无 verified source；registry codehash 与其他 propAMM 文档中的 shared
registry 一致。

### 2.2 `getPairs()` 的返回形状

`getPairs()` selector `0x767eb5ef` 的 returndata 是 **`address[2][]`**：
18 个 pair × 2 个地址（36 个 address）。用
`cast call … 'getPairs()(address[2][])'` 可以完整解码（初始按 `address[]`
解只会看到前 18 个地址，误以为 9 对；这是 ABI 形状问题，前期"18 个 pair"
的结论是对的）。

18 对（按 token0/token1 列出，详见 protocol §1）：

```text
USDC/WETH  WETH/USDT  WBTC/USDC  WBTC/USDT  WBTC/WETH  AAVE/USDC
AAVE/USDT  UNI/USDC   UNI/USDT   USDC/USDT  LINK/USDT  LINK/USDC
USDC/cbBTC cbBTC/USDT DAI/USDC   DAI/USDT   DAI/WETH   WBTC/DAI
```

token decimals 已链上确认：USDC/USDT=6，WBTC/cbBTC=8，其余=18。

### 2.3 lane 与状态字

以 USDC/WETH 为例（block 26,707,280）：

```text
laneIndex = keccak256(abi.encode(USDC,WETH))
          = 0x96e50e0e17d065e8070c5511096fbb18939595495b63c76f2e97af7a5bf13155
pairOf(USDC,WETH) 返回的 lane 与它一致（反过来也同 lane）
laneBase  = keccak256(abi.encode(
              keccak256("PrioUpdateRegistry.lane"),
              venue,
              laneIndex))
          = 0x34d81c6ca8ea2a9ee32a5335c94123f4c132dcb8931c35384ed425d8821d4c2c
```

- `eth_getStorageAt(registry, laneBase)` 的低 216 bit 是 slot0；
  word 高 32 bit 的 `updateTimestamp=1,798,199,171`、`numSlots=1`，
  当时 block.timestamp = `1,798,200,539`。
- 直接 `quote(UNI→USDC, 1e18)` 返回 `0x2e8acb0d` (`Inactive`)，
  证明 timestamp 不等即不可报（不是 `isActive` 看着存在就能报）。
- 该 lane 当前 slot0 = `0x922c692292d20d0036b0120e4079018811f915ae30c493e0005dc0`。
- 同一块 UNI/USDC lane 的 timestamp = `1,798,191,659`，也早已落后；
  其当前 slot0 = `0xc7f1eb0ae20b210036b01201a7a97170354f03ae304493e0005dc0`。
- 多个 lane 在检查时 timestamp 并不等于当前块 ⇒ 不能假定 updater 每块都写。

lane storage base 的公式与以上实测一致（target = venue 地址，不是 impl）。

### 2.4 公式复核（关键发现）

> 本节是第二轮发现指数语义**之前**的记录；结论已在 §2.7 闭环
> （`f160/f82/f44` 是十进制指数，不是 flags）。

固定 block **26,707,293**（timestamp **1,798,200,695**），
UNI/USDC lane word 的 timestamp 用 stateOverride 改成 1,798,200,695，
`slot0` 保持当前 `0xc7f1eb0ae20b210036b01201a7a97170354f03ae304493e0005dc0`；
vault 余额在同一个块：
`bal0(UNI)=4090972397230175185`，`bal1(USDC)=2895179798199`。

当前 slot0 解码字段：

```text
X=219841844404747, f160=33, f140=875, f120=4609,
f90=703224924, f82=13, f52=351288035, f44=4,
f24=300000, f4=1500
```

| 调用/输入 | 链上 `eth_call` | protocol §4 公式 |
|---|---:|---:|
| `quote(UNI→USDC, 1e18)` | **4,545,762** | **4,544,671** |
| `quote(UNI→USDC, 1e21)` | 4,545,774,095 | 4,544,683,394 |
| 同块、同余额，改回旧 slot0 `0x00cb…`，`quote(1e18)` | 4,477,006 | 4,477,006（逐位一致） |
| 当前 slot0，仅把 `f44` 4→3，`quote(1e18)` | **4,544,671**（= 公式值） | — |
| 当前 slot0，`f44` 4→5 | 4,545,881 | — |
| 当前 slot0，`f44` 0/1/2 | 4,543,908 | — |
| 当前 slot0，`f44` 8..33 | 4,544,702 | — |
| 当前 slot0，`f44`=255 | revert | — |
| 当前 slot0，`f160` 33→32 | 45,446,728（≈10×） | — |
| 当前 slot0，`f82` 13→12 | 4,545,881 | — |
| 当前 slot0，`f82` 13→14 | 4,544,671 | — |

结论：

- 前期 v3 公式的**数值实现本身**没问题：旧 slot0 在同一个块/同一组余额下
  逐位复现 4,477,006（也复现全部前期样本）。
- 但当前 slot0 下链上比公式大 0.024%。`f44` 改回旧的 3 就恢复公式值。
  **`f44/f160/f82` 不是 "quote 主路径不读、可忽略的 flags"**；
  它们会改价。前期字段扰动可能没有覆盖这些组合，或只跑了
  "改完会 revert 的翻转"。
- 因此 protocol §4 的通用性还没有被证明；不能现在照着写 Rust 实现。

**数量级线索（待验证）**：

- `f160` 看起来像十进制缩放指数：UNI/USDC `f160=33` 时公式尺度正好；
  WETH/USDT `f160=31` 时原公式小约 100 倍
  （block 26,707,315：`quote(WETH→USDT,1e18)=1,605,464,160`，
  公式=16,051,987；`f44` 置 3 后链上=1,605,198,773，公式×100 几乎对上，
  尾差 73 需按取整顺序核实）。
  USDC/WETH `f160=13` 的原公式会因整数截断先变 0，乘 1e20 才回到链上量级
  （block 26,707,293，`f44` 置 3：`quote(USDC→WETH,1e6)=621,542,732,753,295`）。
  这支持 "需要按 `f160` 做精度/ decimals 缩放，且缩放要在截断之前"，
  但具体是 `10^(33−f160)` 还是别的表达式、在哪些中间量上缩放，**未闭合**。
- `f44` 的效应不像单调数值参数（0/1/2 同值、3 回到公式、4/5/12 不同），
  更像位域；`f82` 也会改价。它们在 registry update 里的取值由 updater 决定，
  也要考虑升级/重配置。

### 2.5 maxBalance=0 的观测

- block 26,707,280 时 `maxBalance(UNI)=0xa441b3facc977cea183`
  = `48480006903652556906883`；`maxBalance(USDC)=0`。
- 同日 stateOverride 后 `quote(USDC→UNI,1e6)` 成功返回
  `219638051014983799`（不是 `MaxBalanceExceeded`）。
- 所以 "USDC maxBalance=0" 不能当 "额度 0" 直接做 checked sub；
  需 trace 确认是未配置（0=无限）还是 unchecked 回绕，或看 `quoteFillable`
  实际返回的 limit。

### 2.6 其它

- `tokenBudget` 实测 cap 字段默认为 `2^112−1`；`quote` 系列不读它。
- `vault.0x12d7435a(tokenIn,tokenOut)` 的 40e18 在 hook 改 0/1/1e24 后
  quote/swap 数值不变，确认不是定价输入。
- `Swapped` topic0 用
  `keccak256("Swapped(address,address,address,uint256,uint256,address)")`
  得到 `0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d`，
  与前期一致。
- 调查环境中曾读取 block 26,707,280 的 `tokenBudget`：UNI 的字段
  `blockNo=0x01978274, cap=2^112−1, amount=0x17c82fc5878ff3a8`；仅记录。

### 2.7 v10 exact-in 闭合与验证记录（2026-12-27）

公式见 [`protocol.md`](protocol.md) §4–5。

**当前 Rust 实现**

- 文件：`src/propamms/jolt_prop/math.rs`
- 统一入口：`quote_exact_in(slot,bal0,bal1,amount,zero_for_one)`
  → `quote_v9(..., forward=zero_for_one)`
- 旧 `quote_forward` / `quote_reverse` 与旧 j 公式已删除。
- 固定字段解码：`types::decode_jolt_slot0`；缩放 `Xs = x*10^f160`。
- 循环均 U256 checked 算术，上限24。
- 池子层 `JoltPropPool::quote_exact_in` 负责 pair 是否 listed、余额、maxBalance、
  math None→error 的映射。
- 相关实现：`src/propamms/jolt_prop/{mod,types,ledger,titan,batch,factory}.rs`
  与 `AMM::JoltPropPool` / state_space 接入（此前已完成）。

**验证现状（截至 2026-12-27）**

- `cargo test --lib propamms::jolt_prop`：**13/13 pass**（含 3 个 exact-out 单元向量）
- 冻结的 24 个主网/真实 swap prestate case：**24/24 bit-exact**
  （含那一笔真实 swap：`amountIn=407868903699570068965` →
  `amountOut=654868650313`，同一 prestate quote 也是该值）
- 实时主网扩展矩阵（18 pair，both directions；12 固定 amount + 12 个确定性随机
  amountIn，及 8 档 quoteExactOut/方向）：
  **checked=670, exactout_checked=232, skipped=100, failures=0**
- 扩展矩阵 5 轮漂移（2026-12-27 10:39–11:22 UTC，约43分钟）：
  每轮 checked=670/exactout=232/0 failures；累计 3350 exact-in + 1160 exact-out 对拍 0 mismatch。
- 扩展前 12 档矩阵的 10 轮漂移（约30分钟）：每轮 334 checked / 0 failures（合计3340）。
- 冻结 fixture 已入仓：`tests/jolt_fixed_cases.rs` + `tests/jolt_prop/fixtures/`
  （24 exact-in、24 exact-out；另 `fixed_f0_flag_cases.json` 含块 26762913 的 8 条
  `f0&8` 稳定币池链上向量：DAI/USDC 与 USDC/USDT 各双向 exact-in/exact-out，
  允许方向给出逐 wei 结果，拒绝方向记录链上 revert `0xc7eb3784`）
- 外部反编译方早期 v10 随机集曾报告 254/264，残留 clamped flavour B 高段 ±1；
  该批 synthetic random state 未复现于当前扩展 matrix。仍不声称所有 state/amount
  已被数学穷尽，但上述固定+漂移+随机金额覆盖均 0 mismatch。

**exact-out v2 对拍（2026-12-27）**

- v2 修正：clamped flavour B 按 `w=x-D0` 分 G0–G3（旧版只按 x≤P/x>P 两段）。
- 用 24 个已冻结 state 的 exact-in expected 作为 `amountOut` 调链上
  `quoteExactOut`(selector 7020df95)：Rust `quote_exact_out` **24/24** 一致。
- 已加入主状态 UNI→USDC 的固定向量（out=4477006 → in=999999830104345647）。
- 结论：`quoteExactOut` 的 v(x) 公式（A–G0–G3）已闭合；`swapExactOut`
  合约语义/退款见 protocol §4.3；vault 结算/tokenBudget/事件等执行副作用是 out-of-scope（amms-rs 仅做定价）。

**2026-12-28 review fix（fix/jolt_prop_review）验证**

- P0-1: 增加 `AutomatedMarketMaker::simulate_swap_exact_out`（freshness gate + quote_exact_out）。
- P0-2 synthetic：`f4=500`（f140=875，ks<0）的 stateOverride 状态上，链上
  `quoteExactOut(quoteExactIn(amt))` 4/4 回到原 amt；新 fallback（x0=0,d0=P）也 4/4 精确相等。
- P1-2：`f0 & 8` 的池只接受 flavour_B 方向，另一方向的 `quote` / `quoteExactOut` 都 revert `0xc7eb3784`（2026-12-28 synthetic；2027-01-02 真实链上数据确认方向随库存变化，见 protocol §4）。
- 24 fixture 的 exact-out 覆盖统计曾在上游 review 表中误标为 clamped；实际粗分类为：
  R p≥0 NB open 14 / R p<0 B open 5 / F p≥0 B open 2 / R p<0 B clamped1 /
  F p<0 NB open1 / R p<0 B cap0 1。仍存在缺分支覆盖（f0 gate、ks≤0 的冻结 fixture 等）。

### 2.8 `maxBalance=0`、quoteFillable 与事件通道（archive RPC / 实际 tx）

**maxBalance=0**

- block 26,707,293：`maxBalance(USDC)=0`，vault USDC 余额 `2,895,179,798,199`。
- `quoteFillable(USDC→WETH, amountIn=1e11)` 返回
  `(1e11, 62145692570349270444)`，**amountIn 未被截断**。
- `quoteFillable(USDC→WETH, 1e6/1e9/1e11)` 均原样返回 amountIn。
  所以 0 不限制输入；即使内部是 unchecked 回绕，对实际可行业务 amount 也等价。
- 反例/补充：`quoteFillable(USDC→UNI, 1e9)` 返回
  `(18625950, 4090972249025681927)`；它的 out ≈ vault 的 UNI 余额
  `4.090972397e18`，说明 quoteFillable 还会按 **tokenOut vault 余额**
  截断 amountIn（前期"只按 maxBalance−vaultBalance 截断"的说法不完整）。

**事件 / 状态通道（archive RPC：flashbots / drpc / zan）**

- 先用 `eth_getStorageAt` 对 UNI/USDC lane 二分：最后一次 update 在 block
  **26,707,166**（block.timestamp = 1,798,199,171 = lane 的 updateTimestamp）。
- 该块中 Jolt 的更新 tx：
  `0x0b11d5f3d15c415626e17ea3898ad91a76fa89c3ddc79e7ef6b08f9722218186`
  → to registry，from updater `0x171302ad…249f`，selector `a9114b0f`。
  calldata（去掉 selector）解码：
  `updateState(address target=venue, uint256 lane, uint32 timestamp=0x6b2e5783,
  uint256[] slots=[0x00922c…5dc0])`；**receipt.status=1, logs=[]**。
  即 updateState **不发任何事件**（selector 也确认是
  `updateState(address,uint256,uint32,uint256[])`，lane 是 uint256）。
- venue 的 `Swapped` logs：block 26707166..26707293 有 9 条；topic0 已知，
  前三个地址 indexed + data 的 amountIn/amountOut/recipient（3 words）。
- ERC20 `Transfer`：同范围内 token 合约共 27126 条，其中 78 条 from/to
  = vault。说明余额可用 Transfer 事件 + balanceOf 快照维护。
- 管理面事件（venue 反编译函数体里的 emit + topic 查询 + keccak 核对）：
  `MaxBalanceSet(address,uint256)` = `0x8bec153e…0cec`（setMaxBalance 会 emit）；
  `TokenCapSet(address,uint256)` = `0xb0e16f6f…e182`；
  `UpdaterAdded(address)` = `0x23a38f89…b237ec`；
  `UpdaterRemoved(address)` = `0x209d819a…b62`；
  `PairRemoved(address,address)` = `0xcfacf9d6…d42`；
  OwnershipTransferStarted / Upgraded / Swept / Initialized 也能解析。
  尚未确认的 event：pair 新增/重排等。
- `isActive` 语义、Titan v2 是否提供 Jolt 状态源仍未验证。

### 2.9 Titan v2 venue 确认（2026-12-25）

调用 `https://eu.data.titanbuilder.xyz/data` 的 `titan_getPammVenues`：

- `venues` 共 17 个，其中 `maker="Jolt"` 的 venue：
  `quoteAddress=0xc72f21e158b62658fdcb745d786a43a205030f3c`，
  `pricedAddresses=[venue]`；
- `assetPairs` 14 对、`pairSequences` 14 个、
  `slot=15948255`、`blockNumber=26707488`、`timestamp=1798203075335398941`（ns）；
- `stateOverride[registry].stateDiff` 有 14 个 key；逐对计算
  `keccak(abi.encode(keccak("PrioUpdateRegistry.lane"), venue, laneIndex))`
  后 14 个 key **全部与 assetPairs 的 laneBase 一致**；
- stateOverride 其余 14 个账号只有 `balance/nonce`（不是 token 余额 storage），
  所以这个快照只给 lane word；vault 的 token 余额仍需链上 ERC20 读取/Transfer 维护；
- slot→块时间 `1606824023 + 12*15948255 = 1798203083`，而 stateDiff 里 word
  的 updateTimestamp 是 `0x6b2e66bf = 1798203071`（早 12s）→ 该快照下 quote
  应为 Inactive；说明 Titan venue 的数据仍要过 `updateTimestamp == block_time`
  的 gate（与 Goliath 的 expiry gate 类似）。
- `assetPairs` 是 14 对，少于 `getPairs()` 的 18 对：未出现在 Titan 的 pair
  没有下一块报价。

## 3. 当前状态

exact-in 已在 §2.7 中记录主网对拍与漂移验证；exact-out 的 v(x) 已实现，残余见 §2.7。

## 4. 复现本次复核的方法（要点）

1. 选固定 block；`eth_getCode` 计算 `keccak256` 做指纹。
2. `laneIndex=keccak256(abi.encode(token0,token1))`（token 已排序），
   `laneBase=keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), venue, laneIndex))`
   （三参 96 字节 ABI encode：bytes32 + address + uint256）。
3. `eth_getStorageAt(registry, laneBase, block)` 取 lane word；低 216 bit 为
   `slot0`。
4. 组装 override word：`(block.timestamp << 224) | (1 << 216) | slot0`，
   用 `eth_call` 第三参数
   `{ [registry]: { stateDiff: { [laneBase]: overrideWord } } }` 调
   `quote(...)`；其它存储（余额等）取同一个 block。
5. 对拍时所有余额用同一 block 的 `balanceOf(vault)`；不要跨块混用。
