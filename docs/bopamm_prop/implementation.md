# bopAMM PropAMM amms 模块设计

> 协议机制、当前多 maker lane 的位级布局与 quote 数学见
> [`protocol.md`](protocol.md)；证据/对拍见 [`internal.md`](internal.md)。
> **状态（2026-12-26）：已实现。** 代码在 `src/propamms/bopamm_prop/`；
> `AMMS_CODEGEN=0 cargo test --lib bopamm` 21 passed；`cargo check --lib` 通过。
> 本文按「可以直接照着写 `src/propamms/bopamm_prop/`」的粒度编写；
> 与前期单 maker 文档冲突处，一律以 protocol.md 的 2026-12-26
> 主网实测为准（多 maker、per-maker storage FIFO、k-way merge）。
>
> **池模型（2026-12-26 与需求方确认）**：AMMS 的模块是**两两 token 的
> swap 模拟池**。BopAmm 是 hub 协议，因此本模块按常规 direct pair 建池：
> **一个 asset ↔ USDC 一个 `BopAmmPropPool`（当前 5 个池），每池
> `tokens()` 返回 2 个 token**。asset↔asset cross 不建独立池——它只是
> BopAmm.quote 的两段 USDC 腿，交给上层路由串两个 direct 池，或复用
> 内部 `quote_cross` 纯函数；不把 cross 塞进单池 `simulate_swap`。

## 1. 模块边界

```text
src/propamms/bopamm_prop/
  mod.rs       BopAmmPropPool / AutomatedMarketMaker / simulate_swap(+mut)
  types.rs     地址常量、ABI、laneBase、header/lane 解码、虚拟地址、
               event topic；BopAmmMakerBook/Level/Book 结构
  math.rs      纯函数：k-way walk（含 per-maker minLots 跳过）、单腿 quote、
               cross quote、扣减（advance_levels）
  titan.rs     Titan v2 stateOverride → lane book / pairSequence / block
  batch.rs     init_batch（asset config、paused、registry 校验；不把旧 lane 标 fresh）
  factory.rs   基于 getAssetIds/getAssetConfig 的 discovery / skeleton / Factory
```

接入点（与 Kipseli/Goliath/Jolt 的 propAMM 一致）：

- `src/propamms/mod.rs`：`pub mod bopamm_prop`
- `src/dispatch/amm.rs`：`AMM::BopAmmPropPool`
- `src/dispatch/factory.rs`：`Variant::BopAmmPropPool` 的 `init_batch` / `sync_all_pools`
- `src/state_space/filters/value.rs`：value filter 的 `BopAmmPropPool`
- `src/state_space/mod.rs`：`build_query_chunks` 加 BopAmm 地址、
  `resolve_bopamm_targets`（maker/pause 事件 fan-out）、
  `attach_fermi_processed_head`（BopAmm 分支）
- `src/state_space/titan_consumer.rs`：`pool_requires_titan_stream` /
  `titan_pool_addresses` / `apply_snapshot_to_state` 的 BopAmm arm
- `docs/propamm_protocols.md`、`docs/propamm_versions.md`：横向索引与指纹

**第一版范围**：

1. 一个 **asset ↔ USDC direct pool** 对应一条 asset lane（当前 asset 1..5）；
   `tokens()` 返回该池的两个 token（排序 token0/token1 只是地址约定）。
2. **不建 15 个 pair 的 cross 池**。BopAmm 的 cross quote 在数学上等于
   「卖 tokenIn→USDC 的 direct edge」+「USDC→买 tokenOut 的 direct edge」，
   两层 floor 与协议完全相同；跨 pair 交由上层路由组合两个 direct 池，
   并额外提供纯函数 `quote_cross(asset_in, asset_out, amount)` 供需要
   一次性复刻 `BopAmm.quote(tokenIn,tokenOut,…)` 的调用方使用。
3. 同块扣减用 `MakerFill` 事件（per maker、per leg 的 USDC↔asset 口径），
   不用 `Swapped`（它只有最终 amountOut，跨 pair 无法还原中间 USDC）。
   详见 §7。
4. exact-out 第一版保持 `UnsupportedSwapExactOut`。链上没有 exact-out，
   不要偷偷用本地反解冒充实盘入口。

## 2. 池身份与虚拟地址

每个 direct asset lane 一个 StateSpace key：

```text
virtual_address = keccak256(abi.encode("BopAmmProp", BopAmm, token0, token1))
```

- `BopAmm = 0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a`；
  `token0 < token1` 是地址序（与其它 AMM 一致），通常其中一个是 USDC。
  不要用 token0 判断 base：**base = 非 USDC 的那个**；方向由
  `tokenIn == USDC` 判断。
- `keccak` 参数形态照 Stelaxis/Jolt 的 4 参数风格（字符串、venue、两个 token）。
  上线前应与 dex-arbitrage 的 `pools_index` BopAmm 源对齐字符串和排序，
  否则虚拟地址对不上（现有 Kipseli 用 3 参数，Jolt/Stelaxis 用 4 参数；
  本模块选 4 参数，落地时以消费者索引为准，不要混用）。
- 一个池只保存一个 asset 的 lane（header + 该 asset 的 maker books）。
  同一个物理 venue 可能有 5 个 StateSpace entry；这是有意的，
  与 Kipseli 的「一个 pair 一个 StateSpace key」一致。
- `getPairs()` 的 10 个 cross pair 不建独立 key。判断「有 15 对 → 是否
  也要创建 cross」的问题见 §1 的 scope 说明；不要把它们误算成额外 state。
- `supported_chains() = Some(vec![1])`。

## 3. 池字段

### 3.1 静态/身份

| 字段 | 来源 / 说明 |
|---|---|
| `venue: Address` | BopAmm；也是 `Swapped`/`MakerFill`/`Paused` 的 emitter 和 Titan `quoteAddress` |
| `pricing: Address` / `registry: Address` | init 从 `BopAmm.pricing()`、`pricing.prioRegistry()` 读取并校验常量 |
| `usdc: Address` | `BopAmm.usdc()` immutable；校验等于常量 |
| `asset_id: u8` | init 的 `pricing.getAssetIds()` + `assetIdOfStrict(base)`；当前 1..5 |
| `token0`, `token1` | 按地址排序；其中一个是 USDC，另一个是 base |
| `base_token: Address` | 非 USDC 的那个；`base_is_token0` 或直接由比较决定 |
| `decimals0/1` | token ERC20 decimals（从 getAssetConfig 的 decimals 取并核对 ERC20） |
| `tick_size: u32` | `getAssetConfig(id).tickSize`（USDC raw per tick） |
| `lot_size: U256` | `getAssetConfig(id).lotSize`（base raw） |
| `asset_min_base: U256` | `getAssetConfig(id).assetMinBase`；买卖方向都按 base 量 |
| `virtual_address`, `chain_id=1`, `created_block`, `last_synced_block` | 与其它模块一致；`set_last_synced_block` 必须 `.max()` 单调 |

### 3.2 报价状态（fresh 时可用）

```rust
pub struct BopAmmLevel {
    pub offset_ticks: u16, // <= 4095
    pub lots: u16,         // <= 4095；0 = 空档
}
pub struct BopAmmMaker {
    pub maker_id: u8,
    pub base_price_ticks: u32, // 24-bit，per-maker
    pub min_lots: u16,         // 11-bit；0 = 无限制
    pub bids: [BopAmmLevel; 5], // storage 顺序
    pub asks: [BopAmmLevel; 5],
}
pub struct BopAmmBook {
    pub num_slots: u8,          // = 1 + makers.len()；<= 6
    pub update_timestamp: u32,  // word0>>224，必须与 target block time 相等
    pub makers: Vec<BopAmmMaker>, // num_slots-1 个；header record 顺序
    pub pair_sequence: U256,    // Titan pairSequences 对应项；replay 守卫
    pub lane_slot: Option<u64>, // Titan slot（用于时间校验）
    pub lane_block: Option<u64>,// = Titan venue.block_number（目标块）
}
```

- `makers[k]` 与 `slots[1+k]` 同 index 对应；`makers.len() == num_slots - 1`。
  生成后不要按价格排序或把空档移除以外的重排；**保持 storage 顺序**。
- `getBook` 的 `LevelView` 可以按 `(makerId, priceTicks, lots)` 展示，
  但 quote 用上面的 per-maker 结构（需要 minLots）。
- 另外保留：
  - `paused: bool`（`BopAmm.paused()`；swap gate）
  - `lane_block`, `lane_slot`, `lane_update_ts`（如 `BopAmmBook` 中）
  - `pair_sequence: U256`
  - `processed_head: Option<Arc<AtomicU64>>`
  - `target_block: Arc<AtomicU64>`（`quote_target_block()`：有 processed_head 时
    用 `head+1`，否则用 `target_block`，与 Jolt/Kipseli 相同）
  - `paused` 是 BopAmm 合约级；每个池各自存一份，resolver 必须广播给全部
    BopAmm 池。

不要保存 vault 余额或累计 used：BopAmm 无共享 vault 余额字段 / 无跨调用
accumulator；同块状态就是 lane 的 lots 本身（由 MakerFill 推进，§7）。

## 4. 初始化 (`init_batch`)

每个 BopAmm direct pool 的 init：

1. 调 `BopAmm.pricing()`、`BopAmm.usdc()`、`BopAmm.paused()`；核
   `pricing.prioRegistry()` 为共享 registry。地址常量要校验（不是用错旧
   deployment 的地址）。
2. 用 `pricing.getAssetIds()` 找给定 base token 的 assetId（不要按 token 地址
   顺序猜 id；asset id 不是 token 排序）。`getAssetConfig(assetId)` 得
   `(tokenAddress, decimals, tickSize, lotSize, assetMinBase)`；token 必须
   等于该池的 base；读 base/USDC ERC20 `decimals()` 并核对（部分配置的
   decimals 可能错，至少当前表一致）。
3. 记录 config；初始化 `book = None`/空，`lane_slot=None`，`lane_block=None`，
   `lane_update_ts=0`，`pair_sequence=0`。**不要把链上当前 lane 当作下一块
   可报价状态**：链上 lane 通常是旧块（stale），最多用于诊断；所有
   `quote` 必须等下一份 Titan snapshot。
4. `set_last_synced_block(block)` 单调；`paused = BopAmm.paused()`。
5. `init_batch` 被通用 maintenance（`sync_all_pools` → init_batch）调用时，
   应重读 config/paused/lane 元数据并把 `lane_slot/lane_block` 清掉、等下一份
   Titan 快照（同 Kipseli 的做法，避免 maintenance 后报旧价）。不重置
   `last_synced_block` 的回退。

**发现 (`factory::discover`)**：

- 读取 `Pricing.getAssetIds()` → 对每个 id 读 `getAssetConfig(id).tokenAddress`；
  建 `(token, USDC)` 的 5 个池。**不要用 `getPairs()` 去建 15 个池**（cross
  是两个 direct 腿，且目前只有 WETH 有 next-block lane；盲目建池会有 5 个
  可报 + 10 个永远无 lane 的 garbage）。如果消费方的 `pools_index` 强制
  getPairs 全量，再在 factory 层另加 cross view，不在本模块状态里重复。
- `skeleton(token_a, token_b)` 的池先用默认空 book；`init_batch` 填充
  assetId/config。

## 5. Titan v2 snapshot 应用

`titan::apply_titan_snapshot(pool, snapshot) -> outcome`，与 Kipseli 的
`apply_titan_snapshot` 类似：

1. 遍历 `snapshot.venues`：`venue.quote_address == pool.venue`（BopAmm 地址）
   才处理。`maker` 字段可以辅助日志，但功能判断用 address。
2. 在 `venue.asset_pairs` 里找本池的 `token0/token1`（不区分顺序）的 index
   `pos`；找不到则**不改本池**（不是“清空/失效”，旧 lane 会自己 stale）。
   当前 Titan Bebop 的 assetPairs 只有 `[WETH,USDC]`。
3. `pair_sequences[pos]` 若存在且 `<= pool.pair_sequence` → 丢弃（同 slot
   多帧/重复 sequence）。成功应用后 `pair_sequence = seq`。
4. `venue.slot`（或 snapshot.slot；优先 venue.slot）→
   `slot_time = 1606824023 + 12*slot`（`Titan::block_time`）；
   `venue.block_number` → target block。与兄弟模块一样，`quote_is_fresh`
   要求 `lane_block == quote_target_block()` 且 `lane_update_ts == slot_time`，
   `now_secs <= slot_time`。
5. **stateOverride 的 account = pool.registry**（`0xDa7A…`），不是 BopAmm /
   Pricing。取 `venue.accounts[registry].state_diff`（类型 `HashMap<B256,B256>`）。
   **它是 overlay，不是完整 book**：对应 `eth_call` 在 latest/父块 N−1 上
   调用 stateOverride，再设 `blockOverrides.number=N`、
   `blockOverrides.time=slot_time`（不能等 N 上链后直接在块 N 上叠加，
   否则省略的 slot 会读到 N 后状态）。
6. 计算 `laneBase = keccak256(abi.encode(NAMESPACE, pricing, uint256(asset_id)))`。
   从 state_diff 取 `laneBase` 的 word0：
   - `update_timestamp = word0 >> 224`; `num_slots = (word0>>216)&0xff`;
   - 要求 `num_slots` ∈ [2,6]（最多 `1+5` 个 slot；malformed 直接 reject）；
   - **stateOverride 是相对 latest chain state 的增量**（实测：word2 在
     canonical 仍为非零 `0x02d13d…` 时被 stateDiff 省略，因为与上一块相同）。
     缺 word 不能当 0：生产 StateSpace 在应用新 target block 的 BopAmm
     snapshot 前，用 bulk-SLOAD 读取 canonical parent block (N−1) 的完整
     lane words（`bopamm_parent_word_map`），并通过
     `apply_titan_snapshot_with_parent_words` 传入；同一 target block 后续
     sequence 复用 `lane_base_words` 缓存。没有 provider 的纯单测路径仍
     回退到上一份 `pool.book`。详见
     [`titan_baseline.md`](titan_baseline.md)。
     `init_one` 会读一遍链上（可能 stale、但结构有效的）lane 存入 `book`
     作为 seed，**不设 `lane_slot`/`lane_block`**，所以 `quote_is_fresh`
     仍为 false；
   - 用 protocol §3.3/3.4 解析：`slots0=word0&((1<<216)-1)`，前 1 个保留
     bit + `num_slots-1` 个 43-bit record；每个 record 的 `maker_id`、
     `base_price_ticks`、`min_lots` 与 `word[1+k]` 的 10 个 chunk。
   - 校验 `update_timestamp == slot_time`（不满足 stale_rejected，不覆盖
     旧 book）；`base_price_ticks`/offset 使 bid 下溢则 malformed。
   - 构造 `makers: Vec<BopAmmMaker>`（保持 record 顺序）；`makers.len()==num_slots-1`。
7. 写 `book` / `lane_slot=slot` / `lane_block=venue.block_number` /
   `lane_update_ts` / `pair_sequence`；`outcome.affected_pools` 加
   `pool.virtual_address`。
8. 计数：`lanes_applied / sequence_drops / stale_rejected / malformed_rejected`
   （titan_consumer 的统计字段照 Kipseli 加）。

**不要**：把 stateOverride 的 account 填成 BopAmm；把 base 当成 token0；
把 `num_slots` 写死 2；忽略 state_diff 里同一 venue 的多个 asset lane；
把「assetPairs 未列出」当「该资产没有流动性」。

### 5.1 同一 target block 多帧 / 与同块扣减的竞态

- 同一 target block 的 `stateOverride` 是**块前**的 book；如果本地已对本块
  应用过 MakerFill 扣减，再收到同一 target block（或更晚 sequence 但同
  block）的快照，直接覆盖会丢掉扣减，随后报价偏高。
- 实现应至少在 `apply_titan_snapshot` 记录 `lane_block` 是否已被本块
  MakerFill 修改（可加 `dirty_block: Option<u64>`，或只在
  `block_number > lane_block` 时允许覆盖）。如果会收到同块后续帧，则
  要么保留本块已应用的 amounts 并在覆盖后重放，要么拒绝该帧。
  这一点需要在实盘 Titan 流上确认是否发生；现有文档不保证同一 target
  block 只有一帧。**第一版安全做法：对 `venue.block_number == lane_block`
  的旧/同块帧不要全量覆盖；只允许更高 block 的新书。**
- 没有新块的 snapshot 时，freshness gate 会拒绝旧 book；不要为了“继续报价”
  绕过 gate。

## 6. 本地 quote 数学

### 6.1 纯函数

`math::quote_direct(book, asset_cfg, side, amount_in) -> Result<U256, QuoteError>`：

- `side = BuyBase`（tokenIn=USDC，吃 asks）或 `SellBase`（tokenIn=base，吃 bids）。
- 实现 protocol §5.2 的 **per-maker storage FIFO + k-way 当前 head 选择 +
  per-maker minLots 剔除重走**；所有计算 U256（floor 顺序照 §4，不要重写为
  `amount * P / D * ...` 的可约分形式；每个中间都要分别 floor）。
- 不要对档位做价格排序；不要用 `getBook` 的 display 顺序；不要让
  `minLots` 变成全局最小值/最大值。
- 迭代：每轮 `walkonce` 后检查各 maker 的 `fillBase`；有 violation →
  去掉那些 maker → 用原始 amount 重来（清零本轮 fill 计数）；没有 →
  recover out。没有可用的 maker / rem>0 → InsufficientLiquidity。
- 后检查：`out == 0 && amount_in > 0` → 返回 Err（不要 Ok(0)）；
  `asset_min_base` 按方向检查（买比 out、卖比 amount_in）→
  `BelowAssetMinimum` 对应错误。
- 返回的错误类型建议直接映射为 `AMMError::Msg("bopamm: …")`；本地不需要
  伪造 Solidity selector 名，但测试要能区分 depth/minLots/zero/assetMin。
- `quote_cross` 供需要时使用：`usdc = quote_direct(in, SellBase, amt)`;
  `out = quote_direct(out, BuyBase, usdc)`；两次独立调用与两腿校验。

### 6.2 `simulate_swap` / `simulate_swap_mut`

- `simulate_swap(token_in, token_out, amount_in)`：
  1. 要求两个 token 是本池的两个 token（一个是 base 一个是 USDC）；
     否则 `TokenNotFound` 或 `Msg`。
  2. `paused` → Err；`quote_is_fresh()` 失败 → Err（不要报旧价）。
  3. `token_in == USDC` → BuyBase；`token_in == base` → SellBase；
     调用纯函数。注意 trait 参数名叫 base/quote，但这里按 token_in/token_out
     语义使用（同 Jolt/Stelaxis 的写法）。
  4. 直接返回 `out`。
- `simulate_swap_mut`：与只读版相同的校验/算法，但**取得本次 walk 的逐档
  base 消耗**，按 protocol §6 的 `newLots = lots - ceil(consumedBase / lotSize)`
  就地更新对应 maker 的 bids/asks（完整档归零；不改 header/base/minLots）。
  没有成功（Err）不得改任何 lots。
- `simulate_swap_exact_out`：第一版返回 `UnsupportedSwapExactOut`（与链上
  不存在入口一致）；如果将来要加本地反解，必须显式标注「本地近似，非链上
  exact-out」，不能用于真实成交路径。
- `quote_is_fresh()`：`lane_block == quote_target_block()` 且
  `lane_update_ts == block_time(lane_slot)`（并要求目标时间未过：
  `unix_now() <= block_time`）；`lane_block/lane_slot` 为 None 直接 false。
  如需 `paused` 参与“可交易”的 gate，在 `simulate_swap` 而不是纯函数。
- `calculate_price(base_token, quote_token)`：第一版只做参考/排序值：可用
  best ask（base 有 USDC quote 时）/ best bid 的 `priceTicks*tickSize/1e6`
  （或 best bid/ask midpoint）；**文档/注释必须写清「不是大额可执行价」**，
  实际报价必须走 simulate_swap。`has_sufficient_liquidity` = fresh && !
  paused && 两侧至少一个非空档（不要只信 isActive）。
- 越界：bid 的 `offset > base_price_ticks` 在解析时即判 malformed；纯数学
  用 checked_sub 并返回 Err，不要 panic（链上是 Panic，等价于不可用）。

## 7. 事件 / 同块状态（关键）

### 7.1 为什么不使用 `Swapped` 更新 book

- `BopAmm` 的 `Swapped` 只有最终 `amountIn / amountOut`；对跨 pair（如
  WETH→WBTC），中间 USDC 量没有出现在事件里，不能还原两条腿各自的
  消耗。
- `BopAmm` 的 `MakerFill(uint8 indexed makerId, address indexed tokenIn,
  address indexed tokenOut, uint256 amountIn, uint256 amountOut)` 是每个
  **maker + leg** 的成交量：一条 direct swap 有每 maker 一个 MakerFill；
  一条 cross swap 有两条腿的 MakerFill（`tokenIn→USDC` 与 `USDC→tokenOut`）。
  从 `tokenIn/tokenOut` 能判断本 asset 的哪一侧，从 `amountIn`/`amountOut`
  能拿到该 maker 的 base 消耗。**用 MakerFill 做同块扣减**，不订阅
  `Swapped`（订阅它会与 MakerFill 双记；除非只作日志/校验且不写状态）。
- 事件来自 BopAmm 地址（`log.address == pool.venue`），`topic0 =
  0xea517215d352d6f050ff2edf87054f872fa70a812f2b81c555ad79f8a398d678`。
  ABI：`makerId`, `tokenIn`, `tokenOut` 是 3 个 indexed（topics[1..3]）；
  `amountIn`, `amountOut` 非 indexed，在 data 的两个 word。解析时
  不要用地址做 topic 以外的“直接命中”（StateSpace key 是虚拟地址）。

### 7.2 MakerFill 的本地扣减

对当前池 base = B（非 USDC）：

```text
if tokenIn == B && tokenOut == USDC:      // 本 asset 的 bid 侧被吃（卖 base）
    consumedBase = amountIn; side = bids;
else if tokenIn == USDC && tokenOut == B: // 本 asset 的 ask 侧被吃（买 base）
    consumedBase = amountOut; side = asks;
else: ignore
```

- 按 `makerId` 找到对应 maker（必须与当前 header record 的 maker_id 对上；
  找不到/不匹配 → 不修改，最好记 warning）。
- 按该 maker 该方向**storage 顺序**遍历非空档：
  - `if consumedBase >= S_i`：整档吃掉 → `lots_i = 0; consumedBase -= S_i`；
  - 否则 `lots_i -= ceil(consumedBase / lotSize)`（注意是 per-level
    的 ceil；`consumedBase = 0` 时不动），然后结束。
  - 这是对 protocol §6 的链上扣减的精确复刻：MakerFill 的 amount 是该
    maker 所有被吃档位合计，而 maker 自己的队列就是 storage 顺序，所以
    逐档分摊与 chain 相同。验证样本见 internal.md §6。
- 更新 `lane_update_ts` 不变、`lane_block` 不变（仍同块），不清空 book；
  这样后续同块 quote 会看到扣减后状态。
- **只对 `log.block_number == lane_block` 应用**：late log 的块不对应
  当前 book → 忽略（不要用错 block 的 book）；在换到下一块新 snapshot
  之前旧 log 不能再次扣。
- 处理时不能改 `pair_sequence` 或 `lane_block`；`last_synced_block` 可按
  模块惯例 `.max(log.block_number)`（幂等、不入新鲜度判据）。
- `simulate_swap_mut` 用同一个 `advance_levels(maker, side, consumedBase)`
  函数，保证模拟器与事件路径数学同构。

> 注意：MakerFill 的 `amountIn/amountOut` 是在 `_settle` 里按 leg 传入的
> `tokenIn/tokenOut` 金额（`fills` 已按 maker 聚合），不是 `Swapped` 的
> 最终 amount。跨 pair 的 `MakerFill(tokenIn=USDC, tokenOut=B)` 的 amountOut
> 是本池的 base 输出，正好可直接用于 ask 扣减，不需要自己算中间 USDC。

### 7.3 pause / 事件集合

- `BopAmm`（Ownable+Pausable）发 `Paused(address account)` topic0
  `0x62e78cea…05a258` / `Unpaused(address account)` topic0
  `0x5db9ee0a…4b073aa`；`account` 未 indexed，data 是 32-byte 地址。
  `sync`：Paused → `paused=true`；Unpaused → `paused=false`。
  两个事件都是 venue 级，resolver fan-out 到**全部** BopAmm 池。
- `sync_events()` = `[BOPAMM_MAKER_FILL_EVENT, BOPAMM_PAUSED_EVENT,
  BOPAMM_UNPAUSED_EVENT]`。**不**加 `Swapped`（不用于状态）；
  不加 `OwnershipTransferred`。以后若要加 `Swapped` 只做 metric，不写状态。
- `build_query_chunks` 的 `topic_addresses` 必须加入池的 `venue`（BopAmm）；
  只把虚拟地址放进 query 会收不到任何日志（Kipseli/Fermi 事故同类）。
  `resolve_bopamm_targets(state/log)`：若 `log.address == BopAmm`：
  - MakerFill → 用 topics[2]=tokenIn / topics[3]=tokenOut 只路由到 token 对
    匹配的虚拟池（token0/token1 任一顺序）；`Paused`/`Unpaused` → 广播全部
    BopAmm 池。
  - 因为 StateSpace key 是虚拟地址，主 resolver 必须显式加这个分支；否则
    `sync` 永远不跑。已实现为 StateSpace 的 `resolve_bopamm_targets`，并有
    一条 StateSpace::sync 的事件路由测试。
- 目前 `BopAmm` 的 `quote/isActive` 不 gate paused；本地 `simulate_swap`
    要 gate（“可成交”的语义），`quote_direct` 纯数学不 gate。

## 8. StateSpace 接线（逐项）

按 Kipseli/Jolt 的模式：

1. `amm.rs` 加 `AMM::BopAmmPropPool(BopAmmPropPool)` arm；`mod.rs` 导出。
2. `Attach processed_head` 的所有 match（`StateSpace::attach_fermi_processed_head`
   等）加 `BopAmmPropPool`；`pool_requires_titan_stream`、`titan_pool_addresses`、
   `apply_snapshot_to_state` 加对应 arm / counter。
3. `build_query_chunks`：为 `AMM::BopAmmPropPool(p)` 加
   `p.venue`（BopAmm）到 topic addresses；不需要 token 地址的 Transfer
   （没有 vault ledger；MakerFill 是 BopAmm 发的），除非后续增加按 token 的
   Transfer 监控。
4. `resolve_log`：加 BopAmm 分支：
   - `log.address == venue`；
   - `MakerFill`/`Paused`/`Unpaused` 通过 `resolve_bopamm_targets` 转发：
     MakerFill 按 topics tokenIn/tokenOut 过滤到 token 对匹配的虚拟池；
     Paused/Unpaused 广播全部 BopAmm 池（多池共享 venue；勿用 direct hit，
     virtual address 不在 log 里）。
5. `value.rs` 的 filter/pool variant 增补 `BopAmmPropPool`。
6. `factory.rs`：`BopAmmPropFactory`、discover、skeleton、`Variant::...
   sync_all_pools → bopamm_prop::batch::init_batch`；`Variant`/`AMM`
   serde 标签遵循现有 case（`BopAmmPropPool`）。
7. `titan_consumer::apply_snapshot_to_state` 中每个 BopAmm 池调用
   `apply_titan_snapshot`；outcome 加入 counters。

## 9. 验收（实现时必做）

**纯数学单测（无网络）**：

1. header decode：真实 block 26713641 的 4 words → makers
   `[(2,156723,0),(9,156717,0),(8,156741,0)]`；历史 26700465 的 4 个 maker
   也要对；`numSlots=2` 的单 maker legacy lane 也要能解析（此时旧 9-bit
   makerId 读数等于新 8-bit record，验证兼容）；`numSlots>6`、缺 word、
   bid 下溢归 malformed。
2. `getBook` 的多 maker 顺序/数量；`bbbo` global best。
3. 从 block 26713641 的真实 book 对 1e6/1e7/1e9 USDC 买、1e15/1e16/1e17
   WETH 卖逐位；加更多金额（internal.md 有表）。
4. 乱序 storage 单 maker 的测试：`asks [(20,100),(5,100)]` 必须走 20 的价
   （不是 5）；多 maker 同价 tie → header 顺序。
5. `minLots` per-maker 跳过：`M2 ask 100005 min=100，M1 ask 100020 min=0`，
   amount 50/100/100.004/100.005/100.005001/101 USDC 的输出逐位；
   `both min 50` 的 110 revert / 200 pass。最好再写一个随机 property test
   对照 chain 或固定 fixture。
6. 零输出：卖 1/…/5e8 wei 输出 0 → Err；买 WBTC amount1 → Err；amount 0 → Ok(0)
   （base assetMinBase=0 的前提）。
7. 跨 pair：构造两个 asset lane 的 `quote(WETH→WBTC, 0.1 WETH)` 得
   1_000_000 WBTC raw（internal.md 示例），验证两次 floor。
8. `simulate_swap_mut`：对真实/构造 book 做一次 swap 后，lots 的
   `ceil` 扣减逐档一致（用 anvil trace 的 newSlots fixture；internal.md §6）。
9. Titan apply：stateDiff 的 account 必须是 registry；assetPair position
   + sequence；numSlots 解析；stale timestamp/sequence drop；缺 assetPair
   不覆盖；同一 target block 晚到帧的 guard（§5.1）。
10. 事件路由：构造 `MakerFill`/`Paused`/`Unpaused` 日志经 StateSpace
    走通（不要只直接调 `pool.sync`）；跨 swap 的 per-leg MakerFill 能分别
    更新两个 asset 池；`Swapped` 不写状态（若订阅了，确保无 double count）。
11. anvil fork/stateOverride 对拍：与真实 `BopAmm.quote` 对同一 block
    多 maker、多金额逐位；全量 4–5 maker 随机对拍通过后才能称为「准确」。

**初始验收锚点**：block 26713641（Titan snapshot，3 maker，WETH/USDC）；
历史 block 26700465（4 maker，numSlots=5；用同 timestamp 的 block
26700454 做 eth_call）；Titan slot 15954448 → ts 1798277399。

## 10. 开放项 / 不要硬编的东西

- `Pricing`/`Router` 无 verified source；任何 codehash 变更都要重跑对拍
  （见 protocol §1.2）。
- `slots[0]` 最高 bit、level word 低 16 bits：当前不参与报价，写 0 / 忽略；
  不要拿它们做版本判断。
- `0xf511b39f(1)` 的 error 名称未有 4byte 记录；只按「非零 input 的零整数
  output」观测处理。实现可映射统一 Err；不要依赖 selector 分支。
- `/state` REST/WS 的 `stateBlock`/`targetBlock` 字段语义按官方 quickstart
  记录，我们无 API key 未实采；首次接入时保存一个响应与 eth_call 对拍。
- 同块 snapshot 竞态（§5.1）、Titan `assetPairs` 未来是否会包含跨对/多
  asset、`bopamm_prop` 在消费者 `pools_index` 的虚拟地址字符串/参数
  形态，均需在实现阶段对齐；不要把常见假设当协议保证。
- cross pair 没有独立 StateSpace pool：与「本库都是两两 token 池」一致，
  由上层路由串 2 个 direct 池；若某调用方只要一次 `quote` 的 cross，用
  math::quote_cross / 两次 quote_direct 即可，不要为它建 15 个池。
