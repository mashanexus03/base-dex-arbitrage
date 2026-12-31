//! Compare our swap math with the exchanges' own quotes on chain.
//!
//! | Pool | Authority |
//! | --- | --- |
//! | Uniswap V2 | Router02 `getAmountsOut` |
//! | Uniswap V3 | QuoterV2 `quoteExactInputSingle` (runs the pool's swap) |
//! | Aerodrome | the pool's own `getAmountOut` |
//!
//! All quotes of a check go into one `eth_call` through Multicall3. The bot
//! checks a few pools every `QUOTE_CHECK_S`; `arb check-quotes` checks every
//! pool, including amounts that end exactly on V3 tick boundaries.

use crate::bindings::*;
use crate::config::BaseConfig;
use crate::discovery;
use alloy::eips::BlockId;
use alloy::primitives::{aliases::U160, aliases::U24, Address, U256};
use alloy::providers::DynProvider;
use alloy::sol_types::SolCall;
use anyhow::Result;
use arb_core::amm::{Pool, PoolKind};

/// Quotes per `eth_call` (a V3 quote runs a whole swap).
const QUOTES_PER_CALL: usize = 40;

/// One quote to compare.
#[derive(Debug, Clone)]
pub struct Quote {
    /// Index into the caller's pool list.
    pub pool: usize,
    pub zero_for_one: bool,
    pub amount_in: U256,
    pub ours: U256,
}

#[derive(Debug, Clone)]
pub struct Checked {
    pub quote: Quote,
    /// None: the quoter, or the pool itself, reverted.
    pub chain: Option<U256>,
}

impl Checked {
    /// The chain refuses this size, and so do we (we offer nothing for it).
    pub fn both_refuse(&self) -> bool {
        self.chain.is_none() && self.quote.ours.is_zero()
    }

    /// Difference in millionths of the chain's quote, rounded up. None: we
    /// have a price and the chain does not.
    pub fn off_ppm(&self) -> Option<u64> {
        if self.both_refuse() {
            return Some(0);
        }
        let (ours, chain) = (self.quote.ours, self.chain?);
        let diff = ours.abs_diff(chain);
        if diff.is_zero() {
            return Some(0);
        }
        if chain.is_zero() {
            return Some(u64::MAX);
        }
        let ppm = diff
            .saturating_mul(U256::from(1_000_000u64))
            .div_ceil(chain);
        Some(u64::try_from(ppm).unwrap_or(u64::MAX))
    }

    pub fn within(&self, tolerance_ppm: u32) -> bool {
        self.off_ppm().is_some_and(|p| p <= tolerance_ppm as u64)
    }
}

/// Can this pool's quotes be checked with the configured contracts?
pub fn covered(cfg: &BaseConfig, pool: &Pool) -> bool {
    discovery::is_aerodrome(pool) || quoter_of(cfg, pool).is_some()
}

/// Which factory a configured quoter works for.
#[derive(Debug, Clone)]
pub struct Identity {
    pub dex: String,
    /// The configured factory.
    pub factory: Address,
    /// None: this exchange has no quoter configured.
    pub quoter: Option<Address>,
    /// What the quoter's `factory()` says; None if it did not answer.
    pub says: Option<Address>,
}

impl Identity {
    /// Nothing configured is not wrong, only not covered.
    pub fn right(&self) -> bool {
        self.quoter.is_none() || self.says == Some(self.factory)
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Some(q) = self.quoter else {
            return write!(
                f,
                "{:<16} NONE CONFIGURED: its pools are not compared",
                self.dex
            );
        };
        write!(f, "{:<16} {q}  ", self.dex)?;
        match self.says {
            Some(x) if x == self.factory => write!(f, "right factory"),
            Some(x) => write!(f, "WRONG: works for {x}, not {}", self.factory),
            None => write!(f, "WRONG: no factory() there"),
        }
    }
}

/// Ask every configured quoter for its factory (one `eth_call`). Aerodrome is
/// left out: its pools, found through the factory, quote for themselves.
pub async fn identify(provider: &DynProvider, cfg: &BaseConfig) -> Result<Vec<Identity>> {
    let dexes: Vec<_> = cfg
        .dexes
        .iter()
        .filter(|d| d.kind != crate::config::DexKind::Aerodrome)
        .collect();
    let calls = dexes
        .iter()
        .filter_map(|d| Some((d.quoter?, IQuoterV2::factoryCall {}.abi_encode())))
        .collect::<Vec<_>>();
    let mut answers = if calls.is_empty() {
        vec![]
    } else {
        discovery::multicall(provider, BlockId::latest(), calls).await?
    }
    .into_iter();
    Ok(dexes
        .into_iter()
        .map(|d| Identity {
            dex: d.name.clone(),
            factory: d.factory,
            quoter: d.quoter,
            says: d
                .quoter
                .and_then(|_| answers.next()?)
                .and_then(|a| IQuoterV2::factoryCall::abi_decode_returns(&a).ok()),
        })
        .collect())
}

fn quoter_of(cfg: &BaseConfig, pool: &Pool) -> Option<Address> {
    cfg.dexes.iter().find(|d| d.name == pool.dex)?.quoter
}

/// Amounts to try on a pool: small to large, and (V3) ending exactly on and
/// just past the next `boundaries` initialized ticks.
pub fn sample(i: usize, pool: &Pool, boundaries: usize) -> Vec<Quote> {
    let mut out = Vec::new();
    if !pool.is_live() {
        return out;
    }
    for zero_for_one in [true, false] {
        let mut amounts = Vec::new();
        let depth = match &pool.v3 {
            // Virtual reserve of the input token at the current price.
            Some(s) => {
                let l = U256::from(s.liquidity);
                if zero_for_one {
                    (l << 96usize) / s.sqrt_price_x96
                } else {
                    // Price below 2^160 and liquidity below 2^128: split the
                    // shift so the product fits.
                    (l * (s.sqrt_price_x96 >> 48usize)) >> 48usize
                }
            }
            None if zero_for_one => pool.reserve0,
            None => pool.reserve1,
        };
        for part in [1_000_000u64, 1_000, 50] {
            amounts.push(depth / U256::from(part));
        }
        if let Some(s) = &pool.v3 {
            for a in s.boundary_inputs(zero_for_one, pool.fee, boundaries) {
                amounts.extend([a - U256::from(1u8), a, a + U256::from(1u8)]);
            }
        }
        for amount_in in amounts.into_iter().filter(|a| !a.is_zero()) {
            // None: beyond the ticks we hold, so the bot would not trade it.
            let ours = match &pool.v3 {
                Some(s) => s.amount_out(zero_for_one, amount_in, pool.fee),
                None => Some(pool.amount_out(zero_for_one, amount_in)),
            };
            if let Some(ours) = ours {
                out.push(Quote {
                    pool: i,
                    zero_for_one,
                    amount_in,
                    ours,
                });
            }
        }
    }
    out
}

fn call(cfg: &BaseConfig, pool: &Pool, q: &Quote) -> Option<(Address, Vec<u8>)> {
    let (token_in, token_out) = if q.zero_for_one {
        (pool.token0, pool.token1)
    } else {
        (pool.token1, pool.token0)
    };
    Some(match pool.kind {
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => (
            pool.address,
            IAerodromePool::getAmountOutCall {
                amountIn: q.amount_in,
                tokenIn: token_in,
            }
            .abi_encode(),
        ),
        PoolKind::UniV2 => (
            quoter_of(cfg, pool)?,
            IUniswapV2Router::getAmountsOutCall {
                amountIn: q.amount_in,
                path: vec![token_in, token_out],
            }
            .abi_encode(),
        ),
        PoolKind::UniV3 => (
            quoter_of(cfg, pool)?,
            IQuoterV2::quoteExactInputSingleCall {
                params: IQuoterV2::QuoteExactInputSingleParams {
                    tokenIn: token_in,
                    tokenOut: token_out,
                    amountIn: q.amount_in,
                    fee: U24::from(pool.fee),
                    sqrtPriceLimitX96: U160::ZERO,
                },
            }
            .abi_encode(),
        ),
    })
}

fn decode(kind: PoolKind, data: &[u8]) -> Option<U256> {
    match kind {
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => {
            IAerodromePool::getAmountOutCall::abi_decode_returns(data).ok()
        }
        PoolKind::UniV2 => IUniswapV2Router::getAmountsOutCall::abi_decode_returns(data)
            .ok()?
            .last()
            .copied(),
        PoolKind::UniV3 => IQuoterV2::quoteExactInputSingleCall::abi_decode_returns(data)
            .ok()
            .map(|r| r.amountOut),
    }
}

/// Ask the chain for `quotes` at `block`. `pools` is the list they index.
pub async fn check(
    provider: &DynProvider,
    cfg: &BaseConfig,
    pools: &[Pool],
    quotes: Vec<Quote>,
    block: u64,
) -> Result<Vec<Checked>> {
    let (quotes, calls): (Vec<_>, Vec<_>) = quotes
        .into_iter()
        .filter_map(|q| {
            let c = call(cfg, &pools[q.pool], &q)?;
            Some((q, c))
        })
        .unzip();
    let mut answers = Vec::with_capacity(calls.len());
    for part in calls.chunks(QUOTES_PER_CALL) {
        answers
            .extend(discovery::multicall(provider, BlockId::number(block), part.to_vec()).await?);
    }
    Ok(quotes
        .into_iter()
        .zip(answers)
        .map(|(quote, a)| {
            let chain = a.and_then(|d| decode(pools[quote.pool].kind, &d));
            Checked { quote, chain }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(ours: u64, chain: Option<u64>) -> Checked {
        Checked {
            quote: Quote {
                pool: 0,
                zero_for_one: true,
                amount_in: U256::from(1u8),
                ours: U256::from(ours),
            },
            chain: chain.map(U256::from),
        }
    }

    #[test]
    fn the_tolerance_is_applied_in_millionths_rounded_up() {
        assert!(checked(1_000_000, Some(1_000_000)).within(0));
        assert!(!checked(1_000_001, Some(1_000_000)).within(0));
        assert!(checked(1_000_001, Some(1_000_000)).within(1));
        // 1 unit on 3 million is a third of a ppm: still not exact.
        assert!(!checked(2_999_999, Some(3_000_000)).within(0));
        assert_eq!(checked(5, Some(0)).off_ppm(), Some(u64::MAX));
        // A price nobody confirms is not right; refusing what the chain refuses is.
        assert!(!checked(5, None).within(10_000) && !checked(5, None).both_refuse());
        assert!(checked(0, None).within(0) && checked(0, None).both_refuse());
        assert!(!checked(0, Some(7)).within(0));
    }

    #[test]
    fn samples_cover_both_directions_and_skip_dead_pools() {
        let (a, b) = (Address::with_last_byte(1), Address::with_last_byte(2));
        let mut p = Pool::new_cp("u", a, PoolKind::UniV2, a, b, 30);
        assert!(sample(0, &p, 2).is_empty());
        p.reserve0 = U256::from(10u64.pow(12));
        p.reserve1 = U256::from(10u64.pow(18));
        let s = sample(3, &p, 2);
        assert_eq!(s.len(), 6);
        assert!(s.iter().all(|q| q.pool == 3 && !q.ours.is_zero()));
    }
}
