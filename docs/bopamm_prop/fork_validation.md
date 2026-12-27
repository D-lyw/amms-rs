# bopAMM mainnet fork / live drift 验证

> 2026-12-26 记录。协议结论见 [`protocol.md`](protocol.md)，
> 模块设计见 [`implementation.md`](implementation.md)。

## 1. 定向单测（本地，无网络）

```bash
AMMS_CODEGEN=0 cargo test --lib bopamm
# 21 passed

AMMS_CODEGEN=0 cargo check --lib
# ok
```

覆盖：真实 block 26713641 的 lane word 解码（3 maker / 4 slots）、6 条真实
quote 向量、乱序 storage、per-maker minLots 跳过重算、zero-output 边界、
`ceil` 同块扣减、pool `simulate_swap(_mut)`、Titan stale/sequence/
`dirty_block` guard、MakerFill/Paused 事件与 StateSpace 路由。

## 2. mainnet fork：quote + 真实 swap 路径

用 anvil 在 block `26713641` 起 fork；测试通过 stateOverride 写入该 block
的 Titan lane words（asset 1：`laneBase(1)+0..3`）并给 BopAmm 的 WETH/USDC
ERC20 余额槽充值（只用于 push-payment；不影响定价）。随后：

- 用 production `BopAmmPropFactory::discover` + `Variant::BopAmmPropPool.init_batch`
  发现并初始化 5 个 direct 池；
- 用 `apply_titan_snapshot` 按真实 Titan venue 载入 asset1 的多 maker book；
- 对 6 个样例（USDC→WETH 3 个、WETH→USDC 3 个）比较
  1. 本地 `quote_exact_in`；
  2. fork 上 `BopAmm.quote`（同 stateOverride）；
  3. fork 上**非 view** `BopAmm.swap(minOut=0, deadline=block_timestamp)` 的返回值。
  三者逐位一致。

```bash
anvil --fork-url https://eth.drpc.org --fork-block-number 26713641 \
  --port 8548 --host 127.0.0.1 --silent

BOPAMM_FORK_RPC_URL=http://127.0.0.1:8548 AMMS_CODEGEN=0 \
  cargo test --test bopamm_prop mainnet_fork -- --nocapture
```

结果（2026-12-26）：

```text
bopamm fork quote/swap USDC→WETH amount=1000000 out=637930044591310
bopamm fork quote/swap USDC→WETH amount=10000000 out=6379300445913101
bopamm fork quote/swap USDC→WETH amount=1000000000 out=637930044591310116
bopamm fork quote/swap WETH→USDC amount=1000000000000000 out=1567250
bopamm fork quote/swap WETH→USDC amount=10000000000000000 out=15672500
bopamm fork quote/swap WETH→USDC amount=100000000000000000 out=156725000
bopamm fork: 6 quote + real swap cases matched at block 26713641
test mainnet_fork::test_bopamm_fork_quote_and_swap ... ok
```

（测试代码：[`tests/bopamm_prop/mainnet_fork.rs`](../../tests/bopamm_prop/mainnet_fork.rs)。
WETH 的 balance mapping slot index = 3，USDC = 9，由 fork block
`debug_traceCall(balanceOf(BopAmm))` 反推；测试里动态计算
`keccak256(abi.encode(BopAmm, index))`。）

### 2.1 真实状态迁移（同一 block 多笔 swap、多 maker 多条 MakerFill）

`test_bopamm_fork_quote_and_swap` 在 fork 上还执行了**同一 block 7 笔真实 swap tx**
（USDC→WETH / WETH→USDC，包含跨 maker 9、2 的大额成交；`anvil_setStorageAt`
写入带目标时间戳的 lane + BopAmm token balance，`anvil_setAutomine(false)` +
`evm_mine`），然后：

- 读 receipt 确认 7 笔全部 `status=0x1`，并从 block 取到 10 条 `MakerFill`
  （maker 8×7、maker 9×2、maker 2×1；6 条 WETH→USDC、4 条 USDC→WETH）；
- 按 log 顺序调用生产 `pool.sync`，`dirty_block==block`；
- 将本地 `book` 与链上 `Pricing.getBook(asset1, bid/ask)` 全量逐档比较；
- 将本地 quote 与 canonical `BopAmm.quote` 对比。

2026-12-26 结果：

```text
bopamm fork state transition: 7 real swap txs in block 26713642
  applied 10 MakerFill log(s); getBook/quote match after ceil deduction
test mainnet_fork::test_bopamm_fork_quote_and_swap ... ok
```

## 3. 长时间 Titan live drift

> BopAmm 专属的 parent baseline 逻辑、RPC 时机/锁/延迟取舍见
> [`titan_baseline.md`](titan_baseline.md)。其他 propAMM 没有这一步。

### 3.1 先修正的两个 Titan 语义（2026-12-26 live 研究发现）

- `stateOverride` 是**相对 canonical parent state 的增量**。缺 word 不是 0，
  也不是“上一份 sequence 的 book”：同一 target block 的后继 sequence 可以
  把某个 word 恢复到父块值，此时该 word 会从 stateDiff 消失。实现保存
  `lane_base_words`，每个 target block 冻结一份父块 lane words 用于合并缺失
  word；`init_one` 用链上 stale lane 做 seed（不置 `lane_slot`/`lane_block`）。
- 对 venue 的 `eth_call` 必须在 **父块 N−1** 上叠加 stateOverride，同时设置
  `blockOverrides.number=N`、`blockOverrides.time=slot_time`；不能在 N 上链后
  直接在块 N 叠加（省略 slot 会读 N 后的状态）。
- live 测试新增：snapshot 应用前先 fetch 并 `sync` 父块 `MakerFill` logs，
  保证 frozen baseline 是 post-event parent 状态；quote calls 并发化；
  live 每个 target block 只 quote 一次（BopAmm 每块有很多 sequence 更新，
  防止 WS reader 被 eth_call 延迟饿死）。
- 公开 WS stream 会滞后于 `titan_getPammVenues`（实测 WS 仍发 target N，
  HTTP 已是 N+10，且几乎全是同一 block 的 sequence 更新）。因此新增
  **HTTP latest snapshot** 版本 `test_bopamm_prop_live_http_drift` 作为
  权威 live drift gate；WS 版本保留做实时流接入验证。

### 3.2 HTTP latest snapshot 300s（最终 gate）

```bash
ETHEREUM_PROVIDER=https://eth.drpc.org BOPAMM_LIVE_VERIFY_SECS=300 BOPAMM_LIVE_HTTP_POLL_SECS=5 BOPAMM_LIVE_QUOTES_PER_COMBO=1 AMMS_CODEGEN=0   cargo test --test bopamm_prop test_bopamm_prop_live_http_drift -- --ignored --nocapture
```

2026-12-27 最终结果：

```text
bopamm live http final snapshots=49 bopamm_snapshots=49 lanes_applied=59
  sequence_drops=0 stale_rejected=0 malformed_rejected=0
  maker_fill_logs_seen=3 maker_fill_logs_preapplied=1 samples=18
  sample_skips=0 quotes_checked=30 post_quotes_checked=0 mismatches=0
  both_reverted=6 pair_dirs=2
test live_sync::test_bopamm_prop_live_http_drift ... ok
```

- 这是**pre-block snapshot stateOverride quote 对拍**（与 Goliath/Kipseli 的
  live gate 同层），`quotes_checked=30, mismatches=0`。
- 测试还给 live 的 parent-block prefetch 应用了 1 条 MakerFill、并在 sample
  窗口内应用了 3 条；事件后的状态迁移由 §2.1 的 7-swap/10-MakerFill fork
  测试和单测单独验证，不再在 live gate 里做自创的 post-canonical quote 断言
  （该断言会被“snapshot 被 block 实际更新 sequence 取代”误伤，兄弟模块
  也没有这项）。
- **StateSpace 已接上父块 baseline**：`run_titan_pamm_stream_task` 在应用
  快照前调用 `bopamm_parent_word_map`（每个 target block 读一次 canonical
  parent lane；同一 target 的后续 sequence 复用 `pool.lane_base_words`），
  并把结果传入 `apply_snapshot_to_state_with_parents`，BopAmm arm 调用
  `apply_titan_snapshot_with_parent_words`。`cargo test --lib
  state_space::titan_consumer` → 4 passed。
- 这是 2026-12-27 的最终通过版本；此前“只删 parent baseline”的测试确实
  出现了 pre quote mismatch（3 条），证明 parent words 对 BopAmm 稀疏
  stateDiff 是必需的，不是多余的。

## 4. 复现环境备注

- Ethereum RPC: `https://eth.drpc.org`（2026-12-26 可用；publicnode 对
  archive 请求返回 403；`eth_getLogs` 免费 plan 100 block/chunk）。
- Titan pAMM: `https://eu.data.titanbuilder.xyz/data` /
  `wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2`（当时 US/AP host
  连接失败，EU 可用）。
- 固定锚点：block 26713641，timestamp 1798277399，slot 15954448。
- 测试文件：[`tests/bopamm_prop/mainnet_fork.rs`](../../tests/bopamm_prop/mainnet_fork.rs)、
  [`tests/bopamm_prop/live_sync.rs`](../../tests/bopamm_prop/live_sync.rs)，
  入口 [`tests/bopamm_prop.rs`](../../tests/bopamm_prop.rs)。
