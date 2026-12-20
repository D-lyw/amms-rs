//! MetaDEX03 Basic Pools (Stable / Volatile).
//!
//! New-generation Aerodrome (Aero) V2-curve pools deployed by the pair of
//! `StablePoolFactory` / `VolatilePoolFactory` contracts.
//!
//! Only the state needed for local swap simulation is maintained here:
//! reserves, per-pool base fee (bps), factory/global fee-module configuration and
//! the pool pause flag. MEV-tax module parameters are retained for optional
//! transaction-context simulation.
//!
//! Discovery (`discover`) is intentionally not implemented; consumers provide the
//! pool addresses in bulk and let `Variant::init_batch` fetch their state.

pub mod pool;

pub use pool::{
    ICustomFeeModule, IMetadexBasicFactory, IMetadexBasicFeeModule, IMetadexBasicMevTaxModule,
    IMetadexBasicPool, MetadexBasicPool, PriorityFeeMevTaxConfig,
};
