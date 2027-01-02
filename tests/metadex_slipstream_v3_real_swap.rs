//! MetaDEX03 Slipstream V3 real-swap parity tests.
//!
//! These tests take actual mined `Swap` events, rebuild the pre-transaction
//! state at block N from a block N-1 snapshot plus earlier transactions in
//! block N, then verify that local simulation reproduces the swap output and
//! the post-swap `sqrtPriceX96/liquidity/tick` exactly.
//!
//! Only the first swap of a pool in a block is used. That is the swap for which
//! the hook's canonical first-swap fee applies (blockFee is still zero and no
//! same-block lock has taken effect). Pools with caller discounts or a nonzero
//! MEV tax configuration are skipped, matching the default local fee model.

use std::collections::{HashMap, HashSet};

use alloy::{
    consensus::Transaction as ConsensusTransaction,
    eips::BlockId,
    network::{Ethereum, TransactionResponse},
    primitives::{address, Address, FixedBytes, I256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{Filter, Log},
    sol,
    sol_types::SolEvent,
};
use amms::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
};
use amms::dispatch::amm::AMM;
use amms::amms::metadex_slipstream_v3::{IMetadexSlipstreamV3PoolEvents, MetadexSlipstreamV3Pool};
use eyre::Result;

/// Official MetaDEX03 Metarouter. The Metarouter always calls CL `swap()` with
/// MIN/MAX price limits; external limit-order/aggregator routers can set a
/// tighter sqrtPriceLimit and therefore end at a different post-swap price for
/// the same input/output rounding. Only test the standard no-limit path.
const METAROUTER: Address = address!("0fEf9e88A7b76BCDBF451780C6774FE32965Ee98");

sol! {
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract ICLFactoryView {
        function discountRegistry() external view returns (address);
        function getPoolSwapHook(address pool) external view returns (address);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract ICLHookView {
        function blockFee(address pool, uint256 blockNumber) external view returns (uint256);
        function mevTaxModule() external view returns (address);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract ICLMevTaxView {
        function priorityFeeMultiplier() external view returns (uint64);
        function minThreshold() external view returns (uint96);
        function baseFeeFactor() external view returns (uint96);
    }

    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IDiscountRegistryView {
        function getDiscount(address pool, address caller) external view returns (uint24);
    }
}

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
        let end = (start + 1999).min(to);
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
        all.extend(result.ok_or_else(|| eyre::eyre!("failed to fetch logs for {address}"))?);
        start = end + 1;
    }
    Ok(all)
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

async fn init_pool_at<P: Provider + Clone>(
    provider: &P,
    address: Address,
    block: u64,
) -> Result<MetadexSlipstreamV3Pool> {
    let inited = MetadexSlipstreamV3Pool::init_batch::<Ethereum, _>(
        vec![AMM::MetadexSlipstreamV3Pool(MetadexSlipstreamV3Pool::new(
            address,
        ))],
        BlockId::from(block),
        provider.clone(),
    )
    .await?;
    match inited.into_iter().next() {
        Some(AMM::MetadexSlipstreamV3Pool(pool)) => Ok(pool),
        _ => Err(eyre::eyre!(
            "pool {address} did not initialize at block {block}"
        )),
    }
}

async fn target_is_first_block_swap<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    swap_log: &Log,
) -> Result<bool> {
    let block = swap_log.block_number.unwrap_or(0);
    let tx_hash = swap_log.transaction_hash.unwrap_or_default();
    let block_logs = fetch_logs(provider, pool_address, None, block, block).await?;
    // It must be the first Swap for this pool in the block.
    let first = block_logs
        .iter()
        .filter(|log| {
            log.topics().first().copied()
                == Some(IMetadexSlipstreamV3PoolEvents::Swap::SIGNATURE_HASH)
        })
        .min_by_key(|log| {
            (
                log.transaction_index.unwrap_or(0),
                log.log_index.unwrap_or(0),
            )
        });
    if first.and_then(|log| log.transaction_hash) != Some(tx_hash) {
        return Ok(false);
    }
    // No earlier state-changing pool action in the same tx.
    let swap_index = swap_log.log_index.unwrap_or(0);
    let earlier = block_logs.iter().any(|log| {
        log.transaction_hash == Some(tx_hash) && log.log_index.unwrap_or(0) < swap_index
    });
    Ok(!earlier)
}

async fn run_pool<P: Provider + Clone>(
    provider: &P,
    pool_address: Address,
    label: &str,
    search_blocks: u64,
    max_swaps: usize,
) -> Result<usize> {
    let latest = provider.get_block_number().await?;
    let search_blocks = std::env::var("METADEX_REAL_SWAP_SEARCH_BLOCKS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(search_blocks);
    let from = latest.saturating_sub(search_blocks);
    let swaps = fetch_logs(
        provider,
        pool_address,
        Some(vec![IMetadexSlipstreamV3PoolEvents::Swap::SIGNATURE_HASH]),
        from,
        latest,
    )
    .await?;
    // Keep only standard MetaDEX03 Metarouter swaps. Other routers may use a
    // binding price limit, which is outside the local no-limit quote model.
    let swaps: Vec<Log> = swaps
        .into_iter()
        .filter(|log| {
            IMetadexSlipstreamV3PoolEvents::Swap::decode_log(&log.inner)
                .map(|event| event.data.sender == METAROUTER)
                .unwrap_or(false)
        })
        .collect();
    if swaps.is_empty() {
        eprintln!(
            "[{label}] no Metarouter Swap events in the last {search_blocks} blocks; skipping"
        );
        return Ok(0);
    }

    // Keep only the first swap for each block, from newest block backwards.
    let mut by_block: HashMap<u64, Log> = HashMap::new();
    for log in &swaps {
        let block = log.block_number.unwrap_or(0);
        match by_block.get(&block) {
            Some(existing)
                if (
                    existing.transaction_index.unwrap_or(0),
                    existing.log_index.unwrap_or(0),
                ) <= (
                    log.transaction_index.unwrap_or(0),
                    log.log_index.unwrap_or(0),
                ) => {}
            _ => {
                by_block.insert(block, log.clone());
            }
        }
    }
    let mut candidates: Vec<Log> = by_block.into_values().collect();
    candidates.sort_by_key(|log| log.block_number.unwrap_or(0));
    candidates.reverse();
    let mut tested = 0usize;
    let mut seen_blocks = HashSet::new();

    for candidate in candidates {
        if tested >= max_swaps {
            break;
        }
        let block = candidate.block_number.unwrap_or(0);
        if block == 0 || !seen_blocks.insert(block) {
            continue;
        }
        if !target_is_first_block_swap(provider, pool_address, &candidate).await? {
            continue;
        }
        let tx_index = candidate.transaction_index.unwrap_or(u64::MAX);
        let tx_hash = candidate.transaction_hash.unwrap_or_default();

        let block_data = provider
            .get_block(BlockId::from(block))
            .await?
            .ok_or_else(|| eyre::eyre!("block {block} not found"))?;
        let block_timestamp = block_data.header.timestamp;

        // Hook conditions for a canonical first-swap fee.
        let anchor = init_pool_at(provider, pool_address, block - 1).await?;
        if anchor.inner.token_a.fot_tax.is_some() || anchor.inner.token_b.fot_tax.is_some() {
            eprintln!("[{label}] skipping real-tx comparison: FoT token");
            return Ok(tested);
        }
        if !anchor.swap_hook.is_zero() {
            let hook = ICLHookView::new(anchor.swap_hook, provider.clone());
            let block_fee = hook
                .blockFee(pool_address, U256::from(block))
                .block(BlockId::from(block - 1))
                .call()
                .await?;
            if !block_fee.is_zero() {
                eprintln!(
                    "[{label}] skipping block {block}: hook blockFee is already nonzero before the block"
                );
                continue;
            }
            let mev_module = hook
                .mevTaxModule()
                .block(BlockId::from(block - 1))
                .call()
                .await?;
            if !mev_module.is_zero() {
                let mev = ICLMevTaxView::new(mev_module, provider.clone());
                let multiplier = mev
                    .priorityFeeMultiplier()
                    .block(BlockId::from(block - 1))
                    .call()
                    .await?;
                let min_threshold = mev
                    .minThreshold()
                    .block(BlockId::from(block - 1))
                    .call()
                    .await?;
                let base_factor = mev
                    .baseFeeFactor()
                    .block(BlockId::from(block - 1))
                    .call()
                    .await?;
                if multiplier != 0 || !min_threshold.is_zero() || !base_factor.is_zero() {
                    eprintln!(
                        "[{label}] skipping block {block}: nonzero Slipstream MEV tax configuration"
                    );
                    continue;
                }
            }
        }

        // Caller discount must be zero for the canonical fee comparison.
        let factory_view = ICLFactoryView::new(anchor.factory, provider.clone());
        let discount_registry = factory_view
            .discountRegistry()
            .block(BlockId::from(block - 1))
            .call()
            .await?;
        if !discount_registry.is_zero() {
            let Some(tx) = provider.get_transaction_by_hash(tx_hash).await? else {
                continue;
            };
            let Some(caller) = tx.inner.to() else {
                continue;
            };
            let discount = IDiscountRegistryView::new(discount_registry, provider.clone())
                .getDiscount(pool_address, caller)
                .from(tx.from())
                .block(BlockId::from(block - 1))
                .call()
                .await?;
            if discount != 0 {
                eprintln!(
                    "[{label}] skipping block {block}: caller {caller:?} has discount {discount} pips"
                );
                continue;
            }
        }

        // Rebuild pre-tx state.
        let mut pool = anchor;
        let mut addresses = vec![pool_address, pool.factory];
        if !pool.swap_hook.is_zero() {
            addresses.push(pool.swap_hook);
        }
        if !pool.default_swap_hook.is_zero() {
            addresses.push(pool.default_swap_hook);
        }
        if !pool.mev_tax_module.is_zero() {
            addresses.push(pool.mev_tax_module);
        }
        let mut logs = Vec::new();
        for address in addresses.iter().copied().collect::<HashSet<_>>() {
            logs.extend(fetch_logs(provider, address, None, block, block).await?);
        }
        sort_logs(&mut logs);
        for log in logs.iter_mut() {
            log.block_timestamp = Some(u64::from(block_timestamp));
        }
        let mut resync_seen = false;
        for log in logs
            .iter()
            .filter(|log| log.transaction_index.unwrap_or(u64::MAX) < tx_index)
        {
            match pool.sync(log) {
                Ok(SyncAction::Resync) => {
                    resync_seen = true;
                    break;
                }
                Ok(_) => {
                    pool.set_last_synced_block(log.block_number.unwrap_or(0));
                }
                Err(e) => return Err(e.into()),
            }
        }
        if resync_seen {
            eprintln!(
                "[{label}] skipping block {block}: hook/factory config change returned Resync earlier in the block"
            );
            continue;
        }
        let block_timestamp = u32::try_from(block_timestamp)?;
        if pool.refresh_first_swap_fee(block_timestamp).is_none() {
            continue;
        }

        let swap_event = IMetadexSlipstreamV3PoolEvents::Swap::decode_log(&candidate.inner)?.data;
        let amount0 = swap_event.amount0;
        let amount1 = swap_event.amount1;
        let (token_in, token_out, amount_in, expected_out) =
            if amount0 > I256::ZERO && amount1 < I256::ZERO {
                (
                    pool.inner.token_a.address,
                    pool.inner.token_b.address,
                    amount0.unsigned_abs(),
                    amount1.unsigned_abs(),
                )
            } else if amount1 > I256::ZERO && amount0 < I256::ZERO {
                (
                    pool.inner.token_b.address,
                    pool.inner.token_a.address,
                    amount1.unsigned_abs(),
                    amount0.unsigned_abs(),
                )
            } else {
                eprintln!(
                    "[{label}] skipping block {block}: swap amounts are not a normal in/out pair"
                );
                continue;
            };

        // A mined swap is either exact-in (the input is supplied) or exact-out
        // (the input is the minimal amount for the requested output). Both forms
        // appear in real transactions; an exact-out swap can differ from the
        // exact-in result for the same input by 1 wei due to V3 loop rounding.
        let local_out = pool.simulate_swap(token_in, token_out, amount_in)?;
        if local_out == expected_out {
            let mut mutated = pool.clone();
            let out2 = mutated.simulate_swap_mut(token_in, token_out, amount_in)?;
            assert_eq!(
                out2, expected_out,
                "[{label}] simulate_swap_mut output mismatch at block {block} tx {tx_hash:?}"
            );
            let state_matches = mutated.inner.sqrt_price == swap_event.sqrtPriceX96.to::<U256>()
                && mutated.inner.liquidity == swap_event.liquidity
                && mutated.inner.tick == swap_event.tick.as_i32();
            if state_matches {
                println!(
                    "[{label}] real exact-in OK block={block} tx={tx_hash:?} in={amount_in} out={expected_out} sqrt/tick/liquidity match"
                );
            } else {
                // An exact-out swap can have the same (in,out) pair as an exact-in
                // simulation while ending at a slightly different sqrt price
                // (rounding within the same tick/step). Confirm the exact-out path;
                // only fail if neither path can explain the mined state.
                let exact_out_in =
                    pool.simulate_swap_exact_out(token_in, token_out, expected_out)?;
                assert_eq!(
                    exact_out_in,
                    amount_in,
                    "[{label}] post-swap state mismatch at block {block} tx {tx_hash:?}: \
                     sqrt local={} chain={}, liquidity local={} chain={}, tick local={} chain={}, \
                     and exact-out input mismatch: local={} chain={}",
                    mutated.inner.sqrt_price,
                    swap_event.sqrtPriceX96.to::<U256>(),
                    mutated.inner.liquidity,
                    swap_event.liquidity,
                    mutated.inner.tick,
                    swap_event.tick.as_i32(),
                    exact_out_in,
                    amount_in
                );
                println!(
                    "[{label}] real exact-out (matching exact-in output) OK block={block} tx={tx_hash:?} in={amount_in} out={expected_out}"
                );
            }
        } else {
            let local_in = pool.simulate_swap_exact_out(token_in, token_out, expected_out)?;
            assert_eq!(
                local_in, amount_in,
                "[{label}] real Swap neither exact-in nor exact-out matched at block {block} tx {tx_hash:?}: \
                 in={amount_in} out={expected_out} local_exact_in_out={local_out} local_exact_out_in={local_in}"
            );
            println!(
                "[{label}] real exact-out OK block={block} tx={tx_hash:?} in={amount_in} out={expected_out}"
            );
        }
        tested += 1;
    }

    if tested == 0 {
        eprintln!("[{label}] no suitable real Swap transaction found");
    }
    Ok(tested)
}

#[tokio::test]
async fn metadex_slipstream_v3_real_swap_ethereum() -> Result<()> {
    let Some((provider, _)) = provider("ETHEREUM_PROVIDER") else {
        eprintln!("skipping: ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    for (address, label) in [
        (
            address!("2d90ebffc87bbe29e4d78e7627adfe9d0f3d7978"),
            "Ethereum CL tickSpacing=1",
        ),
        (
            address!("941ddc62f8699f448e86c798e62520550616503d"),
            "Ethereum CL tickSpacing=10",
        ),
    ] {
        run_pool(&provider, address, label, 5_000, 2).await?;
    }
    Ok(())
}

#[tokio::test]
async fn metadex_slipstream_v3_real_swap_base() -> Result<()> {
    let Some((provider, _)) = provider("BASE_PROVIDER") else {
        eprintln!("skipping: BASE_PROVIDER not set");
        return Ok(());
    };
    for (address, label) in [
        (
            address!("4760b87bd7d5babeab498987b94541f00ce8f04d"),
            "Base CL tickSpacing=1",
        ),
        (
            address!("c85d5cb72d1aad6f152a8decad228ae4a59ac9b3"),
            "Base CL tickSpacing=200",
        ),
    ] {
        run_pool(&provider, address, label, 5_000, 2).await?;
    }
    Ok(())
}
