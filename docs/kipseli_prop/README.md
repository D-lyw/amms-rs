# Kipseli PropAMM 文档（Ethereum 主网）

- [`protocol.md`](protocol.md) — 协议机制：wrapper 调用链、PUR lane、
  chunk、stage-1 tier 积分、adjustToBalance 路径积分、vault cap、freshness。
- [`implementation.md`](implementation.md) — amms 模块设计：字段、init、
  Titan snapshot、quote/simulate、factory、事件路由、StateSpace 接线。
- [`internal.md`](internal.md) — 逆向实测与对拍记录（含被推翻的早期假设）。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 验证

```bash
# 定向单测（当前 15 个）
AMMS_CODEGEN=0 cargo test --lib kipseli_prop

# 全部库测试（可选，时间较长）
AMMS_CODEGEN=0 cargo test --lib
```

2026-12-24 的回归基于主网 snapshot block 26700137（Ethereum，WETH/USDC）：

- `quote` 的 stage-1 tier 积分：120 个随机 WETH 量逐位一致；
- `adjustToBalance`：4 token × 2 方向 × 80 组 = 320 组随机输入，整数逐位一致
  （包括跨 `tokenTargetBalance` 的路径；之前的中点近似被证明是错的）；
- 8 个 WETH/USDC wrapper quote 点（0.1/1/10/100 WETH 与 1000/10000/100000/500000
  USDC）全部逐位一致；500000 USDC→WETH 验证 vault WETH min cap；
- 单测覆盖 chunk 顺序、lane slot、虚拟地址、freshness、pairSequences 幂等、
  Swapped vault 账本、跨越 target 的 adjuster 积分与 exact-out 最小反解。

**未做**：本次提交没有跑数分钟 Titan WS 长测；没有周期链上 reconcile。
Kipseli 的 lane 只能来自 Titan stream；断流时 lane freshness 会拒绝旧价。
