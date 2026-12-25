# GoliathAMM PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：router/Vault/PriceEngine 结构、
  slot0 打包与 `isActive`、库存偏斜/规模冲击的精确整数定价、`p_final`
  严格价格护栏、事件与新鲜度边界。
- [`implementation.md`](implementation.md) — amms 模块设计：字段、init、
  虚拟地址、Swapped 路由、vault 库存 ledger rebase、12s slot0 轮询 /
  60s 全量对账与 StateSpace 接线。
- [`internal.md`](internal.md) — 逆向实测与对拍记录（Sourcify 验证、codehash、
  slot0/余额样本、`debug_traceCall` 证据、与初始调研的两处修正）。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 快速事实

- 入口 `GoliathAMM`：`0x4367985A63063fc970b009c6E599e9225181f551`
- 4 个 pair，每个一个 Vault + 一个 PriceEngine；`Swapped` 由 router emit；
  `updatePrice`/`addPair`/`setPriceEngine` **无事件**
- slot0 = `price u128 | fee u64 | expiry u64`；`isActive = expiry > ts`
- 价格 = `p` + 库存 skew + 规模冲击 + 基础费（每一步整数 floor），
  `diff=(abs+1)/2`；护栏作用在最终有效价 `p_final`
- 链上只支持 exact-in；push-payment；无 LP/回调/pause

## 验证命令

```bash
# 本地定向单测（slot0/虚拟地址/数学/护栏/ledger/simulate）
AMMS_CODEGEN=0 cargo test --lib goliath_prop

# StateSpace 的 Swapped 事件路由（合成 log，无需 RPC）
AMMS_CODEGEN=0 cargo test --test goliath_prop

# 主网 archive block 26,693,492 的 init_batch + 真实 quote 对拍（ignored）
ETHEREUM_PROVIDER=... AMMS_CODEGEN=0 cargo test --test goliath_prop live_init -- --ignored --nocapture
```

当前结果（2026-12-25）：

- `cargo test --lib goliath_prop`：**22/22** 通过
  （slot0 编解码、虚拟地址、USDC/WETH 与 WBTC 两份链上样本、ceil-diff、
  严格价格护栏边界、溢出、ledger anchor/record/rebase、Swapped 方向、
  `simulate_swap_mut` 库存反馈、`calculate_price`）。
- `cargo test --test goliath_prop`：**2/2** 通过（StateSpace 的 Swapped 路由、
  跨 pair 隔离、未知 pair 消费）。
- live（`--ignored`，archive RPC）：**1/1** 通过；在 block 26,693,492 用
  `init_batch` 补齐 4 个池，校验 USDC/WETH `vault/engine/decimals/price/fee/
  expiry/balances` 以及 `1e6 USDC→WETH` / `1e18 WETH→USDC` 两份真实 quote。
- 额外 state-override 对拍：4 个 pair × 2 方向 × amount `{1e6,1e8,1e12}` =
  **24/24** 与链上 `quote` 一致（含 0 与 revert 边界；details in `internal.md`）。

## 已知边界

- 只支持 Ethereum 主网当前四对；新增 engine/pair 必须先更新
  `goliath_engine_config`（cap 与护栏是字节码常量）。
- 没有链上 exact-out；`simulate_swap_exact_out` 返回 `UnsupportedSwapExactOut`。
- 默认用最后 slot0 快照作为指示报价（不做 expiry 硬门）；需要严格同块语义
  的调用方用 `is_active_at(target_ts)` / `expiry` 再 gate。
- 新 pair 的运行时发现仍需要 factory `discover` + `with_amms` 重载；本模块
  不自行做全局 `getPairs` 热发现。pair 删除/恢复靠周期 `getVault` 标
  `pair_listed`。
