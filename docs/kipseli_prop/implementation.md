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
| `slippage_a: U256`, `slippage_b: U256` | `adjuster.slippageCurve(base)`；当前 B=0 |
| `target_balance: U256`, `cap_balance: U256` | `tokenTargetBalance(base)`, `caps(base)` |
| `curve_resolution: U256` | `adjuster.CURVE_RESOLUTION()`（当前 1e18） |
| `bad_penalty_in_1m: U256` | `badPenaltyIn1M()`（当前 1.2e6）；用于 bad 方向斜率 |
| `vault_balance0/1` | vault 的 token0/token1 余额；init 读，Swapped 增量、simulate_mut 更新 |
| `virtual_address`, `chain_id`, `created_block`, `last_synced_block` | StateSpace 身份与水位 |
| `processed_head: Option<Arc<AtomicU64>>`, `target_block: Arc<AtomicU64>` | 与其它 Titan 池相同，serde skip |

合约另有 `minSlippageInBps() = -3` / `maxBadPenaltyIn1M()` 边界保护；当前四个
token 的 `A` 都不大（`A/1e18*1bp ≤ 2.5bp < 3bp`），正常库存范围内不会触及。
本实现暂未读取/模拟超出这些边界的 revert；如果未来配置把 A 调大，必须重测。

## 4. 初始化

`init_batch` 逐池读取：

1. wrapper `propAMM()` / `quoteWrapper()` / `QUOTE_TOKEN()`；要求 quote token
   是 USDC。地址常量（engine/adjuster/vault/registry）也由此校验。
2. engine `getListedTokens()` → 找 `chunk_index`；读 engine `0xd1b44148(base)`
   的 21 个 word，解析为 A/B/C/D（4×5）。
3. adjuster 的 `slippageCurve(base)`、`caps(base)`、`tokenTargetBalance(base)`、
   `badPenaltyIn1M()`、`CURVE_RESOLUTION()`。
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
2. 从 `venue.accounts[quote_engine].state_diff` 取 lane base 与 base+1；必须
   同时存在。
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
4. `stage1 = floor(base_out * (100000-discount)/100000)`（`discount` 为整数）。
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

- 只处理 wrapper 的 `Swapped`：`topics[2]=tokenIn`、`topics[3]=tokenOut`；
  `data.low[0..32]=amountIn`，`data[32..64]=amountOut`；更新 vault 两个余额。
  因为 shared vault，每池维护自己两 token 的余额副本（同 Tempest）。
- 没有 paused 事件；没有 lane update 事件（PUR `updateState` 无 log）。
- resolver：`resolve_kipseli_targets(log_address, topics)` 以
  `log_address==pool.venue` 过滤，按 tokenIn/tokenOut 匹配唯一/同 pair 的虚拟池。
  **不能在 resolver 中只按 address 直接命中后分流**；key 是虚拟地址，emitter 是
  wrapper（这与 Stelaxis 的坑相同）。
- `SyncAction::Resync` 不在普通 Swapped 上触发；无状态事件。
- 同块由 `Swapped` 的 vault 余额更新体现，池内没有 laneFill/used 字段。

## 8. StateSpace 接线

- `insert_amm` 和 `attach_fermi_processed_head`：为 Kipseli 绑定 `realtime_head`。
- `build_query_chunks`：`AMM::KipseliPropPool(p) => topic_addresses.insert(p.venue)`
  （wrapper 是唯一事件 emitter）。
- `resolve_log` 分支：在 Stelaxis/Tempest 分支附近加
  `resolve_kipseli_targets`。
- `titan_consumer`：`pool_requires_titan_stream`、`titan_pool_addresses`、
  `apply_snapshot_to_state` 加 Kipseli arm + counters + debug 字段。
- 不做周期 `reconcile`：链上 PUR 只在吃单块写入，没有事件，且只有 Titan 流能
  提供下一块状态；旧 lane 由 freshness gate 拒绝（与 Tempest 相同），文档明确。

## 9. 测试计划

1. `types`：lane slot 常量、虚拟地址（与 dex-arbitrage 字节一致）、slot0/slot1
   chunk 解码、字段越界/numSlots!=2 拒绝。
2. 数学：真实 snapshot 的 chunk 值 => WETH 1000 点/多 token 随机金额的 k 与
   `quote` 逐位一致；`g` 分段积分、跨 target、买/卖、1e10 量化；vault cap。
3. Titan：pairSequences 单调、同 slot 重复丢弃、非当前 pair 不覆盖、timestamp
   必须等于 slot time、`processed_head+1` freshness。
4. 事件：wrapper `Swapped` 解析/路由/余额更新；非匹配 pair 不更新。
5. 集成：`with_amms` + Titan snapshot + `simulate_swap` 与 `wrapper.quote`
   （debug_traceCall/eth_call stateOverride+blockOverrides）对拍。
6. 长跑可选：Titan WS 5 分钟，统计 snapshots/lanes_applied/quotes_checked/
   mismatches；与 Tempest/Stelaxis live test 同构。

## 10. 范围 / 风险

- 只支持 Ethereum 主网；没有 Base 签名路径。
- `quoteEngine`、`quoteWrapper`、`adjuster` 字节码未验证；升级后需重测。
- 当前 B=0；若 admin 设置非零 B 未解释（当前 B 上下限均 0）。
- 原生链上周期 reconcile 未实现（与 Tempest 相同）；断流靠 freshness gate。
- quote 依赖 `msg.sender`? Kipseli Ethereum 无白名单/签名；quote 与 caller 无关
  （除是否 revert），不使用 Tempest 的 allowedTaker 档位。
