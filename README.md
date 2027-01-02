# amms-rs

A high-performance Rust library for state synchronization, local swap simulation, and realtime monitoring of automated market makers (AMMs) — both classic event-driven pools and proprietary market makers (propAMMs) — across EVM-compatible chains. Optimized for MEV, arbitrage, and DeFi aggregation use cases.

Implements fully-replicated swap calculation logic for each supported protocol. Pool state is maintained in realtime via on-chain event-driven updates and protocol-specific external state feeds (e.g. Titan v2 `stateOverride` quote streams for propAMMs), with most AMM types producing swap simulation results that match on-chain execution exactly (zero deviation).

> **Attribution**: Forked and extensively extended from [darkforestry/amms-rs](https://github.com/darkforestry/amms-rs).

---

## Repository Layout

```
src/
  core/         Shared foundation: `AutomatedMarketMaker` trait, `SyncAction`,
                `AMMError`, token/decimals helpers, FOT/vault ledgers, tick math
                caches, and generated ABI bindings (`core/abi/`)
  amms/         22 classic (event-driven) AMM integrations
  propamms/     12 proprietary AMM integrations (`*_prop`)
  dispatch/     `AMM` enum (34 variants), `amm!` macro, and `Factory` registry
  state_space/  StateSpace / StateSpaceManager, realtime feeds, pending-sync
                queue, maintenance coverage, drift probe, snapshots, Titan
                quote stream, propAMM reconcile, non-event sync services
```

---

## Key Features

- **Pure-Rust Swap Simulation** — `simulate_swap` / `simulate_swap_mut` / `simulate_swap_exact_out` implemented entirely in Rust without EVM execution, enabling sub-millisecond arbitrage path discovery and backtesting.
- **Realtime Event-Driven Sync** — Chain-optimized log subscriptions: Base `pendingLogs` (flashblocks-aware), Arbitrum Nitro Sequencer Feed, XLayer Flashblocks, BSC/Robinhood `eth_subscribe("logs")` push, and generic newHeads + logsBloom prefilter + `getLogs` for all other chains.
- **PropAMM External State** — Titan v2 `stateOverride` quote stream (Ethereum) supplies maker prices that are not observable on-chain before the next block; XLayer propAMMs consume Flashblocks raw transactions and periodic snapshots.
- **Field-Level Freshness** — PropAMM quotes are gated by per-field watermarks (block/timestamp/slot) carried in the stream; block-level `last_synced_block` is never used as a freshness signal.
- **Batch State Initialization** — Ephemeral Solidity batch contracts fetch pool static/runtime data efficiently (slot0, ticks, liquidity, fees, rates, reserves) in a single RPC call per variant.
- **Periodic Drift Detection** — Silent background probe compares local state against chain, enqueuing targeted resyncs when drift is detected.
- **Maintenance Coverage** — Oldest-first periodic full resync sweeps to catch non-event-driven parameter changes (governance fee updates, oracle drift, rebasing token accrual).
- **PropAMM Reconcile** — Shared Ethereum reconciler for the eight Titan-v2 propAMMs (per-variant intervals and backoff) plus dedicated services for Metric, Caliber, BinaryFi, and ElfomoFi.
- **Pending Sync Queue** — Priority-aware queue with canonical-head gating, exponential backoff retries, and in-flight deduplication.
- **Snapshot Persistence** — Serialize/deserialize the entire state space via `serde_json` for fast cold-start recovery.
- **Multi-Chain** — Ethereum Mainnet, Arbitrum, Base, Optimism, Polygon, BSC, XLayer, Robinhood, Arc, and any EVM-compatible chain (generic path).

---

## Supported Protocols

### Classic AMMs (`src/amms/`)

| Protocol | Variants | Description |
|---|---|---|
| **Uniswap** | V2, V3, V4 | CPMM, CLMM, Singleton + Hooks |
| **PancakeSwap** | V2, V3, Infinity (V4-compatible) | BSC-native fork ecosystem |
| **SushiSwap** | V2 | Uniswap V2 fork |
| **Aerodrome** | V2, Slipstream (CL with dynamic fees) | Base-native with ve(3,3) tokenomics |
| **Algebra Integral** | CLMM with adaptive/dynamic fees | Plugin-based fee manager |
| **Balancer** | V2 (Weighted/Stable/ComposableStable), V3 | Multi-token pools with rate providers |
| **Curve** | Legacy (StableSwap, CryptoSwap), NG (StableSwap NG, TwoCrypto NG, TriCrypto NG) | Stableswap and CryptoSwap invariants |
| **Ekubo** | V2 (Starknet-style singleton CLMM) | CLMM with custom fee model |
| **Fluid DEX** | Smart Collateral/Debt + Liquidity Layer | Real/virtual reserves, utilization limits, center price drift |
| **ERC4626** | Tokenized Vault standard | Share/asset conversion with yield accrual |
| **Rocket Pool** | rETH/ETH converter | Deposit pool + redemption model via Multicall3 |
| **SKY Protocol** | DAI/USDS/USDC converters | Fixed-rate (DaiUsds 1:1) and fee-based (LitePSM) |
| **Pendle** | PT/Underlying via SY intermediate | Time-decaying yield tokenization with implied rate |
| **MetaDEX03 (Aero)** | Basic (Stable/Volatile), Slipstream V3 | New-generation Aero pools; pluggable dynamic swap-fee hook ([Basic](src/amms/metadex_basic/README.md), [Slipstream V3](src/amms/metadex_slipstream_v3/README.md)) |

### PropAMMs (`src/propamms/`)

PropAMMs do not follow the classic "pool events carry all quote state" model. They split into two families:

- **Event / snapshot type (XLayer)** — state comes from Flashblocks raw transactions, events, and periodic snapshots; local state is rebased against a block-anchored snapshot.
- **Oracle-stream type (Ethereum)** — next-block prices are not on-chain; they arrive through the **Titan v2 `stateOverride` stream** and are accepted only while their field watermarks match the current processed head.

| Protocol | Chain | Pricing Model | Primary State Source | Docs |
|---|---|---|---|---|
| **Caliber** | XLayer | Discrete ladder of piecewise-linear segments (`batchQuote`) | Flashblocks raw-tx + periodic snapshot | [docs](docs/caliber_prop/internal.md) |
| **BinaryFi** | XLayer | Multi-level sell ladder + single-band linear buy with vault caps | Flashblocks raw-tx + periodic snapshot | [docs](docs/binaryfi_prop_internal.md) |
| **ElfomoFi** | XLayer | Per-asset orderbook piecewise-linear ladder | Flashblocks raw-tx + periodic snapshot | [docs](docs/2026-09-01_elfomo_prop_xlayer_research.md) |
| **Fermi** | Ethereum | Piecewise-linear curve from lane mid + vault imbalance | Titan v2 lane + `Swapped` / ERC20 `Transfer` + reconcile | [docs](docs/fermi_prop/README.md) |
| **Stelaxis** | Ethereum | Discrete 5-level piecewise-linear book | Titan v2 lane + `Paused` / `Swapped` + reconcile | [docs](docs/stelaxis_prop/README.md) |
| **Tempest** | Ethereum | Cumulative-spread band ladder (`num_bands` 1–8) | Titan v2 lane + `Swapped` lane-fill replay + reconcile | [docs](docs/tempest_prop/README.md) |
| **Kipseli** | Ethereum | Tier-integral piecewise-linear function + inventory path skew | Titan v2 lane + ERC20 `Transfer` / wrapper `Swapped` + reconcile | [docs](docs/kipseli_prop/README.md) |
| **Goliath** | Ethereum | Inventory-skewed integer pricing with strict price guards | Titan v2 `stateDiff` (PriceEngine slot0) + `Swapped` vault ledger + reconcile | [docs](docs/goliath_prop/README.md) |
| **TaurusFi (Tokka)** | Ethereum | 5-level integer ladder (`buy8`/`sell8`/`step` lane word) | Titan v2 lane word + `Swapped` consumed + ERC20 `Transfer` | [docs](docs/taurusfi_prop/README.md) |
| **bopAmm (Bebop)** | Ethereum | Multi-maker discrete ladder: per-maker storage FIFO, k-way merge across makers, per-maker `minLots` | Titan v2 `stateDiff` + `MakerFill` same-block deduction + reconcile | [docs](docs/bopamm_prop/README.md) |
| **Jolt** | Ethereum | Continuous integer impact model (square root + inventory feedback) | Titan v2 lane + ERC20 `Transfer` ledger + reconcile | [docs](docs/jolt_prop/README.md) |
| **Metric** | Ethereum | Bin-walk orderbook around an oracle reference (`PriceProviderV1` / `AnchoredPriceProvider`) | Titan v2 oracle diff + pool events (`Resync`) + dedicated 30s reconcile | [docs](docs/metric_prop_internal.md) |

Cross-protocol references: [propAMM sync overview](docs/propamm_protocols.md) · [contract version fingerprints](docs/propamm_versions.md).

---

## Architecture

### 1. Module Layers

- **`core`** — the shared contract for every AMM: `AutomatedMarketMaker` trait, `SyncAction`, `AMMError`, token/decimals helpers, FOT/rebasing utilities, vault delta ledgers, tick math caches, and generated ABI bindings.
- **`amms`** — one module per classic protocol; each exposes its pool type(s) and a factory.
- **`propamms`** — one module per propAMM protocol; each exposes its pool type(s), factory, Titan decoding / batch fetch, and reconcile hooks.
- **`dispatch`** — the `AMM` enum wrapping all 34 pool variants via the `amm!` macro, plus the `Factory` registry used by state-space discovery.
- **`state_space`** — `StateSpace` / `StateSpaceManager`, realtime input adapters, pending-sync queue, drift probe, maintenance coverage, snapshot persistence, hooks, Titan quote stream, propAMM reconcile, and non-event sync services.

### 2. AMM Abstraction

All pool types — classic and propAMM alike — implement the `AutomatedMarketMaker` trait (`amms::core::amm`):

```rust
#[allow(async_fn_in_trait)]
pub trait AutomatedMarketMaker: Send + Sync + 'static {
    fn address(&self) -> Address;
    fn tokens(&self) -> Vec<Address>;
    fn decimals(&self, token: Address) -> u8;

    // Chain scoping (None = chain-agnostic)
    fn supported_chains(&self) -> Option<Vec<u64>> { None }

    // Block-level watermark: block number the local state is consistent with.
    // For idempotent de-duplication and reorg protection only; never a freshness signal.
    fn last_synced_block(&self) -> u64;
    fn set_last_synced_block(&mut self, block_number: u64);

    // Swap simulation (read-only / stateful / exact-output)
    fn simulate_swap(&self, base_token: Address, quote_token: Address, amount_in: U256)
        -> Result<U256, AMMError>;
    fn simulate_swap_mut(&mut self, base_token: Address, quote_token: Address, amount_in: U256)
        -> Result<U256, AMMError>;
    fn simulate_swap_exact_out(&self, base_token: Address, quote_token: Address, amount_out: U256)
        -> Result<U256, AMMError>;

    // Price queries
    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError>;
    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        self.calculate_price(base_token, quote_token) // default: fall back
    }

    // Liquidity check
    fn has_sufficient_liquidity(&self) -> bool { true }

    // Event-driven sync
    fn sync_events(&self) -> Vec<B256>;
    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError>;

    // State initialization & periodic refresh
    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone;
    async fn update<N, P>(&mut self, provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone;
}
```

`SyncAction` returned by `sync` tells the state space what to do next: `None` (applied), `AsyncUpdate` (run `update(provider)`), or `Resync` (re-initialize the pool from chain).

All pool variants are wrapped into a single `AMM` enum (`amms::dispatch::amm::AMM`) via the `amm!` macro — 22 classic + 12 propAMM variants — giving type-safe dispatch with zero boxing at call sites.

### 3. State Space & Sync Model

`StateSpace` is the in-memory state container (`HashMap<Address, Arc<AMM>>` plus `realtime_head`, `canonical_head`, `chain_id`, and shared-liquidity indexes), guarded by `Arc<RwLock<StateSpace>>` and owned by `StateSpaceManager`:

| Component | Role |
|---|---|
| **Realtime subscription** | Chain-specific log sources streaming `Sync`/`Swap` events into the state lock; per-chain adapters select the optimal transport automatically. |
| **Titan quote stream** | Ethereum-only Titan v2 `stateOverride` subscription feeding propAMM price state that is not on-chain; enabled with `with_titan_pamm_stream(Some(config))`. |
| **Pending sync worker** | Drains the priority queue of resync / async-update tasks with canonical-head gating, exponential backoff, and in-flight dedup. |
| **Drift probe** | Round-robin background task comparing local state snapshots against on-chain readings; enqueues corrections on mismatch. |
| **Maintenance coverage** | Oldest-first periodic resync to catch non-event-driven drift (governance changes, rate accrual). |
| **PropAMM reconcile** | Shared Ethereum reconciler (8 Titan-v2 variants, per-variant intervals, retry backoff) refreshing vault balances / params that the quote stream does not carry; snapshot reads are pinned to the processed head. |
| **Non-event sync services** | Periodic tasks refreshing fields that change without events: Balancer V2 rates, Balancer V3 rates/fees, MetaDEX Slipstream V3 head timestamp, Slipstream fee configs, Curve rates/`price_scale`, Fluid DEX limits, Rocket Pool redemption state, Pendle `sy_exchange_rate`, Caliber ladders, BinaryFi and ElfomoFi snapshots, Metric oracle/provider state (default 30s). |
| **Snapshot** | JSON serialization/deserialization of the entire state space for persistence across restarts (`with_snapshot_path` / `with_snapshot_enabled`). |
| **Hooks** | `StateHook<T>` callbacks invoked on every state change with the affected pool addresses. |

**Sync semantics in one line**: the realtime channel and async snapshots are merged by anchoring every snapshot to block `S` and accepting per-field values only when their field-level watermark is newer; accumulators (vault balances, consumed amounts) are rebased from the anchor instead of overwritten. See [`docs/dynamic_state_sync_principles.md`](docs/dynamic_state_sync_principles.md) for the full rules and anti-patterns.

### 4. Builder API

`StateSpaceBuilder` configures and launches the state space:

```rust
use amms::state_space::titan_stream::TitanPammStreamConfig;
use amms::state_space::{PropAmmReconcileConfig, RealtimeSyncSource, StateSpaceBuilder};

let manager = StateSpaceBuilder::new(provider)
    .with_amms(static_amms)
    .with_filters(vec![blacklist.into()])
    .with_non_event_sync_interval(Duration::from_secs(300))
    .with_maintenance_interval(Duration::from_secs(3600))
    .with_snapshot_path(PathBuf::from("state.json"))
    .with_realtime_source(RealtimeSyncSource::Auto)
    .with_realtime_ws_endpoints(vec!["wss://...".into()])
    // Optional: Ethereum propAMM quote stream + per-variant reconcile overrides
    .with_titan_pamm_stream(Some(TitanPammStreamConfig::new(
        "wss://titan-overrides.example",
        "https://rpc.example",
    )))
    .with_propamm_reconcile_config(None)
    .sync()
    .await?;

let mut stream = manager.subscribe().await?;
while let Some(Ok(affected_pools)) = stream.next().await {
    // React to state changes
}
```

A convenience `sync!` macro is also available for simple setups.

---

## Chain-Specific Optimizations

| Chain | Realtime Source | Notes |
|---|---|---|
| **Ethereum Mainnet** | newHeads + logsBloom + getLogs (+ Titan v2 quote stream for propAMMs) | 50-block backfill windows |
| **Base** | `pendingLogs` subscription (flashblocks-aware) | 100-block windows; requires a WebSocket endpoint supporting `eth_subscribe` with `pendingLogs` |
| **Arbitrum** | Nitro Sequencer Feed | 200-block windows; WebSocket endpoint auto-detected |
| **BSC** | newHeads + per-block getLogs pull (auto); `eth_subscribe("logs")` push selectable via `RealtimeSyncSource::BscMainnetLogsPush` | 300-block windows; block-boundary atomic apply (no same-block multi-batch phantom states) |
| **XLayer** | Flashblocks raw WebSocket stream | 100-block windows; JSON transport (no Brotli) |
| **Robinhood** | `eth_subscribe("logs")` push via provider pubsub | 1000-block windows; per-block settle, then atomic apply |
| **Arc** | newHeads + logsBloom + getLogs | 1000-block windows (~0.5s blocks ⇒ ~8 min); no pending/flashblock channel (node-level `-32001`), deterministic finality (no reorg) |
| **Others** (Optimism, Polygon, …) | newHeads + logsBloom + getLogs | 50-block windows |

Automatic chain detection via `chain_id` selects the optimal realtime source; manual override is available via `RealtimeSyncSource`.

---

## Documentation

| Document | Contents |
|---|---|
| [`docs/dynamic_state_sync_principles.md`](docs/dynamic_state_sync_principles.md) | Core state-sync design: realtime channel vs async snapshots, merge semantics, field watermarks, anti-patterns |
| [`docs/propamm_protocols.md`](docs/propamm_protocols.md) | Cross-protocol propAMM matrix (pricing model, state sources, freshness gates, fallbacks) |
| [`docs/propamm_versions.md`](docs/propamm_versions.md) | Contract runtime codehash / version fingerprints for upgrade detection |
| [`docs/dynamic-state-sync-audit.md`](docs/dynamic-state-sync-audit.md) | Per-protocol sync audit (event coverage, gaps, fallbacks) |
| [`docs/bopamm_prop/`](docs/bopamm_prop/README.md), [`docs/fermi_prop/`](docs/fermi_prop/README.md), [`docs/goliath_prop/`](docs/goliath_prop/README.md), [`docs/jolt_prop/`](docs/jolt_prop/README.md), [`docs/kipseli_prop/`](docs/kipseli_prop/README.md), [`docs/stelaxis_prop/`](docs/stelaxis_prop/README.md), [`docs/taurusfi_prop/`](docs/taurusfi_prop/README.md), [`docs/tempest_prop/`](docs/tempest_prop/README.md) | Per-propAMM protocol reverse-engineering, implementation design, fork validation |
| [`docs/caliber_prop/`](docs/caliber_prop/internal.md), [`docs/binaryfi_prop_internal.md`](docs/binaryfi_prop_internal.md), [`docs/2026-09-01_elfomo_prop_xlayer_research.md`](docs/2026-09-01_elfomo_prop_xlayer_research.md), [`docs/metric_prop_internal.md`](docs/metric_prop_internal.md) | XLayer propAMMs (Caliber, BinaryFi, ElfomoFi) and Metric internal design |
| [`docs/curve_legacy/`](docs/curve_legacy/meta_detection.md), [`docs/aerodrome/`](docs/aerodrome/analysis.md), [`docs/metadex03/`](docs/metadex03/2026-12-02_metadex03_basic_slipstream_v3_requirements.md) | Protocol-specific analysis notes |
| [`docs/reports/`](docs/reports/) | User / reviewer reports (requirements, bug findings) |
| [`AGENTS.md`](AGENTS.md) | Working agreements for contributors and AI agents |

---

## Development

```bash
cargo check --lib --tests
cargo test --lib              # or target a module: cargo test --lib <module>
```

- Building inside this repository runs Solidity codegen in `build.rs` (enabled by `.cargo/config.toml`'s `AMMS_CODEGEN=1`) and requires a local Foundry toolchain (`forge`). Set `AMMS_CODEGEN=0` to skip codegen.
- The `.cargo/config.toml` setting applies only to this repository; downstream consumers do not run codegen.

---

## License

MIT
