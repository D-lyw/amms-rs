//! Metric Price Provider 子层。
//!
//! Metric 的每个 pool 在 swap 时调用 `priceProvider.getQuote()` 得到
//! `(bid, ask, referencePrice)`（Q64.64）。Provider 是“每个池可替换的一段合约逻辑”，
//! 不同 curator 部署的实现并不统一。
//!
//! 本模块把 provider 建模与池子的 bins / SwapMath 分开：
//! - `MetricPriceProviderModel::PriceProviderV1`：标准 `PriceProvider`（1.1.0 部署）；
//! - `MetricPriceProviderModel::AnchoredPriceProvider`：标准 `AnchoredPriceProvider`
//!   （anchor band + 可选 source）；
//! - 其他版本（NoExpiryHalfSpread、TWAP、stable-ladder 等）本轮明确标
//!   `Unsupported`，**不套通用公式**。
//!
//! 本轮只做**参数解析 + 分类**；本地 `quote()` / freshness 的实现留到下一步
//! （见 docs/metric_prop_internal.md §5 / §8）。`Unsupported` 的池不能进入路由。

use alloy::eips::BlockId;
use alloy::network::Network;
use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, Bytes, B256, I256, U256};
use alloy::providers::Provider;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::amms::error::AMMError;
use crate::amms::metric_prop::types::{
    IMetricAnchoredPriceProvider, IMetricPriceProvider, IMetricPriceProviderV1, IMetricSourceProbe,
    MetricOracleFamily,
};

/// 当前支持的标准 provider 版本。
pub const METRIC_PROVIDER_VERSION_V1_0: &str = "1.1.0";

/// 一个 Metric 池实际使用的 Price Provider 及其分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricPriceProvider {
    /// provider 合约地址（= pool 的 immutable priceProvider 或 slot3）。
    pub address: Address,
    /// `version()` 返回的原始字符串；revert 时为 None。
    pub version: Option<String>,
    /// 分类后的模型 + 它的全部静态参数。
    pub model: MetricPriceProviderModel,
}

/// Provider 模型分类。
///
/// 这里用 enum 而不是“统一公式”：不同模型的 freshness 与报价数学不同，不能共用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MetricPriceProviderModel {
    /// 标准 `PriceProvider`（单 oracle feed，v1.1.0 部署）。
    PriceProviderV1(MetricPriceProviderV1Config),
    /// 标准 `AnchoredPriceProvider`（anchor band + 可选 source）。
    AnchoredPriceProvider(MetricAnchoredPriceProviderConfig),
    /// `mainnet-noexpiry-halfspread-1.0.0`：USDC/USDT 头号池的 provider。
    /// 与 PriceProvider 的塑形相同（confidence=5000，marginStep=0），但**不做过期检查**。
    NoExpiryHalfSpread(MetricNoExpiryHalfSpreadConfig),
    /// 未能完整建模的 provider（明确不可用，不能路由）。
    Unsupported(MetricUnsupportedProvider),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricPriceProviderV1Config {
    pub offchain_oracle: Address,
    pub offchain_feed_id: B256,
    pub max_time_delta: U256,
    pub margin_step: i128,
    pub confidence_param: U256,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricNoExpiryHalfSpreadConfig {
    pub offchain_oracle: Address,
    pub offchain_feed_id: B256,
    pub confidence_param: U256,
}

/// `mainnet-noexpiry-halfspread-1.0.0` 的版本串（链上 `version()`）。
pub const METRIC_PROVIDER_VERSION_NOEXPIRY: &str = "mainnet-noexpiry-halfspread-1.0.0";

/// `AnchoredPriceProvider.source` 的已验证模型。
///
/// 5 个 source（f41a / 481a / 7263 / 928e / ad75）的 `getQuote` 数学一致：
/// 读 CompressedOracleV1 的一个 feed，返回 `mid ± spread`（见 `quote.rs`）。
/// 差异只在 feed id 的获取方式与 per-pool 的 paused guard。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MetricSourceModel {
    None,
    CompressedOracleMidSpread(MetricCompressedOracleMidSpreadSource),
    Unsupported(MetricUnsupportedProvider),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricCompressedOracleMidSpreadSource {
    /// source 合约地址。
    pub address: Address,
    /// source 读的 oracle（已核实的 5 个均为 0xe844 CompressedOracleV1）。
    pub oracle: Address,
    pub feed_id: B256,
    /// source 自己的 freshness 窗口（已核实的 5 个都是 0）。
    pub max_time_delta: U256,
    /// 允许的未来时间偏差（已核实为 0）。
    pub future_tolerance: U256,
    /// 初始化时的 per-pool paused 状态（ad75 的 `isTradingPaused(pool)`）；
    /// 其它 source 没有此 guard，恒 false。
    pub paused: bool,
    /// source 是否实现了 `isTradingPaused(pool)`（初始化时探测结果）。
    /// 只有实现了才在周期对账里刷新 `paused`，避免对无该方法的 source
    /// 每轮都发一次必定 revert 的调用。
    #[serde(default)]
    pub paused_guard_supported: bool,
}

impl MetricSourceModel {
    pub fn is_supported(&self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    pub fn oracle_inputs(&self) -> Vec<(Address, B256)> {
        match self {
            Self::CompressedOracleMidSpread(c) => vec![(c.oracle, c.feed_id)],
            _ => Vec::new(),
        }
    }

    /// 该 source 是否需要/支持 `isTradingPaused(pool)` 周期刷新。
    pub fn paused_guard_supported(&self) -> bool {
        matches!(self, Self::CompressedOracleMidSpread(c) if c.paused_guard_supported)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricAnchoredPriceProviderConfig {
    pub offchain_oracle: Address,
    pub base_feed_id: B256,
    pub quote_feed_id: B256,
    pub min_margin: U256,
    pub max_ref_staleness: U256,
    pub max_spread_mult: U256,
    pub mutable_params: bool,
    pub source: Address,
    /// 由 `source`（若存在）分类得到的 source 模型。
    pub source_model: MetricSourceModel,
    pub confidence_param: U256,
    pub base_max_staleness: U256,
    pub quote_max_staleness: U256,
    pub base_spread_mult: U256,
    pub quote_spread_mult: U256,
    pub margin_step: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricUnsupportedProvider {
    /// 为什么不能建模 / 为什么被拒绝（给人看）。
    pub reason: String,
}

impl MetricPriceProviderModel {
    /// 是否是可以进入路由的“完整建模”模型。
    pub fn is_supported(&self) -> bool {
        match self {
            Self::PriceProviderV1(_) | Self::NoExpiryHalfSpread(_) => true,
            Self::AnchoredPriceProvider(c) => c.source_model.is_supported(),
            Self::Unsupported(_) => false,
        }
    }

    /// Unsupported 模型的人类可读原因；支持的模型返回 None。
    pub fn unsupported_reason(&self) -> Option<&str> {
        match self {
            Self::Unsupported(u) => Some(&u.reason),
            _ => None,
        }
    }

    /// 该 provider 读的 oracle 地址。
    pub fn oracle_address(&self) -> Option<Address> {
        match self {
            Self::PriceProviderV1(c) => Some(c.offchain_oracle),
            Self::NoExpiryHalfSpread(c) => Some(c.offchain_oracle),
            Self::AnchoredPriceProvider(c) => Some(c.offchain_oracle),
            Self::Unsupported(_) => None,
        }
    }

    /// 该 provider 读的 oracle 家族（CompressedV1 / Pyth / Chainlink）。
    pub fn oracle_family(&self) -> Option<MetricOracleFamily> {
        self.oracle_address().map(MetricOracleFamily::from_address)
    }

    /// 该 provider 需要的全部 feed id（有序）。
    pub fn feed_ids(&self) -> Vec<B256> {
        self.oracle_inputs().into_iter().map(|(_, f)| f).collect()
    }

    /// 该 provider 的所有 (oracle 地址, feed id) 输入：anchor leg(s) + source feed。
    pub fn oracle_inputs(&self) -> Vec<(Address, B256)> {
        match self {
            Self::PriceProviderV1(c) => vec![(c.offchain_oracle, c.offchain_feed_id)],
            Self::NoExpiryHalfSpread(c) => vec![(c.offchain_oracle, c.offchain_feed_id)],
            Self::AnchoredPriceProvider(c) => {
                let mut v = vec![(c.offchain_oracle, c.base_feed_id)];
                if c.quote_feed_id != B256::ZERO {
                    v.push((c.offchain_oracle, c.quote_feed_id));
                }
                v.extend(c.source_model.oracle_inputs());
                v
            }
            Self::Unsupported(_) => Vec::new(),
        }
    }
}

impl MetricSourceModel {
    /// 读取一个 anchored `source` 的模型与参数。
    ///
    /// 已核实的三种发现方式（5 个 source 合约）：
    /// 1. `makerOracle()` + `feedId()`  → f41a / 481a / 7263
    /// 2. `oracle()` + `feedId()`        → 928e
    /// 3. `poolConfig(pool)` 的 word0 = oracle、word8 = feedId → ad75（每池不同 feed）
    ///
    /// 所有 5 个 source 的 getQuote 数学相同（CompressedOracle 的 mid±spread）。
    pub async fn fetch<N, P>(
        source: Address,
        pool_address: Address,
        provider: P,
        block: BlockId,
    ) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if source == Address::ZERO {
            return Ok(Self::None);
        }

        let probe = IMetricSourceProbe::new(source, provider.clone());

        // 1. makerOracle() → feedId()
        if let Ok(oracle) = probe.makerOracle().block(block).call().await {
            if oracle != Address::ZERO {
                let feed_id = probe.feedId().block(block).call().await?;
                let max_time_delta = probe
                    .maxTimeDelta()
                    .block(block)
                    .call()
                    .await
                    .unwrap_or(U256::ZERO);
                let future_tolerance = probe
                    .futureTolerance()
                    .block(block)
                    .call()
                    .await
                    .unwrap_or(U256::ZERO);
                let paused_call = probe
                    .isTradingPaused(pool_address)
                    .block(block)
                    .call()
                    .await;
                let (paused, paused_guard_supported) = match paused_call {
                    Ok(v) => (v, true),
                    Err(_) => (false, false),
                };
                debug!(
                    target: "amms::metric_prop::provider",
                    source = %source, %oracle, %feed_id, kind = "source.maker_oracle",
                    "classified Metric anchored source"
                );
                return Ok(Self::CompressedOracleMidSpread(
                    MetricCompressedOracleMidSpreadSource {
                        address: source,
                        oracle,
                        feed_id,
                        max_time_delta,
                        future_tolerance,
                        paused,
                        paused_guard_supported,
                    },
                ));
            }
        }

        // 2. oracle() → feedId()（928e 这类）
        if let Ok(oracle) = probe.oracle().block(block).call().await {
            if oracle != Address::ZERO {
                let feed_id = probe.feedId().block(block).call().await?;
                let max_time_delta = probe
                    .MAX_TIME_DELTA()
                    .block(block)
                    .call()
                    .await
                    .unwrap_or(U256::ZERO);
                let future_tolerance = probe
                    .futureTolerance()
                    .block(block)
                    .call()
                    .await
                    .unwrap_or(U256::ZERO);
                let paused_call = probe
                    .isTradingPaused(pool_address)
                    .block(block)
                    .call()
                    .await;
                let (paused, paused_guard_supported) = match paused_call {
                    Ok(v) => (v, true),
                    Err(_) => (false, false),
                };
                debug!(
                    target: "amms::metric_prop::provider",
                    source = %source, %oracle, %feed_id, kind = "source.oracle",
                    "classified Metric anchored source"
                );
                return Ok(Self::CompressedOracleMidSpread(
                    MetricCompressedOracleMidSpreadSource {
                        address: source,
                        oracle,
                        feed_id,
                        max_time_delta,
                        future_tolerance,
                        paused,
                        paused_guard_supported,
                    },
                ));
            }
        }

        // 3. ad75 这类：每池配置来自 poolConfig(pool)（word0=oracle，word8=feedId）。
        if let Some((oracle, feed_id)) =
            read_source_pool_config_feed::<N, P>(source, pool_address, provider.clone(), block)
                .await
        {
            let max_time_delta = probe
                .maxTimeDelta()
                .block(block)
                .call()
                .await
                .unwrap_or(U256::ZERO);
            let future_tolerance = probe
                .futureTolerance()
                .block(block)
                .call()
                .await
                .unwrap_or(U256::ZERO);
            let paused_call = probe
                .isTradingPaused(pool_address)
                .block(block)
                .call()
                .await;
            let (paused, paused_guard_supported) = match paused_call {
                Ok(v) => (v, true),
                Err(_) => (false, false),
            };
            debug!(
                target: "amms::metric_prop::provider",
                source = %source, %oracle, %feed_id, kind = "source.pool_config",
                "classified Metric anchored source"
            );
            return Ok(Self::CompressedOracleMidSpread(
                MetricCompressedOracleMidSpreadSource {
                    address: source,
                    oracle,
                    feed_id,
                    max_time_delta,
                    future_tolerance,
                    paused,
                    paused_guard_supported,
                },
            ));
        }

        Ok(Self::Unsupported(MetricUnsupportedProvider {
            reason: "unrecognized Metric anchored source (no makerOracle/oracle/poolConfig feed)"
                .into(),
        }))
    }
}

/// `poolConfig(address)` 的 selector（`keccak256("poolConfig(address)")[:4]`）。
const METRIC_SOURCE_POOL_CONFIG_SELECTOR: [u8; 4] = [0x6e, 0xdc, 0x4d, 0x66];

async fn read_source_pool_config_feed<N, P>(
    source: Address,
    pool_address: Address,
    provider: P,
    block: BlockId,
) -> Option<(Address, B256)>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&METRIC_SOURCE_POOL_CONFIG_SELECTOR);
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(pool_address.as_slice());

    let tx = N::TransactionRequest::default()
        .with_to(source)
        .with_input(Bytes::from(data));
    let out: Bytes = provider.call(tx).block(block).await.ok()?;
    if out.len() < 9 * 32 {
        return None;
    }
    let oracle = Address::from_slice(&out[12..32]);
    let feed = B256::from_slice(&out[8 * 32..9 * 32]);
    if oracle == Address::ZERO || feed == B256::ZERO {
        return None;
    }
    Some((oracle, feed))
}

/// 读取 AnchoredPriceProvider 当前的 `source()`。
///
/// 周期对账用它判断 source pointer 是否变化（`setSource` 没有池事件），
/// 只有变化或 `mutable_params` 为 true 时才重新抓整份 provider 参数。
pub async fn fetch_anchored_source<N, P>(
    provider_address: Address,
    provider: P,
    block: BlockId,
) -> Result<Address, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    IMetricAnchoredPriceProvider::new(provider_address, provider)
        .source()
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("metric: provider.source() failed: {e}")))
}

/// 读取某个 source 的 per-pool `isTradingPaused(pool)`。
///
/// 只对初始化时探测到该方法存在（`paused_guard_supported`）的 source 调用。
pub async fn fetch_source_paused<N, P>(
    source: Address,
    pool_address: Address,
    provider: P,
    block: BlockId,
) -> Result<bool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    IMetricSourceProbe::new(source, provider)
        .isTradingPaused(pool_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("metric: source.isTradingPaused() failed: {e}")))
}

impl MetricPriceProvider {
    /// 从链上读取一个 pool 的 provider：`version()` → 分类 → 参数。
    ///
    /// 只接受 `version() == "1.1.0"` 的标准 `PriceProvider` / `AnchoredPriceProvider`；
    /// 其余一律 `Unsupported`（这是用户确认的第一版边界）。
    pub async fn fetch<N, P>(
        address: Address,
        pool_address: Address,
        provider: P,
        block: BlockId,
    ) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if address == Address::ZERO {
            return Ok(Self {
                address,
                version: None,
                model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
                    reason: "zero price provider address".into(),
                }),
            });
        }

        let version = IMetricPriceProvider::new(address, provider.clone())
            .version()
            .block(block)
            .call()
            .await
            .ok();

        let Some(version_str) = version.clone() else {
            return Ok(Self {
                address,
                version,
                model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
                    reason: "provider.version() reverted (unrecognized custom provider)".into(),
                }),
            });
        };

        if version_str != METRIC_PROVIDER_VERSION_V1_0 {
            if version_str == METRIC_PROVIDER_VERSION_NOEXPIRY {
                let c = IMetricPriceProviderV1::new(address, provider.clone());
                let offchain_oracle = c.offchainOracle().block(block).call().await?;
                let offchain_feed_id = c.offchainFeedId().block(block).call().await?;
                let confidence_param = c.confidenceParam().block(block).call().await?;
                return Ok(Self {
                    address,
                    version,
                    model: MetricPriceProviderModel::NoExpiryHalfSpread(
                        MetricNoExpiryHalfSpreadConfig {
                            offchain_oracle,
                            offchain_feed_id,
                            confidence_param,
                        },
                    ),
                });
            }
            return Ok(Self {
                address,
                version,
                model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
                    reason: format!(
                        "provider version {version_str:?} is not supported (only 1.1.0)"
                    ),
                }),
            });
        }

        // 1.1.0 里有两类标准模板：先看 PriceProvider 的 `offchainFeedId()` 是否可调。
        let is_plain = IMetricPriceProviderV1::new(address, provider.clone())
            .offchainFeedId()
            .block(block)
            .call()
            .await
            .is_ok();

        if is_plain {
            let c = IMetricPriceProviderV1::new(address, provider.clone());
            let offchain_oracle = c.offchainOracle().block(block).call().await?;
            let offchain_feed_id = c.offchainFeedId().block(block).call().await?;
            let max_time_delta = c.MAX_TIME_DELTA().block(block).call().await?;
            let margin_step_i = c.marginStep().block(block).call().await?;
            let margin_step = i128::try_from(margin_step_i).map_err(|_| {
                AMMError::Msg(format!("metric: marginStep out of i128: {margin_step_i}"))
            })?;
            let confidence_param = c.confidenceParam().block(block).call().await?;

            debug!(
                target: "amms::metric_prop::provider",
                provider = %address,
                version = METRIC_PROVIDER_VERSION_V1_0,
                kind = "price_provider_v1",
                "classified Metric price provider"
            );

            return Ok(Self {
                address,
                version,
                model: MetricPriceProviderModel::PriceProviderV1(MetricPriceProviderV1Config {
                    offchain_oracle,
                    offchain_feed_id,
                    max_time_delta,
                    margin_step,
                    confidence_param,
                }),
            });
        }

        // 再看 AnchoredPriceProvider 的 `baseFeedId()` 是否可调。
        let is_anchored = IMetricAnchoredPriceProvider::new(address, provider.clone())
            .baseFeedId()
            .block(block)
            .call()
            .await
            .is_ok();

        if is_anchored {
            let c = IMetricAnchoredPriceProvider::new(address, provider.clone());
            let offchain_oracle = c.offchainOracle().block(block).call().await?;
            let base_feed_id = c.baseFeedId().block(block).call().await?;
            let quote_feed_id = c.quoteFeedId().block(block).call().await?;
            let min_margin = c.minMargin().block(block).call().await?;
            let max_ref_staleness = c.MAX_REF_STALENESS().block(block).call().await?;
            let max_spread_mult = c.maxSpreadMult().block(block).call().await?;
            let mutable_params = c.MUTABLE_PARAMS().block(block).call().await?;
            let source = c.source().block(block).call().await?;
            let source_model =
                MetricSourceModel::fetch::<N, P>(source, pool_address, provider.clone(), block)
                    .await?;
            let confidence_param = c.confidenceParam().block(block).call().await?;
            let base_max_staleness = c.baseMaxStaleness().block(block).call().await?;
            let quote_max_staleness = c.quoteMaxStaleness().block(block).call().await?;
            let base_spread_mult = c.baseSpreadMult().block(block).call().await?;
            let quote_spread_mult = c.quoteSpreadMult().block(block).call().await?;
            let margin_step_i = c.marginStep().block(block).call().await?;
            let margin_step = i128::try_from(margin_step_i).map_err(|_| {
                AMMError::Msg(format!("metric: marginStep out of i128: {margin_step_i}"))
            })?;

            debug!(
                target: "amms::metric_prop::provider",
                provider = %address,
                version = METRIC_PROVIDER_VERSION_V1_0,
                kind = "anchored_price_provider",
                has_source = source != Address::ZERO,
                "classified Metric price provider"
            );

            return Ok(Self {
                address,
                version,
                model: MetricPriceProviderModel::AnchoredPriceProvider(
                    MetricAnchoredPriceProviderConfig {
                        offchain_oracle,
                        base_feed_id,
                        quote_feed_id,
                        min_margin,
                        max_ref_staleness,
                        max_spread_mult,
                        mutable_params,
                        source,
                        source_model,
                        confidence_param,
                        base_max_staleness,
                        quote_max_staleness,
                        base_spread_mult,
                        quote_spread_mult,
                        margin_step,
                    },
                ),
            });
        }

        Ok(Self {
            address,
            version,
            model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
                reason: "1.1.0 provider does not match PriceProvider or AnchoredPriceProvider"
                    .into(),
            }),
        })
    }
}

/// `marginStep` 的 i128 边界（链上 i256 取值，正常都在 ±1e18 内）。
pub fn i256_to_i128(v: I256) -> Option<i128> {
    i128::try_from(v).ok()
}
