# Metric PropAMM 模块内部设计文档

> 状态：**M2（2026-12-29）** — 在 M1 的池结构 / 初始化 / Titan 解码之上，补了
> provider 本地 `quote()`（含 5 个 source 的统一 `mid ± spread` 模型）、
> `NoExpiryHalfSpread`（USDC/USDT 最大池）、exact-in `SwapMath` 本地复刻；
> 已与 `MetricOmmSwapQuoter` 逐位对拍（WETH/USDC、CBBTC/USDC、ETHFI/USDC、
> USDC/USDT）。`simulate_swap_exact_out` 也已实现并对拍；池事件会触发
> `SyncAction::Resync`（整池重读）。通用 maintenance coverage 也会周期重读池状态；
> provider/oracle 侧动态状态由 **Metric 专属周期对账任务**（默认 30s）从链上刷新
> （见 §6.1），不再只依赖 Titan 快照。
>
> 2026-12-29：review P0-1/P0-2 已修复（`processed_head` + 墙钟 freshness gate、
> Resync `merge_realtime`）。同日撤回了 unsupported provider 的异步 RPC fallback
> （原因与最终策略见 §6.3）；现在只有 native supported provider 能初始化/路由。
>
> 背景：`session-17da7b1c-…`（Ethereum propAMM 调研）；同库模板：
> `docs/fermi_prop/internal.md`、`docs/dynamic_state_sync_principles.md`。
> 官方文档：<https://docs.metric.xyz>；合约源码：`Metricxyz/pool-contracts`、
> `Metricxyz/oracle-contracts`（均为 Ethereum 主网 v1 部署）。

---

## 0. 当前实现状态（M2）

已落地（`src/propamms/metric_prop/`）：

| 能力 | 位置 | 状态 |
|---|---|---|
| `MetricPropPool` 池结构（per-pool，key = pool 地址） | `mod.rs` | ✅ |
| `getImmutables()` + slot0 / binTotals / 全部 `_binStates` 槽位读取 | `batch.rs` | ✅ |
| `MetricSlot0` / `MetricBinState` / `MetricBinTotals` 紧凑字解码 | `types.rs` | ✅ |
| Provider 分类（`PriceProviderV1` / `AnchoredPriceProvider` / `NoExpiryHalfSpread` / `Unsupported`）与参数解析 | `provider.rs` | ✅ |
| 本地 `quote()`：standard PriceProvider、Anchored band + source clamp、NoExpiry | `quote.rs` | ✅ 已对拍 |
| 5 个 source 的统一 `mid ± spread` 模型（含 ad75 poolConfig） | `provider.rs` + `quote.rs` | ✅ 已对拍 |
| Titan venue → oracle stateDiff → `MetricOracleReading` 解码 | `titan.rs` | ✅ |
| Titan 快照应用到 pool（`pairSequences` 守卫、slot 时间） | `titan.rs` | ✅ |
| 接入 `AMM` 枚举 / `Variant` / `Factory` / value filter / titan_consumer | 多处 | ✅ |
| 本地 exact-in `simulate_swap`（`SwapMath` + `FeeMath` + `_swapAcrossBins`） | `swap.rs` | ✅ 已对拍 |
| `simulate_swap_exact_out` | `swap.rs` | ✅ 已对拍 |
| 链上事件同步（Swap/BinSwapped/Liquidity… → Resync 整池重读） | `mod.rs` | ✅ |
| Metric 专属 provider/oracle 周期对账（oracle 读数 / priceGuard / source paused / provider 参数；默认 30s，`with_metric_reconcile_interval` 可配） | `state_space/sync_services.rs` + `reconcile.rs` | ✅ |

`examples/metric_prop_init_probe.rs` 是 M1 的链上实测探针（读 WETH/USDC 与
ETHFI/USDC 两个池 + 打印 Titan stateDiff 解出的 feed 值）；
`examples/metric_prop_quote_probe.rs` 是 M2 的本地 quote/simulate 对拍探针：
取 Titan 快照 → apply → 本地 `quote_for_pool`/`simulate_swap` → 等目标块出块后，
用同一份 stateOverride 调 `MetricOmmSwapQuoter.quoteLiveExactInSingle` 对拍。
`examples/metric_prop_reconcile_probe.rs` 是链上 provider/oracle 对账探针：
不取 Titan 快照，init 后直接调 `reconcile_metric_pools_once`，验证 oracle 读数 /
priceGuard / provider 参数能从 canonical 链上状态补齐（该路径不推进报价目标
freshness）。

---

## 1. 协议与调用链

```
Oracle（price + spread + timestamp）
        ↓
Price Provider（每个池一个合约，IpriceProvider.getQuote()）
        ↓  (bid, ask, referencePrice)  Q64.64
MetricOmmPool（slot0 + bins + SwapMath）
        ↓
swapper / router
```

- **Provider 不是流动性提供者**；它是 pool 的定价合约。
- 每个池有一个 `priceProviderAddress`：`getImmutables().immutablePriceProvider`
  非零则为固定 provider，否则读 storage **slot 3**（mutable 模式，可被 admin
  按 timelock 替换）。
- `getQuote()` 声明为 **non-view**：可以写状态（TWAP 缓存、cooldown 等），
  也可能依赖 `msg.sender == pool`（受限 oracle 的 `price(feedId, pool)` →
  需要 pool 的 `inSwap()` 上下文并 emit `PriceRead`）。
- Provider 输出三个 Q64.64 的数（whole token1 per whole token0，不依赖 token decimals）：
  `bid < reference < ask`（`bidAskRefAsymmetryX8` 约束）。
- 池子自己不形成价格观点：用 **reference** 锚定 deviation，用 **bid/ask** 算 base spread。

---

## 2. 部署地址（Ethereum 主网 v1，2026-12-23）

| 角色 | 地址 |
|---|---|
| `MetricOmmPoolFactory` | `0x2a53833cc95548cf52c7b159110e22D3a9018f32` |
| `MetricOmmPoolDeployer` | `0x2E0A99A2E352043d1CA489cF45bf7B511BCcC738` |
| `MetricOmmSimpleRouter` | `0x02201E6f13c41506c7Bb635d7543F98826229aB7` |
| `MetricOmmSwapQuoter` | `0x3B9ea79f482094323d06064E637a7F4528560fcb` |
| `MetricOmmPoolDataProvider` | `0x9BB15FE2B214E37d19A6c59eE7B132e787FdfB2a` |
| `CompressedOracleV1` | `0xE844701934D9C6085B292e428F41b911cC0b3872` |
| `PythOracle` | `0x30a88bf894D1b806125a23ebf23D715496fD7102` |
| `ChainlinkOracle` | `0x810A649974f21bB6D3b2E781597EdBDAabe82228` |

- 最早有池的区块（metadata 实测）：`26_137_158`。
- `MetricOmmPoolFactory.PoolCreated(address indexed poolAddress, address indexed token0,
  address indexed token1, …)` — 三个 indexed 字段可直接从 topics 取；
  canonical topic0 = `0x4b36a0ddce54edb36597ee7d496df06c53fe875aba9d7257534a38d5177899aa`。
- 发现：`factory::MetricPropFactory::discover` 按 10k 块分片 `get_logs`
  （只按 factory 地址筛，topic0 本地比较）→ 用 topics 构造 `MetricPropPool` 骨架；
  `init_batch` 再读完整状态。

---

## 3. 池状态（MetricOmmPool）

### 3.1 storage layout（`PoolStateLibrary.sol`）

| slot | 内容 |
|---|---|
| 0 | `pauseLevel u8` \| `curBinIdx int16` \| `curPosInBin u104` \| `curBinDistFromProvidedPriceE6 int24` \| `spreadFeeE6 u24` \| `notionalFeeE8 u24` \| `bidAskRefAsymmetryX8 u16` |
| 1 | `binTotals.scaledToken0 u128`（低）\| `scaledToken1 u128`（高） |
| 2 | `notionalFeeToken0Scaled u128` \| `notionalFeeToken1Scaled u128` |
| 3 | `priceProvider address`（mutable 模式；immutable 模式为 0） |
| 4 | `_binStates`：`mapping(int256 => BinState)`，**一 bin 一个字** |
| 5 | `_binTotalShares`：`mapping(int256 => uint256)` |
| 6 | `_positionBinShares`：`mapping(bytes32 => uint256)` |
| 7–10 | pending admin/protocol fee accumulators |

`BinState`（slot 4 的字，从低位到高位）：
`token0BalanceScaled u104 | token1BalanceScaled u104 | lengthE6 u16 |
 addFeeBuyE6 u16 | addFeeSellE6 u16`。

`getImmutables()`（`PoolImmutables`）24 个字段：factory, token0, token1,
token0ScaleMultiplier, token1ScaleMultiplier, initialScaledToken0PerShareE18,
initialScaledToken1PerShareE18, minimalOperationalLiquidity,
immutablePriceProvider, lowestBin (int256), highestBin (int256),
extension1..7, beforeAddLiquidityOrder, afterAddLiquidityOrder,
beforeRemoveLiquidityOrder, afterRemoveLiquidityOrder, beforeSwapOrder,
afterSwapOrder。

- 内部金额用 **scaled units**：`scaleMultiplier_i = 10^(max(18,dec0,dec1)-dec_i)`
  （WETH/USDC 的 WETH 为 1、USDC 为 1e12）。
- Bin 索引 `int16`（-32768..32767）；`curBinIdx` 是 int16。
- 当前 `_binStates` 区间大小（88 池实测）：1..=160，中位 40；
  WETH/USDC 0x2639…：`-40..=39`（80 个）；ETHFI/USDC 0x4f06…：`-13..=12`（26 个）。
  `batch::init_one` 会一次性把 `lowest..=highest` 的全部 bin 状态读回（上限 4096 保护）。
- mapping slot：`keccak256(abi.encode(int256 binIdx, uint256 4))`；
  负数 bin 用 two's-complement word（helper：`metric_bin_state_slot(i16)`）。
- slot0 的 `curBinDistFromProvidedPriceE6` 是“当前 bin 的**下界偏差**”；
  `deviation = curBinDistE6 + (curPosInBin / (2^104-1)) * bin_lengthE6`，
  `price_before_spread = reference × (1 + deviation)`。
- `spreadFeeE6` 是 spread 里平台抽成的份额（WETH/USDC 实测 200000 = 20%），
  **不是**额外 trader fee；`notionalFeeE8` 默认 0。
- `bidAskRefAsymmetryX8 = 65535` 时该不对称限制被关闭（WETH/USDC 实测）。

### 3.2 实测（WETH/USDC 0x2639…，2026-12-23）

- slot0：pause=0，curBinIdx=-1，curPos≈9.6e30，curBinDistE6=-100（-0.01%），
  spreadFeeE6=200000，notionalE8=0，asym=65535。
- bin -1：token0Scaled=74198676208809916283，token1Scaled=96608168270112481650987，
  lengthE6=100（0.01%），addFeeBuy/Sell=0。
- 这些值在 `types.rs` 的单测里固化（`slot0_decodes_live_weth_usdc_word` 等）。

---

## 4. Price Provider 子层

`provider.rs`：`MetricPriceProvider { address, version: Option<String>, model }`
`MetricPriceProviderModel` enum：

- `PriceProviderV1(MetricPriceProviderV1Config)` — 标准 `PriceProvider` 1.1.0；
- `AnchoredPriceProvider(MetricAnchoredPriceProviderConfig)` — 标准 `AnchoredPriceProvider` 1.1.0；
- `Unsupported(MetricUnsupportedProvider { reason })` — native 模型未识别；**不套通用公式**。
  初始化直接返回 `AMMError::UnsupportedProvider`；批量初始化跳过并告警，不路由。

分类按链上 `version()` + 可调 getter 探测：

1. `version()` revert → `Unsupported("provider.version() reverted …")`；
2. version != `"1.1.0"` → `Unsupported("version X not supported")`
   （例如 `mainnet-noexpiry-halfspread-1.0.0`、`stable-ladder-1.2.0`、
   `eth-usdc-twap-compressed-provider-1.0.0` …）；
3. version == `"1.1.0"` 且 `offchainFeedId()` 可调 → `PriceProviderV1`；
4. 否则若 `baseFeedId()` 可调 → `AnchoredPriceProvider`；
5. 都不匹配 → `Unsupported`。

### 4.1 标准 PriceProvider（regular）

读取一个 oracle feed（`offchainOracle.price(feedId, pool)`）得到 `(mid, spread, refTime)`；
校验 `MAX_TIME_DELTA`、priceGuard、`spread` 上限；用 `confidenceParam` 和
`marginStep` 塑成 bid/ask；`reference = floor(mid*Q64/1e8)`。
配置字段（已解析）：`offchain_oracle`, `offchain_feed_id`, `max_time_delta`,
`margin_step i128`, `confidence_param`。

### 4.2 标准 AnchoredPriceProvider（APP）

- 读 anchor 的一个 feed（或 base+quote 两条 feed 合成 `base/quote` 比率）；
  `reference` 永远来自 anchor mid（不被 source/confidence 影响）；
- 可选 `source`（`IAnchorSource.getQuote()`）给出候选 bid/ask，**只能放宽**：
  `bid = min(anchorBid, sourceBid)`、`ask = max(anchorAsk, sourceAsk)`；
- 配置字段（已解析）：`offchain_oracle`, `base_feed_id`, `quote_feed_id`,
  `min_margin`, `max_ref_staleness`, `max_spread_mult`, `mutable_params`,
  `source`, `confidence_param`, `base_max_staleness`, `quote_max_staleness`,
  `base_spread_mult`, `quote_spread_mult`, `margin_step`。

### 4.3 特殊 provider（M2 更新：5 个 source 已核清）

> **M2 更新（2026-12-23）**：5 个 anchored source（f41a / 481a / 7263 / 928e / ad75）
> 的 `getQuote()` 已全部对拍，公式统一为 **CompressedOracleV1 的 `mid ± spread`**：
> `bid = floor(mid*(1e6−spread0)*2^64/(1e8*1e6))`，
> `ask = ceil(mid*(1e6+spread1)*2^64/(1e8*1e6))`，`ref = floor(mid*2^64/1e8)`。
> feed 来源：f41a/481a/7263 用 `makerOracle()+feedId()`，928e 用 `oracle()+feedId()`，
> ad75 用 `poolConfig(pool)`（word0=oracle，word8=feedId，**每池不同**）。
> 5 个的 `maxTimeDelta` 都是 0；ad75 另有 `isTradingPaused(pool)`。
> 代码在 `provider.rs` 的 `MetricSourceModel::CompressedOracleMidSpread` + `quote.rs`。
> （下面早期“source 是任意合约、未验证、可能无法建模”的描述，是 M1 时的初始判断。）

2026-12-23 对 88 个池的链上 `version()` 实测（一个 provider 被两池共享，
共 87 个 provider 合约）：

- **56 个池：`"1.1.0"`**（含 PriceProvider 与 AnchoredPriceProvider）；
- **25 个池：`version()` revert**；
- **7 个池：自定义命名版本**：`mainnet-noexpiry-halfspread-1.0.0`（**USDC/USDT
  头号池，占 Metric 30d 成交约 74%**）、`stable-ladder-1.2.0`、`1.2.0`、
  `eth-usdc-twap-compressed-provider-1.0.0`、`cbbtc-weth-spot-compressed-provider-1.0.0`、
  `wrap-rate-pair-1.0.0`、`two-sided-1.0.0`。

按 `volumeByWindow.30d` 聚合，`1.1.0` 的池只占约 **19%** 成交额；30d 最大池是
USDC/USDT（74%）。

**重要发现（必须记住）**：METRIC 的 “标准 1.1.0 的 ETH/BTC 主流池”
（WETH/USDC 前三大池、WBTC/USDC、CBBTC/USDC、WETH/USDT 主流池）大多是
**anchored synthetic + 自定义 source**。例如 WETH/USDC `0x2639…` 的
`priceProvider = 0xc210…`（AnchoredPriceProvider，anchor oracle = PythOracle）
`source = 0xf41a…`。这些 source 合约大多未在 Sourcify 验证（404），且直接
`getQuote()` 返回 `Unauthorized()`（0x82b42900）。

→ **只实现 anchor band 还不够**：本地 quote 还需要 source 的 bid/ask。
source 是 curator 任意合约（`IAnchorSource.getQuote()`，可写状态、可读别的
venue），不能套通用公式。**这需要在做 provider 本地 quote 前单独确认**：
要么找到并复刻 source（verified source / 反编译），要么该池标 Unsupported，
要么只做 anchor 层（会给出偏窄/失真的 quote，不能当精确模型）。

### 4.4 其他 1.1.0 事实

- AnchoredPriceProvider 的 31 个池里 19 个有非零 `source`（一个 source 被多个
  池共享，如 `0xad75…` 14 个池）。source pointer 可变（`setSource` 无 timelock）；
  provider 也可能被 pool admin 换（timelock），需要事件跟踪。
- `NoExpiryHalfSpread`（USDC/USDT 头号池）已拿到 Sourcify 源码
  `NoExpiryHalfSpreadPriceProvider.sol`：`confidenceParam` 固定 5000、marginStep 0、
  **无 MAX_TIME_DELTA 过期检查**（只检查 `refTime <= block.timestamp`、mid、
  spread 等）。这进一步说明“freshness 语义每类 provider 不同”，以后要单独模型。
- TWAP / stable-ladder / wrap-rate / two-sided 等同样没有统一公式。

---

## 5. Titan v2 oracle stateDiff 解码

来源：`state_space::titan_stream::TitanOverridesSnapshot`
（`venues[]`: `maker`, `quoteAddress`, `pricedAddresses`, `assetPairs`,
`pairSequences`, `slot`, `blockNumber`, `timestamp`, `stateOverride`）。

### 5.1 venue 识别

- Metric 的 venue 形状与 Fermi **不同**：
  - `quoteAddress` 可能是 oracle（`0xe844…` Compressed / `0x30a8…` Pyth），
    也可能是某个 pool 地址（如 `0xc189…` WETH/ENA、`0x133f…` WETH/UNI）；
  - **`pricedAddresses` 里包含该 quote 服务的 pool 地址**（我们以此匹配
    `pool.pool_address`；`quoteAddress == pool_address` 也算）；
  - `assetPairs` 用来找这个 pool 的 pair 索引 → `pairSequences[idx]`（U256）。
- 顶层 venue 地址集合是动态的（2026-12-23 12:23 实测 4 条 Metric venue：
  `0xe844…` 49 pairs / 32 stateDiff slots、`0x30a8…` 18 pairs / 19 slots、
  `0xc189…` WETH/ENA、`0x133f…` WETH/UNI；而 Titan 文档里列的地址又不完全一样）。
  **不要写死 quote 地址列表**，按 `maker == "Metric"` + `pricedAddresses` 匹配。
- 当前 Titan 快照里 Metric venue 的 stateOverride **只有 oracle 账户**有
  `stateDiff`（pool 的 slot0/bins 不在里面），其余是若干 EOA 的 balance/nonce。
  → **pool 状态要通过初始化 / 链上事件自己维护**。

### 5.2 CompressedOracleV1（最常用）

- feedId：`creator << 96 | chainId << 16 | slotIndex << 8 | positionIndex`
  （`creator(20B)` 在最高 20 字节）。
- 存储槽：`creator << 96 | slotIndex`（**slotIndex 放在最低字节，没有 <<8**）。
  `types::metric_compressed_oracle_slot(feed_id)` 已实现。
- 字布局：bit 0..8 未用；timestampMs(56b) 在 bit 8..64；4 个 feed 各 48 bit
  从高到低（position 0 在 bit 208..256）。
- 每 48 bit：`p(32) << 16 | s0(8) << 8 | s1(8)`。
  - `price = U64x32.decode(p)`：`m = p & (2^27-1)`，`e = p >> 27`，`price = m << e`（8 位小数）；
  - `spread0 = Codebook256[s0]`、`spread1 = Codebook256[s1]`（单位 0.01 bps；
    65535 是 stall 哨兵）；`CODEBOOK256[256]` 已嵌入 `types.rs`；
  - `timestampMs` 毫秒；`price()` 返回 `timestampMs/1000` 秒。
- 实测：feed `0x772f…` slot word `0x02025c64c0c0…a123e95800` → price_e8=33709156，
  spread0/spread1=1228，tsMs=1797999815000；与链上 `getOracleData` 的
  spread0=1228 一致（单测 `compressed_decode_matches_get_oracle_data`）。

### 5.3 PythOracle

- storage：slot 1 的 `mapping(bytes32 => OracleData)`；键 =
  `keccak256(abi.encode(feedId, uint256(1)))`。实测 feed 2/7 命中。
- `oracleData[feedId]` 一个字：`price u64 (low) | spread0 u16 | spread1 u16 |
  timestampMs u56`（`TimeMs` 是 uint56，总宽 152 bit）。
- 实测 WETH/USDC（0x2639…）的 AnchoredPriceProvider：anchor oracle = PythOracle，
  `baseFeedId = 0x…0002`（ETH/USD）、`quoteFeedId = 0x…0007`（USDC/USD）；二者
  都从同一个 PythOracle venue 的 stateDiff 解出。
- ChainlinkOracle：与 PythOracle 同为 `OracleBase` 的 `oracleData` mapping（slot 1，
  `keccak(feedId,1)`），字布局同为 `price|spread0|spread1|timestampMs`。
  2026-12-23 用 `eth_getStorageAt` 对 feed `0x1003cb4f…` 核实过；
  `ChainlinkOracle` 分支现已复用 `decode_pyth_oracle_word`。当时该 feed 的
  timestamp 已是 ~35 天前（4 个 chainlink-anchored 池均为 $0 成交），
  且公开 `titan_getPammVenues` 当时没有 `0x810a…` venue。

### 5.4 新鲜度（下一步实现 provider quote 时必须用）

- Metric 的 staleness 是 **block.timestamp** 语义，不是 block number。
- Titan `slot` → 目标块时间：`1606824023 + 12 * slot`
  （`titan_stream::BEACON_GENESIS_TS` / `SECS_PER_SLOT`，`block_time_secs()`）。
  `timestamp` 字段是 ns 快照时间，**不能**当 block time。
- oracle 的 `timestamp_ms / 1000` 与上述目标时间比较；标准 `PriceProvider`：
  `refTime==0 || refTime>now || now-refTime > MAX_TIME_DELTA` → 不可报价。
- Titan 3 秒未刷新就把该 maker 从流中丢掉；没有流覆盖时要能退回答疑/不支持。
- `paused`（slot0.pauseLevel != 0）单独判（swap 被拒）。
- 本地 quote 已在 `quote.rs` 实现上述 freshness/staleness 校验；链上
  reconcile 只刷新 provider/oracle 字段，不替池 storage 推进报价目标水位。

### 5.5 快照应用语义（已实现）

`titan::apply_titan_snapshot(pool, snapshot)`：

1. 只处理 `maker == "Metric"` 的 venue（无 maker 的旧格式不限）；
2. `pricedAddresses.contains(pool_address)` 或 `quoteAddress == pool_address`；
3. 用 `assetPairs` 找到 pair 索引 → `pairSequences[idx]`；`seq <= pool.pair_sequence`
   → 丢弃（严格单调，U256）；同 slot 多次更新靠它区分；
4. 用 `provider.model.oracle_address()` + `family` 从 stateDiff 读该 provider 的
   所有 feed（1 或 2 个），写入 `oracle_readings`；
5. 读到 ≥1 个 feed 才推进 `pair_sequence` / `last_slot` / `last_block_number` /
   `target_block_time`（`1606824023 + 12*slot`）；
6. 读数有变化才进入 `affected_pools`（供 hooks 通知）。

`state_space::titan_consumer` 现已同时处理 `AMM::FermiPropPool` 与
`AMM::MetricPropPool`（`pool_requires_titan_stream` 加了 Metric；apply 分支
调用 `apply_metric_titan_snapshot` 并聚合 outcome 计数）。Metric 的链上
provider/oracle 对账已由独立 30s 任务实现（见 §6.1）。

---

## 6. 初始化（`batch.rs`）

`MetricPropPool::new(pool_address).init(block, provider)` / `batch::init_batch`：

1. **池 Meta 批量合约**（`GetMetricPropPoolMetaBatchRequest`，与 UniswapV3 等
   `*BatchRequest` 相同的 `deploy_builder().call_raw()` 模式）：一次 eth_call
   最多 20 个池，批量读 `getImmutables()` + slot 0/1/2/3；单池失败由合约
   `try/catch` 返回 `success=false`。解码为 `MetricPoolImmutables` /
   `MetricSlot0` / `MetricBinTotals`；
2. 决定 active provider（immutable 或 slot3），进入
   `provider_batch.rs`：用 Multicall3 `aggregate3(allowFailure=true)` 按
   `version()` → 模板形状探测/公共参数 → Plain/Anchored 剩余参数 →
   Anchored source 探测批量分类；chunk 之间并发（上限 4）。单池
   `MetricPriceProvider::fetch` 也复用同一实现；
3. **只对 supported provider 的池**调用 `GetMetricPropPoolBinsBatchRequest`：
   一次 eth_call 读多个池的 `extsload(binSlots)` + token0/1 `decimals()`；
   每 chunk ≤512 个 bin 槽、≤32 个条目，chunk 之间并发（上限 3）。单池
   bin 数过大时自动拆成多个条目；`try/catch` 同样按池隔离失败；
4. `priceGuard(feedId)` 用 Multicall3 批量读取；
5. `init_batch` 对 `BlockId` tag 先解析并钉死到具体块；`last_synced_block` /
   `provider_config_block` / `oracle_guard_block` 仅在具体块号时单调记录。

> batch request 合约用构造器 `return` 数据，Ethereum 把返回值当作 deployed
> code 检查 EIP-170 24KB 上限，因此 Meta 为 20 池/chunk、Bins 为
> 512 槽/chunk；这两个数字不是 RPC 调用数，而是单次合约返回体大小限制。

实测（`examples/metric_prop_init_probe.rs`，2026-12-23）：

- WETH/USDC `0x2639…56C6c`：80 bins（-40..39）全部读回；token0 decimals=18、
  token1=6；provider `0xc210…` version "1.1.0" → `AnchoredPriceProvider`，
  oracle=PythOracle, base feed=2, quote feed=7, source=0xf41a…, staleness 15/15；
  Titan 快照解出 feed2 price=152179957628 spread0=892、feed7 price=99977807
  spread0=30（tsMs=1798001996200）。
- ETHFI/USDC `0x4f06…9781`：26 bins（-13..12）；provider `0xE2c9…` →
  `PriceProviderV1`，oracle=CompressedOracleV1, feed=0x772f…，maxTimeDelta=8，
  marginStep=3e14，confidence=10000；Titan feed 解出 price=33322178, spread0=1378。

**注意**：以 `getImmutables()` 的 `lowestBin`/`highestBin` 作为范围；如果将来
出现 >4096 bin 的池，初始化会拒绝（防止一次读爆）；这是防呆不是协议限制。

### 6.1 周期对账（Metric 专属，不混入通用 maintenance）

通用 maintenance coverage 的 `init_batch` 只重读池 storage / provider 配置，
**不读 oracle 读数**，且节奏/优先级是全局的；Metric 的报价新鲜度依赖 oracle
读数与 `target_block_time`，因此单独增加
`state_space::sync_services::start_metric_prop_sync_task`（由
`StateSpaceBuilder::with_metric_reconcile_interval` 独立配置，默认 30s）。

- **职责边界**：只刷新 provider 侧动态状态——oracle feed 读数、`priceGuard`、
  Anchored source pointer / per-pool `paused`、provider 参数。不刷新
  slot0/bins/binTotals/fees/pause，也不修改 `last_synced_block` /
  `venue_sequences` / `last_block_number` / `target_block_time`；池状态与报价
  目标仍由事件 Resync + 通用 maintenance coverage / Titan 快照负责。
- **读取**：按 oracle 地址分组用 bulk-SLOAD 读取 feed 槽（Compressed 一个 word
  可含 4 个 feed）；`priceGuard` 按 feed 去重；provider 参数只在 source 变化或
  `MUTABLE_PARAMS` 为 true 时整份重抓；paused 只对初始化探测到
  `isTradingPaused()` 存在的 source 周期读取。RPC 全在锁外，短写锁合并。
- **合并守卫**：
  - oracle 读数按 `(oracle, feed)` 读取，按 feed timestamp **严格单调**覆盖
    （旧的链上 RPC 读数不会覆盖更新的 Titan 读数）；
  - `provider_config_block` / `oracle_guard_block` 是独立字段水位，防止旧块快照
    回卷新的事件 Resync 结果；
  - provider 刷新若把「原 supported 模型」变成 Unsupported 且 provider 地址 / source
    都未变，则保留旧模型并告警（避免一次 RPC 抖动把池子打成不可路由）。
- **局限**：链上 oracle feed 本身过期时（例如 source 的 `maxTimeDelta=0` 而链上
  Compressed feed 尚未更新），对账只能如实写入旧读数并让 freshness gate 拒绝；
  实时新鲜度仍以 Titan 快照为主通道。

### 6.2 报价 freshness 与 Resync realtime 合并（2026-12-29 review 修复）

- **外层 freshness gate**：`StateSpace::insert_amm` / `attach_fermi_processed_head`
  把全局 `realtime_head` 绑定到 Metric 的 `processed_head`。`quote_for_pool` 在
  进入 provider 报价前检查 `quote_is_fresh()`：
  - `last_block_number >= processed_head`（Titan/整池重读的目标块不能被已处理链头超过；
    chain reconcile 不推进该字段）；
  - 墙钟 `now <= target_block_time + 12s`，防止 head 停滞但链下快照已是几小时前；
  - `processed_head` 为 `Some(0)` 或缺失 `last_block_number`/`target_block_time` 时拒绝。
  独立回放/诊断（未绑定 processed_head）不做外层 gate，可用
  `quote_is_fresh_at(now_secs)` 显式检查。
- **链上 reconcile 不推进报价目标块**：它只读 provider/oracle 字段，不重读
  slot0/bins，因此不能把 `last_block_number` / `target_block_time` 推到 canonical
  head；否则漏掉池事件时会让旧 bin 状态“自证新鲜”。报价目标块只由 Titan 快照
  或真正整池重读的 Resync/maintenance 推进；缺少这两者时 freshness gate
  fail-closed。
- **Resync 合并**：`MetricPropPool::merge_realtime(existing)` 在通用 Resync、
  maintenance coverage batch 与 AsyncUpdate 写回路径调用，保留 RPC 窗口内
  Titan/reconcile 已写入的较新报价状态：
  - `slot0` / `bin_states` / `bin_totals` 等链上存储字段仍用本次 `init_batch` 的新读数；
  - `oracle_readings` 按 feed timestamp 取新；
  - provider/stored provider/source paused 按 `provider_config_block` 取新；
  - `oracle_guards` 按 `oracle_guard_block` 取新；
  - `pair_sequence` / `venue_sequences` / `last_slot` / `last_block_number` /
    `target_block_time` 取 max，绝不回卷 Titan 序列与报价目标块。

### 6.3 Unsupported Provider 策略（2026-12-29 决定）

**结论：不做通用异步 RPC fallback。未建模 provider 的池在初始化阶段直接拒绝/跳过；
只有 native 模型能进入本地 quote 和路由。**

原因（基于实测）：

- Titan v2 `pamm_quote_stream_v2` 在代理下约 9.5 帧/s；同一个 target block 内约
  100 帧，只有 `pairSequence` / stateOverride 变化，block/slot 约 12s 才推进。
- 未建模 provider 的 `(bid, ask, reference)` 只能通过带最新 stateOverride 的
  `provider.getQuote()` 获取；若要求跟随每帧，就是每个 provider 每帧一次
  `eth_call`，RPC 数量级不可行。
- 17 个 unsupported 池的长测中，worker 只能按 latest-wins 处理 23 批/304s，
  约 73 次 getQuote/min，并出现 21 次失败/超时；缓存平均刷新间隔约 14s/池，
  已超过 12s freshness 窗口。被合并的报价也可能对应较早 snapshot，无法同时
  保证准确和时效。
- 即使 RPC 足够快，未建模 provider 可能依赖 `msg.sender == pool`、`inSwap()`、
  TWAP/cooldown 等内部状态；快照级黑盒调用不能完整复刻其状态演化。
- 因此 Tier B 只适合低频诊断/研究，不应进入生产路由。相关异步 worker、
  `external_quote` 缓存字段、路由分支、测试和 probe 已移除。

当前行为：

- `MetricPropPool::init` 在 provider fetch 后遇到
  `MetricPriceProviderModel::Unsupported`，返回
  `AMMError::UnsupportedProvider { provider, reason }`。
- `MetricPropFactory` / `batch::init_batch` 遇到该错误会 `warn!` 并跳过该池；
  其他单池初始化错误也按池隔离、`warn!` 后跳过（全批都失败时返回最后错误）。
  批量初始化返回的每个 Metric 池都保证是 native supported provider。
- `quote_for_pool` 的 Unsupported arm 直接返回错误；`is_routable()` 要求已初始化、
  未 pause、provider model supported、且至少有一条 oracle 读数。
- Titan consumer 不再有 Metric fallback worker；主循环只做正常 snapshot 应用。
- 研究阶段仍可用 stateOverride 离线调 `provider.getQuote()` 验证公式，但不能进入
  `quote_for_pool` / swap 热路径或自动路由。

保留的研究事实：`MetricOmmPool.getSellAndBuyPrices()` 返回的是扣费后的有效
sell/buy 价格，不是 provider 原始 `(bid, ask, reference)`；不能用它反推三元组。
Titan WS 的代理/推送频率实测见 `docs/bopamm_prop/titan_baseline.md` 与
`src/state_space/titan_stream.rs`（该代理支持是通用 Titan 基础设施，不依赖
Metric fallback）。

### 6.4 未建模 provider 审计与 native 候选（2026-12-29）

数据口径：Metric public metadata 101 池 = 63 supported + 38 unsupported；Titan 当前
4 个 Metric venue / 71 个 pricedAddresses，覆盖 65/101 = 49 supported + 16
unsupported；另有 1 个 paused、Titan 覆盖但不在 metadata 的 unsupported
`0x2f46…`，合计 17 个 Titan-covered unsupported。30d 量为 metadata
`volumeByWindow.30d`，TVL 为按 bin totals × token 价格的近似值。

| 组（代表池） | 池数 | 30d 量 | TVL | 建议 |
|---|---:|---:|---:|---|
| 1.1.0 custom 5900B 模板：`0x96C7…`、`0x4813…` | 2 | $119.99M | $2.66M | **P0 native**；一个模板覆盖 3 个 provider（`0x358c/0x1a17/0x2d75`），量最高 |
| version revert；`oracle()+feedId()+MAX_TIME_DELTA()`：`0x77b2…`、`0x5b9D…`、`0x5604…` | 3 | $31.25M | $1.43M | **P1 native，成本最低**；CompressedOracleV1 feed + 明确 maxTimeDelta |
| TWAP / spot compressed：`0x15a7…`、`0x4566…` | 2 | $39.47M | ~$0.19M | P3 native；需复刻 TWAP/压缩塑形逻辑 |
| `1.2.0`：`0x7a8e…`（CBBTC/USDC） | 1 | $12.67M | $2.11M | P2 native；TVL 第二高，代表下一代模板 |
| version revert；`source()` 包装器：`0x699F…`（XAUt/PAXG） | 1 | $9.22M | $0.10M | P4；source=`0xad75…` 已在现有 source 内，先确认是否纯透传 |
| `two-sided-1.0.0`：`0x66D5…` | 1 | $0.345M | ~$0.01M | 非 easy；缺 `marginStep()`，量小，继续观察 |
| version revert；只有 `oracle()`/`feedId()`：`0x22cf…`、`0xC7FB…`、`0x79F8…` | 3 | $2.53M | — | 暂缓；信息不足 |
| version revert 且只有 `getQuote/token0/token1` 长尾 + paused `0x2f46…` | 4 | ≤$0.42M | — | 继续 Unsupported |

**可低成本能力扩展（当前不产生路由收益）**：11 个 provider / 11 个池是 `1.1.1`，
具备完整 Anchored ABI（metadata 也标 `anchored`）；其中仅 2 个池在 metadata：
MORPHO/USDC `0x45b5…`（30d≈0）、USDC/USDT `0x88EF…`（30d≈$0.33M），但**都不在
Titan `pricedAddresses`**。因此可以后续把“只接受 1.1.0”改为能力探测/接受 1.1.1，
但当前没有 Titan 新鲜度覆盖，不能路由；先作为低优先级能力清理。其余当前
Titan-covered unsupported 没有“只是版本字符串不同”的纯低成本池；
`two-sided-1.0.0` 接口接近 Plain 但缺 `marginStep()` 且未验证，不能当作已确认的
简单接入。

**不在 Titan 覆盖的高量池先不投**：USDS/USDT `0x1b3c…`（$92.7M，无标准 getter）、
stable-ladder USDC/USDG `0x070d…`（$73.7M）、USDe/USDC `0xF4E1…`（$25.0M）。
没有 Titan pending state，即使 native 化仍无法满足当前新鲜度/逐帧更新要求。

**结论**：优先 P0 的 1.1.0 custom 5900B 模板（量最大，一模型覆盖三 provider）；
其次 P1 的 `oracle()+feedId()+MAX_TIME_DELTA()` 家族（信息最全、建模成本最低）；
再 P2 `1.2.0`、P3 TWAP/spot、P4 XAUt wrapper。1.1.1 只做版本能力支持但暂不带来
路由收益；其余继续 Unsupported。

> 审计注意：普通 RPC 上直接 `getQuote()` 对很多 supported 池也会 revert
> （`inSwap`/`Unauthorized`），不能单独据此判断 provider 不兼容；上面分类依据
> `version()`/getter/ABI + metadata `providerType`。


---

## 7. 文件结构与注册点

```
src/propamms/metric_prop/
  mod.rs        MetricPropPool + AutomatedMarketMaker impl
  types.rs      地址常量 / sol! ABI / slot helpers / slot0+bin+oracle 解码 + 单测
  provider.rs   MetricPriceProvider 分类 + 参数解析
  quote.rs      provider 本地 quote（standard / anchored+source / no-expiry）
  swap.rs       SwapMath + FeeMath + exact-in/exact-out
  reconcile.rs  周期对账：链上 oracle/guard/provider 读取 + 单调合并
  batch.rs      init_one / init_batch（专用 Meta/Bins batch 合约 + provider + guard）
  provider_batch.rs  Multicall3 批量 provider/source 分类
  multicall.rs  通用 Multicall3 aggregate3 分块 + 并发调用
  titan.rs      oracle stateDiff 解码 + apply_titan_snapshot + 单测
  factory.rs    MetricPropFactory（PoolCreated log 发现）
examples/metric_prop_init_probe.rs   链上 init + Titan decode 探针
examples/metric_prop_quote_probe.rs  Titan quote/simulate 对拍探针
examples/metric_prop_reconcile_probe.rs 链上 provider/oracle 对账探针
```

注册点：
- `src/dispatch/amm.rs`：`AMM::MetricPropPool`、`Variant::MetricPropPool`；
- `src/dispatch/factory.rs`：`Factory::MetricPropFactory` + `init_batch`/`sync_all_pools`
  分支（均调 `metric_prop::batch::init_batch`）；
- `src/state_space/filters/value.rs`：pool type = 1；
- `src/state_space/titan_consumer.rs`：`pool_requires_titan_stream` 含 Metric；
  apply 分发到 `apply_metric_titan_snapshot`。

---

## 8. 当前剩余工作

1. **独立回归测试**：已补 `tests/metric_prop.rs` 与 `tests/metric_prop/`：
   - `event_routing.rs`：10 个池事件经 `StateSpace::sync` 的 Resync 接线、
     未知 topic/非本池地址不误触发、factory `pool_events` 一致性、10 个 topic
     常量与 canonical signature keccak256 一致性、StateSpace 自动绑定
     `processed_head`；
   - `quote_swap.rs`：合成 pool 的双向 exact-in、exact-out 往返、跨 bin 连续
     `simulate_swap_mut`、pause/unsupported/缺 oracle fail-closed、时间推进后
     stale 拒绝、processed_head + 墙钟 freshness gate；
   - `reconcile.rs`：oracle 读数 timestamp 单调、provider/guard 独立水位、
     source paused 合并、`merge_realtime` 保留较新报价状态且不回卷；
   - `mainnet_fork.rs`：Titan 快照 → 本地 quote 与 `MetricOmmSwapQuoter`
     exact-in/exact-out 双向对拍（WETH/USDC、ETHFI/USDC、CBBTC/USDC、
     USDC/USDT 四类模型），不依赖 Titan 的链上 provider/oracle 对账，以及
     unsupported provider 单池初始化拒绝、批量初始化跳过且只返回 supported 池。
   - `full_matrix.rs`（手动 `#[ignore]`）：取 Titan snapshot 的
     `pricedAddresses`，用 factory pool 集合过滤后 init 所有候选池，对每个
     supported + snapshot-covered 池做双向 exact-in/exact-out 全量对拍。
     unsupported provider 现在在 init 阶段返回 `UnsupportedProvider`，按
     unsupported 计数并跳过，不进入 quote 对拍。2026-12-29 一次运行在 67 个
     priced 候选上识别 49 个 supported、17 个 unsupported，另有 1 次 Chainstack
     瞬时 HTTP init 错误和 1 次 quoter 请求错误，因此该轮不算干净的 full-matrix
     结果；需网络稳定后复跑。
   - `live_sync.rs`（手动 `#[ignore]`）：默认 300s、每 ~20s 取一次 Titan snapshot
     的 live drift；2026-12-29 按代理配置重跑：312s、5 份快照、20 次池检查、
     80 次对拍、0 mismatch、0 quote errors、0 uncovered。本地 Titan 推送不稳定时
     需设置 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`；Chainstack RPC host 应放入
     `NO_PROXY`（代理机制见 `docs/bopamm_prop/titan_baseline.md`）。
   验证边界：`live_titan_quote_drift` 是 HTTP snapshot 采样对拍，不是 10Hz WS
   全帧回放；`full_matrix` 是单快照全量对拍。它们证明已采样块上的 quote/swap
   复刻正确，不等于所有帧、所有边界、所有 provider 完备。仍缺：Chainlink live
   样本（`chainlink_supported=0`）、6 个 admin event topic 的链上样本、标准模板
   参数可变性假设；移除 fallback 后的 full-matrix 还因 Chainstack 瞬时 HTTP
   错误未取得干净轮次。
2. **未建模 provider**：不做 RPC fallback；初始化直接拒绝、批量跳过、不路由。
   只能逐个 native 模型化（或依据接口能力归入现有模型）后重新开放；具体候选项
   与优先级见 §6.4（P0 1.1.0 custom 5900B 模板 → P1 oracle+feedId 家族 →
   P2 1.2.0 → P3 TWAP/spot → P4 XAUt wrapper）。
3. **语义/边界**：`calculate_price` 目前仅用 quote 的 `reference`（未含
   `curPosInBin` deviation/spread）；`has_sufficient_liquidity` 不检查 bin 库存。
   这两项需按消费者语义决定是否调整。Metric 合约的 exact-in/exact-out 均允许
   partial fill（本地与 `MetricOmmSwapQuoter` 对拍一致）；`simulate_swap_exact_out`
   只返回实际输入量、无法暴露实际输出量，需要检查输出的调用方应使用
   `swap_exact_out_mut` 返回的 `MetricSwapResult.amount_out`。
4. **live 验证缺口**：ChainlinkOracle 解码、6 个未在链上日志确认的池事件 topic、
   provider 参数可变性假设（标准模板参数视为不可变）仍需样本验证。
5. **性能**：init_batch 已改为专用 Meta/Bins 批量合约 + Multicall3 批量
   provider/source 探测，chunk 间有限并发；2026-12-30 全工厂实测 318 个池
   （209 个 supported provider）批量初始化约 32.5s（RPC/网络相关）。事件
   Resync 仍会整池重读（单池）；工厂发现仍是 10k 区块分片串行
   `eth_getLogs`（兼容 10k 范围限制的 RPC）。

---

## 9. 风险 / 未决

- **Anchored 的 source**：5 个已验证 source（f41a/481a/7263/928e/ad75）已统一建模；
  未识别的 source 仍明确标 Unsupported，不能只用 anchor 层冒充完整 quote。
- **2026-12-28 测试回归发现并修复**：`swap.rs::required_token1` 把 token1 输入
  写成 `token0_out / price`，反向（token1→token0）报价放大几个数量级；已改为
  `token0_out * price`，四个池的双向 exact-in/exact-out live 对拍通过。
- 自定义/未识明 provider：Tier B RPC fallback 已撤回。未识别 provider 初始化
  返回 `AMMError::UnsupportedProvider`，批量初始化跳过，不路由；高价值池只能
  通过 native 模型（或能力探测复用现有模型）接入。
- `MetricPriceProvider::fetch` 对 `"1.1.0"` 的探测靠 getter 是否 revert
  （`offchainFeedId` / `baseFeedId`）——若未来该版本有别的模板，会落到 Unsupported。
- `batch::init_one` 单池仍会读全部 bins（上限 4096）；`init_batch` 已批量且
  provider/source 探测通过 Multicall3 合并，但 provider 模板/参数是异构
  try-getter，未固化成单一专用合约；新增 provider 类型时需同步更新
  `provider_batch.rs` 的探测阶段。
- `sync_events` 已列 10 个池事件；`sync` 对池事件返回 `SyncAction::Resync`（整池 `init_batch` 重读），无增量记账。通用 maintenance coverage 可周期重读池状态/provider 参数；已补 Metric 专属 provider/oracle 周期对账（默认 30s，见 §6.1）。注意链上 oracle feed 本身可能落后于 Titan 快照（尤其 source 的 `maxTimeDelta=0`），对账会如实保留 freshness gate 并拒绝过期 quote，不会凭空生成新鲜读数。
- `has_sufficient_liquidity` = `is_routable()` 且本地 quote 可算出。`is_routable()` 要求
  已初始化、未 pause、provider model supported、且至少有一条 oracle 读数；
  不检查 bin 库存是否非空
  （空库存时 quote 仍可算、swap 会返回零输出错误）。

---

## 10. 参考

- Metric 文档：<https://docs.metric.xyz>
  - how-metric-works / liquidity-and-bins / price-providers / anchored-pricing /
    freshness-and-ordering / fees / get-quote / via-titan-propamm-streams /
    estimate-a-fill-from-depth / contract addresses / ethereum 指南
- Titan pAMM 文档（takers）：<https://docs.titanbuilder.xyz/propamms/takers>
- 合约：<https://github.com/Metricxyz/pool-contracts>（`SwapMath.sol`,
  `PoolStateLibrary.sol`, `Slot0Library.sol`, `MetricOmmPool.sol`），
  <https://github.com/Metricxyz/oracle-contracts>（`CompressedOracle.sol`,
  `Codebook256.sol`, `U64x32.sol`, `PriceProvider.sol`, `AnchoredPriceProvider.sol`,
  `LazerConsumer.sol`）
- 本库：`docs/fermi_prop/internal.md`、`docs/dynamic_state_sync_principles.md`、
  `src/state_space/titan_stream.rs`、`src/state_space/titan_consumer.rs`、
  `src/core/evm_storage.rs`
