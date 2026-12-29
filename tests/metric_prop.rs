//! Metric propAMM integration tests.
//!
//! - `event_routing`: StateSpace event wiring (local, no RPC).
//! - `quote_swap`: synthetic pool quote/exact-in/exact-out/state carry-over (local, no RPC).
//! - `reconcile`: chain-state merge and watermark semantics (local, no RPC).
//! - `mainnet_fork`: fixed-block quote parity against MetricOmmSwapQuoter and
//!   chain-only provider/oracle reconcile verification
//!   (requires `ETHEREUM_RPC_URL`/`ETHEREUM_PROVIDER`, otherwise skips).

mod common;

#[path = "metric_prop/event_routing.rs"]
mod event_routing;

#[path = "metric_prop/quote_swap.rs"]
mod quote_swap;

#[path = "metric_prop/reconcile.rs"]
mod reconcile;

#[path = "metric_prop/mainnet_fork.rs"]
mod mainnet_fork;

#[path = "metric_prop/full_matrix.rs"]
mod full_matrix;

#[path = "metric_prop/live_sync.rs"]
mod live_sync;
