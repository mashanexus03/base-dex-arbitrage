//! The chain state the local simulator reads.
//!
//! [`BaseState`] holds contract code and storage slots downloaded in the
//! background. [`View`] is what one simulation sees: that download with the
//! candidate's own pool copies written on top (reserves, V3 price, active
//! liquidity, ticks and tick bitmap), so a run uses exactly the state our
//! math used and never touches the network.
//!
//! Anything that was not downloaded is an error ([`Need`]), never a zero: a
//! simulation that hits it stops and is reported as "state not ready".

use crate::bindings::*;
use crate::discovery;
use crate::pins::Pin;
use alloy::eips::BlockId;
use alloy::primitives::{address, keccak256, Address, Bytes, B256, U256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::state::StateOverridesBuilder;
use alloy::sol_types::{SolCall, SolValue};
use anyhow::{bail, Context, Result};
use arb_core::amm::{Pool, PoolKind};
use arb_core::v3::{TickInfo, V3State};
use revm::bytecode::Bytecode;
use revm::database_interface::{DBErrorMarker, Database};
use revm::state::AccountInfo;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::RwLock;
use std::time::Instant;

/// Reads the storage slots listed in its calldata (32 bytes each) and
/// returns their values. Placed over a contract's code with an `eth_call`
/// state override, it reads any number of that contract's slots in one call.
const SLOT_READER: [u8; 24] = [
    0x5f, // PUSH0            i = 0
    0x5b, // JUMPDEST         loop:
    0x80, 0x36, 0x11, 0x15, // calldatasize > i ? else goto end
    0x60, 0x14, 0x57, // PUSH1 end JUMPI
    0x80, 0x35, 0x54, // sload(calldataload(i))
    0x81, 0x52, // mstore(i, value)
    0x60, 0x20, 0x01, // i += 32
    0x60, 0x01, 0x56, // goto loop
    0x5b, 0x36, 0x5f, 0xf3, // end: return(0, calldatasize)
];

/// Slots per `eth_call`: about 3.5M gas, far below hosted `eth_call` caps.
const SLOTS_PER_CALL: usize = 1500;

/// OpenZeppelin 5 upgradeable tokens keep balances in this namespaced mapping.
const OZ_ERC20_NAMESPACE: U256 = U256::from_be_bytes(alloy::primitives::hex!(
    "52c63247e1f47db19d5ce0460030c497f067ca4cebf71ba98eeadabe20bace00"
));
/// Balance mappings are searched for at slots 0 to this.
const MAX_BALANCE_SLOT: u64 = 300;
/// Coinbase tokens (USDC, cbBTC) keep a blocklist flag in the top bit of the
/// balance word; it is kept when a balance is written.
const TOP_BIT: usize = 255;

/// PancakeSwap V3: `lmPool`, right after the 65,535 observations from slot 9.
/// Read in the background like every other slot; listed for the first load.
const PANCAKE_LM_POOL_SLOT: u64 = 9 + 65_535;

/// Something a simulation needed that is not downloaded.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Need {
    Account(Address),
    Slot(Address, U256),
    /// Can't be fixed by downloading (outside the tick window, unsupported token, ...).
    Never(String),
}

impl std::fmt::Display for Need {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Need::Account(a) => write!(f, "code of {a} not loaded"),
            Need::Slot(a, s) => write!(f, "slot {s:#x} of {a} not loaded"),
            Need::Never(why) => f.write_str(why),
        }
    }
}
impl std::error::Error for Need {}
impl DBErrorMarker for Need {}

/// Where a pool keeps the words our mirror tracks. Verified against the
/// pool's own view functions at one block before it is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layout {
    /// Reserves packed in slot 8.
    UniV2,
    /// `reserve0` in slot 20, `reserve1` in slot 21.
    Aerodrome,
    /// slot0 = 0, liquidity = 4, ticks = 5, tickBitmap = 6.
    UniV3,
    /// slot0 = 0 (and 1), liquidity = 5, ticks = 6, tickBitmap = 7.
    PancakeV3,
}

impl Layout {
    /// (liquidity, ticks, tickBitmap) slots of a V3 pool.
    fn v3_slots(self) -> Option<(u64, u64, u64)> {
        match self {
            Layout::UniV3 => Some((4, 5, 6)),
            Layout::PancakeV3 => Some((5, 6, 7)),
            _ => None,
        }
    }

    /// The price word, as the pinned send uses it.
    pub fn pin(self) -> Pin {
        let (slot, mask) = match self {
            Layout::UniV2 => (8u64, low_bits(112)),
            Layout::Aerodrome => (20, U256::MAX),
            Layout::UniV3 | Layout::PancakeV3 => (0, low_bits(160)),
        };
        Pin {
            slot: U256::from(slot),
            mask,
        }
    }
}

fn low_bits(n: usize) -> U256 {
    (U256::from(1) << n) - U256::from(1)
}

/// Storage slot of `map[key]` for a mapping at `base`.
pub fn map_slot(key: B256, base: U256) -> U256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(key.as_slice());
    buf[32..].copy_from_slice(&base.to_be_bytes::<32>());
    keccak256(buf).into()
}

fn int_key(x: i32) -> B256 {
    let fill = if x < 0 { 0xff } else { 0 };
    let mut b = [fill; 32];
    b[28..].copy_from_slice(&x.to_be_bytes());
    B256::from(b)
}

/// How a token stores balances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceMap {
    base: U256,
    /// Vyper hashes (slot, key) instead of (key, slot).
    vyper: bool,
}

impl BalanceMap {
    pub fn slot(&self, holder: Address) -> U256 {
        let key = holder.into_word();
        if self.vyper {
            map_slot(B256::from(self.base), key.into())
        } else {
            map_slot(key, self.base)
        }
    }

    /// The mapping for which `slot` is `holder`'s balance.
    pub fn find(slot: U256, holder: Address) -> Option<BalanceMap> {
        (0..=MAX_BALANCE_SLOT)
            .map(U256::from)
            .chain([OZ_ERC20_NAMESPACE])
            .flat_map(|base| [false, true].map(|vyper| BalanceMap { base, vyper }))
            .find(|m| m.slot(holder) == slot)
    }
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    value: U256,
    /// Fee counters of a V3 tick: they only affect gas, and there are too
    /// many to re-read every minute.
    tick_extra: bool,
}

/// Downloaded chain state (see the module docs).
#[derive(Clone, Default)]
pub struct BaseState {
    accounts: HashMap<Address, AccountInfo>,
    slots: HashMap<(Address, U256), Slot>,
    pub balances: HashMap<Address, BalanceMap>,
    pub layouts: HashMap<Address, Layout>,
    /// Contracts the local simulator must not run, and why.
    pub excluded: HashMap<Address, String>,
    /// When every refreshed slot was last re-read.
    pub refreshed: Option<Instant>,
}

/// B20 tokens (`0xB200...`, `0xB201...`) and their factory run inside Base
/// itself, not as contract code, so revm cannot execute them.
fn is_base_native(a: Address) -> bool {
    a[0] == 0xb2 && matches!(a[1], 0x00 | 0x01 | 0x0f)
}

impl BaseState {
    pub fn insert_code(&mut self, a: Address, code: Bytes) {
        if is_base_native(a) {
            self.exclude(a, "Base-native token (runs inside Base, not in the EVM)");
        } else if code.is_empty() {
            self.exclude(a, "no contract code at this address");
        } else {
            match Bytecode::new_raw_checked(code) {
                Ok(code) => {
                    let info = AccountInfo {
                        nonce: 1,
                        code_hash: code.hash_slow(),
                        code: Some(code),
                        ..Default::default()
                    };
                    self.accounts.insert(a, info);
                }
                Err(e) => self.exclude(a, &format!("code revm cannot run: {e}")),
            }
        }
    }

    pub fn exclude(&mut self, a: Address, why: &str) {
        self.excluded.insert(a, why.to_string());
    }

    pub fn insert_slot(&mut self, a: Address, slot: U256, value: U256) {
        let tick_extra = false;
        self.slots.insert((a, slot), Slot { value, tick_extra });
    }

    fn insert_tick_extra(&mut self, a: Address, slot: U256, value: U256) {
        let tick_extra = true;
        self.slots.insert((a, slot), Slot { value, tick_extra });
    }

    pub fn slot(&self, a: Address, slot: U256) -> Option<U256> {
        self.slots.get(&(a, slot)).map(|s| s.value)
    }

    pub fn len(&self) -> (usize, usize) {
        (self.accounts.len(), self.slots.len())
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// Every slot the periodic refresh re-reads.
    pub fn refresh_list(&self) -> Vec<(Address, U256)> {
        self.slots
            .iter()
            .filter(|(_, s)| !s.tick_extra)
            .map(|(k, _)| *k)
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum V3Word {
    Tick(i32),
    Bitmap(i32),
}

/// Which V3 storage slots are ticks and bitmap words. A slot is a hash, so it
/// can't be read backwards; the ones a pool can touch are computed once and
/// shared by all pools with the same layout.
#[derive(Default)]
pub struct SlotIndex {
    words: RwLock<HashMap<(Layout, U256), V3Word>>,
}

impl SlotIndex {
    fn get(&self, layout: Layout, slot: U256) -> Option<V3Word> {
        self.words.read().ok()?.get(&(layout, slot)).copied()
    }

    /// Add every tick of `s`, and its bitmap words plus a margin outside the
    /// window (so that a read out there is recognised, not taken for unknown).
    fn learn(&self, layout: Layout, s: &V3State) {
        let Some((_, ticks, bitmap)) = layout.v3_slots() else {
            return;
        };
        let (lo, hi) = window_words(s);
        let Ok(mut m) = self.words.write() else {
            return;
        };
        for w in lo - 4..=hi + 4 {
            m.insert(
                (layout, map_slot(int_key(w), U256::from(bitmap))),
                V3Word::Bitmap(w),
            );
        }
        for &t in s.ticks.keys() {
            m.insert(
                (layout, map_slot(int_key(t), U256::from(ticks))),
                V3Word::Tick(t),
            );
        }
    }
}

/// First and last bitmap word the mirror indexed.
fn window_words(s: &V3State) -> (i32, i32) {
    let per_word = s.tick_spacing * 256;
    (
        s.window_lo.div_euclid(per_word),
        s.window_hi.div_euclid(per_word),
    )
}

fn bitmap_word(ticks: &BTreeMap<i32, TickInfo>, spacing: i32, w: i32) -> U256 {
    let lo = w * 256 * spacing;
    let mut word = U256::ZERO;
    for (t, i) in ticks.range(lo..lo + 256 * spacing) {
        if i.liquidity_gross > 0 {
            word |= U256::from(1) << ((t - lo) / spacing) as usize;
        }
    }
    word
}

/// One simulation's view of the chain: `base` with `pools` written on top.
pub struct View<'a> {
    base: &'a BaseState,
    index: &'a SlotIndex,
    caller: Address,
    pools: Vec<(&'a Pool, Layout)>,
    /// Token balances of V2 and Aerodrome pools, equal to our reserves.
    balances: Vec<((Address, U256), U256)>,
}

impl<'a> View<'a> {
    pub fn new(
        base: &'a BaseState,
        index: &'a SlotIndex,
        caller: Address,
        pools: impl IntoIterator<Item = &'a Pool>,
    ) -> Result<Self, Need> {
        let mut v = View {
            base,
            index,
            caller,
            pools: Vec::new(),
            balances: Vec::new(),
        };
        for p in pools {
            for a in [p.address, p.token0, p.token1] {
                if let Some(why) = base.excluded.get(&a) {
                    return Err(Need::Never(format!("{a}: {why}")));
                }
            }
            let Some(&layout) = base.layouts.get(&p.address) else {
                return Err(Need::Never(format!("pool {} not verified yet", p.address)));
            };
            if p.kind != PoolKind::UniV3 {
                for (token, reserve) in [(p.token0, p.reserve0), (p.token1, p.reserve1)] {
                    let Some(map) = base.balances.get(&token) else {
                        return Err(Need::Never(format!("balance storage of {token} unknown")));
                    };
                    let slot = map.slot(p.address);
                    let Some(old) = base.slot(token, slot) else {
                        return Err(Need::Slot(token, slot));
                    };
                    let flag = old & (U256::from(1) << TOP_BIT);
                    v.balances.push(((token, slot), reserve | flag));
                }
            }
            v.pools.push((p, layout));
        }
        Ok(v)
    }

    fn loaded(&self, a: Address, slot: U256) -> Result<U256, Need> {
        self.base.slot(a, slot).ok_or(Need::Slot(a, slot))
    }

    fn pool_word(&self, p: &Pool, layout: Layout, slot: U256) -> Result<U256, Need> {
        let small = |n: u64| slot == U256::from(n);
        match layout {
            Layout::UniV2 if small(8) => {
                let old = self.loaded(p.address, slot)?;
                return Ok(((old >> 224) << 224) | (p.reserve1 << 112) | p.reserve0);
            }
            Layout::Aerodrome if small(20) => return Ok(p.reserve0),
            Layout::Aerodrome if small(21) => return Ok(p.reserve1),
            _ => {}
        }
        let Some((liquidity, _, _)) = layout.v3_slots() else {
            return self.loaded(p.address, slot);
        };
        let Some(s) = p.v3.as_ref() else {
            return Err(Need::Never(format!("no V3 state for {}", p.address)));
        };
        if small(0) {
            let old = self.loaded(p.address, slot)?;
            let tick = U256::from(s.tick as u32 & 0x00ff_ffff) << 160;
            return Ok(((old >> 184) << 184) | tick | s.sqrt_price_x96);
        }
        if small(liquidity) {
            let old = self.loaded(p.address, slot)?;
            return Ok(((old >> 128) << 128) | U256::from(s.liquidity));
        }
        // Mapping slots are hashes, far above any plain field.
        if slot < U256::from(1u64 << 32) {
            return self.loaded(p.address, slot);
        }
        let mut word = self.index.get(layout, slot);
        if word.is_none() {
            if let Some(v) = self.base.slot(p.address, slot) {
                return Ok(v);
            }
            self.index.learn(layout, s);
            word = self.index.get(layout, slot);
        }
        match word {
            Some(V3Word::Tick(t)) => {
                if t < s.window_lo || t > s.window_hi {
                    return Err(Need::Never(format!("tick {t} is outside our tick window")));
                }
                let i = s.ticks.get(&t).copied().unwrap_or_default();
                Ok(U256::from(i.liquidity_gross) | (U256::from(i.liquidity_net as u128) << 128))
            }
            Some(V3Word::Bitmap(w)) => {
                let (lo, hi) = window_words(s);
                if w < lo || w > hi {
                    return Err(Need::Never(format!(
                        "tick bitmap word {w} is outside our tick window"
                    )));
                }
                Ok(bitmap_word(&s.ticks, s.tick_spacing, w))
            }
            None => Err(Need::Slot(p.address, slot)),
        }
    }
}

impl Database for View<'_> {
    type Error = Need;

    fn basic(&mut self, a: Address) -> Result<Option<AccountInfo>, Need> {
        if let Some(why) = self.base.excluded.get(&a) {
            return Err(Need::Never(format!("{a}: {why}")));
        }
        if let Some(i) = self.base.accounts.get(&a) {
            return Ok(Some(i.clone()));
        }
        // The sender, the (zero) block builder and precompiles have no code.
        if a == self.caller || a[..18] == [0u8; 18] {
            return Ok(None);
        }
        Err(Need::Account(a))
    }

    fn code_by_hash(&mut self, h: B256) -> Result<Bytecode, Need> {
        Err(Need::Never(format!("code {h} requested by hash")))
    }

    fn storage(&mut self, a: Address, slot: U256) -> Result<U256, Need> {
        if let Some(&(p, layout)) = self.pools.iter().find(|(p, _)| p.address == a) {
            return self.pool_word(p, layout, slot);
        }
        if let Some((_, v)) = self.balances.iter().find(|(k, _)| *k == (a, slot)) {
            return Ok(*v);
        }
        self.loaded(a, slot)
    }

    fn block_hash(&mut self, _: u64) -> Result<B256, Need> {
        Err(Need::Never("BLOCKHASH is not available locally".into()))
    }
}

/// Read many storage slots at one block, 1,500 per `eth_call`.
pub async fn read_slots(
    provider: &DynProvider,
    block: u64,
    want: &[(Address, U256)],
) -> Result<Vec<U256>> {
    let mut out = Vec::with_capacity(want.len());
    for chunk in want.chunks(SLOTS_PER_CALL) {
        // One sub-call per contract, keeping where each value belongs.
        let mut by_contract: BTreeMap<Address, Vec<usize>> = BTreeMap::new();
        for (i, (a, _)) in chunk.iter().enumerate() {
            by_contract.entry(*a).or_default().push(i);
        }
        let mut overrides = StateOverridesBuilder::default();
        let mut calls = Vec::with_capacity(by_contract.len());
        for (a, idx) in &by_contract {
            overrides = overrides.with_code(*a, Bytes::from_static(&SLOT_READER));
            let data: Vec<u8> = idx
                .iter()
                .flat_map(|&i| chunk[i].1.to_be_bytes::<32>())
                .collect();
            calls.push(IMulticall3::Call3 {
                target: *a,
                allowFailure: false,
                callData: data.into(),
            });
        }
        let results = IMulticall3::new(discovery::MULTICALL3, provider)
            .aggregate3(calls)
            .state(overrides.build())
            .block(BlockId::number(block))
            .call()
            .await
            .context("reading storage slots")?;
        let mut values = vec![U256::ZERO; chunk.len()];
        if results.len() != by_contract.len() {
            bail!("storage read returned the wrong number of results");
        }
        for (r, idx) in results.iter().zip(by_contract.values()) {
            if r.returnData.len() != idx.len() * 32 {
                bail!("storage read returned the wrong length");
            }
            for (word, &i) in r.returnData.as_chunks::<32>().0.iter().zip(idx) {
                values[i] = U256::from_be_slice(word);
            }
        }
        out.extend(values);
    }
    Ok(out)
}

/// Download everything in `needs` into `state`.
pub async fn fetch(
    provider: &DynProvider,
    state: &mut BaseState,
    block: u64,
    needs: &BTreeSet<Need>,
) -> Result<()> {
    let mut slots = Vec::new();
    for n in needs {
        match n {
            Need::Account(a) => {
                let code = provider
                    .get_code_at(*a)
                    .block_id(BlockId::number(block))
                    .await
                    .with_context(|| format!("reading code of {a}"))?;
                state.insert_code(*a, code);
            }
            Need::Slot(a, s) => slots.push((*a, *s)),
            Need::Never(_) => {}
        }
    }
    let values = read_slots(provider, block, &slots).await?;
    for ((a, s), v) in slots.into_iter().zip(values) {
        state.insert_slot(a, s, v);
    }
    Ok(())
}

/// The fee-counter slots of every known tick (needed when a swap crosses it).
pub fn tick_extra_slots(state: &BaseState, pools: &[Pool]) -> Vec<(Address, U256)> {
    let mut want = Vec::new();
    for p in pools {
        let Some((_, ticks, _)) = state.layouts.get(&p.address).and_then(|l| l.v3_slots()) else {
            continue;
        };
        for t in p.v3.iter().flat_map(|s| s.ticks.keys()) {
            let word0 = map_slot(int_key(*t), U256::from(ticks));
            want.extend((1..=3u64).map(|n| (p.address, word0.wrapping_add(U256::from(n)))));
        }
    }
    want
}

/// The price-history slots each V3 pool's next swap may touch: the newest
/// observation and the one it would write. Pools read them only when a swap
/// moves the tick, so a small probe trade does not reveal them.
pub fn observation_slots(state: &BaseState, pools: &[Pool]) -> Vec<(Address, U256)> {
    let mut want = Vec::new();
    for p in pools {
        let Some(&layout) = state.layouts.get(&p.address) else {
            continue;
        };
        let Some((_, _, bitmap)) = layout.v3_slots() else {
            continue;
        };
        let Some(s0) = state.slot(p.address, U256::ZERO) else {
            continue;
        };
        // `observations` follows tickBitmap and positions. slot0 packs the
        // newest index, the array's size and its next size above the tick.
        let first = bitmap + 2;
        let field = |shift: usize| ((s0 >> shift) & low_bits(16)).to::<u64>();
        let (index, size, next_size) = (field(184), field(200), field(216));
        let after = [size, next_size].map(|n| (index + 1) % n.max(1));
        let mut slots = vec![index, after[0], after[1]];
        slots.sort_unstable();
        slots.dedup();
        want.extend(slots.iter().map(|i| (p.address, U256::from(first + i))));
    }
    want
}

/// Download [`tick_extra_slots`].
pub async fn load_tick_extras(
    provider: &DynProvider,
    state: &mut BaseState,
    block: u64,
    pools: &[Pool],
) -> Result<()> {
    let want = tick_extra_slots(state, pools);
    let values = read_slots(provider, block, &want).await?;
    for ((a, s), v) in want.into_iter().zip(values) {
        state.insert_tick_extra(a, s, v);
    }
    Ok(())
}

/// Find and verify each pool's storage layout: its raw slots must equal what
/// its own view functions return at the same block. Pools that don't match
/// are excluded from local simulation. `state.balances` must be known first.
pub async fn verify_layouts(
    provider: &DynProvider,
    state: &mut BaseState,
    block: u64,
    pools: &[Pool],
) -> Result<()> {
    struct Check<'a> {
        pool: &'a Pool,
        slots: std::ops::Range<usize>,
        views: std::ops::Range<usize>,
    }
    let mut want: Vec<(Address, U256)> = Vec::new();
    let mut calls: Vec<(Address, Vec<u8>)> = Vec::new();
    let mut checks = Vec::new();
    for pool in pools {
        if state.layouts.contains_key(&pool.address) || state.excluded.contains_key(&pool.address) {
            continue;
        }
        let (s0, v0) = (want.len(), calls.len());
        match pool.kind {
            PoolKind::UniV3 => {
                let Some(s) = pool.v3.as_ref() else { continue };
                let word = s.tick.div_euclid(s.tick_spacing).div_euclid(256);
                want.extend([0u64, 4, 5, 1, 2, 3].map(|n| (pool.address, U256::from(n))));
                want.extend(
                    [6u64, 7].map(|b| (pool.address, map_slot(int_key(word), U256::from(b)))),
                );
                calls.push((pool.address, IUniswapV3Pool::slot0Call {}.abi_encode()));
                calls.push((pool.address, IUniswapV3Pool::liquidityCall {}.abi_encode()));
                calls.push((
                    pool.address,
                    IUniswapV3Pool::tickBitmapCall {
                        wordPosition: word as i16,
                    }
                    .abi_encode(),
                ));
            }
            _ => {
                let fields: &[u64] = if pool.kind == PoolKind::UniV2 {
                    &[8]
                } else {
                    &[20, 21]
                };
                want.extend(fields.iter().map(|n| (pool.address, U256::from(*n))));
                for t in [pool.token0, pool.token1] {
                    if let Some(m) = state.balances.get(&t) {
                        want.push((t, m.slot(pool.address)));
                    }
                }
                calls.push((
                    pool.address,
                    IAerodromePool::getReservesCall {}.abi_encode(),
                ));
            }
        }
        checks.push(Check {
            pool,
            slots: s0..want.len(),
            views: v0..calls.len(),
        });
    }
    let words = read_slots(provider, block, &want).await?;
    let views = discovery::multicall(provider, BlockId::number(block), calls).await?;
    for c in checks {
        let w = &words[c.slots.clone()];
        let view = |i: usize| -> Option<Vec<U256>> {
            let d = views[c.views.clone()].get(i)?.as_ref()?;
            Some(
                d.as_chunks::<32>()
                    .0
                    .iter()
                    .map(|w| U256::from_be_bytes(*w))
                    .collect(),
            )
        };
        let found = match c.pool.kind {
            PoolKind::UniV3 => match (view(0), view(1), view(2)) {
                (Some(s0), Some(liq), Some(bm)) if s0.len() >= 2 => {
                    let price = w[0] & low_bits(160) == s0[0];
                    let tick = (w[0] >> 160) & low_bits(24) == s0[1] & low_bits(24);
                    let is = |l: U256, b: U256| {
                        price && tick && Some(&l) == liq.first() && Some(&b) == bm.first()
                    };
                    // [slot0, 4, 5, 1, 2, 3, bitmap at 6, bitmap at 7]
                    match (is(w[1], w[6]), is(w[2], w[7])) {
                        (true, false) => Some(Layout::UniV3),
                        (false, true) => Some(Layout::PancakeV3),
                        _ => None,
                    }
                }
                _ => None,
            },
            kind => view(0).filter(|r| r.len() >= 2).and_then(|r| {
                let v2 = kind == PoolKind::UniV2;
                let (r0, r1) = if v2 {
                    (w[0] & low_bits(112), (w[0] >> 112) & low_bits(112))
                } else {
                    (w[0], w[1])
                };
                let held = &w[if v2 { 1 } else { 2 }..];
                // Raw balances must cover the reserves; if they don't, the
                // token does not store plain balances (rebasing, shares).
                let plain = held.len() == 2
                    && held[0] & low_bits(TOP_BIT) >= r0
                    && held[1] & low_bits(TOP_BIT) >= r1;
                (r0 == r[0] && r1 == r[1] && plain).then_some(if v2 {
                    Layout::UniV2
                } else {
                    Layout::Aerodrome
                })
            }),
        };
        match found {
            Some(layout) => {
                state.layouts.insert(c.pool.address, layout);
                for (k, v) in want[c.slots.clone()].iter().zip(w) {
                    // Bitmap words come from the mirror, never from here.
                    if k.1 < U256::from(1u64 << 32) || k.0 != c.pool.address {
                        state.insert_slot(k.0, k.1, *v);
                    }
                }
                if layout == Layout::PancakeV3 {
                    let slot = U256::from(PANCAKE_LM_POOL_SLOT);
                    let v = read_slots(provider, block, &[(c.pool.address, slot)]).await?;
                    state.insert_slot(c.pool.address, slot, v[0]);
                }
            }
            None => state.exclude(
                c.pool.address,
                "its storage does not match its own view functions",
            ),
        }
    }
    Ok(())
}

/// Aerodrome factory of the pools, for the fee check.
pub fn aerodrome_fee_call(pool: &Pool) -> Bytes {
    IAerodromeFactory::getFeeCall {
        pool: pool.address,
        stable: pool.kind == PoolKind::AerodromeStable,
    }
    .abi_encode()
    .into()
}

/// `balanceOf(holder)` calldata.
pub fn balance_of(holder: Address) -> Bytes {
    let mut d = keccak256(b"balanceOf(address)")[..4].to_vec();
    d.extend(holder.abi_encode());
    d.into()
}

/// A holder no real account uses, to find a token's balance mapping.
pub const PROBE_HOLDER: Address = address!("0x00000000000000000000000000000000a4b17e0d");

#[cfg(test)]
mod tests {
    use super::*;
    use arb_core::v3::V3State;

    pub fn v3_pool(ticks: &[(i32, u128, i128)]) -> Pool {
        let mut p = Pool::new_cp(
            "v3",
            Address::repeat_byte(0x33),
            PoolKind::UniV3,
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            500,
        );
        p.v3 = Some(V3State {
            sqrt_price_x96: U256::from(1) << 96,
            tick: -7,
            liquidity: 1000,
            tick_spacing: 10,
            ticks: ticks
                .iter()
                .map(|&(t, g, n)| {
                    (
                        t,
                        TickInfo {
                            liquidity_gross: g,
                            liquidity_net: n,
                        },
                    )
                })
                .collect(),
            window_lo: -2560,
            window_hi: 2 * 2560 - 10,
        });
        p
    }

    fn base_for(p: &Pool, layout: Layout) -> BaseState {
        let mut b = BaseState::default();
        b.layouts.insert(p.address, layout);
        for n in 0..10u64 {
            b.insert_slot(p.address, U256::from(n), U256::MAX);
        }
        b
    }

    #[test]
    fn v3_words_come_from_the_mirror_and_keep_the_other_fields() {
        for (layout, liq, ticks, bitmap) in [
            (Layout::UniV3, 4u64, 5u64, 6u64),
            (Layout::PancakeV3, 5, 6, 7),
        ] {
            let p = v3_pool(&[(-100, 50, 50), (100, 50, -50)]);
            let base = base_for(&p, layout);
            let index = SlotIndex::default();
            let mut v = View::new(&base, &index, Address::ZERO, [&p]).unwrap();
            let s0 = v.storage(p.address, U256::ZERO).unwrap();
            assert_eq!(s0 & low_bits(160), U256::from(1) << 96);
            assert_eq!((s0 >> 160) & low_bits(24), U256::from(0x00ff_fff9u32)); // -7
            assert_eq!(s0 >> 184, U256::MAX >> 184); // untouched
            let l = v.storage(p.address, U256::from(liq)).unwrap();
            assert_eq!(l & low_bits(128), U256::from(1000));
            let t = v
                .storage(p.address, map_slot(int_key(100), U256::from(ticks)))
                .unwrap();
            assert_eq!(t & low_bits(128), U256::from(50));
            assert_eq!(t >> 128, U256::from((-50i128) as u128));
            let w = v
                .storage(p.address, map_slot(int_key(0), U256::from(bitmap)))
                .unwrap();
            assert_eq!(w, U256::from(1) << 10);
            let w = v
                .storage(p.address, map_slot(int_key(-1), U256::from(bitmap)))
                .unwrap();
            assert_eq!(w, U256::from(1) << (256 - 10));
        }
    }

    #[test]
    fn state_outside_the_tick_window_is_an_error_not_an_empty_word() {
        let p = v3_pool(&[]);
        let base = base_for(&p, Layout::UniV3);
        let index = SlotIndex::default();
        let mut v = View::new(&base, &index, Address::ZERO, [&p]).unwrap();
        for w in [-2, 2] {
            let r = v.storage(p.address, map_slot(int_key(w), U256::from(6)));
            assert!(
                matches!(r, Err(Need::Never(ref m)) if m.contains("outside")),
                "{r:?}"
            );
        }
        assert_eq!(
            v.storage(p.address, map_slot(int_key(1), U256::from(6))),
            Ok(U256::ZERO)
        );
    }

    #[test]
    fn missing_state_is_never_zero() {
        let p = v3_pool(&[]);
        let base = base_for(&p, Layout::UniV3);
        let index = SlotIndex::default();
        let mut v = View::new(&base, &index, Address::ZERO, [&p]).unwrap();
        let (token, slot) = (Address::repeat_byte(9), U256::from(3));
        assert_eq!(v.storage(token, slot), Err(Need::Slot(token, slot)));
        assert_eq!(v.basic(token), Err(Need::Account(token)));
        let far = U256::from(12);
        assert_eq!(v.storage(p.address, far), Err(Need::Slot(p.address, far)));
        assert!(v.block_hash(1).is_err());
    }

    #[test]
    fn contracts_revm_cannot_run_are_excluded() {
        let mut b = BaseState::default();
        let empty = Address::repeat_byte(5);
        b.insert_code(empty, Bytes::new());
        let mut native = [0u8; 20];
        (native[0], native[19]) = (0xb2, 7);
        let native = Address::from(native);
        b.insert_code(native, Bytes::from_static(&[0x60]));
        let index = SlotIndex::default();
        for a in [empty, native] {
            let mut p = v3_pool(&[]);
            p.token0 = a;
            b.layouts.insert(p.address, Layout::UniV3);
            assert!(matches!(
                View::new(&b, &index, Address::ZERO, [&p]),
                Err(Need::Never(_))
            ));
        }
    }

    #[test]
    fn v2_balances_follow_reserves_and_keep_the_blocklist_flag() {
        let mut p = Pool::new_cp(
            "v2",
            Address::repeat_byte(0x22),
            PoolKind::UniV2,
            Address::repeat_byte(1),
            Address::repeat_byte(2),
            30,
        );
        (p.reserve0, p.reserve1) = (U256::from(500), U256::from(700));
        let mut b = base_for(&p, Layout::UniV2);
        let map = BalanceMap {
            base: U256::from(9),
            vyper: false,
        };
        let slot = map.slot(p.address);
        let flag = U256::from(1) << 255;
        for (t, old) in [(p.token0, U256::from(1)), (p.token1, flag | U256::from(1))] {
            b.balances.insert(t, map);
            b.insert_slot(t, slot, old);
        }
        let index = SlotIndex::default();
        let mut v = View::new(&b, &index, Address::ZERO, [&p]).unwrap();
        assert_eq!(v.storage(p.token0, slot).unwrap(), U256::from(500));
        assert_eq!(v.storage(p.token1, slot).unwrap(), flag | U256::from(700));
        let w = v.storage(p.address, U256::from(8)).unwrap();
        assert_eq!(w & low_bits(112), U256::from(500));
        assert_eq!((w >> 112) & low_bits(112), U256::from(700));
        assert_eq!(w >> 224, U256::MAX >> 224);
    }

    #[test]
    fn finds_solidity_vyper_and_namespaced_balance_mappings() {
        let h = PROBE_HOLDER;
        for (base, vyper) in [
            (U256::from(0), false),
            (U256::from(51), false),
            (U256::from(3), true),
            (OZ_ERC20_NAMESPACE, false),
        ] {
            let m = BalanceMap { base, vyper };
            assert_eq!(BalanceMap::find(m.slot(h), h), Some(m));
        }
        assert_eq!(BalanceMap::find(U256::from(1), h), None);
    }

    #[test]
    fn observation_slots_cover_the_newest_and_the_next() {
        let p = v3_pool(&[]);
        for (layout, first) in [(Layout::UniV3, 8u64), (Layout::PancakeV3, 9)] {
            let mut b = base_for(&p, layout);
            let mut at = |index: u64, size: u64, next: u64| {
                let word = U256::from(index | (size << 16) | (next << 32)) << 184;
                b.insert_slot(p.address, U256::ZERO, word);
                observation_slots(&b, std::slice::from_ref(&p))
                    .iter()
                    .map(|(_, s)| s.to::<u64>() - first)
                    .collect::<Vec<_>>()
            };
            assert_eq!(at(0, 1, 1), [0]);
            assert_eq!(at(4, 9, 9), [4, 5]);
            assert_eq!(at(8, 9, 9), [0, 8]); // wraps around
            assert_eq!(at(8, 9, 20), [0, 8, 9]); // about to grow
        }
    }
}
