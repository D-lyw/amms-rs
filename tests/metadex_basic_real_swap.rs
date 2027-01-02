//! MetaDEX03 Basic real-swap parity tests.
//!
//! Unlike the view-based quote tests, these tests take actual mined `Swap`
//! events, rebuild the pre-transaction pool state from a batch snapshot plus
//! earlier transactions in the same block, then verify that local simulation
//! reproduces the swap output and the post-swap `Sync` reserves exactly.

use std::collections::HashMap;

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, Address, FixedBytes},
    providers::{Provider, ProviderBuilder},
    rpc::types::{Filter, Log},
    sol_types::SolEvent,
};
use amms::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
};
use amms::dispatch::amm::AMM;
use amms::amms::metadex_basic::{IMetadexBasicPool, MetadexBasicPool};
use eyre::Result;

fn provider(env: &str) -> Option<(impl Provider<Ethereum> + Clone, String)> {
    dotenv::dotenv().ok();
    let rpc_url = std::env::var(env).ok()?;
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse().ok()?);
    Some((provider, rpc_url))
}

async fn fetch_logs<P: Provider + Clone>(
    provider: &P,
    address: Address,
    topics: Option<Vec<FixedBytes<32>>>,
    from: u64,
    to: u64,
) -> Result<Vec<Log>> {
    if from > to {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    let mut start = from;
    while start <= to {
        let end = (start + 4999).min(to);
        let mut filter = Filter::new()
            .address(address)
            .from_block(start)
            .to_block(end);
        if let Some(ref topics) = topics {
            filter = filter.event_signature(topics.clone());
        }
        let mut result = None;
        for attempt in 0..5u64 {
            match provider.get_logs(&filter).await {
                Ok(logs) => {
                    result = Some(logs);
                    break;
                }
                Err(e) => {
                    eprintln!("get_logs failed (attempt {}): {e:?}", attempt + 1);
                    tokio::time::sleep(std::time::Duration::from_secs(1 + attempt)).await;
                }
            }
        }
        all.extend(
            result.ok_or_else(|| {
                eyre::eyre!("failed to fetch logs for {address} in {start}..={end}")
            })?,
        );
        start = end + 1;
    }
    Ok(all)
}

async fn init_pool_at<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<MetadexBasicPool> {
    let inited = MetadexBasicPool::init_batch::<Ethereum, _>(
        vec![AMM::MetadexBasicPool(MetadexBasicPool::new(address))],
        BlockId::from(block),
        provider.clone(),
    )
    .await?;
    match inited.into_iter().next() {
        Some(AMM::MetadexBasicPool(pool)) => Ok(pool),
        _ => Err(eyre::eyre!(
            "pool {address} did not initialize at block {block}"
        )),
    }
}

fn sort_logs(logs: &mut [Log]) {
    logs.sort_by(|a, b| {
        a.block_number
            .unwrap_or(0)
            .cmp(&b.block_number.unwrap_or(0))
            .then_with(|| {
                a.transaction_index
                    .unwrap_or(0)
                    .cmp(&b.transaction_index.unwrap_or(0))
            })
            .then_with(|| a.log_index.unwrap_or(0).cmp(&b.log_index.unwrap_or(0)))
    });
}

/// Rebuild the state at the start of `target_tx` inside `block`: initialize at
/// block N-1 and replay every relevant log from transactions with a lower
/// transaction index.
async fn state_before_tx<P: Provider + Clone>(
    provider: &P,
    block: u64,
    target_tx_index: u64,
    mut pool: MetadexBasicPool,
) -> Result<Option<MetadexBasicPool>> {
    if block == 0 {
        return Ok(None);
    }
    let pool_address = pool.address;
    let factory = pool.factory;
    let fee_module = pool.fee_module;
    let mev_module = pool.mev_tax_module;

    let mut addresses = vec![pool_address, factory];
    if !fee_module.is_zero() {
        addresses.push(fee_module);
    }
    if !mev_module.is_zero() {
        addresses.push(mev_module);
    }
    let mut logs = Vec::new();
    for a in addresses {
        logs.extend(fetch_logs(provider, a, None, block, block).await?);
    }
    sort_logs(&mut logs);

    for log in logs
        .iter()
        .filter(|log| log.transaction_index.unwrap_or(u64::MAX) < target_tx_index)
    {
        match pool.sync(log) {
            Ok(SyncAction::Resync) => {
                eprintln!("skipping target tx: fee/mev module changed earlier in the same block");
                return Ok(None);
            }
            Ok(_) => {
                pool.set_last_synced_block(log.block_number.unwrap_or(0));
            }
            Err(e) => return Err(e.into()),
        }
    }

    Ok(Some(pool))
}

async fn run_pool<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    label: &str,
    search_blocks: u64,
    max_swaps: usize,
) -> Result<usize> {
    let latest = provider.get_block_number().await?;
    let from = latest.saturating_sub(search_blocks);
    let swaps = fetch_logs(
        provider,
        pool_address,
        Some(vec![IMetadexBasicPool::Swap::SIGNATURE_HASH]),
        from,
        latest,
    )
    .await?;
    if swaps.is_empty() {
        eprintln!("[{label}] no Swap events in the last {search_blocks} blocks; skipping");
        return Ok(0);
    }

    // Cache all pool/account logs per block.
    let mut block_logs: HashMap<u64, Vec<Log>> = HashMap::new();
    let mut tested = 0usize;
    let mut seen_tx = std::collections::HashSet::new();

    for candidate in swaps.iter().rev() {
        if tested >= max_swaps {
            break;
        }
        let block = candidate.block_number.unwrap_or(0);
        let tx_hash = candidate.transaction_hash.unwrap_or_default();
        if !seen_tx.insert(tx_hash) {
            continue;
        }
        let tx_index = candidate.transaction_index.unwrap_or(u64::MAX);

        // Only the first swap in a tx can be evaluated from the pre-tx state.
        let logs = match block_logs.get(&block) {
            Some(logs) => logs.clone(),
            None => {
                let mut logs = fetch_logs(provider, pool_address, None, block, block).await?;
                sort_logs(&mut logs);
                block_logs.insert(block, logs.clone());
                logs
            }
        };

        let tx_first_swap = logs
            .iter()
            .find(|log| {
                log.transaction_hash == Some(tx_hash)
                    && log.topics().first().copied()
                        == Some(IMetadexBasicPool::Swap::SIGNATURE_HASH)
            })
            .cloned();
        let Some(swap_log) = tx_first_swap else {
            continue;
        };
        let swap_log_index = swap_log.log_index.unwrap_or(0);

        // Reject transactions that perform mint/burn before the first swap:
        // their pre-tx state is not the pre-swap state.
        // A Basic swap emits its own Fees + Sync logs before the Swap log.
        // Anything else before the first Swap in the same tx means the pre-tx
        // state is not the pre-swap state.
        let fees_sig = alloy::primitives::keccak256("Fees(address,uint256,uint256)");
        let has_non_sync_before = logs.iter().any(|log| {
            let sig = log.topics().first().copied().unwrap_or_default();
            log.transaction_hash == Some(tx_hash)
                && log.log_index.unwrap_or(0) < swap_log_index
                && sig != IMetadexBasicPool::Sync::SIGNATURE_HASH
                && sig != fees_sig
        });
        if has_non_sync_before {
            continue;
        }

        // Post-swap Sync emitted by the same swap transaction.
        let sync_log = logs
            .iter()
            .filter(|log| {
                log.transaction_hash == Some(tx_hash)
                    && log.log_index.unwrap_or(0) < swap_log_index
                    && log.topics().first().copied()
                        == Some(IMetadexBasicPool::Sync::SIGNATURE_HASH)
            })
            .max_by_key(|log| log.log_index.unwrap_or(0));
        let Some(sync_log) = sync_log else {
            continue;
        };
        let sync_event = IMetadexBasicPool::Sync::decode_log(&sync_log.inner)?.data;
        let swap_event = IMetadexBasicPool::Swap::decode_log(&swap_log.inner)?.data;

        let anchor = init_pool_at(provider, pool_address, block - 1).await?;
        if anchor.mev_tax_module != Address::ZERO {
            eprintln!("[{label}] skipping real-tx comparison: MEV tax module is nonzero");
            return Ok(tested);
        }
        if anchor.token_a.fot_tax.is_some() || anchor.token_b.fot_tax.is_some() {
            eprintln!("[{label}] skipping real-tx comparison: FoT token");
            return Ok(tested);
        }
        let Some(pool) = state_before_tx(provider, block, tx_index, anchor).await? else {
            continue;
        };

        let (token_in, token_out, amount_in, expected_out) =
            if !swap_event.amount0In.is_zero() && !swap_event.amount1Out.is_zero() {
                (
                    pool.token_a.address,
                    pool.token_b.address,
                    swap_event.amount0In,
                    swap_event.amount1Out,
                )
            } else if !swap_event.amount1In.is_zero() && !swap_event.amount0Out.is_zero() {
                (
                    pool.token_b.address,
                    pool.token_a.address,
                    swap_event.amount1In,
                    swap_event.amount0Out,
                )
            } else {
                continue;
            };

        let local_out = pool.simulate_swap(token_in, token_out, amount_in)?;
        assert_eq!(
            local_out, expected_out,
            "[{label}] real Swap output mismatch at block {block} tx {tx_hash:?}: \
             in={amount_in} local={local_out} chain={expected_out}"
        );

        let mut mutated = pool.clone();
        let mut_out = mutated.simulate_swap_mut(token_in, token_out, amount_in)?;
        assert_eq!(
            mut_out, expected_out,
            "[{label}] simulate_swap_mut output mismatch"
        );
        assert_eq!(
            mutated.reserve_0, sync_event.reserve0,
            "[{label}] reserve0 mismatch after real swap at block {block} tx {tx_hash:?}"
        );
        assert_eq!(
            mutated.reserve_1, sync_event.reserve1,
            "[{label}] reserve1 mismatch after real swap at block {block} tx {tx_hash:?}"
        );

        println!(
            "[{label}] real swap OK block={block} tx={tx_hash:?} in={amount_in} out={expected_out}"
        );
        tested += 1;
    }

    if tested == 0 {
        eprintln!("[{label}] no suitable real Swap transaction found");
    }
    Ok(tested)
}

#[tokio::test]
async fn metadex_basic_real_swap_ethereum() -> Result<()> {
    let Some((provider, _)) = provider("ETHEREUM_PROVIDER") else {
        eprintln!("skipping: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    for (address, label) in [
        (
            address!("160312D5B2378beB469aEa1675aF9fe26033e1f9"),
            "Ethereum Basic active pool 1",
        ),
        (
            address!("F1f7273E506C3589E6C1240aD3b817d89033259a"),
            "Ethereum Basic active pool 2",
        ),
    ] {
        run_pool(&provider, address, label, 50_000, 2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_basic_real_swap_base() -> Result<()> {
    let Some((provider, _)) = provider("BASE_PROVIDER") else {
        eprintln!("skipping: BASE_PROVIDER not set");
        return Ok(());
    };
    for (address, label) in [
        (
            address!("F634058dC94e6BF8e828E27621320C423bC8B18E"),
            "Base Basic volatile active pool",
        ),
        (
            address!("A5e16dC9A5cae37563116D9407D8C73927675674"),
            "Base Basic stable active pool",
        ),
    ] {
        run_pool(&provider, address, label, 50_000, 2).await?;
    }
    Ok(())
}
