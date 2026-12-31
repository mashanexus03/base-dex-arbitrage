//! Pools and exact integer swap math.
//!
//! Every formula mirrors the pool contract bit for bit (including rounding),
//! so a locally predicted output is what the chain would return.

use crate::{stable, v3};
use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

/// Fee denominator for Uniswap V2 forks and Aerodrome (basis points).
pub const BPS: u64 = 10_000;

/// Which swap formula a pool uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolKind {
    /// Uniswap V2 and forks: fee from the input, x*y=k.
    UniV2,
    /// Aerodrome volatile pool: fee from the input first, then x*y=k.
    AerodromeVolatile,
    /// Aerodrome stable pool: fee first, then the x³y + y³x curve.
    AerodromeStable,
    /// Uniswap V3 style concentrated liquidity (also PancakeSwap V3, Aerodrome Slipstream).
    UniV3,
}

impl PoolKind {
    /// `Hop.kind` value understood by the `ArbExecutor` contract.
    pub fn executor_kind(self) -> u8 {
        match self {
            PoolKind::UniV2 => 0,
            PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => 1,
            PoolKind::UniV3 => 2,
        }
    }
}

/// A two-token pool and its latest known state.
#[derive(Debug, Clone)]
pub struct Pool {
    pub dex: String,
    pub address: Address,
    pub kind: PoolKind,
    pub token0: Address,
    pub token1: Address,
    /// Basis points for V2/Aerodrome; hundredths of a basis point (pips, 1e-6) for V3.
    pub fee: u32,
    /// Token decimals (used by the stable curve and by pricing).
    pub decimals0: u8,
    pub decimals1: u8,
    pub reserve0: U256,
    pub reserve1: U256,
    /// Concentrated-liquidity state (V3 pools only).
    pub v3: Option<v3::V3State>,
}

impl Pool {
    pub fn new_cp(
        dex: &str,
        address: Address,
        kind: PoolKind,
        token0: Address,
        token1: Address,
        fee: u32,
    ) -> Self {
        Pool {
            dex: dex.to_string(),
            address,
            kind,
            token0,
            token1,
            fee,
            decimals0: 18,
            decimals1: 18,
            reserve0: U256::ZERO,
            reserve1: U256::ZERO,
            v3: None,
        }
    }

    pub fn has_token(&self, token: Address) -> bool {
        self.token0 == token || self.token1 == token
    }

    pub fn other(&self, token: Address) -> Address {
        if self.token0 == token {
            self.token1
        } else {
            self.token0
        }
    }

    /// Whether the pool has usable state for quoting.
    pub fn is_live(&self) -> bool {
        match self.kind {
            PoolKind::UniV3 => self.v3.as_ref().is_some_and(|s| s.liquidity > 0),
            _ => !self.reserve0.is_zero() && !self.reserve1.is_zero(),
        }
    }

    /// Reserves ordered as (reserve of `token_in`, reserve of the other token).
    pub fn reserves_for(&self, token_in: Address) -> (U256, U256) {
        if self.token0 == token_in {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        }
    }

    /// Output for swapping `amount_in` in direction `zero_for_one` (token0 → token1 when true).
    pub fn amount_out(&self, zero_for_one: bool, amount_in: U256) -> U256 {
        if amount_in.is_zero() {
            return U256::ZERO;
        }
        let (r_in, r_out) = if zero_for_one {
            (self.reserve0, self.reserve1)
        } else {
            (self.reserve1, self.reserve0)
        };
        match self.kind {
            PoolKind::UniV2 => univ2_amount_out(amount_in, r_in, r_out, self.fee),
            PoolKind::AerodromeVolatile => {
                aerodrome_volatile_amount_out(amount_in, r_in, r_out, self.fee)
            }
            PoolKind::AerodromeStable => {
                let after_fee = amount_in - amount_in * U256::from(self.fee) / U256::from(BPS);
                stable::amount_out(
                    after_fee,
                    self.reserve0,
                    self.reserve1,
                    self.decimals0,
                    self.decimals1,
                    zero_for_one,
                )
                .unwrap_or(U256::ZERO)
            }
            PoolKind::UniV3 => match &self.v3 {
                Some(s) => s
                    .amount_out(zero_for_one, amount_in, self.fee)
                    .unwrap_or(U256::ZERO),
                None => U256::ZERO,
            },
        }
    }
}

/// UniswapV2Library.getAmountOut, written with a 10_000 denominator.
pub fn univ2_amount_out(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_bps: u32,
) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
        return U256::ZERO;
    }
    let in_with_fee = amount_in * U256::from(BPS - fee_bps as u64);
    (in_with_fee * reserve_out) / (reserve_in * U256::from(BPS) + in_with_fee)
}

/// Aerodrome Pool.getAmountOut for volatile pools.
pub fn aerodrome_volatile_amount_out(
    amount_in: U256,
    reserve_in: U256,
    reserve_out: U256,
    fee_bps: u32,
) -> U256 {
    if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
        return U256::ZERO;
    }
    let after_fee = amount_in - amount_in * U256::from(fee_bps) / U256::from(BPS);
    (after_fee * reserve_out) / (reserve_in + after_fee)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(x: u128) -> U256 {
        U256::from(x)
    }

    #[test]
    fn univ2_matches_997_over_1000_formula() {
        let (a, r_in, r_out) = (u(1_000_000), u(50_000_000), u(80_000_000));
        let expected = (a * u(997) * r_out) / (r_in * u(1000) + a * u(997));
        assert_eq!(univ2_amount_out(a, r_in, r_out, 30), expected);
    }

    #[test]
    fn aerodrome_takes_fee_first() {
        let (a, r_in, r_out) = (u(10_000), u(1_000_000), u(1_000_000));
        let expected = (u(9_970) * r_out) / (r_in + u(9_970));
        assert_eq!(aerodrome_volatile_amount_out(a, r_in, r_out, 30), expected);
    }

    #[test]
    fn zero_inputs_give_zero() {
        assert_eq!(univ2_amount_out(U256::ZERO, u(1), u(1), 30), U256::ZERO);
        assert_eq!(univ2_amount_out(u(1), U256::ZERO, u(1), 30), U256::ZERO);
    }

    #[test]
    fn pool_direction() {
        let mut p = Pool::new_cp(
            "t",
            Address::ZERO,
            PoolKind::UniV2,
            Address::with_last_byte(1),
            Address::with_last_byte(2),
            30,
        );
        p.reserve0 = u(1_000_000);
        p.reserve1 = u(2_000_000);
        assert_eq!(
            p.amount_out(true, u(1000)),
            univ2_amount_out(u(1000), u(1_000_000), u(2_000_000), 30)
        );
        assert_eq!(
            p.amount_out(false, u(1000)),
            univ2_amount_out(u(1000), u(2_000_000), u(1_000_000), 30)
        );
    }
}
