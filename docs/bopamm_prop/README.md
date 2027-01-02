# bopAMM (BopAmm) PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：BopAmm/Pricing/Registry 调用链、资产与
  pair、**多 maker lane 位布局**、per-maker storage FIFO + k-way walk、per-maker
  `minLots`、逐档 floor、跨 pair 双腿、同块扣减、Titan/Bebop 状态源与事件。
- [`implementation.md`](implementation.md) — amms 模块设计与实现说明：文件边界、
  字段、init、Titan snapshot、quote/simulate、`MakerFill` 同块扣减、StateSpace
  接线、验收测试与开放项。**已实现 `src/propamms/bopamm_prop/`。**
- [`internal.md`](internal.md) — 2026-12-26 逆向/复核与对拍：Sourcify/codehash、
  Titan 快照原始 word、getBook/quote 数值、fuzz 模型、anvil trace。
- [`fork_validation.md`](fork_validation.md) — mainnet fork quote/真实 swap 与
  300s Titan v2 live drift 的复现命令和结果。
- [`titan_baseline.md`](titan_baseline.md) — **BopAmm 专属**的 Titan
  `stateOverride` 稀疏增量 → canonical parent lane words baseline 补齐：
  为什么需要、读取时机/批量 RPC/缓存/两阶段 apply/锁、实测频率延迟、与
  其他 propAMM 的差异，以及暂时不做独立 worker 队列的取舍。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。
版本指纹：[`../propamm_versions.md`](../propamm_versions.md)。

## 快速事实

- `BopAmm` 核心：`0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a`（verified source，
  solc 0.8.24）；`BopAmmRouter`：`0xB098881c587f623FAC85eAe60809bEE7A174CeE7`；
  `Pricing`：`0xb09999a44e3240193193be9dd99cc73c8cc945a6`；共享
  `PrioUpdateRegistry`：`0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81`；quote
  资产 USDC。当前一代 **不是** 2026-08 调研里的旧地址。
- 每条 asset lane 在 PUR：`laneBase = keccak256(abi.encode(
  keccak256("PrioUpdateRegistry.lane"), Pricing, assetId))`；word0 的
  `updateTimestamp == block.timestamp` 硬校验（跨块 stale）。
- **多 maker 是现网形态（重要）**：`slots[0]` = 1 个保留 bit + 5×43-bit
  maker record（makerId 8 / basePriceTicks 24 / minLots 11）；`numSlots =
  1 + maker 的档位 word 数`（WETH 实测 3–4 maker，numSlots 4/5；资产 2–5 的
  旧 lane 是 numSlots=2 单 maker）。每个 maker 有自己的 base/minLots。
- 每个 maker word = 5 bid + 5 ask 的 `(offset 12, lots 12)` chunk；**合约不
  排序**：每个 maker 内部按 storage 顺序，跨 maker 按「当前 head 的最优价」
  k-way merge（同价 tie → header 顺序）。`getBook` 的顺序 ≠ quote 顺序；
  `bbbo` 是 global best，不是第一个非空档。
- **`minLots` 是 per-maker 的**：该 maker 的实际 fill lots 不足 → 剔除它并用
  剩余 maker 从头重算；没有可行路径才 `InsufficientLiquidity()`（不是
  整笔立即失败）。`assetMinBase` 仍是整腿的 base 量门槛。
- quote 只有 exact-in；买 `floor(amountIn*D/P)`、卖
  `floor(amountIn*P/D)`（每档独立 floor）；跨 pair 是 sell→USDC 再 buy→asset
  的两段串行；输入可小于 1 lot，但非零 input 的整数输出为 0 会 revert。
- 当前 Titan venue `maker="Bebop"`、`quoteAddress=BopAmm`，stateOverride 的
  account 是 **Registry**。2026-12-26 采样时其 `assetPairs` 只有
  WETH/USDC（asset1 lane，4 个 slot 覆盖）；其他 asset 只有 stale lane /
  getPairs 占位。不要按 `getPairs()` 的 15 对或 getAssetIds 的 5 个当
  可报池数。
- `quote` / `isActive` 不检查 paused；`swap` 有 `whenNotPaused`。`isActive`
  对空 book 的 fresh lane 也返回 true → 不是流动性 gate。本地
  `simulate_swap` 应把 `paused` 纳入 gate。
- 同块 book 会被 swap 扣减（`newLots = lots - ceil(consumedBase/lotSize)`，
  header 不变）；实现建议用 **`MakerFill`** 的 per-maker/per-leg 量推进，
  不用 `Swapped`（cross 的中间 USDC 不在 Swapped 里）。扣减必须
  `log.block_number == lane_block`。`simulate_swap_mut` 走同一扣减函数。

## 关键勘误（详见 protocol.md §0.1）

前期（2026-12-24）文档的**单 maker** 规则（numSlots 恒 2、9-bit makerId、
不排序的线性遍历、bbbo 取首个非空、整本 book 的 minLots）只对
numSlots=2 的 lane 成立。当前 WETH 活跃 lane 为多 maker，必须使用
`protocol.md` 的 1-bit+5×43-bit record、per-maker storage FIFO + k-way、
per-maker minLots 迭代剔除。旧整数公式（S/P/D、floor、assetMinBase、
ceil 扣减）仍然有效。具体旧→新对照表与验证数据见
[`protocol.md`](protocol.md) §0.1 与 [`internal.md`](internal.md) §2–§5。

## 当前实现状态（2026-12-26）

- **已实现** `src/propamms/bopamm_prop/`：`types` / `math` / `mod` / `titan` /
  `batch` / `factory`，并接入 `AMM::BopAmmPropPool`、`Variant`、factory 列表、
  value filter、StateSpace（query address、processed_head、
  `resolve_bopamm_targets`）与 `titan_consumer`。
- 行为：每 asset/USDC 一个虚拟 direct 池（5 个）；多 maker storage FIFO +
  k-way walk + per-maker minLots；Titan v2 stateOverride → per-asset book；
  `MakerFill` 同块扣减（`ceil` per level）；`Paused`/`Unpaused`；
  `dirty_block` 同块 snapshot 覆盖 guard。
- 测试：`AMMS_CODEGEN=0 cargo test --lib bopamm` → **24 passed**
  （bopamm types/math/pool/titan 20 + StateSpace MakerFill 路由 1）；
  含 block 26713641 真实 word 解码、6 条真实 quote 向量、乱序 storage、
  minLots 跳过、零输出、ceil 扣减、Titan stale/sequence/dirty guard、
  `simulate_swap(_mut)`、MakerFill 方向/块 gate、Paused 事件、
  StateSpace 事件 fan-out；另外新增 Titan sparse stateDiff 合并、
  same-block sequence reversion、首次快照无 baseline 的回归测试。
  `AMMS_CODEGEN=0 cargo check --lib` 通过。
- 集成测试：`mainnet_fork` 在 anvil fork block 26713641 上 6 组
  quote + 非 view swap 与本地逐位一致；并在同一 block 真实发送 7 笔
  swap tx（跨 maker 8/9/2、多档），应用 10 条 MakerFill 后
  `getBook` + canonical quote 全量匹配。
  `test_bopamm_prop_live_http_drift` 300s（HTTP `titan_getPammVenues`
  latest snapshot）最新一轮 `snapshots=49, quotes_checked=30,
  mismatches=0, pair_dirs=2, maker_fill_logs_seen=3`。Live gate 与
  Goliath/Kipseli 同层：只做 pre-block `stateOverride` quote 对拍；
  同块事件迁移由 7-swap fork / 单测验证。StateSpace 已接入
  canonical parent-words baseline。详见
  [`fork_validation.md`](fork_validation.md) §3。
- 更早的 2026-12-26 文档阶段已完成：Sourcify/codehash 复核、Titan Bebop
  快照、真实 block 26713641 的多 maker 解码与 getBook/bbbo/quote、
  资产 2–5 stale lane、minLots 跳过/同价 tie/乱序 storage/零输出边界、
  anvil 的同块扣减 trace；模型对拍 324/324 + 真实快照 26/26。

## 生产试运行状态（2026-12-27）

本模块的验收门槛已通过：单测 24 passed、fork quote/swap + 7-swap/10-MakerFill
状态迁移通过、300s HTTP live `quotes_checked=30, mismatches=0`、StateSpace
titan_consumer 4 passed、StateSpace 已使用 parent-words baseline。
**可以进入影子/小流量试运行**，但不建议一次性放大。

仍未完全闭环：

1. 全量 `cargo test --lib` 仍有 8 个不在本次改动模块内的既有失败，CI 基线
   还没全绿（BopAmm 自身测试均通过）。
2. `Pricing`/Router 无 verified source，codehash 变化必须重对拍。
3. WS stream 可能滞后于 HTTP latest snapshot；生产接入建议以 HTTP latest snapshot
   为校准兜底并监控 WS lag。
4. Titan 同 target block 后续 sequence 与已应用 MakerFill 的竞态 guard 仍需
   持续观察（实现已有 dirty_block 拒绝同块覆盖）。

## 未完成 / 待确认

- `Pricing` / Router 无 verified source；codehash 变化必须重对拍。
- `0xf511b39f` 的 error 名称未知（非零 input 的零输出边界）；`slots[0]`
  最高 bit / level word 低 16 bits 语义未知（实测不参与报价）。
- Titan 同 target block 晚到第二份 snapshot 与已应用 MakerFill 的覆盖竞态
  （implementation.md §5.1，安全做法：同 block 不整只覆盖 / 拒绝）。
- Bebop REST/WS `/state` 的 stateBlock/targetBlock 字段仅按官方 quickstart
  文档记录，无 API key 未实采；接入时保存一份真实响应对拍。
- 跨 pair 不建独立 StateSpace pool，由两个 direct 池的路由或
  `quote_cross` 纯函数提供（数学与 BopAmm 两腿相同）；是否需要在
  dex-arbitrage pools_index 中加 cross 虚拟池待消费者对齐。
