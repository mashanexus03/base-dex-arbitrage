//! Run health: counters for everything that can make the shadow data
//! incomplete, written as `health-YYYY-MM-DD.jsonl` heartbeats.
//!
//! Each process writes a `start` record, a `heartbeat` every
//! [`HEARTBEAT_SECS`] and a `stop` record after its journals are flushed.
//! Counters are cumulative for the run (`run_id`), so the last record of a
//! run carries its totals. A run with no `stop` record ended uncleanly
//! (crash, `kill -9`, power loss, OOM); the report flags it.
//!
//! Heartbeats are written directly (not through a droppable queue), since
//! they are what tells the operator whether other records were lost.

use crate::journal::{daily_path, open_append, JournalHealth, JournalStats};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

pub const HEARTBEAT_SECS: u64 = 60;
pub const HEALTH_PREFIX: &str = "health";

/// One line in `health-*.jsonl`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthRecord {
    pub ts: String,
    /// Unique per process start.
    pub run_id: String,
    /// "start", "heartbeat" or "stop".
    pub event: String,
    pub version: String,
    /// "shadow" or "live".
    pub mode: String,
    pub uptime_s: u64,
    /// Latest block header received.
    pub head_block: Option<u64>,
    /// Connection sessions started (1 + reconnects).
    pub sessions: u64,
    /// Sessions that ended in an error (each is followed by a reconnect).
    pub session_errors: u64,
    /// Candidates handed to simulation.
    pub candidates_queued: u64,
    /// Candidates whose simulation finished and was journaled.
    pub candidates_finished: u64,
    /// Candidates not simulated because the simulation queue was full.
    pub candidates_dropped_queue_full: u64,
    /// Candidates skipped by the local pre-filter (predicted net below
    /// `min_predicted_net_eth`). Intended, not data loss.
    #[serde(default)]
    pub candidates_prefiltered: u64,
    /// Blocks whose header never arrived over the subscription (the stream
    /// jumped from block n to n+k, with no overflow of our own buffer at
    /// that point). Points at the RPC provider.
    #[serde(default)]
    pub headers_skipped: u64,
    /// Candidates still being simulated when the process stopped (only in "stop").
    pub candidates_unfinished: u64,
    /// V3/re-org pool re-reads that failed (that pool's state may be stale until the next one).
    pub resync_failures: u64,
    /// Pools re-read because a drift check found (or suspected) that the
    /// bot's copy was out of date. Points at missed or late events.
    #[serde(default)]
    pub drift_resyncs: u64,
    /// Sessions that ended because the provider refused us (HTTP 401/402/403/429,
    /// quota or rate limit). The worker pauses longer after these.
    #[serde(default)]
    pub provider_refusals: u64,
    /// Events re-applied after a pool re-read finished (they arrived while it ran).
    #[serde(default)]
    pub resync_replayed_events: u64,
    /// Pool events our own subscription buffer overflowed and dropped
    /// (we fell behind the stream). Each one forces a fresh session, so the
    /// pool copy is re-read from scratch instead of trading on stale state.
    #[serde(default)]
    pub stream_events_dropped: u64,
    /// Block headers our own subscription buffer dropped. Unlike
    /// `headers_skipped`, these are on our side, not the provider's.
    #[serde(default)]
    pub stream_headers_dropped: u64,
    /// Failed background loads of the local simulator's state (it keeps
    /// using the previous load for a few minutes, then stops answering).
    #[serde(default)]
    pub local_state_failures: u64,
    /// Aerodrome pools whose fee on chain no longer equals the one our math uses.
    #[serde(default)]
    pub aero_fee_changes: u64,
    /// RPC requests sent to the primary provider (retries included;
    /// subscription messages are not requests).
    #[serde(default)]
    pub rpc_requests: u64,
    /// RPC requests sent to the second provider.
    #[serde(default)]
    pub second_rpc_requests: u64,
    /// How many of those were repeats of a refused request, per provider.
    #[serde(default)]
    pub rpc_retries: u64,
    /// See `rpc_retries`.
    #[serde(default)]
    pub second_rpc_retries: u64,
    /// WebSocket messages those requests went out in.
    #[serde(default)]
    pub rpc_messages: u64,
    /// HTTP requests those requests went out in.
    #[serde(default)]
    pub second_rpc_messages: u64,
    /// Messages with several requests in one (JSON-RPC batches), both
    /// providers. The bot packs reads into Multicall3 calls instead.
    #[serde(default)]
    pub rpc_batches: u64,
    /// `rpc_requests` and `second_rpc_requests` by method, to value them in a
    /// provider's own units.
    #[serde(default)]
    pub rpc_methods: BTreeMap<String, u64>,
    /// See `rpc_methods`.
    #[serde(default)]
    pub second_rpc_methods: BTreeMap<String, u64>,
    /// Block header messages received over the subscription.
    #[serde(default)]
    pub headers_received: u64,
    /// Pool event messages received over the subscription.
    #[serde(default)]
    pub events_received: u64,
    /// Times the connection was lost and re-made without a new session.
    #[serde(default)]
    pub stream_reconnects: u64,
    /// Times trading was halted because market data was not trusted.
    #[serde(default)]
    pub state_halts: u64,
    /// Total time spent halted, and the longest single halt, in ms.
    #[serde(default)]
    pub halted_ms: u64,
    /// See `halted_ms`.
    #[serde(default)]
    pub longest_halt_ms: u64,
    /// Times a block we had was replaced by another.
    #[serde(default)]
    pub reorgs: u64,
    /// Times a pool's copy was declared untrusted (reasons are in the log).
    #[serde(default)]
    pub pools_invalidated: u64,
    /// Pool re-reads that landed, and their total and longest duration in ms.
    #[serde(default)]
    pub pools_resynced: u64,
    /// See `pools_resynced`.
    #[serde(default)]
    pub resync_ms: u64,
    /// See `pools_resynced`.
    #[serde(default)]
    pub longest_resync_ms: u64,
    /// Pools whose events a node knew about but we had not received (or had
    /// from a replaced block).
    #[serde(default)]
    pub missed_events: u64,
    /// Route evaluations skipped because one of the pools was not trusted.
    #[serde(default)]
    pub routes_skipped_untrusted: u64,
    /// Evaluations put off while trading was halted.
    #[serde(default)]
    pub evals_skipped_halted: u64,
    /// Candidates dropped before simulation or sending because market data
    /// stopped being trusted after they were found.
    #[serde(default)]
    pub candidates_rejected_stale: u64,
    /// Answers from the second provider that confirmed our chain.
    #[serde(default)]
    pub second_checks: u64,
    /// Answers in which it reported another block, or the primary far behind.
    #[serde(default)]
    pub second_disagreements: u64,
    /// Checks without a usable answer (timeout, error, second provider behind).
    #[serde(default)]
    pub second_no_answer: u64,
    /// Total time those checks took, in ms (they run beside trading).
    #[serde(default)]
    pub second_check_ms: u64,
    /// Quotes compared with the on-chain quoters, and those out of tolerance.
    #[serde(default)]
    pub quotes_checked: u64,
    /// See `quotes_checked`.
    #[serde(default)]
    pub quotes_wrong: u64,
    /// Quote checks that got no usable answer.
    #[serde(default)]
    pub quote_checks_failed: u64,
    /// Which of the pools in use the quote checks can and did reach.
    #[serde(default)]
    pub quote_coverage: QuoteCoverage,
    /// Aerodrome fees the local simulator read that our math did not have yet.
    #[serde(default)]
    pub local_fee_mismatches: u64,
    /// CPU time used by the process so far, and its memory now (Linux only).
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub rss_kb: u64,
    pub journals: Vec<JournalHealth>,
}

/// How much of the market the quote checks cover. "0 wrong" says nothing
/// about pools that were never compared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteCoverage {
    /// Pools the bot uses.
    pub pools: u64,
    /// Of those, pools whose exchange has a quoter we can ask.
    pub coverable: u64,
    /// Pools compared at least once.
    pub compared: u64,
    /// Which ones (too long for every record).
    #[serde(skip)]
    pub compared_pools: BTreeSet<String>,
    /// Pools that can't be compared, by exchange.
    pub not_covered: BTreeMap<String, u64>,
}

/// Live counters shared by the worker's tasks.
#[derive(Debug, Default)]
pub struct RunHealth {
    pub head_block: AtomicU64,
    pub sessions: AtomicU64,
    pub session_errors: AtomicU64,
    pub candidates_queued: AtomicU64,
    pub candidates_finished: AtomicU64,
    pub candidates_dropped_queue_full: AtomicU64,
    pub candidates_prefiltered: AtomicU64,
    pub headers_skipped: AtomicU64,
    pub resync_failures: AtomicU64,
    pub drift_resyncs: AtomicU64,
    pub provider_refusals: AtomicU64,
    pub resync_replayed_events: AtomicU64,
    pub stream_events_dropped: AtomicU64,
    pub stream_headers_dropped: AtomicU64,
    pub local_state_failures: AtomicU64,
    pub aero_fee_changes: AtomicU64,
    pub rpc_requests: AtomicU64,
    pub second_rpc_requests: AtomicU64,
    /// Requests before retries.
    pub rpc_asked: AtomicU64,
    pub second_rpc_asked: AtomicU64,
    pub rpc_messages: AtomicU64,
    pub second_rpc_messages: AtomicU64,
    pub rpc_batches: AtomicU64,
    pub rpc_methods: Mutex<BTreeMap<String, u64>>,
    pub second_rpc_methods: Mutex<BTreeMap<String, u64>>,
    pub quote_coverage: Mutex<QuoteCoverage>,
    pub headers_received: AtomicU64,
    pub events_received: AtomicU64,
    pub stream_reconnects: AtomicU64,
    pub state_halts: AtomicU64,
    pub halted_ms: AtomicU64,
    pub longest_halt_ms: AtomicU64,
    pub reorgs: AtomicU64,
    pub pools_invalidated: AtomicU64,
    pub pools_resynced: AtomicU64,
    pub resync_ms: AtomicU64,
    pub longest_resync_ms: AtomicU64,
    pub missed_events: AtomicU64,
    pub routes_skipped_untrusted: AtomicU64,
    pub evals_skipped_halted: AtomicU64,
    pub candidates_rejected_stale: AtomicU64,
    pub second_checks: AtomicU64,
    pub second_disagreements: AtomicU64,
    pub second_no_answer: AtomicU64,
    pub second_check_ms: AtomicU64,
    pub quotes_checked: AtomicU64,
    pub quotes_wrong: AtomicU64,
    pub quote_checks_failed: AtomicU64,
    pub local_fee_mismatches: AtomicU64,
}

/// Counters are only added to, so a panic elsewhere can't spoil them.
pub fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl RunHealth {
    pub fn inc(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// (CPU ms used, resident memory in KB) from /proc; zeros where there is none.
fn process_usage() -> (u64, u64) {
    let read = |f: &str| std::fs::read_to_string(f).unwrap_or_default();
    // Fields after the parenthesised name; user and system time are the 12th
    // and 13th, in ticks of 1/100 s (fixed for user space on Linux).
    let stat = read("/proc/self/stat");
    let ticks: u64 = stat
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .skip(11)
        .take(2)
        .filter_map(|x| x.parse::<u64>().ok())
        .sum();
    let rss = read("/proc/self/status")
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0);
    (ticks * 10, rss)
}

/// Writes health records for one process.
pub struct HealthWriter {
    dir: PathBuf,
    pub run_id: String,
    version: String,
    mode: String,
    started: std::time::Instant,
    pub counters: Arc<RunHealth>,
    journals: Vec<(String, Arc<JournalStats>)>,
}

impl HealthWriter {
    pub fn new(dir: PathBuf, version: &str, mode: &str) -> Self {
        let now = chrono::Utc::now();
        HealthWriter {
            dir,
            run_id: format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), std::process::id()),
            version: version.to_string(),
            mode: mode.to_string(),
            started: std::time::Instant::now(),
            counters: Arc::new(RunHealth::default()),
            journals: Vec::new(),
        }
    }

    pub fn watch_journal(&mut self, name: &str, stats: Arc<JournalStats>) {
        self.journals.push((name.to_string(), stats));
    }

    pub fn record(&self, event: &str) -> HealthRecord {
        let c = &self.counters;
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let queued = g(&c.candidates_queued);
        let finished = g(&c.candidates_finished);
        let head = g(&c.head_block);
        let (cpu_ms, rss_kb) = process_usage();
        HealthRecord {
            ts: chrono::Utc::now().to_rfc3339(),
            run_id: self.run_id.clone(),
            event: event.to_string(),
            version: self.version.clone(),
            mode: self.mode.clone(),
            uptime_s: self.started.elapsed().as_secs(),
            head_block: (head > 0).then_some(head),
            sessions: g(&c.sessions),
            session_errors: g(&c.session_errors),
            candidates_queued: queued,
            candidates_finished: finished,
            candidates_dropped_queue_full: g(&c.candidates_dropped_queue_full),
            candidates_prefiltered: g(&c.candidates_prefiltered),
            headers_skipped: g(&c.headers_skipped),
            candidates_unfinished: if event == "stop" {
                queued.saturating_sub(finished)
            } else {
                0
            },
            resync_failures: g(&c.resync_failures),
            drift_resyncs: g(&c.drift_resyncs),
            provider_refusals: g(&c.provider_refusals),
            resync_replayed_events: g(&c.resync_replayed_events),
            stream_events_dropped: g(&c.stream_events_dropped),
            stream_headers_dropped: g(&c.stream_headers_dropped),
            local_state_failures: g(&c.local_state_failures),
            aero_fee_changes: g(&c.aero_fee_changes),
            rpc_requests: g(&c.rpc_requests),
            second_rpc_requests: g(&c.second_rpc_requests),
            rpc_retries: g(&c.rpc_requests).saturating_sub(g(&c.rpc_asked)),
            second_rpc_retries: g(&c.second_rpc_requests).saturating_sub(g(&c.second_rpc_asked)),
            rpc_messages: g(&c.rpc_messages),
            second_rpc_messages: g(&c.second_rpc_messages),
            rpc_batches: g(&c.rpc_batches),
            rpc_methods: locked(&c.rpc_methods).clone(),
            second_rpc_methods: locked(&c.second_rpc_methods).clone(),
            quote_coverage: locked(&c.quote_coverage).clone(),
            headers_received: g(&c.headers_received),
            events_received: g(&c.events_received),
            stream_reconnects: g(&c.stream_reconnects),
            state_halts: g(&c.state_halts),
            halted_ms: g(&c.halted_ms),
            longest_halt_ms: g(&c.longest_halt_ms),
            reorgs: g(&c.reorgs),
            pools_invalidated: g(&c.pools_invalidated),
            pools_resynced: g(&c.pools_resynced),
            resync_ms: g(&c.resync_ms),
            longest_resync_ms: g(&c.longest_resync_ms),
            missed_events: g(&c.missed_events),
            routes_skipped_untrusted: g(&c.routes_skipped_untrusted),
            evals_skipped_halted: g(&c.evals_skipped_halted),
            candidates_rejected_stale: g(&c.candidates_rejected_stale),
            second_checks: g(&c.second_checks),
            second_disagreements: g(&c.second_disagreements),
            second_no_answer: g(&c.second_no_answer),
            second_check_ms: g(&c.second_check_ms),
            quotes_checked: g(&c.quotes_checked),
            quotes_wrong: g(&c.quotes_wrong),
            quote_checks_failed: g(&c.quote_checks_failed),
            local_fee_mismatches: g(&c.local_fee_mismatches),
            cpu_ms,
            rss_kb,
            journals: self.journals.iter().map(|(n, s)| s.snapshot(n)).collect(),
        }
    }

    /// Append one record and sync it. Errors are logged loudly and returned.
    pub fn write(&self, event: &str) -> std::io::Result<()> {
        let rec = self.record(event);
        let res = (|| {
            std::fs::create_dir_all(&self.dir)?;
            let (_, path) = daily_path(&self.dir, HEALTH_PREFIX);
            let mut f = open_append(&path)?;
            let mut line = serde_json::to_vec(&rec).map_err(std::io::Error::other)?;
            line.push(b'\n');
            f.write_all(&line)?;
            f.sync_data()
        })();
        if let Err(e) = &res {
            tracing::error!(error = %e, event, "cannot write health record; data completeness cannot be verified");
        }
        if rec.journals.iter().any(|j| j.lost() > 0) || rec.candidates_dropped_queue_full > 0 {
            tracing::warn!(
                event,
                journals = ?rec.journals.iter().map(|j| (j.name.as_str(), j.lost())).collect::<Vec<_>>(),
                candidates_dropped = rec.candidates_dropped_queue_full,
                "shadow data is incomplete for this run"
            );
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_record_counts_unfinished_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "health-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mut h = HealthWriter::new(dir.clone(), "0.0.0", "shadow");
        let js = Arc::new(JournalStats::default());
        js.dropped_queue_full.store(2, Ordering::Relaxed);
        h.watch_journal("opportunities", js);
        for _ in 0..5 {
            RunHealth::inc(&h.counters.candidates_queued);
        }
        for _ in 0..3 {
            RunHealth::inc(&h.counters.candidates_finished);
        }
        h.write("start").unwrap();
        h.write("stop").unwrap();
        let (_, path) = daily_path(&dir, HEALTH_PREFIX);
        let text = std::fs::read_to_string(path).unwrap();
        let recs: Vec<HealthRecord> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].candidates_unfinished, 0);
        assert_eq!(recs[1].event, "stop");
        assert_eq!(recs[1].candidates_unfinished, 2);
        assert_eq!(recs[1].journals[0].lost(), 2);
        assert_eq!(recs[0].run_id, recs[1].run_id);
        let _ = std::fs::remove_dir_all(dir);
    }
}
