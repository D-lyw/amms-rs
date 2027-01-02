# TaurusFi propAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制；最终 v3/v4 结论在 §10/§11。
- [`internal.md`](internal.md) — live 复核、容量边界与推导。
- [`implementation.md`](implementation.md) — amms-rs 模块设计与实现。
- [`fork_validation.md`](fork_validation.md) — fork matrix / 300s live drift 结果。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 当前状态（2026-12-28）

**已实现** `src/propamms/taurusfi_prop/`（`types` / `mod` / `titan` / `batch` / `factory`），
并接入 `AMM::TaurusFiPropPool`、`Variant`、factory、value filter、StateSpace、Titan consumer。
`AMMS_CODEGEN=0 cargo test --lib taurusfi` → **20 passed**。

机制（最终口径）：

- `A = buy8(8) | sell8(8) | step(24)`；`step == 0` 用 `getParams()[0]`。
- `F_bp = f(byte) = byte==0 ? 10000 : floor(byte*10000/255)`；
  `cap_out_i = bal_out * F_bp * w_i / (10000 * Σw)`；
  `cap_in_i = ceil(cap_out_i * D / p_i)`（sell）/ `ceil(cap_out_i * p_i / D)`（buy）。
- `p_i = mid ∓ offset ∓ i*step`；尾档 i=4 再 ∓ `tail*step`，
  `tail = getParams()[11]+getParams()[12]`；`p_i<=0` 的档丢弃。
- 权重：`getLiquidity()[0..5]` = sell base，`[8..13]` = buy base；Σw 取 params[6]/[7]。
- 同块 consumed 按 input raw 存储：exact-in 用
  `avail_out = cap_out - floor(skip*factor)`，满档返回 `avail_out`；
  exact-out 已实现同块 consumed 反算。
- `quoteExactOut` 已实现；`simulate_swap_exact_out` 已 override（不写 consumed，见 review gap）。
- `headerTs == block.timestamp` 且 `numSlots == 1`；`quote_block == processed_head+1`。
- 更早的 v2 文档段落（`mode4`、20-bit `lo`、旧 cap 公式）仅作历史，v3/v4 已被 §10/§11 覆盖。
