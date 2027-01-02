//! Metric PriceProvider / Source 的批量链上分类。
//!
//! 旧实现每个池串行调用 `version()`、分支探测 getter、再逐个读取参数；
//! 50+ 池会产生上千次独立 `eth_call`。这里把同一阶段的所有池合并成
//! Multicall3 `aggregate3`：
//!
//! 1. 全部 `version()`；
//! 2. 1.1.0 的 `offchainFeedId()` / `baseFeedId()` 形状探测与公共参数；
//! 3. Plain / Anchored 的剩余参数；
//! 4. Anchored source 的候选 getter（makerOracle / oracle / poolConfig）探测。
//!
//! 允许失败的探测调用统一用 `allowFailure=true`，逐项检查 `success`，
//! 语义与原来逐调用 `.call().await` / `.ok()` 保持一致。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    sol_types::SolCall,
};
use tracing::debug;

use crate::core::error::AMMError;

use super::{
    multicall::{aggregate3_batch, BatchCall},
    provider::{
        i256_to_i128, margin_step_within_bounds, MetricAnchoredPriceProviderConfig,
        MetricCompressedOracleMidSpreadSource, MetricNoExpiryHalfSpreadConfig, MetricPriceProvider,
        MetricPriceProviderModel, MetricPriceProviderV1Config, MetricSourceModel,
        MetricUnsupportedProvider, METRIC_PROVIDER_VERSION_NOEXPIRY, METRIC_PROVIDER_VERSION_V1_0,
    },
    types::{
        IMetricAnchoredPriceProvider, IMetricPriceProvider, IMetricPriceProviderV1,
        IMetricSourceProbe,
    },
};

/// 单次 Multicall 的调用数上限。
const MAX_CALLS_PER_BATCH: usize = 200;

/// `poolConfig(address)` 的 selector（`keccak256("poolConfig(address)")[:4]`）。
const METRIC_SOURCE_POOL_CONFIG_SELECTOR: [u8; 4] = [0x6e, 0xdc, 0x4d, 0x66];

#[derive(Debug, Clone, Copy)]
pub(crate) struct MetricProviderRequest {
    pub(crate) address: Address,
    pub(crate) pool_address: Address,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MetricSourceRequest {
    pub(crate) source: Address,
    pub(crate) pool_address: Address,
}

fn batch_call(target: Address, data: Vec<u8>) -> BatchCall {
    BatchCall::new(target, data)
}

async fn run_calls<N, P>(
    provider: &P,
    block: BlockId,
    calls: Vec<BatchCall>,
) -> Result<Vec<super::multicall::BatchResult>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    aggregate3_batch(provider, block, calls, MAX_CALLS_PER_BATCH).await
}

fn unsupported(
    address: Address,
    version: Option<String>,
    reason: impl Into<String>,
) -> MetricPriceProvider {
    MetricPriceProvider {
        address,
        version,
        model: MetricPriceProviderModel::Unsupported(MetricUnsupportedProvider {
            reason: reason.into(),
        }),
    }
}

fn provider_field_error(address: Address, field: &'static str) -> AMMError {
    AMMError::Msg(format!("metric: provider {address}: {field} unavailable"))
}

#[derive(Default)]
struct ProviderFields {
    offchain_oracle: Option<Address>,
    offchain_feed_id: Option<B256>,
    base_feed_id: Option<B256>,
    quote_feed_id: Option<B256>,
    confidence_param: Option<U256>,
    max_time_delta: Option<U256>,
    margin_step: Option<i128>,
    min_margin: Option<U256>,
    max_ref_staleness: Option<U256>,
    max_spread_mult: Option<U256>,
    mutable_params: Option<bool>,
    source: Option<Address>,
    base_max_staleness: Option<U256>,
    quote_max_staleness: Option<U256>,
    base_spread_mult: Option<U256>,
    quote_spread_mult: Option<U256>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Done,
    Standard,
    NoExpiry,
    Plain,
    Anchored,
    Source,
}

#[derive(Debug, Clone, Copy)]
enum ProbeKind {
    OffchainFeedId,
    BaseFeedId,
    OffchainOracle,
    ConfidenceParam,
}

#[derive(Debug, Clone, Copy)]
enum ParamKind {
    MaxTimeDelta,
    MarginStep,
    QuoteFeedId,
    MinMargin,
    MaxRefStaleness,
    MaxSpreadMult,
    MutableParams,
    Source,
    BaseMaxStaleness,
    QuoteMaxStaleness,
    BaseSpreadMult,
    QuoteSpreadMult,
}

fn plain_config(fields: &ProviderFields) -> Result<MetricPriceProviderV1Config, &'static str> {
    let margin_step = fields.margin_step.ok_or("marginStep")?;
    if !margin_step_within_bounds(margin_step) {
        return Err("marginStep out of range");
    }
    Ok(MetricPriceProviderV1Config {
        offchain_oracle: fields.offchain_oracle.ok_or("offchainOracle")?,
        offchain_feed_id: fields.offchain_feed_id.ok_or("offchainFeedId")?,
        max_time_delta: fields.max_time_delta.ok_or("MAX_TIME_DELTA")?,
        margin_step,
        confidence_param: fields.confidence_param.ok_or("confidenceParam")?,
    })
}

fn noexpiry_config(
    fields: &ProviderFields,
) -> Result<MetricNoExpiryHalfSpreadConfig, &'static str> {
    Ok(MetricNoExpiryHalfSpreadConfig {
        offchain_oracle: fields.offchain_oracle.ok_or("offchainOracle")?,
        offchain_feed_id: fields.offchain_feed_id.ok_or("offchainFeedId")?,
        confidence_param: fields.confidence_param.ok_or("confidenceParam")?,
    })
}

fn anchored_config(
    fields: &ProviderFields,
) -> Result<MetricAnchoredPriceProviderConfig, &'static str> {
    let margin_step = fields.margin_step.ok_or("marginStep")?;
    if !margin_step_within_bounds(margin_step) {
        return Err("marginStep out of range");
    }
    Ok(MetricAnchoredPriceProviderConfig {
        offchain_oracle: fields.offchain_oracle.ok_or("offchainOracle")?,
        base_feed_id: fields.base_feed_id.ok_or("baseFeedId")?,
        quote_feed_id: fields.quote_feed_id.ok_or("quoteFeedId")?,
        min_margin: fields.min_margin.ok_or("minMargin")?,
        max_ref_staleness: fields.max_ref_staleness.ok_or("MAX_REF_STALENESS")?,
        max_spread_mult: fields.max_spread_mult.ok_or("maxSpreadMult")?,
        mutable_params: fields.mutable_params.ok_or("MUTABLE_PARAMS")?,
        source: fields.source.ok_or("source")?,
        source_model: MetricSourceModel::None,
        confidence_param: fields.confidence_param.ok_or("confidenceParam")?,
        base_max_staleness: fields.base_max_staleness.ok_or("baseMaxStaleness")?,
        quote_max_staleness: fields.quote_max_staleness.ok_or("quoteMaxStaleness")?,
        base_spread_mult: fields.base_spread_mult.ok_or("baseSpreadMult")?,
        quote_spread_mult: fields.quote_spread_mult.ok_or("quoteSpreadMult")?,
        margin_step,
    })
}

/// 批量分类 providers（入参顺序即返回顺序）。
///
/// 外层 `Err` 只代表 Multicall 基础设施失败；单个 provider 的读取/解码失败
/// 放在内层 `Err`，provider 不受支持则是内层 `Ok(Unsupported)`。
pub(crate) async fn fetch_metric_providers_batch<N, P>(
    requests: &[MetricProviderRequest],
    provider: &P,
    block: BlockId,
) -> Result<Vec<Result<MetricPriceProvider, AMMError>>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let n = requests.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut outputs: Vec<Option<Result<MetricPriceProvider, AMMError>>> =
        (0..n).map(|_| None).collect();
    let mut versions: Vec<Option<String>> = vec![None; n];
    let mut fields: Vec<ProviderFields> = (0..n).map(|_| ProviderFields::default()).collect();
    let mut stages: Vec<Stage> = vec![Stage::Done; n];

    // --- 1) version() -----------------------------------------------------
    let mut calls = Vec::new();
    let mut meta = Vec::new();
    for (i, request) in requests.iter().enumerate() {
        if request.address == Address::ZERO {
            outputs[i] = Some(Ok(unsupported(
                request.address,
                None,
                "zero price provider address",
            )));
            continue;
        }
        calls.push(batch_call(
            request.address,
            IMetricPriceProvider::versionCall {}.abi_encode(),
        ));
        meta.push(i);
    }
    if !calls.is_empty() {
        let results = run_calls::<N, P>(provider, block, calls).await?;
        for (i, result) in meta.into_iter().zip(results) {
            let version = if result.success {
                IMetricPriceProvider::versionCall::abi_decode_returns(&result.data).ok()
            } else {
                None
            };
            versions[i] = version.clone();
            let address = requests[i].address;
            match version {
                None => {
                    outputs[i] = Some(Ok(unsupported(
                        address,
                        None,
                        "provider.version() reverted (unrecognized custom provider)",
                    )));
                }
                Some(v) if v == METRIC_PROVIDER_VERSION_V1_0 => {
                    stages[i] = Stage::Standard;
                }
                Some(v) if v == METRIC_PROVIDER_VERSION_NOEXPIRY => {
                    stages[i] = Stage::NoExpiry;
                }
                Some(v) => {
                    outputs[i] = Some(Ok(unsupported(
                        address,
                        Some(v.clone()),
                        format!("provider version {v:?} is not supported (only 1.1.0)"),
                    )));
                }
            }
        }
    }

    // --- 2) 形状探测 + 公共参数 -------------------------------------------
    let mut calls = Vec::new();
    let mut meta = Vec::new();
    for (i, request) in requests.iter().enumerate() {
        match stages[i] {
            Stage::NoExpiry => {
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::offchainOracleCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::OffchainOracle));
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::offchainFeedIdCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::OffchainFeedId));
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::confidenceParamCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::ConfidenceParam));
            }
            Stage::Standard => {
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::offchainFeedIdCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::OffchainFeedId));
                calls.push(batch_call(
                    request.address,
                    IMetricAnchoredPriceProvider::baseFeedIdCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::BaseFeedId));
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::offchainOracleCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::OffchainOracle));
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::confidenceParamCall {}.abi_encode(),
                ));
                meta.push((i, ProbeKind::ConfidenceParam));
            }
            _ => {}
        }
    }
    if !calls.is_empty() {
        let results = run_calls::<N, P>(provider, block, calls).await?;
        for ((i, kind), result) in meta.into_iter().zip(results) {
            if !result.success {
                continue;
            }
            match kind {
                ProbeKind::OffchainFeedId => {
                    fields[i].offchain_feed_id =
                        IMetricPriceProviderV1::offchainFeedIdCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ProbeKind::BaseFeedId => {
                    fields[i].base_feed_id =
                        IMetricAnchoredPriceProvider::baseFeedIdCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ProbeKind::OffchainOracle => {
                    fields[i].offchain_oracle =
                        IMetricPriceProviderV1::offchainOracleCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ProbeKind::ConfidenceParam => {
                    fields[i].confidence_param =
                        IMetricPriceProviderV1::confidenceParamCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
            }
        }
    }

    // 根据探测结果决定具体模板。
    for i in 0..n {
        let address = requests[i].address;
        match stages[i] {
            Stage::NoExpiry => match noexpiry_config(&fields[i]) {
                Ok(config) => {
                    outputs[i] = Some(Ok(MetricPriceProvider {
                        address,
                        version: versions[i].clone(),
                        model: MetricPriceProviderModel::NoExpiryHalfSpread(config),
                    }));
                    stages[i] = Stage::Done;
                }
                Err(field) => {
                    outputs[i] = Some(Err(provider_field_error(address, field)));
                    stages[i] = Stage::Done;
                }
            },
            Stage::Standard => {
                if fields[i].offchain_feed_id.is_some() {
                    if fields[i].offchain_oracle.is_none() {
                        outputs[i] = Some(Err(provider_field_error(address, "offchainOracle")));
                        stages[i] = Stage::Done;
                    } else if fields[i].confidence_param.is_none() {
                        outputs[i] = Some(Err(provider_field_error(address, "confidenceParam")));
                        stages[i] = Stage::Done;
                    } else {
                        stages[i] = Stage::Plain;
                    }
                } else if fields[i].base_feed_id.is_some() {
                    if fields[i].offchain_oracle.is_none() {
                        outputs[i] = Some(Err(provider_field_error(address, "offchainOracle")));
                        stages[i] = Stage::Done;
                    } else if fields[i].confidence_param.is_none() {
                        outputs[i] = Some(Err(provider_field_error(address, "confidenceParam")));
                        stages[i] = Stage::Done;
                    } else {
                        stages[i] = Stage::Anchored;
                    }
                } else {
                    outputs[i] = Some(Ok(unsupported(
                        address,
                        versions[i].clone(),
                        "1.1.0 provider does not match PriceProvider or AnchoredPriceProvider",
                    )));
                    stages[i] = Stage::Done;
                }
            }
            _ => {}
        }
    }

    // --- 3) Plain / Anchored 剩余参数 -------------------------------------
    let mut calls = Vec::new();
    let mut meta = Vec::new();
    for (i, request) in requests.iter().enumerate() {
        match stages[i] {
            Stage::Plain => {
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::MAX_TIME_DELTACall {}.abi_encode(),
                ));
                meta.push((i, ParamKind::MaxTimeDelta));
                calls.push(batch_call(
                    request.address,
                    IMetricPriceProviderV1::marginStepCall {}.abi_encode(),
                ));
                meta.push((i, ParamKind::MarginStep));
            }
            Stage::Anchored => {
                let c = |data: Vec<u8>,
                         kind: ParamKind,
                         calls: &mut Vec<BatchCall>,
                         meta: &mut Vec<(usize, ParamKind)>| {
                    calls.push(batch_call(request.address, data));
                    meta.push((i, kind));
                };
                c(
                    IMetricAnchoredPriceProvider::quoteFeedIdCall {}.abi_encode(),
                    ParamKind::QuoteFeedId,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::minMarginCall {}.abi_encode(),
                    ParamKind::MinMargin,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::MAX_REF_STALENESSCall {}.abi_encode(),
                    ParamKind::MaxRefStaleness,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::maxSpreadMultCall {}.abi_encode(),
                    ParamKind::MaxSpreadMult,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::MUTABLE_PARAMSCall {}.abi_encode(),
                    ParamKind::MutableParams,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::sourceCall {}.abi_encode(),
                    ParamKind::Source,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::baseMaxStalenessCall {}.abi_encode(),
                    ParamKind::BaseMaxStaleness,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::quoteMaxStalenessCall {}.abi_encode(),
                    ParamKind::QuoteMaxStaleness,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::baseSpreadMultCall {}.abi_encode(),
                    ParamKind::BaseSpreadMult,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::quoteSpreadMultCall {}.abi_encode(),
                    ParamKind::QuoteSpreadMult,
                    &mut calls,
                    &mut meta,
                );
                c(
                    IMetricAnchoredPriceProvider::marginStepCall {}.abi_encode(),
                    ParamKind::MarginStep,
                    &mut calls,
                    &mut meta,
                );
            }
            _ => {}
        }
    }
    if !calls.is_empty() {
        let results = run_calls::<N, P>(provider, block, calls).await?;
        for ((i, kind), result) in meta.into_iter().zip(results) {
            if !result.success {
                continue;
            }
            match kind {
                ParamKind::MaxTimeDelta => {
                    fields[i].max_time_delta =
                        IMetricPriceProviderV1::MAX_TIME_DELTACall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::MarginStep => {
                    let value = IMetricAnchoredPriceProvider::marginStepCall::abi_decode_returns(
                        &result.data,
                    )
                    .ok();
                    fields[i].margin_step = value.and_then(i256_to_i128);
                }
                ParamKind::QuoteFeedId => {
                    fields[i].quote_feed_id =
                        IMetricAnchoredPriceProvider::quoteFeedIdCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::MinMargin => {
                    fields[i].min_margin =
                        IMetricAnchoredPriceProvider::minMarginCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::MaxRefStaleness => {
                    fields[i].max_ref_staleness =
                        IMetricAnchoredPriceProvider::MAX_REF_STALENESSCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::MaxSpreadMult => {
                    fields[i].max_spread_mult =
                        IMetricAnchoredPriceProvider::maxSpreadMultCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::MutableParams => {
                    fields[i].mutable_params =
                        IMetricAnchoredPriceProvider::MUTABLE_PARAMSCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::Source => {
                    fields[i].source =
                        IMetricAnchoredPriceProvider::sourceCall::abi_decode_returns(&result.data)
                            .ok();
                }
                ParamKind::BaseMaxStaleness => {
                    fields[i].base_max_staleness =
                        IMetricAnchoredPriceProvider::baseMaxStalenessCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::QuoteMaxStaleness => {
                    fields[i].quote_max_staleness =
                        IMetricAnchoredPriceProvider::quoteMaxStalenessCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::BaseSpreadMult => {
                    fields[i].base_spread_mult =
                        IMetricAnchoredPriceProvider::baseSpreadMultCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
                ParamKind::QuoteSpreadMult => {
                    fields[i].quote_spread_mult =
                        IMetricAnchoredPriceProvider::quoteSpreadMultCall::abi_decode_returns(
                            &result.data,
                        )
                        .ok();
                }
            }
        }
    }

    // Plain / Anchored（source == 0）可以直接产出；非零 source 等下面的批量探测。
    for i in 0..n {
        let address = requests[i].address;
        match stages[i] {
            Stage::Plain => match plain_config(&fields[i]) {
                Ok(config) => {
                    debug!(
                        target: "amms::metric_prop::provider",
                        provider = %address,
                        version = METRIC_PROVIDER_VERSION_V1_0,
                        kind = "price_provider_v1",
                        "classified Metric price provider"
                    );
                    outputs[i] = Some(Ok(MetricPriceProvider {
                        address,
                        version: versions[i].clone(),
                        model: MetricPriceProviderModel::PriceProviderV1(config),
                    }));
                    stages[i] = Stage::Done;
                }
                Err(field) => {
                    outputs[i] = Some(Err(provider_field_error(address, field)));
                    stages[i] = Stage::Done;
                }
            },
            Stage::Anchored => match anchored_config(&fields[i]) {
                Ok(config) => {
                    if config.source == Address::ZERO {
                        outputs[i] = Some(Ok(build_anchored(address, versions[i].clone(), config)));
                        stages[i] = Stage::Done;
                    } else {
                        stages[i] = Stage::Source;
                    }
                }
                Err(field) => {
                    outputs[i] = Some(Err(provider_field_error(address, field)));
                    stages[i] = Stage::Done;
                }
            },
            _ => {}
        }
    }

    // --- 4) Anchored source 批量探测 --------------------------------------
    let pending: Vec<(usize, MetricSourceRequest)> = (0..n)
        .filter(|&i| stages[i] == Stage::Source)
        .map(|i| {
            (
                i,
                MetricSourceRequest {
                    source: fields[i].source.unwrap_or(Address::ZERO),
                    pool_address: requests[i].pool_address,
                },
            )
        })
        .collect();
    if !pending.is_empty() {
        let source_requests: Vec<_> = pending.iter().map(|(_, req)| *req).collect();
        let source_results = fetch_sources_batch::<N, P>(&source_requests, provider, block).await?;
        for ((i, _), result) in pending.into_iter().zip(source_results) {
            let address = requests[i].address;
            match result {
                Ok(source_model) => match anchored_config(&fields[i]) {
                    Ok(mut config) => {
                        config.source_model = source_model;
                        outputs[i] = Some(Ok(build_anchored(address, versions[i].clone(), config)));
                    }
                    Err(field) => {
                        outputs[i] = Some(Err(provider_field_error(address, field)));
                    }
                },
                Err(e) => outputs[i] = Some(Err(e)),
            }
            stages[i] = Stage::Done;
        }
    }

    Ok(outputs
        .into_iter()
        .map(|output| {
            output.unwrap_or_else(|| {
                Err(AMMError::Msg(
                    "metric: provider classification incomplete".into(),
                ))
            })
        })
        .collect())
}

fn build_anchored(
    address: Address,
    version: Option<String>,
    config: MetricAnchoredPriceProviderConfig,
) -> MetricPriceProvider {
    debug!(
        target: "amms::metric_prop::provider",
        provider = %address,
        version = METRIC_PROVIDER_VERSION_V1_0,
        kind = "anchored_price_provider",
        has_source = config.source != Address::ZERO,
        "classified Metric price provider"
    );
    MetricPriceProvider {
        address,
        version,
        model: MetricPriceProviderModel::AnchoredPriceProvider(config),
    }
}

#[derive(Default)]
struct SourceFields {
    maker_oracle: Option<Address>,
    oracle: Option<Address>,
    feed_id: Option<B256>,
    max_time_delta_camel: Option<U256>,
    max_time_delta_upper: Option<U256>,
    future_tolerance: Option<U256>,
    paused: Option<bool>,
    pool_config: Option<(Address, B256)>,
}

#[derive(Debug, Clone, Copy)]
enum SourceKind {
    MakerOracle,
    Oracle,
    FeedId,
    MaxTimeDeltaCamel,
    MaxTimeDeltaUpper,
    FutureTolerance,
    TradingPaused,
    PoolConfig,
}

fn source_pool_config_calldata(pool_address: Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&METRIC_SOURCE_POOL_CONFIG_SELECTOR);
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(pool_address.as_slice());
    data
}

fn decode_source_pool_config(data: &[u8]) -> Option<(Address, B256)> {
    if data.len() < 9 * 32 {
        return None;
    }
    let oracle = Address::from_slice(&data[12..32]);
    let feed = B256::from_slice(&data[8 * 32..9 * 32]);
    if oracle == Address::ZERO || feed == B256::ZERO {
        return None;
    }
    Some((oracle, feed))
}

fn compressed_source_model(
    source: Address,
    oracle: Address,
    feed_id: B256,
    max_time_delta: U256,
    future_tolerance: U256,
    paused: Option<bool>,
) -> MetricSourceModel {
    MetricSourceModel::CompressedOracleMidSpread(MetricCompressedOracleMidSpreadSource {
        address: source,
        oracle,
        feed_id,
        max_time_delta,
        future_tolerance,
        paused: paused.unwrap_or(false),
        paused_guard_supported: paused.is_some(),
    })
}

/// 批量分类 Anchored source（makerOracle / oracle / poolConfig 三种发现方式）。
///
/// 返回顺序与请求一致；`source == Address::ZERO` 返回 `Ok(MetricSourceModel::None)`。
pub(crate) async fn fetch_sources_batch<N, P>(
    requests: &[MetricSourceRequest],
    provider: &P,
    block: BlockId,
) -> Result<Vec<Result<MetricSourceModel, AMMError>>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let n = requests.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut outputs: Vec<Option<Result<MetricSourceModel, AMMError>>> =
        (0..n).map(|_| None).collect();
    let mut fields: Vec<SourceFields> = (0..n).map(|_| SourceFields::default()).collect();

    let mut calls = Vec::new();
    let mut meta = Vec::new();
    for (i, request) in requests.iter().enumerate() {
        if request.source == Address::ZERO {
            outputs[i] = Some(Ok(MetricSourceModel::None));
            continue;
        }
        let source = request.source;
        let mut push = |data: Vec<u8>, kind: SourceKind| {
            calls.push(batch_call(source, data));
            meta.push((i, kind));
        };
        push(
            IMetricSourceProbe::makerOracleCall {}.abi_encode(),
            SourceKind::MakerOracle,
        );
        push(
            IMetricSourceProbe::oracleCall {}.abi_encode(),
            SourceKind::Oracle,
        );
        push(
            IMetricSourceProbe::feedIdCall {}.abi_encode(),
            SourceKind::FeedId,
        );
        push(
            IMetricSourceProbe::maxTimeDeltaCall {}.abi_encode(),
            SourceKind::MaxTimeDeltaCamel,
        );
        push(
            IMetricSourceProbe::MAX_TIME_DELTACall {}.abi_encode(),
            SourceKind::MaxTimeDeltaUpper,
        );
        push(
            IMetricSourceProbe::futureToleranceCall {}.abi_encode(),
            SourceKind::FutureTolerance,
        );
        push(
            IMetricSourceProbe::isTradingPausedCall {
                pool: request.pool_address,
            }
            .abi_encode(),
            SourceKind::TradingPaused,
        );
        push(
            source_pool_config_calldata(request.pool_address),
            SourceKind::PoolConfig,
        );
    }

    if !calls.is_empty() {
        let results = run_calls::<N, P>(provider, block, calls).await?;
        for ((i, kind), result) in meta.into_iter().zip(results) {
            if !result.success {
                continue;
            }
            match kind {
                SourceKind::MakerOracle => {
                    fields[i].maker_oracle =
                        IMetricSourceProbe::makerOracleCall::abi_decode_returns(&result.data).ok();
                }
                SourceKind::Oracle => {
                    fields[i].oracle =
                        IMetricSourceProbe::oracleCall::abi_decode_returns(&result.data).ok();
                }
                SourceKind::FeedId => {
                    fields[i].feed_id =
                        IMetricSourceProbe::feedIdCall::abi_decode_returns(&result.data).ok();
                }
                SourceKind::MaxTimeDeltaCamel => {
                    fields[i].max_time_delta_camel =
                        IMetricSourceProbe::maxTimeDeltaCall::abi_decode_returns(&result.data).ok();
                }
                SourceKind::MaxTimeDeltaUpper => {
                    fields[i].max_time_delta_upper =
                        IMetricSourceProbe::MAX_TIME_DELTACall::abi_decode_returns(&result.data)
                            .ok();
                }
                SourceKind::FutureTolerance => {
                    fields[i].future_tolerance =
                        IMetricSourceProbe::futureToleranceCall::abi_decode_returns(&result.data)
                            .ok();
                }
                SourceKind::TradingPaused => {
                    fields[i].paused =
                        IMetricSourceProbe::isTradingPausedCall::abi_decode_returns(&result.data)
                            .ok();
                }
                SourceKind::PoolConfig => {
                    fields[i].pool_config = decode_source_pool_config(&result.data);
                }
            }
        }
    }

    for i in 0..n {
        if outputs[i].is_some() {
            continue;
        }
        let request = requests[i];
        let work = &fields[i];
        if let Some(oracle) = work.maker_oracle.filter(|o| *o != Address::ZERO) {
            let Some(feed_id) = work.feed_id else {
                outputs[i] = Some(Err(AMMError::Msg(format!(
                    "metric: source {} feedId() failed",
                    request.source
                ))));
                continue;
            };
            debug!(
                target: "amms::metric_prop::provider",
                source = %request.source, %oracle, %feed_id, kind = "source.maker_oracle",
                "classified Metric anchored source"
            );
            outputs[i] = Some(Ok(compressed_source_model(
                request.source,
                oracle,
                feed_id,
                work.max_time_delta_camel.unwrap_or(U256::ZERO),
                work.future_tolerance.unwrap_or(U256::ZERO),
                work.paused,
            )));
        } else if let Some(oracle) = work.oracle.filter(|o| *o != Address::ZERO) {
            let Some(feed_id) = work.feed_id else {
                outputs[i] = Some(Err(AMMError::Msg(format!(
                    "metric: source {} feedId() failed",
                    request.source
                ))));
                continue;
            };
            debug!(
                target: "amms::metric_prop::provider",
                source = %request.source, %oracle, %feed_id, kind = "source.oracle",
                "classified Metric anchored source"
            );
            outputs[i] = Some(Ok(compressed_source_model(
                request.source,
                oracle,
                feed_id,
                work.max_time_delta_upper.unwrap_or(U256::ZERO),
                work.future_tolerance.unwrap_or(U256::ZERO),
                work.paused,
            )));
        } else if let Some((oracle, feed_id)) = work.pool_config {
            debug!(
                target: "amms::metric_prop::provider",
                source = %request.source, %oracle, %feed_id, kind = "source.pool_config",
                "classified Metric anchored source"
            );
            outputs[i] = Some(Ok(compressed_source_model(
                request.source,
                oracle,
                feed_id,
                work.max_time_delta_camel.unwrap_or(U256::ZERO),
                work.future_tolerance.unwrap_or(U256::ZERO),
                work.paused,
            )));
        } else {
            outputs[i] = Some(Ok(MetricSourceModel::Unsupported(
                MetricUnsupportedProvider {
                    reason:
                        "unrecognized Metric anchored source (no makerOracle/oracle/poolConfig feed)"
                            .into(),
                },
            )));
        }
    }

    Ok(outputs
        .into_iter()
        .map(|output| {
            output.unwrap_or_else(|| {
                Err(AMMError::Msg(
                    "metric: source classification incomplete".into(),
                ))
            })
        })
        .collect())
}
