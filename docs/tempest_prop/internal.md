> **历史记录：** 本文按时间顺序保留探索过程。早期出现的 "0.999 base haircut"、
> "quote caller 无关"、"quote 侧折扣" 及 laneFill 未闭合等表述，均已由文末
> 2026-12-24 更正推翻；以 `protocol.md` 和 `implementation.md` 为准。

# Tempest propAMM 调研记录（草稿，待整理）

## 早期确认（部分已被后文更正）

- venue `0x00000003f1ec2379e79f58e12ec6c4f51ee92149`，vault
  `0xC9d748e601d9984A43Da0b80E5b91dc28d31d9fB`，oracle/PrioUpdateRegistry
  `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`。
- `getPairs()` 返回 14 对；`laneFor(token0,token1)==laneFor(token1,token0)` =
  `keccak256(abi.encodePacked(sorted token0, sorted token1))`（每 pair 一条 lane）。
- registry：`getState` 以 msg.sender 为 target（from=venue 才能读）。
  `base=keccak(abi.encode(keccak("PrioUpdateRegistry.lane"),venue,laneIndex))`；
  stateDiff 实测都是 base、base+1，两个 uint256 slot。slot0 高32位更新
  timestamp，次8位 numSlots=2，低216位为 payload。
- freshness：must `T-3 <= updateTimestamp <= T+12`。仅 stateOverride 不
  override block timestamp 时 isActive=false；stateOverride + blockOverrides
  number/time 后 isActive=true。
- 当前快照 `assetPairs` 只有 3-4 个（不是 getPairs 的14个）；按 pair 合并更新。
- quote from 任意 sender 相同（quote/isActive 不查 taker）。openTakerAccess=true。
- `vault()`/`oracle()` 可用，`venue()` 返回 0。

## lane payload（debug_traceCall 解出）

`data0 = slots[0] 的低216位`：
- low 8 bits 0x82（2,8 两 nibble；含义待定）
- bits 8..47：40-bit mantissa
- bits 48..55：exponent e
- bits 56..199：3×48-bit band
- bits 200..215：0
`slots[1]`：5×48-bit band（低240位，高效16位为0）

每个 48-bit band v：
- low24 = size mantissa
- `(v>>24)&0xff` = size 的十进制 exponent
- `(v>>32)&0xffff` = spread field f
- size_raw = low24 * 10^e（base token 最小单位）
- bid price factor = (1 - f/1e6) * 0.999  (10bps base spread)

mid: `mid_raw = mantissa * 10^(e-18)`（token2 最小单位 / token1 最小单位）

USDC/WETH (token1=USDC, token2=WETH):
mantissa=646884650000, e=15 -> mid=646884650 raw WETH per USDC raw
=0.00064688465 WETH/USDC
band f: [356,366,378,398,429,450,462,474]
band low24/e:
  (4600511,1) -> 46005110 raw =46.00511 USDC
  (2167929,2) ->216792900 =216.7929
  (5210202,2) ->521020200=521.0202
  (8586383,2)->858638300=858.6383
  (12391699,2)->1239169900=1239.1699
  (5596422,3)->5596422000=5596.422
  (10237744,3)->10237744000=10237.744
  (3937048,4)->39370480000=39370.48

- quote USDC→WETH 在 x=1..1000 扫描的 marginal price cluster 与上述 f 前5个及边界吻合；
  整数公式在 3/5 个 band 上逐位相同，2个 band 差1wei，说明还有取整顺序需要照 trace 确认。
- 公式：p = mid_raw * (1 - f/1e6) * 0.999（再 floor）；例 f=356：
  mid 0.00064688465 -> 646007704705535 wei per 1e6 USDC raw，正好等于 quote(1e6)。
- size 是 **cumulative**：前3个 band 断点 46.005/216.793/521.020 与 quote 逐 USDC 扫描吻合。
- 全部8个 band 最大累计约 58086 USDC；10000 USDC quote 成功、100000 revert，量级相符。
- 方向：token0(USDC)→token1(WETH) 走 bid（`1-f/1e6`）侧；反向应为对应 ask
  (`1+f/1e6` 及 base 10bp) 但还需用 quoteExactOut 精确确认。
- 同块 laneFill 返回三 word，第二 word 等于上一次更新时间；尚未解释。

## 追加确认（继续逆向）

- `mid_raw = mantissa * 10^(e - 18)` (token2 最小单位 / token1 最小单位)。
  16进制 trace 中 midScaled = mantissa*10^e，后续用 midScaled*...
- band 数字：
  48-bit: `[f:16][e:8][lo:24]`，`size_raw = lo*10^e` 是 **cumulative upper bound**
  （不是每档 width！）例如 USDC/WETH: 46005110, 216792900, 521020200,
  858638300, 1239169900, 5596422000, 10237744000, 39370480000 raw units。
- USDC→WETH (direction token0->token1) exact-in:
  bandprice = midScaled * (1e6 - f) / 1e6 (floor)
  out0 = sum over bands( take_i * bandprice_i / 1e18 ) (take from cumulative bands)
  out = out0 * 999 / 1000 (floor)
  对 1..1000 USDC 逐点模拟 vs 已存 1000 个 quote：**1000/1000 完全一致**。
- reverse (WETH→USDC) with small amounts:
  bandprice = midScaled*(1e6+f)//1e6
  out0 = amountIn*1e18//bandprice
  out = out0*999//1000
  已对 1e14/1e15/1e16 WETH wei 三个点（154377/1543774/15437751）逐位一致。
  （大额会被 vault USDC 26.38 限制；换 band 尚未测）
- quoteExactOut 对 USDC→WETH：正好等于“使 quoteExactIn 达到目标的最小输入”，
  用二分求出的 1548/154797/15479692/1548048577 与实测四次完全一致。
- 0.999 是作用在 out 上的 10bps base haircut；两边方向一样。
- data0 low8=0x82：高 nibble=8 与 8 个 band 数相同，低 nibble=2 含义待定。
- laneFill 三 word = (0, 3095066, 1798094015)，第三 word=lane updateTimestamp，
  仍未解释。

## ask 跨 band 实测（stateOverride USDC balance）

USDC balanceOf(vault) 的 storage slot = 0x330ace67c5799a5631ff194eef0a4d34fcd6cec697df2347f18686e5594d5ee1
（block26698504 原值 0x192923f=26.382911 USDC）。
把该 slot override 成 1e12 后：
0.03 WETH -> 46313251 USDC raw（跨过 46.005 USDC 的第一边界；候选模型差1）
0.031/0.032/0.04/0.05/0.1/0.2 都成功，候选 cumulative band 模型均只差1-2 wei。
0.01/0.02 同 band 内完全一致。
=> ask 也用同一组 8 个累计边界，只是精确逐 band 取整仍待 trace。

## 同块 laneFill 生效与 quote-vs-swap（更正）

- 之前的零/最大 laneFill 测试无效：snapshot block26698504 的 laneFill timestamp
  1798094015 != lane updateTimestamp 1798094399，不生效。
- block26698264（4笔 WETH→USDT 同块）laneFill active。对第一笔输入
  3075794350017633917：
  quote(fill state)=4751898654；zero laneFill via stateOverride=4752031084。
  两者不同 => active laneFill 确实压低 quote（约0.0028%）。
- **但** 实际 Swapped amountOut / vault 转给 recipient 的 USDT = 4756787872。
  zero laneFill 的 quote = 4752031084 = floor(4756787872*999/1000)。
  所以 quote 比实际 swap 的 transfer 少0.1%；这个0.999 base haircut 是
  quote 侧的折扣，不是事件金额的一部分。
- 后面三笔实际/zeroFillquote 比分别约1.00098/1.000972/1.000963，递减
  与同块 fill 的微小额外成本一致。
- 因此若目标是“与链上 swap 一致”→要看实际 swap；若目标是与 quote 一致→
  公式是上面的。IPropAMM NatSpec 的 quote==swap 至少在 Tempest 这里没有
  按字面成立，需在文档/实现中明确。


## 2026-12-24 最终更正：0.1% 是 allowedTaker 档位，不是 quote-only 折扣

- 真实 tx0x49a639... 的 Tempest.swap 调用者是 `0x9e1aeed...`，allowlist=true。
  `quote` 也用 msg.sender：对其返回 out0=4756787872，与真实 amountOut/Transfer 一致。
- zero-address/普通 EOA（allowedTaker=false）的 quote=4752031084=floor(out0*999/1000)。
- 26698307 caller allowed，实际=out0；26698472 caller 非 allowed，实际=floor(out0*999/1000)。
- anvil fork(26698263+prestate lane+原时间戳)复现：非 allowed 直接 swap 得4752031084；
  impersonate allowed caller 得4756787872——和真链一致。
- 所以先前“quote 比实际少0.1%/quote 侧折扣”的文字全部作废。同 caller quote==swap。
- laneFill：block26698264 第一笔之后（state after block）的 allowed quote 对第2/3/4笔
  全部逐位等于真实 output；第一笔 prestate 没有 fill 效果。laneFill 是否每 tx 更新一次
  仍待继续，但 0.999 谜团已闭合。


## laneFill 公式闭合（2026-12-24）

- laneFill 两字段 = 本块累计 token0 消耗（bid）/ token0 输出 pre-fee（ask）。
- 32-bit 字段: low24 = mantissa, high8 = decimal exp. 例 0x0c2eeed3:
  mant=3075795, exp12 -> 3075795000000000000 (amountIn 3.075794e18 的 ceil)。
- 更新 total = decode(old)+amount0; 选最小 e 使 ceil(total/10^e) <= 0xffffff。
  block26698264 四笔连续 encode = 0x0c401547，且借该 start 的带偏移 bid 公式
  得到实际第2/3/4笔输出逐位一致。
- 带 start 的 ask：pos=start, cap=B_i−pos, cost=floor(cap*price/1e18)；
  满档时只有 pos==prev 才 credit cap−1，否则 credit cap（合成 stateOverride
  在 S=10,179,034,999 的多个点上验证，0 偏差）。
- 对非 allowed 的 ask，实际收到 out*999/1000，但 laneFill 记录 pre-fee token0
  out（block26698472：output 3,091,970，laneFill=3,095,066）。
- `TempestPropPool` 已加 lane_fill0/1、lane_fill_block；simulate_swap_mut 更新，
  Titan apply 在新块重置。10 个 tempest unit tests pass。


## openTakerAccess / blockedTaker 事件与 gate

- `OpenTakerAccessSet(bool)` topic0 = 0x69188bf428afc47cdfd11dc9c7749df09e655e0337630064679ac39aee12de6d
  在 block25744018 的数据 word=1，venue 升级同一块事件；当前 openTakerAccess()=true。
- 上游 contract/集成注释的实际行为：blockedTaker 命中时 swap revert TakerIsBlocked，
  不受 open 开关豁免；open=false 时非 allowedTaker revert TakerNotAllowed。
- 价格 tier 与 gate 独立：allowedTaker=true 拿 out0（无0.999），false 拿
  floor(out0*999/1000)。openTakerAccess 只决定“能否 swap”，不改变价格档位。
- 代码已同步 OpenTakerAccessSet 事件；simulate_swap 增加 gate：
  taker_is_blocked 拒绝；!open_taker_access && !taker_is_allowed 拒绝。
  tests 11 pass。

## 2026-12-28 review 修复

- `Swapped` 真实事件现在按顺序重放同块 laneFill：bid 取 amountIn；ask 在当前
  lane/fill 状态上用 amountIn 求 pre-fee token0 out0（amountOut 对非 allowed 是
  0.999 后值，不能直接反推）。只对 token 对完全匹配、且 `log.block==lane_block`
  的当前 lane 生效；旧块事件不改下一块 fill。新增 block26698264 四笔 bid 顺序
  replay 与 block26698472 非 allowed ask 单测。
- maintenance/Resync 的 Tempest refresh 改为字段级 merge：已有 live lane 且
  oracle/lane_index 未变时只刷新 chain metadata/余额，不清 lane_slot/block，
  不覆盖 mid/bands/lane_update_ts/pair_sequence/lane_fill；无 live lane 才用链上
  bootstrap。coverage / pending Resync 的特判 helper 锁外 fetch → 锁内对 current
  existing merge，并再次检查 `last_synced_block > target`。
