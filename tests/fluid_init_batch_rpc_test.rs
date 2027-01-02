//! Deterministic regression test for the Fluid DEX `init_batch` / `sync_all_pools`
//! batched RPC path: two pools must be initialized with
//!   - one resolver `getPoolsReservesAdjusted` call,
//!   - one block-timestamp fetch for the whole batch,
//!   - one Multicall3 aggregate3 for storage slots + constantsView per pool.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

use alloy::{
    network::Ethereum,
    primitives::{address, keccak256, Address, Bytes, U256},
    providers::ProviderBuilder,
    sol_types::{SolCall, SolValue},
};
use amms::dispatch::amm::AMM;
use amms::amms::fluid_dex::{
        CollateralReserves, ConstantViews, DebtReserves, DexLimits, FluidDexFactory, FluidDexPool,
        FluidDexT1, FluidLiquidity, IFluidLiquidityResolver, Implementations, PoolWithReserves,
        TokenLimit, FLUID_DEX_RESOLVER, FLUID_LIQUIDITY_RESOLVER, FLUID_NATIVE_ETH,
    };

const POOL: Address = address!("00000000000000000000000000000000000000aa");
const POOL2: Address = address!("00000000000000000000000000000000000000bb");
const LIQUIDITY: Address = address!("00000000000000000000000000000000000000cc");

alloy::sol! {
    interface ITestInitMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }
}

fn selector(sig: &str) -> [u8; 4] {
    let h = keccak256(sig.as_bytes());
    [h[0], h[1], h[2], h[3]]
}

fn u256_word(v: U256) -> String {
    format!("0x{}", alloy::hex::encode(v.abi_encode()))
}

/// slot 1 words: smart flags on, fee 3000, utilization limits 50/40, no pause.
fn dex_variables2_fixture() -> U256 {
    U256::from(3u64)
        | (U256::from(3000u64) << 2)
        | (U256::from(50u64) << 228)
        | (U256::from(40u64) << 238)
}

/// (`word >> 30`) & 0x3fff == 1234; supply/borrow exchange prices non-zero so
/// `LiquidityTokenState::is_available()` is true.
fn utilization_word_fixture() -> U256 {
    (U256::from(1234u64) << 30)
        | (U256::from(1_000_000_000_000u64) << 91)
        | (U256::from(1_000_000_000_000u64) << 155)
}

/// BigMathMinified-encoded total amounts word: each 64-bit field is
/// `(coefficient << 8) | exponent`, so `(1 << 8)` encodes 1.
fn total_amounts_fixture() -> U256 {
    U256::from(1u64 << 8)
        | (U256::from(2u64 << 8) << 64)
        | (U256::from(3u64 << 8) << 128)
        | (U256::from(4u64 << 8) << 192)
}

fn make_pool_with_reserves(pool: Address) -> PoolWithReserves {
    PoolWithReserves {
        pool,
        token0: FLUID_NATIVE_ETH,
        token1: Address::ZERO,
        fee: U256::from(3000u64),
        centerPrice: U256::from(1_000_000_000_000_000_000_000_000_000u128),
        collateralReserves: CollateralReserves {
            token0RealReserves: U256::from(1_000_000u64),
            token1RealReserves: U256::from(1_000_000u64),
            token0ImaginaryReserves: U256::from(2_000_000u64),
            token1ImaginaryReserves: U256::from(2_000_000u64),
        },
        debtReserves: DebtReserves {
            token0Debt: U256::from(7u64),
            token1Debt: U256::from(8u64),
            token0RealReserves: U256::from(5u64),
            token1RealReserves: U256::from(6u64),
            token0ImaginaryReserves: U256::from(50u64),
            token1ImaginaryReserves: U256::from(60u64),
        },
        limits: DexLimits {
            withdrawableToken0: TokenLimit {
                available: U256::from(101u64),
                expandsTo: U256::from(201u64),
                expandDuration: U256::ZERO,
            },
            withdrawableToken1: TokenLimit {
                available: U256::from(102u64),
                expandsTo: U256::from(202u64),
                expandDuration: U256::ZERO,
            },
            borrowableToken0: TokenLimit {
                available: U256::from(103u64),
                expandsTo: U256::from(203u64),
                expandDuration: U256::ZERO,
            },
            borrowableToken1: TokenLimit {
                available: U256::from(104u64),
                expandsTo: U256::from(204u64),
                expandDuration: U256::ZERO,
            },
        },
    }
}

fn resolver_response() -> String {
    let prs = vec![
        make_pool_with_reserves(POOL),
        make_pool_with_reserves(POOL2),
    ];
    format!("0x{}", alloy::hex::encode(prs.abi_encode()))
}

fn constant_views_data() -> Vec<u8> {
    ConstantViews {
        dexId: U256::from(1u64),
        liquidity: LIQUIDITY,
        factory: Address::ZERO,
        implementations: Implementations {
            shift: Address::ZERO,
            admin: Address::ZERO,
            colOperations: Address::ZERO,
            debtOperations: Address::ZERO,
            perfectOperationsAndSwapOut: Address::ZERO,
        },
        deployerContract: Address::ZERO,
        token0: FLUID_NATIVE_ETH,
        token1: Address::ZERO,
        supplyToken0Slot: Default::default(),
        borrowToken0Slot: Default::default(),
        supplyToken1Slot: Default::default(),
        borrowToken1Slot: Default::default(),
        exchangePriceToken0Slot: alloy::primitives::B256::from(U256::from(123u64)),
        exchangePriceToken1Slot: alloy::primitives::B256::from(U256::from(456u64)),
        oracleMapping: U256::ZERO,
    }
    .abi_encode()
}

struct Counters {
    resolver_calls: AtomicUsize,
    block_calls: AtomicUsize,
    aggregate3_calls: AtomicUsize,
    aggregate3_subcalls: AtomicUsize,
}

fn spawn_fake_rpc(counters: Arc<Counters>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let counters = counters.clone();
            thread::spawn(move || loop {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    let n = match stream.read(&mut tmp) {
                        Ok(0) => return,
                        Ok(n) => n,
                        Err(_) => return,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                let content_length: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut tmp) {
                        Ok(0) => return,
                        Ok(n) => n,
                        Err(_) => return,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = &buf[header_end..header_end + content_length];
                let req: serde_json::Value = match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(_) => return,
                };
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let result: serde_json::Value = if method == "eth_call" {
                    let data_hex = req["params"][0]["data"]
                        .as_str()
                        .or_else(|| req["params"][0]["input"].as_str())
                        .unwrap_or("0x");
                    let data = alloy::hex::decode(&data_hex[2..]).unwrap_or_default();
                    if data.len() >= 4
                        && data[..4] == selector("getPoolsReservesAdjusted(address[])")
                    {
                        counters.resolver_calls.fetch_add(1, Ordering::SeqCst);
                        serde_json::Value::String(resolver_response())
                    } else if let Ok(call) =
                        <ITestInitMulticall3::aggregate3Call as SolCall>::abi_decode(&data)
                    {
                        counters.aggregate3_calls.fetch_add(1, Ordering::SeqCst);
                        counters
                            .aggregate3_subcalls
                            .fetch_add(call.calls.len(), Ordering::SeqCst);
                        let cv = constant_views_data();
                        let results: Vec<ITestInitMulticall3::Result> = call
                            .calls
                            .iter()
                            .map(|call| {
                                let ret = if call.target == LIQUIDITY {
                                    if let Ok(read) =
                                        <FluidLiquidity::readFromStorageCall as SolCall>::abi_decode(
                                            &call.callData,
                                        )
                                    {
                                        if read.slot_
                                            == alloy::primitives::B256::from(U256::from(123u64))
                                            || read.slot_
                                                == alloy::primitives::B256::from(U256::from(456u64))
                                        {
                                            utilization_word_fixture().abi_encode()
                                        } else {
                                            vec![0u8; 32]
                                        }
                                    } else {
                                        vec![0u8; 32]
                                    }
                                } else if call.target == FLUID_LIQUIDITY_RESOLVER {
                                    if let Ok(call) =
                                        <IFluidLiquidityResolver::getTotalAmountsCall as SolCall>::abi_decode(
                                            &call.callData,
                                        )
                                    {
                                        if call.token_ == FLUID_NATIVE_ETH {
                                            total_amounts_fixture().abi_encode()
                                        } else {
                                            vec![0u8; 32]
                                        }
                                    } else {
                                        vec![0u8; 32]
                                    }
                                } else if call.callData.len() >= 4
                                    && call.callData[..4] == selector("constantsView()")
                                {
                                    cv.clone()
                                } else if let Ok(read) =
                                    <FluidDexT1::readFromStorageCall as SolCall>::abi_decode(
                                        &call.callData,
                                    )
                                {
                                    if read.slot_ == alloy::primitives::B256::from(U256::from(1u64))
                                    {
                                        dex_variables2_fixture().abi_encode()
                                    } else {
                                        vec![0u8; 32]
                                    }
                                } else {
                                    vec![0u8; 32]
                                };
                                ITestInitMulticall3::Result {
                                    success: true,
                                    returnData: Bytes::from(ret),
                                }
                            })
                            .collect();
                        serde_json::Value::String(format!(
                            "0x{}",
                            alloy::hex::encode(results.abi_encode())
                        ))
                    } else {
                        serde_json::Value::String(u256_word(U256::ZERO))
                    }
                } else {
                    if method == "eth_getBlockByNumber" {
                        counters.block_calls.fetch_add(1, Ordering::SeqCst);
                    }
                    // Null block -> fetch_block_timestamp falls back to wall clock.
                    serde_json::Value::Null
                };
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                })
                .to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
                if stream.write_all(http.as_bytes()).is_err() {
                    return;
                }
                let _ = stream.flush();
                return;
            });
        }
    });
    port
}

#[test]
fn fluid_init_batch_batches_all_pools_into_aggregate3() {
    let counters = Arc::new(Counters {
        resolver_calls: AtomicUsize::new(0),
        block_calls: AtomicUsize::new(0),
        aggregate3_calls: AtomicUsize::new(0),
        aggregate3_subcalls: AtomicUsize::new(0),
    });
    let port = spawn_fake_rpc(counters.clone());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .enable_io()
        .build()
        .unwrap();

    let synced = rt.block_on(async {
        let provider = ProviderBuilder::new()
            .connect_http(format!("http://127.0.0.1:{port}").parse().unwrap());
        let amms = vec![
            AMM::FluidDexPool(FluidDexPool::new(POOL, FLUID_DEX_RESOLVER)),
            AMM::FluidDexPool(FluidDexPool::new(POOL2, FLUID_DEX_RESOLVER)),
        ];
        FluidDexFactory::sync_all_pools::<Ethereum, _>(
            amms,
            alloy::eips::BlockId::from(12_345u64),
            provider,
        )
        .await
        .unwrap()
    });

    assert_eq!(synced.len(), 2);
    assert_eq!(counters.resolver_calls.load(Ordering::SeqCst), 1);
    // One timestamp read for the whole batch (was one per pool).
    assert_eq!(counters.block_calls.load(Ordering::SeqCst), 1);
    // Round A (slot words + constantsView) and round B (liquidity utilization
    // slots), each covering both pools in a single aggregate3 call.
    assert_eq!(counters.aggregate3_calls.load(Ordering::SeqCst), 2);
    // Round A: 2 pools x (5 storage slots + constantsView) = 12 sub-calls.
    // Round B: 2 pools x (2 liquidity exchange-price slots + 8 Liquidity Layer
    // words: totalAmounts/userSupply/userBorrow/configs2 per token) = 20 sub-calls.
    assert_eq!(counters.aggregate3_subcalls.load(Ordering::SeqCst), 32);

    for amm in &synced {
        let AMM::FluidDexPool(pool) = amm else {
            panic!("expected FluidDexPool");
        };
        assert_eq!(pool.last_synced_block, 12_345);
        assert_eq!(pool.last_synced_block_timestamp, pool.limits_sync_time);
        assert_eq!(pool.token0_real_reserves_1e12, U256::from(1_000_005u64));
        assert_eq!(pool.token1_real_reserves_1e12, U256::from(1_000_006u64));
        assert_eq!(pool.debt0_1e12, U256::from(7u64));
        assert_eq!(pool.debt1_1e12, U256::from(8u64));
        assert_eq!(pool.withdrawable_token0.available, U256::from(101u64));
        assert_eq!(pool.borrowable_token1.expands_to, U256::from(204u64));
        assert_eq!(pool.liquidity_address, LIQUIDITY);
        assert_eq!(pool.fee_1e6, 3000);
        assert_eq!(pool.token_a.decimals, 18);
        assert!(pool.is_smart_collateral_enabled);
        assert!(pool.is_smart_debt_enabled);
        assert!(!pool.is_swap_paused);
        assert_eq!(pool.utilization_limit_token0, U256::from(50u64));
        assert_eq!(pool.utilization_limit_token1, U256::from(40u64));
        assert_eq!(pool.token0_utilization, U256::from(1234u64));
        assert_eq!(pool.token1_utilization, U256::from(1234u64));
        assert!(pool.liquidity_token0.is_available());
        assert_eq!(pool.liquidity_token0.utilization, 1234);
        assert_eq!(pool.liquidity_token0.supply_exchange_price, 1_000_000_000_000);
        assert_eq!(pool.liquidity_token0.borrow_exchange_price, 1_000_000_000_000);
        assert_eq!(pool.liquidity_token0.supply_with_interest, U256::from(1u64));
        assert_eq!(pool.liquidity_token0.supply_interest_free, U256::from(2u64));
        assert_eq!(pool.liquidity_token0.borrow_with_interest, U256::from(3u64));
        assert_eq!(pool.liquidity_token0.borrow_interest_free, U256::from(4u64));
        assert!(pool.liquidity_token1.is_available());
        assert_eq!(pool.liquidity_token1.utilization, 1234);
        assert_eq!(pool.liquidity_token1.supply_with_interest, U256::ZERO);
        assert_eq!(pool.revenue_cut_1e8, U256::from(100_000_000u64));
        let expected = (2_000_060.0_f64) / (2_000_050.0_f64);
        assert!((pool.token_a_price - expected).abs() < 1e-9);
    }
    assert_eq!(counters.aggregate3_calls.load(Ordering::SeqCst), 2);
}
