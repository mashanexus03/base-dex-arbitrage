//! Which pools the engine is allowed to trade through.

use crate::amm::Pool;
use alloy::primitives::Address;
use serde::Deserialize;
use std::collections::HashSet;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PoolFilter {
    /// If non-empty, only these pools are used (in addition to the required pricing pools).
    #[serde(default)]
    pub allow_pools: HashSet<Address>,
    /// Never use these pools.
    #[serde(default)]
    pub deny_pools: HashSet<Address>,
    /// Never use pools containing these tokens (fee-on-transfer, rebasing, honeypots...).
    #[serde(default)]
    pub deny_tokens: HashSet<Address>,
    /// Never use pools of these token pairs, by config symbol, e.g. `"WETH/USDC"`
    /// (all DEXes and fee tiers). Resolved to addresses into `deny_pair_addresses`
    /// when the config is loaded.
    #[serde(default)]
    pub deny_pairs: Vec<String>,
    /// Resolved `deny_pairs`, each pair sorted (lower address first).
    #[serde(skip)]
    pub deny_pair_addresses: HashSet<(Address, Address)>,
    /// If non-empty, only pools of these pairs are traded ("WETH/AERO", ...).
    /// Bridge pairs and pricing pools are handled separately (see `select`).
    #[serde(default)]
    pub allow_pairs: Vec<String>,
    #[serde(skip)]
    pub allow_pair_addresses: HashSet<(Address, Address)>,
    /// Major pairs usable only as an intermediate hop, never as a whole
    /// cycle on their own, and only with `allow_major_bridge_hops`.
    #[serde(default)]
    pub bridge_pairs: Vec<String>,
    #[serde(skip)]
    pub bridge_pair_addresses: HashSet<(Address, Address)>,
    /// Skip pools with less total liquidity than this (in WETH).
    #[serde(default)]
    pub min_liquidity_weth: f64,
    /// Skip pools with more total liquidity than this (in WETH); 0 = no cap.
    /// Useful to steer away from the deepest, most contested pools.
    #[serde(default)]
    pub max_liquidity_weth: f64,
}

impl PoolFilter {
    pub fn denies_pair(&self, a: Address, b: Address) -> bool {
        let key = if a < b { (a, b) } else { (b, a) };
        self.deny_pair_addresses.contains(&key)
    }

    /// `liquidity_weth` is None when the pool cannot be priced.
    pub fn admits(&self, pool: &Pool, liquidity_weth: Option<f64>) -> bool {
        if self.deny_pools.contains(&pool.address) {
            return false;
        }
        if self.deny_tokens.contains(&pool.token0) || self.deny_tokens.contains(&pool.token1) {
            return false;
        }
        if self.denies_pair(pool.token0, pool.token1) {
            return false;
        }
        if !self.allow_pools.is_empty() && !self.allow_pools.contains(&pool.address) {
            return false;
        }
        match liquidity_weth {
            Some(l) => {
                l >= self.min_liquidity_weth
                    && (self.max_liquidity_weth <= 0.0 || l <= self.max_liquidity_weth)
            }
            None => self.min_liquidity_weth <= 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amm::PoolKind;

    fn pool(addr: u8, t0: u8, t1: u8) -> Pool {
        Pool::new_cp(
            "t",
            Address::with_last_byte(addr),
            PoolKind::UniV2,
            Address::with_last_byte(t0),
            Address::with_last_byte(t1),
            30,
        )
    }

    #[test]
    fn deny_lists_and_liquidity_band() {
        let f = PoolFilter {
            deny_pools: [Address::with_last_byte(9)].into(),
            deny_tokens: [Address::with_last_byte(66)].into(),
            min_liquidity_weth: 5.0,
            max_liquidity_weth: 1000.0,
            ..Default::default()
        };
        assert!(f.admits(&pool(1, 1, 2), Some(10.0)));
        assert!(!f.admits(&pool(9, 1, 2), Some(10.0)));
        assert!(!f.admits(&pool(1, 66, 2), Some(10.0)));
        assert!(!f.admits(&pool(1, 1, 2), Some(1.0)));
        assert!(!f.admits(&pool(1, 1, 2), Some(5000.0)));
        assert!(!f.admits(&pool(1, 1, 2), None));
    }

    #[test]
    fn allow_list_restricts() {
        let f = PoolFilter {
            allow_pools: [Address::with_last_byte(1)].into(),
            ..Default::default()
        };
        assert!(f.admits(&pool(1, 1, 2), None));
        assert!(!f.admits(&pool(2, 1, 2), None));
    }

    #[test]
    fn deny_pairs_in_either_order() {
        let mut f = PoolFilter::default();
        let (a, b) = (Address::with_last_byte(1), Address::with_last_byte(2));
        f.deny_pair_addresses.insert((a, b));
        assert!(!f.admits(&pool(1, 1, 2), None));
        assert!(!f.admits(&pool(1, 2, 1), None));
        assert!(f.admits(&pool(1, 1, 3), None));
    }
}
