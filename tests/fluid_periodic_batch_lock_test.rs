//! Deterministic regression test for the Fluid DEX periodic sync:
//! the state write lock must not be held while the batch RPCs are in flight,
//! and all per-pool storage words must be fetched in one Multicall3 call.

use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use alloy::{
    primitives::{address, keccak256, Address, Bytes, U256},
    providers::ProviderBuilder,
    sol_types::{SolCall, SolValue},
};
use amms::dispatch::amm::AMM;
use amms::amms::fluid_dex::{
        CollateralReserves, DebtReserves, DexLimits, FluidDexPool, PoolWithReserves, TokenLimit,
        FLUID_DEX_RESOLVER,
    };
use amms::state_space::{sync_services::start_fluid_dex_limits_sync_task, StateSpace};
use tokio::sync::RwLock;

const POOL: Address = address!("00000000000000000000000000000000000000aa");
const RPC_DELAY: Duration = Duration::from_millis(400);

alloy::sol! {
    interface ITestMulticall3 {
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

fn resolver_response() -> String {
    let pr = PoolWithReserves {
        pool: POOL,
        token0: Address::ZERO,
        token1: Address::ZERO,
        fee: U256::from(3000u64),
        centerPrice: U256::from(1_000_000_000_000_000_000_000_000_000u128),
        collateralReserves: CollateralReserves {
            token0RealReserves: U256::from(1_000_000u64),
            token1RealReserves: U256::from(1_000_000u64),
            token0ImaginaryReserves: U256::from(1_000_000u64),
            token1ImaginaryReserves: U256::from(1_000_000u64),
        },
        debtReserves: DebtReserves {
            token0Debt: U256::ZERO,
            token1Debt: U256::ZERO,
            token0RealReserves: U256::ZERO,
            token1RealReserves: U256::ZERO,
            token0ImaginaryReserves: U256::ZERO,
            token1ImaginaryReserves: U256::ZERO,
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
    };
    format!("0x{}", alloy::hex::encode(vec![pr].abi_encode()))
}

/// Records a request as soon as its full HTTP body is received, then sleeps
/// `delay` before responding.
struct Counters {
    resolver_calls: AtomicUsize,
    aggregate3_calls: AtomicUsize,
    aggregate3_subcalls: AtomicUsize,
    aggregate3_started: AtomicUsize,
}

fn spawn_fake_rpc(delay: Duration, counters: Arc<Counters>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let counters = counters.clone();
            thread::spawn(move || {
                loop {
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
                    let mut sleep_ms = 0u64;
                    let result = if method == "eth_call" {
                        let data_hex = req["params"][0]["data"]
                            .as_str()
                            .or_else(|| req["params"][0]["input"].as_str())
                            .unwrap_or("0x");
                        let data = alloy::hex::decode(&data_hex[2..]).unwrap_or_default();
                        if data.len() >= 4
                            && data[..4] == selector("getPoolsReservesAdjusted(address[])")
                        {
                            counters.resolver_calls.fetch_add(1, Ordering::SeqCst);
                            resolver_response()
                        } else if let Ok(call) =
                            <ITestMulticall3::aggregate3Call as SolCall>::abi_decode(&data)
                        {
                            counters.aggregate3_calls.fetch_add(1, Ordering::SeqCst);
                            counters
                                .aggregate3_subcalls
                                .fetch_add(call.calls.len(), Ordering::SeqCst);
                            counters.aggregate3_started.fetch_add(1, Ordering::SeqCst);
                            sleep_ms = delay.as_millis() as u64;
                            // Every sub-call succeeds and returns a zero word.
                            let results: Vec<ITestMulticall3::Result> = call
                                .calls
                                .iter()
                                .map(|_| ITestMulticall3::Result {
                                    success: true,
                                    returnData: Bytes::from(vec![0u8; 32]),
                                })
                                .collect();
                            format!("0x{}", alloy::hex::encode(results.abi_encode()))
                        } else {
                            u256_word(U256::ZERO)
                        }
                    } else {
                        "0x0".to_string()
                    };
                    if sleep_ms > 0 {
                        thread::sleep(Duration::from_millis(sleep_ms));
                    }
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
                }
            });
        }
    });
    port
}

#[test]
fn fluid_periodic_sync_batches_rpc_and_does_not_hold_write_lock() {
    let counters = Arc::new(Counters {
        resolver_calls: AtomicUsize::new(0),
        aggregate3_calls: AtomicUsize::new(0),
        aggregate3_subcalls: AtomicUsize::new(0),
        aggregate3_started: AtomicUsize::new(0),
    });
    let port = spawn_fake_rpc(RPC_DELAY, counters.clone());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .enable_io()
        .build()
        .unwrap();

    rt.block_on(async {
        let provider = ProviderBuilder::new()
            .connect_http(format!("http://127.0.0.1:{port}").parse().unwrap());
        let state = Arc::new(RwLock::new(StateSpace::default()));
        state
            .write()
            .await
            .insert_amm(AMM::FluidDexPool(FluidDexPool::new(
                POOL,
                FLUID_DEX_RESOLVER,
            )));

        let handle = tokio::spawn(start_fluid_dex_limits_sync_task(
            state.clone(),
            provider,
            Duration::from_secs(2),
        ));

        // Wait until the batched aggregate3 call is in flight.
        let deadline = Instant::now() + Duration::from_secs(20);
        while counters.aggregate3_started.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "fluid task never reached the batch RPC"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // The old implementation held the write lock across the per-pool RPC
        // loop; a reader would have waited for the remaining RPCs.
        let start = Instant::now();
        let guard = state.read().await;
        let read_latency = start.elapsed();
        drop(guard);
        eprintln!("state.read() during in-flight batch RPC: {read_latency:?}");
        assert!(
            read_latency < Duration::from_millis(150),
            "state.read() blocked for {read_latency:?} by fluid sync"
        );

        // The in-flight batch RPC has all five storage reads of this pool.
        assert_eq!(counters.aggregate3_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.aggregate3_subcalls.load(Ordering::SeqCst), 5);
        assert_eq!(counters.resolver_calls.load(Ordering::SeqCst), 1);

        // Wait for the short write-lock commit and verify the snapshot landed.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let updated = {
                let g = state.read().await;
                match g.state.get(&POOL).map(|a| a.as_ref()) {
                    Some(AMM::FluidDexPool(pool)) => {
                        pool.withdrawable_token0.available == U256::from(101u64)
                    }
                    _ => false,
                }
            };
            if updated {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "periodic snapshot was not committed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        handle.abort();
    });
}
