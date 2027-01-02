//! Jolt propAMM integer pricing.
//!
//! Every division is floor unless explicitly named `ceil`/`ceil_sqrt`.  The
//! operation order is copied from traces in `docs/jolt_prop/internal.md`;
//! do not algebraically reorder these expressions.

use alloy::primitives::{U256, U512};

use super::types::JoltSlot0;

fn pow10(exp: u64) -> Option<U256> {
    let mut out = U256::from(1u64);
    let ten = U256::from(10u64);
    for _ in 0..exp {
        out = out.checked_mul(ten)?;
    }
    Some(out)
}

fn u512_to_u256(x: U512) -> Option<U256> {
    if x > U512::from(U256::MAX) {
        return None;
    }
    let bytes = x.to_le_bytes::<64>();
    Some(U256::from_le_slice(&bytes[..32]))
}

fn product_512(factors: &[U256]) -> Option<U512> {
    let mut out = U512::from(1u64);
    for f in factors {
        out = out.checked_mul(U512::from(*f))?;
    }
    Some(out)
}

/// `floor(product(factors) / den)`.
fn mul_div_many_floor(factors: &[U256], den: U256) -> Option<U256> {
    if den.is_zero() {
        return None;
    }
    let q = product_512(factors)? / U512::from(den);
    u512_to_u256(q)
}

/// `ceil(product(factors) / den)`.
fn mul_div_many_ceil(factors: &[U256], den: U256) -> Option<U256> {
    if den.is_zero() {
        return None;
    }
    let (q, r) = product_512(factors)?.div_rem(U512::from(den));
    let q = if r.is_zero() {
        q
    } else {
        q.checked_add(U512::from(1u64))?
    };
    u512_to_u256(q)
}

fn mul_div_floor(a: U256, b: U256, den: U256) -> Option<U256> {
    mul_div_many_floor(&[a, b], den)
}

fn ceil_div(a: U256, b: U256) -> Option<U256> {
    if b.is_zero() {
        return None;
    }
    let q = a / b;
    if a % b == U256::ZERO {
        Some(q)
    } else {
        q.checked_add(U256::from(1u64))
    }
}

/// Floor integer square root (Newton), equivalent to Solidity `Math.sqrt`.
pub fn isqrt(n: U256) -> U256 {
    if n < U256::from(2u64) {
        return n;
    }
    let two = U256::from(2u64);
    let mut x = n;
    let mut y = n / two + U256::from(n % two);
    while y < x {
        x = y;
        y = (x + n / x) / two;
    }
    x
}

/// Ceiling square root: `isqrt`, plus one when not a perfect square.
pub fn ceil_sqrt(n: U256) -> Option<U256> {
    let r = isqrt(n);
    if r.checked_mul(r)? == n {
        Some(r)
    } else {
        r.checked_add(U256::from(1u64))
    }
}

fn scaled_x(s: &JoltSlot0) -> Option<U256> {
    U256::from(s.x).checked_mul(pow10(s.f160)?)
}

/// floor(x / 1e5) = `P // 1e5` term in Jolt's amount equation.
/// The adjacent `+1` is a contract constant (ADD(1)); do not fold/delete.
fn precision_term(x: U256) -> Option<U256> {
    Some(x / pow10(5)?)
}

/// Model branch selection for a direction: `(flavour_b, p)`.
///
/// `p` is the half-difference between the two sides of the
/// `u + t` / `w + v` comparison; `flavour_b` says whether the pool is on the
/// B branch for this direction (it flips with inventory imbalance / price
/// position, so it is **not** a fixed token0->token1 property).
fn flavour_select(s: &JoltSlot0, bal0: U256, bal1: U256, forward: bool) -> Option<(bool, U256)> {
    let one36 = pow10(36)?;
    let xs = scaled_x(s)?;
    let xi = ceil_div(pow10(72)?, xs)?;
    let rbase = U256::from(s.f90).checked_mul(pow10(s.f82)?)?;

    let (q, r) = if forward {
        let q = mul_div_many_floor(&[xs, U256::from(s.f52), pow10(s.f44)?], one36)?;
        (q, rbase)
    } else {
        let q = U256::from(s.f52).checked_mul(pow10(s.f44)?)?;
        let r = mul_div_floor(rbase, xi, one36)?;
        (q, r)
    };

    let (z, bp, u, w) = if forward {
        let z = mul_div_floor(xs, bal1, one36)?;
        (z, z.checked_add(bal0)?, z, bal0)
    } else {
        let z = mul_div_floor(bal0, xi, one36)?;
        (z, bal1.checked_add(z)?, bal1, z)
    };

    let t = mul_div_floor(bp, r, q.checked_add(r)?)?;
    let v_ = mul_div_floor(bp, q, q.checked_add(r)?)?;
    let u1 = u.checked_add(t)?;
    let w1 = w.checked_add(v_)?;
    let neg = u1 < w1;
    let diff_abs = if neg {
        w1.checked_sub(u1)?
    } else {
        u1.checked_sub(w1)?
    };
    let p = diff_abs / U256::from(2u64);
    let flav_b = (forward && !neg) || (!forward && neg);
    Some((flav_b, p))
}

/// Direction gate mirroring the venue's `0xc7eb3784` revert.
///
/// The low nibble of slot0 is a mode flag.  Pools with the `0x8` bit set
/// (the three stablecoin pairs) only accept the direction whose model branch
/// is **flavour B**; the venue reverts the other direction with custom error
/// `0xc7eb3784` (verified on-chain at block 26762913 with stateOverride).
/// That branch is state-dependent — it is NOT "token0 -> token1":
/// DAI/USDC only quotes USDC->DAI, USDC/USDT only quotes USDC->USDT.
fn direction_allowed(s: &JoltSlot0, bal0: U256, bal1: U256, zero_for_one: bool) -> bool {
    if (s.f0 & 8) == 0 {
        return true;
    }
    matches!(flavour_select(s, bal0, bal1, zero_for_one), Some((true, _)))
}

/// v9 unified Jolt exact-in pricing (forward and reverse use the same
/// self-correcting model; `forward` selects the pool quantities and the
/// flavour).
fn quote_v10(s: &JoltSlot0, bal0: U256, bal1: U256, amt: U256, forward: bool) -> Option<U256> {
    let one12 = pow10(12)?;
    let one13 = pow10(13)?;
    let one18 = pow10(18)?;
    let one36 = pow10(36)?;

    let xs = scaled_x(s)?;
    let xi = ceil_div(pow10(72)?, xs)?;
    let f140s = U256::from(s.f140).checked_mul(one12)?;
    let f120s = U256::from(s.f120).checked_mul(one12)?;
    let rbase = U256::from(s.f90).checked_mul(pow10(s.f82)?)?;
    let b = one18.checked_sub(U256::from(s.f24).checked_mul(one12)?)?;
    let cap = U256::from(s.f4).checked_mul(one12)?;

    let (q, r) = if forward {
        let q = mul_div_many_floor(&[xs, U256::from(s.f52), pow10(s.f44)?], one36)?;
        (q, rbase)
    } else {
        let q = U256::from(s.f52).checked_mul(pow10(s.f44)?)?;
        let r = mul_div_floor(rbase, xi, one36)?;
        (q, r)
    };

    let (z, bp, u, w, outdiv) = if forward {
        let z = mul_div_floor(xs, bal1, one36)?;
        (z, z.checked_add(bal0)?, z, bal0, xs)
    } else {
        let z = mul_div_floor(bal0, xi, one36)?;
        (z, bal1.checked_add(z)?, bal1, z, xi)
    };

    let (flav_b, p) = flavour_select(s, bal0, bal1, forward)?;

    let k = mul_div_floor(p, f120s, bp)?;
    let spread = f140s.checked_add(k)?;
    let clamped = !cap.is_zero() && spread > cap;

    let mut x = U256::ZERO;

    if clamped {
        if flav_b {
            let ks = cap.checked_sub(f140s);
            if let Some(ks) = ks.filter(|v| !v.is_zero()) {
                let x0 = mul_div_many_ceil(&[ks, bp], f120s)?;
                let d0 = p.checked_sub(x0)?;
                let s1c = mul_div_floor(d0, cap, one18)?;
                let a = mul_div_floor(b, s1c.checked_add(U256::from(1u64))?, one18)?
                    .checked_add(U256::from(1u64))?;
                let t1 = d0
                    .checked_add(a)?
                    .checked_add(precision_term(d0)?)?
                    .checked_add(U256::from(1u64))?;
                if amt <= t1 {
                    let x0l = one18
                        .checked_add(one13)?
                        .checked_add(mul_div_floor(b, cap, one18)?)?;
                    x = mul_div_floor(amt, one18, x0l)?;
                    for _ in 0..24 {
                        let inner = mul_div_many_ceil(&[x, cap], one18)?;
                        let mut vv = x
                            .checked_add(mul_div_many_ceil(&[b, inner], one18)?)?;
                        vv = vv.checked_add(ceil_div(x, pow10(5)?)?)?;
                        if x > p {
                            vv = vv.checked_add(x.checked_sub(p)?.checked_mul(U256::from(2u64))?)?;
                        }
                        if vv <= amt {
                            break;
                        }
                        x = x.checked_sub(vv.checked_sub(amt)?)?;
                    }
                } else {
                    let y = amt.checked_sub(t1)?;
                    let x0l = one18
                        .checked_add(one13)?
                        .checked_add(mul_div_floor(b, cap, one18)?)?;
                    let ci = U256::from(2u64).checked_mul(mul_div_floor(b, f120s, one18)?)?;
                    let d = mul_div_many_floor(&[y, ci, one18], bp)?;
                    let wroot = isqrt(x0l.checked_mul(x0l)?.checked_sub(d)?);
                    x = d0.checked_add(mul_div_many_floor(
                        &[U256::from(2u64), y, one18],
                        x0l.checked_add(wroot)?,
                    )?)?;
                }
            } else {
                let a = mul_div_floor(
                    b,
                    mul_div_floor(p, cap, one18)?.checked_add(U256::from(1u64))?,
                    one18,
                )?
                .checked_add(U256::from(1u64))?;
                let t1 = p
                    .checked_add(a)?
                    .checked_add(precision_term(p)?)?
                    .checked_add(U256::from(1u64))?;
                if amt <= t1 {
                    let x0l = one18
                        .checked_add(one13)?
                        .checked_add(mul_div_floor(b, cap, one18)?)?;
                    x = mul_div_floor(amt, one18, x0l)?;
                } else {
                    let x0h = one18.checked_add(one13)?.checked_add(cap)?;
                    x = p.checked_add(mul_div_floor(amt.checked_sub(t1)?, one18, x0h)?)?;
                }
            }
        } else {
            let x0l = one18.checked_add(one13)?.checked_add(cap)?;
            x = mul_div_floor(amt, one18, x0l)?;
            for _ in 0..24 {
                let mut vv = x
                    .checked_add(mul_div_many_ceil(&[x, cap], one18)?)?;
                vv = vv.checked_add(ceil_div(x, pow10(5)?)?)?;
                if vv <= amt {
                    break;
                }
                x = x.checked_sub(vv.checked_sub(amt)?)?;
            }
        }
        return mul_div_floor(x, one36, outdiv);
    }

    if flav_b {
        let s1 = mul_div_floor(p, f140s, one18)?;
        let s2 = mul_div_many_floor(
            &[p, k.checked_add(U256::from(1u64))?],
            U256::from(2u64).checked_mul(one18)?,
        )?;
        let bpart = mul_div_many_ceil(
            &[b, s1.checked_add(s2)?.checked_add(U256::from(2u64))?],
            one18,
        )?;
        let t = p
            .checked_add(bpart)?
            .checked_add(precision_term(p)?)?
            .checked_add(U256::from(1u64))?;

        if amt <= t {
            let x0a = one18
                .checked_add(one13)?
                .checked_add(mul_div_many_floor(&[b, spread], one18)?)?;
            let ci = U256::from(2u64).checked_mul(mul_div_floor(b, f120s, one18)?)?;
            let d = mul_div_many_floor(&[amt, ci, one18], bp)?;
            if d < x0a.checked_mul(x0a)? {
                let wroot = isqrt(x0a.checked_mul(x0a)?.checked_sub(d)?);
                x = mul_div_many_floor(
                    &[amt, U256::from(2u64), one18],
                    x0a.checked_add(wroot)?,
                )?;
            } else {
                x = mul_div_floor(amt, one18, x0a)?;
            }
            for _ in 0..24 {
                let q2 = mul_div_many_ceil(&[x, f120s], bp)?;
                let t1 = mul_div_many_ceil(&[x, f140s], one18)?;
                let two_p = p.checked_mul(U256::from(2u64))?;
                let t2 = if two_p > x {
                    mul_div_many_ceil(
                        &[q2, two_p.checked_sub(x)?],
                        U256::from(2u64).checked_mul(one18)?,
                    )?
                } else {
                    U256::ZERO
                };
                let mut vv = x
                    .checked_add(mul_div_many_ceil(&[b, t1.checked_add(t2)?], one18)?)?;
                vv = vv.checked_add(ceil_div(x, pow10(5)?)?)?;
                if x > p {
                    vv = vv.checked_add(x.checked_sub(p)?.checked_mul(U256::from(2u64))?)?;
                }
                if vv <= amt {
                    break;
                }
                x = x.checked_sub(vv.checked_sub(amt)?)?;
            }
        } else {
            let x0b = one18.checked_add(one13)?.checked_add(f140s)?;
            let d = mul_div_many_floor(
                &[amt.checked_sub(t)?, U256::from(2u64), f120s, one18],
                bp,
            )?;
            let wroot = isqrt(x0b.checked_mul(x0b)?.checked_add(d)?);
            x = p.checked_add(mul_div_many_floor(
                &[U256::from(2u64), amt.checked_sub(t)?, one18],
                x0b.checked_add(wroot)?,
            )?)?;
            for _ in 0..24 {
                let y = x.checked_sub(p)?;
                let q2y = mul_div_many_ceil(&[y, f120s], bp)?;
                let vv = x
                    .checked_add(bpart)?
                    .checked_add(mul_div_many_ceil(&[y, f140s], one18)?)?
                    .checked_add(mul_div_many_ceil(
                        &[q2y, y],
                        U256::from(2u64).checked_mul(one18)?,
                    )?)?
                    .checked_add(ceil_div(x, pow10(5)?)?)?;
                if vv <= amt {
                    break;
                }
                x = x.checked_sub(vv.checked_sub(amt)?)?;
            }
        }
    } else {
        let mut saturated = false;
        if !cap.is_zero() {
            if let Some(ks) = cap.checked_sub(f140s).filter(|v| !v.is_zero()) {
                let x0_sat = mul_div_many_ceil(&[ks, bp], f120s)?;
                if x0_sat > p {
                    let d0 = x0_sat.checked_sub(p)?;
                    let slin = mul_div_many_ceil(&[d0, f140s], one18)?;
                    let sq = mul_div_many_ceil(
                        &[d0, x0_sat.checked_add(p)?, f120s],
                        U256::from(2u64)
                            .checked_mul(bp)?
                            .checked_mul(one18)?,
                    )?;
                    let sfee = mul_div_many_ceil(&[d0, one13], one18)?;
                    let tn = d0
                        .checked_add(slin)?
                        .checked_add(sq)?
                        .checked_add(sfee)?;
                    if amt > tn {
                        let x0h = one18.checked_add(one13)?.checked_add(cap)?;
                        x = d0.checked_add(mul_div_floor(
                            amt.checked_sub(tn)?,
                            one18,
                            x0h,
                        )?)?;
                        saturated = true;
                    }
                }
            }
        }
        if !saturated {
            let x0 = one18.checked_add(one13)?.checked_add(spread)?;
            let d = mul_div_many_floor(&[amt, U256::from(2u64), f120s, one18], bp)?;
            let wroot = isqrt(x0.checked_mul(x0)?.checked_add(d)?);
            x = mul_div_many_floor(
                &[U256::from(2u64), amt, one18],
                x0.checked_add(wroot)?,
            )?;
            for _ in 0..24 {
                let q2 = mul_div_many_ceil(&[x, f120s], bp)?;
                let vv = x
                    .checked_add(mul_div_many_ceil(&[x, f140s], one18)?)?
                    .checked_add(mul_div_many_ceil(
                        &[q2, p.checked_mul(U256::from(2u64))?.checked_add(x)?],
                        U256::from(2u64).checked_mul(one18)?,
                    )?)?
                    .checked_add(ceil_div(x, pow10(5)?)?)?;
                if vv <= amt {
                    break;
                }
                x = x.checked_sub(vv.checked_sub(amt)?)?;
            }
        }
    }

    mul_div_floor(x, one36, outdiv)
}

/// Exact-out quote (Jolt exact-out v1).
///
/// It does NOT invert `quote_exact_in`.  Given `amount_out`, it computes
/// `x = ceil(amount_out * outdiv / 1e36)` and evaluates the amount-cost
/// function v(x) piecewise (flavour B/NB, clamped, x vs P / d0).
pub fn quote_exact_out(
    s: &JoltSlot0,
    bal0: U256,
    bal1: U256,
    amount_out: U256,
    zero_for_one: bool,
) -> Option<U256> {
    if amount_out.is_zero() || s.x == 0 || bal0.is_zero() || bal1.is_zero() {
        return None;
    }
    if !direction_allowed(s, bal0, bal1, zero_for_one) {
        return None;
    }
    let one12 = pow10(12)?;
    let one13 = pow10(13)?;
    let one18 = pow10(18)?;
    let one36 = pow10(36)?;

    let xs = scaled_x(s)?;
    let xi = ceil_div(pow10(72)?, xs)?;
    let f140s = U256::from(s.f140).checked_mul(one12)?;
    let f120s = U256::from(s.f120).checked_mul(one12)?;
    let rbase = U256::from(s.f90).checked_mul(pow10(s.f82)?)?;
    let b = one18.checked_sub(U256::from(s.f24).checked_mul(one12)?)?;
    let cap = U256::from(s.f4).checked_mul(one12)?;

    let (bp, w, outdiv) = if zero_for_one {
        let z = mul_div_floor(xs, bal1, one36)?;
        (z.checked_add(bal0)?, bal0, xs)
    } else {
        let z = mul_div_floor(bal0, xi, one36)?;
        (bal1.checked_add(z)?, z, xi)
    };
    let (flav_b, p) = flavour_select(s, bal0, bal1, zero_for_one)?;

    let k = mul_div_floor(p, f120s, bp)?;
    let spread = f140s.checked_add(k)?;
    let clamped = !cap.is_zero() && spread > cap;

    let x = mul_div_many_ceil(&[amount_out, outdiv], one36)?;
    let fee = mul_div_many_ceil(&[x, one13], one18)?;

    if clamped {
        if flav_b {
            let ks = cap.checked_sub(f140s).unwrap_or(U256::ZERO);
            let (x0, d0) = if ks.is_zero() {
                (U256::ZERO, p)
            } else {
                let x0 = mul_div_many_ceil(&[ks, bp], f120s)?;
                if p < x0 {
                    return None;
                }
                (x0, p.checked_sub(x0)?)
            };
            let k0 = mul_div_many_ceil(&[d0, cap], one18)?;
            let term1 = mul_div_many_ceil(&[x0, f140s], one18)?;
            let term2 = mul_div_many_ceil(
                &[ks.checked_add(U256::from(1u64))?, x0],
                U256::from(2u64).checked_mul(one18)?,
            )?;
            let big_k = term1.checked_add(term2)?.checked_add(k0)?;

            if x <= d0 { // G0: w <= 0
                let inner = mul_div_many_ceil(&[x, cap], one18)?;
                return x
                    .checked_add(mul_div_many_ceil(&[b, inner], one18)?)?
                    .checked_add(fee);
            }
            let w = x.checked_sub(d0)?;
            if w <= x0 { // G1: 0 < w <= X0
                let t1 = mul_div_many_ceil(&[w, f140s], one18)?;
                let q2 = mul_div_many_ceil(&[w, f120s], bp)?;
                let t2 = mul_div_many_ceil(
                    &[q2, x0.checked_mul(U256::from(2u64))?.checked_sub(w)?],
                    U256::from(2u64).checked_mul(one18)?,
                )?;
                return x
                    .checked_add(mul_div_many_ceil(
                        &[b, k0.checked_add(t1)?.checked_add(t2)?],
                        one18,
                    )?)?
                    .checked_add(fee);
            }
            if w <= x0.checked_mul(U256::from(2u64))? { // G2
                let y = x.checked_sub(p)?;
                let q2y = mul_div_many_ceil(&[y, f120s], bp)?;
                return x
                    .checked_add(mul_div_many_ceil(&[b, big_k], one18)?)?
                    .checked_add(mul_div_many_ceil(&[y, f140s], one18)?)?
                    .checked_add(mul_div_many_ceil(
                        &[q2y, y],
                        U256::from(2u64).checked_mul(one18)?,
                    )?)?
                    .checked_add(fee);
            }
            // G3: w > 2*X0
            return x
                .checked_add(mul_div_many_ceil(&[b, big_k], one18)?)?
                .checked_add(term1)?
                .checked_add(term2)?
                .checked_add(mul_div_many_ceil(
                    &[cap, w.checked_sub(x0.checked_mul(U256::from(2u64))?)?],
                    one18,
                )?)?
                .checked_add(fee);
        }
        return x
            .checked_add(mul_div_many_ceil(&[x, cap], one18)?)?
            .checked_add(fee);
    }

    if flav_b {
        if x <= p {
            let q2 = mul_div_many_ceil(&[x, f120s], bp)?;
            let t1 = mul_div_many_ceil(&[x, f140s], one18)?;
            let two_p = p.checked_mul(U256::from(2u64))?;
            let t2 = if two_p > x {
                mul_div_many_ceil(
                    &[q2, two_p.checked_sub(x)?],
                    U256::from(2u64).checked_mul(one18)?,
                )?
            } else {
                U256::ZERO
            };
            return x
                .checked_add(mul_div_many_ceil(&[b, t1.checked_add(t2)?], one18)?)?
                .checked_add(fee);
        }
        let s1 = mul_div_floor(p, f140s, one18)?;
        let s2 = mul_div_many_floor(
            &[p, k.checked_add(U256::from(1u64))?],
            U256::from(2u64).checked_mul(one18)?,
        )?;
        let bpart = mul_div_many_ceil(
            &[b, s1.checked_add(s2)?.checked_add(U256::from(2u64))?],
            one18,
        )?;
        let y = x.checked_sub(p)?;
        let q2y = mul_div_many_ceil(&[y, f120s], bp)?;
        return x
            .checked_add(bpart)?
            .checked_add(mul_div_many_ceil(&[y, f140s], one18)?)?
            .checked_add(mul_div_many_ceil(
                &[q2y, y],
                U256::from(2u64).checked_mul(one18)?,
            )?)?
            .checked_add(fee);
    }

    // flavour NB, non-clamped.
    let ks = cap.checked_sub(f140s).unwrap_or(U256::ZERO);
    let x0 = if cap.is_zero() || ks.is_zero() {
        U256::ZERO
    } else {
        mul_div_many_ceil(&[ks, bp], f120s)?
    };
    if x0 > p {
        let d0 = x0.checked_sub(p)?;
        if x > d0 {
            let c1 = mul_div_many_ceil(&[d0, f140s], one18)?;
            let q2d = mul_div_many_ceil(&[d0, f120s], bp)?;
            let c2 = mul_div_many_ceil(
                &[q2d, p.checked_add(x0)?],
                U256::from(2u64).checked_mul(one18)?,
            )?;
            let tail = mul_div_many_ceil(
                &[cap, p.checked_add(x)?.checked_sub(x0)?],
                one18,
            )?;
            return x.checked_add(c1)?.checked_add(c2)?.checked_add(tail)?.checked_add(fee);
        }
    }
    let q2 = mul_div_many_ceil(&[x, f120s], bp)?;
    x.checked_add(mul_div_many_ceil(&[x, f140s], one18)?)?
        .checked_add(mul_div_many_ceil(
            &[q2, p.checked_mul(U256::from(2u64))?.checked_add(x)?],
            U256::from(2u64).checked_mul(one18)?,
        )?)?
        .checked_add(fee)
}

/// Exact-in quote.
///
/// `zero_for_one=true` means token0 -> token1.  `None` means a denominator was
/// zero or an intermediate overflowed; the pool layer maps that to AMMError.
pub fn quote_exact_in(
    slot: &JoltSlot0,
    bal0: U256,
    bal1: U256,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<U256> {
    if amount_in.is_zero() || slot.x == 0 || bal0.is_zero() || bal1.is_zero() {
        return None;
    }
    // `f0 & 8` pools only quote their flavour-B direction; the venue reverts
    // the other direction with 0xc7eb3784 (see `direction_allowed`).
    if !direction_allowed(slot, bal0, bal1, zero_for_one) {
        return None;
    }
    quote_v10(slot, bal0, bal1, amount_in, zero_for_one)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propamms::jolt_prop::types::decode_jolt_slot0;
    use alloy::primitives::U256;
    use std::str::FromStr;

    fn slot(hex: &str) -> JoltSlot0 {
        decode_jolt_slot0(U256::from_str_radix(hex.trim_start_matches("0x"), 16).unwrap())
    }

    fn amt(x: u64) -> U256 {
        U256::from(x)
    }

    #[test]
    fn uni_usdc_current_vectors() {
        let s = slot("0xc7f1eb0ae20b210036b01201a7a97170354f03ae304493e0005dc0");
        let b0 = U256::from_str("4090972397230175185").unwrap();
        let b1 = U256::from_str("2895179798199").unwrap();
        assert_eq!(
            quote_exact_in(&s, b0, b1, amt(1_000_000), false).unwrap(),
            U256::from_str("219638051014983799").unwrap()
        );
        let token = pow10(18).unwrap();
        assert_eq!(
            quote_exact_in(&s, b0, b1, token, true).unwrap(),
            U256::from(4_545_762u64)
        );
    }

    #[test]
    fn dai_weth_current_vectors() {
        let s = slot("0x9326e3cda393190036b0029f2693329c1d2fdea9a0c493e0005dc0");
        let b0 = U256::from_str("511818311325756341589384").unwrap();
        let b1 = U256::from_str("410130371863003959107").unwrap();
        assert_eq!(
            quote_exact_in(&s, b0, b1, amt(1_000_000), false).unwrap(),
            U256::from(1_616_585_229u64)
        );
        let e18 = pow10(18).unwrap();
        assert_eq!(
            quote_exact_in(&s, b0, b1, e18, false).unwrap(),
            U256::from_str("1616615933686991367188").unwrap()
        );
    }

    #[test]
    fn wbtc_usdc_clamped_branch_vector() {
        let s = slot("0xb6b0853646bf130036b00eee305ac22c04b814b1f04493e0005dc0");
        let b0 = amt(42_957);
        let b1 = U256::from_str("2895179798199").unwrap();
        assert_eq!(
            quote_exact_in(&s, b0, b1, amt(1_000_000), false).unwrap(),
            amt(2005)
        );
    }

    #[test]
    fn uni_usdc_exact_out_vectors() {
        let s = slot("0x00cb03ea121efc210036b00451b4c17d34370a13a3203493e0005dc0");
        let b0 = U256::from_str("3311814828695771853").unwrap();
        let b1 = U256::from_str("864920169342").unwrap();
        assert_eq!(
            quote_exact_out(&s, b0, b1, U256::from(4_477_006u64), true).unwrap(),
            U256::from_str("999999830104345647").unwrap()
        );
        assert_eq!(
            quote_exact_out(&s, b0, b1, U256::from(1_000u64), true).unwrap(),
            U256::from_str("223363522879614").unwrap()
        );
        assert_eq!(
            quote_exact_out(&s, b0, b1, U256::from(400_000_000u64), true).unwrap(),
            U256::from_str("89345393181456439947").unwrap()
        );
    }

    #[test]
    fn f0_bit8_gates_on_flavour_b_not_direction() {
        // DAI/USDC at block 26762913 (Titan override word): token0=DAI.
        // flavour_B is the reverse (USDC->DAI) direction here, so the venue
        // reverts DAI->USDC with 0xc7eb3784 and quotes USDC->DAI.
        let s = slot("0x6b38a01b015af3107a400022000fa0000b273183683c758a9a904dbba0c35008");
        assert_eq!(s.f0 & 8, 8);
        let b0 = U256::from_str("370204981070422582460767").unwrap();
        let b1 = U256::from_str("635216171592").unwrap();
        assert!(
            quote_exact_in(&s, b0, b1, pow10(18).unwrap(), true).is_none(),
            "DAI->USDC must be gated (venue revert 0xc7eb3784)"
        );
        assert!(
            quote_exact_in(&s, b0, b1, amt(1_000_000), false).is_some(),
            "USDC->DAI is the flavour-B direction and must quote"
        );
        assert!(quote_exact_out(&s, b0, b1, amt(1_000_000), true).is_none());
        assert!(quote_exact_out(&s, b0, b1, amt(1_000), false).is_some());

        // USDC/USDT at the same block: f0&8 set too, but flavour_B is the
        // forward (USDC->USDT, token0=USDC) direction - the opposite gating
        // from DAI/USDC.  This proves the gate is flavour-based, not a fixed
        // token0->token1 rule.
        let s2 = slot("0x5adb1796b27316000fa0001b1d62a6a41075a9d7804dbba0c35008");
        assert_eq!(s2.f0 & 8, 8);
        let c0 = U256::from_str("635216171592").unwrap();
        let c1 = U256::from_str("2055859904263").unwrap();
        assert!(
            quote_exact_in(&s2, c0, c1, amt(1_000_000), true).is_some(),
            "USDC->USDT is the flavour-B direction and must quote"
        );
        assert!(
            quote_exact_in(&s2, c0, c1, amt(1_000_000), false).is_none(),
            "USDT->USDC must be gated (venue revert 0xc7eb3784)"
        );
    }

    /// On-chain `quoteExactOut` vectors for the f0&8 allowed direction
    /// (DAI/USDC at block 26762913, USDC->DAI, chain `quoteExactOut` outputs).
    #[test]
    fn f0_bit8_exact_out_chain_vectors() {
        let s = slot("0x5af3107a400022000fa0000b273183683c758a9a904dbba0c35008");
        let b0 = U256::from_str("370204981070422582460767").unwrap();
        let b1 = U256::from_str("635216171592").unwrap();
        assert_eq!(
            quote_exact_out(&s, b0, b1, pow10(18).unwrap(), false).unwrap(),
            U256::from(1_000_036u64)
        );
        assert_eq!(
            quote_exact_out(
                &s,
                b0,
                b1,
                U256::from_str("1000000000000000000000").unwrap(),
                false
            )
            .unwrap(),
            U256::from(1_000_035_276u64)
        );
        // Chain reverts 0xc7eb3784 for the opposite direction.
        assert!(quote_exact_out(&s, b0, b1, amt(1_000_000), true).is_none());
    }

    #[test]
    fn isqrt_and_ceil_sqrt() {
        assert_eq!(isqrt(U256::from(15u64)), U256::from(3u64));
        assert_eq!(isqrt(U256::from(16u64)), U256::from(4u64));
        assert_eq!(ceil_sqrt(U256::from(15u64)).unwrap(), U256::from(4u64));
        assert_eq!(ceil_sqrt(U256::from(16u64)).unwrap(), U256::from(4u64));
    }
}
