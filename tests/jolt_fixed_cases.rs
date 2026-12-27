//! Frozen Jolt mainnet parity fixtures (offline; no RPC required).
//!
//! `fixed_cases.json` holds 24 captured mainnet/prestate cases:
//!   slot0, vault balances (bal0=token0, bal1=token1), amount, expected exact-in
//!   amountOut, direction, block.
//! `fixed_exactout_expected.json` is the chain's quoteExactOut(amountOut =
//!   expected amountOut from fixed_cases.json) result, aligned by index.

use alloy::primitives::U256;
use amms::amms::jolt_prop::math::{quote_exact_in, quote_exact_out};
use amms::amms::jolt_prop::types::decode_jolt_slot0;

const CASES: &str = include_str!("jolt_prop/fixtures/fixed_cases.json");
const EXACTOUT: &str = include_str!("jolt_prop/fixtures/fixed_exactout_expected.json");

fn u(s: &str) -> U256 {
    U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap()
}

fn dec(s: &str) -> U256 {
    U256::from_str_radix(s, 10).unwrap()
}

fn zero_for_one(c: &serde_json::Value) -> bool {
    match c.get("zero_for_one").and_then(|v| v.as_bool()) {
        Some(v) => v,
        None => c["name"].as_str().unwrap().starts_with("WBTC"),
    }
}

#[test]
fn fixed_mainnet_exact_in_cases() {
    let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
    let mut fail = Vec::new();
    for c in cases.as_array().unwrap() {
        let slot = decode_jolt_slot0(u(c["slot0"].as_str().unwrap()));
        let bal0 = dec(c["bal0"].as_str().unwrap());
        let bal1 = dec(c["bal1"].as_str().unwrap());
        let amt = dec(c["amount"].as_str().unwrap());
        let exp = dec(c["expected"].as_str().unwrap());
        let got = quote_exact_in(&slot, bal0, bal1, amt, zero_for_one(c));
        if got != Some(exp) {
            fail.push(format!("{} got={:?} exp={}", c["name"], got, exp));
        }
    }
    assert!(fail.is_empty(), "exact-in mismatches:\n{}", fail.join("\n"));
}

#[test]
fn fixed_mainnet_exact_out_cases() {
    let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
    let ex: serde_json::Value = serde_json::from_str(EXACTOUT).unwrap();
    let cases = cases.as_array().unwrap();
    let ex = ex.as_array().unwrap();
    assert_eq!(cases.len(), ex.len());
    let mut fail = Vec::new();
    for (c, e) in cases.iter().zip(ex.iter()) {
        let slot = decode_jolt_slot0(u(c["slot0"].as_str().unwrap()));
        let bal0 = dec(c["bal0"].as_str().unwrap());
        let bal1 = dec(c["bal1"].as_str().unwrap());
        let out = dec(c["expected"].as_str().unwrap());
        let want = U256::from_str_radix(&e.to_string(), 10).unwrap();
        let got = quote_exact_out(&slot, bal0, bal1, out, zero_for_one(c));
        if got != Some(want) {
            fail.push(format!("{} got={:?} want={}", c["name"], got, want));
        }
    }
    assert!(fail.is_empty(), "exact-out mismatches:\n{}", fail.join("\n"));
}
