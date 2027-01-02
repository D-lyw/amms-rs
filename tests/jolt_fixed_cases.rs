//! Frozen Jolt mainnet parity fixtures (offline; no RPC required).
//!
//! `fixed_cases.json` holds 24 captured mainnet/prestate cases:
//!   slot0, vault balances (bal0=token0, bal1=token1), amount, expected exact-in
//!   amountOut, direction, block.
//! `fixed_exactout_expected.json` is the chain's quoteExactOut(amountOut =
//!   expected amountOut from fixed_cases.json) result, aligned by index.
//! `fixed_f0_flag_cases.json` holds chain vectors for `f0 & 8` (stablecoin)
//!   pools: block 26762913 Titan lane word + vault balances, both directions,
//!   exact-in and exact-out.  Entries with `revert` are the direction the venue
//!   rejects with custom error 0xc7eb3784; entries with `expected_out` /
//!   `expected_in` are the flavour-B direction the venue quotes.

use alloy::primitives::U256;
use amms::propamms::jolt_prop::math::{quote_exact_in, quote_exact_out};
use amms::propamms::jolt_prop::types::decode_jolt_slot0;

const CASES: &str = include_str!("jolt_prop/fixtures/fixed_cases.json");
const EXACTOUT: &str = include_str!("jolt_prop/fixtures/fixed_exactout_expected.json");
const F0_FLAG_CASES: &str = include_str!("jolt_prop/fixtures/fixed_f0_flag_cases.json");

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

/// Frozen `f0 & 8` gate vectors: the stablecoin pools only quote their
/// flavour-B direction (which flips with inventory/price), and the venue
/// reverts the other direction with 0xc7eb3784.  Covers both directions,
/// exact-in and exact-out, across two pools whose allowed directions are
/// opposite (DAI/USDC allows token1->token0, USDC/USDT allows token0->token1).
#[test]
fn fixed_f0_flag_gate_cases() {
    let cases: serde_json::Value = serde_json::from_str(F0_FLAG_CASES).unwrap();
    let cases = cases.as_array().unwrap();
    assert!(!cases.is_empty());
    let mut fail = Vec::new();
    for c in cases {
        let slot = decode_jolt_slot0(u(c["slot0"].as_str().unwrap()));
        assert_eq!(
            slot.f0 & 8,
            8,
            "{}: fixture must be an f0&8 pool, slot0={}",
            c["name"],
            c["slot0"]
        );
        let bal0 = dec(c["bal0"].as_str().unwrap());
        let bal1 = dec(c["bal1"].as_str().unwrap());
        let zfo = c["zero_for_one"].as_bool().unwrap();
        let is_in = c.get("amount_in").is_some();
        let is_revert = c.get("revert").is_some();
        let got = if is_in {
            quote_exact_in(&slot, bal0, bal1, dec(c["amount_in"].as_str().unwrap()), zfo)
        } else {
            quote_exact_out(&slot, bal0, bal1, dec(c["amount_out"].as_str().unwrap()), zfo)
        };
        if is_revert {
            if got.is_some() {
                fail.push(format!(
                    "{}: expected venue revert {} but local quoted {:?}",
                    c["name"], c["revert"], got
                ));
            }
        } else {
            let want = if is_in {
                dec(c["expected_out"].as_str().unwrap())
            } else {
                dec(c["expected_in"].as_str().unwrap())
            };
            if got != Some(want) {
                fail.push(format!("{}: got={:?} want={}", c["name"], got, want));
            }
        }
    }
    assert!(fail.is_empty(), "f0&8 gate mismatches:\n{}", fail.join("\n"));
}
