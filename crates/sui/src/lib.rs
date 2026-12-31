//! Placeholder for the Sui worker.
//!
//! The plan for Sui: build a Programmable Transaction Block per opportunity
//! that (1) takes a hot-potato flash loan (DeepBook V3 / Scallop / Navi),
//! (2) swaps through Cetus / Turbos / Aftermath, (3) repays and destroys the
//! receipt, (4) transfers the profit. Pool state would be mirrored from
//! checkpoint events the same way the Base worker mirrors logs, and the
//! chain-agnostic engine in `arb-core` (math, cycles, sizing, guardrails,
//! journal) is reused as is.

use arb_core::ChainWorker;
use tokio::sync::watch;

#[derive(Debug, Default)]
pub struct SuiWorker;

impl ChainWorker for SuiWorker {
    fn name(&self) -> &'static str {
        "sui"
    }

    async fn run(self, _shutdown: watch::Receiver<bool>) -> anyhow::Result<()> {
        anyhow::bail!("the Sui worker is not implemented yet (Base is the primary chain)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_reports_not_implemented() {
        let (_tx, rx) = watch::channel(false);
        let err = SuiWorker.run(rx).await.unwrap_err();
        assert!(err.to_string().contains("not implemented"));
    }
}
