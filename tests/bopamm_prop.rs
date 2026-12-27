//! BopAmm propAMM integration tests.
//!
//! - `mainnet_fork`: fixed-block stateOverride quote + real swap path
//!   (run with `BOPAMM_FORK_RPC_URL` / `ETHEREUM_PROVIDER`).
//! - `live_sync`: long-running Titan v2 WS drift verification
//!   (`BOPAMM_LIVE_VERIFY_SECS=300 ... -- --ignored`).

#[path = "bopamm_prop/mainnet_fork.rs"]
mod mainnet_fork;

#[path = "bopamm_prop/live_sync.rs"]
mod live_sync;
