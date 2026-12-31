//! End-to-end checks of the `arb` binary's fail-closed paths. None of these
//! open a network connection: each one must stop before connecting.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A throwaway, unfunded key that only exists in this test.
const DUMMY_KEY: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

struct Tmp(PathBuf);

impl Tmp {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!(
            "arb-cli-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn example_config() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.example.toml")
}

/// `arb` with a clean environment (only PATH), run inside `dir`.
fn arb(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_arb"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RUST_LOG", "warn")
        .current_dir(dir)
        .arg("--config")
        .arg(example_config())
        .args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn shadow_run_with_a_key_exits_78_without_printing_it() {
    let t = Tmp::new("shadowkey");
    let o = arb(
        &t.0,
        &["run"],
        &[
            ("SHADOW_MODE", "true"),
            ("PRIVATE_KEY", DUMMY_KEY),
            ("WS_URL", "ws://127.0.0.1:9/SECRETPATH"),
        ],
    );
    assert_eq!(o.status.code(), Some(78), "{}", text(&o));
    let out = text(&o);
    assert!(
        out.contains("PRIVATE_KEY is set but SHADOW_MODE=true"),
        "{out}"
    );
    assert!(!out.contains("1111111111"), "key leaked: {out}");
    assert!(!out.contains("SECRETPATH"), "RPC URL leaked: {out}");
}

#[test]
fn live_run_without_breaker_state_exits_78() {
    let t = Tmp::new("livenostate");
    let state = t.0.join("state/breaker.json");
    let o = arb(
        &t.0,
        &["run"],
        &[
            ("SHADOW_MODE", "false"),
            ("PRIVATE_KEY", DUMMY_KEY),
            (
                "EXECUTOR_ADDRESS",
                "0x0000000000000000000000000000000000000001",
            ),
            ("WS_URL", "ws://127.0.0.1:9"),
            ("VERIFY_HTTP_URL", "http://second.example"),
            ("BREAKER_STATE_FILE", state.to_str().unwrap()),
        ],
    );
    assert_eq!(o.status.code(), Some(78), "{}", text(&o));
    assert!(text(&o).contains("arb breaker init"), "{}", text(&o));
    assert!(!state.exists(), "must not create state implicitly");
}

#[test]
fn live_run_with_paused_breaker_exits_78() {
    let t = Tmp::new("livepaused");
    let state = t.0.join("state/breaker.json");
    let env = [("BREAKER_STATE_FILE", state.to_str().unwrap())];
    assert!(arb(&t.0, &["breaker", "init"], &env).status.success());
    // Simulate a pause written by an earlier process.
    let mut st: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    st["paused"] = true.into();
    st["consecutive_reverts"] = 3.into();
    std::fs::write(&state, st.to_string()).unwrap();

    let live = [
        ("SHADOW_MODE", "false"),
        ("PRIVATE_KEY", DUMMY_KEY),
        (
            "EXECUTOR_ADDRESS",
            "0x0000000000000000000000000000000000000001",
        ),
        ("WS_URL", "ws://127.0.0.1:9"),
        ("VERIFY_HTTP_URL", "http://second.example"),
        ("BREAKER_STATE_FILE", state.to_str().unwrap()),
    ];
    let o = arb(&t.0, &["run"], &live);
    assert_eq!(o.status.code(), Some(78), "{}", text(&o));
    assert!(text(&o).contains("paused"), "{}", text(&o));

    // Restarting does not help; only an explicit, confirmed reset does.
    let o = arb(&t.0, &["run"], &live);
    assert_eq!(o.status.code(), Some(78));
    assert!(!arb(&t.0, &["breaker", "reset"], &env).status.success());
    let o = arb(&t.0, &["breaker", "reset", "--yes"], &env);
    assert!(o.status.success(), "{}", text(&o));
    let status = text(&arb(&t.0, &["breaker", "status"], &env));
    assert!(status.contains("paused:               false"), "{status}");
    // init never overwrites existing state.
    assert!(!arb(&t.0, &["breaker", "init"], &env).status.success());
}

#[test]
fn strict_report_without_health_records_exits_3() {
    let t = Tmp::new("report");
    let data = t.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("blocks-2026-12-01.jsonl"),
        "{\"ts\":\"\",\"chain\":\"base\",\"block\":5,\"block_timestamp\":1,\"header_lag_ms\":null,\"ws_lag_ms\":null,\"logs\":0,\"mirror_us\":0}\n",
    )
    .unwrap();
    let o = arb(&t.0, &["report", "--dir", "data", "--strict"], &[]);
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert!(text(&o).contains("INCOMPLETE"));
    // Without --strict the same report still prints and exits 0.
    assert!(arb(&t.0, &["report", "--dir", "data"], &[])
        .status
        .success());
}

/// The report reads both record generations from disk: an older gross-only
/// line (still_open_next_block = true, no next-block net) is not catchable,
/// and the catchable total is the next-block net, not the existing-block net.
#[test]
fn report_counts_catchable_from_next_block_net() {
    let t = Tmp::new("netreport");
    let data = t.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let base = r#""ts":"","chain":"base","route":"WETH>USDC>WETH","pools":["uni:0x1"],"start_token":"WETH","amount_in_raw":"1","amount_in":1.0,"predicted_profit":0.02,"gas_cost_eth":0.00001,"l1_fee_eth":0.000004,"predicted_net_eth":0.02,"sim_ok":true,"sim_profit":0.02,"sim_gas_used":200000,"sim_error":null,"tx_hash":null,"tx_status":null"#;
    let lines = [
        // Older version: gross-only "still open", no next-block net.
        format!(r#"{{{base},"block":10,"sim_net_eth":0.02,"still_open_next_block":true}}"#),
        // Gross still positive one block later, but a loss after fees.
        format!(
            r#"{{{base},"block":11,"sim_net_eth":0.02,"sim_gas_cost_eth":0.00001,"min_profit_eth":0.0001,"still_open_next_block":true,"next_block":12,"next_sim_ok":true,"next_net_eth":-0.00001}}"#
        ),
        // Catchable: next-block net 0.003 (existing block said 0.02).
        format!(
            r#"{{{base},"block":13,"sim_net_eth":0.02,"sim_gas_cost_eth":0.00001,"min_profit_eth":0.0001,"still_open_next_block":true,"next_block":14,"next_sim_ok":true,"next_net_eth":0.003}}"#
        ),
    ];
    std::fs::write(
        data.join("opportunities-2026-12-01.jsonl"),
        lines.join("\n") + "\n",
    )
    .unwrap();
    let o = arb(&t.0, &["report", "--dir", "data"], &[]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(
        out.contains("catchable:                 1 "),
        "only the net-positive recheck counts: {out}"
    );
    assert!(
        out.contains("catchable net profit:      0.003000 ETH"),
        "{out}"
    );
    assert!(out.contains("older record, gross-only check"), "{out}");
    assert!(out.contains("still open, loss after fees"), "{out}");
}

/// Shadow run with an unreachable RPC: it keeps retrying, a second instance
/// on the same data folder is refused, and SIGTERM (what systemd sends) stops
/// it cleanly with start and stop health records.
#[cfg(unix)]
#[test]
fn shadow_run_stops_cleanly_on_sigterm_and_holds_the_data_lock() {
    use std::time::{Duration, Instant};
    let t = Tmp::new("sigterm");
    let env = [("SHADOW_MODE", "true"), ("WS_URL", "ws://127.0.0.1:9")];
    let mut c = Command::new(env!("CARGO_BIN_EXE_arb"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RUST_LOG", "warn")
        .current_dir(&t.0)
        .arg("--config")
        .arg(example_config())
        .arg("run")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child = c.spawn().unwrap();
    let lock = t.0.join("data/.arb-run.lock");
    let start = Instant::now();
    while !lock.exists() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(1500));

    let second = arb(&t.0, &["run"], &env);
    assert_eq!(second.status.code(), Some(78), "{}", text(&second));
    assert!(text(&second).contains("in use by another arb process"));

    let ok = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(ok.success());
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("arb did not stop within 30 s of SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "exit {status:?}");

    let health: Vec<serde_json::Value> = std::fs::read_dir(t.0.join("data"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("health-")
        })
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<_>>()
        })
        .collect();
    let events: Vec<&str> = health
        .iter()
        .map(|h| h["event"].as_str().unwrap())
        .collect();
    assert_eq!(events.first(), Some(&"start"), "{events:?}");
    assert_eq!(events.last(), Some(&"stop"), "{events:?}");
    assert!(health.last().unwrap()["session_errors"].as_u64().unwrap() >= 1);
    assert_eq!(health.last().unwrap()["mode"], "shadow");

    let report = text(&arb(&t.0, &["report", "--dir", "data"], &[]));
    assert!(report.contains("1 stopped cleanly"), "{report}");
}

#[test]
fn live_mode_needs_an_independent_second_provider() {
    let t = Tmp::new("second");
    let mut env = vec![
        ("SHADOW_MODE", "false"),
        ("PRIVATE_KEY", DUMMY_KEY),
        (
            "EXECUTOR_ADDRESS",
            "0x0000000000000000000000000000000000000001",
        ),
        ("WS_URL", "wss://base.provider.example/v2/SECRETPATH"),
    ];
    let o = arb(&t.0, &["run"], &env);
    assert_eq!(o.status.code(), Some(78), "{}", text(&o));
    assert!(text(&o).contains("VERIFY_HTTP_URL"), "{}", text(&o));
    // The same company twice is not a second opinion.
    env.push(("VERIFY_HTTP_URL", "https://other.provider.example/OTHERKEY"));
    let o = arb(&t.0, &["run"], &env);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(78), "{out}");
    assert!(out.contains("VERIFY_HTTP_URL"), "{out}");
    assert!(
        !out.contains("SECRETPATH") && !out.contains("OTHERKEY"),
        "{out}"
    );
}

/// `.env.example`: placeholders only, every variable of the code, and the
/// defaults it shows are the real ones.
#[test]
fn env_example_is_complete_and_holds_no_secret() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join(".env.example")).unwrap();
    let vars: Vec<(&str, &str, bool)> = text
        .lines()
        .filter_map(|l| {
            let (on, l) = match l.strip_prefix('#') {
                Some(rest) => (false, rest),
                None => (true, l),
            };
            let (k, v) = l.split_once('=')?;
            let name = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
            k.chars().all(name).then_some((k, v, on))
        })
        .collect();
    let set: Vec<_> = vars.iter().filter(|v| v.2).map(|v| v.0).collect();
    assert_eq!(set, ["WS_URL", "SHADOW_MODE"], "only these are switched on");
    for (k, v, _) in &vars {
        let hex = v.trim_start_matches("0x");
        let key_like = hex.len() >= 20 && hex.chars().all(|c| c.is_ascii_alphanumeric());
        assert!(!key_like, "{k} looks like a real key or address");
    }
    for name in [
        "AERO_FEE_REFRESH_S",
        "ALLOW_MAJOR_BRIDGE_HOPS",
        "BREAKER_STATE_FILE",
        "DAILY_GAS_BUDGET_ETH",
        "EXECUTOR_ADDRESS",
        "EXECUTOR_ARTIFACT",
        "FINAL_SIM_TIMEOUT_MS",
        "GAS_BUFFER_PCT",
        "HEAD_SILENCE_MS",
        "IPC_PATH",
        "LOGS_RANGE_BLOCKS",
        "MAX_CANDIDATE_AGE_BLOCKS",
        "MAX_CONSECUTIVE_REVERTS",
        "MAX_PRIORITY_FEE_GWEI",
        "PARITY_REJECTS_PER_HOUR",
        "PINNED_SEND",
        "PIN_VALID_BLOCKS",
        "PREFILTER_MIN_NET_ETH",
        "PRIVATE_KEY",
        "QUOTE_CHECK_S",
        "QUOTE_TOLERANCE_PPM",
        "RECEIPT_TIMEOUT_S",
        "REDISCOVER_HOURS",
        "RPC_COMPUTE_UNITS_PER_SEC",
        "RPC_MAX_RETRIES",
        "RPC_MAX_RPS",
        "RPC_RETRY_BACKOFF_MS",
        "SEQUENCER_URL",
        "SHADOW_MODE",
        "SIM_BACKEND",
        "SIM_QUEUE_CAPACITY",
        "SIM_WORKERS",
        "STATE_REFRESH_S",
        "SUB_BUFFER",
        "VERIFY_DEPTH_BLOCKS",
        "VERIFY_HTTP_URL",
        "VERIFY_INTERVAL_S",
        "VERIFY_LOGS_RANGE",
        "VERIFY_MAX_AGE_S",
        "VERIFY_MAX_LAG_BLOCKS",
        "VERIFY_TIMEOUT_MS",
        "WATCH_PROFILE",
        "WS_URL",
    ] {
        assert!(vars.iter().any(|v| v.0 == name), "{name} is not explained");
    }
    let shown = |k: &str| {
        let v = vars.iter().find(|v| v.0 == k)?.1;
        (k != "VERIFY_HTTP_URL").then(|| v.to_string())
    };
    assert_eq!(
        format!(
            "{:?}",
            arb_base::IntegritySettings::from_lookup(shown).unwrap()
        ),
        format!("{:?}", arb_base::IntegritySettings::default())
    );
}
