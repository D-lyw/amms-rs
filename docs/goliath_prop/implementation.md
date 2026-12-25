# GoliathAMM propAMM amms 模块设计

> 协议机制见 [`protocol.md`](protocol.md)，链上证据/对拍见 [`internal.md`](internal.md)。
> 本文与实现保持同步。

## 1. 模块边界

```text
src/amms/goliath_prop/
  mod.rs       GoliathPropPool / AutomatedMarketMaker / quote + simulate
  types.rs     地址常量、ABI、slot0 编解码、价格护栏/库存 cap 配置、虚拟地址
  ledger.rs    vault 库存的 checkpoint + redo 账本（事件与快照 rebase 合并）
  batch.rs     init_one / init_batch / fetch_snapshot / 周期刷新读取
  factory.rs   发现（getPairs）、skeleton、Factory
```

接入点（与 Stelaxis 等 propAMM 相同）：

- `src/amms/mod.rs`：`pub mod goliath_prop`
- `src/amms/amm.rs`：`AMM::GoliathPropPool`
- `src/amms/factory.rs`：`Variant::GoliathPropPool` 的 `init_batch` / `sync_all_pools`
- `src/state_space/filters/value.rs`：value filter 的 poolType
- `src/state_space/mod.rs`：query address、`Swapped` 事件 resolver
- `src/state_space/sync_services.rs` + `StateSpaceBuilder`：零事件 slot0 轮询
- `docs/propamm_protocols.md` / `README.md`：总览索引

## 2. 池身份与虚拟地址

每对 `(tokenA,tokenB)` 一个池。物理解析字段是 `vault_address` / `price_engine_address`；
StateSpace key 使用按 token 排序的虚拟地址（与 Kipseli/Fermi 约定一致）：

```text
virtual_address = keccak256(abi.encode("GoliathProp", goliath_address,
                                        sorted(tokenA,tokenB)))
```

- token 排序只用于 StateSpace key 和 `getVault(token0,token1)`；
  `base_token` / `quote_token` 保持协议语义（base=WETH/WBTC，quote=USDC/USDT），
  不能从地址排序推导。
- `new(goliath, token_a, token_b)` 会按已知 quote token 集合（USDC/USDT）推断
  base/quote；未知 quote 的 pair 用 `new_with_base_quote` 显式构造。
- 当前 4 个 pair 的 `base`/`quote`、vault、engine、cap、价格护栏均来自
  `goliath_engine_config(engine)` 的编译期登记；**未知 engine 的初始化/刷新
  返回错误，不靠猜 cap/guard 报价**。新增部署需更新该表。

## 3. `GoliathPropPool` 字段

| 字段 | 来源/用途 |
|---|---|
| `goliath_address` | router（`getPairs/getVault`、`Swapped` emitter） |
| `vault_address` | 当前 `getVault(token0,token1)`；owner 可换（无事件） |
| `price_engine_address` | `vault.slot1`（owner 可 `setPriceEngine`，无事件） |
| `token0`, `token1` | 地址排序的 pair（与 getVault 入参一致） |
| `base_token`, `quote_token` | 协议语义方向；定价公式分支依赖它 |
| `decimals_base`, `decimals_quote` | ERC20 `decimals()`；只用于 `calculate_price` |
| `price` (`u128`), `fee` (`u64`), `expiry` (`u64`) | PriceEngine slot0 解包 |
| `cap: Option<U256>`, `price_min`, `price_max` | 该 engine 的编译期常量（§5.3） |
| `balance_ledger` | base/quote vault 库存的 checkpoint + redo ledger |
| `last_price_block` | 最近接受 slot0 快照的块（**字段水位**，不是新鲜度） |
| `last_synced_block` | 块级水位；只做幂等/回卷，**不能**判断价格是否新鲜 |
| `pair_listed` | `getVault` 是否仍返回非零；删除 pair 时置 false，拒绝报价 |
| `virtual_address`, `chain_id`, `created_block` | StateSpace 身份 |
| `simulate_swap_mut` 的库存更新 | 通过 ledger 的合成块记录（不改链上价格） |

不存 `spot_prices` 缓存；`spot_price` 默认走 `calculate_price`（Goliath 的价格
计算是几十次整数运算，足够便宜）。

## 4. 初始化

`batch::init_one` / `init_batch` 用显式块号（BlockId 非数字时先解析成
`BlockId::Number(head)`，避免各次读取跨块）：

1. `GoliathAMM.getVault(token0,token1)`（token 已排序）→ `vault_address`。
   `getVault==0` 时把池标记 `pair_listed=false` 并把 `last_synced_block` 推进到
   读取块（不返回错误，避免 maintenance 对一个被删 pair 永久重试）。
2. 读 vault **slot1**（`storage_slots_at_chunked`）→ `price_engine_address`。
3. 读 engine **slot0** → `(price,fee,expiry)`；要求 `price_engine_address` 非零。
4. 读 base/quote 的 `decimals()` 和 vault 的两个 `balanceOf()`。
5. 用 `goliath_engine_config(price_engine_address)` 填 `cap/price_min/price_max`，
   并校验配置里的 base/quote 与池一致（防写错表）。
6. `balance_ledger.anchor(block, bal_base, bal_quote)`；`last_price_block=block`；
   `set_last_synced_block(block)`；`pair_listed=true`。

`GoliathPropPool::init()`（trait）与 `Factory::sync` 都走 `init_batch`。
`Factory::sync_all_pools` 也走 `init_batch`，因此维护周期可以修复
slot0/余额/decimals/vault/engine 的链上 drift。

`batch::fetch_snapshot_at(pool, block, provider)` 是 **只读无锁** 的读取：
`getVault` → vault slot1 → engine slot0 → 两个 `balanceOf`。周期任务使用它，
不在 state 写锁内做任何 RPC。

## 5. 本地定价 / simulate

`quote_exact_in(token_in, token_out, amount_in) -> Result<U256, AMMError>` 是
纯数学入口（不检查 expiry；供最后快照/回放使用）：

1. 校验 token 是本池 base/quote 且 `pair_listed`；
2. `price==0` 或 `amount==0` → `Ok(0)`；
3. 按 protocol §5.1 的整数顺序（**`diff=(abs+1)//2` 向上取整**）计算
   `p_adj` / `q` / `add` / `B_adj` / `p_final` / `out`；全部 floor；
4. `p_final` 不在 `(price_min, price_max)` 严格区间 → `Err`（链上是空 revert）；
   `B_adj >= 1e18` 等 checked 溢出 → `Err`（链上 panic）；
5. `out > bal_out` → `Ok(0)`；否则 `Ok(out)`。

`simulate_swap` 调 `quote_exact_in`。`simulate_swap_exact_out` **不实现**：
链上只有 exact-in 的 `quote/swap`。且 `out(amount)` 是二次型（`add` 随 amount 线性，
`B_adj` 又进入 `p_final` 的乘子），在到达峰值后递减，加 `out>balance→0` 后**不是
全局单调**；朴素二分不能保证找到"最小输入"。本模块不伪造这个反解，调用返回
trait 的 `UnsupportedSwapExactOut`。如未来需要 off-chain 反解，应把 increasing
branch、guard 边界和 vault cap 一起建模，并明确标注非链上语义。

`simulate_swap_mut` 在成功报价后把成交写进 ledger（合成块 = 当前
`last_synced_block`/锚点之后的下一块），于是同一池的后续模拟看到更新后的
库存（Goliath 没有额外的同块 used 字段，库存就是全部反馈）。真实事件/快照
会按 ledger 的 rebase 语义吸收或覆盖模拟状态。

`calculate_price` 用 slot0 的 `p` 换算 human 价格：

```text
human = p / 10^(18 + d_quote - d_base)         // quote per base
base 为 quote 时取倒数
```

它是做市商基准价（不是扣掉 skew/fee 后的首笔成交价）；精确可成交输出用
`simulate_swap`。`has_sufficient_liquidity` 要求 `pair_listed && price != 0 &&
expiry != 0 && bal_base > 0 && bal_quote > 0`（不把过期快照等同于没流动性）。

`is_active_at(ts)` = `expiry > ts`。默认 `simulate_swap` 不把 expiry 当硬门：
链上只在 update 块有效的性质已在 protocol §8 说明；需要严格同块语义的调用方
自己用 `is_active_at(target_ts)` 拒绝旧快照。

## 6. 库存账本（必须 rebase，不能直接覆盖）

Goliath 的 vault 没有存储余额字段，库存是 `token.balanceOf(vault)`。它同时被
两条通道修改：

- `Swapped` 的 `amountIn`/`amountOut`（高频、事件；`Swapped` 可能漏/重放由上游
  `StateSpace` dedup 负责）；
- 周期 snapshot 的 `balanceOf`（低频、绝对值；直接转账 / admin 变动只能靠它）。

因此 `balance_ledger` 采用与 `Elfomo` 相同的 checkpoint+redo 语义：

```text
current = anchor(块 S) + Σ_{块 > S} 已记录的 Swapped 净变化
```

- `record_swap(block, base_to_quote, amount_in, amount_out)`：若 `block <= anchor`
  丢弃（快照已含该块及更早）；否则记入 `(d_base,d_quote)` 同块聚合。
- `rebase(snap_block, snap_base, snap_quote)`：`snap_block >= anchor` 时以快照为
  新锚点，**保留 block > snap_block 的条目**并重新加回 → 快照永远能纠错，同时
  不丢 RPC 窗口内已到的成交；`snap_block < anchor` 返回 `SkippedStale`（不覆盖）。
- `fold_overflow`：超窗时把最老条目折叠进锚点而不是丢弃（保持真值）。
- 账本不自建日志去重；锚点块用快照块号，`Swapped` 用 `log.block_number`。

`Swapped` 的方向：

```text
tokenIn=base,tokenOut=quote -> d_base=+amountIn,  d_quote=-amountOut
tokenIn=quote,tokenOut=base -> d_quote=+amountIn, d_base=-amountOut
```

负值由 `i128` 表示，`current()` 输出前截到 0（诊断看 `current_signed()`）；
超过 `i128` 的历史量级不现实，必要时按 repos 的 `to_i128` 饱和策略。

## 7. 事件与 `Swapped` 路由

- `sync_events()` 只返回 `GOLIATH_SWAPPED_EVENT`（topic0 见 protocol §7）。
- `sync` 校验 `log.address == goliath_address`、topic0、topics≥4、data≥64，
  按 topics[2]/topics[3] 识别方向；`amountIn= data[0..32]`，
  `amountOut=data[32..64]`，用 `record_swap` 更新账本，返回 `SyncAction::None`。
- 不做 `transferFrom`、不检查 maker 签名；`sender` 是 router 的调用者（可能
  是聚合器），不影响余额变化。
- StateSpace 的 `resolve_goliath_targets(log_address, topics)`：只有当
  `log_address == 某个 pool.goliath_address` 且 topic0/Swapped 时，按
  `topics[2]/topics[3]` 找匹配 token 对的虚拟池（**不能只按地址 direct_hit**）。
  `build_query_chunks` 必须把 `p.goliath_address` 加入 topic address 集合，
  否则 `Swapped` 根本不会被拉取。

## 8. 数据来源 / 更新频率与 StateSpace 接线

先把"有没有事件"和"多久读一次"分开，不能把四类字段混成一句"周期同步"：

| 数据 | 有事件吗 | 主通道 | 频率 / 说明 |
|---|---|---|---|
| `price/fee/expiry`（PriceEngine slot0） | **没有**（`updatePrice` 不发 event） | 快 tick 读 engine slot0（1 个 storage word） | 默认 **12s**（≈一个 Ethereum slot）；slot0 是持久槽，过期不会擦除，不需要 sub-block 高频 |
| vault base/quote 余额 | **有**（router `Swapped`） | `Swapped` → `GoliathVaultLedger` 即时更新 | 事件到达即更新；慢 tick 的 `balanceOf` 只做绝对值修正 |
| `vault.slot1`（priceEngine 地址） | 没有（owner `setPriceEngine`） | 慢 tick 读 slot1 | 每 5 个快 tick，默认 **60s** |
| `getVault` / pair 列表 | 没有（`addPair`/删除） | 慢 tick 读 `getVault` | 默认 **60s**；`getVault==0` 标 `pair_listed=false` |
| `cap` / `price_min` / `price_max` | —（编译期常量） | 初始化查 `goliath_engine_config` | 不轮询；新部署需更新表 |
| base/quote decimals | —（静态） | `decimals()` 仅 init | 不轮询 |

> **为什么价格还要轮询**：`updatePrice` 没有任何 event，链上只有 slot0 一个
> 可读来源；当前库也没有 Goliath 专用的 raw-tx matcher 去解 Updater 的
> `updatePrice` calldata。所以 slot0 只能 RPC 读。余额不需要照此频率读：
> `Swapped` 已经覆盖成交导致的库存变化。
>
> **为什么默认是 12s 而不是 3s**：模块以"最后一次 slot0"作为做市商指示报价，
> 不拿 `expiry` 做硬 gate；slot0 的值会一直保留到下一次 `updatePrice`，所以
> 慢一拍只是"最后快照"更新的墙钟延迟，不影响本地公式正确性。12s ≈ 一个块，
> 足够在一到两个块内跟上最后快照；3s 只是更低的影子价延迟，却会让 RPC 读
> 次数 ×4。需要更低延迟的调用方可以显式 `with_goliath_sync_interval(3s)`。
> 这一层不是"块内 valid"的替代品：要抓同块 `expiry > ts` 的真实可成交窗口，
> 需要 pending/raw-tx 通道，普通轮询不可能追到 `expiry = ts+1` 的块内窗口。

接线：

- `StateSpaceBuilder` 新增 `goliath_sync_interval: Option<Duration>` 与
  `with_goliath_sync_interval`；发现到 Goliath 池时默认
  `DEFAULT_GOLIATH_SYNC_INTERVAL = 12s`，显式设置优先。
- `sync_services::start_goliath_prop_sync_task` 每轮先取一个 `BlockId::Number(head)`：
  - **快 tick（默认 12s）**：并发 `fetch_slot0_at`（只读每个池的 engine slot0），
    短写锁内对 current existing 调 `apply_slot0`（只按 `last_price_block` 字段
    水位更新 price/fee/expiry，**不动 ledger**；engine 被线程外改成别的地址时
    返回 `Ok(false)` 等下一轮，不抢写）；
  - **慢 tick（每 5 个快 tick，默认 60s）**：并发 `fetch_snapshot_at`
    （getVault → vault.slot1 → engine.slot0 → base/quote `balanceOf`），走
    `apply_snapshot` 的完整 merge：
    - price/fee/expiry 只在 `snap.block >= last_price_block` 时写回；
    - balances 走 `ledger.rebase`（保留 > snap_block 的事件条目）；
    - engine 变化时重查 `goliath_engine_config`，vault 变化时重置 ledger 锚；
    - `last_synced_block` 取 max；`getVault==0` 时 `pair_listed=false`。
  - 快 tick **不**推进 `last_synced_block`（否则维护 coverage 的最旧优先会被
    price-only 读顶新，balances/engine 的周期全量重锚会饿死）；余额主通道始终是
    事件，慢 tick 只是纠正直接转账/漏事件。
- 读锁只 clone 定位元数据（不把克隆写回）；所有 RPC 在写锁外，短写锁内只做
  current existing 的字段/ledger merge（规则 3/5）。一次快 tick 失败不会标
  unlisted（只有慢 tick 的明确 `getVault==0` 才标），下轮继续重试。
- `StateSpace::insert_amm` 把 `goliath_address` 注册进 query chunk；resolver
  在 `sync` 分发链的 Stelaxis/Tempest/Kipseli 分支之前（必须早于 generic
  topics[1] 解析；对不匹配 router 返回 None 不消费别人的日志）。
- 维护周期（`with_maintenance_interval` / consumer 默认 360s）仍走
  `Variant::GoliathPropPool::sync_all_pools -> batch::init_batch`，是价格/
  余额/引擎/decimals 的全量重锚兜底；与 12s 快 tick、60s 慢 tick 互补。

## 9. 校验与验收

- 本地单测：slot0 解码、虚拟地址、USDC/WETH 与 WBTC 样本逐 wei、
  ceil-diff 修正、严格价格护栏边界、ledger rebase/record 幂等、
  `Swapped` 事件更新、mutate 库存反馈。
- 主网只读：`eth_call` at fixed block 对比 `quote`；`debug_traceCall`
  取 guard 操作数确认 `p_final` 与 ceil 差异；`tests/goliath_prop` 路由
  测试用合成 `Swapped` log 跑 `StateSpace::sync`。
- 运行命令与当前结果见 [`README.md`](README.md)。

## 10. 范围 / 风险

- 只支持 Ethereum 主网当前四对；新增 pair/部署先更新 `goliath_engine_config`
  （cap/guard 是编译期字节码常量，不能从 ABI 读）。
- `cap`/guard 是硬编码表，不是动态链上读取；引擎升级/换部署时必须在测试中
  重新提取并更新 codehash/配置。
- 价格是最后 slot0 快照，不是下一块承诺；严格同块语义由调用方用
  `is_active_at`/`expiry` gate（见 protocol §8）。
- `pair_listed` 只通过周期 `getVault` 检测；新 pair 的运行时发现仍需
  factory `discover` + `with_amms` 重新加载（本模块不自己做全局 getPairs 热发现）。
- `Vault`/`PriceEngine` 未验证源码；`0xe61cfa2f` mapping、flag 语义、部分
  公共地址角色未探明（不进入本地 quote 路径）。
- exact-out 不支持（链上没有）。
