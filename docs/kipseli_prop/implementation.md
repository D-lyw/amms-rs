# Kipseli PropAMM amms 模块设计

> 协议机制见 [`protocol.md`](protocol.md)，证据见 [`internal.md`](internal.md)。
> 文档先行版本：实现对齐下文。

## 1. 模块边界

```text
src/amms/kipseli_prop/
  mod.rs      KipseliPropPool / AutomatedMarketMaker / 本地报价与 simulate
  types.rs    常量、ABI、PUR lane 解码、tier 配置、虚拟地址
  batch.rs    init_batch / 链上初始化（价格 lane + token + adjuster 参数）
  titan.rs    Titan v2 stateOverride -> pool
  factory.rs  discover / skeleton / Factory
```

接入点（与 Tempest/Stelaxis 相同）：

- `src/amms/amm.rs`：`AMM::KipseliPropPool`
- `src/amms/mod.rs`：`pub mod kipseli_prop`
- `src/amms/factory.rs`：`Variant::KipseliPropPool` 的 init_batch / sync_all
- `src/state_space/filters/value.rs`
- `src/state_space/mod.rs`：query addresses、事件 resolver、processed_head 绑定
- `src/state_space/titan_consumer.rs`：`pool_requires_titan_stream`、地址收集、
  `apply_snapshot_to_state` 分支

## 2. 池身份

`new(venue, token_a, token_b)` 只需要 wrapper + 两个 token；其余字段由
`init_batch` 从链上解析。`virtual_address` 必须与 dex-arbitrage `pools_index` 的
Kipseli 源一致：

```text
virtual_address = keccak256(abi.encode("KipseliProp", quoteEngine, sorted(token0,
                                                                        token1)))
```

- 第二个字段是 **quoteEngine** `0xC9A956…`，不是 wrapper `0x71e790…`。
- 4 个 base 都以 USDC 为 quote：WETH/WBTC/USDT/cbBTC。`token0/token1` 保持地址
  排序（与其它 AMM 一致），`base_token()` 由 `token0 == USDC` 决定。
- 一个 pair 一个 StateSpace key；方向由 `simulate_swap(token_in, token_out, …)` 选择。
- `quoteEngine` 在 `getListedTokens()` 中的顺序就是 chunk index 的顺序（当前
  WETH/WBTC/USDT/cbBTC）。init 时读取该列表并保存 `chunk_index`，不要根据地址
  排序猜 chunk。

## 3. KipseliPropPool 字段

| 字段 | 来源/用途 |
|---|---|
| `venue: Address` | wrapper（`Swapped` emitter、`quote`/`getPairs`） |
| `quote_wrapper`, `quote_engine`, `adjuster`, `prop_amm`, `vault`, `oracle` | 部署地址；init 读可配置项并校验常量 |
| `token0`, `token1`, `decimals0`, `decimals1` | 排序 token + ERC20 decimals |
| `chunk_index: u8` | engine `getListedTokens()` 中的下标 |
| `price_q25: U256`, `spread: u16` | 当前 chunk 的 `q` 与 `s` |
| `lane_update_ts: u64` | slot0 最高32位 |
| `lane_slot: Option<u64>`, `lane_block: Option<u64>` | 产生该 lane 的 Titan slot/block；链上 init 状态为 None，**不可报价**，等 snapshot |
| `pair_sequence: U256` | Titan `pairSequences` 对应下标（单调守卫） |
| `tier_buy_amounts: [U256;5]`, `tier_buy_params: [U256;5]` | engine A/B（USDC→base） |
| `tier_sell_amounts: [U256;5]`, `tier_sell_params: [U256;5]` | engine C/D（base→USDC） |
| `slippage_a: U256`, `slippage_b: U256` | init 读 `slippageCurve(base)`；**A 是动态的**，`CurveSet` 事件更新；B 当前恒 0 |
| `target_balance: U256`, `cap_balance: U256` | `tokenTargetBalance(base)`, `caps(base)` |
| `curve_resolution: U256` | `adjuster.CURVE_RESOLUTION()`（当前 1e18） |
| `bad_penalty_in_1m: U256` | init 读 `badPenaltyIn1M()`；**动态**，`BadPenaltySet` 事件更新；用于 bad 方向斜率 |
| `min_slippage_in_bps: i64` | `minSlippageInBps()`（当前 -3）；bonus 超过该 bps 上限时链上 revert |
| `vault_balance0/1` | vault 的 token0/token1 余额；init 读，Swapped 增量、simulate_mut 更新 |
| `block_used0/1: U256`, `used_block: Option<u64>` | quoteEngine 的 per-block `used[tokenIn]`；`Swapped.amountIn`/`simulate_swap_mut` 累加，`used_block==lane_block` 时才用于报价，否则视为 0（新 block 清零） |
| `virtual_address`, `chain_id`, `created_block`, `last_synced_block` | StateSpace 身份与水位 |
| `processed_head: Option<Arc<AtomicU64>>`, `target_block: Arc<AtomicU64>` | 与其它 Titan 池相同，serde skip |

`minSlippageInBps() = -3` 已在 init 读取并参与边界判断：当 bonus 的整数
`s(1e-10 单位) > -minSlippageInBps * 1e6` 时返回 `None`（链上 `slippage too low`
revert；实测 A=4e18/balance=30e18 的 3bp 边界可通过，20e18 则 revert）。
`maxBadPenaltyIn1M()` 在当前配置下即使极度偏离也未见作为逐笔输出的 cap；本实现
没有把它强加为约束（它更像参数设置边界）。

**不能把 A / badPenalty 当 init 常量**：主网 10k 块内 `BadPenaltySet` 出现 177
次、`CurveSet` 108 次；WETH A 曾在 1.5/2.0/2.5/5.0e18 间切换。长测第一次 300s
在 block 26705334 发现 quote 偏差，正是因为 `badPenaltyIn1M` 从 init 的1.5e6
变为 1.4e6（block 26705335 又回1.5e6，所以偏差只出现在那一段）。

## 4. 初始化

`init_batch` 逐池读取：

1. wrapper `propAMM()` / `quoteWrapper()` / `QUOTE_TOKEN()`；要求 quote token
   是 USDC。地址常量（engine/adjuster/vault/registry）也由此校验。
2. engine `getListedTokens()` → 找 `chunk_index`；读 engine `0xd1b44148(base)`
   的 21 个 word，解析为 A/B/C/D（4×5）。
3. adjuster 的 `slippageCurve(base)`、`caps(base)`、`tokenTargetBalance(base)`、
   `badPenaltyIn1M()`、`CURVE_RESOLUTION()`、`minSlippageInBps()`。
4. `decimals()`（token0/token1）、vault 的 token0/token1 `balanceOf`。
5. PUR 的 `base/base+1`（`base = lane_slot(quote_engine, 0)`）解码出
   `update_ts/price/spread`（仅作为链上旧值；`lane_slot=block=None`）。

价格/配置无需逐个池重读的静态数据仍在 init 完成。`init_batch` 成功后
`set_last_synced_block(block)`（单调）。

`getListedTokens()` 是读取 engine 地址顺序的唯一可信依据；不要用 Titan
`assetPairs` 里当前的顺序或地址排序猜 chunk。

## 5. Titan snapshot 应用

`titan_consumer` 过滤 `venue.quote_address == pool.quote_engine`（**不是 wrapper**）。
按 `asset_pairs` 找当前 pair 的 index → `pairSequences[index]`；按 token 匹配时
兼容 token 顺序反转。

1. 若 snapshot 的 sequence `<= pair_sequence` → drop（同一个 slot 可能有多份
   quote；不能只按 slot 去重）。
2. 从 `venue.accounts[oracle].state_diff` 取 lane base 与 base+1；必须同时存在。
   **这里的账户是共享 PrioUpdateRegistry `0xDa7…B81`，不是 quoteEngine**：
   quoteEngine 只是 lane slot 命名空间里的 target，Titan stateOverride 的
   `accounts` key 是实际持有 storage 的 registry。
3. 解码 slot0（`numSlots==2`）与 `slot1 >> (64*chunk_index)`；得到
   `updateTimestamp/q/spread`。
4. 用 `venue.slot` 算 `T=1606824023+12*slot`，要求
   `updateTimestamp == T`（PUR=0-age/0-lead，不能用 Tempest 的 ±窗口）。
   不满足 → `stale_rejected`，不覆盖。
5. 写 `price_q25/spread/lane_update_ts/lane_slot/lane_block`，并记录
   `pair_sequence=sequence`。
6. 记录 `lanes_applied/sequence_drops/stale_rejected/malformed_rejected`。

不在 snapshot 中的 pair **不改**旧 lane；它的 freshness 会自己过期。Titan 的
`assetPairs` 目前是完整四对，但不能把“没出现”当作“没有流动性”。

## 6. 本地 quote 数学（与链上对齐）

`quote_exact_in`（不做 freshness/paused gate；给模拟器和测试的纯数学入口）：

1. `token_in/token_out` 必须是本池两 token 且相异。
2. 若 `token_in != USDC`（卖 base）：用 `(C,D)` 计算 `k`；baseOut 的基础转换
   用 `q / 2^25`。
3. 若 `token_in == USDC`（买 base）：用 `(A,B)` 计算 `k`，`discount=s+k`；
   基础转换的分子乘 `2^25*10^(decBase-6)`。
4. 先算无同块用量的 `Stage0(x) = floor(raw0(x) * (100000-discount(x))/100000)`。
   取同块 `used = used_for_token(token_in)`（仅当 `used_block == lane_block`，
   否则0）；`used==0` 时 `stage1=Stage0(amount)`，否则
   **`stage1 = Stage0(used+amount) - Stage0(used)`**（两次 floor 后相减）。
5. `adjusted = adjust_to_balance(...)`；最后
   `amountOut = min(adjusted, vault_balance(token_out))`。

`k(amount)` 是一个**整数值**，不是连续 fee：
- 阈值 `x_i` / 参数 `y_i=10*p_i` 组成分段线性 `g`；
- 用整数梯形面积求和（段内 `height = y_prev + (y_i-y_prev)*(x-x_prev)/(x_i-x_prev)`），
  每段面积 `floor((y_prev+height)*(x-x_prev)/2)`，最后 `k=area/amount`；
- 超过最后一个阈值后 `g` 保持 `y_4`；因此大额 `k` 趋于 `10*p_4`（不是无界）。
- WETH 的 `(D,k)` 档位在 1000 个整数点/随机量对拍均与 engine 一致。

`adjust_to_balance`：

- `x0=base vault balance`；卖 base `x1=x0+amountIn`，买 base
  `x1=x0-stage1Out`（允许数学上为负，用偏移/分段处理，不要 U256 下溢）。
- `g` 的系数使用 `A/curve_resolution`、`1bp=1e-4` 和
  `bad_penalty_in_1m/1e10`；`bad=1bp+...`。
- 卖 base 的 `x1>b` 时 bonus 的偏离量截到 `T`，买卖方向的大/小偏离分别合并
  积分；不能用 `g((x0+x1)/2)` 代替跨 target 的路径。
- 积分/`1e10` 量化用宽整数（≥U1024）避免 `d²*A` 溢出；最终 `s` 转 U256。
- 卖 base 硬门槛 `balance + amountIn >= caps` → 0。
- `adjusted` 可能与 stage1 差 ±几十万分之；最后 `min(vault_balance)`。

`quote_exact_out`：用 `quote_exact_in` 做单调最小输入反解（Kipseli wrapper 没有
独立 `quoteExactOut` 入口）；对 sell 的上界是 `caps-balance-1`，对 buy 用倍增+
二分，失败返回 None。实现必须保留 `quote` 的离散结果与 vault cap 语义。

`calculate_price` 用 `P`（human USDC/base）换算：
`base!=USDC` 时 `P`，`base==USDC` 时 `1/P`；`has_sufficient_liquidity` 需要
freshness + 两边 vault 余额非零。

## 7. 事件 / 缓存

- wrapper `Swapped`：`topics[2]=tokenIn`、`topics[3]=tokenOut`；
  `data.low[0..32]=amountIn`，`data[32..64]=amountOut`；更新 vault 两个余额。
  因为 shared vault，每池维护自己两 token 的余额副本（同 Tempest）；resolver
  将 Swapped **路由到该 venue 的全部四个 Kipseli 池**（USDC 是共享的，只路由
  本 pair 会让另外三个池的 cap 余额过期）。
- adjuster `BadPenaltySet(uint256,address)`（`0xa270…`）：全局 parameter，路由到
  同 adjuster 的全部池，`sync` 把 `bad_penalty_in_1m` 写入 data[0..32]。
- adjuster `CurveSet(address,int256,int256,address)`（`0xab01…`）：topic1=base，
  data=A,B，路由到 `base_token()==topic1` 的单池，更新 `slippage_a/b`。
- 没有 paused 事件；没有 lane update 事件（PUR `updateState` 无 log）。
- resolver `resolve_kipseli_targets` 同时处理 wrapper(Swapped) 和 adjuster 两个
  动态参数事件；**不能只按 address 直接命中后分流**（key 是虚拟地址）。
- `SyncAction::Resync` 不在普通事件上触发；无状态事件。
- 同块除了 `Swapped` 的 vault 余额更新，还必须用 `amountIn` 推进 tokenIn 的
  `block_used`。quoteEngine 的 stage1 变为
  `Stage0(used+amount) - Stage0(used)`（两次整数 floor 后相减），所以同块顺序
  不能交换。`simulate_swap_mut` 也要推进 used；新 block 用 `used_block != lane_block`
  自动回到 0。Titan snapshot 的 stateDiff 里没有该字段，但链上 engine 会读它
  （block 26705386 真实 WBTC sell 后，再 quote 时 used[WBTC]=2,585,727）。

## 8. StateSpace 接线

- `insert_amm` 和 `attach_fermi_processed_head`：为 Kipseli 绑定 `realtime_head`。
- `build_query_chunks`：`AMM::KipseliPropPool(p)` 同时加入 `p.venue` 与
  `p.adjuster` 到 `topic_addresses`；`sync_events` 返回 Swapped、BadPenaltySet、
  CurveSet 三个 topic。
- `resolve_log` 分支：在 Stelaxis/Tempest 分支附近加
  `resolve_kipseli_targets`。
- `titan_consumer`：`pool_requires_titan_stream`、`titan_pool_addresses`、
  `apply_snapshot_to_state` 加 Kipseli arm + counters + debug 字段。
- 已接系统通用兜底：`Variant::KipseliPropPool` 的 `sync_all_pools` 分支指向
  `batch::init_batch`，所以消费方默认的 maintenance coverage（`dex-arbitrage`
  `maintenance_interval_secs=360`，`StateSpaceBuilder::with_maintenance_interval`）
  会周期重读 chain tier/adjuster/vault/decimals/PUR 并 init。**不是专用的 lane
  reconcile**；reinit 会清 `lane_slot/lane_block` 等下一份 Titan 快照。详见
  protocol §10。
- 同时别把兜底理解成“只靠 Titan 流”：vault 余额/used 来自 Swapped，A/badPenalty
  来自 adjuster 事件；target/caps/min/tier 由上述通用 maintenance reinit 重读。

## 9. 验收结果（2026-12-25）

1. `cargo test --lib kipseli_prop`：**22/22**。覆盖 types、lane/虚拟地址、
   freshness、Titan pairSequences、tier/adjuster 数学、minSlippage、动态事件、
   same-block used、Swapped 账本、exact-out、真实 block 回归。
2. 四 token 对拍（block 26705255，26 个卖/买点）逐位一致。
3. `tests/kipseli_prop/fork_swap.rs`：mainnet fork 上真实 `swap(...)` 10/10
   逐位一致（4 pair × 双向 + block 26705255 两个真实 Swapped）。
4. `tests/kipseli_prop/used_volume.rs`：block 26705386 的 used=2,585,727
   三个真实 quote 逐位一致。
5. `tests/kipseli_prop/event_routing.rs`：2 个 StateSpace 路由测试通过
   （shared vault 的 Swapped；全局 BadPenaltySet / 单 base CurveSet）。
6. `tests/kipseli_prop/live_sync.rs`：300s Titan v2 WS（ignored）最终
    `snapshots=67, kipseli_snapshots=48, lanes_applied=192, swapped_logs=2,
   samples=32, quotes_checked=192, quote_mismatches=0, pair_dirs=8`;
   （完整命令/记录见 `README.md`；`fork_validation.md` 给 fork 复现。）

## 10. 范围 / 风险

- 只支持 Ethereum 主网；没有 Base 签名路径。
- `quoteEngine`、`quoteWrapper`、`adjuster` 字节码未验证；升级后需重测。
- 当前 B=0；若 admin 设置非零 B 未解释（当前 B 上下限均 0）。
- 同块 `used[tokenIn]` 以 `Swapped.amountIn` 重建（block 26705386/26705255 实测）；
  未观测到非 Swapped 途径修改它。不监听动态参数事件则 A/badPenalty 会过期。
- 无专用 lane reconcile；已接通用 maintenance coverage（默认360s，`sync_all_pools`
  →`batch::init_batch`），可覆盖 vault 直接转账、admin 改 target/caps/tier 等
  chain-readable drift。但它会暂时清 lane 等下个 Titan snapshot，且无法重读
  `used[tokenIn]`；断流仍靠 freshness gate（见 protocol §10）。
- quote 依赖 `msg.sender`? Kipseli Ethereum 无白名单/签名；quote 与 caller 无关
  （除是否 revert），不使用 Tempest 的 allowedTaker 档位。
