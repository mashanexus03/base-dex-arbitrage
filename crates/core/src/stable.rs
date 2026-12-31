// SPDX-License-Identifier: GPL-3.0-or-later
//! Aerodrome (Velodrome v2) stable-pool curve: x³y + y³x = k.
//!
//! A line-by-line port of `Pool._k`, `_f`, `_d`, `_get_y` and the stable
//! branch of `_getAmountOut`, including the contract's quirks (for example
//! `_get_y` calling the decimal-scaling `_k`), so results match on-chain.

use alloy::primitives::U256;

fn e18() -> U256 {
    U256::from(1_000_000_000_000_000_000u64)
}

fn pow10(decimals: u8) -> U256 {
    U256::from(10u8).pow(U256::from(decimals))
}

/// `x * y / 1e18`, refusing like the contract when the product does not fit.
/// (`U256`'s own `*` and `+` wrap silently; Solidity 0.8 reverts.)
fn mul(x: U256, y: U256) -> Option<U256> {
    Some(x.checked_mul(y)? / e18())
}

/// (x * y) * (x² + y²), in 1e18 units. None: the contract overflows.
fn f(x: U256, y: U256) -> Option<U256> {
    mul(mul(x, y)?, mul(x, x)?.checked_add(mul(y, y)?)?)
}

/// `_k` for a stable pool, with raw reserves.
fn k(x: U256, y: U256, dec_x: U256, dec_y: U256) -> Option<U256> {
    f(x.checked_mul(e18())? / dec_x, y.checked_mul(e18())? / dec_y)
}

fn d(x0: U256, y: U256) -> Option<U256> {
    let three = U256::from(3u8).checked_mul(x0)?;
    mul(three, mul(y, y)?)?.checked_add(mul(mul(x0, x0)?, x0)?)
}

/// `_get_y`: Newton's method for y given x0 and the invariant.
/// `dec0`/`dec1` are the pool's token0/token1 decimal multipliers, used by the `_k` quirk
/// (the contract calls the decimal-scaling `_k` on already-scaled values here, which
/// overflows for 6-decimal tokens: the pool then refuses that one size).
fn get_y(x0: U256, xy: U256, mut y: U256, dec0: U256, dec1: U256) -> Option<U256> {
    let one = U256::from(1u8);
    for _ in 0..255 {
        let kk = f(x0, y)?;
        let step = |gap: U256| gap.checked_mul(e18())?.checked_div(d(x0, y)?);
        if kk < xy {
            let mut dy = step(xy - kk)?;
            if dy.is_zero() {
                let up = y.checked_add(one)?;
                if k(x0, up, dec0, dec1)? > xy {
                    return Some(up);
                }
                dy = one;
            }
            y = y.checked_add(dy)?;
        } else {
            let mut dy = step(kk - xy)?;
            if dy.is_zero() {
                if kk == xy || f(x0, y.checked_sub(one)?)? < xy {
                    return Some(y);
                }
                dy = one;
            }
            y = y.checked_sub(dy)?;
        }
    }
    None // the contract reverts with "!y"
}

/// Stable-curve output for `amount_in_after_fee` (fee already removed, as the pool does).
/// Mirrors the stable branch of `Pool._getAmountOut`; reserves and decimals are in
/// pool order (token0, token1) and `zero_for_one` gives the direction.
/// None: the contract reverts, so no swap of this size is possible.
pub fn amount_out(
    amount_in_after_fee: U256,
    reserve0: U256,
    reserve1: U256,
    decimals0: u8,
    decimals1: u8,
    zero_for_one: bool,
) -> Option<U256> {
    if amount_in_after_fee.is_zero() || reserve0.is_zero() || reserve1.is_zero() {
        return Some(U256::ZERO);
    }
    let one = e18();
    let (dec0, dec1) = (pow10(decimals0), pow10(decimals1));
    let xy = k(reserve0, reserve1, dec0, dec1)?;
    let r0 = reserve0.checked_mul(one)? / dec0;
    let r1 = reserve1.checked_mul(one)? / dec1;
    let (ra, rb, dec_in, dec_out) = if zero_for_one {
        (r0, r1, dec0, dec1)
    } else {
        (r1, r0, dec1, dec0)
    };
    let a_in = amount_in_after_fee.checked_mul(one)? / dec_in;
    let y = rb.checked_sub(get_y(a_in.checked_add(ra)?, xy, rb, dec0, dec1)?)?;
    Some(y.checked_mul(dec_out)? / one)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors produced by running Aerodrome's own Pool.sol stable functions
    /// (_k, _f, _d, _get_y, _getAmountOut) in an EVM, across 6/8/18-decimal pairs.
    #[test]
    fn matches_aerodrome_reference() {
        let r: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/reference_vectors.json")).unwrap();
        let vectors = r["stable"].as_array().unwrap();
        assert!(vectors.len() >= 400);
        let big = |v: &serde_json::Value| U256::from_str_radix(v.as_str().unwrap(), 10).unwrap();
        for (i, v) in vectors.iter().enumerate() {
            let got = amount_out(
                big(&v["amount_in"]),
                big(&v["reserve0"]),
                big(&v["reserve1"]),
                v["decimals0"].as_u64().unwrap() as u8,
                v["decimals1"].as_u64().unwrap() as u8,
                v["zero_for_one"].as_bool().unwrap(),
            );
            assert_eq!(got, Some(big(&v["out"])), "vector {i}: {v}");
        }
    }

    /// Answers of Aerodrome's own Pool contract on a local chain: 18.78 DAI
    /// against 70,979.74 USDC, 0.05% fee. In between two sizes it quotes, its
    /// `_k` overflows and it reverts; so must we, not wrap and make up a price.
    #[test]
    fn refuses_the_sizes_at_which_the_contract_overflows() {
        let (r0, r1) = (
            U256::from(18_776_509_728_762_757_120u128),
            U256::from(70_979_740_443u64),
        );
        for (amount_in, out) in [
            (18_776_509_728_762u64, Some(23_648u64)),
            (18_776_509_728_762_757, None),
            (375_530_194_575_255_142, Some(466_755_150)),
        ] {
            let net = U256::from(amount_in - amount_in * 5 / 10_000);
            assert_eq!(amount_out(net, r0, r1, 18, 6, true), out.map(U256::from));
        }
    }

    #[test]
    fn balanced_stable_pool_is_near_one_to_one() {
        // 1,000,000 USDC (6 dp) vs 1,000,000 of an 18 dp dollar token.
        let r_in = U256::from(1_000_000_000_000u64);
        let r_out = U256::from(1_000_000u64) * e18();
        let out = amount_out(U256::from(1_000_000_000u64), r_in, r_out, 6, 18, true).unwrap(); // 1,000 in
        let out_units = out / U256::from(1_000_000_000_000u64); // to 1e6 precision
                                                                // Stable curve: ~1:1 for small trades relative to depth.
        assert!(
            out_units > U256::from(999_000_000u64) && out_units <= U256::from(1_000_000_000u64),
            "{out_units}"
        );
    }

    #[test]
    fn output_is_monotonic_and_bounded() {
        let r = U256::from(5_000_000u64) * e18();
        let mut last = U256::ZERO;
        for i in 1..20u64 {
            let out =
                amount_out(U256::from(i * 100_000) * e18(), r, r, 18, 18, i % 2 == 0).unwrap();
            assert!(out > last);
            assert!(out < r);
            last = out;
        }
    }
}
