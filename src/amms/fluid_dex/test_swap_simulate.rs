use super::{price_diff_check, unscale_from_1e12, FluidDexPool, FLUID_DEX_RESOLVER};
use crate::amms::amm::AutomatedMarketMaker;
use alloy::{
    eips::BlockId,
    primitives::{address, Address, U256},
    providers::{Provider, ProviderBuilder},
};
use eyre::Result;

const OSETH_ETH_POOL: Address = address!("c0652bddcff7739dadf0c9567584b35ca63eb8e1");
const OSETH_TOKEN: Address = address!("f1c9acdc66974dfb6decb12aa385b9cd01190e38");
const ETH_ADDRESS: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

/// Pick a probe amount for a live pool: a small fraction of the output side's
/// real reserves, expressed in input-token wei (this file's tokens are all
/// 18-decimal, near-1:1 assets).
///
/// Live pools change depth over time: a hardcoded trade size that was a
/// "normal swap" when the test was written eventually exceeds the real
/// reserves or `DexT1__SwapInLimitingAmounts` (50% of the input-side imaginary
/// reserves), at which point the model *correctly* returns
/// `Err(ArithmeticError)` (mirroring the on-chain revert). Self-sizing keeps
/// these integration tests about the model, not about the pool snapshot on the
/// day they were added. A defensive halving loop covers price/guard drift.
fn executable_probe(pool: &FluidDexPool, token_in: Address, token_out: Address) -> U256 {
    let (out_real_1e12, out_decimals) = if pool.token_a.address == token_out {
        (pool.token0_real_reserves_1e12, pool.token_a.decimals)
    } else {
        (pool.token1_real_reserves_1e12, pool.token_b.decimals)
    };
    let mut probe = unscale_from_1e12(out_real_1e12 / U256::from(20u64), out_decimals);
    for _ in 0..12 {
        if probe.is_zero() {
            break;
        }
        if matches!(pool.simulate_swap(token_in, token_out, probe), Ok(out) if !out.is_zero()) {
            return probe;
        }
        probe /= U256::from(2u64);
    }
    panic!(
        "no executable probe amount for {token_in:?} -> {token_out:?} (real reserves {}/{} in 1e12 units)",
        pool.token0_real_reserves_1e12, pool.token1_real_reserves_1e12
    );
}

#[tokio::test]
async fn test_fluid_dex_oseth_eth_swap_simulate() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);

    let current_block = provider.get_block_number().await?;
    println!("Current block: {}", current_block);

    let block_id = BlockId::from(current_block);

    let mut pool = FluidDexPool::new(OSETH_ETH_POOL, FLUID_DEX_RESOLVER);
    pool = pool.init(block_id, provider.clone()).await?;

    println!("\n=== Pool Info ===");
    println!("Pool Address: {:?}", pool.address);
    println!(
        "Token A: {:?} (decimals: {})",
        pool.token_a.address, pool.token_a.decimals
    );
    println!(
        "Token B: {:?} (decimals: {})",
        pool.token_b.address, pool.token_b.decimals
    );
    println!("Fee (1e6): {}", pool.fee_1e6);
    println!("Center Price (1e27): {}", pool.center_price_1e27);
    println!("\n=== Reserves (1e12) ===");
    println!("Token0 Real: {}", pool.token0_real_reserves_1e12);
    println!("Token1 Real: {}", pool.token1_real_reserves_1e12);
    println!("Token0 Imag: {}", pool.token0_imag_reserves_1e12);
    println!("Token1 Imag: {}", pool.token1_imag_reserves_1e12);

    // Self-sized probe: the old hardcoded 500 osETH / 540.57e18 snapshot
    // expectation rotted once the pool's ETH side got thin (500 osETH now
    // exceeds `DexT1__SwapInLimitingAmounts` and correctly errors). The
    // pool-independent properties below are what this test is really after;
    // an absolute quote check needs a recorded (block, tx) reference instead.
    let amount_in = executable_probe(&pool, OSETH_TOKEN, ETH_ADDRESS);

    println!("\n=== Swap Simulation ===");
    println!("Amount In: {} wei osETH", amount_in);

    let result = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, amount_in)?;
    println!("Simulated Amount Out: {} wei ETH", result);

    assert!(
        !result.is_zero(),
        "self-sized probe must quote a non-zero output"
    );

    // 1) Monotonicity: half the input produces strictly less output.
    let half_out = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, amount_in / U256::from(2u64))?;
    assert!(
        !half_out.is_zero() && half_out < result,
        "output must increase with input: half={} full={}",
        half_out,
        result
    );

    // 2) Sanity band on the implied price (both tokens are 18-decimal and worth
    //    roughly the same; a decimals/routing bug would blow far outside this).
    assert!(
        result > amount_in / U256::from(2u64) && result < amount_in * U256::from(2u64),
        "implied price out of sane band: in={} out={}",
        amount_in,
        result
    );

    println!("\n✅ Swap simulation test PASSED");

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_oseth_eth_swap_mut() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);

    let current_block = provider.get_block_number().await?;
    let block_id = BlockId::from(current_block);

    let mut pool = FluidDexPool::new(OSETH_ETH_POOL, FLUID_DEX_RESOLVER);
    pool = pool.init(block_id, provider.clone()).await?;

    // Only the direction of the reserve mutation matters here; size it against
    // current depth so the probe stays executable as the pool shrinks/grows.
    let amount_in = executable_probe(&pool, OSETH_TOKEN, ETH_ADDRESS);

    let reserves_before_0 = pool.token0_real_reserves_1e12;
    let reserves_before_1 = pool.token1_real_reserves_1e12;

    let result = pool.simulate_swap_mut(OSETH_TOKEN, ETH_ADDRESS, amount_in)?;

    let reserves_after_0 = pool.token0_real_reserves_1e12;
    let reserves_after_1 = pool.token1_real_reserves_1e12;

    println!("\n=== Reserve Changes After simulate_swap_mut ===");
    println!("Token0 Real: {} -> {}", reserves_before_0, reserves_after_0);
    println!("Token1 Real: {} -> {}", reserves_before_1, reserves_after_1);

    assert!(
        !result.is_zero(),
        "self-sized probe must quote a non-zero amount and mutate reserves"
    );

    // This pool is token0 = ETH, token1 = osETH. Test the direction by the
    // actual token ordering instead of assuming osETH is token0.
    if pool.token_a.address == OSETH_TOKEN {
        assert!(
            reserves_after_0 > reserves_before_0,
            "Token0 reserves should increase after swap (osETH in)"
        );
        assert!(
            reserves_after_1 < reserves_before_1,
            "Token1 reserves should decrease after swap (ETH out)"
        );
    } else {
        assert!(
            reserves_after_1 > reserves_before_1,
            "Token1 reserves should increase after swap (osETH in)"
        );
        assert!(
            reserves_after_0 < reserves_before_0,
            "Token0 reserves should decrease after swap (ETH out)"
        );
    }

    println!("\n✅ simulate_swap_mut test PASSED");

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_reverse_swap() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);

    let current_block = provider.get_block_number().await?;
    let block_id = BlockId::from(current_block);

    let pool = FluidDexPool::new(OSETH_ETH_POOL, FLUID_DEX_RESOLVER);
    let pool = pool.init(block_id, provider.clone()).await?;

    let amount_in = U256::from(10u64) * U256::from(10u64).pow(U256::from(18u64));

    println!("\n=== Reverse Swap (ETH -> osETH) ===");
    println!("Amount In: 10 ETH");

    let result = pool.simulate_swap(ETH_ADDRESS, OSETH_TOKEN, amount_in)?;

    println!("Simulated Amount Out: {} wei", result);

    if !result.is_zero() {
        assert!(result > U256::ZERO, "Should get some osETH out");
        println!("✅ Reverse swap simulation successful");
    } else {
        println!("Warning: Reverse swap returned zero - may indicate liquidity constraints");
    }

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_boundary_revert() -> Result<()> {
    // This test verifies that if the range is 100% (upper_range_1e27 is zero),
    // the simulation returns 0 instead of skipping the check.
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token0_imag_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token1_imag_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token0_real_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token1_real_reserves_1e12 = U256::from(1000_000_000u64);
    pool.fee_1e6 = 3000;
    pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27));

    // Set upper_range to 0 (simulates 100% range)
    pool.upper_range_1e27 = U256::ZERO;
    pool.lower_range_1e27 = U256::from(5u64) * U256::from(10u64).pow(U256::from(26)); // 0.5 price

    let amount_in = U256::from(10u64).pow(U256::from(18)); // 1 T0
    let result = pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)?;

    println!("Boundary test result (should be 0): {}", result);
    assert!(
        result.is_zero(),
        "Swap should return 0 when upper_range is 0 (invalid/100% range boundary)"
    );

    Ok(())
}

#[test]
fn test_price_diff_check_matches_contract_formula() {
    let old_price = U256::from(100u64);
    let new_price_ok = U256::from(105u64); // ~4.76% change
    let new_price_bad = U256::from(106u64); // ~5.66% change

    assert!(price_diff_check(old_price, new_price_ok));
    assert!(!price_diff_check(old_price, new_price_bad));
}

#[test]
fn test_pool_not_initialized_returns_zero() {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.is_swap_paused = false;
    pool.is_smart_collateral_enabled = false;
    pool.is_smart_debt_enabled = false;

    let amount_in = U256::from(10u64).pow(U256::from(18u64)); // 1 T0
    let result = pool
        .simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)
        .expect("simulate_swap should not error");

    assert_eq!(
        result,
        U256::ZERO,
        "Expected zero output for uninitialized pool"
    );
}

#[test]
fn test_amount_limits_return_zero() {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.is_swap_paused = false;
    pool.is_smart_collateral_enabled = true;
    pool.is_smart_debt_enabled = false;
    pool.fee_1e6 = 3000;
    pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27u64));
    pool.upper_range_1e27 = pool.center_price_1e27 * U256::from(2u64);
    pool.lower_range_1e27 = pool.center_price_1e27 / U256::from(2u64);

    pool.col_token0_real_1e12 = U256::from(1_000_000_000u64);
    pool.col_token1_real_1e12 = U256::from(1_000_000_000u64);
    pool.col_token0_imag_1e12 = U256::from(1_000_000_000u64);
    pool.col_token1_imag_1e12 = U256::from(1_000_000_000u64);

    // amount_in_1e12 becomes 1 (< 1e6) => triggers limiting branch
    let amount_in = U256::from(1_000_000u64); // 1e6 wei
    let result = pool
        .simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)
        .expect("simulate_swap should not error");

    assert_eq!(
        result,
        U256::ZERO,
        "Expected zero output for limit-violating amount"
    );
}

#[tokio::test]
async fn test_fluid_dex_dust_protection() -> eyre::Result<()> {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token0_imag_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token1_imag_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token0_real_reserves_1e12 = U256::from(1000_000_000u64);
    pool.token1_real_reserves_1e12 = U256::from(1000_000_000u64);
    pool.fee_1e6 = 3000;
    pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27));
    pool.upper_range_1e27 = U256::from(20u64).pow(U256::from(27));
    pool.lower_range_1e27 = U256::from(1u64).pow(U256::from(26));

    // Amount too small (dust): 50 wei < 100 wei
    let amount_in = U256::from(50u64);
    let result = pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)?;
    println!("Dust test result (50 wei): {}", result);
    assert!(
        result.is_zero(),
        "Swap should return 0 for dust amount < 100 wei"
    );

    // Amount slightly above dust raw but below 1e6 adjusted
    // Adjusted 1e6 for 18 decimals is 1e12 wei
    let amount_in_small = U256::from(10u64).pow(U256::from(10)); // 1e10 wei
    let result_small =
        pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in_small)?;
    println!("Dust test result (1e10 wei): {}", result_small);
    assert!(
        result_small.is_zero(),
        "Swap should return 0 for adjusted amount < 1e6"
    );

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_utilization_limit() -> eyre::Result<()> {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token0_imag_reserves_1e12 = U256::from(10u64).pow(U256::from(18));
    pool.token1_imag_reserves_1e12 = U256::from(10u64).pow(U256::from(18));
    pool.token0_real_reserves_1e12 = U256::from(10u64).pow(U256::from(18));
    pool.token1_real_reserves_1e12 = U256::from(10u64).pow(U256::from(18));
    pool.fee_1e6 = 3000;
    pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27));
    pool.upper_range_1e27 = U256::from(200u64) * U256::from(10u64).pow(U256::from(27));
    pool.lower_range_1e27 = U256::from(1u64) * U256::from(10u64).pow(U256::from(25));

    // Set utilization limit to 10% (100 * 10 = 1000 in comparison)
    pool.utilization_limit_token1 = U256::from(100u64);
    pool.token1_utilization = U256::from(1001u64); // Slightly over 10% limit

    let amount_in = U256::from(10u64).pow(U256::from(18)); // 1 T0
    let result = pool.simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)?;
    println!("Utilization test result (over limit): {}", result);
    assert!(
        result.is_zero(),
        "Swap should return 0 when utilization is over limit"
    );

    Ok(())
}

/// `DexT1__SwapInLimitingAmounts` (51045): `amtInAdjusted` must stay within 50%
/// of the input-side imaginary reserves, otherwise the contract reverts. This
/// deterministic counterpart lives next to the live-pool tests, which now
/// self-size their probes and therefore no longer exercise this guard.
#[test]
fn test_fluid_dex_swap_in_limiting_amounts() {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };

    // 1e18 in 1e12-scale units == 1e6 tokens per side.
    let reserve = U256::from(10u64).pow(U256::from(18u64));
    pool.is_smart_collateral_enabled = true;
    pool.col_token0_real_1e12 = reserve;
    pool.col_token1_real_1e12 = reserve;
    pool.col_token0_imag_1e12 = reserve;
    pool.col_token1_imag_1e12 = reserve;
    pool.token0_real_reserves_1e12 = reserve;
    pool.token1_real_reserves_1e12 = reserve;
    pool.token0_imag_reserves_1e12 = reserve;
    pool.token1_imag_reserves_1e12 = reserve;
    pool.fee_1e6 = 3000;
    pool.center_price_1e27 = U256::from(10u64).pow(U256::from(27u64));
    pool.lower_range_1e27 = U256::from(10u64).pow(U256::from(26u64));
    pool.upper_range_1e27 = U256::from(200u64) * U256::from(10u64).pow(U256::from(26u64));

    // Cap = 50% of the single enabled input-side imaginary reserve.
    let cap_1e12 = reserve / U256::from(2u64);
    let just_over = unscale_from_1e12(cap_1e12 + U256::from(1u64), 18);
    let result = pool.simulate_swap(pool.token_a.address, pool.token_b.address, just_over);
    let err = result.expect_err("input above 50% of imaginary reserves must revert like the contract");
    assert!(
        matches!(err, crate::amms::error::AMMError::ArithmeticError),
        "unexpected error kind: {err:?}"
    );

    // At/below the cap the limiter branch is not taken (the pool has no
    // withdrawable limits/liquidity state configured, so Ok(0) is expected).
    let just_under = unscale_from_1e12(cap_1e12 - U256::from(1u64), 18);
    let under = pool.simulate_swap(pool.token_a.address, pool.token_b.address, just_under);
    assert!(
        under.is_ok(),
        "at/below the cap the limiter must not error: {under:?}"
    );

    println!("✅ SwapInLimitingAmounts test PASSED");
}

#[tokio::test]
async fn test_fluid_dex_oseth_eth_panic_repro() -> Result<()> {
    // reproduction of the case: 195 osETH -> ETH
    // Pool only has ~103 ETH real reserves, but swap wants ~207 ETH.
    // This should result in an error or 0 instead of success.

    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: ETH_ADDRESS,
        decimals: 18,
        symbol: "ETH".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: OSETH_TOKEN,
        decimals: 18,
        symbol: "osETH".to_string(),
        chain_id: 1,
        fot_tax: None,
    };

    // Set reserves from screenshot (1e12 scale)
    pool.token0_real_reserves_1e12 = U256::from(103_760_000_000u64); // 103.76 ETH
    pool.token1_real_reserves_1e12 = U256::from(5_641_400_000_000u128); // 5641.4 osETH

    // Set imaginary reserves large enough to allow calculation but real reserves will hit limit
    pool.token0_imag_reserves_1e12 = U256::from(10_000_000_000_000u128);
    pool.token1_imag_reserves_1e12 = U256::from(10_000_000_000_000u128);

    pool.fee_1e6 = 100; // 0.01%
    pool.center_price_1e27 = U256::from(936_839_000_000_000_000_000_000_000u128); // 0.936839
    pool.upper_range_1e27 = U256::from(938_247_000_000_000_000_000_000_000u128);
    pool.lower_range_1e27 = U256::from(936_838_000_000_000_000_000_000_000u128);

    // Swap 195 osETH -> ETH
    let amount_in = U256::from(195u64) * U256::from(10u64).pow(U256::from(18u64));

    println!("\n=== osETH/ETH Panic Repro ===");
    println!("Amount In: 195 osETH");
    println!("ETH Real Reserves: 103.76");

    // This should return Err(ArithmeticError) with our new fix
    let result = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, amount_in);

    match result {
        Ok(out) => {
            println!("Simulated Amount Out: {} ETH", out);
            assert!(
                out.is_zero(),
                "Should return 0 or Err if output > real reserves"
            );
        }
        Err(e) => {
            println!("Simulated Swap failed as expected: {:?}", e);
            // This is the desired behavior for 100% parity with contract panic
        }
    }

    Ok(())
}

#[tokio::test]
async fn test_reproduce_0xc065_panic() -> Result<()> {
    use crate::amms::fluid_dex::TokenLimitData;
    use std::str::FromStr;
    let mut pool = FluidDexPool::default();

    let oseth = address!("f1C9acDc66974dFB6dEcB12aA385b9cD01190E38");
    let eth = address!("EeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

    pool.token_a = crate::amms::Token {
        address: oseth,
        decimals: 18,
        symbol: "osETH".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: eth,
        decimals: 18,
        symbol: "ETH".to_string(),
        chain_id: 1,
        fot_tax: None,
    };

    // Higher reserves to pass basic check
    pool.col_token0_real_1e12 = U256::from(1000_000_000_000u128);
    pool.col_token1_real_1e12 = U256::from(1000_000_000_000u128);
    pool.debt_token0_real_1e12 = U256::from(1000_000_000_000u128);
    pool.debt_token1_real_1e12 = U256::from(1000_000_000_000u128);

    // Imaginary reserves must be non-zero to enable pool
    pool.col_token0_imag_1e12 = U256::from(10_000_000_000_000u128);
    pool.col_token1_imag_1e12 = U256::from(10_000_000_000_000u128);
    pool.debt_token0_imag_1e12 = U256::from(10_000_000_000_000u128);
    pool.debt_token1_imag_1e12 = U256::from(10_000_000_000_000u128);

    // Set high limits
    let high_limit = TokenLimitData {
        available: U256::from(1_000_000_000u128) * U256::from(10u128.pow(18)),
        expands_to: U256::from(1_000_000_000u128) * U256::from(10u128.pow(18)),
        expand_duration: 0,
    };
    pool.borrowable_token0 = high_limit.clone();
    pool.borrowable_token1 = high_limit.clone();
    pool.withdrawable_token0 = high_limit.clone();
    pool.withdrawable_token1 = high_limit.clone();

    // Unhealthy debt: 5000 osETH debt vs 1000 ETH real
    // ry * 1e27 - dx * pb => 1000 * 1e27 - 5000 * 0.93 * 1e27 < 0
    pool.is_smart_debt_enabled = true;
    pool.debt0_1e12 = U256::from(0u64);
    pool.debt1_1e12 = U256::from(5000_000_000_000u128); // 5000 osETH debt

    pool.is_smart_collateral_enabled = true;
    pool.fee_1e6 = 100;
    pool.center_price_1e27 = U256::from_str("936839303419921804869391716").unwrap(); // ~0.93
    pool.upper_range_1e27 = U256::from_str("1000000000000000000000000000").unwrap();
    pool.lower_range_1e27 = U256::from_str("900000000000000000000000000").unwrap();

    let amount_in = U256::from(1u64) * U256::from(10u64).pow(U256::from(18u64));

    println!("\n=== Reproduction: Debt Health Check (1000 ETH, 5000 osETH Debt) ===");
    let result = pool.simulate_swap(oseth, eth, amount_in);

    match result {
        Ok(out) => {
            println!(
                "SIMULATION BUG: Returned {} ETH (Should have failed/returned 0)",
                out
            );
        }
        Err(e) => {
            println!("✅ Simulation correctly caught panic state: {:?}", e);
        }
    }

    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_exact_out_zero_amount() -> Result<()> {
    let mut pool = FluidDexPool::default();
    pool.token_a = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000001"),
        decimals: 18,
        symbol: "T0".to_string(),
        chain_id: 1,
        fot_tax: None,
    };
    pool.token_b = crate::amms::Token {
        address: address!("0000000000000000000000000000000000000002"),
        decimals: 18,
        symbol: "T1".to_string(),
        chain_id: 1,
        fot_tax: None,
    };

    // Zero amount_out should return 0
    let result =
        pool.simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, U256::ZERO)?;
    assert_eq!(
        result,
        U256::ZERO,
        "Zero amount_out should return zero input"
    );

    println!("✅ Exact-out zero amount test PASSED");
    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_exact_out_token_not_in_pool() -> Result<()> {
    let pool = FluidDexPool::default();
    let wrong_token = address!("0000000000000000000000000000000000000003");
    let other_token = address!("0000000000000000000000000000000000000004");

    let result = pool.simulate_swap_exact_out(wrong_token, other_token, U256::from(100u64));
    assert!(result.is_err(), "Should error for token not in pool");

    println!("✅ Exact-out token not in pool test PASSED");
    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_exact_out_roundtrip() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);
    let current_block = provider.get_block_number().await?;
    let block_id = BlockId::from(current_block);

    let pool = FluidDexPool::new(OSETH_ETH_POOL, FLUID_DEX_RESOLVER);
    let pool = pool.init(block_id, provider.clone()).await?;

    // Self-sized probe: the fixed 10 osETH probe became larger than the pool's
    // ETH-side real reserves, where the model correctly returns
    // `Err(ArithmeticError)` (matching the on-chain revert). The roundtrip
    // property holds for any executable size.
    let amount_in = executable_probe(&pool, OSETH_TOKEN, ETH_ADDRESS);
    let amount_out = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, amount_in)?;
    assert!(
        !amount_out.is_zero(),
        "self-sized probe must quote a non-zero output"
    );

    println!("\n=== Exact-Out Roundtrip Test ===");
    println!("Original amount_in: {} wei osETH", amount_in);
    println!("Simulated amount_out: {} wei ETH", amount_out);

    // Now use exact-out to find the input needed for this output
    let exact_in = pool.simulate_swap_exact_out(OSETH_TOKEN, ETH_ADDRESS, amount_out)?;
    println!("Exact-out calculated amount_in: {} wei osETH", exact_in);
    assert!(
        !exact_in.is_zero(),
        "exact-out must return a non-zero input for a non-zero target output"
    );

    // Verify: simulate_swap(exact_in) should be >= amount_out
    let verify_out = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, exact_in)?;
    println!(
        "Verification: simulate_swap(exact_in) = {} wei ETH",
        verify_out
    );

    assert!(
        verify_out >= amount_out,
        "simulate_swap(exact_in) should be >= amount_out. Got {}, expected >= {}",
        verify_out,
        amount_out
    );

    // Also verify that exact_in - 1 would give less than amount_out
    {
        let smaller_in = exact_in - U256::from(1u8);
        let smaller_out = pool.simulate_swap(OSETH_TOKEN, ETH_ADDRESS, smaller_in)?;
        println!(
            "Verification: simulate_swap(exact_in - 1) = {} wei ETH",
            smaller_out
        );
        assert!(
            smaller_out < amount_out,
            "simulate_swap(exact_in - 1) should be < amount_out. Got {}, expected < {}",
            smaller_out,
            amount_out
        );
    }

    // Check that exact_in is close to original amount_in
    let diff = if exact_in > amount_in {
        exact_in - amount_in
    } else {
        amount_in - exact_in
    };
    let diff_pct = diff.as_limbs()[0] as f64 / amount_in.as_limbs()[0] as f64 * 100.0;
    println!(
        "Difference from original input: {} wei ({:.4}%)",
        diff, diff_pct
    );

    // Allow some tolerance due to binary search precision
    assert!(
        diff_pct < 1.0,
        "Exact-out input should be within 1% of original input. Diff: {:.4}%",
        diff_pct
    );

    println!("✅ Exact-out roundtrip test PASSED");
    Ok(())
}

#[tokio::test]
async fn test_fluid_dex_exact_out_reverse_direction() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    dotenv::dotenv().ok();
    let rpc_endpoint = match std::env::var("ETHEREUM_PROVIDER") {
        Ok(u) => u,
        Err(_) => {
            println!("Skipping test: ETHEREUM_PROVIDER not set");
            return Ok(());
        }
    };

    let provider = ProviderBuilder::new().connect_http(rpc_endpoint.parse()?);
    let current_block = provider.get_block_number().await?;
    let block_id = BlockId::from(current_block);

    let pool = FluidDexPool::new(OSETH_ETH_POOL, FLUID_DEX_RESOLVER);
    let pool = pool.init(block_id, provider.clone()).await?;

    // Test reverse direction: ETH -> osETH
    let amount_in = U256::from(5u64) * U256::from(10u64).pow(U256::from(18u64)); // 5 ETH
    let amount_out = pool.simulate_swap(ETH_ADDRESS, OSETH_TOKEN, amount_in)?;

    if amount_out.is_zero() {
        println!("Skipping test: simulate_swap returned zero (liquidity constraints)");
        return Ok(());
    }

    println!("\n=== Exact-Out Reverse Direction Test ===");
    println!("Original amount_in: 5 ETH");
    println!("Simulated amount_out: {} wei osETH", amount_out);

    let exact_in = pool.simulate_swap_exact_out(ETH_ADDRESS, OSETH_TOKEN, amount_out)?;
    println!("Exact-out calculated amount_in: {} wei ETH", exact_in);

    // Verify
    let verify_out = pool.simulate_swap(ETH_ADDRESS, OSETH_TOKEN, exact_in)?;
    println!(
        "Verification: simulate_swap(exact_in) = {} wei osETH",
        verify_out
    );

    assert!(
        verify_out >= amount_out,
        "simulate_swap(exact_in) should be >= amount_out"
    );

    println!("✅ Exact-out reverse direction test PASSED");
    Ok(())
}
