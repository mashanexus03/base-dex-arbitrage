// SPDX-License-Identifier: GPL-2.0-or-later
//! Uniswap V3 concentrated-liquidity math, ported from v3-core
//! (TickMath, SqrtPriceMath, SwapMath, FullMath, TickBitmap stepping).
//!
//! The swap loop steps word by word through the tick bitmap exactly like the
//! pool does, so intermediate rounding (and therefore the output) matches.
//! Only ticks inside the indexed window are known; a swap that would leave
//! the window returns `None` instead of guessing.

use alloy::primitives::{ruint::UintTryFrom, U256, U512};
use std::collections::BTreeMap;

pub const MIN_TICK: i32 = -887272;
pub const MAX_TICK: i32 = 887272;
const FEE_DENOMINATOR: u64 = 1_000_000;

pub fn min_sqrt_ratio() -> U256 {
    U256::from(4295128739u64)
}

pub fn max_sqrt_ratio() -> U256 {
    U256::from_str_radix("1461446703485210103287273052203988822378723970342", 10).unwrap()
}

fn q96() -> U256 {
    U256::from(1u8) << 96usize
}

/// Liquidity data for one initialized tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickInfo {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
}

/// Concentrated-liquidity pool state.
#[derive(Debug, Clone)]
pub struct V3State {
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
    pub tick_spacing: i32,
    /// Initialized ticks inside [window_lo, window_hi].
    pub ticks: BTreeMap<i32, TickInfo>,
    pub window_lo: i32,
    pub window_hi: i32,
}

// ---------------------------------------------------------------- FullMath

fn mul_div(a: U256, b: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    let r = U512::from(a) * U512::from(b) / U512::from(d);
    U256::uint_try_from(r).ok()
}

fn mul_div_rounding_up(a: U256, b: U256, d: U256) -> Option<U256> {
    if d.is_zero() {
        return None;
    }
    let p = U512::from(a) * U512::from(b);
    let dd = U512::from(d);
    let mut r = p / dd;
    if !(p % dd).is_zero() {
        r += U512::from(1u8);
    }
    U256::uint_try_from(r).ok()
}

fn div_rounding_up(a: U256, b: U256) -> U256 {
    let q = a / b;
    if (a % b).is_zero() {
        q
    } else {
        q + U256::from(1u8)
    }
}

// ---------------------------------------------------------------- TickMath

/// TickMath.getSqrtRatioAtTick.
pub fn sqrt_ratio_at_tick(tick: i32) -> Option<U256> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return None;
    }
    let abs = tick.unsigned_abs();
    let h = |s: &str| U256::from_str_radix(s, 16).unwrap();
    let mut ratio = if abs & 0x1 != 0 {
        h("fffcb933bd6fad37aa2d162d1a594001")
    } else {
        h("100000000000000000000000000000000")
    };
    const STEPS: [(u32, &str); 19] = [
        (0x2, "fff97272373d413259a46990580e213a"),
        (0x4, "fff2e50f5f656932ef12357cf3c7fdcc"),
        (0x8, "ffe5caca7e10e4e61c3624eaa0941cd0"),
        (0x10, "ffcb9843d60f6159c9db58835c926644"),
        (0x20, "ff973b41fa98c081472e6896dfb254c0"),
        (0x40, "ff2ea16466c96a3843ec78b326b52861"),
        (0x80, "fe5dee046a99a2a811c461f1969c3053"),
        (0x100, "fcbe86c7900a88aedcffc83b479aa3a4"),
        (0x200, "f987a7253ac413176f2b074cf7815e54"),
        (0x400, "f3392b0822b70005940c7a398e4b70f3"),
        (0x800, "e7159475a2c29b7443b29c7fa6e889d9"),
        (0x1000, "d097f3bdfd2022b8845ad8f792aa5825"),
        (0x2000, "a9f746462d870fdf8a65dc1f90e061e5"),
        (0x4000, "70d869a156d2a1b890bb3df62baf32f7"),
        (0x8000, "31be135f97d08fd981231505542fcfa6"),
        (0x10000, "9aa508b5b7a84e1c677de54f3e99bc9"),
        (0x20000, "5d6af8dedb81196699c329225ee604"),
        (0x40000, "2216e584f5fa1ea926041bedfe98"),
        (0x80000, "48a170391f7dc42444e8fa2"),
    ];
    for (bit, k) in STEPS {
        if abs & bit != 0 {
            ratio = (ratio * h(k)) >> 128usize;
        }
    }
    if tick > 0 {
        ratio = U256::MAX / ratio;
    }
    let low_mask = (U256::from(1u8) << 32usize) - U256::from(1u8);
    Some(
        (ratio >> 32usize)
            + if (ratio & low_mask).is_zero() {
                U256::ZERO
            } else {
                U256::from(1u8)
            },
    )
}

// ---------------------------------------------------------------- SqrtPriceMath

fn amount0_delta(mut a: U256, mut b: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    if a.is_zero() {
        return None;
    }
    let n1 = U256::from(liquidity) << 96usize;
    let n2 = b - a;
    if round_up {
        Some(div_rounding_up(mul_div_rounding_up(n1, n2, b)?, a))
    } else {
        Some(mul_div(n1, n2, b)? / a)
    }
}

fn amount1_delta(mut a: U256, mut b: U256, liquidity: u128, round_up: bool) -> Option<U256> {
    if a > b {
        std::mem::swap(&mut a, &mut b);
    }
    if round_up {
        mul_div_rounding_up(U256::from(liquidity), b - a, q96())
    } else {
        mul_div(U256::from(liquidity), b - a, q96())
    }
}

fn next_sqrt_price_from_amount0_rounding_up(
    p: U256,
    liquidity: u128,
    amount: U256,
) -> Option<U256> {
    if amount.is_zero() {
        return Some(p);
    }
    let n1 = U256::from(liquidity) << 96usize;
    let (product, overflow) = amount.overflowing_mul(p);
    if !overflow && product / amount == p {
        let (denominator, of2) = n1.overflowing_add(product);
        if !of2 && denominator >= n1 {
            return mul_div_rounding_up(n1, p, denominator);
        }
    }
    Some(div_rounding_up(n1, (n1 / p).checked_add(amount)?))
}

fn next_sqrt_price_from_amount1_rounding_down(
    p: U256,
    liquidity: u128,
    amount: U256,
) -> Option<U256> {
    let u160_max = (U256::from(1u8) << 160usize) - U256::from(1u8);
    let quotient = if amount <= u160_max {
        (amount << 96usize) / U256::from(liquidity)
    } else {
        mul_div(amount, q96(), U256::from(liquidity))?
    };
    p.checked_add(quotient)
}

fn next_sqrt_price_from_input(
    p: U256,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
) -> Option<U256> {
    if p.is_zero() || liquidity == 0 {
        return None;
    }
    if zero_for_one {
        next_sqrt_price_from_amount0_rounding_up(p, liquidity, amount_in)
    } else {
        next_sqrt_price_from_amount1_rounding_down(p, liquidity, amount_in)
    }
}

// ---------------------------------------------------------------- SwapMath (exact input)

struct Step {
    sqrt_next: U256,
    amount_in: U256,
    amount_out: U256,
    fee_amount: U256,
}

fn compute_swap_step(
    current: U256,
    target: U256,
    liquidity: u128,
    remaining: U256,
    fee_pips: u32,
) -> Option<Step> {
    let zero_for_one = current >= target;
    let fee = U256::from(fee_pips);
    let denom = U256::from(FEE_DENOMINATOR);
    let remaining_less_fee = mul_div(remaining, denom - fee, denom)?;
    let mut amount_in = if zero_for_one {
        amount0_delta(target, current, liquidity, true)?
    } else {
        amount1_delta(current, target, liquidity, true)?
    };
    let sqrt_next = if remaining_less_fee >= amount_in {
        target
    } else {
        next_sqrt_price_from_input(current, liquidity, remaining_less_fee, zero_for_one)?
    };
    let max = target == sqrt_next;
    let amount_out = if zero_for_one {
        if !max {
            amount_in = amount0_delta(sqrt_next, current, liquidity, true)?;
        }
        amount1_delta(sqrt_next, current, liquidity, false)?
    } else {
        if !max {
            amount_in = amount1_delta(current, sqrt_next, liquidity, true)?;
        }
        amount0_delta(current, sqrt_next, liquidity, false)?
    };
    let fee_amount = if sqrt_next != target {
        remaining - amount_in
    } else {
        mul_div_rounding_up(amount_in, fee, denom - fee)?
    };
    Some(Step {
        sqrt_next,
        amount_in,
        amount_out,
        fee_amount,
    })
}

// ---------------------------------------------------------------- Pool swap

impl V3State {
    /// TickBitmap.nextInitializedTickWithinOneWord, against the indexed ticks.
    /// Returns None if the answer depends on ticks outside the indexed window.
    fn next_tick_within_word(&self, tick: i32, lte: bool) -> Option<(i32, bool)> {
        let s = self.tick_spacing;
        let mut compressed = tick.div_euclid(s);
        if lte {
            let bit_pos = compressed.rem_euclid(256);
            let word_lo = (compressed - bit_pos) * s;
            let here = compressed * s;
            if word_lo < self.window_lo && self.window_lo > MIN_TICK {
                return None;
            }
            match self
                .ticks
                .range(word_lo..=here)
                .next_back()
                .filter(|(_, i)| i.liquidity_gross > 0)
            {
                Some((&t, _)) => Some((t, true)),
                None => Some((word_lo, false)),
            }
        } else {
            compressed += 1;
            let bit_pos = compressed.rem_euclid(256);
            let start = compressed * s;
            let word_hi = (compressed + (255 - bit_pos)) * s;
            if word_hi > self.window_hi && self.window_hi < MAX_TICK {
                return None;
            }
            match self
                .ticks
                .range(start..=word_hi)
                .next()
                .filter(|(_, i)| i.liquidity_gross > 0)
            {
                Some((&t, _)) => Some((t, true)),
                None => Some((word_hi, false)),
            }
        }
    }

    /// Exact-input swap output, as UniswapV3Pool.swap would compute it.
    pub fn amount_out(&self, zero_for_one: bool, amount_in: U256, fee_pips: u32) -> Option<U256> {
        let limit = if zero_for_one {
            min_sqrt_ratio() + U256::from(1u8)
        } else {
            max_sqrt_ratio() - U256::from(1u8)
        };
        let mut price = self.sqrt_price_x96;
        let mut tick = self.tick;
        let mut liquidity = self.liquidity;
        let mut remaining = amount_in;
        let mut out = U256::ZERO;

        let mut guard = 0;
        while !remaining.is_zero() && price != limit {
            guard += 1;
            if guard > 10_000 {
                return None;
            }
            let (next, initialized) = self.next_tick_within_word(tick, zero_for_one)?;
            let next = next.clamp(MIN_TICK, MAX_TICK);
            let price_at_next = sqrt_ratio_at_tick(next)?;
            let target = if (zero_for_one && price_at_next < limit)
                || (!zero_for_one && price_at_next > limit)
            {
                limit
            } else {
                price_at_next
            };
            let step = compute_swap_step(price, target, liquidity, remaining, fee_pips)?;
            remaining = remaining.checked_sub(step.amount_in + step.fee_amount)?;
            out += step.amount_out;
            if step.sqrt_next == price_at_next {
                if initialized {
                    let net = self.ticks.get(&next).map(|i| i.liquidity_net).unwrap_or(0);
                    let net = if zero_for_one { -net } else { net };
                    liquidity = if net < 0 {
                        liquidity.checked_sub(net.unsigned_abs())?
                    } else {
                        liquidity.checked_add(net as u128)?
                    };
                }
                tick = if zero_for_one { next - 1 } else { next };
            } else {
                // Price stopped inside a tick range: with exact input, remaining is now zero.
                break;
            }
            price = step.sqrt_next;
        }
        Some(out)
    }

    /// The inputs that end a swap exactly on each of the next `n` initialized
    /// ticks. Used to check quotes where rounding and tick crossing matter
    /// most; trading does not use it.
    pub fn boundary_inputs(&self, zero_for_one: bool, fee_pips: u32, n: usize) -> Vec<U256> {
        let (mut price, mut tick, mut liquidity) = (self.sqrt_price_x96, self.tick, self.liquidity);
        let plenty = U256::from(1u8) << 200usize;
        let mut total = U256::ZERO;
        let mut out = Vec::new();
        for _ in 0..1_000 {
            if out.len() >= n || liquidity == 0 {
                break;
            }
            let Some((next, initialized)) = self.next_tick_within_word(tick, zero_for_one) else {
                break;
            };
            let Some(target) = sqrt_ratio_at_tick(next.clamp(MIN_TICK, MAX_TICK)) else {
                break;
            };
            let Some(step) = compute_swap_step(price, target, liquidity, plenty, fee_pips) else {
                break;
            };
            if step.sqrt_next != target {
                break;
            }
            total += step.amount_in + step.fee_amount;
            if initialized {
                out.push(total);
                let net = self.ticks.get(&next).map_or(0, |i| i.liquidity_net);
                let net = if zero_for_one { -net } else { net };
                let Some(l) = liquidity.checked_add_signed(net) else {
                    break;
                };
                liquidity = l;
            }
            tick = if zero_for_one { next - 1 } else { next };
            price = step.sqrt_next;
        }
        out
    }

    /// Apply a Mint (positive) or Burn (negative) of `amount` liquidity over [lower, upper).
    pub fn apply_liquidity(&mut self, lower: i32, upper: i32, amount: i128) {
        for (t, net_sign) in [(lower, 1i128), (upper, -1i128)] {
            if t < self.window_lo || t > self.window_hi {
                continue;
            }
            let e = self.ticks.entry(t).or_default();
            e.liquidity_gross = (e.liquidity_gross as i128 + amount).max(0) as u128;
            e.liquidity_net += net_sign * amount;
            if e.liquidity_gross == 0 {
                self.ticks.remove(&t);
            }
        }
        if lower <= self.tick && self.tick < upper {
            self.liquidity = (self.liquidity as i128 + amount).max(0) as u128;
        }
    }

    /// True when the current tick is close enough to the window edge that it should be re-indexed.
    pub fn near_window_edge(&self) -> bool {
        let margin = self.tick_spacing * 256;
        self.tick - self.window_lo < margin || self.window_hi - self.tick < margin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors produced by running Uniswap v3-core's own TickMath and SwapMath
    /// (compiled with solc 0.7.6) in an EVM. See tests/fixtures/README.md.
    fn reference() -> serde_json::Value {
        serde_json::from_str(include_str!("../tests/fixtures/reference_vectors.json")).unwrap()
    }

    fn big(v: &serde_json::Value) -> U256 {
        U256::from_str_radix(v.as_str().unwrap(), 10).unwrap()
    }

    #[test]
    fn boundary_inputs_end_exactly_on_ticks() {
        let mut s = V3State {
            sqrt_price_x96: U256::from(1u8) << 96usize,
            tick: 0,
            liquidity: 0,
            tick_spacing: 10,
            ticks: BTreeMap::new(),
            window_lo: -12_800,
            window_hi: 12_800,
        };
        s.apply_liquidity(-600, 600, 10i128.pow(24));
        s.apply_liquidity(-100, 100, 10i128.pow(23));
        for zero_for_one in [true, false] {
            let at = s.boundary_inputs(zero_for_one, 500, 5);
            assert_eq!(at.len(), 2, "two initialized ticks each way");
            assert!(at[0] < at[1]);
            // One unit less stays short of the tick; more goes past it.
            let out = |x: U256| s.amount_out(zero_for_one, x, 500).unwrap();
            assert!(out(at[0] - U256::from(1u8)) <= out(at[0]));
            assert!(out(at[0] * U256::from(2u8)) > out(at[0]));
        }
    }

    #[test]
    fn tick_math_matches_uniswap_reference() {
        let r = reference();
        let vectors = r["ticks"].as_array().unwrap();
        assert!(vectors.len() >= 300);
        for v in vectors {
            let t = v["tick"].as_i64().unwrap() as i32;
            assert_eq!(sqrt_ratio_at_tick(t).unwrap(), big(&v["sqrt"]), "tick {t}");
        }
    }

    #[test]
    fn swap_step_matches_uniswap_reference() {
        let r = reference();
        let vectors = r["steps"].as_array().unwrap();
        assert!(vectors.len() >= 400);
        for (i, v) in vectors.iter().enumerate() {
            let liquidity: u128 = v["liquidity"].as_str().unwrap().parse().unwrap();
            let step = compute_swap_step(
                big(&v["current"]),
                big(&v["target"]),
                liquidity,
                big(&v["remaining"]),
                v["fee"].as_u64().unwrap() as u32,
            )
            .unwrap_or_else(|| panic!("vector {i}: no result"));
            let e = &v["result"];
            assert_eq!(
                step.sqrt_next,
                big(&e["sqrt_next"]),
                "vector {i}: sqrt_next"
            );
            assert_eq!(
                step.amount_in,
                big(&e["amount_in"]),
                "vector {i}: amount_in"
            );
            assert_eq!(
                step.amount_out,
                big(&e["amount_out"]),
                "vector {i}: amount_out"
            );
            assert_eq!(
                step.fee_amount,
                big(&e["fee_amount"]),
                "vector {i}: fee_amount"
            );
        }
    }

    /// Full swaps through a real UniswapV3Pool (several overlapping positions, so
    /// most swaps cross initialized ticks and many drain every range) compared
    /// with the local simulator fed the same pool state.
    #[test]
    fn multi_tick_swaps_match_real_pool() {
        let r = reference();
        let cases = r["v3_swaps"].as_array().unwrap();
        assert!(cases.len() >= 60);
        let mut crossed = 0;
        for (i, c) in cases.iter().enumerate() {
            let mut ticks = BTreeMap::new();
            for t in c["ticks"].as_array().unwrap() {
                ticks.insert(
                    t["tick"].as_i64().unwrap() as i32,
                    TickInfo {
                        liquidity_gross: t["gross"].as_str().unwrap().parse().unwrap(),
                        liquidity_net: t["net"].as_str().unwrap().parse().unwrap(),
                    },
                );
            }
            let state = V3State {
                sqrt_price_x96: big(&c["sqrt_price_x96"]),
                tick: c["tick"].as_i64().unwrap() as i32,
                liquidity: c["liquidity"].as_str().unwrap().parse().unwrap(),
                tick_spacing: c["tick_spacing"].as_i64().unwrap() as i32,
                ticks,
                window_lo: MIN_TICK,
                window_hi: MAX_TICK,
            };
            let zfo = c["zero_for_one"].as_bool().unwrap();
            let got =
                state.amount_out(zfo, big(&c["amount_in"]), c["fee"].as_u64().unwrap() as u32);
            assert_eq!(got, Some(big(&c["amount_out"])), "case {i}");
            if c["amount_used"] != c["amount_in"] || state.liquidity == 0 {
                crossed += 1;
            }
        }
        assert!(
            crossed > 10,
            "expected many cases that cross or exhaust ranges"
        );
    }

    #[test]
    fn tick_math_known_values() {
        assert_eq!(sqrt_ratio_at_tick(0).unwrap(), q96());
        assert_eq!(sqrt_ratio_at_tick(MIN_TICK).unwrap(), min_sqrt_ratio());
        assert_eq!(sqrt_ratio_at_tick(MAX_TICK).unwrap(), max_sqrt_ratio());
        // sqrt(1.0001) * 2^96, rounded up by the >>32 rounding.
        assert_eq!(
            sqrt_ratio_at_tick(1).unwrap(),
            U256::from_str_radix("79232123823359799118286999568", 10).unwrap()
        );
        assert!(sqrt_ratio_at_tick(MAX_TICK + 1).is_none());
    }

    #[test]
    fn tick_math_tracks_float_closely() {
        for t in [
            -500_000, -200_000, -50_000, -1234, -1, 2, 777, 60_000, 300_000, 700_000,
        ] {
            let exact = sqrt_ratio_at_tick(t).unwrap();
            let approx = 1.0001f64.powf(t as f64 / 2.0) * 2f64.powi(96);
            let e: f64 = exact.to_string().parse().unwrap();
            assert!(
                ((e - approx) / approx).abs() < 1e-9,
                "tick {t}: {e} vs {approx}"
            );
        }
    }

    /// One full-range position: the swap must match constant-product math
    /// with virtual reserves (up to rounding).
    fn full_range_pool(liquidity: u128, spacing: i32) -> V3State {
        let lo = (MIN_TICK / spacing) * spacing;
        let hi = (MAX_TICK / spacing) * spacing;
        let mut ticks = BTreeMap::new();
        ticks.insert(
            lo,
            TickInfo {
                liquidity_gross: liquidity,
                liquidity_net: liquidity as i128,
            },
        );
        ticks.insert(
            hi,
            TickInfo {
                liquidity_gross: liquidity,
                liquidity_net: -(liquidity as i128),
            },
        );
        V3State {
            sqrt_price_x96: q96(),
            tick: 0,
            liquidity,
            tick_spacing: spacing,
            ticks,
            window_lo: MIN_TICK,
            window_hi: MAX_TICK,
        }
    }

    #[test]
    fn small_swap_at_price_one_loses_only_fee() {
        let s = full_range_pool(1_000_000_000_000_000_000_000, 60);
        let a = U256::from(1_000_000_000_000_000u64); // tiny vs liquidity
        let out0 = s.amount_out(true, a, 3000).unwrap();
        let out1 = s.amount_out(false, a, 3000).unwrap();
        let expected = a * U256::from(997u64) / U256::from(1000u64);
        // Fee plus price impact of about amount/liquidity (1e-6 here).
        for out in [out0, out1] {
            assert!(
                out <= expected && out + expected / U256::from(100_000u64) >= expected,
                "{out} vs {expected}"
            );
        }
    }

    #[test]
    fn crossing_into_empty_range_stops_output() {
        // Liquidity only in [-600, 600): a huge swap drains that range and gets no more.
        let mut s = full_range_pool(0, 60);
        s.ticks.clear();
        s.liquidity = 1_000_000_000_000_000_000;
        s.ticks.insert(
            -600,
            TickInfo {
                liquidity_gross: s.liquidity,
                liquidity_net: s.liquidity as i128,
            },
        );
        s.ticks.insert(
            600,
            TickInfo {
                liquidity_gross: s.liquidity,
                liquidity_net: -(s.liquidity as i128),
            },
        );
        let small = s
            .amount_out(true, U256::from(10u64).pow(U256::from(15u8)), 3000)
            .unwrap();
        let huge = s
            .amount_out(true, U256::from(10u64).pow(U256::from(24u8)), 3000)
            .unwrap();
        let huger = s
            .amount_out(true, U256::from(10u64).pow(U256::from(26u8)), 3000)
            .unwrap();
        assert!(small > U256::ZERO);
        assert_eq!(huge, huger, "output should be capped by the range's token1");
    }

    #[test]
    fn leaving_the_indexed_window_is_unknown() {
        let mut s = full_range_pool(1_000_000_000_000_000_000, 60);
        s.window_lo = -60 * 300;
        s.window_hi = 60 * 300;
        s.ticks.clear();
        let r = s.amount_out(true, U256::from(10u64).pow(U256::from(30u8)), 3000);
        assert!(r.is_none());
    }

    #[test]
    fn mint_and_burn_update_state() {
        let mut s = full_range_pool(1000, 60);
        s.apply_liquidity(-120, 120, 500);
        assert_eq!(s.liquidity, 1500);
        assert_eq!(s.ticks[&-120].liquidity_net, 500);
        assert_eq!(s.ticks[&120].liquidity_net, -500);
        s.apply_liquidity(-120, 120, -500);
        assert_eq!(s.liquidity, 1000);
        assert!(!s.ticks.contains_key(&-120));
    }
}
