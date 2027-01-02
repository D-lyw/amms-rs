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
| **Caliber** (XLayer) | 离散 ladder 分段报价：`(x_i,y_i)` 段点逐段拼接，带 fee/window（非 x*y=k） | flashblocks raw-tx `batchUpdateParameters`（无状态事件）；Swap consumption；周期快照 | ladder、field0/field1、deadline、reserveX/Y、pos block、swap ledger | 周期对账（builder 默认 30s，可配）；快照批量 RPC；accumulated 用 ledger rebase | 每对 `deadline`、pos 块、pair 暂停位、储备等 | `caliber_prop/internal.md`、`caliber_prop/realtime_sync_design.md` |
| **BinaryFi** (XLayer) | 离散多档阶梯（sell ladder）；buy 单档线性 + 阶梯容量/金库封顶 | flashblocks raw-tx update calldata；Swap 事件（共享金库 ledger）；无 raw bytes 的 update → AsyncUpdate | price/offset/ladders、reserves、rates、buy_ladder_remaining、maxIn/Out、fee_account/blacklist | 周期快照（`with_binaryfi_sync_interval` / non-event 间隔，文档实测 ~15s）；`ReservesDeltaLedger` rebase-merge | maxIn/maxOut、reserve 门控、费用/黑名单、阶梯退化、时效 | `binaryfi_prop_internal.md` |
| **Elfomo** (XLayer) | 离散 orderbook 分段线性阶梯（per-asset ladder，宽度/偏离现算，vault 相关加宽） | flashblocks raw-tx `updatePrices`/profile；Router `ElfomoTrade` 金库 ledger；种子覆盖率自证 | price seed、ladder profile、vault 余额（orderbook 读时按余额重算） | 周期快照 45s；`merge_snapshot` 对 current 合并；`observe_block` 覆盖告警（不逐块 RPC） | 余额容量、seed 覆盖、时效等 | `2026-09-01_elfomo_prop_xlayer_research.md` |
| **Fermi** (Ethereum) | 状态驱动分段线性曲线：lane 中间价 + 金库失衡度 + c1/c2 分段插值（含 last-trade 同块校正） | Titan v2 stateOverride（lane price/meta）；Router `Swapped`（last-trade）；oracle PairActiveSet；ERC20 Transfer（vault） | lane(fairPrice,b,a,update_block)、pair_params、vault_balances、maxOutput、last_trade_word、active | 周期 reconcile 只更新 pair_params/maxOutput/vault 余额（vault 用绝对快照 + Transfer ledger 校准）；lane 是 Titan 主源，active/last_trade 是事件主源，decimals/地址不周期写入 | `lane_is_fresh`（update_block == processed_head+1）、PB price bounds、active、vault/容量 | `fermi_prop/design.md`、`fermi_prop/internal.md` |
| **Stelaxis** (Ethereum) | 离散 5-level piecewise-linear book（两方向各 5 档 discount/size） | Titan v2 stateOverride（registry lane 两 slot）；venue `Paused/Unpaused` 事件；`Swapped` 事件维护同块 used；无 vault 余额字段（只有 outflow cap，靠 reconcile 刷新） | anchor/blockTag/update_ts、两方向各 5×(discount,size)、quote_slot、paused、outflow caps、pair_sequence、same_block_sell/buy_used + used_block | 周期 reconcile 只更新 2×outflow cap；lane 是 Titan 主源，paused 是事件主源，same-block used 是 Swapped 事件；next-block 报价不做周期快照，maintenance 仍作最终兜底 | blockTag == processed_head+1、blockTag 低位=block、timestamp=slot time、slot deadline；paused；anchor>0；outflow cap；same-block used 仅 `quote_target==used_block` 生效 | `stelaxis_prop/design.md`、`stelaxis_prop/internal.md` |
| **Goliath** (Ethereum) | 状态驱动整数定价（**不是离散 ladder**）：slot0 `p` + 库存 skew（两侧互为倒数形式）+ 规模冲击 `q/min(bal_base+Y, cap)` + 1e18 定点费；每一步 floor，`p_final` 受严格护栏 | **Titan v2 stateOverride**（`maker="Goliath"`, `quoteAddress=0x4367…`）→ `stateOverride[priceEngine].stateDiff[slot0]` + `assetPairs/pairSequences/slot/blockNumber`；`Swapped` 更新 vault 库存；updatePrice 无事件 | price/fee/expiry + `quote_slot/quote_block/pair_sequence` + `processed_head`、vault base/quote ledger、cap/price_min/max、`pair_listed`、last_synced_block | 周期 reconcile 只更新 vault 余额（ledger rebase）与无事件的 vault/priceEngine/cap/guard/pair_listed（owner 可热替换）；Titan price/fee/expiry 不做周期快照；**不再有 slot0 专用轮询** | `quote_is_fresh`：`quote_block == processed_head+1 && expiry > block_time(quote_slot)`，无 Titan 快照/过期→Err；price=0/amount=0/out>balance→0；`p_final` 越严格 (min,max) → revert；`pair_listed`；B_adj≥1e18/checked 溢出→Err | `goliath_prop/protocol.md`、`implementation.md`、`internal.md` |
| **Tempest** (Ethereum) | 离散累计 spread 阶梯：`num_bands`=1..8 个 band（live 实测 7/8），每档固定价 `mid*(1±spread)`、band 用累计 token0 size 边界；**不是 x*y=k 曲线**。有 ladder 上限 + vault 库存硬容量，超限 revert，无 partial fill | Titan v2 stateOverride（venue-target 的 PrioUpdateRegistry lane 2 slot）；venue `Swapped`（vault 余额 + 同块 laneFill 顺序 replay；旧块事件不污染当前 lane）；`OpenTakerAccessSet(bool)`；`Paused/Unpaused`；`Upgraded`；同块 laneFill 也由本地 simulate 推进 | `mid_scaled`、`num_bands`+bands[size_limit,spread]、lane_update_ts、lane_slot/block、pair_sequence、paused、open_taker_access、taker_is_allowed/blocked、vault balances、lane_fill0/1 + lane_fill_block | 周期 reconcile 只更新 vault 余额（绝对快照校准；Swapped 不覆盖非 swap/WETH 存取）；lane 是 Titan 主源，paused/open_taker/lane_fill 是事件主源；vault 仍不用 ERC20 Transfer 账本；maintenance 仍作最终兜底 | lane 窗口 T−3..T+12、lane_block 对 processed_head、paused；taker gate（blocked / !open && !allowed）；ladder 上限与 vault 余额；allowedTaker 价格档位（0.999） | `tempest_prop/protocol.md`、`implementation.md`、`internal.md` |
| **Kipseli** (Ethereum) | tier-discount 的**分段线性函数积分平均**（`k = avg ∫ g`）+ 库存路径积分偏斜；`q/2^25` 基准价，买方向加 chunk spread；**不是 ladder/CFMM**，且最终 `min(vault tokenOut)` | Titan v2 stateOverride（quoteEngine-target PUR lane 2 slot；slot1 4×64bit chunk）；**ERC20 Transfer**（token 合约，from/to==vault）维护 vault 余额（含 swap 与非 swap 转账）；**quoteWrapper swap 事件**（覆盖全部入口，含绕过 wrapper 的直接调用）推进 per-block `used[tokenIn]`；adjuster `BadPenaltySet`（全局）+ `CurveSet`（per-base A/B）动态参数 | `price_q25`/`spread`/`chunk_index`、五段 A/B 与 C/D、lane_update_ts/slot/block、pair_sequence、vault balances、adjuster A/T/caps/bad_penalty（A/bad 动态）、block_used0/1 + used_block | 周期 reconcile 只更新 vault 余额、listedTokens/chunk_index、target/caps/minSlippage/tier；A/B/badPenalty/used 是事件主源，lane 是 Titan 主源；chunk 变化清旧 lane；maintenance 仍作最终兜底 | `lane_update_ts == slotTime`、`lane_block == processed_head+1`；卖 base `balance+amount >= caps` →0；最终 vault cap；无 pause；`isActive` 的 listedTokens 不全，不能当 gate；used 仅同 block 有效，stage1=Stage0(used+amount)-Stage0(used) | `kipseli_prop/protocol.md`、`implementation.md`、`internal.md` |
| **TaurusFi (Tokka)** (Ethereum) — 已实现 | 5 档离散 ladder：`A = buy8(8) | sell8(8) | step(24)`，`step = A & 0xFFFFFF`（`step==0 → getParams()[0]`）；sell `p_i = mid-down-i*step`、buy `p_i = mid+up+i*step`，尾档 i=4 再 ∓`tail*step`，`tail = params[11]+params[12]`（USDC/USDT=10）；`p_i<=0` 的档丢弃；`D=10^(6+d0-d1)/X`；`F_bp=byte==0?10000:floor(byte*10000/255)`，`cap_out_i=bal_out*F_bp*w_i/(10000*Σw)`，`cap_in=ceil(cap_out*D/p)`/`ceil(cap_out*p/D)`；权重 sell=words[0..5]、buy=[8..13]（反事实确认，sum 低字节 sell / 高字节 buy）；不是 `hi/2^20` | **Titan v2 stateOverride**（venue=0x2086…；Registry lane 1 word；base/quote=getPool 方向）；venue `Swapped` → 同块 consumed；无 pause；vault 余额靠 `balanceOf` 或 ERC20 Transfer | lane word（headerTs/numSlots/buy8/sell8/step/tsMs/up/down/mid）+ weights + params[0,11,12] + consumed + quote_slot/block/pair_sequence + processed_head + vault_balances | 周期 reconcile 只更新 weights/params/priceScale/defaultStep 与 vault 余额；lane/consumed 是 Titan/Swapped 主源；`Swapped` 路由/fan-out、vault 余额 ERC20 Transfer、`attach_processed_head` 已接；**F 已闭式、无需校准** | `headerTs==block_time(slot)` 且 `numSlots==1`、target=processed_head+1；amount==0→`0x1f2a2005`；超容量→`0xbb55fd27` | `taurusfi_prop/protocol.md`、`internal.md`、`implementation.md` |
| **Metric** (Ethereum) — 已实现 | bin-walk 订单簿（slot0 + binStates/binTotals）+ provider 分层塑形：`PriceProviderV1`、`AnchoredPriceProvider`（anchor band + source mid±spread）、`NoExpiryHalfSpread`；exact-in/exact-out 与合约 partial-fill 语义一致 | 池状态：池事件 → Resync 整池重读 / maintenance；oracle 读数：Titan v2 stateDiff + 独立 30s chain reconcile；provider/source 参数：初始化 + 独立 reconcile | immutables、bins/slot0/binTotals、decimals、provider/source、oracle_readings/guards、venue_sequences、last_slot/block、target_block_time | 通用 maintenance + Metric 专属 30s provider/oracle reconcile；链上 reconcile 只补 provider/oracle，不推进报价目标块；unsupported provider 初始化拒绝、不路由 | `quote_is_fresh`（Titan/整池快照目标块 ≥ processed + 墙钟）+ oracle staleness/priceGuard + paused + supported provider；exact-in/exact-out 可能 partial fill，调用方需检查实际 `amount_out` | `metric_prop_internal.md` |
| **bopAmm (BopAmm)** (Ethereum) — 已实现 | **离散阶梯 orderbook（每 maker 5 bid + 5 ask 固定价档）**；**每 maker 内部按 storage 顺序，跨 maker 按当前 head 价 k-way merge**（不是全局排序/不是曲线）；每 maker 自己的 basePriceTicks/minLots；**per-maker minLots 不足 → 剔除该 maker 重算**；exact-in only；跨 pair = 卖→USDC→买 两腿；`numSlots = 1 + maker word 数`（当前 WETH 3–4 maker） | **Titan v2 stateOverride**（maker="Bebop", quoteAddress=BopAmm；stateDiff 在共享 PUR 的 laneBase(asset)+0..n）；同块 lane 扣减 ← **MakerFill**（per maker/per leg，跨 pair 两腿各有）；`Paused/Unpaused`；无 vault/累积 used | `asset_id` + asset config；book：`numSlots`、`updateTimestamp`、makers[](makerId/basePriceTicks/minLots/bids[5]/asks[5])；lane_slot/block、pair_sequence、paused、processed_head | 周期 reconcile 只更新 asset config（tick/lot/assetMinBase）；Titan snapshot 解码 book；paused 是事件主源；同块 `MakerFill` 扣减 `lots -= ceil(consumedBase/lotSize)`（header 不变）；`simulate_swap_mut` 同函数 | `lane_block == processed_head+1` 且 `updateTimestamp == block_time(slot)`；`paused`；无可行路径→InsufficientLiquidity；非零 input 零输出→revert；`isActive` 只 prove fresh（空 book 也 true，不 gate paused） | `bopamm_prop/protocol.md`、`implementation.md`、`internal.md` |
| **Jolt** (Ethereum) — 已实现 | 连续整数冲击模型（带平方根与库存反馈，token0→token1 含大额分支；**不是 ladder/CFMM**）；exact-in / exact-out | Titan v2 registry lane（`updateTimestamp` / `numSlots` / `slot0`）；vault ERC20 `Transfer` + `balanceOf` 快照；`maxBalance` 参数 | `slot0`、`quote_slot/block`、`pair_sequence`、`processed_head`、vault balance ledger、`max_balance0/1`、`pair_listed` | 周期 reconcile 只更新 maxBalance、pair_listed 与 vault 余额（Transfer ledger anchor+redo 校准）；slot0/quote 是 Titan 主源，decimals 不周期写入；无专用 lane reconcile | `pair_listed`、`quote_block == processed_head+1`、`updateTimestamp == block_time(slot)`、maxBalance、out > vault balance → Err | `jolt_prop/protocol.md`、`implementation.md`、`internal.md` |


### 1.1 动态数据同步接线（2026-12-28 更新）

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
| **Fermi** | `vault_balances` ← ERC20 `Transfer`（token 合约，vault 为 from/to）；`last_trade_word`/`last_trade_rev_word` ← Router `Swapped`；`active` ← Oracle `PairActiveSet` | **2026-12-26 修复**：query chunk 补 `router_address` / `oracle_address` / `token_a` / `token_b`；新增 `resolve_fermi_targets`（Swapped / PairActiveSet）和共享 `resolve_vault_transfer_targets`（Fermi + Kipseli 并集） | Transfer 为 vault 实时主源（`Swapped` 不双记）；周期 reconcile 只更新 pair_params/maxOutput/vault 余额；lane 是 Titan 主源，active/last_trade 是事件主源，不进入 reconcile；静态身份不周期写入。 |
| **Stelaxis** | `paused` ← venue `Paused`/`Unpaused`；`same_block_*_used` ← venue `Swapped`；`outflow_cap_token0/1` 无专属事件；**没有 vault 余额字段** | venue 进 query 地址；`resolve_stelaxis_targets` 已接 | 已接；周期 reconcile 只更新 outflow cap；lane 是 Titan 主源，paused 是事件主源，不进入 reconcile；不适用 vault 余额事件。 |
| **Tempest** | `vault_balance0/1` ← venue `Swapped`；`paused` ← `Paused/Unpaused`；`open_taker_access` ← `OpenTakerAccessSet`；`Upgraded` → Resync；`lane_fill` 由真实 `Swapped` 顺序 replay + 本地 simulate 推进；`taker_is_allowed/blocked` 是调用方配置 | venue 进 query 地址；`resolve_tempest_targets` 已接 | vault 只跟 `Swapped`，不跟 ERC20 `Transfer`；周期 reconcile 只更新 vault 余额；paused/open/lane_fill 是事件主源，lane 是 Titan 主源，不进入 reconcile；`allowedTaker/blockedTaker` 集合变更未跟踪；maintenance 的字段级 refresh 保留 live lane。 |
| **Kipseli** | `vault_balance0/1` ← **ERC20 `Transfer`**（token 合约，from/to==vault，含 swap 结算 + 非 swap 直接转账）；同块 `used[tokenIn]` ← **quoteWrapper swap 事件**；`slippage_a/b` ← `CurveSet`；`bad_penalty_in_1m` ← `BadPenaltySet`；tier/target/caps/minSlippage/decimals/quoteWrapper+propAMM 地址无事件 | `token0`+`token1`+`quote_wrapper`+`adjuster` 进 query 地址；Transfer 走 `resolve_vault_transfer_targets`（与 Fermi 同一个并集 resolver），`resolve_kipseli_targets` 按 `quote_wrapper` / adjuster 路由（2026-12-26 修复，原来只路由 wrapper `Swapped`） | vault 余额覆盖全部 swap 结算与非 swap 直接转账；quoteWrapper 事件只改 used、不再改余额；wrapper `Swapped` 不再订阅；周期 reconcile 只更新 vault 余额、listedTokens/chunk_index、target/caps/minSlippage/tier；A/B/badPenalty/used 是事件主源，lane 是 Titan 主源；静态地址/decimals 不周期写入。 |
| **TaurusFi** | `vault_balance_*` ← ERC20 `Transfer`；同一 venue `Swapped` 只推进同块 `consumed` | venue + `token_base` + `token_quote` 进 query 地址；`resolve_taurusfi_targets`（Swapped 按 token 对）；Transfer 走 `resolve_vault_transfer_targets` | 无专用 lane reconcile；周期 reconcile 只更新 weights/params/priceScale/defaultStep 与 vault 余额；lane/consumed 是 Titan/Swapped 主源；静态地址/decimals 不周期写入。 |
| **Jolt** | `vault` ledger ← ERC20 `Transfer`；`maxBalance`/pair 生命周期无已接事件 | `token0`+`token1` 进 query 地址；Transfer 走 `resolve_vault_transfer_targets` | `MaxBalanceSet`/`TokenCapSet`/`PairRemoved` topic 已解析但未进 `sync_events`；周期 reconcile 只更新 maxBalance、pair_listed 与 vault 余额。本库通过 `new` 显式传入池子，不依赖 `discover`/`getPairs`，因此这些管理事件接不接不影响初始化与池发现，属可选优化。 |
| **Goliath** | vault `balance_ledger` ← router `Swapped`（ledger rebase）；`price_engine`/`vault` 地址与 caps 仅 init/maintenance（无事件） | router 进 query 地址 + `resolve_goliath_targets` | vault 只用 `Swapped`（不是 Transfer），非 swap 转账靠快照 rebase；已随 v1.30.0 合入 main；周期 reconcile 只更新 vault 余额与无事件的 vault/priceEngine/cap/guard/pair_listed（owner 可热替换）。 |
| **Metric** | 池 storage/费率/pause/provider 地址变化由池事件触发整池 `Resync`；provider 参数/source paused/oracle 读数由 Metric 独立 30s reconcile 刷新；无外部 emitter 需要 resolver | pool 地址进 query；`sync_events` 覆盖 10 个池事件 | 池事件只返回 `SyncAction::Resync`（不做本地增量 ledger）；oracle/Titan 读数与 provider/oracle 链上对账分离；chain reconcile 不写 `last_synced_block`、`slot0/bins` 或报价目标块。 |
| **bopAmm**（已实现） | 报价 book ← Titan stateOverride（maker=Bebop）；同块 lots 扣减 ← **BopAmm `MakerFill`**（per maker、per leg；跨 pair 两条 USDC 腿的 MakerFill 分别更新两个 asset 池）；`paused` ← `Paused`/`Unpaused`；config/paused 初始值 ← init/maintenance。**不用 `Swapped` 做扣减**（不含中间 USDC） | 已接：query address 加 BopAmm；`resolve_bopamm_targets`（MakerFill 按 token 对过滤；Paused/Unpaused 广播）；`sync_events`=[MakerFill, Paused, Unpaused]；`attach_processed_head` / titan consumer 均已接 | 无 vault / 无累积 used；MakerFill 的 tokenIn/tokenOut 是每腿的 USDC↔asset 口径，可直接按 maker 的 storage 队列扣 lots；同 block 才应用（log.block == lane_block）；`dirty_block` 同 target block snapshot 守卫；周期 reconcile 只更新 asset config（tick/lot/assetMinBase）；paused 是事件主源，book/lane 是 Titan 主源。 |

> 2026-12-29 起：8 个 Ethereum PropAMM 的通用周期 reconcile **只负责 §6.2 列出的无事件参数与 vault 累积校准**；Titan 主源和事件主源由各自实时通道负责；上表记录事件主源与接线。Metric 不在该通用任务中，走独立 30s provider/oracle 任务，字段见 §6.2 的 Metric 行。

### 0.1 定价模型分类（补充，不能省略）

状态来源说明“价格怎么更新”，**不代表价格本身是什么数学形状**。至少区分：

- **连续曲线/CFMM**：UniswapV3 的集中流动性 `x*y=k`，价格随 tick 连续变化，可做连续曲线优化。
- **状态驱动分段线性曲线**：Fermi 的 lane 中间价经金库失衡度、c1/c2 分段插值得到有效价格；不是离散挂单阶梯。
- **状态驱动整数定价**：Goliath 的 `p_final` 是 `p × skew × (1e18 ± B_adj)` 的
  逐项 floor 结果；随 amount 连续变化（不是离散档位），但 `skew` 的 `diff` 取
  **ceil**、`p_final` 走严格护栏、库存/护栏边界会引入硬 revert/0。
- **状态驱动平方根库存冲击模型**：Jolt 的报价是 `slot0` + vault 库存反馈 +
  `sqrt`/整数分支的连续冲击公式（exact-in/exact-out 语义不同），不是 ladder，
  也不是 x*y=k CFMM；大额分支和 clamped 分支需要分别建模。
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
- **bin-walk 订单簿 + provider 分层塑形**：Metric 的池状态是离散 bins（价格由 provider
  reference/bid/ask 与 bin position 组合），provider 又分 `PriceProviderV1` /
  `AnchoredPriceProvider`（anchor band + source mid±spread）/ `NoExpiryHalfSpread`；
  不是单一 ladder，也不是 Uniswap 集中流动性曲线。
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

### 2.2 oracle 流型（Fermi / Stelaxis / Tempest / Kipseli / Goliath / TaurusFi / Jolt / bopAmm / Metric）

- 报价状态（价格、档位、anchor）**不经事件**，只能由 Titan `stateOverride`
  给出；链上 `eth_call quote` 能验证的是同一块的状态，不能证明“下一块”的状态。
- 新鲜度字段是**块内数据**：Fermi 是 `update_block == processed_head+1`；Stelaxis 是
  `blockTag == head+1` + `updateTimestamp == slot time` + slot deadline。
  两者的 gate 不同，不能直接套。
- 链上 `reconcile`（读 storage）只能做**状态一致性/一致性修复**，不能当作新的
  报价源：链上 lane 往往是旧块，`quote` 会因过期拒绝。**流断时 gate 会拒绝旧报价，
  这是正确行为；不要为了“继续报价”而绕过 gate。**
- 周期对账的级别不需要和传统池子一样高：主报价由 Titan 流更新，**Titan/事件主源
  字段不进入周期 reconcile**。§6 只编排“无事件链上参数 + vault 累积校准”，
  `TitanPammStreamConfig.reconcile_interval` 仅作为 Fermi 的兼容默认值。
- Tempest 也属于 oracle 流型：lane 新鲜度窗口 `update_ts ∈ [T−3,T+12]`，报价按
  `allowedTaker(msg.sender)` 分档（true=out0，false=floor(out0*999/1000)）；价格准入是
  blockedTaker→(openTakerAccess || allowedTaker)，但 open 开关只 gate，不改价格。
  同块 `laneFill` 是累计 token0 消耗的偏移（24-bit×10^exp），`simulate_swap_mut`
  必须推进它；换块/Titan snapshot 重置。容量不足必须返回 None/Err，不能截断。
- Metric 的 oracle stateDiff 供给 `oracle_readings`（Pyth/Compressed/Chainlink），池
  bins/slot0 由池事件 Resync 维护；provider/oracle 的链上 reconcile 只补无事件字段，
  **不推进报价目标块**，因此缺少 Titan/整池 Resync 时 freshness gate 会 fail-closed。
  exact-in/exact-out 与合约一致允许 partial fill，调用方必须检查实际输出量。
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

## 4. 当前实现状态摘要（2026-12-29 更新）

> §6 已把 reconcile 范围收窄为“无事件链上参数 + vault 累积校准”，事件主源、
> Titan 主源和静态身份不再周期刷新；实现已按 §6.2 收敛。

- **Fermi**：Titan v2 lane 主源；`PairActiveSet`、Router `Swapped`（last-trade）和
  ERC20 `Transfer`（vault）事件已接线；StateSpace query/resolver 已补全。
  周期 reconcile 只更新 pair_params/maxOutput/vault 余额（§6.2），默认 300s；lane 是
  Titan 主源，active/last_trade 是事件主源。历史 1800 块漂移与
  `fermi_prop/event_routing.rs` 回归保留。
- **Stelaxis**：Titan lane + `Swapped` 同块 used + `Paused` 事件；原独立 300s
  周期 reconcile 只更新 outflow cap（默认 300s）；lane 是 Titan 主源、paused 是事件主源。
  固定块 56 组对拍、pause/真实 swap/fork/WS 验证见 `stelaxis_prop/internal.md` §13。
- **Tempest**（v1.28.0）：Titan registry lane + `Swapped` vault/laneFill 顺序回放 +
  `OpenTakerAccessSet`/`Paused`/`Upgraded` 路由；laneFill 事件回放已接入；
  `init_batch`/maintenance 通过字段级 refresh 保留 live lane。周期 reconcile（默认 300s）
  只更新 vault 余额（绝对快照校准）；paused/open_taker/lane_fill 是事件主源，lane 是 Titan
  主源。**vault 仍只靠 venue `Swapped`，不是 ERC20 Transfer 账本**；
  `allowedTaker/blockedTaker` 集合为调用方配置、未自动跟踪。
- **Kipseli**（v1.29.0）：Titan lane + **ERC20 Transfer** vault 账本 + quoteWrapper swap
  事件（全部 swap 入口）维护 used + adjuster `BadPenaltySet`/`CurveSet` 动态参数。
  周期 reconcile（默认 300s）只更新 vault 余额、listedTokens/chunk_index、target/caps/minSlippage/
  tier；A/B/badPenalty/used 是事件主源，lane 是 Titan 主源；chunk 变化会清旧 lane/used，
  等下一份 Titan。`vault_snapshot_block` 继续防止同块 Transfer 重复入账。
- **Goliath**（v1.30.0）：Titan slot0 为报价主源；`Swapped` vault ledger（checkpoint+redo）；
  maintenance/init 用 `fetch_snapshot_at` → 锁内 `apply_snapshot`；周期 reconcile 用
  `fetch_reconcile_snapshot_at` → `apply_reconcile_snapshot`（不读 slot0、不写 Titan 字段），
  只更新 vault 余额与无事件的 vault/engine/cap/guard/pair_listed；
  `chain_snapshot_block` 防旧元数据回卷，`quote_block`/expiry 守卫保留 live Titan quote。
  默认 reconcile 300s。
- **TaurusFi**（v1.33.0）：Titan v2 venue lane 为报价主源；venue `Swapped` 维护同块
  consumed；ERC20 `Transfer` 维护 vault。周期 reconcile（默认 300s）只更新 weights/params/
  priceScale/defaultStep 与 vault 余额；lane/consumed 是 Titan/Swapped 主源，静态地址/decimals
  不周期写入；`vault_snapshot_block` 防同块 Transfer 重复计。`F` 有闭式，不需要模拟校准。
- **Metric**（v1.35.0 起）：Titan v2 oracle stateDiff + 池事件 Resync 整池重读；provider 分层
  `PriceProviderV1` / `AnchoredPriceProvider` / `NoExpiryHalfSpread`；独立 30s
  provider/oracle reconcile（不在通用 8 协议任务中）只刷新 oracle/guard/source/provider 参数，
  不写 `last_synced_block`/slot0/bins/报价目标块；`calculate_price` 直接使用 whole-token
  reference；链上 reconcile 不再把池 storage 自证新鲜。
- **Jolt**（v1.32.0）：Titan v2 registry lane（slot0/updateTimestamp）+ ERC20 `Transfer`
  vault ledger（anchor+redo）+ maxBalance；周期 reconcile（默认 300s）只更新 max_balance、
  pair_listed 与 vault 余额（ledger 校准），slot0/quote 是 Titan 主源，decimals 不周期写入；
  有效链上 lane 可恢复初始 unlisted。库的调用方式是 `new` 显式传入
  池子，不依赖 `discover`/`getPairs`，因此 `MaxBalanceSet`/`TokenCapSet`/`PairRemoved`
  管理事件未接入 `sync_events` 不构成初始化或发现缺陷，接入属可选优化；`tokenBudget.cap`
  不参与定价。
- **bopAmm**（v1.31.0）：Titan v2 orderbook + `MakerFill` 同块 lots 扣减 + `Paused/Unpaused`；
  周期 reconcile（默认 300s）只更新 asset config（tick/lot/assetMinBase）；paused 是事件主源，
  book/lane 是 Titan 主源。配置变化会丢旧 book，等下一份 Titan；同块 snapshot 竞态由
  `dirty_block` 守卫。无 vault/累积 used。
- **Caliber / BinaryFi / Elfomo**（XLayer）：raw-tx/事件 + 各自周期快照仍是主状态锚点。
  Caliber 30s、Elfomo 45s、BinaryFi 生产配置 15s 的专用任务保留在 `sync_services.rs`，
  不迁入 Ethereum PropAMM 通用 reconcile。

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
| TaurusFi | 26714510 | venue impl `0xf20a1748e9f4495c50dd02e55d9d143137090913e62ce6dc77b91470896f729a`；PricingEngine `0xe084d4874be4d5c4482faa94a5d890c8b68a8cfd5b9064b0b7a0f7fe30897cef` |
| bopAMM | 26700465 / 26713627 | BopAmm `0xbae2a8ec2d449ec965078332fda882eec8d2097ea034a177cc2860a7b43e46d0`；Router `0xde103bb02cee9fe6e60ead1a1d9d7d079d4ff0ba751afbd817fa74dd92da6417` |
| Jolt | 26707280 | venue impl `0x2a6739eab37f95c3162632c17053af1ab59341ee5dfae8d1fc7f1670d1d0461e`；registry `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026`；vault `0x6cc0ac7c7ce798f2c10a333c81be31fb1c0ad8d0dff1143bc09fd3530af9be87` |
| Caliber | 66309105 | engine `0x7427cb26ede13aeb491643ba904fef7386f94bbb73c56ce78ef6673f45a8a618` |
| BinaryFi | 68366610（旧文 67302528 无 code，⚠） | router `0x4081fd24cda1ed9986beb03dca1c17725fe606b50e3c36529b9d50802997a638`；engine `0xb88879ba84a037eedccdfff9434b12c63110478784fe873665eb2e32ebf8f8ef` |
| Elfomo | 69452472 | Router `0x77e8a37f1ac5d18f18180099db4f625971512f38fdabe54eda56e70a9d05c802`；Factory impl `0x1bbef0ded71f25302d1fe5d72ee17fb5498ccf6470e611286c4388ee7aee5b2f` |

**维护动作**：升级后先比对 `docs/propamm_versions.md`；hash 变了就重跑该模块
固定块对拍、fork swap、live。Kipseli 的源码/编译器/部署信息另见
[`kipseli_prop/protocol.md`](kipseli_prop/protocol.md) §1.1。
另外补录时发现 **BinaryFi 旧锚点 block 67302528 对当前 Router/Engine 地址
eth_getCode 为空**，两地址从 block 68366609/68366610（2026-08-19）才有 code；
该旧 anchor 不能再作为当前验证基线（详见指纹文档 §2）。

## 6. Ethereum PropAMM 通用周期 reconcile（2026-12-29 口径修订）

> **本节是 reconcile 字段范围的唯一口径。** §1、§1.1、§4 的摘要如果与此处冲突，以本节为准；
> 旧版 §6.3“把每协议字段矩阵的 reconcile 整列都当作周期字段”的写法已废弃。
>
> 一句话：**reconcile 只补“运行中会变化、但没有 Titan/事件实时主源”的字段；
> 不是池子的所有字段都周期刷新。**
>
> 实现状态：`src/state_space/propamm_reconcile.rs` 及各协议 merge 已按 §6.2 收敛；
> vault 使用共享 `VaultDeltaLedger`（Jolt/Goliath 保留各自 ledger）。

### 6.1 原则与来源分类

先按字段来源分类，再决定是否进入 reconcile：

| 类别 | 例子 | 是否进入 reconcile | 原因 |
|---|---|---|---|
| **Titan 流主源** | lane/quote、`pair_sequence`、Tempest lane、BopAmm book、Goliath slot0 | **否** | 下一份 Titan 或 sequence/freshness gate 负责；周期快照不能替代 next-block 报价 |
| **事件主源** | `active`、`paused`、`open_taker_access`、last-trade、`CurveSet`/`BadPenaltySet`、同块 used/consumed/laneFill、MakerFill | **否（增量事件）** | 事件是实时权威；漏事件由 maintenance 整池重建兜底，不为此把事件字段变成双源。vault 的增量事件只写 ledger，vault 的周期校准见下面的特殊行 |
| **静态身份 / 部署配置** | token 地址、decimals、venue、oracle、registry、quote_engine、quote_wrapper、adjuster、propAMM 等地址 | **否** | 不进入 merge、不周期写入；初始化时读取一次，基本不随运行变化；变更走重新初始化 / maintenance。reconcile 使用专用窄读取，只做 fail-closed/配置校验时才读取这些值，不作为更新目标；init/maintenance 的完整批量读取仍会读取它们。Goliath 的 vault/priceEngine 可被 owner 热替换，属于下面“无事件可变字段”的例外 |
| **无事件链上可变参数 / 生命周期** | Fermi `pair_params`/`maxOutput`；Stelaxis outflow cap；Kipseli target/cap/minSlippage/tier/chunk；TaurusFi weights/params/priceScale；Jolt maxBalance/pair_listed；BopAmm asset config；Goliath 可热替换的 vault/engine/cap/guard/pair_listed | **是** | 没有 Titan/事件来源，又会影响报价有效性或风控；只能周期链上读 |
| **累积 vault 余额** | Fermi/Tempest/Kipseli/TaurusFi/Jolt/Goliath 的 vault balances | **是（特殊）** | 事件只给增量；事件漏、事件未覆盖的 WETH 存取 / 非 swap transfer 只能由绝对 `balanceOf` 快照校准。必须用 ledger/anchor rebase，不能整字段覆盖 |

补充：

- **Titan 主源**：不使用链上旧 lane 周期回滚 live Titan lane；只在没有 live lane 的初始/bootstrap 场景使用链上值。
- **事件主源**：字段由 `sync_events`/`sync` 实时写入。**不因为“怕漏事件”把它再塞进 reconcile**；
  maintenance 全量重建是异常兜底。若未来确实要把某个事件字段纳入 periodic repair，必须单独列出并给它自己的字段级事件水位，不能复用 `last_synced_block`。
- **静态身份**：初始化和 maintenance 之外不周期写入、不参与 merge；reconcile 使用专用窄读取，只在 fail-closed/配置校验时读取身份字段，不写回；不为这些地址/decimals 建水位。
- **像 UniswapV3 一样**：UniswapV3 的 `slot0/liquidity/ticks` 由事件更新，`token/decimals/fee/tickSpacing` 只初始化；本框架同样不为“Titan/事件/静态身份”做周期刷新。
- **专用窄读取**：8 个通用协议的 reconcile 都有独立窄读取，只取 §6.2 所列字段；
  不再复用完整 `init_batch`。完整的 `init_batch` 只用于初始化/maintenance。
- **vault 的“特殊”含义**：vault 余额本身受事件增量维护，但绝对余额需要周期快照校准。校准规则是
  `balance(current) = snapshot(S) + Σ events(block > S)`；事件增量进 ledger，快照做 rebase，
  不能用 `last_synced_block` 做 gate，也不能拿旧快照覆盖较新事件。

### 6.2 完整字段清单（逐协议）

**进入 reconcile 的字段只有下表列出的这些。**

| 协议 | 进入 reconcile 的字段 | 拉取/更新方式 | 明确不进入 reconcile 的字段 |
|---|---|---|---|
| **Fermi** | `vault_balances`；`pair_params`；`max_output`/`max_output_b` | vault：`balanceOf(vault)` 快照 S + ERC20 `Transfer` ledger/anchor rebase；参数：按块 S 读 Oracle 参数。写回用 `metadata_snapshot_block` 排序 | Titan：`lane`、`pair_sequence`。事件：`active`（PairActiveSet）、`last_trade_word`/`last_trade_rev_word`（Swapped）、vault 的 Transfer 增量。静态：`decimals_a/b`、token/oracle/router/vault 地址、`lane_index`、virtual address |
| **Stelaxis** | `outflow_cap_token0`、`outflow_cap_token1` | 按块 S 读 venue `outflow(token).cap`；`metadata_snapshot_block` 排序 | Titan：anchor/block_tag/update_timestamp/两方向 levels、`quote_slot`、`pair_sequence`。事件：`paused`（Paused/Unpaused）、`same_block_*_used`（Swapped）。静态：venue/oracle/registry/token/lane_index |
| **Goliath** | `vault_balance_base`/`vault_balance_quote`；`vault_address`、`price_engine_address`、`cap`、`price_min`/`price_max`、`pair_listed` | `fetch_reconcile_snapshot_at(S)` → `apply_reconcile_snapshot`：只读 vault/priceEngine/balances，不读 engine slot0；余额用 `balance_ledger` rebase，元数据用 `chain_snapshot_block` 排序。**Goliath 的 vault/priceEngine 不是不可变**：owner 可 `addPair` 替换 vault、`setPriceEngine` 热替换，且没有事件，所以必须周期对齐；cap/guard 随 engine 配置变化 | Titan：`price`/`fee`/`expiry`、`quote_slot`/`quote_block`/`pair_sequence`（仅无 live quote 的初始 bootstrap 用链上 slot0）。事件：`Swapped` vault ledger 增量。静态：router/token/base/quote/decimals |
| **Tempest** | `vault_balance0`、`vault_balance1` | `balanceOf(vault)` 快照 S + `Swapped` ledger/anchor rebase；`Swapped` 不覆盖非 swap transfer / WETH 原生存取 / 漏事件，绝对快照是唯一校准 | Titan：`mid_scaled`、`num_bands`、`bands`、`lane_update_ts`、`lane_slot`/`lane_block`、`pair_sequence`。事件：`paused`、`open_taker_access`、`lane_fill0/1`、`Upgraded`、vault 的 Swapped 增量。静态：venue/vault/oracle/lane_index/decimals/tokens |
| **Kipseli** | `vault_balance0`、`vault_balance1`；`chunk_index`（listedTokens 映射）；`target_balance`、`cap_balance`、`min_slippage_in_bps`、`tier_buy_amounts`/`tier_buy_params`/`tier_sell_amounts`/`tier_sell_params` | vault：`balanceOf(vault)` 快照 S + ERC20 `Transfer` ledger/anchor rebase；其余按块 S 读 quoteEngine/adjuster；`chunk_index` 变化时清旧 lane/used 等下一份 Titan | Titan：`price_q25`、`spread`、`lane_update_ts`/`lane_slot`/`lane_block`、`pair_sequence`。事件：`slippage_a/b`、`curve_supported`（CurveSet）、`bad_penalty_in_1m`（BadPenaltySet）、`used_block`/`block_used*`（quoteWrapper swap）、vault 的 Transfer 增量。静态：venue/prop_amm/quote_wrapper/quote_engine/adjuster/vault/oracle/decimals/tokens/curve_resolution |
| **TaurusFi** | `vault_balance_base`/`vault_balance_quote`；`sell_weights`/`buy_weights`（及权重和）、`params`、`price_scale`、`default_step` | vault：`balanceOf(vault)` 快照 S + ERC20 `Transfer` ledger/anchor rebase；配置参数按块 S 读 `getPool`/`getLiquidity`/`getParams` | Titan：lane word（headerTs/numSlots/…）、`quote_slot`/`quote_block`/`pair_sequence`。事件：`consumed`/`consumed_block`（Swapped）、vault 的 Transfer 增量。静态：venue/oracle/registry/vault 地址、decimals、token/base/quote、virtual address |
| **Jolt** | `vault` 余额（`balance_ledger`）；`max_balance0`/`max_balance1`；`pair_listed` | vault：`balanceOf(vault)` 快照 + ERC20 `Transfer` ledger anchor+redo；`max_balance`/`pair_listed` 按块 S 读链上配置/生命周期 | Titan：`slot0`、`update_timestamp`、`quote_slot`/`quote_block`、`pair_sequence`。事件：`Transfer` vault 增量。静态：venue_address/vault_address/token0/token1/decimals |
| **BopAmm** | `tick_size`、`lot_size`、`asset_min_base` | 按块 S 读资产配置；配置变化才丢旧 book，等下一份 Titan | Titan：book/lane words、`lane_slot`/`lane_block`、`pair_sequence`、`dirty_block`、`lane_base_words`。事件：`paused`（Paused/Unpaused）、`MakerFill` 同块 lots。静态：venue/pricing/registry/usdc/token/base_token/asset_id/decimals |
| **Metric**（独立任务） | `oracle_readings`、`oracle_guards`、provider 参数、Anchored source pointer、source `isTradingPaused`、`provider_config_block`/`oracle_guard_block` | 按块 S 读 oracle feed / priceGuard / provider getter；`provider_config_block`/`oracle_guard_block` 字段水位排序，RPC 锁外、短写锁合并 | Titan：oracle stateDiff（与链上读数按 timestamp 合并）。事件/整池：slot0、bins、binTotals、fees、pause、provider 地址、decimals（池事件 Resync/maintenance）。水位：`last_synced_block`、`venue_sequences`、`last_block_number`、`target_block_time`（chain reconcile 不推进报价目标） |

### 6.3 水位与合并规则

1. **`last_synced_block` 只属于事件管线**：它是本地日志处理/幂等/reorg 水位。
   reconcile 不得写入它，也不得用它做 merge gate。把它写到链头会让事件管线跳过尚未处理的日志。
   Tempest 的 maintenance refresh 也不再自行写它；maintenance 调用方按
   `min(target_block, processed_head)` 推进，不会越过尚未处理的日志。
2. **`metadata_snapshot_block`**（Goliath 用已有的 `chain_snapshot_block`）：有周期
   无事件 metadata 的协议各一个（Fermi/Stelaxis/Kipseli/TaurusFi/Jolt/BopAmm；
   Goliath 用 `chain_snapshot_block`），只做“较旧周期快照不得覆盖较新快照/维护结果”
   的排序保护，不是字段新鲜度水位。旧于该水位的快照只跳过 metadata 字段；
   vault ledger 仍按自己的 `anchor_block` 独立 rebase，两者不再耦合。Tempest
   的周期字段只有 vault，不需要 `metadata_snapshot_block`。
3. **vault 专用水位**：`vault_snapshot_block` 或 ledger 的 `anchor_block`。规则：
   - snapshot(S) 是绝对余额；事件增量为 `Σ(block > S)`；
   - 事件处理器对 `block <= anchor` 的迟到增量必须拒绝，避免双计；
   - reconcile 用 ledger rebase 把快照与本地事件增量合并，不能用旧快照直接覆盖当前余额；
   - 不再需要 `vault_event_block`，更不能用 `last_synced_block` 代替。
4. **不引入字段级事件水位**：`paused_event_block`、`active_event_block`、`curve_event_block`、
   `bad_penalty_event_block`、`open_taker_event_block` 等都不属于本框架，因为对应字段不进入 reconcile。
   若将来某协议确实要周期修复事件主源字段，必须在该协议清单里显式声明“双源”，并单独设计字段水位。
5. **快照块**：取链头与 StateSpace 已处理链头的较小值
   `min(provider.get_block_number(), realtime_head)`；`realtime_head == 0` 时才回退链头。
   不能拿未处理事件链头对应的快照去 stamp 事件字段。
6. **合并方式**：锁外按显式块 S 拉取；写锁内对 current existing 做字段级 merge；
   只写第 6.2 节列出的字段。Titan/事件/静态身份字段必须保留原值（除非协议 identity 真变，
   需要按该协议既有语义清 lane/used）。
7. **hooks**：只有实际发生变化才通知；Goliath 也不能每周期无条件推送。
8. **配置变化**：Kipseli `chunk_index`、Goliath vault/engine、BopAmm asset config 变化时，
   按协议已有语义清旧 lane/book/used，等下一份 Titan；不能保留无法解释的旧 book。
9. **静态身份变化 fail-closed**：刷新结果中的 router/venue/oracle/registry/vault/
   quote_engine/wrapper/quote_wrapper/adjuster/pricing/asset_id/tokens/decimals 若与
   当前池不一致，merge 记录 warning 并拒绝本次更新，不把新身份对应的参数或 vault 余额套到旧池；
   这类变更只走 maintenance 整池重建/重启。Goliath 的 vault/priceEngine 是协议允许
   owner 热替换且在 §6.2 列入 reconcile 的例外。
10. **窄读取的静态身份边界**：reconcile 的窄读取使用当前池已构造的 router/oracle/
    registry/vault/adjuster/pricing 等静态身份，不会主动重新发现链上身份替换；
    这类变化仍由 maintenance 整池重建/重启处理。§6.3.9 的 identity guard 继续防御
    调用方传入不同身份的 refreshed 对象。
11. **in-scope 配置无法解析时 fail-closed**：Kipseli base 不在 listedTokens/
    chunk index 超出布局、Goliath 未知 priceEngine、BopAmm asset config token 与
    base 不一致等，属于“无法安全计算 §6.2 字段”，本轮记 `failed` 并退避重试，
    不是被排除字段的读取耦合。

### 6.4 调度与失败语义

- 单个 `run_propamm_reconcile_task` 覆盖 8 个 Ethereum PropAMM variant；每 variant 独立 interval，
  默认 **300s**，可用 `PropAmmReconcileConfig::with_interval` 覆盖。Metric 不在
  `ETHEREUM_PROPAMM_VARIANTS` 中，由 `start_metric_prop_sync_task` 以独立 30s
  任务刷新 provider/oracle 字段（其字段清单见 §6.2 Metric 行）。
- 续期基于 wall-clock due，不使用 `last_synced_block`；不是 generic maintenance 的
  “每 tick 80 池、按 last_synced_block 排序”语义。
- 快照块按 6.3 第 5 条钉住；首次到期时刷新该 variant 的全部池。
- 每个协议使用专用窄读取逐池拉取；单池失败只记录该池，不阻断同 variant 其它池；
  成功池仍按 §6.2/§6.3 merge 并触发 hooks。
- 有失败池时该 variant 首败 15s 后重试，连续失败每次翻倍，上限为该 variant interval；
  **后续重试只处理上次失败的池地址，不重跑成功池**；全部恢复后清空退避；
  `get_block_number` 失败走同一退避。
- 默认 300s 的依据：Titan/事件主源字段由实时通道负责；周期只做 vault 绝对校准与无事件参数的
  稀疏读取，不是 next-block 报价 SLA。链上抽样显示这些字段变化稀疏（如 Kipseli listedTokens 约
  200k 块窗口不变、minSlippage 抽样 -3；Jolt 管理事件在 50k 块内 0 条），300s 是保守的有界陈旧窗口。
  部署可根据风险单独收紧，不改任务代码。

### 6.5 与通用 maintenance 的关系

- 通用 maintenance 继续保留，作为所有协议的最后**整池重建**兜底；它负责事件漏失、流断、
  静态配置变更和 Resync 后的恢复。
- reconcile 的范围只有 §6.2 列出的字段；它不是 Titan/事件字段的第二个写入源。
- maintenance 仍可能通过 `init_batch` 清 live lane，所以生产上 Titan/事件字段的主源仍是实时流，
  maintenance 只作异常修复；reconcile 不承担“事件字段主兜底”的职责。
- 两者字段可以重叠（vault 余额、无事件参数），但 merge 的排序/锚点不能把较新的
  maintenance、事件或快照结果回卷；`last_synced_block` 不参与该排序。
- 不应在 `titan_consumer` 中恢复 Fermi/Stelaxis 的旧 lane/paused/cap 局部 reconcile，
  否则会与 §6 任务重复写同一字段、并发竞争。
- Metric 的 provider/oracle 字段由独立 30s 任务负责；它同样受 `last_synced_block`
  只属事件管线的约束，并且不推进 `last_block_number`/`target_block_time`，避免替
  slot0/bins 自证新鲜。

### 6.6 新协议接入 checklist

1. 先按 §6.1 给每个动态字段分类：Titan / 事件 / 静态身份 / 周期参数 / 累积 vault；
2. **只把“无事件、无 Titan 来源且会变化”的字段放进 reconcile**；vault 单列为累积校准；
3. 把 variant 加入 `ETHEREUM_PROPAMM_VARIANTS` 和默认周期；
4. reconcile 实现专用字段级 merge（如 `apply_reconcile_snapshot`）；维护/初始化可以复用
   `apply_snapshot`/`apply_chain_refresh`。reconcile 只写 §6.2 允许字段，不整池替换，
   不复制 Titan lane，不写 `last_synced_block`；
5. vault 使用 ledger/anchor rebase；事件处理器拒绝 `block <= anchor` 的迟到增量；
6. 用协议级 `metadata_snapshot_block`（Goliath 复用 `chain_snapshot_block`）防旧快照乱序；
7. 测试至少覆盖：Titan/事件/静态字段不被快照改变；vault 快照不丢快照后事件；旧快照不乱序；
   单池失败不阻断同 variant；变更才触发 hooks；
8. 更新 §1、§1.1、§4 的摘要以及本节清单。
9. 新 variant 必须同时加入 `titan_consumer::pool_requires_titan_stream`，否则
   `has_titan_pamm` 检测不到它，默认不会启动 reconcile/Titan 任务。
