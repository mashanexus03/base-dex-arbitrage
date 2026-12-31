//! Circuit breakers for live execution.
//!
//! - Pause after `max_consecutive_reverts` failed transactions in a row
//!   (stays paused until an operator runs `arb breaker reset`).
//! - Never pay more than `max_priority_fee_wei` per gas.
//! - Never spend more than `daily_gas_budget_wei` on gas in one UTC day,
//!   counting the worst-case cost of a transaction before it is sent. On
//!   Base that cost is L2 execution gas *plus* the L1 data fee charged by the
//!   `GasPriceOracle`; both are reserved before sending and both are
//!   recorded once the receipt is in.
//!
//! The revert streak counts every live send that did not succeed: a
//! transaction that reverted on chain, a broadcast the node rejected, and a
//! transaction whose receipt never arrived in time (outcome unknown, so it is
//! counted as a revert at its worst-case cost). A failed or timed-out
//! pre-send `eth_call` is *not* counted: nothing was broadcast and no gas was
//! paid. The streak goes back to 0 only after a successful transaction, and
//! only while the breaker is not yet paused. Once paused, neither a success,
//! a restart nor a new UTC day clears it: only `arb breaker reset --yes`.
//!
//! [`PersistentBreaker`] keeps that state in a file so a restart (crash,
//! `Restart=always`, reboot) cannot reset the daily spend or the revert
//! streak. It fails closed: a missing, unreadable or corrupt file stops live
//! mode from starting, every reservation is saved *before* a transaction may
//! be sent, and a transaction whose outcome was never recorded (the process
//! died while it was in flight) counts as a revert at its worst-case cost.

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy)]
pub struct BreakerConfig {
    pub max_consecutive_reverts: u32,
    pub max_priority_fee_wei: u128,
    pub daily_gas_budget_wei: u128,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        BreakerConfig {
            max_consecutive_reverts: 3,
            max_priority_fee_wei: 1_000_000_000, // 1 gwei
            daily_gas_budget_wei: 10_000_000_000_000_000, // 0.01 ETH
        }
    }
}

/// Why a send was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Refusal {
    /// Paused after too many reverts in a row.
    TooManyReverts { consecutive: u32 },
    /// This transaction could push today's gas spend over the budget.
    DailyBudget {
        spent_wei: u128,
        budget_wei: u128,
        needed_wei: u128,
    },
    /// The breaker state could not be saved, so nothing may be sent.
    StateNotSaved { error: String },
}

#[derive(Debug)]
pub struct CircuitBreaker {
    cfg: BreakerConfig,
    consecutive_reverts: u32,
    paused: bool,
    day: i64,
    spent_today_wei: u128,
    /// Worst-case cost reserved for transactions still in flight.
    reserved_wei: u128,
}

/// Permission to send one transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permit {
    /// Priority fee to use, already capped.
    pub priority_fee_wei: u128,
    /// Worst-case gas cost (L2 + L1 data fee) reserved against the daily budget.
    pub reserved_wei: u128,
}

/// The L1 data fee can rise between the `GasPriceOracle` reading and
/// inclusion; the reservation assumes it may double.
pub const L1_FEE_RESERVE_FACTOR: u128 = 2;

impl CircuitBreaker {
    pub fn new(cfg: BreakerConfig, today: i64) -> Self {
        CircuitBreaker {
            cfg,
            consecutive_reverts: 0,
            paused: false,
            day: today,
            spent_today_wei: 0,
            reserved_wei: 0,
        }
    }

    pub fn config(&self) -> BreakerConfig {
        self.cfg
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    fn roll_day(&mut self, today: i64) {
        if today != self.day {
            self.day = today;
            self.spent_today_wei = 0;
        }
    }

    /// Ask to send a transaction with `gas_limit` gas at `base_fee_wei`, a
    /// desired priority fee and an estimated L1 data fee (`GasPriceOracle`).
    /// Returns the capped fee and reserves the worst case.
    pub fn permit(
        &mut self,
        today: i64,
        gas_limit: u64,
        base_fee_wei: u128,
        wanted_priority_wei: u128,
        l1_fee_wei: u128,
    ) -> Result<Permit, Refusal> {
        self.roll_day(today);
        if self.paused {
            return Err(Refusal::TooManyReverts {
                consecutive: self.consecutive_reverts,
            });
        }
        let priority = wanted_priority_wei.min(self.cfg.max_priority_fee_wei);
        // Worst case: the max fee we will set (2x base fee + priority) times
        // the gas limit, plus the L1 data fee with room to rise.
        let worst = worst_case_wei(gas_limit, base_fee_wei, priority, l1_fee_wei);
        let committed = self.spent_today_wei.saturating_add(self.reserved_wei);
        if committed.saturating_add(worst) > self.cfg.daily_gas_budget_wei {
            return Err(Refusal::DailyBudget {
                spent_wei: committed,
                budget_wei: self.cfg.daily_gas_budget_wei,
                needed_wei: worst,
            });
        }
        self.reserved_wei += worst;
        Ok(Permit {
            priority_fee_wei: priority,
            reserved_wei: worst,
        })
    }

    /// Record a mined transaction (or a send that failed before mining, with
    /// `gas_cost_wei = 0`). `gas_cost_wei` is everything the transaction
    /// paid: L2 execution gas plus the L1 data fee.
    /// A transaction that was never included (a pinned send whose state
    /// predicates did not hold before it expired): give its reservation back.
    /// Nothing was paid, so neither the spend nor the revert streak changes.
    pub fn release(&mut self, permit: Permit) {
        self.reserved_wei = self.reserved_wei.saturating_sub(permit.reserved_wei);
    }

    pub fn record(&mut self, today: i64, permit: Permit, success: bool, gas_cost_wei: u128) {
        self.reserved_wei = self.reserved_wei.saturating_sub(permit.reserved_wei);
        self.roll_day(today);
        self.spent_today_wei = self.spent_today_wei.saturating_add(gas_cost_wei);
        if success {
            self.consecutive_reverts = 0;
        } else {
            self.consecutive_reverts += 1;
            if self.consecutive_reverts >= self.cfg.max_consecutive_reverts {
                self.paused = true;
            }
        }
    }

    pub fn spent_today_wei(&self) -> u128 {
        self.spent_today_wei
    }

    pub fn consecutive_reverts(&self) -> u32 {
        self.consecutive_reverts
    }

    fn state(&self, in_flight: u32) -> BreakerState {
        BreakerState {
            version: STATE_VERSION,
            day: self.day,
            consecutive_reverts: self.consecutive_reverts,
            paused: self.paused,
            spent_today_wei: self.spent_today_wei.to_string(),
            in_flight,
            in_flight_wei: self.reserved_wei.to_string(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

const STATE_VERSION: u32 = 1;

/// What is saved on disk (`BREAKER_STATE_FILE`). Wei amounts are decimal
/// strings so they survive any JSON tooling without losing precision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BreakerState {
    pub version: u32,
    /// UTC day (days since the Unix epoch) that `spent_today_wei` belongs to.
    pub day: i64,
    pub consecutive_reverts: u32,
    pub paused: bool,
    pub spent_today_wei: String,
    /// Transactions permitted but not yet recorded as mined or failed.
    pub in_flight: u32,
    /// Worst-case cost reserved for them.
    pub in_flight_wei: String,
    pub updated_at: String,
}

impl BreakerState {
    fn fresh(today: i64) -> Self {
        CircuitBreaker::new(BreakerConfig::default(), today).state(0)
    }

    fn wei(field: &str, v: &str) -> anyhow::Result<u128> {
        v.parse::<u128>()
            .with_context(|| format!("breaker state field {field} is not a wei amount: {v:?}"))
    }

    pub fn spent_today(&self) -> anyhow::Result<u128> {
        Self::wei("spent_today_wei", &self.spent_today_wei)
    }

    pub fn reserved(&self) -> anyhow::Result<u128> {
        Self::wei("in_flight_wei", &self.in_flight_wei)
    }

    /// Read and validate a state file. Anything unexpected is an error.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "reading breaker state {} (live mode needs it; create it once with `arb breaker init`)",
                path.display()
            )
        })?;
        let st: BreakerState = serde_json::from_str(&text)
            .with_context(|| format!("breaker state {} is corrupt", path.display()))?;
        if st.version != STATE_VERSION {
            bail!(
                "breaker state {} has version {}, expected {STATE_VERSION}",
                path.display(),
                st.version
            );
        }
        st.spent_today()?;
        st.reserved()?;
        Ok(st)
    }

    /// Write atomically: temp file, fsync, rename, fsync the directory.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let tmp = path.with_extension("json.tmp");
        let mut text = serde_json::to_vec_pretty(self)?;
        text.push(b'\n');
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("writing {}", tmp.display()))?;
            f.write_all(&text)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

/// A [`CircuitBreaker`] whose state survives restarts.
#[derive(Debug)]
pub struct PersistentBreaker {
    inner: CircuitBreaker,
    path: PathBuf,
    in_flight: u32,
}

impl PersistentBreaker {
    /// Load the saved state for live trading. Fails if the file is missing
    /// or invalid. A transaction left in flight by a previous process is
    /// counted as a revert that spent its full reservation, and the result is
    /// saved before this returns.
    pub fn open(path: &Path, cfg: BreakerConfig, today: i64) -> anyhow::Result<Self> {
        let st = BreakerState::load(path)?;
        let mut inner = CircuitBreaker {
            cfg,
            consecutive_reverts: st.consecutive_reverts,
            paused: st.paused,
            day: st.day,
            spent_today_wei: st.spent_today()?,
            reserved_wei: 0,
        };
        if st.in_flight > 0 {
            tracing::warn!(
                in_flight = st.in_flight,
                reserved_wei = %st.in_flight_wei,
                "previous process stopped with a transaction in flight; counting it as a revert at its worst-case gas cost"
            );
            inner.spent_today_wei = inner.spent_today_wei.saturating_add(st.reserved()?);
            inner.consecutive_reverts = inner.consecutive_reverts.saturating_add(st.in_flight);
        }
        if inner.consecutive_reverts >= cfg.max_consecutive_reverts {
            inner.paused = true;
        }
        inner.roll_day(today);
        let b = PersistentBreaker {
            inner,
            path: path.to_path_buf(),
            in_flight: 0,
        };
        b.save()?;
        Ok(b)
    }

    /// Create the state file the first time. Refuses to overwrite one.
    pub fn init(path: &Path, today: i64) -> anyhow::Result<BreakerState> {
        if path.exists() {
            bail!(
                "{} already exists; use `arb breaker status` or `arb breaker reset`",
                path.display()
            );
        }
        let st = BreakerState::fresh(today);
        st.save(path)?;
        Ok(st)
    }

    /// Operator reset after investigating a pause: clears the pause and the
    /// revert streak. Today's gas spend is kept (in-flight reservations from
    /// a dead process are folded into it), so a reset never raises the
    /// remaining daily budget.
    pub fn reset(path: &Path, today: i64) -> anyhow::Result<BreakerState> {
        let st = BreakerState::load(path)?;
        let mut spent = st.spent_today()?.saturating_add(st.reserved()?);
        let mut day = st.day;
        if today != day {
            day = today;
            spent = 0;
        }
        let mut b = CircuitBreaker::new(BreakerConfig::default(), day);
        b.spent_today_wei = spent;
        let new = b.state(0);
        new.save(path)?;
        Ok(new)
    }

    pub fn is_paused(&self) -> bool {
        self.inner.is_paused()
    }

    pub fn config(&self) -> BreakerConfig {
        self.inner.config()
    }

    pub fn consecutive_reverts(&self) -> u32 {
        self.inner.consecutive_reverts()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn spent_today_wei(&self) -> u128 {
        self.inner.spent_today_wei()
    }

    fn save(&self) -> anyhow::Result<()> {
        self.inner.state(self.in_flight).save(&self.path)
    }

    /// Like [`CircuitBreaker::permit`], but the reservation is on disk before
    /// this returns `Ok`. If saving fails, nothing is reserved and the send is refused.
    pub fn permit(
        &mut self,
        today: i64,
        gas_limit: u64,
        base_fee_wei: u128,
        wanted_priority_wei: u128,
        l1_fee_wei: u128,
    ) -> Result<Permit, Refusal> {
        let p = self.inner.permit(
            today,
            gas_limit,
            base_fee_wei,
            wanted_priority_wei,
            l1_fee_wei,
        )?;
        self.in_flight += 1;
        if let Err(e) = self.save() {
            self.in_flight -= 1;
            self.inner.reserved_wei = self.inner.reserved_wei.saturating_sub(p.reserved_wei);
            return Err(Refusal::StateNotSaved {
                error: format!("{e:#}"),
            });
        }
        Ok(p)
    }

    /// Record the outcome and save it. If saving fails the breaker pauses
    /// itself (in memory) so nothing more is sent by this process.
    pub fn record(
        &mut self,
        today: i64,
        permit: Permit,
        success: bool,
        gas_cost_wei: u128,
    ) -> anyhow::Result<()> {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.inner.record(today, permit, success, gas_cost_wei);
        if let Err(e) = self.save() {
            self.inner.paused = true;
            return Err(e.context("saving breaker state; breaker paused"));
        }
        Ok(())
    }

    /// Like [`CircuitBreaker::release`], saved. If saving fails the breaker
    /// pauses itself (in memory).
    pub fn release(&mut self, permit: Permit) -> anyhow::Result<()> {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.inner.release(permit);
        if let Err(e) = self.save() {
            self.inner.paused = true;
            return Err(e.context("saving breaker state; breaker paused"));
        }
        Ok(())
    }
}

/// Worst-case total cost of one transaction: `(2 x base fee + priority) x
/// gas_limit` on L2 (the max fee the submitter sets) plus
/// [`L1_FEE_RESERVE_FACTOR`] x the estimated L1 data fee.
pub fn worst_case_wei(
    gas_limit: u64,
    base_fee_wei: u128,
    priority_wei: u128,
    l1_fee_wei: u128,
) -> u128 {
    base_fee_wei
        .saturating_mul(2)
        .saturating_add(priority_wei)
        .saturating_mul(gas_limit as u128)
        .saturating_add(l1_fee_wei.saturating_mul(L1_FEE_RESERVE_FACTOR))
}

/// Days since the Unix epoch (UTC), for daily budgets.
pub fn utc_day(now: chrono::DateTime<chrono::Utc>) -> i64 {
    now.timestamp().div_euclid(86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BreakerConfig {
        BreakerConfig {
            max_consecutive_reverts: 3,
            max_priority_fee_wei: 100,
            daily_gas_budget_wei: 1_000_000,
        }
    }

    #[test]
    fn release_returns_the_reservation_without_spend_or_streak() {
        let mut b = CircuitBreaker::new(cfg(), 0);
        let first = b.permit(0, 1000, 10, 50, 0).unwrap();
        b.record(0, first, false, 30);
        let p = b.permit(0, 1000, 10, 50, 0).unwrap();
        assert!(b.reserved_wei > 0);
        b.release(p);
        assert_eq!(b.reserved_wei, 0);
        assert_eq!(b.spent_today_wei(), 30);
        assert_eq!(b.consecutive_reverts(), 1);
    }

    #[test]
    fn caps_priority_fee() {
        let mut b = CircuitBreaker::new(cfg(), 0);
        let p = b.permit(0, 1000, 10, 5_000, 0).unwrap();
        assert_eq!(p.priority_fee_wei, 100);
    }

    #[test]
    fn pauses_after_consecutive_reverts_and_success_resets() {
        let mut b = CircuitBreaker::new(cfg(), 0);
        for _ in 0..2 {
            let p = b.permit(0, 10, 1, 1, 0).unwrap();
            b.record(0, p, false, 10);
        }
        let p = b.permit(0, 10, 1, 1, 0).unwrap();
        b.record(0, p, true, 10); // resets the streak
        for _ in 0..3 {
            let p = b.permit(0, 10, 1, 1, 0).unwrap();
            b.record(0, p, false, 10);
        }
        assert!(b.is_paused());
        assert_eq!(
            b.permit(0, 10, 1, 1, 0),
            Err(Refusal::TooManyReverts { consecutive: 3 })
        );
        // A new day does not unpause: a human has to look first.
        assert!(b.permit(1, 10, 1, 1, 0).is_err());
    }

    #[test]
    fn daily_budget_counts_in_flight_and_resets_next_day() {
        let mut b = CircuitBreaker::new(cfg(), 0);
        // worst = (2*100 + 100) * 2000 = 600_000
        let p1 = b.permit(0, 2000, 100, 100, 0).unwrap();
        // second one would reserve another 600_000 > 1_000_000 budget
        assert!(matches!(
            b.permit(0, 2000, 100, 100, 0),
            Err(Refusal::DailyBudget { .. })
        ));
        b.record(0, p1, true, 300_000);
        assert_eq!(b.spent_today_wei(), 300_000);
        let p2 = b.permit(0, 2000, 100, 100, 0).unwrap(); // 300k spent + 600k reserved fits
        assert!(b.permit(0, 2000, 100, 100, 0).is_err());
        b.record(0, p2, true, 300_000);
        assert!(b.permit(0, 2000, 100, 100, 0).is_err()); // 600k spent + 600k > budget
        assert!(b.permit(1, 2000, 100, 100, 0).is_ok()); // new day: spend resets
    }

    #[test]
    fn daily_budget_reserves_and_counts_the_l1_data_fee() {
        let mut b = CircuitBreaker::new(cfg(), 0);
        // L2 worst = (2*100 + 100) * 2000 = 600_000; L1 200_000 reserved at 2x.
        let p = b.permit(0, 2000, 100, 100, 200_000).unwrap();
        assert_eq!(p.reserved_wei, 600_000 + 400_000);
        // Without the L1 term this second permit (600k) would still fit next
        // to 600k; with it, 1_000_000 is already reserved.
        assert!(matches!(
            b.permit(0, 1, 0, 0, 1),
            Err(Refusal::DailyBudget { .. })
        ));
        // Spend recorded is L2 + L1 actually paid.
        b.record(0, p, true, 250_000 + 180_000);
        assert_eq!(b.spent_today_wei(), 430_000);
        // An L1 fee alone can exhaust the budget even with tiny L2 gas.
        assert!(matches!(
            b.permit(0, 10, 1, 1, 300_000),
            Err(Refusal::DailyBudget { .. })
        ));
        assert!(b.permit(0, 10, 1, 1, 200_000).is_ok());
    }

    #[test]
    fn worst_case_adds_doubled_l1_fee_to_l2_max_fee() {
        assert_eq!(worst_case_wei(1000, 10, 5, 0), 25_000);
        assert_eq!(worst_case_wei(1000, 10, 5, 7), 25_014);
        assert_eq!(worst_case_wei(u64::MAX, u128::MAX, 1, 1), u128::MAX);
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "breaker-{name}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            std::fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
        fn file(&self) -> PathBuf {
            self.0.join("state").join("breaker.json")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_or_corrupt_state_fails_closed() {
        let t = TempDir::new("missing");
        let path = t.file();
        assert!(PersistentBreaker::open(&path, cfg(), 0).is_err());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert!(PersistentBreaker::open(&path, cfg(), 0).is_err());
        // Unknown fields or a bad amount are rejected too, not guessed around.
        let mut st = BreakerState::fresh(0);
        st.spent_today_wei = "-5".into();
        std::fs::write(&path, serde_json::to_string(&st).unwrap()).unwrap();
        assert!(PersistentBreaker::open(&path, cfg(), 0).is_err());
        // reset needs an existing, valid file as well.
        assert!(PersistentBreaker::reset(&path, 0).is_err());
    }

    #[test]
    fn init_refuses_to_overwrite() {
        let t = TempDir::new("init");
        PersistentBreaker::init(&t.file(), 0).unwrap();
        assert!(PersistentBreaker::init(&t.file(), 0).is_err());
    }

    #[test]
    fn restart_keeps_daily_spend_and_revert_streak() {
        let t = TempDir::new("restart");
        let path = t.file();
        PersistentBreaker::init(&path, 0).unwrap();
        {
            let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
            let p = b.permit(0, 2000, 100, 100, 0).unwrap();
            b.record(0, p, false, 300_000).unwrap();
            let p = b.permit(0, 10, 1, 1, 0).unwrap();
            b.record(0, p, false, 10).unwrap();
        } // "crash"
        let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
        assert_eq!(b.spent_today_wei(), 300_010);
        assert_eq!(b.inner.consecutive_reverts(), 2);
        // Third revert after the restart still pauses.
        let p = b.permit(0, 10, 1, 1, 0).unwrap();
        b.record(0, p, false, 10).unwrap();
        assert!(b.is_paused());
        drop(b);
        // ...and the pause survives restarts and the day changing.
        let mut b = PersistentBreaker::open(&path, cfg(), 5).unwrap();
        assert!(b.is_paused());
        assert!(matches!(
            b.permit(5, 10, 1, 1, 0),
            Err(Refusal::TooManyReverts { .. })
        ));
    }

    #[test]
    fn restart_cannot_refill_todays_budget() {
        let t = TempDir::new("budget");
        let path = t.file();
        PersistentBreaker::init(&path, 0).unwrap();
        {
            let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
            let p = b.permit(0, 2000, 100, 100, 0).unwrap(); // reserves 600k
            b.record(0, p, true, 600_000).unwrap();
        }
        let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
        assert!(matches!(
            b.permit(0, 2000, 100, 100, 0),
            Err(Refusal::DailyBudget { .. })
        ));
        // A new UTC day does reset the spend.
        let mut b2 = PersistentBreaker::open(&path, cfg(), 1).unwrap();
        assert!(b2.permit(1, 2000, 100, 100, 0).is_ok());
        drop(b);
    }

    #[test]
    fn transaction_in_flight_at_crash_counts_as_worst_case_revert() {
        let t = TempDir::new("inflight");
        let path = t.file();
        PersistentBreaker::init(&path, 0).unwrap();
        {
            let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
            let _p = b.permit(0, 2000, 100, 100, 0).unwrap(); // 600k reserved, then "crash"
            let saved = BreakerState::load(&path).unwrap();
            assert_eq!(saved.in_flight, 1);
            assert_eq!(saved.in_flight_wei, "600000");
        }
        let b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
        assert_eq!(b.spent_today_wei(), 600_000);
        assert_eq!(b.inner.consecutive_reverts(), 1);
        let saved = BreakerState::load(&path).unwrap();
        assert_eq!(
            (saved.in_flight, saved.spent_today_wei.as_str()),
            (0, "600000")
        );
    }

    #[test]
    fn unsaved_reservation_refuses_to_send() {
        let t = TempDir::new("unsaved");
        let path = t.file();
        PersistentBreaker::init(&path, 0).unwrap();
        let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
        // Make the state directory unwritable by replacing it with a file.
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path.parent().unwrap(), "not a dir").unwrap();
        assert!(matches!(
            b.permit(0, 10, 1, 1, 0),
            Err(Refusal::StateNotSaved { .. })
        ));
        assert_eq!(b.inner.reserved_wei, 0);
    }

    #[test]
    fn reset_clears_pause_but_keeps_todays_spend() {
        let t = TempDir::new("reset");
        let path = t.file();
        PersistentBreaker::init(&path, 0).unwrap();
        {
            let mut b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
            for _ in 0..3 {
                let p = b.permit(0, 10, 1, 1, 0).unwrap();
                b.record(0, p, false, 100).unwrap();
            }
            assert!(b.is_paused());
        }
        let st = PersistentBreaker::reset(&path, 0).unwrap();
        assert!(!st.paused);
        assert_eq!(st.consecutive_reverts, 0);
        assert_eq!(st.spent_today_wei, "300");
        let b = PersistentBreaker::open(&path, cfg(), 0).unwrap();
        assert!(!b.is_paused());
        assert_eq!(b.spent_today_wei(), 300);
    }
}
