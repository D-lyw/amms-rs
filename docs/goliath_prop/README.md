# GoliathAMM PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：router/Vault/PriceEngine 结构、
  slot0 打包与 `isActive`、库存偏斜/规模冲击的精确整数定价、`p_final`
  严格价格护栏、事件与新鲜度边界。
- [`implementation.md`](implementation.md) — amms 模块设计：字段、init、
  虚拟地址、Swapped 路由、vault 库存 ledger rebase、Titan v2 stateOverride
  报价主源、freshness gate 与 StateSpace 接线。
- [`internal.md`](internal.md) — 逆向实测与对拍记录（Sourcify 验证、codehash、
  slot0/余额样本、`debug_traceCall` 证据、与初始调研的两处修正）。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 快速事实

- 入口 `GoliathAMM`：`0x4367985A63063fc970b009c6E599e9225181f551`
- **Titan v2 venue**：`titan_getPammVenues` 返回 `maker="Goliath"`、
  `quoteAddress=0x4367…`；`stateOverride[priceEngine].stateDiff[slot0]` 是
  下一目标块报价，`assetPairs` / `pairSequences` / `slot` / `blockNumber` 随帧携带
- 4 个 pair，每个一个 Vault + 一个 PriceEngine；`Swapped` 由 router emit；
  `updatePrice`/`addPair`/`setPriceEngine` **无事件**（价格不靠链上轮询）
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

# 当前 Titan v2 公共流确认 Goliath venue + 4 个 engine slot0 应用（ignored）
AMMS_CODEGEN=0 cargo test --test goliath_prop live_titan -- --ignored --nocapture

# mainnet fork（anvil，fork block 26,693,489）4 对 × 双向真实 swap 对拍
# anvil --fork-url <archive-rpc> --fork-block-number 26693489 --port 8549 --accounts 0
GOLIATH_FORK_RPC_URL=http://127.0.0.1:8549 \
  AMMS_CODEGEN=0 cargo test --test goliath_prop fork_swap -- --nocapture

# 300s Titan v2 WS live drift（archive/mainnet RPC + 公共 Titan WS）
ETHEREUM_PROVIDER=<mainnet-rpc> GOLIATH_LIVE_VERIFY_SECS=300 \
  AMMS_CODEGEN=0 cargo test --test goliath_prop live_sync -- --ignored --nocapture
```

当前结果（2026-12-25）：

- `cargo test --lib goliath_prop`：**32/32** 通过
  （slot0 编解码、虚拟地址、USDC/WETH 与 WBTC 两份链上样本、ceil-diff、
  严格价格护栏边界、溢出、ledger anchor/record/rebase、Swapped 方向、
  `simulate_swap_mut` 库存反馈、`calculate_price`）。
- `cargo test --test goliath_prop`：**3 passed / 3 ignored**（StateSpace 的
  Swapped 路由、跨 pair 隔离、未知 pair 消费 + fork 测试在未设
  `GOLIATH_FORK_RPC_URL` 时自动 skip）。ignored live：archive `init_batch`、
  Titan v2 venue/slot0 应用、Titan WS 长程。
- mainnet fork（anvil fork block **26,693,489**，4 对均 active）：
  **8/8** 个真实 `GoliathAMM.swap(...)`（4 pair × 双向）返回值 == fork 上
  `GoliathAMM.quote` == 本地 `simulate_swap`，逐 wei 一致；金额/预期样本见
  `tests/goliath_prop/fork_swap.rs`。
- 大额容量边界（fork 实测）：USDC/WETH 最大非零输入 187,231,702,116 raw →
  124.169264400170725317 WETH；下一 wei 的 view quote=0、swap
  revert `"insufficient output"`。`cap` 不是最大可成交数量（这个成功样本
  out=124 WETH > cap 50 WETH），只是规模冲击分母 clamp。本地
  `simulate_swap` 对 out==0 返回 `Err`，`quote_exact_in` 保持 view `Ok(0)`。
- 300s Titan v2 WS live drift：**0 mismatch**；`snapshots=50
  goliath_snapshots=50 quotes_applied=200 samples=28 quotes_checked=168
  pair_dirs=8`（全部 4 对 × 双向覆盖），`swapped_logs_applied=2`。
- live（`--ignored`，archive RPC）：**1/1** 通过；在 block 26,693,492 用
  `init_batch` 补齐 4 个池，校验 USDC/WETH `vault/engine/decimals/price/fee/
  expiry/balances` 以及 `1e6 USDC→WETH` / `1e18 WETH→USDC` 两份真实 quote。
- 额外 state-override 对拍：4 个 pair × 2 方向 × amount `{1e6,1e8,1e12}` =
  **24/24** 与链上 `quote` 一致（含 0 与 revert 边界；details in `internal.md`）。

## 2026-12-28 review 修复

- `init_batch` 单池错误隔离：未知 engine/单池失败不再拖垮其他 Goliath 池。
- `simulate_swap_mut` 改为 ledger 的 **sim overlay**，不写真实块 entries；真实
  `Swapped` / 成功 `anchor`/`rebase` 清空 overlay（不再与下一块事件撞块双计）。
- `apply_snapshot` 字段级合并：新增 `chain_snapshot_block`；同 vault/engine、
  quote 仍 fresh 且 `quote_block > snap.block` 时保留 Titan 报价；旧于
  `chain_snapshot_block` 的快照不能回卷 vault/engine/cap/guard/pair_listed。
- Goliath 接入通用 maintenance coverage 与 pending Resync 的专用 merge
  helper（锁外 fetch → 写锁内对 current existing 合并），不再被
  `last_synced_block` 水位闸门挡住；见 `implementation.md` §8.4。
- 修复后复验：Goliath lib 32/32；fork 8/8 + capacity boundary；archive init
  live 1/1；Titan venue live 1/1；45s live drift 32 quote checks / 0 mismatch /
  8 pair-dirs。

## 已知边界

- 只支持 Ethereum 主网当前四对；新增 engine/pair 必须先更新
  `goliath_engine_config`（cap 与护栏是字节码常量）。
- 没有链上 exact-out；`simulate_swap_exact_out` 返回 `UnsupportedSwapExactOut`。
- 价格主源是 **Titan v2 stateOverride**；没有可用 Titan 快照或
  `quote_block != processed_head+1` / `expiry <= block_time(quote_slot)` 时
  `simulate_swap` / `calculate_price` / `has_sufficient_liquidity` 一律拒绝
  （不用链上旧 slot0 充数）。`quote_exact_in` 是纯数学入口。
- 余额主通道是 `Swapped` 事件；`init_batch`/maintenance 的链上快照只做 ledger
  rebase 与 vault/engine/decimals 兜底。没有 Goliath 专用 slot0 轮询任务。
- 新 pair 的运行时发现仍需要 factory `discover` + `with_amms` 重载；本模块
  不自行做全局 `getPairs` 热发现。pair 删除/恢复靠 maintenance 的 `getVault`
  标 `pair_listed`。
