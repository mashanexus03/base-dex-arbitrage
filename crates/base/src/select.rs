//! Which discovered pools the engine tracks, and in what role.
//!
//! Every discovered pool gets one [`Role`]:
//! - `Trade`: may be used by any cycle.
//! - `Bridge`: a major pair (`filter.bridge_pairs`) that may only be an
//!   intermediate hop. Cycles made only of bridge pools (the saturated major
//!   loops) are dropped. Only with `ALLOW_MAJOR_BRIDGE_HOPS=true`.
//! - `Pricing`: not traded, but tracked because it is the deepest WETH pool of
//!   a traded token, which values that token's profits and the gas.
//! - `Skip`: not tracked at all: no log subscription and no RPC cost.
//!   Dust pools (below `min_liquidity_weth`) and anything the filter or the
//!   watch profile leaves out.

use crate::config::BaseConfig;
use alloy::primitives::Address;
use arb_core::amm::Pool;
use arb_core::cycle::Cycle;
use arb_core::pricing;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Trade,
    Bridge,
    Pricing,
    Skip,
}

impl Role {
    /// May appear in a cycle.
    pub fn tradable(self) -> bool {
        matches!(self, Role::Trade | Role::Bridge)
    }
    /// Kept in the live mirror (log subscription, state updates).
    pub fn tracked(self) -> bool {
        self != Role::Skip
    }
    pub fn label(self) -> &'static str {
        match self {
            Role::Trade => "yes",
            Role::Bridge => "bridge",
            Role::Pricing => "price",
            Role::Skip => "no",
        }
    }
}

fn key(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// Assign a role to every pool. `pools` must carry a state snapshot so that
/// liquidity can be measured; prices come from all of them.
pub fn roles(cfg: &BaseConfig, pools: &[Pool], allow_bridge_hops: bool) -> Vec<Role> {
    let f = &cfg.filter;
    let weth = cfg.weth();
    let prices = pricing::prices_in(weth, pools);
    let mut roles: Vec<Role> = pools
        .iter()
        .map(|p| {
            let liq = pricing::pool_liquidity(p, &prices);
            if !f.admits(p, liq) {
                return Role::Skip;
            }
            let pair = key(p.token0, p.token1);
            if f.bridge_pair_addresses.contains(&pair) {
                return if allow_bridge_hops {
                    Role::Bridge
                } else {
                    Role::Skip
                };
            }
            if !f.allow_pair_addresses.is_empty() && !f.allow_pair_addresses.contains(&pair) {
                return Role::Skip;
            }
            Role::Trade
        })
        .collect();

    // Pricing pools: for each traded token, its deepest live WETH pool.
    let traded: HashSet<Address> = pools
        .iter()
        .zip(&roles)
        .filter(|(_, r)| r.tradable())
        .flat_map(|(p, _)| [p.token0, p.token1])
        .filter(|t| *t != weth)
        .collect();
    let mut deepest: HashMap<Address, (f64, usize)> = HashMap::new();
    for (i, p) in pools.iter().enumerate() {
        if !p.is_live() || !p.has_token(weth) || f.deny_pools.contains(&p.address) {
            continue;
        }
        let other = p.other(weth);
        if !traded.contains(&other) || f.deny_tokens.contains(&other) {
            continue;
        }
        let liq = pricing::pool_liquidity(p, &prices).unwrap_or(0.0);
        if deepest.get(&other).is_none_or(|(d, _)| liq > *d) {
            deepest.insert(other, (liq, i));
        }
    }
    for (_, i) in deepest.into_values() {
        if roles[i] == Role::Skip {
            roles[i] = Role::Pricing;
        }
    }
    roles
}

/// Drop cycles in which every leg is a bridge pool (the saturated major loops).
pub fn drop_bridge_only(cycles: Vec<Cycle>, roles: &[Role]) -> Vec<Cycle> {
    cycles
        .into_iter()
        .filter(|c| c.legs.iter().any(|l| roles[l.pool] == Role::Trade))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::U256;
    use arb_core::amm::PoolKind;
    use arb_core::cycle::Leg;
    use std::path::Path;

    fn cfg() -> BaseConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml");
        let text = std::fs::read_to_string(path).unwrap();
        let mut c: BaseConfig = toml::from_str(&text).unwrap();
        c.filter.min_liquidity_weth = 1.0;
        c
    }

    fn addr(c: &BaseConfig, s: &str) -> Address {
        c.tokens.iter().find(|t| t.symbol == s).unwrap().address
    }

    /// A V2 pool with `weth_side` WETH-equivalent on each side at price 1:1
    /// (decimals 18 on both sides keeps the arithmetic obvious).
    fn pool(n: u8, a: Address, b: Address, each_side: u64) -> Pool {
        let (t0, t1) = key(a, b);
        let mut p = Pool::new_cp("t", Address::with_last_byte(n), PoolKind::UniV2, t0, t1, 30);
        let r = U256::from(each_side) * U256::from(10u64).pow(U256::from(18u8));
        p.reserve0 = r;
        p.reserve1 = r;
        p
    }

    #[test]
    fn dust_skipped_bridges_and_pricing() {
        let mut c = cfg();
        let (weth, usdc, aero, spx) = (
            addr(&c, "WETH"),
            addr(&c, "USDC"),
            addr(&c, "AERO"),
            addr(&c, "SPX"),
        );
        c.filter.allow_pairs = vec!["WETH/AERO".into(), "AERO/SPX".into()];
        c.filter.bridge_pairs = vec!["WETH/USDC".into()];
        c.resolve_pair_lists().unwrap();
        let pools = vec![
            pool(1, weth, aero, 100),  // allowed: trade
            pool(2, weth, aero, 0),    // dust: skip
            pool(3, weth, usdc, 1000), // bridge pair
            pool(4, aero, spx, 50),    // allowed: trade
            pool(5, weth, spx, 200),   // not allowed, but SPX's deepest WETH pool: pricing
            pool(6, weth, spx, 20),    // not allowed, shallower: skip
        ];
        let r = roles(&c, &pools, true);
        assert_eq!(
            r,
            vec![
                Role::Trade,
                Role::Skip,
                Role::Bridge,
                Role::Trade,
                Role::Pricing,
                Role::Skip
            ]
        );
        // Without bridge hops the major pool is not traded (nor needed for pricing here).
        let r = roles(&c, &pools, false);
        assert_eq!(r[2], Role::Skip);
    }

    #[test]
    fn bridge_only_cycles_are_dropped() {
        let roles = [Role::Bridge, Role::Bridge, Role::Trade];
        let cyc = |legs: &[usize]| Cycle {
            start: Address::ZERO,
            legs: legs
                .iter()
                .map(|&pool| Leg {
                    pool,
                    zero_for_one: true,
                })
                .collect(),
        };
        let kept = drop_bridge_only(vec![cyc(&[0, 1]), cyc(&[0, 2]), cyc(&[2, 2])], &roles);
        assert_eq!(kept, vec![cyc(&[0, 2]), cyc(&[2, 2])]);
    }
}
