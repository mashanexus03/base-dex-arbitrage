//! Arbitrage cycles (2 and 3 hops) and optimal input sizing.
//!
//! Cycles are enumerated once when the pool set is built. On every state
//! change only the cycles that touch a changed pool are re-evaluated.

use crate::amm::Pool;
use alloy::primitives::{Address, U256};
use std::collections::HashMap;

/// One leg of a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Leg {
    pub pool: usize,
    pub zero_for_one: bool,
}

/// A closed route that starts and ends in `start`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Cycle {
    pub start: Address,
    pub legs: Vec<Leg>,
}

impl Cycle {
    /// Output of the whole route for `amount_in` of `start`.
    pub fn output(&self, pools: &[Pool], amount_in: U256) -> U256 {
        let mut amount = amount_in;
        for leg in &self.legs {
            amount = pools[leg.pool].amount_out(leg.zero_for_one, amount);
            if amount.is_zero() {
                return U256::ZERO;
            }
        }
        amount
    }

    /// Stable identity of the route.
    pub fn key(&self, pools: &[Pool]) -> String {
        let mut k = format!("{:?}", self.start);
        for leg in &self.legs {
            k.push('>');
            k.push_str(&format!("{:?}", pools[leg.pool].address));
        }
        k
    }

    pub fn is_live(&self, pools: &[Pool]) -> bool {
        self.legs.iter().all(|l| pools[l.pool].is_live())
    }
}

/// All cycles of 2..=max_hops legs starting from a borrowable token, using distinct pools.
pub fn enumerate_cycles(pools: &[Pool], borrowable: &[Address], max_hops: usize) -> Vec<Cycle> {
    enumerate_cycles_in(pools, &vec![true; pools.len()], borrowable, max_hops)
}

/// Like [`enumerate_cycles`], but only through pools whose `admitted` flag is set.
pub fn enumerate_cycles_in(
    pools: &[Pool],
    admitted: &[bool],
    borrowable: &[Address],
    max_hops: usize,
) -> Vec<Cycle> {
    let mut by_token: HashMap<Address, Vec<usize>> = HashMap::new();
    for (i, p) in pools.iter().enumerate().filter(|(i, _)| admitted[*i]) {
        by_token.entry(p.token0).or_default().push(i);
        by_token.entry(p.token1).or_default().push(i);
    }
    let mut out = Vec::new();
    for &start in borrowable {
        let mut path = Vec::new();
        dfs(
            pools,
            &by_token,
            start,
            start,
            max_hops.clamp(2, 3),
            &mut path,
            &mut out,
        );
    }
    out
}

fn dfs(
    pools: &[Pool],
    by_token: &HashMap<Address, Vec<usize>>,
    start: Address,
    at: Address,
    max_hops: usize,
    path: &mut Vec<Leg>,
    out: &mut Vec<Cycle>,
) {
    let Some(candidates) = by_token.get(&at) else {
        return;
    };
    for &pi in candidates {
        if path.iter().any(|l| l.pool == pi) {
            continue;
        }
        let p = &pools[pi];
        let zero_for_one = p.token0 == at;
        let next = p.other(at);
        path.push(Leg {
            pool: pi,
            zero_for_one,
        });
        if next == start {
            if path.len() >= 2 {
                out.push(Cycle {
                    start,
                    legs: path.clone(),
                });
            }
        } else if path.len() < max_hops && !path_visits(pools, path, start, next) {
            dfs(pools, by_token, start, next, max_hops, path, out);
        }
        path.pop();
    }
}

/// Whether `token` was already visited as an intermediate on this path.
fn path_visits(pools: &[Pool], path: &[Leg], start: Address, token: Address) -> bool {
    let mut at = start;
    for leg in &path[..path.len() - 1] {
        at = pools[leg.pool].other(at);
        if at == token {
            return true;
        }
    }
    false
}

/// For each pool, the cycles that use it.
pub fn index_by_pool(cycles: &[Cycle], n_pools: usize) -> Vec<Vec<usize>> {
    let mut idx = vec![Vec::new(); n_pools];
    for (ci, c) in cycles.iter().enumerate() {
        for leg in &c.legs {
            idx[leg.pool].push(ci);
        }
    }
    idx
}

/// Best input for a cycle and its gross profit (in `start` units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizing {
    pub amount_in: U256,
    pub amount_out: U256,
    pub gross_profit: U256,
}

/// `p(a) < p(b)` where p(x) = out(x) - x, without signed arithmetic.
fn less(out_a: U256, a: U256, out_b: U256, b: U256) -> bool {
    out_a + b < out_b + a
}

/// Golden-section search for the input in [1, max_in] that maximises
/// `output(x) - x`. Profit of these routes is concave in the input, so the
/// maximum is unique. Returns None when no size is profitable.
pub fn optimal_input(cycle: &Cycle, pools: &[Pool], max_in: U256) -> Option<Sizing> {
    if max_in < U256::from(4u8) {
        return None;
    }
    // Quick reject: if a tiny trade is not profitable, no size is (concavity).
    let probe = (max_in / U256::from(1_000_000u32))
        .max(U256::from(1000u32))
        .min(max_in);
    if cycle.output(pools, probe) <= probe {
        return None;
    }

    // Golden-section on integers: ratios 0.381966 / 0.618034 in parts per million.
    let (r1, r2, m) = (
        U256::from(381_966u32),
        U256::from(618_034u32),
        U256::from(1_000_000u32),
    );
    let mut lo = U256::from(1u8);
    let mut hi = max_in;
    let mut c = lo + (hi - lo) * r1 / m;
    let mut d = lo + (hi - lo) * r2 / m;
    let mut fc = cycle.output(pools, c);
    let mut fd = cycle.output(pools, d);
    for _ in 0..200 {
        if hi - lo <= U256::from(3u8) {
            break;
        }
        if less(fc, c, fd, d) {
            // max in [c, hi]
            lo = c;
            c = d;
            fc = fd;
            d = lo + (hi - lo) * r2 / m;
            if d <= c {
                d = c + U256::from(1u8);
            }
            fd = cycle.output(pools, d);
        } else {
            hi = d;
            d = c;
            fd = fc;
            c = lo + (hi - lo) * r1 / m;
            if c >= d {
                c = d.saturating_sub(U256::from(1u8)).max(lo);
            }
            fc = cycle.output(pools, c);
        }
    }
    let mut best: Option<Sizing> = None;
    for (x, fx) in [(c, fc), (d, fd)] {
        if fx > x && best.is_none_or(|b| less(b.amount_out, b.amount_in, fx, x)) {
            best = Some(Sizing {
                amount_in: x,
                amount_out: fx,
                gross_profit: fx - x,
            });
        }
    }
    best
}

/// Upper bound for the borrow size of a cycle: the configured cap for the
/// start token, and for a constant-product first leg at most half its input reserve.
pub fn max_input(cycle: &Cycle, pools: &[Pool], cap: U256) -> U256 {
    let first = &pools[cycle.legs[0].pool];
    if first.v3.is_some() {
        return cap;
    }
    let (r_in, _) = first.reserves_for(cycle.start);
    cap.min(r_in / U256::from(2u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amm::PoolKind;

    fn a(n: u8) -> Address {
        Address::with_last_byte(n)
    }

    fn cp(addr: u8, t0: u8, t1: u8, r0: u128, r1: u128) -> Pool {
        let mut p = Pool::new_cp("t", a(100 + addr), PoolKind::UniV2, a(t0), a(t1), 30);
        p.reserve0 = U256::from(r0);
        p.reserve1 = U256::from(r1);
        p
    }

    #[test]
    fn enumerates_two_and_three_hop_cycles() {
        // tokens 1(A), 2(B), 3(C); pools: A/B, A/B, B/C, A/C
        let pools = vec![
            cp(1, 1, 2, 1000, 1000),
            cp(2, 1, 2, 1000, 1000),
            cp(3, 2, 3, 1000, 1000),
            cp(4, 1, 3, 1000, 1000),
        ];
        let two = enumerate_cycles(&pools, &[a(1)], 2);
        assert_eq!(two.len(), 2); // p1->p2, p2->p1
        let three = enumerate_cycles(&pools, &[a(1)], 3);
        // 2-hop: 2; 3-hop: A-B(p1|p2)-C(p3)-A(p4) and reverse A-C(p4)-B(p3)-A(p1|p2) = 4
        assert_eq!(three.len(), 6);
        assert!(three.iter().all(|c| c.start == a(1)));
    }

    #[test]
    fn no_profit_when_prices_match() {
        let pools = vec![
            cp(1, 1, 2, 1_000_000, 2_000_000),
            cp(2, 1, 2, 5_000_000, 10_000_000),
        ];
        for c in enumerate_cycles(&pools, &[a(1)], 2) {
            assert!(optimal_input(&c, &pools, U256::from(1_000_000u64)).is_none());
        }
    }

    #[test]
    fn finds_the_profit_maximising_size() {
        // Pool 2 gives 3 B per A, pool 1 takes 2 B per A: buy B in pool 2, sell in pool 1.
        let pools = vec![
            cp(1, 1, 2, 1_000_000_000, 2_000_000_000),
            cp(2, 1, 2, 1_000_000_000, 3_000_000_000),
        ];
        let cycles = enumerate_cycles(&pools, &[a(1)], 2);
        let found: Vec<_> = cycles
            .iter()
            .filter_map(|c| {
                optimal_input(c, &pools, max_input(c, &pools, U256::MAX)).map(|s| (c, s))
            })
            .collect();
        assert_eq!(found.len(), 1);
        let (c, s) = found[0];
        assert_eq!(c.legs[0].pool, 1);
        // Compare with a brute-force scan.
        let mut best = U256::ZERO;
        let mut x = U256::from(1_000_000u64);
        while x < U256::from(400_000_000u64) {
            best = best.max(c.output(&pools, x).saturating_sub(x));
            x += U256::from(1_000_000u64);
        }
        assert!(s.gross_profit >= best, "{} < {}", s.gross_profit, best);
    }

    #[test]
    fn three_hop_triangle_profit() {
        // A->B 1:2, B->C 1:2, C->A 1:0.5 would be fair; make C->A 1:0.6 (cheap A).
        let pools = vec![
            cp(1, 1, 2, 1_000_000_000, 2_000_000_000),
            cp(2, 2, 3, 1_000_000_000, 2_000_000_000),
            cp(3, 1, 3, 600_000_000, 1_000_000_000),
        ];
        let cycles = enumerate_cycles(&pools, &[a(1)], 3);
        let profitable: Vec<_> = cycles
            .iter()
            .filter_map(|c| optimal_input(c, &pools, U256::from(500_000_000u64)))
            .collect();
        assert_eq!(profitable.len(), 1);
        assert!(profitable[0].gross_profit > U256::ZERO);
    }

    #[test]
    fn index_maps_pools_to_cycles() {
        let pools = vec![cp(1, 1, 2, 1, 1), cp(2, 1, 2, 1, 1), cp(3, 2, 3, 1, 1)];
        let cycles = enumerate_cycles(&pools, &[a(1)], 2);
        let idx = index_by_pool(&cycles, pools.len());
        assert_eq!(idx[0].len(), 2);
        assert_eq!(idx[2].len(), 0);
    }
}
