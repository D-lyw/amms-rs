# UniswapV2 LP 赎回模拟需求（simulate_burn）

- 需求方：TokenJar
- 提出日期：2027-01-01
- 核对版本：`amms` main `c907a85` / `v1.36.1`
- 目标模块：`src/amms/uniswap_v2`
- 状态：已实现（2027-01-01，实现说明见文末 §10）

## 1. 背景

TokenJar 的 release 会按资产列表转出 **整个余额**：

- 每次最多 20 个资产；
- 资产可能是普通 ERC20、native ETH，也可能是 Uniswap V2 LP Token；
- V2 LP Token 的地址就是对应的 pair 合约地址。

对 V2 LP 资产，TokenJar 在 release 后拿到的是 LP Token，必须先赎回成
`token0` 和 `token1`，再分别兑换为 UNI 计算实际输出。

释放后拿到的 LP 数量是已知的：就是 TokenJar 在该 pair 的全部 LP 余额。
因此需要 amms 在下一次报价时直接回答：

```text
输入：lp_amount（释放得到的 LP Token 原始数量）
输出：(amount0, amount1)（赎回得到的两个底层 Token 原始数量）
```

并要求：**模拟计算期间不能通过 RPC 临时读取 `totalSupply()` 或其它池子状态。**
报价必须完全由已经同步到本地的池子状态计算。

## 2. 当前实现核对

当前 `UniswapV2Pool` 只有以下状态：

```rust
pub struct UniswapV2Pool {
    pub address: Address,
    pub last_synced_block: u64,
    pub token_a: Token,
    pub token_b: Token,
    pub reserve_0: u128,
    pub reserve_1: u128,
    pub fee: usize,
    pub token_a_price: f64,
    pub token_b_price: f64,
}
```

位置：`src/amms/uniswap_v2/mod.rs:85`

当前缺口：

1. **没有 `total_supply` 字段**。
   - LP 的 `totalSupply()` 不等于 `reserve_0` / `reserve_1`，无法从储备推导；
   - 没有这个值就无法把 `lp_amount` 换算成底层 Token 数量。
2. **只监听 `Sync` 事件**。
   - `sync_events()` 只返回 `IUniswapV2Pair::Sync::SIGNATURE_HASH`
     （`src/amms/uniswap_v2/mod.rs:114`）；
   - `sync()` 只更新 `reserve_0` / `reserve_1` 和价格
     （`src/amms/uniswap_v2/mod.rs:118`）。
3. **初始化和批量刷新都没有读取 `totalSupply()`**。
   - `init()` 的批量返回值为
     `(token0, token1, reserve0, reserve1, decimals0, decimals1)`
     （`src/amms/uniswap_v2/mod.rs:370`）；
   - `init_batch()`、`sync_all_pools()` 使用相同结构，也没有 supply。
4. **没有 LP burn / remove-liquidity 模拟方法**。
   - 当前只有 `simulate_swap` / `simulate_swap_mut`
     （`src/core/amm.rs` 中的 `simulate_swap` / `simulate_swap_mut`），都是 swap。

因此，当前实现无法从 `lp_amount` 直接准确计算两种底层 Token 数量。
若在每次 `simulate_burn` 时再调用 RPC 读取 `totalSupply()`，会破坏纯本地
状态模拟的语义，本需求明确不接受这种实现。

## 3. 目标

1. 在 `UniswapV2Pool` 状态中准确维护 `total_supply`；
2. 提供纯读取的 `simulate_burn(lp_amount)`；
3. 初始化与事件同步均不需要在单次模拟时调用 RPC；
4. 结果与对应区块上 Uniswap V2 pair 的 `burn` 计算口径一致。

## 4. 非目标

- 不实现 TokenJar release、闪电贷、路由、交易发送；
- 不负责把 `token0` / `token1` 兑换成 UNI（由上层 aggregator 处理）；
- 不处理 Uniswap V3 / V4 / Slipstream 等集中流动性 NFT；
- 不改变现有 swap 费率和 swap 计算公式；
- 不要求提供 `simulate_burn_mut`，也不要求把模拟 burn 写回状态或支持 burn 后的连续状态演化；
- 非标准 V2 fork 的差异化行为需要另行评估，不能假设所有 fork 都完全一致。

## 5. 功能需求

### R1. 池子状态增加 `total_supply`

在 `UniswapV2Pool` 增加：

```rust
pub total_supply: U256,
```

要求：

- 使用 `U256`，与 ERC20 `totalSupply()` 返回值一致；
- 不要求 `total_supply <= reserve_0` 等错误假设；
- 旧快照反序列化时字段缺失不能导致 panic；缺失值应被视为不可用状态，
  `simulate_burn` 必须返回错误而不是算出错误数量（建议 `#[serde(default)]`）。

### R2. 初始化和全量刷新时读取 `total_supply`

- `init()`、`init_batch()`、`sync_all_pools()` 在初始化/刷新 reserves 的**同一个区块**
  读取该 pair 的 `totalSupply()`；
- 尽可能复用现有批量请求，把 `totalSupply()` 加入批量返回；
  若拆成第二个批量请求，也必须使用同一个 block；
- 不允许每轮报价时为了一个 pool 单独发 RPC。

### R3. 实时维护 `total_supply`

`total_supply` 必须随池子状态实时变化，不能只在初始化时读取一次。

**推荐实现：通过 pair 合约自身的 LP Token `Transfer` 事件维护。**

Uniswap V2 pair 同时就是 LP Token 合约，其地址会发出 LP Token 的 ERC20
`Transfer(address indexed from, address indexed to, uint256 value)`：

```text
from == 0                    -> total_supply += value   // mint
from != 0 && to == 0         -> total_supply -= value   // burn
from != 0 && to != 0         -> 不变                    // 普通 LP 转账
```

必须注意：

- 首次添加流动性时，`MINIMUM_LIQUIDITY` 会 `_mint(address(0), ...)`，
  因而会产生 `Transfer(0, 0, MINIMUM_LIQUIDITY)`；它仍然是 **mint**，
  应增加 `total_supply`，不能当作 burn；
- `Mint` / `Burn` 事件不包含实际铸造/销毁的 LP 数量，不能只靠它们精确更新
  `total_supply`；
- 手续费开启时的 fee LP 铸造也会产生 `Transfer(0, feeTo, ...)`，上述规则会覆盖；
- 只处理 pair 地址发出的 LP Token Transfer，不得误处理底层 token 的 Transfer；
- 同一事件不允许被重复应用；普通 LP 转账不改变总供应量。

如果实现者选择其它等价机制（例如在 Mint/Burn 时异步刷新），前提仍是：
**`simulate_burn` 调用时不发 RPC**，且状态在报价前是最新的、可验证一致的。

### R4. 新增 `simulate_burn` 模拟 API

建议方法签名：

```rust
impl UniswapV2Pool {
    /// 纯读取：不改状态，返回 (token0_amount, token1_amount) 的原始数量
    pub fn simulate_burn(&self, lp_amount: U256) -> Result<(U256, U256), AMMError>;
}
```

返回值顺序：

- 第一个值对应 `token0` / 当前 `token_a`；
- 第二个值对应 `token1` / 当前 `token_b`；
- 都是 ERC20 原始整数数量，不做 decimals 归一化。

计算公式（整数除法向下取整，与 Solidity 一致）：

```text
amount0 = lp_amount * reserve_0 / total_supply
amount1 = lp_amount * reserve_1 / total_supply
```

不收取 swap fee；LP 赎回得到的数量就是底层储备中对应的份额。

### R5. 纯读取语义

`simulate_burn` 只返回计算结果，不得修改 `total_supply`、`reserve_0`、
`reserve_1`、价格缓存或 `last_synced_block`。本次需求不要求提供修改状态的
burn API，也不要求模拟 burn 之后的后续 swap 状态演化。

`simulate_burn` 应对 `&self` 可调用，允许并发只读调用。

### R6. 边界条件和错误处理

- `lp_amount == 0`：可定义返回 `(0, 0)`，但需在文档中固定；
- `total_supply == 0`：返回错误，不能除零；
- `lp_amount > total_supply`：返回错误；
- 乘法/除法溢出或下溢：必须用 checked arithmetic，返回 `AMMError`；
- 储备为 0 或异常池状态：返回错误；
- 成功时 `amount0 <= reserve_0`、`amount1 <= reserve_1`；
- 不能修改 `last_synced_block` 等真实链上同步元数据（除非现有模拟 API 已有明确约定）。

### R7. 一致性与恢复

- 冷启动、回填和重连后，`total_supply` 必须与 reserves 来自同一区块快照；
- reorg / 漏日志 / 状态恢复后，允许通过现有 resync / reconcile 机制重读状态，
  但不能在 `simulate_burn` 热路径中重读；
- 建议在同步过程中比较本地递增后的 supply 与周期性批量读到的
  `totalSupply()`（如现有 drift 维护已有类似机制），发现偏差就修复；
- 不能因为 `total_supply` 过期而继续产出成功结果而不告警。

### R8. 精确性口径

Uniswap V2 源合约的 `burn()` 计算实际使用的是：

```text
balance0 = token0.balanceOf(pair)
balance1 = token1.balanceOf(pair)
amount0  = lp_amount * balance0 / totalSupply
amount1  = lp_amount * balance1 / totalSupply
```

而在 `amms` 中，目前的 `reserve_0` / `reserve_1` 是 `Sync` 事件给出的储备。
通常 `balance == reserve`，本需求的验收基于这个标准状态。

如果存在直接转入 pair、尚未 `Sync` 的 Token（donation），
`burn()` 的真实输出会包含这部分余额，而只使用 reserve 的模拟会低估。
若产品要求对这种未同步状态也逐 wei 对齐，需要另行跟踪 pair 的 Token 余额并增加
相应状态；至少必须在实现文档中明确这个边界，不能默默当作完全一致。

手续费 Token（FoT）、rebasing Token 或自定义 V2 fork 的 burn 行为同样需要明确
超出本需求最小范围。

## 6. 验收标准

### 6.1 单元测试

1. 初始化后 `total_supply` 等于 pair 的 `totalSupply()`；
2. 给定 `lp_amount`，`simulate_burn` 返回值与公式一致；
3. `simulate_burn` 不修改 `total_supply`、reserves 或价格缓存；
4. LP Transfer：
   - `Transfer(0, holder, x)`：supply 增加 x；
   - `Transfer(holder, 0, x)`：supply 减少 x；
   - `Transfer(holderA, holderB, x)`：supply 不变；
   - `Transfer(0, 0, MINIMUM_LIQUIDITY)`：supply 增加；
5. fee LP mint 场景 supply 增加；
6. 除零、`lp_amount > total_supply`、溢出、零储备都返回错误；
7. 旧快照缺少 `total_supply` 时不被误用；
8. `simulate_burn` 的签名和实现不包含 provider/RPC 参数，测试中不需要网络即可执行。

### 6.2 主网 fork 对照测试

在 Ethereum 主网 fork 上选择多个真实 Uniswap V2 pair：

1. 取池子一个已同步的区块，读取 `token0`、`token1`、`reserves`、`totalSupply`；
2. 用相同 `lp_amount` 调用本地 `simulate_burn`；
3. 在同一 fork 状态执行 `LP.transfer(pair, lp_amount)` 再调用
   `pair.burn(recipient)`，实际返回的 `(amount0, amount1)` 必须与本地结果逐 wei 相等；
4. 覆盖小额、大额、接近总供应量的 `lp_amount`，以及 reserves 很小的池子；

### 6.3 实时同步测试

在指定区块范围内连续处理真实 pair 的事件，检查本地 `total_supply`：

- 每次 mint、burn、fee mint 后都等于链上 `totalSupply()`；
- 普通 LP 转账不导致 supply 变化；
- 重放同一组日志不会重复加减；
- 回填 / 重连后恢复到正确值。

## 7. 建议改动位置

- `src/amms/uniswap_v2/mod.rs`
  - `UniswapV2Pool` 增加 `total_supply`；
  - `IUniswapV2Pair` 增加 LP `Transfer` 事件定义；
  - `sync_events()` 增加该事件签名；
  - `sync()` 增加 `total_supply` 增减逻辑；
  - `init()` / `init_batch()` / `sync_all_pools()` 填充 supply；
  - 新增 `simulate_burn`；
  - 如采用 batch 方案，同步更新 `GetUniswapV2PoolDataBatchRequest` 的返回 ABI
    和解码元组；
- 对应测试文件：新增 supply 事件同步测试和 fork burn 对照测试。

## 8. 参考资料

- 当前状态字段：`src/amms/uniswap_v2/mod.rs:85`
- 当前事件同步：`src/amms/uniswap_v2/mod.rs:114`
- 当前初始化：`src/amms/uniswap_v2/mod.rs:370`
- 当前批量初始化 / 刷新：`src/amms/uniswap_v2/mod.rs:753`、`:895`
- 当前 AMM swap 模拟接口：`src/core/amm.rs:116`
- Uniswap V2 Pair 源合约：`contracts/UniswapV2Pair.sol`（Uniswap v2-core）

## 9. 待确认

1. 是否需要同时为 `SushiswapV2` / `PancakeV2` 等 V2 风格池子支持同样的
   `simulate_burn`？（本需求的最小范围仅 `UniswapV2Pool`）
2. 是否要求处理未 `Sync` 的直接转入（donation）下的严格 burn 数量一致性？
3. 是否需要把 `simulate_burn` 加入通用 AMM trait，还是先作为
   `UniswapV2Pool` 的固有方法供上层调用？

## 10. 实现说明（2027-01-01）

### 10.1 决策记录

- R2 批量方案：**扩展现有 batch 合约**（`contracts/src/UniswapV2/GetUniswapV2PoolDataBatchRequest.sol`
  的 `PoolData` 增加第 7 个字段 `totalSupply`，放末尾与 Rust 七元组对齐），
  与 reserves 同一 RPC、同一 block 锚定。`totalSupply()` 低级 call 失败
  （gas 上限 20000）→ 跳过该池，与 decimals=0 跳池语义一致（宁缺毋错）。
- 范围：**仅 `UniswapV2Pool`**；SushiV2 / PancakeV2 等 fork 后续按同一模式复制。
- API 形态：`UniswapV2Pool` 固有方法 `simulate_burn(&self, lp_amount: U256)
  -> Result<(U256, U256), AMMError>`，未加入 AMM trait。
- R8 donation：**不处理**，见 §10.3 边界。

### 10.2 实现要点

- `total_supply: U256` 带 `#[serde(default)]`：旧快照缺失 → 0 → `simulate_burn`
  报错 `TotalSupplyUnavailable`，不会算出错误数量；swap 路径不受影响。
- 实时维护：`sync_events()` 增加 pair 自身 LP `Transfer` 事件；`sync()` 按规则
  `from==0 → +value`（覆盖 mint / fee mint / `Transfer(0,0,MINIMUM_LIQUIDITY)`
  双零 mint）、`to==0 && from!=0 → -value`、其余不变；带地址守卫
  （`log.address == pool.address`），底层 token Transfer 误投不生效。
- 不可应用事件（burn 时 supply=0 / 增减溢出）：`tracing::warn` + 返回
  `SyncAction::Resync` 交给框架重读，不返回 Err、绝不静默算错。
- 日志重复投递：依赖框架层 `AppliedLogDedupCache`（30 万 LRU，logs_push /
  ws_logs 通道均有 prededup + applied 双层去重），pool 内不加日志水位。
- 自愈与告警：`sync_all_pools` / `init_batch` 刷新时 supply 与 reserves 同块
  覆盖；覆盖前发现非零旧值与链上不一致 → `tracing::warn`（R7 偏差告警）。
- 错误变体（`UniswapV2Error` 新增）：`TotalSupplyUnavailable` /
  `LpAmountExceedsTotalSupply` / `ArithmeticOverflow` / `InsufficientReserves`；
  乘法全部 checked。

### 10.3 明确边界（超出最小范围，需另行评估）

1. **Donation 低估**：模拟使用 `Sync` 事件的储备；直接转入 pair 未 `Sync` 的
   token（donation）会让真实 `burn()`（按 `balanceOf` 计算）输出高于模拟值。
   标准状态（balance == reserve）下逐 wei 一致。
2. **FoT / rebasing token / 自定义 V2 fork** 的 burn 行为差异未处理。
3. `total_supply` 过期窗口：事件漏投 + 去重 LRU 淘汰后重复投递的最坏情况下，
   supply 可能漂移至下一次 `sync_all_pools` 全量刷新才修正——与 reserves 的
   漂移语义一致，且漂移覆盖时会告警。

### 10.4 测试与验证

- 单元测试：`src/amms/uniswap_v2/mod.rs` `tests_burn` 模块，覆盖公式/floor
  取整/纯读取/Transfer 全场景（含 MINIMUM_LIQUIDITY 与 fee mint）/错误路径/
  旧快照 serde/Resync 语义（验收 6.1 全项）。
- 网络锚定测试：`test_init_total_supply_matches_chain` —— `init()` 后与
  `pair.totalSupply()` 直读逐 wei 相等。
- 实时同步回归（验收 6.3）：`test_realtime_event_replay_matches_chain` ——
  在 (head-2000, head] 回放真实 Sync + LP Transfer 日志（实测 275 Sync + 6
  Transfer），回放全程无 Resync，reserves 与 `total_supply` 均与链上最新状态
  逐 wei 一致。
- 主网 fork 对照（验收 6.2）：`test_simulate_burn_matches_onchain_burn_on_fork`
  （`#[ignore]` 门控）——anvil fork 主网，向新地址注入 LP 余额（pair 的
  `balanceOf` 映射在 storage slot 1，`keccak256(abi.encode(holder, 1))`），
  impersonate 后执行 `LP.transfer(pair, lp)` + `pair.burn(holder)`，与本地
  `simulate_burn` 逐 wei 对比；覆盖小额与大额（持有人余额 99%）。运行：
  `PATH=~/.foundry/bin:$PATH ETHEREUM_PROVIDER=<rpc> cargo test --lib
  uniswap_v2::tests_burn -- --ignored --nocapture`。
- batch 合约 bytecode 已用部署式 `eth_call` 对 USDC/WETH pair 与逐字段直读
  对比验证（token0/token1/reserves/decimals/totalSupply 全部一致）。
