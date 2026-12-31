//! `arb`: entrypoint for the arbitrage engine.
//!
//!   arb discover        list the pools, their liquidity and whether the filter admits them
//!   arb run             start the Base worker (SHADOW_MODE=true by default)
//!   arb check-quotes    compare our quotes with the exchanges' own, on chain
//!   arb report          summarise the shadow logs, with a data-health verdict
//!   arb breaker ...     inspect or reset the live circuit breaker's saved state
//!
//! Everything secret or risky comes from environment variables; see
//! `config.example.toml` for the full list.
//!
//! Exit codes: 0 ok, 1 error, 3 `report --strict` found incomplete data,
//! 4 `check-quotes` found a quote outside the tolerance or could not check one,
//! 5 `check-quotes` found nothing wrong but could not cover every pool,
//! 78 an operator has to act first (systemd: `RestartPreventExitStatus=78`).

mod report;

use alloy::primitives::Address;
use anyhow::{bail, Context, Result};
use arb_base::config::LocalSimSettings;
use arb_base::{
    BaseConfig, BaseWorker, IdentityError, IntegritySettings, LiveSafety, Settings, Transport,
};
use arb_core::guard::{utc_day, BreakerConfig, BreakerState, PersistentBreaker};
use arb_core::{ChainWorker, Mode};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

/// Exit code for "fix something, then start again" (sysexits EX_CONFIG).
/// The systemd unit must not restart-loop on it.
const EXIT_OPERATOR: u8 = 78;
const EXIT_INCOMPLETE: u8 = 3;
const EXIT_QUOTES: u8 = 4;
const EXIT_QUOTES_PARTIAL: u8 = 5;

/// An error that restarting will not fix: someone has to look first.
#[derive(Debug)]
struct NeedsOperator(String);

impl std::fmt::Display for NeedsOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NeedsOperator {}

fn needs_operator(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(NeedsOperator(msg.into()))
}

#[derive(Parser)]
#[command(version, about = "Atomic DEX arbitrage engine (Base)")]
struct Cli {
    /// Strategy settings file.
    #[arg(
        short,
        long,
        global = true,
        default_value = "config.toml",
        env = "ARB_CONFIG"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Discover pools and show which ones the filter admits.
    Discover,
    /// Compare our swap math with on-chain quoters for every pool in use,
    /// including amounts that end exactly on Uniswap V3 tick boundaries.
    CheckQuotes,
    /// Run the Base worker until Ctrl-C or SIGTERM.
    Run,
    /// Summarise the shadow logs: data health first, then the four metrics.
    Report {
        /// Folder with the *.jsonl logs (default: the config's output_dir).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Only files dated on or after this UTC day (YYYY-MM-DD).
        #[arg(long)]
        from: Option<String>,
        /// Only files dated on or before this UTC day (YYYY-MM-DD).
        #[arg(long)]
        to: Option<String>,
        /// Exit with code 3 if the data-health check finds anything incomplete.
        #[arg(long)]
        strict: bool,
    },
    /// Live circuit breaker state (BREAKER_STATE_FILE). Not used in shadow mode.
    Breaker {
        #[command(subcommand)]
        action: BreakerAction,
    },
}

#[derive(Subcommand)]
enum BreakerAction {
    /// Print the saved state.
    Status,
    /// Create the state file once, before the first live run.
    Init,
    /// Clear a pause and the revert streak after investigating. Keeps today's gas spend.
    Reset {
        /// Confirm that you have investigated why the breaker paused.
        #[arg(long)]
        yes: bool,
    },
}

fn env_bool(name: &str, default: bool) -> Result<bool> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            "" => Ok(default),
            other => bail!("{name} must be true or false, got {other:?}"),
        },
    }
}

fn env_f64(name: &str, default: f64) -> Result<f64> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v
            .trim()
            .parse()
            .with_context(|| format!("{name} must be a number")),
        _ => Ok(default),
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Live-send safety limits. Bad values stop the start instead of being guessed around.
fn live_safety_from_env() -> Result<LiveSafety> {
    let d = LiveSafety::default();
    let sim_ms = env_f64(
        "FINAL_SIM_TIMEOUT_MS",
        d.final_sim_timeout.as_millis() as f64,
    )?;
    if !((1.0..=10_000.0).contains(&sim_ms)) {
        bail!("FINAL_SIM_TIMEOUT_MS must be between 1 and 10000, got {sim_ms}");
    }
    let receipt_s = env_f64("RECEIPT_TIMEOUT_S", d.receipt_timeout.as_secs_f64())?;
    if !((1.0..=600.0).contains(&receipt_s)) {
        bail!("RECEIPT_TIMEOUT_S must be between 1 and 600, got {receipt_s}");
    }
    let buffer = env_f64("GAS_BUFFER_PCT", d.gas_buffer_pct)?;
    if !(buffer.is_finite() && buffer >= 0.0) {
        bail!("GAS_BUFFER_PCT must be 0 or more, got {buffer}");
    }
    let age = env_f64(
        "MAX_CANDIDATE_AGE_BLOCKS",
        d.max_candidate_age_blocks as f64,
    )?;
    if !(age.is_finite() && age >= 0.0) {
        bail!("MAX_CANDIDATE_AGE_BLOCKS must be 0 or more, got {age}");
    }
    let pinned_send = env_bool("PINNED_SEND", d.pinned_send)?;
    let pin_blocks = env_f64("PIN_VALID_BLOCKS", d.pin_valid_blocks as f64)?;
    if !((1.0..=250.0).contains(&pin_blocks)) {
        bail!("PIN_VALID_BLOCKS must be between 1 and 250 (Base allows 60 s), got {pin_blocks}");
    }
    Ok(LiveSafety {
        final_sim_timeout: std::time::Duration::from_millis(sim_ms as u64),
        receipt_timeout: std::time::Duration::from_secs_f64(receipt_s),
        gas_buffer_pct: buffer,
        max_candidate_age_blocks: age as u64,
        pinned_send,
        pin_valid_blocks: pin_blocks as u64,
    })
}

/// Which simulator runs candidates, and the local one's upkeep.
fn local_sim_from_env() -> Result<LocalSimSettings> {
    let d = LocalSimSettings::default();
    let refresh_s = env_f64("STATE_REFRESH_S", d.refresh.as_secs_f64())?;
    if !((10.0..=600.0).contains(&refresh_s)) {
        bail!("STATE_REFRESH_S must be between 10 and 600, got {refresh_s}");
    }
    let rejects = env_f64("PARITY_REJECTS_PER_HOUR", d.rejects_per_hour as f64)?;
    if !((0.0..=100_000.0).contains(&rejects)) {
        bail!("PARITY_REJECTS_PER_HOUR must be between 0 and 100000, got {rejects}");
    }
    Ok(LocalSimSettings {
        backend: match env_nonempty("SIM_BACKEND") {
            Some(v) => v.parse()?,
            None => d.backend,
        },
        refresh: std::time::Duration::from_secs_f64(refresh_s),
        rejects_per_hour: rejects as u32,
    })
}

fn settings_from_env() -> Result<Settings> {
    let transport = match (env_nonempty("IPC_PATH"), env_nonempty("WS_URL")) {
        (Some(p), _) => Transport::Ipc(PathBuf::from(p)),
        (None, Some(u)) => Transport::Ws(u),
        (None, None) => bail!("set WS_URL (wss://...) or IPC_PATH (local node socket)"),
    };
    let shadow = env_bool("SHADOW_MODE", true)?;
    let breaker = BreakerConfig {
        max_consecutive_reverts: env_f64("MAX_CONSECUTIVE_REVERTS", 3.0)? as u32,
        max_priority_fee_wei: (env_f64("MAX_PRIORITY_FEE_GWEI", 1.0)? * 1e9) as u128,
        daily_gas_budget_wei: (env_f64("DAILY_GAS_BUDGET_ETH", 0.01)? * 1e18) as u128,
    };
    let executor_address = match env_nonempty("EXECUTOR_ADDRESS") {
        Some(a) => Some(
            a.trim()
                .parse::<Address>()
                .context("EXECUTOR_ADDRESS is not an address")?,
        ),
        None => None,
    };
    let settings = Settings {
        breaker_state_file: breaker_state_file(),
        transport,
        mode: if shadow { Mode::Shadow } else { Mode::Live },
        executor_artifact: env_nonempty("EXECUTOR_ARTIFACT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("contracts/out/ArbExecutor.sol/ArbExecutor.json")),
        executor_address,
        private_key: env_nonempty("PRIVATE_KEY"),
        breaker,
        live: live_safety_from_env()?,
        sequencer_url: env_nonempty("SEQUENCER_URL")
            .unwrap_or_else(|| "https://mainnet.base.org".to_string()),
        local_sim: local_sim_from_env()?,
        integrity: IntegritySettings::from_lookup(env_nonempty)?,
    };
    settings
        .integrity
        .check(settings.mode, &settings.transport)?;
    settings
        .local_sim
        .backend
        .check(settings.mode, settings.live.pinned_send)?;
    check_key_policy(
        settings.mode,
        settings.private_key.is_some(),
        env_nonempty("SHADOW_MODE").is_some(),
    )?;
    if settings.mode == Mode::Live && settings.executor_address.is_none() {
        bail!("SHADOW_MODE=false needs EXECUTOR_ADDRESS");
    }
    Ok(settings)
}

/// Shadow mode never signs anything (it simulates as a fixed placeholder
/// owner through a state override), so a key on a shadow server can only leak.
/// Refuse to start rather than hold one, and make shadow mode an explicit choice.
fn check_key_policy(mode: Mode, has_key: bool, shadow_set: bool) -> Result<()> {
    match mode {
        Mode::Shadow if has_key => bail!(
            "PRIVATE_KEY is set but SHADOW_MODE=true. Shadow mode needs no key: \
             remove PRIVATE_KEY from the env file (never keep a funded key on this server yet)"
        ),
        Mode::Shadow if !shadow_set => {
            tracing::warn!("SHADOW_MODE is not set; defaulting to shadow. Put SHADOW_MODE=true in the env file");
            Ok(())
        }
        Mode::Live if !has_key => bail!("SHADOW_MODE=false needs PRIVATE_KEY"),
        _ => Ok(()),
    }
}

fn breaker_state_file() -> PathBuf {
    env_nonempty("BREAKER_STATE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("state/breaker.json"))
}

/// Take an exclusive lock on `path` (created if needed) for as long as the
/// returned file is open. The OS releases it when the process exits, even on a crash.
fn lock_file(path: &Path, what: &str) -> Result<std::fs::File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))?;
    match f.try_lock() {
        Ok(()) => {
            // Record who holds the lock (the lock itself is the flock; the
            // PID is only for the operator's error message).
            use std::io::Write as _;
            let mut w = &f;
            let _ = f.set_len(0);
            let _ = writeln!(w, "{}", std::process::id());
            Ok(f)
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let holder = std::fs::read_to_string(path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(|pid| format!(" (PID {pid})"))
                .unwrap_or_default();
            Err(needs_operator(format!(
                "{what} is in use by another arb process{holder} (lock {}). Stop it first; two \
                 writers would double-count shadow data or race the breaker state",
                path.display()
            )))
        }
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("locking {}", path.display()))
        }
    }
}

fn breaker_lock_path(state: &Path) -> PathBuf {
    state.with_extension("lock")
}

/// Live mode: load the persistent breaker, failing closed.
fn open_live_breaker(
    settings: &Settings,
) -> Result<(arb_base::submit::SharedBreaker, std::fs::File)> {
    let path = &settings.breaker_state_file;
    let lock = lock_file(&breaker_lock_path(path), "the circuit breaker state")?;
    let b = PersistentBreaker::open(path, settings.breaker, utc_day(chrono::Utc::now()))
        .map_err(|e| needs_operator(format!("{e:#}")))?;
    if b.is_paused() {
        return Err(needs_operator(format!(
            "the circuit breaker in {} is paused after repeated reverts. Investigate the failed \
             transactions, then run `arb breaker reset --yes`",
            path.display()
        )));
    }
    tracing::info!(state = %path.display(), spent_today_wei = b.spent_today_wei(), "circuit breaker state loaded");
    Ok((Arc::new(Mutex::new(b)), lock))
}

/// Resolves on Ctrl-C (SIGINT) or SIGTERM (what systemd sends on stop/restart).
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot listen for SIGTERM; only Ctrl-C stops cleanly");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn print_breaker(path: &Path, st: &BreakerState) {
    let eth = |w: Result<u128>| {
        w.map(|w| format!("{:.6} ETH", w as f64 / 1e18))
            .unwrap_or_else(|e| format!("invalid ({e})"))
    };
    println!("breaker state {}", path.display());
    println!("  paused:               {}", st.paused);
    println!("  consecutive reverts:  {}", st.consecutive_reverts);
    println!("  UTC day:              {}", st.day);
    println!("  gas spent that day:   {}", eth(st.spent_today()));
    println!(
        "  in flight:            {} tx, {} reserved",
        st.in_flight,
        eth(st.reserved())
    );
    println!("  updated:              {}", st.updated_at);
}

fn breaker_command(action: BreakerAction) -> Result<()> {
    let path = breaker_state_file();
    let today = utc_day(chrono::Utc::now());
    match action {
        BreakerAction::Status => {
            let st = BreakerState::load(&path)?;
            print_breaker(&path, &st);
        }
        BreakerAction::Init => {
            let _lock = lock_file(&breaker_lock_path(&path), "the circuit breaker state")?;
            let st = PersistentBreaker::init(&path, today)?;
            print_breaker(&path, &st);
        }
        BreakerAction::Reset { yes } => {
            if !yes {
                bail!("reset clears a safety pause: investigate first, then run `arb breaker reset --yes`");
            }
            let _lock = lock_file(&breaker_lock_path(&path), "the circuit breaker state")?;
            let st = PersistentBreaker::reset(&path, today)?;
            tracing::warn!(state = %path.display(), "circuit breaker reset by operator");
            print_breaker(&path, &st);
        }
    }
    Ok(())
}

async fn run_worker(config: &Path) -> Result<()> {
    let cfg = BaseConfig::load(config)?;
    let settings = settings_from_env().map_err(|e| needs_operator(format!("{e:#}")))?;
    // One writer per data folder: a second instance would interleave and
    // double-count records.
    let _data_lock = lock_file(&cfg.output_dir.join(".arb-run.lock"), "the data folder")?;
    let (breaker, _breaker_lock) = match settings.mode {
        Mode::Shadow => (None, None),
        Mode::Live => {
            let (b, l) = open_live_breaker(&settings)?;
            (Some(b), Some(l))
        }
    };
    tracing::info!(?settings, "starting");
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        stop_signal().await;
        tracing::info!("stop requested; finishing in-flight simulations and flushing logs");
        let _ = stop_tx.send(true);
    });
    let worker = BaseWorker::new(cfg, settings, breaker);
    tracing::info!(worker = worker.name(), "worker running");
    worker.run(stop_rx).await?;
    tracing::info!("stopped cleanly");
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let result: Result<ExitCode> = match cli.command {
        Command::Discover => discover(&cli.config).await.map(|_| ExitCode::SUCCESS),
        Command::CheckQuotes => check_quotes(&cli.config).await,
        Command::Run => run_worker(&cli.config).await.map(|_| ExitCode::SUCCESS),
        Command::Breaker { action } => breaker_command(action).map(|_| ExitCode::SUCCESS),
        Command::Report {
            dir,
            from,
            to,
            strict,
        } => (|| {
            let dir = match dir {
                Some(d) => d,
                None => BaseConfig::load(&cli.config)?.output_dir,
            };
            let clean = report::run(&dir, from.as_deref(), to.as_deref())?;
            Ok(if strict && !clean {
                ExitCode::from(EXIT_INCOMPLETE)
            } else {
                ExitCode::SUCCESS
            })
        })(),
    };
    match result {
        Ok(code) => code,
        Err(e)
            if e.downcast_ref::<NeedsOperator>().is_some()
                || e.downcast_ref::<IdentityError>().is_some() =>
        {
            eprintln!("Error: {e:#}");
            eprintln!("(exit {EXIT_OPERATOR}: fix this, then start again; systemd will not restart on it)");
            ExitCode::from(EXIT_OPERATOR)
        }
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn discover(config: &std::path::Path) -> Result<()> {
    use arb_base::discovery::{self, RequestCounter};
    use arb_core::pricing;
    let cfg = BaseConfig::load(config)?;
    let settings = settings_from_env()?;
    let provider = discovery::connect(&settings.transport, RequestCounter::Off).await?;
    let tokens = discovery::load_tokens(&provider, &cfg).await?;
    let mut pools = discovery::discover_pools(&provider, &cfg, &tokens).await?;
    let block = alloy::providers::Provider::get_block_number(&provider).await?;
    let failed =
        discovery::snapshot_all(&provider, &mut pools, block, cfg.v3_tick_window_words).await;
    let prices = pricing::prices_in(cfg.weth(), &pools);
    let roles = arb_base::select::roles(&cfg, &pools, cfg.allow_major_bridge_hops);
    println!(
        "{} pools at block {block} ({} could not be read)",
        pools.len(),
        failed.len()
    );
    println!(
        "  {:<16} {:<16} {:>8} {:>14}  {:<5} address",
        "dex", "pair", "fee", "liquidity WETH", "used"
    );
    for (i, p) in pools.iter().enumerate() {
        let liq = pricing::pool_liquidity(p, &prices);
        let fee = match p.kind {
            arb_core::amm::PoolKind::UniV3 => format!("{}pip", p.fee),
            arb_core::amm::PoolKind::AerodromeStable => format!("{}bp st", p.fee),
            _ => format!("{}bp", p.fee),
        };
        println!(
            "  {:<16} {:<16} {:>8} {:>14}  {:<5} {}",
            p.dex,
            format!("{}/{}", tokens[&p.token0].symbol, tokens[&p.token1].symbol),
            fee,
            liq.map(|l| format!("{l:.2}")).unwrap_or_else(|| "?".into()),
            roles[i].label(),
            p.address
        );
    }
    let count = |r: arb_base::select::Role| roles.iter().filter(|x| **x == r).count();
    use arb_base::select::Role;
    let admitted: Vec<bool> = roles.iter().map(|r| r.tradable()).collect();
    let borrowable: Vec<_> = cfg
        .tokens
        .iter()
        .filter(|t| t.borrowable && tokens.contains_key(&t.address))
        .map(|t| t.address)
        .collect();
    let cycles = arb_base::select::drop_bridge_only(
        arb_core::cycle::enumerate_cycles_in(&pools, &admitted, &borrowable, cfg.max_hops),
        &roles,
    );
    println!();
    println!(
        "watch profile: {}   bridge hops: {}",
        cfg.watch_profile.as_deref().unwrap_or("(none)"),
        if cfg.allow_major_bridge_hops {
            "allowed"
        } else {
            "off"
        }
    );
    println!(
        "tracked: {} pools ({} yes, {} bridge, {} price-only); not tracked: {}; cycles: {}",
        roles.iter().filter(|r| r.tracked()).count(),
        count(Role::Trade),
        count(Role::Bridge),
        count(Role::Pricing),
        count(Role::Skip),
        cycles.len()
    );
    println!(
        "(used: yes = traded, bridge = only as a hop inside a cycle, price = tracked only to value"
    );
    println!(" a token, no = not tracked: no log subscription and no RPC cost)");
    Ok(())
}

/// Pools per batch of `arb check-quotes`.
const QUOTE_BATCH: usize = 10;

/// Succeeds only if every pool in use was compared and every quote was within
/// QUOTE_TOLERANCE_PPM. Pools without a quoter make the result PARTIAL.
async fn check_quotes(config: &Path) -> Result<ExitCode> {
    use arb_base::discovery::{self, RequestCounter};
    use arb_base::{quoter, select, verify};
    let cfg = BaseConfig::load(config)?;
    let settings = settings_from_env()?;
    let tolerance = settings.integrity.quote_tolerance_ppm;
    let provider = discovery::connect(&settings.transport, RequestCounter::Off).await?;
    println!("Quoters (each must belong to the factory our pools come from)");
    let mut strangers = 0;
    for q in quoter::identify(&provider, &cfg).await? {
        println!("  {q}");
        strangers += usize::from(!q.right());
    }
    if strangers > 0 {
        println!(
            "RESULT: FAILED, a configured quoter is not the exchange's own; nothing was compared"
        );
        return Ok(ExitCode::from(EXIT_QUOTES));
    }
    let tokens = discovery::load_tokens(&provider, &cfg).await?;
    let mut pools = discovery::discover_pools(&provider, &cfg, &tokens).await?;
    let (block, _) = verify::head_block(&provider).await?;
    discovery::snapshot_all(&provider, &mut pools, block, cfg.v3_tick_window_words).await;
    let roles = select::roles(&cfg, &pools, cfg.allow_major_bridge_hops);
    let used: Vec<_> = pools
        .into_iter()
        .zip(roles)
        .filter(|(p, r)| r.tracked() && p.is_live())
        .map(|(p, _)| p)
        .collect();
    let (covered, not_covered): (Vec<_>, Vec<_>) =
        used.into_iter().partition(|p| quoter::covered(&cfg, p));

    #[derive(Default)]
    struct Row {
        pools: usize,
        quotes: usize,
        exact: usize,
        wrong: usize,
        refused: usize,
        no_answer: usize,
        worst_ppm: u64,
    }
    let mut rows: std::collections::BTreeMap<String, Row> = Default::default();
    let mut wrong = Vec::new();
    let mut unanswered = Vec::new();
    // A few pools at a time, each re-read just before its quotes, so both are
    // of one recent block that any node still has.
    for part in covered.chunks(QUOTE_BATCH) {
        let mut part = part.to_vec();
        let (block, _) = verify::head_block(&provider).await?;
        discovery::snapshot_all(&provider, &mut part, block, cfg.v3_tick_window_words).await;
        for (i, fee) in
            discovery::read_fees(&provider, &cfg, &part, alloy::eips::BlockId::number(block))
                .await?
        {
            part[i].fee = fee;
        }
        let quotes: Vec<_> = part
            .iter()
            .enumerate()
            .flat_map(|(i, p)| quoter::sample(i, p, 3))
            .collect();
        for p in &part {
            rows.entry(p.dex.clone()).or_default().pools += 1;
        }
        for c in quoter::check(&provider, &cfg, &part, quotes, block).await? {
            let p = &part[c.quote.pool];
            let row = rows.entry(p.dex.clone()).or_default();
            row.quotes += 1;
            match c.off_ppm() {
                None => {
                    row.no_answer += 1;
                    unanswered.push((block, p.dex.clone(), p.address, c));
                }
                Some(ppm) => {
                    row.refused += usize::from(c.both_refuse());
                    row.exact += usize::from(ppm == 0 && !c.both_refuse());
                    row.worst_ppm = row.worst_ppm.max(ppm);
                    if !c.within(tolerance) {
                        row.wrong += 1;
                        wrong.push((block, p.address, c));
                    }
                }
            }
        }
    }
    println!("Our quotes against the exchanges' own, tolerance {tolerance} ppm (millionths)");
    println!(
        "  {:<16} {:>6} {:>7} {:>7} {:>12} {:>7} {:>9} {:>10}",
        "dex", "pools", "quotes", "exact", "both refuse", "wrong", "no answer", "worst ppm"
    );
    for (dex, r) in &rows {
        println!(
            "  {dex:<16} {:>6} {:>7} {:>7} {:>12} {:>7} {:>9} {:>10}",
            r.pools, r.quotes, r.exact, r.refused, r.wrong, r.no_answer, r.worst_ppm
        );
    }
    for (block, pool, c) in &wrong {
        println!(
            "  WRONG {pool} at block {block}: {} in, zero_for_one={}, ours {}, chain {}",
            c.quote.amount_in,
            c.quote.zero_for_one,
            c.quote.ours,
            c.chain.unwrap_or_default()
        );
    }
    for (block, dex, pool, c) in &unanswered {
        println!(
            "  NO ANSWER {dex}:{pool} at block {block}: {} in, zero_for_one={}, ours {}; the exchange refuses this size",
            c.quote.amount_in, c.quote.zero_for_one, c.quote.ours
        );
    }
    if !not_covered.is_empty() {
        println!(
            "  NOT CHECKED (no quoter configured for their exchange): {}",
            not_covered
                .iter()
                .map(|p| format!("{}:{}", p.dex, p.address))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let compared: usize = rows.values().map(|r| r.pools).sum();
    let total = compared + not_covered.len();
    let checked = rows.values().any(|r| r.quotes > 0);
    Ok(
        if !checked || rows.values().any(|r| r.wrong > 0 || r.no_answer > 0) {
            println!("RESULT: FAILED (wrong or unanswered quotes, or nothing to compare)");
            ExitCode::from(EXIT_QUOTES)
        } else if !not_covered.is_empty() {
            println!(
                "RESULT: PARTIAL, not a full validation: {compared} of {total} pools compared, all right"
            );
            ExitCode::from(EXIT_QUOTES_PARTIAL)
        } else {
            println!("RESULT: COMPLETE: all {total} pools compared, all right");
            ExitCode::SUCCESS
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_mode_refuses_a_key() {
        assert!(check_key_policy(Mode::Shadow, true, true).is_err());
        assert!(check_key_policy(Mode::Shadow, false, true).is_ok());
        assert!(check_key_policy(Mode::Shadow, false, false).is_ok());
        assert!(check_key_policy(Mode::Live, false, true).is_err());
        assert!(check_key_policy(Mode::Live, true, true).is_ok());
    }
}
