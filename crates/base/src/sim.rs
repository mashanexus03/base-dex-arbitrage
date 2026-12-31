//! eth_call simulation of the ArbExecutor.
//!
//! Shadow mode needs no deployment: the executor's runtime code is produced
//! by eth_call-ing its constructor, then injected at a fixed address with a
//! state override, so every candidate runs through the real contract against
//! real pools and the real Balancer vault.

use crate::bindings::{IArbExecutor, IGasPriceOracle};
use alloy::consensus::{SignableTransaction, TxEip1559};
use alloy::eips::BlockId;
use alloy::network::TransactionBuilder;
use alloy::primitives::TxKind;
use alloy::primitives::{address, Address, Bytes, U256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::state::{StateOverride, StateOverridesBuilder};
use alloy::rpc::types::TransactionRequest;
use alloy::sol_types::{SolCall, SolValue};
use anyhow::{bail, Context, Result};
use std::path::Path;

pub const BALANCER_VAULT: Address = address!("0xBA12222222228d8Ba445958a75a0704d566BF2C8");
/// Where the simulated executor lives in shadow mode (no code there on mainnet).
pub const SIM_EXECUTOR: Address = address!("0x00000000000000000000000000000000a4b17e0c");
/// Owner of the simulated executor.
pub const SIM_OWNER: Address = address!("0x000000000000000000000000000000000000a11c");
/// Base's GasPriceOracle predeploy (L1 data fee).
pub const GAS_PRICE_ORACLE: Address = address!("0x420000000000000000000000000000000000000F");
pub const BASE_CHAIN_ID: u64 = 8453;

#[derive(Debug, Clone, Default)]
pub struct SimOutcome {
    pub ok: bool,
    pub profit: U256,
    pub gas_used: Option<u64>,
    pub error: Option<String>,
    /// The contract ran and gave an answer (success or revert). False for a
    /// network error, timeout or rate limit: nothing is known then.
    pub answered: bool,
}

/// Unsigned EIP-1559 encoding of an executor transaction, as the GasPriceOracle expects.
pub fn unsigned_tx_bytes(
    to: Address,
    calldata: Bytes,
    gas_limit: u64,
    max_fee_wei: u128,
    priority_wei: u128,
) -> Vec<u8> {
    TxEip1559 {
        chain_id: BASE_CHAIN_ID,
        nonce: 0,
        gas_limit,
        max_fee_per_gas: max_fee_wei,
        max_priority_fee_per_gas: priority_wei,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata,
    }
    .encoded_for_signing()
}

pub struct Simulator {
    provider: DynProvider,
    executor: Address,
    from: Address,
    overrides: Option<StateOverride>,
}

/// Creation bytecode from a Foundry artifact (`bytecode.object`).
pub fn load_initcode(artifact: &Path) -> Result<Vec<u8>> {
    let text = std::fs::read_to_string(artifact).with_context(|| {
        format!(
            "reading {} (run `forge build` in contracts/)",
            artifact.display()
        )
    })?;
    let json: serde_json::Value = serde_json::from_str(&text)?;
    let hex_code = json["bytecode"]["object"]
        .as_str()
        .context("artifact has no bytecode.object")?;
    let code = alloy::primitives::hex::decode(hex_code.trim_start_matches("0x"))?;
    if code.is_empty() {
        bail!("artifact bytecode is empty");
    }
    Ok(code)
}

impl Simulator {
    /// Shadow mode: inject the executor with a state override.
    pub async fn shadow(provider: DynProvider, artifact: &Path) -> Result<Self> {
        let mut init = load_initcode(artifact)?;
        init.extend((SIM_OWNER, BALANCER_VAULT).abi_encode_params());
        let tx = TransactionRequest::default()
            .with_from(SIM_OWNER)
            .with_deploy_code(init);
        let runtime = provider
            .call(tx)
            .await
            .context("eth_call of the executor constructor")?;
        if runtime.is_empty() {
            bail!("executor constructor returned no code");
        }
        let overrides = StateOverridesBuilder::default()
            .with_code(SIM_EXECUTOR, runtime)
            .build();
        Ok(Simulator {
            provider,
            executor: SIM_EXECUTOR,
            from: SIM_OWNER,
            overrides: Some(overrides),
        })
    }

    /// Live mode: simulate against the deployed executor as its owner.
    pub fn live(provider: DynProvider, executor: Address, owner: Address) -> Self {
        Simulator {
            provider,
            executor,
            from: owner,
            overrides: None,
        }
    }

    pub fn executor(&self) -> Address {
        self.executor
    }

    /// Sender of the simulated call (the executor's owner).
    pub fn from(&self) -> Address {
        self.from
    }

    /// Shadow mode: the executor's code, which exists only as an override.
    pub fn executor_code(&self) -> Option<Bytes> {
        self.overrides.as_ref()?.get(&self.executor)?.code.clone()
    }

    pub fn calldata(
        token: Address,
        amount: U256,
        hops: Vec<IArbExecutor::Hop>,
        min_profit: U256,
        gas_compensation: U256,
    ) -> Bytes {
        IArbExecutor::executeCall {
            token,
            amount,
            hops,
            minProfit: min_profit,
            gasCompensation: gas_compensation,
        }
        .abi_encode()
        .into()
    }

    fn tx(&self, calldata: Bytes) -> TransactionRequest {
        TransactionRequest::default()
            .with_from(self.from)
            .with_to(self.executor)
            .with_input(calldata)
    }

    /// L1 data fee (wei) Base would charge to send `calldata` to the executor,
    /// from the GasPriceOracle predeploy at `block`.
    pub async fn l1_fee(
        &self,
        calldata: Bytes,
        block: u64,
        gas_limit: u64,
        max_fee_wei: u128,
        priority_wei: u128,
    ) -> Option<u128> {
        let raw = unsigned_tx_bytes(
            self.executor,
            calldata,
            gas_limit,
            max_fee_wei,
            priority_wei,
        );
        let fee = IGasPriceOracle::new(GAS_PRICE_ORACLE, &self.provider)
            .getL1Fee(raw.into())
            .block(BlockId::number(block))
            .call()
            .await;
        match fee {
            Ok(f) => Some(f.saturating_to::<u128>()),
            Err(e) => {
                tracing::debug!(error = %e, "GasPriceOracle.getL1Fee failed");
                None
            }
        }
    }

    /// Run `calldata` against the state at `block`.
    pub async fn simulate(&self, calldata: Bytes, block: u64) -> SimOutcome {
        let at = BlockId::number(block);
        let call = self
            .provider
            .call(self.tx(calldata.clone()))
            .block(at)
            .overrides_opt(self.overrides.clone());
        match call.await {
            Ok(ret) => {
                let profit =
                    IArbExecutor::executeCall::abi_decode_returns(&ret).unwrap_or_default();
                let gas = self
                    .provider
                    .estimate_gas(self.tx(calldata))
                    .block(at)
                    .overrides_opt(self.overrides.clone())
                    .await
                    .ok();
                SimOutcome {
                    ok: true,
                    profit,
                    gas_used: gas,
                    error: None,
                    answered: true,
                }
            }
            Err(e) => {
                let answered = e.as_error_resp().is_some_and(|r| {
                    r.code == 3
                        || r.as_revert_data().is_some()
                        || r.message.to_ascii_lowercase().contains("revert")
                });
                let mut msg = e.to_string();
                msg.truncate(240);
                SimOutcome {
                    ok: false,
                    profit: U256::ZERO,
                    gas_used: None,
                    error: Some(msg),
                    answered,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_tx_is_typed_1559_and_carries_calldata() {
        let data = Bytes::from(vec![0xab; 300]);
        let raw = unsigned_tx_bytes(SIM_EXECUTOR, data, 400_000, 2_000_000_000, 1_000_000);
        assert_eq!(raw[0], 0x02, "EIP-1559 type byte");
        assert!(raw.len() > 300 && raw.len() < 400);
        assert!(raw.windows(300).any(|w| w.iter().all(|b| *b == 0xab)));
    }
}
