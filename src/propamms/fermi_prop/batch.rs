//! Fermi 批量初始化（Titan v2 当前部署）。
//!
//! 初始化数据分两类读取，避免逐池、逐字段 RPC：
//! - 公开 getter：`GetFermiPropStateBatchRequest` 一次 `eth_call` 读取 Router/Oracle/vault、
//!   PairParams、active、token decimals 与 vault 余额；
//! - 无公开 getter 的 lane / maxOutput / last-trade 槽：走共享
//!   [`crate::core::evm_storage`] bulk-SLOAD，一次 `eth_call` 读回所有槽。

use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    sol_types::SolValue,
};
use tracing::warn;

use crate::core::{error::AMMError, evm_storage::storage_slots_at_chunked};
use crate::dispatch::amm::AMM;

use super::{
    types::{
        fermi_last_trade_slot, fermi_oracle_lane_base_slot, fermi_oracle_max_output_slot,
        fermi_oracle_meta_slot, fermi_oracle_price_slot, fermi_virtual_address,
        FermiBatchCurveSegment, FermiBatchPairParams, FermiBatchSnapshot,
        GetFermiPropStateBatchRequest, IFermiERC20, IFermiEngine,
    },
    FermiCurveSegment, FermiLane, FermiPairParams, FermiPropPool,
};

struct RawPoolState {
    flag: u8,
    price: U256,
    meta: U256,
    max_output: U256,
    max_output_b: U256,
    last_trade_word: U256,
    last_trade_rev_word: U256,
}

fn convert_segment(seg: &FermiBatchCurveSegment) -> FermiCurveSegment {
    FermiCurveSegment {
        x: seg.y,
        y: seg.x,
        a: seg.a,
        b: seg.b,
        c: seg.c,
        d: seg.d,
    }
}

fn convert_params(params: &FermiBatchPairParams) -> FermiPairParams {
    FermiPairParams {
        a: params.a,
        b: params.b,
        c: params.c,
        d: params.d,
        e: params.e,
        f: params.f,
        g: params.g,
        h: params.h,
        c1: params.c1.iter().map(convert_segment).collect(),
        c2: params.c2.iter().map(convert_segment).collect(),
    }
}

fn convert_engine_segment(seg: &IFermiEngine::CurveSegment) -> FermiCurveSegment {
    FermiCurveSegment {
        x: seg.y,
        y: seg.x,
        a: seg.a,
        b: seg.b,
        c: seg.c,
        d: seg.d,
    }
}

fn convert_engine_params(params: &IFermiEngine::PairParams) -> FermiPairParams {
    FermiPairParams {
        a: params.a,
        b: params.b,
        c: params.c,
        d: params.d,
        e: params.e,
        f: params.f,
        g: params.g,
        h: params.h,
        c1: params.c1.iter().map(convert_engine_segment).collect(),
        c2: params.c2.iter().map(convert_engine_segment).collect(),
    }
}

/// Fields fetched by the periodic reconcile path: Oracle pair params,
/// maxOutput and the two vault balances. Lane/last-trade/decimals/active are
/// deliberately not read here.
pub struct FermiReconcileSnapshot {
    pub pair_params: FermiPairParams,
    pub max_output: U256,
    pub max_output_b: U256,
    pub vault_balance_a: U256,
    pub vault_balance_b: U256,
}

pub async fn fetch_reconcile_snapshot<N, P>(
    pool: &FermiPropPool,
    block: BlockId,
    provider: &P,
) -> Result<FermiReconcileSnapshot, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let engine = IFermiEngine::new(pool.oracle_address, provider.clone());
    let params = engine
        .getPairParams(pool.token_a, pool.token_b)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("fermi: getPairParams failed: {e}")))?;
    let slots = [
        fermi_oracle_max_output_slot(pool.token_a),
        fermi_oracle_max_output_slot(pool.token_b),
    ];
    let values =
        storage_slots_at_chunked::<N, P>(provider, pool.oracle_address, &slots, block).await?;
    if values.len() != 2 {
        return Err(AMMError::Msg(format!(
            "fermi: maxOutput returned {} values, expected 2",
            values.len()
        )));
    }
    let t0 = IFermiERC20::new(pool.token_a, provider.clone());
    let t1 = IFermiERC20::new(pool.token_b, provider.clone());
    let vault_balance_a = t0
        .balanceOf(pool.vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("fermi: vault balance a failed: {e}")))?;
    let vault_balance_b = t1
        .balanceOf(pool.vault_address)
        .block(block)
        .call()
        .await
        .map_err(|e| AMMError::Msg(format!("fermi: vault balance b failed: {e}")))?;
    Ok(FermiReconcileSnapshot {
        pair_params: convert_engine_params(&params),
        max_output: values[0],
        max_output_b: values[1],
        vault_balance_a,
        vault_balance_b,
    })
}

async fn raw_states<N, P>(
    provider: &P,
    oracle: Address,
    pairs: &[(Address, Address)],
    block: BlockId,
) -> Result<Vec<RawPoolState>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    // 每个 pair 7 个槽：lane flag / price / meta、maxOutput(a/b)、lastTrade(0/1)。
    let mut slots = Vec::with_capacity(pairs.len() * 7);
    for &(base, quote) in pairs {
        slots.push(B256::from(fermi_oracle_lane_base_slot(base, quote)));
        slots.push(fermi_oracle_price_slot(base, quote));
        slots.push(fermi_oracle_meta_slot(base, quote));
        slots.push(fermi_oracle_max_output_slot(base));
        slots.push(fermi_oracle_max_output_slot(quote));
        slots.push(fermi_last_trade_slot(base, quote, 0));
        slots.push(fermi_last_trade_slot(base, quote, 1));
    }
    let values = storage_slots_at_chunked::<N, P>(provider, oracle, &slots, block).await?;
    if values.len() != slots.len() {
        return Err(AMMError::Msg(format!(
            "fermi: bulk-SLOAD returned {} values, expected {}",
            values.len(),
            slots.len()
        )));
    }

    let mut out = Vec::with_capacity(pairs.len());
    for chunk in values.chunks_exact(7) {
        out.push(RawPoolState {
            flag: (chunk[0] & U256::from(0xff)).to::<u8>(),
            price: chunk[1],
            meta: chunk[2],
            max_output: chunk[3],
            max_output_b: chunk[4],
            last_trade_word: chunk[5],
            last_trade_rev_word: chunk[6],
        });
    }
    Ok(out)
}

async fn fetch<N, P>(
    provider: &P,
    router: Address,
    pairs: &[(Address, Address)],
    block: BlockId,
) -> Result<(FermiBatchSnapshot, Vec<RawPoolState>), AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let bases = pairs.iter().map(|(base, _)| *base).collect::<Vec<_>>();
    let quotes = pairs.iter().map(|(_, quote)| *quote).collect::<Vec<_>>();
    let return_data =
        GetFermiPropStateBatchRequest::deploy_builder(provider.clone(), router, bases, quotes)
            .call_raw()
            .block(block)
            .await
            .map_err(|e| AMMError::Msg(format!("fermi: batch init eth_call failed: {e}")))?;
    let snapshot = <FermiBatchSnapshot as SolValue>::abi_decode(&return_data)
        .map_err(|e| AMMError::Msg(format!("fermi: decode batch snapshot failed: {e}")))?;

    let arrays = [
        snapshot.params.len(),
        snapshot.active.len(),
        snapshot.decimals_a.len(),
        snapshot.decimals_b.len(),
        snapshot.vault_balances_a.len(),
        snapshot.vault_balances_b.len(),
    ];
    if arrays.iter().any(|len| *len != pairs.len()) {
        return Err(AMMError::Msg(format!(
            "fermi: batch snapshot length mismatch: pairs={}, arrays={arrays:?}",
            pairs.len()
        )));
    }

    let raw = raw_states::<N, P>(provider, snapshot.oracle, pairs, block).await?;
    Ok((snapshot, raw))
}

fn apply(
    pool: &mut FermiPropPool,
    snapshot: &FermiBatchSnapshot,
    index: usize,
    raw: &RawPoolState,
    block: BlockId,
) {
    pool.oracle_address = snapshot.oracle;
    pool.vault_address = snapshot.vault;
    pool.virtual_address = fermi_virtual_address(snapshot.oracle, pool.token_a, pool.token_b);
    pool.pair_params = convert_params(&snapshot.params[index]);
    pool.active = snapshot.active[index];
    pool.decimals_a = snapshot.decimals_a[index];
    pool.decimals_b = snapshot.decimals_b[index];
    pool.vault_balances
        .insert(pool.token_a, snapshot.vault_balances_a[index]);
    pool.vault_balances
        .insert(pool.token_b, snapshot.vault_balances_b[index]);
    if let BlockId::Number(BlockNumberOrTag::Number(n)) = block {
        pool.metadata_snapshot_block = pool.metadata_snapshot_block.max(n);
        pool.vault_ledger.anchor(
            n,
            snapshot.vault_balances_a[index],
            snapshot.vault_balances_b[index],
        );
        pool.vault_snapshot_block = n;
    }
    pool.max_output = raw.max_output;
    pool.max_output_b = raw.max_output_b;
    pool.last_trade_word = raw.last_trade_word;
    pool.last_trade_rev_word = raw.last_trade_rev_word;
    if let Some(lane) = FermiLane::from_v2_slots(raw.price, Some(raw.meta), raw.flag) {
        pool.lane = lane;
    }
    if let BlockId::Number(BlockNumberOrTag::Number(n)) = block {
        pool.last_synced_block = n;
    }
}

pub(crate) async fn init_one<N, P>(
    pool: FermiPropPool,
    block: BlockId,
    provider: P,
) -> Result<FermiPropPool, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let pair = (pool.token_a, pool.token_b);
    let (snapshot, raw) = fetch::<N, P>(&provider, pool.router_address, &[pair], block).await?;
    let mut pool = pool;
    apply(&mut pool, &snapshot, 0, &raw[0], block);
    Ok(pool)
}

pub(crate) async fn init_batch<N, P>(
    amms: Vec<AMM>,
    block: BlockId,
    provider: P,
) -> Result<Vec<AMM>, AMMError>
where
    N: Network,
    P: Provider<N> + Clone,
{
    let mut groups: Vec<(Address, Vec<AMM>)> = Vec::new();
    for amm in amms {
        let router = match &amm {
            AMM::FermiPropPool(pool) => pool.router_address,
            _ => {
                warn!(target: "amms::fermi_prop", "fermi: init_batch received non-Fermi AMM");
                continue;
            }
        };
        if let Some(group) = groups
            .iter_mut()
            .find(|(candidate, _)| *candidate == router)
        {
            group.1.push(amm);
        } else {
            groups.push((router, vec![amm]));
        }
    }

    let mut initialized = Vec::with_capacity(groups.iter().map(|(_, group)| group.len()).sum());
    let mut last_error: Option<AMMError> = None;
    for (router, group) in groups {
        let pairs = group
            .iter()
            .filter_map(|amm| match amm {
                AMM::FermiPropPool(pool) => Some((pool.token_a, pool.token_b)),
                _ => None,
            })
            .collect::<Vec<_>>();
        match fetch::<N, P>(&provider, router, &pairs, block).await {
            Ok((snapshot, raw)) => {
                for (index, amm) in group.into_iter().enumerate() {
                    if let AMM::FermiPropPool(mut pool) = amm {
                        apply(&mut pool, &snapshot, index, &raw[index], block);
                        initialized.push(AMM::FermiPropPool(pool));
                    }
                }
            }
            Err(group_err) => {
                warn!(
                    target: "amms::fermi_prop",
                    router = %router,
                    error = %group_err,
                    "fermi: grouped batch fetch failed; retrying pairs individually"
                );
                // One bad pair must not drop the other pairs behind the same
                // router. Fall back to per-pair fetch/apply for this group.
                for amm in group {
                    let AMM::FermiPropPool(mut pool) = amm else {
                        continue;
                    };
                    let pool_address = pool.virtual_address;
                    let pair = (pool.token_a, pool.token_b);
                    match fetch::<N, P>(&provider, router, &[pair], block).await {
                        Ok((snapshot, raw)) if !raw.is_empty() => {
                            apply(&mut pool, &snapshot, 0, &raw[0], block);
                            initialized.push(AMM::FermiPropPool(pool));
                        }
                        Ok(_) => {
                            last_error = Some(AMMError::Msg(format!(
                                "fermi: single-pair fetch returned no raw state for {pool_address}"
                            )));
                        }
                        Err(e) => {
                            warn!(
                                target: "amms::fermi_prop",
                                pool = %pool_address,
                                error = %e,
                                "fermi: single-pair init failed; skipping pair"
                            );
                            last_error = Some(e);
                        }
                    }
                }
            }
        }
    }
    if initialized.is_empty() {
        if let Some(e) = last_error {
            return Err(e);
        }
    }
    Ok(initialized)
}
