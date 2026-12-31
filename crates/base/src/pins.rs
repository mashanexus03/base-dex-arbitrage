//! State pins: Base "validity transactions" (`base_sendRawTransactionValidity`).
//!
//! Base can hold a signed transaction and include it only while storage
//! predicates hold, checked at the transaction's own position in the block.
//! A transaction that is never included pays no fee. Pinning each route
//! pool's price word to the exact value our math used means:
//!
//! - the trade can only land on the state it was priced on, so a stale or
//!   already-taken opportunity costs nothing (no revert gas), and
//! - the slow pre-send `eth_call` is no longer needed for safety, which is
//!   most of our reaction time.
//!
//! This module finds, per pool, the storage slot that holds the word our
//! math reads (V3 `slot0.sqrtPriceX96`, V2 packed reserves, Aerodrome
//! `reserve0`) by matching the chain against the bot's own copy once, then
//! builds the predicates. In shadow mode it only measures: do the pins match
//! at the candidate's block, and do they still hold one block later.
//! Nothing here sends a transaction.

use alloy::eips::BlockId;
use alloy::primitives::{Address, U256};
use alloy::providers::{DynProvider, Provider};
use anyhow::Result;
use arb_core::amm::{Pool, PoolKind};
use std::collections::HashMap;
use std::sync::Mutex;

/// Slots searched when looking for a pool's price word. Uniswap V2 keeps its
/// reserves in slot 8, Uniswap/PancakeSwap V3 `slot0` is slot 0; clones
/// (Aerodrome, Slipstream) keep initialised fields first: Aerodrome
/// `reserve0` was slot 20 on the pools checked on 22 Dec 2026.
pub const MAX_SLOT: u64 = 32;
/// Give up on a pool after this many failed searches (its copy may have been
/// stale at those blocks, so a few retries are allowed).
const MAX_SEARCHES: u32 = 3;

/// Where a pool's pinned word lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pin {
    pub slot: U256,
    pub mask: U256,
}

/// A storage predicate for one pool: the word at `pin.slot`, masked, must equal `value`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolPin {
    pub pool: Address,
    pub pin: Pin,
    pub value: U256,
}

fn low_bits(n: usize) -> U256 {
    (U256::from(1) << n) - U256::from(1)
}

/// The value our math used for this pool, and the masks it may be stored
/// under (packed in the low bits of a slot, or a full word). None if the
/// pool has no state yet or the value is zero (a zero word matches unused
/// slots, so it cannot identify the slot).
pub fn model_word(pool: &Pool) -> Option<(U256, Vec<U256>)> {
    let (value, masks) = match pool.kind {
        // slot0: sqrtPriceX96 (uint160) in the low bits.
        PoolKind::UniV3 => (pool.v3.as_ref()?.sqrt_price_x96, vec![low_bits(160)]),
        // reserve0 (uint112) | reserve1 (uint112) | blockTimestampLast.
        PoolKind::UniV2 => (pool.reserve0, vec![low_bits(112)]),
        // uint256 reserve0 in its own slot (or packed in older forks).
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => {
            (pool.reserve0, vec![U256::MAX, low_bits(112)])
        }
    };
    (!value.is_zero()).then_some((value, masks))
}

/// The first (slot, mask) whose masked word equals `value`.
pub fn find_in(words: &[U256], value: U256, masks: &[U256]) -> Option<Pin> {
    for (slot, w) in words.iter().enumerate() {
        for &mask in masks {
            if *w & mask == value & mask {
                return Some(Pin {
                    slot: U256::from(slot),
                    mask,
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
enum Known {
    Found(Pin),
    Missing(u32),
}

/// Pin result for one candidate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PinCheck {
    /// Route pools whose price slot is known.
    pub found: u32,
    /// Route pools in total.
    pub pools: u32,
    /// Every pool pinned and every pinned word equals our copy at the block.
    pub all_match: bool,
    /// The pins, for building the validity request (empty unless all found).
    pub pins: Vec<PoolPin>,
}

/// Cache of discovered slots, shared by the simulation workers.
#[derive(Default)]
pub struct PinBook {
    known: Mutex<HashMap<Address, Known>>,
    /// Pools being searched right now (one search per pool at a time).
    searching: Mutex<std::collections::HashSet<Address>>,
}

impl PinBook {
    fn get(&self, pool: Address) -> Option<Known> {
        self.known.lock().ok()?.get(&pool).copied()
    }

    fn put(&self, pool: Address, k: Known) {
        if let Ok(mut m) = self.known.lock() {
            m.insert(pool, k);
        }
    }

    /// Record a slot already verified against the chain (by the local simulator).
    pub fn set(&self, pool: Address, pin: Pin) {
        self.put(pool, Known::Found(pin));
    }

    /// Slot for `pool`, searching the chain at `block` if not known yet.
    async fn pin_for(&self, p: &DynProvider, pool: &Pool, block: u64) -> Option<Pin> {
        let tries = match self.get(pool.address) {
            Some(Known::Found(pin)) => return Some(pin),
            Some(Known::Missing(n)) if n >= MAX_SEARCHES => return None,
            Some(Known::Missing(n)) => n,
            None => 0,
        };
        let (value, masks) = model_word(pool)?;
        if !self
            .searching
            .lock()
            .map(|mut s| s.insert(pool.address))
            .unwrap_or(false)
        {
            return None; // another task is searching this pool
        }
        let found = self.search(p, pool, block, value, &masks, tries).await;
        if let Ok(mut s) = self.searching.lock() {
            s.remove(&pool.address);
        }
        found
    }

    async fn search(
        &self,
        p: &DynProvider,
        pool: &Pool,
        block: u64,
        value: U256,
        masks: &[U256],
        tries: u32,
    ) -> Option<Pin> {
        let mut words = Vec::with_capacity(MAX_SLOT as usize);
        for slot in 0..MAX_SLOT {
            match word_at(p, pool.address, U256::from(slot), block).await {
                Ok(w) => words.push(w),
                Err(e) => {
                    tracing::debug!(pool = %pool.address, error = %format!("{e:#}"), "pin search: read failed");
                    return None; // not counted as a miss: try again later
                }
            }
            if let Some(pin) = find_in(&words, value, masks) {
                self.put(pool.address, Known::Found(pin));
                return Some(pin);
            }
        }
        tracing::info!(pool = %pool.address, dex = %pool.dex, "pin search: no slot matched our copy");
        self.put(pool.address, Known::Missing(tries + 1));
        None
    }

    /// Pins for every route pool from the cache and the bot's own copy, with
    /// no RPC call; `None` unless every pool's slot is already known.
    pub fn cached(&self, route: &[Pool]) -> Option<Vec<PoolPin>> {
        route
            .iter()
            .map(|pool| {
                let Some(Known::Found(pin)) = self.get(pool.address) else {
                    return None;
                };
                let (value, _) = model_word(pool)?;
                Some(PoolPin {
                    pool: pool.address,
                    pin,
                    value: value & pin.mask,
                })
            })
            .collect()
    }

    /// Pins for every route pool, checked against the chain at `block`.
    pub async fn check(&self, p: &DynProvider, route: &[Pool], block: u64) -> PinCheck {
        let mut out = PinCheck {
            pools: route.len() as u32,
            all_match: true,
            ..Default::default()
        };
        for pool in route {
            let Some(pin) = self.pin_for(p, pool, block).await else {
                out.all_match = false;
                continue;
            };
            out.found += 1;
            let Some((value, _)) = model_word(pool) else {
                out.all_match = false;
                continue;
            };
            let pp = PoolPin {
                pool: pool.address,
                pin,
                value: value & pin.mask,
            };
            match holds(p, &pp, block).await {
                Ok(true) => out.pins.push(pp),
                _ => out.all_match = false,
            }
        }
        if !out.all_match {
            out.pins.clear();
        }
        out
    }
}

async fn word_at(p: &DynProvider, addr: Address, slot: U256, block: u64) -> Result<U256> {
    Ok(p.get_storage_at(addr, slot)
        .block_id(BlockId::number(block))
        .await?)
}

/// The pinned word equals its value on the state after `block`.
pub async fn holds(p: &DynProvider, pin: &PoolPin, block: u64) -> Result<bool> {
    let w = word_at(p, pin.pool, pin.pin.slot, block).await?;
    Ok(w & pin.pin.mask == pin.value)
}

/// Every pin still holds after `block` (None if a read failed).
pub async fn all_hold(p: &DynProvider, pins: &[PoolPin], block: u64) -> Option<bool> {
    for pin in pins {
        if !holds(p, pin, block).await.ok()? {
            return Some(false);
        }
    }
    Some(true)
}

fn hex(v: U256) -> String {
    format!("{v:#x}")
}

/// The second parameter of `base_sendRawTransactionValidity`: one storage
/// predicate per pin and the required `block_number` upper bound.
pub fn validity_options(pins: &[PoolPin], last_block: u64) -> serde_json::Value {
    let mut validity: Vec<serde_json::Value> = pins
        .iter()
        .map(|p| {
            let mut params = serde_json::json!({
                "address": p.pool.to_string(),
                "slot": hex(p.pin.slot),
                "op": "=",
                "value": hex(p.value),
            });
            if p.pin.mask != U256::MAX {
                params["mask"] = hex(p.pin.mask).into();
            }
            serde_json::json!({ "type": "storage", "params": params })
        })
        .collect();
    validity.push(serde_json::json!({
        "type": "block_number",
        "params": { "op": "<=", "value": format!("{last_block:#x}") },
    }));
    serde_json::json!({ "validity": validity })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn finds_packed_and_full_words() {
        let r0 = U256::from(123_456_789u64);
        // V2: reserve1 and the timestamp packed above reserve0 in slot 8.
        let packed = r0 | (U256::from(42u64) << 112) | (U256::from(1_700_000_000u64) << 224);
        let mut words = vec![U256::from(7u64); 8];
        words.push(packed);
        assert_eq!(
            find_in(&words, r0, &[low_bits(112)]),
            Some(Pin {
                slot: U256::from(8),
                mask: low_bits(112)
            })
        );
        // Aerodrome: reserve0 in a slot of its own.
        let words = vec![U256::ZERO, U256::from(5u64), r0];
        assert_eq!(
            find_in(&words, r0, &[U256::MAX, low_bits(112)]),
            Some(Pin {
                slot: U256::from(2),
                mask: U256::MAX
            })
        );
        // V3 slot0: sqrtPrice in the low 160 bits, tick and flags above.
        let sp = U256::from(79_228_162_514_264_337_593_543_950_336u128);
        let slot0 = sp | (U256::from(0x00ff_ffffu64) << 160) | (U256::from(1u64) << 232);
        assert_eq!(
            find_in(&[slot0], sp, &[low_bits(160)]),
            Some(Pin {
                slot: U256::ZERO,
                mask: low_bits(160)
            })
        );
        assert_eq!(find_in(&[U256::from(1u64)], r0, &[low_bits(112)]), None);
    }

    #[test]
    fn zero_values_never_pin() {
        let mut p = Pool::new_cp(
            "uniswap_v2",
            Address::ZERO,
            PoolKind::UniV2,
            Address::ZERO,
            Address::repeat_byte(1),
            30,
        );
        p.reserve1 = U256::from(1u64);
        assert!(model_word(&p).is_none());
        p.reserve0 = U256::from(9u64);
        assert_eq!(model_word(&p).unwrap().0, U256::from(9u64));
    }

    #[test]
    fn cached_pins_need_every_pool_and_use_our_copy() {
        let mut a = Pool::new_cp(
            "uniswap_v2",
            Address::repeat_byte(0xa),
            PoolKind::UniV2,
            Address::ZERO,
            Address::repeat_byte(1),
            30,
        );
        a.reserve0 = U256::from(500u64) | (U256::from(1u64) << 120); // above the mask
        let mut b = a.clone();
        b.address = Address::repeat_byte(0xb);
        let book = PinBook::default();
        book.put(
            a.address,
            Known::Found(Pin {
                slot: U256::from(8),
                mask: low_bits(112),
            }),
        );
        assert!(book.cached(&[a.clone(), b.clone()]).is_none());
        book.put(b.address, Known::Missing(1));
        assert!(book.cached(&[a.clone(), b.clone()]).is_none());
        let pins = book.cached(std::slice::from_ref(&a)).unwrap();
        assert_eq!(pins[0].value, U256::from(500u64));
        assert_eq!(pins[0].pin.slot, U256::from(8));
    }

    #[test]
    fn validity_options_match_the_documented_shape() {
        let pins = [
            PoolPin {
                pool: address!("0x9c087Eb773291e50CF6c6a90ef0F4500e349B903"),
                pin: Pin {
                    slot: U256::ZERO,
                    mask: low_bits(160),
                },
                value: U256::from(0xabcdu64),
            },
            PoolPin {
                pool: address!("0xDb79CecFd1897D2F60B0Ea7Af072CA9A9e71047c"),
                pin: Pin {
                    slot: U256::from(9),
                    mask: U256::MAX,
                },
                value: U256::from(10u64),
            },
        ];
        let v = validity_options(&pins, 0x10000a);
        let list = v["validity"].as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["type"], "storage");
        assert_eq!(list[0]["params"]["slot"], "0x0");
        assert_eq!(list[0]["params"]["op"], "=");
        assert_eq!(list[0]["params"]["value"], "0xabcd");
        assert_eq!(
            list[0]["params"]["mask"],
            "0xffffffffffffffffffffffffffffffffffffffff"
        );
        assert!(list[1]["params"].get("mask").is_none());
        assert_eq!(list[2]["type"], "block_number");
        assert_eq!(list[2]["params"]["op"], "<=");
        assert_eq!(list[2]["params"]["value"], "0x10000a");
    }
}
