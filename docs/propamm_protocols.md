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
| 例子 | UniswapV3 | Caliber、BinaryFi、Elfomo | Fermi、Stelaxis |
| 身份 key | 真实 pool address | 多为虚拟子池地址（pairId/合约派生） | 多为虚拟子池地址 |
| 主状态源 | 合约 events | XLayer flashblocks raw-tx / events / 周期快照 | Titan v2 `stateOverride`（lane / oracle feed） |
| 价格/流动性 | 事件完备 | 部分在 tx calldata、部分只在储备快照 | 链上看不到，只能由 Titan 流给出 |
| 新鲜度 | 通常不需要 | 字段水位 / deadline / 快照块 | **块/时间/slot 级 gate**（不能用 `last_synced_block` 当新鲜度） |
| 缺失主通道后 | 事件回填/重试 | 周期快照重锚 + rebase | 旧 quote 必须被 freshness 拒绝；链上 reconcile 只是修复“状态不一致”，通常不能证明下一块可报 |
| 失效条件 | paused/disabled 事件 | 黑名单、额度、deadline、暂停位 | paused、isActive、slot 过期、outflow cap、anchor=0 等 |

> **硬规则**：`last_synced_block` 只能做幂等去重 / 回卷保护，不是报价新鲜度。
> 新鲜度必须是流里带的字段水位（blockTag/timestamp/slot）或带字段水位的快照。

## 1. 核心关系矩阵

| 协议 | 状态来源（主） | 本地主要状态 | 无事件 / 异步兜底 | 失效判断 | 详细文档 |
|---|---|---|---|---|---|
| **UniswapV3** | 事件：Swap/Mint/Burn 等；初始 RPC | slot0(sqrtPrice,tick,liquidity)、ticks、bitmap、fee growth | 动态 fee 等非事件项由周期刷新；低频 drift probe / maintenance 兜底 | 池存在/活跃即可报；按链上 tick 范围 | 本仓库 `uniswap_v3` 及通用维护逻辑 |
| **Caliber** (XLayer) | flashblocks raw-tx `batchUpdateParameters`（无状态事件）；Swap consumption；周期快照 | ladder、field0/field1、deadline、reserveX/Y、pos block、swap ledger | 周期对账（builder 默认 30s，可配）；快照批量 RPC；accumulated 用 ledger rebase | 每对 `deadline`、pos 块、pair 暂停位、储备等 | `caliber_prop_internal.md`、`caliber_prop_realtime_sync_design.md` |
| **BinaryFi** (XLayer) | flashblocks raw-tx update calldata；Swap 事件（共享金库 ledger）；无 raw bytes 的 update → AsyncUpdate | price/offset/ladders、reserves、rates、buy_ladder_remaining、maxIn/Out、fee_account/blacklist | 周期快照（`with_binaryfi_sync_interval` / non-event 间隔，文档实测 ~15s）；`ReservesDeltaLedger` rebase-merge | maxIn/maxOut、reserve 门控、费用/黑名单、阶梯退化、时效 | `binaryfi_prop_internal.md` |
| **Elfomo** (XLayer) | flashblocks raw-tx `updatePrices`/profile；Router `ElfomoTrade` 金库 ledger；种子覆盖率自证 | price seed、ladder profile、vault 余额（orderbook 读时按余额重算） | 周期快照 45s；`merge_snapshot` 对 current 合并；`observe_block` 覆盖告警（不逐块 RPC） | 余额容量、seed 覆盖、时效等 | `2026-09-01_elfomo_prop_xlayer_research.md` |
| **Fermi** (Ethereum) | Titan v2 stateOverride（lane price/meta）；Router `Swapped`（last-trade）；oracle PairActiveSet；ERC20 Transfer（vault） | lane(fairPrice,b,a,update_block)、pair_params、vault_balances、maxOutput、last_trade_word、active | `titan_consumer::reconcile_lanes`（默认 300s，可配）读 oracle lane；vault 账本由 Transfer 维护 | `lane_is_fresh`（update_block > processed_head）、PB price bounds、active、vault/容量 | `fermi_prop/design.md`、`fermi_prop/internal.md` |
| **Stelaxis** (Ethereum) | Titan v2 stateOverride（registry lane 两 slot）；venue `Paused/Unpaused` 事件；`Swapped` 事件维护同块 used | anchor/blockTag/update_ts、两方向各 5×(discount,size)、quote_slot、paused、outflow caps、pair_sequence、same_block_sell/buy_used + used_block | Titan consumer 独立 5 分钟 reconcile（读 registry 2 slot + paused + 2×outflow）；next-block 报价不做周期快照 | blockTag == processed_head+1、blockTag 低位=block、timestamp=slot time、slot deadline；paused；anchor>0；outflow cap；same-block used 仅 `quote_target==used_block` 生效 | `stelaxis_prop/design.md`、`stelaxis_prop/internal.md` |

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

### 2.2 oracle 流型（Fermi / Stelaxis）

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
  默认 30s（每 pair 只读 2 slot）。
- propAMM 的失效条件通常不止 `paused`：`isActive`、blockTag/timestamp 过期、
  anchor 为零、outflow cap 为零/超额、容量耗尽等，都要在 `simulate_swap*` 和
  `has_sufficient_liquidity` 一起 gate。
- **同块 used**：Titan 快照是下一块，`used=0`。链上同块在已经有 swap 时 quote 会
  预扣该块累计 token0 用量；如果需要同块/多笔模拟，必须像 Fermi 一样从 `Swapped`
  维护用度，否则只能声明“next-block only”。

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
7. **事件路由**：非池地址 emit 的事件（venue/router/oracle）是否在
   `StateSpace` 的 resolver 中显式路由到虚拟 key；只加 `sync_events` 不够——
   不路由会被静默丢弃。
8. **更新入口**：`new()` + `with_amms()` 路径下 `init_batch` 是否补齐全部字段；
   `with_amms` 后 `processed_head` 是否已绑定。
9. **测试**：固定块 quote 对拍、真实 swap（`debug_traceTransaction` 的 swap 返回值）、
   失效事件实测（fork/主网 trace）、长跑 WS/漂移、快照/水位回归。

## 4. 当前实现状态摘要（2026-12-24）

- **Fermi**：Titan v2 + 30s lane reconcile；last-trade 同块校正（`Swapped`）已实现；
  历史 1800 块漂移/长程测试通过。
- **Caliber**：flashblocks raw-tx + 合并快照；30s（可配）reconcile；ledger rebase。
- **BinaryFi**：三层事件/raw-tx/快照；`ReservesDeltaLedger`；周期快照可配（文档
  实测 ~15s）。
- **Elfomo**：raw-tx 主通道 + `ElfomoTrade` vault ledger；45s 周期快照；覆盖率自证。
- **Stelaxis**：Titan lane + Swapped 同块 used + Paused 事件路由；独立 300s
  reconcile；13 个单测、固定块 56 组对拍、真实 swap 返回、pause mainnet trace /
  anvil fork、5min WS 通过（见 `stelaxis_prop/internal.md` §13）。
  不能把它当作已经具备 Stelaxis/Fermi 同级的兜底。
