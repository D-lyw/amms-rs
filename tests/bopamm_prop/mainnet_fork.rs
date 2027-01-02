//! bopAMM mainnet-fork quote + real swap path validation (block 26713641).
//!
//! The canonical lane at that block is usually stale, so this test applies the
//! exact Titan stateOverride words captured at that block (`laneBase(asset1)+0..3`)
//! to registry; it also funds BopAmm's WETH/USDC balances by stateOverride so the
//! **non-view** `BopAmm.swap` push-payment path can be executed with eth_call.
//! The quote math is compared bit-for-bit against `BopAmm.quote`; swap must
//! return the same amount (deadline = block timestamp, minOut = 0).
//!
//! Run with a local fork:
//! `anvil --fork-url <ETH_RPC> --fork-block-number 26713641 --port 8548`
//! `BOPAMM_FORK_RPC_URL=http://127.0.0.1:8548 AMMS_CODEGEN=0 \
//!    cargo test --test bopamm_prop mainnet_fork -- --nocapture`

use std::{collections::HashMap, time::Duration};

use alloy::{
    eips::BlockId,
    network::Ethereum,
    primitives::{address, map::B256HashMap, Address, B256, U256},
    providers::{Provider, ProviderBuilder},
    rpc::types::{
        state::{AccountOverride, StateOverride},
        Filter, TransactionRequest,
    },
    sol_types::{SolCall, SolValue},
};
use amms::core::amm::AutomatedMarketMaker;
use amms::dispatch::{
    amm::Variant,
    amm::AMM,
    factory::DiscoverySync,
};
use amms::propamms::{
    bopamm_prop::factory::BopAmmPropFactory,
    bopamm_prop::types::{IBopAmmPricing, IBopAmmVenue},
    bopamm_prop::{
            bopamm_block_time, bopamm_lane_base, bopamm_slot_plus, encode_bopamm_lane,
            BopAmmPropPool, BOPAMM_MAKER_FILL_EVENT, BOPAMM_PRICING_ADDRESS,
            BOPAMM_REGISTRY_ADDRESS, BOPAMM_USDC_ADDRESS, BOPAMM_VENUE_ADDRESS,
        },
};
use amms::state_space::titan_stream::{
        TitanAccountOverride, TitanAssetPair, TitanOverridesSnapshot, TitanVenue,
    };
use eyre::Result;

const BLOCK: u64 = 26_713_641;
const BLOCK_TS: u64 = 1_798_277_399;
const SLOT: u64 = 15_954_448;

const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = BOPAMM_USDC_ADDRESS;
const SENDER: Address = address!("0x00000000000000000000000000000000000000A1");
const RECIPIENT: Address = address!("0x000000000000000000000000000000000000bEEF");

/// Titan stateOverride for asset 1 at block 26713641 (multi-maker lane).
const WORDS: [&str; 4] = [
    "6b2f891704010132198000902642d0001004c88a000000000000000000000000",
    "05200c0ef01818c02136302e5d702e0c803916507320209f3d90d964d0d90000",
    "02d13f00000000000000000000000002e13f0000000000000000000000000000",
    "0104fc033fff080fff0f5fff00000001027e01227e038fff085fff0fbfff0000",
];

fn lane_override_words() -> Vec<U256> {
    WORDS
        .iter()
        .map(|s| U256::from_str_radix(s, 16).unwrap())
        .collect()
}

/// All stateOverride entries needed for quote/swap:
/// - registry lane words (asset1) from the Titan snapshot
/// - BopAmm WETH balance slot (WETH9 mapping slot 3)
/// - BopAmm USDC balance slot (FiatToken mapping slot 9)
fn full_state_override() -> StateOverride {
    let mut overrides = StateOverride::default();
    let mut lane = B256HashMap::default();
    let base = bopamm_lane_base(BOPAMM_PRICING_ADDRESS, 1);
    for (i, word) in lane_override_words().iter().enumerate() {
        lane.insert(
            bopamm_slot_plus(base, i as u8),
            B256::from(word.to_be_bytes::<32>()),
        );
    }
    overrides.insert(
        BOPAMM_REGISTRY_ADDRESS,
        AccountOverride {
            state_diff: Some(lane),
            ..Default::default()
        },
    );

    let big = B256::from(U256::from(10u128).pow(U256::from(30u8)).to_be_bytes::<32>());
    for (token, slot_index) in [(WETH, 3u64), (USDC, 9u64)] {
        let slot = alloy::primitives::keccak256(
            (BOPAMM_VENUE_ADDRESS, U256::from(slot_index)).abi_encode(),
        );
        let mut bal = B256HashMap::default();
        bal.insert(slot, big);
        overrides.insert(
            token,
            AccountOverride {
                state_diff: Some(bal),
                ..Default::default()
            },
        );
    }
    overrides
}

async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    block: BlockId,
    token_in: Address,
    token_out: Address,
    amount: U256,
    overrides: &StateOverride,
) -> Result<U256> {
    let data = IBopAmmVenue::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .from(SENDER)
        .to(BOPAMM_VENUE_ADDRESS)
        .input(data.into());
    let out = provider
        .call(tx)
        .overrides(overrides.clone())
        .block(block)
        .await?;
    if out.len() < 32 {
        eyre::bail!("short BopAmm.quote return: {out:?}");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

async fn chain_swap<P: Provider + Clone>(
    provider: &P,
    block: BlockId,
    token_in: Address,
    token_out: Address,
    amount: U256,
    overrides: &StateOverride,
) -> Result<U256> {
    let data = IBopAmmVenue::swapCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
        minAmountOut: U256::ZERO,
        recipient: RECIPIENT,
        deadline: U256::from(BLOCK_TS),
    }
    .abi_encode();
    let tx = TransactionRequest::default()
        .from(SENDER)
        .to(BOPAMM_VENUE_ADDRESS)
        .input(data.into());
    let out = provider
        .call(tx)
        .overrides(overrides.clone())
        .block(block)
        .await?;
    if out.len() < 32 {
        eyre::bail!("short BopAmm.swap return: {out:?}");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

fn fork_url() -> Option<String> {
    std::env::var("BOPAMM_FORK_RPC_URL")
        .ok()
        .or_else(|| std::env::var("ETHEREUM_PROVIDER").ok())
        .or_else(|| std::env::var("ETHEREUM_RPC_URL").ok())
}

#[tokio::test]
async fn test_bopamm_fork_quote_and_swap() -> Result<()> {
    let Some(url) = fork_url() else {
        println!("SKIP: BOPAMM_FORK_RPC_URL / ETHEREUM_PROVIDER not set");
        return Ok(());
    };
    let provider = ProviderBuilder::new().connect_http(url.parse()?);
    let block = BlockId::from(BLOCK);
    let header = provider
        .get_block(block)
        .await?
        .ok_or_else(|| eyre::eyre!("fork block {BLOCK} missing"))?;
    assert_eq!(header.header.timestamp, BLOCK_TS);
    assert_eq!(
        (BLOCK_TS - amms::propamms::bopamm_prop::BOPAMM_BEACON_GENESIS_TS)
            / amms::propamms::bopamm_prop::BOPAMM_SECS_PER_SLOT,
        SLOT
    );

    // production discovery + init (5 direct asset/USDC pools)
    let factory = BopAmmPropFactory::default();
    let discovered = factory
        .discover::<Ethereum, _>(block, provider.clone())
        .await?;
    assert_eq!(discovered.len(), 5, "expected 5 direct assets");
    let initialized = Variant::BopAmmPropPool
        .init_batch::<Ethereum, _>(discovered, block, provider.clone())
        .await?;
    let mut pools: Vec<BopAmmPropPool> = initialized
        .into_iter()
        .filter_map(|amm| match amm {
            AMM::BopAmmPropPool(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(pools.len(), 5);
    let weth_idx = pools
        .iter()
        .position(|p| p.base_token == WETH)
        .ok_or_else(|| eyre::eyre!("WETH/USDC direct pool missing"))?;
    assert_eq!(pools[weth_idx].asset_id, 1);
    assert_eq!(pools[weth_idx].decimals0 + pools[weth_idx].decimals1, 24);

    // Apply the captured Titan stateOverride through the production decoder.
    let mut accounts = HashMap::new();
    let mut state_diff = HashMap::new();
    let lane_base = bopamm_lane_base(BOPAMM_PRICING_ADDRESS, 1);
    for (i, word) in lane_override_words().iter().enumerate() {
        state_diff.insert(bopamm_slot_plus(lane_base, i as u8), *word);
    }
    accounts.insert(
        BOPAMM_REGISTRY_ADDRESS,
        TitanAccountOverride {
            state_diff,
            ..Default::default()
        },
    );
    let snapshot = TitanOverridesSnapshot {
        slot: Some(SLOT),
        block_number: Some(BLOCK),
        venues: vec![TitanVenue {
            maker: Some("Bebop".into()),
            quote_address: BOPAMM_VENUE_ADDRESS,
            priced_addresses: vec![BOPAMM_VENUE_ADDRESS],
            asset_pairs: vec![TitanAssetPair {
                token_1: WETH,
                token_2: USDC,
            }],
            pair_sequences: vec![U256::from(1u64)],
            slot: Some(SLOT),
            block_number: Some(BLOCK),
            timestamp_ns: None,
            accounts,
        }],
        ..Default::default()
    };
    let outcome =
        amms::propamms::bopamm_prop::titan::apply_titan_snapshot(&mut pools[weth_idx], &snapshot);
    assert_eq!(
        outcome.lanes_applied, 1,
        "Titan lane not applied: {outcome:?}"
    );
    assert_eq!(outcome.malformed_rejected, 0);
    let p = &mut pools[weth_idx];
    assert_eq!(p.lane_block, Some(BLOCK));
    assert_eq!(p.lane_slot, Some(SLOT));
    assert_eq!(p.book.as_ref().unwrap().num_slots, 4);
    assert_eq!(p.book.as_ref().unwrap().makers.len(), 3);
    p.observe_target_block(BLOCK);
    assert!(p.quote_is_fresh_at(BLOCK_TS), "fresh at fork block time");

    let overrides = full_state_override();
    // local quote vectors from the captured block; chain quote and non-view
    // swap must match each one bit-for-bit.
    let cases: [(Address, Address, u128, u128); 6] = [
        (USDC, WETH, 1_000_000, 637_930_044_591_310),
        (USDC, WETH, 10_000_000, 6_379_300_445_913_101),
        (USDC, WETH, 1_000_000_000, 637_930_044_591_310_116),
        (WETH, USDC, 1_000_000_000_000_000, 1_567_250),
        (WETH, USDC, 10_000_000_000_000_000, 15_672_500),
        (WETH, USDC, 100_000_000_000_000_000, 156_725_000),
    ];
    let mut n = 0usize;
    for (token_in, token_out, amount, expected) in cases {
        let amount = U256::from(amount);
        let expected = U256::from(expected);
        let local = p.quote_exact_in(token_in, token_out, amount)?;
        assert_eq!(local, expected, "local quote mismatch");
        let chain = chain_quote(&provider, block, token_in, token_out, amount, &overrides).await?;
        assert_eq!(chain, local, "fork quote != local");
        let from_swap =
            chain_swap(&provider, block, token_in, token_out, amount, &overrides).await?;
        assert_eq!(from_swap, local, "fork swap != local quote");
        println!("bopamm fork quote/swap {token_in}->{token_out} amount={amount} out={from_swap}");
        n += 1;
    }
    println!("bopamm fork: {n} quote + real swap cases matched at block {BLOCK}");
    if let Ok(url) = std::env::var("BOPAMM_FORK_RPC_URL") {
        if provider.get_block_number().await? == BLOCK {
            let p = &mut pools[weth_idx];
            run_fork_state_transition(&provider, &url, p).await?;
        } else {
            println!("skip fork state transition: fork head != {BLOCK}");
        }
    } else {
        println!("skip fork state transition: BOPAMM_FORK_RPC_URL not set");
    }
    Ok(())
}

const ANVIL_SENDER: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");

fn hex_u256(value: U256) -> String {
    format!("0x{}", alloy::hex::encode(value.to_be_bytes::<32>()))
}
fn hex_addr(value: Address) -> String {
    format!("0x{}", alloy::hex::encode(value.as_slice()))
}

async fn anvil_rpc(
    url: &str,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let response = reqwest::Client::new()
        .post(url)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    if let Some(error) = response.get("error") {
        eyre::bail!("anvil {method} failed: {error}");
    }
    Ok(response
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

async fn send_fork_swap(
    url: &str,
    token_in: Address,
    token_out: Address,
    amount: U256,
    deadline: u64,
    nonce: u64,
) -> Result<String> {
    let data = IBopAmmVenue::swapCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountIn: amount,
        minAmountOut: U256::ZERO,
        recipient: RECIPIENT,
        deadline: U256::from(deadline),
    }
    .abi_encode();
    let hash = anvil_rpc(
        url,
        "eth_sendTransaction",
        serde_json::json!([{
            "from": hex_addr(ANVIL_SENDER),
            "to": hex_addr(BOPAMM_VENUE_ADDRESS),
            "data": format!("0x{}", alloy::hex::encode(&data)),
            "gas": "0x1e8480",
            "nonce": format!("0x{nonce:x}"),
        }]),
    )
    .await?;
    hash.as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| eyre::eyre!("eth_sendTransaction returned {hash}"))
}

fn local_levels(pool: &BopAmmPropPool, is_ask: bool) -> Vec<(u8, u32, u16)> {
    let book = pool.book.as_ref().expect("book");
    let mut levels = Vec::new();
    for maker in &book.makers {
        let side = if is_ask { &maker.asks } else { &maker.bids };
        for level in side {
            if level.lots == 0 {
                continue;
            }
            let ticks = level
                .price_ticks(maker.base_price_ticks, is_ask)
                .expect("valid price ticks");
            levels.push((maker.maker_id, ticks, level.lots));
        }
    }
    levels.sort_unstable();
    levels
}

/// A real (mined) anvil transaction on the fork: transition the pre-block book
/// by an actual `BopAmm.swap`, apply the resulting MakerFill log(s) through the
/// production `sync` path, and require the local book AND canonical post-block
/// `quote` to match the chain after deduction.
async fn run_fork_state_transition<P: Provider + Clone>(
    provider: &P,
    url: &str,
    pool: &mut BopAmmPropPool,
) -> Result<()> {
    let new_block = BLOCK + 1;
    let new_slot = SLOT + 1;
    let new_ts = BLOCK_TS + 12;
    assert_eq!(bopamm_block_time(new_slot), new_ts);
    assert_eq!(provider.get_block_number().await?, BLOCK, "fork head moved");
    assert_eq!(pool.lane_block, Some(BLOCK));
    let old_book = pool
        .book
        .as_ref()
        .ok_or_else(|| eyre::eyre!("no book"))?
        .clone();
    let new_words = encode_bopamm_lane(new_ts as u32, &old_book.makers);
    assert_eq!(new_words.len(), 4);
    // Same body as the pre-block snapshot, only the header timestamp changed.
    assert_eq!(new_words[1], lane_override_words()[1]);
    assert_eq!(new_words[2], lane_override_words()[2]);
    assert_eq!(new_words[3], lane_override_words()[3]);

    // Rewrite the registry lane (timestamp = next block timestamp) and fund
    // BopAmm's WETH/USDC balances for the non-view swap push payment.
    let base = bopamm_lane_base(BOPAMM_PRICING_ADDRESS, 1);
    for (i, word) in new_words.iter().enumerate() {
        let slot = bopamm_slot_plus(base, i as u8);
        anvil_rpc(
            url,
            "anvil_setStorageAt",
            serde_json::json!([
                hex_addr(BOPAMM_REGISTRY_ADDRESS),
                hex_u256(U256::from_be_slice(slot.as_slice())),
                hex_u256(*word)
            ]),
        )
        .await?;
    }
    let big = U256::from(10u128).pow(U256::from(30u8));
    for (token, idx) in [(WETH, 3u64), (USDC, 9u64)] {
        let slot =
            alloy::primitives::keccak256((BOPAMM_VENUE_ADDRESS, U256::from(idx)).abi_encode());
        anvil_rpc(
            url,
            "anvil_setStorageAt",
            serde_json::json!([
                hex_addr(token),
                hex_u256(U256::from_be_slice(slot.as_slice())),
                hex_u256(big)
            ]),
        )
        .await?;
    }

    // Apply a Titan snapshot for the next block through the production path.
    let mut state_diff = HashMap::new();
    for (i, word) in new_words.iter().enumerate() {
        state_diff.insert(bopamm_slot_plus(base, i as u8), *word);
    }
    let mut accounts = HashMap::new();
    accounts.insert(
        BOPAMM_REGISTRY_ADDRESS,
        TitanAccountOverride {
            state_diff,
            ..Default::default()
        },
    );
    let snapshot = TitanOverridesSnapshot {
        slot: Some(new_slot),
        block_number: Some(new_block),
        venues: vec![TitanVenue {
            maker: Some("Bebop".into()),
            quote_address: BOPAMM_VENUE_ADDRESS,
            priced_addresses: vec![BOPAMM_VENUE_ADDRESS],
            asset_pairs: vec![TitanAssetPair {
                token_1: WETH,
                token_2: USDC,
            }],
            pair_sequences: vec![U256::from(2u64)],
            slot: Some(new_slot),
            block_number: Some(new_block),
            timestamp_ns: None,
            accounts,
        }],
        ..Default::default()
    };
    let outcome = amms::propamms::bopamm_prop::titan::apply_titan_snapshot(pool, &snapshot);
    assert_eq!(
        outcome.lanes_applied, 1,
        "next-block snapshot not applied: {outcome:?}"
    );
    pool.observe_target_block(new_block);
    assert!(pool.quote_is_fresh_at(new_ts));

    anvil_rpc(url, "anvil_setAutomine", serde_json::json!([false])).await?;
    anvil_rpc(
        url,
        "evm_setNextBlockTimestamp",
        serde_json::json!([format!("0x{new_ts:x}")]),
    )
    .await?;
    let nonce_hex = anvil_rpc(
        url,
        "eth_getTransactionCount",
        serde_json::json!([hex_addr(ANVIL_SENDER), "latest"]),
    )
    .await?;
    let nonce_text = nonce_hex
        .as_str()
        .ok_or_else(|| eyre::eyre!("bad tx count {nonce_hex}"))?;
    let nonce = u64::from_str_radix(nonce_text.trim_start_matches("0x"), 16)?;

    // Five swaps from the same sender in ONE block, including multiple buys
    // (USDC->WETH) that cross several ask levels and multiple sells
    // (WETH->USDC) that cross several bid levels.  This mirrors the real live
    // blocks where one block carried several MakerFill logs for the same maker.
    let swaps: [(Address, Address, u128); 7] = [
        (USDC, WETH, 1_000_000),
        (USDC, WETH, 1_000_000_000),
        (WETH, USDC, 100_000_000_000_000_000),
        (WETH, USDC, 2_000_000_000_000_000_000),
        (WETH, USDC, 1_000_000_000_000_000_000),
        // Cross into the other two makers (maker 9 / 2) on both sides.
        (USDC, WETH, 3_000_000_000),
        (WETH, USDC, 4_000_000_000_000_000_000),
    ];
    let mut tx_hashes = Vec::new();
    for (i, (token_in, token_out, amount)) in swaps.iter().enumerate() {
        tx_hashes.push(
            send_fork_swap(
                url,
                *token_in,
                *token_out,
                U256::from(*amount),
                new_ts,
                nonce + i as u64,
            )
            .await?,
        );
    }
    anvil_rpc(url, "evm_mine", serde_json::json!([])).await?;

    for (i, tx_hash) in tx_hashes.iter().enumerate() {
        let label = format!("swap{}", i + 1);
        let mut receipt = serde_json::Value::Null;
        for _ in 0..50 {
            receipt = anvil_rpc(
                url,
                "eth_getTransactionReceipt",
                serde_json::json!([tx_hash]),
            )
            .await?;
            if !receipt.is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!receipt.is_null(), "{label} receipt missing");
        assert_eq!(
            receipt.get("status").and_then(|v| v.as_str()),
            Some("0x1"),
            "{label} tx reverted: {receipt}"
        );
    }
    assert_eq!(provider.get_block_number().await?, new_block);
    let header = provider
        .get_block(BlockId::from(new_block))
        .await?
        .ok_or_else(|| eyre::eyre!("new block missing"))?;
    assert_eq!(header.header.timestamp, new_ts);

    let logs = provider
        .get_logs(
            &Filter::new()
                .address(BOPAMM_VENUE_ADDRESS)
                .event_signature(BOPAMM_MAKER_FILL_EVENT)
                .from_block(new_block)
                .to_block(new_block),
        )
        .await?;
    assert!(
        logs.len() >= 10,
        "7 same-block swaps should emit >=10 MakerFill logs, got {}",
        logs.len()
    );
    let mut log_makers: Vec<u8> = logs
        .iter()
        .map(|log| {
            let topics = log.topics();
            U256::from_be_bytes(topics[1].0).to::<u64>() as u8
        })
        .collect();
    log_makers.sort_unstable();
    log_makers.dedup();
    assert!(
        log_makers.len() >= 3,
        "expected multi-maker MakerFill coverage, got {log_makers:?}"
    );
    for log in &logs {
        pool.sync(log)
            .map_err(|e| eyre::eyre!("MakerFill sync failed: {e}"))?;
    }
    assert_eq!(pool.dirty_block, Some(new_block));

    // Chain getBook after the mined tx must equal the locally deducted book.
    let pricing = IBopAmmPricing::new(BOPAMM_PRICING_ADDRESS, provider.clone());
    for (is_ask, side) in [(true, 1u8), (false, 0u8)] {
        let chain_levels = pricing
            .getBook(1, side)
            .block(BlockId::from(new_block))
            .call()
            .await?;
        let mut got: Vec<(u8, u32, u16)> = chain_levels
            .iter()
            .map(|l| (l.makerId, l.priceTicks, l.lots))
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            local_levels(pool, is_ask),
            "post-swap getBook mismatch side={side}"
        );
    }

    // Canonical post-block quote must also match local after the event sync.
    let empty = StateOverride::default();
    for (token_in, token_out, amount) in [
        (USDC, WETH, U256::from(1_000_000u64)),
        (USDC, WETH, U256::from(1_000_000_000u64)),
        (WETH, USDC, U256::from(1_000_000_000_000_000u64)),
    ] {
        let local = pool.quote_exact_in(token_in, token_out, amount)?;
        let chain = chain_quote(
            provider,
            BlockId::from(new_block),
            token_in,
            token_out,
            amount,
            &empty,
        )
        .await?;
        assert_eq!(
            chain, local,
            "post-swap canonical quote != local after MakerFill sync"
        );
    }
    println!(
        "bopamm fork state transition: {} real swap txs in block {new_block} \
         applied {} MakerFill log(s); getBook/quote match after ceil deduction",
        tx_hashes.len(),
        logs.len()
    );
    Ok(())
}
