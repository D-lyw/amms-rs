//! Fermi 主网/Titan v2 实时对拍共用辅助函数。

use alloy::{
    eips::BlockId,
    network::TransactionBuilder,
    primitives::{map::B256HashMap, Address, Bytes, I256, B256, U256},
    providers::Provider,
    rpc::types::{
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    },
    sol_types::SolCall,
};
use amms::propamms::fermi_prop::{
    fermi_last_trade_slot, fermi_oracle_max_output_slot, FermiPairParams, FermiPropPool,
    types::{IFermiEngine, IFermiERC20},
};
use amms::state_space::titan_stream::TitanVenue;
use eyre::Result;

/// 用来扫描有效报价的候选金额（token raw units）：从 1 到 10^(decimals+6)。
pub fn candidate_amounts(decimals: u8) -> Vec<U256> {
    let max_exp = decimals as usize + 6;
    (0..=max_exp)
        .map(|e| U256::from(10u128).pow(U256::from(e)))
        .collect()
}

/// 组合级候选金额：除 10 的幂外，额外按该方向可用的上限（IL 上限 / vault /
/// c1 输出上限）取分数，避免 vault 接近 maxOutput 时只找到很少的金额。
fn combo_candidates(
    pool: &FermiPropPool,
    token_in: Address,
    token_out: Address,
    decimals: u8,
    exact_out: bool,
) -> Vec<U256> {
    let mut candidates = candidate_amounts(decimals);

    let mut upper = U256::ZERO;
    if exact_out {
        let (vault_out, token_out_is_a) = if token_out == pool.token_a {
            (
                pool.vault_balances
                    .get(&pool.token_a)
                    .copied()
                    .unwrap_or_default(),
                true,
            )
        } else {
            (
                pool.vault_balances
                    .get(&pool.token_b)
                    .copied()
                    .unwrap_or_default(),
                false,
            )
        };
        if let Some(last) = pool.pair_params.c1.last() {
            let d = U256::from(pool.pair_params.c);
            let one_e18 = U256::from(1_000_000_000_000_000_000u128);
            let c1_max_quote = d
                .checked_mul(U256::from(last.x as u128))
                .map(|v| v / one_e18)
                .unwrap_or_default();
            let c1_max_out = if token_out_is_a {
                let lane = U256::from(pool.lane.fair_price_e8);
                let dec_diff = pool.decimals_a.saturating_sub(pool.decimals_b) as u32;
                let scale = U256::from(10u128).pow(U256::from(8 + dec_diff));
                if lane.is_zero() {
                    U256::ZERO
                } else {
                    c1_max_quote.checked_mul(scale).map(|v| v / lane).unwrap_or_default()
                }
            } else {
                c1_max_quote
            };
            upper = vault_out.min(c1_max_out);

            // 同时受输入侧 IL 上限约束：maxOutput[tokenIn]-vault[tokenIn]。
            // 用 lane 近似把输入上限折算成输出上限；actual price 由本地 quote 过滤。
            let (vault_in, max_in) = if token_in == pool.token_a {
                (
                    pool.vault_balances
                        .get(&pool.token_a)
                        .copied()
                        .unwrap_or_default(),
                    pool.max_output,
                )
            } else {
                (
                    pool.vault_balances
                        .get(&pool.token_b)
                        .copied()
                        .unwrap_or_default(),
                    pool.max_output_b,
                )
            };
            if !max_in.is_zero() && max_in > vault_in {
                let lane = U256::from(pool.lane.fair_price_e8);
                let dec_diff = pool.decimals_a.saturating_sub(pool.decimals_b) as u32;
                let scale = U256::from(10u128).pow(U256::from(8 + dec_diff));
                let forward = token_in == pool.token_a;
                let input_upper = max_in - vault_in;
                let target_upper = if forward {
                    if scale.is_zero() {
                        U256::ZERO
                    } else {
                        input_upper.checked_mul(lane).map(|v| v / scale).unwrap_or_default()
                    }
                } else if lane.is_zero() {
                    U256::ZERO
                } else {
                    input_upper.checked_mul(scale).map(|v| v / lane).unwrap_or_default()
                };
                if !target_upper.is_zero() {
                    upper = if upper.is_zero() {
                        target_upper
                    } else {
                        upper.min(target_upper)
                    };
                }
            }
        }
    } else {
        let (vault_in, max_in) = if token_in == pool.token_a {
            (
                pool.vault_balances
                    .get(&pool.token_a)
                    .copied()
                    .unwrap_or_default(),
                pool.max_output,
            )
        } else {
            (
                pool.vault_balances
                    .get(&pool.token_b)
                    .copied()
                    .unwrap_or_default(),
                pool.max_output_b,
            )
        };
        if !max_in.is_zero() && max_in > vault_in {
            upper = max_in - vault_in;
        }
    }

    if !upper.is_zero() {
        // 上限本身、上限的 1/10..9/10 以及几个更细的分数。
        candidates.push(upper);
        for i in 1..=9u32 {
            candidates.push(upper * U256::from(i) / U256::from(10u32));
        }
        for d in [2u32, 4, 5, 20, 50, 100] {
            candidates.push(upper / U256::from(d));
        }
    }
    candidates.sort();
    candidates.dedup();
    candidates
}

/// 把 Titan v2 venue 的账户 stateOverride 转成 alloy 的 eth_call stateOverride。
pub fn state_override_from_titan_venue(venue: &TitanVenue) -> StateOverride {
    let mut overrides = StateOverride::default();
    for (address, account) in &venue.accounts {
        let state = if account.state.is_empty() {
            None
        } else {
            let mut map = B256HashMap::default();
            for (slot, value) in &account.state {
                map.insert(*slot, B256::from(value.to_be_bytes::<32>()));
            }
            Some(map)
        };
        let state_diff = if account.state_diff.is_empty() {
            None
        } else {
            let mut map = B256HashMap::default();
            for (slot, value) in &account.state_diff {
                map.insert(*slot, B256::from(value.to_be_bytes::<32>()));
            }
            Some(map)
        };
        let code = account.code.as_ref().and_then(|raw| {
            alloy::hex::decode(raw.trim_start_matches("0x"))
                .ok()
                .map(Bytes::from)
        });
        overrides.insert(
            *address,
            AccountOverride {
                balance: account.balance,
                nonce: account.nonce,
                code,
                state,
                state_diff,
                ..Default::default()
            },
        );
    }
    overrides
}

/// 调用 Oracle `quote(tokenIn, tokenOut, amountSpecified, sender)` 并返回
/// `(amountIn, amountOut)`；`overrides` 用于传入 Titan lane / meta 等 stateOverride。
pub async fn chain_quote<P: Provider + Clone>(
    provider: &P,
    oracle: Address,
    token_in: Address,
    token_out: Address,
    amount_specified: I256,
    block: BlockId,
    overrides: StateOverride,
) -> Result<(U256, U256)> {
    let call = IFermiEngine::quoteCall {
        tokenIn: token_in,
        tokenOut: token_out,
        amountSpecified: amount_specified,
        sender: token_in,
    };
    let tx = TransactionRequest::default()
        .with_to(oracle)
        .with_input(Bytes::from(call.abi_encode()));
    let out = provider
        .call(tx)
        .overrides(overrides)
        .block(block)
        .await?;
    let decoded = <IFermiEngine::quoteCall as SolCall>::abi_decode_returns(&out)?;
    Ok((decoded.amountIn, decoded.amountOut))
}

/// 读取链上 meta 槽并把 `update_block`（低 64 位）固定到测试块，供固定区块
/// 的 exact-in/exact-out 数学对拍使用（隔离 SP 新鲜度，不掩盖其他状态）。
pub async fn fresh_meta_override<P: Provider + Clone>(
    provider: &P,
    oracle: Address,
    meta_slot: B256,
    block_id: BlockId,
    block: u64,
) -> Result<StateOverride> {
    let meta = provider
        .get_storage_at(oracle, U256::from_be_bytes(meta_slot.0))
        .block_id(block_id)
        .await?;
    let fixed = (meta & !U256::from(u64::MAX)) | U256::from(block);
    let mut state_diff = B256HashMap::default();
    state_diff.insert(meta_slot, B256::from(fixed.to_be_bytes::<32>()));
    let mut overrides = StateOverride::default();
    overrides.insert(
        oracle,
        AccountOverride {
            state_diff: Some(state_diff),
            ..Default::default()
        },
    );
    Ok(overrides)
}

/// 刷新 quote 依赖的链上状态（pair_params/maxOutput/vault/last-trade），但保留
/// 当前 lane（live 场景下 lane 来自 Titan 订阅流）。用于让实时 lane 的 quote
/// 对拍只比较 lane/quote 逻辑，而不受未订阅链上 event 的 vault 账本漂移影响。
pub async fn refresh_chain_quote_state<P: Provider + Clone>(
    provider: &P,
    pool: &mut FermiPropPool,
    block_id: BlockId,
    block: u64,
) -> Result<()> {
    let oracle = IFermiEngine::new(pool.oracle_address, provider.clone());
    let params = oracle
        .getPairParams(pool.token_a, pool.token_b)
        .block(block_id)
        .call()
        .await?;
    pool.pair_params = FermiPairParams::from_sol(params);

    let max_a_slot = U256::from_be_bytes(fermi_oracle_max_output_slot(pool.token_a).0);
    pool.max_output = provider
        .get_storage_at(pool.oracle_address, max_a_slot)
        .block_id(block_id)
        .await?;
    let max_b_slot = U256::from_be_bytes(fermi_oracle_max_output_slot(pool.token_b).0);
    pool.max_output_b = provider
        .get_storage_at(pool.oracle_address, max_b_slot)
        .block_id(block_id)
        .await?;

    let erc20_a = IFermiERC20::new(pool.token_a, provider.clone());
    let balance_a = erc20_a
        .balanceOf(pool.vault_address)
        .block(block_id)
        .call()
        .await?;
    pool.vault_balances.insert(pool.token_a, balance_a);
    let erc20_b = IFermiERC20::new(pool.token_b, provider.clone());
    let balance_b = erc20_b
        .balanceOf(pool.vault_address)
        .block(block_id)
        .call()
        .await?;
    pool.vault_balances.insert(pool.token_b, balance_b);

    let lt0_slot = U256::from_be_bytes(fermi_last_trade_slot(pool.token_a, pool.token_b, 0).0);
    pool.last_trade_word = provider
        .get_storage_at(pool.oracle_address, lt0_slot)
        .block_id(block_id)
        .await?;
    let lt1_slot = U256::from_be_bytes(fermi_last_trade_slot(pool.token_a, pool.token_b, 1).0);
    pool.last_trade_rev_word = provider
        .get_storage_at(pool.oracle_address, lt1_slot)
        .block_id(block_id)
        .await?;
    pool.last_synced_block = block;
    Ok(())
}

/// 对单个 pool 做正向/反向 × exact-in/exact-out 的多金额链上对拍。
/// 每个组合最多取 `per_combo` 个本地可报价金额，与同一 overrides 下的链上
/// `quote` 逐位比较；返回成功比较次数和失败详情。
pub async fn compare_pool_quotes<P: Provider + Clone>(
    provider: &P,
    pool: &FermiPropPool,
    block_id: BlockId,
    overrides: &StateOverride,
    per_combo: usize,
) -> Result<(usize, Vec<String>)> {
    let combos = [
        (pool.token_a, pool.token_b, pool.decimals_a, false, "fwd-in"),
        (pool.token_b, pool.token_a, pool.decimals_b, false, "rev-in"),
        (pool.token_a, pool.token_b, pool.decimals_b, true, "fwd-out"),
        (pool.token_b, pool.token_a, pool.decimals_a, true, "rev-out"),
    ];
    let mut checked = 0usize;
    let mut failures = Vec::new();

    for (token_in, token_out, decimals, exact_out, label) in combos {
        let mut matched = 0usize;
        for amount in combo_candidates(pool, token_in, token_out, decimals, exact_out) {
            let amount_i128 = amount.to::<i128>();
            if exact_out {
                let signed = I256::try_from(-amount_i128)?;
                let Some(local) = pool.engine_quote_signed(token_in, token_out, signed) else {
                    continue;
                };
                match chain_quote(
                    provider,
                    pool.oracle_address,
                    token_in,
                    token_out,
                    signed,
                    block_id,
                    overrides.clone(),
                )
                .await
                {
                    Ok(chain) if chain == local => {
                        matched += 1;
                        checked += 1;
                    }
                    Ok(chain) => failures.push(format!(
                        "{} {} pair={} amount={} local={:?} chain={:?}",
                        label,
                        "exact-out",
                        pool.virtual_address,
                        amount,
                        local,
                        chain
                    )),
                    Err(e) => failures.push(format!(
                        "{} exact-out pair={} amount={} chain error: {e}",
                        label, pool.virtual_address, amount
                    )),
                }
            } else {
                let signed = I256::try_from(amount_i128)?;
                let Some(local_out) = pool.engine_quote(token_in, token_out, amount) else {
                    continue;
                };
                match chain_quote(
                    provider,
                    pool.oracle_address,
                    token_in,
                    token_out,
                    signed,
                    block_id,
                    overrides.clone(),
                )
                .await
                {
                    Ok((chain_in, chain_out))
                        if chain_in == amount && chain_out == local_out =>
                    {
                        matched += 1;
                        checked += 1;
                    }
                    Ok(chain) => failures.push(format!(
                        "{} {} pair={} amount={} local_out={} chain={:?}",
                        label,
                        "exact-in",
                        pool.virtual_address,
                        amount,
                        local_out,
                        chain
                    )),
                    Err(e) => failures.push(format!(
                        "{} exact-in pair={} amount={} chain error: {e}",
                        label, pool.virtual_address, amount
                    )),
                }
            }
            if matched >= per_combo {
                break;
            }
        }
        if matched < per_combo {
            failures.push(format!(
                "{} pair={} only {matched} valid quotes (wanted {per_combo})",
                label, pool.virtual_address
            ));
        }
    }
    Ok((checked, failures))
}
