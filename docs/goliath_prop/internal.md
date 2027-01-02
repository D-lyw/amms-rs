# GoliathAMM 逆向 / 对拍记录（内部）

> 面向维护者。只记录**可复现的链上事实**、推导过程与已确认/未确认边界；
> 面向使用者的机制摘要见 [`protocol.md`](protocol.md)。

## 1. 调研方法与来源

- 链：Ethereum 主网（chainId 1）。
- 起始调研快照：block **26,693,492**（timestamp `1798033775`，hash
  `0xd4cda57196fe2e04f4621d572219ff722b8323642835bfc140fad1e5e5593860`）；
  早期报告的个别样本使用 block **26,693,489**（timestamp `1798033739`）。
- 复核 head：block **26,705,743**（2026-12-25）；与锚点的 codehash 一致。
- 来源：
  1. `GoliathAMM` 地址在 Sourcify 有 verified source（`Main_PropAmmV2.sol`），
     直接读接口/事件/校验顺序；
  2. Vault / PriceEngine / Updater 没有 verified source（Sourcify `match:null`）；
     用 `eth_getCode` + `cast disassemble` + `debug_traceCall` 的 structLogs
     与 `eth_call` state override 做行为标定；
  3. 本地 Python 整数模型逐 wei 对比链上 `quote`；必要时用 state override
     只改 slot0（活跃块 / 价格边界）以覆盖 out-of-sample 状态。

### 1.1 GoliathAMM 已验证源码要点（非猜测）

`contracts/propamm/Main_PropAmmV2.sol`：

- `quote` 先 `require(vault!=0,"invalid pair")`，再 `require(vault.isActive(),
  "inactive pair")`，随后 `vault.quote(tokenIn,tokenOut,msg.sender,amountIn)`；
- `swap` 先 `block.timestamp <= deadline`、vault 存在/active、recipient==0
  时取 msg.sender，再 `IERC20(tokenIn).safeTransfer(vault, amountIn)`（从
  GoliathAMM 自身余额）、记 `balanceBefore`、调 `vault.swap(...)`、用
  `balanceAfter-balanceBefore` 得 `amountOut`、`require(amountOut>=
  minAmountOut)`、发 `Swapped`；
- `addPair` 为 owner-only、`tokenA!=tokenB`、排序后写 `getVault`；vault==0
  删除时把 `pairs[last]` 搬到删除位置再 pop；否则若旧 vault==0 才 push；
- `isActive(tokenIn,tokenOut)` 排序取 vault，vault==0 返回 false，否则
  `vault.isActive()`；
- `OWNER` 初值 `0x48165E588eC68E724315D3E0Fe7b0f3b9B6c7a6d`；`setPendingOwner`
  / `acceptOwnership` 两段转移；
- event 只有 `Swapped`（定义在已验证的 `IPropAMM.sol`）；没有 addPair/update 事件。

Sourcify 查询（可复现）：

```bash
curl -s 'https://sourcify.dev/server/v2/contract/1/0x4367985A63063fc970b009c6E599e9225181f551?fields=compilation,sources'
```

## 2. 地址与版本指纹

分析块与 head 的 `keccak256(runtime)` 完全一致：

- router `0xe3dfb475…5b3b7c`（len 8562）
- Updater `0x0c9a87f7…a831d2`（len 936）
- 4 vault 均为 len 4579；4 engine：WETH 系 len 4622 / 4582，WBTC 系 4630 / 4630。

完整表见 [`protocol.md`](protocol.md) §1.1。复核命令：

```bash
cast code 0x4367... --rpc-url "$ETHEREUM_PROVIDER" | cast keccak
```

**WBTC/USDT 地址勘误**：早期调研把 engine 写成
`0x1ed30d91ba249d922146ef725f723480c480dd940`（多一位）。链上
`0x17167ac4…4285` 的 slot1 解码为
`0x1ed30d91ba249d922146ef725f723480c480dd94`；后者 len=4630，
codehash=`0x115a1add1fbd34376487f95435b3cb697b20b19ebd97e066b1a80a62da9b3727`。

## 3. 状态与 slot0 实测

`PriceEngine.isActive()` 直接读 `expiry > block.timestamp`：

- expiry == ts → 0；expiry == ts+1 → 1；expiry == ts-1 → 0
  （对 slot0 用 state override 实测）。
- 在 block 26,693,492 用 `eth_call` 读 4 个 engine slot0：
  - USDC/WETH：`0x…6b2bd1700000246139ca800000000000000000000000000000059be8c6e`
    → price `1505660014`，fee `40000000000000`，expiry `1798033776`（active，
    因为 ts=1798033775）；
  - WETH/USDT：`…6b2bd14c00003691d6afc00000000000000000000000000059e18cc1`
    → price `1507953857`，fee `60000000000000`，expiry `1798033740`（inactive）；
  - WBTC/USDC：`…6b2bd14c00005af3107a4000000000000000001966346f2e523d5ea5`
    → price `468533235378135326373`，fee `1e14`，expiry `1798033740`
    （在 block 26,693,489 为 active，因为 ts=1798033739）；
  - WBTC/USDT：price `468980723462676652348`，fee `8e13`，expiry `1798033740`。
- vault 余额（block 26,693,492，直接 `balanceOf(vault)`）：
  - USDC/WETH：USDC `49678994248`，WETH `116351530810056347640`
  - WBTC/USDC：USDC `16414895026`，WBTC `38283975`
  - WBTC/USDT：USDT `18995914949`，WBTC `36596754`
  - WETH/USDT：USDT `28450677985`，WETH `46386104430967290539`

### 3.1 slot0 打包 / 解包

```text
price = word & ((1<<128)-1)
fee   = (word >> 128) & ((1<<64)-1)
expiry= (word >> 192) & ((1<<64)-1)
```

实测与 `updatePrice` tx 的 packed 入参、`isActive` 边界一致（见报告样本 tx
`0xf962a8cb…`），也可由 state override 逐字段改写后在 quote 结果中看到对应
变化。

### 3.2 Vault/PriceEngine ABI

从 selector / verified 接口对齐（Vault/PE ABI 无源码验证，但 selector 与
`openchain/4byte`、反汇编入口一致）：

| 目标 | selector | 签名/用途 |
|---|---|---|
| Vault | `0x22f3e2d4` | `isActive() → bool`，转发 PE |
| Vault | `0x08bb9367` | `quote(address tokenIn,address tokenOut,address sender,uint256 amountIn)` |
| Vault | `0x7c6c84af` | `swap(address,address,address,uint256,uint256,address)`，仅 router |
| PE | `0x22f3e2d4` | `isActive()` |
| PE | `0x8d6cc56d` | `updatePrice(uint256)`，Updater 或 owner |
| PE | `0xe61cfa2f` | owner-only mapping setter，值 < 1e17，未进 quote 路径 |
| PE | `0xac8b0bb9` | 报价主体 6 参，quote=(0,1,0)、swap=(1,1,1)；未探明 flag 语义 |

Vault slot0=owner、slot1=priceEngine；Vault 自身没有余额 storage。

## 4. 精确公式与“ceil diff”修正

初始调研的公式与 120 组随机对拍都使用

```text
diff = abs(bal_base - Y) // 2
```

该式只在 `abs(...)` 为偶数时正确。用 `debug_traceCall`（无 custom tracer，
默认 structLogs）在 WBTC/USDC 的 state override 状态下跟踪，发现：

- state：`bal_base=38283975`（WBTC），`bal_quote=16414895026`（USDC），
  `p=99977560639070120653`，`B=1e14`，`cap=1e8`，`amount=1e6` USDC；
  `Y=164185792`，`diff_floor=62950908`，`diff_ceil=62950909`。
- `diff_floor` 得 `skew=124366040903114`，`p_adj=99989995999002434795`，
  `p_final=99999999999802415028`，按公式 `out=10000`；
- 链上真实结果 `out=9999`。
- structLogs 在 PE 的 guard 前显示 `p_final=0x56c1719fc11426660 =
  100022443019520337504`（另一个 state，p=1e20、odd diff），对应
  `diff_ceil` 的预测；按 `diff_floor` 的预测是
  `100022443019322672278`，不一致。
- 在 `p=99977560639070120653` 的 guard 处，栈上的比较值是
  `0x56bc75e2d63100001 = 1e20+1`；`diff_ceil` 算出的
  `p_adj=99989995999200000001`、`p_final=100000000000000000001`，逐位相符。
  这说明 guard 比较的对象是 `p_final`，也说明 skew 使用的是 ceil。

**结论**：`diff = (abs(bal_base - Y) + 1) / 2`，其余顺序不变。偶数差时两种
写法完全一致，所以初始 USDC/WETH 样本 `block 26,693,492` 仍对拍。

复现要点：用 `eth_call` 的第三参 stateDiff 覆盖 engine slot0；`debug_traceCall`
的 options 传 `{stateOverrides: ...}`，不要 custom tracer（部分 RPC 禁用）。
在 structLogs 里搜索 `PUSH9 0x056bc75e2d63100000` / `0x878678326eac900000`
（1e20 / 2.5e21）附近的 `GT/LT`，其栈顶就是 `p_final` 与被比较常量。

## 5. 价格护栏语义（与初始报告的差异）

初始报告把 `[5e8,5e9]` / `[1e20,2.5e21]` 描述成“price 超出即 revert”。精确
实测是：

1. 护栏常量确实在 engine 字节码里（WETH engine 中 `PUSH4 0x1dcd6500`、
   `PUSH5 0x012a05f200`；WBTC engine 中 `PUSH9 0x056bc75e2d63100000`、
   `0x878678326eac900000`）。
2. 被比较的是**最终有效价 `p_final`**（经过 skew/规模冲击/费用），不是
   slot0 的 `p`。比对边界时用 `p` 扫，会看到阈值随 amount、余额变化。
3. 比较是**严格区间** `price_min < p_final < price_max`：
   - USDC/WETH amount=1e8，`p=499987077` → `p_final=5e8` → quote revert（空）；
     `p=499987078` → `p_final=5e8+1` → 成功。
   - 上界 `p_final=5e9` revert；`5e9-1` 成功。
   - WBTC/USDC：`p_final=1e20` revert，`1e20+1` 成功；`2.5e21` revert，
     `2.5e21-1` 成功。
4. 护栏越界发生在 `out > balance` 判断之前：WETH amount=1.5e14 时
   `p_final≈7.4e9`（越界）→ 空 revert；amount=1e14 `p_final≈3.2e9` 在区间
   但 `out>bal` → 返回 0。B_adj>=1e18 的更大额则是 Solidity arithmetic
   panic（数据 `0x4e487b71…11`），不是护栏。
5. 对照：`eth_call` state override 把 `p=1e9` 设到 USDC/WETH 时仍可 quote；
   只有 `p_final` 越界才 revert。

这些差异必须在本地模型里体现；否则大额/边界报价要么误报为 0 要么漏掉 revert。

## 6. 其它边界实测

| 条件 | 链上（vault.quote / router.quote） | 本地 |
|---|---|---|
| inactive (`expiry<=ts`) | vault.quote 返回 0；router.quote revert `"inactive pair"` | 无 Titan 快照 / 过期 → `quote_is_fresh` 拒绝（`Err`）；`is_active_at` 是原始判定 |
| Titan 目标块 | `stateOverride` 给 N+1 的 slot0；`expiry > block_time(slot)` 时该块 active | `quote_block == processed_head+1` + `expiry > block_time(slot)`；否则 stale |
| 无 Titan 快照 | 链上 latest slot0 已是过去块；是过期值 | `quote_slot=None` → `simulate_swap` `Err`（不用链上旧价充数） |
| `price==0` | vault.quote 0（即便 expiry 仍 >ts） | `quote_exact_in Ok(0)`；`simulate_swap Err`（零输出） |
| `amount==0` | vault.quote 0；swap revert `insufficient output` | `quote_exact_in Ok(0)`；`simulate_swap Err` |
| `out > bal_out` | vault.quote 0（无 partial fill）；swap revert `insufficient output` | `quote_exact_in Ok(0)`；`simulate_swap Err` |
| `p_final` 越护栏 | revert 空 data | `Err` |
| `B_adj >= 1e18` / 下溢 | panic `0x4e487b71…11` | checked → `Err` |
| `p` 远低于 guard | 有时先 arithmetic panic（如 p=1） | checked → `Err` |
| priceEngine 替换 | owner `setPriceEngine`（无事件） | `init_batch` / maintenance 读 slot1 刷新 |
| pair 删除 | `addPair(...,vault=0)` 后 `getVault=0`、vault 不再 active | maintenance `getVault` 标 `pair_listed=false` |

注：`Vault.quote` 的 inactive 早退是普通 return 0；router 的 require 是额外
一层。本地 `simulate_swap` 的报价身份来自 Titan stateOverride，必须过
`quote_is_fresh`（`quote_block == processed_head+1` 且
`expiry > block_time(quote_slot)`）；**不是**用链上旧 slot0 或最后快照。

### 6.1 逐位样本

`block 26,693,492`（state override 不必要，USDC/WETH active）：

| 输入 | 链上 quote | 本地模型 |
|---|---:|---:|
| `1e6` USDC → WETH | `664208136118064` | 同 |
| `1e18` WETH → USDC | `1505419675` | 同 |

`block 26,693,489` 的 WBTC/USDC（当时 active）：

| 输入 | 链上 quote | 本地模型 |
|---|---:|---:|
| `1e6` USDC → WBTC | `2134` | 同 |
| `1e8` WBTC → USDC | `0` | 同（out > USDC 库存） |

另外在 `block 26,693,492` 对 WBTC/USDC 用 state override 把 expiry 设为
`ts+1`（原值已过期）并对多个 amount 对拍：`1e6`→`2134`，
`1e8`→`213412`，`1e12`→`0`；反向 `1e6` WBTC→USDC→`468479673`，`1e8`→`0`。
更多随机/边界组合由 `src/propamms/goliath_prop` 单测固化。

2026-12-25 复测（同一 Python 整数模型，state override 仅改 expiry=ts+1 让
WETH/USDT、WBTC/USDC、WBTC/USDT 的过期 slot0 可报价）：4 个 pair × 两个方向
× amount `{1e6, 1e8, 1e12}` = **24/24** 与链上 `quote` 一致（包括 0 与
revert 边界）。其中 WETH/USDT `1e6 quote→base` 得 `663166408488136`、
`1e12→1507`；WBTC/USDT `1e6→2132`、反向 `1e6→468945525`。这覆盖了
`cap=None`（WETH/USDT）与两个 WBTC pair 的 cap=1e8 路径。

### 6.2 Titan v2 venue 复核（2026-12-25，修正原始调研）

**早期调研的"Goliath 不需要 Titan 流"结论已作废。** 2026-12-25 直接调
`titan_getPammVenues`（JSON-RPC `https://eu.data.titanbuilder.xyz/data`）：
返回 `venues[]` 里有 `maker="Goliath"`、`quoteAddress=0x4367985a…`，
`pricedAddresses` 也是该 router，`assetPairs` 是 4 个当前 pair，
`pairSequences` 是 4 个 U256，`slot=15946782`、`blockNumber=26706033`。

- 该帧 `stateOverride` 包含四个 PriceEngine 的 `stateDiff[slot0]`：
  - USDC/WETH：`1580843491 / 4e13 / 1798185408`
  - WETH/USDT：`1581437449 / 6e13 / 1798185408`
  - WBTC/USDC：`500212555340219440961 / 1e14 / 1798185408`
  - WBTC/USDT：`500400496238083218513 / 8e13 / 1798185408`
  （均为 price / fee / expiry；由 slot0 解包）。
- `slot=15946782` → `block_time = 1606824023 + 12*15946782 = 1798185407`；
  实测 block **26706033** 的 timestamp 正是 `1798185407`，四个 expiry 都是
  `+1`。这说明 `venue.blockNumber` 是目标块，stateOverride 是目标块 prestate。
- `stateOverride` 还包含 owner EOA 的 balance/nonce（与报价无关），**不包含**
  vault 地址/余额；vault 余额仍由链上 `Swapped` 事件 + init/maintenance
  `balanceOf` 维护。
- 因此 Titan 是**价格主源**：本地 `quote_block == processed_head+1` +
  `expiry > block_time(quote_slot)` 才能报价；`updatePrice` 无事件、链上
  canonical slot0 是旧块值。之前的"最后 slot0 快照"设计是错的（本分支先期
  版本已删除）。
- 注意 Titan venue 列表/字段会变（maker opt-in、节流，assetPairs 会随做市商
  启停）；本记录的 `assetPairs` 顺序只对该帧有效，代码必须按 token 对匹配后
  取 `pairSequences` 位置，不能按地址排序猜。

### 6.3 mainnet fork 真实 swap 对拍（2026-12-25）

- fork：anvil fork block **26,693,489**（timestamp `1798033739`，slot
  `15934143`）；该块四个 pair 的 `expiry` 都为 `ts+1`，全部 active。
- 测试：`tests/goliath_prop/fork_swap.rs`（需要 `GOLIATH_FORK_RPC_URL`）。
  `discover → init_batch` 取 4 池，显式补 `quote_slot/quote_block/
  pair_sequence/observe_target_block` 后：
  - 本地 `simulate_swap` == fork block 上 `GoliathAMM.quote` ==
    fork `GoliathAMM.swap(...)` 返回值；
  - `swap` 用 `eth_call` 在 fork 状态执行，**唯一** stateOverride 是给
    `GoliathAMM` 的 tokenIn 余额映射槽充值（push-payment 需要 router 持有
    tokenIn）；不改 slot0/expiry/余额。
- 4 对 × 双向共 **8/8** 逐 wei 一致：
  - USDC→WETH `1e6 → 663845093999077`；WETH→USDC `1e17 → 150625380`
  - WETH→USDT `1e17 → 150773527`；USDT→WETH `1e6 → 663166408488136`
  - WBTC→USDC `1e7 → 4684566683`；USDC→WBTC `1e6 → 2134`
  - WBTC→USDT `1e7 → 4689236279`；USDT→WBTC `1e6 → 2132`
- 余额槽来自 fork block 上 `debug_traceCall(balanceOf(router))` 的 SLOAD 键
  （USDC `0xc344a2…60e9`, WETH `0x7c4acf…8cd2`, USDT `0x3e3418…0284`,
  WBTC `0x2bc492…7e6`）；测试里通过 AccountOverride 临时充值。

### 6.4 300 秒 Titan v2 WS live drift（2026-12-25）

- `GOLIATH_LIVE_VERIFY_SECS=300`, sample=20s, per-combo=3；公共
  `pamm_quote_stream_v2` + `ETHEREUM_PROVIDER`。
- 每轮对已上链的 Titan target block 用 **同一份 stateOverride** 调
  `GoliathAMM.quote`，与本地 `simulate_swap` 比较；同时按 `Swapped` 日志 +
  目标块 `balanceOf` 对 ledger 做 `rebase`，维护 vault 库存。
- 最终（在 zero-output `simulate_swap=Err` 修正之后重跑）：
  `snapshots=50`, `goliath_snapshots=50`, `quotes_applied=200`,
  `sequence_drops=0`, `stale_rejected=0`, `malformed_rejected=0`,
  `swapped_logs_applied=2`, `samples=28`, `sample_skips=0`,
  `quotes_checked=168`, `quote_mismatches=0`, `both_reverted=0`,
  `pair_dirs=8`（4 对 × 双向全部覆盖）；实际耗时 395.11s（请求 300s，
  采样超出部分由最后几轮 RPC 采样延迟造成）。
- 说明：采样允许同一 block 内多次 Titan 更新（同一 `blockNumber` 不同
  `pairSequences`）——初版按 blockNumber 去重导致 300s 只有 4 个 sample，
  已去掉该限制并重跑；现在每轮同时校验 view `quote_exact_in` 与链上 `quote`、
  正输出时 `simulate_swap` 等于链上 `quote`，view=0 时 `simulate_swap` 必须 Err。

### 6.5 大额 swap / 容量边界实测（2026-12-25，fork block 26,693,489）

- USDC/WETH 状态：`p=1506515010`, `B=4e13`, `cap=5e19`,
  `bal_base(WETH)=124169264400410973472`, `bal_quote(USDC)=37913558726`。
- 用 `eth_call swap`（router 补 tokenIn 余额）加 `quote` 二分：
  - 最大非零输入 = **187,231,702,116** USDC raw（187,231.702116 USDC），
    `quote`/`swap` 返回 `124169264400170725317` WETH（< vault WETH 余额
    `124169264400410973472`）。
  - 输入 +1 wei → `quote` 返回 0；`swap` revert
    **`"insufficient output"`**；没有 partial fill。
  - `amount=0`、极小金额取整为 `out=0` 时 `quote` 也返回 0，但 `swap` 同样
    revert `"insufficient output"`（`eth_call` 实测）。
  - 1e15 USDC raw 时 `quote`/`swap` 都是 arithmetic panic（`B_adj >= 1e18`）。
- **`cap=5e19`（50 WETH）不是最大可成交量**：上面的成功样本输出 124.169 WETH
  > cap；它只把冲击分母 `min(bal_base+Y, cap)` 截断，对大额没有 `amount<=cap`
  或 `out<=cap` 的限制。
- 因此本地：`quote_exact_in` 在 view 语义下 `out>balance → Ok(0)`；
  `simulate_swap`（可执行 swap 语义）对 `out==0` 一律 `Err`
  `"insufficient output (swap reverts; quote=0)"`。此前版本返回 Ok(0) 只对拍
  quote、不对拍 swap，已在 2026-12-25 修正并加入 fork 边界测试。

### 6.6 Review 修复与字段水位验证（2026-12-28）

- `init_batch` per-pool 错误隔离：单池失败 warn+skip，健康池继续（helper 单测）。
- `simulate_swap_mut` 不再用合成块写 `entries`：ledger 新增 sim overlay，
  `current()` 叠加；真实 `Swapped`、成功 anchor/rebase 清空。新增覆盖：
  同块真实 Swapped 不再双计。
- `apply_snapshot` 字段级合并：`chain_snapshot_block` 保护 vault/engine/cap/guard/
  pair_listed；`quote_block > snap.block` 且同 vault/engine 且 quote fresh 时保留
  Titan 报价（即使 `last_synced_block > snap.block`）；旧快照不回卷；vault 变化清
  quote。对应单测 `maintenance_snapshot_preserves_newer_titan_quote`、
  `snapshot_older_than_chain_metadata_never_rolls_it_back`、
  `vault_change_invalidates_newer_titan_quote`。
- Goliath 加入通用 maintenance 的字段级 merge 路径：coverage batch 绕过
  `last_synced_block` 前置 gate，锁外 `fetch_snapshot_at` → 写锁内对 current
  existing `apply_snapshot`；pending Resync 同上。未新增 300s 专用 timer；
  `StateSpaceBuilder` 默认 maintenance 仍是 None，消费方需用 360s（见
  implementation §8.4）。

## 7. 尚未确认 / 不应写死的点

- PriceEngine 的 `0xe61cfa2f(address,uint256)` mapping（owner-only，值
  `<1e17`）用途；不在 quote 路径（quote 代码只读 slot0、balances、常量）。
- `0xac8b0bb9` 的 `flags` 其它组合；已知只有 `(0,1,0)` quote、`(1,1,1)`
  swap，后者对 balance 的修正已由 pre-swap balance 规避。
- `0x276bf434613bd8cb5c8b3282ec6445c9370e33fa` 出现在引擎代码中的角色；
  当前是 EOA/无代码，未用于定价。
- `cap`/护栏常量以外的每个 engine 编译期值；目前四个 engine 的 cap/guard
  已由字节码常量和实测边界确认（见 protocol §5.3）。
- `priceEngine` owner/Updater 的更新频率；这是 Titan 报价节奏的一部分，
  不是本地公式的一部分。
- 本轮没有在主网 fork 上发真实 `swap` 交易（只读 eth_call 对拍）；
  `Swapped` 事件形状由已验证源码 + 合成日志路由测试覆盖。
