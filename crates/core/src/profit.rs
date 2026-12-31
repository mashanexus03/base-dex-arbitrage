//! Profit net of the fees one executor transaction would pay on Base.
//!
//! One function values a simulated profit and subtracts the cost of the
//! transaction the bot would send, so the existing-block simulation, the
//! next-block recheck and the live send decision all use the same units and
//! the same assumptions:
//!
//! - **profit**: the executor's balance increase in the borrowed token's
//!   smallest unit, converted with that token's decimals and valued in ETH at
//!   our own pool price (`price_weth`, WETH = 1.0);
//! - **L2 execution**: `gas_units × (base fee + priority fee)`. `gas_units` is
//!   `eth_estimateGas` of the same call (an upper bound of the gas actually
//!   used, so this side is conservative), or the configured
//!   `gas_units_estimate` when the estimate failed;
//! - **L1 data fee**: `GasPriceOracle.getL1Fee` of the signed-size
//!   transaction, or the last value measured (or the configured
//!   `l1_fee_eth`) when the oracle call failed.
//!
//! The contract guard (`minProfit + gasCompensation`) is *not* subtracted
//! again: it is a threshold on the same gross profit, not an extra cost.
//!
//! Anything that had to fall back is listed in [`NetEstimate::issues`]; a
//! missing base fee makes the net value unknown (`None`) instead of silently
//! pricing L2 gas at zero.

use crate::pricing::to_f64;
use alloy::primitives::U256;
use serde::{Deserialize, Serialize};

/// Where the L1 data fee came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1Fee {
    /// `GasPriceOracle.getL1Fee` for this transaction at this block.
    Oracle(u128),
    /// The oracle call failed; this is the last measured value.
    LastMeasured(u128),
    /// The oracle has never answered in this session; configured `l1_fee_eth`.
    Configured(u128),
}

impl L1Fee {
    pub fn wei(self) -> u128 {
        match self {
            L1Fee::Oracle(w) | L1Fee::LastMeasured(w) | L1Fee::Configured(w) => w,
        }
    }
}

/// Issue tags written to the opportunity log (stable strings: the report reads them).
pub const ISSUE_GAS_ESTIMATE_FAILED: &str = "gas_estimate_failed";
pub const ISSUE_L1_FEE_LAST_MEASURED: &str = "l1_fee_oracle_failed_used_last_measured";
pub const ISSUE_L1_FEE_CONFIGURED: &str = "l1_fee_oracle_failed_used_config";
pub const ISSUE_BASE_FEE_UNKNOWN: &str = "base_fee_unknown";
pub const ISSUE_PRICE_UNKNOWN: &str = "token_price_unknown";

/// Fee inputs for one transaction.
#[derive(Debug, Clone, Copy)]
pub struct FeeInputs {
    /// `eth_estimateGas` result, if it succeeded.
    pub gas_estimate: Option<u64>,
    /// Used when `gas_estimate` is `None`.
    pub fallback_gas_units: u64,
    /// Base fee of the latest header at evaluation time. `None` if no header yet.
    pub base_fee_wei: Option<u128>,
    /// Priority fee the bot would actually pay (configured, capped by MAX_PRIORITY_FEE_GWEI).
    pub priority_fee_wei: u128,
    pub l1_fee: L1Fee,
}

/// Fees and net profit of one simulated transaction, in ETH.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetEstimate {
    pub gas_units: u64,
    /// L2 execution cost; `None` if the base fee is unknown.
    pub l2_gas_cost_eth: Option<f64>,
    pub l1_fee_eth: f64,
    /// L2 + L1; `None` if the base fee is unknown.
    pub gas_cost_eth: Option<f64>,
    /// Gross profit valued in ETH; `None` if the token has no price.
    pub profit_eth: Option<f64>,
    /// `profit_eth - gas_cost_eth`; `None` if either is unknown.
    pub net_eth: Option<f64>,
    /// Fallbacks used (see the `ISSUE_*` constants). Empty = every input measured.
    pub issues: Vec<String>,
}

impl NetEstimate {
    /// Every fee input was measured for this transaction (no fallback).
    pub fn complete(&self) -> bool {
        self.issues.is_empty() && self.net_eth.is_some()
    }
}

/// Wei (as an integer) to ETH, without going through a lossy `as u64`.
pub fn wei_to_eth(wei: u128) -> f64 {
    wei as f64 / 1e18
}

/// Value `profit_raw` (smallest units of a token with `decimals`) in ETH and subtract the fees.
pub fn net_after_fees(
    profit_raw: U256,
    decimals: u8,
    price_weth: f64,
    fees: FeeInputs,
) -> NetEstimate {
    let mut issues = Vec::new();
    let gas_units = match fees.gas_estimate {
        Some(g) => g,
        None => {
            issues.push(ISSUE_GAS_ESTIMATE_FAILED.to_string());
            fees.fallback_gas_units
        }
    };
    match fees.l1_fee {
        L1Fee::Oracle(_) => {}
        L1Fee::LastMeasured(_) => issues.push(ISSUE_L1_FEE_LAST_MEASURED.to_string()),
        L1Fee::Configured(_) => issues.push(ISSUE_L1_FEE_CONFIGURED.to_string()),
    }
    let l1_fee_eth = wei_to_eth(fees.l1_fee.wei());
    let l2_gas_cost_eth = match fees.base_fee_wei {
        Some(base) => {
            let per_gas = base.saturating_add(fees.priority_fee_wei);
            Some(wei_to_eth(per_gas.saturating_mul(gas_units as u128)))
        }
        None => {
            issues.push(ISSUE_BASE_FEE_UNKNOWN.to_string());
            None
        }
    };
    let gas_cost_eth = l2_gas_cost_eth.map(|l2| l2 + l1_fee_eth);
    let profit_eth = if price_weth.is_finite() && price_weth > 0.0 {
        Some(to_f64(profit_raw, decimals) * price_weth)
    } else {
        issues.push(ISSUE_PRICE_UNKNOWN.to_string());
        None
    };
    let net_eth = match (profit_eth, gas_cost_eth) {
        (Some(p), Some(g)) => Some(p - g),
        _ => None,
    };
    NetEstimate {
        gas_units,
        l2_gas_cost_eth,
        l1_fee_eth,
        gas_cost_eth,
        profit_eth,
        net_eth,
        issues,
    }
}

/// Net expected profit *before* the priority fee, in wei: gross profit
/// minus L2 gas at the base fee alone and minus the L1 data fee. `None` if
/// the price is unknown. Negative when the trade does not pay for itself.
pub fn net_before_tip_wei(est: &NetEstimate, base_fee_wei: u128) -> Option<i128> {
    let profit_wei = est.profit_eth.filter(|p| p.is_finite())? * 1e18;
    let l2_base = (base_fee_wei as f64) * (est.gas_units as f64);
    let l1 = est.l1_fee_eth * 1e18;
    let net = profit_wei - l2_base - l1;
    if !net.is_finite() {
        return None;
    }
    // `as` saturates for out-of-range floats.
    Some(net as i128)
}

/// Priority fee (wei per gas) to bid for one trade:
/// `net_profit_wei x profit_share_bps / 10_000 / gas_units`, clamped to
/// `[floor_wei, ceiling_wei]`. With `profit_share_bps = 0`, no gas estimate,
/// or a net profit of zero or less, it is the floor (the flat tip). The
/// ceiling always wins over the floor.
pub fn dynamic_priority_fee_wei(
    net_before_tip_wei: i128,
    profit_share_bps: u32,
    gas_units: u64,
    floor_wei: u128,
    ceiling_wei: u128,
) -> u128 {
    let floor = floor_wei.min(ceiling_wei);
    if profit_share_bps == 0 || gas_units == 0 || net_before_tip_wei <= 0 {
        return floor;
    }
    let tip = (net_before_tip_wei as u128).saturating_mul(profit_share_bps.min(10_000) as u128)
        / 10_000
        / gas_units as u128;
    tip.clamp(floor, ceiling_wei)
}

/// Why the live path will not send a candidate that simulated fine.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveSkip {
    /// A fee input fell back to an old or configured value (see `issues`),
    /// or the price or base fee is unknown: never send on a guess.
    FeesNotMeasured(Vec<String>),
    /// Profit does not cover the buffered gas cost plus the minimum profit.
    BelowMinProfit { profit_eth: f64, required_eth: f64 },
}

/// What the live path puts in the executor's guard, in ETH.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveGuard {
    /// `gasCompensation`: L2 execution gas + L1 data fee, times
    /// `1 + gas_buffer_pct / 100`.
    pub gas_compensation_eth: f64,
    /// `minProfit`: required profit on top of the buffered gas cost.
    pub min_profit_eth: f64,
}

/// Gas cost with the safety buffer applied (`gas_buffer_pct` = 25 means +25%).
/// Negative or non-finite buffers count as 0.
pub fn buffered_gas_cost_eth(gas_cost_eth: f64, gas_buffer_pct: f64) -> f64 {
    let pct = if gas_buffer_pct.is_finite() {
        gas_buffer_pct.max(0.0)
    } else {
        0.0
    };
    gas_cost_eth * (1.0 + pct / 100.0)
}

/// Live send decision for a simulated candidate. Sends only when every fee
/// input was measured for this transaction and the gross profit covers
/// `gas x (1 + buffer) + min_profit`; returns the values for the on-chain
/// guard, which then enforces the same threshold.
pub fn live_guard(
    est: &NetEstimate,
    min_profit_eth: f64,
    gas_buffer_pct: f64,
) -> Result<LiveGuard, LiveSkip> {
    let (Some(profit_eth), Some(gas_cost_eth), true) =
        (est.profit_eth, est.gas_cost_eth, est.complete())
    else {
        let mut why = est.issues.clone();
        if why.is_empty() {
            why.push("net_unknown".into());
        }
        return Err(LiveSkip::FeesNotMeasured(why));
    };
    let gas_compensation_eth = buffered_gas_cost_eth(gas_cost_eth, gas_buffer_pct);
    let required_eth = gas_compensation_eth + min_profit_eth.max(0.0);
    // NaN anywhere fails this comparison, so it never sends.
    if profit_eth.partial_cmp(&required_eth).is_none() || profit_eth < required_eth {
        return Err(LiveSkip::BelowMinProfit {
            profit_eth,
            required_eth,
        });
    }
    Ok(LiveGuard {
        gas_compensation_eth,
        min_profit_eth: min_profit_eth.max(0.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fees(gas: Option<u64>, base: Option<u128>, l1: L1Fee) -> FeeInputs {
        FeeInputs {
            gas_estimate: gas,
            fallback_gas_units: 350_000,
            base_fee_wei: base,
            priority_fee_wei: 1_000_000, // 0.001 gwei
            l1_fee: l1,
        }
    }

    #[test]
    fn usdc_profit_is_scaled_by_six_decimals_and_priced_in_eth() {
        // 12.5 USDC profit at 1 USDC = 1/2500 WETH = 0.005 ETH gross.
        let profit = U256::from(12_500_000u64);
        let e = net_after_fees(
            profit,
            6,
            1.0 / 2500.0,
            fees(
                Some(200_000),
                Some(9_000_000),
                L1Fee::Oracle(3_000_000_000_000),
            ),
        );
        // L2: 200k gas * (0.009 + 0.001) gwei = 2e12 wei; L1: 3e12 wei.
        assert!((e.profit_eth.unwrap() - 0.005).abs() < 1e-15);
        assert!((e.l2_gas_cost_eth.unwrap() - 2e-6).abs() < 1e-18);
        assert!((e.gas_cost_eth.unwrap() - 5e-6).abs() < 1e-18);
        assert!((e.net_eth.unwrap() - (0.005 - 5e-6)).abs() < 1e-15);
        assert!(e.complete());
    }

    #[test]
    fn eighteen_decimal_weth_profit_is_not_rescaled() {
        let one_milli = U256::from(10u64).pow(U256::from(15u8)); // 0.001 WETH
        let e = net_after_fees(
            one_milli,
            18,
            1.0,
            fees(Some(100_000), Some(0), L1Fee::Oracle(0)),
        );
        // base fee 0 is a real (measured) value: only the priority fee is paid.
        // 100k gas x 0.001 gwei priority = 1e11 wei = 1e-7 ETH.
        assert!((e.net_eth.unwrap() - (0.001 - 1e-7)).abs() < 1e-15);
        assert!(e.complete());
    }

    #[test]
    fn a_small_gross_profit_is_negative_after_fees() {
        // 1e-6 WETH gross is less than 350k gas at 0.01 gwei (3.5e-6 ETH).
        let e = net_after_fees(
            U256::from(1_000_000_000_000u64),
            18,
            1.0,
            fees(Some(350_000), Some(9_000_000), L1Fee::Oracle(0)),
        );
        assert!(e.net_eth.unwrap() < 0.0);
    }

    #[test]
    fn fallbacks_are_listed_not_hidden() {
        let e = net_after_fees(
            U256::from(1u64),
            18,
            1.0,
            fees(None, Some(1), L1Fee::LastMeasured(5)),
        );
        assert_eq!(e.gas_units, 350_000);
        assert_eq!(
            e.issues,
            vec![ISSUE_GAS_ESTIMATE_FAILED, ISSUE_L1_FEE_LAST_MEASURED]
        );
        assert!(e.net_eth.is_some() && !e.complete());

        let e = net_after_fees(
            U256::from(1u64),
            18,
            1.0,
            fees(Some(1), Some(1), L1Fee::Configured(5)),
        );
        assert_eq!(e.issues, vec![ISSUE_L1_FEE_CONFIGURED]);
    }

    #[test]
    fn unknown_base_fee_or_price_gives_no_net_rather_than_zero_cost() {
        let e = net_after_fees(
            U256::from(10u64).pow(U256::from(18u8)),
            18,
            1.0,
            fees(Some(100_000), None, L1Fee::Oracle(1)),
        );
        assert_eq!(e.net_eth, None);
        assert_eq!(e.gas_cost_eth, None);
        assert_eq!(e.issues, vec![ISSUE_BASE_FEE_UNKNOWN]);
        assert!(!e.complete());

        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let e = net_after_fees(
                U256::from(1u64),
                6,
                bad,
                fees(Some(1), Some(1), L1Fee::Oracle(1)),
            );
            assert_eq!(e.net_eth, None, "price {bad}");
            assert_eq!(e.issues, vec![ISSUE_PRICE_UNKNOWN]);
        }
    }

    #[test]
    fn huge_values_saturate_instead_of_wrapping() {
        let e = net_after_fees(
            U256::ZERO,
            18,
            1.0,
            fees(Some(u64::MAX), Some(u128::MAX), L1Fee::Oracle(u128::MAX)),
        );
        assert!(e.net_eth.unwrap() < 0.0);
        assert!(e.gas_cost_eth.unwrap().is_finite());
    }

    #[test]
    fn wei_conversion_keeps_values_above_u64() {
        // 20 ETH in wei does not fit in u64; it must not be truncated.
        assert!((wei_to_eth(20_000_000_000_000_000_000) - 20.0).abs() < 1e-12);
    }

    fn measured(profit_eth: f64, gas_cost_eth: f64) -> NetEstimate {
        NetEstimate {
            gas_units: 200_000,
            l2_gas_cost_eth: Some(gas_cost_eth / 2.0),
            l1_fee_eth: gas_cost_eth / 2.0,
            gas_cost_eth: Some(gas_cost_eth),
            profit_eth: Some(profit_eth),
            net_eth: Some(profit_eth - gas_cost_eth),
            issues: vec![],
        }
    }

    #[test]
    fn gas_buffer_scales_the_gas_cost() {
        assert!((buffered_gas_cost_eth(0.001, 25.0) - 0.00125).abs() < 1e-15);
        assert_eq!(buffered_gas_cost_eth(0.001, 0.0), 0.001);
        assert_eq!(buffered_gas_cost_eth(0.001, -10.0), 0.001);
        assert_eq!(buffered_gas_cost_eth(0.001, f64::NAN), 0.001);
        assert!((buffered_gas_cost_eth(0.002, 100.0) - 0.004).abs() < 1e-15);
    }

    #[test]
    fn live_guard_requires_buffered_gas_plus_min_profit() {
        // gas 0.001 (L2 + L1), buffer 25% -> 0.00125; min profit 0.0001.
        let g = live_guard(&measured(0.00136, 0.001), 0.0001, 25.0).unwrap();
        assert!((g.gas_compensation_eth - 0.00125).abs() < 1e-15);
        assert_eq!(g.min_profit_eth, 0.0001);
        // Net 0.00025 would pass an unbuffered check (>= 0.0001) but not the
        // buffered one (needs 0.00135).
        let e = live_guard(&measured(0.00125, 0.001), 0.0001, 25.0).unwrap_err();
        assert!(matches!(e, LiveSkip::BelowMinProfit { .. }));
        // Exactly at the threshold sends.
        assert!(live_guard(&measured(0.00135, 0.001), 0.0001, 25.0).is_ok());
        // NaN profit never sends.
        assert!(live_guard(&measured(f64::NAN, 0.001), 0.0001, 25.0).is_err());
    }

    #[test]
    fn live_guard_refuses_fallback_fees() {
        let mut e = measured(1.0, 0.001);
        e.issues = vec![ISSUE_L1_FEE_LAST_MEASURED.into()];
        assert_eq!(
            live_guard(&e, 0.0001, 25.0),
            Err(LiveSkip::FeesNotMeasured(vec![
                ISSUE_L1_FEE_LAST_MEASURED.into()
            ]))
        );
        let mut e = measured(1.0, 0.001);
        e.gas_cost_eth = None;
        e.net_eth = None;
        assert!(matches!(
            live_guard(&e, 0.0001, 25.0),
            Err(LiveSkip::FeesNotMeasured(_))
        ));
    }

    // Tips are in wei per gas.
    const GWEI: u128 = 1_000_000_000;

    #[test]
    fn tip_zero_share_is_the_flat_tip() {
        assert_eq!(
            dynamic_priority_fee_wei(10i128.pow(18), 0, 200_000, 1_000_000, GWEI),
            1_000_000
        );
    }

    #[test]
    fn tip_scales_with_net_profit() {
        // 0.001 ETH net x 5% / 200k gas = 5e13 / 2e5 = 250_000_000 wei (0.25 gwei).
        let net = 10i128.pow(15);
        assert_eq!(
            dynamic_priority_fee_wei(net, 500, 200_000, 1_000_000, GWEI),
            250_000_000
        );
        // Twice the profit, twice the tip.
        assert_eq!(
            dynamic_priority_fee_wei(2 * net, 500, 200_000, 1_000_000, GWEI),
            500_000_000
        );
        // Twice the gas, half the tip per gas.
        assert_eq!(
            dynamic_priority_fee_wei(net, 500, 400_000, 1_000_000, GWEI),
            125_000_000
        );
    }

    #[test]
    fn tip_never_below_the_flat_floor() {
        // 1e10 wei net x 5% / 200k = 2_500 wei < floor 1_000_000.
        assert_eq!(
            dynamic_priority_fee_wei(10_000_000_000, 500, 200_000, 1_000_000, GWEI),
            1_000_000
        );
        // No gas estimate: floor.
        assert_eq!(
            dynamic_priority_fee_wei(10i128.pow(18), 500, 0, 1_000_000, GWEI),
            1_000_000
        );
    }

    #[test]
    fn tip_never_above_the_max_priority_fee_ceiling() {
        // 1 ETH net x 100% / 200k = 5e12 wei per gas (5000 gwei) -> 1 gwei cap.
        assert_eq!(
            dynamic_priority_fee_wei(10i128.pow(18), 10_000, 200_000, 1_000_000, GWEI),
            GWEI
        );
        // Huge values saturate instead of overflowing, still capped.
        assert_eq!(
            dynamic_priority_fee_wei(i128::MAX, 10_000, 1, 1, GWEI),
            GWEI
        );
        // bps above 100% is treated as 100%.
        assert_eq!(
            dynamic_priority_fee_wei(10i128.pow(15), 50_000, 200_000, 0, u128::MAX),
            5_000_000_000
        );
        // A floor above the ceiling: the ceiling wins.
        assert_eq!(
            dynamic_priority_fee_wei(0, 500, 200_000, 2 * GWEI, GWEI),
            GWEI
        );
    }

    #[test]
    fn tip_zero_or_negative_net_stays_at_floor_and_trade_is_skipped() {
        for net in [0i128, -1, -(10i128.pow(15))] {
            assert_eq!(
                dynamic_priority_fee_wei(net, 500, 200_000, 1_000_000, GWEI),
                1_000_000
            );
        }
        // A trade whose gross profit does not cover base-fee gas + L1 fee:
        // negative net before tip, flat tip, and the live guard skips it.
        let fees = FeeInputs {
            gas_estimate: Some(200_000),
            fallback_gas_units: 350_000,
            base_fee_wei: Some(5_000_000),
            priority_fee_wei: 1_000_000,
            l1_fee: L1Fee::Oracle(2_000_000_000_000),
        };
        // 0.000002 ETH gross; L2 at base fee = 1e12, L1 = 2e12 wei.
        let est = net_after_fees(U256::from(2_000_000_000_000u64), 18, 1.0, fees);
        let net = net_before_tip_wei(&est, 5_000_000).unwrap();
        assert_eq!(
            net,
            2_000_000_000_000 - 1_000_000_000_000 - 2_000_000_000_000
        );
        assert_eq!(
            dynamic_priority_fee_wei(net, 500, est.gas_units, 1_000_000, GWEI),
            1_000_000
        );
        assert!(matches!(
            live_guard(&est, 0.0, 25.0),
            Err(LiveSkip::BelowMinProfit { .. })
        ));
    }

    #[test]
    fn chosen_tip_flows_into_gas_cost_and_the_guard() {
        let fees = |prio| FeeInputs {
            gas_estimate: Some(200_000),
            fallback_gas_units: 350_000,
            base_fee_wei: Some(5_000_000),
            priority_fee_wei: prio,
            l1_fee: L1Fee::Oracle(2_000_000_000_000),
        };
        let gross = U256::from(10u64.pow(15)); // 0.001 ETH
        let flat = net_after_fees(gross, 18, 1.0, fees(1_000_000));
        let net = net_before_tip_wei(&flat, 5_000_000).unwrap();
        assert_eq!(net, 10i128.pow(15) - 1_000_000_000_000 - 2_000_000_000_000);
        let tip = dynamic_priority_fee_wei(net, 500, flat.gas_units, 1_000_000, GWEI);
        assert_eq!(tip, 249_250_000); // 5% of 0.000997 ETH over 200k gas
        let tipped = net_after_fees(gross, 18, 1.0, fees(tip));
        // L2 cost now includes the tip: 200k x (0.005 + 0.24925) gwei.
        let l2 = 200_000.0 * (5_000_000.0 + 249_250_000.0) / 1e18;
        assert!((tipped.l2_gas_cost_eth.unwrap() - l2).abs() < 1e-18);
        let g_flat = live_guard(&flat, 0.0001, 25.0).unwrap();
        let g_tip = live_guard(&tipped, 0.0001, 25.0).unwrap();
        assert!(g_tip.gas_compensation_eth > g_flat.gas_compensation_eth);
        // The tip is a share of net, so the trade still clears the guard.
        assert!((g_tip.gas_compensation_eth - (l2 + 2e-6) * 1.25).abs() < 1e-15);
    }
}
