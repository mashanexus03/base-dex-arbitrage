//! Settings: `config.toml` for the (non-secret) strategy, environment
//! variables for the connection, mode, keys and circuit breakers.

use alloy::primitives::Address;
use anyhow::{bail, Context, Result};
use arb_core::filter::PoolFilter;
use arb_core::guard::BreakerConfig;
use arb_core::Mode;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct BaseConfig {
    #[serde(default = "d_output_dir")]
    pub output_dir: PathBuf,
    /// Longest cycle to search (2 or 3 hops).
    #[serde(default = "d_max_hops")]
    pub max_hops: usize,
    /// Gas assumed for one executor transaction when no simulation is available.
    #[serde(default = "d_gas_units")]
    pub gas_units_estimate: u64,
    /// Base's L1 data fee per transaction, in ETH.
    #[serde(default = "d_l1_fee")]
    pub l1_fee_eth: f64,
    /// Priority fee we would bid, in gwei (capped by MAX_PRIORITY_FEE_GWEI).
    #[serde(default = "d_priority")]
    pub priority_fee_gwei: f64,
    /// Live mode: share of a trade's net expected profit (gross minus L2 gas
    /// at the base fee and the L1 data fee), in basis points, bid as the
    /// priority fee: `net_profit_wei x bps / 10_000 / gas_units` per gas,
    /// never below `priority_fee_gwei` and never above MAX_PRIORITY_FEE_GWEI.
    /// 0 (default) = always bid the flat `priority_fee_gwei`.
    #[serde(default)]
    pub profit_share_bps: u32,
    /// Local pre-filter: only candidates whose predicted net profit after the
    /// estimated L2 gas and L1 data fee is at least this (ETH) are sent to
    /// `eth_call` simulation. While it is above 0, candidates at or below 0
    /// are always skipped. A negative value also simulates near misses (a
    /// model check, at a high RPC cost). Env override: `PREFILTER_MIN_NET_ETH`.
    #[serde(default = "d_prefilter")]
    pub min_predicted_net_eth: f64,
    /// Live mode: the contract must make at least this much (ETH value) on top of gas.
    #[serde(default = "d_min_profit")]
    pub min_profit_eth: f64,
    /// Wait this long after the last pool update before evaluating (batches a block's logs).
    #[serde(default = "d_debounce")]
    pub eval_debounce_ms: u64,
    /// Tick-bitmap words indexed on each side of a V3 pool's current tick.
    #[serde(default = "d_window")]
    pub v3_tick_window_words: i32,
    /// Most candidates simulated per evaluation.
    #[serde(default = "d_top")]
    pub max_candidates_per_eval: usize,
    /// Parallel eth_call simulations. Env override: `SIM_WORKERS`.
    #[serde(default = "d_sim_workers")]
    pub sim_workers: usize,
    /// Candidates that may wait for a simulation worker; more are dropped
    /// (counted as "queue full"). Env override: `SIM_QUEUE_CAPACITY`.
    #[serde(default = "d_sim_queue")]
    pub sim_queue_capacity: usize,
    #[serde(default)]
    pub filter: PoolFilter,
    /// Let `filter.bridge_pairs` pools be intermediate hops. Off: they are
    /// not traded at all. Env override: `ALLOW_MAJOR_BRIDGE_HOPS`.
    #[serde(default)]
    pub allow_major_bridge_hops: bool,
    /// Named pool selections; `WATCH_PROFILE=<name>` (env) or
    /// `watch_profile = "<name>"` picks one, replacing the filter's pair lists.
    #[serde(default)]
    pub watch_profiles: std::collections::BTreeMap<String, WatchProfile>,
    /// The selected profile name, if any.
    #[serde(default)]
    pub watch_profile: Option<String>,
    pub tokens: Vec<TokenConfig>,
    pub dexes: Vec<DexConfig>,
}

/// A named pool selection. Each list that is present replaces the
/// filter's list of the same name.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WatchProfile {
    pub allow_pairs: Option<Vec<String>>,
    pub deny_pairs: Option<Vec<String>>,
    pub bridge_pairs: Option<Vec<String>>,
    pub min_liquidity_weth: Option<f64>,
    pub allow_major_bridge_hops: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenConfig {
    pub symbol: String,
    pub address: Address,
    /// May be flash-borrowed to start a cycle.
    #[serde(default)]
    pub borrowable: bool,
    /// Largest borrow for this token, in whole tokens (required when borrowable).
    #[serde(default)]
    pub max_borrow: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DexKind {
    UniV2,
    Aerodrome,
    UniV3,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DexConfig {
    pub name: String,
    pub kind: DexKind,
    pub factory: Address,
    /// uni_v2: swap fee in basis points.
    #[serde(default)]
    pub fee_bps: Option<u32>,
    /// uni_v3: fee tiers to look for, in pips (e.g. 100, 500, 3000, 10000).
    #[serde(default)]
    pub fee_tiers: Vec<u32>,
    /// aerodrome: also use stable pools.
    #[serde(default = "d_true")]
    pub include_stable: bool,
    /// Contract that quotes this DEX's pools on chain, for the quote checks
    /// (uni_v2: Router02, uni_v3: QuoterV2). Aerodrome pools quote themselves.
    #[serde(default)]
    pub quoter: Option<Address>,
}

fn d_output_dir() -> PathBuf {
    PathBuf::from("data")
}
fn d_max_hops() -> usize {
    3
}
fn d_gas_units() -> u64 {
    350_000
}
fn d_l1_fee() -> f64 {
    0.000_02
}
fn d_priority() -> f64 {
    0.001
}
fn d_min_profit() -> f64 {
    0.0001
}
fn d_debounce() -> u64 {
    15
}
fn d_window() -> i32 {
    4
}
fn d_top() -> usize {
    4
}
fn d_sim_workers() -> usize {
    8
}
fn d_sim_queue() -> usize {
    64
}
fn d_prefilter() -> f64 {
    0.00001
}
fn d_true() -> bool {
    true
}

impl BaseConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: BaseConfig =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.apply_env_overrides(|k| std::env::var(k).ok())?;
        cfg.apply_watch_profile()?;
        cfg.resolve_pair_lists()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Environment overrides for the simulation pipeline (so they can be
    /// tuned in the env file without editing config.toml).
    pub fn apply_env_overrides(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<()> {
        fn val(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
            get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        if let Some(v) = val(&get, "PREFILTER_MIN_NET_ETH") {
            self.min_predicted_net_eth = v
                .parse()
                .ok()
                .filter(|x: &f64| x.is_finite())
                .with_context(|| format!("PREFILTER_MIN_NET_ETH={v:?} is not a number"))?;
        }
        if let Some(v) = val(&get, "SIM_WORKERS") {
            self.sim_workers = v
                .parse()
                .with_context(|| format!("SIM_WORKERS={v:?} is not a whole number"))?;
        }
        if let Some(v) = val(&get, "WATCH_PROFILE") {
            self.watch_profile = Some(v);
        }
        if let Some(v) = val(&get, "ALLOW_MAJOR_BRIDGE_HOPS") {
            self.allow_major_bridge_hops = match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => true,
                "false" | "0" | "no" => false,
                _ => bail!("ALLOW_MAJOR_BRIDGE_HOPS={v:?} must be true or false"),
            };
        }
        if let Some(v) = val(&get, "SIM_QUEUE_CAPACITY") {
            self.sim_queue_capacity = v
                .parse()
                .with_context(|| format!("SIM_QUEUE_CAPACITY={v:?} is not a whole number"))?;
        }
        Ok(())
    }

    /// Apply the selected watch profile (if any) to the filter.
    pub fn apply_watch_profile(&mut self) -> Result<()> {
        let Some(name) = self.watch_profile.clone() else {
            return Ok(());
        };
        let Some(p) = self.watch_profiles.get(&name).cloned() else {
            let known: Vec<&String> = self.watch_profiles.keys().collect();
            bail!("watch profile {name:?} is not defined (known: {known:?})");
        };
        if let Some(v) = p.allow_pairs {
            self.filter.allow_pairs = v;
        }
        if let Some(v) = p.deny_pairs {
            self.filter.deny_pairs = v;
        }
        if let Some(v) = p.bridge_pairs {
            self.filter.bridge_pairs = v;
        }
        if let Some(v) = p.min_liquidity_weth {
            self.filter.min_liquidity_weth = v;
        }
        // The env value, when set, wins over the profile's default.
        if std::env::var("ALLOW_MAJOR_BRIDGE_HOPS")
            .map(|v| v.trim().is_empty())
            .unwrap_or(true)
        {
            if let Some(v) = p.allow_major_bridge_hops {
                self.allow_major_bridge_hops = v;
            }
        }
        Ok(())
    }

    /// Turn the filter's pair lists ("WETH/USDC") into token addresses.
    pub fn resolve_pair_lists(&mut self) -> Result<()> {
        self.filter.deny_pair_addresses =
            self.resolve_pairs("deny_pairs", &self.filter.deny_pairs)?;
        self.filter.allow_pair_addresses =
            self.resolve_pairs("allow_pairs", &self.filter.allow_pairs)?;
        self.filter.bridge_pair_addresses =
            self.resolve_pairs("bridge_pairs", &self.filter.bridge_pairs)?;
        if !self
            .filter
            .allow_pair_addresses
            .is_disjoint(&self.filter.bridge_pair_addresses)
        {
            bail!(
                "a pair is in both allow_pairs and bridge_pairs; list it in one of them \
                 (allow = traded freely, bridge = only as a middle hop)"
            );
        }
        Ok(())
    }

    fn resolve_pairs(
        &self,
        list: &str,
        pairs: &[String],
    ) -> Result<std::collections::HashSet<(Address, Address)>> {
        let mut out = std::collections::HashSet::new();
        for pair in pairs {
            let Some((a, b)) = pair.split_once('/') else {
                bail!("filter.{list} entry {pair:?} must look like \"WETH/USDC\"");
            };
            let addr = |sym: &str| {
                self.tokens
                    .iter()
                    .find(|t| t.symbol == sym.trim())
                    .map(|t| t.address)
                    .with_context(|| {
                        format!("filter.{list}: {sym:?} is not a configured token symbol")
                    })
            };
            let (a, b) = (addr(a)?, addr(b)?);
            out.insert(if a < b { (a, b) } else { (b, a) });
        }
        Ok(out)
    }

    pub fn validate(&self) -> Result<()> {
        if self.tokens.len() < 2 {
            bail!("config needs at least two tokens");
        }
        if !self.tokens.iter().any(|t| t.symbol == "WETH") {
            bail!("config must include WETH (profits and gas are valued in it)");
        }
        for t in self.tokens.iter().filter(|t| t.borrowable) {
            if t.max_borrow <= 0.0 {
                bail!("token {} is borrowable and needs max_borrow > 0", t.symbol);
            }
        }
        if !self.tokens.iter().any(|t| t.borrowable) {
            bail!("mark at least one token as borrowable = true");
        }
        if self.sim_workers == 0 || self.sim_queue_capacity == 0 {
            bail!("sim_workers and sim_queue_capacity must be at least 1");
        }
        if self.profit_share_bps > 10_000 {
            bail!(
                "profit_share_bps must be 0..=10000 (100%), got {}",
                self.profit_share_bps
            );
        }
        if !(2..=3).contains(&self.max_hops) {
            bail!("max_hops must be 2 or 3");
        }
        for d in &self.dexes {
            match d.kind {
                DexKind::UniV2 if d.fee_bps.is_none() => {
                    bail!("dex {} (uni_v2) needs fee_bps", d.name)
                }
                DexKind::UniV3 if d.fee_tiers.is_empty() => {
                    bail!("dex {} (uni_v3) needs fee_tiers", d.name)
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn weth(&self) -> Address {
        self.tokens
            .iter()
            .find(|t| t.symbol == "WETH")
            .map(|t| t.address)
            .expect("validated")
    }
}

/// How to reach the node.
#[derive(Debug, Clone)]
pub enum Transport {
    Ws(String),
    Ipc(PathBuf),
}

/// Live-send safety limits (environment variables; defaults in brackets).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveSafety {
    /// FINAL_SIM_TIMEOUT_MS [400]: the last `eth_call` of the exact signed
    /// transaction at `latest` must answer within this, or nothing is sent.
    pub final_sim_timeout: std::time::Duration,
    /// RECEIPT_TIMEOUT_S [30]: a receipt not seen by then counts as a revert
    /// at its worst-case cost.
    pub receipt_timeout: std::time::Duration,
    /// GAS_BUFFER_PCT [25]: `gasCompensation` = (L2 gas + L1 fee) x (1 + this / 100).
    pub gas_buffer_pct: f64,
    /// MAX_CANDIDATE_AGE_BLOCKS [2]: skip a candidate once the chain head is
    /// more than this many blocks past the block it was found on.
    pub max_candidate_age_blocks: u64,
    /// PINNED_SEND [false]: send through Base validity transactions pinned to
    /// the route pools' price words, right after our own math, without the
    /// pre-send `eth_call`s. A transaction whose pins no longer hold is never
    /// included and pays nothing. Falls back to the normal path for a route
    /// whose pools are not pinned yet.
    pub pinned_send: bool,
    /// PIN_VALID_BLOCKS [5]: a pinned transaction may be included up to this
    /// many blocks after the head it was built on (Base allows up to 60 s).
    pub pin_valid_blocks: u64,
}

impl Default for LiveSafety {
    fn default() -> Self {
        LiveSafety {
            final_sim_timeout: std::time::Duration::from_millis(400),
            receipt_timeout: std::time::Duration::from_secs(30),
            gas_buffer_pct: 25.0,
            max_candidate_age_blocks: 2,
            pinned_send: false,
            pin_valid_blocks: 5,
        }
    }
}

/// SIM_BACKEND: what runs the executor for each candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SimBackend {
    /// `eth_call` on the node (the behaviour before this setting existed).
    #[default]
    Rpc,
    /// Shadow only: revm filters and ranks, `eth_call` checks its answers.
    Hybrid,
    /// revm alone. Live mode then needs PINNED_SEND=true.
    Revm,
}

impl std::str::FromStr for SimBackend {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rpc" => Ok(SimBackend::Rpc),
            "hybrid" => Ok(SimBackend::Hybrid),
            "revm" => Ok(SimBackend::Revm),
            other => bail!("SIM_BACKEND must be rpc, hybrid or revm, got {other:?}"),
        }
    }
}

impl SimBackend {
    /// Refuse combinations that would send without a safety check.
    pub fn check(self, mode: Mode, pinned_send: bool) -> Result<()> {
        match (mode, self) {
            (Mode::Live, SimBackend::Hybrid) => bail!(
                "SIM_BACKEND=hybrid is for shadow mode only; use SIM_BACKEND=rpc, or revm with PINNED_SEND=true"
            ),
            (Mode::Live, SimBackend::Revm) if !pinned_send => bail!(
                "SIM_BACKEND=revm in live mode needs PINNED_SEND=true: without the price pins \
                 nothing would check a trade against the chain before it is sent"
            ),
            _ => Ok(()),
        }
    }
}

/// Settings of the local simulator (environment variables; defaults in brackets).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalSimSettings {
    /// SIM_BACKEND [rpc].
    pub backend: SimBackend,
    /// STATE_REFRESH_S [60]: how often non-price state (token code and
    /// switches, lender balances, Aerodrome fees) is re-read.
    pub refresh: std::time::Duration,
    /// PARITY_REJECTS_PER_HOUR [60]: hybrid mode also checks up to this many
    /// candidates per hour that revm rejected.
    pub rejects_per_hour: u32,
}

impl Default for LocalSimSettings {
    fn default() -> Self {
        LocalSimSettings {
            backend: SimBackend::Rpc,
            refresh: std::time::Duration::from_secs(60),
            rejects_per_hour: 60,
        }
    }
}

/// How the bot checks that its market data is right (environment variables;
/// defaults in brackets).
#[derive(Clone, PartialEq)]
pub struct IntegritySettings {
    /// VERIFY_HTTP_URL [none]: https:// endpoint of a second, independent
    /// provider. Required in live mode.
    pub verify_url: Option<String>,
    /// VERIFY_INTERVAL_S [30]: how often it is asked.
    pub verify_interval: std::time::Duration,
    /// VERIFY_TIMEOUT_MS [3000]: per question; each is tried twice.
    pub verify_timeout: std::time::Duration,
    /// VERIFY_DEPTH_BLOCKS [10]: compare the block this far behind the head.
    pub verify_depth: u64,
    /// VERIFY_MAX_LAG_BLOCKS [25]: halt if the second provider is further
    /// ahead of the primary than this.
    pub verify_max_lag: u64,
    /// VERIFY_MAX_AGE_S [120]: live mode halts when the second provider has
    /// not confirmed our chain for this long.
    pub verify_max_age: std::time::Duration,
    /// VERIFY_LOGS_RANGE [500]: blocks per `eth_getLogs` at the second provider.
    pub verify_logs_range: u64,
    /// LOGS_RANGE_BLOCKS [10]: the same at the primary provider (free plans
    /// allow only small ranges).
    pub logs_range: u64,
    /// HEAD_SILENCE_MS [5000]: halt after this long without a block header;
    /// reconnect after three times as long.
    pub head_silence: std::time::Duration,
    /// AERO_FEE_REFRESH_S [60]: how often Aerodrome fees are re-read.
    pub fee_refresh: std::time::Duration,
    /// QUOTE_CHECK_S [300]: how often a few of our quotes are compared with
    /// the on-chain quoters (0 = never).
    pub quote_check: std::time::Duration,
    /// QUOTE_TOLERANCE_PPM [0]: allowed difference, in millionths. Our math
    /// is meant to match the pool contracts exactly.
    pub quote_tolerance_ppm: u32,
    /// REDISCOVER_HOURS [6]: a reconnect reuses the pool list this long.
    pub rediscover: std::time::Duration,
}

impl Default for IntegritySettings {
    fn default() -> Self {
        let s = std::time::Duration::from_secs;
        IntegritySettings {
            verify_url: None,
            verify_interval: s(30),
            verify_timeout: s(3),
            verify_depth: 10,
            verify_max_lag: 25,
            verify_max_age: s(120),
            verify_logs_range: 500,
            logs_range: 10,
            head_silence: s(5),
            fee_refresh: s(60),
            quote_check: s(300),
            quote_tolerance_ppm: 0,
            rediscover: s(6 * 3600),
        }
    }
}

impl IntegritySettings {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let d = Self::default();
        let num = |key: &str, default: u64, min: u64, max: u64| -> Result<u64> {
            let Some(v) = get(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            else {
                return Ok(default);
            };
            v.parse()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .with_context(|| {
                    format!("{key} must be a whole number from {min} to {max}, got {v:?}")
                })
        };
        let secs = |key: &str, default: std::time::Duration, min, max| {
            num(key, default.as_secs(), min, max).map(std::time::Duration::from_secs)
        };
        let ms = |key: &str, default: std::time::Duration, min, max| {
            num(key, default.as_millis() as u64, min, max).map(std::time::Duration::from_millis)
        };
        Ok(IntegritySettings {
            verify_url: get("VERIFY_HTTP_URL")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            verify_interval: secs("VERIFY_INTERVAL_S", d.verify_interval, 5, 300)?,
            verify_timeout: ms("VERIFY_TIMEOUT_MS", d.verify_timeout, 100, 30_000)?,
            verify_depth: num("VERIFY_DEPTH_BLOCKS", d.verify_depth, 1, 300)?,
            verify_max_lag: num("VERIFY_MAX_LAG_BLOCKS", d.verify_max_lag, 1, 3000)?,
            verify_max_age: secs("VERIFY_MAX_AGE_S", d.verify_max_age, 10, 3600)?,
            verify_logs_range: num("VERIFY_LOGS_RANGE", d.verify_logs_range, 1, 10_000)?,
            logs_range: num("LOGS_RANGE_BLOCKS", d.logs_range, 1, 10_000)?,
            head_silence: ms("HEAD_SILENCE_MS", d.head_silence, 1000, 60_000)?,
            fee_refresh: secs("AERO_FEE_REFRESH_S", d.fee_refresh, 10, 3600)?,
            quote_check: secs("QUOTE_CHECK_S", d.quote_check, 0, 86_400)?,
            quote_tolerance_ppm: num("QUOTE_TOLERANCE_PPM", 0, 0, 10_000)? as u32,
            rediscover: std::time::Duration::from_secs(
                3600 * num("REDISCOVER_HOURS", d.rediscover.as_secs() / 3600, 0, 168)?,
            ),
        })
    }

    /// The second provider must exist in live mode, and must not be the
    /// primary one under another path.
    pub fn check(&self, mode: Mode, transport: &Transport) -> Result<()> {
        let Some(second) = &self.verify_url else {
            if mode == Mode::Live {
                bail!("SHADOW_MODE=false needs VERIFY_HTTP_URL: a second, independent provider");
            }
            return Ok(());
        };
        if !second.starts_with("https://") && !second.starts_with("http://") {
            bail!("VERIFY_HTTP_URL must start with https://");
        }
        if let Transport::Ws(first) = transport {
            if site(first) == site(second) {
                bail!(
                    "VERIFY_HTTP_URL is at the same provider as WS_URL ({}); it must be independent",
                    site(second)
                );
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for IntegritySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntegritySettings")
            .field("verify_url", &self.verify_url.as_deref().map(url_host))
            .field("verify_interval", &self.verify_interval)
            .field("verify_timeout", &self.verify_timeout)
            .field("verify_depth", &self.verify_depth)
            .field("verify_max_lag", &self.verify_max_lag)
            .field("verify_max_age", &self.verify_max_age)
            .field("verify_logs_range", &self.verify_logs_range)
            .field("logs_range", &self.logs_range)
            .field("head_silence", &self.head_silence)
            .field("fee_refresh", &self.fee_refresh)
            .field("quote_check", &self.quote_check)
            .field("quote_tolerance_ppm", &self.quote_tolerance_ppm)
            .field("rediscover", &self.rediscover)
            .finish()
    }
}

/// Replace every URL in an error text: it may carry an API key.
pub fn hide_urls(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|w| match w.find("://") {
            Some(_) => format!("<url>{}", &w[w.trim_end().len()..]),
            None => w.to_string(),
        })
        .collect()
}

/// "example.com" from "wss://base.example.com/v2/key": the last two labels of
/// a host name, or the whole host and port for an IP address or a bare name.
fn site(url: &str) -> String {
    let host = url.split_once("://").map_or(url, |(_, r)| r);
    let host = host.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
    let name = host.split(':').next().unwrap_or("");
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 || name.parse::<std::net::Ipv4Addr>().is_ok() {
        return host;
    }
    labels[labels.len() - 2..].join(".")
}

/// Runtime settings that come from the environment.
#[derive(Clone)]
pub struct Settings {
    pub transport: Transport,
    pub mode: Mode,
    /// Forge artifact of ArbExecutor (for eth_call simulation without deploying).
    pub executor_artifact: PathBuf,
    /// Live mode: the deployed executor.
    pub executor_address: Option<Address>,
    /// Live mode: hex private key of the executor's owner (never logged).
    pub private_key: Option<String>,
    pub breaker: BreakerConfig,
    /// Live mode: where the circuit breaker keeps its state across restarts.
    pub breaker_state_file: PathBuf,
    /// Live mode: pre-send simulation, receipt and gas-buffer limits.
    pub live: LiveSafety,
    /// SEQUENCER_URL [https://mainnet.base.org]: HTTP endpoint that accepts
    /// `base_sendRawTransactionValidity` (pinned sends only).
    pub sequencer_url: String,
    /// Which simulator runs, and how the local one keeps its state fresh.
    pub local_sim: LocalSimSettings,
    /// How market data is verified.
    pub integrity: IntegritySettings,
}

/// Scheme and host only: a provider URL's path may carry an API key.
fn url_host(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?']).next().unwrap_or("");
            format!("{scheme}://{host} (path hidden)")
        }
        None => "(hidden)".into(),
    }
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field(
                "transport",
                &match &self.transport {
                    Transport::Ws(_) => "ws (url hidden)".to_string(),
                    Transport::Ipc(p) => format!("ipc {}", p.display()),
                },
            )
            .field("mode", &self.mode)
            .field("executor_artifact", &self.executor_artifact)
            .field("executor_address", &self.executor_address)
            .field("private_key", &self.private_key.as_ref().map(|_| "<set>"))
            .field("breaker", &self.breaker)
            .field("breaker_state_file", &self.breaker_state_file)
            .field("live", &self.live)
            .field("sequencer_url", &url_host(&self.sequencer_url))
            .field("local_sim", &self.local_sim)
            .field("integrity", &self.integrity)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_backend_parses_and_refuses_unsafe_live_combinations() {
        use SimBackend::*;
        assert_eq!(SimBackend::default(), Rpc);
        assert_eq!(" Hybrid ".parse::<SimBackend>().unwrap(), Hybrid);
        assert!("evm".parse::<SimBackend>().is_err());
        for pinned in [false, true] {
            for b in [Rpc, Hybrid, Revm] {
                assert!(b.check(Mode::Shadow, pinned).is_ok());
            }
            assert!(Rpc.check(Mode::Live, pinned).is_ok());
            assert!(Hybrid.check(Mode::Live, pinned).is_err());
        }
        assert!(Revm.check(Mode::Live, false).is_err());
        assert!(Revm.check(Mode::Live, true).is_ok());
    }

    #[test]
    fn integrity_settings_are_bounded_and_need_an_independent_provider() {
        let d = IntegritySettings::from_lookup(|_| None).unwrap();
        assert_eq!(d, IntegritySettings::default());
        let bad = |k: &'static str, v: &'static str| {
            IntegritySettings::from_lookup(move |x| (x == k).then(|| v.into())).is_err()
        };
        assert!(bad("VERIFY_INTERVAL_S", "1"));
        assert!(bad("LOGS_RANGE_BLOCKS", "0"));
        assert!(bad("HEAD_SILENCE_MS", "soon"));
        let with = |url: &str| IntegritySettings {
            verify_url: Some(url.into()),
            ..Default::default()
        };
        let ws = Transport::Ws("wss://base-mainnet.g.alchemy.com/v2/KEY".into());
        assert!(d.check(Mode::Shadow, &ws).is_ok());
        assert!(d.check(Mode::Live, &ws).is_err());
        assert!(with("https://mainnet.base.org")
            .check(Mode::Live, &ws)
            .is_ok());
        assert!(with("mainnet.base.org").check(Mode::Shadow, &ws).is_err());
        let e = with("https://eth.alchemy.com/v2/OTHER").check(Mode::Shadow, &ws);
        assert!(!format!("{:#}", e.unwrap_err()).contains("OTHER"));
        assert_eq!(site("http://127.0.0.1:8545"), "127.0.0.1:8545");
        assert_eq!(hide_urls("at (https://a.b/KEY) x"), "at <url> x");
    }

    #[test]
    fn example_config_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml");
        let cfg = BaseConfig::load(&path).unwrap();
        assert!(cfg
            .tokens
            .iter()
            .any(|t| t.symbol == "WETH" && t.borrowable));
        assert!(cfg.dexes.iter().any(|d| d.kind == DexKind::UniV3));
    }

    #[test]
    fn profit_share_defaults_to_flat_tip_and_is_bounded() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml");
        let mut cfg = BaseConfig::load(&path).unwrap();
        assert_eq!(cfg.profit_share_bps, 0);
        cfg.profit_share_bps = 10_000;
        assert!(cfg.validate().is_ok());
        cfg.profit_share_bps = 10_001;
        assert!(cfg.validate().is_err());
    }

    fn example() -> BaseConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml");
        let text = std::fs::read_to_string(path).unwrap();
        toml::from_str(&text).unwrap()
    }

    #[test]
    fn env_overrides_and_defaults() {
        let mut cfg = example();
        cfg.apply_env_overrides(|_| None).unwrap();
        assert_eq!(cfg.sim_queue_capacity, 64);
        let before = cfg.min_predicted_net_eth;
        cfg.apply_env_overrides(|k| match k {
            "PREFILTER_MIN_NET_ETH" => Some("0.00002".into()),
            "SIM_WORKERS" => Some("4".into()),
            "SIM_QUEUE_CAPACITY" => Some(" 256 ".into()),
            _ => None,
        })
        .unwrap();
        assert_ne!(before, 0.00002);
        assert_eq!(cfg.min_predicted_net_eth, 0.00002);
        assert_eq!((cfg.sim_workers, cfg.sim_queue_capacity), (4, 256));
        assert!(cfg
            .apply_env_overrides(|k| (k == "SIM_WORKERS").then(|| "many".into()))
            .is_err());
        assert!(cfg
            .apply_env_overrides(|k| (k == "PREFILTER_MIN_NET_ETH").then(|| "NaN".into()))
            .is_err());
    }

    #[test]
    fn deny_pairs_resolve_by_symbol() {
        let mut cfg = example();
        cfg.filter.deny_pairs = vec!["USDC/WETH".into()];
        cfg.resolve_pair_lists().unwrap();
        let weth = cfg.weth();
        let usdc = cfg
            .tokens
            .iter()
            .find(|t| t.symbol == "USDC")
            .unwrap()
            .address;
        assert!(cfg.filter.denies_pair(weth, usdc));
        cfg.filter.deny_pairs = vec!["WETH/NOPE".into()];
        assert!(cfg.resolve_pair_lists().is_err());
        cfg.filter.deny_pairs = vec!["WETH-USDC".into()];
        assert!(cfg.resolve_pair_lists().is_err());
    }

    #[test]
    fn watch_profile_replaces_pair_lists() {
        let mut cfg = example();
        cfg.watch_profile = Some("longtail".into());
        cfg.apply_watch_profile().unwrap();
        cfg.resolve_pair_lists().unwrap();
        assert!(!cfg.filter.allow_pair_addresses.is_empty());
        assert!(!cfg.filter.bridge_pair_addresses.is_empty());
        cfg.filter.allow_pairs.push("WETH/USDC".into());
        assert!(
            cfg.resolve_pair_lists().is_err(),
            "WETH/USDC is a bridge pair in longtail"
        );
        cfg.watch_profile = Some("nope".into());
        assert!(cfg.apply_watch_profile().is_err());
        assert!(cfg
            .apply_env_overrides(|k| (k == "ALLOW_MAJOR_BRIDGE_HOPS").then(|| "maybe".into()))
            .is_err());
        cfg.apply_env_overrides(|k| (k == "ALLOW_MAJOR_BRIDGE_HOPS").then(|| "TRUE".into()))
            .unwrap();
        assert!(cfg.allow_major_bridge_hops);
    }

    #[test]
    fn debug_hides_secrets() {
        let s = Settings {
            transport: Transport::Ws("wss://example/v2/SECRETKEY".into()),
            mode: Mode::Shadow,
            executor_artifact: PathBuf::new(),
            executor_address: None,
            private_key: Some("0xdeadbeef".into()),
            breaker: BreakerConfig::default(),
            breaker_state_file: PathBuf::new(),
            live: LiveSafety::default(),
            sequencer_url: "https://seq.example/key/SEQSECRET".into(),
            local_sim: Default::default(),
            integrity: IntegritySettings {
                verify_url: Some("https://second.example/v1/VERIFYSECRET".into()),
                ..Default::default()
            },
        };
        let text = format!("{s:?}");
        assert!(!text.contains("SECRETKEY"));
        assert!(!text.contains("deadbeef"));
        assert!(!text.contains("SEQSECRET"));
        assert!(!text.contains("VERIFYSECRET"));
        assert!(text.contains("seq.example"));
    }
}
