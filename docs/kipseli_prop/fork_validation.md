# Kipseli mainnet-fork swap 验收

本仓库的 `tests/kipseli_prop/fork_swap.rs` 在本地 mainnet fork 上执行
**非 view** 的 `KipseliPropAMMWrapper.swap(...)`（`eth_call` + 仅在 wrapper 上
覆盖 tokenIn 余额的 stateOverride；quote 参数和 vault 余额都来自 fork 状态），
再与 `KipseliPropPool::quote_exact_in` 逐位比较。

测试使用 block `26705255` / timestamp `1798175999` 的实际 PUR lane 和交易前
vault 余额；该块两个真实 `Swapped` 也是断言向量（cbBTC 4557183750、WBTC
394727199）。四 pair × 双向矩阵另外取 8 个 case，共 10 个 swap。

## 复现 fork

`$ETHEREUM_PROVIDER` 需为支持 archive 的主网 RPC。

```bash
anvil --fork-url "$ETHEREUM_PROVIDER" --fork-block-number 26705254 \
      --port 8546 --host 127.0.0.1 --chain-id 1
```

在 fork 上创建 block 26705255 的 prestate：把 PUR lane 设置成真实区块的
slot0/slot1，并设置下一块 timestamp。

```bash
RPC=http://127.0.0.1:8546
PUR=0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81
SLOT0=0x25c009fc7d8173c87c44eba2110cf042b3bb2f5c82befc107f5eb2e25d05b649
SLOT1=0x25c009fc7d8173c87c44eba2110cf042b3bb2f5c82befc107f5eb2e25d05b64a
cast rpc evm_setNextBlockTimestamp 1798175999 --rpc-url "$RPC"
cast rpc evm_mine --rpc-url "$RPC"
cast rpc anvil_setStorageAt "$PUR" "$SLOT0" \
  0x6b2dfcff020000000000000000000000000000000000000200000b72b17dffe1 --rpc-url "$RPC"
cast rpc anvil_setStorageAt "$PUR" "$SLOT1" \
  0x00200184082b51720028000001ffc074003401840a55294b0030000c4565ee5a --rpc-url "$RPC"
```

然后运行：

```bash
KIPSELI_FORK_RPC_URL=http://127.0.0.1:8546 \
  AMMS_CODEGEN=0 cargo test --test kipseli_prop fork_swap -- --nocapture
```

2026-12-25 实测结果：10/10 个 fork `swap` 返回值与本地 quote 逐位一致；其中
block 26705255 的两个真实 `Swapped` 输出（logIndex 1072/1129）完全一致。
`eth_call` 不改变 fork state，所以测试结束仍停留在 block 26705255。
