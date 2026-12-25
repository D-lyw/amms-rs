# Fluid DEX 周期同步在 StateSpace 写锁内执行 RPC，阻塞全部 state 读取

日期：2026-12-25
适用版本：`amms-rs` v1.28.0（`dec50f6`）
影响文件：`src/state_space/sync_services.rs`、`src/state_space/mod.rs`
优先级：高（一次同步可阻塞所有 `state.read()` 数十秒到分钟级）

## 1. 结论

`start_fluid_dex_limits_sync_task` 在拿到 `state.write().await` 写锁之后，遍历 Fluid DEX 池并在循环内逐个发出 RPC（多次 `.await`），整个 RPC 期间一直持有写锁。

后果：

- 所有 `state.read().await` 被阻塞：上游 `DexAggregator` 的初始化（`extract_token_decimals`）、`calculate_routes` 的状态快照、实时 apply 后的 hooks 等都会卡住。
- 一次 Fluid 同步可以持续数十秒到分钟级。实测一轮从 `13:16:00` 到 `13:17:41`，约 **101 秒**。
- 在本轮阻塞结束后，`StateSpace.realtime_head` 已经向前推进；对时间敏感的 propAMM 报价（Stelaxis/Tempest/Fermi 的 `lane_is_fresh()`）会在这段时间里变成 stale。下游 `simulate_swap` 返回 Err，再由路径评估逻辑转成 0 并丢弃，最终表现为「本轮没有选中任何 propAMM 池」。
- 这不是初始化阶段的一次性行为。该任务在 `StateSpaceBuilder::sync()` 末尾被 spawn，之后每 `interval` 重复执行；只要任务存在，线上运行期同样会再次发生。

## 2. 触发过程（真实日志证据）

来自 aave-liquidation 的 `generate_verification_routes`（release 版）一次运行：

```text
13:15:57.226  INFO generate_verification_routes: propAMM lane quotes ready.
13:16:00.014  INFO amms::state_space::sync_services: Updating limits and centerPrice for 16 Fluid DEX pools
13:16:25.988  INFO generate_verification_routes: Snapshot block number: 26700471
13:17:41.272  INFO amms::state_space::sync_services: Updated limits and centerPrice for 16 Fluid DEX pools
13:17:41.274  INFO aave_liquidation_rs::dex_aggregator: Token 精度缓存完成: 55 个有效, 0 个无效 (共 55 个)
13:17:41.275  INFO generate_verification_routes: Calculating route for: ...
13:17:41.290  INFO amms::state_space: realtime_update_applied seq=6 block=26700470 affected_pools=10 log_count=31 ms_recv_to_apply=94400
```

解释：

1. `13:15:57` 时 head 还是 26700469，存在针对 26700470 的 fresh propAMM 快照。
2. `13:16:00` Fluid DEX 周期任务开始（这一轮是 16 个池）。
3. `DexAggregator::new` 在 `13:16:25` 进入 `extract_token_decimals`，需要 `state.read().await`；日志里 `Token 精度缓存完成` 直到 `13:17:41.274` 才出现，说明它被写锁阻塞了约 75 秒。
4. 写锁释放后，block 26700470 的更新已落地，`processed_head` 从 26700469 变成 26700470。Stelaxis / Tempest 的快照目标块本来是 26700470，此时要求变成 26700471，于是 `lane_is_fresh()` 全部返回 false。
5. 后续 `simulate_swap` 返回 `Err("stelaxis: stale lane")` / `Err("tempest: stale lane")` 等；上游 `simulate_path_internal` 把 Err 转成 `U256::ZERO`，`evaluate_paths` 过滤掉路径。接下来的 52 个 scenario 只用了约 1.4 秒，下一份 Titan 快照来不及到达，于是本轮生成的 route 里没有任何 propAMM 池（也没有 protocol 22）。

该次运行里，上层先等到了 `propAMM lane quotes ready`，随后 `DexAggregator::new` 的 state read 被 Fluid sync 阻塞到 head 前进；这是「等待成功但最终没选中」的直接原因。

另外做了一次只加载 24 个 propAMM 池的定向诊断：在 lane fresh 的瞬间直接调用 `DexAggregator::evaluate_paths`，能正常得到 `[StelaxisProp]`、`[TempestProp]` 的候选路径；下一次 head 推进时 fresh 计数立刻归零、路径被丢弃。说明**映射、报价和路径构建本身没有问题**，问题在 freshness 窗口与 state 锁的相互作用。

## 3. 代码位置与问题

`src/state_space/sync_services.rs:858`：

```rust
pub async fn start_fluid_dex_limits_sync_task<N, P>(
    state: Arc<RwLock<StateSpace>>,
    provider: P,
    interval: Duration,
)
```

- 在 `src/state_space/mod.rs:2766` 被 `tokio::spawn`。
- `sync()` 末尾：`let non_event_interval = self.non_event_sync_interval.or(self.rate_sync_interval);`，该 interval 由 `with_non_event_sync_interval` 设置；`with_rate_sync_interval` 是其 backward-compatible alias（`mod.rs:2357-2367`）。

问题代码在 `sync_services.rs:921` 开始：

```rust
let mut write_guard = state.write().await;
for pr in pools_reserves {
    if let Some(amm) = write_guard.get_mut_cow(&pr.pool) {
        if let AMM::FluidDexPool(pool) = amm {
            // 5 × readFromStorage(slot 0/1/7/8/9) .await   (984-1006)
            // update_center_price_from_chain(...).await     (1036-1043)
            // 2 × liquidity.readFromStorage(...slot...).await (1054-1061)
        }
    }
}
```

- 写锁在进入父循环前获取，直到 `for pr in pools_reserves` 整个循环结束才释放。
- 循环内每个池约 8 个顺序 `.await`（内部 `update_center_price_from_chain` 还会额外调用 `centerPrice()` 的 RPC），16 个池 = 约 128 次串行 RPC。
- 该任务开始前那一次 `getPoolsReservesAdjusted(target_pools)` 的批量 resolver 调用是**锁外**的；慢的不是这个 batch 调用，而是锁内逐池循环。
- 整个 task 这一轮约 101s，16 个池；约 0.7–0.8s 一次 RPC 的延迟放在 128 次串行 round-trip 上就够解释。

## 4. 是否“为了原子性”必须持锁做 RPC？

从代码和提交历史看不到这种必要性：

- Fluid 任务来自早期 `f35e762`，之后未改过。
- 注释只说明 Fluid 的 limits / centerPrice 会无事件漂移，需要周期刷新，没有任何地方说明必须在 RPC 期间持写锁。
- 同一库里已有同类修复先例：`5144eb8 perf(binaryfi): 周期全量快照 RPC 移出 state 写锁，消除每 15s 实时管线停顿`。提交信息明确说明「写锁被占期间，实时 apply 和引擎读锁一起被阻塞；把全量快照 RPC 放在 state.write().await 作用域内是回归」，并给出了「读锁克隆 → 锁外 RPC → 短写锁合并写回」的修复方式。
- `src/state_space/sync_services.rs` 中其他任务 —— Balancer V2/V3 rate sync、Balancer V3 fee sync、Slipstream fee / fee config、Curve rate / price_scale、RocketPool、Pendle、Caliber、BinaryFi、Elfomo —— 都是先在锁外完成 RPC / 数据准备，再短暂持写锁写回。
- 在 v1.28.0 `src/state_space` 的静态扫描中，带 `.await` 的 `state.write()` 作用域只有 Fluid 这一处。

真正需要保持一致性的是**最后写回阶段**：一批 Fluid 池的 update 不要被读者看到一半；不过这可以通过短写锁完成整个 batch 写回，不需要在获取数据的整个过程中持锁。

### 必须注意的一点：不能把旧快照直接写回去

解锁后若直接盲写，会覆盖 RPC 期间已经由 Swap/Borrow/Withdraw 等事件更新过的字段（例如 `last_swap_timestamp`、reserves、centerPrice、limits 等）。正确的改造必须包含 merge/版本保护：

- 写锁内基于**写回时**的 current 状态合并；不要回退到 RPC 前的旧 clone 整体覆盖。
- 只应用本次查询确实覆盖的字段，并保留期间到达的实时事件产生的更新。
- 用 block / timestamp / nonce / last_synced_block 等判断旧快照不能覆盖新状态（具体参照 BinaryFi `5144eb8` 的 Phase-3 合并语义）。
- 如果一个 batch 需要读者要么看到全旧、要么看到全新，短写锁内一次写回整个 batch 即可。

## 5. 建议修复

最小改动（先解决阻塞）：

1. **读锁内**只收集/克隆目标池（或目标池地址 + 必要状态），立即释放读锁。
2. **锁外**完成 `getPoolsReservesAdjusted` 以及逐池的 `readFromStorage` / `update_center_price_from_chain` 数据准备。
3. **短写锁**内对当前 state 做 merge 写回，并保持新事件不被覆盖。

进一步优化耗时：

- 把逐池 `readFromStorage` 调用改为 **Multicall3 `aggregate3`**（或扩展 `DexReservesResolver` 的一次性批量 view）：
  - 一次 call 读取所有池的 slot 0/1/7/8/9 及 liquidity exchange-price slot；`centerPrice()` 也可打包；
  - 可以分批（例如每 20–30 个子调用一组），不要一个超大 call；
  - 仓库中 Curve 已有 `update(multicall)` 的成功模式。
- 逐池 `readFromStorage` 目前是串行 `.await`；如果保留，至少锁外并行（注意 RPC 限流）；最优还是批量合约一次取回。
- 若确认部分 slot（range_shift / threshold_shift / center_price_shift 等）只在治理变更时改动，可单独缓存 / 降频，仅周期刷新会漂移的 reserves / centerPrice / limits。
- 与下游 caller 对齐 interval：aave-liquidation 的 generator 用 `with_rate_sync_interval(60s)`，生产用 `with_non_event_sync_interval(370s)`；短 interval 让这个锁问题更快、更频繁地暴露。修锁后仍需注意 interval 语义不要混淆。

## 6. 回归测试与验收建议

1. **锁持有时间测试**：用 mock provider 在 `readFromStorage` / `centerPrice` 中 `sleep`（例如 500ms），同时启动 `state.read().await` 任务；修复后 reader 应在毫秒级返回，而不是等 sleep 结束。
2. **并发事件不丢失测试**：RPC 准备期间注入一条 swap / borrow 事件更新同一个 Fluid 池，验证短写锁 merge 后事件字段（last_swap_timestamp、reserves、ledger 等）没有被旧快照覆盖。
3. **批量读取测试**：验证 Multicall / resolver 扩展返回的字段与逐次 `readFromStorage` 一致（包含失败/空值处理）。
4. **全状态任务审计**：加一个源码级检查或 CI lint，禁止 `state.write()` guard 作用域内出现 `.await`（除明确 `drop` 之外临时 guard 用法）。

## 7. 当前版本同类问题审计范围

对 `dec50f6`（v1.28.0）`src/state_space` 的 `state.write().await` 作用域做了静态扫描：

- 含 `.await` 且 guard 未提前释放的：**只有 `start_fluid_dex_limits_sync_task`**。
- 其他 sync service 都是 RPC 锁外、写锁内只做同步字段赋值。
- `maintenance.rs` / `titan_consumer.rs` / `mod.rs` / `hooks.rs` 的 guard 作用域内没有 `.await`。
- `state.write().await.sync(&logs)?;` 是临时 guard，语句结束就释放，后面的 `hooks.notify(&affected).await` 不在锁内。
- 注意纯同步 CPU 重活（如写锁内的 `rebuild_curve_legacy_meta_views`）仍会占锁，但不是网络 `.await` 级别的问题，可后续评估。

## 8. 附：关键日志摘录

```text
2026-12-24T13:15:57.226985Z INFO generate_verification_routes: propAMM lane quotes ready.
2026-12-24T13:16:00.014168Z INFO amms::state_space::sync_services: Updating limits and centerPrice for 16 Fluid DEX pools
2026-12-24T13:16:25.988035Z INFO generate_verification_routes: 📸 Snapshot block number: 26700471
2026-12-24T13:17:41.272247Z INFO amms::state_space::sync_services: Updated limits and centerPrice for 16 Fluid DEX pools
2026-12-24T13:17:41.274963Z INFO aave_liquidation_rs::dex_aggregator: Token 精度缓存完成: 55 个有效, 0 个无效 (共 55 个)
2026-12-24T13:17:41.275011Z INFO generate_verification_routes: Calculating route for: ...
2026-12-24T13:17:41.290302Z INFO amms::state_space: realtime_update_applied seq=6 block=26700470 affected_pools=10 log_count=31 ms_recv_to_apply=94400
```
