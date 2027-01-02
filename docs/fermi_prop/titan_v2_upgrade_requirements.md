# Fermi PropAMM 升级至当前 v2 部署与 Titan v2 实时流：实现需求说明

> 交付对象：`amms-rs` 开发者
> 目标：将现有 `fermi_prop` 模块从 2026-08 的旧部署 / Titan v1 流，升级为对当前 Fermi 生产部署与 Titan v2 流可用的实现，并达到可用于生产的状态。
> 范围边界：本次只修改 `amms-rs` 的 Fermi 模块、Titan 流基础设施、StateSpace 接入、相关测试与文档；不修改 `dex-arbitrage/poolindex`、`aave-liquidation` 和清算执行合约。

---

## 1. 背景与当前结论

`amms-rs` 已有 Fermi PropAMM 模块，引入 commit 为 `8d97ddc`（2026-08-25，v1.18.0），但它是按当时的旧部署和旧 Titan 实时流实现的。

当前生产事实已经变化：

1. **Titan v2 pAMM 数据流已成为默认路径**。LambdaClass `propamm-router-contracts` changelog 在 **2026-10-16** 记录：Titan 废弃 `/ws/pamm_quote_stream` 与 `/ws/pamm_price_levels`，并提示旧路径可能在 **2026-10-23** 后停止；JSON-RPC 数据端点改为 `https://eu.data.titanbuilder.xyz/data`。
2. **旧端点当前已不可用**：
   - 旧 WS `wss://eu.rpc.titanbuilder.xyz/ws/pamm_quote_stream` 实测返回 **HTTP 403**；
   - 旧 RPC `titan_getPammStateOverrides` 在旧数据端点返回“pAMM data requests disabled on this endpoint”。
3. **Fermi 当前生产 Oracle / Router 已更换**：
   - Oracle：`0x10e1A2b624e14ac59426199E520320313a98b0bE`
   - Router：`0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977`
   - 这两个当前合约分别在 Ethereum 主网块 `26397678`、`26397691` 部署，链上时间约为 **2026-11-12 08:31 / 08:33 UTC**。
   - 旧文档曾记录 Fermi Oracle `0x26e5A56f807d4C937B0b815266B135F09B4Bf312`；现有 amms 常量则是更旧的 engine `0x90f73f...` / swapper `0xb1076f...` / wrapper `0x597945...` / registry `0xDA7A...`。
4. **Fermi 当前在 Titan v2 流中的公开身份**：
   - top-level `quoteAddress` = `0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977`
   - `pricedAddresses` 包含同一个 Router 地址
   - `stateOverride` 实际修改的是新 Oracle `0x10e1A2...` 的存储槽，不再是旧 registry `0xDA7...`。
5. **共享 vault 未变化**：`0x585d44727129B9C69791B10238Ca605932938B4F`。8 个 pair 共享同一个 vault，不存在链上 per-pair 独立储备。

因此，当前 `amms-rs` 的 Fermi 模块虽然曲线模型主体已经存在，但不能直接用于生产。核心工作是把部署地址、Titan v2 流解析、实时 lane 应用、状态同步和测试全部对齐到当前 Fermi 生产部署。

---

## 2. 当前 Fermi 池子与链上事实

当前 Oracle `0x10e1A2...` 的 `getPairs()` 返回 8 个 active pair（`getPairs()` 返回带 `active` 字段的结构）：

1. WETH / USDC
2. WETH / USDT
3. WBTC / USDC
4. WBTC / USDT
5. USDC / USDT
6. cbBTC / USDC
7. cbBTC / USDT
8. WBTC / cbBTC

注意：

- Titan 实时流中的 `assetPairs` 是 maker 当前新鲜报价覆盖范围，不代表完整池子列表。实测某次 v2 快照中只出现 6 个 pair，缺少部分 pair。**池子枚举必须以链上 `getPairs()` + `isActive()` 为准，不能以实时流 `assetPairs` 为准。**
- `getPairParams(baseAsset, quoteAsset)` 是方向敏感的；base/quote 顺序需要和 Oracle 实际报价方向一致。模型初始化时的方向探测逻辑需要保留，并在新部署上重新验证。
- 合约入口关系当前实测：
  - Oracle `0x10e1...`：`getPairs()`、`isActive()`、`getPairParams()`、`traderVault()`、`swapper() -> 0xF6d5...`；
  - Router `0xF6d5...`：top-level Titan quote address，同时提供 `fermi() -> 0x10e1...`、`traderVault()`、`quoteAmounts()` 等入口；
  - vault：`0x585d...`。

开发实现前必须再次用真实 `eth_call` / trace 验证各函数的精确 ABI、返回值布局与事件 topic，不要仅依据旧模块注释推断。

---

## 3. Titan v2 流协议要求

### 3.1 端点

采用 Titan 文档当前的区域数据端点（默认 EU）：

- 状态流 WS：`wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`
- JSON-RPC：`https://eu.data.titanbuilder.xyz/data`
- 最新快照方法：`titan_getPammVenues`
- 可选价格梯子流（不参与状态同步，仅用于测试/交叉检查）：
  - `wss://eu.data.titanbuilder.xyz/ws/pamm_price_levels_v2`
  - `titan_getPammBooks`

区域端点可按现有基础设施需要扩展到 `ap.data.titanbuilder.xyz` / `us.data.titanbuilder.xyz`，但默认值必须更新到 v2。

旧的：

- `wss://eu.rpc.titanbuilder.xyz/ws/pamm_quote_stream`
- `wss://eu.rpc.titanbuilder.xyz/ws/pamm_price_levels`
- `titan_getPammStateOverrides`
- `titan_getPammPriceLevels`

不得再作为生产路径，必须从默认配置中移除或明确标记为废弃。

### 3.2 v2 消息结构

`titan_getPammVenues` 与 WS v2 都返回同一种快照结构：

```json
{
  "venues": [
    {
      "maker": "Fermi",
      "quoteAddress": "0xf6d5b2fefec7b420d9990b95790adfd3d4c4f977",
      "pricedAddresses": ["0xf6d5b2fefec7b420d9990b95790adfd3d4c4f977"],
      "assetPairs": [
        {"token_1": "0x...", "token_2": "0x..."}
      ],
      "pairSequences": [293639478022957448401256553],
      "slot": 15918228,
      "blockNumber": 26677652,
      "timestamp": 1797842758540190173,
      "stateOverride": {
        "0xaccount": {
          "balance": "0x...",
          "nonce": "0x...",
          "stateDiff": {
            "0xslot": "0xvalue"
          }
        }
      }
    }
  ]
}
```

必须满足的解析语义：

1. **顶层是 `{"venues":[...]}`，不是以 venue 地址为 key 的 map**；`titan_getPammVenues` 的 `result` 也是这个对象。
2. 一条消息可包含多个 venue；同一条消息内 venue 顺序不固定；未出现的 venue 不应视为报错。
3. 对未知 maker / 新 venue 必须宽容处理，不得因未知项导致整条消息解析失败。
4. 每个 venue 的 `stateOverride` 直接是一组账户 override，格式为 Ethereum `eth_call` state override：
   - 账户可含 `balance`、`nonce`、`code`、`state`、`stateDiff`；
   - `stateDiff` 为 `slot -> value` 映射；
   - 当前解析必须使用 `stateDiff` 并保留所有账户，不要只摘取固定地址后丢弃其余状态。
5. `slot` 是 beacon slot，对应区块时间按 `1606824023 + slot * 12` 计算；`timestamp` 是 Titan 快照生成时间（纳秒），**不能把 `timestamp` 当成区块时间**。
6. `pairSequences` 与 `assetPairs` 一一对应。同一 slot 内可能收到多次报价更新，不能用 slot 去重掉同一 slot 的后续更新；Fermi 每个 pair 需要维护独立的 sequence 单调守卫（并结合原有 lane timestamp 守卫）。
7. 状态流是快照语义，最新有效快照覆盖旧快照；RPC 冷启动/断线重连后先拉一次 `titan_getPammVenues` 作为 rebase。

---

## 4. Fermi 实时状态应用的实现要求

### 4.1 当前失效原因（必须修复）

现有实现有几层不匹配：

1. `titan_stream.rs` 的 `TitanOverridesSnapshot::parse` 只遍历顶层地址 key，v2 的 `venues` 数组会被解析成空 `per_pamm`；
2. `DEFAULT_OVERRIDES_*` 仍指向已废弃的旧端点和旧 RPC 方法；
3. `fermi_prop/titan.rs` 的 `collect_venue_overrides` 只接受旧 `swapper_address` / `wrapper_address`，当前 v2 的 venue 是 Router `0xF6d5...`，不会再命中；
4. 状态应用逻辑假设 lane 存在旧 registry `0xDA7...`，并以旧 `engine_address` 推导槽位；当前 v2 Fermi 的 `stateOverride` 在 Oracle `0x10e1...`，旧槽位公式和旧账户假设不再成立；
5. 现有默认合约常量都指向旧部署。

### 4.2 需要实现的新行为

1. **重构部署描述**
   - 引入清晰的 Fermi 部署配置结构，至少区分：
     - Oracle / core（`0x10e1...`）
     - Router / quote address（`0xF6d5...`）
     - vault（`0x585d...`）
     - 如新架构仍需要 registry / wrapper，必须经链上验证后再加入，不得沿用旧字段含义硬套。
   - `FermiPropFactory::new_default()` 指向当前生产部署；同时保留显式传入部署的构造方式，避免被单一地址写死。
   - 旧部署地址可以保留为测试/历史常量，但不能作为默认生产地址，也不能被新流匹配逻辑依赖。

2. **v2 流解析层**
   - 重写/扩展 `TitanOverridesSnapshot` 为能表达：
     - venue 级元数据（`maker`、`quote_address`、`priced_addresses`、`asset_pairs`、`pair_sequences`、`slot`、`block_number`、`timestamp`）；
     - 每个 venue 的 `stateOverride`（按账户保存完整 override，包括 stateDiff）。
   - `parse` 同时兼容单元测试需要的结构；生产默认只对接 v2。
   - 对同一消息中同账户的覆盖合并规则明确；同一 venue 后到字段覆盖前到字段。

3. **Fermi 状态应用**
   - 根据当前 Fermi venue 的 `quoteAddress` 识别 Fermi，不再按旧 swapper/wrapper 过滤。
   - 用当前 Oracle 账户 `0x10e1...` 的 `stateDiff` 更新本 pair 的 lane / 报价状态。
   - **必须重新逆向并验证新 Oracle 的存储槽布局**：
     - 抓取至少多帧包含 Fermi 的 v2 消息（建议覆盖多个 slot、多个 pair）；
     - 将 `stateDiff` 的 12 个槽位（当前一次实测：6 个 pair × 2 个槽）与 `assetPairs`、`pairSequences` 对应起来；
     - 验证数值编码（fair price / timestamp / flag / 其他状态位）是否仍与旧 `FermiLane` 相同；
     - 用 `eth_call` + `stateOverride` 调当前 Router/Oracle 的 quote 方法，与本地 `FermiPropPool` 输出逐位对拍。
   - 维护 per-pair `pair_sequence` 单调守卫；保留 lane `update_timestamp` 新鲜度守卫。
   - 记录/暴露诊断计数：解析到的 venue 数、Fermi 更新数、各 pair lane 应用数、sequence 丢包数、slot 跳变数、重连/RPC rebase 次数。

4. **状态同步来源边界**
   - **vault ERC20 余额不来自 Titan**。继续走初始化读取 + ERC20 `Transfer` 事件 + 定期链上 reconcile。
   - 当前 Fermi 8 个 pair 共享一个 vault；不要假设每个 pair 有独立储备。
   - 当前 Router/Oracle 的 swap 事件 topic、事件发出地址、pair 注册/活跃事件必须以当前部署实测为准并更新事件过滤器；旧 wrapper `Swapped` 不能直接假设仍覆盖当前执行路径。

5. **报价数学验证**
   - 保留现有 `FermiPropPool` 曲线数学（c1/c2、imbalance、IL、maxOutput、last-trade 修正），但必须用当前 Oracle 的 `getPairParams`、chain `quote` 和 Titan v2 `stateOverride` 重新做全量对拍。
   - 重点验证：
     - 8 个 pair 的 `getPairParams` 方向和参数；
     - 正反向 quote、不同金额、不同 imbalance；
     - 输出上限与 vault 余额截断；
     - 同一 slot 成交后的 last-trade 修正；
     - 报价新鲜度/stale 条件。

---

## 5. 已知 bug 与必须修复项

### 5.1 `init_batch` 克隆逻辑错误

位置：`src/propamms/fermi_prop/factory.rs` 的 `init_batch`。

现状按部署分组后只对 `seed` 调一次 `init`，随后克隆给其他 pair。但克隆循环没有使用 `_other`，只把 token 重置成 seed token；导致：

- `pair_params` 仍是 seed 的；
- `lane_index`、`virtual_address` 仍是 seed 的；
- lane、maxOutput、lastTrade、vault 余额等全部是 seed 的；
- 同一部署下其余 7 个 pair 状态错误。

要求：

- 不要克隆 per-pair 状态。每个 pair 必须独立执行 `getPairParams`、lane 初始化、`isActive`、last-trade 读取和自身虚拟身份计算；
- 可以只共享“部署级”只读数据（如 vault token 余额、链上常量）的批量读取，但必须明确区分共享状态与 per-pair 状态；
- 由于当前只有 8 个 pair，优先选择正确且简单的逐 pair 初始化；不要为性能引入错误的 clone 优化；
- 增加测试：同一部署 8 个 pair 初始化后，`token_a/token_b`、`virtual_address`、`lane_index`、`pair_params` 必须彼此正确对应。

### 5.2 参数夹具与链上不一致

位置：`src/propamms/fermi_prop/mod.rs` 测试夹具约第 983 行。

当前夹具写死 `pair_params.a = 5e17`，但链上旧 engine 的 `getPairParams(WETH, USDC)` 实际为 `2e17`，`docs/fermi_prop/internal.md` 的 M4.6 也记录为 `2e17`；`types.rs` 注释仍写 `5e17`。这导致当前 `cargo test --lib fermi_prop::` 出现 4 个失败：

- `engine_quote_forward_matches_chain`
- `engine_quote_reverse_matches_chain`
- `engine_quote_il_boundary`
- `engine_quote_imbalance_sweep_matches_chain`

要求：

- 修正夹具及所有注释/文档中的参数值，使测试向量与真实链上快照一致；
- 单测不要依赖实时 RPC；实时 RPC/Fork 对拍放到可显式运行的 integration test；
- 升级到新部署后重新采集新 Oracle 的 8 个 pair 参数作为真实向量。

### 5.3 旧测试已失效

- `tests/fermi_prop/mainnet_sync_drift.rs` 绑定旧 engine/wrapper/registry、旧事件地址和旧 RPC 逻辑；
- `tests/fermi_prop/ws_live_verify.rs` 绑定旧 Titan v1 端点和旧快照结构，并标记 `#[ignore]`；
- 这两个测试需要重写为当前部署 + Titan v2 的对拍测试，否则不能作为生产可用性的依据。

---

## 6. 测试与验收标准

### 6.1 必跑测试

1. **离线单元测试**
   - `cargo test --lib fermi_prop::`：全部通过；
   - 新增 v2 解析用例：
     - `titan_getPammVenues` 的 `{venues:[...]}` 结构；
     - 多 venue、未知 venue、Fermi venue 识别；
     - `stateOverride` 嵌套 `stateDiff`、余额/非余额账户混合；
     - slot/blockNumber/timestamp/pairSequences 解码；
     - 同一 slot 多次更新按 sequence 顺序应用；
     - 断线重连后 RPC snapshot rebase。
   - 新增 `init_batch` 回归测试（上述 8 pair 验证）。
   - 新增 Fermi 状态应用测试：向 pool 注入 v2 Fermi stateOverride，断言对应 pair lane/quote 变化。

2. **主网 Fork / RPC 对拍测试**
   - 使用当前 Oracle `0x10e1...`、Router `0xF6d5...`、vault `0x585d...`；
   - 使用 Titan v2 实时抓到的真实 stateOverride，将其与 `eth_call` 的 state override 参数合并；
   - 对至少 3 个不同金额、每个 active pair 做本地 quote 与链上 quote 对比，要求逐位一致（或明确记录因取整产生的固定舍入偏差为零）；
   - 验证 vault 余额本地账本与 `balanceOf(vault)` 一致；
   - 验证 stale/lane 更新行为与链上 `StaleUpdate` 语义一致。

3. **实时 WS 长跑测试（默认 `#[ignore]`，手动/生产前执行）**
   - 连接到 `wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`；
   - 至少运行 10 分钟并覆盖多个 slot 和连续报价更新；
   - 验收统计：
     - `snapshots > 0`；
     - `Fermi snapshots > 0`；
     - `lanes_applied > 0`；
     - `lane_mismatches == 0`；
     - `quote_mismatches == 0`；
     - `balance_mismatches == 0`；
     - 无持续重连/解析失败刷屏。

### 6.2 生产可用性验收

- 默认配置不再引用任何旧 Titan v1 端点、旧 `titan_getPammStateOverrides` 或旧 Fermi 生产地址；
- StateSpace 中恰好存在当前 8 个 active pair，且每个 pair 的 token、参数、lane、虚拟地址正确；
- 收到 Titan v2 Fermi 更新时，StateSpace 能触发对应 pair 的状态变化通知；
- 在 fork 与实时流验证中，本地模拟结果与当前生产 Router/Oracle 的报价一致；
- 文档明确说明：Fermi 实时报价唯一生产来源是 Titan v2 流，vault 余额来自链上同步，不能将 poolindex 静态数据当作报价状态。

---

## 7. 与 poolindex / 清算系统的接口约束

本次不需要实现 poolindex，但 amms 的最终 API 需要让 poolindex 可以无歧义构造 Fermi pool：

- 默认生产部署地址可从 amms 常量/默认 factory 获取；
- 显式构造 `FermiPropFactory::new(...)` 仍可用，便于 poolindex 从数据库配置恢复；
- 每个 pair 的确定性 `virtual_address` 必须基于当前 Oracle/部署地址与**排序后的 token 对**计算（`("FermiProp", oracle, min(token), max(token))`），确保 StateSpace 和 poolindex 一致；
- `base_asset` / `quote_asset` 的报价方向必须可显式保留，不要只依赖排序后的 `token_a/token_b`；
- 在文档中给出 poolindex 应落库的静态字段：`oracle`、`router`、`vault`、`base_asset`、`quote_asset`、`virtual_address`；明确 poolindex 不存 lane/实时报价。

---

## 8. 交付清单

开发者提交 PR 时应包含：

1. 更新后的 `fermi_prop` 部署地址与可配置部署结构；
2. Titan v2 端点、RPC 方法、消息结构解析与新快照应用逻辑；
3. 新 Oracle stateDiff / lane 槽位逆向验证结果（文档或测试中固化）；
4. `init_batch` 修复；
5. 测试夹具修正，4 个失败单测全部通过；
6. 新部署 + v2 的主网 fork 对拍测试、实时 WS 长跑测试（至少提供手动运行命令）；
7. 更新 `docs/fermi_prop/internal.md`，移除“旧部署 100% 对齐”的过期描述，记录当前部署地址、v2 流结构、槽位推导与新验收结果；
8. 不修改 poolindex / aave-liquidation / 执行合约。

---

## 9. 参考

- [Titan PropAMMs 文档](https://docs.titanbuilder.xyz/propamms)
- [Titan Takers / pAMM state stream v2](https://docs.titanbuilder.xyz/propamms/takers)
- [LambdaClass propamm-router-contracts](https://github.com/lambdaclass/propamm-router-contracts)
- LambdaClass changelog：2026-10-16 记录 Titan v2 pAMM feeds 默认切换与 v1 废弃
- `amms-rs/docs/fermi_prop/internal.md`
