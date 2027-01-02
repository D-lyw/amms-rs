# Jolt PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制；**§4–5 为当前 exact-in v10 权威公式**。
- [`internal.md`](internal.md) — 逆向/链上复核与验证记录（§2.7 为 v10 闭合验证）。
- [`implementation.md`](implementation.md) — amms 模块接入设计。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 当前状态速览

- venue：`0xc72F21E158B62658fdCb745D786A43A205030f3c`
  （impl `0x105ea6d54b724890496a69948ed55636c721a140`）
- exact-in 定价：flavour B/NB + 自校正循环（v10），见 protocol §4–5
- `f0 & 8` 的稳定币 pair 只允许 flavour_B 方向（方向随库存变化，非固定 token0→token1）；另一方向 revert `0xc7eb3784`
- quote 与 swap 的 amountOut 逐位一致（真实 swap 已验证）
- 已通过：13 单测；24 个冻结 exact-in 与 24 个冻结 exact-out 链上 case；
  实时扩展 matrix 670 exact-in + 232 exact-out / 0 failures；
  扩展 matrix 5 轮约43分钟漂移全过（另有早期10轮 exact-in 漂移）
- `quoteExactOut` v2 已实现并接入 `AutomatedMarketMaker::simulate_swap_exact_out`（freshness gate）；``math.rs::quote_exact_out``（clamped-B 用 G0–G3），
  24 条链上向量 24/24；`swapExactOut` 的合约语义已在 protocol §4.3；vault 结算/tokenBudget/事件等
  链上执行副作用属于 out-of-scope（amms-rs 只做报价/定价，不做交易回放）
- 外部反编译随机集仍报告极少数 clamped flavour B high ±1 未覆盖；
  不声称对任意 state/amount 穷尽
