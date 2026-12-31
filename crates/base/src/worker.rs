//! The Base worker: keeps the pool mirror current from logs, evaluates only
//! the cycles touched by each change, and hands candidates to simulation
//! (and, in live mode, submission) tasks off the hot path.

use crate::bindings::IArbExecutor;
use crate::config::{BaseConfig, DexKind, LocalSimSettings, Settings, SimBackend};
use crate::discovery::{self, RequestCounter, TokenInfo};
use crate::integrity::{
    ChainTracker, Clearance, CloseOnDrop, EventLog, HaltReason, HeaderCheck, StateGate,
};
use crate::local_sim::{BlockInfo, LoadPlan, LocalOutcome, LocalResult, LocalSim};
use crate::mirror::{Applied, Mirror};
use crate::quoter;
use crate::select;
use crate::sim::Simulator;
use crate::submit::{SendLock, SendOutcome, SendRequest, SharedBreaker, Submitter};
use crate::verify::{self, IdentityError, ProviderPolicy, Verdict};
use alloy::consensus::BlockHeader;
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::Log;
use anyhow::{Context, Result};
use arb_core::amm::{Pool, PoolKind};
use arb_core::cycle::{self, Cycle};
use arb_core::health::{locked, HealthWriter, RunHealth, HEARTBEAT_SECS};
use arb_core::journal::Journal;
use arb_core::pricing::{self, to_f64};
use arb_core::profit::{self, FeeInputs, L1Fee, LiveSkip, NetEstimate};
use arb_core::record::{BlockLagRecord, OpportunityRecord, Parity, QuoteMismatch};
use arb_core::{ChainWorker, Mode};
use serde::Deserialize as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

pub struct BaseWorker {
    cfg: BaseConfig,
    settings: Settings,
    /// Live mode only: the persistent circuit breaker, opened by the caller.
    breaker: Option<SharedBreaker>,
    /// One live send at a time for the whole process, across reconnects.
    send_lock: SendLock,
}

impl BaseWorker {
    pub fn new(cfg: BaseConfig, settings: Settings, breaker: Option<SharedBreaker>) -> Self {
        BaseWorker {
            cfg,
            settings,
            breaker,
            send_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

/// How long a stopping worker lets in-flight simulations finish and be journaled.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);
/// Pinned sends skip `eth_estimateGas`: gas per hop, from the long-tail run
/// (2 hops used about 267K, 3 hops about 425K-455K, flash loan included).
const PINNED_GAS_PER_HOP: u64 = 160_000;

/// Latest chain head as seen by the worker.
#[derive(Debug, Clone, Copy, Default)]
struct Head {
    number: u64,
    /// Base fee of this header. None until a header has been read (never
    /// silently zero: a zero here would price L2 gas at the priority fee only).
    base_fee_wei: Option<u128>,
    /// Whole-second timestamp (for the local simulator's block fields).
    timestamp: u64,
}

/// Stops a background task when the session that started it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Where new candidates go: straight to the simulation queue
/// (`SIM_BACKEND=rpc`), or a block's batch at a time to the local ranker.
enum CandidateSink {
    Direct(mpsc::Sender<Candidate>),
    Ranked(mpsc::Sender<Vec<Candidate>>),
}

/// A candidate handed from the hot path to a simulation task.
struct Candidate {
    block: u64,
    token: Address,
    token_decimals: u8,
    token_price_weth: f64,
    amount: U256,
    /// Our math's gross profit, in the start token's smallest unit.
    gross_profit: U256,
    hops: Vec<IArbExecutor::Hop>,
    /// The route's pools as our math saw them (mirror index, state), for the
    /// drift check if the simulation disagrees.
    route_pools: Vec<(usize, Pool)>,
    /// Wall-clock ms when the first pool event of `block` reached us.
    first_event_ms: Option<f64>,
    /// [`StateGate::epoch`] when it was found: a halt since then voids it.
    epoch: u64,
    /// The local simulator's answer, once the ranker has run it.
    local: Option<LocalOutcome>,
    record: OpportunityRecord,
}

impl ChainWorker for BaseWorker {
    fn name(&self) -> &'static str {
        "base"
    }

    async fn run(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let (journal, journal_task) =
            Journal::<OpportunityRecord>::spawn(self.cfg.output_dir.clone(), "opportunities", 4096);
        let (lag_journal, lag_task) =
            Journal::<BlockLagRecord>::spawn(self.cfg.output_dir.clone(), "blocks", 4096);
        let mode = match self.settings.mode {
            Mode::Shadow => "shadow",
            Mode::Live => "live",
        };
        let mut health =
            HealthWriter::new(self.cfg.output_dir.clone(), env!("CARGO_PKG_VERSION"), mode);
        health.watch_journal("opportunities", journal.stats());
        health.watch_journal("blocks", lag_journal.stats());
        let (quote_journal, quote_task) =
            Journal::<QuoteMismatch>::spawn(self.cfg.output_dir.clone(), "quotes", 256);
        health.watch_journal("quotes", quote_journal.stats());
        let counters = health.counters.clone();
        let health = Arc::new(health);
        tracing::info!(run_id = %health.run_id, "health records go to health-*.jsonl");
        let _ = health.write("start");
        let heartbeat = {
            let health = health.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECS));
                tick.tick().await;
                loop {
                    tick.tick().await;
                    let h = health.clone();
                    let _ = tokio::task::spawn_blocking(move || h.write("heartbeat")).await;
                }
            })
        };

        let mut backoff = Duration::ZERO;
        let mut cache = SessionCache::default();
        let mut fatal = None;
        loop {
            RunHealth::inc(&counters.sessions);
            let started = Instant::now();
            // The session handles shutdown itself so it can let in-flight
            // simulations finish and be journaled.
            let run = session(
                &self.cfg,
                &self.settings,
                self.breaker.clone(),
                self.send_lock.clone(),
                journal.clone(),
                lag_journal.clone(),
                quote_journal.clone(),
                counters.clone(),
                shutdown.clone(),
                &mut cache,
            );
            // Backstop for a session stuck in startup RPC calls: give up on it
            // a little after the grace period once shutdown is requested.
            let mut stop = shutdown.clone();
            let stuck = async move {
                if stop.wait_for(|s| *s).await.is_err() {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(SHUTDOWN_GRACE + Duration::from_secs(5)).await;
            };
            let outcome = tokio::select! {
                r = run => r,
                _ = stuck => {
                    tracing::warn!("session did not stop in time; abandoning it");
                    Ok(())
                }
            };
            let refused = match outcome {
                Ok(()) => break,
                Err(e) if e.downcast_ref::<IdentityError>().is_some() => {
                    // Wrong network or wrong contract: retrying cannot help.
                    RunHealth::inc(&counters.session_errors);
                    fatal = Some(e);
                    break;
                }
                Err(e) => {
                    RunHealth::inc(&counters.session_errors);
                    let msg = format!("{e:#}");
                    let refused = is_refusal(&msg);
                    if refused {
                        RunHealth::inc(&counters.provider_refusals);
                    }
                    // Connection errors can name the URL, and with it a key.
                    let msg = crate::config::hide_urls(&msg);
                    tracing::error!(error = %msg, refused, "base worker session ended");
                    refused
                }
            };
            if *shutdown.borrow() {
                break;
            }
            backoff = next_pause(backoff, refused, started.elapsed());
            if refused {
                tracing::warn!(
                    pause_s = backoff.as_secs(),
                    "the RPC provider refused us (quota used up, plan limit, or bad key?); pausing before retrying"
                );
            } else {
                tracing::info!(pause_s = backoff.as_secs(), "reconnecting after a pause");
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = shutdown.changed() => break,
            }
        }
        drop(journal);
        drop(lag_journal);
        drop(quote_journal);
        let _ = journal_task.await;
        let _ = lag_task.await;
        let _ = quote_task.await;
        heartbeat.abort();
        // Written after the journals are flushed, so its counts are final.
        let _ = health.write("stop");
        fatal.map_or(Ok(()), Err)
    }
}

/// Longest pause between attempts while the provider keeps refusing us.
const REFUSED_PAUSE_MAX: Duration = Duration::from_secs(15 * 60);
/// A session that ran at least this long counts as healthy: pauses restart small.
const HEALTHY_SESSION: Duration = Duration::from_secs(5 * 60);

/// Pause before the next session. Ordinary drops: 1 s doubling to 60 s.
/// Refusals (HTTP 401/402/403/429, quota or rate-limit errors): 60 s
/// doubling to 15 min, so a used-up quota is not hammered. Either restarts
/// from its minimum after a session that ran for a while.
fn next_pause(prev: Duration, refused: bool, ran_for: Duration) -> Duration {
    let (min, max) = if refused {
        (Duration::from_secs(60), REFUSED_PAUSE_MAX)
    } else {
        (Duration::from_secs(1), Duration::from_secs(60))
    };
    if ran_for >= HEALTHY_SESSION || prev.is_zero() {
        return min;
    }
    (prev * 2).clamp(min, max)
}

/// Does this session error mean the provider is refusing us (quota, plan
/// limit, bad key) rather than a dropped connection?
fn is_refusal(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    let words = [
        "forbidden",
        "unauthorized",
        "quota",
        "limit exceeded",
        "rate limit",
        "rate-limit",
        "too many requests",
        "payment required",
        "daily limit",
        "monthly limit",
    ];
    words.iter().any(|w| lower.contains(w))
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| matches!(t, "401" | "402" | "403" | "429"))
}

fn hops_for(cycle: &Cycle, pools: &[Pool]) -> Vec<IArbExecutor::Hop> {
    cycle
        .legs
        .iter()
        .map(|l| {
            let p = &pools[l.pool];
            IArbExecutor::Hop {
                pool: p.address,
                kind: p.kind.executor_kind(),
                feeBps: if p.kind == PoolKind::UniV2 {
                    p.fee as u16
                } else {
                    0
                },
                zeroForOne: l.zero_for_one,
            }
        })
        .collect()
}

fn route_label(cycle: &Cycle, pools: &[Pool], tokens: &HashMap<Address, TokenInfo>) -> String {
    let sym = |a: &Address| {
        tokens
            .get(a)
            .map(|t| t.symbol.clone())
            .unwrap_or_else(|| a.to_string())
    };
    let mut at = cycle.start;
    let mut s = sym(&at);
    for l in &cycle.legs {
        at = pools[l.pool].other(at);
        s.push('>');
        s.push_str(&sym(&at));
    }
    s
}

fn raw_from_human(x: f64, decimals: u8) -> U256 {
    if x <= 0.0 {
        return U256::ZERO;
    }
    let scaled = x * 10f64.powi(decimals as i32);
    U256::from_str_radix(&format!("{scaled:.0}"), 10).unwrap_or(U256::ZERO)
}

/// What a reconnect can reuse from the session before it.
#[derive(Default)]
struct SessionCache {
    /// Tokens and the pools worth tracking: finding them again costs far
    /// more requests than anything else at startup.
    universe: Option<Universe>,
    /// Pool state as of the last block, if the session ended in a way that
    /// leaves it trustworthy. Caught up with the events since.
    resume: Option<MarketState>,
}

struct Universe {
    tokens: HashMap<Address, TokenInfo>,
    /// Tracked pools, without state.
    pools: Vec<Pool>,
    roles: Vec<select::Role>,
    found_at: Instant,
}

/// Everything the bot knows about the market at one point of the chain.
struct MarketState {
    mirror: Mirror,
    rs: Resyncs,
    chain: ChainTracker,
    events: EventLog,
}

impl MarketState {
    /// State just read at `block`.
    fn fresh(mirror: Mirror, block: u64, hash: B256) -> Self {
        let mut chain = ChainTracker::default();
        chain.seed(block, hash);
        MarketState {
            rs: Resyncs::new(mirror.pools.len(), block),
            mirror,
            chain,
            events: EventLog::default(),
        }
    }
}

/// Catching up costs one request per `LOGS_RANGE_BLOCKS`; beyond this many,
/// reading every pool again is simpler and not much dearer.
const CATCH_UP_MAX_REQUESTS: u64 = 60;
/// Blocks before the last known one that are read again when catching up,
/// for events that were still on their way when the connection ended.
const CATCH_UP_OVERLAP: u64 = 5;

/// Bring `m` from its newest block to block `to` by applying the pool events
/// in between. Returns the pools that must be re-read instead.
async fn catch_up(
    provider: &DynProvider,
    m: &mut MarketState,
    to: (u64, B256),
    range: u64,
) -> Result<BTreeMap<usize, Distrust>> {
    let (at, hash) = m.chain.tip().context("no known block")?;
    if to.0 < at {
        anyhow::bail!("the node is at block {}, behind our block {at}", to.0);
    }
    let from = at.saturating_sub(CATCH_UP_OVERLAP) + 1;
    if (to.0 - from) / range.max(1) >= CATCH_UP_MAX_REQUESTS {
        anyhow::bail!("{} blocks to catch up on", to.0 - at);
    }
    let same = provider.get_block_by_number(at.into()).await?;
    if same.map(|b| b.header.hash) != Some(hash) {
        anyhow::bail!("block {at} was replaced meanwhile");
    }
    let filter = m.mirror.filter();
    let logs = verify::fetch_logs(provider, &filter, from, to.0, range).await?;
    let mut reread = BTreeMap::new();
    for log in &logs {
        match feed(&mut m.mirror, &mut m.rs, &mut m.events, log) {
            Fed::Applied(Applied::NeedsResync(i)) => {
                reread.insert(i, Distrust::BadEvent);
            }
            Fed::Applied(Applied::UpdatedNeedsResync(i)) => {
                reread.entry(i).or_insert(Distrust::WindowEdge);
            }
            Fed::OutOfOrder(i) => {
                reread.insert(i, Distrust::MissedEvents);
            }
            Fed::Applied(_) | Fed::Skipped | Fed::Kept => {}
        }
    }
    let node = verify::event_ids(&m.mirror, &logs);
    for (i, block) in m.events.compare(from, to.0, &node) {
        if block > m.rs.synced_at[i] {
            reread.insert(i, Distrust::MissedEvents);
        }
    }
    m.chain.seed(to.0, to.1);
    tracing::info!(
        from,
        to = to.0,
        events = logs.len(),
        "caught up from events instead of re-reading every pool"
    );
    Ok(reread)
}

/// Find the pools worth tracking, and read their state.
async fn discover_universe(
    provider: &DynProvider,
    cfg: &BaseConfig,
) -> Result<(Universe, MarketState)> {
    let tokens = discovery::load_tokens(provider, cfg).await?;
    let mut found = discovery::discover_pools(provider, cfg, &tokens).await?;
    tracing::info!(pools = found.len(), "pools discovered");
    // One full read to measure liquidity, then track only the pools that
    // matter: dust and filtered-out pools get no log subscription at all.
    // A pool that cannot be read has no liquidity to show, so it is left out.
    let (block, hash) = verify::head_block(provider).await?;
    discovery::snapshot_all(provider, &mut found, block, cfg.v3_tick_window_words).await;
    let all_roles = select::roles(cfg, &found, cfg.allow_major_bridge_hops);
    let (pools, roles): (Vec<Pool>, Vec<select::Role>) = found
        .into_iter()
        .zip(all_roles)
        .filter(|(_, r)| r.tracked())
        .unzip();
    tracing::info!(
        tracked = pools.len(),
        trade = roles.iter().filter(|r| **r == select::Role::Trade).count(),
        bridge = roles.iter().filter(|r| **r == select::Role::Bridge).count(),
        pricing = roles
            .iter()
            .filter(|r| **r == select::Role::Pricing)
            .count(),
        profile = cfg.watch_profile.as_deref().unwrap_or("-"),
        "pools selected"
    );
    if pools.is_empty() {
        anyhow::bail!("no pool passed the filter and watch profile; nothing to watch");
    }
    let mut bare = pools.clone();
    bare.iter_mut().for_each(discovery::clear_state);
    let universe = Universe {
        tokens,
        pools: bare,
        roles,
        found_at: Instant::now(),
    };
    let mirror = Mirror::new(pools).with_factories(aero_factories(cfg));
    Ok((universe, MarketState::fresh(mirror, block, hash)))
}

fn aero_factories(cfg: &BaseConfig) -> Vec<Address> {
    cfg.dexes
        .iter()
        .filter(|d| d.kind == DexKind::Aerodrome)
        .map(|d| d.factory)
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn session(
    cfg: &BaseConfig,
    settings: &Settings,
    breaker: Option<SharedBreaker>,
    send_lock: SendLock,
    journal: Journal<OpportunityRecord>,
    lag_journal: Journal<BlockLagRecord>,
    quote_journal: Journal<QuoteMismatch>,
    health: Arc<RunHealth>,
    mut shutdown: watch::Receiver<bool>,
    cache: &mut SessionCache,
) -> Result<()> {
    if *shutdown.borrow_and_update() {
        return Ok(());
    }
    let ig = &settings.integrity;
    let provider = tokio::select! {
        r = discovery::connect(&settings.transport, RequestCounter::Primary(health.clone())) => r?,
        _ = shutdown.changed() => return Ok(()),
    };
    // The second provider. Its settings must be right (it is on Base), but
    // it may be down: then our chain is simply not confirmed.
    let second = match &ig.verify_url {
        None => {
            tracing::warn!(
                "PROVIDER AGREEMENT NOT CHECKED: VERIFY_HTTP_URL is not set, so nothing \
                 confirms what the primary provider says"
            );
            None
        }
        Some(url) => {
            match verify::connect_second(url, RequestCounter::Second(health.clone())).await {
                Ok(p) => Some(Ok(p)),
                Err(e) if e.downcast_ref::<IdentityError>().is_some() => return Err(e),
                Err(e) => {
                    // The error text can hold the URL, and with it a key.
                    let why = crate::config::hide_urls(&format!("{e:#}"));
                    tracing::warn!(error = %why, "the second provider is not reachable yet");
                    Some(Err(url.clone()))
                }
            }
        }
    };
    let known = cache
        .universe
        .take()
        .filter(|u| u.found_at.elapsed() < ig.rediscover);
    let (universe, known_state) = match known {
        Some(u) => {
            tracing::info!(pools = u.pools.len(), "reusing the pool list");
            (u, cache.resume.take())
        }
        None => {
            cache.resume = None;
            let (u, m) = discover_universe(&provider, cfg).await?;
            (u, Some(m))
        }
    };
    let Universe {
        tokens,
        roles,
        pools: bare,
        ..
    } = &*cache.universe.insert(universe);

    // Subscribe before reading state so nothing is missed; events that the
    // state already contains are recognised and skipped.
    // Read with `recv` (not `into_stream`, which hides buffer overflows) so
    // a dropped message is counted and handled instead of silently lost.
    let filter = Mirror::new(bare.clone())
        .with_factories(aero_factories(cfg))
        .filter();
    let mut logs = provider
        .subscribe_logs(&filter)
        .await
        .context("subscribing to logs")?;
    // Raw newHeads, so Base's `timestampMs` (200 ms blocks) is not dropped.
    let mut blocks = provider
        .subscribe::<_, HeadMsg>(("newHeads",))
        .await
        .context("subscribing to blocks")?;
    // Set when our own header buffer overflowed, so the jump that follows is
    // not blamed on the provider.
    let mut headers_dropped_here = false;
    let mut reconnects = health.stream_reconnects.load(Ordering::Relaxed);
    // Our newest block when the connection was found re-made.
    let mut reconnected_at: Option<u64> = None;
    let start = verify::head_block(&provider).await?;
    let mut to_reread = BTreeMap::new();
    let mut ready = None;
    if let Some(mut m) = known_state {
        let untrusted = m.rs.forget_reads();
        match catch_up(&provider, &mut m, start, ig.logs_range).await {
            Ok(r) => {
                to_reread = r;
                for i in untrusted {
                    to_reread.insert(i, Distrust::NotReconciled);
                }
                ready = Some(m);
            }
            Err(e) => {
                tracing::info!(reason = %format!("{e:#}"), "cannot catch up from events; reading every pool")
            }
        }
    }
    let MarketState {
        mut mirror,
        mut rs,
        mut chain,
        mut events,
    } = match ready {
        Some(m) => m,
        None => {
            let mut mirror = Mirror::new(bare.clone()).with_factories(aero_factories(cfg));
            let failed = discovery::snapshot_all(
                &provider,
                &mut mirror.pools,
                start.0,
                cfg.v3_tick_window_words,
            )
            .await;
            to_reread = failed
                .into_iter()
                .map(|(i, _)| (i, Distrust::StartupReadFailed))
                .collect();
            MarketState::fresh(mirror, start.0, start.1)
        }
    };
    let snapshot_block = start.0;

    // Pool selection (roles were decided from the probe read above).
    let weth = cfg.weth();
    let admitted: Vec<bool> = roles.iter().map(|r| r.tradable()).collect();
    let borrowable: Vec<Address> = cfg
        .tokens
        .iter()
        .filter(|t| t.borrowable)
        .map(|t| t.address)
        .collect();
    let caps: HashMap<Address, U256> = cfg
        .tokens
        .iter()
        .filter(|t| t.borrowable)
        .map(|t| {
            (
                t.address,
                raw_from_human(t.max_borrow, tokens[&t.address].decimals),
            )
        })
        .collect();
    let cycles = select::drop_bridge_only(
        cycle::enumerate_cycles_in(&mirror.pools, &admitted, &borrowable, cfg.max_hops),
        roles,
    );
    let by_pool = cycle::index_by_pool(&cycles, mirror.pools.len());
    let gate = Arc::new(StateGate::new(health.clone()));
    // Approved work may outlive the session (a send is never cut short); it
    // must not be broadcast once nobody watches the market data.
    let _close = CloseOnDrop(gate.clone());
    gate.saw_block(snapshot_block);
    tracing::info!(
        admitted = admitted.iter().filter(|a| **a).count(),
        cycles = cycles.len(),
        snapshot_block,
        "mirror ready"
    );

    // Start from the snapshot block's base fee so the first evaluations are
    // not priced at zero L2 gas while waiting for the first new header.
    let snapshot_header = provider
        .get_block_by_number(snapshot_block.into())
        .await
        .ok()
        .flatten()
        .map(|b| (b.header.base_fee_per_gas(), b.header.timestamp()));
    let start_head = Head {
        number: snapshot_block,
        base_fee_wei: snapshot_header.and_then(|(f, _)| f).map(u128::from),
        timestamp: snapshot_header.map_or(0, |(_, t)| t),
    };

    // Off-hot-path machinery.
    let (head_tx, head_rx) = watch::channel(start_head);
    let (cand_tx, cand_rx) = mpsc::channel::<Candidate>(cfg.sim_queue_capacity.max(1));
    let (resync_tx, mut resync_rx) = mpsc::channel::<(usize, Option<Pool>, u64)>(64);
    let (drift_tx, mut drift_rx) = mpsc::channel::<Drifted>(64);
    let l1 = Arc::new(L1FeeCell::new(cfg.l1_fee_eth));
    let pipeline = Arc::new(
        Pipeline::new(
            cfg,
            settings,
            breaker,
            send_lock,
            provider.clone(),
            journal.clone(),
            l1.clone(),
            health.clone(),
            drift_tx,
            gate.clone(),
        )
        .await?,
    );
    // Dropped (and so stopped) when this session ends.
    let mut _background: Vec<AbortOnDrop> = Vec::new();
    // Fees our math uses now, for the local simulator to compare with, and
    // its signal to re-read state early because one changed.
    let fees: Arc<std::sync::RwLock<HashMap<Address, u32>>> = Arc::default();
    let refresh_now = Arc::new(tokio::sync::Notify::new());
    if let Some((local, missing_rx)) = &mut *pipeline.local_start.lock().await {
        let plan = LoadPlan {
            provider: provider.clone(),
            executor_code: pipeline.sim.executor_code(),
            pools: mirror.pools.clone(),
            routes: covering_routes(&cycles, &mirror.pools, &caps),
            aerodrome_factories: cfg
                .dexes
                .iter()
                .filter(|d| d.kind == DexKind::Aerodrome)
                .map(|d| (d.name.clone(), d.factory))
                .collect(),
            refresh: settings.local_sim.refresh,
            pins: pipeline.pins.clone(),
            health: health.clone(),
            fees: fees.clone(),
            refresh_now: refresh_now.clone(),
        };
        let rx = std::mem::replace(missing_rx, mpsc::channel(1).1);
        let task = tokio::spawn(local.clone().keep_loaded(plan, rx));
        _background.push(AbortOnDrop(task));
    }
    if pipeline.needs_l1_refresh() {
        let (p, h) = (pipeline.clone(), head_rx.clone());
        let hops = cfg.max_hops;
        _background.push(AbortOnDrop(tokio::spawn(async move {
            p.keep_l1_fee_fresh(h, hops).await
        })));
    }
    let mut ranker = None;
    let sink = if pipeline.local.is_some() {
        let (tx, rx) = mpsc::channel::<Vec<Candidate>>(cfg.sim_queue_capacity.max(1));
        let (p, h) = (pipeline.clone(), head_rx.clone());
        ranker = Some(tokio::spawn(async move { p.rank(rx, cand_tx, h).await }));
        CandidateSink::Ranked(tx)
    } else {
        CandidateSink::Direct(cand_tx)
    };
    let cand_rx = Arc::new(tokio::sync::Mutex::new(cand_rx));
    let mut workers = Vec::new();
    for _ in 0..cfg.sim_workers.max(1) {
        let (p, rx, h) = (pipeline.clone(), cand_rx.clone(), head_rx.clone());
        workers.push(tokio::spawn(async move {
            loop {
                let next = { rx.lock().await.recv().await };
                match next {
                    Some(c) => p.handle(c, h.clone()).await,
                    None => break,
                }
            }
        }));
    }

    let debounce = Duration::from_millis(cfg.eval_debounce_ms);
    let mut dirty: HashSet<usize> = HashSet::new();
    let mut deadline: Option<Instant> = None;
    let mut last_log_block = snapshot_block;
    let mut head = start_head;
    let mut lag = LagTracker::default();
    // Wall-clock arrival of the first pool event of `last_log_block` (speed metric).
    let mut first_event_ms: Option<f64> = None;

    // --- Is our picture right? (see `integrity` and `verify`)
    let live = settings.mode == Mode::Live;
    let rereader = Rereader {
        provider: provider.clone(),
        window_words: cfg.v3_tick_window_words,
        tx: resync_tx,
        health: health.clone(),
        gate: gate.clone(),
    };
    for (i, why) in to_reread {
        rs.reread(&rereader, &mut mirror, i, why, snapshot_block);
    }
    let mut upkeep = tokio::time::interval(Duration::from_millis(500));
    upkeep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_header = Instant::now();
    // Missing or replaced blocks being looked into, one question at a time:
    // (check known blocks below this one, missing blocks).
    let mut unseen_drift: HashMap<usize, Instant> = HashMap::new();
    let mut doubts: VecDeque<(u64, Option<(u64, u64)>)> = VecDeque::new();
    let mut reconciling = false;
    let (recon_tx, mut recon_rx) = mpsc::channel::<Result<verify::Reconciled>>(1);
    // Aerodrome fees: read at once, then every AERO_FEE_REFRESH_S and
    // whenever the factory announces a change.
    let fee_list: Vec<Pool> = bare.clone();
    let aero: Vec<usize> = (0..fee_list.len())
        .filter(|i| discovery::is_aerodrome(&fee_list[*i]))
        .collect();
    let mut fee_due = Instant::now();
    let mut fee_pause = FEE_RETRY;
    for i in &aero {
        rs.fee_unknown.insert(*i, 0);
        rs.publish(*i, &gate);
    }
    let mut fee_reading = false;
    let mut fee_ok_at = Instant::now();
    let (fee_tx, mut fee_rx) = mpsc::channel::<(u64, Result<Vec<(usize, u32)>>)>(1);
    // Second provider.
    let mut policy = ProviderPolicy::new(ig.clone(), live);
    let (answer_tx, mut answer_rx) = mpsc::channel::<SecondReply>(1);
    let mut second = second;
    let mut asking = false;
    let mut ask_at = Instant::now() + Duration::from_secs(3);
    let mut compared_to = snapshot_block;
    if live {
        gate.halt(
            HaltReason::Unconfirmed,
            "the second provider has not answered yet",
        );
    }
    // Quote checks.
    let quotable: Vec<usize> = (0..fee_list.len())
        .filter(|i| quoter::covered(cfg, &fee_list[*i]))
        .collect();
    {
        // What a report on the checks must admit it does not cover.
        let mut c = locked(&health.quote_coverage);
        c.pools = fee_list.len() as u64;
        c.coverable = quotable.len() as u64;
        c.not_covered.clear();
        for p in fee_list.iter().filter(|p| !quoter::covered(cfg, p)) {
            *c.not_covered.entry(p.dex.clone()).or_default() += 1;
        }
        // Pools dropped since the last session don't count.
        let used: HashSet<String> = fee_list.iter().map(pool_name).collect();
        c.compared_pools.retain(|p| used.contains(p));
        c.compared = c.compared_pools.len() as u64;
    }
    let mut quote_next = 0;
    let mut quote_due =
        (!ig.quote_check.is_zero()).then(|| Instant::now() + QUOTE_RECHECK.min(ig.quote_check));
    let (quote_tx, mut quote_rx) = mpsc::channel::<QuoteReply>(1);
    let mut was_healthy = gate.healthy();
    // False once this session's pool copies can't be the base of the next.
    let mut keep_state = true;

    // Price the changed pools now, or keep them for when trading resumes.
    macro_rules! evaluate_now {
        () => {
            deadline = None;
            if gate.healthy() {
                evaluate(
                    cfg,
                    &mirror.pools,
                    tokens,
                    &cycles,
                    &by_pool,
                    &caps,
                    weth,
                    head,
                    last_log_block,
                    &mut dirty,
                    &rs,
                    &chain,
                    &events,
                    gate.epoch(),
                    &sink,
                    &l1,
                    priority_fee_wei(cfg, settings),
                    &health,
                    first_event_ms,
                );
            } else {
                RunHealth::inc(&health.evals_skipped_halted);
            }
        };
    }
    // Look into missing or replaced blocks; trading stays halted meanwhile.
    macro_rules! doubt {
        ($below:expr, $gap:expr, $why:expr) => {
            let doubt = ($below, $gap);
            if !doubts.contains(&doubt) {
                doubts.push_back(doubt);
            }
            gate.halt(HaltReason::Reconciling, $why);
        };
    }

    let result: Result<()> = loop {
        let now = health.stream_reconnects.load(Ordering::Relaxed);
        if std::mem::replace(&mut reconnects, now) != now {
            // What to check is known at the next header.
            reconnected_at.get_or_insert(head.number);
            gate.halt(
                HaltReason::Reconciling,
                "the connection was lost and re-made",
            );
        }
        // Resumed: price what changed during the halt.
        let healthy = gate.healthy();
        if healthy && !was_healthy && !dirty.is_empty() {
            deadline = Some(Instant::now());
        }
        was_healthy = healthy;
        if !reconciling {
            if let Some((below, gap)) = doubts.pop_front() {
                reconciling = true;
                // Just before a gap, a header may have arrived without its
                // events (a dropped connection is re-made unannounced).
                let gap = gap.map(|(from, to)| (from.saturating_sub(CATCH_UP_OVERLAP), to));
                let known = chain.recent_below(below, REORG_DEPTH);
                let work =
                    verify::reconcile(provider.clone(), known, gap, mirror.filter(), ig.logs_range);
                let tx = recon_tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(work.await).await;
                });
            }
        }
        // The newest block we have heard of: re-reads are pinned to it.
        let newest = last_log_block.max(head.number);
        // A pool whose fee is in doubt can't be used: ask at once.
        if std::mem::take(&mut rs.fee_wanted) {
            fee_due = Instant::now();
            fee_pause = FEE_RETRY;
        }
        if !aero.is_empty() && !fee_reading && fee_due <= Instant::now() {
            fee_reading = true;
            let (p, c, list, tx) = (
                provider.clone(),
                cfg.clone(),
                fee_list.clone(),
                fee_tx.clone(),
            );
            tokio::spawn(async move {
                let read = tokio::time::timeout(
                    Duration::from_secs(20),
                    discovery::read_fees(&p, &c, &list, BlockId::number(newest)),
                )
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in time")));
                let _ = tx.send((newest, read)).await;
            });
        }

        tokio::select! {
            _ = shutdown.changed() => break Ok(()),

            maybe_log = logs.recv() => {
                let log = match maybe_log {
                    Ok(log) => log,
                    Err(RecvError::Closed) => break Err(anyhow::anyhow!("log stream closed")),
                    Err(RecvError::Lagged(n)) => {
                        // Events were lost: some pool copies are now wrong in
                        // ways no later event repairs (V3 liquidity, ticks).
                        // Start a fresh session, which re-reads every pool.
                        health.stream_events_dropped.fetch_add(n, Ordering::Relaxed);
                        keep_state = false;
                        break Err(anyhow::anyhow!(
                            "fell behind the log stream: {n} pool events dropped by our buffer \
                             (SUB_BUFFER); restarting to re-read all pools"
                        ));
                    }
                };
                RunHealth::inc(&health.events_received);
                let n = log.block_number.unwrap_or(0);
                // A log from a newer block means the previous block is complete: evaluate it now.
                if n > last_log_block {
                    if !dirty.is_empty() {
                        evaluate_now!();
                    }
                    if healthy && quote_due.is_some_and(|t| t <= Instant::now()) {
                        // Our copies are now exactly the state after
                        // `last_log_block`, which is what a quoter can be asked about.
                        quote_due = None;
                        let picked = pick_quotes(&mirror.pools, &quotable, &rs, last_log_block, &mut quote_next);
                        spawn_quote_check(&provider, cfg, picked, last_log_block, &quote_tx);
                    }
                }
                let started = std::time::Instant::now();
                let fed = feed(&mut mirror, &mut rs, &mut events, &log);
                if let (Some(ours), Some(theirs)) = (chain.hash(n), log.block_hash) {
                    if ours != theirs && !log.removed {
                        doubt!(n + 1, None, format!("block {n}: events and header name different blocks"));
                    }
                }
                if fed == Fed::Skipped {
                    continue;
                }
                if n > last_log_block {
                    first_event_ms = Some(now_ms());
                }
                last_log_block = last_log_block.max(n);
                gate.saw_block(n);
                let newest = last_log_block.max(head.number);
                let applied = match fed {
                    Fed::Applied(a) => a,
                    Fed::OutOfOrder(i) => {
                        rs.reread(&rereader, &mut mirror, i, Distrust::MissedEvents, newest);
                        Applied::NeedsResync(i)
                    }
                    Fed::Kept | Fed::Skipped => {
                        lag.on_log(n, started.elapsed(), &Applied::Updated(0));
                        continue;
                    }
                };
                lag.on_log(n, started.elapsed(), &applied);
                match applied {
                    Applied::Updated(i) => {
                        dirty.insert(i);
                        deadline = Some(Instant::now() + debounce);
                    }
                    Applied::UpdatedNeedsResync(i) => {
                        dirty.insert(i);
                        deadline = Some(Instant::now() + debounce);
                        rs.reread(&rereader, &mut mirror, i, Distrust::WindowEdge, newest);
                    }
                    Applied::NeedsResync(i) if log.removed => {
                        // The provider says this event's block is gone.
                        rs.reread(&rereader, &mut mirror, i, Distrust::Reorg, newest);
                        doubt!(n + 1, None, format!("an event of block {n} was withdrawn"));
                    }
                    Applied::NeedsResync(i) => {
                        rs.reread(&rereader, &mut mirror, i, Distrust::BadEvent, newest);
                    }
                    Applied::FeeChanged(i) => {
                        rs.fee_unknown.insert(i, n);
                        rs.fee_wanted = true;
                        rs.publish(i, &gate);
                    }
                    Applied::Ignored => {}
                }
            }

            maybe_header = blocks.recv() => {
                let h = match maybe_header {
                    Ok(h) => h,
                    Err(RecvError::Closed) => break Err(anyhow::anyhow!("block stream closed")),
                    Err(RecvError::Lagged(n)) => {
                        health.stream_headers_dropped.fetch_add(n, Ordering::Relaxed);
                        tracing::warn!(dropped = n, "fell behind the header stream; our buffer dropped headers (SUB_BUFFER)");
                        headers_dropped_here = true;
                        continue;
                    }
                };
                RunHealth::inc(&health.headers_received);
                last_header = Instant::now();
                match chain.on_header(h.number, h.hash, h.parent_hash) {
                    HeaderCheck::Known => {
                        gate.clear(HaltReason::HeadersSilent);
                        continue;
                    }
                    HeaderCheck::Next => {}
                    HeaderCheck::Gap { from, to } => {
                        if !std::mem::take(&mut headers_dropped_here) {
                            health.headers_skipped.fetch_add(to - from + 1, Ordering::Relaxed);
                            tracing::warn!(from, to, "the RPC skipped block headers (no newHeads message for these blocks)");
                        }
                        doubt!(from, Some((from, to)), format!("headers of blocks {from}-{to} never arrived"));
                    }
                    HeaderCheck::Reorg { from } => {
                        RunHealth::inc(&health.reorgs);
                        tracing::warn!(from, new_head = h.number, "chain re-organised");
                        let changed = events.drop_orphans(&chain, from);
                        last_log_block = last_log_block.min(h.number);
                        rs.after_reorg(&rereader, &mut mirror, &events, from, changed, h.number);
                        compared_to = compared_to.min(from.saturating_sub(1));
                        // Older blocks may have been replaced as well.
                        doubt!(from, None, format!("block {from} was replaced"));
                    }
                }
                headers_dropped_here = false;
                if let Some(from) = reconnected_at.take() {
                    // Events may be missing even if no header is.
                    let from = from.min(h.number);
                    doubt!(h.number, Some((from, h.number)), "the connection was lost and re-made");
                }
                if events.conflicts(h.number, h.hash) {
                    doubt!(h.number + 1, None, format!("block {}: events and header name different blocks", h.number));
                }
                gate.clear(HaltReason::HeadersSilent);
                head = Head { number: h.number, base_fee_wei: h.base_fee_per_gas, timestamp: h.timestamp };
                if head.number + EVENTS_AHEAD >= last_log_block {
                    gate.clear(HaltReason::HeadersBehindEvents);
                }
                gate.saw_block(h.number);
                events.prune(head.number);
                let _ = head_tx.send(head);
                health.head_block.store(head.number, Ordering::Relaxed);
                lag.on_header(head.number, h.timestamp, h.timestamp_ms);
                lag.flush_before(head.number.saturating_sub(1), &lag_journal);
            }

            Some((i, maybe_pool, at)) = resync_rx.recv() => {
                let since = rs.pinned.remove(&i).map_or_else(Instant::now, |(_, t)| t);
                let Some(pool) = maybe_pool else {
                    // The re-read failed even after retries. Try again,
                    // pinned to the newest block (the old pin may have aged
                    // out of a non-archive node). Until a re-read lands the
                    // pool stays unpriced, and buffered events are kept:
                    // the next re-read replays the ones after its block.
                    rs.resyncing.remove(&i);
                    rs.redo.remove(&i);
                    rs.start_read(&rereader, &mirror, i, newest, since);
                    continue;
                };
                let (replayed, again) = rs.land(&mut mirror, i, pool, at);
                health.resync_replayed_events.fetch_add(replayed, Ordering::Relaxed);
                if again {
                    rs.start_read(&rereader, &mirror, i, newest, since);
                    continue;
                }
                rs.publish(i, &gate);
                let ms = since.elapsed().as_millis() as u64;
                RunHealth::inc(&health.pools_resynced);
                health.resync_ms.fetch_add(ms, Ordering::Relaxed);
                health.longest_resync_ms.fetch_max(ms, Ordering::Relaxed);
                dirty.insert(i);
                deadline = Some(Instant::now() + debounce);
            }

            Some(stale) = drift_rx.recv() => {
                for i in stale.pools {
                    // A mismatch that re-reading does not cure (say, the
                    // lender is short) must not re-read for ever.
                    if !stale.seen {
                        if unseen_drift.get(&i).is_some_and(|t| t.elapsed() < UNSEEN_DRIFT_PAUSE) {
                            continue;
                        }
                        unseen_drift.insert(i, Instant::now());
                    }
                    RunHealth::inc(&health.drift_resyncs);
                    rs.reread(&rereader, &mut mirror, i, Distrust::Drift, newest);
                }
            }

            Some(done) = recon_rx.recv() => {
                reconciling = false;
                let r = match done {
                    Ok(r) => r,
                    Err(e) => {
                        // We cannot tell what we missed: start over.
                        keep_state = false;
                        break Err(e);
                    }
                };
                chain.correct(&r.replaced);
                let from = r.replaced.last().map(|(n, _)| *n);
                if let Some(from) = from {
                    tracing::warn!(from, "the re-organisation reaches back further");
                    compared_to = compared_to.min(from.saturating_sub(1));
                }
                let changed = events.drop_orphans(&chain, from.unwrap_or(u64::MAX));
                rs.after_reorg(&rereader, &mut mirror, &events, from.unwrap_or(u64::MAX), changed, newest);
                if let Some((from, to, logs)) = r.gap {
                    let wrong = events.compare(from, to, &verify::event_ids(&mirror, &logs));
                    repair(&mut rs, &rereader, &mut mirror, wrong, newest);
                }
                if doubts.is_empty() && reconnected_at.is_none() {
                    gate.clear(HaltReason::Reconciling);
                }
            }

            Some((block, read)) = fee_rx.recv() => {
                fee_reading = false;
                match read {
                    Ok(read) => {
                        fee_ok_at = Instant::now();
                        let changed = rs.fees_landed(&mut mirror, &read, block, &gate);
                        *fees.write().expect("fee lock") = read
                            .iter()
                            .map(|(i, _)| (mirror.pools[*i].address, mirror.pools[*i].fee))
                            .collect();
                        if !changed.is_empty() {
                            health.aero_fee_changes.fetch_add(changed.len() as u64, Ordering::Relaxed);
                            refresh_now.notify_one();
                            dirty.extend(changed);
                        }
                        // Pools waiting for a fee are priced again now.
                        if !dirty.is_empty() {
                            deadline = Some(Instant::now());
                        }
                        if rs.fee_unknown.is_empty() {
                            fee_pause = FEE_RETRY;
                            fee_due = Instant::now() + ig.fee_refresh;
                        } else if rs.fee_unknown.values().any(|b| *b > block) {
                            fee_due = Instant::now(); // changed while we were asking
                        } else {
                            fee_due = Instant::now() + fee_pause;
                            fee_pause = (fee_pause * 2).min(ig.fee_refresh.max(FEE_RETRY));
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "reading Aerodrome fees failed; retrying");
                        fee_due = Instant::now() + fee_pause;
                        fee_pause = (fee_pause * 2).min(ig.fee_refresh.max(FEE_RETRY));
                    }
                }
            }

            Some(reply) = answer_rx.recv() => {
                asking = false;
                let mut answer = match reply {
                    SecondReply::Connected(p) => {
                        second = Some(Ok(p));
                        ask_at = Instant::now();
                        continue;
                    }
                    SecondReply::Unreachable(e) if e.downcast_ref::<IdentityError>().is_some() => break Err(e),
                    SecondReply::Unreachable(e) => Err(e),
                    SecondReply::Answer(a) => Ok(a),
                };
                if let Ok(a) = &mut answer {
                    a.question.newest = newest; // it may have taken a while
                }
                let verdict = match &answer {
                    Ok(a) => verify::judge(a, ig.verify_max_lag),
                    Err(e) => verify::no_answer(e),
                };
                // A re-org since asking makes the question moot.
                let moot = matches!(&answer, Ok(a) if chain.hash(a.question.block) != Some(a.question.ours));
                if moot {
                    ask_at = Instant::now();
                    continue;
                }
                if let Ok(a) = &answer {
                    health.second_check_ms.fetch_add(a.took.as_millis() as u64, Ordering::Relaxed);
                }
                match &verdict {
                    Verdict::Agree => RunHealth::inc(&health.second_checks),
                    Verdict::Disagree(_) | Verdict::PrimaryBehind(_) => RunHealth::inc(&health.second_disagreements),
                    Verdict::NoAnswer(why) => {
                        RunHealth::inc(&health.second_no_answer);
                        tracing::warn!(%why, "the second provider gave no usable answer");
                    }
                }
                let step = policy.step(&verdict);
                ask_at = Instant::now() + policy.pause();
                let distrusted = gate.is_halted_for(HaltReason::ProvidersDisagree)
                    || gate.is_halted_for(HaltReason::PrimaryBehind);
                if verdict == Verdict::Agree {
                    let a = answer.expect("agreed");
                    match a.logs {
                        Ok(logs) => {
                            let q = &a.question;
                            let wrong = events.compare(q.from, q.block, &verify::event_ids(&mirror, &logs));
                            compared_to = compared_to.max(q.block);
                            repair(&mut rs, &rereader, &mut mirror, wrong, newest);
                        }
                        Err(_) if distrusted && step.clear.contains(&HaltReason::ProvidersDisagree) => {
                            // They agree on blocks again, but nobody can say
                            // which events we missed. Read every pool afresh.
                            keep_state = false;
                            break Err(anyhow::anyhow!("providers agree again, but pool events could not be compared; re-reading all pools"));
                        }
                        Err(e) => {
                            tracing::warn!(error = %crate::config::hide_urls(&format!("{e:#}")), "the second provider could not list pool events (VERIFY_LOGS_RANGE too large?)");
                            // Don't let the range grow without end.
                            compared_to = compared_to.max(newest.saturating_sub(crate::integrity::TRACKED_BLOCKS / 2));
                        }
                    }
                }
                if let Some((why, detail)) = step.halt {
                    gate.halt(why, detail);
                }
                for why in step.clear {
                    gate.clear(why);
                }
            }

            Some(reply) = quote_rx.recv() => {
                quote_due = Some(Instant::now() + ig.quote_check);
                match &reply.result {
                    Err(e) => {
                        RunHealth::inc(&health.quote_checks_failed);
                        tracing::warn!(error = %format!("{e:#}"), "quote check failed");
                    }
                    Ok(checked) => {
                        let verdicts = judge_quotes(&reply, checked, ig.quote_tolerance_ppm, &health, &quote_journal);
                        for (i, right) in verdicts {
                            if right {
                                if rs.quarantined.remove(&i) {
                                    tracing::info!(pool = %mirror.pools[i].address, "quotes match again; pool back in use");
                                    rs.publish(i, &gate);
                                    dirty.insert(i);
                                    deadline = Some(Instant::now());
                                }
                            } else if rs.synced_at[i] <= reply.block && !rs.resyncing.contains(&i) {
                                rs.quarantined.insert(i);
                                rs.reread(&rereader, &mut mirror, i, Distrust::QuoteMismatch, newest);
                            }
                        }
                    }
                }
                if !rs.quarantined.is_empty() {
                    quote_due = Some(Instant::now() + QUOTE_RECHECK.min(ig.quote_check));
                }
            }

            _ = upkeep.tick() => {
                let quiet = last_header.elapsed();
                if quiet > ig.head_silence {
                    gate.halt(HaltReason::HeadersSilent, format!("no block header for {} ms", quiet.as_millis()));
                }
                if quiet > ig.head_silence * 3 {
                    break Err(anyhow::anyhow!("no block header for {} s; reconnecting", quiet.as_secs()));
                }
                if last_log_block > head.number + EVENTS_AHEAD && quiet > Duration::from_secs(1) {
                    gate.halt(HaltReason::HeadersBehindEvents, format!("events of block {last_log_block}, headers only to {}", head.number));
                }
                if fee_ok_at.elapsed() > ig.fee_refresh * FEE_MAX_MISSES {
                    for i in aero.iter().filter(|i| !rs.fee_unknown.contains_key(i)).copied().collect::<Vec<_>>() {
                        rs.fee_unknown.insert(i, 0);
                        rs.publish(i, &gate);
                    }
                }
                if !asking && ask_at <= Instant::now() {
                    match &second {
                        None => {}
                        Some(Err(url)) => {
                            asking = true;
                            let (url, count, tx) = (url.clone(), RequestCounter::Second(health.clone()), answer_tx.clone());
                            tokio::spawn(async move {
                                let _ = tx.send(match verify::connect_second(&url, count).await {
                                    Ok(p) => SecondReply::Connected(p),
                                    Err(e) => SecondReply::Unreachable(e),
                                }).await;
                            });
                        }
                        Some(Ok(p)) => {
                            let settled = head.number.saturating_sub(ig.verify_depth);
                            // Nothing new to compare yet.
                            if let Some((block, ours)) = chain.at_or_below(settled).filter(|(n, _)| *n > compared_to) {
                                asking = true;
                                let q = verify::Question { block, ours, newest, from: compared_to + 1 };
                                let (p, f, s, tx) = (p.clone(), mirror.filter(), ig.clone(), answer_tx.clone());
                                tokio::spawn(async move {
                                    let _ = tx.send(SecondReply::Answer(verify::ask_second(p, q, f, s).await)).await;
                                });
                            }
                        }
                    }
                }
            }

            _ = async { tokio::time::sleep_until(deadline.expect("guarded")).await }, if deadline.is_some() => {
                evaluate_now!();
            }
        }
    };

    gate.close();

    // Journal the blocks still being tracked, so a restart leaves no
    // artificial hole in the coverage count.
    lag.flush_before(u64::MAX, &lag_journal);
    if lag.late_events > 0 {
        tracing::info!(
            late_events = lag.late_events,
            "header/log events that arrived after their block was already journaled (ignored)"
        );
    }

    // Keep what we know for the next session, unless something is still in
    // doubt.
    let mid_doubt = reconciling
        || !doubts.is_empty()
        || gate.is_halted_for(HaltReason::Reconciling)
        || gate.is_halted_for(HaltReason::ProvidersDisagree)
        || gate.is_halted_for(HaltReason::PrimaryBehind);
    if keep_state && !mid_doubt {
        cache.resume = Some(MarketState {
            mirror,
            rs,
            chain,
            events,
        });
    }

    // Let queued and in-flight simulations finish and reach the journal.
    // Dropping the head channel ends any "one block later" wait at once
    // (those records keep still_open_next_block = null: not checked).
    drop(sink);
    if let Some(r) = ranker {
        let _ = r.await; // runs what is queued, then closes the simulation queue
    }
    drop(head_tx);
    let grace = tokio::time::sleep(SHUTDOWN_GRACE);
    tokio::pin!(grace);
    for mut w in workers {
        tokio::select! {
            _ = &mut w => {}
            _ = &mut grace => {
                w.abort();
            }
        }
    }
    result
}

/// Known blocks checked, newest first, to find where a re-org began.
const REORG_DEPTH: usize = 64;
/// Events may be this many blocks ahead of the headers (1 s) before the
/// header stream counts as stuck.
const EVENTS_AHEAD: u64 = 5;
/// Pause before asking for Aerodrome fees again after a failure.
const FEE_RETRY: Duration = Duration::from_secs(5);
/// Fee refreshes that may fail before Aerodrome pools are no longer used.
const FEE_MAX_MISSES: u32 = 5;
/// Wait before the first quote check, and between checks of a quarantined pool.
const QUOTE_RECHECK: Duration = Duration::from_secs(30);
/// Pools per periodic quote check.
const QUOTE_POOLS: usize = 6;

/// Pause before a pool is re-read again for a mismatch nobody can see in it.
const UNSEEN_DRIFT_PAUSE: Duration = Duration::from_secs(60);

/// Pools a failed simulation puts in doubt.
struct Drifted {
    /// The chain shows they differ (else: they are only suspects).
    seen: bool,
    pools: Vec<usize>,
}

enum SecondReply {
    Connected(DynProvider),
    Unreachable(anyhow::Error),
    Answer(verify::Answer),
}

/// Re-read pools whose events differ from a node's, unless they were re-read
/// after the block in question anyway.
fn repair(
    rs: &mut Resyncs,
    r: &Rereader,
    mirror: &mut Mirror,
    wrong: BTreeMap<usize, u64>,
    newest: u64,
) {
    for (i, block) in wrong {
        let covered = rs.synced_at[i].max(rs.pinned.get(&i).map_or(0, |(b, _)| *b));
        if block > covered {
            RunHealth::inc(&r.health.missed_events);
            rs.reread(r, mirror, i, Distrust::MissedEvents, newest.max(block));
        }
    }
}

struct QuoteReply {
    block: u64,
    /// Mirror index and copy of each pool checked.
    pools: Vec<(usize, Pool)>,
    result: Result<Vec<quoter::Checked>>,
}

/// The next few pools to check: quarantined ones first, then in turn.
fn pick_quotes(
    pools: &[Pool],
    quotable: &[usize],
    rs: &Resyncs,
    block: u64,
    next: &mut usize,
) -> Vec<(usize, Pool)> {
    let usable = |i: &usize| {
        pools[*i].is_live()
            && rs.synced_at[*i] <= block
            && !rs.resyncing.contains(i)
            && !rs.fee_unknown.contains_key(i)
    };
    let mut picked: Vec<usize> = rs.quarantined.iter().copied().filter(usable).collect();
    picked.truncate(QUOTE_POOLS);
    for _ in 0..quotable.len() {
        if picked.len() >= QUOTE_POOLS {
            break;
        }
        let i = quotable[*next % quotable.len()];
        *next = (*next + 1) % quotable.len();
        if usable(&i) && !picked.contains(&i) {
            picked.push(i);
        }
    }
    picked.into_iter().map(|i| (i, pools[i].clone())).collect()
}

fn spawn_quote_check(
    provider: &DynProvider,
    cfg: &BaseConfig,
    pools: Vec<(usize, Pool)>,
    block: u64,
    tx: &mpsc::Sender<QuoteReply>,
) {
    let (provider, cfg, tx) = (provider.clone(), cfg.clone(), tx.clone());
    tokio::spawn(async move {
        let list: Vec<Pool> = pools.iter().map(|(_, p)| p.clone()).collect();
        let quotes = list
            .iter()
            .enumerate()
            .flat_map(|(k, p)| quoter::sample(k, p, 1))
            .collect();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            quoter::check(&provider, &cfg, &list, quotes, block),
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in time")));
        let _ = tx
            .send(QuoteReply {
                block,
                pools,
                result,
            })
            .await;
    });
}

/// How records name a pool.
fn pool_name(p: &Pool) -> String {
    format!("{}:{}", p.dex, p.address)
}

/// Count and record a quote check. Returns each pool that got an answer and
/// whether all its quotes were within tolerance.
fn judge_quotes(
    reply: &QuoteReply,
    checked: &[quoter::Checked],
    tolerance_ppm: u32,
    health: &RunHealth,
    journal: &Journal<QuoteMismatch>,
) -> BTreeMap<usize, bool> {
    let mut verdicts = BTreeMap::new();
    for c in checked {
        let (i, pool) = &reply.pools[c.quote.pool];
        if c.chain.is_none() && !c.both_refuse() {
            RunHealth::inc(&health.quote_checks_failed);
            tracing::warn!(pool = %pool.address, dex = %pool.dex, block = reply.block, zero_for_one = c.quote.zero_for_one, amount_in = %c.quote.amount_in, ours = %c.quote.ours, "the exchange refuses to quote a size we have a price for");
            continue;
        }
        let chain = c.chain.unwrap_or_default();
        RunHealth::inc(&health.quotes_checked);
        {
            let mut c = locked(&health.quote_coverage);
            c.compared_pools.insert(pool_name(pool));
            c.compared = c.compared_pools.len() as u64;
        }
        let right = c.within(tolerance_ppm);
        *verdicts.entry(*i).or_insert(true) &= right;
        if !right {
            RunHealth::inc(&health.quotes_wrong);
            tracing::error!(pool = %pool.address, dex = %pool.dex, block = reply.block, amount_in = %c.quote.amount_in, ours = %c.quote.ours, %chain, "our quote differs from the on-chain quoter; pool quarantined");
            journal.log(QuoteMismatch {
                ts: chrono::Utc::now().to_rfc3339(),
                block: reply.block,
                pool: pool_name(pool),
                zero_for_one: c.quote.zero_for_one,
                amount_in: c.quote.amount_in.to_string(),
                ours: c.quote.ours.to_string(),
                chain: chain.to_string(),
                off_ppm: c.off_ppm().unwrap_or(u64::MAX),
            });
        }
    }
    verdicts
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[derive(Default)]
struct BlockLag {
    timestamp: Option<u64>,
    timestamp_ms: Option<u64>,
    header_at_ms: Option<f64>,
    last_log_at_ms: Option<f64>,
    logs: u32,
    mirror: Duration,
}

impl BlockLag {
    /// The block's start time in ms: `timestampMs` when known, else seconds.
    fn start_ms(&self) -> Option<f64> {
        self.timestamp_ms
            .map(|ms| ms as f64)
            .or(self.timestamp.map(|s| s as f64 * 1000.0))
    }
}

/// Per-block timing for the WebSocket event-lag metric. Cheap: a clock read
/// per log; the record is built and journaled once the block is settled.
#[derive(Default)]
struct LagTracker {
    blocks: BTreeMap<u64, BlockLag>,
    /// Every block below this one has been journaled.
    flushed_below: u64,
    /// Events for an already-journaled block (a late log or a re-sent
    /// header). Ignored so that a block is never journaled twice.
    late_events: u64,
}

impl LagTracker {
    fn entry(&mut self, block: u64) -> Option<&mut BlockLag> {
        if block < self.flushed_below {
            self.late_events += 1;
            return None;
        }
        Some(self.blocks.entry(block).or_default())
    }

    fn on_log(&mut self, block: u64, took: Duration, applied: &Applied) {
        if matches!(applied, Applied::Ignored) {
            return;
        }
        let Some(b) = self.entry(block) else { return };
        b.logs += 1;
        b.mirror += took;
        b.last_log_at_ms = Some(now_ms());
    }

    fn on_header(&mut self, block: u64, timestamp: u64, timestamp_ms: Option<u64>) {
        let Some(b) = self.entry(block) else { return };
        b.timestamp = Some(timestamp);
        b.timestamp_ms = full_timestamp_ms(timestamp, timestamp_ms);
        b.header_at_ms.get_or_insert_with(now_ms);
    }

    /// Journal every block older than `block` (later events for it are ignored).
    fn flush_before(&mut self, block: u64, journal: &Journal<BlockLagRecord>) {
        for rec in self.take_before(block) {
            journal.log(rec);
        }
    }

    fn take_before(&mut self, block: u64) -> Vec<BlockLagRecord> {
        let keep = self.blocks.split_off(&block);
        self.flushed_below = self.flushed_below.max(block);
        std::mem::replace(&mut self.blocks, keep)
            .into_iter()
            .map(|(n, b)| {
                let start = b.start_ms();
                let since = |at: Option<f64>| match (at, start) {
                    (Some(at), Some(start)) => Some(at - start),
                    _ => None,
                };
                BlockLagRecord {
                    ts: chrono::Utc::now().to_rfc3339(),
                    chain: "base".into(),
                    block: n,
                    block_timestamp: b.timestamp,
                    block_timestamp_ms: b.timestamp_ms,
                    header_lag_ms: since(b.header_at_ms),
                    ws_lag_ms: since(b.last_log_at_ms),
                    logs: b.logs,
                    mirror_us: b.mirror.as_micros() as u64,
                }
            })
            .collect()
    }
}

/// Live mode: a candidate found at `found_at` is too old to send once the
/// head is more than `max_age` blocks past it.
fn is_stale(found_at: u64, head: u64, max_age: u64) -> bool {
    head.saturating_sub(found_at) > max_age
}

/// Local pre-filter before an `eth_call` is spent: the predicted net (after
/// estimated L2 gas + L1 data fee) must reach the threshold, and must be above
/// 0 unless the threshold itself is negative (near-miss model checks).
fn passes_prefilter(net_eth: f64, threshold: f64) -> bool {
    net_eth.is_finite() && net_eth >= threshold && (threshold < 0.0 || net_eth > 0.0)
}

/// The block's full millisecond timestamp. Accepts `timestampMs` either as
/// the full value or as just the sub-second part (0, 200, ... 800), and only
/// trusts it when it agrees with the whole-second `timestamp`.
fn full_timestamp_ms(timestamp: u64, timestamp_ms: Option<u64>) -> Option<u64> {
    let ms = timestamp_ms?;
    let full = if ms < 1000 {
        timestamp.checked_mul(1000)?.checked_add(ms)?
    } else {
        ms
    };
    (full / 1000 == timestamp).then_some(full)
}

/// A `newHeads` notification, read raw so that Base's `timestampMs` survives.
#[derive(Debug, Clone, serde::Deserialize)]
struct HeadMsg {
    #[serde(deserialize_with = "de_quantity")]
    number: u64,
    hash: B256,
    #[serde(rename = "parentHash")]
    parent_hash: B256,
    #[serde(deserialize_with = "de_quantity")]
    timestamp: u64,
    #[serde(rename = "timestampMs", default, deserialize_with = "de_opt_quantity")]
    timestamp_ms: Option<u64>,
    #[serde(
        rename = "baseFeePerGas",
        default,
        deserialize_with = "de_opt_quantity_u128"
    )]
    base_fee_per_gas: Option<u128>,
}

fn parse_quantity(v: &serde_json::Value) -> Option<u128> {
    match v {
        serde_json::Value::Number(n) => n.as_u64().map(u128::from),
        serde_json::Value::String(s) => match s.strip_prefix("0x").or(s.strip_prefix("0X")) {
            Some(hex) => u128::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        },
        _ => None,
    }
}

fn de_quantity<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    parse_quantity(&v)
        .and_then(|x| u64::try_from(x).ok())
        .ok_or_else(|| serde::de::Error::custom(format!("not a quantity: {v}")))
}

fn de_opt_quantity<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(parse_quantity(&v).and_then(|x| u64::try_from(x).ok()))
}

fn de_opt_quantity_u128<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u128>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(parse_quantity(&v))
}

/// Re-read pool `i` at `block`, the newest block the mirror has seen events
/// for, so the fresh state lines up with the event stream: events up to
/// `block` are in it, later ones are replayed on top when it lands.
#[allow(clippy::too_many_arguments)]
fn spawn_resync(
    provider: &DynProvider,
    pool: &Pool,
    i: usize,
    block: u64,
    window_words: i32,
    resyncing: &mut HashSet<usize>,
    tx: &mpsc::Sender<(usize, Option<Pool>, u64)>,
    health: &Arc<RunHealth>,
) {
    if !resyncing.insert(i) {
        return;
    }
    let (provider, pool, tx, health) = (provider.clone(), pool.clone(), tx.clone(), health.clone());
    tokio::spawn(async move {
        // Always answer, so the pool never stays "re-reading" (and unpriced)
        // forever: the fresh state, or None after the last try failed.
        let mut pause = RESYNC_RETRY_PAUSE;
        for attempt in 1..=RESYNC_ATTEMPTS {
            let mut fresh = pool.clone();
            match discovery::snapshot_pool(&provider, &mut fresh, block, window_words).await {
                Ok(()) => {
                    let _ = tx.send((i, Some(fresh), block)).await;
                    return;
                }
                Err(e) => {
                    RunHealth::inc(&health.resync_failures);
                    tracing::warn!(pool = %pool.address, block, attempt, error = %format!("{e:#}"), "resync failed");
                }
            }
            if attempt < RESYNC_ATTEMPTS {
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
        }
        let _ = tx.send((i, None, block)).await;
    });
}

/// Tries per pool re-read before it is handed back to be re-pinned.
const RESYNC_ATTEMPTS: u32 = 3;
/// Pause after the first failed try, doubling after each.
const RESYNC_RETRY_PAUSE: Duration = Duration::from_millis(500);

/// Why a pool's copy is not (or soon will not be) right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Distrust {
    /// Its state could not be read when the session started.
    StartupReadFailed,
    /// It was being re-read, or was quarantined, when the last session ended.
    NotReconciled,
    /// A block that changed it was replaced.
    Reorg,
    /// A node knows events we did not get, or they came out of order.
    MissedEvents,
    /// An event we could not apply.
    BadEvent,
    /// A simulation disagreed with our math.
    Drift,
    /// An on-chain quoter disagreed with our math.
    QuoteMismatch,
    /// Still right, but its price is near the edge of the ticks we hold.
    WindowEdge,
}

/// What happened to an incoming log.
#[derive(Debug, PartialEq, Eq)]
enum Fed {
    /// Not ours, a repeat, or already part of the pool's state.
    Skipped,
    /// The pool is being re-read: kept, to be applied on top.
    Kept,
    Applied(Applied),
    /// It sits before an event that was already applied.
    OutOfOrder(usize),
}

/// Every log goes through here, live or fetched.
fn feed(mirror: &mut Mirror, rs: &mut Resyncs, events: &mut EventLog, log: &Log) -> Fed {
    let Some(i) = mirror.pool_of(log) else {
        return Fed::Skipped;
    };
    if let Some(id) = mirror.event_id(log) {
        if log.removed {
            events.forget(&id); // the same block may become canonical again
        } else if !events.record(id) {
            return Fed::Skipped;
        }
    }
    // A fee is not part of a pool's snapshot, so it is never "already in".
    if mirror.is_fee_event(log) {
        return Fed::Applied(Applied::FeeChanged(i));
    }
    match rs.admit(i, log) {
        Admit::Skip => Fed::Skipped,
        Admit::Keep => Fed::Kept,
        Admit::OutOfOrder => Fed::OutOfOrder(i),
        Admit::Apply => Fed::Applied(mirror.apply(log)),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Admit {
    Skip,
    Keep,
    OutOfOrder,
    Apply,
}

/// What re-reading a pool needs.
struct Rereader {
    provider: DynProvider,
    window_words: i32,
    tx: mpsc::Sender<(usize, Option<Pool>, u64)>,
    health: Arc<RunHealth>,
    gate: Arc<StateGate>,
}

/// Which pools can be trusted, and pool re-reads in step with the events.
struct Resyncs {
    /// Pools with a re-read in flight (not priced until it lands).
    resyncing: HashSet<usize>,
    /// Block each pool's state was last read at: its logs at or before that
    /// block are already in the state and must not be applied again.
    synced_at: Vec<u64>,
    /// Logs for pools being re-read, replayed on top of the fresh state.
    pending: HashMap<usize, Vec<Log>>,
    /// Position (block, index) of the last event applied to each pool.
    cursor: Vec<(u64, u64)>,
    /// Pools whose old state was wiped: events are kept, not applied.
    wiped: HashSet<usize>,
    /// The re-read in flight started too early to count; do it again.
    redo: HashSet<usize>,
    /// Block each re-read in flight is pinned to, and when the pool stopped
    /// being usable.
    pinned: HashMap<usize, (u64, Instant)>,
    /// Pools whose fee changed at (or after) this block and is not known yet.
    fee_unknown: HashMap<usize, u64>,
    /// Fees should be read now rather than at the next refresh.
    fee_wanted: bool,
    /// Pools whose quotes were wrong, until a check passes.
    quarantined: HashSet<usize>,
    /// Every pool that may not be used: the union of the above.
    blocked: HashSet<usize>,
}

impl Resyncs {
    fn new(pools: usize, snapshot_block: u64) -> Self {
        Resyncs {
            resyncing: HashSet::new(),
            synced_at: vec![snapshot_block; pools],
            pending: HashMap::new(),
            cursor: vec![(0, 0); pools],
            wiped: HashSet::new(),
            redo: HashSet::new(),
            pinned: HashMap::new(),
            fee_unknown: HashMap::new(),
            fee_wanted: false,
            quarantined: HashSet::new(),
            blocked: HashSet::new(),
        }
    }

    /// A new session: re-reads in flight died with the old one. Returns the
    /// pools that were not trusted.
    fn forget_reads(&mut self) -> Vec<usize> {
        let fresh = Resyncs {
            synced_at: std::mem::take(&mut self.synced_at),
            cursor: std::mem::take(&mut self.cursor),
            ..Resyncs::new(0, 0)
        };
        let old = std::mem::replace(self, fresh);
        old.blocked.into_iter().collect()
    }

    /// Update whether pool `i` may be used.
    fn publish(&mut self, i: usize, gate: &StateGate) {
        let why = if self.resyncing.contains(&i) {
            "state"
        } else if self.fee_unknown.contains_key(&i) {
            "fee"
        } else if self.quarantined.contains(&i) {
            "quotes were wrong"
        } else {
            self.blocked.remove(&i);
            return gate.unblock_pool(i);
        };
        self.blocked.insert(i);
        gate.block_pool(i, why.into());
    }

    /// Re-read pool `i` at `block`. Unless its copy is still right, wipe the
    /// copy first, so nothing can price it meanwhile.
    fn reread(&mut self, r: &Rereader, mirror: &mut Mirror, i: usize, why: Distrust, block: u64) {
        if why != Distrust::WindowEdge {
            RunHealth::inc(&r.health.pools_invalidated);
            tracing::warn!(pool = %mirror.pools[i].address, reason = ?why, block, "pool copy not trusted; re-reading it");
            discovery::clear_state(&mut mirror.pools[i]);
            self.wiped.insert(i);
            // Nothing is "already in the state" until the re-read lands.
            self.synced_at[i] = 0;
            if self.resyncing.contains(&i) {
                self.redo.insert(i);
            }
            // These can mean that a fee change was missed or undone, too.
            if discovery::is_aerodrome(&mirror.pools[i]) && why != Distrust::BadEvent {
                let since = self.fee_unknown.entry(i).or_insert(block);
                *since = block.max(*since);
                self.fee_wanted = true;
            }
        }
        self.start_read(r, mirror, i, block, Instant::now());
    }

    fn start_read(&mut self, r: &Rereader, mirror: &Mirror, i: usize, block: u64, since: Instant) {
        if !self.resyncing.contains(&i) {
            self.pinned.insert(i, (block, since));
            spawn_resync(
                &r.provider,
                &mirror.pools[i],
                i,
                block,
                r.window_words,
                &mut self.resyncing,
                &r.tx,
                &r.health,
            );
        }
        self.publish(i, &r.gate);
    }

    /// Blocks from `from` on were replaced: re-read every pool that events
    /// (`changed`) or a snapshot took from them.
    fn after_reorg(
        &mut self,
        r: &Rereader,
        mirror: &mut Mirror,
        events: &EventLog,
        from: u64,
        mut changed: BTreeSet<usize>,
        block: u64,
    ) {
        for logs in self.pending.values_mut() {
            logs.retain(|l| mirror.event_id(l).is_none_or(|e| events.contains(&e)));
        }
        changed.extend((0..self.synced_at.len()).filter(|i| {
            self.synced_at[*i] >= from || self.pinned.get(i).is_some_and(|(b, _)| *b >= from)
        }));
        for i in changed {
            self.reread(r, mirror, i, Distrust::Reorg, block);
        }
    }

    /// Called for each incoming log of pool `i` before it is applied. While
    /// a re-read is in flight the log is also kept for replay.
    fn admit(&mut self, i: usize, log: &Log) -> Admit {
        let block = log.block_number.unwrap_or(0);
        if !log.removed && block <= self.synced_at[i] {
            return Admit::Skip;
        }
        let reading = self.resyncing.contains(&i);
        if reading {
            self.pending.entry(i).or_default().push(log.clone());
        }
        if log.removed {
            return Admit::Apply; // tells the mirror's caller to re-read
        }
        if self.wiped.contains(&i) {
            return Admit::Keep;
        }
        if let Some(index) = log.log_index {
            if (block, index) < self.cursor[i] && !reading {
                return Admit::OutOfOrder;
            }
            self.cursor[i] = self.cursor[i].max((block, index));
        }
        Admit::Apply
    }

    /// A re-read of pool `i` at block `at` landed: install it and replay the
    /// events that arrived meanwhile and are newer than `at`. Returns how many
    /// were replayed and whether the pool needs another re-read.
    fn land(&mut self, mirror: &mut Mirror, i: usize, pool: Pool, at: u64) -> (u64, bool) {
        self.resyncing.remove(&i);
        if self.redo.remove(&i) {
            return (0, true); // events stay pending for the next one
        }
        // The fee is tracked separately and may have changed meanwhile.
        let fee = mirror.pools[i].fee;
        mirror.pools[i] = pool;
        mirror.pools[i].fee = fee;
        self.wiped.remove(&i);
        self.synced_at[i] = at;
        self.cursor[i] = (0, 0);
        let mut logs = self.pending.remove(&i).unwrap_or_default();
        logs.sort_by_key(|l| (l.block_number, l.log_index));
        let (mut replayed, mut again) = (0, false);
        for log in replay_after(logs, at) {
            replayed += 1;
            again |= !matches!(mirror.apply(&log), Applied::Updated(_) | Applied::Ignored);
            if let (Some(b), Some(x)) = (log.block_number, log.log_index) {
                self.cursor[i] = (b, x);
            }
        }
        (replayed, again)
    }

    /// Aerodrome fees read at `block`. Returns the pools whose fee is new.
    fn fees_landed(
        &mut self,
        mirror: &mut Mirror,
        fees: &[(usize, u32)],
        block: u64,
        gate: &StateGate,
    ) -> Vec<usize> {
        let mut changed = Vec::new();
        for (i, fee) in fees {
            if self.fee_unknown.get(i).is_some_and(|b| *b > block) {
                continue; // read before the change; ask again
            }
            if mirror.pools[*i].fee != *fee {
                tracing::warn!(pool = %mirror.pools[*i].address, old = mirror.pools[*i].fee, new = fee, block, "Aerodrome changed this pool's fee; using the new one");
                mirror.pools[*i].fee = *fee;
                changed.push(*i);
            }
            if self.fee_unknown.remove(i).is_some() {
                self.publish(*i, gate);
            }
        }
        changed
    }
}

/// Logs buffered during a re-read at `block` that are not in its state: the
/// later blocks' logs, plus any re-org removals, in arrival order.
fn replay_after(logs: Vec<Log>, block: u64) -> impl Iterator<Item = Log> {
    logs.into_iter()
        .filter(move |l| l.removed || l.block_number.unwrap_or(0) > block)
}

/// Hot path: re-evaluate cycles touching dirty pools and queue the best candidates.
#[allow(clippy::too_many_arguments)]
fn evaluate(
    cfg: &BaseConfig,
    pools: &[Pool],
    tokens: &HashMap<Address, TokenInfo>,
    cycles: &[Cycle],
    by_pool: &[Vec<usize>],
    caps: &HashMap<Address, U256>,
    weth: Address,
    head: Head,
    block: u64,
    dirty: &mut HashSet<usize>,
    rs: &Resyncs,
    chain: &ChainTracker,
    events: &EventLog,
    epoch: u64,
    sink: &CandidateSink,
    l1: &L1FeeCell,
    priority_fee_wei: u128,
    health: &RunHealth,
    first_event_ms: Option<f64>,
) {
    let touched: HashSet<usize> = dirty
        .drain()
        .flat_map(|p| by_pool[p].iter().copied())
        .collect();
    if touched.is_empty() {
        return;
    }
    let prices = pricing::prices_in(weth, pools);
    // Ranking estimate only: configured gas units, the latest base fee (the
    // snapshot block's until the first new header; 0 only if even that read
    // failed) and the latest L1 fee measured with Base's GasPriceOracle
    // (config value until then). Simulation measures each of these again.
    let gas_price_wei = head
        .base_fee_wei
        .unwrap_or(0)
        .saturating_add(priority_fee_wei);
    let l1_fee_eth = profit::wei_to_eth(l1.latest().wei());
    let gas_cost_eth =
        profit::wei_to_eth(gas_price_wei.saturating_mul(cfg.gas_units_estimate as u128))
            + l1_fee_eth;

    let mut found: Vec<(f64, Candidate)> = Vec::new();
    for ci in touched {
        let c = &cycles[ci];
        // A pool being re-read is not trusted until the fresh state lands
        // (which marks it dirty again, so the cycle is re-evaluated then).
        if c.legs.iter().any(|l| rs.blocked.contains(&l.pool)) {
            RunHealth::inc(&health.routes_skipped_untrusted);
            continue;
        }
        if !c.is_live(pools) {
            continue;
        }
        let cap = caps.get(&c.start).copied().unwrap_or(U256::ZERO);
        let Some(size) = cycle::optimal_input(c, pools, cycle::max_input(c, pools, cap)) else {
            continue;
        };
        let Some(&price) = prices.get(&c.start) else {
            continue;
        };
        let dec = tokens[&c.start].decimals;
        let gross = to_f64(size.gross_profit, dec);
        let net_eth = gross * price - gas_cost_eth;
        if !passes_prefilter(net_eth, cfg.min_predicted_net_eth) {
            RunHealth::inc(&health.candidates_prefiltered);
            continue;
        }
        // A pool re-read at a newer block than the last event is that new.
        let read_at = c.legs.iter().map(|l| rs.synced_at[l.pool]).max();
        let block = block.max(read_at.unwrap_or(0));
        let block_hash = events.block_hash(block).or(chain.hash(block));
        let record = OpportunityRecord {
            ts: chrono::Utc::now().to_rfc3339(),
            chain: "base".into(),
            block,
            block_hash: block_hash.map(|h| h.to_string()),
            route: route_label(c, pools, tokens),
            pools: c
                .legs
                .iter()
                .map(|l| format!("{}:{}", pools[l.pool].dex, pools[l.pool].address))
                .collect(),
            start_token: tokens[&c.start].symbol.clone(),
            amount_in_raw: size.amount_in.to_string(),
            amount_in: to_f64(size.amount_in, dec),
            predicted_profit: gross,
            gas_cost_eth,
            l1_fee_eth: Some(l1_fee_eth),
            predicted_net_eth: Some(net_eth),
            token_price_weth: Some(price),
            amount_in_eth: Some(to_f64(size.amount_in, dec) * price),
            min_profit_eth: Some(cfg.min_profit_eth),
            ready_ms: first_event_ms.map(|t| now_ms() - t),
            ..Default::default()
        };
        found.push((
            net_eth,
            Candidate {
                block,
                token: c.start,
                token_decimals: dec,
                token_price_weth: price,
                amount: size.amount_in,
                gross_profit: size.gross_profit,
                hops: hops_for(c, pools),
                route_pools: c
                    .legs
                    .iter()
                    .map(|l| (l.pool, pools[l.pool].clone()))
                    .collect(),
                first_event_ms,
                epoch,
                local: None,
                record,
            },
        ));
    }
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.truncate(cfg.max_candidates_per_eval);
    if found.is_empty() {
        return;
    }
    for (net, cand) in &found {
        tracing::info!(block = cand.block, route = %cand.record.route, net_eth = net, "candidate");
    }
    let found = found.into_iter().map(|(_, c)| c);
    match sink {
        CandidateSink::Direct(tx) => {
            for cand in found {
                match tx.try_send(cand) {
                    Ok(()) => RunHealth::inc(&health.candidates_queued),
                    Err(_) => queue_full(health, 1),
                }
            }
        }
        CandidateSink::Ranked(tx) => {
            let batch: Vec<Candidate> = found.collect();
            let n = batch.len() as u64;
            match tx.try_send(batch) {
                Ok(()) => {
                    health.candidates_queued.fetch_add(n, Ordering::Relaxed);
                }
                Err(_) => queue_full(health, n),
            }
        }
    }
}

/// Count candidates lost to a full queue, logging at 1, 2, 4, 8, ...
fn queue_full(health: &RunHealth, lost: u64) {
    let before = health
        .candidates_dropped_queue_full
        .fetch_add(lost, Ordering::Relaxed);
    let n = before + lost;
    if before == 0 || before.ilog2() != n.ilog2() {
        tracing::warn!(dropped = n, "simulation queue full; candidate dropped");
    }
}

/// Routes that together cross every traded pool in both directions, with a
/// small trade size: running them shows the local simulator what to load.
fn covering_routes(
    cycles: &[Cycle],
    pools: &[Pool],
    caps: &HashMap<Address, U256>,
) -> Vec<(alloy::primitives::Bytes, Vec<Pool>)> {
    let mut covered: HashSet<(usize, bool)> = HashSet::new();
    let mut out = Vec::new();
    for c in cycles {
        let legs = || c.legs.iter().map(|l| (l.pool, l.zero_for_one));
        if legs().all(|l| covered.contains(&l)) || !c.is_live(pools) {
            continue;
        }
        covered.extend(legs());
        let amount = caps.get(&c.start).copied().unwrap_or_default() / U256::from(10_000);
        let data = Simulator::calldata(
            c.start,
            amount.max(U256::from(1)),
            hops_for(c, pools),
            U256::ZERO,
            U256::ZERO,
        );
        out.push((data, legs().map(|(p, _)| pools[p].clone()).collect()));
    }
    out
}

/// Hybrid mode: a budget of revm rejections that are checked anyway.
struct RejectBudget {
    per_hour: u32,
    used: u32,
    since: Instant,
}

impl RejectBudget {
    fn new(per_hour: u32) -> Self {
        RejectBudget {
            per_hour,
            used: 0,
            since: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        if self.since.elapsed() >= Duration::from_secs(3600) {
            *self = RejectBudget::new(self.per_hour);
        }
        let ok = self.used < self.per_hour;
        self.used += u32::from(ok);
        ok
    }
}

/// An L1 fee reading older than this is no longer treated as measured.
const L1_FEE_MAX_AGE: Duration = Duration::from_secs(300);
/// How often the L1 fee is re-read when no `eth_call` simulation does it.
const L1_FEE_REFRESH: Duration = Duration::from_secs(60);

/// The latest L1 data fee measured with the GasPriceOracle, shared between
/// the hot path and the simulation tasks, and whether it was ever measured.
struct L1FeeCell {
    wei: AtomicU64,
    measured: AtomicBool,
    measured_at: std::sync::Mutex<Option<Instant>>,
}

impl L1FeeCell {
    fn new(configured_eth: f64) -> Self {
        L1FeeCell {
            wei: AtomicU64::new((configured_eth.max(0.0) * 1e18) as u64),
            measured: AtomicBool::new(false),
            measured_at: Default::default(),
        }
    }

    fn store(&self, wei: u128) {
        self.wei
            .store(wei.min(u64::MAX as u128) as u64, Ordering::Relaxed);
        self.measured.store(true, Ordering::Relaxed);
        *self.measured_at.lock().expect("l1 fee lock") = Some(Instant::now());
    }

    /// The latest reading, counted as measured while it is recent. An old or
    /// missing one leaves the estimate incomplete, so live mode sends nothing.
    fn recent(&self) -> L1Fee {
        let at = *self.measured_at.lock().expect("l1 fee lock");
        match (self.latest(), at) {
            (L1Fee::LastMeasured(w), Some(t)) if t.elapsed() <= L1_FEE_MAX_AGE => L1Fee::Oracle(w),
            (other, _) => other,
        }
    }

    /// The value to fall back on when the oracle call for a transaction fails.
    fn latest(&self) -> L1Fee {
        let wei = self.wei.load(Ordering::Relaxed) as u128;
        if self.measured.load(Ordering::Relaxed) {
            L1Fee::LastMeasured(wei)
        } else {
            L1Fee::Configured(wei)
        }
    }
}

/// The priority fee the bot would actually pay: the configured bid, capped
/// by MAX_PRIORITY_FEE_GWEI exactly as the live circuit breaker caps it.
fn priority_fee_wei(cfg: &BaseConfig, settings: &Settings) -> u128 {
    ((cfg.priority_fee_gwei.max(0.0) * 1e9) as u128).min(settings.breaker.max_priority_fee_wei)
}

/// Simulation (and live submission) of candidates, off the hot path.
struct Pipeline {
    mode: Mode,
    sim: Simulator,
    submitter: Option<Submitter>,
    journal: Journal<OpportunityRecord>,
    gas_units_estimate: u64,
    /// Latest measured L1 data fee, shared with the hot path.
    l1: Arc<L1FeeCell>,
    priority_fee_wei: u128,
    min_profit_eth: f64,
    /// Live: share of net expected profit bid as the priority fee (0 = flat tip).
    profit_share_bps: u32,
    /// MAX_PRIORITY_FEE_GWEI in wei: the hard ceiling on any tip.
    max_priority_fee_wei: u128,
    live: crate::config::LiveSafety,
    health: Arc<RunHealth>,
    /// For drift checks (reads pool state at a block).
    provider: DynProvider,
    /// Mirror indexes of pools to re-read, sent back to the event loop.
    drift_tx: mpsc::Sender<Drifted>,
    /// Storage slots of route pools for state pins (shadow: measured only).
    pins: Arc<crate::pins::PinBook>,
    /// Whether market data is trusted right now.
    gate: Arc<StateGate>,
    local_cfg: LocalSimSettings,
    /// The local simulator (`None` with SIM_BACKEND=rpc).
    local: Option<Arc<LocalSim>>,
    /// The same, with its loader's inbox, until the session starts the loader.
    local_start: tokio::sync::Mutex<Option<LocalStart>>,
}

type LocalStart = (Arc<LocalSim>, mpsc::Receiver<crate::local_sim::Missing>);

/// One simulation of the candidate's transaction at one block, valued net of fees.
struct Priced {
    outcome: crate::sim::SimOutcome,
    est: NetEstimate,
    /// Gas limit the bot would set (estimate + 25%).
    gas_limit: u64,
    base_fee_wei: Option<u128>,
    /// The L1 data fee used (and where it came from), to re-price at another tip.
    l1_fee: L1Fee,
}

impl Pipeline {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        cfg: &BaseConfig,
        settings: &Settings,
        breaker: Option<SharedBreaker>,
        send_lock: SendLock,
        provider: DynProvider,
        journal: Journal<OpportunityRecord>,
        l1: Arc<L1FeeCell>,
        health: Arc<RunHealth>,
        drift_tx: mpsc::Sender<Drifted>,
        gate: Arc<StateGate>,
    ) -> Result<Self> {
        let drift_provider = provider.clone();
        let (sim, submitter) = match settings.mode {
            Mode::Shadow => (
                Simulator::shadow(provider, &settings.executor_artifact).await?,
                None,
            ),
            Mode::Live => {
                let executor = settings
                    .executor_address
                    .context("live mode needs EXECUTOR_ADDRESS")?;
                let key = settings
                    .private_key
                    .as_deref()
                    .context("live mode needs PRIVATE_KEY")?;
                let breaker = breaker.context(
                    "live mode needs the persistent circuit breaker (BREAKER_STATE_FILE)",
                )?;
                verify::check_executor(&provider, executor, &settings.executor_artifact).await?;
                let sub = Submitter::connect(
                    &settings.transport,
                    key,
                    executor,
                    breaker,
                    send_lock,
                    settings.live,
                    &settings.sequencer_url,
                )
                .await?;
                tracing::warn!(executor = %executor, wallet = %sub.from(), "LIVE MODE: transactions will be sent");
                (
                    Simulator::live(sub.provider(), executor, sub.from()),
                    Some(sub),
                )
            }
        };
        let start = (settings.local_sim.backend != SimBackend::Rpc)
            .then(|| LocalSim::new(sim.executor(), sim.from(), settings.local_sim.refresh));
        Ok(Pipeline {
            local_cfg: settings.local_sim,
            local: start.as_ref().map(|(l, _)| l.clone()),
            local_start: tokio::sync::Mutex::new(start),
            mode: settings.mode,
            sim,
            submitter,
            journal,
            gas_units_estimate: cfg.gas_units_estimate,
            l1,
            priority_fee_wei: priority_fee_wei(cfg, settings),
            min_profit_eth: cfg.min_profit_eth,
            profit_share_bps: cfg.profit_share_bps,
            max_priority_fee_wei: settings.breaker.max_priority_fee_wei,
            live: settings.live,
            health,
            provider: drift_provider,
            drift_tx,
            pins: Arc::new(crate::pins::PinBook::default()),
            gate,
        })
    }

    fn eth_to_token_raw(&self, eth: f64, c: &Candidate) -> U256 {
        if c.token_price_weth <= 0.0 {
            return U256::MAX;
        }
        raw_from_human(eth / c.token_price_weth, c.token_decimals)
    }

    /// Simulate the candidate on the state after `block` and value it net of
    /// the fees its transaction would pay: its own gas estimate, `base_fee`
    /// (latest header), the capped priority fee, and the L1 data fee of the
    /// transaction as it would be sent (non-zero guard arguments, so the
    /// encoded size matches) from the GasPriceOracle at `block`.
    async fn price_at(&self, c: &Candidate, block: u64, base_fee_wei: Option<u128>) -> Priced {
        let data = Simulator::calldata(c.token, c.amount, c.hops.clone(), U256::ZERO, U256::ZERO);
        let outcome = self.sim.simulate(data, block).await;
        let gas = outcome.gas_used.unwrap_or(self.gas_units_estimate);
        let gas_limit = gas + gas / 4;
        let max_fee = base_fee_wei
            .unwrap_or(0)
            .saturating_mul(2)
            .saturating_add(self.priority_fee_wei);
        let sized = Simulator::calldata(
            c.token,
            c.amount,
            c.hops.clone(),
            U256::from(u64::MAX),
            U256::from(u64::MAX),
        );
        let l1_fee = match self
            .sim
            .l1_fee(sized, block, gas_limit, max_fee, self.priority_fee_wei)
            .await
        {
            Some(f) => {
                self.l1.store(f);
                L1Fee::Oracle(f)
            }
            None => self.l1.latest(),
        };
        let est = profit::net_after_fees(
            outcome.profit,
            c.token_decimals,
            c.token_price_weth,
            FeeInputs {
                gas_estimate: outcome.gas_used,
                fallback_gas_units: self.gas_units_estimate,
                base_fee_wei,
                priority_fee_wei: self.priority_fee_wei,
                l1_fee,
            },
        );
        Priced {
            outcome,
            est,
            gas_limit,
            base_fee_wei,
            l1_fee,
        }
    }

    /// Pinned sends without a simulator: value the candidate from our own
    /// math, with no RPC call. Gas is [`PINNED_GAS_PER_HOP`] per hop.
    fn unsimulated(&self, c: &Candidate, base_fee_wei: Option<u128>) -> Priced {
        let gas_units = PINNED_GAS_PER_HOP * c.hops.len() as u64;
        let outcome = crate::sim::SimOutcome {
            ok: true,
            profit: c.gross_profit,
            gas_used: Some(gas_units),
            error: None,
            answered: true,
        };
        self.price_offline(c, outcome, gas_units, base_fee_wei)
    }

    /// Value a result that cost no RPC call. The gas limit is 1.5x
    /// `gas_needed`; the L1 fee is the latest recent GasPriceOracle reading
    /// (without one the estimate is incomplete, so nothing is sent).
    fn price_offline(
        &self,
        c: &Candidate,
        outcome: crate::sim::SimOutcome,
        gas_needed: u64,
        base_fee_wei: Option<u128>,
    ) -> Priced {
        let l1_fee = self.l1.recent();
        let est = profit::net_after_fees(
            outcome.profit,
            c.token_decimals,
            c.token_price_weth,
            FeeInputs {
                gas_estimate: outcome.gas_used,
                fallback_gas_units: self.gas_units_estimate,
                base_fee_wei,
                priority_fee_wei: self.priority_fee_wei,
                l1_fee,
            },
        );
        Priced {
            outcome,
            est,
            gas_limit: gas_needed + gas_needed / 2,
            base_fee_wei,
            l1_fee,
        }
    }

    /// Some paths never call the GasPriceOracle per trade: pinned sends, and
    /// revm without `eth_call`.
    fn needs_l1_refresh(&self) -> bool {
        self.local_cfg.backend == SimBackend::Revm
            || self.submitter.as_ref().is_some_and(|s| s.pinned_enabled())
    }

    /// Re-read the L1 fee once a minute, for a transaction with the longest
    /// route we trade (so a shorter one is never under-priced).
    async fn keep_l1_fee_fresh(&self, head: watch::Receiver<Head>, max_hops: usize) {
        let mut tick = tokio::time::interval(L1_FEE_REFRESH);
        loop {
            tick.tick().await;
            // Dense bytes: compressible ones would under-state the fee.
            let hop = |i: usize| IArbExecutor::Hop {
                pool: Address::from_word(alloy::primitives::keccak256([i as u8])),
                kind: 2,
                feeBps: 30,
                zeroForOne: true,
            };
            let sized = Simulator::calldata(
                Address::from_word(alloy::primitives::keccak256([0xff])),
                U256::from(u64::MAX),
                (0..max_hops).map(hop).collect(),
                U256::from(u64::MAX),
                U256::from(u64::MAX),
            );
            let Head {
                number,
                base_fee_wei,
                ..
            } = *head.borrow();
            let max_fee = base_fee_wei.unwrap_or(0) * 2 + self.priority_fee_wei;
            match self
                .sim
                .l1_fee(sized, number, 1_000_000, max_fee, self.priority_fee_wei)
                .await
            {
                Some(f) => self.l1.store(f),
                None => tracing::warn!("L1 fee refresh failed; trying again in a minute"),
            }
        }
    }

    /// Run each batch through the local simulator, best net profit first,
    /// and pass on what still needs work: in live mode trades to send, in
    /// shadow mode everything to be checked. The rest is journaled here.
    async fn rank(
        &self,
        mut batches: mpsc::Receiver<Vec<Candidate>>,
        out: mpsc::Sender<Candidate>,
        head: watch::Receiver<Head>,
    ) {
        let Some(local) = self.local.clone() else {
            return;
        };
        let mut rejects = RejectBudget::new(self.local_cfg.rejects_per_hour);
        while let Some(batch) = batches.recv().await {
            let now = *head.borrow();
            let mut ranked: Vec<(f64, Candidate)> = batch
                .into_iter()
                .map(|mut c| (self.run_local(&local, &mut c, now), c))
                .collect();
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, mut c) in ranked {
                let result = c.local.as_ref().map(|l| l.result.clone());
                let drop_as = match (self.mode, result) {
                    (Mode::Live, Some(LocalResult::Revert(why))) => {
                        Some(format!("skipped: local simulation reverted ({why})"))
                    }
                    (Mode::Live, Some(LocalResult::NotReady(why))) => {
                        Some(format!("skipped: local state not ready ({why})"))
                    }
                    (Mode::Shadow, Some(LocalResult::Revert(_)))
                        if self.local_cfg.backend == SimBackend::Hybrid && !rejects.take() =>
                    {
                        c.record.parity = Some(Parity::NotSampled);
                        None
                    }
                    _ => None,
                };
                if drop_as.is_some() || c.record.parity == Some(Parity::NotSampled) {
                    c.record.tx_status = drop_as;
                    self.finish(c);
                } else if let Err(e) = out.try_send(c) {
                    queue_full(&self.health, 1);
                    let (mpsc::error::TrySendError::Full(c) | mpsc::error::TrySendError::Closed(c)) =
                        e;
                    self.finish(c);
                }
            }
        }
    }

    /// Simulate `c` locally, fill in its record, and return its net profit
    /// in ETH for ranking (reverts and unready routes come last).
    fn run_local(&self, local: &LocalSim, c: &mut Candidate, head: Head) -> f64 {
        let data = Simulator::calldata(c.token, c.amount, c.hops.clone(), U256::ZERO, U256::ZERO);
        let pools: Vec<Pool> = c.route_pools.iter().map(|(_, p)| p.clone()).collect();
        let block = BlockInfo {
            number: c.block,
            timestamp: head.timestamp,
        };
        let l = local.simulate(data, &pools, block);
        let priced = self.price_offline(c, l.as_sim(), l.gas_needed, head.base_fee_wei);
        let r = &mut c.record;
        r.local_us = Some(l.micros);
        r.local_error = priced.outcome.error.clone();
        if priced.outcome.answered {
            r.local_ok = Some(l.passed());
        }
        let mut net = f64::NEG_INFINITY;
        if l.passed() {
            r.local_profit = Some(to_f64(l.profit, c.token_decimals));
            r.local_gas_used = Some(l.gas_used);
            r.local_net_eth = priced.est.net_eth;
            net = priced.est.net_eth.unwrap_or(f64::MIN);
        }
        c.local = Some(l);
        net
    }

    /// What the submitter needs to know that this candidate may still be sent.
    fn clearance(&self, c: &Candidate) -> Clearance {
        Clearance {
            gate: self.gate.clone(),
            epoch: c.epoch,
            pools: c.route_pools.iter().map(|(i, _)| *i).collect(),
        }
    }

    /// Why this candidate may not be used any more, if so.
    fn void(&self, c: &Candidate) -> Option<String> {
        let pools = c.route_pools.iter().map(|(i, _)| *i);
        let why = self.gate.check(c.epoch, pools).err()?;
        RunHealth::inc(&self.health.candidates_rejected_stale);
        Some(format!("skipped: market data not trusted ({why})"))
    }

    fn finish(&self, c: Candidate) {
        self.journal.log(c.record);
        RunHealth::inc(&self.health.candidates_finished);
    }

    /// Our math said profit but the contract reverted: compare each route
    /// pool with the chain at the candidate's block, and have the event loop
    /// re-read the pools that differ (all route pools if none do, since a
    /// stale V3 tick map is not visible here). Returns what differed.
    async fn drift_check(&self, c: &Candidate) -> Vec<String> {
        let mut drift = Vec::new();
        let mut stale = Vec::new();
        for (i, pool) in &c.route_pools {
            let label = format!("{}:{}", pool.dex, pool.address);
            match crate::drift::chain_core(&self.provider, pool, c.block).await {
                Ok(chain) => {
                    if let Some(d) = crate::drift::describe(crate::drift::model_core(pool), chain) {
                        drift.push(format!("{label}: {d}"));
                        stale.push(*i);
                    }
                }
                Err(e) => {
                    tracing::warn!(pool = %label, error = %format!("{e:#}"), "drift check: read failed")
                }
            }
        }
        if drift.is_empty() {
            tracing::warn!(block = c.block, route = %c.record.route, "model mismatch with no pool drift (tick map or math?); re-reading the route's pools unless just done");
            stale = c.route_pools.iter().map(|(i, _)| *i).collect();
        } else {
            tracing::warn!(block = c.block, route = %c.record.route, drift = ?drift, "model mismatch from stale pool state; re-reading");
        }
        if !drift.is_empty() {
            // Other work over these pools must not wait for the event loop.
            stale.iter().for_each(|i| self.gate.doubt_pool(*i));
        }
        let _ = self.drift_tx.try_send(Drifted {
            seen: !drift.is_empty(),
            pools: stale,
        });
        drift
    }

    /// The priority fee to bid for this candidate, and its net estimate
    /// re-priced at that fee. With `profit_share_bps = 0`, fees that were
    /// not all measured, or no profit before the tip, it is the flat tip
    /// and the estimate is unchanged.
    fn choose_tip(&self, c: &Candidate, now: &Priced, base_fee_wei: u128) -> (u128, NetEstimate) {
        let flat = self.priority_fee_wei;
        if self.profit_share_bps == 0 || !now.est.complete() {
            return (flat, now.est.clone());
        }
        let Some(net) = profit::net_before_tip_wei(&now.est, base_fee_wei) else {
            return (flat, now.est.clone());
        };
        let tip = profit::dynamic_priority_fee_wei(
            net,
            self.profit_share_bps,
            now.est.gas_units,
            flat,
            self.max_priority_fee_wei,
        );
        if tip == flat {
            return (flat, now.est.clone());
        }
        let est = profit::net_after_fees(
            now.outcome.profit,
            c.token_decimals,
            c.token_price_weth,
            FeeInputs {
                gas_estimate: now.outcome.gas_used,
                fallback_gas_units: self.gas_units_estimate,
                base_fee_wei: Some(base_fee_wei),
                priority_fee_wei: tip,
                l1_fee: now.l1_fee,
            },
        );
        (tip, est)
    }

    /// Live mode: decide whether to send a candidate that simulated fine,
    /// and send it. Returns the status (and transaction hash, if broadcast)
    /// for the opportunity log; `None` outside live mode.
    ///
    /// Sends only if the candidate is still fresh, every fee input was
    /// measured for this transaction, and the profit covers the buffered gas
    /// cost (L2 + L1 data fee, times 1 + GAS_BUFFER_PCT) plus MIN_PROFIT; the
    /// executor's on-chain guard gets the same numbers. The submitter then
    /// re-simulates the exact transaction at `latest` before broadcasting.
    async fn live_send(
        &self,
        c: &Candidate,
        now: &Priced,
        head: &watch::Receiver<Head>,
        pins: Option<Vec<crate::pins::PoolPin>>,
    ) -> Option<(String, Option<alloy::primitives::B256>)> {
        let sub = self.submitter.as_ref()?;
        let skip = |why: String| Some((why, None));
        // The newest block either stream has shown: if headers stall while
        // events keep coming, old work must not look fresh.
        let head_now = head.borrow().number.max(self.gate.newest());
        if is_stale(c.block, head_now, self.live.max_candidate_age_blocks) {
            return skip(format!(
                "skipped: stale (found at block {}, head {head_now})",
                c.block
            ));
        }
        let Some(base_fee) = now.base_fee_wei else {
            return skip("skipped: base fee unknown".into());
        };
        // Priority fee: a share of the net expected profit, between the flat
        // tip and MAX_PRIORITY_FEE_GWEI. Every check below (guard, buffer,
        // final eth_call, maxFeePerGas, daily budget) uses this same tip.
        let (tip, est) = self.choose_tip(c, now, base_fee);
        let guard = match profit::live_guard(&est, self.min_profit_eth, self.live.gas_buffer_pct)
        {
            Ok(g) => g,
            Err(LiveSkip::FeesNotMeasured(why)) => {
                return skip(format!("skipped: fees not measured ({})", why.join(",")))
            }
            Err(LiveSkip::BelowMinProfit {
                profit_eth,
                required_eth,
            }) => {
                return skip(format!(
                    "skipped: profit {profit_eth:.8} ETH < buffered gas + min profit {required_eth:.8} ETH"
                ))
            }
        };
        let data = Simulator::calldata(
            c.token,
            c.amount,
            c.hops.clone(),
            self.eth_to_token_raw(guard.min_profit_eth, c),
            self.eth_to_token_raw(guard.gas_compensation_eth, c),
        );
        let req = SendRequest {
            calldata: data,
            gas_limit: now.gas_limit,
            base_fee_wei: base_fee,
            wanted_priority_wei: tip,
            l1_fee_wei: (est.l1_fee_eth * 1e18) as u128,
        };
        // Not worth the submitter's calls if the data is doubted already; the
        // submitter looks again before signing and while it broadcasts.
        if let Some(why) = self.void(c) {
            return skip(why);
        }
        let clearance = self.clearance(c);
        let sent = match pins {
            Some(pins) => sub.send_pinned(req, pins, head_now, clearance).await,
            None => sub.send(req, clearance).await,
        };
        Some(match sent {
            Ok(SendOutcome::Mined {
                hash,
                success,
                gas_cost_wei,
            }) => {
                tracing::info!(%hash, success, gas_cost_eth = gas_cost_wei as f64 / 1e18, route = %c.record.route, "trade mined");
                let status = if success { "success" } else { "reverted" };
                return Some((status.into(), Some(hash)));
            }
            Ok(SendOutcome::ReceiptMissing { hash }) => {
                return Some(("receipt missing (counted as revert)".into(), Some(hash)));
            }
            Ok(SendOutcome::Aborted(why)) => {
                tracing::warn!(route = %c.record.route, %why, "final pre-send simulation failed; not sent");
                format!("aborted: {why}")
            }
            Ok(SendOutcome::Voided(why)) => {
                RunHealth::inc(&self.health.candidates_rejected_stale);
                tracing::warn!(route = %c.record.route, %why, "market data doubted before the broadcast; not sent");
                format!("skipped: market data not trusted ({why})")
            }
            Ok(SendOutcome::NotIncluded { hash }) => {
                return Some(("not included (pins expired; nothing paid)".into(), Some(hash)));
            }
            Ok(SendOutcome::Busy) => "skipped: busy".into(),
            Ok(SendOutcome::Refused(r)) => {
                tracing::error!(?r, "circuit breaker refused to send");
                format!("refused: {r:?}")
            }
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "send failed");
                format!("error: {e}")
            }
        })
        .map(|status| (status, None))
    }

    /// Live mode with SIM_BACKEND=revm: the local simulation passed, so send
    /// pinned to the prices it ran on. No `eth_call`; a route whose price
    /// slots aren't known yet is skipped, and they are located meanwhile.
    async fn handle_live_local(&self, mut c: Candidate, head: watch::Receiver<Head>) {
        let route: Vec<Pool> = c.route_pools.iter().map(|(_, p)| p.clone()).collect();
        let passed = c.local.clone().filter(|l| l.passed());
        let (status, hash) = match (passed, self.pins.cached(&route)) {
            (None, _) => ("skipped: no local simulation".to_string(), None),
            (Some(_), None) => {
                let (book, p, block) = (self.pins.clone(), self.provider.clone(), c.block);
                tokio::spawn(async move {
                    let _ = book.check(&p, &route, block).await;
                });
                ("skipped: price pins not ready".to_string(), None)
            }
            (Some(l), Some(pins)) => {
                c.record.pins_found = Some(pins.len() as u32);
                let base_fee = head.borrow().base_fee_wei;
                let now = self.price_offline(&c, l.as_sim(), l.gas_needed, base_fee);
                self.live_send(&c, &now, &head, Some(pins))
                    .await
                    .unwrap_or_else(|| ("skipped: not in live mode".to_string(), None))
            }
        };
        c.record.tx_status = Some(status);
        c.record.tx_hash = hash.map(|h| h.to_string());
        c.record.sim_done_ms = c.first_event_ms.map(|t| now_ms() - t);
        self.finish(c);
    }

    async fn handle(&self, mut c: Candidate, mut head: watch::Receiver<Head>) {
        if let Some(why) = self.void(&c) {
            c.record.tx_status = Some(why);
            return self.finish(c);
        }
        if self.mode == Mode::Live && self.local.is_some() {
            return self.handle_live_local(c, head).await;
        }
        if self.mode == Mode::Live && self.submitter.as_ref().is_some_and(|s| s.pinned_enabled()) {
            let route: Vec<Pool> = c.route_pools.iter().map(|(_, p)| p.clone()).collect();
            match self.pins.cached(&route) {
                Some(pins) => {
                    c.record.pins_found = Some(pins.len() as u32);
                    let now = self.unsimulated(&c, head.borrow().base_fee_wei);
                    if let Some((status, hash)) = self.live_send(&c, &now, &head, Some(pins)).await
                    {
                        c.record.tx_status = Some(status);
                        c.record.tx_hash = hash.map(|h| h.to_string());
                    }
                    c.record.sim_done_ms = c.first_event_ms.map(|t| now_ms() - t);
                    self.journal.log(c.record);
                    RunHealth::inc(&self.health.candidates_finished);
                    return;
                }
                None => {
                    // Locate this route's price slots in the background; until
                    // then this route takes the normal (simulated) path.
                    let (book, p, block) = (self.pins.clone(), self.provider.clone(), c.block);
                    tokio::spawn(async move {
                        let _ = book.check(&p, &route, block).await;
                    });
                }
            }
        }
        let base_fee = head.borrow().base_fee_wei;
        let local = c.local.clone();
        let now = match &local {
            // revm alone: its answer stands in for the eth_call.
            Some(l) if self.local_cfg.backend == SimBackend::Revm && l.as_sim().answered => {
                self.price_offline(&c, l.as_sim(), l.gas_needed, base_fee)
            }
            _ => self.price_at(&c, c.block, base_fee).await,
        };
        let out = &now.outcome;
        if let (Some(l), SimBackend::Hybrid) = (&local, self.local_cfg.backend) {
            c.record.parity = Some(if !l.as_sim().answered {
                Parity::StateNotReady
            } else if !out.answered {
                Parity::NoNetworkAnswer
            } else {
                Parity::of(l.passed().then_some(l.profit), out.ok.then_some(out.profit))
            });
        }
        let disagrees = c.record.parity.is_some_and(Parity::disagrees);
        c.record.sim_done_ms = c.first_event_ms.map(|t| now_ms() - t);
        c.record.sim_ok = Some(out.ok);
        c.record.sim_error = out.error.clone();
        c.record.l1_fee_eth = Some(now.est.l1_fee_eth);
        if disagrees {
            tracing::warn!(block = c.block, route = %c.record.route, parity = ?c.record.parity, "revm and eth_call disagree");
        }
        if disagrees || (!out.ok && c.record.predicted_net_eth.unwrap_or(0.0) > 0.0) {
            c.record.state_drift = Some(self.drift_check(&c).await);
        }
        if out.ok {
            c.record.sim_profit = Some(to_f64(out.profit, c.token_decimals));
            c.record.sim_gas_used = out.gas_used;
            c.record.sim_gas_cost_eth = now.est.gas_cost_eth;
            c.record.sim_net_eth = now.est.net_eth;
            c.record.sim_fee_issues = now.est.issues.clone();
        }

        match self.mode {
            Mode::Shadow => {
                // State pins: would a validity transaction pinned to the
                // pool words our math used have been eligible at this block?
                let route: Vec<Pool> = c.route_pools.iter().map(|(_, p)| p.clone()).collect();
                let pins = self.pins.check(&self.provider, &route, c.block).await;
                c.record.pins_found = Some(pins.found);
                c.record.pins_match = Some(pins.all_match);
                // Would the same transaction still pay one block later, after
                // its own fees? A revert or a loss means it was gone (or was
                // never worth sending) by the time it could have landed.
                if out.ok {
                    let target = c.block + 1;
                    let reached = tokio::time::timeout(
                        Duration::from_secs(10),
                        head.wait_for(|h| h.number >= target),
                    )
                    .await
                    .ok()
                    .and_then(|r| r.ok().map(|h| h.base_fee_wei));
                    if let Some(next_base_fee) = reached {
                        let next = self.price_at(&c, target, next_base_fee).await;
                        let r = &mut c.record;
                        r.next_block = Some(target);
                        r.next_sim_ok = Some(next.outcome.ok);
                        // Legacy gross-only flag, kept for older tooling.
                        r.still_open_next_block =
                            Some(next.outcome.ok && next.outcome.profit > U256::ZERO);
                        r.next_l1_fee_eth = Some(next.est.l1_fee_eth);
                        if pins.all_match {
                            r.pins_hold_next_block =
                                crate::pins::all_hold(&self.provider, &pins.pins, target).await;
                        }
                        if next.outcome.ok {
                            r.next_sim_profit = Some(to_f64(next.outcome.profit, c.token_decimals));
                            r.next_sim_gas_used = next.outcome.gas_used;
                            r.next_gas_cost_eth = next.est.gas_cost_eth;
                            r.next_net_eth = next.est.net_eth;
                            r.next_fee_issues = next.est.issues;
                        } else {
                            r.next_sim_error = next.outcome.error;
                        }
                    }
                }
            }
            Mode::Live => {
                if out.ok {
                    if let Some((status, hash)) = self.live_send(&c, &now, &head, None).await {
                        c.record.tx_status = Some(status);
                        c.record.tx_hash = hash.map(|h| h.to_string());
                    }
                }
            }
        }
        self.journal.log(c.record);
        RunHealth::inc(&self.health.candidates_finished);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Transport;
    use arb_core::guard::BreakerConfig;
    use std::path::{Path, PathBuf};

    #[test]
    fn raw_from_human_scales_by_decimals_and_rejects_bad_input() {
        assert_eq!(raw_from_human(1.5, 6), U256::from(1_500_000u64));
        assert_eq!(
            raw_from_human(2.0, 18),
            U256::from(2u64) * U256::from(10u64).pow(U256::from(18u8))
        );
        assert_eq!(raw_from_human(0.0, 18), U256::ZERO);
        assert_eq!(raw_from_human(-1.0, 18), U256::ZERO);
        assert_eq!(raw_from_human(f64::NAN, 18), U256::ZERO);
        // Above u64 (150k USDC at 18 decimals would not fit) stays exact enough.
        let big = raw_from_human(150_000.0, 18);
        assert!(big > U256::from(u64::MAX));
    }

    fn cfg() -> BaseConfig {
        BaseConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml"))
            .unwrap()
    }

    pub(super) fn settings(max_priority_fee_wei: u128) -> Settings {
        Settings {
            transport: Transport::Ws(String::new()),
            mode: Mode::Shadow,
            executor_artifact: PathBuf::new(),
            executor_address: None,
            private_key: None,
            breaker: BreakerConfig {
                max_priority_fee_wei,
                ..Default::default()
            },
            breaker_state_file: PathBuf::new(),
            live: Default::default(),
            sequencer_url: String::new(),
            local_sim: Default::default(),
            integrity: Default::default(),
        }
    }

    #[test]
    fn priority_fee_is_capped_like_the_live_breaker_caps_it() {
        let mut c = cfg();
        c.priority_fee_gwei = 0.001;
        assert_eq!(priority_fee_wei(&c, &settings(1_000_000_000)), 1_000_000);
        c.priority_fee_gwei = 5.0;
        assert_eq!(
            priority_fee_wei(&c, &settings(1_000_000_000)),
            1_000_000_000
        );
        c.priority_fee_gwei = -1.0;
        assert_eq!(priority_fee_wei(&c, &settings(1_000_000_000)), 0);
    }

    #[test]
    fn l1_fee_fallback_says_whether_it_was_ever_measured() {
        let cell = L1FeeCell::new(0.00002);
        assert_eq!(cell.latest(), L1Fee::Configured(20_000_000_000_000));
        cell.store(7);
        assert_eq!(cell.latest(), L1Fee::LastMeasured(7));
        cell.store(u128::MAX);
        assert_eq!(cell.latest(), L1Fee::LastMeasured(u64::MAX as u128));
    }

    #[test]
    fn an_old_l1_fee_no_longer_counts_as_measured() {
        let cell = L1FeeCell::new(0.0);
        assert_eq!(cell.recent(), L1Fee::Configured(0));
        cell.store(7);
        assert_eq!(cell.recent(), L1Fee::Oracle(7));
        let old = Instant::now() - L1_FEE_MAX_AGE - Duration::from_secs(1);
        *cell.measured_at.lock().unwrap() = Some(old);
        assert_eq!(cell.recent(), L1Fee::LastMeasured(7));
    }

    #[test]
    fn reject_budget_limits_checks_per_hour() {
        let mut b = RejectBudget::new(2);
        assert!(b.take() && b.take() && !b.take());
        b.since = Instant::now() - Duration::from_secs(3601);
        assert!(b.take());
        assert!(!RejectBudget::new(0).take());
    }
}

/// The whole session against a local chain, with faults in between.
#[cfg(test)]
#[path = "chain_tests.rs"]
mod chain_tests;

#[cfg(test)]
mod lag_tests {
    use super::*;

    #[test]
    fn head_msg_reads_timestamp_ms_and_base_fee() {
        let (one, two) = (B256::repeat_byte(1), B256::repeat_byte(2));
        let hashes = format!(r#""hash":"{one}","parentHash":"{two}""#);
        let h: HeadMsg = serde_json::from_str(
            &r#"{"number":"0x44b1e16",HASHES,"timestamp":"0x6942f0a0","timestampMs":"0x19b2f6a3c48","baseFeePerGas":"0x5f5e10","logsBloom":"0x00"}"#.replace("HASHES", &hashes),
        )
        .unwrap();
        assert_eq!(h.number, 0x44b1e16);
        assert_eq!(h.timestamp, 0x6942f0a0);
        assert_eq!(h.timestamp_ms, Some(0x19b2f6a3c48));
        assert_eq!(h.base_fee_per_gas, Some(0x5f5e10));
        // Older headers: no timestampMs, no base fee.
        assert_eq!((h.hash, h.parent_hash), (one, two));
        let h: HeadMsg =
            serde_json::from_str(&format!(r#"{{"number":"0x1",{hashes},"timestamp":"0x2"}}"#))
                .unwrap();
        assert_eq!((h.timestamp_ms, h.base_fee_per_gas), (None, None));
    }

    /// A V3 pool (tick 0, liquidity 1000) in a one-pool mirror.
    fn v3_mirror() -> (Mirror, Pool) {
        let a = Address::with_last_byte(5);
        let mut p = Pool::new_cp(
            "v3",
            a,
            PoolKind::UniV3,
            Address::with_last_byte(1),
            Address::with_last_byte(2),
            500,
        );
        p.v3 = Some(arb_core::v3::V3State {
            sqrt_price_x96: U256::from(1u8) << 96usize,
            tick: 0,
            liquidity: 1000,
            tick_spacing: 10,
            ticks: BTreeMap::new(),
            window_lo: -12_800,
            window_hi: 12_800,
        });
        (Mirror::new(vec![p.clone()]), p)
    }

    /// A Mint of `amount` over [-100, 100) in `block`.
    fn mint(block: u64, amount: u64) -> Log {
        use alloy::primitives::{Bytes, LogData, B256, I256};
        use alloy::sol_types::{SolEvent, SolValue};
        let t = |x: i32| B256::from(I256::try_from(x).unwrap().to_be_bytes::<32>());
        let data = [
            Address::ZERO.abi_encode(),
            U256::from(amount).abi_encode(),
            U256::from(1u64).abi_encode(),
            U256::from(1u64).abi_encode(),
        ]
        .concat();
        Log {
            inner: alloy::primitives::Log {
                address: Address::with_last_byte(5),
                data: LogData::new_unchecked(
                    vec![
                        crate::bindings::IUniswapV3Pool::Mint::SIGNATURE_HASH,
                        B256::ZERO,
                        t(-100),
                        t(100),
                    ],
                    Bytes::from(data),
                ),
            },
            block_number: Some(block),
            ..Default::default()
        }
    }

    fn liquidity(m: &Mirror) -> u128 {
        m.pools[0].v3.as_ref().unwrap().liquidity
    }

    /// Feed a log through the loop's path: admit, then apply.
    fn feed(rs: &mut Resyncs, m: &mut Mirror, log: &Log) -> bool {
        let admitted = rs.admit(m.index_of(log.address()).unwrap(), log);
        if admitted == Admit::Apply {
            m.apply(log);
        }
        admitted == Admit::Apply
    }

    #[test]
    fn reload_race_never_double_counts_or_loses_events() {
        let (mut m, chain_at_10) = v3_mirror();
        let mut rs = Resyncs::new(1, 10);
        // A log at or before the snapshot block is already in the state.
        assert!(!feed(&mut rs, &mut m, &mint(10, 50)));
        assert_eq!(liquidity(&m), 1000);

        // A re-read starts at block 11; while it runs, mints arrive in
        // blocks 11 (contained in the re-read) and 12 (newer than it).
        rs.resyncing.insert(0);
        assert!(feed(&mut rs, &mut m, &mint(11, 50)));
        assert!(feed(&mut rs, &mut m, &mint(12, 7)));
        assert_eq!(liquidity(&m), 1057);

        // The chain after block 11 has the first mint only.
        let mut at_11 = chain_at_10;
        at_11.v3.as_mut().unwrap().liquidity = 1050;
        let (replayed, again) = rs.land(&mut m, 0, at_11, 11);
        // Block 12's mint is replayed on top; block 11's is not counted twice.
        assert_eq!((replayed, again), (1, false));
        assert_eq!(liquidity(&m), 1057);
        assert!(!rs.resyncing.contains(&0));
        assert!(rs.pending.is_empty());

        // A late log for block 11 is skipped; block 13 is applied normally.
        assert!(!feed(&mut rs, &mut m, &mint(11, 50)));
        assert!(feed(&mut rs, &mut m, &mint(13, 3)));
        assert_eq!(liquidity(&m), 1060);
    }

    /// End-to-end against a local Anvil (not run in CI):
    /// `anvil --chain-id 8453 &` then `cargo test -p arb-base -- --ignored anvil_`
    /// (`ANVIL_WS` overrides ws://127.0.0.1:8545). Real Mint logs from the
    /// node are replayed through the re-read bookkeeping while a real
    /// re-read at a pinned block is in flight, and the drift check reads the
    /// node at exact blocks.
    #[tokio::test]
    #[ignore = "needs a local anvil"]
    async fn anvil_reload_replay_and_drift() {
        use crate::drift::{chain_core, describe, model_core};
        use alloy::network::TransactionBuilder;
        use alloy::providers::ProviderBuilder;
        use alloy::rpc::types::TransactionRequest;
        use alloy::sol;
        sol! {
            #[sol(rpc)]
            interface IMovingPool {
                function mint(uint128 amount) external;
                function move(uint160 s, int24 tk) external;
            }
        }
        let url = std::env::var("ANVIL_WS").unwrap_or_else(|_| "ws://127.0.0.1:8545".into());
        let p = ProviderBuilder::new().connect(&url).await.unwrap().erased();
        let from = p.get_accounts().await.unwrap()[0];
        // Pool snapshots read tick bitmaps through Multicall3.
        let mc = include_str!("../tests/fixtures/Multicall3.bin-runtime").trim();
        let _: serde_json::Value = p
            .raw_request(
                "anvil_setCode".into(),
                (
                    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11"),
                    format!("0x{mc}"),
                ),
            )
            .await
            .unwrap();
        let code =
            alloy::hex::decode(include_str!("../tests/fixtures/MovingPool.bin").trim()).unwrap();
        let deploy = TransactionRequest::default()
            .with_from(from)
            .with_deploy_code(code);
        let addr = p
            .send_transaction(deploy)
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap()
            .contract_address
            .unwrap();
        let pool_c = IMovingPool::new(addr, &p);
        let send = |call: alloy::rpc::types::TransactionRequest| {
            let p = p.clone();
            async move {
                p.send_transaction(call.with_from(from))
                    .await
                    .unwrap()
                    .get_receipt()
                    .await
                    .unwrap()
                    .block_number
                    .unwrap()
            }
        };

        // Bot's snapshot at block s.
        let s = p.get_block_number().await.unwrap();
        let mut pool = Pool::new_cp("uniswap_v3", addr, PoolKind::UniV3, addr, addr, 500);
        discovery::snapshot_pool(&p, &mut pool, s, 1).await.unwrap();
        assert_eq!(pool.v3.as_ref().unwrap().liquidity, 1000);
        let mut m = Mirror::new(vec![pool.clone()]);
        let mut rs = Resyncs::new(1, s);

        // Mints in blocks b1 and b2.
        let b1 = send(pool_c.mint(50).into_transaction_request()).await;
        let b2 = send(pool_c.mint(7).into_transaction_request()).await;
        let logs = p
            .get_logs(&m.filter().from_block(s + 1).to_block(b2))
            .await
            .unwrap();
        assert_eq!(logs.len(), 2);

        // A re-read pinned to b1 is in flight while both logs arrive.
        rs.resyncing.insert(0);
        for log in &logs {
            assert!(feed(&mut rs, &mut m, log));
        }
        let mut reread = pool.clone();
        discovery::snapshot_pool(&p, &mut reread, b1, 1)
            .await
            .unwrap();
        assert_eq!(reread.v3.as_ref().unwrap().liquidity, 1050);
        let (replayed, again) = rs.land(&mut m, 0, reread, b1);
        assert_eq!((replayed, again), (1, false));
        // The mirror matches the chain at b2: nothing lost, nothing doubled.
        let chain = chain_core(&p, &m.pools[0], b2).await.unwrap();
        assert_eq!(describe(model_core(&m.pools[0]), chain), None);
        // A late duplicate of block b1's log is already in the re-read: skipped.
        assert!(!feed(&mut rs, &mut m, &logs[0]));
        assert_eq!(liquidity(&m), 1057);

        // Drift: the price moves with no event the bot sees.
        let b3 = send(
            pool_c
                .r#move(
                    alloy::primitives::aliases::U160::from(79267784519130042428790663799u128),
                    alloy::primitives::aliases::I24::try_from(10).unwrap(),
                )
                .into_transaction_request(),
        )
        .await;
        let at_b2 = chain_core(&p, &m.pools[0], b2).await.unwrap();
        assert_eq!(describe(model_core(&m.pools[0]), at_b2), None);
        let at_b3 = chain_core(&p, &m.pools[0], b3).await.unwrap();
        let d = describe(model_core(&m.pools[0]), at_b3).unwrap();
        assert_eq!(d, "price -9.99 bps, tick 0 vs 10");
    }

    /// Mines `n` blocks on Anvil, one `newHeads` message each.
    async fn anvil_mine(p: &DynProvider, n: u64) {
        let _: serde_json::Value = p
            .raw_request("anvil_mine".into(), (format!("0x{n:x}"),))
            .await
            .unwrap();
    }

    /// The startup overflow behind `skipped=108`, reproduced on Anvil
    /// (`cargo test -p arb-base -- --ignored anvil_ --test-threads=1`): while the bot is busy
    /// (its ~25 s startup snapshot), messages pile up in the subscription
    /// buffer. With alloy's default of 16, the oldest are dropped; `recv`
    /// reports that as `Lagged`, and with `SUB_BUFFER` they all arrive.
    #[tokio::test]
    #[ignore = "needs a local anvil"]
    async fn anvil_subscription_buffer_overflow() {
        let url = std::env::var("ANVIL_WS").unwrap_or_else(|_| "ws://127.0.0.1:8545".into());
        let t = crate::config::Transport::Ws(url);
        let small = discovery::RpcLimits {
            sub_buffer: 16,
            ..Default::default()
        };
        let p = discovery::connect_with(&t, small, RequestCounter::Off)
            .await
            .unwrap();
        let mut heads = p.subscribe::<_, HeadMsg>(("newHeads",)).await.unwrap();
        let start = p.get_block_number().await.unwrap();
        // Busy for 60 blocks before reading (like the startup snapshot).
        anvil_mine(&p, 60).await;
        // The last headers may still be on their way, so the loss can be
        // reported in parts; it must account for every header we don't get.
        let mut lost = 0;
        let next = loop {
            match heads.recv().await {
                Err(RecvError::Lagged(n)) => lost += n,
                other => break other.unwrap(),
            }
        };
        assert!(lost > 0, "expected an overflow, got block {}", next.number);
        // What the old code saw next: a jump it blamed on the provider.
        let mut chain = ChainTracker::default();
        chain.seed(start, B256::ZERO);
        assert_eq!(
            chain.on_header(next.number, next.hash, next.parent_hash),
            HeaderCheck::Gap {
                from: start + 1,
                to: start + lost
            }
        );

        let p = discovery::connect_with(&t, discovery::RpcLimits::default(), RequestCounter::Off)
            .await
            .unwrap();
        let mut heads = p.subscribe::<_, HeadMsg>(("newHeads",)).await.unwrap();
        let start = p.get_block_number().await.unwrap();
        anvil_mine(&p, 60).await;
        for k in 1..=60 {
            assert_eq!(heads.recv().await.unwrap().number, start + k);
        }
    }

    /// A pool re-read that keeps failing is handed back (so the pool can be
    /// re-pinned) instead of leaving the pool unpriced forever.
    #[tokio::test]
    #[ignore = "needs a local anvil"]
    async fn anvil_failed_resync_is_reported_back() {
        let url = std::env::var("ANVIL_WS").unwrap_or_else(|_| "ws://127.0.0.1:8545".into());
        let p = discovery::connect_with(
            &crate::config::Transport::Ws(url),
            discovery::RpcLimits::default(),
            RequestCounter::Off,
        )
        .await
        .unwrap();
        let a = Address::repeat_byte(0x11);
        let pool = Pool::new_cp("uniswap_v3", a, PoolKind::UniV3, a, a, 500);
        let health = Arc::new(RunHealth::default());
        let (tx, mut rx) = mpsc::channel(4);
        let mut resyncing = HashSet::new();
        // A block far in the future: every try fails.
        spawn_resync(&p, &pool, 0, u64::MAX / 2, 1, &mut resyncing, &tx, &health);
        assert!(resyncing.contains(&0));
        let (i, fresh, _) = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((i, fresh.is_none()), (0, true));
        assert_eq!(
            health.resync_failures.load(Ordering::Relaxed),
            RESYNC_ATTEMPTS as u64
        );
    }

    /// A mint at an exact place on the chain.
    fn mint_at(block: u64, index: u64, hash: u8, amount: u64) -> Log {
        Log {
            log_index: Some(index),
            block_hash: Some(B256::repeat_byte(hash)),
            ..mint(block, amount)
        }
    }

    #[test]
    fn repeated_and_out_of_order_events_are_not_applied() {
        let (mut m, _) = v3_mirror();
        let (mut rs, mut events) = (Resyncs::new(1, 10), EventLog::default());
        let mut send = |log: &Log| super::feed(&mut m, &mut rs, &mut events, log);
        let applied = Fed::Applied(Applied::Updated(0));
        assert_eq!(send(&mint_at(11, 3, 1, 50)), applied);
        assert_eq!(send(&mint_at(11, 3, 1, 50)), Fed::Skipped, "a repeat");
        assert_eq!(send(&mint_at(12, 0, 2, 7)), applied);
        assert_eq!(send(&mint_at(11, 9, 1, 1)), Fed::OutOfOrder(0));
        assert_eq!(send(&mint_at(10, 0, 9, 1)), Fed::Skipped, "in the snapshot");
        assert_eq!(liquidity(&m), 1057);
    }

    fn rereader(health: &Arc<RunHealth>) -> (Rereader, mpsc::Receiver<(usize, Option<Pool>, u64)>) {
        let (tx, rx) = mpsc::channel(4);
        let r = Rereader {
            // Nothing listens there: reads fail, which these tests ignore.
            provider: discovery::connect_http("http://127.0.0.1:9", RequestCounter::Off).unwrap(),
            window_words: 1,
            tx,
            health: health.clone(),
            gate: Arc::new(StateGate::new(health.clone())),
        };
        (r, rx)
    }

    #[tokio::test]
    async fn a_reorg_wipes_the_pool_and_only_the_new_chains_events_are_replayed() {
        let health = Arc::new(RunHealth::default());
        let (r, _rx) = rereader(&health);
        let (mut m, chain_at_10) = v3_mirror();
        let (mut rs, mut events) = (Resyncs::new(1, 10), EventLog::default());
        let mut chain = ChainTracker::default();
        chain.seed(10, B256::repeat_byte(10));
        chain.on_header(11, B256::repeat_byte(11), B256::repeat_byte(10));
        super::feed(&mut m, &mut rs, &mut events, &mint_at(11, 0, 11, 50));

        // Block 11 is replaced by one with a smaller mint.
        let check = chain.on_header(11, B256::repeat_byte(0xaa), B256::repeat_byte(10));
        assert_eq!(check, HeaderCheck::Reorg { from: 11 });
        let changed = events.drop_orphans(&chain, 11);
        rs.after_reorg(&r, &mut m, &events, 11, changed, 11);
        assert!(!m.pools[0].is_live(), "the old copy must not be priced");
        assert!(rs.blocked.contains(&0));
        assert!(r.gate.check(r.gate.epoch(), [0]).is_err());

        // The new block's event waits for the re-read, then is replayed.
        let new = mint_at(11, 0, 0xaa, 5);
        assert_eq!(super::feed(&mut m, &mut rs, &mut events, &new), Fed::Kept);
        let (replayed, again) = rs.land(&mut m, 0, chain_at_10, 10);
        assert_eq!((replayed, again), (1, false));
        rs.publish(0, &r.gate);
        assert_eq!(liquidity(&m), 1005);
        assert!(rs.blocked.is_empty() && r.gate.check(r.gate.epoch(), [0]).is_ok());
    }

    #[tokio::test]
    async fn doubt_during_a_reread_discards_its_result() {
        let health = Arc::new(RunHealth::default());
        let (r, _rx) = rereader(&health);
        let (mut m, chain) = v3_mirror();
        let mut rs = Resyncs::new(1, 10);
        rs.reread(&r, &mut m, 0, Distrust::MissedEvents, 11);
        rs.reread(&r, &mut m, 0, Distrust::Reorg, 12);
        let (_, again) = rs.land(&mut m, 0, chain, 11);
        assert!(again && !m.pools[0].is_live());
        assert_eq!(health.pools_invalidated.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_fee_read_before_the_change_does_not_clear_the_doubt() {
        let a = Address::with_last_byte(5);
        let pool = Pool::new_cp("aerodrome", a, PoolKind::AerodromeVolatile, a, a, 30);
        let mut m = Mirror::new(vec![pool]);
        let gate = StateGate::new(Default::default());
        let mut rs = Resyncs::new(1, 10);
        rs.fee_unknown.insert(0, 20);
        rs.publish(0, &gate);
        assert!(rs.fees_landed(&mut m, &[(0, 30)], 19, &gate).is_empty());
        assert!(rs.blocked.contains(&0));
        assert_eq!(rs.fees_landed(&mut m, &[(0, 55)], 20, &gate), vec![0]);
        assert_eq!(m.pools[0].fee, 55);
        assert!(rs.blocked.is_empty());
        // A pool re-read keeps the newer fee.
        rs.resyncing.insert(0);
        let old = Pool::new_cp("aerodrome", a, PoolKind::AerodromeVolatile, a, a, 30);
        rs.land(&mut m, 0, old, 21);
        assert_eq!(m.pools[0].fee, 55);
    }

    #[test]
    fn reorg_removal_is_admitted_and_triggers_another_reread() {
        let (mut m, chain) = v3_mirror();
        let mut rs = Resyncs::new(1, 10);
        rs.resyncing.insert(0);
        let mut removed = mint(9, 50);
        removed.removed = true;
        assert_eq!(rs.admit(0, &removed), Admit::Apply);
        let (replayed, again) = rs.land(&mut m, 0, chain, 11);
        assert_eq!((replayed, again), (1, true));
    }

    #[test]
    fn replay_keeps_only_events_after_the_reread_block() {
        let log = |n: u64, removed: bool| Log {
            block_number: Some(n),
            removed,
            ..Default::default()
        };
        let kept: Vec<(u64, bool)> = replay_after(
            vec![
                log(9, false),
                log(10, false),
                log(11, false),
                log(10, true),
                log(12, false),
            ],
            10,
        )
        .map(|l| (l.block_number.unwrap(), l.removed))
        .collect();
        // Up to block 10 is in the re-read state; a re-org removal always counts.
        assert_eq!(kept, vec![(11, false), (10, true), (12, false)]);
    }

    #[test]
    fn refusals_are_recognised_but_block_numbers_are_not() {
        assert!(is_refusal("HTTP error 403 with body: Forbidden"));
        assert!(is_refusal(
            "WebSocket protocol error: HTTP error: 429 Too Many Requests"
        ));
        assert!(is_refusal(
            "subscribing to logs: daily limit reached for this API key"
        ));
        assert!(is_refusal("Quota exceeded"));
        assert!(!is_refusal("log stream closed"));
        assert!(!is_refusal("block 72403129 not found"));
        assert!(!is_refusal("connection reset by peer"));
    }

    #[test]
    fn pauses_grow_and_restart_after_a_healthy_session() {
        let s = Duration::from_secs;
        let short = s(2);
        // Ordinary drops: 1, 2, 4 ... capped at 60 s.
        assert_eq!(next_pause(Duration::ZERO, false, short), s(1));
        assert_eq!(next_pause(s(1), false, short), s(2));
        assert_eq!(next_pause(s(40), false, short), s(60));
        // Refusals: 60 s, doubling to 15 min.
        assert_eq!(next_pause(Duration::ZERO, true, short), s(60));
        assert_eq!(next_pause(s(2), true, short), s(60));
        assert_eq!(next_pause(s(60), true, short), s(120));
        assert_eq!(next_pause(s(600), true, short), s(900));
        assert_eq!(next_pause(s(900), true, short), s(900));
        // After a session that ran 5+ minutes, start small again.
        assert_eq!(next_pause(s(60), false, s(400)), s(1));
        assert_eq!(next_pause(s(900), true, s(400)), s(60));
    }

    #[test]
    fn stale_candidates_are_skipped() {
        assert!(!is_stale(100, 100, 2));
        assert!(!is_stale(100, 102, 2));
        assert!(is_stale(100, 103, 2));
        assert!(is_stale(100, 101, 0));
        assert!(!is_stale(100, 99, 0)); // head behind: not stale
    }

    #[test]
    fn prefilter() {
        assert!(!passes_prefilter(0.0, 0.0));
        assert!(!passes_prefilter(-0.000001, 0.00001));
        assert!(!passes_prefilter(0.000009, 0.00001));
        assert!(passes_prefilter(0.00001, 0.00001));
        assert!(passes_prefilter(0.000001, 0.0));
        // Negative threshold: near misses are simulated on purpose.
        assert!(passes_prefilter(-0.00005, -0.0001));
        assert!(!passes_prefilter(-0.0002, -0.0001));
        assert!(!passes_prefilter(f64::NAN, -1.0));
    }

    #[test]
    fn full_ms_accepts_full_or_part_and_rejects_mismatch() {
        assert_eq!(full_timestamp_ms(1_000, Some(1_000_400)), Some(1_000_400));
        assert_eq!(full_timestamp_ms(1_000, Some(600)), Some(1_000_600));
        assert_eq!(full_timestamp_ms(1_000, Some(2_000_000)), None);
        assert_eq!(full_timestamp_ms(1_000, None), None);
    }

    #[test]
    fn lag_is_measured_from_ms_timestamp() {
        let mut t = LagTracker::default();
        t.on_header(10, 1_000, Some(1_000_800));
        let recs = t.take_before(11);
        let r = &recs[0];
        assert_eq!(r.block_timestamp_ms, Some(1_000_800));
        // header_at is "now", far after the 1970 timestamp; the ms part counts.
        let with_ms = r.header_lag_ms.unwrap();
        let mut t = LagTracker::default();
        t.on_header(10, 1_000, None);
        let without = t.take_before(11)[0].header_lag_ms.unwrap();
        assert!((without - with_ms - 800.0).abs() < 50.0);
    }

    #[test]
    fn late_events_never_journal_a_block_twice() {
        let mut t = LagTracker::default();
        t.on_header(5, 1, None);
        t.on_header(6, 1, None);
        let first = t.take_before(6);
        assert_eq!(first.iter().map(|r| r.block).collect::<Vec<_>>(), vec![5]);
        // A late log and a re-sent header for block 5 arrive after it was written.
        t.on_log(5, Duration::from_micros(3), &Applied::Updated(0));
        t.on_header(5, 1, None);
        assert_eq!(t.late_events, 2);
        let rest = t.take_before(u64::MAX);
        assert_eq!(rest.iter().map(|r| r.block).collect::<Vec<_>>(), vec![6]);
    }
}
