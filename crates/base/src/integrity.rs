//! Is the bot's picture of the chain trustworthy right now?
//!
//! - [`ChainTracker`] links block headers by number, hash and parent hash, so
//!   a missing block or a re-org is noticed at the next header.
//! - [`EventLog`] remembers which pool events reached us (block, position in
//!   the block, block hash), so they can be compared with what a node says
//!   happened in the same blocks.
//! - [`StateGate`] is the switch the rest of the bot obeys: no route is
//!   evaluated and nothing is sent unless it is open. It opens again only
//!   when every reason it was closed for has been cleared.
//! - [`Clearance`] ties one transaction to the market data it was found on,
//!   and lets its broadcast begin only while that data is undoubted.
//!
//! None of this makes RPC calls; [`crate::verify`] does.

use alloy::primitives::B256;
use arb_core::health::RunHealth;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Instant;

/// Block hashes kept (10 minutes of 200 ms blocks).
pub const TRACKED_BLOCKS: u64 = 3000;

/// What a new header says about the chain we have been following.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderCheck {
    /// The next block, whose parent is the block we had (or the very first).
    Next,
    /// A block we already have, or one older than anything tracked.
    Known,
    /// Blocks `from..=to` never arrived.
    Gap { from: u64, to: u64 },
    /// Block `from` (at least) was replaced by another one.
    Reorg { from: u64 },
}

/// Recent block hashes, by number.
#[derive(Debug, Default)]
pub struct ChainTracker {
    ring: BTreeMap<u64, B256>,
}

impl ChainTracker {
    /// Start (again) from a block whose state the mirror holds.
    pub fn seed(&mut self, number: u64, hash: B256) {
        self.ring.insert(number, hash);
        self.prune();
    }

    pub fn tip(&self) -> Option<(u64, B256)> {
        self.ring.last_key_value().map(|(n, h)| (*n, *h))
    }

    pub fn hash(&self, number: u64) -> Option<B256> {
        self.ring.get(&number).copied()
    }

    /// The newest tracked block at or below `number`.
    pub fn at_or_below(&self, number: u64) -> Option<(u64, B256)> {
        self.ring
            .range(..=number)
            .next_back()
            .map(|(n, h)| (*n, *h))
    }

    /// The newest `n` tracked blocks older than `below`, newest first.
    pub fn recent_below(&self, below: u64, n: usize) -> Vec<(u64, B256)> {
        self.ring
            .range(..below)
            .rev()
            .take(n)
            .map(|(n, h)| (*n, *h))
            .collect()
    }

    pub fn on_header(&mut self, number: u64, hash: B256, parent: B256) -> HeaderCheck {
        let Some((tip, _)) = self.tip() else {
            self.ring.insert(number, hash);
            return HeaderCheck::Next;
        };
        let oldest = *self.ring.first_key_value().expect("has a tip").0;
        if number < oldest || self.hash(number) == Some(hash) {
            return HeaderCheck::Known;
        }
        if number < tip && !self.ring.contains_key(&number) {
            // A late header for a block we had already noted as missing. It
            // carries no news unless it contradicts the block before it.
            if self
                .hash(number.wrapping_sub(1))
                .is_none_or(|p| p == parent)
            {
                return HeaderCheck::Known;
            }
        }
        if number > tip + 1 {
            self.ring.insert(number, hash);
            self.prune();
            return HeaderCheck::Gap {
                from: tip + 1,
                to: number - 1,
            };
        }
        // Either the next block, or a different block at a height we know.
        let replaces = number <= tip;
        let parent_differs = number
            .checked_sub(1)
            .and_then(|p| self.hash(p))
            .is_some_and(|p| p != parent);
        let check = match (replaces, parent_differs) {
            (_, true) => HeaderCheck::Reorg { from: number - 1 },
            (true, false) => HeaderCheck::Reorg { from: number },
            (false, false) => HeaderCheck::Next,
        };
        if let HeaderCheck::Reorg { from } = check {
            self.ring.split_off(&from);
            if from < number {
                self.ring.insert(from, parent);
            }
        }
        self.ring.insert(number, hash);
        self.prune();
        check
    }

    /// Correct tracked hashes after asking a node which blocks are canonical.
    pub fn correct(&mut self, canonical: &[(u64, B256)]) {
        for (n, h) in canonical {
            self.ring.insert(*n, *h);
        }
    }

    fn prune(&mut self) {
        if let Some((tip, _)) = self.tip() {
            self.ring = self.ring.split_off(&tip.saturating_sub(TRACKED_BLOCKS));
        }
    }
}

/// One pool event: where it sits on the chain and which pool it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EventId {
    pub block: u64,
    /// Position within the block.
    pub index: u64,
    pub block_hash: B256,
    pub pool: usize,
}

/// The pool events that reached us, for the last [`TRACKED_BLOCKS`] blocks.
#[derive(Debug, Default)]
pub struct EventLog {
    seen: BTreeSet<EventId>,
}

impl EventLog {
    /// False if this exact event was already recorded.
    pub fn record(&mut self, e: EventId) -> bool {
        self.seen.insert(e)
    }

    pub fn forget(&mut self, e: &EventId) {
        self.seen.remove(e);
    }

    pub fn contains(&self, e: &EventId) -> bool {
        self.seen.contains(e)
    }

    fn range(&self, from: u64, to: u64) -> impl Iterator<Item = &EventId> {
        let start = EventId {
            block: from,
            index: 0,
            block_hash: B256::ZERO,
            pool: 0,
        };
        self.seen.range(start..).take_while(move |e| e.block <= to)
    }

    /// The hash our events of `block` carry, if we saw any.
    pub fn block_hash(&self, block: u64) -> Option<B256> {
        self.range(block, block).next().map(|e| e.block_hash)
    }

    /// Do any of our events of `block` belong to another block than `hash`?
    pub fn conflicts(&self, block: u64, hash: B256) -> bool {
        self.range(block, block).any(|e| e.block_hash != hash)
    }

    /// Forget events of blocks that turned out not to be canonical, and
    /// return the pools they had changed. Blocks from `replaced_from` on count as gone unless `chain` has them.
    pub fn drop_orphans(&mut self, chain: &ChainTracker, replaced_from: u64) -> BTreeSet<usize> {
        let mut pools = BTreeSet::new();
        self.seen.retain(|e| {
            let orphan = match chain.hash(e.block) {
                Some(h) => h != e.block_hash,
                None => e.block >= replaced_from,
            };
            if orphan {
                pools.insert(e.pool);
            }
            !orphan
        });
        pools
    }

    pub fn prune(&mut self, tip: u64) {
        let cut = tip.saturating_sub(TRACKED_BLOCKS);
        while self.seen.first().is_some_and(|e| e.block < cut) {
            self.seen.pop_first();
        }
    }

    /// Compare our events of blocks `from..=to` with a node's. Returns the
    /// pools whose copy cannot be trusted, each with the newest block at
    /// which the two sides differ.
    pub fn compare(&self, from: u64, to: u64, node: &[EventId]) -> BTreeMap<usize, u64> {
        let node: BTreeSet<EventId> = node.iter().copied().collect();
        let mut wrong = BTreeMap::new();
        let missed = node.iter().filter(|e| !self.contains(e));
        let phantom = self.range(from, to).filter(|e| !node.contains(e));
        for e in missed.chain(phantom) {
            let at = wrong.entry(e.pool).or_insert(0);
            *at = e.block.max(*at);
        }
        wrong
    }
}

/// Why trading is stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HaltReason {
    /// No block header for a while.
    HeadersSilent,
    /// Pool events keep coming, but for blocks whose headers have not.
    HeadersBehindEvents,
    /// Blocks went missing or were replaced; checking what we missed.
    Reconciling,
    /// The second provider reports a different block at the same height.
    ProvidersDisagree,
    /// The second provider is well ahead of the primary one.
    PrimaryBehind,
    /// Live mode: the second provider has not confirmed our chain lately.
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateHealth {
    Healthy,
    /// Working out what was missed; resumes by itself.
    Resyncing,
    /// Waiting for a data source to recover.
    Halted,
}

#[derive(Debug, Default)]
struct GateState {
    halts: BTreeMap<HaltReason, String>,
    since: Option<Instant>,
    /// Pools whose copy is not trusted.
    blocked: HashMap<usize, String>,
    /// Goes up with every new doubt, about everything or about one pool.
    /// Work remembers its value (the epoch); anything it depends on that was
    /// doubted later voids it, even if the doubt has been settled since.
    epoch: u64,
    /// `epoch` at the last halt, and at each pool's last doubt.
    halted_at: u64,
    doubted_at: HashMap<usize, u64>,
    /// The session is over: nothing it found may be sent any more.
    closed: bool,
}

impl GateState {
    fn check(&self, epoch: u64, pools: impl IntoIterator<Item = usize>) -> Result<(), String> {
        if let Some((why, detail)) = self.halts.first_key_value() {
            return Err(format!("{why:?}: {detail}"));
        }
        if self.halted_at > epoch {
            return Err("found before the last halt".into());
        }
        for i in pools {
            if let Some(why) = self.blocked.get(&i) {
                return Err(format!("a route pool is not trusted ({why})"));
            }
            if self.doubted_at.get(&i).is_some_and(|at| *at > epoch) {
                return Err("found before a route pool was last doubted".into());
            }
        }
        Ok(())
    }
}

/// Shared by the event loop (which opens and closes it) and the simulation
/// and sending tasks (which obey it).
#[derive(Debug)]
pub struct StateGate {
    state: Mutex<GateState>,
    /// Newest block seen in either stream (headers or events).
    newest: AtomicU64,
    health: Arc<RunHealth>,
}

impl StateGate {
    pub fn new(health: Arc<RunHealth>) -> Self {
        StateGate {
            state: Default::default(),
            newest: AtomicU64::new(0),
            health,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub fn is_held(&self) -> bool {
        self.state.try_lock().is_err()
    }

    pub fn halt(&self, why: HaltReason, detail: impl Into<String>) {
        let detail = detail.into();
        let mut s = self.lock();
        if s.halts.is_empty() {
            s.epoch += 1;
            s.halted_at = s.epoch;
            s.since = Some(Instant::now());
            RunHealth::inc(&self.health.state_halts);
        }
        if s.halts.insert(why, detail.clone()).is_none() {
            tracing::warn!(?why, %detail, "trading halted: market data not trusted");
        }
    }

    /// Clear one reason. True if this was the last one (trading resumes).
    pub fn clear(&self, why: HaltReason) -> bool {
        let mut s = self.lock();
        if s.halts.remove(&why).is_none() || !s.halts.is_empty() {
            return false;
        }
        let ms = s.since.take().map_or(0, |t| t.elapsed().as_millis() as u64);
        self.health.halted_ms.fetch_add(ms, Ordering::Relaxed);
        self.health.longest_halt_ms.fetch_max(ms, Ordering::Relaxed);
        tracing::info!(?why, halted_ms = ms, "market data verified again; resuming");
        true
    }

    pub fn is_halted_for(&self, why: HaltReason) -> bool {
        self.lock().halts.contains_key(&why)
    }

    pub fn state(&self) -> StateHealth {
        let s = self.lock();
        match s.halts.len() {
            0 => StateHealth::Healthy,
            1 if s.halts.contains_key(&HaltReason::Reconciling) => StateHealth::Resyncing,
            _ => StateHealth::Halted,
        }
    }

    pub fn healthy(&self) -> bool {
        self.state() == StateHealth::Healthy
    }

    pub fn block_pool(&self, i: usize, why: String) {
        let mut s = self.lock();
        s.epoch += 1;
        let epoch = s.epoch;
        s.doubted_at.insert(i, epoch);
        s.blocked.insert(i, why);
    }

    /// Void the work already found over pool `i`; the event loop decides
    /// whether the pool itself is blocked.
    pub fn doubt_pool(&self, i: usize) {
        let mut s = self.lock();
        s.epoch += 1;
        let epoch = s.epoch;
        s.doubted_at.insert(i, epoch);
    }

    /// The session is over: its unsent work must never be sent.
    pub fn close(&self) {
        self.lock().closed = true;
    }

    pub fn unblock_pool(&self, i: usize) {
        self.lock().blocked.remove(&i);
    }

    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    pub fn saw_block(&self, n: u64) {
        self.newest.fetch_max(n, Ordering::Relaxed);
    }

    pub fn newest(&self) -> u64 {
        self.newest.load(Ordering::Relaxed)
    }

    /// May work found in `epoch` over `pools` still be used?
    pub fn check(&self, epoch: u64, pools: impl IntoIterator<Item = usize>) -> Result<(), String> {
        self.lock().check(epoch, pools)
    }
}

/// Closes the gate when the session ends, however it ends.
pub struct CloseOnDrop(pub Arc<StateGate>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Permission to send one candidate's transaction: valid only while the
/// market data it was found on has not been doubted.
#[derive(Debug, Clone)]
pub struct Clearance {
    pub gate: Arc<StateGate>,
    /// [`StateGate::epoch`] when the candidate was found.
    pub epoch: u64,
    /// The pools on its route.
    pub pools: Vec<usize>,
}

impl Clearance {
    pub fn check(&self) -> Result<(), String> {
        self.check_locked(&self.gate.lock())
    }

    fn check_locked(&self, s: &GateState) -> Result<(), String> {
        if s.closed {
            return Err("the session has ended".into());
        }
        s.check(self.epoch, self.pools.iter().copied())
    }

    /// Start `broadcast` only if still cleared. The check and the first poll
    /// of `broadcast` (which hands the bytes to the connection) happen under
    /// the gate's lock, which every halt needs too. So either the halt comes
    /// first and nothing is sent, or the transaction had already left: once
    /// [`StateGate::halt`] has returned, no broadcast can begin.
    pub async fn start<F: Future>(&self, broadcast: F) -> Result<F::Output, String> {
        let mut broadcast = std::pin::pin!(broadcast);
        let first = std::future::poll_fn(|cx| {
            let s = self.gate.lock();
            Poll::Ready(self.check_locked(&s).map(|()| broadcast.as_mut().poll(cx)))
        })
        .await?;
        Ok(match first {
            Poll::Ready(out) => out,
            Poll::Pending => broadcast.await,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(x: u64) -> B256 {
        B256::from(alloy::primitives::U256::from(x))
    }

    fn chain(n: u64) -> ChainTracker {
        let mut t = ChainTracker::default();
        for i in 1..=n {
            assert_eq!(t.on_header(i, h(i), h(i - 1)), HeaderCheck::Next);
        }
        t
    }

    #[test]
    fn a_linked_chain_is_accepted_and_repeats_are_ignored() {
        let mut t = chain(5);
        assert_eq!(t.on_header(5, h(5), h(4)), HeaderCheck::Known);
        assert_eq!(t.on_header(3, h(3), h(2)), HeaderCheck::Known);
        assert_eq!(t.tip(), Some((5, h(5))));
    }

    #[test]
    fn missing_blocks_are_reported() {
        let mut t = chain(5);
        assert_eq!(
            t.on_header(9, h(9), h(8)),
            HeaderCheck::Gap { from: 6, to: 8 }
        );
        // Their headers turning up late is not a re-org, and never moves the tip back.
        assert_eq!(t.on_header(7, h(7), h(6)), HeaderCheck::Known);
        assert_eq!(t.tip(), Some((9, h(9))));
        assert_eq!(t.on_header(10, h(10), h(9)), HeaderCheck::Next);
        assert_eq!(t.at_or_below(8), Some((5, h(5))));
    }

    #[test]
    fn parent_hash_mismatch_means_the_parent_was_replaced() {
        let mut t = chain(5);
        assert_eq!(
            t.on_header(6, h(106), h(105)),
            HeaderCheck::Reorg { from: 5 }
        );
        assert_eq!((t.hash(5), t.hash(6)), (Some(h(105)), Some(h(106))));
    }

    #[test]
    fn a_different_block_at_a_known_height_is_a_reorg() {
        let mut t = chain(5);
        assert_eq!(t.on_header(5, h(55), h(4)), HeaderCheck::Reorg { from: 5 });
        let mut t = chain(5);
        // Deeper: block 3 is new, and everything after it is gone.
        assert_eq!(t.on_header(3, h(33), h(2)), HeaderCheck::Reorg { from: 3 });
        assert_eq!(t.tip(), Some((3, h(33))));
        // Its parent differs too.
        let mut t = chain(5);
        assert_eq!(t.on_header(4, h(44), h(33)), HeaderCheck::Reorg { from: 3 });
        assert_eq!((t.hash(3), t.tip()), (Some(h(33)), Some((4, h(44)))));
    }

    #[test]
    fn only_recent_blocks_are_kept() {
        let t = chain(TRACKED_BLOCKS + 50);
        assert_eq!(t.ring.len() as u64, TRACKED_BLOCKS + 1);
    }

    fn e(block: u64, index: u64, hash: u64, pool: usize) -> EventId {
        EventId {
            block,
            index,
            block_hash: h(hash),
            pool,
        }
    }

    #[test]
    fn comparing_events_finds_missed_and_orphaned_ones() {
        let mut log = EventLog::default();
        for x in [e(10, 1, 10, 0), e(11, 4, 11, 1), e(12, 0, 12, 2)] {
            assert!(log.record(x));
            assert!(!log.record(x), "a repeat is recognised");
        }
        let node = [e(10, 1, 10, 0), e(11, 4, 11, 1), e(12, 0, 12, 2)];
        assert!(log.compare(10, 12, &node).is_empty());
        // The node knows one more event for pool 3.
        let more = [node[0], node[1], node[2], e(12, 7, 12, 3)];
        assert_eq!(log.compare(10, 12, &more), BTreeMap::from([(3, 12)]));
        // The node has block 11 under another hash: ours is an orphan.
        let other = [node[0], e(11, 4, 111, 1), node[2]];
        assert_eq!(log.compare(10, 12, &other), BTreeMap::from([(1, 11)]));
        // Events outside the compared range are not judged.
        assert!(log.compare(10, 11, &node[..2]).is_empty());
    }

    #[test]
    fn orphaned_events_are_dropped_with_their_pools() {
        let mut t = chain(12);
        let mut log = EventLog::default();
        for x in [e(10, 1, 10, 0), e(12, 4, 12, 1), e(12, 5, 112, 2)] {
            log.record(x);
        }
        // Block 12 is replaced by h(112); pool 2's event is from the new one.
        t.on_header(12, h(112), h(11));
        assert_eq!(log.drop_orphans(&t, 12), BTreeSet::from([1]));
        assert_eq!(log.block_hash(12), Some(h(112)));
        log.prune(TRACKED_BLOCKS + 11);
        assert_eq!(log.seen.len(), 1);
    }

    #[test]
    fn the_gate_opens_only_when_every_reason_is_gone() {
        let health = Arc::new(RunHealth::default());
        let g = StateGate::new(health.clone());
        let before = g.epoch();
        assert!(g.check(before, [0, 1]).is_ok());
        g.halt(HaltReason::Reconciling, "2 blocks missing");
        assert_eq!(g.state(), StateHealth::Resyncing);
        g.halt(HaltReason::ProvidersDisagree, "block 7");
        assert_eq!(g.state(), StateHealth::Halted);
        assert!(g.check(g.epoch(), [0]).is_err());
        assert!(!g.clear(HaltReason::Reconciling));
        assert!(!g.healthy());
        assert!(g.clear(HaltReason::ProvidersDisagree));
        assert!(g.healthy());
        // Work found before the halt stays unusable; new work is fine.
        assert!(g.check(before, [0]).is_err());
        assert!(g.check(g.epoch(), [0]).is_ok());
        assert_eq!(health.state_halts.load(Ordering::Relaxed), 1);
        g.block_pool(1, "test".into());
        assert!(g.check(g.epoch(), [0, 1]).is_err());
        assert!(g.check(g.epoch(), [0]).is_ok());
        g.unblock_pool(1);
        assert!(g.check(g.epoch(), [0, 1]).is_ok());
    }

    /// Halts and broadcasts race on real threads. The rule: once `halt` has
    /// returned, no broadcast of older work begins.
    #[test]
    fn no_broadcast_begins_after_a_halt_returned() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Barrier;
        let (mut sent, mut stopped) = (0, 0);
        for round in 0..20_000u32 {
            let gate = Arc::new(StateGate::new(Default::default()));
            let c = Clearance {
                gate: gate.clone(),
                epoch: gate.epoch(),
                pools: vec![0],
            };
            let halted = AtomicBool::new(false);
            let go = Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    go.wait();
                    for _ in 0..round / 64 % 64 * 8 {
                        std::hint::spin_loop();
                    }
                    match round % 3 {
                        0 => gate.halt(HaltReason::ProvidersDisagree, "race"),
                        1 => gate.block_pool(0, "race".into()),
                        _ => {
                            gate.halt(HaltReason::Reconciling, "race");
                            gate.clear(HaltReason::Reconciling);
                        }
                    }
                    halted.store(true, Ordering::SeqCst);
                });
                go.wait();
                for _ in 0..round % 64 * 8 {
                    std::hint::spin_loop();
                }
                let began = futures::executor::block_on(c.start(async {
                    assert!(
                        !halted.load(Ordering::SeqCst),
                        "a broadcast began after the halt"
                    );
                }));
                match began {
                    Ok(()) => sent += 1,
                    Err(_) => stopped += 1,
                }
            });
        }
        println!("{sent} left before the halt, {stopped} were stopped");
        assert!(sent > 0 && stopped > 0, "both orders must have happened");
    }

    /// The hand-over itself can't be interrupted: a halt waits for it.
    #[test]
    fn a_halt_waits_for_a_broadcast_being_handed_over() {
        let gate = Arc::new(StateGate::new(Default::default()));
        let c = Clearance {
            gate: gate.clone(),
            epoch: gate.epoch(),
            pools: vec![],
        };
        let (order, other) = (Arc::new(Mutex::new(vec![])), gate.clone());
        let log = order.clone();
        let mut halting = None;
        futures::executor::block_on(c.start(async {
            let (ready, wait) = std::sync::mpsc::channel();
            halting = Some(std::thread::spawn(move || {
                ready.send(()).unwrap();
                other.halt(HaltReason::ProvidersDisagree, "meanwhile");
                log.lock().unwrap().push("halted");
            }));
            wait.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            order.lock().unwrap().push("handed over");
        }))
        .unwrap();
        halting.unwrap().join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["handed over", "halted"]);
        assert!(futures::executor::block_on(c.start(async {})).is_err());
    }
}
