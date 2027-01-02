mod arbitrum_feed;
mod base_pending_logs;
mod bsc_logs_push;
pub mod discovery;
pub mod error;
pub mod filters;
// Retained intentionally for historical reference and probe/debug reuse.
// Base mainnet no longer uses this raw flashblocks parser in the default
// realtime path because the official upstream payload shape changed.
// Current Base realtime syncing is implemented via `pendingLogs`; see
// `base_pending_logs.rs` and `RealtimeSyncSource::BaseFlashblocksRaw` below.
#[allow(dead_code)]
mod flashblocks;
pub mod hooks;
mod logs_push;
mod maintenance;
pub mod propamm_reconcile;
pub mod sync_services;
pub mod titan_consumer;
pub mod titan_stream;
mod ws_logs;
mod xlayer_flashblocks;

use crate::core::amm::AutomatedMarketMaker;
use crate::core::amm::SyncAction;
use crate::dispatch::amm::AMM;
use crate::propamms::caliber_prop::CaliberPropPool;
use crate::core::error::AMMError;
use crate::dispatch::factory::Factory;
use crate::amms::fluid_dex::get_liquidity_layer;
use crate::amms::{
    aerodrome_slipstream::ICustomFeeModule, algebra_integral::IDynamicFeeManager, balancer_v2,
    balancer_v3, ekubo,
};
use crate::state_space::hooks::HookHandle;
use crate::state_space::hooks::HookRegistry;
use crate::state_space::hooks::SnapshotConfig;
use crate::state_space::hooks::StateHook;

use alloy::consensus::BlockHeader;
use alloy::eips::BlockId;
use alloy::network::Network;

use alloy::primitives::{keccak256, Address, Bloom, BloomInput, FixedBytes, B256, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::{eth::Log, Filter, FilterSet};
use alloy::sol;
use alloy::sol_types::SolEvent;

use error::StateSpaceError;
use filters::AMMFilter;
use filters::PoolFilter;
use futures::stream::FuturesUnordered;
use futures::{Stream, StreamExt};
use maintenance::{PendingSyncAction, PendingSyncQueue, PendingSyncReason};
pub use propamm_reconcile::PropAmmReconcileConfig;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Debug;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use std::{future::Future, marker::PhantomData, sync::Arc};
use titan_stream::TitanPammStreamConfig;
use tokio::sync::{Mutex, Notify, RwLock};

use crate::propamms::caliber_prop::{decode_caliber_swap_log, CaliberSwapEvent, CALIBER_SWAP_EVENT};
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};
use xlayer_flashblocks::{CaliberTxEvent, ElfomoTxEvent};

#[derive(Clone, Debug, Default)]
pub enum RealtimeSyncSource {
    #[default]
    Auto,
    // Legacy compatibility knob: non-Base realtime path now follows
    // newHeads + per-block get_logs pull mode.
    WsLogs,
    /// Legacy config name kept for backward compatibility.
    ///
    /// Historically this selected the old Base raw flashblocks parser.
    /// After the upstream Base Flashblocks raw payload format changed,
    /// Base realtime syncing was migrated to `pendingLogs` subscriptions.
    ///
    /// The enum variant name is preserved so downstream users do not need
    /// to immediately change configuration, but it now resolves to the
    /// Base `pendingLogs` implementation internally.
    BaseFlashblocksRaw,
    /// Xlayer flashblocks 流式同步（OP Stack 乐观架构）。
    ///
    /// 与 Base flashblocks 的区别:
    /// - 消息格式不同（完整区块头 vs 精简结构）
    /// - 纯 JSON 传输（无需 Brotli）
    /// - receipt 无 transactionIndex，用累计计数器推导
    XlayerFlashblocksRaw,
    ArbitrumSequencerFeed,
    /// BSC 主网实时同步：标准 `eth_subscribe("logs")` push 订阅 + canonical 对账兜底。
    ///
    /// BSC 无 flashblocks 端点（0.45s 原生块的 PoSA L1），也没有 sequencer feed。
    /// 实时通道用标准 geth `logs` 订阅推送已打包块日志；漏推由断线重连的
    /// getLogs 补拉 + drift 状态级对账兜底（Base 同款体系）。
    /// 要求 `StateSpaceBuilder::with_realtime_ws_endpoints(...)` 提供支持
    /// `eth_subscribe("logs")` 的 WSS 端点。
    BscMainnetLogsPush,
    /// Robinhood 主网实时同步：标准 `eth_subscribe("logs")` push 订阅。
    ///
    /// Robinhood 无 flashblocks 端点，历史上实时同步与 Arbitrum 共用
    /// `ArbitrumSequencerFeed`（官方 sequencer feed 块信号 + 逐块 getLogs）。
    /// 生产实测第三方 RPC 的 `eth_subscribe("logs")` 推送比 newHeads+getLogs
    /// 更早可用，且省去 RPC 可读性落后 feed ~1 块的反复重试；因此 Robinhood
    /// 切到标准 logs 订阅。与 `BscMainnetLogsPush`（裸 WS + realtime_ws_endpoints）
    /// 不同，本路径直接复用传入的 alloy Provider（`subscribe_logs`），
    /// 不需要 `StateSpaceBuilder::with_realtime_ws_endpoints(...)`。
    RobinhoodLogsPush,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolRefreshAction {
    AsyncUpdate,
    Resync,
}

#[derive(Clone, Copy, Debug)]
pub struct RealtimeUpdateMeta {
    pub seq: u64,
    pub block_number: u64,
    pub received_at: Instant,
    pub flashblock_index: Option<u64>,
}

#[derive(Clone)]
pub struct StateSpaceManager<N, P> {
    pub state: Arc<RwLock<StateSpace>>,
    pub block_filter: Filter,
    pub provider: P,
    realtime_ws_endpoints: Option<Vec<String>>,
    pub realtime_head: Arc<AtomicU64>,
    pub canonical_head: Arc<AtomicU64>,
    update_seq: Arc<AtomicU64>,
    pending_sync_queue: Arc<Mutex<PendingSyncQueue>>,
    pending_sync_notify: Arc<Notify>,
    applied_log_dedup: Arc<Mutex<AppliedLogDedupCache>>,
    background_started: Arc<std::sync::atomic::AtomicBool>,
    pending_sync_worker_interval: Duration,
    drift_probe_interval: Duration,
    maintenance_interval: Option<Duration>,
    realtime_source: RealtimeSyncSource,
    titan_stream_config: Option<TitanPammStreamConfig>,
    propamm_reconcile_config: Option<PropAmmReconcileConfig>,
    hooks: HookRegistry<Vec<Address>>,
    phantom: PhantomData<N>,
}

const LOG_ADDRESS_CHUNK_SIZE: usize = 200;
const BASE_CHAIN_ID: u64 = 8453;
const BSC_MAINNET_CHAIN_ID: u64 = 56;
const ARBITRUM_CHAIN_ID: u64 = 42161;
const ETHEREUM_MAINNET_CHAIN_ID: u64 = 1;
const XLAYER_CHAIN_ID: u64 = 196;
const ROBINHOOD_CHAIN_ID: u64 = 4663;
/// Arc **testnet** chainId。
///
/// Arc（Circle 自研 L1：Reth 执行层 + Malachite BFT 共识，EVM Osaka 基线）
/// 出块 ~0.5s、**进块即终局、无 reorg**、无 flashblock/preconfirmation 通道，
/// 且节点层禁止 pending 可见性（`newPendingTransactionFilter` /
/// `eth_subscribe("newPendingTransactions")` 均返回 `-32001`），`eth_subscribe`
/// 仅支持 `newHeads` 与 `logs` ⇒ 落 `NewHeadsPull`（块边界 = apply 边界）。
///
/// 新链只需补进 [`is_arc_chain`]，realtime source 与 backfill window 两处分支都不需要改动。
///
/// 验证状态（2026-09-13，testnet 实测）：
/// - 块时 0.515s（200 块跨度）；公共 WSS 可 `eth_subscribe("newHeads")` 持续推块；
/// - 区块头 `logsBloom` 存在且非零 ⇒ 本库的 bloom 预筛有效（不会静默不拉日志）；
/// - EIP-7708 系统 emitter 真的在发：6 块内 105 条 18 位 `Transfer`，占全网日志 ~30%；
/// - ERC-20 USDC 视图（6 位）在 `0x3600000000000000000000000000000000000000`；
/// - **主网未上线**：公共注册表条目 `rpc`/`explorers` 均为空；testnet 上也还没有
///   目标协议的池子部署，所以"真实探针"验收（head 持续推进 / 断流 60s 补回）暂缓，
///   待有池子数据再补 `examples/arc_new_heads_probe.rs`。当前只在单测层面固化语义。
const ARC_TESTNET_CHAIN_ID: u64 = 5042002;

/// Arc **mainnet** chainId。
///
/// 来源：`ethereum-lists/chains` 的 `_data/chains/eip155-5042.json`
/// （`shortName: arc-mainnet`、native USDC 18 位、`infoURL: https://arc.network`）。
/// 该条目 `rpc`/`explorers` 为空 ⇒ chainId 已分配、主网尚未上线；上线后需回归
/// 确认实际 RPC 行为（限流档位、archive 计费边界）与合约地址。
const ARC_MAINNET_CHAIN_ID: u64 = 5042;

/// Arc 链判定（testnet + mainnet）。
fn is_arc_chain(chain_id: u64) -> bool {
    matches!(chain_id, ARC_TESTNET_CHAIN_ID | ARC_MAINNET_CHAIN_ID)
}

/// Arc EIP-7708 系统 emitter：每条**原生** USDC 移动由它额外发一条 **18 位**
/// `Transfer` 日志，其 topic0 与 ERC-20 USDC 的 **6 位** `Transfer` 完全相同
/// （即 `crate::core::fot::ERC20_TRANSFER_SIG`）。
///
/// 本库今天的安全性建立在两个前提上：
/// 1. 没有任何 chunk 含本地址（靠 `build_query_chunks` 的地址白名单 + 断言）；
/// 2. chunk 地址集恒非空（靠 [`LogQueryChunk::new`] 断言 + `collect_logs_for_chunks`
///    的跳过守卫）。
///
/// 因为全局 topic union 里已经有 `Transfer`（`fermi_prop::sync_events`），
/// 前提 2 一旦失效就会退化成**全链 USDC 支付日志扫描**——Arc 上每 0.5s 一个块，
/// 延迟与数据量都不可接受（且公共 RPC 批量 300 请求即 `-32005`）。
///
/// ⚠️ **反向盲区**：监控合约的**原生** USDC 收付只由本地址发日志、合约自身不发事件
/// ⇒ 对日志管线完全不可见（不是被过滤，而是不存在以该合约为 `address` 的日志）。
/// 若将来接入靠 `Transfer` 日志推储备/金库余额的协议（Fermi vault 式记账），必须
/// ① 显式把本地址加进该 chunk，② 按 **18 位**口径单独处理，**绝不能混入 6 位池子
/// 数学**（差 10^12），并同步放宽 `build_query_chunks` 里的排除断言。
const ARC_SYSTEM_EMITTER: Address =
    alloy::primitives::address!("fffffffffffffffffffffffffffffffffffffffe");
/// Xlayer Flashblocks WebSocket 端点。
///
/// 端点说明（由用户调研确认）:
/// - wss://ws.xlayer.tech/flashblocks    新加坡 (AWS CloudFront)，默认值
/// - wss://xlayerws.okx.com/flashblocks  加拿大 (Cloudflare CDN)
///
/// 两个端点服务 Local 不完全一致，建议根据部署地理位置就近选择。
/// 可通过环境变量 XLAYER_FLASHBLOCKS_WS 覆盖默认值。
///
/// 测试网:
/// - wss://testws.xlayer.tech/flashblocks
/// - wss://xlayertestws.okx.com/flashblocks
const XLAYER_FLASHBLOCKS_RAW_WS_URL: &str = "wss://ws.xlayer.tech/flashblocks";
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_RECONNECT_DELAY: Duration = Duration::from_secs(2);
const APPLIED_LOG_DEDUP_CAPACITY: usize = 300_000;

/// XLayer flashblock content_hash 去重集合的 LRU 容量。
///
/// 每个 block 匹配 ~5 条 log，1,000 覆盖 ~200 blocks ≈ 3.3 分钟，
/// 远大于实际重复投递的延迟（实测 ~1 秒）。
const CONTENT_HASH_DEDUP_CAPACITY: usize = 1_000;
const DEFAULT_PENDING_SYNC_WORKER_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_DRIFT_PROBE_INTERVAL: Duration = Duration::from_secs(120);
/// 实时交易驱动下 caliber 周期对账默认间隔（断流/储备变动/漏更新的兜底延迟上界）。
///
/// 断流期间报价滞后上界由此间隔决定：30s 兼顾 RPC 限流（`eth_getStorageAt`
/// 批量刷新）与陈旧报价窗口；正常时 flashblocks 实时交易流保证新鲜度，
/// 对账仅作低频兜底。后续应改为配置化独立 HTTP RPC 端点后恢复更细粒度。
const DEFAULT_CALIBER_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
/// ElfomoFi 周期对账默认间隔（45s，用户指定）。
///
/// Elfomo 的 vault 余额只能靠 `ElfomoTrade` 增量累积，一旦事件流漏帧就需要一次
/// 链上绝对值来 rebase（`快照(S) + Σ_{>S}`）。实时主通道是 flashblocks raw-tx
/// （价格种子）+ Router `ElfomoTrade`（金库增量），本任务只作低频纠错兜底：
/// 45s 兼顾 RPC 限流与漂移窗口上界；显式 `with_elfomo_sync_interval` 优先。
const DEFAULT_ELFOMO_RECONCILE_INTERVAL: Duration = Duration::from_secs(45);
/// Metric propAMM 专属 provider/oracle 对账默认间隔（30s）。
///
/// 只刷新事件/Titan 覆盖不到的 provider 侧动态状态（oracle 读数、priceGuard、
/// source pointer / paused、provider 参数），不负责池 slot0/bins。30s 是 Titan
/// 断流时本地 staleness 兜底与 RPC 负载的折中；显式
/// `with_metric_reconcile_interval` 可覆盖。
const DEFAULT_METRIC_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogSource {
    RealtimeFlashblock,
    XlayerFlashblock,
    ArbitrumFeedPull,
    NewHeadsPull,
    BscLogsPush,
    LogsPush,
    Maintenance,
}

fn next_realtime_update_seq(update_seq: &Arc<AtomicU64>) -> u64 {
    update_seq.fetch_add(1, Ordering::Relaxed).saturating_add(1)
}

fn build_realtime_update_meta(
    update_seq: &Arc<AtomicU64>,
    block_number: u64,
    received_at: Instant,
    flashblock_index: Option<u64>,
) -> RealtimeUpdateMeta {
    RealtimeUpdateMeta {
        seq: next_realtime_update_seq(update_seq),
        block_number,
        received_at,
        flashblock_index,
    }
}

fn log_realtime_update_applied(meta: RealtimeUpdateMeta, affected_pools: usize, log_count: usize) {
    info!(
        seq = meta.seq,
        block = meta.block_number,
        affected_pools,
        log_count,
        ms_recv_to_apply = meta.received_at.elapsed().as_millis(),
        "realtime_update_applied"
    );
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ApplyLogsTiming {
    pub sort_ms: u128,
    pub dedup_ms: u128,
    pub sync_ms: u128,
    pub hooks_ms: u128,
    pub total_ms: u128,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum AppliedLogPosition {
    // Stable block-global log index used by canonical get_logs and providers
    // whose realtime subscriptions expose canonical logIndex semantics.
    LogIndex(u64),
    // Stable event fingerprint used across canonical backfill and realtime
    // flashblock/pendingLogs sources.
    ContentHash(B256),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct AppliedLogKey {
    tx_hash: Option<alloy::primitives::B256>,
    block_number: Option<u64>,
    position: AppliedLogPosition,
    address: Address,
    topic0: Option<FixedBytes<32>>,
}

pub(super) fn build_log_content_hash(log: &Log) -> B256 {
    let mut bytes = Vec::with_capacity(32 * (log.topics().len() + 2) + log.data().data.len());
    bytes.extend_from_slice(log.address().as_slice());

    match log.transaction_hash {
        Some(tx_hash) => {
            bytes.push(1);
            bytes.extend_from_slice(tx_hash.as_slice());
        }
        None => bytes.push(0),
    }

    bytes.extend_from_slice(&log.block_number.unwrap_or_default().to_be_bytes());
    bytes.extend_from_slice(&(log.topics().len() as u64).to_be_bytes());
    for topic in log.topics() {
        bytes.extend_from_slice(topic.as_slice());
    }
    bytes.extend_from_slice(log.data().data.as_ref());
    keccak256(bytes)
}

pub(super) fn build_applied_log_key(log: &Log) -> AppliedLogKey {
    let position = if let Some(log_index) = log.log_index {
        AppliedLogPosition::LogIndex(log_index)
    } else {
        AppliedLogPosition::ContentHash(build_log_content_hash(log))
    };

    AppliedLogKey {
        tx_hash: log.transaction_hash,
        block_number: log.block_number,
        position,
        address: log.address(),
        topic0: log.topics().first().copied(),
    }
}

fn build_applied_log_content_key(log: &Log) -> AppliedLogKey {
    AppliedLogKey {
        tx_hash: log.transaction_hash,
        block_number: log.block_number,
        position: AppliedLogPosition::ContentHash(build_log_content_hash(log)),
        address: log.address(),
        topic0: log.topics().first().copied(),
    }
}

#[derive(Default)]
struct AppliedLogDedupCache {
    seen: HashSet<AppliedLogKey>,
    order: VecDeque<AppliedLogKey>,
    cross_source_content_seen: HashSet<AppliedLogKey>,
    cross_source_content_order: VecDeque<AppliedLogKey>,
    /// XLayer flashblock 专用：基于日志内容哈希 (keccak256) 的重叠计数。
    ///
    /// ## 为什么需要这个计数表
    ///
    /// XLayer flashblock logs 使用本地合成的 receipt-local `log_index`，
    /// canonical `get_logs` 使用 block-global `log_index`。同一条链上事件
    /// 如果先从 XLayer raw stream 处理，稍后又从 canonical overlap/backfill
    /// 处理，稳定位置 key 无法直接命中。
    ///
    /// 这个计数表使用 `build_log_content_hash()` 计算的哈希值做 key。
    /// 该哈希包含了：`address + tx_hash + block_number + topics[] + data`，
    /// 唯一标识一个事件，**不依赖 log_index**。
    /// 用计数而不是集合，是为了避免误杀同一交易内 payload 完全相同的
    /// 多条合法日志。
    ///
    /// 与 `cross_source_content_seen` 的区别：
    /// - `cross_source_content_seen` 用于 canonical -> flashblock 的跨源去重
    /// - `content_hash_seen` 用于 flashblock -> canonical 的跨源去重
    content_hash_seen: HashMap<B256, usize>,
    content_hash_order: VecDeque<B256>,
}

impl AppliedLogDedupCache {
    fn remember(&mut self, key: AppliedLogKey) {
        if self.seen.insert(key.clone()) {
            self.order.push_back(key);
        }
        while self.order.len() > APPLIED_LOG_DEDUP_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
    }

    fn remember_cross_source_content(&mut self, key: AppliedLogKey) {
        if self.cross_source_content_seen.insert(key.clone()) {
            self.cross_source_content_order.push_back(key);
        }
        while self.cross_source_content_order.len() > APPLIED_LOG_DEDUP_CAPACITY {
            if let Some(old) = self.cross_source_content_order.pop_front() {
                self.cross_source_content_seen.remove(&old);
            }
        }
    }

    /// 记录 content_hash 到 XLayer 专属重叠计数表。
    /// 容量 1,000（~3.3 分钟窗口），远大于实际重复投递的秒级延迟。
    fn remember_content_hash(&mut self, hash: B256) {
        *self.content_hash_seen.entry(hash).or_insert(0) += 1;
        self.content_hash_order.push_back(hash);
        while self.content_hash_order.len() > CONTENT_HASH_DEDUP_CAPACITY {
            if let Some(old) = self.content_hash_order.pop_front() {
                Self::decrement_content_hash_count(&mut self.content_hash_seen, &old);
            }
        }
    }

    fn consume_content_hash(&mut self, hash: &B256) -> bool {
        if !Self::decrement_content_hash_count(&mut self.content_hash_seen, hash) {
            return false;
        }
        if let Some(pos) = self
            .content_hash_order
            .iter()
            .position(|queued| queued == hash)
        {
            self.content_hash_order.remove(pos);
        }
        true
    }

    fn decrement_content_hash_count(counts: &mut HashMap<B256, usize>, hash: &B256) -> bool {
        let Some(count) = counts.get_mut(hash) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            counts.remove(hash);
        }
        true
    }

    fn insert_log_if_new(&mut self, log: &Log, source: LogSource) -> bool {
        let primary = build_applied_log_key(log);
        let content = build_applied_log_content_key(log);

        if matches!(source, LogSource::XlayerFlashblock) {
            // XLayer flashblock logs synthesize receipt-local log_index values,
            // while canonical get_logs returns block-global log_index values.
            // Use only non-XLayer content aliases to suppress overlap with
            // initial backfill; keep XLayer's receipt-local primary key so two
            // legitimate identical-payload logs in one tx are not collapsed.
            if self.cross_source_content_seen.contains(&content) {
                return false;
            }
            if self.seen.contains(&primary) {
                return false;
            }
            let content_hash = build_log_content_hash(log);
            self.remember(primary);
            self.remember_content_hash(content_hash);
            return true;
        }

        // For canonical/provider logs, prefer the stable positional key so two
        // legitimate same-payload events in one transaction are not collapsed.
        if self.seen.contains(&primary) {
            return false;
        }
        // XLayer flashblock logs use synthesized receipt-local log_index values.
        // A later canonical/getLogs overlap for the same event will carry the
        // block-global log_index, so the positional key above cannot match it.
        if self.consume_content_hash(&build_log_content_hash(log)) {
            self.remember(primary);
            return false;
        }
        self.remember(primary);
        // Also record the content alias so a later XLayer overlap can match it.
        self.remember_cross_source_content(content);
        true
    }
}

sol! {
    #[derive(Debug)]
    #[sol(rpc)]
    interface ICLFactoryReader {
        function swapFeeModule() external view returns (address);
    }
}

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    interface IPancakeV3StateProbe {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint32 feeProtocol,
            bool unlocked
        );
        function liquidity() external view returns (uint128);
    }
}

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    interface IV3StateProbe {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
        function liquidity() external view returns (uint128);
    }
}

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    interface ISlipstreamStateProbe {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            bool unlocked
        );
        function liquidity() external view returns (uint128);
        function fee() external view returns (uint24);
    }
}

// FoT BuySell swapBack 自持余额启动快照用 balanceOf probe
// （owner = token 合约自身；仅 sync() 初始化时调用一次）。
sol! {
    #[derive(Debug)]
    #[sol(rpc)]
    interface IERC20BalanceOfProbe {
        function balanceOf(address account) external view returns (uint256);
    }
}

#[derive(Clone, Debug)]
enum QueryMode {
    TopicFiltered(Vec<FixedBytes<32>>),
    AddressOnly,
}

#[derive(Clone, Debug)]
struct LogQueryChunk {
    addresses: Vec<Address>,
    mode: QueryMode,
}

impl LogQueryChunk {
    /// 构造 chunk。`addresses` 必须非空（见 [`Self::is_address_scoped`]）。
    fn new(addresses: Vec<Address>, mode: QueryMode) -> Self {
        debug_assert!(
            !addresses.is_empty(),
            "LogQueryChunk requires a non-empty address set: alloy serializes an empty address \
             list as `address: []`, which nodes treat as *no* address constraint -> full-chain \
             getLogs (on Arc that is every EIP-7708 native-USDC Transfer log in the block)"
        );
        Self { addresses, mode }
    }

    /// 地址约束是否生效。
    ///
    /// alloy 的 `Filter::address(vec![])` 序列化成空数组，节点侧语义是**无约束**
    /// （match-all），不是"匹配零个地址" ⇒ 空地址集 = 全链扫描，必须当硬错误。
    /// Arc 上尤其致命：块内充满 EIP-7708 系统 emitter 的 USDC `Transfer` 日志，
    /// 而全局 topic union 里本来就有 `Transfer`（`fermi_prop::sync_events`）。
    fn is_address_scoped(&self) -> bool {
        !self.addresses.is_empty()
    }

    fn ranged_filter(&self, from_block: u64, to_block: u64) -> Filter {
        debug_assert!(
            self.is_address_scoped(),
            "refusing to build an unconstrained (full-chain) log filter"
        );
        let mut filter = Filter::new()
            .address(self.addresses.clone())
            .from_block(from_block)
            .to_block(to_block);

        if let QueryMode::TopicFiltered(topics) = &self.mode {
            if !topics.is_empty() {
                filter = filter.event_signature(topics.clone());
            }
        }

        filter
    }
}

/// 将查询块序列化为 `eth_subscribe("logs"|"pendingLogs")` 的 filter JSON。
///
/// Base `pendingLogs` 与 BSC `logs` 订阅共用同一 filter 结构
/// （`address` + `topics[0]` OR 列表），保证 push 订阅与 canonical
/// getLogs 路径的覆盖完全一致。
pub(super) fn chunk_to_subscription_filter(chunk: &LogQueryChunk) -> Value {
    let addresses: Vec<String> = chunk
        .addresses
        .iter()
        .map(|addr| format!("{addr:?}"))
        .collect();

    match &chunk.mode {
        QueryMode::TopicFiltered(topics) => {
            let topic0: Vec<String> = topics.iter().map(|topic| format!("{topic:?}")).collect();
            json!({
                "address": addresses,
                "topics": [topic0],
            })
        }
        QueryMode::AddressOnly => {
            json!({
                "address": addresses,
            })
        }
    }
}

/// push 订阅本地预去重：多个 chunk 订阅可合法重叠（共享基础设施合约），
/// 重连后节点也可能重复投递；在进入全局 `AppliedLogDedupCache` 前先过滤。
#[derive(Default)]
pub(super) struct PendingLogDedupCache {
    seen: HashSet<AppliedLogKey>,
    order: VecDeque<AppliedLogKey>,
}

impl PendingLogDedupCache {
    pub(super) fn insert_if_new(&mut self, key: AppliedLogKey) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        self.seen.insert(key.clone());
        self.order.push_back(key);
        while self.order.len() > 300_000 {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }
}

#[derive(Clone, Copy, Debug)]
enum SelectedRealtimeSource {
    NewHeadsPull,
    BasePendingLogs,
    BscLogsPush,
    XlayerFlashblocksPull,
    ArbitrumFeedPull,
    LogsPush,
}

impl<N, P> StateSpaceManager<N, P> {
    /// Request internal pending-sync refreshes for specific pools.
    ///
    /// This only enqueues tasks into the internal pending queue; execution still
    /// follows canonical-head gating, in-flight dedup, retry/backoff, and workers.
    pub async fn request_pool_refreshes<I>(&self, addresses: I, action: PoolRefreshAction) -> usize
    where
        I: IntoIterator<Item = Address>,
        P: Provider<N> + Clone,
        N: Network,
    {
        let required_block = self.canonical_head.load(Ordering::Relaxed);
        let (pending_action, reason) = match action {
            PoolRefreshAction::AsyncUpdate => (
                PendingSyncAction::AsyncUpdate,
                PendingSyncReason::AsyncUpdate,
            ),
            PoolRefreshAction::Resync => (PendingSyncAction::Resync, PendingSyncReason::Resync),
        };

        let unique: HashSet<Address> = addresses.into_iter().collect();
        if unique.is_empty() {
            return 0;
        }

        {
            let mut queue = self.pending_sync_queue.lock().await;
            for address in &unique {
                queue.enqueue(*address, pending_action, required_block, reason);
            }
        }
        self.pending_sync_notify.notify_one();

        unique.len()
    }

    /// Registers a hook to be called on every state change.
    pub async fn register_hook(&self, hook: StateHook<Vec<Address>>) -> HookHandle<Vec<Address>> {
        self.hooks.register(hook).await
    }

    async fn ensure_background_tasks(
        &self,
        _query_chunks: Vec<LogQueryChunk>,
        chain_id: u64,
        selected: SelectedRealtimeSource,
    ) -> Result<(), StateSpaceError>
    where
        P: Provider<N> + Clone + 'static,
        N: Network + 'static,
    {
        if self
            .background_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(());
        }

        if (chain_id == BASE_CHAIN_ID
            && matches!(selected, SelectedRealtimeSource::BasePendingLogs))
            || (chain_id == XLAYER_CHAIN_ID
                && matches!(selected, SelectedRealtimeSource::XlayerFlashblocksPull))
            || (chain_id == BSC_MAINNET_CHAIN_ID
                && matches!(selected, SelectedRealtimeSource::BscLogsPush))
            || (chain_id == ROBINHOOD_CHAIN_ID
                && matches!(selected, SelectedRealtimeSource::LogsPush))
        {
            let provider = self.provider.clone();
            let state = self.state.clone();
            let notify = self.pending_sync_notify.clone();
            let canonical_head = self.canonical_head.clone();
            tokio::spawn(async move {
                Self::run_canonical_head_tracker(provider, state, notify, canonical_head).await;
            });
        }

        let provider = self.provider.clone();
        let state = self.state.clone();
        let queue = self.pending_sync_queue.clone();
        let notify = self.pending_sync_notify.clone();
        let canonical_head = self.canonical_head.clone();
        let pending_interval = self.pending_sync_worker_interval;
        tokio::spawn(async move {
            Self::run_pending_sync_worker(
                provider,
                state,
                queue,
                notify,
                canonical_head,
                pending_interval,
            )
            .await;
        });

        let provider = self.provider.clone();
        let state = self.state.clone();
        let queue = self.pending_sync_queue.clone();
        let canonical_head = self.canonical_head.clone();
        let drift_interval = self.drift_probe_interval.max(Duration::from_secs(1));
        tokio::spawn(async move {
            Self::run_silent_drift_probe_task(
                provider,
                state,
                queue,
                canonical_head,
                drift_interval,
            )
            .await;
        });

        if let Some(interval) = self.maintenance_interval {
            let provider = self.provider.clone();
            let state = self.state.clone();
            let queue = self.pending_sync_queue.clone();
            let canonical_head = self.canonical_head.clone();
            tokio::spawn(async move {
                Self::run_maintenance_coverage_scheduler(
                    provider,
                    state,
                    queue,
                    canonical_head,
                    interval,
                )
                .await;
            });
        }

        // Titan pAMM 流消费（M4）：Ethereum 主网且启用时挂载。
        // 启用判定：
        // - 显式 `with_titan_pamm_stream(Some(config))` → 强制启用（用户给定参数）；
        // - 默认 None → 自动检测：state 中存在需要 Titan 实时流的 PropAMM 池
        //   （Fermi 等，见 `titan_consumer::pool_requires_titan_stream`）时，
        //   以 `TitanPammStreamConfig::default()`（eu 区域）自动启用；
        // 与 realtime 日志路径解耦：独立 slot 守卫/重连/校准，快照经
        // `apply_titan_snapshot` 应用到 Fermi pools 后触发 hooks 通知。
        let has_titan_pamm = {
            let state = self.state.read().await;
            state
                .state
                .values()
                .any(|amm| titan_consumer::pool_requires_titan_stream(amm.as_ref()))
        };
        let titan_config = match self.titan_stream_config.clone() {
            Some(config) => Some(config),
            None if has_titan_pamm => {
                info!(
                    target: "state_space::titan_consumer",
                    "detected PropAMM pools requiring Titan stream, auto-enabling with default config"
                );
                Some(TitanPammStreamConfig::default())
            }
            None => None,
        };
        if chain_id == ETHEREUM_MAINNET_CHAIN_ID {
            let reconcile_config = self.propamm_reconcile_config.clone().unwrap_or_else(|| {
                let mut config = PropAmmReconcileConfig::default();
                // Preserve the historical TitanPammStreamConfig knob as
                // Fermi's reconcile interval when no explicit PropAMM
                // policy was supplied.
                if let Some(titan) = &titan_config {
                    config.set_interval(
                        crate::dispatch::amm::Variant::FermiPropPool,
                        titan.reconcile_interval,
                    );
                }
                config
            });
            if has_titan_pamm || self.propamm_reconcile_config.is_some() {
                let state = self.state.clone();
                let hooks = self.hooks.clone();
                let provider = self.provider.clone();
                info!(
                    target: "state_space::propamm_reconcile",
                    fermi_s = reconcile_config
                        .interval_for(crate::dispatch::amm::Variant::FermiPropPool)
                        .as_secs(),
                    stelaxis_s = reconcile_config
                        .interval_for(crate::dispatch::amm::Variant::StelaxisPropPool)
                        .as_secs(),
                    kipseli_s = reconcile_config
                        .interval_for(crate::dispatch::amm::Variant::KipseliPropPool)
                        .as_secs(),
                    tempest_s = reconcile_config
                        .interval_for(crate::dispatch::amm::Variant::TempestPropPool)
                        .as_secs(),
                    "shared PropAMM reconcile enabled"
                );
                tokio::spawn(async move {
                    propamm_reconcile::run_propamm_reconcile_task::<N, P>(
                        reconcile_config,
                        state,
                        provider,
                        hooks,
                    )
                    .await;
                });
            }
            if let Some(titan_config) = titan_config {
                let state = self.state.clone();
                let hooks = self.hooks.clone();
                let provider = self.provider.clone();
                info!(
                    target: "state_space::titan_consumer",
                    ws = %titan_config.ws_url,
                    rpc = %titan_config.rpc_url,
                    "Titan pAMM stream consumer enabled"
                );
                tokio::spawn(async move {
                    titan_consumer::run_titan_pamm_stream_task::<N, P>(
                        titan_config,
                        state,
                        hooks,
                        provider,
                    )
                    .await;
                });
            }
        }

        Ok(())
    }

    /// Subscribes to AMM state changes through a configurable realtime source:
    /// - Base: `pendingLogs` on a Flashblocks-aware WebSocket endpoint by default.
    /// - BSC: standard `logs` subscription on an explicit WSS endpoint (push).
    /// - Other chains: newHeads + logsBloom prefilter + per-block get_logs.
    ///
    /// For Base, the `pendingLogs` path deliberately reuses `build_query_chunks()`,
    /// so all special AMM address/event coverage stays aligned with the canonical
    /// log-pull path instead of introducing a second subscription rule set.
    ///
    /// Note: Base `pendingLogs` also requires explicit realtime WebSocket
    /// endpoints via `StateSpaceBuilder::with_realtime_ws_endpoints(...)`.
    /// These endpoints must support Base flashblock-related subscription
    /// methods, specifically `eth_subscribe` with `pendingLogs`.
    pub async fn subscribe(
        &self,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<Vec<Address>, StateSpaceError>> + Send>>,
        StateSpaceError,
    >
    where
        P: Provider<N> + Clone + 'static,
        N: Network,
    {
        let stream = self.subscribe_with_meta().await?;
        Ok(Box::pin(
            stream.map(|item| item.map(|(_, addresses)| addresses)),
        ))
    }

    /// Subscribes to AMM state changes and includes lightweight realtime metadata
    /// for latency attribution in downstream consumers.
    pub async fn subscribe_with_meta(
        &self,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<Item = Result<(RealtimeUpdateMeta, Vec<Address>), StateSpaceError>>
                    + Send,
            >,
        >,
        StateSpaceError,
    >
    where
        P: Provider<N> + Clone + 'static,
        N: Network,
    {
        self.build_realtime_stream().await
    }

    /// 自动启动完备的 realtime 状态同步（内部消费流），**不产出 affected pools 通知**。
    ///
    /// 用于"只维护状态、不触发下游检测"的场景（如 core 的 pending-only 模式）：
    /// 状态应用在流内部完成（含按链实时源 + `pending_sync_worker` /
    /// `silent_drift_probe` 等后台任务，见 `ensure_background_tasks`），
    /// 本方法只负责消费流，affected pools 仅用于日志，不转发下游。
    ///
    /// 流自带重连 loop，任务长期运行；返回 `JoinHandle` 供调用方监控
    /// （与外部消费路径的 `subscribe_with_meta` 互斥：二选一启动，不可同时消费）。
    /// 幂等：重复调用安全（`ensure_background_tasks` 内部 AtomicBool；流构造无副作用）。
    pub async fn spawn_realtime_state_sync(
        &self,
    ) -> Result<tokio::task::JoinHandle<()>, StateSpaceError>
    where
        P: Provider<N> + Clone + 'static,
        N: Network,
    {
        let stream = self.build_realtime_stream().await?;
        Ok(tokio::spawn(async move {
            let mut stream = stream;
            while let Some(item) = stream.next().await {
                match item {
                    Ok((meta, addrs)) => {
                        // 状态应用已在流内部完成；affected pools 仅用于日志，不转发下游
                        debug!(
                            seq = meta.seq,
                            block = meta.block_number,
                            affected = addrs.len(),
                            "realtime state sync (no downstream notification)"
                        );
                    }
                    Err(e) => {
                        debug!(error = ?e, "realtime state sync stream item error");
                    }
                }
            }
            warn!("realtime state sync stream ended");
        }))
    }

    /// 构造 realtime 状态流（不消费）：按链 resolve source + ensure_background_tasks
    /// + match 分发四种 subscribe_*_stream。
    ///
    /// `subscribe_with_meta`（外部消费，产出 affected pools 通知）与
    /// `spawn_realtime_state_sync`（内部消费，只维护状态）共用同一构造路径，
    /// 保证两种模式下实时同步覆盖与后台任务完全一致。
    async fn build_realtime_stream(
        &self,
    ) -> Result<
        Pin<
            Box<
                dyn Stream<Item = Result<(RealtimeUpdateMeta, Vec<Address>), StateSpaceError>>
                    + Send,
            >,
        >,
        StateSpaceError,
    >
    where
        P: Provider<N> + Clone + 'static,
        N: Network,
    {
        let provider = self.provider.clone();
        let realtime_head = self.realtime_head.clone();
        let canonical_head = self.canonical_head.clone();
        let state = self.state.clone();
        let hooks = self.hooks.clone();
        let update_seq = self.update_seq.clone();
        let pending_sync_queue = self.pending_sync_queue.clone();
        let pending_sync_notify = self.pending_sync_notify.clone();
        let applied_log_dedup = self.applied_log_dedup.clone();
        let realtime_source = self.realtime_source.clone();

        let chain_id = { state.read().await.chain_id };
        let query_chunks = Self::build_query_chunks(&provider, &state, chain_id).await?;
        let selected = Self::resolve_realtime_source(chain_id, &realtime_source);
        let push_ws_candidates = if matches!(selected, SelectedRealtimeSource::BasePendingLogs)
            || matches!(selected, SelectedRealtimeSource::BscLogsPush)
        {
            Some(self.realtime_ws_endpoints.clone().ok_or_else(|| {
                StateSpaceError::from(AMMError::Msg(
                    "push realtime source (Base pendingLogs / BSC logs) requires explicit websocket endpoints that support `eth_subscribe` (`pendingLogs` / `logs`). Use StateSpaceBuilder::with_realtime_ws_endpoints(vec![\"wss://...\".into(), ...]).".to_string(),
                ))
            })?)
        } else {
            None
        };
        self.ensure_background_tasks(query_chunks.clone(), chain_id, selected)
            .await?;

        match selected {
            SelectedRealtimeSource::NewHeadsPull => {
                info!(
                    "Starting newHeads + logsBloom + getLogs sync (chain_id={}, {} query chunks)",
                    chain_id,
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_new_heads_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    chain_id,
                )))
            }
            SelectedRealtimeSource::BasePendingLogs => {
                let ws_candidates = push_ws_candidates
                    .expect("BasePendingLogs selected must prevalidate ws endpoints");
                info!(
                    "Starting Base pendingLogs sync (chain_id={}, {} query chunks)",
                    chain_id,
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_base_pending_logs_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    ws_candidates,
                    chain_id,
                )))
            }
            SelectedRealtimeSource::BscLogsPush => {
                let ws_candidates =
                    push_ws_candidates.expect("BscLogsPush selected must prevalidate ws endpoints");
                info!(
                    "Starting BSC logs push sync (chain_id={}, {} query chunks)",
                    chain_id,
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_bsc_logs_push_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    ws_candidates,
                    chain_id,
                )))
            }
            SelectedRealtimeSource::LogsPush => {
                info!(
                    "Starting logs push sync (chain_id={}, {} query chunks, provider pubsub)",
                    chain_id,
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_logs_push_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    chain_id,
                )))
            }
            SelectedRealtimeSource::XlayerFlashblocksPull => {
                info!(
                    "Starting Xlayer flashblocks sync (chain_id={}, ws_url={}, {} query chunks)",
                    chain_id,
                    XLAYER_FLASHBLOCKS_RAW_WS_URL,
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_xlayer_flashblocks_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    chain_id,
                )))
            }
            SelectedRealtimeSource::ArbitrumFeedPull => {
                info!(
                    "Starting Nitro feed + getLogs sync (chain_id={}, ws_url={}, {} query chunks)",
                    chain_id,
                    arbitrum_feed::feed_ws_url(chain_id),
                    query_chunks.len()
                );
                Ok(Box::pin(Self::subscribe_arbitrum_feed_stream(
                    provider,
                    state,
                    hooks,
                    update_seq,
                    realtime_head,
                    canonical_head,
                    pending_sync_queue,
                    pending_sync_notify,
                    applied_log_dedup,
                    query_chunks,
                    chain_id,
                )))
            }
        }
    }

    fn resolve_realtime_source(
        chain_id: u64,
        source: &RealtimeSyncSource,
    ) -> SelectedRealtimeSource {
        match source {
            RealtimeSyncSource::Auto => {
                if chain_id == BASE_CHAIN_ID {
                    SelectedRealtimeSource::BasePendingLogs
                } else if chain_id == XLAYER_CHAIN_ID {
                    SelectedRealtimeSource::XlayerFlashblocksPull
                } else if chain_id == ARBITRUM_CHAIN_ID {
                    SelectedRealtimeSource::ArbitrumFeedPull
                } else if chain_id == ROBINHOOD_CHAIN_ID {
                    // Robinhood：标准 logs 订阅推送（provider pubsub），每块
                    // 聚合 settle 后原子应用；canonical 由 newHeads tracker
                    // 推进（与 Base/BSC push 链一致，不依赖官方 feed）。
                    SelectedRealtimeSource::LogsPush
                } else if chain_id == BSC_MAINNET_CHAIN_ID {
                    // BSC 实时同步与 Ethereum 主网一致走 NewHeadsPull：
                    // newHeads + 整块 get_logs 按块边界应用，避免 logs-push
                    // 同块多批推送产生的中间态幻影机会（P1 已砸/P2 未砸）。
                    SelectedRealtimeSource::NewHeadsPull
                } else {
                    // Arc（Circle L1）同样落这里：0.5s 块 + 进块即终局无 reorg +
                    // 无 pending/flashblock 通道（节点层禁止），"块边界 = apply 边界"
                    // 与 Arc 完全对齐，flashblock 类乐观视图没有收益。
                    //
                    // 注意 `ensure_background_tasks` 的 canonical tracker gate **不覆盖**
                    // NewHeadsPull，这是正确行为：NewHeadsPull 自身即 canonical 源
                    // （apply 时推进 canonical_head）并内联做 gap backfill，不要把它加进 gate。
                    SelectedRealtimeSource::NewHeadsPull
                }
            }
            RealtimeSyncSource::WsLogs => SelectedRealtimeSource::NewHeadsPull,
            // Backward-compatible mapping: keep the old public config knob, but
            // route it to the new Base `pendingLogs` implementation.
            RealtimeSyncSource::BaseFlashblocksRaw => SelectedRealtimeSource::BasePendingLogs,
            RealtimeSyncSource::XlayerFlashblocksRaw => {
                SelectedRealtimeSource::XlayerFlashblocksPull
            }
            RealtimeSyncSource::ArbitrumSequencerFeed => SelectedRealtimeSource::ArbitrumFeedPull,
            RealtimeSyncSource::BscMainnetLogsPush => SelectedRealtimeSource::BscLogsPush,
            RealtimeSyncSource::RobinhoodLogsPush => SelectedRealtimeSource::LogsPush,
        }
    }

    async fn initial_backfill_results(
        provider: &P,
        state: &Arc<RwLock<StateSpace>>,
        hooks: &HookRegistry<Vec<Address>>,
        chunks: &[LogQueryChunk],
        realtime_head: &Arc<AtomicU64>,
        canonical_head: &Arc<AtomicU64>,
        pending_sync_queue: &Arc<Mutex<PendingSyncQueue>>,
        pending_sync_notify: &Arc<Notify>,
        applied_log_dedup: &Arc<Mutex<AppliedLogDedupCache>>,
        source: LogSource,
        chain_id: u64,
    ) -> Result<Vec<(u64, Vec<Address>)>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let current_synced = realtime_head.load(Ordering::Relaxed);
        if current_synced == 0 {
            return Ok(vec![]);
        }

        let chain_head = provider.get_block_number().await?;
        if chain_head <= current_synced {
            return Ok(vec![]);
        }

        Self::backfill_range(
            provider,
            state,
            hooks,
            chunks,
            current_synced + 1,
            chain_head,
            realtime_head,
            canonical_head,
            pending_sync_queue,
            pending_sync_notify,
            applied_log_dedup,
            source,
            chain_id,
        )
        .await
    }

    #[allow(dead_code)]
    async fn execute_batch_tasks<F, Fut>(
        state: &Arc<RwLock<StateSpace>>,
        amms: Vec<AMM>,
        provider: P,
        log_target: &str,
        task: F,
    ) -> Vec<Address>
    where
        F: Fn(AMM, P) -> Fut,
        Fut: Future<Output = Result<AMM, AMMError>> + Send,
        P: Provider<N> + Clone,
        N: Network,
    {
        if amms.is_empty() {
            return Vec::new();
        }

        let mut futures = FuturesUnordered::new();
        for amm in amms {
            let provider = provider.clone();
            let addr = amm.address();
            let future = task(amm, provider);
            futures.push(async move { (addr, future.await) });
        }

        let mut affected = Vec::new();
        while let Some((addr, res)) = futures.next().await {
            match res {
                Ok(new_amm) => {
                    state.write().await.insert_amm(new_amm);
                    affected.push(addr);
                }
                Err(e) => {
                    error!(target: "state_space::sync", ?addr, task = log_target, "Task failed: {}", e);
                }
            }
        }
        affected
    }

    async fn apply_logs_for_block(
        provider: &P,
        state: &Arc<RwLock<StateSpace>>,
        hooks: &HookRegistry<Vec<Address>>,
        block_num: u64,
        logs: Vec<Log>,
        realtime_head: &Arc<AtomicU64>,
        canonical_head: &Arc<AtomicU64>,
        pending_sync_queue: &Arc<Mutex<PendingSyncQueue>>,
        pending_sync_notify: &Arc<Notify>,
        applied_log_dedup: &Arc<Mutex<AppliedLogDedupCache>>,
        source: LogSource,
    ) -> Result<Vec<Address>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let (affected, _) = Self::apply_logs_for_block_timed(
            provider,
            state,
            hooks,
            block_num,
            logs,
            realtime_head,
            canonical_head,
            pending_sync_queue,
            pending_sync_notify,
            applied_log_dedup,
            source,
        )
        .await?;
        Ok(affected)
    }

    async fn apply_logs_for_block_timed(
        provider: &P,
        state: &Arc<RwLock<StateSpace>>,
        hooks: &HookRegistry<Vec<Address>>,
        block_num: u64,
        mut logs: Vec<Log>,
        realtime_head: &Arc<AtomicU64>,
        canonical_head: &Arc<AtomicU64>,
        pending_sync_queue: &Arc<Mutex<PendingSyncQueue>>,
        pending_sync_notify: &Arc<Notify>,
        applied_log_dedup: &Arc<Mutex<AppliedLogDedupCache>>,
        source: LogSource,
    ) -> Result<(Vec<Address>, ApplyLogsTiming), StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let t_apply_start = Instant::now();
        let mut prev = realtime_head.load(Ordering::Relaxed);
        while block_num > prev
            && realtime_head
                .compare_exchange(prev, block_num, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            prev = realtime_head.load(Ordering::Relaxed);
        }

        // Canonical progress is event-driven from sources that process canonical block logs directly.
        if matches!(
            source,
            LogSource::NewHeadsPull | LogSource::ArbitrumFeedPull
        ) {
            Self::store_monotonic_head(canonical_head, block_num);
            let guard = state.read().await;
            Self::store_monotonic_head(&guard.canonical_head, block_num);
        }

        if logs.is_empty() {
            return Ok((vec![], ApplyLogsTiming::default()));
        }

        // 事件本身不携带区块时间；Slipstream 的 observation write / TWAP
        // 动态费依赖 `log.block_timestamp`。部分 RPC/WS 不返回
        // `blockTimestamp`，此时在应用日志前按块头补齐一次（每块最多一次 RPC，
        // 且仅当至少一条日志缺失时才触发）。不要静默跳过时间相关的状态更新。
        if logs.iter().any(|log| log.block_timestamp.is_none()) {
            // Use eth_getBlockByNumber via raw_request so this stays generic over
            // the network's BlockResponse/Header types. Only the timestamp field
            // is needed (hex string).
            let header: Result<Value, _> = provider
                .raw_request(
                    "eth_getBlockByNumber".into(),
                    (alloy::eips::BlockNumberOrTag::Number(block_num), false),
                )
                .await;
            match header {
                Ok(header) => {
                    let timestamp = header
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
                    if let Some(timestamp) = timestamp {
                        for log in &mut logs {
                            if log.block_timestamp.is_none() {
                                log.block_timestamp = Some(timestamp);
                            }
                        }
                    } else {
                        warn!(
                            block = block_num,
                            "block header missing timestamp; time-dependent updates may be skipped"
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        block = block_num,
                        error = %e,
                        "failed to fetch block header for log timestamp enrichment"
                    );
                }
            }
        }

        let t_sort_start = Instant::now();
        logs.sort_by_key(|log| {
            (
                log.block_number.unwrap_or_default(),
                log.transaction_index.unwrap_or_default(),
                log.log_index.unwrap_or_default(),
            )
        });
        let sort_ms = t_sort_start.elapsed().as_millis();

        let t_dedup_start = Instant::now();
        logs = {
            let mut dedup = applied_log_dedup.lock().await;
            let mut kept = Vec::with_capacity(logs.len());

            for log in logs {
                if dedup.insert_log_if_new(&log, source) {
                    kept.push(log);
                }
            }

            kept
        };
        let dedup_ms = t_dedup_start.elapsed().as_millis();

        // FoT BuySell swapBack 自持余额事件驱动同步：
        // 从日志流中提取监控 token 的 ERC20 Transfer 事件，驱动累加器
        // （to==token → +=v 税收入；from==token → =0 swapBack dump 归零；
        // 水位 (block, txIndex, logIndex) 三元组防重放，同块多事件全部
        // 按序应用——块粒度水位会误丢同块第二条事件，67617009 取证修复）。
        // 过滤与提取统一走 fot 公开 API（与验证/回放脚本同源，避免手动
        // 复制逻辑漂移）。随后从 logs 移除——这些日志不属于任何池子 sync
        // 事件，避免污染 state.sync 的未知地址静默跳过路径。
        let mut fot_logs: Vec<alloy::rpc::types::Log> = Vec::new();
        logs.retain(|l| {
            if crate::core::fot::is_swap_back_transfer_log(l) {
                fot_logs.push(l.clone());
                false
            } else {
                true
            }
        });
        for l in &fot_logs {
            crate::core::fot::apply_swap_back_transfer_log(l, block_num);
        }

        // Caliber swap 事件断流回补（XLayer）：get_logs/backfill 拉回的
        // caliber swap 日志地址是合约地址而非池子地址，通用 sync() 路由
        // 会静默丢弃；在此显式提取并应用。仅对非实时来源生效：backfill/
        // canonical get_logs（NewHeadsPull）天然只含已确认交易日志；实时
        // XlayerFlashblock 路径的 caliber swap 已由预提取循环以 receipt
        // status==0x1 过滤处理，此处再提取会把 status!=0x1（回滚/未确认）
        // 日志当已确认应用，产生幻影消费（P0）。
        // 日志已在上方 applied_log_dedup 占位，跨路径不会重放。
        let mut caliber_swap_affected: Vec<Address> = Vec::new();
        if !matches!(source, LogSource::XlayerFlashblock) && !logs.is_empty() {
            let caliber_contracts: HashSet<Address> = {
                let guard = state.read().await;
                guard
                    .state
                    .values()
                    .filter_map(|amm| match amm.as_ref() {
                        AMM::CaliberPropPool(p) => Some(p.contract_address),
                        _ => None,
                    })
                    .collect()
            };
            if !caliber_contracts.is_empty() {
                let (caliber_swap_logs, other_logs): (Vec<Log>, Vec<Log>) =
                    logs.into_iter().partition(|l| {
                        caliber_contracts.contains(&l.inner.address)
                            && l.inner.data.topics().first() == Some(&CALIBER_SWAP_EVENT)
                    });
                logs = other_logs;
                let swaps: Vec<CaliberSwapEvent> = caliber_swap_logs
                    .iter()
                    .filter_map(|l| {
                        let topics = l.inner.data.topics();
                        let mut ev = decode_caliber_swap_log(topics, l.inner.data.data.as_ref())?;
                        ev.contract = l.inner.address;
                        ev.tx_index = l.transaction_index.unwrap_or_default();
                        Some(ev)
                    })
                    .collect();
                if !swaps.is_empty() {
                    match Self::apply_caliber_swaps_for_block(
                        state,
                        block_num,
                        swaps,
                        realtime_head,
                    )
                    .await
                    {
                        Ok(affected_swaps) => caliber_swap_affected.extend(affected_swaps),
                        Err(e) => {
                            error!(
                                "Caliber swap backfill apply failed at block {}: {}",
                                block_num, e
                            );
                        }
                    }
                }
            }
        }

        if logs.is_empty() {
            return Ok((
                caliber_swap_affected,
                ApplyLogsTiming {
                    sort_ms,
                    dedup_ms,
                    total_ms: t_apply_start.elapsed().as_millis(),
                    ..ApplyLogsTiming::default()
                },
            ));
        }

        let t_sync_start = Instant::now();
        let (mut affected, needs_resync, needs_async_update) = state.write().await.sync(&logs)?;
        affected.extend(caliber_swap_affected);
        let sync_ms = t_sync_start.elapsed().as_millis();

        if !needs_resync.is_empty() || !needs_async_update.is_empty() {
            let mut queue = pending_sync_queue.lock().await;
            for address in &needs_resync {
                queue.enqueue(
                    *address,
                    PendingSyncAction::Resync,
                    block_num,
                    PendingSyncReason::Resync,
                );
            }
            for address in &needs_async_update {
                queue.enqueue(
                    *address,
                    PendingSyncAction::AsyncUpdate,
                    block_num,
                    PendingSyncReason::AsyncUpdate,
                );
            }
            drop(queue);
            pending_sync_notify.notify_one();
        }

        let t_hooks_start = Instant::now();
        if !affected.is_empty() {
            hooks.notify(&affected).await;
        }
        let hooks_ms = t_hooks_start.elapsed().as_millis();

        Ok((
            affected,
            ApplyLogsTiming {
                sort_ms,
                dedup_ms,
                sync_ms,
                hooks_ms,
                total_ms: t_apply_start.elapsed().as_millis(),
            },
        ))
    }

    /// 应用 Xlayer flashblocks 提取的 caliber 报价更新事件。
    ///
    /// caliber 更新交易不 emit 任何事件，只能从原始交易 calldata 提取；
    /// 本函数与 `apply_logs_for_block_timed` 同锁同序（同一 RwLock、
    /// 同一 realtime_head 推进语义）：
    /// - 提取侧已按 receipt status 过滤回滚/未确认交易（仅成功更新到达本函数）；
    /// - 块内按 `tx_index` 排序（EVM 语义：后者覆盖前者）；
    /// - `pairId + 合约地址 → virtual_address` 路由，命中本地池子后
    ///   `apply_batch_update` 增量刷新 field0/field1/deadline；
    /// - pairId 不在本地 / 块号落后于池子已同步块 → 静默跳过（对账兜底）。
    async fn apply_caliber_updates_for_block(
        state: &Arc<RwLock<StateSpace>>,
        block_num: u64,
        updates: Vec<CaliberTxEvent>,
        realtime_head: &Arc<AtomicU64>,
    ) -> Result<Vec<Address>, StateSpaceError> {
        // 与 apply_logs_for_block_timed 相同的 head 推进语义
        let mut prev = realtime_head.load(Ordering::Relaxed);
        while block_num > prev
            && realtime_head
                .compare_exchange(prev, block_num, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            prev = realtime_head.load(Ordering::Relaxed);
        }

        if updates.is_empty() {
            return Ok(vec![]);
        }

        let mut guard = state.write().await;
        Ok(guard.apply_caliber_updates(&updates, block_num))
    }

    /// 应用 Xlayer flashblocks 提取的 caliber swap 事件（日志驱动实时消费同步）。
    ///
    /// 与 `apply_caliber_updates_for_block` 同锁同序（同一 RwLock、同一
    /// realtime_head 推进语义）：
    /// - 提取侧已按 `receipt.status == 0x1` 过滤回滚/未确认交易；
    /// - 块内按 `tx_index` 排序（EVM 语义：后者覆盖前者）；
    /// - `pairId + 合约地址 → virtual_address` 路由，命中本地池子后
    ///   `apply_chain_swap` 增量更新储备 + pos（ladder 消费）；
    /// - pairId 不在本地 / 块号落后于池子已同步块 → 静默跳过（对账兜底）。
    async fn apply_caliber_swaps_for_block(
        state: &Arc<RwLock<StateSpace>>,
        block_num: u64,
        swaps: Vec<CaliberSwapEvent>,
        realtime_head: &Arc<AtomicU64>,
    ) -> Result<Vec<Address>, StateSpaceError> {
        let mut prev = realtime_head.load(Ordering::Relaxed);
        while block_num > prev
            && realtime_head
                .compare_exchange(prev, block_num, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            prev = realtime_head.load(Ordering::Relaxed);
        }

        if swaps.is_empty() {
            return Ok(vec![]);
        }

        let mut guard = state.write().await;
        Ok(guard.apply_caliber_swaps(&swaps, block_num))
    }

    /// 应用 Xlayer flashblocks 提取的 ElfomoFi `updatePrices` 原始交易
    /// （本地直算通道，零 RPC）。
    ///
    /// 与 `apply_caliber_updates_for_block` 同锁同序（同一 RwLock、同一
    /// realtime_head 推进语义）：
    /// - 提取侧已按 receipt status 过滤回滚/未确认交易（仅成功更新到达本函数）；
    /// - calldata 携带价格种子，`apply_price_seed` 按本地金库余额重算 orderbook；
    /// - 同块 ElfomoTrade 日志先于本步应用（金库已递减），更新用递减后的余额
    ///   重算，最终态与链上逐笔顺序一致（重算是 (seed, vault) 的纯函数）。
    async fn apply_elfomo_updates_for_block(
        state: &Arc<RwLock<StateSpace>>,
        block_num: u64,
        updates: Vec<ElfomoTxEvent>,
        realtime_head: &Arc<AtomicU64>,
    ) -> Result<Vec<Address>, StateSpaceError> {
        let mut prev = realtime_head.load(Ordering::Relaxed);
        while block_num > prev
            && realtime_head
                .compare_exchange(prev, block_num, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            prev = realtime_head.load(Ordering::Relaxed);
        }

        if updates.is_empty() {
            return Ok(vec![]);
        }

        let mut guard = state.write().await;
        Ok(guard.apply_elfomo_updates(&updates, block_num))
    }

    async fn collect_logs_for_chunks(
        provider: &P,
        chunks: &[LogQueryChunk],
        from_block: u64,
        to_block: u64,
        bloom: Option<&Bloom>,
    ) -> Result<Vec<Log>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let mut all_logs = Vec::new();

        for chunk in chunks {
            // 空地址集会退化成无约束查询（全链 getLogs）；宁可跳过也不发出去。
            if !chunk.is_address_scoped() {
                warn!(
                    "Skipping log query chunk with empty address set: refusing to issue an \
                     unconstrained (full-chain) getLogs"
                );
                continue;
            }

            if let Some(block_bloom) = bloom {
                if !Self::bloom_maybe_has_relevant_logs(block_bloom, chunk) {
                    continue;
                }
            }

            let filter = chunk.ranged_filter(from_block, to_block);
            let logs = provider
                .get_logs(&filter)
                .await
                .map_err(StateSpaceError::from)?;
            all_logs.extend(logs);
        }

        Ok(all_logs)
    }

    /// BSC NewHeadsPull 实时路径专用：整块单查 + 本地过滤（仅 chain_id == 56）。
    ///
    /// 生产实测（us-east-1，两批 532 块，Chainstack WS，`--full-block` 探针）：
    ///   整块单查  med ~14ms / p90 ~26ms / max ~240ms
    ///   并发 chunk med ~14ms / p90 ~107ms / max ~370ms
    ///   串行 chunk med ~78ms / p90 ~330ms
    /// 整块单查尾部延迟显著更优、只发 1 个请求，无 chunk 表维护/并发挂起风险。
    /// 仅 BSC 实时单块路径使用；backfill 长区间仍走 chunked（需要 address
    /// 过滤控制数据量），其他链实时路径不变。
    async fn collect_logs_for_block_bsc_full(
        provider: &P,
        chunks: &[LogQueryChunk],
        block_num: u64,
        bloom: Option<&Bloom>,
    ) -> Result<Vec<Log>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        // 全局 bloom 预筛：与 chunked 路径「是否会查询任何 chunk」等价，
        // 0 命中块直接跳过，避免无谓拉取整块日志。
        if let Some(block_bloom) = bloom {
            let any_relevant = chunks
                .iter()
                .any(|chunk| Self::bloom_maybe_has_relevant_logs(block_bloom, chunk));
            if !any_relevant {
                return Ok(vec![]);
            }
        }

        let filter = Filter::new().from_block(block_num).to_block(block_num);
        let logs = provider
            .get_logs(&filter)
            .await
            .map_err(StateSpaceError::from)?;

        Ok(Self::filter_logs_for_chunks(logs, chunks))
    }

    /// 本地过滤：语义与 chunked 服务端过滤完全一致。
    ///
    /// - `TopicFiltered` chunk：地址命中且 topic0 ∈ 全局 topic 联合
    /// - `AddressOnly` chunk：仅地址命中（任意 topic，如 FoT swapBack /
    ///   Ekubo Log0 / Caliber）
    ///
    /// 与 `ranged_filter`/`chunk_to_subscription_filter` 覆盖相同，保证整块
    /// 单查送入 apply 的日志集合与原 chunked 路径一致——避免池子地址收到
    /// 非 sync 事件日志进入 `amm.sync` 触发误 resync。
    fn filter_logs_for_chunks(logs: Vec<Log>, chunks: &[LogQueryChunk]) -> Vec<Log> {
        let mut topic_addresses = HashSet::new();
        let mut topics = HashSet::new();
        let mut address_only = HashSet::new();
        for chunk in chunks {
            match &chunk.mode {
                QueryMode::TopicFiltered(t) => {
                    topic_addresses.extend(chunk.addresses.iter().copied());
                    topics.extend(t.iter().copied());
                }
                QueryMode::AddressOnly => {
                    address_only.extend(chunk.addresses.iter().copied());
                }
            }
        }

        logs.into_iter()
            .filter(|log| {
                let addr = log.address();
                address_only.contains(&addr)
                    || (topic_addresses.contains(&addr)
                        && log.topics().first().map_or(false, |t| topics.contains(t)))
            })
            .collect()
    }

    async fn backfill_range(
        provider: &P,
        state: &Arc<RwLock<StateSpace>>,
        hooks: &HookRegistry<Vec<Address>>,
        chunks: &[LogQueryChunk],
        from_block: u64,
        to_block: u64,
        realtime_head: &Arc<AtomicU64>,
        canonical_head: &Arc<AtomicU64>,
        pending_sync_queue: &Arc<Mutex<PendingSyncQueue>>,
        pending_sync_notify: &Arc<Notify>,
        applied_log_dedup: &Arc<Mutex<AppliedLogDedupCache>>,
        source: LogSource,
        chain_id: u64,
    ) -> Result<Vec<(u64, Vec<Address>)>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        if from_block > to_block {
            return Ok(vec![]);
        }

        let mut results = Vec::new();
        let mut start = from_block;
        let window = Self::backfill_window_size(chain_id);

        while start <= to_block {
            let mut end = (start + window - 1).min(to_block);

            loop {
                let logs_res =
                    Self::collect_logs_for_chunks(provider, chunks, start, end, None).await;

                match logs_res {
                    Ok(mut logs) => {
                        logs.sort_by_key(|log| {
                            (
                                log.block_number.unwrap_or_default(),
                                log.transaction_index.unwrap_or_default(),
                                log.log_index.unwrap_or_default(),
                            )
                        });

                        let mut by_block: HashMap<u64, Vec<Log>> = HashMap::new();
                        for log in logs {
                            if let Some(bn) = log.block_number {
                                by_block.entry(bn).or_default().push(log);
                            }
                        }

                        for block_num in start..=end {
                            let block_logs = by_block.remove(&block_num).unwrap_or_default();
                            let affected = Self::apply_logs_for_block(
                                provider,
                                state,
                                hooks,
                                block_num,
                                block_logs,
                                realtime_head,
                                canonical_head,
                                pending_sync_queue,
                                pending_sync_notify,
                                applied_log_dedup,
                                source,
                            )
                            .await?;

                            if !affected.is_empty() {
                                results.push((block_num, affected));
                            }
                        }

                        start = end + 1;
                        break;
                    }
                    Err(e) => {
                        if start == end {
                            return Err(e);
                        }

                        end = start + ((end - start) / 2);
                        warn!(
                            "Backfill window {}..{} failed, shrinking window",
                            start, end
                        );
                    }
                }
            }
        }

        Ok(results)
    }

    async fn build_query_chunks(
        provider: &P,
        state: &Arc<RwLock<StateSpace>>,
        chain_id: u64,
    ) -> Result<Vec<LogQueryChunk>, StateSpaceError>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let guard = state.read().await;

        // This function is the canonical place where realtime log coverage is built.
        // Base `pendingLogs`, generic get_logs backfill/pull, and other log-driven
        // flows all reuse these chunks so we do not drift across protocols.
        let mut topic_addresses = HashSet::new();
        let mut address_only_addresses = HashSet::new();
        let mut topic_signatures: HashSet<FixedBytes<32>> = HashSet::new();
        let mut has_slipstream_pool = false;

        for amm in guard.state.values() {
            let sync_events = amm.sync_events();
            let has_events = !sync_events.is_empty();

            if has_events {
                for event in sync_events {
                    topic_signatures.insert(event);
                }
            }

            match amm.as_ref() {
                AMM::UniswapV4Pool(p) => {
                    if has_events {
                        topic_addresses.insert(p.manager_address);
                    }
                }
                AMM::PancakeInfinityPool(p) => {
                    if has_events {
                        topic_addresses.insert(p.manager_address);
                    }
                }
                AMM::FluidDexPool(p) => {
                    if has_events {
                        topic_addresses.insert(p.address);
                    }
                    if let Some(addr) = get_liquidity_layer(chain_id) {
                        topic_addresses.insert(addr);
                    }
                }
                AMM::BalancerV2Pool(p) => {
                    if has_events {
                        if let Some(vault) = balancer_v2::get_vault_address(chain_id) {
                            topic_addresses.insert(vault);
                        } else {
                            topic_addresses.insert(p.vault_address);
                        }
                    }
                }
                AMM::BalancerV3Pool(p) => {
                    if has_events {
                        if let Some(vault) = balancer_v3::get_vault_address(chain_id) {
                            topic_addresses.insert(vault);
                        } else {
                            topic_addresses.insert(p.vault_address);
                        }
                    }
                }
                AMM::EkuboPool(_) => {
                    if let Some(core) = ekubo::get_core_address(chain_id) {
                        address_only_addresses.insert(core);
                    }
                }
                AMM::AerodromeSlipstreamPool(_) => {
                    has_slipstream_pool = true;
                    if has_events {
                        topic_addresses.insert(amm.address());
                    }
                }
                AMM::AlgebraIntegralPool(p) => {
                    if has_events {
                        topic_addresses.insert(amm.address());
                        // FeeConfiguration is emitted by the plugin contract.
                        if !p.plugin.is_zero() {
                            topic_addresses.insert(p.plugin);
                        }
                    }
                }
                AMM::BinaryFiPropPool(p) => {
                    if has_events {
                        topic_addresses.insert(p.pool_address);
                        topic_addresses.insert(p.engine_address);
                    }
                }
                AMM::CaliberPropPool(p) => {
                    // Caliber 无 sync_events（batchUpdateParameters 0 日志），
                    // 但 Swap 事件是断流 gap catch-up 唯一可回补的消费同步来源。
                    // 把合约地址 + CALIBER_SWAP_EVENT 注册进 query chunks，
                    // 让 get_logs/backfill 能拉回 caliber swap 日志；
                    // 实时提取层（xlayer_flashblocks）先占用 dedup 键，
                    // apply_logs_for_block_timed 内显式提取应用，不会重复处理。
                    topic_addresses.insert(p.contract_address);
                    topic_signatures.insert(CALIBER_SWAP_EVENT);
                }
                AMM::MetadexBasicPool(p) => {
                    if has_events {
                        topic_addresses.insert(p.address);
                        if !p.factory.is_zero() {
                            topic_addresses.insert(p.factory);
                        }
                        if !p.fee_module.is_zero() {
                            topic_addresses.insert(p.fee_module);
                        }
                        if !p.mev_tax_module.is_zero() {
                            topic_addresses.insert(p.mev_tax_module);
                        }
                    }
                }
                AMM::MetadexSlipstreamV3Pool(p) => {
                    if has_events {
                        topic_addresses.insert(p.inner.address);
                        if !p.factory.is_zero() {
                            topic_addresses.insert(p.factory);
                        }
                        if !p.swap_hook.is_zero() {
                            topic_addresses.insert(p.swap_hook);
                        }
                        if !p.default_swap_hook.is_zero() {
                            topic_addresses.insert(p.default_swap_hook);
                        }
                        if !p.pool_swap_hook.is_zero() {
                            topic_addresses.insert(p.pool_swap_hook);
                        }
                        if !p.mev_tax_module.is_zero() {
                            topic_addresses.insert(p.mev_tax_module);
                        }
                    }
                }
                AMM::ElfomoFiPropPool(p) => {
                    // **只注册 Router**：唯一的日志状态源是 `ElfomoTrade`
                    // （金库余额增量）。Pool `updatePrices` 空事件零信息量、且与
                    // raw-tx calldata 里的价格种子同源，已从 `sync_events` 剔除，
                    // 不能再把 pool_address 注册进来（否则 get_logs 回填/直连订阅
                    // 又会把那条无意义的事件拉回来，历史上的 `SkippedStale`
                    // 刷屏即源于此）。价格种子走 flashblocks raw-tx 通道。
                    if has_events {
                        topic_addresses.insert(p.router_address);
                    }
                }
                AMM::StelaxisPropPool(p) => {
                    // Swapped 事件由 venue 本身 emit（不是虚拟子池地址）。
                    if has_events {
                        topic_addresses.insert(p.venue);
                    }
                }
                AMM::TaurusFiPropPool(p) => {
                    // Swapped 由 venue emit；vault 余额用 ERC20 Transfer 账本
                    // （token 合约 emit），所以 venue 与两个 token 都要订阅。
                    if has_events {
                        topic_addresses.insert(p.venue);
                        topic_addresses.insert(p.token_base);
                        topic_addresses.insert(p.token_quote);
                    }
                }
                AMM::TempestPropPool(p) => {
                    if has_events {
                        topic_addresses.insert(p.venue);
                    }
                }
                AMM::KipseliPropPool(p) => {
                    // quoteWrapper 的 swap 事件只推进 same-block used（覆盖全部
                    // swap 入口）；vault 余额以 ERC20 Transfer（token 合约）为
                    // 权威账本（含非 swap 直接转账），所以 token 地址也要注册。
                    // adjuster 负责 badPenalty/curve 动态参数。
                    if has_events {
                        topic_addresses.insert(p.quote_wrapper);
                        topic_addresses.insert(p.adjuster);
                        topic_addresses.insert(p.token0);
                        topic_addresses.insert(p.token1);
                    }
                }
                AMM::BopAmmPropPool(p) => {
                    // MakerFill/Paused/Unpaused are emitted by BopAmm (venue);
                    // StateSpace keys are virtual pair addresses, so the venue
                    // itself must be in the topic query set.
                    if has_events {
                        topic_addresses.insert(p.venue);
                    }
                }
                AMM::JoltPropPool(p) => {
                    // Jolt vault balances are ERC20 balances; Transfer logs are
                    // emitted by the token contracts, not by the venue.
                    if has_events {
                        topic_addresses.insert(p.token0);
                        topic_addresses.insert(p.token1);
                    }
                }
                AMM::FermiPropPool(p) => {
                    // Fermi 的 lane 来自 Titan，但 vault 余额由 ERC20
                    // Transfer 账本维护（token 合约 emit）、同块 last-trade 由
                    // Router Swapped 维护、active 由 Oracle PairActiveSet 维护。
                    // 这些 emitter 都不是 StateSpace key（key 是虚拟子池地址），
                    // 只加 sync_events 不够，地址必须进 query chunk。
                    if has_events {
                        topic_addresses.insert(p.router_address);
                        topic_addresses.insert(p.oracle_address);
                        topic_addresses.insert(p.token_a);
                        topic_addresses.insert(p.token_b);
                    }
                }
                AMM::GoliathPropPool(p) => {
                    // Swapped 由 GoliathAMM router emit；StateSpace key 是虚拟子池地址。
                    if has_events {
                        topic_addresses.insert(p.goliath_address);
                    }
                }
                _ => {
                    if has_events {
                        topic_addresses.insert(amm.address());
                    }
                }
            }
        }

        drop(guard);

        if has_slipstream_pool && chain_id == BASE_CHAIN_ID {
            // Collect all Slipstream pool addresses for dynamic FeeModule resolution
            let slipstream_addrs: Vec<Address> = {
                let guard = state.read().await;
                guard
                    .state
                    .values()
                    .filter_map(|amm| match amm.as_ref() {
                        AMM::AerodromeSlipstreamPool(p) => Some(p.address),
                        _ => None,
                    })
                    .collect()
            };
            let fee_modules =
                Self::resolve_slipstream_fee_modules(&slipstream_addrs, provider).await;
            for fm in &fee_modules {
                topic_addresses.insert(*fm);
            }
            if !fee_modules.is_empty() {
                topic_signatures.insert(ICustomFeeModule::CustomFeeSet::SIGNATURE_HASH);
            }
        }

        let mut chunks = Vec::new();

        if !topic_addresses.is_empty() && !topic_signatures.is_empty() {
            let mut topic_addresses: Vec<Address> = topic_addresses.into_iter().collect();
            topic_addresses.sort();

            let mut topic_signatures: Vec<FixedBytes<32>> = topic_signatures.into_iter().collect();
            topic_signatures.sort();

            // Note: topic signatures are unioned across all pools/protocols.
            // This may subscribe somewhat wider than strictly necessary, but it
            // avoids false negatives when different AMM types route through
            // shared manager/vault/plugin contracts.
            for addresses in topic_addresses.chunks(LOG_ADDRESS_CHUNK_SIZE) {
                chunks.push(LogQueryChunk::new(
                    addresses.to_vec(),
                    QueryMode::TopicFiltered(topic_signatures.clone()),
                ));
            }
        }

        if !address_only_addresses.is_empty() {
            let mut address_only_addresses: Vec<Address> =
                address_only_addresses.into_iter().collect();
            address_only_addresses.sort();

            for addresses in address_only_addresses.chunks(LOG_ADDRESS_CHUNK_SIZE) {
                chunks.push(LogQueryChunk::new(
                    addresses.to_vec(),
                    QueryMode::AddressOnly,
                ));
            }
        }

        // FoT BuySell swapBack 监控 token（self-hold balance 事件驱动同步）：
        // 独立 chunk 订阅 token 合约全部日志（AddressOnly，避免把 ERC20 Transfer
        // 签名污染全局 topic union）。RTX 等 token 合约只 emit Transfer，量小，
        // 对实时流/backfill 开销可忽略；不进 chunks 会被 Xlayer flashblocks
        // matcher 预筛丢弃（xlayer_flashblocks.rs），必须在此显式注册。
        let swapback_tokens = crate::core::fot::swap_back_monitored_tokens();
        if !swapback_tokens.is_empty() {
            let mut swapback_tokens = swapback_tokens;
            swapback_tokens.sort();
            for addresses in swapback_tokens.chunks(LOG_ADDRESS_CHUNK_SIZE) {
                chunks.push(LogQueryChunk::new(
                    addresses.to_vec(),
                    QueryMode::AddressOnly,
                ));
            }
        }

        // EIP-7708 前置条件固化：Arc 的系统 emitter 绝不能成为任何 chunk 的查询地址
        // （它发的 18 位 Transfer 与 ERC-20 6 位视图共用 topic0，混入即 10^12 口径错误）。
        // 若将来确有协议需要原生 USDC 记账，见 `ARC_SYSTEM_EMITTER` 的说明再放宽这里。
        debug_assert!(
            chunks
                .iter()
                .all(|chunk| !chunk.addresses.contains(&ARC_SYSTEM_EMITTER)),
            "EIP-7708 system emitter must never be a log query address"
        );

        Ok(chunks)
    }

    /// Resolve all unique FeeModule addresses from loaded Slipstream pools.
    /// Each pool may have a different factory, so we collect all unique factory → FeeModule mappings.
    async fn resolve_slipstream_fee_modules(pool_addrs: &[Address], provider: &P) -> Vec<Address>
    where
        P: Provider<N> + Clone,
        N: Network,
    {
        let mut fee_modules = std::collections::HashSet::new();
        let mut factory_cache: std::collections::HashMap<Address, Address> =
            std::collections::HashMap::new();

        use crate::amms::aerodrome_slipstream::ICLPool;
        for &pool_addr in pool_addrs {
            let factory_addr = match ICLPool::new(pool_addr, provider.clone())
                .factory()
                .call()
                .await
            {
                Ok(addr) if addr != Address::ZERO => addr,
                _ => continue,
            };
            let fm_addr = if let Some(&cached) = factory_cache.get(&factory_addr) {
                cached
            } else {
                let fm = ICLFactoryReader::new(factory_addr, provider.clone())
                    .swapFeeModule()
                    .call()
                    .await
                    .unwrap_or(Address::ZERO);
                factory_cache.insert(factory_addr, fm);
                fm
            };
            if fm_addr != Address::ZERO {
                fee_modules.insert(fm_addr);
            }
        }
        fee_modules.into_iter().collect()
    }

    fn bloom_maybe_has_relevant_logs(bloom: &Bloom, chunk: &LogQueryChunk) -> bool {
        let address_hit = chunk
            .addresses
            .iter()
            .any(|addr| bloom.contains_input(BloomInput::Raw(addr.as_slice())));

        if !address_hit {
            return false;
        }

        match &chunk.mode {
            QueryMode::AddressOnly => true,
            QueryMode::TopicFiltered(topics) => topics
                .iter()
                .any(|topic| bloom.contains_input(BloomInput::Raw(topic.as_slice()))),
        }
    }

    fn backfill_window_size(chain_id: u64) -> u64 {
        match chain_id {
            ARBITRUM_CHAIN_ID => 200,
            BASE_CHAIN_ID => 100,
            BSC_MAINNET_CHAIN_ID => 300,
            XLAYER_CHAIN_ID => 100,
            // 实测 Chainstack WS 区间 get_logs 一次 100~5000 块均 ~150ms：
            // 单次请求固定成本主导，窗口越大摊销越低，落后追赶越快。
            ROBINHOOD_CHAIN_ID => 1000,
            // Arc ~0.5s 块：默认 50 块只有 25 秒历史，重连补拉窗口过小；
            // 1000 块 ≈ 8 分钟。摊销理由同 Robinhood——单次请求固定成本主导，
            // 窗口越大单块成本越低（注意 Chainstack 类"落后 tip 127 块按 archive
            // 计费"在 Arc 上 ≈ 1 分钟，窗口调大只减少请求数、不改变单价）。
            chain_id if is_arc_chain(chain_id) => 1000,
            ETHEREUM_MAINNET_CHAIN_ID => 50,
            _ => 50,
        }
    }

    fn store_monotonic_head(head: &Arc<AtomicU64>, incoming: u64) {
        let mut prev = head.load(Ordering::Relaxed);
        while incoming > prev {
            match head.compare_exchange(prev, incoming, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    async fn run_canonical_head_tracker(
        provider: P,
        state: Arc<RwLock<StateSpace>>,
        pending_sync_notify: Arc<Notify>,
        canonical_head: Arc<AtomicU64>,
    ) where
        P: Provider<N> + Clone + 'static,
        N: Network + 'static,
    {
        let stream_idle_timeout = Duration::from_secs(15);
        loop {
            match provider.subscribe_blocks().await {
                Ok(sub) => {
                    info!("canonical head tracker subscribed to newHeads");
                    let mut stream = sub.into_stream();

                    loop {
                        match tokio::time::timeout(stream_idle_timeout, stream.next()).await {
                            Ok(Some(header)) => {
                                let block = header.number();
                                Self::store_monotonic_head(&canonical_head, block);
                                {
                                    let guard = state.read().await;
                                    Self::store_monotonic_head(&guard.canonical_head, block);
                                }
                                pending_sync_notify.notify_one();
                            }
                            Ok(None) => {
                                warn!("canonical newHeads stream ended, reconnecting");
                                break;
                            }
                            Err(_) => {
                                warn!("canonical newHeads stream timeout, reconnecting");
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("canonical newHeads subscribe failed: {}", e);
                }
            }
            sleep(STREAM_RECONNECT_DELAY).await;
        }
    }
}

#[derive(Clone)]
pub struct StateSpaceBuilder<N, P> {
    pub provider: P,
    pub initial_block: u64,
    pub factories: Vec<Factory>,
    pub amms: Vec<AMM>,
    pub filters: Vec<PoolFilter>,
    pub hooks: Vec<StateHook<Vec<Address>>>,
    pub snapshot_path: Option<PathBuf>,
    pub snapshot_config: Option<SnapshotConfig>,
    /// Periodic sync for data that can drift without reliable events
    /// (e.g. Balancer rates/fees, Fluid limits/price, Slipstream fee).
    pub non_event_sync_interval: Option<Duration>,
    /// Legacy compatibility alias. Prefer `non_event_sync_interval`.
    pub rate_sync_interval: Option<Duration>,
    /// Dedicated interval for Slipstream fee refresh.
    pub slipstream_fee_sync_interval: Option<Duration>,
    pub curve_sync_interval: Option<Duration>,
    /// Dedicated interval for Caliber propAMM Ladder refresh.
    pub caliber_ladder_sync_interval: Option<Duration>,
    /// 实时交易驱动开关：true（默认）时 caliber 报价更新由 Xlayer flashblocks
    /// 原始交易流驱动，周期任务降频为对账/兜底；false 时退回纯周期拉取。
    pub caliber_realtime_sync: bool,
    /// 实时模式下的 caliber 对账/兜底间隔（默认 45s）。
    pub caliber_reconcile_interval: Option<Duration>,
    /// Dedicated interval for BinaryFi propAMM full-snapshot re-anchor
    /// (cap/disabled states are not observable from events).
    pub binaryfi_sync_interval: Option<Duration>,
    /// Dedicated interval for ElfomoFi propAMM orderbook re-anchor
    /// (L1 updatePrices 事件断流时的最后兜底)。
    pub elfomo_sync_interval: Option<Duration>,
    /// Dedicated interval for Metric propAMM provider/oracle reconciliation
    /// (events/Titan 不覆盖的 provider 侧动态状态)。
    pub metric_reconcile_interval: Option<Duration>,
    pub pending_sync_worker_interval: Duration,
    pub drift_probe_interval: Duration,
    pub maintenance_interval: Option<Duration>,
    pub realtime_source: RealtimeSyncSource,
    pub realtime_ws_endpoints: Option<Vec<String>>,
    /// 初始化（init_batch）阶段可选的独立 HTTP RPC 端点。
    /// 配置后，state 同步的批量初始化改用 HTTP provider（多连接并发，突破 WS
    /// 单连接吞吐限制）；实时事件订阅仍使用传入的 WS provider。不配置则保持原行为。
    pub init_http_endpoint: Option<String>,
    /// Titan pAMM 流消费配置（M4；Ethereum 主网 + Fermi 时启用）。
    pub titan_stream_config: Option<TitanPammStreamConfig>,
    /// Ethereum Titan-v2 PropAMM 的非 Titan 字段周期对账配置。
    ///
    /// `None`（默认）时在 Ethereum 上检测到 8 个受管 PropAMM 变体即自动启用；
    /// 每个 variant 有独立周期（见 [`PropAmmReconcileConfig::default`]）。
    pub propamm_reconcile_config: Option<PropAmmReconcileConfig>,
    phantom: PhantomData<N>,
}

impl<N, P> StateSpaceBuilder<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    pub fn new(provider: P) -> StateSpaceBuilder<N, P> {
        Self {
            provider,
            initial_block: 0,
            factories: vec![],
            amms: vec![],
            filters: vec![],
            phantom: PhantomData,
            snapshot_path: None,
            snapshot_config: None,
            non_event_sync_interval: None,
            rate_sync_interval: None,
            slipstream_fee_sync_interval: None,
            curve_sync_interval: None,
            caliber_ladder_sync_interval: None,
            caliber_realtime_sync: true,
            caliber_reconcile_interval: None,
            binaryfi_sync_interval: None,
            elfomo_sync_interval: None,
            metric_reconcile_interval: None,
            pending_sync_worker_interval: DEFAULT_PENDING_SYNC_WORKER_INTERVAL,
            drift_probe_interval: DEFAULT_DRIFT_PROBE_INTERVAL,
            maintenance_interval: None,
            realtime_source: RealtimeSyncSource::Auto,
            realtime_ws_endpoints: None,
            init_http_endpoint: None,
            titan_stream_config: None,
            propamm_reconcile_config: None,
            hooks: vec![],
        }
    }

    pub fn block(self, block: u64) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            initial_block: block,
            ..self
        }
    }

    pub fn with_factories(self, factories: Vec<Factory>) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder { factories, ..self }
    }

    pub fn with_amms(self, amms: Vec<AMM>) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder { amms, ..self }
    }

    pub fn with_filters(self, filters: Vec<PoolFilter>) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder { filters, ..self }
    }

    pub fn with_hooks(self, hooks: Vec<StateHook<Vec<Address>>>) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder { hooks, ..self }
    }

    pub fn with_snapshot_path(self, snapshot_path: PathBuf) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            snapshot_path: Some(snapshot_path),
            ..self
        }
    }

    pub fn with_snapshot_enabled(self, config: Option<SnapshotConfig>) -> StateSpaceBuilder<N, P> {
        let config = config.unwrap_or_default();
        StateSpaceBuilder {
            snapshot_config: Some(config),
            ..self
        }
    }

    pub fn with_non_event_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            non_event_sync_interval: Some(interval),
            rate_sync_interval: Some(interval),
            ..self
        }
    }

    /// Backward-compatible alias of `with_non_event_sync_interval`.
    pub fn with_rate_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        self.with_non_event_sync_interval(interval)
    }

    /// Set a dedicated interval for Slipstream fee refresh.
    /// Falls back to `non_event_sync_interval` when not set.
    pub fn with_slipstream_fee_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            slipstream_fee_sync_interval: Some(interval),
            ..self
        }
    }

    pub fn with_maintenance_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            maintenance_interval: Some(interval),
            ..self
        }
    }

    pub fn with_maintenance_coverage_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        self.with_maintenance_interval(interval)
    }

    pub fn with_pending_sync_worker_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            pending_sync_worker_interval: interval,
            ..self
        }
    }

    pub fn with_drift_probe_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            drift_probe_interval: interval,
            ..self
        }
    }

    pub fn with_curve_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            curve_sync_interval: Some(interval),
            ..self
        }
    }

    /// Set a dedicated interval for Caliber propAMM Ladder refresh.
    ///
    /// 实时交易驱动关闭（`with_caliber_realtime_sync(false)`）时的周期拉取间隔；
    /// 未设置时回退到 `non_event_sync_interval`。实时模式开启时此配置被
    /// `caliber_reconcile_interval`（对账间隔）取代。
    pub fn with_caliber_ladder_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            caliber_ladder_sync_interval: Some(interval),
            ..self
        }
    }

    /// 启用/关闭 caliber 实时交易驱动同步（默认开启）。
    ///
    /// 开启：报价更新由 Xlayer flashblocks 原始交易流（`batchUpdateParameters`
    /// calldata）驱动，周期任务降频为对账/兜底；关闭：退回纯周期拉取，便于灰度。
    pub fn with_caliber_realtime_sync(mut self, enabled: bool) -> StateSpaceBuilder<N, P> {
        self.caliber_realtime_sync = enabled;
        self
    }

    /// 设置实时模式下的 caliber 对账/兜底间隔（默认 45s）。
    ///
    /// 对账任务负责冷启动、flashblocks 断流回填、储备/pos 低频变动与漏更新纠正；
    /// 对账间隔即断流期间报价滞后的上界。
    pub fn with_caliber_reconcile_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            caliber_reconcile_interval: Some(interval),
            ..self
        }
    }

    /// Set a dedicated interval for BinaryFi propAMM full-snapshot re-anchor.
    /// Falls back to `non_event_sync_interval` when not set.
    pub fn with_binaryfi_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            binaryfi_sync_interval: Some(interval),
            ..self
        }
    }

    /// Set a dedicated interval for ElfomoFi propAMM orderbook re-anchor.
    ///
    /// 实时主通道是 flashblocks raw-tx（价格种子）+ Router `ElfomoTrade`
    /// （金库增量）；本任务仅作断流/重连/漏块时的最后兜底，未显式设置时
    /// 取 [`DEFAULT_ELFOMO_RECONCILE_INTERVAL`]（45s）。
    pub fn with_elfomo_sync_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            elfomo_sync_interval: Some(interval),
            ..self
        }
    }

    /// Set a dedicated interval for Metric propAMM provider/oracle reconciliation.
    ///
    /// 事件 Resync 与通用 maintenance coverage 仍负责池 slot0/bins；本任务只
    /// 刷新 oracle 读数、priceGuard、source pointer / per-pool paused 与 provider
    /// 参数。未显式设置时取 [`DEFAULT_METRIC_RECONCILE_INTERVAL`]（30s）。
    pub fn with_metric_reconcile_interval(self, interval: Duration) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            metric_reconcile_interval: Some(interval),
            ..self
        }
    }

    pub fn with_realtime_source(self, source: RealtimeSyncSource) -> StateSpaceBuilder<N, P> {
        StateSpaceBuilder {
            realtime_source: source,
            ..self
        }
    }

    /// Provide explicit WebSocket endpoints for realtime sources that require
    /// their own direct subscription connection.
    ///
    /// Required for push-subscription realtime sources that use their own
    /// direct WebSocket connection:
    /// - Base `pendingLogs` (`eth_subscribe` with `pendingLogs`);
    /// - BSC logs push (`eth_subscribe` with `logs`).
    ///
    /// It is safe for downstream applications to always call this builder
    /// method; other realtime paths currently ignore these endpoints.
    /// Empty / blank entries are ignored.
    pub fn with_realtime_ws_endpoints(self, endpoints: Vec<String>) -> StateSpaceBuilder<N, P> {
        let mut normalized = Vec::new();
        for endpoint in endpoints {
            let trimmed = endpoint.trim();
            if trimmed.is_empty() {
                continue;
            }
            let candidate = trimmed.to_string();
            if !normalized.contains(&candidate) {
                normalized.push(candidate);
            }
        }

        StateSpaceBuilder {
            realtime_ws_endpoints: (!normalized.is_empty()).then_some(normalized),
            ..self
        }
    }

    /// 指定初始化阶段使用的独立 HTTP RPC 端点（可选）。
    /// 见 [`StateSpaceBuilder::init_http_endpoint`] 说明。
    pub fn with_init_http_endpoint(mut self, url: String) -> StateSpaceBuilder<N, P> {
        self.init_http_endpoint = Some(url);
        self
    }

    /// 配置 Titan pAMM 流消费（M4，可选）。
    ///
    /// - `None`（默认）：**自动检测**——state 中存在需要 Titan 实时流的 PropAMM 池
    ///   （如 Fermi）时，以 `TitanPammStreamConfig::default()`（eu 区域端点）自动启用，
    ///   无需手动调用；
    /// - `Some(config)`：显式配置并强制启用（可定制区域/空闲超时/校准周期）。
    pub fn with_titan_pamm_stream(
        mut self,
        config: Option<TitanPammStreamConfig>,
    ) -> StateSpaceBuilder<N, P> {
        self.titan_stream_config = config;
        self
    }

    /// Configure the shared Ethereum PropAMM periodic-reconcile policy.
    ///
    /// `None` keeps the built-in per-variant defaults. The task is started
    /// automatically on Ethereum when one of the eight Titan-v2 PropAMM
    /// variants is present; an explicit config can override intervals per
    /// variant without splitting the scheduler.
    pub fn with_propamm_reconcile_config(
        mut self,
        config: Option<PropAmmReconcileConfig>,
    ) -> StateSpaceBuilder<N, P> {
        self.propamm_reconcile_config = config;
        self
    }

    pub async fn sync(mut self) -> Result<StateSpaceManager<N, P>, AMMError> {
        let mut state_space = StateSpace::default();

        let chain_id = self.provider.get_chain_id().await?;
        info!(target: "state_space::sync", "Syncing AMMs for chain {}", chain_id);

        let chain_tip_u64 = if self.initial_block > 0 {
            self.initial_block
        } else {
            self.provider.get_block_number().await?
        };

        // If block() was not explicitly configured, initialize all runtime heads with chain tip
        if self.initial_block == 0 {
            self.initial_block = chain_tip_u64;
        }

        let chain_tip = BlockId::from(chain_tip_u64);

        let factories = self.factories.clone();
        let mut futures = FuturesUnordered::new();

        // 1. Filter statically loaded AMMs
        let mut valid_amms = Vec::with_capacity(self.amms.len());
        for amm in self.amms {
            if let Some(supported) = amm.supported_chains() {
                if !supported.contains(&chain_id) {
                    warn!(
                        target: "state_space::sync",
                        amm = ?amm.address(),
                        supported = ?supported,
                        current = chain_id,
                        "Skipping AMM due to chain mismatch"
                    );
                    continue;
                }
            }
            valid_amms.push(amm);
        }
        self.amms = valid_amms;

        let mut filter_set = HashSet::new();
        for factory in &self.factories {
            for event in factory.pool_events() {
                filter_set.insert(event);
            }
        }

        for amm in self.amms.iter() {
            for event in amm.sync_events() {
                filter_set.insert(event);
            }
        }

        let block_filter = Filter::new().event_signature(FilterSet::from(
            filter_set.into_iter().collect::<Vec<FixedBytes<32>>>(),
        ));
        let mut amm_variants = HashMap::new();

        for amm in self.amms.into_iter() {
            amm_variants
                .entry(amm.variant())
                .or_insert_with(Vec::new)
                .push(amm);
        }

        for factory in factories {
            let provider = self.provider.clone();
            let filters = self.filters.clone();

            let extension = amm_variants.remove(&factory.variant());
            futures.push(tokio::spawn(async move {
                let mut discovered_amms = factory.discover(chain_tip, provider.clone()).await?;

                info!(
                    target: "state_space::sync",
                    factory = %factory.address(),
                    discovered = discovered_amms.len(),
                    "Discovered AMMs"
                );

                // 2. Filter discovered AMMs based on chain support
                discovered_amms.retain(|amm| {
                    if let Some(supported) = amm.supported_chains() {
                        if !supported.contains(&chain_id) {
                            warn!(
                                target: "state_space::sync",
                                factory = %factory.address(),
                                amm = ?amm.address(),
                                supported = ?supported,
                                current = chain_id,
                                "Filtering discovered AMM due to chain mismatch"
                            );
                            return false;
                        }
                    }
                    true
                });

                if let Some(amms) = extension {
                    discovered_amms.extend(amms);
                }

                // Apply discovery filters
                for filter in filters.iter() {
                    if filter.stage() == filters::FilterStage::Discovery {
                        let pre_filter_len = discovered_amms.len();
                        discovered_amms = filter.filter(discovered_amms).await?;

                        info!(
                            target: "state_space::sync",
                            factory = %factory.address(),
                            pre_filter_len,
                            post_filter_len = discovered_amms.len(),
                            filter = ?filter,
                            "Discovery filter"
                        );
                    }
                }

                discovered_amms = factory.sync(discovered_amms, chain_tip, provider).await?;

                // Apply sync filters
                for filter in filters.iter() {
                    if filter.stage() == filters::FilterStage::Sync {
                        let pre_filter_len = discovered_amms.len();
                        discovered_amms = filter.filter(discovered_amms).await?;

                        info!(
                            target: "state_space::sync",
                            factory = %factory.address(),
                            pre_filter_len,
                            post_filter_len = discovered_amms.len(),
                            filter = ?filter,
                            "Sync filter"
                        );
                    }
                }

                Ok::<Vec<AMM>, AMMError>(discovered_amms)
            }));
        }

        while let Some(res) = futures.next().await {
            let synced_amms = res??;

            for amm in synced_amms {
                let mut amm = amm;
                amm.set_last_synced_block(chain_tip_u64);
                state_space.insert_amm(amm);
            }
        }

        // 初始化批量读取使用独立 provider：配置了 HTTP 端点则用 HTTP（多连接并发，
        // 突破 WS 单连接吞吐限制）；否则退回 WS provider，保持原行为。
        let init_provider: DynProvider<N> = match &self.init_http_endpoint {
            Some(url) => DynProvider::new(
                ProviderBuilder::<alloy::providers::Identity, alloy::providers::Identity, N>::default()
                    .network::<N>()
                    .connect_http(url.parse().map_err(|e| AMMError::Msg(format!(
                        "invalid init_http_endpoint: {e}"
                    )))?),
            ),
            None => DynProvider::new(self.provider.clone()),
        };

        // Sync remaining AMM variants in batches by variant
        for (variant, mut remaining_amms) in amm_variants.drain() {
            info!(target: "state_space::sync", variant = ?variant, count = remaining_amms.len(), "Syncing batch");
            let provider = init_provider.clone();

            // PancakeV3 初始化请求量巨大（spacing=1 池需全量扫 bitmap + tickdata，
            // 726 池一次打出去会把 RPC 单连接打爆：-32603 / -32000）。
            // 按小批初始化（HTTP 多连接并发 + 批间 sleep 节流）规避连接保护；
            // 批大小与 init_batch 内部 POOLS_STEP=30 对齐（每阶段恰 1 组），
            // 其余 variant 一次全量。
            let batch_size = if matches!(variant, crate::dispatch::amm::Variant::PancakeV3Pool) {
                30
            } else {
                remaining_amms.len()
            };

            while !remaining_amms.is_empty() {
                let take = batch_size.min(remaining_amms.len());
                let batch: Vec<AMM> = remaining_amms.drain(0..take).collect();
                // 所有 init_batch 必须与 realtime_head（=chain_tip_u64）在同一块快照：
                // 事件流初始 backfill 从 realtime_head+1 开始，若各批使用更新的
                // batch_block，会被 backfill 重复应用已包含的块（Mint 双计 /
                // Burn underflow → 启动期 Resync 风暴）。固定快照块后 backfill
                // [tip+1..head] 只应用 init 期间产生的新块，无重叠无缺口。
                let batch_block = chain_tip_u64;
                let synced = variant
                    .init_batch::<N, _>(batch, BlockId::from(batch_block), provider.clone())
                    .await?;

                // 仅做通用调度节流（HTTP 多连接 + in-flight 并发已控速，300ms 足够）；
                // 具体批量大小/并发策略由各 AMM init_batch 内部负责。
                sleep(Duration::from_millis(300)).await;

                for amm in synced {
                    let mut amm = amm;
                    amm.set_last_synced_block(chain_tip_u64);
                    state_space.insert_amm(amm);
                }
                info!(target: "state_space::sync", variant = ?variant, batch_done = take, remaining = remaining_amms.len(), "Batch initialized");
            }
        }

        let realtime_head = Arc::new(AtomicU64::new(self.initial_block));
        let canonical_head = Arc::new(AtomicU64::new(self.initial_block));
        state_space.realtime_head = realtime_head.clone();
        state_space.canonical_head = canonical_head.clone();
        state_space.chain_id = chain_id;
        // Initial pools were inserted before the builder created the final head
        // Arcs; bind them to the live processed-head atomic now.
        state_space.attach_fermi_processed_head(realtime_head.clone());

        let state_space = Arc::new(RwLock::new(state_space));

        if let Some(snapshot_config) = self.snapshot_config {
            let hook = snapshot_config.into_state_hook(state_space.clone()).await;
            self.hooks.push(hook);
        }

        let non_event_interval = self.non_event_sync_interval.or(self.rate_sync_interval);
        if let Some(interval) = non_event_interval {
            tokio::spawn(sync_services::start_balancer_v2_rate_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
            tokio::spawn(sync_services::start_balancer_v3_rate_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
            // Balancer V3 pools: swap_fee (can be updated by governance, may fail during init)
            tokio::spawn(sync_services::start_balancer_v3_fee_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));

            // Fluid DEX pools: limits and centerPrice (expand over time, drift without events)
            tokio::spawn(sync_services::start_fluid_dex_limits_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
            tokio::spawn(sync_services::start_rocketpool_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
            tokio::spawn(sync_services::start_pendle_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        // FoT BuySell token swapBack 自持余额：启动时一次链上快照（chain tip
        // 块末状态），此后完全由事件驱动增量同步（apply_logs_for_block_timed
        // 提取 token 合约 Transfer 事件：税收入 +=v、swapBack dump 全额转出
        // =0 天然强制对齐点）。事件流初始 backfill 从 realtime_head+1 =
        // chain_tip+1 开始，与快照块精确对齐 → 增量无重叠无缺口。已移除
        // 原 1s 轮询任务（见 sync_services 删除记录）。
        let fot_tokens = crate::core::fot::swap_back_monitored_tokens();
        if !fot_tokens.is_empty() {
            for token in &fot_tokens {
                match IERC20BalanceOfProbe::new(*token, self.provider.clone())
                    .balanceOf(*token)
                    .call()
                    .block(chain_tip)
                    .await
                {
                    Ok(balance) => {
                        crate::core::fot::init_swap_back_balance_snapshot(
                            *token,
                            balance,
                            chain_tip_u64,
                        );
                        info!(
                            target: "state_space::sync",
                            token = ?token,
                            balance = ?balance,
                            block = chain_tip_u64,
                            "Swap-back balance snapshot initialized (event-driven sync)"
                        );
                    }
                    Err(e) => {
                        // 失败保留无缓存：swap_back_balance 返回 0 → 模拟"不 dump"→
                        // 输出高估 → 若链上实际余额 >= threshold（dump 常态）可能误判
                        // profitable → revert 风险（与 67598082 事故同向）。
                        // 缓解：sync 成功时 RPC 已健康（失败概率低）+ 事件流首个
                        // Transfer 后即修正 + warn 可观测。真正保守方向（模拟"会
                        // dump"）需模拟层 stale 降级，超出本次范围。
                        warn!(
                            target: "state_space::sync",
                            token = ?token,
                            error = ?e,
                            "Failed to snapshot swap-back balance; swapBack simulated as inactive (revert-risk window until first Transfer event)"
                        );
                    }
                }
            }
        }

        // Slipstream fee config sync: low-frequency task to refresh DynamicFeeConfig and
        // FeeModuleGlobals (governance changes we don't fully subscribe to via events).
        // Dynamically resolve FeeModule addresses from loaded pools.
        let slipstream_fee_modules: Vec<Address> = {
            let slipstream_addrs: Vec<Address> = {
                let guard = state_space.read().await;
                guard
                    .state
                    .values()
                    .filter_map(|amm| match amm.as_ref() {
                        AMM::AerodromeSlipstreamPool(p) => Some(p.address),
                        _ => None,
                    })
                    .collect()
            };
            StateSpaceManager::<N, P>::resolve_slipstream_fee_modules(
                &slipstream_addrs,
                &self.provider,
            )
            .await
        };

        if !slipstream_fee_modules.is_empty() {
            // Eagerly seed FEE_MODULE_GLOBALS before any event processing.
            if let Some(&first_fm) = slipstream_fee_modules.first() {
                use crate::state_space::sync_services::IDynamicFeeModuleReader;
                let reader = IDynamicFeeModuleReader::new(first_fm, self.provider.clone());
                let (sf, fc, sa) = (
                    reader.defaultScalingFactor().call().await,
                    reader.defaultFeeCap().call().await,
                    reader.secondsAgo().call().await,
                );
                let globals = crate::amms::aerodrome_slipstream::pool::FeeModuleGlobals {
                    default_scaling_factor: sf.ok().map(|v| v.to::<u64>()).unwrap_or(0),
                    default_fee_cap: fc.ok().map(|v| v.to::<u32>()).unwrap_or(50_000),
                    seconds_ago: sa.ok().unwrap_or(600),
                };
                if let Ok(mut g) =
                    crate::amms::aerodrome_slipstream::pool::FEE_MODULE_GLOBALS.lock()
                {
                    *g = globals;
                }
                info!("Slipstream FeeModule globals seeded: scaling_factor={}, fee_cap={}, seconds_ago={}",
                    globals.default_scaling_factor, globals.default_fee_cap, globals.seconds_ago);
            }

            // Spawn low-frequency fee config sync task (default 910s).
            let provider_clone = self.provider.clone();
            let state_clone = state_space.clone();
            let fee_config_interval = self
                .slipstream_fee_sync_interval
                .unwrap_or(Duration::from_secs(910));
            tokio::spawn(sync_services::start_slipstream_fee_config_sync_task(
                state_clone,
                provider_clone,
                fee_config_interval,
                slipstream_fee_modules,
            ));
        } else {
            error!("No Slipstream FeeModule found from loaded pools; fee config sync disabled");
        }

        // MetaDEX03 Slipstream V3: keep the latest head timestamp on each pool.
        // Fee calculation itself is lazy (inside simulate_swap); this task only
        // updates an atomic and performs no per-block TWAP recomputation.
        let has_metadex_slipstream_v3 = {
            let guard = state_space.read().await;
            guard
                .state
                .values()
                .any(|amm| matches!(amm.as_ref(), AMM::MetadexSlipstreamV3Pool(_)))
        };
        if has_metadex_slipstream_v3 {
            tokio::spawn(
                sync_services::start_metadex_slipstream_v3_head_timestamp_task(
                    state_space.clone(),
                    self.provider.clone(),
                ),
            );
        }

        // Curve pools: StableSwap runtime refresh plus CryptoSwap oracle/runtime refresh
        if let Some(interval) = self.curve_sync_interval.or(non_event_interval) {
            tokio::spawn(sync_services::start_curve_rate_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        // Caliber propAMM pools: 实时交易驱动 + 低频对账/兜底。
        // 实时模式（默认）：报价更新由 flashblocks 原始交易流（batchUpdateParameters
        // calldata）驱动，周期任务只负责冷启动/断流回填/储备 pos 变动/漏更新纠正；
        // 关闭时退回纯周期拉取（legacy caliber_ladder_sync_interval 语义）。
        let caliber_interval = if self.caliber_realtime_sync {
            self.caliber_reconcile_interval
                .or(Some(DEFAULT_CALIBER_RECONCILE_INTERVAL))
        } else {
            self.caliber_ladder_sync_interval.or(non_event_interval)
        };
        if let Some(interval) = caliber_interval {
            tokio::spawn(sync_services::start_caliber_prop_ladder_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        // BinaryFi propAMM pools: periodic full-snapshot re-anchor
        // (maxIn/maxOut & disabled states are not observable from calldata/events)
        if let Some(interval) = self.binaryfi_sync_interval.or(non_event_interval) {
            tokio::spawn(sync_services::start_binaryfi_prop_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        // ElfomoFi propAMM pools: 周期 orderbook 快照（最后兜底，默认 45s）。
        // 主通道是 flashblocks raw-tx（价格种子）+ Router ElfomoTrade（金库增量），
        // 本任务只覆盖事件流断供/漏帧场景（vault rebase-merge，见 merge_snapshot）。
        if let Some(interval) = self
            .elfomo_sync_interval
            .or(Some(DEFAULT_ELFOMO_RECONCILE_INTERVAL))
        {
            tokio::spawn(sync_services::start_elfomo_prop_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        // Metric propAMM: 专属 provider/oracle 对账（默认 30s，可独立配置）。
        // 池 slot0/bins 仍走事件 Resync + 通用 maintenance coverage；本任务只
        // 刷新 oracle 读数、priceGuard、source pointer / paused 与 provider 参数。
        if let Some(interval) = self
            .metric_reconcile_interval
            .or(Some(DEFAULT_METRIC_RECONCILE_INTERVAL))
        {
            tokio::spawn(sync_services::start_metric_prop_sync_task(
                state_space.clone(),
                self.provider.clone(),
                interval,
            ));
        }

        Ok(StateSpaceManager {
            realtime_ws_endpoints: self.realtime_ws_endpoints,
            realtime_head,
            canonical_head,
            update_seq: Arc::new(AtomicU64::new(0)),
            state: state_space,
            block_filter,
            provider: self.provider,
            realtime_source: self.realtime_source,
            pending_sync_queue: Arc::new(Mutex::new(PendingSyncQueue::default())),
            pending_sync_notify: Arc::new(Notify::new()),
            applied_log_dedup: Arc::new(Mutex::new(AppliedLogDedupCache::default())),
            background_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending_sync_worker_interval: self.pending_sync_worker_interval,
            drift_probe_interval: self.drift_probe_interval,
            maintenance_interval: self.maintenance_interval,
            titan_stream_config: self.titan_stream_config,
            propamm_reconcile_config: self.propamm_reconcile_config,
            phantom: PhantomData,
            hooks: HookRegistry::new(self.hooks),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct StateSpace {
    pub state: HashMap<Address, Arc<AMM>>,
    pub realtime_head: Arc<AtomicU64>,
    pub canonical_head: Arc<AtomicU64>,
    pub chain_id: u64,
    /// 实时事件扇出索引：`(Liquidity Layer 地址, token)` → 在该 token 上持有
    /// Fluid DEX 仓位的 pool 地址集合。Liquidity Layer 的全局总量 / utilization
    /// 被所有用户共享，外部 `LogOperate` 必须扇出给每个引用该 token 的池子；
    /// 用索引避免逐条事件扫描整个 `state`。随 `insert_amm` / `insert_shared`
    /// 维护，快照恢复后整表重建。
    fluid_liquidity_pools: HashMap<(Address, Address), Vec<Address>>,
}

impl StateSpace {
    pub fn get(&self, address: &Address) -> Option<&AMM> {
        self.state.get(address).map(Arc::as_ref)
    }

    /// 取共享同一 `(liquidity layer, token)` 的 Fluid DEX pool 地址列表。
    fn fluid_liquidity_pools_for(&self, liquidity: Address, token: Address) -> &[Address] {
        self.fluid_liquidity_pools
            .get(&(liquidity, token))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn unindex_fluid_liquidity_pool(&mut self, address: Address, amm: &AMM) {
        let AMM::FluidDexPool(pool) = amm else {
            return;
        };
        if pool.liquidity_address.is_zero() {
            return;
        }
        for token in [pool.token_a.address, pool.token_b.address] {
            if let Some(list) = self
                .fluid_liquidity_pools
                .get_mut(&(pool.liquidity_address, token))
            {
                list.retain(|candidate| *candidate != address);
                if list.is_empty() {
                    self.fluid_liquidity_pools
                        .remove(&(pool.liquidity_address, token));
                }
            }
        }
    }

    fn index_fluid_liquidity_pool(&mut self, address: Address, amm: &AMM) {
        let AMM::FluidDexPool(pool) = amm else {
            return;
        };
        if pool.liquidity_address.is_zero() {
            return;
        }
        for token in [pool.token_a.address, pool.token_b.address] {
            let list = self
                .fluid_liquidity_pools
                .entry((pool.liquidity_address, token))
                .or_default();
            if !list.contains(&address) {
                list.push(address);
            }
        }
    }

    /// 从 `state` 重建 Fluid DEX ↔ Liquidity Layer token 扇出索引。
    fn rebuild_fluid_liquidity_index(&mut self) {
        let mut index: HashMap<(Address, Address), Vec<Address>> = HashMap::new();
        for (address, amm) in &self.state {
            let AMM::FluidDexPool(pool) = amm.as_ref() else {
                continue;
            };
            if pool.liquidity_address.is_zero() {
                continue;
            }
            for token in [pool.token_a.address, pool.token_b.address] {
                index
                    .entry((pool.liquidity_address, token))
                    .or_default()
                    .push(*address);
            }
        }
        self.fluid_liquidity_pools = index;
    }

    pub fn get_shared(&self, address: &Address) -> Option<&Arc<AMM>> {
        self.state.get(address)
    }

    pub fn get_mut_cow(&mut self, address: &Address) -> Option<&mut AMM> {
        self.state.get_mut(address).map(Arc::make_mut)
    }

    pub fn get_mut(&mut self, address: &Address) -> Option<&mut AMM> {
        self.get_mut_cow(address)
    }

    pub fn insert_amm(&mut self, mut amm: AMM) {
        // Fermi 的 quote 目标块跟随全局 realtime_head + 1；插入/恢复时把
        // StateSpace 的 head 原子变量绑定到 pool，后续 head 变化自动可见。
        if let AMM::FermiPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::StelaxisPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::TaurusFiPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::TempestPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::KipseliPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::BopAmmPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::JoltPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::GoliathPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        if let AMM::MetricPropPool(pool) = &mut amm {
            pool.attach_processed_head(self.realtime_head.clone());
        }
        let is_curve_legacy = matches!(amm, AMM::CurveLegacyPool(_));
        let address = amm.address();
        if let Some(previous) = self.state.get(&address).cloned() {
            self.unindex_fluid_liquidity_pool(address, previous.as_ref());
        }
        self.index_fluid_liquidity_pool(address, &amm);
        self.state.insert(address, Arc::new(amm));
        if is_curve_legacy {
            self.rebuild_curve_legacy_meta_views();
        }
    }

    /// 把全局 processed head 绑定到所有 Fermi pool（构建/恢复/替换 head Arc 后调用）。
    pub fn attach_fermi_processed_head(&mut self, head: Arc<AtomicU64>) {
        for amm in self.state.values_mut() {
            if let AMM::FermiPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::StelaxisPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::TaurusFiPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::TempestPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::KipseliPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::BopAmmPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::JoltPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::GoliathPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
            if let AMM::MetricPropPool(pool) = Arc::make_mut(amm) {
                pool.attach_processed_head(head.clone());
            }
        }
    }

    pub fn insert_shared(&mut self, address: Address, amm: Arc<AMM>) {
        if let Some(previous) = self.state.get(&address).cloned() {
            self.unindex_fluid_liquidity_pool(address, previous.as_ref());
        }
        self.index_fluid_liquidity_pool(address, amm.as_ref());
        self.state.insert(address, amm);
    }

    pub fn rebuild_curve_legacy_meta_views(&mut self) {
        let base_views: HashMap<Address, Arc<crate::amms::curve_legacy::CurveLegacyBaseView>> =
            self.state
                .iter()
                .filter_map(|(address, amm)| match amm.as_ref() {
                    AMM::CurveLegacyPool(pool) => {
                        pool.build_base_view().map(|view| (*address, view))
                    }
                    _ => None,
                })
                .collect();

        let legacy_addresses: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(address, amm)| match amm.as_ref() {
                AMM::CurveLegacyPool(_) => Some(*address),
                _ => None,
            })
            .collect();

        for address in legacy_addresses {
            let Some(AMM::CurveLegacyPool(pool)) = self.get_mut_cow(&address) else {
                continue;
            };

            let rebuilt_view = pool
                .base_pool_address
                .and_then(|base_addr| base_views.get(&base_addr).cloned());
            if rebuilt_view.is_some() {
                pool.base_pool_view = rebuilt_view;
            }
            pool.update_spot_prices();
        }
    }

    fn resolve_slipstream_fee_event_pool(&self, topics: &[FixedBytes<32>]) -> Option<Address> {
        if topics.len() < 2 {
            return None;
        }

        if topics[0] != ICustomFeeModule::CustomFeeSet::SIGNATURE_HASH {
            return None;
        }

        let pool_address = Address::from_word(topics[1]);
        match self.state.get(&pool_address).map(Arc::as_ref) {
            Some(AMM::AerodromeSlipstreamPool(_)) => Some(pool_address),
            _ => None,
        }
    }

    fn resolve_algebra_plugin_event_pools(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Vec<Address> {
        if topics.is_empty() {
            return vec![];
        }
        if topics[0] != IDynamicFeeManager::FeeConfiguration::SIGNATURE_HASH {
            return vec![];
        }

        self.state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::AlgebraIntegralPool(p) if p.plugin == log_address => Some(*pool_address),
                _ => None,
            })
            .collect()
    }

    /// 解析 ElfomoFi `ElfomoTrade` 命中的池子地址集合。
    ///
    /// `ElfomoTrade` 由 Router emit，而 StateSpace 的 key 是 Pool 地址，
    /// 通用分发链的 `direct_hit` 必然落空（历史上该事件在此被静默丢弃，
    /// 导致 Router 侧的金库记账分支从未执行）。这里按实例 `router_address`
    /// 反查命中池子；topic0 前置门控，非 ElfomoTrade 事件零成本返回 None。
    ///
    /// **按 pair 判别**：同一个 Router 下会挂多个 pair（不同 Pool 地址），
    /// 仅凭 router 会把 A 池的成交发给 B 池（B 池的 `sync()` 内层 pair 守卫
    /// 会丢弃它，但多了一次无效的 Router 反查与写锁竞争）。这里用与 `sync()`
    /// 相同的事件布局解出 `fromToken/toToken` 先做方向判别；data 短于预期
    /// （解析失败）时退回"router 全命中"——宁可多路由一次，也不能丢金库增量。
    fn resolve_elfomo_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
        data: &[u8],
    ) -> Option<Vec<Address>> {
        use crate::propamms::elfomo_prop::ELFOMO_TRADE_EVENT;

        if topics.first() != Some(&ELFOMO_TRADE_EVENT) {
            return None;
        }
        // data = [executor, receiver, fromToken, toToken, fromAmount, toAmount]
        let pair = (data.len() >= 128).then(|| {
            (
                Address::from_word(B256::from_slice(&data[64..96])),
                Address::from_word(B256::from_slice(&data[96..128])),
            )
        });

        let mut has_router_match = false;
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(key, amm)| {
                let AMM::ElfomoFiPropPool(p) = amm.as_ref() else {
                    return None;
                };
                if p.router_address != log_address {
                    return None;
                }
                has_router_match = true;
                if let Some((from_token, to_token)) = pair {
                    let x_to_y = from_token == p.token_x && to_token == p.token_y;
                    let y_to_x = from_token == p.token_y && to_token == p.token_x;
                    if !x_to_y && !y_to_x {
                        // 非本池 pair 的成交：不该发给它（同 router 的其它 pair）
                        return None;
                    }
                }
                Some(*key)
            })
            .collect();
        // 命中已知 Router（即使本笔没有匹配的 pair）就终结分发链，
        // 避免落到通用分支把 `topics[1]` 当成 pool_id 做无意义查询。
        has_router_match.then_some(targets)
    }

    /// TaurusFi venue `Swapped` → 匹配 token 对的那个虚拟子池。
    ///
    /// venue 是 log emitter，StateSpace key 是虚拟地址；不显式路由会被静默丢弃。
    /// vault 余额的 ERC20 Transfer 由通用 `resolve_vault_transfer_targets` 处理。
    fn resolve_taurusfi_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::taurusfi_prop::TAURUSFI_SWAPPED_EVENT;

        let topic0 = topics.first()?;
        if *topic0 != TAURUSFI_SWAPPED_EVENT || topics.len() < 4 {
            return None;
        }
        let has_venue = self.state.iter().any(|(_, amm)| {
            matches!(amm.as_ref(), AMM::TaurusFiPropPool(pool) if pool.venue == log_address)
        });
        if !has_venue {
            return None;
        }
        let token_in = Address::from_word(topics[2]);
        let token_out = Address::from_word(topics[3]);
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::TaurusFiPropPool(pool) if pool.venue == log_address => {
                    let covers = (pool.token_base == token_in && pool.token_quote == token_out)
                        || (pool.token_base == token_out && pool.token_quote == token_in);
                    covers.then_some(*pool_address)
                }
                _ => None,
            })
            .collect();
        Some(targets)
    }

    /// Resolve Stelaxis venue `Paused` / `Unpaused` events to all pairs sharing
    /// that router (virtual-address StateSpace keys).
    ///
    /// venue 是直接 emitter，不是 StateSpace key（key 是 `StelaxisProp` 虚拟地址）；
    /// 若不在这里显式路由，log 会从通用分发链静默丢失，链上已暂停而本地仍报价。
    fn resolve_stelaxis_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::stelaxis_prop::{
            STELAXIS_PAUSED_EVENT, STELAXIS_SWAPPED_EVENT, STELAXIS_UNPAUSED_EVENT,
        };

        let topic0 = topics.first()?;
        let is_pause = *topic0 == STELAXIS_PAUSED_EVENT || *topic0 == STELAXIS_UNPAUSED_EVENT;
        let is_swap = *topic0 == STELAXIS_SWAPPED_EVENT && topics.len() >= 4;
        if !is_pause && !is_swap {
            return None;
        }
        let has_venue = self.state.iter().any(|(_, amm)| {
            matches!(amm.as_ref(), AMM::StelaxisPropPool(pool) if pool.venue == log_address)
        });
        if !has_venue {
            return None;
        }
        let swap_tokens =
            is_swap.then(|| (Address::from_word(topics[2]), Address::from_word(topics[3])));
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::StelaxisPropPool(pool) if pool.venue == log_address => {
                    if let Some((token_in, token_out)) = swap_tokens {
                        let matches_pair = (pool.token0 == token_in && pool.token1 == token_out)
                            || (pool.token0 == token_out && pool.token1 == token_in);
                        matches_pair.then_some(*pool_address)
                    } else {
                        Some(*pool_address)
                    }
                }
                _ => None,
            })
            .collect();
        // swap 已识别但本地无对应 pair 时返回空 targets（消费掉这条 log，不再
        // 落进通用的 topic[1] 解析分支）。
        Some(targets)
    }

    /// BopAmm emits `MakerFill` (per maker, per USDC leg) and
    /// `Paused`/`Unpaused` at the BopAmm venue; StateSpace keys are virtual
    /// direct-pair addresses.  Fan out to every BopAmm pool sharing the venue;
    /// each pool's `sync` filters by its own base token.
    fn resolve_bopamm_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::bopamm_prop::{
            BOPAMM_MAKER_FILL_EVENT, BOPAMM_PAUSED_EVENT, BOPAMM_UNPAUSED_EVENT,
        };
        let topic0 = topics.first()?;
        if *topic0 != BOPAMM_MAKER_FILL_EVENT
            && *topic0 != BOPAMM_PAUSED_EVENT
            && *topic0 != BOPAMM_UNPAUSED_EVENT
        {
            return None;
        }
        let has_venue = self.state.values().any(
            |amm| matches!(amm.as_ref(), AMM::BopAmmPropPool(pool) if pool.venue == log_address),
        );
        if !has_venue {
            return None;
        }
        let is_maker_fill = *topic0 == BOPAMM_MAKER_FILL_EVENT && topics.len() >= 4;
        let (token_in, token_out) = if is_maker_fill {
            (Address::from_word(topics[2]), Address::from_word(topics[3]))
        } else {
            (Address::ZERO, Address::ZERO)
        };
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::BopAmmPropPool(pool) if pool.venue == log_address => {
                    if is_maker_fill {
                        let covers = (pool.token0 == token_in && pool.token1 == token_out)
                            || (pool.token0 == token_out && pool.token1 == token_in);
                        covers.then_some(*pool_address)
                    } else {
                        Some(*pool_address)
                    }
                }
                _ => None,
            })
            .collect();
        Some(targets)
    }

    /// Tempest venue emitted `Swapped` / Paused / Upgraded logs. All of a
    /// venue's virtual pools need the shared vault ledger update, so route the
    /// recognized event to every Tempest pool of that venue.
    fn resolve_tempest_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::tempest_prop::{
            TEMPEST_OPEN_TAKER_ACCESS_EVENT, TEMPEST_PAUSED_EVENT, TEMPEST_SWAPPED_EVENT,
            TEMPEST_UNPAUSED_EVENT, TEMPEST_UPGRADED_EVENT,
        };

        let topic0 = topics.first()?;
        if *topic0 != TEMPEST_SWAPPED_EVENT
            && *topic0 != TEMPEST_PAUSED_EVENT
            && *topic0 != TEMPEST_UNPAUSED_EVENT
            && *topic0 != TEMPEST_UPGRADED_EVENT
            && *topic0 != TEMPEST_OPEN_TAKER_ACCESS_EVENT
        {
            return None;
        }
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::TempestPropPool(pool) if pool.venue == log_address => Some(*pool_address),
                _ => None,
            })
            .collect();
        (!targets.is_empty()).then_some(targets)
    }

    /// Kipseli `quoteWrapper` emits its swap event for every USDC pair, while
    /// all pools share one vault. Route it to all Kipseli pools using that
    /// quoteWrapper so the pool(s) holding `tokenIn` record the same-block
    /// `used[tokenIn]` (USDC-swap events also reach the other pairs, which
    /// ignore them for used). Vault balances themselves come from ERC20
    /// `Transfer` (`resolve_vault_transfer_targets`), not from this event.
    /// The wrapper `Swapped` event is NOT routed: it misses direct
    /// propAMM/quoteWrapper swaps and would double-count alongside the
    /// quoteWrapper event / Transfer ledger.
    fn resolve_kipseli_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::kipseli_prop::{
            KIPSELI_BAD_PENALTY_SET_EVENT, KIPSELI_CURVE_SET_EVENT,
            KIPSELI_QUOTE_WRAPPER_SWAP_EVENT,
        };

        let topic0 = *topics.first()?;
        if topic0 == KIPSELI_QUOTE_WRAPPER_SWAP_EVENT {
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(pool_address, amm)| match amm.as_ref() {
                    AMM::KipseliPropPool(pool) if pool.quote_wrapper == log_address => {
                        Some(*pool_address)
                    }
                    _ => None,
                })
                .collect();
            return (!targets.is_empty()).then_some(targets);
        }

        if topic0 != KIPSELI_BAD_PENALTY_SET_EVENT && topic0 != KIPSELI_CURVE_SET_EVENT {
            return None;
        }
        let uses_adjuster = self.state.iter().any(|(_, amm)| {
            matches!(amm.as_ref(), AMM::KipseliPropPool(pool) if pool.adjuster == log_address)
        });
        if !uses_adjuster {
            return None;
        }
        if topic0 == KIPSELI_BAD_PENALTY_SET_EVENT {
            // Global across every base sharing this adjuster.
            return Some(
                self.state
                    .iter()
                    .filter_map(|(addr, amm)| {
                        matches!(amm.as_ref(), AMM::KipseliPropPool(pool) if pool.adjuster == log_address)
                            .then_some(*addr)
                    })
                    .collect(),
            );
        }
        // CurveSet token is indexed in topic1; only the pool with that base.
        let token = Address::from_word(*topics.get(1)?);
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(addr, amm)| match amm.as_ref() {
                AMM::KipseliPropPool(pool)
                    if pool.adjuster == log_address && pool.base_token() == token =>
                {
                    Some(*addr)
                }
                _ => None,
            })
            .collect();
        Some(targets)
    }

    /// Resolve GoliathAMM router `Swapped` events to the matching virtual pair
    /// pool. Goliath 的每个 pair 有独立 vault，但 `Swapped` 全部由同一个
    /// `GoliathAMM` router emit，必须按 topic 里的 tokenIn/tokenOut 找 pool；
    /// 不能只靠 `state.contains_key(log.address)`（key 是虚拟地址）。
    fn resolve_goliath_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::goliath_prop::GOLIATH_SWAPPED_EVENT;

        let topic0 = topics.first()?;
        if *topic0 != GOLIATH_SWAPPED_EVENT || topics.len() < 4 {
            return None;
        }
        let has_router = self.state.iter().any(|(_, amm)| {
            matches!(amm.as_ref(), AMM::GoliathPropPool(pool) if pool.goliath_address == log_address)
        });
        if !has_router {
            return None;
        }
        let token_in = Address::from_word(topics[2]);
        let token_out = Address::from_word(topics[3]);
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::GoliathPropPool(pool) if pool.goliath_address == log_address => {
                    let matches_pair = (pool.token0 == token_in && pool.token1 == token_out)
                        || (pool.token0 == token_out && pool.token1 == token_in);
                    matches_pair.then_some(*pool_address)
                }
                _ => None,
            })
            .collect();
        // router 命中但本 state 没有对应 pair：消费掉该 log，避免落入通用
        // topics[1] 解析分支（topic[1] 是 sender，不是 pool id）。
        Some(targets)
    }

    /// Resume Fermi Router `Swapped` / Oracle `PairActiveSet` logs to virtual
    /// pair pools. The emitters are router/oracle, never the StateSpace key.
    fn resolve_fermi_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::fermi_prop::{
            FERMI_PAIR_ACTIVE_SET_EVENT, FERMI_PAIR_UNREGISTERED_EVENT, FERMI_SWAPPED_EVENT,
        };

        let topic0 = *topics.first()?;
        if topic0 == FERMI_SWAPPED_EVENT {
            if topics.len() < 4 {
                return None;
            }
            let token_in = Address::from_word(topics[2]);
            let token_out = Address::from_word(topics[3]);
            let has_router = self.state.iter().any(|(_, amm)| {
                matches!(amm.as_ref(), AMM::FermiPropPool(pool) if pool.router_address == log_address)
            });
            if !has_router {
                return None;
            }
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(pool_address, amm)| match amm.as_ref() {
                    AMM::FermiPropPool(pool)
                        if pool.router_address == log_address
                            && ((pool.token_a == token_in && pool.token_b == token_out)
                                || (pool.token_a == token_out && pool.token_b == token_in)) =>
                    {
                        Some(*pool_address)
                    }
                    _ => None,
                })
                .collect();
            // 识别到所有 pool 的 router 就消费掉该 log（pair 不在本地也要
            // 终止分发，不能落到通用 topic[1] 解析分支）。
            return Some(targets);
        }

        if topic0 == FERMI_PAIR_ACTIVE_SET_EVENT || topic0 == FERMI_PAIR_UNREGISTERED_EVENT {
            if topics.len() < 3 {
                return None;
            }
            let base = Address::from_word(topics[1]);
            let quote = Address::from_word(topics[2]);
            let has_oracle = self.state.iter().any(|(_, amm)| {
                matches!(amm.as_ref(), AMM::FermiPropPool(pool) if pool.oracle_address == log_address)
            });
            if !has_oracle {
                return None;
            }
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(pool_address, amm)| match amm.as_ref() {
                    AMM::FermiPropPool(pool)
                        if pool.oracle_address == log_address
                            && ((pool.token_a == base && pool.token_b == quote)
                                || (pool.token_a == quote && pool.token_b == base)) =>
                    {
                        Some(*pool_address)
                    }
                    _ => None,
                })
                .collect();
            return Some(targets);
        }

        None
    }

    /// Vault token balances of Fermi / Kipseli are ERC20 balances; a Transfer is
    /// emitted by a token contract and can touch every pool containing that
    /// token whose vault is the from/to address. Both protocols share the
    /// Transfer topic, so one resolver must return the union of their targets
    /// (the dispatch chain is `else if`, not additive).
    fn resolve_vault_transfer_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        if *topics.first()? != crate::propamms::fermi_prop::ERC20_TRANSFER_EVENT {
            return None;
        }
        if topics.len() < 3 {
            return None;
        }
        let from = Address::from_word(topics[1]);
        let to = Address::from_word(topics[2]);
        let targets: Vec<Address> = self
            .state
            .iter()
            .filter_map(|(pool_address, amm)| match amm.as_ref() {
                AMM::FermiPropPool(pool)
                    if (pool.token_a == log_address || pool.token_b == log_address)
                        && (from == pool.vault_address || to == pool.vault_address) =>
                {
                    Some(*pool_address)
                }
                AMM::KipseliPropPool(pool)
                    if (pool.token0 == log_address || pool.token1 == log_address)
                        && (from == pool.vault || to == pool.vault) =>
                {
                    Some(*pool_address)
                }
                AMM::JoltPropPool(pool)
                    if (pool.token0 == log_address || pool.token1 == log_address)
                        && (from == pool.vault_address || to == pool.vault_address) =>
                {
                    Some(*pool_address)
                }
                AMM::TaurusFiPropPool(pool)
                    if (pool.token_base == log_address || pool.token_quote == log_address)
                        && (from == pool.vault || to == pool.vault) =>
                {
                    Some(*pool_address)
                }
                _ => None,
            })
            .collect();
        (!targets.is_empty()).then_some(targets)
    }

    /// Resolve MetaDEX03 Basic events emitted by non-pool contracts.
    ///
    /// - `SetCustomFee` is emitted by the fee module with the pool in topic1.
    /// - `SetDefaultFee` / `SetFeeModule` / `SetMevTaxModule` / `SetPauseState` /
    ///   `SetExactOutFeeQuoter` are emitted by the factory and apply to all Basic
    ///   pools using that factory.
    /// - `MultiplierSet` / `MinThresholdSet` / `BaseFeeFactorSet` are emitted by
    ///   the MEV tax module and apply to all Basic pools using that module.
    fn resolve_metadex_basic_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::amms::metadex_basic::ICustomFeeModule as BasicFeeModule;
        use crate::amms::metadex_basic::IMetadexBasicFactory as BasicFactory;
        use crate::amms::metadex_basic::IMetadexBasicMevTaxModule as BasicMevTax;

        let topic0 = topics.first()?;

        if *topic0 == BasicFeeModule::SetCustomFee::SIGNATURE_HASH {
            let pool_address = Address::from_word(*topics.get(1)?);
            let matches_module = matches!(
                self.state.get(&pool_address).map(Arc::as_ref),
                Some(AMM::MetadexBasicPool(pool)) if pool.fee_module == log_address
            );
            return matches_module.then(|| vec![pool_address]);
        }

        let is_factory_event = matches!(
            *topic0,
            BasicFactory::SetDefaultFee::SIGNATURE_HASH
                | BasicFactory::SetFeeModule::SIGNATURE_HASH
                | BasicFactory::SetMevTaxModule::SIGNATURE_HASH
                | BasicFactory::SetPauseState::SIGNATURE_HASH
                | BasicFactory::SetExactOutFeeQuoter::SIGNATURE_HASH
        );
        if is_factory_event {
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(address, amm)| match amm.as_ref() {
                    AMM::MetadexBasicPool(pool) if pool.factory == log_address => Some(*address),
                    _ => None,
                })
                .collect();
            return (!targets.is_empty()).then_some(targets);
        }

        let is_mev_event = matches!(
            *topic0,
            BasicMevTax::MultiplierSet::SIGNATURE_HASH
                | BasicMevTax::MinThresholdSet::SIGNATURE_HASH
                | BasicMevTax::BaseFeeFactorSet::SIGNATURE_HASH
        );
        if is_mev_event {
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(address, amm)| match amm.as_ref() {
                    AMM::MetadexBasicPool(pool) if pool.mev_tax_module == log_address => {
                        Some(*address)
                    }
                    _ => None,
                })
                .collect();
            return (!targets.is_empty()).then_some(targets);
        }

        None
    }

    /// Resolve MetaDEX03 Slipstream V3 events emitted by non-pool contracts.
    fn resolve_metadex_slipstream_v3_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::amms::metadex_slipstream_v3::IMetadexSlipstreamV3FactoryEvents as ClFactory;
        use crate::amms::metadex_slipstream_v3::IMetadexSlipstreamV3HookEvents as ClHook;

        let topic0 = topics.first()?;

        let per_pool_hook_event = matches!(
            *topic0,
            ClHook::CustomFeeSet::SIGNATURE_HASH
                | ClHook::FeeCapSet::SIGNATURE_HASH
                | ClHook::ScalingFactorSet::SIGNATURE_HASH
                | ClHook::DynamicFeeReset::SIGNATURE_HASH
                | ClHook::InitialFeeSet::SIGNATURE_HASH
                | ClHook::InitialFeeDisabled::SIGNATURE_HASH
        );
        if per_pool_hook_event {
            let pool_address = Address::from_word(*topics.get(1)?);
            let matches_hook = matches!(
                self.state.get(&pool_address).map(Arc::as_ref),
                Some(AMM::MetadexSlipstreamV3Pool(pool)) if pool.swap_hook == log_address
            );
            return matches_hook.then(|| vec![pool_address]);
        }

        let global_hook_event = matches!(
            *topic0,
            ClHook::DefaultScalingFactorSet::SIGNATURE_HASH
                | ClHook::DefaultFeeCapSet::SIGNATURE_HASH
                | ClHook::SecondsAgoSet::SIGNATURE_HASH
                | ClHook::MevTaxModuleSet::SIGNATURE_HASH
        );
        if global_hook_event {
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(address, amm)| match amm.as_ref() {
                    AMM::MetadexSlipstreamV3Pool(pool) if pool.swap_hook == log_address => {
                        Some(*address)
                    }
                    _ => None,
                })
                .collect();
            return (!targets.is_empty()).then_some(targets);
        }

        if *topic0 == ClFactory::PoolSwapHookChanged::SIGNATURE_HASH {
            let pool_address = Address::from_word(*topics.get(1)?);
            let matches_factory = matches!(
                self.state.get(&pool_address).map(Arc::as_ref),
                Some(AMM::MetadexSlipstreamV3Pool(pool)) if pool.factory == log_address
            );
            return matches_factory.then(|| vec![pool_address]);
        }

        if *topic0 == ClFactory::DefaultSwapHookChanged::SIGNATURE_HASH {
            let targets: Vec<Address> = self
                .state
                .iter()
                .filter_map(|(address, amm)| match amm.as_ref() {
                    AMM::MetadexSlipstreamV3Pool(pool) if pool.factory == log_address => {
                        Some(*address)
                    }
                    _ => None,
                })
                .collect();
            return (!targets.is_empty()).then_some(targets);
        }

        None
    }

    /// 解析 BinaryFi 事件（Swap / Update）命中的虚拟子池地址集合。
    ///
    /// 虚拟化后 StateSpace 中不再有真实地址 key：Swap 事件（topics[2]/topics[3] 为
    /// tokenIn/tokenOut）命中"暴露 pair 含任一交易资产"的虚拟子池；Update 事件
    /// （topics[1] 为全局 asset_idx）命中"暴露 pair 含该资产"的虚拟子池。
    /// 返回 None 表示非本 StateSpace 中 BinaryFi 部署的事件，交由其他分支解析。
    fn resolve_binaryfi_targets(
        &self,
        log_address: Address,
        topics: &[FixedBytes<32>],
    ) -> Option<Vec<Address>> {
        use crate::propamms::binaryfi_prop::{
            BINARYFI_FEE_ACCOUNT_EVENT, BINARYFI_FEE_EVENT, BINARYFI_SWAP_EVENT,
            BINARYFI_UPDATE_EVENT,
        };

        let mut instances: Vec<(
            Address,
            Option<(usize, usize)>,
            Vec<Address>,
            Address,
            Address,
            Address,
        )> = Vec::new();
        let mut has_pool_match = false;
        let mut has_engine_match = false;
        for (key, amm) in self.state.iter() {
            if let AMM::BinaryFiPropPool(p) = amm.as_ref() {
                has_pool_match |= p.pool_address == log_address;
                has_engine_match |= p.engine_address == log_address;
                let assets = p.assets.iter().map(|t| t.address).collect::<Vec<_>>();
                instances.push((
                    *key,
                    p.exposed_pair,
                    assets,
                    p.pool_address,
                    p.engine_address,
                    p.fee_recipient(),
                ));
            }
        }

        match topics.first() {
            Some(topic) if *topic == BINARYFI_SWAP_EVENT && has_pool_match && topics.len() >= 4 => {
                let token_in = Address::from_word(topics[2]);
                let token_out = Address::from_word(topics[3]);
                let targets = instances
                    .into_iter()
                    .filter_map(|(key, exposed, assets, pool_addr, _, _)| {
                        // 只命中本部署（同一 pool 地址）的虚拟子池，避免多部署串扰
                        if pool_addr != log_address {
                            return None;
                        }
                        let Some((a, b)) = exposed else {
                            return None;
                        };
                        // 共享金库是部署级：Swap 只要涉及本实例任一资产（含 USDT0
                        // 这类全局共享资产），就必须路由到该实例更新金库账本
                        // （reserves/buy_ladder_remaining）。费率锚定仍限本 pair，
                        // 由 sync() L1 内层守卫保证，不在此过滤。
                        let touches = match (assets.get(a), assets.get(b)) {
                            (Some(ta), Some(tb)) => {
                                ta == &token_in
                                    || tb == &token_in
                                    || ta == &token_out
                                    || tb == &token_out
                            }
                            _ => false,
                        };
                        touches.then_some(key)
                    })
                    .collect();
                Some(targets)
            }
            Some(topic)
                if *topic == BINARYFI_UPDATE_EVENT && has_engine_match && topics.len() >= 2 =>
            {
                let asset_idx = U256::from_be_bytes(topics[1].0).to::<usize>();
                let targets = instances
                    .into_iter()
                    .filter_map(|(key, exposed, _, _, engine_addr, _)| {
                        // 只命中本部署（同一 engine 地址）的虚拟子池，避免多部署串扰
                        if engine_addr != log_address {
                            return None;
                        }
                        match exposed {
                            Some((a, b)) if a == asset_idx || b == asset_idx => Some(key),
                            _ => None,
                        }
                    })
                    .collect();
                Some(targets)
            }
            // 引擎 FeeUpdated 事件（topics.len()==1，data 前 32 字节 = 新 fee ppm）：
            // 全局费率变更，同一 engine 的全部虚拟子池一起更新（AsyncUpdate
            // 重拉快照时按各自 fee_recipient 校正 per-account 覆盖）。
            Some(topic) if *topic == BINARYFI_FEE_EVENT && has_engine_match => {
                let targets = instances
                    .into_iter()
                    .filter_map(|(key, _, _, _, engine_addr, _)| {
                        (engine_addr == log_address).then_some(key)
                    })
                    .collect();
                Some(targets)
            }
            // 引擎黑名单事件（BlacklistSet(account, status)，topic1 = 账户，
            // data = bool）：拉黑/解除拉黑都会发该事件，被拉黑账户 getFee=1e6、
            // quote 全 0。仅费率生效账户（fee_recipient，实际执行合约）==
            // 事件账户 的实例路由（触发 AsyncUpdate 重拉该账户口径快照）。
            Some(topic)
                if *topic == BINARYFI_FEE_ACCOUNT_EVENT
                    && has_engine_match
                    && topics.len() >= 2 =>
            {
                let account = Address::from_word(topics[1]);
                let targets = instances
                    .into_iter()
                    .filter_map(|(key, _, _, _, engine_addr, fee_recipient)| {
                        (engine_addr == log_address && fee_recipient == account).then_some(key)
                    })
                    .collect();
                Some(targets)
            }
            _ => None,
        }
    }

    pub fn sync(
        &mut self,
        logs: &[Log],
    ) -> Result<(Vec<Address>, Vec<Address>, Vec<Address>), StateSpaceError> {
        // 处理流程：
        // 1) 调用方保证 logs 已按 (block_number, transaction_index, log_index) 有序
        // 2) 逐条应用 log 到对应池子的本地状态
        if logs.is_empty() {
            return Ok((vec![], vec![], vec![]));
        }

        let latest = self.realtime_head.load(Ordering::Relaxed);

        // We do not check for reorgs here using block numbers because partitioned log subscriptions
        // (chunking) can cause logs to arrive out of order or in interleaved batches.
        // A "late" batch from one chunk is not a reorg of the chain.
        // We rely on:
        // 1. Per-AMM `last_synced_block` checks to prevent rewinding individual pools.
        // 2. The maintenance coverage scheduler + canonical reconcile path to repair drift/discrepancies.
        // 3. The `needs_resync` set to handle syncs that fail due to insufficient data (e.g. Curve V1 RemoveLiquidityOne)

        let mut affected_amms = HashSet::new();
        let mut needs_resync = HashSet::new();
        let mut needs_async_update = HashSet::new();
        let mut max_processed_block = latest;

        for log in logs {
            let log_block_number = log
                .block_number
                .ok_or(StateSpaceError::MissingBlockNumber)?;

            // Track the latest block info seen in this batch
            if log_block_number > max_processed_block {
                max_processed_block = log_block_number;
            }

            let address = log.address();
            let direct_hit = self.state.contains_key(&address);

            let mut target_addresses: Vec<Address> = Vec::new();
            if direct_hit {
                target_addresses.push(address);
            } else if let Some(bopamm_targets) = self.resolve_bopamm_targets(address, log.topics())
            {
                target_addresses.extend(bopamm_targets);
            } else if let Some(goliath_targets) =
                self.resolve_goliath_targets(address, log.topics())
            {
                target_addresses.extend(goliath_targets);
            } else if let Some(taurusfi_targets) =
                self.resolve_taurusfi_targets(address, log.topics())
            {
                target_addresses.extend(taurusfi_targets);
            } else if let Some(stelaxis_targets) =
                self.resolve_stelaxis_targets(address, log.topics())
            {
                // venue 是 Paused/Unpaused 的 emitter；StateSpace key 是虚拟子池地址。
                target_addresses.extend(stelaxis_targets);
            } else if let Some(tempest_targets) =
                self.resolve_tempest_targets(address, log.topics())
            {
                target_addresses.extend(tempest_targets);
            } else if let Some(kipseli_targets) =
                self.resolve_kipseli_targets(address, log.topics())
            {
                target_addresses.extend(kipseli_targets);
            } else if let Some(fermi_targets) = self.resolve_fermi_targets(address, log.topics()) {
                target_addresses.extend(fermi_targets);
            } else if let Some(vault_transfer_targets) =
                self.resolve_vault_transfer_targets(address, log.topics())
            {
                target_addresses.extend(vault_transfer_targets);
            } else if let Some(metadex_basic_targets) =
                self.resolve_metadex_basic_targets(address, log.topics())
            {
                target_addresses.extend(metadex_basic_targets);
            } else if let Some(metadex_slipstream_targets) =
                self.resolve_metadex_slipstream_v3_targets(address, log.topics())
            {
                target_addresses.extend(metadex_slipstream_targets);
            } else if log.topics().len() == 1 {
                // 单 topic 事件（如 BinaryFi FeeUpdated）：非池地址直命中，
                // 需单独尝试 BinaryFi engine 事件路由（Update/Swap 均在 >=2 分支）
                if Some(address) == balancer_v3::get_vault_address(self.chain_id)
                    && log.topics()[0] == balancer_v3::VAULT_PAUSED_STATE_CHANGED_SIGNATURE
                {
                    target_addresses.extend(self.state.iter().filter_map(|(pool_address, amm)| {
                        match amm.as_ref() {
                            AMM::BalancerV3Pool(pool) if pool.vault_address == address => {
                                Some(*pool_address)
                            }
                            _ => None,
                        }
                    }));
                } else if let Some(binaryfi_targets) =
                    self.resolve_binaryfi_targets(address, log.topics())
                {
                    target_addresses.extend(binaryfi_targets);
                }
            } else if log.topics().len() >= 2 {
                if Some(address) == get_liquidity_layer(self.chain_id) {
                    let pool_address = Address::from_word(log.topics()[1]);
                    if matches!(
                        self.state.get(&pool_address).map(Arc::as_ref),
                        Some(AMM::FluidDexPool(_))
                    ) {
                        target_addresses.push(pool_address);
                    }
                    // Liquidity Layer is shared by every Fluid protocol: an
                    // operate() by any user on a token held by Fluid DEX pools
                    // changes the token-global totals / utilization, which the
                    // pools model in real time. Broadcast the event to every
                    // pool referencing the token via the reversed index (the
                    // operating pool itself is already routed above via
                    // topics[1]).
                    if log.topics().len() >= 3
                        && log.topics()[0]
                            == crate::amms::fluid_dex::liquidity_log_operate_signature()
                    {
                        let token = Address::from_word(log.topics()[2]);
                        for candidate in self.fluid_liquidity_pools_for(address, token) {
                            if *candidate != pool_address {
                                target_addresses.push(*candidate);
                            }
                        }
                    }
                } else if Some(address) == balancer_v2::get_vault_address(self.chain_id) {
                    // Balancer V2: poolId is in topics[1]
                    // The first 20 bytes of poolId is the pool address, which is used as the key in StateSpace
                    let pool_id = log.topics()[1];
                    let pool_address = Address::from_slice(&pool_id.as_slice()[0..20]);
                    if matches!(
                        self.state.get(&pool_address).map(Arc::as_ref),
                        Some(AMM::BalancerV2Pool(p)) if p.pool_id == pool_id
                    ) {
                        target_addresses.push(pool_address);
                    }
                } else if Some(address) == balancer_v3::get_vault_address(self.chain_id) {
                    // Balancer V3: pool address is in topics[1]
                    let pool_address = Address::from_word(log.topics()[1]);
                    if matches!(
                        self.state.get(&pool_address).map(Arc::as_ref),
                        Some(AMM::BalancerV3Pool(pool)) if pool.vault_address == address
                    ) {
                        target_addresses.push(pool_address);
                    }
                } else if let Some(elfomo_targets) =
                    self.resolve_elfomo_targets(address, log.topics(), log.data().data.as_ref())
                {
                    target_addresses.extend(elfomo_targets);
                } else if let Some(binaryfi_targets) =
                    self.resolve_binaryfi_targets(address, log.topics())
                {
                    target_addresses.extend(binaryfi_targets);
                } else if let Some(pool_address) =
                    self.resolve_slipstream_fee_event_pool(log.topics())
                {
                    target_addresses.push(pool_address);
                } else {
                    let pool_id = log.topics()[1];
                    let virtual_address = Address::from_slice(&pool_id.as_slice()[0..20]);
                    match self.state.get(&virtual_address).map(Arc::as_ref) {
                        Some(AMM::UniswapV4Pool(p)) if p.manager_address == address => {
                            target_addresses.push(virtual_address)
                        }
                        Some(AMM::PancakeInfinityPool(p)) if p.manager_address == address => {
                            target_addresses.push(virtual_address)
                        }
                        _ => {}
                    }
                }
            } else if log.topics().is_empty()
                && Some(address) == ekubo::get_core_address(self.chain_id)
            {
                // Ekubo Log0 events: no topics, pool_id is at data[20..52]
                let data = log.data().data.as_ref();
                if data.len() >= 52 {
                    let pool_id = FixedBytes::<32>::from_slice(&data[20..52]);
                    // Ekubo uses the first 20 bytes of pool_id as the virtual address key in StateSpace
                    let virtual_address = Address::from_slice(&pool_id.as_slice()[0..20]);

                    if matches!(
                        self.state.get(&virtual_address).map(Arc::as_ref),
                        Some(AMM::EkuboPool(p)) if p.pool_id == pool_id
                    ) {
                        target_addresses.push(virtual_address);
                    }
                }
            }

            for pool_address in self.resolve_algebra_plugin_event_pools(address, log.topics()) {
                if !target_addresses.contains(&pool_address) {
                    target_addresses.push(pool_address);
                }
            }

            if target_addresses.is_empty() {
                continue;
            }

            for target_address in target_addresses {
                let Some(amm) = self.get_mut_cow(&target_address) else {
                    continue;
                };

                // 如果 log 区块小于已同步区块，跳过（幂等性）
                if log_block_number < amm.last_synced_block() {
                    continue;
                }

                match amm.sync(log) {
                    Ok(action) => {
                        amm.set_last_synced_block(log_block_number);
                        affected_amms.insert(target_address);

                        match action {
                            SyncAction::None => {}
                            SyncAction::AsyncUpdate => {
                                needs_async_update.insert(target_address);
                            }
                            SyncAction::Resync => {
                                needs_resync.insert(target_address);
                            }
                        }
                    }

                    Err(e) => {
                        error!(target: "state_space::sync", ?address, ?log_block_number, "Failed to sync AMM with log: {}", e);
                        if let Some(tx_hash) = log.transaction_hash {
                            error!(target: "state_space::sync", ?target_address, ?tx_hash, "Marking AMM for resync after sync error");
                        }
                        needs_resync.insert(target_address);
                    }
                }
            }
        }

        if affected_amms.iter().any(|addr| {
            matches!(
                self.state.get(addr).map(Arc::as_ref),
                Some(AMM::CurveLegacyPool(_))
            )
        }) {
            self.rebuild_curve_legacy_meta_views();
        }

        // Update realtime head internally to ensure consistency with state lock
        if max_processed_block > latest {
            self.realtime_head
                .store(max_processed_block, Ordering::Relaxed);
        }

        Ok((
            affected_amms.into_iter().collect(),
            needs_resync.into_iter().collect(),
            needs_async_update.into_iter().collect(),
        ))
    }

    /// 应用 caliber 报价更新事件（XLayer flashblocks 原始交易驱动）。
    ///
    /// 与 `sync()` 同锁调用；块内按 `tx_index` 排序（EVM 语义：后者覆盖前者），
    /// `pairId + 合约地址 → virtual_address` 路由，命中本地池子后
    /// `apply_batch_update` 增量刷新 field0/field1/deadline。
    /// pairId 不在本地 / 块号落后于池子已同步块 → 静默跳过（对账兜底）。
    fn apply_caliber_updates(
        &mut self,
        updates: &[CaliberTxEvent],
        block_num: u64,
    ) -> Vec<Address> {
        if updates.is_empty() {
            return vec![];
        }

        let mut sorted: Vec<&CaliberTxEvent> = updates.iter().collect();
        sorted.sort_by_key(|u| u.tx_index);

        let mut affected_set = HashSet::new();
        for event in sorted {
            let virtual_address =
                CaliberPropPool::virtual_address_from_pair_id(event.update.pair_id, event.contract);
            let Some(amm) = self.get_mut_cow(&virtual_address) else {
                continue;
            };
            let AMM::CaliberPropPool(pool) = amm else {
                continue;
            };
            // 幂等/回补语义（2026-09-09 事故 70170894 取证）：事件块号落后于
            // last_synced_block（可能被后续 swap 事件推高）时，仅当该事件
            // 新于最近一次已应用的报价更新水位才允许补账——实时流漏掉的
            // 尾部 batchUpdate 因此可被后续重投/回补应用；其余旧事件一律
            // 跳过（防回卷）。池子内部水位保证同一事件重复到达幂等。
            if block_num < pool.last_synced_block()
                && !pool.accepts_price_update(block_num, event.tx_index)
            {
                continue;
            }
            pool.apply_batch_update(&event.update, block_num, event.tx_index);
            affected_set.insert(virtual_address);
        }
        affected_set.into_iter().collect()
    }

    /// 应用 caliber swap 事件（XLayer flashblocks 日志驱动实时消费同步）。
    ///
    /// 与 `apply_caliber_updates` 同锁调用；块内按 `tx_index` 排序
    /// （EVM 语义：后者覆盖前者），`pairId + 合约地址 → virtual_address`
    /// 路由，命中本地池子后 `apply_chain_swap` 增量更新储备 + pos
    /// （ladder 消费）。pairId 不在本地 / 块号落后于池子已同步块 →
    /// 静默跳过（对账兜底）。
    fn apply_caliber_swaps(&mut self, swaps: &[CaliberSwapEvent], block_num: u64) -> Vec<Address> {
        if swaps.is_empty() {
            return vec![];
        }

        let mut sorted: Vec<&CaliberSwapEvent> = swaps.iter().collect();
        sorted.sort_by_key(|s| s.tx_index);

        let mut affected_set = HashSet::new();
        for event in sorted {
            let virtual_address =
                CaliberPropPool::virtual_address_from_pair_id(event.pair_id, event.contract);
            let Some(amm) = self.get_mut_cow(&virtual_address) else {
                continue;
            };
            let AMM::CaliberPropPool(pool) = amm else {
                continue;
            };
            // 幂等保护：与 sync() 相同语义，禁止回卷池子状态
            if block_num < pool.last_synced_block() {
                continue;
            }
            pool.apply_chain_swap(event, block_num);
            affected_set.insert(virtual_address);
        }
        affected_set.into_iter().collect()
    }

    /// 应用 ElfomoFi 池的 raw-tx 状态更新（本地直算通道，零 RPC）。
    ///
    /// 与 `apply_caliber_updates` 同锁调用；块内按 `tx_index` 排序，按
    /// `pool_address` 路由。两条 calldata 通道都作用于同一份"读时纯函数"模型：
    /// - `seed = Some(a)` → `apply_price_seed`（价格种子）；
    /// - `profile = Some((key, word))` → 仅当 `key` 等于本池的 `ladder.profile_key`
    ///   时 `apply_band_profile`（逐档宽度/偏离表）。
    ///
    /// 命中后用**本地金库余额**重算整本 orderbook（逐位一致）。池子不在本地 /
    /// 块号落后于池子已同步块 → 静默跳过（对账兜底）。
    fn apply_elfomo_updates(&mut self, updates: &[ElfomoTxEvent], block_num: u64) -> Vec<Address> {
        if updates.is_empty() {
            return vec![];
        }

        let mut sorted: Vec<&ElfomoTxEvent> = updates.iter().collect();
        sorted.sort_by_key(|u| u.tx_index);

        let mut affected_set = HashSet::new();
        for event in sorted {
            let Some(amm) = self.get_mut_cow(&event.pool) else {
                continue;
            };
            let AMM::ElfomoFiPropPool(pool) = amm else {
                continue;
            };
            // 幂等保护：与 sync() 相同语义，禁止回卷池子状态
            if block_num < pool.last_synced_block() {
                continue;
            }
            if let Some(seed) = event.seed {
                pool.apply_price_seed(seed, block_num);
                affected_set.insert(event.pool);
            }
            if let Some((key, word)) = event.profile {
                if key == U256::from(pool.ladder.profile_key) {
                    pool.apply_band_profile(word, block_num);
                    affected_set.insert(event.pool);
                }
            }
        }
        affected_set.into_iter().collect()
    }

    /// Elfomo 种子覆盖率自证：**块边界**调用（flashblocks `index == 0`），零 RPC。
    ///
    /// 每个已注册的 Elfomo 池各自收口上一块：上一块没有 raw-tx 种子就累计缺失块数，
    /// 连续达到阈值由池内发一次 `error`（见 `ElfomoFiPropPool::observe_block`）。
    /// 这是"提取通道静默失效"的唯一自证信号——失效时 `elfomo_updates` 为空，
    /// 上层会直接跳过该 payload，没有任何其他路径能察觉价格种子已经断供。
    pub(super) fn observe_elfomo_seed_coverage(&mut self, block: u64) {
        let pools: Vec<Address> = self
            .state
            .iter()
            .filter(|(_, amm)| matches!(amm.as_ref(), AMM::ElfomoFiPropPool(_)))
            .map(|(addr, _)| *addr)
            .collect();
        for addr in pools {
            if let Some(AMM::ElfomoFiPropPool(pool)) = self.get_mut_cow(&addr) {
                pool.observe_block(block);
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SerializableStateSpace {
    pub state: HashMap<Address, AMM>,
    #[serde(default)]
    pub realtime_head: u64,
    #[serde(default)]
    pub canonical_head: u64,
}

impl From<StateSpace> for SerializableStateSpace {
    fn from(ss: StateSpace) -> Self {
        Self {
            state: ss
                .state
                .into_iter()
                .map(|(address, amm)| (address, amm.as_ref().clone()))
                .collect(),
            realtime_head: ss.realtime_head.load(Ordering::Relaxed),
            canonical_head: ss.canonical_head.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amms::{algebra_integral::AlgebraIntegralPool, uniswap_v2::UniswapV2Pool};
    use alloy::primitives::{address, Bytes, FixedBytes, LogData};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    fn make_v2_amm(pool_address: Address, last_synced_block: u64) -> AMM {
        let mut amm = AMM::UniswapV2Pool(UniswapV2Pool::new(pool_address));
        amm.set_last_synced_block(last_synced_block);
        amm
    }

    fn make_test_log(
        tx_hash: Option<B256>,
        log_index: Option<u64>,
        topics: Vec<FixedBytes<32>>,
        data: Vec<u8>,
    ) -> Log {
        let Some(log_data) = LogData::new(topics, Bytes::from(data)) else {
            panic!("failed to build test log data");
        };

        Log {
            inner: alloy::primitives::Log {
                address: address!("3333333333333333333333333333333333333333"),
                data: log_data,
            },
            block_hash: None,
            block_number: Some(123),
            block_timestamp: Some(1),
            transaction_hash: tx_hash,
            transaction_index: Some(0),
            log_index,
            removed: false,
        }
    }

    #[test]
    fn bloom_prefilter_address_only_matches() {
        let address = address!("1111111111111111111111111111111111111111");
        let mut bloom = Bloom::ZERO;
        bloom.accrue(BloomInput::Raw(address.as_slice()));

        let chunk = LogQueryChunk {
            addresses: vec![address],
            mode: QueryMode::AddressOnly,
        };

        assert!(StateSpaceManager::<(), ()>::bloom_maybe_has_relevant_logs(
            &bloom, &chunk
        ));
    }

    #[test]
    fn bloom_prefilter_topic_filtered_requires_topic_hit() {
        let address = address!("2222222222222222222222222222222222222222");
        let hit_topic = FixedBytes::<32>::from([0x11u8; 32]);
        let miss_topic = FixedBytes::<32>::from([0x22u8; 32]);

        let mut bloom = Bloom::ZERO;
        bloom.accrue(BloomInput::Raw(address.as_slice()));
        bloom.accrue(BloomInput::Raw(hit_topic.as_slice()));

        let hit_chunk = LogQueryChunk {
            addresses: vec![address],
            mode: QueryMode::TopicFiltered(vec![hit_topic]),
        };

        let miss_chunk = LogQueryChunk {
            addresses: vec![address],
            mode: QueryMode::TopicFiltered(vec![miss_topic]),
        };

        assert!(StateSpaceManager::<(), ()>::bloom_maybe_has_relevant_logs(
            &bloom, &hit_chunk
        ));
        assert!(!StateSpaceManager::<(), ()>::bloom_maybe_has_relevant_logs(
            &bloom,
            &miss_chunk
        ));
    }

    #[test]
    fn bsc_full_block_local_filter_matches_chunked_semantics() {
        let pool_a = address!("1111111111111111111111111111111111111111");
        let pool_b = address!("2222222222222222222222222222222222222222");
        let addr_only = address!("4444444444444444444444444444444444444444");
        let sync_topic = FixedBytes::<32>::from([0x01u8; 32]);
        let other_topic = FixedBytes::<32>::from([0x02u8; 32]);

        let chunks = vec![
            LogQueryChunk {
                addresses: vec![pool_a, pool_b],
                mode: QueryMode::TopicFiltered(vec![sync_topic]),
            },
            LogQueryChunk {
                addresses: vec![addr_only],
                mode: QueryMode::AddressOnly,
            },
        ];

        let make_log = |addr: Address, topic: FixedBytes<32>| Log {
            inner: alloy::primitives::Log {
                address: addr,
                data: LogData::new(vec![topic], Bytes::new()).unwrap(),
            },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(0),
            removed: false,
        };

        let logs = vec![
            make_log(pool_a, sync_topic),
            make_log(pool_a, other_topic),
            make_log(pool_b, sync_topic),
            make_log(addr_only, other_topic),
            make_log(
                address!("5555555555555555555555555555555555555555"),
                sync_topic,
            ),
        ];

        let filtered = StateSpaceManager::<(), ()>::filter_logs_for_chunks(logs, &chunks);

        // pool_a+other_topic 必须被过滤（topic 不在全局联合，与 chunked 语义一致）
        assert_eq!(filtered.len(), 3);
        assert!(filtered.iter().all(|l| {
            l.address() == pool_a || l.address() == pool_b || l.address() == addr_only
        }));
        assert!(!filtered
            .iter()
            .any(|l| { l.address() == pool_a && l.topics().first() == Some(&other_topic) }));
        // AddressOnly 地址任意 topic 保留
        assert!(filtered
            .iter()
            .any(|l| l.address() == addr_only && l.topics().first() == Some(&other_topic)));
    }

    /// EIP-7708：Arc 系统 emitter 发的 **18 位** `Transfer` 与 ERC-20 USDC 的 6 位
    /// `Transfer` 共用 topic0。全局 topic union 里已经有 `Transfer`（fermi），
    /// 所以唯一把它挡在池子之外的是 chunk 的**地址**约束——本用例固化这一点。
    #[test]
    fn arc_system_emitter_transfer_never_reaches_pools() {
        let usdc_pool = address!("1111111111111111111111111111111111111111");
        let user = address!("2222222222222222222222222222222222222222");
        let transfer_topic = crate::core::fot::ERC20_TRANSFER_SIG;

        let chunks = vec![LogQueryChunk::new(
            vec![usdc_pool],
            QueryMode::TopicFiltered(vec![transfer_topic]),
        )];

        let make_transfer = |token: Address, from: Address, to: Address, value: U256| Log {
            inner: alloy::primitives::Log {
                address: token,
                data: LogData::new(
                    vec![transfer_topic, from.into_word(), to.into_word()],
                    Bytes::from(value.to_be_bytes::<32>().to_vec()),
                )
                .unwrap(),
            },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: None,
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(0),
            removed: false,
        };

        // 同一笔"用户付 USDC 给池子"：系统 emitter 的 18 位日志 + USDC 合约的 6 位日志。
        let emitter_log = make_transfer(
            ARC_SYSTEM_EMITTER,
            user,
            usdc_pool,
            U256::from(1_000_000_000_000_000_000u64),
        );
        let erc20_log = make_transfer(usdc_pool, user, usdc_pool, U256::from(1_000_000u64));

        let filtered = StateSpaceManager::<(), ()>::filter_logs_for_chunks(
            vec![emitter_log, erc20_log],
            &chunks,
        );

        assert_eq!(
            filtered.len(),
            1,
            "只有 USDC 合约自身那条 6 位日志可进入 apply"
        );
        assert_eq!(filtered[0].address(), usdc_pool);
    }

    /// 空地址集不允许构造：`Filter::address(vec![])` 会被节点当成**无地址约束**
    /// （全链扫描），在 Arc 上等于把所有 EIP-7708 原生 USDC `Transfer` 拉回来。
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "non-empty address set")]
    fn log_query_chunk_rejects_empty_address_set() {
        let _ = LogQueryChunk::new(vec![], QueryMode::AddressOnly);
    }

    #[test]
    fn log_query_chunk_address_scope_flag() {
        let addr = address!("1111111111111111111111111111111111111111");
        assert!(LogQueryChunk::new(vec![addr], QueryMode::AddressOnly).is_address_scoped());
    }

    #[test]
    fn backfill_window_size_is_chain_specific() {
        assert_eq!(
            StateSpaceManager::<(), ()>::backfill_window_size(42161),
            200
        );
        assert_eq!(StateSpaceManager::<(), ()>::backfill_window_size(8453), 100);
        assert_eq!(StateSpaceManager::<(), ()>::backfill_window_size(196), 100);
        assert_eq!(StateSpaceManager::<(), ()>::backfill_window_size(56), 300);
        assert_eq!(StateSpaceManager::<(), ()>::backfill_window_size(1), 50);
        assert_eq!(StateSpaceManager::<(), ()>::backfill_window_size(10), 50);
        // Arc ~0.5s 块：1000 块 ≈ 8 分钟历史（默认 50 块只有 25 秒，重连补拉窗口过小）。
        // testnet 与 mainnet 必须同档，避免主网上线后漏配。
        assert_eq!(
            StateSpaceManager::<(), ()>::backfill_window_size(5042002),
            1000
        );
        assert_eq!(
            StateSpaceManager::<(), ()>::backfill_window_size(5042),
            1000
        );
    }

    #[test]
    fn robinhood_realtime_source_resolves_to_logs_push() {
        // Auto：Robinhood 从 ArbitrumFeedPull 切到 logs push（provider pubsub）。
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(4663, &RealtimeSyncSource::Auto),
            SelectedRealtimeSource::LogsPush
        ));
        // 显式配置同路径；Arbitrum 仍走 sequencer feed，不受影响。
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(
                4663,
                &RealtimeSyncSource::RobinhoodLogsPush
            ),
            SelectedRealtimeSource::LogsPush
        ));
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(42161, &RealtimeSyncSource::Auto),
            SelectedRealtimeSource::ArbitrumFeedPull
        ));
    }

    /// Arc 支持面单点固化（放开哪些协议 = 显式决定，改动必须过这里）。
    ///
    /// - Uniswap V2/V3/V4：不覆写 `supported_chains()`（= 默认 `None`，不按链过滤）
    ///   ⇒ 本来就对所有链开放，**不要**为了"加 Arc"把默认值改成显式列表，
    ///   那会静默收窄其他链（Optimism/Polygon/未来新链）的支持面。
    /// - CurveNG：显式列表，必须含 Arc testnet + mainnet。
    #[test]
    fn arc_support_surface_is_explicit() {
        let addr = address!("1111111111111111111111111111111111111111");

        let chain_agnostic: Vec<AMM> = vec![
            AMM::UniswapV2Pool(crate::amms::uniswap_v2::UniswapV2Pool::new(addr)),
            AMM::UniswapV3Pool(crate::amms::uniswap_v3::UniswapV3Pool::new(addr)),
            AMM::UniswapV4Pool(crate::amms::uniswap_v4::UniswapV4Pool::default()),
        ];
        for amm in &chain_agnostic {
            assert!(
                amm.supported_chains().is_none(),
                "{:?} 不应收窄支持链：默认 None 才对 Arc 开放",
                amm.variant()
            );
        }

        let curve_ng = AMM::CurveNGPool(crate::amms::curve_ng::CurveNGPool::new(
            addr,
            crate::amms::curve_ng::CurveNGPoolType::StableSwap,
        ));
        let supported = curve_ng
            .supported_chains()
            .expect("CurveNG 必须显式声明支持链");
        assert!(
            supported.contains(&5042),
            "Arc mainnet 必须在 CurveNG 支持链内"
        );
        assert!(
            supported.contains(&5042002),
            "Arc testnet 必须在 CurveNG 支持链内"
        );
    }

    #[test]
    fn arc_realtime_source_resolves_to_new_heads_pull() {
        // Arc：无 pending 通道（节点层 -32001）、无 flashblock，且进块即终局，
        // 所以 Auto 落通用 NewHeadsPull（块边界 = apply 边界）。
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(
                5042002,
                &RealtimeSyncSource::Auto
            ),
            SelectedRealtimeSource::NewHeadsPull
        ));
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(
                5042002,
                &RealtimeSyncSource::WsLogs
            ),
            SelectedRealtimeSource::NewHeadsPull
        ));
        // mainnet 5042 同路径（主网未上线，先固化语义）。
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(5042, &RealtimeSyncSource::Auto),
            SelectedRealtimeSource::NewHeadsPull
        ));
    }

    #[test]
    fn bsc_realtime_source_resolves_to_new_heads_pull() {
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(56, &RealtimeSyncSource::Auto),
            SelectedRealtimeSource::NewHeadsPull
        ));
        // 显式配置仍走旧 logs-push 路径（向后兼容，生产未使用）。
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(
                56,
                &RealtimeSyncSource::BscMainnetLogsPush
            ),
            SelectedRealtimeSource::BscLogsPush
        ));
        assert!(matches!(
            StateSpaceManager::<(), ()>::resolve_realtime_source(1, &RealtimeSyncSource::Auto),
            SelectedRealtimeSource::NewHeadsPull
        ));
    }

    #[test]
    fn slipstream_custom_fee_event_routes_to_pool_topic1() {
        let pool_address = address!("b2cc224c1c9fee385f8ad6a55b4d94e92359dc59");
        let mut state = StateSpace::default();
        state.insert_amm(AMM::AerodromeSlipstreamPool(
            crate::amms::aerodrome_slipstream::AerodromeSlipstreamPool::new(pool_address),
        ));

        let topics = vec![
            ICustomFeeModule::CustomFeeSet::SIGNATURE_HASH,
            pool_address.into_word(),
        ];

        assert_eq!(
            state.resolve_slipstream_fee_event_pool(&topics),
            Some(pool_address)
        );
    }

    #[test]
    fn slipstream_custom_fee_event_ignores_unknown_pool() {
        let pool_address = address!("b2cc224c1c9fee385f8ad6a55b4d94e92359dc59");
        let state = StateSpace::default();
        let topics = vec![
            ICustomFeeModule::CustomFeeSet::SIGNATURE_HASH,
            pool_address.into_word(),
        ];

        assert_eq!(state.resolve_slipstream_fee_event_pool(&topics), None);
    }

    #[test]
    fn metadex_basic_custom_fee_event_routes_to_pool() {
        let pool_address = address!("1111111111111111111111111111111111111111");
        let fee_module = address!("2222222222222222222222222222222222222222");
        let mut state = StateSpace::default();
        let mut pool = crate::amms::metadex_basic::MetadexBasicPool::new(pool_address);
        pool.fee_module = fee_module;
        state.insert_amm(AMM::MetadexBasicPool(pool));

        let topics = vec![
            crate::amms::metadex_basic::ICustomFeeModule::SetCustomFee::SIGNATURE_HASH,
            pool_address.into_word(),
        ];
        assert_eq!(
            state.resolve_metadex_basic_targets(fee_module, &topics),
            Some(vec![pool_address])
        );
        assert_eq!(
            state.resolve_metadex_basic_targets(
                address!("3333333333333333333333333333333333333333"),
                &topics
            ),
            None
        );
    }

    #[test]
    fn metadex_basic_factory_event_routes_to_all_pools_of_factory() {
        let factory = address!("4444444444444444444444444444444444444444");
        let pool_a = address!("1111111111111111111111111111111111111111");
        let pool_b = address!("2222222222222222222222222222222222222222");
        let other_pool = address!("3333333333333333333333333333333333333333");
        let other_factory = address!("5555555555555555555555555555555555555555");

        let mut state = StateSpace::default();
        for (address, f) in [
            (pool_a, factory),
            (pool_b, factory),
            (other_pool, other_factory),
        ] {
            let mut pool = crate::amms::metadex_basic::MetadexBasicPool::new(address);
            pool.factory = f;
            state.insert_amm(AMM::MetadexBasicPool(pool));
        }

        let topics =
            vec![crate::amms::metadex_basic::IMetadexBasicFactory::SetDefaultFee::SIGNATURE_HASH];
        let mut targets = state
            .resolve_metadex_basic_targets(factory, &topics)
            .expect("factory event should route to Basic pools");
        targets.sort();
        let mut expected = vec![pool_a, pool_b];
        expected.sort();
        assert_eq!(targets, expected);
    }

    #[test]
    fn metadex_slipstream_hook_config_events_route() {
        use crate::amms::metadex_slipstream_v3::{
            IMetadexSlipstreamV3FactoryEvents, IMetadexSlipstreamV3HookEvents,
            MetadexSlipstreamV3Pool,
        };

        let pool_address = address!("1111111111111111111111111111111111111111");
        let hook = address!("2222222222222222222222222222222222222222");
        let factory = address!("3333333333333333333333333333333333333333");
        let mut state = StateSpace::default();
        let mut pool = MetadexSlipstreamV3Pool::new(pool_address);
        pool.swap_hook = hook;
        pool.factory = factory;
        state.insert_amm(AMM::MetadexSlipstreamV3Pool(pool));

        let custom_topics = vec![
            IMetadexSlipstreamV3HookEvents::CustomFeeSet::SIGNATURE_HASH,
            pool_address.into_word(),
        ];
        assert_eq!(
            state.resolve_metadex_slipstream_v3_targets(hook, &custom_topics),
            Some(vec![pool_address])
        );
        assert_eq!(
            state.resolve_metadex_slipstream_v3_targets(factory, &custom_topics),
            None
        );

        let global_topics = vec![IMetadexSlipstreamV3HookEvents::SecondsAgoSet::SIGNATURE_HASH];
        assert_eq!(
            state.resolve_metadex_slipstream_v3_targets(hook, &global_topics),
            Some(vec![pool_address])
        );

        let factory_topics =
            vec![IMetadexSlipstreamV3FactoryEvents::DefaultSwapHookChanged::SIGNATURE_HASH];
        assert_eq!(
            state.resolve_metadex_slipstream_v3_targets(factory, &factory_topics),
            Some(vec![pool_address])
        );
    }

    #[test]
    fn algebra_fee_config_event_routes_to_all_pools_for_plugin() {
        let plugin = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");
        let pool_other = address!("3333333333333333333333333333333333333333");
        let other_plugin = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

        let mut state = StateSpace::default();
        let mut algebra_1 = AlgebraIntegralPool::new(pool1);
        algebra_1.plugin = plugin;
        state.insert_amm(AMM::AlgebraIntegralPool(algebra_1));

        let mut algebra_2 = AlgebraIntegralPool::new(pool2);
        algebra_2.plugin = plugin;
        state.insert_amm(AMM::AlgebraIntegralPool(algebra_2));

        let mut algebra_3 = AlgebraIntegralPool::new(pool_other);
        algebra_3.plugin = other_plugin;
        state.insert_amm(AMM::AlgebraIntegralPool(algebra_3));

        let topics = vec![IDynamicFeeManager::FeeConfiguration::SIGNATURE_HASH];
        let mut routed = state.resolve_algebra_plugin_event_pools(plugin, &topics);
        routed.sort_unstable();

        assert_eq!(routed, vec![pool1, pool2]);
    }

    #[test]
    fn algebra_non_fee_event_does_not_route_from_plugin() {
        let plugin = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let pool = address!("1111111111111111111111111111111111111111");
        let mut state = StateSpace::default();
        let mut algebra = AlgebraIntegralPool::new(pool);
        algebra.plugin = plugin;
        state.insert_amm(AMM::AlgebraIntegralPool(algebra));

        let topics = vec![ICustomFeeModule::CustomFeeSet::SIGNATURE_HASH];
        assert!(state
            .resolve_algebra_plugin_event_pools(plugin, &topics)
            .is_empty());
    }

    #[test]
    fn elfomo_trade_event_routes_from_router_to_pool() {
        use crate::propamms::elfomo_prop::{
            ElfomoFiPropPool, ELFOMO_ROUTER_ADDRESS, ELFOMO_TRADE_EVENT, ELFOMO_UPDATE_EVENT,
            ELFOMO_USDT0_ADDRESS, ELFOMO_XETH_ADDRESS,
        };
        use crate::core::Token;

        let other_router = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");
        let pool_other = address!("3333333333333333333333333333333333333333");

        let mk = |pool: Address, router: Address| {
            let mut p = ElfomoFiPropPool::default();
            p.pool_address = pool;
            p.router_address = router;
            p.token_x = ELFOMO_XETH_ADDRESS;
            p.token_y = ELFOMO_USDT0_ADDRESS;
            p.tokens = vec![
                Token::new_with_decimals(ELFOMO_XETH_ADDRESS, 18),
                Token::new_with_decimals(ELFOMO_USDT0_ADDRESS, 6),
            ];
            // 真实水位：refresh_levels 在零种子/零余额下会除零
            p.price_seed = U256::from(0x143c60fu64);
            p.levels.price_seed = p.price_seed;
            p.levels.vault_usdt0 = U256::from(19_192_415_254u64);
            p.levels.vault_xeth = U256::from(2_940_462_501_000_862_186u128);
            p
        };

        let mut state = StateSpace::default();
        state.insert_amm(AMM::ElfomoFiPropPool(mk(pool1, ELFOMO_ROUTER_ADDRESS)));
        state.insert_amm(AMM::ElfomoFiPropPool(mk(pool2, ELFOMO_ROUTER_ADDRESS)));
        state.insert_amm(AMM::ElfomoFiPropPool(mk(pool_other, other_router)));

        // 解析层：ElfomoTrade（Router emit）按 router_address + pair 反查池子
        let topics = vec![ELFOMO_TRADE_EVENT, B256::from(U256::from(1u64))];
        let trade_data = |from: Address, to: Address| {
            let mut d = Vec::with_capacity(6 * 32);
            for w in [
                U256::from(0x1234u64),
                U256::from(0x5678u64),
                from.into_word().into(),
                to.into_word().into(),
                U256::from(1u64),
                U256::from(1u64),
            ] {
                d.extend_from_slice(&w.to_be_bytes::<32>());
            }
            d
        };
        let x_to_y = trade_data(ELFOMO_XETH_ADDRESS, ELFOMO_USDT0_ADDRESS);
        let mut routed = state
            .resolve_elfomo_targets(ELFOMO_ROUTER_ADDRESS, &topics, &x_to_y)
            .expect("ElfomoTrade must route from router to its pools");
        routed.sort_unstable();
        assert_eq!(routed, vec![pool1, pool2]);
        // 同一 Router 下的其它 pair：不发给本 pair 的池子（返回空，不进通用分支）
        let other_pair = trade_data(
            ELFOMO_XETH_ADDRESS,
            address!("9999999999999999999999999999999999999999"),
        );
        assert_eq!(
            state
                .resolve_elfomo_targets(ELFOMO_ROUTER_ADDRESS, &topics, &other_pair)
                .expect("known router must terminate the dispatch chain"),
            Vec::<Address>::new()
        );
        // 另一个已注册 Router：只命中挂在它下面的池子
        assert_eq!(
            state
                .resolve_elfomo_targets(other_router, &topics, &x_to_y)
                .expect("registered router must route its own pool"),
            vec![pool_other]
        );
        // 完全未知的 Router：不路由（交给链上其余分发分支）
        let unknown_router = address!("cccccccccccccccccccccccccccccccccccccccc");
        assert!(state
            .resolve_elfomo_targets(unknown_router, &topics, &x_to_y)
            .is_none());
        // 非 ElfomoTrade topic → 不路由
        assert!(state
            .resolve_elfomo_targets(ELFOMO_ROUTER_ADDRESS, &[ELFOMO_UPDATE_EVENT], &x_to_y)
            .is_none());
        assert!(state
            .resolve_elfomo_targets(ELFOMO_ROUTER_ADDRESS, &[B256::ZERO], &[])
            .is_none());

        // 端到端：Router 日志必须真正落到池子上并双向记账金库
        let amount_in = U256::from(300_000_000u64); // USDT0 实际输入
        let amount_out = U256::from(100_000_000_000_000_000u128); // xETH 实际输出
        let mut data = Vec::new();
        for w in [
            U256::from(0x1234u64), // executor
            U256::from(0x5678u64), // receiver
            ELFOMO_USDT0_ADDRESS.into_word().into(),
            ELFOMO_XETH_ADDRESS.into_word().into(),
            amount_in,
            amount_out,
        ] {
            data.extend_from_slice(&w.to_be_bytes::<32>());
        }
        let trade_log: Log = serde_json::from_value(serde_json::json!({
            "address": format!("{:#x}", ELFOMO_ROUTER_ADDRESS),
            "topics": [
                format!("{:#x}", ELFOMO_TRADE_EVENT),
                format!("0x{:064x}", 1u64),
                format!("0x{:064x}", 0u64),
            ],
            "data": format!("0x{}", alloy::hex::encode(&data)),
            "blockNumber": "0x423b0c9",
            "transactionIndex": "0x0",
            "logIndex": "0x0",
        }))
        .unwrap();

        let (affected, _, _) = state.sync(&[trade_log]).expect("sync must succeed");
        assert!(
            affected.contains(&pool1),
            "router-emitted ElfomoTrade must reach the pool (was silently dropped)"
        );
        let AMM::ElfomoFiPropPool(p1) = state.get(&pool1).unwrap() else {
            panic!("pool1 must stay ElfomoFiProp");
        };
        assert_eq!(
            p1.levels.vault_usdt0,
            U256::from(19_192_415_254u64) + amount_in
        );
        assert_eq!(
            p1.levels.vault_xeth,
            U256::from(2_940_462_501_000_862_186u128) - amount_out
        );
    }

    #[test]
    fn binaryfi_fee_event_routes_to_all_pools_of_engine() {
        use crate::propamms::binaryfi_prop::{
            BinaryFiPropPool, BINARYFI_FEE_EVENT, BINARYFI_UPDATE_EVENT,
        };

        let engine = BinaryFiPropPool::default().engine_address;
        let other_engine = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let pool1 = address!("1111111111111111111111111111111111111111");
        let pool2 = address!("2222222222222222222222222222222222222222");
        let pool_other = address!("3333333333333333333333333333333333333333");

        let mut state = StateSpace::default();
        let mut p1 = BinaryFiPropPool::default();
        p1.pool_address = pool1;
        p1.exposed_pair = Some((3, 0));
        let mut p2 = BinaryFiPropPool::default();
        p2.pool_address = pool2;
        p2.exposed_pair = Some((3, 0));
        let mut p3 = BinaryFiPropPool::default();
        p3.pool_address = pool_other;
        p3.engine_address = other_engine;
        state.insert_amm(AMM::BinaryFiPropPool(p1));
        state.insert_amm(AMM::BinaryFiPropPool(p2));
        state.insert_amm(AMM::BinaryFiPropPool(p3));

        // FeeUpdated（单 topic）→ 命中同一 engine 的全部子池（费率 per-account 共享）
        let mut routed = state
            .resolve_binaryfi_targets(engine, &[BINARYFI_FEE_EVENT])
            .expect("fee event must route");
        routed.sort_unstable();
        assert_eq!(routed, vec![pool1, pool2]);

        // 非 fee 单 topic 事件 → 不路由（交由其他分支）
        assert!(state
            .resolve_binaryfi_targets(engine, &[B256::ZERO])
            .is_none());
        // fee 事件来自另一 engine → 只路由到该 engine 的池子
        let mut routed_other = state
            .resolve_binaryfi_targets(other_engine, &[BINARYFI_FEE_EVENT])
            .expect("fee event must route for its own engine");
        routed_other.sort_unstable();
        assert_eq!(routed_other, vec![pool_other]);
        // 既有 Update 事件路由不受影响
        let asset_idx = B256::from(U256::from(3u64));
        let mut routed_update = state
            .resolve_binaryfi_targets(engine, &[BINARYFI_UPDATE_EVENT, asset_idx])
            .expect("update event must route");
        routed_update.sort_unstable();
        assert_eq!(routed_update, vec![pool1, pool2]);
    }

    #[test]
    fn binaryfi_swap_routes_to_instances_touching_shared_asset() {
        use crate::propamms::binaryfi_prop::{BinaryFiPropPool, BINARYFI_SWAP_EVENT};
        use crate::core::Token;

        let pool_addr = address!("1111111111111111111111111111111111111111");
        let v1 = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let v2 = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let usdt0 = address!("0x779ded0c9e1022225f8e0630b35a9b54be713736");
        let a = address!("0x58100046a4afcd4ee4fadbd4244f3f895a341c56");
        let b = address!("0x68fa48b1c2fe52b3d776e1953e0e782b5044ce28");
        let c = address!("0x535aabfaf9a6fbc1a04317b98885706dc6bf1650");

        let mk = |virt: Address, pair: (usize, usize)| {
            let mut p = BinaryFiPropPool::default();
            p.pool_address = pool_addr;
            p.virtual_address = virt;
            p.exposed_pair = Some(pair);
            p.assets = vec![
                Token::new_with_decimals(usdt0, 6),
                Token::new_with_decimals(a, 18),
                Token::new_with_decimals(b, 18),
                Token::new_with_decimals(c, 18),
            ];
            p
        };
        let mut state = StateSpace::default();
        state.insert_amm(AMM::BinaryFiPropPool(mk(v1, (0, 1))));
        state.insert_amm(AMM::BinaryFiPropPool(mk(v2, (0, 2))));

        let swap_topics = |tin: Address, tout: Address| {
            vec![
                BINARYFI_SWAP_EVENT,
                tin.into_word(),
                tin.into_word(),
                tout.into_word(),
            ]
        };

        // 含 USDT0（全局共享资产）的 swap → 命中全部实例（USDT0 在每个 pair 中）
        let mut routed = state
            .resolve_binaryfi_targets(pool_addr, &swap_topics(a, usdt0))
            .expect("swap must route");
        routed.sort_unstable();
        assert_eq!(routed, vec![v1, v2]);

        // 跨资产 swap（A→B）：A 在 v1 pair、B 在 v2 pair → 命中 2 实例
        let mut routed2 = state
            .resolve_binaryfi_targets(pool_addr, &swap_topics(a, b))
            .expect("swap must route");
        routed2.sort_unstable();
        assert_eq!(routed2, vec![v1, v2]);

        // 只触碰单一 pair 资产的 swap（A→C，C 不在任何 pair）→ 只命中 v1
        let mut routed3 = state
            .resolve_binaryfi_targets(pool_addr, &swap_topics(a, c))
            .expect("swap must route");
        routed3.sort_unstable();
        assert_eq!(routed3, vec![v1]);

        // 其他部署的 swap 事件不路由（pool 地址不同）
        let other_pool = address!("2222222222222222222222222222222222222222");
        assert!(state
            .resolve_binaryfi_targets(other_pool, &swap_topics(a, usdt0))
            .is_none());
    }

    #[test]
    fn applied_log_builder_drops_same_event_when_indices_differ_across_sources() {
        let tx_hash = alloy::primitives::B256::from([0x88u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x99u8; 32]);
        let canonical_log = make_test_log(Some(tx_hash), Some(77), vec![topic0], vec![0xde, 0xad]);
        let mut realtime_log =
            make_test_log(Some(tx_hash), Some(0), vec![topic0], vec![0xde, 0xad]);
        realtime_log.transaction_index = Some(12);

        let mut dedup = AppliedLogDedupCache::default();
        assert!(dedup.insert_log_if_new(&canonical_log, LogSource::NewHeadsPull));
        assert!(!dedup.insert_log_if_new(&realtime_log, LogSource::XlayerFlashblock));
    }

    #[test]
    fn applied_log_builder_drops_canonical_overlap_after_xlayer_local_index() {
        let tx_hash = alloy::primitives::B256::from([0x89u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x9au8; 32]);
        let realtime_log = make_test_log(Some(tx_hash), Some(7), vec![topic0], vec![0xde, 0xad]);
        let mut canonical_log =
            make_test_log(Some(tx_hash), Some(79), vec![topic0], vec![0xde, 0xad]);
        canonical_log.transaction_index = Some(12);

        let mut dedup = AppliedLogDedupCache::default();
        assert!(dedup.insert_log_if_new(&realtime_log, LogSource::XlayerFlashblock));
        assert!(!dedup.insert_log_if_new(&canonical_log, LogSource::NewHeadsPull));
    }

    #[test]
    fn applied_log_builder_keeps_same_payload_events_when_canonical_indices_differ() {
        let tx_hash = alloy::primitives::B256::from([0x12u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x34u8; 32]);
        let log_a = make_test_log(Some(tx_hash), Some(77), vec![topic0], vec![0xde, 0xad]);
        let log_b = make_test_log(Some(tx_hash), Some(78), vec![topic0], vec![0xde, 0xad]);

        let mut dedup = AppliedLogDedupCache::default();
        assert!(dedup.insert_log_if_new(&log_a, LogSource::NewHeadsPull));
        assert!(dedup.insert_log_if_new(&log_b, LogSource::NewHeadsPull));
    }

    #[test]
    fn applied_log_builder_keeps_same_payload_events_when_xlayer_local_indices_differ() {
        let tx_hash = alloy::primitives::B256::from([0x56u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x78u8; 32]);
        let log_a = make_test_log(Some(tx_hash), Some(0), vec![topic0], vec![0xde, 0xad]);
        let log_b = make_test_log(Some(tx_hash), Some(1), vec![topic0], vec![0xde, 0xad]);

        let mut dedup = AppliedLogDedupCache::default();
        assert!(dedup.insert_log_if_new(&log_a, LogSource::XlayerFlashblock));
        assert!(dedup.insert_log_if_new(&log_b, LogSource::XlayerFlashblock));
    }

    #[test]
    fn applied_log_dedup_keeps_distinct_missing_log_index_events_in_same_tx() {
        let tx_hash = alloy::primitives::B256::from([0x44u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x55u8; 32]);
        let log_a = make_test_log(
            Some(tx_hash),
            None,
            vec![topic0, FixedBytes::<32>::from([0x01u8; 32])],
            vec![0xaa],
        );
        let log_b = make_test_log(
            Some(tx_hash),
            None,
            vec![topic0, FixedBytes::<32>::from([0x02u8; 32])],
            vec![0xaa],
        );
        let mut dedup = AppliedLogDedupCache::default();

        assert!(dedup.insert_log_if_new(&log_a, LogSource::NewHeadsPull));
        assert!(dedup.insert_log_if_new(&log_b, LogSource::NewHeadsPull));
    }

    #[test]
    fn applied_log_dedup_drops_identical_missing_log_index_duplicates() {
        let tx_hash = alloy::primitives::B256::from([0x66u8; 32]);
        let topic0 = FixedBytes::<32>::from([0x77u8; 32]);
        let log = make_test_log(
            Some(tx_hash),
            None,
            vec![topic0, FixedBytes::<32>::from([0x03u8; 32])],
            vec![0xde, 0xad],
        );
        let mut dedup = AppliedLogDedupCache::default();

        assert!(dedup.insert_log_if_new(&log, LogSource::NewHeadsPull));
        assert!(!dedup.insert_log_if_new(&log, LogSource::NewHeadsPull));
    }

    #[test]
    fn get_mut_cow_keeps_pointer_when_uniquely_owned() {
        let pool_address = address!("1000000000000000000000000000000000000001");
        let mut state = StateSpace::default();
        state.insert_amm(make_v2_amm(pool_address, 10));

        let arc_before = state.get_shared(&pool_address).unwrap();
        assert_eq!(Arc::strong_count(arc_before), 1);
        let ptr_before = Arc::as_ptr(arc_before);

        let amm_mut = state.get_mut_cow(&pool_address).unwrap();
        amm_mut.set_last_synced_block(42);

        let arc_after = state.get_shared(&pool_address).unwrap();
        let ptr_after = Arc::as_ptr(arc_after);
        assert_eq!(ptr_before, ptr_after);
        assert_eq!(state.get(&pool_address).unwrap().last_synced_block(), 42);
    }

    #[test]
    fn get_mut_cow_clones_when_snapshot_holds_reference() {
        let pool_address = address!("2000000000000000000000000000000000000002");
        let mut state = StateSpace::default();
        state.insert_amm(make_v2_amm(pool_address, 15));

        let snapshot_arc = Arc::clone(state.get_shared(&pool_address).unwrap());
        let ptr_before = Arc::as_ptr(state.get_shared(&pool_address).unwrap());
        assert!(Arc::strong_count(state.get_shared(&pool_address).unwrap()) > 1);

        let amm_mut = state.get_mut_cow(&pool_address).unwrap();
        amm_mut.set_last_synced_block(77);

        let ptr_after = Arc::as_ptr(state.get_shared(&pool_address).unwrap());
        assert_ne!(ptr_before, ptr_after);
        assert_eq!(snapshot_arc.as_ref().last_synced_block(), 15);
        assert_eq!(state.get(&pool_address).unwrap().last_synced_block(), 77);
    }

    #[test]
    fn serializable_state_space_roundtrip_preserves_state() {
        let pool_address = address!("3000000000000000000000000000000000000003");
        let mut state = StateSpace::default();
        state.insert_amm(make_v2_amm(pool_address, 123));
        state.realtime_head.store(300, Ordering::Relaxed);
        state.canonical_head.store(290, Ordering::Relaxed);

        let serializable = SerializableStateSpace::from(state);
        let restored = StateSpace::from(serializable);

        assert_eq!(restored.state.len(), 1);
        assert_eq!(
            restored.get(&pool_address).unwrap().last_synced_block(),
            123
        );
        assert_eq!(restored.realtime_head.load(Ordering::Relaxed), 300);
        assert_eq!(restored.canonical_head.load(Ordering::Relaxed), 290);
    }

    #[test]
    fn caliber_updates_route_apply_in_tx_order_and_skip_unknown() {
        use crate::propamms::caliber_prop::{CaliberBatchUpdate, CaliberPropPool};
        use crate::core::Token;

        let contract: Address = "0x154586b2479b9a11e3d4db90024dc0e26f097312"
            .parse()
            .unwrap();
        let pair_id = B256::from([0x11u8; 32]);
        let virtual_address = CaliberPropPool::virtual_address_from_pair_id(pair_id, contract);

        let mut state = StateSpace::default();
        state.insert_amm(AMM::CaliberPropPool(CaliberPropPool {
            contract_address: contract,
            pair_id,
            virtual_address,
            token_x: Address::from([1u8; 20]),
            token_y: Address::from([2u8; 20]),
            token_a: Token::new_with_decimals(Address::from([1u8; 20]), 18),
            token_b: Token::new_with_decimals(Address::from([2u8; 20]), 18),
            created_block: 0,
            last_synced_block: 0,
            reserve_a: U256::from(1_000),
            reserve_b: U256::from(1_000),
            ladder: Default::default(),
            price_a_in_b: 1.0,
            swap_ledger: Default::default(),
            price_b_in_a: 1.0,
        }));

        let mk_event = |pair: B256, tx_index: u64, price: u64, flags: u32| CaliberTxEvent {
            contract,
            tx_index,
            update: CaliberBatchUpdate {
                pair_id: pair,
                price: U256::from(price),
                flags,
                deadline: 1_786_098_592,
            },
        };

        // 乱序传入：排序后 tx_index=0 先应用、tx_index=1 覆盖（EVM 语义）
        let updates = vec![mk_event(pair_id, 1, 100, 10), mk_event(pair_id, 0, 200, 20)];
        let affected = state.apply_caliber_updates(&updates, 67_329_558);
        assert_eq!(affected, vec![virtual_address]);
        let pool = match state.get(&virtual_address).unwrap() {
            AMM::CaliberPropPool(p) => p,
            _ => unreachable!(),
        };
        // tx_index=1（price=100）最后应用，覆盖 tx_index=0（price=200）
        assert_eq!(pool.ladder.field0, U256::from(100u64));
        assert_eq!(pool.ladder.field1, U256::from(10u64));
        assert_eq!(pool.last_synced_block, 67_329_558);

        // 未知 pairId → 路由无池子，静默跳过
        let unknown = mk_event(B256::from([0x22u8; 32]), 2, 999, 1);
        let affected = state.apply_caliber_updates(&[unknown], 67_329_559);
        assert!(affected.is_empty());
        let pool = match state.get(&virtual_address).unwrap() {
            AMM::CaliberPropPool(p) => p,
            _ => unreachable!(),
        };
        assert_eq!(pool.ladder.field0, U256::from(100u64));

        // 块号落后于池子已同步块 → 跳过（幂等保护）
        let stale = mk_event(pair_id, 3, 300, 30);
        let affected = state.apply_caliber_updates(&[stale], 67_329_557);
        assert!(affected.is_empty());
    }

    #[test]
    fn caliber_updates_missed_tail_repair_and_no_regression() {
        // 复刻 2026-09-09 事故（块 70170894 漏更新）语义：实时流漏掉块 B 的
        // batchUpdateParameters，期间同 pair 后续 swap 事件把 last_synced_block
        // 推到 B 之后。水位语义应允许该漏更新补账（块号 < last_synced 但
        // (block, tx_index) 新于最近一次已应用报价更新），同时旧事件不回卷、
        // 重复事件幂等跳过。
        use crate::propamms::caliber_prop::{CaliberBatchUpdate, CaliberPropPool, CaliberSwapEvent};
        use crate::core::Token;

        let contract: Address = "0x154586b2479b9a11e3d4db90024dc0e26f097312"
            .parse()
            .unwrap();
        let pair_id = B256::from([0x11u8; 32]);
        let virtual_address = CaliberPropPool::virtual_address_from_pair_id(pair_id, contract);
        let token_x = Address::from([0x01u8; 20]);
        let token_y = Address::from([0x02u8; 20]);

        let mut state = StateSpace::default();
        state.insert_amm(AMM::CaliberPropPool(CaliberPropPool {
            contract_address: contract,
            pair_id,
            virtual_address,
            token_x,
            token_y,
            token_a: Token::new_with_decimals(token_x, 18),
            token_b: Token::new_with_decimals(token_y, 6),
            created_block: 0,
            last_synced_block: 0,
            reserve_a: U256::from(1_000_000),
            reserve_b: U256::from(2_000_000),
            ladder: Default::default(),
            price_a_in_b: 1.0,
            swap_ledger: Default::default(),
            price_b_in_a: 1.0,
        }));

        let mk_update = |tx_index: u64, price: u64| CaliberTxEvent {
            contract,
            tx_index,
            update: CaliberBatchUpdate {
                pair_id,
                price: U256::from(price),
                flags: 1,
                deadline: 1_786_098_592,
            },
        };
        fn field0_of(state: &StateSpace, addr: Address) -> U256 {
            match state.get(&addr).unwrap() {
                AMM::CaliberPropPool(p) => p.ladder.field0,
                _ => unreachable!(),
            }
        }
        fn last_synced_of(state: &StateSpace, addr: Address) -> u64 {
            match state.get(&addr).unwrap() {
                AMM::CaliberPropPool(p) => p.last_synced_block,
                _ => unreachable!(),
            }
        }

        // 1) 块 100 tx3 更新落地 → 水位 (100, 3)、last_synced=100
        let affected = state.apply_caliber_updates(&[mk_update(3, 1000)], 100);
        assert_eq!(affected, vec![virtual_address]);
        assert_eq!(field0_of(&state, virtual_address), U256::from(1000u64));
        assert_eq!(last_synced_of(&state, virtual_address), 100);

        // 2) 块 200 的 swap 事件把 last_synced 推到 200（> 漏更新的块号 150）
        let swap = CaliberSwapEvent {
            contract,
            tx_index: 1,
            pair_id,
            token_in: token_x,
            token_out: token_y,
            amount_in: U256::from(10u64),
            amount_out: U256::from(5u64),
        };
        let affected = state.apply_caliber_swaps(&[swap], 200);
        assert_eq!(affected, vec![virtual_address]);
        assert_eq!(last_synced_of(&state, virtual_address), 200);

        // 3) 旧块 90（tx9，早于水位 (100,3)）→ 防回卷跳过
        let affected = state.apply_caliber_updates(&[mk_update(9, 500)], 90);
        assert!(affected.is_empty());
        assert_eq!(field0_of(&state, virtual_address), U256::from(1000u64));

        // 4) 漏更新的块 150 tx1（新于水位 (100,3)）→ 允许补账
        let affected = state.apply_caliber_updates(&[mk_update(1, 1500)], 150);
        assert_eq!(affected, vec![virtual_address]);
        assert_eq!(field0_of(&state, virtual_address), U256::from(1500u64));
        // last_synced 只前进不回退
        assert_eq!(last_synced_of(&state, virtual_address), 200);

        // 5) 同一事件重复（实时 + 回补双通道）→ 水位相等幂等跳过
        let affected = state.apply_caliber_updates(&[mk_update(1, 1500)], 150);
        assert!(affected.is_empty());
        assert_eq!(field0_of(&state, virtual_address), U256::from(1500u64));
    }

    #[test]
    fn caliber_swaps_route_apply_in_tx_order_and_skip_unknown() {
        use crate::propamms::caliber_prop::{CaliberPropPool, CaliberSwapEvent};
        use crate::core::Token;

        let contract: Address = "0x154586b2479b9a11e3d4db90024dc0e26f097312"
            .parse()
            .unwrap();
        let pair_id = B256::from([0x11u8; 32]);
        let virtual_address = CaliberPropPool::virtual_address_from_pair_id(pair_id, contract);
        let token_x = Address::from([0x01u8; 20]); // token_a（地址较小）
        let token_y = Address::from([0x02u8; 20]); // token_b

        let mut state = StateSpace::default();
        state.insert_amm(AMM::CaliberPropPool(CaliberPropPool {
            contract_address: contract,
            pair_id,
            virtual_address,
            token_x,
            token_y,
            token_a: Token::new_with_decimals(token_x, 18),
            token_b: Token::new_with_decimals(token_y, 6),
            created_block: 0,
            last_synced_block: 0,
            reserve_a: U256::from(1_000_000),
            reserve_b: U256::from(2_000_000),
            ladder: Default::default(),
            price_a_in_b: 1.0,
            swap_ledger: Default::default(),
            price_b_in_a: 1.0,
        }));

        let mk_swap =
            |pair: B256, tx_index: u64, tin: Address, tout: Address, ain: u64, aout: u64| {
                CaliberSwapEvent {
                    contract,
                    tx_index,
                    pair_id: pair,
                    token_in: tin,
                    token_out: tout,
                    amount_in: U256::from(ain),
                    amount_out: U256::from(aout),
                }
            };

        // 乱序传入两笔正向 swap（x→y）：排序后按 tx_index 应用，pos_forward 累计
        let swaps = vec![
            mk_swap(pair_id, 2, token_x, token_y, 10, 5),
            mk_swap(pair_id, 0, token_x, token_y, 100, 30),
        ];
        let affected = state.apply_caliber_swaps(&swaps, 67_329_558);
        assert_eq!(affected, vec![virtual_address]);
        let pool = match state.get(&virtual_address).unwrap() {
            AMM::CaliberPropPool(p) => p,
            _ => unreachable!(),
        };
        // 正向 x→y：token_x==token_a 为输入 → reserve_a += in、reserve_b -= out
        // tx0: +100 / -30；tx2: +10 / -5
        assert_eq!(pool.reserve_a, U256::from(1_000_000u64 + 100 + 10));
        assert_eq!(pool.reserve_b, U256::from(2_000_000u64 - 30 - 5));
        assert_eq!(pool.ladder.pos_forward, U256::from(35u64));
        assert_eq!(pool.ladder.pos_reverse, U256::ZERO);
        assert_eq!(pool.last_synced_block, 67_329_558);

        // 反向 swap（y→x）：pos_reverse 累计"扣费后的输入"（fee_rate=0 时为
        // 全额 amountIn，链上 cfg+7 mid96 语义）、pos_forward 归零
        let rev = mk_swap(pair_id, 3, token_y, token_x, 7, 4);
        let affected = state.apply_caliber_swaps(&[rev], 67_329_558);
        assert_eq!(affected, vec![virtual_address]);
        let pool = match state.get(&virtual_address).unwrap() {
            AMM::CaliberPropPool(p) => p,
            _ => unreachable!(),
        };
        // 反向 y→x：token_y==token_b 为输入 → reserve_b += in、reserve_a -= out
        assert_eq!(pool.reserve_a, U256::from(1_000_000u64 + 100 + 10 - 4));
        assert_eq!(pool.reserve_b, U256::from(2_000_000u64 - 30 - 5 + 7));
        assert_eq!(pool.ladder.pos_reverse, U256::from(7u64));
        assert_eq!(pool.ladder.pos_forward, U256::ZERO);

        // 未知 pairId → 静默跳过
        let unknown = mk_swap(B256::from([0x22u8; 32]), 4, token_x, token_y, 1, 1);
        let affected = state.apply_caliber_swaps(&[unknown], 67_329_559);
        assert!(affected.is_empty());

        // 块号落后于池子已同步块 → 跳过（幂等保护）
        let stale = mk_swap(pair_id, 5, token_x, token_y, 1, 1);
        let affected = state.apply_caliber_swaps(&[stale], 67_329_557);
        assert!(affected.is_empty());
        let pool = match state.get(&virtual_address).unwrap() {
            AMM::CaliberPropPool(p) => p,
            _ => unreachable!(),
        };
        assert_eq!(pool.ladder.pos_forward, U256::ZERO);
    }

    #[test]
    fn balancer_v3_global_pause_fans_out_to_all_pools() {
        use crate::amms::balancer_v3::{BalancerV3Pool, BalancerV3PoolType};

        let vault = crate::amms::balancer_v3::get_vault_address(1).unwrap();
        let pool_a = address!("1111111111111111111111111111111111111111");
        let pool_b = address!("2222222222222222222222222222222222222222");

        let mut state = StateSpace {
            chain_id: 1,
            ..Default::default()
        };
        for pool_address in [pool_a, pool_b] {
            state.insert_amm(AMM::BalancerV3Pool(BalancerV3Pool::new(
                pool_address,
                vault,
                BalancerV3PoolType::Weighted,
            )));
        }

        let data = {
            let mut data = [0u8; 32];
            data[31] = 1; // bool true
            data.to_vec()
        };
        let log_data = LogData::new(
            vec![crate::amms::balancer_v3::VAULT_PAUSED_STATE_CHANGED_SIGNATURE],
            Bytes::from(data),
        )
        .unwrap();
        let log = Log {
            inner: alloy::primitives::Log {
                address: vault,
                data: log_data,
            },
            block_hash: None,
            block_number: Some(1),
            block_timestamp: Some(1),
            transaction_hash: None,
            transaction_index: Some(0),
            log_index: Some(0),
            removed: false,
        };

        let (affected, _, _) = state.sync(&[log]).unwrap();
        assert_eq!(affected.len(), 2);
        for pool_address in [pool_a, pool_b] {
            match state.get(&pool_address).unwrap() {
                AMM::BalancerV3Pool(pool) => assert!(pool.vault_paused),
                _ => unreachable!(),
            }
        }
    }
}

impl From<SerializableStateSpace> for StateSpace {
    fn from(val: SerializableStateSpace) -> Self {
        let inferred_head = val
            .state
            .values()
            .map(AutomatedMarketMaker::last_synced_block)
            .max()
            .unwrap_or_default();
        let realtime_head = if val.realtime_head == 0 {
            inferred_head
        } else {
            val.realtime_head
        };
        let canonical_head = if val.canonical_head == 0 {
            inferred_head.max(realtime_head)
        } else {
            val.canonical_head
        };
        let state = val
            .state
            .into_iter()
            .map(|(address, amm)| (address, Arc::new(amm)))
            .collect();
        let mut state_space = StateSpace {
            state,
            realtime_head: Arc::new(AtomicU64::new(realtime_head)),
            canonical_head: Arc::new(AtomicU64::new(canonical_head)),
            chain_id: 0,
            fluid_liquidity_pools: HashMap::new(),
        };
        state_space.rebuild_fluid_liquidity_index();
        let head = state_space.realtime_head.clone();
        state_space.attach_fermi_processed_head(head);
        state_space
    }
}

#[macro_export]
macro_rules! sync {
    // Sync factories with provider
    ($factories:expr, $provider:expr) => {{
        StateSpaceBuilder::new($provider.clone())
            .with_factories($factories)
            .sync()
            .await?
    }};

    // Sync factories with filters
    ($factories:expr, $filters:expr, $provider:expr) => {{
        StateSpaceBuilder::new($provider.clone())
            .with_factories($factories)
            .with_filters($filters)
            .sync()
            .await?
    }};

    ($factories:expr, $amms:expr, $filters:expr, $provider:expr) => {{
        StateSpaceBuilder::new($provider.clone())
            .with_factories($factories)
            .with_amms($amms)
            .with_filters($filters)
            .sync()
            .await?
    }};
}

#[cfg(test)]
mod stelaxis_event_routing_tests {
    use super::*;
    use crate::dispatch::amm::AMM;
    use crate::propamms::stelaxis_prop::{
        StelaxisPropPool, STELAXIS_PAUSED_EVENT, STELAXIS_SWAPPED_EVENT, STELAXIS_UNPAUSED_EVENT,
        STELAXIS_VENUE_ADDRESS,
    };
    use alloy::primitives::{address, Bytes, LogData};
    use alloy::rpc::types::eth::Log;

    fn paused_log(topic: B256) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: STELAXIS_VENUE_ADDRESS,
                data: LogData::new_unchecked(vec![topic], Default::default()),
            },
            ..Default::default()
        }
    }

    #[test]
    fn pause_event_routes_from_venue_to_all_stelaxis_pools() {
        let mut state = StateSpace::default();
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
        let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
        let p1 = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, weth, usdc);
        let p2 = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, wbtc, usdt);
        let a1 = p1.address();
        let a2 = p2.address();
        state.insert_amm(AMM::StelaxisPropPool(p1));
        state.insert_amm(AMM::StelaxisPropPool(p2));

        let targets = state
            .resolve_stelaxis_targets(STELAXIS_VENUE_ADDRESS, &[STELAXIS_PAUSED_EVENT])
            .expect("pause event must resolve");
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&a1) && targets.contains(&a2));
        assert!(state
            .resolve_stelaxis_targets(STELAXIS_VENUE_ADDRESS, &[STELAXIS_UNPAUSED_EVENT])
            .is_some());
        assert!(state
            .resolve_stelaxis_targets(STELAXIS_VENUE_ADDRESS, &[B256::ZERO])
            .is_none());
        assert!(state
            .resolve_stelaxis_targets(Address::ZERO, &[STELAXIS_PAUSED_EVENT])
            .is_none());
    }

    #[test]
    fn paused_event_sync_flips_pool_state() {
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let mut pool = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, weth, usdc);
        pool.sync(&paused_log(STELAXIS_PAUSED_EVENT)).unwrap();
        assert!(pool.paused);
        pool.sync(&paused_log(STELAXIS_UNPAUSED_EVENT)).unwrap();
        assert!(!pool.paused);
    }

    fn address_topic(a: Address) -> B256 {
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(a.as_slice());
        B256::from(w)
    }

    #[test]
    fn swapped_event_routes_to_matching_pair_and_updates_same_block_used() {
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
        let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
        let mut state = StateSpace::default();
        let p1 = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, weth, usdc);
        let p2 = StelaxisPropPool::new(STELAXIS_VENUE_ADDRESS, wbtc, usdt);
        let a1 = p1.address();
        let a2 = p2.address();
        state.insert_amm(AMM::StelaxisPropPool(p1));
        state.insert_amm(AMM::StelaxisPropPool(p2));

        let mut data = Vec::with_capacity(96);
        data.extend_from_slice(&U256::from(123u32).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(456u32).to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]);
        let topics = vec![
            STELAXIS_SWAPPED_EVENT,
            address_topic(Address::ZERO),
            address_topic(weth),
            address_topic(usdc),
        ];
        let log = Log {
            inner: alloy::primitives::Log {
                address: STELAXIS_VENUE_ADDRESS,
                data: LogData::new_unchecked(topics, Bytes::from(data)),
            },
            block_number: Some(26_693_139),
            ..Default::default()
        };
        let first = state
            .resolve_stelaxis_targets(STELAXIS_VENUE_ADDRESS, log.topics())
            .expect("swap event must resolve");
        assert_eq!(first, vec![a1]);
        let (affected, _, _) = state.sync(&[log]).unwrap();
        assert_eq!(affected, vec![a1]);
        let AMM::StelaxisPropPool(pool) = state.get(&a1).unwrap() else {
            panic!("not Stelaxis");
        };
        assert_eq!(pool.same_block_used_block, 26_693_139);
        assert_eq!(pool.same_block_sell_used, U256::from(123u32));
        let AMM::StelaxisPropPool(other) = state.get(&a2).unwrap() else {
            panic!("not Stelaxis");
        };
        assert_eq!(other.same_block_sell_used, U256::ZERO);
    }
}

#[cfg(test)]
mod bopamm_event_routing_tests {
    use super::*;
    use crate::propamms::bopamm_prop::{
        BopAmmBook, BopAmmLevel, BopAmmMaker, BopAmmPropPool, BOPAMM_MAKER_FILL_EVENT,
        BOPAMM_PAUSED_EVENT, BOPAMM_UNPAUSED_EVENT, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS,
    };
    use alloy::primitives::{address, Bytes, LogData, U256};
    use alloy::rpc::types::eth::Log;

    const BLOCK: u64 = 1_001;

    fn address_topic(a: Address) -> B256 {
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(a.as_slice());
        B256::from(w)
    }

    fn maker() -> BopAmmMaker {
        let mut m = BopAmmMaker::default();
        m.maker_id = 1;
        m.base_price_ticks = 100_000;
        m.lot_size_like();
        m
    }

    impl BopAmmMaker {
        fn lot_size_like(&mut self) {
            self.asks[0] = BopAmmLevel {
                offset_ticks: 0,
                lots: 100,
            };
            self.bids[0] = BopAmmLevel {
                offset_ticks: 0,
                lots: 100,
            };
        }
    }

    fn pool(base: Address, asset_id: u8) -> BopAmmPropPool {
        let mut p = BopAmmPropPool::new(BOPAMM_VENUE_ADDRESS, base, BOPAMM_USDC_ADDRESS);
        p.asset_id = asset_id;
        p.decimals0 = 6;
        p.decimals1 = 18;
        p.tick_size = 10_000;
        p.lot_size = U256::from(1_000_000_000_000_000u64);
        p.book = Some(BopAmmBook {
            update_timestamp: 0,
            num_slots: 2,
            makers: vec![maker()],
        });
        p.lane_block = Some(BLOCK);
        p
    }

    #[test]
    fn maker_fill_routes_and_deducts_only_matching_asset_pool() {
        let usdc = BOPAMM_USDC_ADDRESS;
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let wbtc = address!("0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
        let mut state = StateSpace::default();
        let p1 = pool(weth, 1);
        let p2 = pool(wbtc, 2);
        let a1 = p1.address();
        let a2 = p2.address();
        state.insert_amm(AMM::BopAmmPropPool(p1));
        state.insert_amm(AMM::BopAmmPropPool(p2));

        let mut data = Vec::new();
        data.extend_from_slice(&U256::from(1_000_000u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(1_000_000_000_000_000u128).to_be_bytes::<32>());
        let topics = vec![
            BOPAMM_MAKER_FILL_EVENT,
            B256::from(U256::from(1u64)),
            address_topic(usdc),
            address_topic(weth),
        ];
        let log = Log {
            inner: alloy::primitives::Log {
                address: BOPAMM_VENUE_ADDRESS,
                data: LogData::new_unchecked(topics, Bytes::from(data)),
            },
            block_number: Some(BLOCK),
            ..Default::default()
        };

        let targets = state
            .resolve_bopamm_targets(BOPAMM_VENUE_ADDRESS, log.topics())
            .expect("MakerFill must fan out to BopAmm virtual pools");
        assert_eq!(targets, vec![a1]);

        let (affected, _, _) = state.sync(&[log]).unwrap();
        assert_eq!(affected, vec![a1]);
        let AMM::BopAmmPropPool(p) = state.get(&a1).unwrap() else {
            panic!("not BopAmm");
        };
        assert_eq!(p.book.as_ref().unwrap().makers[0].asks[0].lots, 99);
        let AMM::BopAmmPropPool(other) = state.get(&a2).unwrap() else {
            panic!("not BopAmm");
        };
        assert_eq!(other.book.as_ref().unwrap().makers[0].asks[0].lots, 100);

        let pause = Log {
            inner: alloy::primitives::Log {
                address: BOPAMM_VENUE_ADDRESS,
                data: LogData::new_unchecked(vec![BOPAMM_PAUSED_EVENT], Bytes::from(vec![0u8; 32])),
            },
            block_number: Some(BLOCK),
            ..Default::default()
        };
        assert!(
            state
                .resolve_bopamm_targets(BOPAMM_VENUE_ADDRESS, pause.topics())
                .unwrap()
                .len()
                == 2
        );
        state.sync(&[pause]).unwrap();
        let AMM::BopAmmPropPool(p1) = state.get(&a1).unwrap() else {
            panic!()
        };
        let AMM::BopAmmPropPool(p2) = state.get(&a2).unwrap() else {
            panic!()
        };
        assert!(p1.paused && p2.paused);

        let unpause = Log {
            inner: alloy::primitives::Log {
                address: BOPAMM_VENUE_ADDRESS,
                data: LogData::new_unchecked(
                    vec![BOPAMM_UNPAUSED_EVENT],
                    Bytes::from(vec![0u8; 32]),
                ),
            },
            block_number: Some(BLOCK),
            ..Default::default()
        };
        state.sync(&[unpause]).unwrap();
        let AMM::BopAmmPropPool(p1) = state.get(&a1).unwrap() else {
            panic!()
        };
        assert!(!p1.paused);
    }
}

#[cfg(test)]
mod taurusfi_event_routing_tests {
    use super::*;
    use crate::dispatch::amm::AMM;
    use crate::propamms::taurusfi_prop::{
        TaurusFiPropPool, TAURUSFI_SWAPPED_EVENT, TAURUSFI_TRANSFER_EVENT, TAURUSFI_VAULT_ADDRESS,
        TAURUSFI_VENUE_ADDRESS,
    };
    use alloy::primitives::{address, Bytes, LogData, U256};
    use alloy::rpc::types::eth::Log;

    fn address_topic(a: Address) -> B256 {
        let mut w = [0u8; 32];
        w[12..].copy_from_slice(a.as_slice());
        B256::from(w)
    }

    fn swapped_log(token_in: Address, token_out: Address, amount_in: u64) -> Log {
        let mut data = Vec::new();
        data.extend_from_slice(&U256::from(amount_in).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(1u64).to_be_bytes::<32>());
        data.extend_from_slice(&[0u8; 32]);
        Log {
            inner: alloy::primitives::Log {
                address: TAURUSFI_VENUE_ADDRESS,
                data: LogData::new_unchecked(
                    vec![
                        TAURUSFI_SWAPPED_EVENT,
                        address_topic(Address::ZERO),
                        address_topic(token_in),
                        address_topic(token_out),
                    ],
                    Bytes::from(data),
                ),
            },
            block_number: Some(1001),
            ..Default::default()
        }
    }

    fn transfer_log(token: Address, from: Address, to: Address, amount: u64) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: token,
                data: LogData::new_unchecked(
                    vec![
                        TAURUSFI_TRANSFER_EVENT,
                        address_topic(from),
                        address_topic(to),
                    ],
                    Bytes::from(U256::from(amount).to_be_bytes::<32>().to_vec()),
                ),
            },
            block_number: Some(1001),
            ..Default::default()
        }
    }

    #[test]
    fn swapped_event_routes_from_venue_to_matching_virtual_pool() {
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let usdt = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");

        let mut state = StateSpace::default();
        let p1 = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, weth, usdc);
        let p2 = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, usdc, usdt);
        let a1 = p1.address();
        let a2 = p2.address();
        state.insert_amm(AMM::TaurusFiPropPool(p1));
        state.insert_amm(AMM::TaurusFiPropPool(p2));

        let log = swapped_log(weth, usdc, 12345);
        let targets = state
            .resolve_taurusfi_targets(TAURUSFI_VENUE_ADDRESS, log.topics())
            .expect("TaurusFi Swapped must resolve");
        assert_eq!(targets, vec![a1]);

        let (affected, _, _) = state.sync(&[log]).unwrap();
        assert!(affected.contains(&a1));
        assert!(!affected.contains(&a2));
        let AMM::TaurusFiPropPool(pool1) = state.get(&a1).unwrap() else {
            panic!("not TaurusFi");
        };
        let AMM::TaurusFiPropPool(pool2) = state.get(&a2).unwrap() else {
            panic!("not TaurusFi");
        };
        assert_eq!(pool1.consumed[0], U256::from(12345u64));
        assert_eq!(pool1.consumed_block, 1001);
        assert_eq!(pool2.consumed, [U256::ZERO, U256::ZERO]);
    }

    #[test]
    fn vault_transfer_routes_to_taurusfi_pools_and_updates_balance() {
        let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

        let mut state = StateSpace::default();
        let mut p = TaurusFiPropPool::new(TAURUSFI_VENUE_ADDRESS, weth, usdc);
        p.vault_balance_base = U256::from(1000u64);
        let a = p.address();
        state.insert_amm(AMM::TaurusFiPropPool(p));

        let to = address!("0x00000000000000000000000000000000000000AA");
        let log = transfer_log(weth, TAURUSFI_VAULT_ADDRESS, to, 123);
        let targets = state
            .resolve_vault_transfer_targets(weth, log.topics())
            .expect("vault Transfer must route");
        assert!(targets.contains(&a));

        state.sync(&[log]).unwrap();
        let AMM::TaurusFiPropPool(pool) = state.get(&a).unwrap() else {
            panic!("not TaurusFi");
        };
        assert_eq!(pool.vault_balance_base, U256::from(877u64));
    }
}

#[cfg(test)]
mod fluid_liquidity_routing_tests {
    use super::*;
    use crate::amms::fluid_dex::{
        FluidDexPool, LiquidityTokenState, LogOperate, FLUID_DEX_RESOLVER, FLUID_LIQUIDITY_LAYER,
    };
    use crate::core::Token;
    use alloy::primitives::{address, I256, U256};
    use alloy::sol_types::SolEvent;

    fn liquidity_state() -> LiquidityTokenState {
        LiquidityTokenState {
            borrow_rate: 100,
            utilization: 5000,
            update_threshold: 18,
            last_update_timestamp: 1_000,
            supply_exchange_price: 1_000_000_000_000,
            borrow_exchange_price: 1_000_000_000_000,
            supply_with_interest: U256::from(1_000_000u64),
            borrow_with_interest: U256::from(500_000u64),
            user_supply_with_interest: true,
            user_borrow_with_interest: true,
            ..Default::default()
        }
    }

    fn fluid_pool(
        pool: Address,
        token0: Address,
        token1: Address,
        with_state: bool,
    ) -> AMM {
        let mut dex = FluidDexPool::new(pool, FLUID_DEX_RESOLVER);
        dex.token_a = Token::new_with_decimals(token0, 18);
        dex.token_b = Token::new_with_decimals(token1, 18);
        dex.liquidity_address = FLUID_LIQUIDITY_LAYER;
        if with_state {
            dex.liquidity_token0 = liquidity_state();
            dex.liquidity_token1 = liquidity_state();
        }
        AMM::FluidDexPool(dex)
    }

    fn pack_big(value: u64) -> U256 {
        // Test values fit the 56-bit BigMath coefficient -> exponent 0.
        U256::from(value) << 8usize
    }

    fn pack_total_amounts(supply: u64, borrow: u64) -> U256 {
        pack_big(supply) | (pack_big(borrow) << 128usize)
    }

    fn config_word(utilization: u64, last_update_timestamp: u64) -> U256 {
        U256::from(100u64)
            | (U256::from(utilization) << 30usize)
            | (U256::from(18u64) << 44usize)
            | (U256::from(last_update_timestamp) << 58usize)
            | (U256::from(1_000_000_000_000u64) << 91usize)
            | (U256::from(1_000_000_000_000u64) << 155usize)
    }

    fn operate_log(
        user: Address,
        token: Address,
        supply: i64,
        borrow: i64,
        total_amounts: U256,
        exchange_prices_and_config: U256,
        block: u64,
    ) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: FLUID_LIQUIDITY_LAYER,
                data: LogOperate {
                    user,
                    token,
                    supplyAmount: I256::try_from(supply).unwrap(),
                    borrowAmount: I256::try_from(borrow).unwrap(),
                    withdrawTo: Address::ZERO,
                    borrowTo: Address::ZERO,
                    totalAmounts: total_amounts,
                    exchangePricesAndConfig: exchange_prices_and_config,
                }
                .encode_log_data(),
            },
            block_number: Some(block),
            block_timestamp: Some(1_000),
            ..Default::default()
        }
    }

    /// A Liquidity Layer LogOperate by an arbitrary user must fan out to every
    /// Fluid DEX pool that references the token (global totals are shared),
    /// while pools on unrelated tokens stay untouched.
    #[test]
    fn liquidity_operate_fans_out_to_pools_sharing_token() {
        let wsteth = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
        let eth = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");
        let usdc = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let wbtc = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

        let a = address!("1111111111111111111111111111111111111111");
        let b = address!("2222222222222222222222222222222222222222");
        let c = address!("3333333333333333333333333333333333333333");

        let mut state = StateSpace {
            chain_id: 1,
            ..Default::default()
        };
        state.insert_amm(fluid_pool(a, wsteth, eth, true));
        state.insert_amm(fluid_pool(b, wsteth, usdc, true));
        state.insert_amm(fluid_pool(c, wbtc, usdc, false));

        let outsider = address!("9999999999999999999999999999999999999999");
        let log = operate_log(
            outsider,
            wsteth,
            1_000,
            0,
            pack_total_amounts(1_001_000, 500_000),
            config_word(5_001, 1_000),
            10,
        );
        assert_eq!(log.topics().len(), 3);
        let (affected, _, _) = state.sync(&[log]).unwrap();

        assert!(affected.contains(&a));
        assert!(affected.contains(&b));
        assert!(!affected.contains(&c));

        for pool_address in [a, b] {
            let AMM::FluidDexPool(pool) = state.get(&pool_address).unwrap() else {
                panic!("not FluidDex");
            };
            // Token-global totals/config come straight from the event words.
            assert_eq!(
                pool.liquidity_token0.supply_with_interest,
                U256::from(1_001_000u64)
            );
            assert_eq!(
                pool.liquidity_token1.supply_with_interest,
                U256::from(1_000_000u64)
            );
            assert_eq!(pool.liquidity_token0.utilization, 5_001);
            assert!(pool.liquidity_state_dirty);
            assert_eq!(pool.last_synced_block_timestamp, 1_000);
            // external operate must not move the pool's own reserves
            assert_eq!(pool.col_token0_real_1e12, U256::ZERO);
        }

        // A pool whose user position is the operating user is routed via
        // topics[1] (own position) and still mirrors the same global words.
        let own_log = operate_log(
            a,
            wsteth,
            2_000,
            0,
            pack_total_amounts(1_002_000, 500_000),
            config_word(5_002, 1_000),
            11,
        );
        let (affected, _, _) = state.sync(&[own_log]).unwrap();
        assert!(affected.contains(&a));
        assert!(affected.contains(&b));
        for pool_address in [a, b] {
            let AMM::FluidDexPool(pool) = state.get(&pool_address).unwrap() else {
                panic!("not FluidDex");
            };
            assert_eq!(
                pool.liquidity_token0.supply_with_interest,
                U256::from(1_002_000u64)
            );
        }
    }
}
