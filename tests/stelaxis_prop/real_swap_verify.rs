//! 真实 swap 执行结果回归（非 quote view）。
//!
//! 来源：Ethereum mainnet tx
//! `0xfb6cdf5dc84512f8a04cda78d8e29b94e036b026c672f8b5597193aeb1bb36e9`
//! block 26697956。用 `debug_traceTransaction(callTracer)` 取到 router 对
//! Stelaxis venue 的实际调用：
//!
//! ```text
//! venue.swap(USDC, WETH, 263064446, 0, 0xfbe0…020fb, uint256::MAX)
//!   → 172015121852338636  (WETH raw)
//! ```
//!
//! 同 tx 中 venue.quote 对 1,000,000,000 与 260,853,187 USDC 的返回值分别为
//! 653889662658323034、170569202450778455；这些 quote 调用与 swap 共用
//! prestate（registry lane0 两个 slot，见 tx prestate trace）：
//! anchor=152885, discounts/sizes 如下。我们的本地 exact-in 与三者逐位一致。
//! 这验证的是实际 `swap` 返回值（而不只是 quote view）。

use alloy::primitives::{address, U256};
use amms::propamms::stelaxis_prop::{
    types::StelaxisLevel, StelaxisPropPool, STELAXIS_ORACLE_ADDRESS, STELAXIS_REGISTRY_ADDRESS,
    STELAXIS_VENUE_ADDRESS,
};

fn real_swap_pool() -> StelaxisPropPool {
    let weth = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
    let usdc = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
    let mut p = StelaxisPropPool::new_with_lane(
        STELAXIS_VENUE_ADDRESS,
        STELAXIS_ORACLE_ADDRESS,
        STELAXIS_REGISTRY_ADDRESS,
        0,
        weth,
        usdc,
        0,
    );
    // tx prestate: registry lane0 slot0/slot1
    p.decimals0 = 18;
    p.decimals1 = 6;
    p.price_scale = 10_000;
    p.size_unit = 5 * 10u64.pow(16);
    p.anchor = 152_885;
    p.update_timestamp = 1_798_087_775;
    p.block_tag = (1u64 << 32) | 26_697_956;
    p.sell_levels = [
        StelaxisLevel {
            discount: 47,
            size: 261,
        },
        StelaxisLevel {
            discount: 98,
            size: 392,
        },
        StelaxisLevel {
            discount: 139,
            size: 2615,
        },
        StelaxisLevel {
            discount: 150,
            size: 1307,
        },
        StelaxisLevel {
            discount: 177,
            size: 653,
        },
    ];
    p.buy_levels = [
        StelaxisLevel {
            discount: 46,
            size: 261,
        },
        StelaxisLevel {
            discount: 97,
            size: 392,
        },
        StelaxisLevel {
            discount: 138,
            size: 2615,
        },
        StelaxisLevel {
            discount: 150,
            size: 1307,
        },
        StelaxisLevel {
            discount: 176,
            size: 653,
        },
    ];
    // 不让 quote 的 outflow-cap gate 干扰本测试；真实 cap 在初始化时从 venue 读。
    p.outflow_cap_token0 = U256::MAX;
    p.outflow_cap_token1 = U256::MAX;
    p
}

#[test]
fn real_swap_output_matches_local_quote() {
    let p = real_swap_pool();
    let weth = p.token0;
    let usdc = p.token1;
    // 同 tx 的 quote 调用
    assert_eq!(
        p.quote_exact_in(usdc, weth, U256::from(1_000_000_000u128)),
        Some(U256::from(653_889_662_658_323_034u128))
    );
    assert_eq!(
        p.quote_exact_in(usdc, weth, U256::from(260_853_187u128)),
        Some(U256::from(170_569_202_450_778_455u128))
    );
    // 实际 venue.swap 的 amountOut（不是 view quote）：逐位一致
    assert_eq!(
        p.quote_exact_in(usdc, weth, U256::from(263_064_446u128)),
        Some(U256::from(172_015_121_852_338_636u128))
    );
}
