//! Titan PropAMM 报价流基础设施(M1)。
//!
//! 所有 Ethereum PropAMM venue(Fermi/bopAMM/Kipseli/...)共用的数据源:
//!
//! - **state overrides 流 v2**(WS `pamm_quote_stream_v2` / RPC `titan_getPammVenues`):
//!   携带各 venue 的最新 lane 槽位(`stateDiff`)+ 余额/随机数 override——这是链上看不到的
//!   高频报价状态,裸 `eth_call`/链上存储只能看到过时值;
//! - 每条消息为**完整快照、最新者胜**;消息带 beacon `slot`,模拟时必须把 block time 固定为
//!   `BEACON_GENESIS_TS + slot*12` 才能通过 venue 的报价新鲜度检查(`StaleUpdate`);
//! - 流是 maker opt-in + 节流,Titan 对 >400ms 未更新的报价从流中淘汰;断线只能回到
//!   最新快照(无历史),用 RPC 拉一次最新快照 rebase 后重连;
//! - **price-levels 流 v2**(WS `pamm_price_levels_v2` / RPC `titan_getPammBooks`):
//!   Titan 预报价梯子(`Simulated` = EVM 实测,`Interpolated` = 线性插值),每条消息为
//!   完整快照、最新者胜;**不参与状态同步**,仅供交叉验证/机会发现。
//! - **WS 代理**：设置 `HTTPS_PROXY`/`ALL_PROXY` 时 overrides/price-levels 连接走
//!   HTTP CONNECT 或 SOCKS5（无认证），`NO_PROXY` 可排除 host；HTTP 快照/reqwest
//!   由 reqwest 自身读取同一组 env。直连 Titan 推送可能滞后，生产建议按需配置。
//!
//! 消费方(如 `fermi_prop`)以 `Arc<TitanOverridesSnapshot>` 拿到最新状态,按 slot 版本
//! 更新本地 lane/余额缓存并触发下游变化检测。

use std::collections::HashMap;
use std::io;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use alloy::primitives::{Address, B256, U256};
use async_stream::stream;
use futures::{SinkExt, Stream, StreamExt};
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    client_async_tls_with_config, connect_async,
    tungstenite::{
        client::IntoClientRequest, handshake::client::Response, protocol::Message, Error as WsError,
    },
    MaybeTlsStream, WebSocketStream,
};
use tracing::{debug, error, info, warn};

type TitanWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn proxy_error(message: impl Into<String>) -> WsError {
    WsError::Io(io::Error::new(io::ErrorKind::Other, message.into()))
}

fn no_proxy_matches_value(host: &str, raw: &str) -> bool {
    let host = host.to_ascii_lowercase();
    for entry in raw.split(',') {
        let mut entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if let Some((h, port)) = entry.rsplit_once(':') {
            if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
                entry = h.to_string();
            }
        }
        let entry = entry.trim_start_matches('.');
        if host == entry || host.ends_with(&format!(".{entry}")) {
            return true;
        }
    }
    false
}

fn no_proxy_matches(host: &str) -> bool {
    let raw = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    no_proxy_matches_value(host, &raw)
}

fn proxy_for_url(target: &reqwest::Url) -> Option<reqwest::Url> {
    let host = target.host_str()?;
    if no_proxy_matches(host) {
        return None;
    }
    let keys: &[&str] = if target.scheme() == "wss" {
        &[
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    let raw = keys
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))?;
    reqwest::Url::parse(raw.trim()).ok()
}

async fn connect_http_tunnel(
    proxy: &reqwest::Url,
    host: &str,
    port: u16,
) -> Result<TcpStream, WsError> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| proxy_error("HTTP proxy host missing"))?;
    let proxy_port = proxy.port_or_known_default().unwrap_or(80);
    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(WsError::Io)?;
    let authority = format!("{host}:{port}");
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(WsError::Io)?;
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.map_err(WsError::Io)?;
        if n == 0 {
            return Err(proxy_error("HTTP proxy closed during CONNECT"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..pos]);
            let status_line = headers.lines().next().unwrap_or_default();
            let code = status_line.split_whitespace().nth(1).unwrap_or_default();
            if code != "200" {
                return Err(proxy_error(format!(
                    "HTTP proxy CONNECT failed: {status_line}"
                )));
            }
            return Ok(stream);
        }
        if buf.len() > 16 * 1024 {
            return Err(proxy_error("HTTP proxy CONNECT response too large"));
        }
    }
}

async fn connect_socks5_tunnel(
    proxy: &reqwest::Url,
    host: &str,
    port: u16,
) -> Result<TcpStream, WsError> {
    let proxy_host = proxy
        .host_str()
        .ok_or_else(|| proxy_error("SOCKS5 proxy host missing"))?;
    let proxy_port = proxy.port_or_known_default().unwrap_or(1080);
    let mut stream = TcpStream::connect((proxy_host, proxy_port))
        .await
        .map_err(WsError::Io)?;

    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(WsError::Io)?;
    let mut greeting = [0u8; 2];
    stream
        .read_exact(&mut greeting)
        .await
        .map_err(WsError::Io)?;
    if greeting != [0x05, 0x00] {
        return Err(proxy_error(
            "SOCKS5 proxy requires authentication or is not SOCKS5",
        ));
    }
    if host.len() > 255 {
        return Err(proxy_error("SOCKS5 target host too long"));
    }
    let mut request = Vec::with_capacity(7 + host.len());
    request.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host.len() as u8]);
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.map_err(WsError::Io)?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await.map_err(WsError::Io)?;
    if reply[0] != 0x05 || reply[1] != 0x00 {
        return Err(proxy_error(format!(
            "SOCKS5 CONNECT failed: reply={:?}",
            reply
        )));
    }
    let address_len = match reply[3] {
        0x01 => 4,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(WsError::Io)?;
            len[0] as usize
        }
        0x04 => 16,
        other => {
            return Err(proxy_error(format!(
                "SOCKS5 CONNECT unknown address type: {other}"
            )))
        }
    };
    let mut remain = vec![0u8; address_len + 2];
    stream.read_exact(&mut remain).await.map_err(WsError::Io)?;
    Ok(stream)
}

/// Titan WS 连接。存在 `HTTPS_PROXY`/`ALL_PROXY`（HTTP CONNECT 或 SOCKS5）时走代理，
/// 否则保持原来的直连；`NO_PROXY` 可排除 host。代理认证暂不支持。
async fn connect_ws_stream(ws_url: &str) -> Result<(TitanWsStream, Response), WsError> {
    let target = match reqwest::Url::parse(ws_url) {
        Ok(url) => url,
        Err(_) => return connect_async(ws_url).await,
    };
    let Some(proxy) = proxy_for_url(&target) else {
        return connect_async(ws_url).await;
    };
    if !proxy.username().is_empty() || proxy.password().is_some() {
        warn!(
            target: "state_space::titan_stream",
            "Titan WS proxy credentials are not supported; falling back to direct connection"
        );
        return connect_async(ws_url).await;
    }
    let Some(host) = target.host_str() else {
        return connect_async(ws_url).await;
    };
    let Some(port) = target.port_or_known_default() else {
        return connect_async(ws_url).await;
    };
    let tunnel = match proxy.scheme() {
        "http" => connect_http_tunnel(&proxy, host, port).await?,
        "socks5" | "socks5h" => connect_socks5_tunnel(&proxy, host, port).await?,
        scheme => {
            warn!(
                target: "state_space::titan_stream",
                scheme,
                "unsupported Titan WS proxy scheme; falling back to direct connection"
            );
            return connect_async(ws_url).await;
        }
    };
    debug!(
        target: "state_space::titan_stream",
        proxy_scheme = proxy.scheme(),
        proxy_host = proxy.host_str().unwrap_or_default(),
        host,
        port,
        "using proxy for Titan WS"
    );
    let request = ws_url.into_client_request()?;
    client_async_tls_with_config(request, tunnel, None, None).await
}

// ============================================================================
// 常量
// ============================================================================

/// 主网 beacon 创世时间(秒):报价新鲜度校验的 block time 基准。
pub const BEACON_GENESIS_TS: u64 = 1_606_824_023;
/// 主网 slot 时长(秒)。
pub const SECS_PER_SLOT: u64 = 12;
/// 默认 state overrides v2 WS 端点（区域 data 主机；`ap.`/`us.` 前缀可替换）。
pub const DEFAULT_OVERRIDES_WS_URL: &str = "wss://eu.data.titanbuilder.xyz/ws/pamm_quote_stream_v2";
/// 默认 state overrides v2 JSON-RPC 端点（区域 data 主机）。
pub const DEFAULT_OVERRIDES_RPC_URL: &str = "https://eu.data.titanbuilder.xyz/data";
/// 默认 price-levels v2 WS 端点（不参与状态同步，仅测试/交叉检查）。
pub const DEFAULT_PRICE_LEVELS_WS_URL: &str =
    "wss://eu.data.titanbuilder.xyz/ws/pamm_price_levels_v2";
/// 默认 price-levels v2 JSON-RPC 端点。
pub const DEFAULT_PRICE_LEVELS_RPC_URL: &str = DEFAULT_OVERRIDES_RPC_URL;
/// WS 空闲超时(消息间隔超过则判定断线)。
pub const TITAN_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 断线/连接失败后的重连延迟。
pub const TITAN_STREAM_RECONNECT_DELAY: Duration = Duration::from_secs(2);

// ============================================================================
// 错误
// ============================================================================

#[derive(Debug, Error)]
pub enum TitanStreamError {
    #[error("titan overrides parse error: {0}")]
    Parse(String),
    #[error("titan overrides transport error: {0}")]
    Transport(String),
    #[error("titan overrides stream ended")]
    StreamEnded,
}

pub type TitanStreamResult<T> = Result<T, TitanStreamError>;

// ============================================================================
// 快照结构
// ============================================================================

/// 单个账户的 override(balance/nonce/stateDiff)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanAccountOverride {
    pub balance: Option<U256>,
    pub nonce: Option<u64>,
    pub code: Option<String>,
    /// 完整 storage override（`state`），保留原始 slot→value。
    pub state: HashMap<B256, U256>,
    /// storage slot → value。
    pub state_diff: HashMap<B256, U256>,
}

/// 单个 venue 的 overrides:合约/账户地址 → override。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPammOverrides {
    pub accounts: HashMap<Address, TitanAccountOverride>,
}

/// Titan v2 `assetPairs` 元素。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitanAssetPair {
    pub token_1: Address,
    pub token_2: Address,
}

/// 单个 venue 的完整 v2 快照（WS `venues[]` / RPC `titan_getPammVenues`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanVenue {
    pub maker: Option<String>,
    pub quote_address: Address,
    pub priced_addresses: Vec<Address>,
    pub asset_pairs: Vec<TitanAssetPair>,
    pub pair_sequences: Vec<U256>,
    pub slot: Option<u64>,
    pub block_number: Option<u64>,
    pub timestamp_ns: Option<u64>,
    /// stateOverride 的直接账户映射（Ethereum eth_call state override 结构）。
    pub accounts: HashMap<Address, TitanAccountOverride>,
}

/// 一次完整的 overrides 快照(WS 消息或 RPC result 的解析结果)。
///
/// v2 以 `venues` 表达；`slot/block_number/timestamp_ns` 在 v1 顶层元数据中保留，
/// v2 时取各 venue 的最大值以便版本守卫。`per_pamm` 保留为 quoteAddress→accounts
/// 的兼容索引。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanOverridesSnapshot {
    /// beacon slot(报价有效性的时间基准)。
    pub slot: Option<u64>,
    /// 快照生成时的区块号。
    pub block_number: Option<u64>,
    /// 生成时间(ns)。
    pub timestamp_ns: Option<u64>,
    /// venue quoteAddress → overrides（兼容索引）。
    pub per_pamm: HashMap<Address, TitanPammOverrides>,
    /// v2 venue 列表（含 maker/pairs/sequences/stateOverride）。
    pub venues: Vec<TitanVenue>,
}

impl TitanOverridesSnapshot {
    /// 解析 Titan overrides 负载(WS 帧或 JSON-RPC `result`)。
    ///
    /// - v2：`{"venues":[{maker, quoteAddress, assetPairs, pairSequences,
    ///   slot, blockNumber, timestamp, stateOverride:{account:{...}}}]}`；
    /// - 兼容 v1：顶层 `0x...` venue key + `{"stateOverride": {...}}`。
    pub fn parse(raw: &Value) -> TitanStreamResult<Self> {
        let object = raw.as_object().ok_or_else(|| {
            TitanStreamError::Parse("overrides payload is not a JSON object".into())
        })?;

        let mut snapshot = TitanOverridesSnapshot {
            slot: object.get("slot").and_then(parse_u64),
            block_number: object
                .get("blockNumber")
                .or_else(|| object.get("block_number"))
                .and_then(parse_u64),
            timestamp_ns: object.get("timestamp").and_then(parse_u64),
            per_pamm: HashMap::new(),
            venues: Vec::new(),
        };

        if let Some(venues) = object.get("venues") {
            let Some(venues) = venues.as_array() else {
                return Err(TitanStreamError::Parse(
                    "overrides v2 venues is not an array".into(),
                ));
            };
            for venue_value in venues {
                let Some(venue) = parse_venue(venue_value) else {
                    continue;
                };
                // 同一消息重复 venue：后到字段覆盖前到字段，账户按字段合并。
                if let Some(existing) = snapshot
                    .venues
                    .iter_mut()
                    .find(|v| v.quote_address == venue.quote_address)
                {
                    merge_venue(existing, venue);
                } else {
                    snapshot.venues.push(venue);
                }
            }
            for venue in &snapshot.venues {
                snapshot
                    .per_pamm
                    .entry(venue.quote_address)
                    .or_default()
                    .accounts
                    .extend(venue.accounts.clone());
            }
            if snapshot.slot.is_none() {
                snapshot.slot = snapshot.venues.iter().filter_map(|v| v.slot).max();
            }
            if snapshot.block_number.is_none() {
                snapshot.block_number = snapshot.venues.iter().filter_map(|v| v.block_number).max();
            }
            if snapshot.timestamp_ns.is_none() {
                snapshot.timestamp_ns = snapshot.venues.iter().filter_map(|v| v.timestamp_ns).max();
            }
            return Ok(snapshot);
        }

        // 兼容 v1：顶层地址 key。
        for (key, payload) in object {
            if is_address_key(key) {
                let Ok(venue) = Address::from_str(key) else {
                    continue;
                };
                if let Some(pamm) = parse_pamm_overrides(payload) {
                    snapshot.per_pamm.insert(venue, pamm.clone());
                    snapshot.venues.push(TitanVenue {
                        maker: None,
                        quote_address: venue,
                        priced_addresses: vec![venue],
                        asset_pairs: Vec::new(),
                        pair_sequences: Vec::new(),
                        slot: snapshot.slot,
                        block_number: snapshot.block_number,
                        timestamp_ns: snapshot.timestamp_ns,
                        accounts: pamm.accounts,
                    });
                }
            }
        }

        Ok(snapshot)
    }

    /// 快照对应的 canonical block time(秒):`BEACON_GENESIS_TS + slot*12`。
    /// 无 slot 时退回消息生成时间(秒)。
    pub fn block_time_secs(&self) -> Option<u64> {
        match self.slot {
            Some(slot) => Some(BEACON_GENESIS_TS + slot.saturating_mul(SECS_PER_SLOT)),
            None => self
                .venues
                .iter()
                .filter_map(|v| v.slot)
                .max()
                .map(|slot| BEACON_GENESIS_TS + slot.saturating_mul(SECS_PER_SLOT))
                .or_else(|| self.timestamp_ns.map(|ns| ns / 1_000_000_000)),
        }
    }
}

/// 判断是否为 venue 地址键(0x + 40 hex)。
fn is_address_key(key: &str) -> bool {
    key.starts_with("0x") && key.len() == 42 && key[2..].chars().all(|c| c.is_ascii_hexdigit())
}

/// 宽容解析 u64:数字 / "0x" hex 字符串 / 纯数字字符串。
fn parse_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if let Some(hex) = trimmed.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<u64>().ok()
            }
        }
        _ => None,
    }
}

fn parse_u256(value: &Value) -> Option<U256> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if let Some(hex) = trimmed.strip_prefix("0x") {
                U256::from_str_radix(hex, 16).ok()
            } else {
                U256::from_str_radix(trimmed, 10).ok()
            }
        }
        Value::Number(n) => {
            let s = n.to_string();
            if let Some(hex) = s.strip_prefix("0x") {
                U256::from_str_radix(hex, 16).ok()
            } else {
                U256::from_str_radix(&s, 10).ok()
            }
        }
        _ => None,
    }
}

fn parse_pamm_overrides(payload: &Value) -> Option<TitanPammOverrides> {
    let inner = payload
        .get("stateOverride")
        .or_else(|| payload.get("state_override"))?
        .as_object()?;

    let accounts = parse_accounts(inner);
    (!accounts.is_empty()).then_some(TitanPammOverrides { accounts })
}

fn parse_accounts(
    inner: &serde_json::Map<String, Value>,
) -> HashMap<Address, TitanAccountOverride> {
    let mut accounts = HashMap::new();
    for (key, spec) in inner {
        let Ok(account) = Address::from_str(key) else {
            continue;
        };
        let Some(obj) = spec.as_object() else {
            continue;
        };
        let mut override_ = TitanAccountOverride::default();
        if let Some(balance) = obj.get("balance").and_then(parse_u256) {
            override_.balance = Some(balance);
        }
        if let Some(nonce) = obj.get("nonce").and_then(parse_u64) {
            override_.nonce = Some(nonce);
        }
        if let Some(code) = obj.get("code").and_then(Value::as_str) {
            override_.code = Some(code.to_string());
        }
        if let Some(state) = obj.get("state").and_then(Value::as_object) {
            for (slot, value) in state {
                let (Ok(slot), Some(value)) = (B256::from_str(slot), parse_u256(value)) else {
                    continue;
                };
                override_.state.insert(slot, value);
            }
        }
        if let Some(diffs) = obj.get("stateDiff").or_else(|| obj.get("state_diff")) {
            if let Some(diffs) = diffs.as_object() {
                for (slot, value) in diffs {
                    let (Ok(slot), Some(value)) = (B256::from_str(slot), parse_u256(value)) else {
                        continue;
                    };
                    override_.state_diff.insert(slot, value);
                }
            }
        }
        accounts.insert(account, override_);
    }
    accounts
}

fn parse_venue(value: &Value) -> Option<TitanVenue> {
    let obj = value.as_object()?;
    let quote_address = obj
        .get("quoteAddress")
        .or_else(|| obj.get("quote_address"))
        .and_then(Value::as_str)
        .and_then(|s| Address::from_str(s).ok())?;
    let maker = obj
        .get("maker")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let priced_addresses = obj
        .get("pricedAddresses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(|s| Address::from_str(s).ok())
                .collect()
        })
        .unwrap_or_default();
    let asset_pairs = obj
        .get("assetPairs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let po = p.as_object()?;
                    let token_1 = po.get("token_1")?.as_str()?;
                    let token_2 = po.get("token_2")?.as_str()?;
                    Some(TitanAssetPair {
                        token_1: Address::from_str(token_1).ok()?,
                        token_2: Address::from_str(token_2).ok()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let pair_sequences = obj
        .get("pairSequences")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_u256).collect())
        .unwrap_or_default();
    let slot = obj.get("slot").and_then(parse_u64);
    let block_number = obj
        .get("blockNumber")
        .or_else(|| obj.get("block_number"))
        .and_then(parse_u64);
    let timestamp_ns = obj.get("timestamp").and_then(parse_u64);
    let accounts = obj
        .get("stateOverride")
        .or_else(|| obj.get("state_override"))
        .and_then(Value::as_object)
        .map(parse_accounts)
        .unwrap_or_default();
    Some(TitanVenue {
        maker,
        quote_address,
        priced_addresses,
        asset_pairs,
        pair_sequences,
        slot,
        block_number,
        timestamp_ns,
        accounts,
    })
}

fn merge_account(existing: &mut TitanAccountOverride, incoming: TitanAccountOverride) {
    if incoming.balance.is_some() {
        existing.balance = incoming.balance;
    }
    if incoming.nonce.is_some() {
        existing.nonce = incoming.nonce;
    }
    if incoming.code.is_some() {
        existing.code = incoming.code;
    }
    existing.state.extend(incoming.state);
    existing.state_diff.extend(incoming.state_diff);
}

fn merge_venue(existing: &mut TitanVenue, incoming: TitanVenue) {
    if incoming.maker.is_some() {
        existing.maker = incoming.maker;
    }
    if !incoming.priced_addresses.is_empty() {
        existing.priced_addresses = incoming.priced_addresses;
    }
    if !incoming.asset_pairs.is_empty() {
        existing.asset_pairs = incoming.asset_pairs;
    }
    if !incoming.pair_sequences.is_empty() {
        existing.pair_sequences = incoming.pair_sequences;
    }
    if incoming.slot.is_some() {
        existing.slot = incoming.slot;
    }
    if incoming.block_number.is_some() {
        existing.block_number = incoming.block_number;
    }
    if incoming.timestamp_ns.is_some() {
        existing.timestamp_ns = incoming.timestamp_ns;
    }
    for (addr, ov) in incoming.accounts {
        match existing.accounts.get_mut(&addr) {
            Some(prev) => merge_account(prev, ov),
            None => {
                existing.accounts.insert(addr, ov);
            }
        }
    }
}

// ============================================================================
// 一次性 RPC 拉取(断线 rebase / 冷启动)
// ============================================================================

/// 通过 JSON-RPC `titan_getPammVenues` 拉取一次最新 v2 快照。
pub async fn fetch_overrides_snapshot(
    rpc_url: &str,
) -> TitanStreamResult<Arc<TitanOverridesSnapshot>> {
    let client = reqwest::Client::new();
    let response = client
        .post(rpc_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "titan_getPammVenues",
            "params": [],
        }))
        .send()
        .await
        .map_err(|e| TitanStreamError::Transport(format!("rpc request failed: {e}")))?;

    let body: Value = response
        .json()
        .await
        .map_err(|e| TitanStreamError::Transport(format!("rpc response decode failed: {e}")))?;

    let result = body
        .get("result")
        .ok_or_else(|| TitanStreamError::Transport(format!("rpc error: {body}")))?;

    TitanOverridesSnapshot::parse(result).map(Arc::new)
}

// ============================================================================
// WS 订阅(实时流,slot 单调守卫 + 断线重连)
// ============================================================================

/// Titan pAMM 流消费配置（M4，state_space 挂载入口）。
///
/// `None` = 关闭（默认）；Ethereum 主网 + Fermi 时建议启用。
#[derive(Debug, Clone)]
pub struct TitanPammStreamConfig {
    pub ws_url: String,
    pub rpc_url: String,
    pub idle_timeout: Duration,
    pub reconnect_delay: Duration,
    /// 兼容字段：过去用于 Titan consumer 内的 Fermi lane 校准。
    ///
    /// 链上校准已迁到统一 `propamm_reconcile` 任务；未显式设置
    /// `PropAmmReconcileConfig` 时，此值作为 Fermi 的默认周期。
    pub reconcile_interval: Duration,
}

impl Default for TitanPammStreamConfig {
    fn default() -> Self {
        Self {
            ws_url: DEFAULT_OVERRIDES_WS_URL.to_string(),
            rpc_url: DEFAULT_OVERRIDES_RPC_URL.to_string(),
            idle_timeout: TITAN_STREAM_IDLE_TIMEOUT,
            reconnect_delay: TITAN_STREAM_RECONNECT_DELAY,
            reconcile_interval: Duration::from_secs(300),
        }
    }
}

impl TitanPammStreamConfig {
    pub fn new(ws_url: impl Into<String>, rpc_url: impl Into<String>) -> Self {
        Self {
            ws_url: ws_url.into(),
            rpc_url: rpc_url.into(),
            ..Default::default()
        }
    }
}

/// 订阅配置。
#[derive(Debug, Clone)]
pub struct TitanQuoteStreamConfig {
    pub ws_url: String,
    pub rpc_url: String,
    pub reconnect_delay: Duration,
    pub idle_timeout: Duration,
}

impl Default for TitanQuoteStreamConfig {
    fn default() -> Self {
        Self {
            ws_url: DEFAULT_OVERRIDES_WS_URL.to_string(),
            rpc_url: DEFAULT_OVERRIDES_RPC_URL.to_string(),
            reconnect_delay: TITAN_STREAM_RECONNECT_DELAY,
            idle_timeout: TITAN_STREAM_IDLE_TIMEOUT,
        }
    }
}

impl TitanQuoteStreamConfig {
    pub fn new(ws_url: impl Into<String>, rpc_url: impl Into<String>) -> Self {
        Self {
            ws_url: ws_url.into(),
            rpc_url: rpc_url.into(),
            ..Default::default()
        }
    }
}

/// price-levels v2 订阅配置（不参与状态同步，仅交叉验证/机会发现）。
#[derive(Debug, Clone)]
pub struct TitanPriceLevelsStreamConfig {
    pub ws_url: String,
    pub rpc_url: String,
    pub reconnect_delay: Duration,
    pub idle_timeout: Duration,
}

impl Default for TitanPriceLevelsStreamConfig {
    fn default() -> Self {
        Self {
            ws_url: DEFAULT_PRICE_LEVELS_WS_URL.to_string(),
            rpc_url: DEFAULT_PRICE_LEVELS_RPC_URL.to_string(),
            reconnect_delay: TITAN_STREAM_RECONNECT_DELAY,
            idle_timeout: TITAN_STREAM_IDLE_TIMEOUT,
        }
    }
}

impl TitanPriceLevelsStreamConfig {
    pub fn new(ws_url: impl Into<String>, rpc_url: impl Into<String>) -> Self {
        Self {
            ws_url: ws_url.into(),
            rpc_url: rpc_url.into(),
            ..Default::default()
        }
    }
}

/// 订阅 overrides 实时流。
///
/// 语义:
/// - 每条消息为完整快照,**最新者胜**:slot 严格小于当前值的消息被丢弃,大于等于则覆盖;
/// - 空闲超时/连接断开 → 用 RPC 拉一次最新快照 rebase(同样过 slot 守卫)后重连;
/// - 快照以 `Arc` 共享,消费方克隆指针即可,避免热路径深拷贝。
pub fn subscribe_overrides_stream(
    config: TitanQuoteStreamConfig,
) -> impl Stream<Item = TitanStreamResult<Arc<TitanOverridesSnapshot>>> + Send {
    stream! {
        let mut last_slot: Option<u64> = None;
        let mut last_block: Option<u64> = None;

        loop {
            // 连接前先尝试一次 RPC 快照(cold-start / rebase)。
            match fetch_overrides_snapshot(&config.rpc_url).await {
                Ok(snapshot) => {
                    if accept_snapshot(&snapshot, &mut last_slot, &mut last_block) {
                        debug!(
                            slot = ?snapshot.slot,
                            block = ?snapshot.block_number,
                            pamms = snapshot.per_pamm.len(),
                            "titan overrides rpc snapshot"
                        );
                        yield Ok(snapshot);
                    }
                }
                Err(e) => warn!("titan overrides rpc snapshot failed: {}", e),
            }

            let mut socket = match connect_ws_stream(&config.ws_url).await {
                Ok((socket, _)) => {
                    info!(ws_url = %config.ws_url, "Connected to Titan pAMM quote stream");
                    socket
                }
                Err(e) => {
                    error!(
                        ws_url = %config.ws_url,
                        "Titan pAMM quote stream connect failed: {}",
                        e
                    );
                    tokio::time::sleep(config.reconnect_delay).await;
                    continue;
                }
            };

            loop {
                let next = tokio::time::timeout(config.idle_timeout, socket.next()).await;
                let Some(message_result) = (match next {
                    Ok(v) => v,
                    Err(_) => {
                        warn!("Titan pAMM quote stream idle timeout");
                        break;
                    }
                }) else {
                    warn!("Titan pAMM quote stream ended");
                    break;
                };

                let message = match message_result {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Titan pAMM quote stream receive error: {}", e);
                        break;
                    }
                };

                let payload = match message {
                    Message::Text(text) => text.to_string(),
                    Message::Binary(bin) => String::from_utf8_lossy(bin.as_ref()).to_string(),
                    Message::Ping(v) => {
                        let _ = socket.send(Message::Pong(v)).await;
                        continue;
                    }
                    Message::Pong(_) => continue,
                    Message::Close(frame) => {
                        warn!(?frame, "Titan pAMM quote stream closed");
                        break;
                    }
                    Message::Frame(_) => continue,
                };

                let value: Value = match serde_json::from_str(&payload) {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Titan pAMM quote stream decode failed: {}", e);
                        continue;
                    }
                };

                match TitanOverridesSnapshot::parse(&value) {
                    Ok(snapshot) => {
                        if accept_snapshot(&snapshot, &mut last_slot, &mut last_block) {
                            yield Ok(Arc::new(snapshot));
                        }
                    }
                    Err(e) => {
                        warn!("Titan pAMM quote stream parse failed: {}", e);
                    }
                }
            }

            // 流结束/断线:短暂延迟后重连(重连循环顶部会先做一次 RPC rebase)。
            tokio::time::sleep(config.reconnect_delay).await;
        }
    }
}

// ============================================================================
// price-levels 流(辅助:交叉验证 / 机会发现,不参与状态同步)
// ============================================================================

/// 报价梯子 rung 类型:`Simulated` = EVM 合成吃单实测,`Interpolated` = 线性插值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitanLevelVariant {
    Simulated,
    Interpolated,
}

/// 单个报价 rung(吃单金额 → 出单金额)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitanLevel {
    pub amount_in: U256,
    pub amount_out: U256,
    pub variant: TitanLevelVariant,
}

/// 单个 pair 的报价梯子。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPairLadder {
    pub token_in: Address,
    pub token_out: Address,
    pub order_book: Vec<TitanLevel>,
}

/// 单个 pAMM 的全部 pair 梯子。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPammLadder {
    pub pamm: Address,
    pub pairs: Vec<TitanPairLadder>,
}

/// v2 price-level book 档位（保留原始数值字符串，避免浮点精度丢失）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPriceBookLevel {
    pub price: String,
    pub cum_volume: String,
}

/// v2 `titan_getPammBooks` / `pamm_price_levels_v2` 的单本 price book。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPriceBook {
    pub maker: Option<String>,
    pub quote_address: Address,
    pub token1_address: Address,
    pub token2_address: Address,
    pub bids: Vec<TitanPriceBookLevel>,
    pub asks: Vec<TitanPriceBookLevel>,
}

/// price-levels 完整快照(WS 消息或 RPC `result`)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitanPriceLevelsSnapshot {
    pub slot: Option<u64>,
    pub block_number: Option<u64>,
    pub timestamp_ns: Option<u64>,
    pub pamms: Vec<TitanPammLadder>,
    /// v2 books（`pamm_price_levels_v2` / `titan_getPammBooks`）。
    pub books: Vec<TitanPriceBook>,
}

impl TitanPriceLevelsSnapshot {
    /// 解析 price-levels 负载。
    ///
    /// 顶层:`slot`/`blockNumber`(或 `block_number`)/`timestamp` + `pamms` 数组;
    /// 每项 `{pamm, pairs: [{tokenIn, tokenOut, orderBook: [{amountIn, amountOut, variant}]}]}`。
    pub fn parse(raw: &Value) -> TitanStreamResult<Self> {
        let object = raw.as_object().ok_or_else(|| {
            TitanStreamError::Parse("price levels payload is not a JSON object".into())
        })?;

        let mut snapshot = TitanPriceLevelsSnapshot {
            slot: object.get("slot").and_then(parse_u64),
            block_number: object
                .get("blockNumber")
                .or_else(|| object.get("block_number"))
                .or_else(|| object.get("block"))
                .and_then(parse_u64),
            timestamp_ns: object
                .get("timestamp")
                .or_else(|| object.get("ts"))
                .and_then(parse_u64),
            pamms: Vec::new(),
            books: Vec::new(),
        };

        if let Some(books) = object.get("books").and_then(Value::as_array) {
            for book in books {
                let Some(obj) = book.as_object() else {
                    continue;
                };
                let Some(quote_address) = obj
                    .get("quoteAddress")
                    .and_then(Value::as_str)
                    .and_then(|s| Address::from_str(s).ok())
                else {
                    continue;
                };
                let Some(token1_address) = obj
                    .get("token1Address")
                    .and_then(Value::as_str)
                    .and_then(|s| Address::from_str(s).ok())
                else {
                    continue;
                };
                let Some(token2_address) = obj
                    .get("token2Address")
                    .and_then(Value::as_str)
                    .and_then(|s| Address::from_str(s).ok())
                else {
                    continue;
                };
                let parse_levels = |key: &str| -> Vec<TitanPriceBookLevel> {
                    obj.get(key)
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| {
                                    let o = v.as_object()?;
                                    Some(TitanPriceBookLevel {
                                        price: o.get("price")?.to_string(),
                                        cum_volume: o.get("cumVolume")?.to_string(),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                snapshot.books.push(TitanPriceBook {
                    maker: obj
                        .get("maker")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    quote_address,
                    token1_address,
                    token2_address,
                    bids: parse_levels("bids"),
                    asks: parse_levels("asks"),
                });
            }
        }

        let Some(pamms) = object.get("pamms").and_then(Value::as_array) else {
            return Ok(snapshot);
        };

        for pamm_value in pamms {
            let Some(pamm_obj) = pamm_value.as_object() else {
                continue;
            };
            let Some(pamm_addr) = pamm_obj
                .get("pamm")
                .and_then(Value::as_str)
                .and_then(|s| Address::from_str(s).ok())
            else {
                continue;
            };

            let mut ladder = TitanPammLadder {
                pamm: pamm_addr,
                pairs: Vec::new(),
            };

            if let Some(pairs) = pamm_obj.get("pairs").and_then(Value::as_array) {
                for pair_value in pairs {
                    let Some(pair_obj) = pair_value.as_object() else {
                        continue;
                    };
                    let (Some(token_in), Some(token_out)) = (
                        pair_obj
                            .get("tokenIn")
                            .and_then(Value::as_str)
                            .and_then(|s| Address::from_str(s).ok()),
                        pair_obj
                            .get("tokenOut")
                            .and_then(Value::as_str)
                            .and_then(|s| Address::from_str(s).ok()),
                    ) else {
                        continue;
                    };
                    let mut pair_ladder = TitanPairLadder {
                        token_in,
                        token_out,
                        order_book: Vec::new(),
                    };
                    if let Some(order_book) = pair_obj.get("orderBook").and_then(Value::as_array) {
                        for level in order_book {
                            let Some(level_obj) = level.as_object() else {
                                continue;
                            };
                            let (Some(amount_in), Some(amount_out)) = (
                                level_obj.get("amountIn").and_then(parse_u256),
                                level_obj.get("amountOut").and_then(parse_u256),
                            ) else {
                                continue;
                            };
                            let variant = match level_obj
                                .get("variant")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                            {
                                "Simulated" => TitanLevelVariant::Simulated,
                                "Interpolated" => TitanLevelVariant::Interpolated,
                                _ => continue,
                            };
                            pair_ladder.order_book.push(TitanLevel {
                                amount_in,
                                amount_out,
                                variant,
                            });
                        }
                    }
                    if !pair_ladder.order_book.is_empty() {
                        ladder.pairs.push(pair_ladder);
                    }
                }
            }

            if !ladder.pairs.is_empty() {
                snapshot.pamms.push(ladder);
            }
        }

        Ok(snapshot)
    }

    /// 快照对应的 canonical block time(秒),与 overrides 快照同语义。
    pub fn block_time_secs(&self) -> Option<u64> {
        match self.slot {
            Some(slot) => Some(BEACON_GENESIS_TS + slot.saturating_mul(SECS_PER_SLOT)),
            None => self.timestamp_ns.map(|ns| ns / 1_000_000_000),
        }
    }
}

/// 版本守卫核心:slot 为准(单调递增),无 slot 时退化为 block_number。
fn accept_version(
    slot: Option<u64>,
    block_number: Option<u64>,
    last_slot: &mut Option<u64>,
    last_block: &mut Option<u64>,
) -> bool {
    if let Some(slot) = slot {
        if let Some(last) = *last_slot {
            if slot < last {
                return false;
            }
        }
        *last_slot = Some(slot);
        return true;
    }
    if let Some(block) = block_number {
        if let Some(last) = *last_block {
            if block < last {
                return false;
            }
        }
        *last_block = Some(block);
    }
    true
}

/// 通过 JSON-RPC `titan_getPammBooks` 拉取一次最新 v2 price-levels 快照。
///
/// 注意：v2 `titan_getPammBooks` 返回 `{slot, block, ts, books:[...]}`；
/// 该流仅用于交叉验证，不参与状态同步。
pub async fn fetch_price_levels_snapshot(
    rpc_url: &str,
) -> TitanStreamResult<Arc<TitanPriceLevelsSnapshot>> {
    let client = reqwest::Client::new();
    let response = client
        .post(rpc_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "titan_getPammBooks",
            "params": [],
        }))
        .send()
        .await
        .map_err(|e| TitanStreamError::Transport(format!("rpc request failed: {e}")))?;

    let body: Value = response
        .json()
        .await
        .map_err(|e| TitanStreamError::Transport(format!("rpc response decode failed: {e}")))?;

    let result = body
        .get("result")
        .ok_or_else(|| TitanStreamError::Transport(format!("rpc error: {body}")))?;

    TitanPriceLevelsSnapshot::parse(result).map(Arc::new)
}

/// 订阅 price-levels 实时流。
///
/// 语义与 overrides 流一致:完整快照、最新者胜(slot 单调守卫)、断线/空闲超时
/// RPC rebase 后重连。**仅供交叉验证/机会发现,不参与状态同步。**
pub fn subscribe_price_levels_stream(
    config: TitanPriceLevelsStreamConfig,
) -> impl Stream<Item = TitanStreamResult<Arc<TitanPriceLevelsSnapshot>>> + Send {
    stream! {
        let mut last_slot: Option<u64> = None;
        let mut last_block: Option<u64> = None;

        loop {
            match fetch_price_levels_snapshot(&config.rpc_url).await {
                Ok(snapshot) => {
                    if accept_price_levels(&snapshot, &mut last_slot, &mut last_block) {
                        debug!(
                            slot = ?snapshot.slot,
                            block = ?snapshot.block_number,
                            pamms = snapshot.pamms.len(),
                            "titan price levels rpc snapshot"
                        );
                        yield Ok(snapshot);
                    }
                }
                Err(e) => warn!("titan price levels rpc snapshot failed: {}", e),
            }

            let mut socket = match connect_ws_stream(&config.ws_url).await {
                Ok((socket, _)) => {
                    info!(ws_url = %config.ws_url, "Connected to Titan pAMM price levels stream");
                    socket
                }
                Err(e) => {
                    error!(
                        ws_url = %config.ws_url,
                        "Titan pAMM price levels stream connect failed: {}",
                        e
                    );
                    tokio::time::sleep(config.reconnect_delay).await;
                    continue;
                }
            };

            loop {
                let next = tokio::time::timeout(config.idle_timeout, socket.next()).await;
                let Some(message_result) = (match next {
                    Ok(v) => v,
                    Err(_) => {
                        warn!("Titan pAMM price levels stream idle timeout");
                        break;
                    }
                }) else {
                    warn!("Titan pAMM price levels stream ended");
                    break;
                };

                let message = match message_result {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Titan pAMM price levels stream receive error: {}", e);
                        break;
                    }
                };

                let payload = match message {
                    Message::Text(text) => text.to_string(),
                    Message::Binary(bin) => String::from_utf8_lossy(bin.as_ref()).to_string(),
                    Message::Ping(v) => {
                        let _ = socket.send(Message::Pong(v)).await;
                        continue;
                    }
                    Message::Pong(_) => continue,
                    Message::Close(frame) => {
                        warn!(?frame, "Titan pAMM price levels stream closed");
                        break;
                    }
                    Message::Frame(_) => continue,
                };

                let value: Value = match serde_json::from_str(&payload) {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Titan pAMM price levels decode failed: {}", e);
                        continue;
                    }
                };

                match TitanPriceLevelsSnapshot::parse(&value) {
                    Ok(snapshot) => {
                        if accept_price_levels(&snapshot, &mut last_slot, &mut last_block) {
                            yield Ok(Arc::new(snapshot));
                        }
                    }
                    Err(e) => {
                        warn!("Titan pAMM price levels parse failed: {}", e);
                    }
                }
            }

            tokio::time::sleep(config.reconnect_delay).await;
        }
    }
}

/// slot 单调守卫(overrides 快照):丢弃严格更旧的快照。
fn accept_snapshot(
    snapshot: &TitanOverridesSnapshot,
    last_slot: &mut Option<u64>,
    last_block: &mut Option<u64>,
) -> bool {
    accept_version(snapshot.slot, snapshot.block_number, last_slot, last_block)
}

/// slot 单调守卫(price-levels 快照):丢弃严格更旧的快照。
fn accept_price_levels(
    snapshot: &TitanPriceLevelsSnapshot,
    last_slot: &mut Option<u64>,
    last_block: &mut Option<u64>,
) -> bool {
    accept_version(snapshot.slot, snapshot.block_number, last_slot, last_block)
}

// ============================================================================
// 测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 实测快照(2026-08-23,eu 区域 RPC 返回,Fermi 条目)裁剪后作为解析 fixture。
    fn sample_payload() -> Value {
        json!({
            "slot": 15053114,
            "blockNumber": "0x189ea55",
            "timestamp": 1781801564588230787u64,
            "0xb1076fe3ab5e28005c7c323bac5ac06a680d452e": {
                "stateOverride": {
                    "0xda7afeed01fe625cf15d187a19f94b45f00b8c5f": {
                        "balance": "0x0",
                        "nonce": "0x1",
                        "stateDiff": {
                            "0x1ba5a5b4f3238a22bdbfc2cb8c8da3b2407a3cb61bad29d706607de95bf0b58a":
                                "0x6a8a7d770100000000000000000000000000000000000000000006f8628fe3a8",
                            "0x461a5afe3bfdbe196241a0acc4cdb6da2977a9f81e8c76a449ea5c07d1705329":
                                "0x6a8a7d7701000000000000000000000000000000000000000000000005f60e14"
                        }
                    },
                    "0x5c4c7ac6295490cd476995f1a454e783099b4792": {
                        "balance": "0x9f7f354fd7d9c3",
                        "nonce": "0x2b16"
                    }
                }
            }
        })
    }

    #[test]
    fn parse_snapshot_metadata_and_pamms() {
        let snapshot = TitanOverridesSnapshot::parse(&sample_payload()).unwrap();
        assert_eq!(snapshot.slot, Some(15053114));
        assert_eq!(snapshot.block_number, Some(0x189ea55));
        assert_eq!(snapshot.timestamp_ns, Some(1781801564588230787));
        assert_eq!(
            snapshot.block_time_secs(),
            Some(BEACON_GENESIS_TS + 15053114 * SECS_PER_SLOT)
        );

        let venue = Address::from_str("0xb1076fe3ab5e28005c7c323bac5ac06a680d452e").unwrap();
        let pamm = snapshot.per_pamm.get(&venue).expect("fermi venue present");
        assert_eq!(pamm.accounts.len(), 2);

        let registry = Address::from_str("0xda7afeed01fe625cf15d187a19f94b45f00b8c5f").unwrap();
        let reg = pamm.accounts.get(&registry).unwrap();
        assert_eq!(reg.balance, Some(U256::ZERO));
        assert_eq!(reg.nonce, Some(1));
        assert_eq!(reg.state_diff.len(), 2);

        // lane 槽位值:时间戳 + 标志 + 价格(E8)。
        let slot =
            B256::from_str("0x1ba5a5b4f3238a22bdbfc2cb8c8da3b2407a3cb61bad29d706607de95bf0b58a")
                .unwrap();
        let value = reg.state_diff.get(&slot).unwrap();
        // 高 32 位为 updateTimestamp。
        let ts = (*value >> U256::from(224)).to::<u64>();
        assert_eq!(ts, 0x6a8a7d77);
        // 低 20 字节为 fairPriceE8。
        let price = (value
            & U256::from_str_radix("ffffffffffffffffffffffffffffffffffffffff", 16).unwrap())
        .to::<u64>();
        assert_eq!(price, 0x6f8628fe3a8);
    }

    #[test]
    fn parse_ws_snake_case_block_number() {
        // WS 帧可能是 snake_case(文档示例)。
        let payload = json!({
            "slot": 14285824,
            "block_number": 25051224,
            "0xb0999914b3de1be58ef2416af09bd2e7f8aad03c": {
                "state_override": {
                    "0xda7afeed01fe625cf15d187a19f94b45f00b8c5f": {
                        "state_diff": {
                            "0x2dfd4c728fc9f02fd35c6b57f8a8134612fa2b60d3e3ac5b0869fcba3ffb8512":
                                "0x6a8a6c8b020101d6808000000000000000000000000000000000000000000000"
                        }
                    }
                }
            }
        });
        let snapshot = TitanOverridesSnapshot::parse(&payload).unwrap();
        assert_eq!(snapshot.slot, Some(14285824));
        assert_eq!(snapshot.block_number, Some(25051224));
        let venue = Address::from_str("0xb0999914b3de1be58ef2416af09bd2e7f8aad03c").unwrap();
        let pamm = snapshot.per_pamm.get(&venue).unwrap();
        assert_eq!(pamm.accounts.len(), 1);
        assert!(
            pamm.accounts
                .get(&Address::from_str("0xda7afeed01fe625cf15d187a19f94b45f00b8c5f").unwrap())
                .unwrap()
                .state_diff
                .len()
                == 1
        );
    }

    #[test]
    fn parse_rejects_non_object() {
        assert!(TitanOverridesSnapshot::parse(&json!([])).is_err());
        assert!(TitanOverridesSnapshot::parse(&json!("x")).is_err());
    }

    #[test]
    fn parse_price_levels_real_payload() {
        // 2026-08-24 实测(裁剪):Fermi 以 wrapper 地址为 pamm key。
        let payload = json!({
            "slot": 15058570,
            "blockNumber": 25821077,
            "timestamp": 1787526856624188209u64,
            "pamms": [
                {
                    "pamm": "0x5979458912f80b96d30d4220af8e2e4925a33320",
                    "pairs": [
                        {
                            "tokenIn": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599",
                            "tokenOut": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
                            "orderBook": [
                                {"amountIn": "0x989680", "amountOut": "0x174b67393", "variant": "Simulated"},
                                {"amountIn": "0xaa810a", "amountOut": "0x1a0781260", "variant": "Interpolated"}
                            ]
                        }
                    ]
                }
            ]
        });
        let snapshot = TitanPriceLevelsSnapshot::parse(&payload).unwrap();
        assert_eq!(snapshot.slot, Some(15058570));
        assert_eq!(snapshot.block_number, Some(25821077));
        assert_eq!(snapshot.timestamp_ns, Some(1787526856624188209));
        assert_eq!(
            snapshot.block_time_secs(),
            Some(BEACON_GENESIS_TS + 15058570 * SECS_PER_SLOT)
        );
        assert_eq!(snapshot.pamms.len(), 1);
        let ladder = &snapshot.pamms[0];
        assert_eq!(
            ladder.pamm,
            Address::from_str("0x5979458912f80b96d30d4220af8e2e4925a33320").unwrap()
        );
        assert_eq!(ladder.pairs.len(), 1);
        let pair = &ladder.pairs[0];
        assert_eq!(
            pair.token_in,
            Address::from_str("0x2260fac5e5542a773aa44fbcfedf7c193bc2c599").unwrap()
        );
        assert_eq!(
            pair.token_out,
            Address::from_str("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48").unwrap()
        );
        assert_eq!(pair.order_book.len(), 2);
        assert_eq!(pair.order_book[0].variant, TitanLevelVariant::Simulated);
        assert_eq!(pair.order_book[1].variant, TitanLevelVariant::Interpolated);
        assert_eq!(
            pair.order_book[0].amount_in,
            U256::from_str_radix("989680", 16).unwrap()
        );
        assert_eq!(
            pair.order_book[1].amount_out,
            U256::from_str_radix("1a0781260", 16).unwrap()
        );
    }

    #[test]
    fn parse_price_levels_skips_unknown_variant() {
        let payload = json!({
            "slot": 1,
            "pamms": [{
                "pamm": "0x5979458912f80b96d30d4220af8e2e4925a33320",
                "pairs": [{
                    "tokenIn": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599",
                    "tokenOut": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
                    "orderBook": [
                        {"amountIn": "0x1", "amountOut": "0x2", "variant": "Simulated"},
                        {"amountIn": "0x3", "amountOut": "0x4", "variant": "Bogus"}
                    ]
                }]
            }]
        });
        let snapshot = TitanPriceLevelsSnapshot::parse(&payload).unwrap();
        assert_eq!(snapshot.pamms[0].pairs[0].order_book.len(), 1);
        assert_eq!(
            snapshot.pamms[0].pairs[0].order_book[0].variant,
            TitanLevelVariant::Simulated
        );
    }

    #[test]
    fn price_levels_slot_guard_rejects_older() {
        let mut last_slot = None;
        let mut last_block = None;
        let newer = TitanPriceLevelsSnapshot {
            slot: Some(15058570),
            block_number: Some(25821077),
            ..Default::default()
        };
        let older = TitanPriceLevelsSnapshot {
            slot: Some(15058569),
            block_number: Some(25821076),
            ..Default::default()
        };
        assert!(accept_price_levels(&newer, &mut last_slot, &mut last_block));
        assert!(!accept_price_levels(
            &older,
            &mut last_slot,
            &mut last_block
        ));
    }

    #[test]
    fn slot_guard_rejects_older_snapshots() {
        let mut last_slot = None;
        let mut last_block = None;

        let newer = TitanOverridesSnapshot {
            slot: Some(15053114),
            block_number: Some(0x189ea55),
            ..Default::default()
        };
        let older = TitanOverridesSnapshot {
            slot: Some(15053113),
            block_number: Some(0x189ea54),
            ..Default::default()
        };

        assert!(accept_snapshot(&newer, &mut last_slot, &mut last_block));
        assert!(!accept_snapshot(&older, &mut last_slot, &mut last_block));
        assert_eq!(last_slot, Some(15053114));
    }

    #[test]
    fn parse_v2_venues_full_metadata_and_state_override() {
        let quote = "0xf6d5b2fefec7b420d9990b95790adfd3d4c4f977";
        let oracle = "0x10e1a2b624e14ac59426199e520320313a98b0be";
        let weth = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
        let usdt = "0xdac17f958d2ee523a2206206994597c13d831ec7";
        let price_slot = crate::propamms::fermi_prop::fermi_oracle_price_slot(
            Address::from_str(weth).unwrap(),
            Address::from_str(usdt).unwrap(),
        );
        let meta_slot = crate::propamms::fermi_prop::fermi_oracle_meta_slot(
            Address::from_str(weth).unwrap(),
            Address::from_str(usdt).unwrap(),
        );
        let raw = format!(
            r#"{{
                "venues": [{{
                    "maker": "Fermi",
                    "quoteAddress": "{quote}",
                    "pricedAddresses": ["{quote}"],
                    "assetPairs": [{{"token_1": "{weth}", "token_2": "{usdt}"}}],
                    "pairSequences": [293643573200141811921715368],
                    "slot": 15918450,
                    "blockNumber": 26677872,
                    "timestamp": 1797845423999102305,
                    "stateOverride": {{
                        "{oracle}": {{
                            "stateDiff": {{
                                "{price_slot}": "0x22defaeb96",
                                "{meta_slot}": "0x0000000000001770000000000000000000000000000000000000000001971270"
                            }}
                        }},
                        "0x14ffd5d4f0c48e3e79d8346b85917e092b0c52d2": {{
                            "balance": "0x1114ed205e4d8f",
                            "nonce": "0x9361"
                        }}
                    }}
                }}]
            }}"#
        );
        let value: Value = serde_json::from_str(&raw).unwrap();
        let snapshot = TitanOverridesSnapshot::parse(&value).unwrap();
        assert_eq!(snapshot.venues.len(), 1);
        let venue = &snapshot.venues[0];
        assert_eq!(venue.maker.as_deref(), Some("Fermi"));
        assert_eq!(venue.quote_address, Address::from_str(quote).unwrap());
        assert_eq!(venue.priced_addresses.len(), 1);
        assert_eq!(venue.asset_pairs.len(), 1);
        assert_eq!(
            venue.pair_sequences[0],
            U256::from_str_radix("293643573200141811921715368", 10).unwrap()
        );
        assert_eq!(venue.slot, Some(15918450));
        assert_eq!(venue.block_number, Some(26677872));
        assert_eq!(venue.timestamp_ns, Some(1797845423999102305));
        assert_eq!(venue.accounts.len(), 2);
        let oracle_acc = venue
            .accounts
            .get(&Address::from_str(oracle).unwrap())
            .unwrap();
        assert_eq!(oracle_acc.state_diff.len(), 2);
        let eoa = venue
            .accounts
            .get(&Address::from_str("0x14ffd5d4f0c48e3e79d8346b85917e092b0c52d2").unwrap())
            .unwrap();
        assert_eq!(eoa.balance, Some(U256::from(0x1114ed205e4d8fu64)));
        assert_eq!(eoa.nonce, Some(0x9361));
        assert_eq!(snapshot.slot, Some(15918450));
        assert_eq!(snapshot.block_number, Some(26677872));
        assert!(snapshot
            .per_pamm
            .contains_key(&Address::from_str(quote).unwrap()));
    }

    #[test]
    fn parse_v2_tolerates_multiple_and_unknown_venues() {
        let value = json!({
            "venues": [
                {
                    "maker": "Fermi",
                    "quoteAddress": "0xf6d5b2fefec7b420d9990b95790adfd3d4c4f977",
                    "assetPairs": [{"token_1": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "token_2": "0xdac17f958d2ee523a2206206994597c13d831ec7"}],
                    "pairSequences": ["1"],
                    "slot": 10,
                    "blockNumber": 20,
                    "stateOverride": {}
                },
                {
                    "maker": "UnknownMaker",
                    "quoteAddress": "0xb09aaa8933626d7e4c48d65dad2d77021cfbca9a",
                    "assetPairs": [],
                    "pairSequences": [],
                    "slot": 11,
                    "blockNumber": 21,
                    "stateOverride": {
                        "0x14ffd5d4f0c48e3e79d8346b85917e092b0c52d2": {"nonce": "0x1"}
                    }
                },
                {"garbage": true}
            ]
        });
        let snapshot = TitanOverridesSnapshot::parse(&value).unwrap();
        assert_eq!(snapshot.venues.len(), 2);
        assert_eq!(snapshot.venues[0].maker.as_deref(), Some("Fermi"));
        assert_eq!(snapshot.venues[1].maker.as_deref(), Some("UnknownMaker"));
        // 顶层取各 venue 最大值，便于 slot 水位守卫。
        assert_eq!(snapshot.slot, Some(11));
        assert_eq!(snapshot.block_number, Some(21));
        assert_eq!(snapshot.per_pamm.len(), 2);
    }

    #[test]
    fn same_slot_updates_are_not_dropped_by_version_guard() {
        let mut last_slot = None;
        let mut last_block = None;
        let first = TitanOverridesSnapshot {
            slot: Some(100),
            block_number: Some(200),
            ..Default::default()
        };
        let second = TitanOverridesSnapshot {
            slot: Some(100),
            block_number: Some(200),
            ..Default::default()
        };
        assert!(accept_snapshot(&first, &mut last_slot, &mut last_block));
        // 同 slot 的后续 sequence 更新必须继续交给 per-pair sequence 守卫处理。
        assert!(accept_snapshot(&second, &mut last_slot, &mut last_block));
    }

    #[test]
    fn parse_price_levels_v2_books() {
        let payload = json!({
            "slot": 15436468,
            "block": 26197444,
            "ts": 1792061637434840374u64,
            "books": [{
                "maker": "Tempest",
                "quoteAddress": "0x00000003f1ec2379e79f58e12ec6c4f51ee92149",
                "token1": "WETH",
                "token2": "USDT",
                "token1Address": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2",
                "token2Address": "0xdac17f958d2ee523a2206206994597c13d831ec7",
                "calculated_from": 284752574598007134814732441u128,
                "bids": [{"price": 2365.0436, "cumVolume": 0.005}],
                "asks": [{"price": 2365.526259, "cumVolume": 0.004227389132525372}]
            }]
        });
        let snapshot = TitanPriceLevelsSnapshot::parse(&payload).unwrap();
        assert_eq!(snapshot.slot, Some(15436468));
        assert_eq!(snapshot.block_number, Some(26197444));
        assert_eq!(snapshot.books.len(), 1);
        let book = &snapshot.books[0];
        assert_eq!(book.maker.as_deref(), Some("Tempest"));
        assert_eq!(book.bids.len(), 1);
        assert_eq!(book.asks.len(), 1);
        assert!(book.bids[0].price.contains("2365.04"));
    }

    #[test]
    fn no_proxy_matching_handles_domains_wildcards_and_ports() {
        assert!(no_proxy_matches_value(
            "eu.data.titanbuilder.xyz",
            "eu.data.titanbuilder.xyz"
        ));
        assert!(no_proxy_matches_value("a.example.com", ".example.com"));
        assert!(no_proxy_matches_value("a.example.com", "example.com"));
        assert!(no_proxy_matches_value("anything", "*"));
        assert!(no_proxy_matches_value(
            "eu.data.titanbuilder.xyz",
            "eu.data.titanbuilder.xyz:443"
        ));
        assert!(!no_proxy_matches_value("notexample.com", "example.com"));
        assert!(!no_proxy_matches_value(
            "eu.data.titanbuilder.xyz",
            "ethereum-mainnet.core.chainstack.com"
        ));
    }
}
