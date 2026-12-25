# Tempest propAMM 协议机制

> 核心文档。只描述协议本身。模块实现见 [`implementation.md`](implementation.md)；
> 逆向证据见 [`internal.md`](internal.md)。

## 1. 身份与地址

Tempest（Flowdesk）是 Ethereum 主网 propAMM，2026-07-29 部署。没有 per-pair 真实池子：
所有 pair 共用同一个 venue 和同一 vault，按 pair 一条 lane 存于共享的
ERC-8324 `PrioUpdateRegistry`。

| 角色 | 地址 |
|---|---|
| venue / IPropAMM（quote、swap、`Swapped`、`Paused`、`laneFor`、`laneFill`） | `0x00000003f1ec2379e79F58E12EC6C4F51Ee92149` |
| vault（实际 inventory；swap 的 token 对手方） | `0xC9d748e601d9984A43Da0b80E5b91dc28d31d9fB` |
| oracle / PrioUpdateRegistry（lane storage） | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` |
| 可选 PropAMMRouter | `0x4ddf368080cd7946db5b459ad591c350158175e1` |

- `vault()`、`oracle()` 返回值与常量一致。`venue()` 返回零地址（不要用）。
- `getPairs()` 返回 `TokenPair{token0,token1}` 数组，token0<token1；实测 14 对，
  包含当前无新鲜 lane 的 pair。**不能用 pair 数组长度/存在性代替 `isActive`**。
- **不存在 per-pair 的池合约**；所有 pair 走同一个代理实现。

### 合约版本指纹（2026-12-25 补录）

核对锚点：block **26698264**（验证块）与 block **26705588** 的 runtime codehash
一致，说明文档中的逆向结论对应这版实现。完整表见
[`../propamm_versions.md`](../propamm_versions.md)。

| 合约 | 地址 | runtime codehash |
|---|---|---|
| Venue proxy | `0x00000003f1ec2379e79F58E12EC6C4F51Ee92149` | `0xe3ba9f0394a55d86a16b5772eae40192554052d4906bb37d3ae25cca66bdd4ad` |
| Venue implementation | `0xc9542634de8621774ff11f7c4e972f5a0ec8e0c2` | `0xe2615b7de2b13b48c200a788b779f061fadc88f624aff4a0b0a68b0b847989ce` |
| Vault implementation | `0xd0ad4810f2496c085ce3bbc02b1ad76a181996b5` | `0xa63a9a077cbce3f246d2690d204a67fb2ec7cd1cfd318d0b5cb50990ef3c22df` |
| PrioUpdateRegistry（shared） | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` |

**任意一个 hash 变化都要重跑 Tempest 的 quote/fork/live 对拍**；proxy 的
implementation 升级不会改变 proxy hash，必须同时检查上表 implementation。
文档原有正文没有记录 codehash（只写了地址和锚点）；这是本次补录。

## 2. lane 身份

```text
laneIndex = laneFor(tokenIn, tokenOut)
          = keccak256(abi.encodePacked(sorted_token0, sorted_token1))
```

- **方向无关**：`laneFor(A,B) == laneFor(B,A)`；同一 pair 只有一个 lane，
  bid/ask 共用同一组 `num_bands` 个 band（不是每个方向一条 lane）。
  当前实测 lane 的 band 数 **不固定**：高 nibble 可能是 8 或 7（至少已观测两者）。
- 不要猜其他协议的 `keccak(abi.encodePacked(tokenIn, tokenOut))` 顺序约定；
  Tempest 自己的实现是排序后的 packed hash。
- 下游 pools_index 的虚拟池地址约定：
  `keccak256(abi.encode("TempestProp", venue, sorted_token0, sorted_token1))`。
  （与 laneIndex 不是同一个：虚拟地址带 venue，可避免跨 venue 冲突。）

## 3. PrioUpdateRegistry lane storage

`base = keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), venue, laneIndex))`

- `slot0 = storage[base]`: `updateTimestamp(32) | numSlots(8) | slots[0](216)`
  - `numSlots` 必须为 2
  - `updateTimestamp` 在 slot0 的最高 32 位
- `slot1 = storage[base+1]`: `slots[1]` 256 bit
- `getState(laneIndex,min,max)` 以 **msg.sender 为 target**：普通 EOA 直接调用读到
  自己的空 lane。读 Tempest 需要 `from=venue` 或直接读 storage。
- `getState` 的 revert `StaleUpdate` 等价于：lane 的 updateTimestamp 不在
  `[min,max]`，或 timestamp 不满足合约窗口。

## 4. lane payload（完整布局）

### `slots[0]` 低 216 bit

```text
bits 0..3     2            （低 nibble；协议常量/flag，语义待定）
bits 4..7     num_bands    （高 nibble；取值 1..=8，实测 7/8）
bits 8..47    40-bit mid mantissa
bits 48..55   mid 十进制 exponent
bits 56..199  3 × 48-bit band
bits 200..215 0
```

### `slots[1]`

```text
5 × 48-bit band（低 240 bit；高 16 bit 为 0）
```

2 个 slot 最多容纳 **8 个 band**：先 data0 的 3 个（index 0..2），再 slot1 的
最多 5 个（index 3..）。实际有效个数是 `num_bands`（不是固定 8）；按
index 0..num_bands−1 顺序访问，后面的槽位不要读。

### 每个 band（48 bit）

```text
low24          size mantissa
bits 24..31    size 十进制 exponent e
bits 32..47    spread 字段 f（16 bit）
```

`size_raw = low24 * 10^e` 是该 band 的 **累计上界**（不是每档 width）。

USDC/WETH 在 2026-12-24 的 snapshot：

| band | low24 | e | 累计上界 raw USDC | f |
|---|---:|---:|---:|---:|
| 0 | 4,600,511 | 1 | 46,005,110 | 356 |
| 1 | 2,167,929 | 2 | 216,792,900 | 366 |
| 2 | 5,210,202 | 2 | 521,020,200 | 378 |
| 3 | 8,586,383 | 2 | 858,638,300 | 398 |
| 4 | 12,391,699 | 2 | 1,239,169,900 | 429 |
| 5 | 5,596,422 | 3 | 5,596,422,000 | 450 |
| 6 | 10,237,744 | 3 | 10,237,744,000 | 462 |
| 7 | 3,937,048 | 4 | 39,370,480,000 | 474 |

累计上界随 band 递增；有效的 `num_bands` 个 f 严格递增（上表是 8-band 例子）。

## 5. mid price

```text
M = mid_mantissa × 10^mid_exponent
mid_raw = M / 10^18            （token2 最小单位 / token1 最小单位）
```

例（USDC/WETH）：

```text
M = 646,884,650,000 × 10^15
mid_raw = 646,884,650      （WETH wei / USDC micro）
human   = 0.00064688465    （WETH / USDC）
```

`mid` 不是最后成交价；bid/ask 价格从 mid 再加减每 band 的 spread 并乘基础 haircut。

## 6. 报价数学（exact-in）

记 `a_i` 为本次输入 amountIn 在该 band 实际消耗的 token0 数量。
累计上界 `B_i`（raw token0）。`a_i = min(amountIn, B_i) − min(amountIn, B_{i−1})`。

### token0 → token1（bid）

```text
bandPrice_i = floor(M * (1e6 − f_i) / 1e6)
out0        = Σ floor(a_i * bandPrice_i / 1e18)
out         = out0                              if allowedTaker(msg.sender)
            = floor(out0 * 999 / 1000)          otherwise
```

- 0.999 不是统一 base haircut，而是 **非 allowedTaker 的 10 bps taker fee**；
  `allowedTaker(msg.sender)==true` 的调用者拿 `out0`（链上 26698264/26698307
  的 allowlisted 真实成交逐位验证）。`quote` 也会按 msg.sender 返回这两档。
- 对 USDC/WETH 的 x=1..1000 USDC 每个整数点，逐 wei 模拟与链上 `quote` 完全一致
  （1000/1000，0 偏差）。
- 若 amountIn > 最大累计上界 → InsufficientLiquidity（或 vault 容量不足 revert）。

### token1 → token0（ask）

无同块 fill 时（start=0，prev=0）：

```text
pos = 0; rem = amountIn; out0 = 0
对每个 band:
  cap = B_i − pos
  price_i = floor(M * (1e6 + f_i) / 1e6)
  cost_i = floor(cap * price_i / 1e18)
  if rem >= cost_i:
      out0 += cap − 1     （只有 pos == prev，即正好从 band 起点开始时）
      rem -= cost_i; pos = B_i
  else:
      out0 += floor(rem * 1e18 / price_i); rem = 0; break
out = out0 if allowedTaker(sender) else floor(out0 * 999/1000)
```

- 用 WETH→USDC 的 1e14 / 1e15 / 1e16 wei 三个点逐位一致。
- 用 USDC balance stateOverride 扩大 vault 后，跨第一个累计边界的
  0.03/0.031/0.032/0.04/0.05/0.1/0.2 WETH 也与该逐 band 整数公式
  零偏差（此前候选算法差 1–2 wei，已由精确取整修正）。
- 同块 laneFill fill 后的一般化算法（`pos` 从 fill 的 token0 起点开始）见 §8。

### exact-out

`quoteExactOut(tokenIn,tokenOut,targetOut)` 等价于：

> 使 `quoteExactIn(amountIn) >= targetOut` 的最小 amountIn。

已对 USDC/WETH 的 targetOut = 1e12/1e14/1e16/1e18 wei 验证，反解值
1548/154797/15479692/1548048577 与链上完全一致（0 偏差）。
所以 exact-out 不需要独立曲线，是 exact-in 的单调最小输入反解。

## 7. 失效 / 新鲜度

- 窗口：`T−3 <= updateTimestamp <= T+12`，T=目标块 `block.timestamp`。
  - 不是 Fermi 的 update_block 比较；是 **时间戳窗口**
  - 仅做 stateOverride、不改 block.timestamp 时 `isActive=false`；
    加 blockOverrides `{number,time}` 后 `isActive=true`
- `isActive` 主要看 lane 新鲜度（并与 paused 等组合），当前无 snapshot override
  时 14 对都是 false；和 lane 的 updateTimestamp 匹配。
- `paused()==false`（当前）。
- `openTakerAccess()` 是全局 **调用准入** 开关：当前为 true，未 blocked 的 caller 都可调
  swap；若为 false，则只有 `allowedTaker(caller)==true` 才能调 swap。该开关通过
  `OpenTakerAccessSet(bool)`（topic `0x69188bf4...de6d`，block 25744018 置 true）同步。
- `blockedTaker(caller)==true` 是黑名单：swap 会被 `TakerIsBlocked` 拒绝，即使
  openTakerAccess=true / allowedTaker=true。准入顺序按实现约定是 blocked → open/
  allowlist。`allowedTaker==true` 另有价格档位含义见下文。
- **quote 依赖 msg.sender**（2026-12-24 修正）：同 state/input，
  `allowedTaker(sender)==true` 返回 out0，false 返回 floor(out0*999/1000)；
  swap 的实际 amountOut 与同 sender 的 quote 相等。之前说“quote caller 无关”
  是拿 inactive/stale lane 测的，错误。
- vault 低余额（USDC 约 26.38）导致 WETH→USDC 0.1 WETH 等 quote revert；
  这是 inventory 约束不是 lane 过期。
- `quote` is `view`（实现声明）；没有 update 事件，只有 `Swapped`。
- `stateOverride` 来自 Titan：outer key 是 venue 标识，`stateOverride` 内层账户是
  registry，stateDiff 是 `base/base+1`。snapshot 通常只带 3–4 个正在报价的 pair，
  不是 getPairs 的 14 个全量。

## 8. laneFill 同块偏移（已闭合）

`laneFill(lane)` 返回 `(fill0, fill1, timestamp)`，每个 32-bit。`timestamp`
与当前块的 `lane.updateTimestamp` 对应；新块该 slot 是上一块的，须按 0 处理。

- `fill0`：该块 token0→token1 方向累计消耗的 **token0 数量**
- `fill1`：该块 token1→token0 方向累计消耗的 **token0 输出**（taker fee 之前）
- 两个分量都用 **24-bit mantissa + 8-bit decimal exponent** 紧致编码：
  `value = mantissa * 10^(field >> 24)`，mantissa = `field & 0xffffff`。
- 新块从 0 开始；每笔成交后（不是每笔 swap 的中间累加，而是每笔 tx 后）：
  ```text
  total = decode(field) + token0_consumed   // 加在 decode 出来的已取整值上
  e = 最小整数使 ceil(total / 10^e) <= 0xffffff
  field = (e << 24) | ceil(total / 10^e)
  ```
  即累计不是精确 raw 和：会以当时的 24-bit 精度向上取整后再累加。
- quote 用 `start = decode(fill)` 作为阶梯的 **起点**：
  - bid：在 `[start, start + amountIn]` 区间按 bands 积分
  - ask：从 `pos=start` 向后消费。每档 `cap = B_i − pos`，
    `cost = floor(cap*price/1e18)`；若余量足够，`pos==prev`（正好从档起点开始）
    时 credit `cap−1`，从档中开始则 credit `cap`；不足则
    `out += floor(rem*1e18/price)`。
- 成交后写入的 token0 消耗：bid = amountIn；ask = **未扣 0.999 的 out0**
  （block26698472 非 allowlisted 实际收到 3,091,970，但 laneFill 写入 3,095,066）。
- 证据：block26698264 第一笔后 fill0 解码为 3,075,795,000,000,000,000；
  用该 start 的 bid 模型逐位得到实际第2/3/4笔 1,209,297,483 / 353,921,870 /
  174,991,808；四笔连续 encode 后得到链上 0x0c401547。
- `data0` 低 nibble 2 的确切语义仍未命名，但高 nibble=8 已足够解码。

## 9. 已闭合：quote/swap 的“0.1% 差异”是 allowedTaker 档位

- 2026-12-24 起更正：**之前说的 “quote 侧0.999折扣” 是错误归因，撤回。**
- 实证：block26698264 WETH→USDT，实际调用 Tempest.swap 的 msg.sender 是
  `0x9e1aeed...`，`allowedTaker==true`；该 caller 的 `quote` 与
  实际 `Swapped.amountOut` 都是 `4,756,787,872`。
- 同一个 state+input，用普通 caller 调 `quote` 得 `4,752,031,084`
  = `floor(4,756,787,872*999/1000)`；`allowedTaker==false`。
- block26698307（caller allowed）实际=out0；block26698472（caller 不
  allowed）实际=floor(out0*999/1000) —— 两条都支持同一结论。
- 在 anvil mainnet fork（block26698263 + 实际 prestate lane + 原时间戳）里：
  非 allowed EOA 直接 swap → `4,752,031,084`；impersonate 原 allowed caller
  → `4,756,787,872`，与真链完全一致。
- 所以**同 state、同 caller，quote == swap**，不存在 quote 单独再打 0.999。
  amms 模块用 `TempestPropPool::taker_is_allowed` 选择档位（默认 false，
  与零地址 quote 匹配；设为 true 则应与 allowed caller 的成交一致）。
