//! Metric 初始化用的 Multicall3 批量调用层。
//!
//! 所有 `eth_call` 都锚定在同一个 `block` 上；调用按数量切块，
//! 避免一次 aggregate 过大触发 RPC 的 gas / 响应体限制。
//! `allowFailure` 始终为 true，调用方根据每个子调用的 `success` 决定
//! 是跳过（例如 `version()` / getter 探测 revert）还是向上报错。

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{address, Address, Bytes},
    providers::Provider,
    sol,
};
use futures::StreamExt;

use crate::amms::error::AMMError;

/// Ethereum 主网 Multicall3 地址。
pub(crate) const MULTICALL3_ADDRESS: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");

/// 同一批内的 Multicall3 分块并发上限（都是同一块的只读 eth_call）。
const MAX_MULTICALL_IN_FLIGHT: usize = 4;

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls)
            external
            payable
            returns (Result[] memory returnData);
    }
}

/// 批量中的一个子调用。
#[derive(Debug, Clone)]
pub(crate) struct BatchCall {
    pub(crate) target: Address,
    pub(crate) data: Vec<u8>,
}

impl BatchCall {
    pub(crate) fn new(target: Address, data: Vec<u8>) -> Self {
        Self { target, data }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BatchResult {
    pub(crate) success: bool,
    pub(crate) data: Bytes,
}

/// 把调用按单块调用数切块。
fn chunk_calls(calls: Vec<BatchCall>, max_calls: usize) -> Vec<Vec<BatchCall>> {
    let max_calls = max_calls.max(1);
    let mut chunks = Vec::new();
    let mut current = Vec::new();

    for call in calls {
        if current.len() >= max_calls {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(call);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 通过 Multicall3 `aggregate3(allowFailure=true)` 批量执行 `calls`。
///
/// 返回顺序与输入完全一致；网络/解码错误返回 `Err`，单个子调用失败通过
/// [`BatchResult::success`] 表达。
pub(crate) async fn aggregate3_batch<N, P>(
    provider: &P,
    block: BlockId,
    calls: Vec<BatchCall>,
    max_calls: usize,
) -> Result<Vec<BatchResult>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    if calls.is_empty() {
        return Ok(Vec::new());
    }

    let chunks = chunk_calls(calls, max_calls);
    let mut stream = futures::stream::iter(
        chunks
            .into_iter()
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let provider = provider.clone();
                async move {
                    let expected = chunk.len();
                    let subcalls: Vec<IMulticall3::Call3> = chunk
                        .into_iter()
                        .map(|call| IMulticall3::Call3 {
                            target: call.target,
                            allowFailure: true,
                            callData: call.data.into(),
                        })
                        .collect();

                    let results = IMulticall3::new(MULTICALL3_ADDRESS, provider)
                        .aggregate3(subcalls)
                        .block(block)
                        .call()
                        .await
                        .map_err(|e| {
                            AMMError::Msg(format!(
                                "metric: multicall3 batch {chunk_idx} failed: {e}"
                            ))
                        })?;
                    if results.len() != expected {
                        return Err(AMMError::Msg(format!(
                            "metric: multicall3 batch {chunk_idx} returned {} results, expected {expected}",
                            results.len()
                        )));
                    }
                    Ok::<Vec<BatchResult>, AMMError>(
                        results
                            .into_iter()
                            .map(|r| BatchResult {
                                success: r.success,
                                data: r.returnData,
                            })
                            .collect(),
                    )
                }
            }),
    )
    .buffered(MAX_MULTICALL_IN_FLIGHT);

    let mut out = Vec::new();
    while let Some(result) = stream.next().await {
        out.extend(result?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> BatchCall {
        BatchCall::new(Address::ZERO, Vec::new())
    }

    #[test]
    fn chunking_respects_call_limit() {
        let chunks = chunk_calls(vec![call(), call(), call(), call(), call()], 2);
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![2, 2, 1]
        );
    }

    #[test]
    fn zero_call_limit_is_clamped_to_one() {
        let chunks = chunk_calls(vec![call(), call()], 0);
        assert_eq!(chunks.len(), 2);
    }
}
