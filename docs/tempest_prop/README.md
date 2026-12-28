# Tempest PropAMM 文档

- [`protocol.md`](protocol.md) — 协议机制（定价公式、lane 编码、freshness、失效条件）。
- [`implementation.md`](implementation.md) — amms 模块设计（结构、状态、同步、测试）。
- [`internal.md`](internal.md) — 逆向证据与对拍记录。

横向总览：[`../propamm_protocols.md`](../propamm_protocols.md)。

## 验证

```bash
# 定向单测（19 个）
cargo test --lib tempest_prop

# 5 分钟 Titan v2 WS 漂移验证（需要 Ethereum RPC）
ETHEREUM_PROVIDER=<rpc> TEMPEST_LIVE_VERIFY_SECS=300 \
  cargo test --test tempest_prop live_sync -- --ignored --nocapture
```

2026-12-24 最终 live 300s：62 snapshots / 298 lanes applied / 0 malformed /
108 quotes checked / 0 mismatches；sequence_drops=1（重复序列被守卫丢弃）。
另外 anvil fork 上 block26698264 四笔真实 WETH→USDT swap 逐位一致，laneFill
最终 `0x0c401547` 也一致。2026-12-28 review 修复：`Swapped` 事件按顺序重放
同块 laneFill（bid amountIn / ask pre-fee out0），通用 maintenance refresh 不再
清掉 live Titan lane；`init_batch` 的 cold fallback 语义保留。
