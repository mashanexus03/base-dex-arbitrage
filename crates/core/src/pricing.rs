//! Token prices in the reference token (WETH) from the pools we track,
//! used to value profits and gas, and to filter pools by liquidity.

use crate::amm::{Pool, PoolKind};
use alloy::primitives::{Address, U256};
use std::collections::HashMap;

pub fn to_f64(raw: U256, decimals: u8) -> f64 {
    let s = raw.to_string();
    s.parse::<f64>().unwrap_or(f64::MAX) / 10f64.powi(decimals as i32)
}

/// Spot price of token1 in token0 units of `p`, as a float (human units).
fn spot_1_in_0(p: &Pool) -> Option<f64> {
    match (&p.v3, p.kind) {
        (Some(s), PoolKind::UniV3) => {
            let sp = to_f64(s.sqrt_price_x96, 0) / 2f64.powi(96);
            // price = token1/token0 raw; convert to human, then invert for token0 per token1
            let raw_1_per_0 = sp * sp;
            let human_1_per_0 = raw_1_per_0 * 10f64.powi(p.decimals0 as i32 - p.decimals1 as i32);
            (human_1_per_0 > 0.0).then_some(1.0 / human_1_per_0)
        }
        _ => {
            if p.reserve0.is_zero() || p.reserve1.is_zero() {
                return None;
            }
            Some(to_f64(p.reserve0, p.decimals0) / to_f64(p.reserve1, p.decimals1))
        }
    }
}

/// Depth of `token` in the pool, in human units (reserve, or virtual reserve for V3).
fn depth(p: &Pool, token: Address) -> f64 {
    match &p.v3 {
        Some(s) => {
            let sp = to_f64(s.sqrt_price_x96, 0) / 2f64.powi(96);
            let l = s.liquidity as f64;
            if p.token0 == token {
                l / sp / 10f64.powi(p.decimals0 as i32)
            } else {
                l * sp / 10f64.powi(p.decimals1 as i32)
            }
        }
        None => {
            let (r, d) = if p.token0 == token {
                (p.reserve0, p.decimals0)
            } else {
                (p.reserve1, p.decimals1)
            };
            to_f64(r, d)
        }
    }
}

/// Price of every token reachable in one hop from `reference`, taken from the
/// deepest pool pairing it with `reference`. `reference` itself is 1.0.
pub fn prices_in(reference: Address, pools: &[Pool]) -> HashMap<Address, f64> {
    let mut best: HashMap<Address, (f64, f64)> = HashMap::new(); // token -> (depth of reference, price)
    for p in pools
        .iter()
        .filter(|p| p.is_live() && p.has_token(reference))
    {
        let other = p.other(reference);
        let Some(p10) = spot_1_in_0(p) else { continue };
        // price of `other` in `reference` units
        let price = if p.token0 == reference {
            p10
        } else {
            1.0 / p10
        };
        let d = depth(p, reference);
        if best.get(&other).is_none_or(|(bd, _)| d > *bd) {
            best.insert(other, (d, price));
        }
    }
    let mut out: HashMap<Address, f64> = best.into_iter().map(|(t, (_, px))| (t, px)).collect();
    out.insert(reference, 1.0);
    out
}

/// Total value locked in the pool, in reference units (None if a token has no price).
pub fn pool_liquidity(p: &Pool, prices: &HashMap<Address, f64>) -> Option<f64> {
    let v0 = depth(p, p.token0) * prices.get(&p.token0)?;
    let v1 = depth(p, p.token1) * prices.get(&p.token1)?;
    Some(v0 + v1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_from_deepest_pool() {
        let weth = Address::with_last_byte(1);
        let usdc = Address::with_last_byte(2);
        let mut shallow = Pool::new_cp(
            "a",
            Address::with_last_byte(10),
            PoolKind::UniV2,
            weth,
            usdc,
            30,
        );
        shallow.decimals1 = 6;
        shallow.reserve0 = U256::from(1u64) * U256::from(10u64).pow(U256::from(18u8)); // 1 WETH
        shallow.reserve1 = U256::from(5_000u64) * U256::from(1_000_000u64); // 5000 USDC
        let mut deep = shallow.clone();
        deep.address = Address::with_last_byte(11);
        deep.reserve0 = U256::from(100u64) * U256::from(10u64).pow(U256::from(18u8)); // 100 WETH
        deep.reserve1 = U256::from(300_000u64) * U256::from(1_000_000u64); // 300k USDC
        let prices = prices_in(weth, &[shallow, deep.clone()]);
        let usdc_in_weth = prices[&usdc];
        assert!((usdc_in_weth - 1.0 / 3000.0).abs() < 1e-12);
        let tvl = pool_liquidity(&deep, &prices).unwrap();
        assert!((tvl - 200.0).abs() < 1e-9);
    }
}
