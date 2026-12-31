//! Summarise the shadow-mode logs. First a data-health check (were records
//! lost, did runs stop cleanly, which blocks are missing), then the four
//! go/no-go metrics:
//!
//! 1. WebSocket event lag (block timestamp -> mirror updated), from `blocks-*.jsonl`
//! 2. Simulation pass rate vs revert rate of the real contract via eth_call
//! 3. One-block-later survival of profitable opportunities
//! 4. Net profit distribution after real L1 + L2 gas

use anyhow::{bail, Context, Result};
use arb_core::health::{HealthRecord, QuoteCoverage, HEALTH_PREFIX, HEARTBEAT_SECS};
use arb_core::record::{BlockLagRecord, NextBlockOutcome, OpportunityRecord, Parity};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Counts for one segment of the candidates (a route, a pool, a size band...).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Segment {
    pub candidates: usize,
    pub simulated: usize,
    pub sim_ok: usize,
    /// Live mode would have sent it at its own block (net >= threshold).
    pub sendable: usize,
    /// Of those, re-checked one block later with the net-of-fee recheck.
    pub rechecked: usize,
    pub catchable: usize,
    /// Sum of next-block net profit of the catchable ones, in ETH.
    pub catchable_net_eth: f64,
}

impl Segment {
    fn add(&mut self, r: &OpportunityRecord, outcome: NextBlockOutcome) {
        self.candidates += 1;
        if r.sim_ok.is_some() {
            self.simulated += 1;
        }
        if r.sim_ok == Some(true) {
            self.sim_ok += 1;
        }
        if r.sendable() {
            self.sendable += 1;
        }
        if r.next_sim_ok.is_some() && r.sendable() {
            self.rechecked += 1;
        }
        if outcome == NextBlockOutcome::Catchable {
            self.catchable += 1;
            self.catchable_net_eth += r.next_net_eth.unwrap_or(0.0);
        }
    }
}

/// Trade-size bands, in ETH value of the amount borrowed.
pub const SIZE_BANDS: [(&str, f64, f64); 5] = [
    ("< 0.1 ETH", f64::NEG_INFINITY, 0.1),
    ("0.1 to 1 ETH", 0.1, 1.0),
    ("1 to 10 ETH", 1.0, 10.0),
    ("10 to 100 ETH", 10.0, 100.0),
    (">= 100 ETH", 100.0, f64::INFINITY),
];

/// Event-lag bands (block timestamp -> mirror updated for the candidate's block), in ms.
pub const LAG_BANDS: [(&str, f64, f64); 5] = [
    ("< 250 ms", f64::NEG_INFINITY, 250.0),
    ("250 to 500 ms", 250.0, 500.0),
    ("500 to 1000 ms", 500.0, 1000.0),
    ("1 to 2 s", 1000.0, 2000.0),
    (">= 2 s", 2000.0, f64::INFINITY),
];

fn band(bands: &[(&'static str, f64, f64)], v: Option<f64>) -> &'static str {
    v.and_then(|v| {
        bands
            .iter()
            .find(|(_, lo, hi)| v >= *lo && v < *hi)
            .map(|b| b.0)
    })
    .unwrap_or("unknown")
}

/// A short, bounded class for a simulation error: the executor's custom
/// error name or selector, a Balancer `BAL#` code, or the first words.
pub fn error_class(err: &str) -> String {
    const NAMES: [&str; 7] = [
        "InsufficientProfit",
        "BadRoute",
        "TransferFailed",
        "UnexpectedCallback",
        "NotVault",
        "NotOwner",
        "UnknownKind",
    ];
    for n in NAMES {
        if err.contains(n) {
            return n.to_string();
        }
    }
    // Revert data: map the executor's custom error selectors to their names.
    if let Some(i) = err.find("0x") {
        let sel: String = err[i..].chars().take(10).collect();
        if sel.len() == 10 && sel[2..].chars().all(|c| c.is_ascii_hexdigit()) {
            for sig in [
                "InsufficientProfit(uint256,uint256)",
                "BadRoute()",
                "TransferFailed()",
                "UnexpectedCallback()",
                "NotVault()",
                "NotOwner()",
                "UnknownKind(uint8)",
            ] {
                let h = alloy::primitives::keccak256(sig.as_bytes());
                if sel
                    .eq_ignore_ascii_case(&format!("0x{}", alloy::primitives::hex::encode(&h[..4])))
                {
                    return sig.split('(').next().unwrap_or(sig).to_string();
                }
            }
            if sel.eq_ignore_ascii_case("0x08c379a0") {
                // Error(string): look for a Balancer code in the text.
                if let Some(j) = err.find("BAL#") {
                    return err[j..].chars().take(7).collect();
                }
                return "Error(string)".into();
            }
            return format!("selector {sel}");
        }
    }
    if let Some(j) = err.find("BAL#") {
        return err[j..].chars().take(7).collect();
    }
    let mut short: String = err.chars().take(40).collect();
    if err.chars().count() > 40 {
        short.push_str("...");
    }
    short
}

#[derive(Debug, Default)]
pub struct Summary {
    pub records: usize,
    pub first_block: Option<u64>,
    pub last_block: Option<u64>,
    /// Candidates that were simulated (sim_ok is Some).
    pub simulated: usize,
    /// eth_call of the real contract succeeded.
    pub sim_ok: usize,
    /// ...and was profitable after gas at its own block (net > 0).
    pub sim_profitable: usize,
    /// ...and cleared the live send threshold at its own block.
    pub sendable: usize,
    /// Sendable ones that went through the net-of-fee recheck one block later.
    pub rechecked: usize,
    /// Next-block outcome of every sendable candidate.
    pub outcomes: BTreeMap<NextBlockOutcome, usize>,
    /// Sendable, and one block later still cleared the threshold after fees,
    /// with every fee input measured. Uses the next-block net, not the gross check.
    pub catchable: usize,
    /// Sum of next-block net profit (after L2 gas + L1 fee) of the catchable ones.
    pub catchable_net_eth: f64,
    /// Existing-block net profit of the same catchable ones, for comparison.
    pub catchable_existing_net_eth: f64,
    /// Thresholds (min_profit_eth) seen in the records.
    pub thresholds: Vec<f64>,
    /// Local math said profitable but the contract disagreed (should be rare; investigate if not).
    pub model_mismatches: usize,
    /// Mismatches whose drift check found a route pool out of date (stale
    /// data: a missed or late event, not the AMM math).
    pub mismatches_stale_state: usize,
    /// Mismatches whose drift check found every pool up to date (look at the
    /// math or the V3 tick map).
    pub mismatches_state_matched: usize,
    /// Pools named by drift checks, with how often.
    pub drift_pools: BTreeMap<String, usize>,
    /// Net ETH after L1 + L2 gas of every successful existing-block simulation.
    pub net_eth: Vec<f64>,
    /// Net ETH one block later, for every successful recheck.
    pub next_net_eth: Vec<f64>,
    /// L1 data fee and total fee (ETH) subtracted from successful simulations.
    pub l1_fee_eth: Vec<f64>,
    pub gas_cost_eth: Vec<f64>,
    /// Successful simulations whose net used a fallback fee input.
    pub sim_fees_incomplete: usize,
    /// Successful simulations whose net could not be computed (no base fee/price).
    pub sim_net_unavailable: usize,
    /// Successful simulations from older versions with no measured fee total.
    pub sim_fees_legacy: usize,
    /// Fee issue tag -> count (existing block and next block together).
    pub fee_issues: BTreeMap<String, usize>,
    /// Segments (bounded when printed).
    pub by_route: HashMap<String, Segment>,
    pub by_pool: HashMap<String, Segment>,
    pub by_size: BTreeMap<&'static str, Segment>,
    pub by_lag: BTreeMap<&'static str, Segment>,
    pub by_sim_outcome: HashMap<String, Segment>,
    /// Live: transactions sent / succeeded.
    pub tx_sent: usize,
    pub tx_success: usize,
    /// Speed (ms): first pool event of the block -> candidate ready / eth_call done.
    pub ready_ms: Vec<f64>,
    pub sim_done_ms: Vec<f64>,
    /// State pins: candidates checked, with every route pool located, and
    /// with every pinned word equal to our copy at the candidate's block.
    pub pins_checked: usize,
    pub pins_all_found: usize,
    pub pins_matched: usize,
    /// Sendable, pinned candidates by (next-block outcome is catchable,
    /// pins still held one block later).
    pub pins_next: BTreeMap<(bool, bool), usize>,
    pub local: LocalStats,
}

/// The local simulator (SIM_BACKEND=revm|hybrid) and its agreement with `eth_call`.
#[derive(Debug, Default)]
pub struct LocalStats {
    /// Time per run that gave an answer, in microseconds.
    pub micros: Vec<f64>,
    pub passed: usize,
    pub rejected: usize,
    /// Runs that stopped because state was not loaded, by reason.
    pub not_ready: BTreeMap<String, usize>,
    /// Hybrid mode: outcome of each comparison.
    pub parity: BTreeMap<Parity, usize>,
    /// Disagreements where a route pool's copy differed from the chain.
    pub stale_pools: usize,
    /// Disagreements with every pool copy up to date: revm's side is wrong.
    pub pools_matched: usize,
    /// revm's gas against `eth_estimateGas`, in percent (both passed).
    pub gas_diff_pct: Vec<f64>,
}

impl LocalStats {
    fn add(&mut self, r: &OpportunityRecord) {
        let Some(us) = r.local_us else { return };
        match r.local_ok {
            Some(ok) => {
                self.micros.push(us);
                *(if ok {
                    &mut self.passed
                } else {
                    &mut self.rejected
                }) += 1;
            }
            None => {
                let why = r.local_error.as_deref().unwrap_or("unknown");
                *self.not_ready.entry(not_ready_class(why)).or_default() += 1;
            }
        }
        let Some(parity) = r.parity else { return };
        *self.parity.entry(parity).or_default() += 1;
        if parity.disagrees() {
            match &r.state_drift {
                Some(d) if d.is_empty() => self.pools_matched += 1,
                Some(_) => self.stale_pools += 1,
                None => {}
            }
        }
        if let (true, Some(l), Some(n)) = (parity.compared(), r.local_gas_used, r.sim_gas_used) {
            if n > 0 {
                self.gas_diff_pct.push((l as f64 / n as f64 - 1.0) * 100.0);
            }
        }
    }

    fn count(&self, p: Parity) -> usize {
        self.parity.get(&p).copied().unwrap_or(0)
    }

    pub fn compared(&self) -> usize {
        self.sum(Parity::compared)
    }

    pub fn disagreed(&self) -> usize {
        self.sum(Parity::disagrees)
    }

    fn sum(&self, keep: impl Fn(Parity) -> bool) -> usize {
        let kept = self.parity.iter().filter(|(p, _)| keep(**p));
        kept.map(|(_, n)| n).sum()
    }
}

/// Group "state not ready" reasons: addresses and slots are left out.
fn not_ready_class(why: &str) -> String {
    for (needle, class) in [
        ("still loading", "still loading at startup"),
        ("not refreshed", "background refresh failing"),
        ("tick window", "outside our tick window"),
        ("not loaded", "contract state not loaded yet"),
        ("not verified", "pool not verified yet"),
        ("balance storage", "token balance storage unknown"),
    ] {
        if why.contains(needle) {
            return class.into();
        }
    }
    "excluded contract (see the bot's log)".into()
}

/// Comparisons needed before live use: with no false pass in 300, the true
/// rate is below 1% with 95% confidence.
const PARITY_TARGET: usize = 300;

fn print_local(l: &LocalStats, t: &LossTotals) {
    let answered = l.passed + l.rejected;
    let not_ready: usize = l.not_ready.values().sum();
    if answered + not_ready == 0 {
        return;
    }
    println!();
    println!("7. Local simulation (revm, SIM_BACKEND)");
    println!(
        "  simulated locally:         {answered}  ({} passed, {} rejected)",
        l.passed, l.rejected
    );
    println!(
        "  time per simulation:       {}",
        spread(&l.micros, "\u{b5}s", 0)
    );
    println!("  state not ready:           {not_ready}");
    for (why, n) in &l.not_ready {
        println!("    {why:<42} {n:>8}");
    }
    if t.local_state_failures > 0 {
        println!(
            "  state downloads failed:    {}  (retried; see the bot's log)",
            t.local_state_failures
        );
    }
    if t.aero_fee_changes > 0 {
        println!(
            "  Aerodrome fees changed:    {}  (applied without a restart)",
            t.aero_fee_changes
        );
    }
    if l.parity.is_empty() {
        println!("  compared with eth_call:    none (only SIM_BACKEND=hybrid compares)");
        return;
    }
    let (compared, disagreed) = (l.compared(), l.disagreed());
    println!("  compared with eth_call:    {compared}");
    println!(
        "  disagreed:                 {disagreed}  ({})",
        pct(disagreed, compared)
    );
    for (p, label) in [
        (Parity::FalsePass, "revm passed, network reverted"),
        (Parity::FalseReject, "revm reverted, network passed"),
        (Parity::ProfitDiffers, "both passed, different profit"),
    ] {
        println!("    {label:<42} {:>8}", l.count(p));
    }
    if disagreed > 0 {
        println!(
            "    cause: stale pool copy {}, revm itself {}, not checked {}",
            l.stale_pools,
            l.pools_matched,
            disagreed - l.stale_pools - l.pools_matched
        );
    }
    println!("  not compared: state not ready {}, no network answer {}, rejected and past the hourly limit {}",
        l.count(Parity::StateNotReady), l.count(Parity::NoNetworkAnswer), l.count(Parity::NotSampled));
    println!(
        "  gas vs eth_estimateGas:    {}",
        spread(&l.gas_diff_pct, "%", 1)
    );
    let false_pass = l.count(Parity::FalsePass);
    let verdict = if false_pass > 0 {
        "NOT READY: revm approved trades the network rejects".to_string()
    } else if compared < PARITY_TARGET {
        format!("not enough data yet ({compared} of {PARITY_TARGET} comparisons, no false pass)")
    } else {
        format!("no false pass in {compared} comparisons")
    };
    println!("  ready for live revm?       {verdict}");
}

#[cfg(test)]
pub fn summarise(records: impl IntoIterator<Item = OpportunityRecord>) -> Summary {
    summarise_with_lag(records, &HashMap::new())
}

/// `ws_lag` maps a block number to its event lag (ms) from `blocks-*.jsonl`.
pub fn summarise_with_lag(
    records: impl IntoIterator<Item = OpportunityRecord>,
    ws_lag: &HashMap<u64, f64>,
) -> Summary {
    let mut s = Summary::default();
    for r in records {
        s.records += 1;
        s.first_block = Some(s.first_block.map_or(r.block, |b| b.min(r.block)));
        s.last_block = Some(s.last_block.map_or(r.block, |b| b.max(r.block)));
        if r.tx_hash.is_some() {
            s.tx_sent += 1;
            if r.tx_status.as_deref() == Some("success") {
                s.tx_success += 1;
            }
        }
        if let Some(t) = r.min_profit_eth {
            if !s.thresholds.contains(&t) {
                s.thresholds.push(t);
            }
        }
        for i in r.sim_fee_issues.iter().chain(&r.next_fee_issues) {
            *s.fee_issues.entry(i.clone()).or_default() += 1;
        }
        if r.sim_ok.is_some() {
            s.simulated += 1;
        }
        match r.sim_ok {
            Some(true) => {
                s.sim_ok += 1;
                match (r.sim_net_eth, r.sim_gas_cost_eth) {
                    (Some(net), Some(cost)) => {
                        s.net_eth.push(net);
                        s.gas_cost_eth.push(cost);
                        if let Some(l1) = r.l1_fee_eth {
                            s.l1_fee_eth.push(l1);
                        }
                        if !r.sim_fee_issues.is_empty() {
                            s.sim_fees_incomplete += 1;
                        }
                    }
                    // Older records: net present, but the stored gas cost was the
                    // hot-path prediction, so it is not mixed into the fee spread.
                    (Some(net), None) => {
                        s.net_eth.push(net);
                        s.sim_fees_legacy += 1;
                    }
                    (None, _) => s.sim_net_unavailable += 1,
                }
                if r.sim_net_eth.is_some_and(|n| n > 0.0) {
                    s.sim_profitable += 1;
                }
                if r.next_sim_ok == Some(true) {
                    if let Some(n) = r.next_net_eth {
                        s.next_net_eth.push(n);
                    }
                }
            }
            Some(false) if r.predicted_net_eth.unwrap_or(0.0) > 0.0 => {
                s.model_mismatches += 1;
                match &r.state_drift {
                    Some(d) if d.is_empty() => s.mismatches_state_matched += 1,
                    Some(d) => {
                        s.mismatches_stale_state += 1;
                        for entry in d {
                            let pool = entry.split(": ").next().unwrap_or(entry);
                            *s.drift_pools.entry(pool.to_string()).or_default() += 1;
                        }
                    }
                    None => {}
                }
            }
            _ => {}
        }
        if let Some(v) = r.ready_ms {
            s.ready_ms.push(v);
        }
        if let Some(v) = r.sim_done_ms {
            s.sim_done_ms.push(v);
        }
        if let Some(found) = r.pins_found {
            s.pins_checked += 1;
            if found as usize == r.pools.len() {
                s.pins_all_found += 1;
            }
            if r.pins_match == Some(true) {
                s.pins_matched += 1;
            }
        }
        s.local.add(&r);
        let outcome = r.next_block_outcome();
        if let (true, Some(held)) = (r.sendable(), r.pins_hold_next_block) {
            let catchable = outcome == NextBlockOutcome::Catchable;
            *s.pins_next.entry((catchable, held)).or_default() += 1;
        }
        if r.sendable() {
            s.sendable += 1;
            *s.outcomes.entry(outcome).or_default() += 1;
            if r.next_sim_ok.is_some() {
                s.rechecked += 1;
            }
        }
        if outcome == NextBlockOutcome::Catchable {
            s.catchable += 1;
            s.catchable_net_eth += r.next_net_eth.unwrap_or(0.0);
            s.catchable_existing_net_eth += r.sim_net_eth.unwrap_or(0.0);
        }

        s.by_route
            .entry(r.route.clone())
            .or_default()
            .add(&r, outcome);
        for p in &r.pools {
            s.by_pool.entry(p.clone()).or_default().add(&r, outcome);
        }
        s.by_size
            .entry(band(&SIZE_BANDS, r.amount_in_eth))
            .or_default()
            .add(&r, outcome);
        s.by_lag
            .entry(band(&LAG_BANDS, ws_lag.get(&r.block).copied()))
            .or_default()
            .add(&r, outcome);
        let sim_class = match (r.sim_ok, &r.sim_error) {
            (Some(true), _) => "passed".to_string(),
            (Some(false), Some(e)) => format!("reverted: {}", error_class(e)),
            (Some(false), None) => "reverted: (no message)".to_string(),
            (None, _) => "not simulated".to_string(),
        };
        s.by_sim_outcome
            .entry(sim_class)
            .or_default()
            .add(&r, outcome);
    }
    s
}

#[derive(Debug, Default)]
pub struct LagSummary {
    pub blocks: usize,
    /// Blocks with at least one log for our pools.
    pub blocks_with_logs: usize,
    pub ws_lag_ms: Vec<f64>,
    pub header_lag_ms: Vec<f64>,
    pub mirror_us: Vec<f64>,
    /// Blocks whose lag was measured from a millisecond timestamp.
    pub ms_timestamps: usize,
}

pub fn summarise_lag(records: impl IntoIterator<Item = BlockLagRecord>) -> LagSummary {
    let mut s = LagSummary::default();
    for r in records {
        s.blocks += 1;
        if r.block_timestamp_ms.is_some() {
            s.ms_timestamps += 1;
        }
        if let Some(h) = r.header_lag_ms {
            s.header_lag_ms.push(h);
        }
        if r.logs > 0 {
            s.blocks_with_logs += 1;
            s.mirror_us.push(r.mirror_us as f64);
            if let Some(l) = r.ws_lag_ms {
                s.ws_lag_ms.push(l);
            }
        }
    }
    s
}

/// Nearest-rank percentile (p in 0..=100) of an unsorted sample.
pub fn percentile(values: &[f64], p: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let rank = ((p / 100.0) * v.len() as f64).ceil() as usize;
    Some(v[rank.clamp(1, v.len()) - 1])
}

fn pct(n: usize, of: usize) -> String {
    if of == 0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * n as f64 / of as f64)
    }
}

fn to_gwei(eth: &[f64]) -> Vec<f64> {
    eth.iter().map(|e| e * 1e9).collect()
}

fn spread(values: &[f64], unit: &str, digits: usize) -> String {
    let q = |p| {
        percentile(values, p)
            .map(|x| format!("{x:.digits$}"))
            .unwrap_or_else(|| "-".into())
    };
    format!(
        "p50 {}  p90 {}  p99 {}  max {} {unit}  (n={})",
        q(50.0),
        q(90.0),
        q(99.0),
        q(100.0),
        values.len()
    )
}

/// Net-profit buckets in ETH: (label, lower bound inclusive, upper bound exclusive).
pub const NET_BUCKETS: [(&str, f64, f64); 6] = [
    ("loss (< 0)", f64::NEG_INFINITY, 0.0),
    ("0 to 0.0001", 0.0, 0.0001),
    ("0.0001 to 0.001", 0.0001, 0.001),
    ("0.001 to 0.01", 0.001, 0.01),
    ("0.01 to 0.1", 0.01, 0.1),
    (">= 0.1", 0.1, f64::INFINITY),
];

pub fn bucket_counts(values: &[f64]) -> [usize; 6] {
    let mut out = [0; 6];
    for v in values {
        if let Some(i) = NET_BUCKETS.iter().position(|(_, lo, hi)| v >= lo && v < hi) {
            out[i] += 1;
        }
    }
    out
}

/// What reading one kind of log found, besides the records.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReadStats {
    pub files: usize,
    pub records: usize,
    /// Complete lines that are not valid records.
    pub malformed: usize,
    /// A last line with no newline: cut short by a crash, or still being written.
    pub torn_tail: usize,
}

/// Accept only `YYYY-MM-DD`.
pub fn parse_day(s: &str) -> Result<String> {
    let ok = s.len() == 10
        && s.char_indices().all(|(i, c)| match i {
            4 | 7 => c == '-',
            _ => c.is_ascii_digit(),
        });
    if !ok {
        bail!("dates must look like 2026-12-31, got {s:?}");
    }
    Ok(s.to_string())
}

/// `<prefix>-YYYY-MM-DD.jsonl` files in `dir`, oldest first, within [from, to].
fn log_files(
    dir: &Path,
    prefix: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Some(day) = name
            .strip_prefix(prefix)
            .and_then(|r| r.strip_prefix('-'))
            .and_then(|r| r.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if from.is_some_and(|f| day < f) || to.is_some_and(|t| day > t) {
            continue;
        }
        out.push(path);
    }
    out.sort();
    Ok(out)
}

fn read_jsonl<T: DeserializeOwned>(
    dir: &Path,
    prefix: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(Vec<T>, ReadStats)> {
    let mut out = Vec::new();
    let mut st = ReadStats::default();
    for path in log_files(dir, prefix, from, to)? {
        st.files += 1;
        let mut reader = BufReader::new(
            std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?,
        );
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            let complete = buf.last() == Some(&b'\n');
            let line = String::from_utf8_lossy(&buf);
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<T>(line.trim_end()) {
                Ok(r) => {
                    st.records += 1;
                    out.push(r)
                }
                Err(_) if !complete => st.torn_tail += 1,
                Err(e) => {
                    st.malformed += 1;
                    tracing::debug!(file = %path.display(), error = %e, "bad line");
                }
            }
        }
    }
    Ok((out, st))
}

/// Which blocks the `blocks-*.jsonl` log covers.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub first: Option<u64>,
    pub last: Option<u64>,
    pub unique: u64,
    pub duplicates: u64,
    /// Blocks between first and last with no record at all.
    pub missing: u64,
    pub gaps: u64,
    pub largest_gap: u64,
    /// Blocks recorded from logs only, without their header.
    pub without_header: u64,
    /// The block numbers recorded more than once (first few).
    pub duplicate_blocks: Vec<u64>,
    /// Missing ranges, inclusive (first few).
    pub gap_ranges: Vec<(u64, u64)>,
}

/// How many duplicate block numbers and gap ranges the report lists.
pub const COVERAGE_DETAIL_MAX: usize = 20;

impl Coverage {
    pub fn percent(&self) -> Option<f64> {
        let span = self.last? - self.first? + 1;
        Some(100.0 * self.unique as f64 / span as f64)
    }
}

pub fn coverage(records: &[BlockLagRecord]) -> Coverage {
    let mut c = Coverage::default();
    let mut blocks: Vec<u64> = records.iter().map(|r| r.block).collect();
    c.without_header = records
        .iter()
        .filter(|r| r.block_timestamp.is_none())
        .count() as u64;
    blocks.sort_unstable();
    let total = blocks.len() as u64;
    for w in blocks.windows(2) {
        if w[0] == w[1]
            && c.duplicate_blocks.last() != Some(&w[0])
            && c.duplicate_blocks.len() < COVERAGE_DETAIL_MAX
        {
            c.duplicate_blocks.push(w[0]);
        }
    }
    blocks.dedup();
    c.unique = blocks.len() as u64;
    c.duplicates = total - c.unique;
    c.first = blocks.first().copied();
    c.last = blocks.last().copied();
    for w in blocks.windows(2) {
        let gap = w[1] - w[0] - 1;
        if gap > 0 {
            c.missing += gap;
            c.gaps += 1;
            c.largest_gap = c.largest_gap.max(gap);
            if c.gap_ranges.len() < COVERAGE_DETAIL_MAX {
                c.gap_ranges.push((w[0] + 1, w[1] - 1));
            }
        }
    }
    c
}

/// One process run, from its health records.
#[derive(Debug, Clone, PartialEq)]
pub struct RunInfo {
    pub run_id: String,
    pub first_ts: String,
    pub last: HealthRecord,
    pub clean_stop: bool,
    /// Longest silence between two consecutive health records of the run, in seconds.
    pub max_silence_s: i64,
    /// Longest stretch in which the run kept writing heartbeats but its head
    /// block did not advance (no new blocks received), if any.
    pub longest_stall: Option<Stall>,
}

/// A stretch with heartbeats but no new block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stall {
    /// Last block received before the stall.
    pub head: u64,
    /// Time of the first health record that saw `head`.
    pub since_ts: String,
    /// Time of the last health record still at `head`.
    pub until_ts: String,
    pub secs: i64,
    /// The stall lasted until the run's last record (recording never resumed).
    pub to_end: bool,
}

/// Stalls shorter than this are ignored: three missed heartbeats.
pub const STALL_MIN_SECS: i64 = 3 * HEARTBEAT_SECS as i64;

/// Longest stretch of records (sorted by time) whose head block did not move.
fn longest_stall(recs: &[HealthRecord]) -> Option<Stall> {
    let mut best: Option<Stall> = None;
    let mut start: Option<(u64, &HealthRecord)> = None;
    for (k, r) in recs.iter().enumerate() {
        let Some(head) = r.head_block else { continue };
        match start {
            Some((h, _)) if h == head => {}
            _ => start = Some((head, r)),
        }
        let (h, first) = start.expect("set above");
        let secs = ts_secs(&r.ts).unwrap_or(0) - ts_secs(&first.ts).unwrap_or(0);
        if secs >= STALL_MIN_SECS && best.as_ref().is_none_or(|b| secs > b.secs) {
            best = Some(Stall {
                head: h,
                since_ts: first.ts.clone(),
                until_ts: r.ts.clone(),
                secs,
                to_end: k + 1 == recs.len(),
            });
        }
    }
    // A longer stall that ended earlier but was superseded keeps to_end false.
    if let Some(b) = best.as_mut() {
        b.to_end = b.until_ts == recs.last().map(|r| r.ts.clone()).unwrap_or_default();
    }
    best
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct HealthSummary {
    pub runs: Vec<RunInfo>,
    /// The newest run has no stop record but wrote recently: still running.
    pub running: Option<String>,
}

fn ts_secs(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.timestamp())
}

pub fn summarise_health(records: Vec<HealthRecord>, now_s: i64) -> HealthSummary {
    let mut by_run: BTreeMap<String, Vec<HealthRecord>> = BTreeMap::new();
    for r in records {
        by_run.entry(r.run_id.clone()).or_default().push(r);
    }
    let mut runs: Vec<RunInfo> = by_run
        .into_iter()
        .map(|(run_id, mut recs)| {
            recs.sort_by_key(|r| ts_secs(&r.ts).unwrap_or(0));
            let max_silence_s = recs
                .windows(2)
                .filter_map(|w| Some(ts_secs(&w[1].ts)? - ts_secs(&w[0].ts)?))
                .max()
                .unwrap_or(0);
            let last = recs.last().cloned().expect("non-empty");
            let longest_stall = longest_stall(&recs);
            RunInfo {
                longest_stall,
                run_id,
                first_ts: recs[0].ts.clone(),
                clean_stop: last.event == "stop",
                last,
                max_silence_s,
            }
        })
        .collect();
    runs.sort_by_key(|r| ts_secs(&r.first_ts).unwrap_or(0));
    let running = runs.last().and_then(|r| {
        let age = now_s - ts_secs(&r.last.ts)?;
        (!r.clean_stop && age <= 3 * HEARTBEAT_SECS as i64).then(|| r.run_id.clone())
    });
    HealthSummary { runs, running }
}

/// Totals over all runs (each run's last record carries its cumulative counts).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LossTotals {
    pub opportunities_lost: u64,
    pub blocks_lost: u64,
    pub journal_io_errors: u64,
    pub candidates_dropped_queue_full: u64,
    pub candidates_unfinished: u64,
    /// Skipped on purpose by the local pre-filter (not a loss).
    pub candidates_prefiltered: u64,
    /// Block headers the RPC subscription never delivered.
    pub headers_skipped: u64,
    pub session_errors: u64,
    pub resync_failures: u64,
    /// Pools re-read after a drift check.
    pub drift_resyncs: u64,
    /// Sessions ended by the provider refusing us.
    pub provider_refusals: u64,
    pub local_state_failures: u64,
    pub aero_fee_changes: u64,
    /// Events replayed on top of a re-read.
    pub resync_replayed_events: u64,
    /// Pool events our own subscription buffer dropped (we fell behind).
    pub stream_events_dropped: u64,
    /// Block headers our own subscription buffer dropped.
    pub stream_headers_dropped: u64,
}

pub fn loss_totals(h: &HealthSummary) -> LossTotals {
    let mut t = LossTotals::default();
    for r in &h.runs {
        let l = &r.last;
        for j in &l.journals {
            match j.name.as_str() {
                "opportunities" => t.opportunities_lost += j.lost(),
                "blocks" => t.blocks_lost += j.lost(),
                _ => {}
            }
            t.journal_io_errors += j.io_errors;
        }
        t.candidates_dropped_queue_full += l.candidates_dropped_queue_full;
        t.candidates_unfinished += l.candidates_unfinished;
        t.candidates_prefiltered += l.candidates_prefiltered;
        t.headers_skipped += l.headers_skipped;
        t.session_errors += l.session_errors;
        t.resync_failures += l.resync_failures;
        t.drift_resyncs += l.drift_resyncs;
        t.provider_refusals += l.provider_refusals;
        t.local_state_failures += l.local_state_failures;
        t.aero_fee_changes += l.aero_fee_changes;
        t.resync_replayed_events += l.resync_replayed_events;
        t.stream_events_dropped += l.stream_events_dropped;
        t.stream_headers_dropped += l.stream_headers_dropped;
    }
    t
}

/// Everything that makes the data less than complete, in plain words.
/// An empty list means the logs show no known loss.
pub fn data_problems(
    h: &HealthSummary,
    t: &LossTotals,
    cov: &Coverage,
    reads: &[(&str, &ReadStats)],
) -> Vec<String> {
    let mut out = Vec::new();
    if h.runs.is_empty() {
        out.push(
            "no health-*.jsonl records: losses cannot be checked (logs from an older version, \
             or health writes failed)"
                .into(),
        );
    }
    let unclean: Vec<&RunInfo> = h
        .runs
        .iter()
        .filter(|r| !r.clean_stop && h.running.as_deref() != Some(r.run_id.as_str()))
        .collect();
    if !unclean.is_empty() {
        out.push(format!(
            "{} run(s) ended without a clean stop (crash, kill -9, OOM, power loss); records \
             queued in their last moments and counts after their last heartbeat are unknown: {}",
            unclean.len(),
            unclean
                .iter()
                .map(|r| format!("{} (last seen {})", r.run_id, r.last.ts))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let silent: Vec<&RunInfo> = h
        .runs
        .iter()
        .filter(|r| r.max_silence_s > 3 * HEARTBEAT_SECS as i64)
        .collect();
    if !silent.is_empty() {
        out.push(format!(
            "{} run(s) went more than {} s without a heartbeat (stalled, suspended, or health writes failing)",
            silent.len(),
            3 * HEARTBEAT_SECS
        ));
    }
    for r in &h.runs {
        if let Some(st) = &r.longest_stall {
            let what = if st.to_end {
                format!("no blocks recorded since {} (stuck at block {} until the run's last record at {})", st.since_ts, st.head, st.until_ts)
            } else {
                format!(
                    "no new blocks from {} to {} (stuck at block {})",
                    st.since_ts, st.until_ts, st.head
                )
            };
            out.push(format!(
                "run {}: {what}: {} min with the process alive but no blocks, about {} blocks not seen \
                 (provider refusing or stream dead; the coverage % above cannot see this)",
                r.run_id,
                st.secs / 60,
                st.secs * 5
            ));
        }
    }
    if t.provider_refusals > 0 {
        out.push(format!(
            "the RPC provider refused {} session(s) (quota, plan limit or key): blocks in those pauses were not seen",
            t.provider_refusals
        ));
    }
    if t.stream_events_dropped > 0 {
        out.push(format!(
            "{} pool events were dropped by our own subscription buffer (the bot fell behind the \
             stream); each time the session restarted and re-read every pool, but blocks around \
             that point may hold phantom trades (raise SUB_BUFFER)",
            t.stream_events_dropped
        ));
    }
    if t.opportunities_lost > 0 {
        out.push(format!(
            "{} opportunity records were produced but never written (queue full or disk errors)",
            t.opportunities_lost
        ));
    }
    if t.blocks_lost > 0 {
        out.push(format!(
            "{} block-timing records were produced but never written",
            t.blocks_lost
        ));
    }
    if t.candidates_dropped_queue_full > 0 {
        out.push(format!(
            "{} candidates were never simulated because the simulation queue was full",
            t.candidates_dropped_queue_full
        ));
    }
    if t.candidates_unfinished > 0 {
        out.push(format!(
            "{} candidates were still being simulated at shutdown and were not logged",
            t.candidates_unfinished
        ));
    }
    if cov.unique == 0 {
        out.push("no block records: nothing was observed in this period".into());
    }
    if cov.missing > 0 {
        out.push(format!(
            "{} blocks are missing from blocks-*.jsonl in {} gap(s), largest {} blocks \
             (downtime, restarts, or dropped WebSocket headers); no opportunities were seen in them",
            cov.missing, cov.gaps, cov.largest_gap
        ));
    }
    if cov.duplicates > 0 {
        out.push(format!(
            "{} blocks are recorded more than once (two writers on one data folder, or a late event logged by a version before 0.2.1)",
            cov.duplicates
        ));
    }
    for (name, r) in reads {
        if r.malformed > 0 {
            out.push(format!(
                "{} malformed lines in {name} logs were skipped",
                r.malformed
            ));
        }
        if r.torn_tail > 0 {
            out.push(format!(
                "{} {name} file(s) end in a cut-off line (crash, or the file is still being written)",
                r.torn_tail
            ));
        }
    }
    out
}

/// Whether market data could be trusted, and what checking it cost.
type Methods = fn(&HealthRecord) -> &BTreeMap<String, u64>;

/// What the quote checks did and did not cover: "0 wrong" must not read as
/// "all right" while pools were never compared.
fn coverage_lines(c: &QuoteCoverage) -> Vec<String> {
    let compared = c.compared;
    let full = c.coverable == c.pools && compared >= c.pools;
    let mut out = vec![format!(
        "  quote coverage:            {}: {compared} of {} pools compared, {} can be",
        if full {
            "COMPLETE"
        } else {
            "PARTIAL, not a full validation"
        },
        c.pools,
        c.coverable
    )];
    if !c.not_covered.is_empty() {
        let list: Vec<_> = c
            .not_covered
            .iter()
            .map(|(dex, n)| format!("{dex} ({n} pools)"))
            .collect();
        out.push(format!(
            "    NEVER COMPARED:          {}: no verified quoter configured",
            list.join(", ")
        ));
    }
    out
}

fn print_integrity(h: &HealthSummary) {
    // Runs of an older version did not count any of this.
    let runs: Vec<&RunInfo> = h.runs.iter().filter(|r| r.last.rpc_requests > 0).collect();
    if runs.is_empty() {
        return;
    }
    let sum = |f: fn(&HealthRecord) -> u64| runs.iter().map(|r| f(&r.last)).sum::<u64>();
    let max = |f: fn(&HealthRecord) -> u64| runs.iter().map(|r| f(&r.last)).max().unwrap_or(0);
    let secs: i64 = runs
        .iter()
        .filter_map(|r| Some(ts_secs(&r.last.ts)? - ts_secs(&r.first_ts)?))
        .sum();
    let minutes = secs as f64 / 60.0;
    let headers = sum(|r| r.headers_received);
    let per = |n: u64, d: f64| {
        if d > 0.0 {
            format!("{:.2}", n as f64 / d)
        } else {
            "n/a".into()
        }
    };
    let avg = |total: u64, n: u64| per(total, n as f64);
    println!();
    println!("0b. Market data checks (can the numbers be trusted?)");
    println!(
        "  trading halted:            {} times, {:.1} s in total, longest {:.1} s",
        sum(|r| r.state_halts),
        sum(|r| r.halted_ms) as f64 / 1e3,
        max(|r| r.longest_halt_ms) as f64 / 1e3
    );
    println!("  chain re-organisations:    {}", sum(|r| r.reorgs));
    println!(
        "  pools not trusted:         {} times ({} because of missed events)",
        sum(|r| r.pools_invalidated),
        sum(|r| r.missed_events)
    );
    println!(
        "  pool re-reads:             {}, {} ms on average, longest {} ms",
        sum(|r| r.pools_resynced),
        avg(sum(|r| r.resync_ms), sum(|r| r.pools_resynced)),
        max(|r| r.longest_resync_ms)
    );
    println!(
        "  not used, data untrusted:  {} route checks, {} evaluations, {} candidates",
        sum(|r| r.routes_skipped_untrusted),
        sum(|r| r.evals_skipped_halted),
        sum(|r| r.candidates_rejected_stale)
    );
    let (ok, bad, none) = (
        sum(|r| r.second_checks),
        sum(|r| r.second_disagreements),
        sum(|r| r.second_no_answer),
    );
    if ok + bad + none == 0 {
        println!("  provider agreement:        NOT CHECKED (VERIFY_HTTP_URL is not set): one provider was");
        println!("                             trusted for blocks and events, with nobody to contradict it");
    } else {
        println!(
            "  provider agreement:        {ok} agreed, {bad} disagreed, {none} no answer; {} ms per check",
            avg(sum(|r| r.second_check_ms), ok + bad)
        );
    }
    println!(
        "  quotes against the chain:  {} compared, {} wrong, {} without an answer",
        sum(|r| r.quotes_checked),
        sum(|r| r.quotes_wrong),
        sum(|r| r.quote_checks_failed)
    );
    if let Some(r) = runs.iter().rev().find(|r| r.last.quote_coverage.pools > 0) {
        for line in coverage_lines(&r.last.quote_coverage) {
            println!("{line}");
        }
    }
    for (name, n, retries) in [
        (
            "primary RPC requests:",
            sum(|r| r.rpc_requests),
            sum(|r| r.rpc_retries),
        ),
        (
            "second RPC requests:",
            sum(|r| r.second_rpc_requests),
            sum(|r| r.second_rpc_retries),
        ),
    ] {
        println!(
            "  {name:<26} {n}  ({} per minute, {} per block), {retries} of them retries",
            per(n, minutes),
            per(n, headers as f64)
        );
    }
    for (name, of) in [
        ("primary by method:", (|r| &r.rpc_methods) as Methods),
        ("second by method:", |r| &r.second_rpc_methods),
    ] {
        let mut all: BTreeMap<&str, u64> = BTreeMap::new();
        for (m, n) in runs.iter().flat_map(|r| of(&r.last)) {
            *all.entry(m).or_default() += n;
        }
        if !all.is_empty() {
            let all: Vec<_> = all.iter().map(|(m, n)| format!("{m} {n}")).collect();
            println!("  {name:<26} {}", all.join(", "));
        }
    }
    println!(
        "  sent as:                   {} WebSocket messages (primary), {} HTTP requests (second), {} JSON-RPC batches",
        sum(|r| r.rpc_messages),
        sum(|r| r.second_rpc_messages),
        sum(|r| r.rpc_batches)
    );
    println!(
        "  subscription messages:     {headers} headers, {} pool events",
        sum(|r| r.events_received)
    );
    println!(
        "  CPU / memory:              {}% of one core, {} MB",
        per(sum(|r| r.cpu_ms), secs as f64 * 10.0),
        max(|r| r.rss_kb) / 1024
    );
}

fn print_segments<'a, K: std::fmt::Display + 'a>(
    title: &str,
    rows: impl Iterator<Item = (K, &'a Segment)>,
    limit: usize,
) {
    let mut rows: Vec<(String, &Segment)> = rows.map(|(k, v)| (k.to_string(), v)).collect();
    if rows.is_empty() {
        return;
    }
    rows.sort_by(|a, b| {
        b.1.catchable_net_eth
            .total_cmp(&a.1.catchable_net_eth)
            .then(b.1.candidates.cmp(&a.1.candidates))
            .then(a.0.cmp(&b.0))
    });
    let total = rows.len();
    println!("  by {title}:");
    println!(
        "    {:<46} {:>7} {:>7} {:>6} {:>6} {:>6} {:>12}",
        "", "cand", "ok", "send", "rchk", "catch", "net ETH"
    );
    for (k, v) in rows.into_iter().take(limit) {
        let mut k = k;
        if k.chars().count() > 46 {
            k = k.chars().take(43).collect::<String>() + "...";
        }
        println!(
            "    {k:<46} {:>7} {:>7} {:>6} {:>6} {:>6} {:>12.6}",
            v.candidates, v.sim_ok, v.sendable, v.rechecked, v.catchable, v.catchable_net_eth
        );
    }
    if total > limit {
        println!("    ... {} more not shown", total - limit);
    }
}

pub fn run(dir: &Path, from: Option<&str>, to: Option<&str>) -> Result<bool> {
    let from = from.map(parse_day).transpose()?;
    let to = to.map(parse_day).transpose()?;
    let (from, to) = (from.as_deref(), to.as_deref());
    let (opps, opp_read) = read_jsonl::<OpportunityRecord>(dir, "opportunities", from, to)?;
    let (blocks, blk_read) = read_jsonl::<BlockLagRecord>(dir, "blocks", from, to)?;
    let (healths, health_read) = read_jsonl::<HealthRecord>(dir, HEALTH_PREFIX, from, to)?;
    let ws_lag: HashMap<u64, f64> = blocks
        .iter()
        .filter_map(|b| Some((b.block, b.ws_lag_ms?)))
        .collect();
    let s = summarise_with_lag(opps, &ws_lag);
    let cov = coverage(&blocks);
    let lag = summarise_lag(blocks);
    let health = summarise_health(healths, chrono::Utc::now().timestamp());
    let totals = loss_totals(&health);
    let problems = data_problems(
        &health,
        &totals,
        &cov,
        &[
            ("opportunities", &opp_read),
            ("blocks", &blk_read),
            ("health", &health_read),
        ],
    );

    println!("Shadow report for {}", dir.display());
    if from.is_some() || to.is_some() {
        println!(
            "  files dated:               {} .. {}",
            from.unwrap_or("start"),
            to.unwrap_or("end")
        );
    }
    println!(
        "  files read:                {} opportunities, {} blocks, {} health",
        opp_read.files, blk_read.files, health_read.files
    );
    println!(
        "  blocks covered:            {:?} .. {:?}",
        cov.first, cov.last
    );
    println!("  candidates logged:         {}", s.records);

    println!();
    println!("0. Data health");
    println!(
        "  runs:                      {} ({} stopped cleanly{})",
        health.runs.len(),
        health.runs.iter().filter(|r| r.clean_stop).count(),
        if health.running.is_some() {
            ", 1 running now"
        } else {
            ""
        }
    );
    if let Some(last) = health.runs.last() {
        println!(
            "  last health record:        {} ({}, mode {})",
            last.last.ts, last.last.event, last.last.mode
        );
    }
    println!(
        "  block coverage:            {} of {} blocks ({}), {} missing",
        cov.unique,
        match (cov.first, cov.last) {
            (Some(a), Some(b)) => (b - a + 1).to_string(),
            _ => "0".into(),
        },
        cov.percent()
            .map(|p| format!("{p:.3}%"))
            .unwrap_or_else(|| "n/a".into()),
        cov.missing
    );
    println!(
        "  records lost:              {} opportunities, {} blocks ({} I/O errors)",
        totals.opportunities_lost, totals.blocks_lost, totals.journal_io_errors
    );
    println!(
        "  candidates not simulated:  {} (queue full), {} (unfinished at stop)",
        totals.candidates_dropped_queue_full, totals.candidates_unfinished
    );
    println!(
        "  skipped by pre-filter:     {} (predicted net below min_predicted_net_eth; intended, not a loss)",
        totals.candidates_prefiltered
    );
    println!(
        "  headers skipped by RPC:    {} (blocks whose newHeads message never arrived)",
        totals.headers_skipped
    );
    println!(
        "  dropped by our buffer:     {} events, {} headers  (we fell behind the stream; should be 0)",
        totals.stream_events_dropped, totals.stream_headers_dropped
    );
    if !cov.duplicate_blocks.is_empty() {
        println!(
            "  duplicate block numbers:   {}",
            cov.duplicate_blocks
                .iter()
                .map(|b| b.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !cov.gap_ranges.is_empty() {
        println!(
            "  missing block ranges:      {}",
            cov.gap_ranges
                .iter()
                .map(|(a, b)| if a == b {
                    a.to_string()
                } else {
                    format!("{a}-{b} ({})", b - a + 1)
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
        if totals.headers_skipped > 0 && totals.journal_io_errors == 0 && totals.blocks_lost == 0 {
            println!(
                "    (the RPC skipped {} headers and no block record was lost on our side, \
                 so gaps come from the provider's stream, not from our logging)",
                totals.headers_skipped
            );
        }
    }
    println!(
        "  reconnects / resync fails: {} / {}",
        totals.session_errors, totals.resync_failures
    );
    if totals.provider_refusals > 0 {
        println!(
            "  provider refusals:         {}  (sessions refused: quota, plan limit or key; the bot paused up to 15 min between tries)",
            totals.provider_refusals
        );
    }
    println!(
        "  drift re-reads / replayed: {} / {}  (pools re-read after a mismatch / events replayed after a re-read)",
        totals.drift_resyncs, totals.resync_replayed_events
    );
    if problems.is_empty() {
        println!("  verdict:                   CLEAN (no known loss in these files)");
    } else {
        println!("  verdict:                   INCOMPLETE. The metrics below undercount:");
        for p in &problems {
            println!("    - {p}");
        }
    }
    if health.running.is_some() {
        println!("  (the running process's counts are as of its last heartbeat)");
    }

    print_integrity(&health);

    println!();
    println!("1. WebSocket event lag (block timestamp -> pool mirror updated)");
    println!(
        "  blocks seen:               {} ({} touched our pools)",
        lag.blocks, lag.blocks_with_logs
    );
    println!(
        "  mirror updated:            {}",
        spread(&lag.ws_lag_ms, "ms", 1)
    );
    println!(
        "  header received:           {}",
        spread(&lag.header_lag_ms, "ms", 1)
    );
    println!(
        "  our processing per block:  {}",
        spread(&lag.mirror_us, "us", 0)
    );
    println!(
        "  ms block timestamps:       {} of {} blocks (others use whole seconds, up to 0.8 s early)",
        lag.ms_timestamps, lag.blocks
    );
    println!("  (Base timestamps mark when a block was opened, so these include block");
    println!("   build and delivery time; compare days and RPC providers, not absolutes.)");

    println!();
    println!(
        "2. Simulation pass rate (real contract via eth_call; via revm with SIM_BACKEND=revm)"
    );
    println!("  simulated:                 {}", s.simulated);
    println!(
        "  passed:                    {}  ({})",
        s.sim_ok,
        pct(s.sim_ok, s.simulated)
    );
    println!(
        "  reverted:                  {}  ({})",
        s.simulated - s.sim_ok,
        pct(s.simulated - s.sim_ok, s.simulated)
    );
    println!(
        "  model mismatches:          {}  (our math said profit, contract reverted)",
        s.model_mismatches
    );
    if s.mismatches_stale_state + s.mismatches_state_matched > 0 {
        println!(
            "    state drift:             {}  (bot's copy of a pool differed from the chain: missed/late event)",
            s.mismatches_stale_state
        );
        println!(
            "    pools matched the chain: {}  (math or V3 tick map: investigate these)",
            s.mismatches_state_matched
        );
        let mut pools: Vec<_> = s.drift_pools.iter().collect();
        pools.sort_by(|a, b| b.1.cmp(a.1));
        for (pool, n) in pools.into_iter().take(5) {
            println!("      {n:>5}  {pool}");
        }
    }

    println!();
    println!("3. One-block-later survival, net of fees");
    let threshold = match s.thresholds.as_slice() {
        [] => "net > 0 (older records carry no threshold)".to_string(),
        [t] => format!("net >= {t} ETH and > 0 (min_profit_eth)"),
        ts => format!(
            "net >= min_profit_eth of each record ({} different values: {:?})",
            ts.len(),
            ts
        ),
    };
    println!("  live send threshold:       {threshold}");
    println!(
        "  profitable after fees:     {}  (existing block, net > 0)",
        s.sim_profitable
    );
    println!(
        "  would be sent:             {}  ({} re-checked next block with fees)",
        s.sendable, s.rechecked
    );
    println!("  next-block outcome of those, after the same transaction's L2 gas + L1 fee:");
    for (o, n) in &s.outcomes {
        println!("    {:<46} {n:>8}  {:>6}", o.label(), pct(*n, s.sendable));
    }
    println!(
        "  catchable:                 {}  ({} of re-checked)",
        s.catchable,
        pct(s.catchable, s.rechecked)
    );
    println!(
        "  catchable net profit:      {:.6} ETH  (next-block net; {:.6} ETH at the existing block)",
        s.catchable_net_eth, s.catchable_existing_net_eth
    );
    let incomplete = s
        .outcomes
        .get(&NextBlockOutcome::CatchableFeesIncomplete)
        .copied()
        .unwrap_or(0);
    let legacy = s
        .outcomes
        .get(&NextBlockOutcome::LegacyGrossOnly)
        .copied()
        .unwrap_or(0);
    if incomplete > 0 {
        println!(
            "  NOTE: {incomplete} more looked catchable but used a fallback fee input; they are NOT counted."
        );
    }
    if legacy > 0 {
        println!(
            "  NOTE: {legacy} records come from an older version that only checked gross profit one"
        );
        println!("        block later; they are NOT counted as catchable.");
    }

    println!();
    println!("4. Net profit after L2 gas + L1 data fee (passed simulations, existing block)");
    println!(
        "  net per opportunity:       {}",
        spread(&s.net_eth, "ETH", 6)
    );
    println!(
        "  net one block later:       {}",
        spread(&s.next_net_eth, "ETH", 6)
    );
    // Fees on Base are tiny (thousands of gwei for L2 gas, often under one
    // gwei for the L1 data fee), so they are shown in gwei: 1 gwei = 1e-9 ETH.
    println!(
        "  total fee subtracted:      {}",
        spread(&to_gwei(&s.gas_cost_eth), "gwei", 3)
    );
    println!(
        "  of which L1 data fee:      {}",
        spread(&to_gwei(&s.l1_fee_eth), "gwei", 4)
    );
    let counts = bucket_counts(&s.net_eth);
    for ((label, _, _), n) in NET_BUCKETS.iter().zip(counts) {
        println!("    {label:<18} {n:>8}  {:>6}", pct(n, s.net_eth.len()));
    }
    println!(
        "  fee estimate incomplete:   {} passed simulations used a fallback fee input",
        s.sim_fees_incomplete
    );
    println!(
        "  net unavailable:           {} passed simulations (no base fee or price; not counted as 0)",
        s.sim_net_unavailable
    );
    if s.sim_fees_legacy > 0 {
        println!(
            "  older records:             {} passed simulations without a measured fee total",
            s.sim_fees_legacy
        );
    }
    for (issue, n) in &s.fee_issues {
        println!("    {issue:<46} {n:>8}");
    }

    if s.tx_sent > 0 {
        println!();
        println!(
            "  live transactions:         {} sent, {} succeeded",
            s.tx_sent, s.tx_success
        );
    }

    print_speed_and_pins(&s);
    print_local(&s.local, &totals);

    println!();
    println!("5. Where results come from (cand = candidates, ok = passed simulation,");
    println!(
        "   send = would be sent, rchk = re-checked, catch = catchable, net = next-block net)"
    );
    print_segments("route (top 10 by catchable net)", s.by_route.iter(), 10);
    print_segments("pool (top 10 by catchable net)", s.by_pool.iter(), 10);
    print_segments("trade size", s.by_size.iter(), SIZE_BANDS.len() + 1);
    print_segments(
        "event lag of the block",
        s.by_lag.iter(),
        LAG_BANDS.len() + 1,
    );
    print_segments("simulation outcome (top 10)", s.by_sim_outcome.iter(), 10);

    println!();
    println!("What this report cannot tell you:");
    println!("  - \"Catchable\" means the same transaction, simulated one block later with its");
    println!("    own gas estimate, the latest base fee, our priority fee and the L1 data fee,");
    println!("    still cleared the live threshold. It does not mean our transaction would have");
    println!("    been included first: ordering, other bots' priority fees and private order");
    println!("    flow are not modelled. It is an upper bound, not expected income.");
    println!("  - Fees are estimates: gas is eth_estimateGas (usually above gas used), the base");
    println!("    fee is the latest header's, not the inclusion block's, and the priority fee");
    println!("    is our configured bid. A real bid would likely need to be higher to win.");
    println!("  - Profit is valued in ETH at our own pool prices at the candidate's block,");
    println!("    also for the next-block recheck. Nothing here is realised profit.");
    println!("  - Nothing here measures live-trading safety; the live path is not exercised.");
    println!("  - Blocks we did not see (see data health) are not in any number above.");
    Ok(problems.is_empty())
}

/// Base builds a block every 200 ms and snapshots its transaction pool when
/// the next one starts; a block reaches a well-connected node about 120 ms
/// after it starts building (docs.base.org, transaction ordering). That
/// leaves roughly 80 ms from seeing a block to having a transaction at the
/// builder for the very next block, network time included.
pub const NEXT_BLOCK_BUDGET_MS: f64 = 80.0;

fn share_within(values: &[f64], limit: f64) -> String {
    let n = values.iter().filter(|v| **v <= limit).count();
    format!("{n} of {} ({})", values.len(), pct(n, values.len()))
}

fn print_speed_and_pins(s: &Summary) {
    if s.ready_ms.is_empty() && s.pins_checked == 0 {
        return;
    }
    println!();
    println!("6. Speed and state pins (from the first pool event of a block reaching us)");
    println!(
        "  candidate ready (our math):  {}",
        spread(&s.ready_ms, "ms", 1)
    );
    println!(
        "  eth_call finished:           {}",
        spread(&s.sim_done_ms, "ms", 1)
    );
    println!(
        "  ready within {NEXT_BLOCK_BUDGET_MS:.0} ms:          {}  (could make the next block)",
        share_within(&s.ready_ms, NEXT_BLOCK_BUDGET_MS)
    );
    println!(
        "  eth_call done within {NEXT_BLOCK_BUDGET_MS:.0} ms:  {}  (today's live path waits for this, and one more call)",
        share_within(&s.sim_done_ms, NEXT_BLOCK_BUDGET_MS)
    );
    if s.pins_checked > 0 {
        println!(
            "  state pins located:          {} of {} candidates had every route pool's price slot",
            s.pins_all_found, s.pins_checked
        );
        println!(
            "  pins matched at the block:   {} ({} of checked; a pinned transaction was eligible)",
            s.pins_matched,
            pct(s.pins_matched, s.pins_checked)
        );
        let get = |k: (bool, bool)| s.pins_next.get(&k).copied().unwrap_or(0);
        println!("  one block later (would-send trades with pins):");
        println!(
            "    closed, pins broke:        {:>6}  (held back by Base: no fee paid)",
            get((false, false))
        );
        println!(
            "    closed, pins held:         {:>6}  (would have been included and reverted)",
            get((false, true))
        );
        println!(
            "    catchable, pins held:      {:>6}  (the same pinned transaction still lands)",
            get((true, true))
        );
        println!(
            "    catchable, pins broke:     {:>6}  (needs a fresh pinned transaction for the new state)",
            get((true, false))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(
        block: u64,
        sim_ok: Option<bool>,
        net: Option<f64>,
        open: Option<bool>,
        predicted: f64,
    ) -> OpportunityRecord {
        OpportunityRecord {
            block,
            route: "WETH>USDC>WETH".into(),
            sim_ok,
            sim_net_eth: net,
            still_open_next_block: open,
            predicted_net_eth: Some(predicted),
            ..Default::default()
        }
    }

    /// A record as the current version writes it: existing-block net, then
    /// the net-of-fee recheck one block later (`next` = Some(net) if it passed).
    fn checked(block: u64, net: f64, next: Option<Option<f64>>) -> OpportunityRecord {
        let mut r = rec(block, Some(true), Some(net), None, net);
        r.min_profit_eth = Some(0.0001);
        r.sim_gas_cost_eth = Some(0.00001);
        r.l1_fee_eth = Some(0.000004);
        if let Some(next) = next {
            r.next_block = Some(block + 1);
            r.next_sim_ok = Some(next.is_some());
            r.next_net_eth = next;
            // What the old code wrote: gross profit still positive.
            r.still_open_next_block = Some(next.is_some());
        }
        r
    }

    #[test]
    fn quote_coverage_never_looks_complete_when_it_is_not() {
        let mut c = QuoteCoverage {
            pools: 10,
            coverable: 7,
            compared: 7,
            ..Default::default()
        };
        c.not_covered.insert("pancakeswap_v3".into(), 3);
        let t = coverage_lines(&c).join("\n");
        assert!(t.contains("PARTIAL"), "{t}");
        assert!(t.contains("7 of 10 pools compared"), "{t}");
        assert!(t.contains("NEVER COMPARED") && t.contains("pancakeswap_v3 (3 pools)"));
        // All can be, but not all were yet.
        let mut c = QuoteCoverage {
            pools: 10,
            coverable: 10,
            compared: 9,
            ..Default::default()
        };
        assert!(coverage_lines(&c)[0].contains("PARTIAL"));
        c.compared = 10;
        assert!(coverage_lines(&c)[0].contains("COMPLETE"));
    }

    #[test]
    fn flags_runs_whose_blocks_stopped_before_the_end() {
        let hb = |ts: &str, head: Option<u64>, event: &str| {
            let mut r = health("a", event, ts);
            r.head_block = head;
            r
        };
        // Blocks advance, then stop at 500 from 06:25 while heartbeats go on to 06:40.
        let recs = vec![
            hb("2026-12-19T06:00:00Z", None, "start"),
            hb("2026-12-19T06:24:00Z", Some(400), "heartbeat"),
            hb("2026-12-19T06:25:00Z", Some(500), "heartbeat"),
            hb("2026-12-19T06:26:00Z", Some(500), "heartbeat"),
            hb("2026-12-19T06:40:00Z", Some(500), "stop"),
        ];
        let h = summarise_health(recs, at("2026-12-19T07:00:00Z"));
        let st = h.runs[0].longest_stall.clone().unwrap();
        assert_eq!((st.head, st.secs, st.to_end), (500, 900, true));
        assert_eq!(st.since_ts, "2026-12-19T06:25:00Z");
        let p = data_problems(&h, &loss_totals(&h), &full(), &[]);
        assert!(
            p.iter()
                .any(|x| x.contains("no blocks recorded since 2026-12-19T06:25:00Z")),
            "{p:?}"
        );

        // A short pause (2 min) is not flagged; a longer mid-run one is, without "since".
        let recs = vec![
            hb("2026-12-19T06:00:00Z", Some(1), "heartbeat"),
            hb("2026-12-19T06:02:00Z", Some(1), "heartbeat"),
            hb("2026-12-19T06:03:00Z", Some(2), "heartbeat"),
            hb("2026-12-19T06:10:00Z", Some(2), "heartbeat"),
            hb("2026-12-19T06:11:00Z", Some(3), "stop"),
        ];
        let h = summarise_health(recs, at("2026-12-19T07:00:00Z"));
        let st = h.runs[0].longest_stall.clone().unwrap();
        assert_eq!((st.head, st.secs, st.to_end), (2, 420, false));
        let p = data_problems(&h, &loss_totals(&h), &full(), &[]);
        assert!(
            p.iter()
                .any(|x| x.contains("no new blocks from 2026-12-19T06:03:00Z")),
            "{p:?}"
        );
        let recs = vec![
            hb("2026-12-19T06:00:00Z", Some(1), "heartbeat"),
            hb("2026-12-19T06:02:00Z", Some(1), "heartbeat"),
            hb("2026-12-19T06:03:00Z", Some(2), "stop"),
        ];
        assert_eq!(summarise_health(recs, 0).runs[0].longest_stall, None);
    }

    #[test]
    fn splits_mismatches_by_drift_check() {
        let mut stale = rec(1, Some(false), None, None, 0.001);
        stale.state_drift = Some(vec![
            "uniswap_v3:0xA: price +8.00 bps, tick 10 vs 0".into(),
            "aerodrome:0xB: price +1.00 bps, reserve0 +0.00 bps, reserve1 +1.00 bps".into(),
        ]);
        let mut stale2 = rec(2, Some(false), None, None, 0.001);
        stale2.state_drift = Some(vec!["uniswap_v3:0xA: price +3.00 bps".into()]);
        let mut matched = rec(3, Some(false), None, None, 0.001);
        matched.state_drift = Some(vec![]);
        // Older record without a drift check, and a revert we did not expect to pay.
        let old = rec(4, Some(false), None, None, 0.001);
        let mut loss = rec(5, Some(false), None, None, -0.001);
        loss.state_drift = Some(vec!["x:0xC: price +1.00 bps".into()]);
        let s = summarise(vec![stale, stale2, matched, old, loss]);
        assert_eq!(s.model_mismatches, 4);
        assert_eq!(
            (s.mismatches_stale_state, s.mismatches_state_matched),
            (2, 1)
        );
        assert_eq!(s.drift_pools["uniswap_v3:0xA"], 2);
        assert_eq!(s.drift_pools["aerodrome:0xB"], 1);
        assert!(!s.drift_pools.contains_key("x:0xC"));
    }

    #[test]
    fn speed_and_pins_are_counted() {
        let mut a = checked(1, 0.001, Some(Some(0.001)));
        a.pools = vec!["uniswap_v3:0x1".into(), "aerodrome:0x2".into()];
        a.ready_ms = Some(20.0);
        a.sim_done_ms = Some(140.0);
        a.pins_found = Some(2);
        a.pins_match = Some(true);
        a.pins_hold_next_block = Some(true);
        let mut b = checked(2, 0.001, Some(None));
        b.pools = vec!["uniswap_v3:0x1".into(), "aerodrome:0x2".into()];
        b.ready_ms = Some(90.0);
        b.pins_found = Some(2);
        b.pins_match = Some(true);
        b.pins_hold_next_block = Some(false);
        let mut c = checked(3, 0.001, None);
        c.pools = vec!["uniswap_v3:0x1".into(), "aerodrome:0x2".into()];
        c.pins_found = Some(1);
        c.pins_match = Some(false);
        let s = summarise(vec![a, b, c]);
        assert_eq!(s.ready_ms, vec![20.0, 90.0]);
        assert_eq!(s.sim_done_ms, vec![140.0]);
        assert_eq!(
            (s.pins_checked, s.pins_all_found, s.pins_matched),
            (3, 2, 2)
        );
        assert_eq!(s.pins_next.get(&(true, true)), Some(&1));
        assert_eq!(s.pins_next.get(&(false, false)), Some(&1));
        assert_eq!(
            share_within(&s.ready_ms, NEXT_BLOCK_BUDGET_MS),
            "1 of 2 (50.0%)"
        );
    }

    #[test]
    fn counts_catchable_and_mismatches() {
        let s = summarise(vec![
            checked(10, 0.01, Some(Some(0.009))),
            checked(11, 0.02, Some(None)), // reverted next block
            rec(12, Some(true), Some(-0.001), None, 0.001),
            rec(13, Some(false), None, None, 0.005),
            rec(9, None, None, None, -0.1),
        ]);
        assert_eq!(s.records, 5);
        assert_eq!(s.sim_ok, 3);
        assert_eq!(s.sim_profitable, 2);
        assert_eq!(s.sendable, 2);
        assert_eq!(s.catchable, 1);
        assert!((s.catchable_net_eth - 0.009).abs() < 1e-12);
        assert!((s.catchable_existing_net_eth - 0.01).abs() < 1e-12);
        assert_eq!(s.model_mismatches, 1);
        assert_eq!(
            (s.mismatches_stale_state, s.mismatches_state_matched),
            (0, 0)
        );
        assert_eq!((s.first_block, s.last_block), (Some(9), Some(13)));
        assert_eq!(s.simulated, 4);
        assert_eq!(s.rechecked, 2);
        assert_eq!(s.outcomes[&NextBlockOutcome::Closed], 1);
        assert_eq!(s.net_eth.len(), 3);
        assert_eq!(bucket_counts(&s.net_eth), [1, 0, 0, 0, 2, 0]);
    }

    /// The old report counted "still open" from the gross check alone. A trade
    /// whose gross profit survives but whose fees exceed it is not catchable.
    #[test]
    fn gross_positive_but_net_negative_next_block_is_not_catchable() {
        let mut r = checked(10, 0.01, Some(Some(-0.00002)));
        r.next_sim_profit = Some(0.00001); // gross still positive
        assert_eq!(r.still_open_next_block, Some(true));
        let s = summarise(vec![r]);
        assert_eq!(s.catchable, 0, "gross-only classification must not count");
        assert_eq!(s.catchable_net_eth, 0.0);
        assert_eq!(s.outcomes[&NextBlockOutcome::NetLoss], 1);
    }

    #[test]
    fn report_totals_use_next_block_net_not_existing_block_net() {
        let s = summarise(vec![
            checked(10, 0.05, Some(Some(0.001))),
            checked(20, 0.03, Some(Some(0.002))),
        ]);
        assert_eq!(s.catchable, 2);
        assert!((s.catchable_net_eth - 0.003).abs() < 1e-12);
        assert!((s.catchable_existing_net_eth - 0.08).abs() < 1e-12);
        let route = &s.by_route["WETH>USDC>WETH"];
        assert_eq!((route.catchable, route.sendable), (2, 2));
        assert!((route.catchable_net_eth - 0.003).abs() < 1e-12);
    }

    #[test]
    fn below_threshold_incomplete_unavailable_and_legacy_are_not_catchable() {
        let below = checked(1, 0.01, Some(Some(0.00005))); // > 0 but < 0.0001
        let mut incomplete = checked(2, 0.01, Some(Some(0.005)));
        incomplete.next_fee_issues = vec![arb_core::profit::ISSUE_L1_FEE_LAST_MEASURED.into()];
        let unavailable = checked(3, 0.01, Some(None));
        let mut unavailable = unavailable;
        unavailable.next_sim_ok = Some(true); // passed, but no base fee: net unknown
        unavailable.next_fee_issues = vec![arb_core::profit::ISSUE_BASE_FEE_UNKNOWN.into()];
        let legacy = rec(4, Some(true), Some(0.01), Some(true), 0.01); // old gross-only
        let not_rechecked = checked(5, 0.01, None);
        let mut below_existing = checked(6, 0.00005, Some(Some(0.01))); // never sent
        below_existing.sim_fee_issues = vec![];
        let s = summarise(vec![
            below,
            incomplete,
            unavailable,
            legacy,
            not_rechecked,
            below_existing,
        ]);
        assert_eq!(s.catchable, 0);
        assert_eq!(s.catchable_net_eth, 0.0);
        let o = |k| s.outcomes.get(&k).copied().unwrap_or(0);
        assert_eq!(o(NextBlockOutcome::BelowThreshold), 1);
        assert_eq!(o(NextBlockOutcome::CatchableFeesIncomplete), 1);
        assert_eq!(o(NextBlockOutcome::NetUnavailable), 1);
        assert_eq!(o(NextBlockOutcome::LegacyGrossOnly), 1);
        assert_eq!(o(NextBlockOutcome::NotRechecked), 1);
        // Existing-block net under the threshold: live would not send it.
        assert_eq!(s.sendable, 5);
        assert_eq!(s.fee_issues.values().sum::<usize>(), 2);
    }

    #[test]
    fn existing_block_fee_problems_are_counted_not_zeroed() {
        let mut fallback = checked(1, 0.01, None);
        fallback.sim_fee_issues = vec![arb_core::profit::ISSUE_GAS_ESTIMATE_FAILED.into()];
        let mut no_net = rec(2, Some(true), None, None, 0.01);
        no_net.sim_fee_issues = vec![arb_core::profit::ISSUE_BASE_FEE_UNKNOWN.into()];
        let legacy = rec(3, Some(true), Some(0.01), None, 0.01); // no sim_gas_cost_eth
        let s = summarise(vec![fallback, no_net, legacy]);
        assert_eq!(s.sim_fees_incomplete, 1);
        assert_eq!(s.sim_net_unavailable, 1);
        assert_eq!(s.sim_fees_legacy, 1);
        assert_eq!(s.net_eth.len(), 2, "unknown net is not pushed as 0");
        assert_eq!(s.gas_cost_eth.len(), 1, "predicted cost is not mixed in");
    }

    #[test]
    fn segments_by_size_lag_pool_and_outcome() {
        let mut a = checked(10, 0.01, Some(Some(0.005)));
        a.amount_in_eth = Some(2.0);
        a.pools = vec!["uni:0xa".into(), "aero:0xb".into()];
        let mut b = rec(11, Some(false), None, None, 0.001);
        b.sim_error = Some("execution reverted: InsufficientProfit(1, 2)".into());
        b.amount_in_eth = Some(0.05);
        b.pools = vec!["uni:0xa".into()];
        let lag = HashMap::from([(10u64, 300.0), (11u64, 2500.0)]);
        let s = summarise_with_lag(vec![a, b], &lag);
        assert_eq!(s.by_size["1 to 10 ETH"].catchable, 1);
        assert_eq!(s.by_size["< 0.1 ETH"].candidates, 1);
        assert_eq!(s.by_lag["250 to 500 ms"].catchable, 1);
        assert_eq!(s.by_lag[">= 2 s"].candidates, 1);
        assert_eq!(s.by_pool["uni:0xa"].candidates, 2);
        assert_eq!(s.by_pool["aero:0xb"].catchable, 1);
        assert_eq!(s.by_sim_outcome["passed"].catchable, 1);
        assert_eq!(
            s.by_sim_outcome["reverted: InsufficientProfit"].candidates,
            1
        );
        // Records with no size or lag land in "unknown", not in a band.
        let s = summarise(vec![rec(1, None, None, None, 0.0)]);
        assert_eq!(s.by_size["unknown"].candidates, 1);
        assert_eq!(s.by_lag["unknown"].candidates, 1);
    }

    #[test]
    fn error_classes_are_short_and_stable() {
        let sel = alloy::primitives::keccak256("InsufficientProfit(uint256,uint256)".as_bytes());
        let data = format!(
            "server returned an error response: error code 3: execution reverted, data: \"0x{}00ff\"",
            alloy::primitives::hex::encode(&sel[..4])
        );
        assert_eq!(error_class(&data), "InsufficientProfit");
        assert_eq!(error_class("execution reverted: BAL#102 extra"), "BAL#102");
        assert_eq!(
            error_class("execution reverted, data: \"0xdeadbeef\""),
            "selector 0xdeadbeef"
        );
        let long = "x".repeat(300);
        assert_eq!(error_class(&long).chars().count(), 43);
    }

    #[test]
    fn percentiles_and_lag() {
        let v = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile(&v, 50.0), Some(3.0));
        assert_eq!(percentile(&v, 100.0), Some(5.0));
        assert_eq!(percentile(&v, 0.0), Some(1.0));
        assert_eq!(percentile(&[], 50.0), None);
        let l = summarise_lag(vec![
            BlockLagRecord {
                block: 1,
                header_lag_ms: Some(120.0),
                ws_lag_ms: Some(130.0),
                logs: 2,
                mirror_us: 40,
                ..Default::default()
            },
            BlockLagRecord {
                block: 2,
                header_lag_ms: Some(110.0),
                ..Default::default()
            },
        ]);
        assert_eq!((l.blocks, l.blocks_with_logs), (2, 1));
        assert_eq!(l.ws_lag_ms, vec![130.0]);
        assert_eq!(l.header_lag_ms.len(), 2);
    }

    fn health(run: &str, event: &str, ts: &str) -> HealthRecord {
        HealthRecord {
            run_id: run.into(),
            event: event.into(),
            ts: ts.into(),
            mode: "shadow".into(),
            ..Default::default()
        }
    }

    /// Coverage with every block present.
    fn full() -> Coverage {
        Coverage {
            first: Some(1),
            last: Some(3),
            unique: 3,
            ..Default::default()
        }
    }

    fn at(ts: &str) -> i64 {
        ts_secs(ts).unwrap()
    }

    #[test]
    fn coverage_counts_gaps_and_duplicates() {
        let b = |n| BlockLagRecord {
            block: n,
            block_timestamp: Some(1),
            ..Default::default()
        };
        let c = coverage(&[b(10), b(11), b(15), b(15), b(16), b(20)]);
        assert_eq!((c.first, c.last), (Some(10), Some(20)));
        assert_eq!((c.unique, c.duplicates), (5, 1));
        assert_eq!((c.missing, c.gaps, c.largest_gap), (6, 2, 3));
        assert_eq!(c.duplicate_blocks, vec![15]);
        assert_eq!(c.gap_ranges, vec![(12, 14), (17, 19)]);
        assert!((c.percent().unwrap() - 100.0 * 5.0 / 11.0).abs() < 1e-9);
        assert_eq!(coverage(&[]).percent(), None);
    }

    #[test]
    fn unclean_runs_are_flagged_but_the_running_one_is_not() {
        let recs = vec![
            health("a", "start", "2026-12-01T00:00:00Z"),
            health("a", "stop", "2026-12-01T00:01:00Z"),
            health("b", "start", "2026-12-01T02:00:00Z"),
            health("b", "heartbeat", "2026-12-01T02:01:00Z"), // then killed
            health("c", "start", "2026-12-01T03:00:00Z"),
            health("c", "heartbeat", "2026-12-01T03:01:00Z"),
        ];
        let h = summarise_health(recs, at("2026-12-01T03:02:00Z"));
        assert_eq!(h.runs.len(), 3);
        assert_eq!(h.running.as_deref(), Some("c"));
        let p = data_problems(&h, &loss_totals(&h), &full(), &[]);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("1 run(s) ended without a clean stop") && p[0].contains("b ("));

        // Much later, with no new heartbeat, "c" is no longer running: it died too.
        let h = summarise_health(
            vec![
                health("c", "start", "2026-12-01T03:00:00Z"),
                health("c", "heartbeat", "2026-12-01T03:01:00Z"),
            ],
            at("2026-12-01T05:00:00Z"),
        );
        assert_eq!(h.running, None);
        assert_eq!(data_problems(&h, &loss_totals(&h), &full(), &[]).len(), 1);
    }

    #[test]
    fn losses_and_missing_health_make_the_verdict_incomplete() {
        // No health at all: never "clean".
        let none = summarise_health(vec![], 0);
        assert!(!data_problems(&none, &loss_totals(&none), &full(), &[]).is_empty());

        let mut stop = health("a", "stop", "2026-12-01T01:00:00Z");
        stop.candidates_dropped_queue_full = 4;
        // Pre-filtered candidates are intended, never a data problem.
        stop.candidates_prefiltered = 1_000;
        stop.headers_skipped = 5;
        stop.stream_events_dropped = 7;
        stop.stream_headers_dropped = 2;
        stop.journals = vec![arb_core::journal::JournalHealth {
            name: "opportunities".into(),
            dropped_queue_full: 2,
            lost_io: 1,
            ..Default::default()
        }];
        let h = summarise_health(
            vec![health("a", "start", "2026-12-01T00:59:00Z"), stop],
            at("2026-12-02T00:00:00Z"),
        );
        let t = loss_totals(&h);
        assert_eq!(
            (t.opportunities_lost, t.candidates_dropped_queue_full),
            (3, 4)
        );
        assert_eq!((t.candidates_prefiltered, t.headers_skipped), (1_000, 5));
        assert_eq!((t.stream_events_dropped, t.stream_headers_dropped), (7, 2));
        let reads = ReadStats {
            malformed: 1,
            ..Default::default()
        };
        let p = data_problems(&h, &t, &full(), &[("blocks", &reads)]);
        // Queue drops, lost opportunity records, our buffer's dropped
        // events, malformed lines.
        assert_eq!(p.len(), 4, "{p:?}");
        assert!(p
            .iter()
            .any(|x| x.contains("7 pool events were dropped by our own")));

        // A clean, loss-free run with full coverage is CLEAN.
        let h = summarise_health(
            vec![
                health("a", "start", "2026-12-01T00:00:00Z"),
                health("a", "heartbeat", "2026-12-01T00:01:00Z"),
                health("a", "stop", "2026-12-01T00:01:30Z"),
            ],
            at("2026-12-02T00:00:00Z"),
        );
        assert!(data_problems(&h, &loss_totals(&h), &full(), &[]).is_empty());
    }

    #[test]
    fn heartbeat_silence_is_flagged() {
        let h = summarise_health(
            vec![
                health("a", "start", "2026-12-01T00:00:00Z"),
                health("a", "heartbeat", "2026-12-01T00:10:00Z"),
                health("a", "stop", "2026-12-01T00:10:30Z"),
            ],
            at("2026-12-02T00:00:00Z"),
        );
        let p = data_problems(&h, &loss_totals(&h), &full(), &[]);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("without a heartbeat"));
    }

    #[test]
    fn reads_files_in_range_and_counts_bad_and_torn_lines() {
        let dir = std::env::temp_dir().join(format!(
            "report-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let line = |b: u64| {
            format!("{{\"ts\":\"\",\"chain\":\"base\",\"block\":{b},\"block_timestamp\":1,\"header_lag_ms\":null,\"ws_lag_ms\":null,\"logs\":0,\"mirror_us\":0}}\n")
        };
        std::fs::write(dir.join("blocks-2026-12-01.jsonl"), line(1) + "garbage\n").unwrap();
        std::fs::write(
            dir.join("blocks-2026-12-02.jsonl"),
            line(2) + "{\"ts\":\"\",\"chain\"",
        )
        .unwrap();
        std::fs::write(dir.join("blocks-2026-12-03.jsonl"), line(3)).unwrap();
        std::fs::write(dir.join("opportunities-2026-12-02.jsonl"), "").unwrap();

        let (all, st) = read_jsonl::<BlockLagRecord>(&dir, "blocks", None, None).unwrap();
        assert_eq!(
            all.iter().map(|r| r.block).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            st,
            ReadStats {
                files: 3,
                records: 3,
                malformed: 1,
                torn_tail: 1
            }
        );
        let (some, st) =
            read_jsonl::<BlockLagRecord>(&dir, "blocks", Some("2026-12-02"), Some("2026-12-02"))
                .unwrap();
        assert_eq!(some.len(), 1);
        assert_eq!((st.files, st.malformed, st.torn_tail), (1, 0, 1));
        assert!(parse_day("2026-12-1").is_err());
        assert!(parse_day("2026-12-01").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn local_simulation_is_compared_only_when_both_answered() {
        let run = |ok: Option<bool>, parity: Option<Parity>, drift: Option<Vec<String>>| {
            let mut r = rec(1, ok, None, None, 0.001);
            r.local_us = Some(150.0);
            r.local_ok = ok;
            r.local_gas_used = Some(220);
            r.sim_gas_used = Some(200);
            r.parity = parity;
            r.state_drift = drift;
            r
        };
        let mut not_ready = run(None, Some(Parity::StateNotReady), None);
        not_ready.local_error = Some("slot 0x1 of 0xabc not loaded".into());
        let s = summarise(vec![
            run(Some(true), Some(Parity::Match), None),
            run(
                Some(true),
                Some(Parity::FalsePass),
                Some(vec!["uniswap_v3:0x1: price".into()]),
            ),
            run(Some(true), Some(Parity::ProfitDiffers), Some(vec![])),
            run(Some(false), Some(Parity::FalseReject), None),
            run(Some(true), Some(Parity::NoNetworkAnswer), None),
            run(Some(false), Some(Parity::NotSampled), None),
            not_ready,
            rec(2, Some(true), None, None, 0.001), // an older or rpc-mode record
        ]);
        let l = &s.local;
        assert_eq!((l.passed, l.rejected, l.micros.len()), (4, 2, 6));
        assert_eq!((l.compared(), l.disagreed()), (4, 3));
        assert_eq!((l.stale_pools, l.pools_matched), (1, 1));
        assert_eq!(l.not_ready["contract state not loaded yet"], 1);
        assert_eq!(l.gas_diff_pct.len(), 4);
        assert!((l.gas_diff_pct[0] - 10.0).abs() < 1e-9);
    }
}
