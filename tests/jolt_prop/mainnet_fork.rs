//! Jolt mainnet-fork init + quote parity.
//!
//! Run against a mainnet RPC or an anvil fork:
//! `ETHEREUM_RPC_URL=https://... cargo test --test jolt_prop -- --nocapture`
//! If the env var is absent, the test skips.

use alloy::{
    eips::BlockId,
    network::{Ethereum, TransactionBuilder},
    primitives::{map::B256HashMap, Address, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    },
    sol_types::SolCall,
};

use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::jolt_prop::{
        encode_jolt_lane_word, factory::JoltPropFactory, jolt_lane_base, types::IJoltVenue,
        JoltPropPool, JOLT_REGISTRY_ADDRESS,
    };
use eyre::Result;

use crate::common::rpc::provider_url;

fn pow10(n: u8) -> U256 {
    let mut v = U256::from(1u64);
    for _ in 0..n {
        v *= U256::from(10u64);
    }
    v
}

/// A Jolt lane is valid only when updateTimestamp == block.timestamp.  The
/// on-chain word is often from an older block, so tests rewrite just that
/// timestamp (leaving slot0/balances otherwise untouched) to isolate the
/// pricing math parity.
fn fresh_lane_override(pool: &JoltPropPool, block_ts: u64) -> StateOverride {
    let mut state_diff = B256HashMap::default();
    state_diff.insert(
        jolt_lane_base(pool.venue_address, pool.token0, pool.token1),
        B256::from(encode_jolt_lane_word(block_ts as u32, &pool.slot0).to_be_bytes::<32>()),
    );
    let mut overrides = StateOverride::default();
    overrides.insert(
        JOLT_REGISTRY_ADDRESS,
        AccountOverride {
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );
    overrides
}

async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    pool: &JoltPropPool,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data = IJoltVenue::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount_in,
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .with_to(pool.venue_address)
        .with_input(data);
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await
        .map_err(|e| e.to_string())?;
    if out.len() < 32 {
        return Err(format!("short return: {out:?}"));
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn chain_quote_exact_out<P: Provider + Clone>(
    provider: &P,
    pool: &JoltPropPool,
    token_in: Address,
    token_out: Address,
    amount_out: U256,
    block: BlockId,
    overrides: StateOverride,
) -> Result<U256, String> {
    let data = IJoltVenue::quoteExactOutCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountOut: amount_out,
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .with_to(pool.venue_address)
        .with_input(data);
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await
        .map_err(|e| e.to_string())?;
    if out.len() < 32 {
        return Err(format!("short return: {out:?}"));
    }
    Ok(U256::from_be_slice(&out[..32]))
}

#[tokio::test]
async fn test_jolt_mainnet_init_and_quote_parity() -> Result<()> {
    let Some(rpc_url) = provider_url() else {
        println!("skip: ETHEREUM_PROVIDER/ETHEREUM_RPC_URL not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let block = provider.get_block_number().await?;
    let block_id = BlockId::from(block);
    let block_ts = provider
        .get_block(block_id)
        .await?
        .ok_or_else(|| eyre::eyre!("missing head block {block}"))?
        .header
        .timestamp;

    let factory = JoltPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(block_id, provider.clone())
        .await?;
    assert_eq!(discovered.len(), 18, "Jolt getPairs should return 18 pairs");

    let initialized = Variant::JoltPropPool
        .init_batch::<Ethereum, _>(discovered, block_id, provider.clone())
        .await?;
    let pools: Vec<JoltPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::JoltPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 18, "all Jolt pairs should initialize");
    let active_pairs = pools.iter().filter(|p| p.pair_listed).count();
    assert!(
        active_pairs >= 14,
        "unexpectedly few active Jolt pairs: {active_pairs}"
    );

    let mut checked = 0usize;
    let mut skipped_chain_err = 0usize;
    let mut failures = Vec::new();
    let mut out_checked = 0usize;

    for pool in &pools {
        if !pool.pair_listed {
            skipped_chain_err += 1;
            continue;
        }
        assert_eq!(
            pool.decimals(pool.token0),
            amms::propamms::jolt_prop::types::IJoltErc20::new(pool.token0, provider.clone())
                .decimals()
                .block(block_id)
                .call()
                .await? as u8
        );
        if pool.slot0.x == 0 {
            skipped_chain_err += 1;
            continue;
        }
        let overrides = fresh_lane_override(pool, block_ts);

        for zero_for_one in [true, false] {
            let (token_in, token_out, dec_in, dec_out) = if zero_for_one {
                (
                    pool.token0,
                    pool.token1,
                    pool.decimals(pool.token0),
                    pool.decimals(pool.token1),
                )
            } else {
                (
                    pool.token1,
                    pool.token0,
                    pool.decimals(pool.token1),
                    pool.decimals(pool.token0),
                )
            };
            let unit = pow10(dec_in);
            let mut amounts = vec![
                unit / U256::from(10000u64),
                unit / U256::from(1000u64),
                unit / U256::from(100u64),
                unit / U256::from(10u64),
                unit,
                unit * U256::from(2u64),
                unit / U256::from(7u64),
                unit / U256::from(3u64),
                unit * U256::from(3u64) / U256::from(2u64),
                unit * U256::from(3u64),
                unit * U256::from(5u64),
                unit * U256::from(10u64),
            ];
            // Deterministic pseudo-random amountIn coverage (0..1 token), seeded
            // from token_in so every direction gets a different spread.
            let seed_bytes = token_in.into_array();
            let seed = u64::from_be_bytes(seed_bytes[..8].try_into().unwrap());
            for i in 0..12u64 {
                let n = seed
                    .wrapping_add(i.wrapping_add(1).wrapping_mul(0x9e3779b97f4a7c15))
                    % 1_000_000
                    + 1;
                amounts.push(unit * U256::from(n) / U256::from(1_000_000u64));
            }
            for amount in amounts {
                if amount.is_zero() {
                    continue;
                }
                let local = pool.quote_exact_in(token_in, token_out, amount);
                let chain = chain_quote(
                    &provider,
                    pool,
                    token_in,
                    token_out,
                    amount,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local, chain) {
                    (Ok(l), Ok(c)) if l == c => checked += 1,
                    (Ok(l), Ok(c)) => failures.push(format!(
                        "{}->{} amount={} local={} chain={}",
                        token_in, token_out, amount, l, c
                    )),
                    (Err(e), Ok(c)) => failures.push(format!(
                        "{}->{} amount={} local_err={:?} chain={}",
                        token_in, token_out, amount, e, c
                    )),
                    (Ok(l), Err(e)) => failures.push(format!(
                        "{}->{} amount={} local={} chain_err={}",
                        token_in, token_out, amount, l, e
                    )),
                    (Err(_), Err(_)) => skipped_chain_err += 1,
                }
            }

            // quoteExactOut parity for this direction.
            let unit_out = pow10(dec_out);
            let out_amounts = vec![
                unit_out / U256::from(10000u64),
                unit_out / U256::from(1000u64),
                unit_out / U256::from(100u64),
                unit_out / U256::from(10u64),
                unit_out,
                unit_out * U256::from(2u64),
                unit_out / U256::from(7u64),
                unit_out / U256::from(3u64),
            ];
            for amount_out in out_amounts {
                if amount_out.is_zero() {
                    continue;
                }
                let local = pool.quote_exact_out(token_in, token_out, amount_out);
                let chain = chain_quote_exact_out(
                    &provider,
                    pool,
                    token_in,
                    token_out,
                    amount_out,
                    block_id,
                    overrides.clone(),
                )
                .await;
                match (local, chain) {
                    (Ok(l), Ok(c)) if l == c => out_checked += 1,
                    (Ok(l), Ok(c)) => failures.push(format!(
                        "EXACTOUT {}->{} out={} local={} chain={}",
                        token_in, token_out, amount_out, l, c
                    )),
                    (Err(e), Ok(c)) => failures.push(format!(
                        "EXACTOUT {}->{} out={} local_err={:?} chain={}",
                        token_in, token_out, amount_out, e, c
                    )),
                    (Ok(l), Err(e)) => failures.push(format!(
                        "EXACTOUT {}->{} out={} local={} chain_err={}",
                        token_in, token_out, amount_out, l, e
                    )),
                    (Err(_), Err(_)) => {}
                }
            }
        }
    }

    println!(
        "jolt mainnet quote parity: checked={} exactout_checked={} skipped={} failures={}",
        checked,
        out_checked,
        skipped_chain_err,
        failures.len()
    );
    assert!(failures.is_empty(), "quote mismatches: {failures:#?}");
    assert!(
        checked > 20,
        "too few successful quote comparisons: {checked}"
    );
    Ok(())
}
