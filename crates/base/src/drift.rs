//! Drift check: compare the bot's copy of a pool with the chain at one block.
//!
//! It runs only after a simulation reverted although our math predicted a
//! profit. If the pool state the math used differs from the chain at that
//! block, the failure came from stale data (a missed or late event), not from
//! the AMM math, and the pool is re-read at once.
//!
//! Only the state that every swap uses is compared: reserves for V2 and
//! Aerodrome, and price, active liquidity and tick for V3. A difference only
//! in a V3 pool's tick map is not detected here; the re-read fixes that too.

use crate::bindings::*;
use alloy::eips::BlockId;
use alloy::primitives::U256;
use alloy::providers::DynProvider;
use anyhow::{Context, Result};
use arb_core::amm::{Pool, PoolKind};

/// The part of a pool's state that every swap depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreState {
    Reserves {
        reserve0: U256,
        reserve1: U256,
    },
    V3 {
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
}

/// The bot's copy (None for a V3 pool whose state was never read).
pub fn model_core(pool: &Pool) -> Option<CoreState> {
    match pool.kind {
        PoolKind::UniV3 => pool.v3.as_ref().map(|s| CoreState::V3 {
            sqrt_price_x96: s.sqrt_price_x96,
            liquidity: s.liquidity,
            tick: s.tick,
        }),
        _ => Some(CoreState::Reserves {
            reserve0: pool.reserve0,
            reserve1: pool.reserve1,
        }),
    }
}

/// The chain's state after `block`.
pub async fn chain_core(provider: &DynProvider, pool: &Pool, block: u64) -> Result<CoreState> {
    let at = BlockId::number(block);
    Ok(match pool.kind {
        PoolKind::UniV2 => {
            let r = IUniswapV2Pair::new(pool.address, provider)
                .getReserves()
                .block(at)
                .call()
                .await
                .context("getReserves")?;
            CoreState::Reserves {
                reserve0: U256::from(r.reserve0),
                reserve1: U256::from(r.reserve1),
            }
        }
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => {
            let r = IAerodromePool::new(pool.address, provider)
                .getReserves()
                .block(at)
                .call()
                .await
                .context("getReserves")?;
            CoreState::Reserves {
                reserve0: r.reserve0,
                reserve1: r.reserve1,
            }
        }
        PoolKind::UniV3 => {
            let c = IUniswapV3Pool::new(pool.address, provider);
            let slot0 = c.slot0().block(at).call().await.context("slot0")?;
            let liquidity = c.liquidity().block(at).call().await.context("liquidity")?;
            CoreState::V3 {
                sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                liquidity,
                tick: slot0.tick.as_i32(),
            }
        }
    })
}

fn f(x: U256) -> f64 {
    f64::from(x)
}

/// Relative difference of b against a, in basis points (0 when a is 0).
fn bps(a: f64, b: f64) -> f64 {
    if a == 0.0 {
        0.0
    } else {
        (a / b - 1.0) * 1e4
    }
}

/// What differs between the bot's copy and the chain, in plain words; None if
/// they are identical. Price differences are "bot vs chain" in basis points
/// of token1 per token0 (positive: the bot thinks token0 is worth more).
pub fn describe(model: Option<CoreState>, chain: CoreState) -> Option<String> {
    let Some(model) = model else {
        return Some("bot had no state for this pool".into());
    };
    if model == chain {
        return None;
    }
    Some(match (model, chain) {
        (
            CoreState::V3 {
                sqrt_price_x96: ms,
                liquidity: ml,
                tick: mt,
            },
            CoreState::V3 {
                sqrt_price_x96: cs,
                liquidity: cl,
                tick: ct,
            },
        ) => {
            let r = f(ms) / f(cs);
            let mut parts = vec![format!("price {:+.2} bps", (r * r - 1.0) * 1e4)];
            if mt != ct {
                parts.push(format!("tick {mt} vs {ct}"));
            }
            if ml != cl {
                parts.push(format!(
                    "liquidity {:+.2}%",
                    bps(ml as f64, cl as f64) / 100.0
                ));
            }
            parts.join(", ")
        }
        (
            CoreState::Reserves {
                reserve0: m0,
                reserve1: m1,
            },
            CoreState::Reserves {
                reserve0: c0,
                reserve1: c1,
            },
        ) => {
            let price = |r0: U256, r1: U256| if r0.is_zero() { 0.0 } else { f(r1) / f(r0) };
            format!(
                "price {:+.2} bps, reserve0 {:+.2} bps, reserve1 {:+.2} bps",
                bps(price(m0, m1), price(c0, c1)),
                bps(f(m0), f(c0)),
                bps(f(m1), f(c1))
            )
        }
        _ => "pool kind changed".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v3(sqrt: u128, liquidity: u128, tick: i32) -> CoreState {
        CoreState::V3 {
            sqrt_price_x96: U256::from(sqrt),
            liquidity,
            tick,
        }
    }

    #[test]
    fn identical_state_is_no_drift() {
        assert_eq!(describe(Some(v3(1 << 96, 5, 0)), v3(1 << 96, 5, 0)), None);
        let r = CoreState::Reserves {
            reserve0: U256::from(10),
            reserve1: U256::from(20),
        };
        assert_eq!(describe(Some(r), r), None);
    }

    #[test]
    fn v3_drift_names_price_tick_and_liquidity() {
        // sqrt price 0.05% higher -> price about +10 bps.
        let base: u128 = 1 << 96;
        let moved = base + base / 2000;
        let d = describe(Some(v3(moved, 110, 10)), v3(base, 100, 0)).unwrap();
        assert!(d.starts_with("price +10.00 bps"), "{d}");
        assert!(d.contains("tick 10 vs 0"), "{d}");
        assert!(d.contains("liquidity +10.00%"), "{d}");
        // Only liquidity differs.
        let d = describe(Some(v3(base, 90, 0)), v3(base, 100, 0)).unwrap();
        assert_eq!(d, "price +0.00 bps, liquidity -10.00%");
    }

    #[test]
    fn reserve_drift_and_missing_state() {
        let m = CoreState::Reserves {
            reserve0: U256::from(1_000u64),
            reserve1: U256::from(2_002u64),
        };
        let c = CoreState::Reserves {
            reserve0: U256::from(1_000u64),
            reserve1: U256::from(2_000u64),
        };
        assert_eq!(
            describe(Some(m), c).unwrap(),
            "price +10.00 bps, reserve0 +0.00 bps, reserve1 +10.00 bps"
        );
        assert_eq!(describe(None, c).unwrap(), "bot had no state for this pool");
    }
}
