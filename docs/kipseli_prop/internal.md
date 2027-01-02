# Kipseli propAMM 机制逆向与对拍记录

> 时间：2026-12-24。对象：Ethereum 主网 Kipseli（不是 Base / BNB / Robinhood）。
> 已确认的协议结论见 [`protocol.md`](protocol.md)；本文保留证据链与走过的弯路。

## 1. 数据源与已验证源码

- Wrapper `0x71e790dd…E0B3d` 在 Sourcify 有 verified source：
  `src/KipseliPropAMMWrapper.sol`。源码确认：
  - `quote(tokenIn, tokenOut, amountIn)` → `quoteWrapper.preSwapQuote(tokenIn,
    amountIn, tokenOut, block.timestamp * 1000, address(0))`；
  - `swap` 先 `safeTransfer` tokenIn 给 propAMM，再 `propAMM.swap`，无签名 /
    无 EIP-712；
  - `getPairs()` 只由 `listedTokens` 构造；`QUOTE_TOKEN` immutable=USDC。
- PUR `0xDa7AfEeD…B81` 有 verified source：lane storage 用
  `keccak256(abi.encode(keccak256("PrioUpdateRegistry.lane"), target, laneIndex))`，
  `target=msg.sender`（读 `getState` 要 `from=quoteEngine` 或直读 storage），
  slot0=timestamp(32)|numSlots(8)|slots0(216)，`getState` 越窗口 revert
  `StaleUpdate()`（`0x666a2814`）。
- `quoteEngine=0xC9A956…`、`quoteWrapper=0x71?`（实际 `0x054F…`）、
  `propAMM=0x5CDb…`、`adjuster=0xAF09…` 无可读源码；通过 bytecode、ABI selector
  和 trace 实测。

## 2. 实测原始数据（Titan `titan_getPammVenues`）

`maker=="Kipseli"` 的记录：

```text
quoteAddress = 0xc9a956b5196dfe110debe8781857bc8b97d32091
pricedAddresses = [quoteEngine, propAMM]
assetPairs = [WETH/USDC, WBTC/USDC, USDT/USDC, cbBTC/USDC]
pairSequences = 4 × 同一个 U256（共享 lane）
slot/blockNumber = 当前 Titan beacon slot / 下一块
stateOverride = {0xDa7A…: stateDiff{base,base+1}, 0x00114a37…: balance/nonce}
```

`stateDiff` 的 base 实为
`0x25c009fc7d8173c87c44eba2110cf042b3bb2f5c82befc107f5eb2e25d05b649`，
等于 `keccak(abi.encode(keccak("PrioUpdateRegistry.lane"), quoteEngine, 0))`。
它**不是**用 wrapper 或 oracle 自己作为 target；最早误用 venue 时 slot 读不到。

普通 `eth_call(latest)` 复现 `StaleUpdate` 是因为 PUR 两常量都 0，只有
`eth_call(to, "latest", stateOverride, blockOverrides{time:updateTimestamp,
number:venue.blockNumber})` 才能成功。多次实测 `updateTimestamp==target slot 的
`1606824023+12*slot`；误差 ±1 秒即 `0x666a2814`。

## 3. 调用树（callTracer，WETH/USDC，0.1 WETH）

```text
0x71e790… quote(WETH,USDC,1e17) → 155913576
  0x054F… preSwapQuote(WETH,1e17,USDC,1798113311000,0)
    0xC9A956… 0x051c09ea(WETH,1e17,USDC,1798113311000) → 155910881
      0xDa7A… getState(0,ts,ts) ×2
    0xC02a… balanceOf(0xBEEB…) → 109.576438210870918495 WETH
    0xAF09… 0x6f3ac038(WETH,1e17,155910881,
                         109576438210870918495,true) → 155913576
    0xA0b8… balanceOf(0xBEEB…) → USDC 余额（最终 min）
```

另一条 `USDC→WETH` 的 adjuster 第 5 参为 `false`，第 1 参仍是 base WETH、
第 4 参仍是 WETH 的 vault 余额。注意：base 指四个非 USDC token，而不是
token0/token1 排序。

反查 selector 得到：

```text
0x58624d4b preSwapQuote(address,uint256,address,uint256,address)
0x6f3ac038 adjustToBalance(address,uint256,uint256,uint256,bool)
0xfe023d0d getSlippageIn1MRes(address,uint256,uint256,bool)
0x02818ade slippageCurve(address) -> (A,B)
0x66d97b21 caps(address) -> cap
0xb513484d tokenTargetBalance(address) -> T
0x52d72812 badPenaltyIn1M() -> 1_200_000
0x5aeb4866 maxBadPenaltyIn1M() -> 10_000_000
0x2de85c20 minSlippageInBps() -> -3
0x6e6a7955 CURVE_RESOLUTION() -> 1e18
0x2ba996a5 getListedTokens() -> [WETH,WBTC,USDT,cbBTC]
```

## 4. chunk 顺序的更正

最初报告写作 chunk 顺序 `[cbBTC,USDT,WBTC,WETH]`，那是把 `slot1` 的字节
**从高向低**读的顺序。Engine 的 `getListedTokens()` 是 `[WETH,WBTC,USDT,cbBTC]`。
按数值取 `slot1 >> (64*i)` 从低到高，i=0 是 WETH，i=1 WBTC，i=2 USDT，
i=3 cbBTC；`quote` 逐 pair 验证：
- WETH chunk0 `q` 给出 1 WETH 的 stage1 输出；
- WBTC chunk1、USDT chunk2、cbBTC chunk3 同样分别匹配各自小额 `quote`。
所以在实现中正确做法是 **chunk index = engine getListedTokens 的 index**，而不是
按报告的可视字节序。样本 `slot1`：
`0x001c000c315e30f9 | 0x00300179016fa0fc | 0x0024000001ff8c17 | 0x00200178fe9f2b64`
（人为写成高→低显示；低→高依次 WETH/WBTC/USDT/cbBTC 对应数值 q 与 spread）。

## 5. 第一阶段 k：不是简单线性曲线

对 WETH 用 engine `0x051c09ea` 与 `raw0=floor(amount*q/(2^25*1e12))` 对拍，
`out=floor(raw0*(100000-k)/100000)` 反解 k。阈值初测：

```text
WETH k=1..14 的 amount 阈值（ETH）：
1.9417,3.8835,5.8252,7.7670,9.7087,12.1359,16.1812,21.3592,
29.1262,42.0712,53.3981,70.8738,87.3786,97.0874
```

k 不是预先枚举的档位：它满足一个隐藏的积分。engine 的 per-token getter
`0xd1b44148(token)` 返回 21 个 word；按 4×5 解读为：

```text
WETH: A=[20e9,200e9,400e9,600e9,1e12]
      B=[1,2,9,17,30]
      C=[9708737864077669902,97087378640776699029,194174757281553398058,
         291262135922330097087,485436893203883495145]
      D=[1,2,9,17,30]
WBTC: A=[15e9,200e9,400e9,500e9,600e9], B=[1,2,12,22,33]
      C=[20261254,270150053,540300106,675375133,810450160], D=B
USDT: A=[1500000000000,1500001000000,1500002000000,1500003000000,2500004000000]
      B=[1,2,3,4,500]; C=[1501275000000,1501276000850,1501277001700,
      1501278002550,2502129003400]; D=B
cbBTC: D=[1,2,9,18,30] ...
```

关键验证：

- 用 stateOverride 改写 C0 会改变低额 k；改 A0 只影响 USDC→base；
  D/B 只影响对应方向。确认 `(A,B)` 给买 base，`(C,D)` 给卖 base，且方向相对
  USDC（不是 token0/token1 排序）。
- 把 `C_i` 当横坐标、`10*D_i` 当纵坐标，做分段线性 `g(x)`；`k(amount)` 是
  `g` 在 `[0,amount]` 的**平均值**（向下取整）：
  `k=floor((1/x)∫_0^x g(t)dt)`。在 WETH 的 C 点得到
  `5,14,34,66,133`，与实测 k 完全一致；在 WBTC 得 `5,14,42,67,102`、
  cbBTC `5,14,34,68,136`。x 超过最后一个阈值后 `g` 恒为 `10*D_4`，因此 k 最大
  为 299/329/4999。
- 整数实现：每个区间 `height=prev+floor((y_i-prev)*(x-x_prev)/(x_i-x_prev))`，
  面积 `floor((prev+height)*(x-x_prev)/2)`；最后除以 `x`。实测 120 个随机
  WETH 大小全匹配；四 token 两方向各 20 个随机大小全匹配。
- stage1 先做 `raw0` 的十进制变换，再 `floor(raw0*(100000-k)/100000)`。买方向
  `discount=spread+k`；卖方向只用 k。

## 6. 第二阶段 adjustToBalance：路径平均，而非中点

最初根据少量采样拟合出 `mid = balance ± amount/2` 的线性公式；当成交很大并
跨过 `tokenTargetBalance=T` 时，它与实际相差一个量级。纠正后的公式是：

```text
x0 = baseBalance
x1 = baseBalance + amountIn     (卖 base)
   = baseBalance - stage1Out    (买 base)
g 是余额 x 上的分段线性函数（见 protocol.md §5）
avg = ∫_[min,max] g(x) dx / |x1-x0|
s = floor(|avg|*1e10)
adjusted = floor(stage1Out*(1e10 ± s)/1e10)
```

用 `slippageCurve(A,B)` 得到 A=1.5e18(WETH)/2.5e18(WBTC/cbBTC)/1e18(USDT)、
B=0；`caps`/`tokenTargetBalance` 实测依次为 WETH 250/120、WBTC 3/1.5、
USDT 600k/300k、cbBTC 3/1.5。`badPenaltyIn1M=1.2e6` 使 bad 方向系数为
1bp + 1.2bp = 2.2bp（乘 A/1e18）；normal 方向为 1bp。

验证：

- 对 WETH 0.1 WETH、balance 0..249.9 全扫，b<120 的 bonus 为
  `1.5e-4*(120-mid)/120`，b>120 为 `-3.3e-4*(mid-120)/120`；b+amount 达到
  250e18 后返回 0。买方向在低库存为 -3.3e-4，高库存为 +1.5e-4；
  balance≥2T 后 bonus 平顶 1.5e-4（偏离量钳到 T）。
- 用分段积分+1e10 量化后，随机四 token×两方向×80 = 320 组 adjuster 调用
  全部整数逐位一致。之前的中点模型只在路径不跨 target 时吻合。
- `getSlippageIn1MRes` 只返回某一点的 1e10 量化 slippage（如 WETH 售价侧
  balance 20e18/0.01ETH → -1,249,937）；它**不等于** adjuster 最终路径平均，
  不能直接用它的返回值当调整后结果。

## 7. 最终 vault cap

Trace 中 adjuster 之后还有 `tokenOut.balanceOf(vault)`。构造 stateOverride 把
`caps(WETH)` 调大后，500 WETH→USDC 的 wrapper quote 返回
`763376571841`（正好等于 vault USDC 余额），证明最后是 **min(adjusted, vault
balance)**。原始配置下同样金额返回 0，是因为 `caps=250e18` 的卖 gate
（balance+amountIn≥caps）先触发。USDC→WETH 的大额也封顶为 vault WETH
（snapshot 时 98.815459451… WETH）。

## 8. 边界行为与残余风险

- `slot0` payload 低位语义（实测低 nibble 为 2）没命名；不用于报价。
- `slippageCurve` 的 B：主网为 0 且 `minB=maxB=0`；B 非零的行为未知。
- `minSlippageInBps=-3`：把 `A` 改大到 4e18、balance=0 时 adjuster revert
  `"slippage too low"`。进一步实测 A=4e18、0.1 WETH、balance=30e18（路径平均
  bonus≈3.0bp）成功，balance=20e18（≈3.33bp）revert：边界是
  `bonus_s <= 3e6`（s 为 1e-10 单位），正好 3bp 允许。实现已读取
  `minSlippageInBps()` 并在超界时返回 None / `simulate_swap` Err。
- `maxBadPenaltyIn1M=1e7`：固定当前配置把 buy 的 stage1Out 设成
  100/300/500/1000/2000 WETH（base balance=0）调用 adjuster 都成功，输出与
  公式一直吻合；没有观察到对单笔输出的 cap。它更像参数设置的上界，不是 quote
  中的 clamping 常量。
- `quoteEngine` / adjuster 没有已验证源码；升级后必须重跑对拍。
- 同块没有 snapshot 里的 laneFill 字段，但存在 vault 余额变化 **和** quoteEngine
  的 per-block `used[tokenIn]` 状态（见 §10）；初版 trace 读状态集合漏了后者。

## 9. 验收测试发现并修复的 bug

- Titan `stateOverride` 的账户 key 是 **共享 PrioUpdateRegistry `0xDa7…B81`**，不是
  quoteEngine。初版 `apply_titan_snapshot` 错误地按 `venue.accounts[quote_engine]`
  查 `state_diff`，单测 fixture 也跟着错了，所以单测通过但真实 WS 流永远
  `lanes_applied=0`。第一次 live smoke（60s）暴露后改为
  `venue.accounts[pool.oracle]`，更新 fixture；修复后 60s live 流即
  `lanes_applied=52, quotes_checked=32, mismatches=0`。
- 这条 bug 说明仅靠人工构造的 snapshot fixture 不够；long-live Titan WS
  测试是必需的接入验收，而不是可选项。

- 第二次 300s live（已修正 registry key 后）在 block 26705334 出现 72/192 个
  mismatch，且只影响每个池的一个方向。原因是把 adjuster 参数当成了 init 常量：
  `badPenaltyIn1M` 在 block 26705333 从 init 时的 1.5e6 变为 1.4e6，block
  26705335 又回 1.5e6。主网 adjuster 通过事件动态改参：
  - `BadPenaltySet(uint256,address)` topic `0xa270ea028f956a097f5a0a78db9cc82622dabe49f0084ae15b39333027a195e1`
    （10k 块 177 次；data[0..32] 是新值）
  - `CurveSet(address,int256,int256,address)` topic `0xab01596ba8cef4e7023eddd0c19e63e2cf9f488ba6fddeffdea1de720a9c5253`
    （10k 块 108 次；topic1=base，data=A,B；B 始终0）
  - 这两个事件必须加入 `sync_events()`、StateSpace query address + `resolve_kipseli_targets`，
    `BadPenaltySet` 广播到该 adjuster 的所有池，`CurveSet` 只路由匹配 base 的池。
  - 修复后 live 测试每次采样前补拉 adjuster 日志并 `sync`，动态参数与链上一致。
- 第一版的 trace 只列了 quote 的读状态集合，漏了这些**参数有事件**的路径；
  trace 枚举不是完整的状态依赖证明，事件日志扫描+长测才是。

## 10. 第二次长测的剩余 bug：同块累计输入 used

- 修完 registry key 后，300s live 在 block 26705386 又有 8/192 个 mismatch，
  全是 WBTC sell。该 block 有一笔 WBTC→USDC 真实 `Swapped`：
  `amountIn=2,585,727`、`amountOut=1,286,435,063`。
- 对比 block 26705386 的 quote 在 used=0/非0 两份 AVM trace，只有两个额外
  SLOAD 的差异：一个是 WBTC 的 used 槽（值恰好 2,585,727），另一个是 USDC
  方向（该 block 为 0）；前者只在 WBTC sell 路径被读取，后者只在 USDC→WBTC
  buy 被读取。槽的地址随 block.number 变化（block 26705255 与 26705386 不同），
  即 `mapping(block.number => mapping(tokenIn => uint256))` 的累计输入。
- 反推真实整数公式（block 26705386：q=1669403253281, WBTC spread=14）：
  令 `Stage0(x;tokenIn)` 是原 stage1 函数（含 tier 整数 `k` 与 buy 的 spread），
  先分别 floor：
  `stage1 = Stage0(used+amount) - Stage0(used)`。
  不是单纯的 F 差：直接 `raw0*(100000 - ΔF/amount)/100000` 会差 1–2 wei。
  28 个 sell 网格点（amount∈{1,5,10,20,30}m × 6 used）和 8 个 buy 网格点
  全部逐位一致。
- 其它验证：
  - 同一 block 内 `used` = 先前 `Swapped.amountIn` 之和（block 26705386 的第一笔
    是 2,585,727；block 26705386 之后查同一槽仍是 2,585,727，因为槽按 block 哈希）。
  - 重建 WBTC/USDC 的 block 26705386 真实状态：local quote 0.01/0.1/1 WBTC
    = 497,510,308 / 4,974,825,691 / 49,736,077,226，与 `wrapper.quote` 完全一致；
    `used`=2,585,727 时必须用上述差分公式，1m 时 used 影响可能因整数 floor 为 0。
  - 长测采样前补拉 wrapper `Swapped` 日志并 `sync`；`Swapped.amountIn` 推进
    tokenIn 的 block_used；`simulate_swap_mut` 也必须推进；新 block 令
    `used_block != lane_block` 自动视为 0。
- 仍不知道 used 映射槽的 Solidity 命名与 keccak 键 derivation；实现不依赖该键，
  而是按事件/block 在本地重建语义，已用真实 quote 对拍。

修复后最终 300s live（v3）结果：`snapshots=67, kipseli_snapshots=48,
lanes_applied=192, swapped_logs=2, adjuster_logs=0, samples=32,
quotes_checked=192, quote_mismatches=0, pair_dirs=8`；其中 2 条真实 Swapped
确实进入了 used 计算。该 300s 区间没有 adjuster 事件；adjuster 动态参数的
链路由两轮早期 live 暴露、真实主网日志样本和 22 个单测覆盖。

**2026-12-26 更新**：以上关于 wrapper `Swapped` 的记账描述是当时的研究记录。
后来发现 `Swapped` 只覆盖 wrapper 入口，绕过 wrapper 的 direct
propAMM/quoteWrapper swap 只发 quoteWrapper 事件（topic0 `0xa441699e…c5b0`）。
最终设计：**vault 余额改用 ERC20 `Transfer` 账本**（token 合约，覆盖全部 swap 结算
与非 swap 直接转账）；quoteWrapper swap 事件只推进同块 `used[tokenIn]`；wrapper
`Swapped` 不订阅。live 测试也改拉 quoteWrapper 事件（used），余额仍由采样时的
`balanceOf` 对齐。详见
[`../reports/2026-12-26_kipseli_vault_balance_quote_wrapper_sync_gap.md`](../reports/2026-12-26_kipseli_vault_balance_quote_wrapper_sync_gap.md)。


## 11. 2026-12-28 review hardening（第三方 review 复核后）

- 第三方 review 的 P1.1（vault 只有 Swapped 增量）已于 v1.30.1 `613f6bc` 修复：
  ERC20 Transfer + `vault_snapshot_block` 锚点。
- 本轮修复仍成立的项：freshness 默认路径去掉墙钟（保留显式 `lane_is_fresh_at`）；
  lane `numSlots >= 2`、q25=0 记 inactive；负/非零 B 的 CurveSet fail-closed；
  init_batch 单池容错；`quote_exact_out` 边界说明；删除 dead constant。
- 未改项：`calculate_price` 仍是 P/1/P 参考价（文档已明确不是可执行 bid/ask）；
  tier 配置仍严格递增（当前主网参数；放宽需要协议证据）；codehash CI / nightly
  尚未做。
