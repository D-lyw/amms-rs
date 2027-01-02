# Kipseli PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：wrapper 调用链、PUR lane、chunk、
  stage-1 tier 积分、`used[tokenIn]` 同块累计输入、`adjustToBalance` 路径积分、
  vault cap、freshness、动态 adjuster 参数。
- [`implementation.md`](implementation.md) — amms 模块设计：字段、init、
  Titan snapshot、quote/simulate、factory、事件路由、StateSpace 接线。
- [`internal.md`](internal.md) — 逆向实测与对拍记录（含被长测推翻的假设）。
- [`fork_validation.md`](fork_validation.md) — mainnet fork 真实 swap 验收的复现步骤。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。
合约 runtime codehash / 升级识别索引：[`../propamm_versions.md`](../propamm_versions.md)
及 [`protocol.md`](protocol.md) §1.1。

## 验证命令

```bash
# 33 个定向单测（纯本地）
AMMS_CODEGEN=0 cargo test --lib kipseli_prop

# StateSpace 事件路由测试（2 个）
AMMS_CODEGEN=0 cargo test --test kipseli_prop event_routing

# mainnet fork 真实 swap（需先按 fork_validation.md 准备 26705255 fork）
KIPSELI_FORK_RPC_URL=http://127.0.0.1:8546 \
  AMMS_CODEGEN=0 cargo test --test kipseli_prop fork_swap -- --nocapture

# 固定 block 26705386 的 used-volume 真实 quote（需 archive RPC；ignored）
ETHEREUM_PROVIDER=https://eth.drpc.org \
  AMMS_CODEGEN=0 cargo test --test kipseli_prop used_volume -- --ignored --nocapture

# Titan v2 WS 5 分钟 live drift（ignored；使用 archive-capable RPC）
ETHEREUM_PROVIDER=https://ethereum-rpc.publicnode.com \
  KIPSELI_LIVE_VERIFY_SECS=300 KIPSELI_LIVE_SAMPLE_SECS=20 \
  KIPSELI_LIVE_QUOTES_PER_COMBO=3 \
  AMMS_CODEGEN=0 cargo test --test kipseli_prop live_sync -- --ignored --nocapture
```

## 已通过的结果（2026-12-25）

### 2026-12-26 修复：vault 余额改用 ERC20 Transfer 账本，quoteWrapper 事件只维护 used

绕过 wrapper 的 swap 只发 quoteWrapper 事件（topic0 `0xa441699e…c5b0`）而不发
wrapper `Swapped`。第一版修复曾用 quoteWrapper 事件同时更新 vault 余额 + used；
review 后又改成更完整的模式：

- **vault 余额**以 token 合约的 ERC20 `Transfer` 账本为准（`from==vault || to==vault`）：
  覆盖全部 swap 结算（wrapper / 直接 propAMM / 直接 quoteWrapper）与非 swap 的直接
  转账；
- **同块 `used[tokenIn]`** 由 quoteWrapper swap 事件的 `amountIn` 推进（只保留这个用途，
  事件不再改 vault 余额，避免和 Transfer 双计）；
- wrapper 自己的 `Swapped` 不订阅；`sync_events` = `[quoteWrapperSwap, ERC20Transfer,
  BadPenaltySet, CurveSet]`，query address 增加 `token0`/`token1`，Transfer 走
  `resolve_vault_transfer_targets`（Fermi/Kipseli 并集）。
- 回归覆盖 block 26712241 的真实 quoteWrapper-only swap（vault cbBTC 191,991,137 →
  183,822,695）、非 swap vault 转账、quoteWrapper 事件不改余额、双事件只记一次。

详见 [`../reports/2026-12-26_kipseli_vault_balance_quote_wrapper_sync_gap.md`](../reports/2026-12-26_kipseli_vault_balance_quote_wrapper_sync_gap.md) §11。

### 本地单元测试：33/33

覆盖 chunk 顺序 / lane slot / 虚拟地址 / freshness / pairSequences 幂等、
stage-1 tier discount、跨 target 的 adjuster 路径积分、vault cap、exact-out
最大最小反解、`minSlippageInBps=-3` 边界、Titan registry account key、
ERC20 Transfer / quoteWrapper used / `CurveSet` / `BadPenaltySet` 的参数更新、
同块 `used[tokenIn]` 逐位对拍。

### 四 token snapshot 对拍

block `26705255` 的真实 chain lane（WETH/WBTC/USDT/cbBTC 两个方向，共 **26 个**
quote 点）与 wrapper.quote 逐位一致。

研究阶段还做过：120 个 WETH 随机 stage-1 量、4 token × 2 方向 × 80 = 320 组
`adjustToBalance` 调用、vault cap 边界。`used` 网格：sell 28 个交叉点 + buy 8 个
交叉点全部逐位一致。

### mainnet fork 真实 swap

`tests/kipseli_prop/fork_swap.rs` 的 **10/10** 个实际 `wrapper.swap(...)`（4 pair ×
双向 8 个 + block 26705255 两个真实 `Swapped` 输出）逐位一致。
block 26705255 的两个真实事件：

- cbBTC→USDC：`amountIn=9,175,764`，`amountOut=4,557,183,750`
- WBTC→USDC：`amountIn=794,813`，`amountOut=394,727,199`

### same-block `used[tokenIn]` 真实 quote

block `26705386` 先有真实 WBTC→USDC swap（amountIn=2,585,727），随后 quote 必须用
`Stage0(used+amount) - Stage0(used)` 的两次独立 floor：

- 1,000,000 WBTC raw → `497,510,308`
- 10,000,000 → `4,974,825,691`
- 100,000,000 → `49,736,077,226`

3 个点与 block 上的 `wrapper.quote` 逐位一致（`used_volume` 测试）。

### 5 分钟 Titan v2 WS live drift

2026-12-25 使用 `eth.drpc.org`/`publicnode` 前后跑过多轮后，最终一轮：

- **300 秒**（总执行 352s），`snapshots=67`，`kipseli_snapshots=48`，
  `lanes_applied=192`，`samples=32`，`swapped_logs=2`，`adjuster_logs=0`
- **`quotes_checked=192`，`quote_mismatches=0`，`both_none=0`**
- 四 pair × 双向共 8 个方向全部覆盖
- 本轮 2 条真实 `Swapped` 用于推进 used；该时间段没有 adjuster 事件（所以
  adjuster 事件更新由真实主网日志样本/单测覆盖，另两轮 live 已暴露过其必要性）。

## 已知边界 / 未做

- 无专用 lane reconcile（lane 只能来自 Titan）；已接系统通用 maintenance coverage
  兜底（`Variant::sync_all_pools`→`batch::init_batch`，消费方默认360s），
  周期重读 vault/engine/adjuster。详见 `protocol.md` §10。
- `quoteEngine` / quoteWrapper / adjuster 无已验证源码，数学来自 trace + 逐位对拍。
- `slippageCurve.B` 非零未支持（当前四个 token B 恒 0）；`used` mapping 的
  Solidity 槽键推导未命名（实现按 block + quoteWrapper swap 事件的 `amountIn`
  重建语义）。
- Titan snapshot 的 stateDiff 无 vault balances / used / adjuster 动态参数；这些
  分别来自 balanceOf、ERC20 Transfer、quoteWrapper swap 事件、adjuster 事件。
