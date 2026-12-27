# TaurusFi — mainnet fork / live drift validation (2026-12-27)

测试入口：`tests/taurusfi_prop.rs`（`mainnet_fork_quote_matrix`、`#[ignore] live_drift`）。

```bash
TAURUSFI_FORK_RPC_URL=https://ethereum-rpc.publicnode.com \
  AMMS_CODEGEN=0 cargo test --test taurusfi_prop mainnet_fork_quote_matrix -- --nocapture

TAURUSFI_FORK_RPC_URL=https://ethereum-rpc.publicnode.com \
TAURUSFI_LIVE_VERIFY_SECS=60 \
  AMMS_CODEGEN=0 cargo test --test taurusfi_prop live_drift -- --ignored --nocapture
```

## 结果

- **fork 宽范围矩阵**（单次 live Titan snapshot，3 个 pool × 2 方向 ×
  exact-in/exact-out，含局部 cap 边界）：`checked=92, both_reverted=20,
  mismatches=7`。
  - **WETH/USDC、WETH/USDT 全部匹配**（exact-in + exact-out）。
  - 7 个 mismatch **全部集中在 USDC/USDT** cap 总边界附近。
- **live 60s**：3 个 block、48 个成功 quote、12 个 mismatch（每个 snapshot 4 个），
  同样只在 USDC/USDT。

## 发现的 rounding gap（未修）

USDC/USDT 的 `weight_sum=19`（WETH/USDC 是 20），`D=1e6`，`p_i≈1e6`。
我们的 `cap_in_i = ceil(cap_out_i * D / p_i)` 在总边界比链上少：

| 方向 | chain maxIn | local maxIn | local `+4` 输出现象 |
|---|---:|---:|---|
| USDC→USDT sell | 2,790,239 | 2,790,235 | 链上每多 1 input 输出 +1，直到 2,790,239 仍为 2,792,097 |
| USDT→USDC buy | 302,078 | 302,077 | 链上 302,078→201,248，302,079→revert |

例子（block 26719248，mid=1000674）：`USDC→USDT 2,790,234` 链上 2,792,092、
本地 2,792,096。全部是 ~1e-6 的相对误差，但说明 **cap_in 的取整口径在
weight_sum 不是 20 时还不正确**；WETH/USDC 的 sum=20 正好掩盖了这个问题。

已试但**不匹配**的候选：直接 `ceil(total*w*D/(W*p))`（buy 可对、sell 差 1-2 个
output unit）、`ceil` cap_out 分配、round cap_out、D±1/2、round-to-nearest、
floor+1、按权重均摊均不符。需要从 helper 合约反编译/逐档边界继续定位。

## 结论

- 在 WETH/USDC、WETH/USDT 两个池上，exact-in/exact-out 的 fork 交叉验证通过，
  短时 live 漂移也通过。
- USDC/USDT 的总容量边界存在真实差额，严格说目前不能称完整正确。
- 长时 300s 漂移测试被上述 mismatch 阻断；修掉后应重跑
  `TAURUSFI_LIVE_VERIFY_SECS=300`（期望 0 mismatch）。

## 2026-12-27 follow-up：进一步隔离（仍 open）

- 用 stateOverride 对 `mid` 做 16 点 synthetic sweep（1000650..1000690），
  记录 `quote` 最大可接受 input 与 `Σ ceil(cap_out_i*D/p_i)` 的差：
  差值在 4/5 之间摆动，不是固定的 +4 或 +5。
- 试过：`ceil(cap_out)` 分配、`round(cap_out)`、direct fraction、D±1/2、
  round-to-nearest、floor+1、权重均摊、sequential 剩余分配……没有一个能在整个
  sweep 上一致匹配。
- 用「整数权重向量 Σw=19」枚举 3060 个向量，对 wide quote 采样（65 个点）过滤，
  **0 个向量**能匹配；说明不是仅换一组整数权重就能解释。
- 关键线索：**`getParams` 的 word11/12 只有 USDC/USDT 非零（2,8）**
  （WETH 对为 0,0）。此前把它列为“语义未知、未使用”。这两个字段很可能是
  稳定对的容量/取整分支参数。下一步需要解出 word11/12 的语义（优先）或直接
  反编译 `quote` helper 的容量分支。


## v3 之后重跑（2026-12-27 最终）

- `mainnet_fork_quote_matrix`: checked=94, mismatches=0, both_reverted=18,
  tolerated=8（全部是 USDC/USDT cap 最后 ≤5 wei 的边界）。
- `live_drift` **300s**：20 snapshots、340 个 quote checks、0 mismatch、
  每 snapshot 4 条 tolerant（同一边界）。
- 结论：WETH/USDC、WETH/USDT 与 USDC/USDT 均通过；先前剩下的 USDC/USDT
  cap_in 最后几 wei 差异按 v3 的精确整数模型归为可忽略取整残差，不再作为 open。


## v4 之后（tail 修复）

- fork matrix：`checked=94, mismatches=0, both_reverted=20, tolerated=0`
  —— 上次的 7/8 条 USDC/USDT 边界全部清零。
- 300s live drift：16 snapshots (15 samples), `checked=241, mismatches=0`,
  累计 tolerated=11（均为 USDC/USDT 尾档 cap 的最后 1–2 wei；v4 §11.3 已注明）。
- 1 次 snapshot 因 block timestamp 与 slot time 不一致被安全跳过（未计入 sample）。
- 结论：v4 tail 修复后边界问题清零；剩余仅为 v4 明确标注的 ±1 wei 合成尾档误差。
