//! MetaDEX03 Slipstream V3 pools (Uniswap V3-style CL, new hook fee model).
//!
//! This is a hybrid implementation: new-generation state and fee logic here,
//! with the battle-tested V3 swap math delegated to the existing
//! `AerodromeSlipstreamPool` (old trait methods keep their behavior; explicit
//! fee-parameter entry points were added for on-demand quotes). This module keeps
//! the new-generation state that actually changes swap results:
//! - slot0/tick/liquidity/tick bitmap/tick liquidity-net
//! - the pluggable dynamic swap-fee hook configuration
//! - oracle observations used for the dynamic fee TWAP
//!
//! Dynamic fee simulation follows the agreed **next-block first-swap** model:
//! `blockFee` (same-block fee locking), caller discounts and per-transaction MEV
//! tax are not applied to the default quote.
//!
//! **Time-dependent fee:** the dynamic component is a TWAP over `secondsAgo`, so
//! the canonical first-swap fee can change as `block.timestamp` advances even
//! when no pool event is emitted. `StateSpace` pushes the latest chain-head
//! timestamp into each pool; `simulate_swap` computes the fee on demand from that
//! timestamp and local observations, with no per-block TWAP work. The event
//! cache remains as a fallback outside StateSpace.

pub mod pool;

pub use pool::{
    IMetadexSlipstreamV3FactoryEvents, IMetadexSlipstreamV3HookEvents,
    IMetadexSlipstreamV3PoolEvents, MetadexSlipstreamV3Pool, MetadexSlipstreamV3PoolData,
    MetadexSlipstreamV3ProbeSnapshot,
};
