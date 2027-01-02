# Balancer V3 暂停状态建模缺失与修复需求

日期：2026-12-21
适用仓库：`amms-rs`
影响模块：`src/amms/balancer_v3`、`src/state_space`、Balancer V3 批量初始化辅助合约
优先级：P0（会导致下游生成链上不可执行的 SwapRoute）

## 1. 问题摘要

当前 `amms-rs` 的 Balancer V3 模块没有建模 Vault 全局暂停（`isVaultPaused`）和池子级别暂停（`isPoolPaused`）。

结果是：

1. 即使 Balancer V3 Vault 已暂停，`BalancerV3Pool::simulate_swap` / `simulate_swap_exact_out` / `spot_price` 仍会返回正常的数学报价。
2. 上游 Dex Aggregator 会把暂停的 Balancer V3 池子当成有效候选路径并生成 SwapRoute。
3. 真正的链上执行阶段才会由 Balancer Vault revert，错误为 `VaultPaused()` 或 `PoolPaused(address)`。
4. 这会让清算程序产生误判机会、浪费 Bundle 发送资源，并造成“Rust 模拟有利润，但链上执行失败”。

实际触发案例见第 2 节。修复目标不是改变 Balancer 数学计算，而是让本地 AMM 状态模型与链上暂停语义保持一致：**暂停时不得返回可执行报价**。

## 2. 已确认的复现与链上证据

### 2.1 下游回放场景

在 Aave 清算项目的端到端回放中：

- 网络：Ethereum Mainnet
- 快照块：`26676624`
- Rust 侧基于 `config/pool_index_1.json` 生成 50 条 SwapRoute，全部生成成功。
- 其中 4 条包含 `protocolId = 7`（Balancer V3）的路由：
  - `Mega osETH -> weth (500 osETH)`
  - `rETH -> USDC (100 rETH)`
  - `RocketPool rETH -> WETH (100 rETH)`
  - `Extreme Mega osETH -> weth (10k osETH)`
- 合约 fork 回放时，这 4 条全部在 Balancer V3 执行阶段失败。
- revert 自定义错误 selector：`0xda9f8b34`。

核验 selector：

```bash
cast sig 'VaultPaused()'
# 0xda9f8b34
```

### 2.2 快照块的链上状态

Ethereum Mainnet Balancer V3 Vault：

```text
Vault:         0xbA1333333333a1BA1108E8412f11850A5C319bA9
VaultExplorer: 0xFc2986feAB34713E659da84F3B1FA32c1da95832
Block:         26676624
```

在该区块查询：

```bash
cast call 0xbA1333333333a1BA1108E8412f11850A5C319bA9 \
  'isVaultPaused()(bool)' \
  --block 26676624 \
  --rpc-url <ETH_RPC_URL>
```

返回：

```text
true
```

同时，相关池子在 `VaultExplorer.getPoolConfig(pool)` 中也显示处于暂停状态，例如：

- `0x57c23c58b1d8c3292c15becf07c62c5c52457a42`
- `0x1ea5870f7c037930ce1d5d8d9317c670e89e13e3`

结论：Rust 侧报价并非 Balancer 数学计算错误，而是本地模型没有读取并应用链上暂停状态。

## 3. Balancer V3 官方暂停语义

以下语义来自 Balancer V3 官方接口与合约实现，修复时应按此对齐。

### 3.1 Vault 全局暂停

Vault 提供：

```solidity
function isVaultPaused() external view returns (bool vaultPaused);
```

事件：

```solidity
event VaultPausedStateChanged(bool paused);
```

Swap 路径 revert 错误：

```solidity
error VaultPaused();
```

### 3.2 池子级别暂停

Vault / VaultExplorer 提供：

```solidity
function isPoolPaused(address pool) external view returns (bool poolPaused);
```

`getPoolConfig(pool)` 返回的 `PoolConfig` 中也包含：

```solidity
bool isPoolPaused;
bool isPoolInRecoveryMode;
```

事件：

```solidity
event PoolPausedStateChanged(address indexed pool, bool paused);
```

Swap 路径 revert 错误：

```solidity
error PoolPaused(address pool);
```

### 3.3 Swap 的链上闸门

Balancer V3 Vault 的 swap 路径会执行 `_ensureUnpaused(pool)`，同时检查：

1. Vault 全局未暂停；
2. 当前 pool 未暂停。

因此本地 `BalancerV3Pool` 只有在以下两个条件同时满足时才能返回报价：

```text
!vault_paused && !pool_paused
```

### 3.4 暂停会自动过期，事件不一定覆盖恢复

Balancer V3 的暂停判断带有时间窗口：

- Vault：`block.timestamp <= vaultBufferPeriodEndTime && isVaultPaused`
- Pool：`isPoolPaused && block.timestamp <= pauseWindowEndTime + vaultBufferPeriodDuration`

这意味着暂停状态在窗口结束后可能自动失效，而不一定再发出 `VaultPausedStateChanged(false)` / `PoolPausedStateChanged(pool, false)` 事件。

因此：

- 只依赖事件同步会留下“永远 paused=true”的陈旧状态；
- 必须有周期性状态刷新，或者建模过期时间；
- 在缺少区块时间戳的 `AutomatedMarketMaker` 同步模拟接口中，推荐使用周期性刷新，并允许“暂停状态短暂保守滞后”，但不能允许“已暂停却继续报价”。

### 3.5 Recovery Mode 不是 Pause

`isPoolInRecoveryMode` / `PoolRecoveryModeStateChanged` 与 Pause 是不同机制。Recovery Mode 主要提供安全的按比例退出路径，**本身不禁止 swap**；禁止 swap 的是 Vault/Pool paused。

本次修复不要把 recovery mode 误当成 swap 暂停条件。若未来需要精确建模 Recovery Mode 对费用/rate 的影响，应单独处理。

## 4. 当前 `amms-rs` 实现缺口

### 4.1 `BalancerV3Pool` 没有暂停状态字段

`src/amms/balancer_v3/mod.rs:90` 的 `BalancerV3Pool` 当前只有地址、类型、tokens、balances、fee、amp、weights、spot_prices 等字段，没有：

- `vault_paused`
- `pool_paused`

因此状态空间无法表达一个池子当前是否可交易。

### 4.2 批量初始化路径完全不读取暂停状态

`BalancerV3Factory::init_batch`：`src/amms/balancer_v3/factory.rs:220` 使用 `GetBalancerV3PoolDataBatchRequest` 批量获取：

- tokens / decimals / balances
- weights / amp
- swapFee
- rate providers / rates

但 `contracts/src/Balancer/GetBalancerV3PoolDataBatchRequest.sol:42` 的 `PoolData` 没有暂停字段，`src/amms/balancer_v3/factory.rs:25` 的 Rust ABI 镜像同样没有暂停字段。

`StateSpaceBuilder::sync()` 初始化池子时走的是 `Factory::init_batch`，所以当前主初始化路径无法得知 Balancer V3 已暂停。

### 4.3 单池 `init()` 读取了 `getPoolConfig`，但忽略了暂停字段

`src/amms/balancer_v3/mod.rs:1192` 附近会调用 `VaultExplorer.getPoolConfig(self.address)`，但当前只使用：

- `aggregateYieldFeePercentage`
- `isPoolInitialized`
- `isPoolInRecoveryMode`

来推导 yield fee，**没有使用 `cfg.isPoolPaused`**，也没有查询 `isVaultPaused()`。

### 4.4 报价路径没有任何暂停检查

以下方法均只执行数学计算，没有暂停检查：

- `simulate_swap`：`src/amms/balancer_v3/mod.rs:812`
- `simulate_swap_exact_out`：`src/amms/balancer_v3/mod.rs:912`
- `simulate_swap_mut`：内部调用 `simulate_swap`，但应先有统一闸门
- `spot_price`：`src/amms/balancer_v3/mod.rs:729`
- `calculate_price`：`src/amms/balancer_v3/mod.rs:748`

特别需要注意 `spot_price` 会先返回 `spot_prices` 缓存。即使后续补了暂停字段，也必须在读取缓存前检查暂停状态，并在暂停状态变化时清空/失效缓存，否则可能继续返回旧报价。

### 4.5 实时事件同步没有订阅暂停事件

`BalancerV3Pool::sync_events()`：`src/amms/balancer_v3/mod.rs:579` 当前只订阅：

- `Swap`
- `PoolBalanceChanged`

缺少：

- `VaultPausedStateChanged(bool)`
- `PoolPausedStateChanged(address indexed pool, bool)`

### 4.6 `StateSpace` 的事件路由无法直接处理全局暂停事件

`StateSpace::sync` 中，Balancer V3 Vault 地址的事件当前假定 `topics[1]` 是 pool address：`src/state_space/mod.rs:3491`。

但 `VaultPausedStateChanged(bool)` 只有 1 个 topic（事件签名），没有 pool address。按现有分支会被当作普通单 topic 事件处理，最终无法路由到任何 Balancer V3 pool。

因此 `VaultPausedStateChanged` 必须在 `StateSpace` 层做全局 fan-out：更新状态空间中所有 `AMM::BalancerV3Pool` 的 `vault_paused`。

而 `PoolPausedStateChanged(address indexed pool, bool)` 有 2 个 topic，`topics[1]` 是 pool address，可以沿用现有 Balancer V3 Vault 事件路由到具体池子，并交给 `BalancerV3Pool::sync` 解析。

### 4.7 周期任务没有暂停状态刷新

`src/state_space/sync_services.rs` 目前有 Balancer V3 的 rate / fee 周期同步任务，但没有 pause 状态刷新任务。

由于暂停可能自动过期且不产生恢复事件，仅补事件订阅仍不完整。

## 5. 修复设计要求

### 5.1 状态模型

在 `BalancerV3Pool` 中增加暂停状态。建议字段：

```rust
#[serde(default)]
pub vault_paused: bool,
#[serde(default)]
pub pool_paused: bool,
```

要求：

- 提供统一判断，例如 `is_paused(&self) -> bool { self.vault_paused || self.pool_paused }`；
- `#[serde(default)]` 兼容已有序列化数据/旧快照，默认 `false` 仅用于反序列化兼容，不可用于链上读取失败时兜底；
- 不要在 `init_batch` 中直接丢弃暂停池。暂停池必须保留在 `StateSpace` 中，只拒绝报价，否则后续 unpause 事件无法恢复它，只能重新发现/重新初始化。

### 5.2 初始化阶段读取链上暂停状态

#### 全局 Vault 暂停

在 `BalancerV3Factory::init_batch` 中，以同一 `block_number` 查询一次：

```solidity
IVault.isVaultPaused()
```

并把结果写入本批次所有 Balancer V3 pool 的 `vault_paused`。

#### 池子级暂停

扩展批量初始化辅助合约：

- `contracts/src/Balancer/GetBalancerV3PoolDataBatchRequest.sol`
- 生成的 `src/amms/abi/GetBalancerV3PoolDataBatchRequest.json`（由 `build.rs` / `forge build` 生成）
- `src/amms/balancer_v3/factory.rs` 中 `PoolData` 的 Rust ABI 镜像

在 Solidity `PoolData` 末尾增加 `bool isPoolPaused`（放末尾可减少对已有字段顺序的扰动），并通过 `VaultExplorer.isPoolPaused(pool)` 或 `getPoolConfig(pool).isPoolPaused` 获取。

读取建议：

```solidity
try IVaultExplorer(vaultExplorer).isPoolPaused(pool) returns (bool paused) {
    data[i].isPoolPaused = paused;
} catch {
    // 不要把读取失败当作未暂停；保守按暂停处理
    data[i].isPoolPaused = true;
}
```

如果使用 `getPoolConfig`，同样遵循“读取失败按 paused=true 兜底”的 fail-closed 原则。

单池 `AutomatedMarketMaker::init` 路径也要同样读取：

- `isVaultPaused()`
- `getPoolConfig(pool).isPoolPaused` 或 `isPoolPaused(pool)`

并确保两边实现一致。

### 5.3 报价拒绝对应暂停池

新增错误类型，例如：

```rust
#[error("Balancer V3 Vault is paused")]
VaultPaused,
#[error("Balancer V3 pool is paused")]
PoolPaused,
```

在以下入口最前面统一执行暂停检查：

- `simulate_swap`
- `simulate_swap_exact_out`
- `spot_price`
- `calculate_price`

并覆盖：

- `simulate_swap_mut` 因调用 `simulate_swap` 自然被拦截；
- 暂停状态下 `has_sufficient_liquidity` 建议返回 `false`，避免图构建把暂停池当可用节点；
- 暂停状态设置后清空 `spot_prices` 缓存，避免旧缓存绕过检查；
- `update_spot_prices` 在暂停时不写入缓存。

错误必须是明确错误，不要返回 `Ok(U256::ZERO)`，否则上层可能把 0 当正常报价或触发错误的下游逻辑。

### 5.4 实时事件同步

在 Balancer V3 模块中声明并订阅：

```solidity
event VaultPausedStateChanged(bool paused);
event PoolPausedStateChanged(address indexed pool, bool paused);
```

事件处理：

1. `VaultPausedStateChanged(bool paused)`
   - 由 Vault 发出；
   - 没有 pool topic；
   - 在 `StateSpace::sync` 中识别该事件后，遍历当前状态空间内所有 `AMM::BalancerV3Pool`，更新 `vault_paused = paused`；
   - 状态变化时清空相关 `spot_prices` 缓存。
2. `PoolPausedStateChanged(address indexed pool, bool paused)`
   - `topics[1]` 为 pool address；
   - 可沿用现有 Balancer V3 Vault 事件路由；
   - 在 `BalancerV3Pool::sync` 中解析并更新 `pool_paused = paused`。

注意：`StateSpace::sync` 当前只对 `topics.len() >= 2` 的 Balancer V3 Vault 事件使用 `topics[1]` 路由；全局暂停事件只有 1 个 topic，必须显式增加分支。

### 5.5 周期性状态刷新（必须）

因为暂停窗口到期后可能自动恢复且没有恢复事件，需要增加周期性刷新，例如在 `state_space/sync_services.rs` 中新增：

```text
start_balancer_v3_pause_sync_task(...)
```

建议复用于现有 `non_event_sync_interval`（或单独配置 shorter/longer interval），每轮：

1. 查询一次 `Vault.isVaultPaused()`；
2. 批量查询所有 Balancer V3 pool 的 `isPoolPaused(pool)`（可复用批量辅助合约，避免 N 次 RPC）；
3. 将结果写回 StateSpace 中对应的 `BalancerV3Pool`；
4. 仅在状态变化时打日志并清空 `spot_prices` 缓存。

设计原则：

- 允许状态短暂偏保守（已恢复但尚未刷新时继续暂停，最多错过一小段机会）；
- 不允许状态偏乐观（已暂停但本地仍可报价）；
- 如果刷新 RPC 调用失败，不要自动将已知 paused 改成 false；保持上次状态，并打 warn/error。

## 6. 涉及文件清单

### 必改

- `src/amms/balancer_v3/mod.rs`
  - `BalancerV3Pool` 增加暂停字段；
  - 增加 Vault/Pool pause 事件 ABI 与错误类型；
  - `simulate_swap` / `simulate_swap_exact_out` / `spot_price` / `calculate_price` 增加统一暂停检查；
  - `sync_events` 增加 pause 事件；
  - 单池 `init()` 读取并写入暂停状态；
  - `update_spot_prices` / `spot_price` 缓存失效逻辑。
- `src/amms/balancer_v3/factory.rs`
  - `PoolData` ABI 镜像新增 `isPoolPaused`；
  - `init_batch` 读取全局 `isVaultPaused()` 和池子暂停字段；
  - 不要过滤掉暂停池，只设置标志。
- `contracts/src/Balancer/GetBalancerV3PoolDataBatchRequest.sol`
  - 批量返回 `isPoolPaused`；
  - 查询失败按 paused 处理。
- `src/amms/abi/GetBalancerV3PoolDataBatchRequest.json`
  - 由 `build.rs` 自动重新生成，不要手工改 ABI/bytecode。
- `src/state_space/mod.rs`
  - `VaultPausedStateChanged` 全局 fan-out 处理；
  - `PoolPausedStateChanged` 路由到具体池子；
  - 启动 pause 周期刷新任务。
- `src/state_space/sync_services.rs`
  - 新增 Balancer V3 pause 周期同步任务。

### 建议清理

- `src/amms/balancer_v3/mod.rs:117` 存在一份当前未被引用的 `PoolData` 定义；确认无用后可删除，避免后续 ABI 字段漂移。

## 7. 测试要求

### 7.1 单元测试 / Mock 测试

至少覆盖：

1. `vault_paused = true, pool_paused = false`：
   - `simulate_swap` 返回 `VaultPaused`；
   - `simulate_swap_exact_out` 返回 `VaultPaused`；
   - `spot_price` / `calculate_price` 返回错误；
   - 已存在 `spot_prices` 缓存时也不能返回旧值。
2. `vault_paused = false, pool_paused = true`：
   - 同样全部拒绝报价；
   - `has_sufficient_liquidity` 返回 `false`。
3. `vault_paused = false, pool_paused = false`：
   - 与现有 Balancer V3 数学结果一致，不出现数值回归。
4. Pause -> Unpause 状态转换：
   - 触发事件后 `spot_prices` 缓存被清空/重建；
   - 恢复后报价重新可用。
5. 批量初始化在暂停状态读取失败时 fail-closed：池子被视为 paused，不被当作正常池。

### 7.2 真实链 fork 测试

使用 Ethereum Mainnet 固定块，而不是无条件使用 latest（当前主网 Vault 在最新块处于暂停状态）：

1. 在块 `26676624` 初始化以下任一池子：
   - `0x57c23c58b1d8c3292c15becf07c62c5c52457a42`
   - `0x1ea5870f7c037930ce1d5d8d9317c670e89e13e3`
   断言 `vault_paused == true` / `is_paused() == true`。
2. 在上述块调用 `simulate_swap` / `simulate_swap_exact_out`，断言返回暂停错误，而不是正常 `amount_out`。
3. 选取一个历史未暂停块，对相同池子做 `simulate_swap` 与 Balancer Router `querySwapSingleTokenExactIn` 对账，确认正常路径数学精度没有回归。
4. 现有 `tests/balancer_v3_tests.rs` 和 `tests/balancer_v3_base_test.rs` 目前直接使用 latest block；修复后应改为可配置的固定块，或检测到链上 paused 时明确 skip/断言暂停，避免测试因主网暂停状态随机失败。

### 7.3 下游 Aave 清算回放回归

修复后用同一快照块 `26676624` 重跑 Aave 端的：

- `generate_verification_routes`
- `DexRouterIntegrationTest.t.sol`

预期：

- 生成结果中不再包含已暂停的 Balancer V3（protocolId 7）路径；
- 之前因 `VaultPaused()` 失败的 4 条 Balancer 路径被排除，不再进入 Bundle/SwapRoute；
- 其余 46 条非暂停路径仍可正常生成并在合约 fork 中执行。

## 8. 非目标与注意事项

- 本次不修改 Balancer V3 的 swap 数学公式、加权池/稳定池计算逻辑。
- 本次不要求把 Recovery Mode 当作暂停；Recovery Mode 不应直接禁止 swap。
- 不要通过把暂停池从 StateSpace 删除来“修复”，否则 unpause 后无法恢复。
- 不要在读取暂停状态失败时默认 `false`；正确性优先于可用性，必须 fail-closed。
- 不要只修 `init_batch` 而不修事件和周期刷新；Balancer Vault 可以在运行中暂停，且可能自动恢复。
- 如果 `StateSpaceBuilder::sync()` 初始化时传入 `pool_index_1.json`，暂停状态应由链上初始化查询补足，不要求改下游 JSON schema。

## 9. 完成标准

满足以下全部条件才视为修复完成：

1. `BalancerV3Pool` 能表达并更新 Vault 全局暂停与池子暂停状态；
2. 批量初始化与单池初始化都能读取暂停状态，读取失败 fail-closed；
3. 任一暂停状态下，所有 quote 入口都返回明确错误，不能使用旧 `spot_prices` 缓存；
4. `VaultPausedStateChanged`、`PoolPausedStateChanged` 能实时更新状态，`VaultPausedStateChanged` 能正确 fan-out 到全部 Balancer V3 池；
5. 周期性 pause 刷新任务存在，能处理自动过期恢复，且失败时不把 paused 误改为 false；
6. 单元测试、固定块 fork 测试、Aave 下游回放测试通过；
7. 在块 `26676624` 上不会再为已暂停的 Balancer V3 池生成可执行 SwapRoute。

## 10. 官方参考

- Balancer V3 `IVaultAdmin`：`isVaultPaused()`、`pauseVault()`、`unpauseVault()`
  - https://github.com/balancer/balancer-v3-monorepo/blob/main/pkg/interfaces/contracts/vault/IVaultAdmin.sol
- Balancer V3 `IVaultExplorer`：`isPoolPaused(address)`、`isPoolInRecoveryMode(address)`、`getPoolConfig(address)`
  - https://github.com/balancer/balancer-v3-monorepo/blob/main/pkg/interfaces/contracts/vault/IVaultExplorer.sol
- Balancer V3 `IVaultEvents`：`VaultPausedStateChanged`、`PoolPausedStateChanged`
  - https://github.com/balancer/balancer-v3-monorepo/blob/main/pkg/interfaces/contracts/vault/IVaultEvents.sol
- Balancer V3 `VaultCommon`：`_ensureVaultNotPaused`、`_ensurePoolNotPaused` 与时间窗口逻辑
  - https://github.com/balancer/balancer-v3-monorepo/blob/main/pkg/vault/contracts/VaultCommon.sol
- Balancer Docs：Vault API / Pool Pausing / Recovery Mode
  - https://docs.balancer.fi/developer-reference/contracts/vault-api.html
