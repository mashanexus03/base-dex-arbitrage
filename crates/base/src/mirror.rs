//! In-memory pool state kept current from event logs (no polling).
//!
//! - Uniswap V2 / Aerodrome: `Sync` carries the new reserves outright.
//! - V3 pools: `Swap` carries the new price, liquidity and tick outright;
//!   `Mint` / `Burn` adjust tick liquidity by a delta.
//!
//! Removed (re-orged) logs and V3 pools drifting to the edge of their indexed
//! tick window are flagged for an out-of-band resync.

use crate::bindings::*;
use crate::integrity::EventId;
use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::SolEvent;
use arb_core::amm::{Pool, PoolKind};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Pool state changed.
    Updated(usize),
    /// Pool state changed, but should be re-read from the node soon.
    UpdatedNeedsResync(usize),
    /// State is no longer trustworthy until re-read.
    NeedsResync(usize),
    /// Aerodrome announced a new fee for this pool; it must be read again.
    FeeChanged(usize),
    /// Not a pool or event we track.
    Ignored,
}

pub struct Mirror {
    pub pools: Vec<Pool>,
    by_address: HashMap<Address, usize>,
    /// Aerodrome factories, whose fee announcements we follow.
    factories: Vec<Address>,
}

pub fn topics() -> Vec<B256> {
    vec![
        IUniswapV2Pair::Sync::SIGNATURE_HASH,
        IAerodromePool::Sync::SIGNATURE_HASH,
        IUniswapV3Pool::Swap::SIGNATURE_HASH,
        IPancakeV3Pool::Swap::SIGNATURE_HASH,
        IUniswapV3Pool::Mint::SIGNATURE_HASH,
        IUniswapV3Pool::Burn::SIGNATURE_HASH,
        IAerodromeFactory::SetCustomFee::SIGNATURE_HASH,
    ]
}

impl Mirror {
    pub fn new(pools: Vec<Pool>) -> Self {
        let by_address = pools
            .iter()
            .enumerate()
            .map(|(i, p)| (p.address, i))
            .collect();
        Mirror {
            pools,
            by_address,
            factories: Vec::new(),
        }
    }

    /// Also follow these Aerodrome factories' fee announcements.
    pub fn with_factories(mut self, factories: Vec<Address>) -> Self {
        self.factories = factories;
        self
    }

    /// The pool a log is about: its own event, or its fee's.
    pub fn pool_of(&self, log: &Log) -> Option<usize> {
        if self.is_fee_event(log) {
            let pool = Address::from_word(*log.topics().get(1)?);
            return self.index_of(pool);
        }
        self.index_of(log.address())
    }

    pub fn is_fee_event(&self, log: &Log) -> bool {
        log.topics().first() == Some(&IAerodromeFactory::SetCustomFee::SIGNATURE_HASH)
            && self.factories.contains(&log.address())
    }

    /// Where the log sits on the chain (None: not ours, or a node that does
    /// not say).
    pub fn event_id(&self, log: &Log) -> Option<EventId> {
        Some(EventId {
            block: log.block_number?,
            index: log.log_index?,
            block_hash: log.block_hash?,
            pool: self.pool_of(log)?,
        })
    }

    pub fn index_of(&self, address: Address) -> Option<usize> {
        self.by_address.get(&address).copied()
    }

    /// Log subscription filter covering every tracked pool and event.
    pub fn filter(&self) -> Filter {
        Filter::new()
            .address(
                self.pools
                    .iter()
                    .map(|p| p.address)
                    .chain(self.factories.iter().copied())
                    .collect::<Vec<_>>(),
            )
            .event_signature(topics())
    }

    pub fn apply(&mut self, log: &Log) -> Applied {
        let Some(i) = self.pool_of(log) else {
            return Applied::Ignored;
        };
        if self.is_fee_event(log) {
            return Applied::FeeChanged(i);
        }
        if log.removed {
            return Applied::NeedsResync(i);
        }
        let Some(&topic0) = log.topics().first() else {
            return Applied::Ignored;
        };
        let pool = &mut self.pools[i];
        match pool.kind {
            PoolKind::UniV2 if topic0 == IUniswapV2Pair::Sync::SIGNATURE_HASH => {
                let Ok(ev) = log.log_decode::<IUniswapV2Pair::Sync>() else {
                    return Applied::NeedsResync(i);
                };
                pool.reserve0 = U256::from(ev.inner.data.reserve0);
                pool.reserve1 = U256::from(ev.inner.data.reserve1);
                Applied::Updated(i)
            }
            PoolKind::AerodromeVolatile | PoolKind::AerodromeStable
                if topic0 == IAerodromePool::Sync::SIGNATURE_HASH =>
            {
                let Ok(ev) = log.log_decode::<IAerodromePool::Sync>() else {
                    return Applied::NeedsResync(i);
                };
                pool.reserve0 = ev.inner.data.reserve0;
                pool.reserve1 = ev.inner.data.reserve1;
                Applied::Updated(i)
            }
            PoolKind::UniV3 => {
                let Some(state) = pool.v3.as_mut() else {
                    return Applied::NeedsResync(i);
                };
                if topic0 == IUniswapV3Pool::Swap::SIGNATURE_HASH
                    || topic0 == IPancakeV3Pool::Swap::SIGNATURE_HASH
                {
                    let (price, liquidity, tick) = if topic0 == IUniswapV3Pool::Swap::SIGNATURE_HASH
                    {
                        let Ok(ev) = log.log_decode::<IUniswapV3Pool::Swap>() else {
                            return Applied::NeedsResync(i);
                        };
                        let d = ev.inner.data;
                        (U256::from(d.sqrtPriceX96), d.liquidity, d.tick.as_i32())
                    } else {
                        let Ok(ev) = log.log_decode::<IPancakeV3Pool::Swap>() else {
                            return Applied::NeedsResync(i);
                        };
                        let d = ev.inner.data;
                        (U256::from(d.sqrtPriceX96), d.liquidity, d.tick.as_i32())
                    };
                    state.sqrt_price_x96 = price;
                    state.liquidity = liquidity;
                    state.tick = tick;
                    if state.near_window_edge() {
                        Applied::UpdatedNeedsResync(i)
                    } else {
                        Applied::Updated(i)
                    }
                } else if topic0 == IUniswapV3Pool::Mint::SIGNATURE_HASH {
                    let Ok(ev) = log.log_decode::<IUniswapV3Pool::Mint>() else {
                        return Applied::NeedsResync(i);
                    };
                    let d = ev.inner.data;
                    state.apply_liquidity(
                        d.tickLower.as_i32(),
                        d.tickUpper.as_i32(),
                        d.amount as i128,
                    );
                    Applied::Updated(i)
                } else if topic0 == IUniswapV3Pool::Burn::SIGNATURE_HASH {
                    let Ok(ev) = log.log_decode::<IUniswapV3Pool::Burn>() else {
                        return Applied::NeedsResync(i);
                    };
                    let d = ev.inner.data;
                    state.apply_liquidity(
                        d.tickLower.as_i32(),
                        d.tickUpper.as_i32(),
                        -(d.amount as i128),
                    );
                    Applied::Updated(i)
                } else {
                    Applied::Ignored
                }
            }
            _ => Applied::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Bytes, LogData};
    use alloy::sol_types::SolValue;
    use arb_core::v3::V3State;
    use std::collections::BTreeMap;

    fn rpc_log(address: Address, topics: Vec<B256>, data: Vec<u8>, removed: bool) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address,
                data: LogData::new_unchecked(topics, Bytes::from(data)),
            },
            removed,
            ..Default::default()
        }
    }

    fn v2_pool(addr: Address) -> Pool {
        Pool::new_cp(
            "u",
            addr,
            PoolKind::UniV2,
            Address::with_last_byte(1),
            Address::with_last_byte(2),
            30,
        )
    }

    #[test]
    fn fee_announcements_are_followed_only_from_our_factories() {
        let (pool, factory) = (Address::with_last_byte(9), Address::with_last_byte(77));
        let m = || Mirror::new(vec![v2_pool(pool)]).with_factories(vec![factory]);
        let log = |from| {
            let topics = vec![
                IAerodromeFactory::SetCustomFee::SIGNATURE_HASH,
                pool.into_word(),
            ];
            rpc_log(from, topics, U256::from(100).abi_encode(), false)
        };
        assert_eq!(m().apply(&log(factory)), Applied::FeeChanged(0));
        assert_eq!(
            m().apply(&log(Address::with_last_byte(78))),
            Applied::Ignored
        );
        // Someone else's pool.
        let mut other = Mirror::new(vec![]).with_factories(vec![factory]);
        assert_eq!(other.apply(&log(factory)), Applied::Ignored);
    }

    #[test]
    fn v2_sync_sets_reserves() {
        let a = Address::with_last_byte(9);
        let mut m = Mirror::new(vec![v2_pool(a)]);
        let data = (U256::from(111u64), U256::from(222u64)).abi_encode();
        let r = m.apply(&rpc_log(
            a,
            vec![IUniswapV2Pair::Sync::SIGNATURE_HASH],
            data,
            false,
        ));
        assert_eq!(r, Applied::Updated(0));
        assert_eq!(m.pools[0].reserve0, U256::from(111u64));
        assert_eq!(m.pools[0].reserve1, U256::from(222u64));
    }

    #[test]
    fn removed_logs_and_unknown_pools() {
        let a = Address::with_last_byte(9);
        let mut m = Mirror::new(vec![v2_pool(a)]);
        let data = (U256::from(1u64), U256::from(2u64)).abi_encode();
        assert_eq!(
            m.apply(&rpc_log(
                a,
                vec![IUniswapV2Pair::Sync::SIGNATURE_HASH],
                data.clone(),
                true
            )),
            Applied::NeedsResync(0)
        );
        assert_eq!(
            m.apply(&rpc_log(
                Address::with_last_byte(7),
                vec![IUniswapV2Pair::Sync::SIGNATURE_HASH],
                data,
                false
            )),
            Applied::Ignored
        );
    }

    #[test]
    fn v3_swap_and_mint() {
        let a = Address::with_last_byte(5);
        let mut p = Pool::new_cp(
            "v3",
            a,
            PoolKind::UniV3,
            Address::with_last_byte(1),
            Address::with_last_byte(2),
            500,
        );
        p.v3 = Some(V3State {
            sqrt_price_x96: U256::from(1u8) << 96usize,
            tick: 0,
            liquidity: 1000,
            tick_spacing: 10,
            ticks: BTreeMap::new(),
            window_lo: -10 * 256 * 5,
            window_hi: 10 * 256 * 5,
        });
        let mut m = Mirror::new(vec![p]);

        // Swap: data = amount0, amount1, sqrtPriceX96, liquidity, tick
        let new_price = U256::from(12345u64) << 80usize;
        let data = [
            alloy::primitives::I256::try_from(5).unwrap().abi_encode(),
            alloy::primitives::I256::try_from(-5).unwrap().abi_encode(),
            new_price.abi_encode(),
            U256::from(777u64).abi_encode(),
            alloy::primitives::I256::try_from(-42).unwrap().abi_encode(),
        ]
        .concat();
        let topics = vec![IUniswapV3Pool::Swap::SIGNATURE_HASH, B256::ZERO, B256::ZERO];
        assert_eq!(
            m.apply(&rpc_log(a, topics, data, false)),
            Applied::Updated(0)
        );
        let s = m.pools[0].v3.as_ref().unwrap();
        assert_eq!(
            (s.sqrt_price_x96, s.liquidity, s.tick),
            (new_price, 777, -42)
        );

        // Mint over [-100, 100) of 50: topics carry owner, tickLower, tickUpper.
        let t = |x: i32| {
            B256::from(
                alloy::primitives::I256::try_from(x)
                    .unwrap()
                    .to_be_bytes::<32>(),
            )
        };
        let topics = vec![
            IUniswapV3Pool::Mint::SIGNATURE_HASH,
            B256::ZERO,
            t(-100),
            t(100),
        ];
        let data = [
            Address::ZERO.abi_encode(),
            U256::from(50u64).abi_encode(),
            U256::from(1u64).abi_encode(),
            U256::from(1u64).abi_encode(),
        ]
        .concat();
        assert_eq!(
            m.apply(&rpc_log(a, topics, data, false)),
            Applied::Updated(0)
        );
        let s = m.pools[0].v3.as_ref().unwrap();
        assert_eq!(s.liquidity, 827);
        assert_eq!(s.ticks[&-100].liquidity_net, 50);
    }
}
