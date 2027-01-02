//! Metric 本地数学用到的定宽辅助函数。
//!
//! 复刻 OpenZeppelin `Math.mulDiv` / `SignedMath.ceilDiv` 的舍入语义：
//! - `mul_div_floor`：512-bit 中间积，向下取整；
//! - `mul_div_ceil`：向上取整；
//! - `ONE_X64` / `ONE_X128`：Metric 价格/仓位定点基数。

use alloy::primitives::{U256, U512};

/// 2^64（Q64.64 的 1.0）。
pub(crate) const ONE_X64: U256 = U256::from_limbs([0, 1, 0, 0]);
/// 2^128。
pub(crate) const ONE_X128: U256 = U256::from_limbs([0, 0, 1, 0]);

fn mul_div(a: U256, b: U256, d: U256, ceil: bool) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    let num = U512::from(a) * U512::from(b);
    let (mut q, r) = num.div_rem(U512::from(d));
    if ceil && !r.is_zero() {
        q += U512::from(1u64);
    }
    if q > U512::from(U256::MAX) {
        return None;
    }
    let bytes = q.to_le_bytes::<64>();
    Some(U256::from_le_slice(&bytes[..32]))
}

pub(crate) fn mul_div_floor(a: U256, b: U256, d: U256) -> Option<U256> {
    mul_div(a, b, d, false)
}

pub(crate) fn mul_div_ceil(a: U256, b: U256, d: U256) -> Option<U256> {
    mul_div(a, b, d, true)
}

/// `(a + b - 1) / b`，避免先加后溢出。
pub(crate) fn div_ceil(a: U256, b: U256) -> Option<U256> {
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

/// 整数平方根（floor），Newton 迭代；等价于 Solidity `Math.sqrt`。
pub(crate) fn isqrt(n: U256) -> U256 {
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

/// Solidity `int256` 的 `SignedMath.ceilDiv(a, b)`（b>0，向 +∞ 舍入）。
///
/// 参数用 `I256` 的 raw U256 表示（two's complement）。负号时向零取整等价于
/// 正数相除后取负再按余数调整；这里直接按 Solidity 的定义实现。
pub(crate) fn signed_ceil_div(
    a: alloy::primitives::I256,
    b: U256,
) -> Option<alloy::primitives::I256> {
    if b.is_zero() {
        return None;
    }
    let b_i = alloy::primitives::I256::try_from(b).ok()?;
    let q = a / b_i;
    let r = a % b_i;
    // Solidity: if remainder != 0 && (a ^ b) >= 0 -> quotient += 1
    // I256 没有 XOR，按符号判断等价：a 与 b 同号（b>0 → a>=0）。
    if !r.is_zero() && !a.is_negative() {
        q.checked_add(alloy::primitives::I256::try_from(1i64).ok()?)
    } else {
        Some(q)
    }
}
