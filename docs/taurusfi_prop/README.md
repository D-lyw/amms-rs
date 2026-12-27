# TaurusFi propAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：角色/地址、PrioUpdateRegistry lane、
  word 位布局、新鲜度与目标块、五档 exact-in 定价、容量闭式 `F(buy8/sell8)`、
  同块 consumed、Swapped、Titan v2 数据源、前期 v2 报告的勘误。
- [`internal.md`](internal.md) — 2026-12-26/27 live 复核：Titan/eth_simulateV1 方法、
  lane 解码、容量边界、F 闭式的推导与验证（§8）、其他实测与未解释项。
- [`implementation.md`](implementation.md) — amms-rs 模块设计（**设计稿，尚未
  实现**）：字段、Titan apply、StateSpace 接线、freshness gate、测试计划。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 当前状态（2026-12-27）

**已实现** `src/amms/taurusfi_prop/`（`types` / `mod` / `titan` / `batch` / `factory`），
并接入 `AMM::TaurusFiPropPool`、`Variant`、factory、value filter、StateSpace
query/resolver、`titan_consumer`。定向单测：
`AMMS_CODEGEN=0 cargo test --lib taurusfi` → **18 passed**（含 live word 解码、
7 条跨档 quote 向量、两个方向的容量边界、freshness、同块 consumed、Titan
apply/sequence guard、Swapped/Transfer 事件路由、exact-out live 向量）。

**机制（含容量系数闭式）已闭合。**

- 总容量 = `bal_out * F_bps / 10000`，`bal_out` 是 out-token 的 vault 余额。
- `hi = A >> 20` 不是单一数，是 `buy8(8) | sell8(8) | mode4(4)`：
  - `F_buy_bps = f(buy8)`，`F_sell_bps = f(sell8)`（live `mode4==0`）
  - `f(x) = x==0 ? 10000 : floor(x*10000/255)`（0 与 255 都是满额）
  - 不是 `hi/2^20`；lived 的 `mode4` 全为 0，非 0 的语义未定（实现按不支持处理）
- 五档价格：sell `mid-down-i*lo`、buy `mid+up+i*lo`，逐档 floor；
  `D=10^(6+d_base-d_quote)/priceScale`。
- `headerTs == block.timestamp` 且 `numSlots==1`；Titan 的 `blockNumber` 是
  next block，`slot` 给出 `block.timestamp = 1606824023 + 12*slot`。
- `quote(0)` 实际 revert `0x1f2a2005`（不是返回 0）；非零小额可以返回 0。
- `quoteExactOut`（`0x7020df95`）已实现：同一 5 档阶梯的反演，逐档 ceil；
  `simulate_swap_exact_out` 已 override。
- 同块 consumed：
  `exact-in` 从 cap_in 前部扣 skip；`exact-out` 的该档剩余 output 为
  `cap_out - floor(skip*factor)`（同块 swap→quote/quoteExactOut 已实测）。
- WETH/USDT 卖方向不是“恒 revert”，只是 vault USDT 很小、容量很小。
