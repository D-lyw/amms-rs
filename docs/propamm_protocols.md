# propAMM 协议集成总览

> 目的：新增/评审 propAMM 模块时，先回答「状态从哪来、本地要维护什么、
> 哪些东西没有事件、怎么兜底、怎么判失效」。不是替代各协议自己的
> `docs/<protocol>_internal.md`，而是它们的横向索引。

## 0. 先分清两类 AMM

传统 AMM（以 UniswapV3 为代表）是**事件完备**的：池子地址是真实合约地址，
`Swap/Mint/Burn` 等事件携带了报价所需的动态状态（tick、liquidity、fee growth
等），初始化一次 + 事件增量即可。真正需要异步 RPC 的是少量「没有事件」的字段
（治理费率、动态 fee、观察值），以及最后一道低频兜底（drift probe / maintenance
/ 完整 re-init）。

propAMM 不是一类东西。至少要分成：

| 维度 | 传统事件驱动 AMM | 事件/快照型 propAMM | oracle 流型 propAMM |
|---|---|---|---|
| 例子 | UniswapV3 | Caliber、BinaryFi、Elfomo | Fermi、Stelaxis、Tempest、Kipseli |
| 身份 key | 真实 pool address | 多为虚拟子池地址（pairId/合约派生） | 多为虚拟子池地址 |
| 主状态源 | 合约 events | XLayer flashblocks raw-tx / events / 周期快照 | Titan v2 `stateOverride`（lane / oracle feed） |
| 价格/流动性 | 事件完备 | 部分在 tx calldata、部分只在储备快照 | 链上看不到，只能由 Titan 流给出 |
| 新鲜度 | 通常不需要 | 字段水位 / deadline / 快照块 | **块/时间/slot 级 gate**（不能用 `last_synced_block` 当新鲜度） |
| 缺失主通道后 | 事件回填/重试 | 周期快照重锚 + rebase | 旧 quote 必须被 freshness 拒绝；链上 reconcile 只是修复“状态不一致”，通常不能证明下一块可报 |
| 失效条件 | paused/disabled 事件 | 黑名单、额度、deadline、暂停位 | paused、isActive、slot 过期、outflow cap、anchor=0 等 |

> **硬规则**：`last_synced_block` 只能做幂等去重 / 回卷保护，不是报价新鲜度。
> 新鲜度必须是流里带的字段水位（blockTag/timestamp/slot）或带字段水位的快照。

## 1. 核心关系矩阵

| 协议 | 定价模型 | 状态来源（主） | 本地主要状态 | 无事件 / 异步兜底 | 失效判断 | 详细文档 |
|---|---|---|---|---|---|---|
| **UniswapV3** | 集中流动性恒定乘积曲线（x*y=k，按 tick/流动性分片） | 事件：Swap/Mint/Burn 等；初始 RPC | slot0(sqrtPrice,tick,liquidity)、ticks、bitmap、fee growth | 动态 fee 等非事件项由周期刷新；低频 drift probe / maintenance 兜底 | 池存在/活跃即可报；按链上 tick 范围 | 本仓库 `uniswap_v3` 及通用维护逻辑 |
| **Caliber** (XLayer) | 离散 ladder 分段报价：`(x_i,y_i)` 段点逐段拼接，带 fee/window（非 x*y=k） | flashblocks raw-tx `batchUpdateParameters`（无状态事件）；Swap consumption；周期快照 | ladder、field0/field1、deadline、reserveX/Y、pos block、swap ledger | 周期对账（builder 默认 30s，可配）；快照批量 RPC；accumulated 用 ledger rebase | 每对 `deadline`、pos 块、pair 暂停位、储备等 | `caliber_prop_internal.md`、`caliber_prop_realtime_sync_design.md` |
| **BinaryFi** (XLayer) | 离散多档阶梯（sell ladder）；buy 单档线性 + 阶梯容量/金库封顶 | flashblocks raw-tx update calldata；Swap 事件（共享金库 ledger）；无 raw bytes 的 update → AsyncUpdate | price/offset/ladders、reserves、rates、buy_ladder_remaining、maxIn/Out、fee_account/blacklist | 周期快照（`with_binaryfi_sync_interval` / non-event 间隔，文档实测 ~15s）；`ReservesDeltaLedger` rebase-merge | maxIn/maxOut、reserve 门控、费用/黑名单、阶梯退化、时效 | `binaryfi_prop_internal.md` |
| **Elfomo** (XLayer) | 离散 orderbook 分段线性阶梯（per-asset ladder，宽度/偏离现算，vault 相关加宽） | flashblocks raw-tx `updatePrices`/profile；Router `ElfomoTrade` 金库 ledger；种子覆盖率自证 | price seed、ladder profile、vault 余额（orderbook 读时按余额重算） | 周期快照 45s；`merge_snapshot` 对 current 合并；`observe_block` 覆盖告警（不逐块 RPC） | 余额容量、seed 覆盖、时效等 | `2026-09-01_elfomo_prop_xlayer_research.md` |
| **Fermi** (Ethereum) | 状态驱动分段线性曲线：lane 中间价 + 金库失衡度 + c1/c2 分段插值（含 last-trade 同块校正） | Titan v2 stateOverride（lane price/meta）；Router `Swapped`（last-trade）；oracle PairActiveSet；ERC20 Transfer（vault） | lane(fairPrice,b,a,update_block)、pair_params、vault_balances、maxOutput、last_trade_word、active | `titan_consumer::reconcile_lanes`（默认 300s，可配）读 oracle lane；vault 账本由 Transfer 维护 | `lane_is_fresh`（update_block > processed_head）、PB price bounds、active、vault/容量 | `fermi_prop/design.md`、`fermi_prop/internal.md` |
| **Stelaxis** (Ethereum) | 离散 5-level piecewise-linear book（两方向各 5 档 discount/size） | Titan v2 stateOverride（registry lane 两 slot）；venue `Paused/Unpaused` 事件；`Swapped` 事件维护同块 used；无 vault 余额字段（只有 outflow cap，靠 reconcile 刷新） | anchor/blockTag/update_ts、两方向各 5×(discount,size)、quote_slot、paused、outflow caps、pair_sequence、same_block_sell/buy_used + used_block | Titan consumer 独立 5 分钟 reconcile（读 registry 2 slot + paused + 2×outflow）；next-block 报价不做周期快照；另有通用 maintenance coverage（可配） | blockTag == processed_head+1、blockTag 低位=block、timestamp=slot time、slot deadline；paused；anchor>0；outflow cap；same-block used 仅 `quote_target==used_block` 生效 | `stelaxis_prop/design.md`、`stelaxis_prop/internal.md` |
| **Goliath** (Ethereum) | 状态驱动整数定价（**不是离散 ladder**）：slot0 `p` + 库存 skew（两侧互为倒数形式）+ 规模冲击 `q/min(bal_base+Y, cap)` + 1e18 定点费；每一步 floor，`p_final` 受严格护栏 | **Titan v2 stateOverride**（`maker="Goliath"`, `quoteAddress=0x4367…`）→ `stateOverride[priceEngine].stateDiff[slot0]` + `assetPairs/pairSequences/slot/blockNumber`；`Swapped` 更新 vault 库存；updatePrice 无事件 | price/fee/expiry + `quote_slot/quote_block/pair_sequence` + `processed_head`、vault base/quote ledger、cap/price_min/max、`pair_listed`、last_synced_block | `init_batch`/maintenance 读 getVault→slot1→slot0→balanceOf 做 bootstrap；Swapped ledger rebase；**不再有 slot0 专用轮询** | `quote_is_fresh`：`quote_block == processed_head+1 && expiry > block_time(quote_slot)`，无 Titan 快照/过期→Err；price=0/amount=0/out>balance→0；`p_final` 越严格 (min,max) → revert；`pair_listed`；B_adj≥1e18/checked 溢出→Err | `goliath_prop/protocol.md`、`implementation.md`、`internal.md` |
| **Tempest** (Ethereum) | 离散累计 spread 阶梯：`num_bands`=1..8 个 band（live 实测 7/8），每档固定价 `mid*(1±spread)`、band 用累计 token0 size 边界；**不是 x*y=k 曲线**。有 ladder 上限 + vault 库存硬容量，超限 revert，无 partial fill | Titan v2 stateOverride（venue-target 的 PrioUpdateRegistry lane 2 slot）；venue `Swapped`（vault 余额 + 同块 laneFill 顺序 replay；旧块事件不污染当前 lane）；`OpenTakerAccessSet(bool)`；`Paused/Unpaused`；`Upgraded`；同块 laneFill 也由本地 simulate 推进 | `mid_scaled`、`num_bands`+bands[size_limit,spread]、lane_update_ts、lane_slot/block、pair_sequence、paused、open_taker_access、taker_is_allowed/blocked、vault balances、lane_fill0/1 + lane_fill_block | `init_batch` 读 laneFor + registry storage + vault balance；无专用周期 reconcile，**通用 maintenance coverage（可配）通过字段级 refresh 保留 live Titan lane，不再清 lane**；vault 不用 ERC20 Transfer 账本 | lane 窗口 T−3..T+12、lane_block 对 processed_head、paused；taker gate（blocked / !open && !allowed）；ladder 上限与 vault 余额；allowedTaker 价格档位（0.999） | `tempest_prop/protocol.md`、`implementation.md`、`internal.md` |
| **Kipseli** (Ethereum) | tier-discount 的**分段线性函数积分平均**（`k = avg ∫ g`）+ 库存路径积分偏斜；`q/2^25` 基准价，买方向加 chunk spread；**不是 ladder/CFMM**，且最终 `min(vault tokenOut)` | Titan v2 stateOverride（quoteEngine-target PUR lane 2 slot；slot1 4×64bit chunk）；**ERC20 Transfer**（token 合约，from/to==vault）维护 vault 余额（含 swap 与非 swap 转账）；**quoteWrapper swap 事件**（覆盖全部入口，含绕过 wrapper 的直接调用）推进 per-block `used[tokenIn]`；adjuster `BadPenaltySet`（全局）+ `CurveSet`（per-base A/B）动态参数 | `price_q25`/`spread`/`chunk_index`、五段 A/B 与 C/D、lane_update_ts/slot/block、pair_sequence、vault balances、adjuster A/T/caps/bad_penalty（A/bad 动态）、block_used0/1 + used_block | `init_batch` 读 engine tier/adjuster；链上 lane 仅作静态初始化；实时靠 Titan 状态流 + ERC20 Transfer + quoteWrapper swap 事件 + adjuster 事件；**通用 maintenance coverage（消费方默认360s，`Variant::sync_all_pools`→`batch::init_batch`）**；无专用 lane reconcile | `lane_update_ts == slotTime`、`lane_block == processed_head+1`；卖 base `balance+amount >= caps` →0；最终 vault cap；无 pause；`isActive` 的 listedTokens 不全，不能当 gate；used 仅同 block 有效，stage1=Stage0(used+amount)-Stage0(used) | `kipseli_prop/protocol.md`、`implementation.md`、`internal.md` |
| **TaurusFi (Tokka)** (Ethereum) — 已实现 | 5 档离散 ladder：`A = buy8(8) | sell8(8) | step(24)`，`step = A & 0xFFFFFF`（`step==0 → getParams()[0]`）；sell `p_i = mid-down-i*step`、buy `p_i = mid+up+i*step`，尾档 i=4 再 ∓`tail*step`，`tail = params[11]+params[12]`（USDC/USDT=10）；`p_i<=0` 的档丢弃；`D=10^(6+d0-d1)/X`；`F_bp=byte==0?10000:floor(byte*10000/255)`，`cap_out_i=bal_out*F_bp*w_i/(10000*Σw)`，`cap_in=ceil(cap_out*D/p)`/`ceil(cap_out*p/D)`；权重 sell=words[0..5]、buy=[8..13]（反事实确认，sum 低字节 sell / 高字节 buy）；不是 `hi/2^20` | **Titan v2 stateOverride**（venue=0x2086…；Registry lane 1 word；base/quote=getPool 方向）；venue `Swapped` → 同块 consumed；无 pause；vault 余额靠 `balanceOf` 或 ERC20 Transfer | lane word（headerTs/numSlots/buy8/sell8/step/tsMs/up/down/mid）+ weights + params[0,11,12] + consumed + quote_slot/block/pair_sequence + processed_head + vault_balances | Titan consumer 直连；getPool/getLiquidity/getParams 低频；无专用 reconcile；`Swapped` 路由/fan-out、vault 余额 ERC20 Transfer（扩展 `resolve_vault_transfer_targets`）、`attach_processed_head` 已接；**F 已闭式、无需校准** | `headerTs==block_time(slot)` 且 `numSlots==1`、target=processed_head+1；amount==0→`0x1f2a2005`；超容量→`0xbb55fd27` | `taurusfi_prop/protocol.md`、`internal.md`、`implementation.md` |
| **bopAmm (BopAmm)** (Ethereum) — 已实现 | **离散阶梯 orderbook（每 maker 5 bid + 5 ask 固定价档）**；**每 maker 内部按 storage 顺序，跨 maker 按当前 head 价 k-way merge**（不是全局排序/不是曲线）；每 maker 自己的 basePriceTicks/minLots；**per-maker minLots 不足 → 剔除该 maker 重算**；exact-in only；跨 pair = 卖→USDC→买 两腿；`numSlots = 1 + maker word 数`（当前 WETH 3–4 maker） | **Titan v2 stateOverride**（maker="Bebop", quoteAddress=BopAmm；stateDiff 在共享 PUR 的 laneBase(asset)+0..n）；同块 lane 扣减 ← **MakerFill**（per maker/per leg，跨 pair 两腿各有）；`Paused/Unpaused`；无 vault/累积 used | `asset_id` + asset config；book：`numSlots`、`updateTimestamp`、makers[](makerId/basePriceTicks/minLots/bids[5]/asks[5])；lane_slot/block、pair_sequence、paused、processed_head | `init_batch` 读 getAssetIds/getAssetConfig/paused；Titan snapshot 解码；无专用 reconcile；同块 `MakerFill` 扣减 `lots -= ceil(consumedBase/lotSize)`（header 不变）；`simulate_swap_mut` 同函数 | `lane_block == processed_head+1` 且 `updateTimestamp == block_time(slot)`；`paused`；无可行路径→InsufficientLiquidity；非零 input 零输出→revert；`isActive` 只 prove fresh（空 book 也 true，不 gate paused） | `bopamm_prop/protocol.md`、`implementation.md`、`internal.md` |


### 1.1 动态数据同步接线（2026-12-26 review）

**Titan/流只回答价格状态，不回答 vault 余额、同块用量、动态参数和 pause。**
这些字段必须单独有实时来源；当前主要来自链上事件，少量靠周期快照/维护兜底。
一笔接入必须同时成立：

1. `sync_events()` 有 topic；
2. `build_query_chunks` 的 `topic_addresses` 有 emitter 合约地址；
3. `StateSpace` 的 resolver 把非虚拟 key 的 log 路由到所有受影响的池子（共享 vault 要 fan-out）；
4. 池内 `sync()` 真的更新字段（并推进同块 used/laneFill）；
5. 漏事件/直接转账/改参有锚定块 S 的快照兜底（不能用 `last_synced_block` 判新鲜）。

**只写 `sync_events` 不算接入**：它只把 topic 放进全局 topic union；emitter 地址不在
query chunk 白名单时，日志永远收不到；没有任何 resolver 时，即使收到也会被静默丢弃。

| 协议 | 非 Titan 动态字段（事件源） | 地址 / resolver 现状 | 缺口 / 结论 |
|---|---|---|---|
| **Fermi** | `vault_balances` ← ERC20 `Transfer`（token 合约，vault 为 from/to）；`last_trade_word`/`last_trade_rev_word` ← Router `Swapped`；`active` ← Oracle `PairActiveSet` | **2026-12-26 修复**：query chunk 补 `router_address` / `oracle_address` / `token_a` / `token_b`；新增 `resolve_fermi_targets`（Swapped / PairActiveSet）和共享 `resolve_vault_transfer_targets`（Fermi + Kipseli 并集） | 之前只有 `sync_events`、没有地址和 resolver → 事件永不进池；`titan_consumer::reconcile_lanes` 只读 lane，vault/active/last_trade 原本只能 init/maintenance。修复后 vault 用 Transfer 权威账本（`Swapped` 不双记）。无专用 vault 周期 reconcile（通用 maintenance 可重锚）。 |
| **Stelaxis** | `paused` ← venue `Paused`/`Unpaused`；`same_block_*_used` ← venue `Swapped`；`outflow_cap_token0/1` 无专属事件（300s reconcile）；**没有 vault 余额字段** | venue 进 query 地址；`resolve_stelaxis_targets` 已接 | 已接；outflow cap 最长 300s 滞后（设计已说明）；不适用 vault 余额事件。 |
| **Tempest** | `vault_balance0/1` ← venue `Swapped`；`paused` ← `Paused/Unpaused`；`open_taker_access` ← `OpenTakerAccessSet`；`Upgraded` → Resync；`lane_fill` 由真实 `Swapped` 顺序 replay + 本地 simulate 推进；`taker_is_allowed/blocked` 是调用方配置 | venue 进 query 地址；`resolve_tempest_targets` 已接 | vault 只跟 `Swapped`，不跟 ERC20 `Transfer`（非 swap 的转账/管理员操作只能靠通用 maintenance 的 `balanceOf`）；`allowedTaker/blockedTaker` 集合变更未跟踪；通用 maintenance 走字段级 refresh 保留 live lane，无专用周期 reconcile（按数据是否非事件源决定，不额外上 timer）。 |
| **Kipseli** | `vault_balance0/1` ← **ERC20 `Transfer`**（token 合约，from/to==vault，含 swap 结算 + 非 swap 直接转账）；同块 `used[tokenIn]` ← **quoteWrapper swap 事件**；`slippage_a/b` ← `CurveSet`；`bad_penalty_in_1m` ← `BadPenaltySet`；tier/target/caps/minSlippage/decimals/quoteWrapper+propAMM 地址 仅 init+maintenance（无事件） | `token0`+`token1`+`quote_wrapper`+`adjuster` 进 query 地址；Transfer 走 `resolve_vault_transfer_targets`（与 Fermi 同一个并集 resolver），`resolve_kipseli_targets` 按 `quote_wrapper` / adjuster 路由（2026-12-26 修复，原来只路由 wrapper `Swapped`） | vault 余额覆盖全部 swap 结算与非 swap 直接转账；quoteWrapper 事件只改 used、不再改余额（防与 Transfer 双计）；wrapper `Swapped` 不再订阅；`setQuote`/`setPropAMM` 无事件，换地址只能 maintenance 发现；无专用 lane reconcile。 |
| **Goliath** | vault `balance_ledger` ← router `Swapped`（ledger rebase）；`price_engine`/`vault` 地址与 caps 仅 init/maintenance（无事件） | router 进 query 地址 + `resolve_goliath_targets` | vault 只用 `Swapped`（不是 Transfer），非 swap 转账靠快照 rebase；已随 v1.30.0 合入 main。 |
| **bopAmm**（已实现） | 报价 book ← Titan stateOverride（maker=Bebop）；同块 lots 扣减 ← **BopAmm `MakerFill`**（per maker、per leg；跨 pair 两条 USDC 腿的 MakerFill 分别更新两个 asset 池）；`paused` ← `Paused`/`Unpaused`；config/paused 初始值 ← init/maintenance。**不用 `Swapped` 做扣减**（不含中间 USDC） | 已接：query address 加 BopAmm；`resolve_bopamm_targets`（MakerFill 按 token 对过滤；Paused/Unpaused 广播）；`sync_events`=[MakerFill, Paused, Unpaused]；`attach_processed_head` / titan consumer 均已接 | 无 vault / 无累积 used；MakerFill 的 tokenIn/tokenOut 是每腿的 USDC↔asset 口径，可直接按 maker 的 storage 队列扣 lots；同 block 才应用（log.block == lane_block）；`dirty_block` 同 target block snapshot 守卫 |


### 0.1 定价模型分类（补充，不能省略）

状态来源说明“价格怎么更新”，**不代表价格本身是什么数学形状**。至少区分：

- **连续曲线/CFMM**：UniswapV3 的集中流动性 `x*y=k`，价格随 tick 连续变化，可做连续曲线优化。
- **状态驱动分段线性曲线**：Fermi 的 lane 中间价经金库失衡度、c1/c2 分段插值得到有效价格；不是离散挂单阶梯。
- **状态驱动整数定价**：Goliath 的 `p_final` 是 `p × skew × (1e18 ± B_adj)` 的
  逐项 floor 结果；随 amount 连续变化（不是离散档位），但 `skew` 的 `diff` 取
  **ceil**、`p_final` 走严格护栏、库存/护栏边界会引入硬 revert/0。
- **离散阶梯 / 分段 ladder**：Caliber、BinaryFi、Elfomo、Stelaxis、Tempest。这些协议的内部是有限档位/段点；随金额增加会跨档，档内可用固定/线性报价。**不能当 Uniswap 曲线做连续优化**。
  Tempest 尤其如此：整数 token0 的 band 边界 + spread 均离散，容量耗尽或超出 vault 时
  链上会 revert（`InsufficientLiquidity` / `InsufficientVaultLiquidity`），不是曲线上的无穷小点。
- **bopAmm 的离散阶梯是「per-maker storage FIFO + 跨 maker k-way merge」**：
  不是全局按价格排序；每 maker 的 head 价之间取最优（同价按 header 顺序），
  maker 自己的档位按 storage 顺序；每 maker 有独立 minLots，成交 lots 不足时
  剔除该 maker 并用剩余 maker 重算（不是整笔立刻 InsufficientLiquidity）。
  每档固定价、整数 floor；同块扣减是 per-level `ceil(consumed/lotSize)`。
  与上面普通 ladder 的差别是**多 maker 状态/丢弃语义**（不能当单本排序书）。
- **分段函数积分平均 / 库存路径积分**：Kipseli 的 tier-discount 是一个 5 点分段线性
  函数在 `[0,amount]` 上的平均（不是 lookup 档位），adjuster 再对成交前后 vault
  balance 路径积分；买/卖跨 target 时必须分段积分，不能只取中点或当成 Uniswap 曲线。
- 评价本地 Aggregator / golden-section 等优化器时，必须按**实际离散函数 + 定义域/容量边界**
  建模；连续单调假设在容量边界和 `quoteExactOut` 上会给出错误结果。


## 2. 两类 propAMM 的核心差异（实现时的检查点）

### 2.1 事件/快照型（Caliber / BinaryFi / Elfomo）

- 主通道：flashblocks raw-tx（`batchUpdateParameters` / `update` calldata）或事件。
  **calldata 往往比事件重要**：如 Caliber 无状态事件；BinaryFi 的 price/ladder 在
  calldata 的 7 word 里；Elfomo 的 price seed 也在 calldata 中。
- 报价状态很多不是「链上持久化可直接读」：Elfomo orderbook 是 seed+vault 的纯函数；
  BinaryFi/Caliber 有由事件累计的 ledger/reserve。
- 必须把所有**没有事件的字段**列入周期快照（额度、上限、暂停/黑名单、fee、储备）。
- 累积量不要整只覆盖：用 ledger/rebase；快照锚定显式块 S，按字段水位应用。
- 事件遗漏要靠「周期快照 + 字段水位 + rebase」收敛；`last_synced_block` 不能用于
  判断字段新不新。

### 2.2 oracle 流型（Fermi / Stelaxis / Tempest / Kipseli / Goliath）

- 报价状态（价格、档位、anchor）**不经事件**，只能由 Titan `stateOverride`
  给出；链上 `eth_call quote` 能验证的是同一块的状态，不能证明“下一块”的状态。
- 新鲜度字段是**块内数据**：Fermi 是 `update_block > processed_head`；Stelaxis 是
  `blockTag == head+1` + `updateTimestamp == slot time` + slot deadline。
  两者的 gate 不同，不能直接套。
- 链上 `reconcile`（读 storage）只能做**状态一致性/一致性修复**，不能当作新的
  报价源：链上 lane 往往是旧块，`quote` 会因过期拒绝。**流断时 gate 会拒绝旧报价，
  这是正确行为；不要为了“继续报价”而绕过 gate。**
- 周期对账的级别不需要和传统池子一样高：主报价由 Titan 流更新，快照/对账只防
  “状态不一致”。Stelaxis 的 5 条 lane × (2 slot + paused + 2 outflow) 读取量大，
  故用 5 分钟独立 interval；Fermi 仍用 `TitanPammStreamConfig.reconcile_interval`
  默认 300s（每 pair 只读 2 slot；且它只读 lane，不读 vault 余额）。
- Tempest 也属于 oracle 流型：lane 新鲜度窗口 `update_ts ∈ [T−3,T+12]`，报价按
  `allowedTaker(msg.sender)` 分档（true=out0，false=floor(out0*999/1000)）；价格准入是
  blockedTaker→(openTakerAccess || allowedTaker)，但 open 开关只 gate，不改价格。
  同块 `laneFill` 是累计 token0 消耗的偏移（24-bit×10^exp），`simulate_swap_mut`
  必须推进它；换块/Titan snapshot 重置。容量不足必须返回 None/Err，不能截断。
- **Kipseli 也是 oracle 流型**：wrapper 的 `quote` 只在 `block.timestamp` 与 PUR
  `updateTimestamp` **完全相等**可用（MAX_UPDATE_AGE=LEAD=0），状态是共享 lane
  两 slot、4 个 chunk（WETH/WBTC/USDT/cbBTC）。quote 先由 `q/2^25` 与 5 段 tier
  积分算 stage1，再由 `adjustToBalance` 对前后余额路径积分；卖 base 的
  `balance+amount>=caps` 直接 0，最后 `min(tokenOut.balanceOf(vault))`。
  snapshot 里无 laneFill 字段，但 quoteEngine 另有 per-block
  `used[tokenIn]`（**quoteWrapper swap 事件**的 `amountIn` 推进；wrapper
  `Swapped` 不完整、不再作为账本来源），vault 余额由 **ERC20 `Transfer`**
  权威账本维护；此外 adjuster 的
  `BadPenaltySet`（badPenalty 全局）和 `CurveSet`（per-base A/B）会动态改报价斜率，
  必须同步事件，不能把 init 参数当常量。
  不能沿用 Tempest 的 ±时间窗口；`isActive` 因 `listedTokens` 只有 WETH/WBTC 而不可信。
- **Goliath 也是 Titan v2 stateOverride 型**（2026-12-25 复核，Titan
  `titan_getPammVenues` 有 `maker="Goliath"`/`quoteAddress=router`）：
  `stateOverride[priceEngine].stateDiff[slot0]` 是目标块 `price|fee|expiry`，
  `assetPairs`/`pairSequences`/`slot`/`blockNumber` 随帧给 per-pair 守卫。
  `quote_is_fresh = quote_block == processed_head+1 && expiry > block_time(slot)`；
  链上 latest slot0 是旧块值，只在 init/maintenance bootstrap 用，**不能当
  next-block 报价**。它的定价是库存 skew + 规模冲击的整数公式（不是 ladder）。
  余额来自 `Swapped` → ledger；没有专用 slot0 轮询任务。
- propAMM 的失效条件通常不止 `paused`：`isActive`、blockTag/timestamp 过期、
  anchor 为零、outflow cap 为零/超额、容量耗尽等，都要在 `simulate_swap*` 和
  `has_sufficient_liquidity` 一起 gate。
- **同块 used**：Titan 快照是下一块，`used=0`。链上同块在已经有 swap 时 quote 会
  预扣该块累计 token0 用量；如果需要同块/多笔模拟，必须像 Fermi / Stelaxis /
  Kipseli 一样从覆盖全部入口的 swap 事件维护用度（Kipseli 是 quoteWrapper swap
  事件，而不是只覆盖 wrapper 的 `Swapped`），否则只能声明“next-block only”。

## 3. 接入新 propAMM 的最小检查表

1. **Key**：真实池地址还是虚拟地址？虚拟地址公式必须和 poolindex 落库逐字节一致
   （例：Stelaxis = `keccak256(abi.encode("StelaxisProp", router, sorted(token0), token1))`）。
   `new` 必须能填入，`virtual_address` 初始化必须不依赖 `getPairs()` 顺序。
2. **主状态源**：events / raw-tx / Titan stateOverride / 周期快照。每种状态字段都
   有来源和读取路径。
3. **新鲜度 gate**：字段 watermark / block+timestamp / slot deadline；绝不使用
   `last_synced_block` 判新鲜。
4. **无事件字段**：列出并配异步刷新或周期 reconcile；算清每 tick RPC 次数。
5. **累积量**：是否需要 ledger/rebase（储备、vault 余额）；不要用快照整只覆盖。
6. **失效状态**：paused / isActive / 额度 cap / blacklist / deadline / anchor 等。
   失效必须让 `simulate_swap`、`has_sufficient_liquidity` 和价格函数一致拒绝。
7. **事件路由（四件套，缺一不可）**：`sync_events` 有 topic → emitter 地址进
   `build_query_chunks` 的 `topic_addresses`（**token 合约也要进**）→
   `StateSpace` 的 resolver 把非虚拟 key 的 log 路由到所有受影响的共享池 →
   池内 `sync()` 真更新字段。只加 `sync_events` 不够：地址不在白名单永远收不到，
   收到但无 resolver 会被静默丢弃（Fermi、Kipseli 都踩过）。
8. **更新入口**：`new()` + `with_amms()` 路径下 `init_batch` 是否补齐全部字段；
   `with_amms` 后 `processed_head` 是否已绑定。
9. **测试**：固定块 quote 对拍、真实 swap（`debug_traceTransaction` 的 swap 返回值）、
   失效事件实测（fork/主网 trace）、长跑 WS/漂移、快照/水位回归。

## 4. 当前实现状态摘要（2026-12-26 review 更新）

- **Fermi**：Titan v2 + 300s lane reconcile；last-trade 同块校正（`Swapped`）已实现；
  2026-12-26 修复 StateSpace 事件接线（此前 `sync_events` 有 Transfer/Swapped/
  PairActiveSet，但 query 地址缺 router/oracle/token、没有 resolver → 事件从未进池；
  现在补 `resolve_fermi_targets` 与 Transfer 的并集 resolver）。历史 1800 块漂移/长程
  测试通过，但那不能替代事件接线回归（新增 `tests/fermi_prop/event_routing.rs`）。
- **Caliber**：flashblocks raw-tx + 合并快照；30s（可配）reconcile；ledger rebase。
- **BinaryFi**：三层事件/raw-tx/快照；`ReservesDeltaLedger`；周期快照可配（文档
  实测 ~15s）。
- **Elfomo**：raw-tx 主通道 + `ElfomoTrade` vault ledger；45s 周期快照；覆盖率自证。
- **Stelaxis**：Titan lane + Swapped 同块 used + Paused 事件路由；独立 300s
  reconcile；13 个单测、固定块 56 组对拍、真实 swap 返回、pause mainnet trace /
  anvil fork、5min WS 通过（见 `stelaxis_prop/internal.md` §13）。
  不能把它当作已经具备 Stelaxis/Fermi 同级的兜底。
- **Tempest**（v1.28.0）：Titan v2 registry lane + Swapped vault 账本 +
  `OpenTakerAccessSet/Paused/Upgraded` 事件路由；simulate 包括 allowedTaker 档位、
  laneFill 同块偏移、taker gate、ladder/vault 硬容量（超限 None/Err，无 partial fill）；
  13 个单测、block26698264 四笔真实 swap fork 逐位一致、5min live Titan WS
  （62 snapshots / 108 quotes / 0 mismatch）。**无专用周期 reconcile**；有通用
  maintenance coverage（消费方配置）→ `init_batch` 重读 vault/lane/paused 并清 lane；
  vault 仍只靠 venue `Swapped`、不用 ERC20 Transfer 账本；链上同块 laneFill 的 event
  回放未接入（详见 §1.1）。
- **Kipseli**（v1.29.0，Ethereum 主网）：quoteEngine-relative tier integral +
  adjuster path-integrated inventory skew + vault min cap + per-block
  `used[tokenIn]` stage-difference；Titan lane apply + **ERC20 Transfer** 维护 vault
  余额 + **quoteWrapper swap 事件**（全部 swap 入口）维护 used + adjuster
  `BadPenaltySet`/`CurveSet` 动态参数事件。33 个单测；四 token 26 点
  snapshot 对拍；10/10 fork 真实 swap；same-block used 3 点真实 quote；
  300s live Titan WS（67 snapshots / 192 quotes / 0 mismatch）。
  已接通用 maintenance coverage（默认360s，`sync_all_pools`→`init_batch`），
  无专用 lane reconcile。
- **Goliath**（2026-12-25，v1.30.0 已合入 main）：**Titan v2 stateOverride 报价主源**
  （`maker="Goliath"`, `quoteAddress=router`；`assetPairs/pairSequences/slot/
  blockNumber` + `quote_block==processed_head+1` / `expiry>block_time(slot)`
  freshness gate）+ `Swapped` 库存 ledger（checkpoint+redo rebase）；`diff=(abs+1)/2`
  的 ceil 修正与 `p_final` 严格护栏按链上调齐；32 个单测 + 3 个 StateSpace/
  fork 测试 + Titan venue slot0/sequence/freshness 单测 + 固定 block 26,693,492
  的 archive `init_batch`/quote 对拍；mainnet fork block 26,693,489 的
  **8/8**（4 pair × 双向）真实 swap 返回逐位一致；300s Titan listen
  **168 quote check / 0 mismatch / 8 pair-dirs**。链上 exact-out 不存在
  （模块不实现）；没有 Titan 快照或快照过期时拒绝报价，不用链上旧 slot0 充数。
  2026-12-28 修复：新增 `chain_snapshot_block` 字段水位，maintenance
  coverage / pending Resync 走「锁外 `fetch_snapshot_at` → 锁内 current
  existing 字段级 merge」，`Swapped` 推高 `last_synced_block` 不再挡掉 reconcile；
  maintenance 快照也不再无条件清空较新的 Titan 报价。
  query 地址和 `resolve_vault_transfer_targets`）；`MaxBalanceSet`/`TokenCapSet`/
  `PairRemoved` 等管理事件尚未接入 `sync_events`，只靠通用 maintenance 重读。
  `init_batch`；价格来自 Titan oracle stateDiff；无周期 reconcile。

## 5. 合约版本指纹（2026-12-25 补录）

**之前的问题：文档只记了合约地址/锚点 block，没记可逐字节复核的 runtime
codehash；而 quote 公式是对那一版 bytecode 逆向的。** 现在统一补录在
[`propamm_versions.md`](propamm_versions.md)：记录 `keccak256(runtime bytecode)`、
长度、anchor block、proxy → implementation；后续任一 hash 变化即触发该协议重审。
**proxy 不能只看自身 hash**（Stelaxis venue、Tempest venue/vault、Kipseli 可选
Router 都是 proxy）。

各协议核心快速索引：

| 协议 | 锚点 block | 核心 codehash（完整表/地址见指纹文档） |
|---|---:|---|
| Fermi | 26678637 | Oracle `0x4187f702363d2fdf0bdb41e09cbce6a80a2c1c5444f3f7dd506dd7e4cc45f0dc` |
| Stelaxis | 26697956 | venue impl `0x3c862f988d985ad57bace1d9d1d659ec37b946f7c8decf260ae5fb8865e95c79`；oracle `0x98ac3ce95feebea3451fa8e65986ff39f2bc54f72ead8e631d3565f64982d9ff` |
| Tempest | 26698264 | venue impl `0xe2615b7de2b13b48c200a788b779f061fadc88f624aff4a0b0a68b0b847989ce` |
| Goliath | 26693492 / 26705743 | router `0xe3dfb475308cc6f75387b72e95be6eb958849ca79ac6df51ba0f49f6455b3b7c`；USDC/WETH engine `0xbc5f37fb3e892dce631af6fbc9e3dfdd5986d4b0282c45dc896efd2d77b6a110` |
| Kipseli | 26700137/26705255/26705588 | wrapper `0x0e49b5535b70ad8efcd7c0f074e9c3bb32807d1e3b0356989153610f2442edbd`；quoteEngine `0x6e3812b45a8cea68bfc666a3bfaaff6b633c35368a57c643341d6f2427e508a3`；adjuster `0x5876cc10a8e2a9590b459805a2858324b45efcd11d8bfee3ff33be242cdd0b90` |
| Caliber | 66309105 | engine `0x7427cb26ede13aeb491643ba904fef7386f94bbb73c56ce78ef6673f45a8a618` |
| BinaryFi | 68366610（旧文 67302528 无 code，⚠） | router `0x4081fd24cda1ed9986beb03dca1c17725fe606b50e3c36529b9d50802997a638`；engine `0xb88879ba84a037eedccdfff9434b12c63110478784fe873665eb2e32ebf8f8ef` |
| Elfomo | 69452472 | Router `0x77e8a37f1ac5d18f18180099db4f625971512f38fdabe54eda56e70a9d05c802`；Factory impl `0x1bbef0ded71f25302d1fe5d72ee17fb5498ccf6470e611286c4388ee7aee5b2f` |

**维护动作**：升级后先比对 `docs/propamm_versions.md`；hash 变了就重跑该模块
固定块对拍、fork swap、live。Kipseli 的源码/编译器/部署信息另见
[`kipseli_prop/protocol.md`](kipseli_prop/protocol.md) §1.1。
另外补录时发现 **BinaryFi 旧锚点 block 67302528 对当前 Router/Engine 地址
eth_getCode 为空**，两地址从 block 68366609/68366610（2026-08-19）才有 code；
该旧 anchor 不能再作为当前验证基线（详见指纹文档 §2）。
