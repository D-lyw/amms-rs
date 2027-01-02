> **v3/v4 最终口径**：前部关于 `mode4` / 20-bit `lo` / 旧 capacity / 权重方向未验证 的段落是 v2 历史记录；冲突以 protocol §10/§11 与代码为准。

# TaurusFi propAMM — 机制复核与对拍记录

> 时间：2026-12-26（Asia/Shanghai）；2026-12-27 续做 F 闭式。  
> 目标：在写 `src/propamms/taurusfi_prop/` 之前，把正在运行的链上语义钉死。
> 本文只记证据和数字；可直接使用的机制结论在 [`protocol.md`](protocol.md)。
>
> **2026-12-27 更新：`F` 闭式已解。** `hi = (A>>20)` 实际是
> `buy8(8) | sell8(8) | mode4(4)`；`f(x) = x==0 ? 10000 : floor(x*10000/255)`；
> `F_buy_bps = f(buy8)`，`F_sell_bps = f(sell8)`（live `mode4==0`）。
> 公式与证据见本文 §8 与 `protocol.md` §4.3。下面 §3 的“未找到闭式”是
> 当时的中间结论，保留作过程记录。

---

## 0. 方法

### 0.1 取数

- Titan v2 `titan_getPammVenues`：`https://eu.data.titanbuilder.xyz/data`
  （`/usr`、`ap.` 同）；WS 为
  `wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`。
- 链上 RPC（支持 `eth_simulateV1` 的公共节点）：
  `https://ethereum-rpc.publicnode.com`（备用 `https://1rpc.io/eth`、`https://eth.drpc.org`）。
- Triton 只取 TaurusFi venue；筛 `maker=="TaurusFi"`。
- 完整节点 `eth_getStorageAt` / `eth_call` 只用于 `getPool/getLiquidity/getParams`
  等低频配置与余额。

### 0.2 模拟

TaurusFi 的 lane 是 **next block** 的 word：`blockNumber == head+1` 才 fresh。
我们的每一组都在抢下一个块的快照，令 `snap.blockNumber == latest + 1`，然后：

```json
{
  "blockStateCalls": [{
    "blockOverrides": {
      "number": "<snap.blockNumber>",
      "time":   "<1606824023 + 12*snap.slot>"
    },
    "stateOverrides": "<Titan snap.stateOverride>",
    "calls": [{"to": venue, "data": "0x... quote(...)"}]
  }],
  "validation": false
}
```

`parent = snap.blockNumber - 1`。若 `snap.blockNumber <= latest`（Titan 落后），
`eth_simulateV1` 会得到空的 revert（`status=0x0, returnData=0x`）；必须等下一帧，
不是 quote 语义变化。若 `snap.blockNumber > latest+1` 同理（parent 尚未上链）。

验证点：同一 snapshot 上 `quote` 的 `headerTs` 必须等于 `1606824023+12*slot`。
错误时全部调用 revert，不会给出可用的 `0x1f2a2005`。

### 0.3 二分 maxIn

`quote(x)` 对 `x == 0` revert、对 `x > 总容量` revert，两者 revert data 不同：
- 0 是 `0x1f2a2005`（参数/Amount）
- 超容量是 `0xbb55fd27`（InsufficientLiquidity）

所以二分时只看 `status==1 / status==0` 不够；0 也失败，作为下界 0“成功”处理。
我们的做法：固定 `hi=1e12`（或 `1e20`）为失败点，在 (0, hi] 中分 N=32 个
并行点逼近，`lo` 是最后成功、`hi` 是第一个失败；得到 `maxIn=lo`。
对每次测量还用 `quote(lo)` 的实际返回值算 total out。

注：二分时把 32 个 quote 放同一 block 执行没改变结果（与单次调用二分比较同值）。

### 0.4 余额缩放 / 字段扰动

- 余额：直接覆盖 token 合约的 `balanceOf(vault)` 存储槽（不改变代码）：
  - WETH mapping slot = **3**
    （`keccak256(abi.encode(vault,3))`）
  - USDC mapping slot = **9**
  - USDT mapping slot = **2**
- 字段：只改 Registry 的 TaurusFi WETH/USDC lane word 的对应位（保持 headerTs、
  numSlots、tsMs 不变），其它两 pair 不动。
- `hi` 修改即 `A = (hi<<20)|lo`，`payload = A<<176 | tsMs<<128 | up<<96 | down<<64 | mid`，
  `word = headerTs<<224 | 1<<216 | payload`。

---

## 1. 当前 lane 和 pair（live 样本）

### 1.1 block 26714402（首次 live fetch）

| pool | slot key（前 10 位） | headerTs | numSlots | hi | lo | tsMs | up | down | mid |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| WETH/USDC | 0xdf6a5fb705… | 1798286603 | 1 | 765120 | 317 | 1798286604573 | 396 | 158 | 1573377 |
| WETH/USDT | 0x4129fd74ec… | 1798286603 | 1 | 4096 | 79 | 1798286603897 | 787373 | 126 | 1574747 |
| USDC/USDT | 0x7c500e0077… | 1798286603 | 1 | 4096 | 3 | 1798286595040 | 500408 | 3 | 1000816 |

- lane slot 正确性：用 `keccak256(abi.encode(
  keccak256("PrioUpdateRegistry.lane"), venue, keccak256(abi.encodePacked(base,quote))))`
  算出的三个 slot 与 Titan `stateOverride[Registry].stateDiff` 的三个 key 完全相等。
- **必须先 `abi.encodePacked` 再 keccak**；第一遍我们误用 `abi.encode(address,address)`
  （64 字节含补零）算 keccak，三个都对不上；packed（40 字节）立刻对上。
- live `getPool`：三个 pair 都返回 base/quote = 上面表的方向（WETH/USDC、
  WETH/USDT、USDC/USDT），priceScale = 1000/1000/1。

### 1.2 WS 跨块实测（time ordering）

连接 `pamm_quote_stream_v2` 60s，发现 TaurusFi 帧：

```
nowblock=26714407 msgblock=26714408 slot=15955221
headerTs=1798286675 (== 1606824023+12*15955221)
```

随后一帧在 nowblock=26714408 时 `msgblock=26714408`，`headerTs` 仍为 1798286675。
结论：`msgblock` 是该帧 **目标（下一）块**；`headerTs` 是它的时间。
`titan.timestamp`（纳秒）是生成时刻：

```
timestamp = 1798286667068951640  // ns
```

`blockNumber - 1` 是模拟的 parent。`slot` 与目标块的 timestamp 对齐（12s）。
同一个 `blockNumber` 可能连续出现多帧（同一目标块的报价微调），
`stateDiff` 的 `tsMs` 与 `pairSequences` 会变；生产必须按序列/时间刷新并
保持 freshness gate。

### 1.3 当前 `getLiquidity` / `getParams`

block 26714416（parent→latest）：

```text
WETH/USDC: liquidity 16 words
 [4,5,5,3,3,0,0,0, 4,5,5,3,3,0,0,0]
 params 19 words
 [48,10000,10000,5,5,0,20,20,0,0,0,0,0,0,0,0,0,40000000000000000000,82500000000]

WETH/USDT: liquidity 同 WETH/USDC；params 同 WETH/USDC
USDC/USDT: liquidity [15,1,1,1,1,0,0,0, 15,1,1,1,1,0,0,0]
 params [5,10000,10000,5,5,0,19,19,0,0,0,2,8,0,0,0,0,0,0]
```

- do not hardcode `getParams` semantics；当前用 word3/4=5/5、word6/7=`Σw`、
  word17/18 为库存上限（未看到约束 quote）。
- `getLiquidity` 的两组方向数组映射未用非对称样本区分（目前相同）。

### 1.4 vault 余额（live）

block 26714416（parent block）：

| token | vault balance（raw） | 说明 |
|---|---:|---|
| WETH | 1,737,955,987,939,514,696 | 1.7379 WETH |
| USDC | 1,163,507,687 | 1,163.507687 USDC |
| USDT | 1,379,637 | 1.379637 USDT |

这些数字会变（block 267145xx 观察到 WETH 2.1726、USDC 478.08）。所以必须
随快照/余额刷新；不能用这里的常量。

---

## 2. 新鲜度 / 错误

- `headerTs` 必须 == 目标 block 的 `timestamp`；`numSlots` 必须 1。
- `quote(0)`：模拟 `theta quote(WETH,USDC,0)` 返回
  `{"status":"0x0","error":{"data":"0x1f2a2005"}}`。不是返回 0。
  （v2 调研写“quote(0) 返回 0”）。
- 非零小额可成功返回 0；例：WETH→USDC 1 wei → 0；USDC→WETH 1 wei →
  634,219,972 WETH wei（逐档 floor / 价格倒数）。
- 超容量：`0xbb55fd27`。
- 未知 pair：`0x1e4f7d8c`（报告，未重跑）。
- 0x00bfc921：仅合成 payload 时见（报告）。
- `quoteExactOut(...,0)`：在成功运行的一组里 `status=0x0` 空 revert data
  （和 quote(0) 不同，但同样失败）。

---

## 3. 成交量 / 容量实测（重点）

### 3.1 block 26714510，frozen snapshot

字段（WETH/USDC）：`hi=765120, lo=315, mid=1572764, up=393, down=157`，
`bal_WETH = 1,737,955,987,939,514,696`, `bal_USDC = 1,163,507,687`。
权重 `[4,5,5,3,3]`，Σ=20。

| direction | maxIn（raw） | quote(maxIn)（raw） | 与 bal_out 比 |
|---|---:|---:|---:|
| WETH→USDC (sell base) | 592,100,845,258,432,640 | 930,806,147 USDC | 930,806,147 / 1,163,507,687 = **0.800000** |
| USDC→WETH (buy base) | 1,994,954,990 | 1,267,665,097,603,082,015 WETH | / 1,737,955,987,939,514,696 = **0.729400** |
| WETH→USDT (sell base) | 876,613,383,320,315 | 1,379,635 USDT | /1,379,637 ≈ **0.9999985** |
| USDT→WETH (buy base) | 16,004,827 | 6,778,028,352,964,105 WETH | /1,737,955,987,939,514,696 = **0.003900** |
| USDC→USDT (sell base) | 1,378,529 | 1,379,635 USDT | ≈ **0.9999985** |
| USDT→USDC (buy base) | 6,812,048 | 4,537,678 USDC | /1,163,507,687 ≈ **0.003900** |

- `F` 是**输出** token 口径的总量；对输出 token 的 vault 余额线性。
  同一 snapshot 中 WETH/USDC `F_sell=0.8`、`F_buy=0.7294`（4 位小数）。
- USDT pair 的卖容量不是 0：vault USDT 只有 1.379637，因此 maxIn 只有
  `8.7e14` wei WETH（约 0.000875 WETH）就满了；大额当然 `0xbb55fd27`。
  报告“卖侧恒 revert”只在大额成立。

### 3.2 首档边界（确认每档 cap 分配）

同一 snapshot：

| direction | 首档顶 maxIn（最大仍只走 level0 的 input） | quote(那个 input) |
|---|---:|---:|
| WETH→USDC sell | 118,379,823,439,676,918 | 186,164,938 USDC |
| USDC→WETH buy | 398,847,244 | 253,533,019,272,710,861 WETH |
| WETH→USDT sell | 181,402,901,968,657 | 285,521 USDT |
| USDT→WETH buy | 3,200,772 | 1,355,605,644,396,896 WETH |
| USDC→USDT sell | 1,137,546 | 1,138,463 USDT |
| USDT→USDC buy | 5,609,633 | 3,736,728 USDC |

例如 USDC→WETH（block 26714510）：`total=1,267,665,097,603,082,019`，
`cap_out0=floor(total*4/20)=253,533,019,520,616,403`，
`cap_in0=ceil(cap_out0*p0/D)=398,847,245`。在 x=398,847,244 实测
quote=253,533,019,272,710,861（还差 2.48e8 wei 才到 cap_out0）；用
ceil→floor 的转换 + 逐档 clamp 能解释。**不是** `u=total/Σw; cap_i=w_i*u`：
后者会少算总容量（见 §8.3）。

### 3.3 余额 / 输入 / 价格字段缩放（WETH/USDC）

- 输出 token 余额（WETH for buy，USDC for sell）：
  - WETH 余额 ×1 / ×2 / ×10：maxIn = 1,994,742,022 / 3,989,484,043 / 19,947,420,206，
    对应 out = 1,267,665,097,603,082,015 / 2,535,330,195,206,164,035 /
    12,676,650,976,030,820,190；`out/bal` 恒 **0.7294**。
  - USDC 余额 ×1 / ×2 / ×10：out = 930,806,147 / 1,861,612,295 / 9,308,061,495，
    `out/bal` ≈ **0.8**。
- 输入 token 余额（USDC for buy；WETH for sell）×2：maxIn、out 都不变。
  → 容量只与输出 token 余额和 F 有关。
- 修改 `up=0/1000, down=0/1000, lo=0/1000, mid+=10000`：`total out` 保持
  **1,618,618,799,578,589,662**（当时的 hi=781504 基线）完全不变；
  maxIn 随价格改变。→ 容量不依赖价字段（除 hi 之外）。

### 3.4 `hi` 扰动

同一 frozen snapshot（block 26715308），
`bal_WETH=2,172,642,683,998,106,932`；只改 lane word 的 hi：

| hi | maxIn | total out | F_buy |
|---:|---:|---:|---:|
| 500000 | 1,638,588,388 | 1,039,392,260,024,694,355 | 0.4784 |
| 600000 | 1,960,894,340 | 1,243,837,936,588,916,215 | 0.5725 |
| 700000 | 2,283,200,291 | 1,448,283,613,153,138,080 | 0.6666 |
| 760000 | 2,484,598,696 | 1,576,035,002,972,226,767 | 0.7254 |
| 765120 | 2,498,299,268 | 1,584,725,573,708,219,195 | 0.7294 |
| 781504 (base) | 2,552,?（field-run out 1,618,618,799,578,589,662） | … | 0.7450 |
| 785600 | 2,565,432,069 | 1,627,309,370,314,582,090 | 0.7490 |
| 800000 | 2,619,206,815 | 1,661,419,860,453,352,368 | 0.7647 |
| 900000 | 2,941,512,767 | 1,865,865,537,017,574,230 | 0.8588 |

对比 `hi/2^20`：0.476837、0.572205、0.667572、0.724793、0.729675、0.745304、
0.749206、0.762939、0.858307。**差不是 0 到 1 个 bps 的取整，而是最多约
0.3% 的系统差**，且符号随 hi 变。

同一 snapshot 的 `F_sell`（WETH→USDC，`bal_USDC=478,081,925`）：

| hi | maxIn | total out (USDC) | F_sell |
|---:|---:|---:|---:|
| 500000 | 21,385,206,813,643,496 | 33,704,773 | 0.0705 |
| 600000 | 147,482,102,319,990,377 | 232,443,428 | 0.4862 |
| 781504 | 242,669,033,018,297,564 | 382,465,540 | 0.8000 |
| 900000 | 221,253,490,159,543,782 | 348,712,955 | 0.7294 |

→ `F_sell` 随 hi 非单调（在 hi=781504 处 0.8，900000 处 0.7294）。
前期 v2 报告已观察到 0/2^18/2^19→1.0、600000→0.486、785600→0.8；
与这里一致。**F_sell 不能写死成 0.8/1.0**。

### 3.5 精确 4 位小数验证

例如 hi=765120、bal=1,737,955,987,939,514,696 时：
`out=1,267,665,097,603,082,015`。
`out*10000 / bal = 7293.9999999999999...`（即 F=0.7294 减去几个 wei）。
hi=500000 时同样得到 `4784.0`。因此 F 的行为等价于一个 **bps 整数/10^4**
（不是我们浮点计算中偶然的接近）。
`hi/2^20` 不是 4 位小数的值；它无法产生这些精确的 bps。

### 3.6 为什么认为 `F_buy` 不是单独由 hi 以外的字段决定

- 改 up/down/lo/mid 不影响 total out（不改 hi）。
- 改余额影响线性、input balance 不影响。
- 改 tsMs / headerTs 不保持 fresh 时会全部 revert；若保持 fresh 的其他字段，
  没有看到容量变。相同 hi、不同 snapshot（time/seed）得到同 F（例如
  765120→0.7294 两次，781504→0.7450 两次，785600→0.7490 与报告 0.748998 相符）。
- 因此 F 是 `(pair, direction, hi)` 的四位小数标量。
- 这是 §3 时的中间结论（当时未找到闭式）；**2026-12-27 已解**，见 §8。

---

## 4. 定价对拍

（v2 报告；本轮用同一公式与 live 首档/上限一致）

- `WETH→USDC 1e16`（旧快照）= `15871270` = `floor(1e16*(1587288-161)/1e15)`。
- `USDC→WETH 1e6` 旧 = `629845480008389` = `floor(1e6*1e15/(1587288+403))`。
- 跨档 `WETH→USDC 3e17` = `476057413`, `5e17`= `793300393`；
  `1e18` → `0xbb55fd27`。
- 新快照 `USDC→WETH`：`1e8→62936187111801730`, `3e8→188808561335405192`,
  `5e8→314680935559008654`, `551851485→347314283178856462`，
  `551851486` 落在档 1；`2760251162` 超总量。
- 五档价格严格按 `mid ± offset ± i*lo`；每档独立 floor。

容量 / 预算的精确关系（首档）：
`cap_out0 = w0 * floor(bal_out*F/Σw)`，再用
`take_in = cap_out0*price/D`（buy）或 `cap_out0*D/price`（sell）。
实测与公式在 1e-9 相对内；上限处的细微差来自整数取整。

---

## 5. 同块 consumed（v2 报告，未本轮重测）

报告（block 26711592）测：

- 同块 `swap(USDC→WETH, 3e8)` 后，`quote(USDC→WETH, 3e8)` 从
  `188808561335405192` 降到 `188802497552972744`；
- 档 0 顶从 `551,851,485` 左移到 `251,851,482`（位移≈amountIn）；
- 方向、pair 独立；每块清零。

模型：

```text
consumed[(pair, direction)]  // input token raw
quote(x):
  skip = consumed
  for i in 0..5:
    if skip >= cap_i_in: skip -= cap_i_in; continue
    rem_cap_in = cap_i_in - skip
    take = min(x, rem_cap_in); ...
  ...
swap(x): out = quote(x); consumed += x
```

（`cap_i_in` 由 §4.3 的 `cap_out_i` 按价格换算。）

实现注意：`simulate_swap` 只读；`simulate_swap_mut` 在同块累加。生产 next-block
目标下 consumed=0；仅在 `quote_target == used_block` 时参与。

---

## 6. 未解释 / 待办

- ~~`F(hi)` 的闭式~~ —— 已解，见 §8（`buy8`/`sell8` 两个字节 + `mode4`）。
- `mode4 != 0` 的语义（live 恒为 0；实现按不支持处理）。
- ~~`quoteExactOut` 的逐位舍入/跨档分配~~ —— 已解，见 §9。
- `getParams` 剩余字段：word0 (48/5)、word11/12 (2/8)、17/18 上限的语义。
- `getFlow`：返回 `(uint48 lastMs, uint104 ?, uint256=0)`；当前没看到 quote 依赖。
- `0x335b5ed40240e407fb610e63df899d26eede7f7b`（`0x794dfa50` 返回）与
  PricingEngine 的关系；它有相同 code size 和 poolId 但 getPool revert。
- venue 的 17 个未解析 selector；`swapExactOut` 系列只确认存在。
- 反编译源码未 verified（impl 17,641 B）；升级会改 selector/位布局，必须重对拍。
  锚点 codehash 已补录到 `docs/propamm_versions.md`。

---

## 7. 复现脚本（本地，不入库）

本轮脚本位于临时目录 `/tmp/taurusfi_probe/`（非仓库）：

- `sim.py`：Titan 拉最新快照 + `eth_simulateV1`（含 3 个支持节点 fallback、重试）。
- `parallel.py`：多候选点并行二分 maxIn、余额槽覆盖 helper。
- `measure.py` / `capsearch.py`：全方向容量/首档边界。
- `balprobe.py`：×2/×10 余额线性。
- `fprobe.py` / `sellhiprobe.py`：hi 扰动与 F 表。
- `oraclefuzz.py`：5 参数 oracle view 的调用探测。
- `impl.asm` / `oracle.asm` / `*_decomp2`：heimdall 反编译产物。

下一步若继续，应把这些脚本收敛到 `tests/taurusfi_prop/` 的 fork/live 测试中，
并在 docs README 记录固定块向量。


---

## 8. `F` 闭式（2026-12-27 定案）

### 8.1 怎么找到的

1. 早先的 hi 扫描显示 F_buy 与 `hi/2^20` 差 ±0.3%，且这些差值无法用一条
   光滑曲线解释。
2. 用多 block `eth_simulateV1` 对 hi 做连续扫描，发现 **F 在区间内是常数**：
   hi 781504..781696 的 13 个值全部 F_buy=.745。
3. 对 2 的幂次边界扫描：`hi=781311`（`763*1024-1`）和 `781312` 行为不同 → hi
   不是普通整数；继续按 `hi>>12` 分组：
   - q12=192 → F_buy=7529 bps
   - q12=193 → 7568
   - q12=194 → 7607
   - q12=195 → 7647
   q12 × 10000 / 256 分别=7500/7539/7578/7617，实测都约大 29 bps；
   把分母换成 **255** 正好：`floor(q12*10000/255)` = 7529/7568/7607/7647。✓
   → `F_buy_bps = floor((hi>>12)*10000/255)`。
4. 用 `hi & 0xfff` 检查 **sell**：
   - low12=288 → F_sell .0705 ≈ 288/4080
   - low12=1984 → .4862 ≈ 1984/4080
   - low12=3264 → .8
   - low12=2976 → .7294
   `low12/4080 = (low12>>4)/255` → 说明 low12 里的高 8 位是 sell 系数。
5. 低 4 位（`hi & 0xf`）扰动不是小数位：它改变 buy 的 maxIn 分布（总量不变）和
   sell 的总容量（例：sell8=192 时 mode0→.7529、mode1→.3388、mode≥2→.1506），
   因此拆成 `mode4`；**live 的 hi 全部是 16 的倍数 → mode4=0**。
6. 两个字节为 0 时实测总容量≈100%：buy8=0 的 quote 到 maxIn≈3.7e9 仍成功、
   4e9 失败（bal WETH≈1）；sell8=0 的 out/bal≈0.99999996。
   → `f(0)=10000`。
7. 所有旧样本回代：

| hi | buy8 | sell8 | F_buy 公式 / 实测 | F_sell 公式 / 实测 |
|---:|---:|---:|---|---|
| 500000 | 122 | 18 | 4784 / 4784 | 705 / 705 |
| 600000 | 146 | 124 | 5725 / 5725 | 4862 / 4862 |
| 781504 | 190 | 204 | 7450 / 7450 | 8000 / 8000 |
| 785600 | 191 | 204 | 7490 / 7490 | 8000 / 8000 |
| 900000 | 219 | 186 | 8588 / 8588 | 7294 / 7294 |
| 765120 | 186 | 204 | 7294 / 7294 | 8000 / — |
| 800000 | 195 | 80 | 7647 / 7647 | 3137 / — |
| 4096 | 1 | 0 | 39 / 39 | 10000 (f(0)) / ≈1.0 |

（数值单位是 bps；F = bps/10000。）

8. 首档容量（精确）：
   - 用 `hi=781504`、bal_WETH=2.419346959157342544e18：
     `F_bps=7450`，`bal*7450//10000 = 1802413484572220193`，
     与实测 out 相同（逐档取整差 0~3 wei）；首档为 `w0/W=4/20` 的 cap。
   - `hi=500000` 的另一 snapshot 同样按 `bal*4784//10000` 对拍。
9. 关键区分实验（防误判）：
   - 同一个 hi 在三个 pair（不同 weights/params/price）上 F 相同
     （hi=4096 三者 .0039；hi=781504 三者 .745）→ F 与 pair/weights 无关，
     只由 word 的解码字段决定。
   - 改 input 余额/up/down/lo/mid 不改变 F；改 out 余额线性。
   - 同一个 hi 在不同时刻/不同 snapshot 的 F 相同。

### 8.2 最终公式

```text
A      = word.payload >> 176 & ((1<<40)-1)
buy8   = (A >> 32) & 0xff      // hi >> 12
sell8  = (A >> 24) & 0xff      // (hi >> 4) & 0xff
mode4  = (A >> 20) & 0xf       // hi & 0xf
lo     = A & 0xfffff

f(x) = (x == 0) ? 10000 : (x * 10000) / 255       // uint floor
F_buy_bps  = f(buy8)           // mode4 == 0
F_sell_bps = f(sell8)          // mode4 == 0

total_cap_out = bal_out * F_bps / 10000
```

`mode4 != 0` 未纳入模型（live 不出现）；`lo` 仍是 price step。

**结论**：不再需要 `eth_simulateV1` 校准，也不再使用 `hi/2^20`。模块直接用
这两个公式 + `bal_out`（out token）算容量。


### 8.3 实现时补正（容量分配/取整）

2026-12-27 写 `quote_exact_in` 单测时发现 v2 的 `u=total/Σw; cap_i=w_i*u`
口径不能让 maxIn 逐 wei 对齐。按当前快照精确测量修正为：

```text
total = floor(bal_out * F_bps / 10000)
cap_out_i = floor(total * w_i / Σw)                 // 直接乘除
cap_in_i  = ceil(cap_out_i * p_i / D)   (buy)
cap_in_i  = ceil(cap_out_i * D / p_i)   (sell)
out_i     = min(floor(take_i * D/p_i), cap_out_i)   (buy)
out_i     = min(floor(take_i * p_i/D), cap_out_i)   (sell)
```

对 block 26714510 WETH/USDC（hi=765120, buy8=186, sell8=204）：
- sell maxIn = 592,100,845,258,432,640，out = 930,806,147；
- buy  maxIn = 1,994,954,990，out = 1,267,665,097,603,082,015；
- 两个边界用上式逐 wei 对上（`+1` → None）。
- block 26711592 的 USDC→WETH 7 个跨档向量也全部逐位对上
  （含 551,851,485→347,314,283,178,856,462；总可达
  1,736,571,240,960,058,784 在 maxIn=2,760,251,162 时）。v2 报告写的
  maxIn 2,760,251,162 与我们的 ceil 总输入上限（2,760,251,443）略差；
  以实测向量和当前实现的边界为准，报告那个数可能是粗略二分值。


---

## 9. quoteExactOut（2026-12-27 补）

block 26719149 实测（WETH/USDC: buy8=96, sell8=102, lo=1579, up=1974,
down=790, mid=1579320, bal_WETH=2441933104040727632, bal_USDC=51602370）：

- 公式 = 同一 5 档阶梯的反演：逐档 `cap_out_i = floor(total_out*w_i/Σw)`，
  `take_out = min(rem_out, cap_out_i)`，
  `input_i = ceil(take_out*p_i/D)`（buy base）或 `ceil(take_out*D/p_i)`（sell base）；
  逐档求和。超过 `Σcap_out_i` 或 `amountOut==0` → `None`（链上 empty revert）。
- 对拍样本（USDC→WETH, amountOut WETH wei → 返回 USDC raw）：
  - `1 → 1`，`1e12 → 1582`，`1e15 → 1581294`；
  - `183828724072185976 → 290687259`（cap0），`+1 → 290687260`；
  - `919143620360929880 → 1456048684`（Σcap），`+1 → None`。
- 对拍样本（WETH→USDC, amountOut USDC raw → WETH wei）：
  - `1 → 633500789`，`1e6 → 633500788708482`；
  - `4128189 → 2615210987437680`，`4128190 → 2615211621572793`；
  - `20640947 → 13099665741649615`，`20640948 → None`。
- 以上 12 条已写入 `quote_exact_out_matches_live_exact_out_vectors` 单测。

同块 consumed 的 exact-out **已实测**（block 26719173）：

- 用 eth_simulateV1 在同一 block 里先 `swap(WETH→USDC,1e16)`，再分别调
  `quote` / `quoteExactOut`。需要给 venue 也覆写 tokenIn 余额（swap 的
  `InsufficientTokenIn` 是 venue 余额不足，不是用户余额）以及 owner 的
  allowance/balance。swap 成功。
- quote after：`quote(WETH,USDC,1e16) = 15797824`，与本地
  `skip=1e16` 的 exact-in 逐位一致。
- quoteExactOut after：`1e6 → 632872538837806`（1 USDC）、
  `5e6 → 3164644458606147`、`1e7 → 6329640113067113`；均与本地一致。
- 关键取整：有 skip 时该档剩余 output = `cap_out - floor(skip*factor)`，
  **不是** `floor((cap_in - skip)*factor)`；两者差 1 个 output unit，
  会让 5e6/1e7 的 exact-out 输入差 ~126,592 wei。
- 执行细节：`swap` 成功前我们给 owner 设了 WETH balance+allowance，并给
  venue 设了 WETH balance；否则报 `0xde7393ee InsufficientTokenIn`。这条只影响
  测试构造，不影响 quote 模型。
