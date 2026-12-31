//! Chain-agnostic core of the arbitrage engine.
//!
//! - [`amm`], [`stable`], [`v3`]: exact on-chain swap math
//! - [`cycle`]: 2/3-hop cycle enumeration and golden-section sizing
//! - [`pricing`], [`filter`]: valuation and pool selection
//! - [`profit`]: profit net of L2 gas and the L1 data fee, with fallbacks made explicit
//! - [`guard`]: circuit breakers for live trading
//! - [`journal`], [`record`]: non-blocking structured logging
//! - [`health`]: run heartbeats that make lost or missing data visible
//! - [`ChainWorker`]: what each chain integration (Base now, Sui later) implements

pub mod amm;
pub mod cycle;
pub mod filter;
pub mod guard;
pub mod health;
pub mod journal;
pub mod pricing;
pub mod profit;
pub mod record;
pub mod stable;
pub mod v3;

use std::future::Future;
use tokio::sync::watch;

/// Whether a worker may send transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Simulate with eth_call and log only (default).
    Shadow,
    /// Send real transactions, behind the circuit breakers.
    Live,
}

/// One chain integration. The runner starts each enabled worker and signals
/// shutdown through the watch channel.
pub trait ChainWorker: Send {
    fn name(&self) -> &'static str;
    fn run(
        self,
        shutdown: watch::Receiver<bool>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}
