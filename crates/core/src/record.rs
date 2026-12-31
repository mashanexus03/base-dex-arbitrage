//! The opportunity record every chain worker writes (one JSON line each).

use serde::{Deserialize, Serialize};

/// One line in `quotes-*.jsonl`: our quote differed from the exchange's own.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuoteMismatch {
    pub ts: String,
    pub block: u64,
    /// "dex:address".
    pub pool: String,
    pub zero_for_one: bool,
    pub amount_in: String,
    pub ours: String,
    pub chain: String,
    pub off_ppm: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpportunityRecord {
    pub ts: String,
    pub chain: String,
    pub block: u64,
    /// Hash of `block` as our streams reported it, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_hash: Option<String>,
    /// Human-readable route, e.g. "WETH>USDC>WETH".
    pub route: String,
    /// Pools in order, each as "dex:address".
    pub pools: Vec<String>,
    pub start_token: String,
    /// Borrow size in the start token's smallest unit.
    pub amount_in_raw: String,
    pub amount_in: f64,
    /// Locally predicted gross profit (start token units, human).
    pub predicted_profit: f64,
    /// Hot-path *prediction* of the transaction's gas cost (configured
    /// `gas_units_estimate` x latest base fee + priority, plus the latest L1
    /// fee), in ETH. Used for ranking only; the measured cost of the
    /// simulated transaction is `sim_gas_cost_eth`.
    pub gas_cost_eth: f64,
    /// L1 data fee of the existing-block simulation, in ETH (GasPriceOracle;
    /// see `sim_fee_issues` for fallbacks). Before simulation: the hot-path value.
    pub l1_fee_eth: Option<f64>,
    /// Locally predicted net profit, in ETH.
    pub predicted_net_eth: Option<f64>,
    /// Price of `start_token` in WETH used to value this candidate (WETH = 1.0).
    #[serde(default)]
    pub token_price_weth: Option<f64>,
    /// Trade size valued in ETH (`amount_in x token_price_weth`).
    #[serde(default)]
    pub amount_in_eth: Option<f64>,
    /// The live send threshold in force (`min_profit_eth`): live mode sends
    /// only if the simulated net profit is at least this.
    #[serde(default)]
    pub min_profit_eth: Option<f64>,

    /// Result of simulating the executor with eth_call at `block`.
    pub sim_ok: Option<bool>,
    pub sim_profit: Option<f64>,
    pub sim_gas_used: Option<u64>,
    /// Simulated profit valued in ETH minus `sim_gas_cost_eth`. None if the
    /// simulation failed or a fee input is unknown (see `sim_fee_issues`).
    pub sim_net_eth: Option<f64>,
    pub sim_error: Option<String>,
    /// Total fee (L2 execution + L1 data) subtracted in `sim_net_eth`, in ETH.
    #[serde(default)]
    pub sim_gas_cost_eth: Option<f64>,
    /// Fee inputs of `sim_net_eth` that had to fall back (empty = all measured).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sim_fee_issues: Vec<String>,
    /// Drift check, run only when our math said profit but the simulation
    /// reverted: each route pool whose on-chain state at `block` differed from
    /// the bot's copy, as "dex:address: what differed". `Some(empty)` means
    /// every pool matched (so the failure is not stale data); `None` means
    /// the check did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_drift: Option<Vec<String>>,

    /// LEGACY, gross only: the same call one block later succeeded with a
    /// positive *gross* profit. It ignores fees, so it is kept for older
    /// tooling but no longer used by `arb report`; see `next_net_eth`.
    pub still_open_next_block: Option<bool>,

    /// Next-block recheck (shadow mode): the same transaction simulated on the
    /// state after block `next_block`, with its own gas estimate, L1 fee and
    /// base fee. The existing-block values above are left untouched.
    #[serde(default)]
    pub next_block: Option<u64>,
    #[serde(default)]
    pub next_sim_ok: Option<bool>,
    /// Gross profit one block later (start token units, human).
    #[serde(default)]
    pub next_sim_profit: Option<f64>,
    #[serde(default)]
    pub next_sim_gas_used: Option<u64>,
    #[serde(default)]
    pub next_l1_fee_eth: Option<f64>,
    #[serde(default)]
    pub next_gas_cost_eth: Option<f64>,
    /// Net profit one block later, after L2 gas and the L1 data fee, in ETH.
    /// None if the recheck reverted or a fee input is unknown.
    #[serde(default)]
    pub next_net_eth: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_fee_issues: Vec<String>,
    #[serde(default)]
    pub next_sim_error: Option<String>,

    /// Speed: ms from the first pool event of `block` reaching us to this
    /// candidate being ready (our own math done, before any RPC call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<f64>,
    /// Speed: ms from the same first event to the existing-block eth_call
    /// finishing (the pre-send simulation the live path waits for today).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sim_done_ms: Option<f64>,

    /// State pins (Base validity transactions; shadow: measured only).
    /// Route pools whose price word was located in storage, of `pools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins_found: Option<u32>,
    /// Every route pool pinned and every pinned word equals our copy at
    /// `block`: a pinned transaction built from this record was eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins_match: Option<bool>,
    /// The same pins still held after `next_block`. false = a pinned
    /// transaction would have been held back (no fee), true = still eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins_hold_next_block: Option<bool>,

    /// Local simulator (SIM_BACKEND=revm|hybrid): the executor run in revm on
    /// the bot's own pool copies, at `block`. Time it took, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_us: Option<f64>,
    /// `None` with `local_us` set = the local state was not ready (see `local_error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_profit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_gas_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_net_eth: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_error: Option<String>,
    /// Hybrid mode: how the local answer compares with `eth_call` at `block`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parity: Option<Parity>,

    /// Live mode: transaction hash and outcome.
    pub tx_hash: Option<String>,
    pub tx_status: Option<String>,
}

/// Local simulator against `eth_call`, for one candidate at one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parity {
    /// Both reverted, or both passed with exactly the same profit.
    Match,
    /// revm passed it, the network reverted: the dangerous kind.
    FalsePass,
    /// revm rejected a trade the network accepts.
    FalseReject,
    /// Both passed, with a different profit.
    ProfitDiffers,
    /// Not compared: the local state was not ready.
    StateNotReady,
    /// Not compared: the `eth_call` got no answer (network, timeout, rate limit).
    NoNetworkAnswer,
    /// Not compared: rejected by revm, past the hourly check limit.
    NotSampled,
}

impl Parity {
    pub fn compared(self) -> bool {
        matches!(self, Parity::Match) || self.disagrees()
    }

    pub fn disagrees(self) -> bool {
        matches!(
            self,
            Parity::FalsePass | Parity::FalseReject | Parity::ProfitDiffers
        )
    }

    /// Compare two answers: `Some(profit)` = passed, `None` = reverted.
    pub fn of<T: PartialEq>(local: Option<T>, network: Option<T>) -> Self {
        match (local, network) {
            (None, None) => Parity::Match,
            (Some(a), Some(b)) if a == b => Parity::Match,
            (Some(_), Some(_)) => Parity::ProfitDiffers,
            (Some(_), None) => Parity::FalsePass,
            (None, Some(_)) => Parity::FalseReject,
        }
    }
}

/// What happened to a candidate one block later, net of fees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NextBlockOutcome {
    /// Live mode would have sent it (existing-block net >= threshold), and one
    /// block later it still cleared the threshold after fees, with every fee
    /// input measured. The only outcome `arb report` counts as catchable.
    Catchable,
    /// As `Catchable`, but a fee input fell back (gas estimate, L1 fee).
    CatchableFeesIncomplete,
    /// Still made money after fees, but less than the live threshold.
    BelowThreshold,
    /// The call still succeeded but lost money after fees.
    NetLoss,
    /// The call reverted one block later (someone else took the spread).
    Closed,
    /// The call succeeded but the net value is unknown (base fee or price missing).
    NetUnavailable,
    /// Not re-checked (shutdown, or the next block did not arrive in time).
    NotRechecked,
    /// Written by an older version that only recorded the gross check.
    LegacyGrossOnly,
    /// Live mode would not have sent it at the existing block (or the
    /// existing-block simulation failed), so next-block survival does not apply.
    NotSendable,
}

impl NextBlockOutcome {
    pub fn label(self) -> &'static str {
        match self {
            NextBlockOutcome::Catchable => "catchable (net >= threshold, fees measured)",
            NextBlockOutcome::CatchableFeesIncomplete => "catchable but fee estimate incomplete",
            NextBlockOutcome::BelowThreshold => "still open, net below threshold",
            NextBlockOutcome::NetLoss => "still open, loss after fees",
            NextBlockOutcome::Closed => "closed (reverted next block)",
            NextBlockOutcome::NetUnavailable => "net unavailable (base fee/price unknown)",
            NextBlockOutcome::NotRechecked => "not re-checked (shutdown/timeout)",
            NextBlockOutcome::LegacyGrossOnly => "older record, gross-only check",
            NextBlockOutcome::NotSendable => "not sendable at its own block",
        }
    }
}

/// `net` clears the live send threshold (and is strictly positive).
pub fn clears(net: f64, min_profit_eth: Option<f64>) -> bool {
    net > 0.0 && net >= min_profit_eth.unwrap_or(0.0)
}

impl OpportunityRecord {
    /// Live mode would have sent this at its own block: the simulation passed
    /// and its net profit after fees cleared the threshold.
    pub fn sendable(&self) -> bool {
        self.sim_ok == Some(true)
            && self
                .sim_net_eth
                .is_some_and(|n| clears(n, self.min_profit_eth))
    }

    /// Next-block outcome, from the net-of-fee recheck fields.
    pub fn next_block_outcome(&self) -> NextBlockOutcome {
        if !self.sendable() {
            return NextBlockOutcome::NotSendable;
        }
        match self.next_sim_ok {
            None if self.still_open_next_block.is_some() => NextBlockOutcome::LegacyGrossOnly,
            None => NextBlockOutcome::NotRechecked,
            Some(false) => NextBlockOutcome::Closed,
            Some(true) => match self.next_net_eth {
                None => NextBlockOutcome::NetUnavailable,
                Some(n) if clears(n, self.min_profit_eth) => {
                    if self.next_fee_issues.is_empty() {
                        NextBlockOutcome::Catchable
                    } else {
                        NextBlockOutcome::CatchableFeesIncomplete
                    }
                }
                Some(n) if n > 0.0 => NextBlockOutcome::BelowThreshold,
                Some(_) => NextBlockOutcome::NetLoss,
            },
        }
    }
}

/// One line per block in `blocks-*.jsonl`: how quickly the pool mirror caught up.
///
/// Times are wall-clock milliseconds since the Unix epoch on this server, so
/// keep the clock synced (chrony/systemd-timesyncd). Lags are measured from
/// the header's millisecond timestamp (`timestampMs`, added with Base's 200 ms
/// blocks) when the RPC provides it, otherwise from the whole-second
/// timestamp (up to 0.8 s early). The timestamp marks when the sequencer
/// *opened* the block, so
/// `ws_lag_ms` includes the time the block took to build and propagate, not
/// only our own processing (that part is `mirror_us`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlockLagRecord {
    pub ts: String,
    pub chain: String,
    pub block: u64,
    /// Block timestamp from the header, in seconds.
    pub block_timestamp: Option<u64>,
    /// Block timestamp in milliseconds (header `timestampMs`), when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_timestamp_ms: Option<u64>,
    /// Header arrival over the subscription minus block timestamp.
    pub header_lag_ms: Option<f64>,
    /// Last relevant Swap/Sync/Mint/Burn log of the block applied to the mirror,
    /// minus block timestamp. None if the block touched none of our pools.
    pub ws_lag_ms: Option<f64>,
    /// Logs from this block applied to the mirror.
    pub logs: u32,
    /// Total time spent applying those logs, in microseconds (our own CPU cost).
    pub mirror_us: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parity_needs_exactly_the_same_profit() {
        assert_eq!(Parity::of(Some(5), Some(5)), Parity::Match);
        assert_eq!(Parity::of(Some(5), Some(6)), Parity::ProfitDiffers);
        assert_eq!(Parity::of(Some(5), None), Parity::FalsePass);
        assert_eq!(Parity::of(None, Some(5)), Parity::FalseReject);
        assert_eq!(Parity::of::<u8>(None, None), Parity::Match);
        assert!(!Parity::NoNetworkAnswer.compared() && !Parity::StateNotReady.compared());
        // Records written before these fields existed still load.
        let old = serde_json::to_string(&OpportunityRecord::default()).unwrap();
        assert!(!old.contains("parity") && !old.contains("local_"));
        let r: OpportunityRecord = serde_json::from_str(&old).unwrap();
        assert_eq!((r.parity, r.local_us), (None, None));
        let p = serde_json::to_string(&Parity::FalsePass).unwrap();
        assert_eq!(p, "\"false_pass\"");
    }
}
