# Kipseli vault balance 实时同步遗漏：绕过 wrapper 的 swap 只发 quote_wrapper 事件

日期：2026-12-26  
验证版本：`amms-rs` v1.30.0（commit `619a045`）  
验证来源：`aave-liquidation` 的 propAMM fork 回放  
严重级别：高（大额 quote 可能偏离；同块 `used[tokenIn]` 也会漏计）  
状态：已修复（2026-12-26，v1.30.1，见 §11）

## 1. 结论

Kipseli 的 `vault_balance0/1` 目前只在两类情况下更新：

1. 初始化 / maintenance `init_batch` 时读取 `balanceOf(vault)`；
2. 收到 `KipseliPropAMMWrapper` 地址发出的 `Swapped` 事件时按 `amountIn/amountOut` 做增量。

但链上实际的 Kipseli swap **不只从 `KipseliPropAMMWrapper` 进入**。部分交易会直接调用 `propAMM` / `quote_wrapper` 完成 swap。这类 swap：

- 仍会从 shared vault 收 `tokenIn`、付 `tokenOut`，真实改变 vault balance；
- **不会发出 `KipseliPropAMMWrapper.Swapped`**；
- 会在 `quote_wrapper` 地址 `0x054F0377e07d2F460151F935Dffc4D880017E63a` 发出另一个事件（topic0 `0xa441699e...`），事件里带有 tokenIn/tokenOut/amountIn/amountOut。

当前的 Kipseli state 同步没有监听这个 `quote_wrapper` 事件，也没有监听 vault 的 ERC20 `Transfer`，因此 vault balance 缓存会停在旧值。maintenance 只相当于事后兜底，无法消除实时性缺口。

**这是 Kipseli 模块实时同步覆盖范围的缺陷，不只是"测试 generator 没有开 maintenance"。**

## 2. 现象与复现数字

在 100x 大额 fork 回放中，31 条 route 有 5 条出现 -425 bps 偏差，全部是 Kipseli 的 `USDC/USDT -> cbBTC` 路径。

一次典型路径（snapshot block 26712244，target block 26712245）：

```text
tokenIn            USDC
tokenOut           cbBTC
amountIn           100,000 USDC (100000000000)
本地 expected       191,991,137
链上 actual         183,822,695
偏差                -8,168,442 (-4.25%)
```

本地期望 `191,991,137` 等于更早 block 26712230 的 vault cbBTC 余额；snapshot block 26712244 的链上余额已经是 `183,822,695`。

受影响的 5 条路径实际执行的 venue 仍是 Kipseli（`PropAMMRouter.Swapped.executedVenue == step.pool`），**不是 UniV3 fallback**。

## 3. 直接证据

### 3.1 该余额变化来自一笔绕过 wrapper 的 Kipseli swap

交易：

```text
tx hash: 0x58b8c902778bdce197b6cf94ab7e4e76c874437f83d64231576f5dedd50eb19f
block:   26712241
```

同一交易中的 token 转账顺序：

```text
USDC  0x474a... -> 0x5CDb... (propAMM)        3,995,343,743
USDC  0x5CDb... -> 0x054F... (quote_wrapper)  3,995,343,743
USDC  0x054F... -> Kipseli vault              3,995,343,743
cbBTC Kipseli vault -> 0x474a...                8,168,442
```

其中：

```text
Kipseli vault: 0xBEEB9EEe061925cC6D2122f05a4e6536F0FEB000
quote_wrapper: 0x054F0377e07d2F460151F935Dffc4D880017E63a
propAMM:       0x5CDbE59400Cc2EFDCC2B54acca4a99FE00dD588c
```

这笔 tx 在 block 26712241 **没有** `0x71e790dd841c8a9061487cb3e78c288e75ce0b3d`（KipseliPropAMMWrapper）发出的 `Swapped`。

### 3.2 实际发出的是 quote_wrapper 事件

`quote_wrapper` 在 block 26712241 发出 topic0 为下面值的事件：

```text
0xa441699ef46589494a7167a03b4dc78a5adfb1dbf33323acd42fbdd30a27c5b0
```

事件 data 的字段包含：

```text
tokenIn    = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48 (USDC)
tokenOut   = 0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf (cbBTC)
amountIn   = 3,995,343,743
amountOut  = 8,168,442
recipient  = 0x474acd5492e228be43c0ad466a8d936a2acde8a1
```

这些数值与同 tx 的转账一一对应，说明这是实际执行的 Kipseli swap，不是单纯的 ERC20 转账。

同一区间（26712228–26712245）内唯一的 Kipseli wrapper `Swapped` 在 block 26712235，方向是 WETH -> USDC，不涉及 cbBTC，因此它不能解释 cbBTC 余额变化。

余额核对：

```text
block 26712230: vault cbBTC balance = 191,991,137
block 26712244: vault cbBTC balance = 183,822,695
差值:                                8,168,442
```

差值正好等于 block 26712241 从 vault 转出的 cbBTC 数量。

## 4. 代码位置与根因

### 4.1 Kipseli 模块只注册了 wrapper 的 `Swapped`

`src/propamms/kipseli_prop/mod.rs:623-629`：

```rust
fn sync_events(&self) -> Vec<B256> {
    vec![
        KIPSELI_SWAPPED_EVENT,
        KIPSELI_BAD_PENALTY_SET_EVENT,
        KIPSELI_CURVE_SET_EVENT,
    ]
}
```

`src/propamms/kipseli_prop/mod.rs:631-642`：

```rust
fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
    let topic0 = log.topics().first().copied();
    if log.address() == self.venue && topic0 == Some(KIPSELI_SWAPPED_EVENT) {
        self.apply_swapped_log(log);
    } else if log.address() == self.adjuster {
        ...
    }
    Ok(SyncAction::None)
}
```

StateSpace 的 Kipseli resolver 也只认识 wrapper 地址的 `Swapped`（`src/state_space/mod.rs:3291-3318`）。

虽然 `KipseliPropPool` 已经有 `pub quote_wrapper: Address` 字段（`src/propamms/kipseli_prop/mod.rs:61-62`），但该地址没有进入 Kipseli 的事件处理路径。

### 4.2 vault balance 与 `used[tokenIn]` 都会漏

`apply_swapped_log`（`src/propamms/kipseli_prop/mod.rs:538` 起）同时负责：

- 更新 `vault_balance0/1`；
- 按 `Swapped.amountIn` 推进同一 block 的 `used[tokenIn]`。

漏掉 26712241 这种未发 wrapper `Swapped` 的 swap，后果不只有 vault balance，还有该 block 的 `used[tokenIn]` 累计也可能偏小。

### 4.3 maintenance 只能兜底，不能替代实时事件

`StateSpaceBuilder` 默认 `maintenance_interval = None`；aave-liquidation 的生产 `DexAggregator` 设置了 470s。即使开了 maintenance，也最多在下一个周期通过 `init_batch` 重读 `balanceOf(vault)`，中间存在最多 470s 的 stale 窗口；我们本次的 generator 还没有设置 `with_maintenance_interval`，所以缓存一直是旧值。

也就是说，maintenance 是"漏事件后的修复机制"，不是"余额更新主路径"。

## 5. 为什么这和 UniswapV3 不一样

UniswapV3 的 quote 状态由 pool 内部状态决定：

```text
slot0 / liquidity / ticks
```

这些状态的所有变化都由 pool 自己发出 `Swap` / `Mint` / `Burn` 等事件，AMMS 可以完全由事件驱动更新，不需要读取外部 ERC20 余额作为 quote 上限。

Kipseli 的 quote 依赖：

```text
amountOut = min(adjustedAmountOut, tokenOut.balanceOf(vault))
```

vault balance 是一个共享 ERC20 余额账户，可能被不同入口（wrapper、直接 propAMM 调用、quote_wrapper）改变。仅监听 wrapper 的 `Swapped` 不等于覆盖了 vault 余额的全部变化路径。

因此这里不是"ERC20 余额没有事件可监听"的问题：余额变化有 ERC20 `Transfer` 事件，且 quote_wrapper 也有覆盖另一条 swap 入口的事件。问题在于 AMMS **没有监听这些事件**。

## 6. 频率：不是一次偶发

查询区间：Ethereum mainnet blocks `26710000..26712244`（共 2,245 个 block，约 7.5 小时）。

链上日志计数（不是去重后的事件数）：

```text
Kipseli wrapper Swapped:  302 条
quote_wrapper 事件:        404 条
```

按交易去重：

```text
wrapper Swapped tx:        254
quote_wrapper tx:          350
wrapper only:                0
quote_wrapper only:         96   (96 / 350 = 27.4%)
both:                      254
```

在这个窗口里，所有 wrapper `Swapped` 交易也都有 quote_wrapper 事件；但约 27.4% 的 quote_wrapper 交易没有 wrapper `Swapped`。这说明 quote_wrapper 路径是常见的正常交易入口，不是边缘 case。

## 7. 影响

1. **大额 quote 偏高**：vault `balanceOf` 是 quote 的最终 cap；余额缓存偏高时，本地 quote 会超过链上可支付余额。小额可能因输出低于 cap 不受影响，大额会暴露，本次 100x 是 -425 bps。
2. **同块 `used[tokenIn]` 漏计**：未监听的 swap 不推进 used，后续同块 quote 会算错。
3. **依赖 maintenance 才能恢复**：最长 470s（生产配置）的 stale window；generator 没开 maintenance 时不会自动恢复。
4. **对 pathfinder 的影响**：可能选中实际执行会 revert 或只能部分成交的路径。

## 8. 建议修复

### 8.1 推荐：补上 quote_wrapper 事件 / vault Transfer 作为 vault 余额事件源

至少需要覆盖两种事件来源之一：

- **quote_wrapper 事件（topic0 `0xa441699e...`）**：事件包含 tokenIn/tokenOut/amountIn/amountOut，可以复用 `apply_swapped_log` 的余额更新逻辑；需要注意正常 wrapper 路径会同时发 quote_wrapper 事件和 wrapper `Swapped`，不能重复记账。建议选定 quote_wrapper 事件作为 Kipseli swap 的唯一账本来源（同时用它更新 used）。
- **vault 的 ERC20 `Transfer` 日志**：过滤 `from == vault || to == vault` 的 Transfer，直接按实际 `value` 更新 vault_balance。这是余额最完整的实时来源；`used[tokenIn]` 则仍需 quote_wrapper 事件或另外的显式账本。

### 8.2 StateSpace 需要真正把 quote_wrapper 加入日志来源

实现上需要同时做：

1. 新增 quote_wrapper 事件常量（或 ERC20 Transfer topic）；
2. `sync_events()` 增加事件；
3. `resolve_kipseli_targets` 能识别 `log.address() == pool.quote_wrapper` 的事件，并 fan-out 到同 venue/共享 vault 的所有 Kipseli pool；
4. `sync` 的 `apply_*` 解析逻辑只让 vault balance / used 被更新一次（避免 wrapper `Swapped` 与 quote_wrapper 事件双计数）；
5. 补充 quote_wrapper 地址到 StateSpace 的日志地址过滤集合（currently 只覆盖 wrapper + adjuster）。

### 8.3 maintenance 保留为兜底

- maintenance 仍应保留，用于漏块、重组、断流、无法用标准事件表达的 token 行为；
- 不要用"把 maintenance interval 调小"替代事件监听；
- 建议在文档/测试中明确最小实时事件覆盖范围，防止回归。

### 8.4 同类审计

如果其他 propAMM（如 Tempest / Goliath / Stelaxis）也有 vault `balanceOf` cap 或类似"余额上限"逻辑，应检查它们的 vault balance 是否存在同样的多入口事件覆盖缺口。Goliath 使用独立 vault、Tempest 也暴露 vault_balance 字段；本次未做完整验证。

## 9. 回归测试建议

1. **事件单元测试**：用 block 26712241 的 quote_wrapper 事件 fixture，断言未发 wrapper `Swapped` 时：
   - vault_balance 从 191,991,137 更新为 183,822,695；
   - used[tokenIn] 也正确推进。
2. **fork 回归**：snapshot block 26712244，`USDC -> cbBTC` 100,000 USDC，应用 stateOverride 后实际 `DexRouter.swap` 应返回 183,822,695，而不是旧缓存下的 191,991,137。
3. **双事件不重复**：正常 wrapper swap 会同时产生 quote_wrapper 事件和 wrapper `Swapped`，断言 vault_balance 只扣减一次。
4. **多入口覆盖**：遍历最近一段 block，确认每个改变 vault 余额的 Kipseli swap 都有对应事件被处理。
5. **状态一致性**：apply 事件后对比 `token.balanceOf(vault)`（snapshot block 的链上值），允许的差只存在于尚未确认的 pending 状态。

## 10. 复现 / 查询材料

### 10.1 涉及的 block

```text
26712230  vault cbBTC = 191,991,137  （旧缓存值）
26712235  KipseliPropAMMWrapper.Swapped（WETH -> USDC，与 cbBTC 无关）
26712241  quote_wrapper 路径 swap，vault 转出 8,168,442 cbBTC；没有 wrapper Swapped
26712244  vault cbBTC = 183,822,695  （实际值）
```

### 10.2 日志过滤

```text
wrapper:       0x71e790dd841c8a9061487cb3e78c288e75ce0b3d
wrapper topic: 0x1eeaa4acf3c225a4033105c2647625dbb298dec93b14e16253c4231e26c02b1d

quote_wrapper: 0x054f0377e07d2f460151f935dffc4d880017e63a
quote_wrapper topic: 0xa441699ef46589494a7167a03b4dc78a5adfb1dbf33323acd42fbdd30a27c5b0
```

### 10.3 关键代码路径

- `src/propamms/kipseli_prop/mod.rs:538`  `apply_swapped_log`
- `src/propamms/kipseli_prop/mod.rs:623`  `sync_events`
- `src/propamms/kipseli_prop/mod.rs:631`  `sync`
- `src/propamms/kipseli_prop/mod.rs:61`   `quote_wrapper` 字段
- `src/state_space/mod.rs:3291`       `resolve_kipseli_targets`
- `src/propamms/kipseli_prop/protocol.md` §8 / §10 关于 `Swapped` 与 vault balance 的说明

---

**备注**：验证过程中曾把 block 26712241 的余额变化误判为"普通直接转账"。继续查该 tx 的全部日志后确认它是绕过 KipseliPropAMMWrapper 的 quote_wrapper swap；因此报告以"未监听 quote_wrapper 事件"为最终根因。

## 11. 修复记录（2026-12-26）

按 §8.1 的第二条建议实现（**最终版**）：**vault 余额以 ERC20 `Transfer` 为权威
实时账本，quoteWrapper swap 事件只推进同块 `used[tokenIn]`**。

> 第一版曾按第一条建议用 quoteWrapper 事件同时更新 vault 余额 + used；review 后
> 改成下面的方案，因为 Transfer 同时覆盖 swap 结算与非 swap 直接转账，更完整。

- `src/propamms/kipseli_prop/types.rs` 新增 `KIPSELI_ERC20_TRANSFER_EVENT`
  （topic0 `0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef`）
  和 `KIPSELI_QUOTE_WRAPPER_SWAP_EVENT`（topic0
  `0xa441699ef46589494a7167a03b4dc78a5adfb1dbf33323acd42fbdd30a27c5b0`）；
  quoteWrapper 事件无 indexed 参数，data 前 4 个 word = tokenIn / tokenOut /
  amountIn / amountOut。
- vault 余额：`sync()` 处理 `topic0 == ERC20 Transfer`，仅当
  `from == vault || to == vault` 时按 `value` 更新对应 token 余额（vault→vault 是
  no-op）。`KipseliPropPool::sync_events()` 返回
  `[quoteWrapper swap, ERC20 Transfer, BadPenaltySet, CurveSet]`；quoteWrapper
  事件只在 `log.address() == pool.quote_wrapper` 时推进 `used[tokenIn]`，**不再改
  余额**（否则与 Transfer 双计）；wrapper `Swapped` 不再进入账本。
- `StateSpace`：`build_query_chunks` 的 Kipseli 地址集合包含
  `token0`/`token1` + `quote_wrapper` + `adjuster`（Transfer 由 token 合约 emit）。
  Transfer 走共享的 `resolve_vault_transfer_targets`（与 Fermi 取并集）；
  `resolve_kipseli_targets` 按 `pool.quote_wrapper == log_address` fan-out used 到
  共享该 wrapper 的全部池，按 adjuster 路由动态参数。
- 回归测试：block 26712241 真实 quoteWrapper-only swap fixture（cbBTC
  191,991,137 → 183,822,695；USDC `used=3,995,343,743`）；quoteWrapper 事件单独
  到达不改余额只改 used；非 swap 的 vault Transfer 只改余额不改 used；wrapper
  `Swapped` 重复到达不双扣；StateSpace Transfer 路由到全部共享 USDC 池且 wrapper
  event 不再路由。`cargo test --lib kipseli_prop` 28/28，`cargo test --test
  kipseli_prop event_routing` 2/2。

**横向 review（2026-12-26，见 `docs/propamm_protocols.md` §1.1）：** 同型问题不只
Kipseli。Fermi 的 `sync_events()` 原先列了 `ERC20 Transfer` / Router `Swapped` /
Oracle `PairActiveSet`，但 query chunk 缺 emitter 地址、也没有 resolver，事件在
真实 StateSpace 里从未进池（vault 余额/active/last_trade 只能 init/maintenance）。
本次已补 query 地址 + `resolve_fermi_targets` + 与 Kipseli 共用的
`resolve_vault_transfer_targets`，并加 `tests/fermi_prop/event_routing.rs`。
Tempest（vault 仅 Swapped、链上同块 laneFill 未回放、无 ERC20 Transfer 账本）
的剩余缺口已记录在 `docs/propamm_protocols.md` §1.1。
