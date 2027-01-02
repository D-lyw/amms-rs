# Stelaxis PropAMM 机制逆向报告（2026-12-23）

> 面向长期维护的协议+模块设计导读见 [`design.md`](design.md)。

> 状态：调研结论，已用 **block 26691752 / slot 15932391** 的 Titan v2 快照做
> `eth_call` 对拍。除特别注明外，下文公式都已与链上 `quote` / `quoteExactOut`
> 逐位一致（见 §6）。
>
> 命名约定：`pair()` 返回的 `a/b/c` 是链上无名的三个参数，本文按用途称
> `price_scale` / `size_unit` / `decimals0`。

## 0. 一句话结论

Stelaxis 是 **单 deployment、单 oracle、5 个 pair** 的 propAMM。
它的报价状态就是 5 条 lane 各 2 个 storage word；每条 lane 解码出来是
**一个 anchor 价格 + 两侧各 5 档的 (offset, size) 阶梯**。
`quote` 的数学 = **沿 5 档分段线性走一遍**，不是曲线，没有不可枚举的状态。

## 1. 链上拓扑

| 角色 | 地址 |
|---|---|
| Venue / ERC1967 proxy（Titan `quoteAddress`） | `0x77047af6cd8f7f84d96a020a2833d24916b75fde` |
| 当前实现（EIP-1967 impl） | `0x5922CaD27c88e4d9D8701A2706229072768A707a` |
| Oracle（`venue.oracle()`） | `0x07F04d0346A8B8584d4C35D88b4AF42de34D8e71` |
| 状态注册表 `oracle.REGISTRY()` | `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`（`PrioUpdateRegistry`，有源码） |
| `oracle.VENUE()` | `0x77047af6…5fde`（指回 venue） |

`getPairs()` / `pairCount()` / `pair(i)`：

- 共 **5 对**：WETH/USDC、WETH/USDT、WBTC/USDC、WBTC/USDT、USDC/USDT（按 `pair(i)` 顺序）。
- `pair(i)` 返回 5 个 word：`(token0, a, b, c, token1)`。

| i | pair | token0 | a (`price_scale`) | b (`size_unit`) | c (`decimals0`) |
|---:|---|---|---:|---:|---:|
| 0 | WETH/USDC | WETH | 10000 | 5e16 | 18 |
| 1 | WETH/USDT | WETH | 10000 | 5e16 | 18 |
| 2 | WBTC/USDC | WBTC | 100000 | 10000 | 8 |
| 3 | WBTC/USDT | WBTC | 100000 | 10000 | 8 |
| 4 | USDC/USDT | USDC | 1 | 1e8 | 6 |

`c` 等于 token0 的 decimals。

## 2. 状态布局

### 2.1 lane 定位

状态在 `PrioUpdateRegistry`（0xDa7A…）。`getState(laneIndex, minTs, maxTs)` 的
存储基点：

```text
base = keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), oracle, laneIndex))
laneIndex = pair index (0..4)，target = oracle 0x07F0…
```

Python 复算与 Titan stateDiff 的 10 个 slot key 完全对上。

### 2.2 每条 lane 的 2 个 word

`getState` 的返回值（也是 Titan `stateDiff` 里的两个值）：

```text
word0 = (updateTimestamp << 224) | (numSlots << 216) | slots[0]   // numSlots == 2
word1 = slots[1]
```

- **`updateTimestamp` 必须精确等于 `block.timestamp`**。Oracle 调的实参是
  `getState(laneIndex, block.timestamp, block.timestamp)`（`debug_traceCall` 实抓）。
  之外都是 `StaleBook()`（`0x9c3d724b`）。也就是说同一块内才有效。
- `slots[0]`（216 bit）用到的部分：

```text
low  64 bit = anchor P（价格锚，下面的所有 offset 都相对它）
bits [64..97) = blockTag = block.number + 2^32   （低 32 位是 block.number，高位固定 1<<32）
其余高位为 0（实测 5 条 lane 都是这样）
```

  `blockTag` 清掉 1<<32、改成 block.number±1 都会 `StaleBook()`；所以这是
  第二道同块校验。**必须同时满足 timestamp、blockTag 与当前块一致。**

- `slots[1]`（256 bit）是 10 个 **24-bit 档位**，从最高位往下每 24 bit 一档：

```text
chunk_i = (slots[1] >> ((29 - 3*i) * 8)) & 0xffffff    i = 0..9
discount_i = chunk_i >> 12                               // 12 bit
size_i     = chunk_i & 0xfff                             // 12 bit

i = 0..4  →  token0 -> token1 方向（sells token0 / zeroForOne）
i = 5..9  →  token1 -> token0 方向（buy token0）
```

  低 16 bit 未使用（0）。

### 2.3 每档的语义（已对拍）

设 `P = anchor`，`a = price_scale`，`b = size_unit`，`c = decimals0`：

```text
卖 token0（zeroForOne，token0→token1）第 i 档：
    price_i（raw token1 / raw token0）= (P - discount_i) * a / 10^c
    该档数量（raw token0）              = size_i * b

买 token0（token1→token0）第 i 档：
    price_i（raw token1 / raw token0）= (P + discount_i) * a / 10^c
    该档可输出 token0 的数量（raw token0）= size_i * b
```

例：Lane 0（WETH/USDC, P=152684, a=10000, b=5e16, c=18）：

```text
token0 -> token1 : (discount, size) = (68,655),(106,2620),(117,1310),(129,655),(0,0)
token1 -> token0 :                 = (67,262),(106,393),(148,2620),(159,1310),(182,655)
```

第一档卖价 `(152684-68)*1e4/1e18 = 1.52616e-9`（= 1526.16 USDC/ETH），
数量 `655*5e16 = 32.75e18`（32.75 ETH）。

## 3. quote 数学（exact-in）

### 3.1 zeroForOne（token0 → token1）

```text
rem = amountIn; out = 0
for i in 0..4:
    if size_i == 0: break
    cap = size_i * b
    take = min(rem, cap)
    out += take * (P - discount_i) * a / 10^c        // 整除，下取整
    rem -= take
    if rem == 0: return out
return InsufficientDepth (0xebcecec5)
```

### 3.2 非 zeroForOne（token1 → token0）

```text
rem = amountIn; out = 0
for i in 5..9:
    if size_i == 0: break
    capOut = size_i * b
    price = (P + discount_i) * a
    cost = capOut * price / 10^c                    // 整除，下取整
    if rem >= cost:
        out += capOut; rem -= cost
    else:
        return out + rem * 10^c / price
return InsufficientDepth
```

### 3.3 quoteExactOut（反解）

已知要拿到 `amountOut`，返回需要的 `amountIn`：

```text
zeroForOne:
  rem = amountOut; input = 0
  for i in 0..4:
      capOut = size_i * b * (P - discount_i) * a / 10^c
      if rem <= capOut:
          return input + ceil(rem * 10^c / ((P - discount_i) * a))
      rem -= capOut; input += size_i * b

非 zeroForOne:
  rem = amountOut (token0); input = 0
  for i in 5..9:
      capOut = size_i * b
      price = (P + discount_i) * a
      if rem <= capOut:
          return input + ceil(rem * price / 10^c)
      rem -= capOut; input += ceil(capOut * price / 10^c)
```

上述 ceiling / floor 方式已按边界 ±1 wei 对过（见 §6）。

## 4. 其它约束

- **Outflow cap（venue 层）**：`quote` 返回之前会检查 tokenOut 的 outflow cap
  （`func_2C22`，mapping slot `keccak(token, 0x…be02)`）。
  - cap `= 0` → `TokenNotEnabled()`（`0x3f9f188e`）
  - `amountOut > cap` → `OutflowCapExceeded()`（`0x4805dffb`）
  - `quoteExactOut` 也按 **amountOut** 检查（1.1 WBTC 会 revert）。
  - 快照块实测 caps：WETH 270e18、USDC 400000e6、USDT 400000e6、WBTC 100000000
    （=1 WBTC）。`outflow(address)` 返回三个字段，第一个是 cap（270e18 / 400000e6等），
    后两个字段语义待确认（疑似 block/used）。反编译的 quote 路径只读 `cap` 这个 96-bit
    值并比较，没有读后两个字段。
- `pause()` 目前 false；`isActive(pair)` 在有效 override 下返回 true（无 override stale 时 false）。
- `quote` 的 result 会先经过 oracle `quoteExactIn`，随后走上面的 cap 检查；
  venue `quote()` 的返回值 = oracle `quoteExactIn` 的结果（已核对）。
- `quoteExactOut` 签名 `quoteExactOut(address tokenIn, address tokenOut, uint256 amountOut) -> amountIn`。
- `InsufficientDepth` 出现在输入超出所有档位总容量时；聚合器常见用 `quote*`，不需要自己 infer。

## 5. 数据源（Titan v2）

- 当前 `titan_getPammVenues` 只有一条 Stelaxis venue：

```text
maker        = "Stelaxis"
quoteAddress = 0x77047af6cd8f7f84d96a020a2833d24916b75fde
assetPairs   = 5（顺序对应 laneIndex）
pairSequences= 5 个 U256（每个 pair 一个，单调守卫）
slot/blockNumber/timestamp 语义与 Titan 文档一致
stateOverride:
   0xDa7A…：stateDiff 共 10 个槽（5 lane × 2 word）
   其余账户只有 balance/nonce 覆盖（不需要）
```
- 一条 stateOverride 就是一份完整报价快照（最新者胜）；上游 `titan_stream` 的
  slot 单调守卫可直接用。
- **⚠️ Titan `assetPairs` 的顺序不保证等于 pair index / laneIndex。** 实测这一帧
  `assetPairs` 顺序是 `[0,1,4,3,2]`：`assetPairs[2]` 是 USDC/USDT（pairId=4），
  `assetPairs[4]` 是 WBTC/USDC（pairId=2）。所以：
  - storage slot 用 `pool.lane_index`（`pair(i)` 的 i，和 `pairIdOf` 的第二个返回值一致）；
  - `pairSequences` 用「在 assetPairs 中按 token 地址（无序）匹配到的位置」，
    **不能**用 laneIndex 去直接索引 `pairSequences`。
- **block 校验所需时间**：`block_timestamp = 1606824023 + 12*slot`；与 lane 的
  `updateTimestamp` 必须相等。`blockNumber` 要与 lane 的 blockTag 低 32 位一致。
- 快照块 26691752 / slot 15932391 → timestamp 1798012715。

## 6. 对拍证据（2026-12-23，block 26691752 / slot 15932391）

- 5 个 pair × 1 whole token0：全部逐位一致
  （WETH/USDC 1526160000，WETH/USDT 1527750000，WBTC/USDC 47359930840，
  WBTC/USDT 47405789280，USDC/USDT 1001010）。
- exact-in：5 pair × 2 方向 × 多个分位（0.05/0.3/0.7/0.9/0.99/1.0×总深度）
  共 60+ 组，全部一致；另外 lane0/lane2 双向首档边界 ±1 wei 也对拍通过。
- exact-out：5 pair × 2 方向 × 4 个分位共 40 组，全部一致。
- 关键「为什么能复刻」的实测：
  - 把 lane0 的 `slots[1]` byte0 从 0x04→0 会令 quote 少 64（`discount` 是 12-bit）；
  - 把 size 换成 size±1 → 阈值 ±b；与 `(discount,size)` 解码吻合；
  - 把 `word0` 的 timestamp / blockTag 任意改 → `StaleBook`。

## 7. 接入建议（和 Fermi 的对应）

新增独立 `src/propamms/stelaxis_prop/` 模块；一个 `StelaxisPropPool` 实例 = 一个 pair：

```text
pool_index, token0, token1, decimals0
price_scale a, size_unit b
anchor P, block_tag
levels_sell[5] = (discount, size)
levels_buy[5]  = (discount, size)
pair_sequence: U256
last_synced_block
```

- 发现：`getPairs()`（5 pair），或直接从 deployment 常量初始化。
- `init`：`pair(i)` 读 a/b/c/token，`getState(lane, ts, ts)` / 直接读 registry 的
  2 个 slot；拿当前 lane 的 2 word 解码。
- Titan 应用：匹配 venue `quoteAddress == venue`（不是 oracle！），按 `assetPairs`
  → laneIndex → `pairSequences` 严格单调 → `stateDiff` 拿 `word0/word1` → 校验
  timestamp 与 blockTag → 更新 anchor/ladders。
- 新鲜度：用 snapshot 的 `slot` 算 blockTime，必须 == lane 的 updateTimestamp；
  `blockNumber` 必须 == blockTag 的低 32 位。
- `simulate_swap`：按 §3 走 5 档 → 再做 §4 的 outflow cap 检查。
- `simulate_swap_exact_out`：按 §3.3。
- 不用像 Fermi 那样绑定 `processed_head + 1`（它基于 block 号，Stelaxis 是
  block.timestamp + block.number 精确匹配当前块）。
- `state_space::titan_consumer` 目前只认 Fermi：需要 `pool_requires_titan_stream`
  认 Stelaxis，并对 `apply_titan_snapshot` 新增一个分支（或先把 `StelaxisPropPool` 接进去）。
- 事件：`Swapped` topic 仍是通用 `0x1eeaa4ac…`，可作成交信号；状态权威源仍是
  Titan lane 快照 + registry 的 on-chain getState 对账。

## 8. 还没确认 / 建议后续验证

1. 实现合约在 Sourcify/Routescan 无源码（proxy 有源码）；以上结论来自字节码反编译
   + `eth_call` 黑盒对拍，不是官方公式。
2. `updateState` 写入时是否有其它校验、reorg 处理；本模块沿用 Fermi 的
   `pairSequences` + timestamp 守卫即可。
3. `isActive()` 的全部条件、`outflow` 后两个字段是否在 `swap` 路径有没有副作用
   （`quote` 反编译只比较 cap）。
4. 同块多笔 swap 是否共享同一份 lane 状态（目前 quote 是纯读，无消耗；需用真实
   成交回执再确认）。
5. 极端边界：amount=0、discount/size=0 的 slot 组合、cap 恰好等于 amountOut
   （`>` 还是 `>=`）等，建议在实现前再跑一轮 fuzz。

## 9. 参考

- Titan PropAMM docs: <https://docs.titanbuilder.xyz/propamms/takers>
- PrioUpdateRegistry 源码（Sourcify 已验证）: `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`
- Stelaxis venue: `0x77047af6cd8f7f84d96a020a2833d24916b75fde`
- pamm.wtf: <https://pamm.wtf/volume>
- ethresear.ch PropAMM fills: <https://ethresear.ch/t/26201>（提到 Park 即 Stelaxis，实现未验证）

## 10. 实现状态（2026-12-23）

已落代码（`src/propamms/stelaxis_prop/`）：

- `types.rs`：常量/ABI、lane slot、`decode_stelaxis_lane` / `encode_stelaxis_lane`、
  virtual address；
- `mod.rs`：`StelaxisPropPool`、exact-in/exact-out、`AutomatedMarketMaker`、
  `lane_is_fresh` / `lane_is_fresh_at`；
- `batch.rs`：init（`pair(i)` + token decimals + lane bulk-SLOAD + outflow cap）；
- `factory.rs`：`StelaxisPropFactory`（`getPairs()` 发现，`create_pool` 无事件→Err）；
- `titan.rs`：`apply_titan_snapshot`（venue 匹配、无序 token pair → sequence、
  registry stateDiff → lane 解码、slot/blockNumber 校验、sequence 单调）。

接入：`AMM::StelaxisPropPool`、`Variant`、`Factory`、state_space pool type /
titan consumer / processed_head 绑定。

测试：

- `cargo test --lib stelaxis_prop`：7 个单测通过（decode、精确样本、边界、freshness）。
- `ETHEREUM_RPC_URL=… cargo test --test stelaxis_prop`（主网）：
  56 个 quote 对拍通过（5 pair × 2 方向 × exact-in/out × 多个深度分位），
  Titan 快照应用到 5 个 pool，`head = quote_block-1` fresh → `head = quote_block`
  stale → `slot_deadline` stale 的切换全部通过。
- `ETHEREUM_RPC_URL=… cargo test --test stelaxis_prop ws_live_verify -- --ignored --nocapture`
  （主网 Titan v2 WS 长跑，默认 600s；`STELAXIS_WS_VERIFY_SECS` /
  `STELAXIS_WS_SAMPLE_SECS` / `STELAXIS_WS_QUOTES_PER_COMBO` 可调）：
  2026-12-23 短跑 30s（sample 3s、per_combo=2）结果：
  `snapshots=5 stelaxis_snapshots=5 lanes_applied=18 sequence_drops=7
  stale_rejected=0 malformed_rejected=0 samples=3 sample_skips=1
  quotes_checked=22 quote_mismatches=0 lane_mismatches=0`。
  2026-12-23 正式 600s 长跑（sample 20s、per_combo=3）结果：
  `snapshots=116 stelaxis_snapshots=112 lanes_applied=386 sequence_drops=135
  stale_rejected=0 malformed_rejected=0 samples=20 sample_skips=0
  quotes_checked=224 quote_mismatches=0 lane_mismatches=0`，耗时 614.14s，exit 0。
  采样只在 `head >= venue.blockNumber` 后进行（Titan blockNumber 是待出块 N+1）；
  每次把该 venue 的 stateOverride 打在同一块上 `eth_call`，逐位对比本地
  exact-in/exact-out；同时检查本地 lane 与 Titan lane 逐字段一致。
- 全量 `cargo test --lib` 仍有别的模块的 14 个既有失败（与本模块无关，例如
  uniswap_v2 浮点 ULP 断言），本模块相关测试无失败。
- **漂移验证分三层**：
  1. 单元测试：解码/边界/rounding/freshness（离线）；
  2. `mainnet_sync_drift.rs`：固定块主网 quote 对拍 + Titan 快照 → head
     切换的 fresh/stale；
  3. `ws_live_verify.rs`（ignore，手动长跑）：实时 WS 消费 + 逐块 quote 对拍，
     统计 `lanes_applied / sequence_drops / stale_rejected / quote_mismatches /
     lane_mismatches`，任一项异常直接 fail。

## 11. 生产路径与兜底补齐（2026-12-23 二轮）

- **生产初始化不使用 `factory.discover()`**：loader 构造
  `StelaxisPropPool::new(venue, token0, token1)`（与 Fermi 的
  `new(router, token_a, token_b)` 同形）后交给 `StateSpaceBuilder::with_amms(...)`；
  builder 的 `Variant::init_batch` 内解析：`venue.oracle()` →
  `oracle.REGISTRY()` → `pairIdOf(token0,token1)` → `pair(i)`，再读 token
  decimals、registry lane、`paused()`、`outflow` cap。`laneIndex` 不再依赖
  `getPairs()` 的返回顺序；factory 的 `discover()` 也改成用 `pairIdOf` 赋值
  （仅测试/辅助用）。
- **paused/isActive**：`StelaxisPropPool.paused` 由 init 读取，`sync_events`
  订阅 `Paused(address)` / `Unpaused(address)`（venue 自身 emit），`sync()`
  更新；`is_active_at(now) = !paused && lane_is_fresh_at(now)`，与 venue 的
  `!paused && oracle.isActive(...)` 对齐。`simulate_swap` /
  `simulate_swap_mut` / `simulate_swap_exact_out` / `has_sufficient_liquidity` /
  `calculate_price` 都会拒绝 paused；纯 quote view 不查 paused（与链上
  `quote` 相同）。
- **周期性链上 reconcile**：`state_space::titan_consumer::reconcile_lanes`
  每 `reconcile_interval`（默认 30s）对 Stelaxis 也读 registry 的两个 lane
  slot、`paused()` 与 `outflow` cap；只有 chain block 比本地 block_tag 更新，
  或同块字段不一致时才在短写锁内合并（不改 pair_sequence；同块漂移会 warn）。
  注意：链上 `PrioUpdateRegistry.updateState` 没有事件，且通常 lane 是旧块的
  ——reconcile 是**一致性兜底**，不能让过期 lane 通过 freshness gate；断流时
  本地 quote 仍被 `lane_is_fresh` 拒绝，直到下一份 Titan 快照。
- 新增测试：
  - `pause_and_unpause_events_update_local_state`、
    `paused_makes_is_active_false`；
  - `test_stelaxis_with_amms_builder_path`：真正走
    `StateSpaceBuilder::new(provider).with_amms(vec![new(...)...]).sync()`，
    断言 5 个 pool 都已初始化、`processed_head` 已绑定、`last_synced_block` 正确。

## 12. 同块已用容量（oracle auxiliary slot）与 quote 对拍的修正

固定块对拍在 block 26693139 lane4 曾出现 exact-in 不一致（local 99942579700 vs
chain 99942469700）。定位结果：不是 `size*b` 跨档公式错，而是链上 `quote`
在「同一个块已经成交过」时会先扣掉**同块已消耗数量**。

- 每 lane 在 oracle 内还有一个辅助 storage slot（实测 lane4 = slot 8；
  slot 4+laneIndex 同形）：packed 数据里能看到
  `blockTag(低32位)`、anchor（低位的重复副本）、以及一个 `used` 输入量
  （block 26693139 时 = 10,000,000,000，正好是此前 USDC→USDT 的 10k USDC 输入）。
- 当辅助槽的 `blockTag == block.number` 时，oracle 在走阶梯前先把这个 `used`
  从 ladder 容量的最前面扣掉（相当于前几个档位被吃掉）：例如
  `(5,299),(9,199),(11,499),(16,2997)`、used=10e9 时，
  有效容量表现为 `[19.9,19.9,49.9,299.7]×b` 而不是
  `[29.9,19.9,49.9,299.7]×b`。把 used 改成 5e9 / 19.9e9 / 29.9e9 等，
  输出与「从最前档扣掉 used」完全一致；把辅助槽 block 改成旧的，quote
  立刻回到未扣 used 的 `size_i*b` 公式。
- 这是为什么最初看起来像 `size-100`（used=10e9 / b=1e8=100）；
  **不是**每档固定减 100，也不是 `min(size_i,size_{i+1})`。
- 该辅助槽**不在 Titan snapshot 的 stateOverride 里**（Titan 只 override registry
  的 10 个 lane slot）。生产路径算的是「下一块 N+1」的 quote：
  lane blockTag=target 而辅助槽的 block 不可能等于尚未出块的 N+1，
  所以 used 被忽略、`size_i*b` 公式正确。原 mainnet/ws 测试在 block 已出块后
  用 stateOverride 重放「下一块」，却没屏蔽这个辅助槽，造成假漂移。
- 已修：`tests/.../fresh_override_for_block` 和 ws live 的采样 override 都把这
  5 个辅助 slot（4..8）清 0，然后重新对拍 **56 组全部通过**。
- 超过总容量的行为（U=0 的 next-block 视界）：exact-in 输入 > Σ size_i×b
  → 链上 revert `0xebcecec5`（InsufficientDepth，**整单拒绝，不是部分成交**）；
  <= 总量正常。exact-out 超过对应 output 总容量也一样 revert `0xebcecec5`。
  本地 `quote_exact_in/out` 返回 None、`simulate_swap*` 返回 Err，语义一致。

## 13. 真实 swap 执行验证 & Paused 事件感知（2026-12-24 补齐）

### 13.1 真实 swap

用 mainnet tx `0xfb6cdf5d…b1bb36e9`（block 26697956）的 `debug_traceTransaction(callTracer)`
取到 router 对 venue 的实际调用：

```text
venue.swap(USDC, WETH, 263064446, 0, 0xfbe0…020fb, uint256::MAX)
  -> 172015121852338636 WETH raw
```

同 tx 里 venue.quote 对 1,000,000,000 / 260,853,187 USDC 分别返回
653889662658323034 / 170569202450778455。拿 tx prestate 的 registry lane0
两个 slot（anchor=152885，levels 见测试）用本地 `quote_exact_in` 计算，
三个金额（含 **swap 实际返回**）全部逐位一致。测试：
`tests/stelaxis_prop/real_swap_verify.rs`。

### 13.2 Paused/Unpaused 事件路由

原来只有 `StelaxisPropPool::sync()` 会处理 Paused 事件，但 StateSpace 的
log 分发链是按 StateSpace key 直接命中的；venue 不是 key（key 是
`StelaxisProp` 虚拟地址），所以 `direct_hit` 落空、事件被静默丢弃。
已新增 `StateSpace::resolve_stelaxis_targets`：对 venue 的
`Paused/Unpaused` topic，反查并路由给该 venue 的所有 Stelaxis 虚拟子池；
在 log dispatch 中提前于 metadex 等解析器分支。事件为
`Paused(address)`（topic 只有 1 个，address 在 data）。

新增测试：
- `state_space::stelaxis_event_routing_tests::*`（路由到 5 个 pool + sync 翻转 paused）；
- mainnet 实测：用 owner 在当前主网状态上 `debug_traceCall` 执行 `pause()`，
  抓 callTracer(withLog) 的 Paused log，经 `StateSpace::sync` → 5 pool paused；
- anvil mainnet fork 上真实 `eth_sendTransaction`（owner 已 impersonate）发
  `pause()` 交易，取 receipt logs 再走 `StateSpace::sync` → 5 pool paused。
  运行需 `STELAXIS_ANVIL_RPC_URL=http://127.0.0.1:8549`。

### 13.3 5 分钟 WS 实测（最新代码，2026-12-24）

使用生产环境 Chainstack RPC（`https://ethereum-mainnet.core.chainstack.com/…`），
`STELAXIS_WS_VERIFY_SECS=300 STELAXIS_WS_SAMPLE_SECS=20 STELAXIS_WS_QUOTES_PER_COMBO=3`：

```
snapshots=81 stelaxis_snapshots=69 lanes_applied=182 sequence_drops=118
stale_rejected=0 malformed_rejected=0 samples=10 sample_skips=0
quotes_checked=112 quote_mismatches=0 lane_mismatches=0
finished in 326.17s; EXIT_CODE=0
```

这是 aux-slot 修正 + paused 事件路由修复之后的重跑，0 mismatch。

## 14. 对齐 Fermi 同块校正 / 降频 reconcile（2026-12-24 二轮）

### 14.1 Swapped → same_block_used

- `StelaxisPropPool` 新增 `same_block_sell_used`、`same_block_buy_used`、
  `same_block_used_block`（serde default，兼容旧快照）。
- `Swapped(sender,tokenIn,tokenOut)` 的 data 布局：`amountIn | amountOut | recipient`。
  - tokenIn=token0, tokenOut=token1：`same_block_sell_used += amountIn`（token0 输入）；
  - 反向：`same_block_buy_used += amountOut`（token0 输出，正好是 buy 阶梯的容量单位）。
  - 首个不同 block 的 swap 会把两个 used 清零并记录新 block。
- 报价时仅当 `quote_target_block() == Some(same_block_used_block)` 才扣 used；
  扣法是**从阶梯最前面按 cap 逐档扣除**：sell 扣输入 token0 容量，buy 扣输出
  token0 容量。已验证状态（block 26693139 lane4）：
  sell used=10e9 时 99,850 USDC→USDT 从 99,942,579,700 变 99,942,469,700；
  buy used=10e9 时反向 99,755,391,290 变 99,755,241,433（与链上 stateOverride
  一致）。
- `StateSpace::resolve_stelaxis_targets` 现在也会把 venue 的 Swapped 日志按
  topics[2]/[3] tokenIn/tokenOut 路由到匹配的虚拟子池（之前只处理 paused）；
  测试覆盖 resolver + `StateSpace::sync` 更新 used。
- `simulate_swap_mut` 成功后记录同块 used（block=quote_target_block）；这样连续
  同块模拟与 Fermi 的 vault 账本口径一致。`simulate_swap` 只读，不修改。
  链上 `block.number == aux.block` 的其他情况（next-block）自动忽略 used。

### 14.2 reconcile 频率

`reconcile_lanes` 不再每 30s 顺带跑 Stelaxis。`run_titan_pamm_stream_task` 现在
单独开 `STELAXIS_RECONCILE_INTERVAL = 300s` 的 interval；Fermi 的 `TitanPammStreamConfig.reconcile_interval` 默认也由 30s 降为 300s（可配置）。原因：Stelaxis 的报价主源是
Titan，流断时 `lane_is_fresh` 已经拒绝旧报价；链上 lane 往往也是旧块，reconcile
只是状态一致性兜底。Stelaxis 每池读 2 slot + paused + 2 outflow（5 池=25 RPC），
独立降频到 5 分钟更合适（和常见非事件周期同级）。

### 14.3 失效判断（黑盒验证结论）

- `venue.isActive` checked：fresh override 下 true；stale（timestamp/block 不匹配）下
  false；anchor 置 0 下 false；单把 w1/levels 清零仍 true（即 isActive 不看阶梯
  内容）；`paused=true` 覆盖下 venue.isActive false，`oracle.isActive`（未 pause 路径）
  仍看 fresh。
- 因此本地 `is_active_at(now) = !paused && lane_is_fresh_at(now)` 与上述一致；
  `has_sufficient_liquidity` 另外要求两边有非零 size。
- `outflow`：`used` 不参与 quote 的 cap 检查（block139 USDT used=10e9、cap=400e9，
  out 接近 399e9 仍成功）；cap==0 → 本地 `cap_allows` false（对齐 TokenNotEnabled）。
- `quote` 超过总深度（含扣同块 used 后的剩余量）只 revert `0xebcecec5`，没有部分成交；
  本地 quote_exact_in/out 返回 None。
- `calculate_price` 改为 anchor 参考价（与 Fermi fair price 同口径；不是首档
  discount 价），新增 `calculate_price_at(now)` 便于单测，单位测试断言 1526.84。

### 14.4 测试组织

- 过环境变量缺失的 mainnet 测试不再静默 return Ok，打印 skip 提示。
- 本模块单测现 13 个；state_space Stelaxis event routing 3 个。
- 另见新增横向总览：[`docs/propamm_protocols.md`](../propamm_protocols.md)。

## 15. 初始化批量化与频率调整（2026-12-24 三）

- 原 `init_batch` 对每个 pool 串行：venue.oracle、oracle.REGISTRY、
  pairIdOf、pair、token1 decimals、lane bulk-SLOAD、paused、2×outflow
  ≈ **9 RPC/pool，5 pool=45 次**。
- 现 `init_group`（同 venue 共享部署）使用 Multicall3：
  1 次 pairIdOf(5) + 1 次 pair(5) + 1 次 decimals/paused/outflow(16) +
  1 次 10-slot bulk-SLOAD + 2 次 venue.oracle/REGISTRY = **约 6 个 eth_call**
  （5 pool 合计）。`init_one` 的单池路径保留。
- Titan `TitanPammStreamConfig.reconcile_interval` 默认从 30s 降为 **300s**
  （Fermi 与 Stelaxis 都用这个字段；Stelaxis 仍有独立 300s interval）。
  依据：该 reconcile 只读 Fermi lane price/meta（2 slot/pair），不更新 vault/
  pair_params/maxOutput/last_trade/active（那些来自事件/账本）；Titan 流是主源，
  链上 reconcile 是低频一致性兜底。需要原 30s 可显式配置。
- `ws_live_verify` 采样新增“实际块 header.timestamp 必须 == slot 推算时间”
  的 skip（missed slot 场景链上 quote 会 StaleBook，不是模型错），并打印
  block/slot 便于排查。
- 最新 5 分钟 WS（含 missed-slot skip）通过：
  `snapshots=86 stelaxis_snapshots=85 lanes_applied=299 sequence_drops=91
  stale_rejected=0 malformed_rejected=0 samples=10 sample_skips=0
  quotes_checked=120 quote_mismatches=0 lane_mismatches=0`，323.88s，exit 0。
