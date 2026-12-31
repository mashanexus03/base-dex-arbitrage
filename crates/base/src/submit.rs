//! Live transaction submission, always behind the circuit breakers.
//!
//! Order of one send ([`Submitter::send`]):
//!
//! 1. Refuse at once if the breaker is paused.
//! 2. Build the exact transaction to broadcast (calldata, gas limit, fees).
//! 3. **Final gate:** `eth_call` that same transaction at the `latest`
//!    block. A revert, an RPC error or no answer within
//!    `FINAL_SIM_TIMEOUT_MS` aborts the send: nothing is broadcast, nothing is
//!    reserved, and the revert streak is not touched (no gas was paid).
//! 4. Reserve the worst-case cost (L2 max fee x gas limit + 2 x L1 data fee)
//!    against the daily budget, saved to disk before anything is signed.
//! 5. Sign and broadcast. A broadcast the node rejects counts as a revert.
//! 6. Poll for the receipt for up to `RECEIPT_TIMEOUT_S`. A receipt that never
//!    arrives counts as a revert at its full reservation; a mined one records
//!    what it really paid: `gasUsed x effectiveGasPrice + l1Fee`.
//!
//! A **pinned send** ([`Submitter::send_pinned`], `PINNED_SEND=true`) skips
//! step 3. Instead the transaction is signed here and handed to Base with
//! `base_sendRawTransactionValidity`: one storage predicate per route pool,
//! pinning the price word our math used, plus a `block_number` bound.
//! Base includes it only while every pin holds, checked at its own place in
//! the block; otherwise it expires unincluded and costs nothing, and its
//! reservation is released without touching the revert streak. The
//! executor's on-chain profit guard still applies to anything included.
//!
//! Steps 2-6 run in their own task holding a process-wide send lock, so
//! aborting the caller (shutdown, WebSocket reconnect) can neither cut a send
//! off between broadcast and recording, nor let a new session send while an
//! old transaction is still waiting for its receipt.

use crate::bindings::IArbExecutor;
use crate::config::{LiveSafety, Transport};
use crate::integrity::Clearance;
use crate::sim::BASE_CHAIN_ID;
use crate::verify::{check_chain, IdentityError};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::network::{EthereumWallet, NetworkTransactionBuilder, TransactionBuilder};
use alloy::primitives::{Address, Bytes, B256};
use alloy::providers::{DynProvider, IpcConnect, Provider, ProviderBuilder, WsConnect};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use anyhow::{bail, Context, Result};
use arb_core::guard::{utc_day, Permit, PersistentBreaker, Refusal, L1_FEE_RESERVE_FACTOR};
use std::future::IntoFuture;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The live circuit breaker, opened once per process from its state file and
/// shared by every reconnect of the worker, so neither a restart nor a
/// WebSocket reconnect resets it.
pub type SharedBreaker = Arc<Mutex<PersistentBreaker>>;

/// One live send at a time, process-wide (shared across reconnects).
pub type SendLock = Arc<tokio::sync::Mutex<()>>;

/// How often to ask for the receipt (Base makes a block every 200 ms).
const RECEIPT_POLL: Duration = Duration::from_millis(250);
/// Pinned sends: poll faster, to free the send slot soon after expiry.
const PINNED_POLL: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub struct Submitter {
    provider: DynProvider,
    executor: Address,
    from: Address,
    breaker: SharedBreaker,
    lock: SendLock,
    safety: LiveSafety,
    /// Pinned sends: signs locally (nonce tracked here, not by the node).
    wallet: EthereumWallet,
    chain_id: u64,
    /// Next nonce to use; `None` = read it from the chain before the next send.
    nonce: Arc<Mutex<Option<u64>>>,
    /// Pinned sends: the endpoint that accepts `base_sendRawTransactionValidity`.
    sequencer: Option<DynProvider>,
}

/// Everything about one transaction to send.
#[derive(Debug, Clone)]
pub struct SendRequest {
    pub calldata: Bytes,
    pub gas_limit: u64,
    pub base_fee_wei: u128,
    pub wanted_priority_wei: u128,
    /// `GasPriceOracle.getL1Fee` estimate for this transaction.
    pub l1_fee_wei: u128,
}

#[derive(Debug)]
pub enum SendOutcome {
    /// Not sent: another transaction is still in flight.
    Busy,
    /// Not sent: a circuit breaker refused.
    Refused(Refusal),
    /// Not sent: the final `eth_call` of the exact transaction at `latest`
    /// reverted, failed or timed out.
    Aborted(String),
    /// Not sent: the market data behind it was doubted before the broadcast.
    Voided(String),
    /// Broadcast, but no receipt within the timeout: counted as a revert at
    /// its worst-case cost.
    ReceiptMissing { hash: B256 },
    /// Mined (`success` false = reverted on chain).
    Mined {
        hash: B256,
        success: bool,
        /// L2 execution gas + L1 data fee actually paid.
        gas_cost_wei: u128,
    },
    /// Pinned send that expired unincluded (its pins stopped holding, or it
    /// was outbid): nothing paid, reservation released.
    NotIncluded { hash: B256 },
}

/// What the live path needs from a receipt. Read as raw JSON because the
/// Base (OP Stack) `l1Fee` field is not part of the Ethereum receipt type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptFees {
    pub success: bool,
    pub gas_used: u128,
    pub effective_gas_price: u128,
    /// `None` if the node did not report it.
    pub l1_fee: Option<u128>,
}

impl ReceiptFees {
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let q = |k: &str| v.get(k).and_then(parse_quantity);
        Some(ReceiptFees {
            success: q("status")? == 1,
            gas_used: q("gasUsed")?,
            effective_gas_price: q("effectiveGasPrice")?,
            l1_fee: q("l1Fee"),
        })
    }

    /// Total cost: L2 execution plus the L1 data fee (if the node did not
    /// report `l1Fee`, the reserved L1 estimate is used instead).
    pub fn total_cost_wei(&self, l1_fallback_wei: u128) -> u128 {
        self.gas_used
            .saturating_mul(self.effective_gas_price)
            .saturating_add(self.l1_fee.unwrap_or(l1_fallback_wei))
    }
}

fn parse_quantity(v: &serde_json::Value) -> Option<u128> {
    match v {
        serde_json::Value::String(s) => match s.strip_prefix("0x") {
            Some(h) => u128::from_str_radix(h, 16).ok(),
            None => s.parse().ok(),
        },
        serde_json::Value::Number(n) => n.as_u64().map(u128::from),
        _ => None,
    }
}

/// Run the pre-send simulation with a hard deadline. `Ok` only if it
/// answered in time without an error; anything else is the reason to abort.
pub async fn final_gate<F, T, E>(call: F, timeout: Duration) -> std::result::Result<(), String>
where
    F: IntoFuture<Output = std::result::Result<T, E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, call).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            let mut msg = format!("final eth_call failed: {e}");
            msg.truncate(240);
            Err(msg)
        }
        Err(_) => Err(format!(
            "final eth_call timed out after {} ms",
            timeout.as_millis()
        )),
    }
}

/// Poll `eth_getTransactionReceipt` until it answers or `timeout` passes.
/// RPC errors are retried until the deadline. `None` = no receipt in time.
pub async fn wait_receipt(
    provider: &DynProvider,
    hash: B256,
    timeout: Duration,
) -> Option<ReceiptFees> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        let got = tokio::time::timeout(
            left,
            provider
                .root()
                .raw_request::<_, serde_json::Value>("eth_getTransactionReceipt".into(), (hash,)),
        )
        .await;
        match got {
            Ok(Ok(v)) if !v.is_null() => match ReceiptFees::from_json(&v) {
                Some(r) => return Some(r),
                None => {
                    tracing::warn!(%hash, "receipt is missing status/gasUsed/effectiveGasPrice")
                }
            },
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::debug!(%hash, error = %e, "receipt poll failed; retrying"),
            Err(_) => return None,
        }
        tokio::time::sleep(
            RECEIPT_POLL.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
        )
        .await;
    }
}

/// Record a broadcast transaction's outcome in the breaker. A missing
/// receipt counts as a revert that spent its whole reservation. Returns the
/// cost recorded.
pub fn settle(
    breaker: &SharedBreaker,
    permit: Permit,
    receipt: Option<&ReceiptFees>,
    l1_fee_estimate_wei: u128,
) -> u128 {
    let (success, cost) = match receipt {
        Some(r) => (
            r.success,
            r.total_cost_wei(l1_fee_estimate_wei.saturating_mul(L1_FEE_RESERVE_FACTOR)),
        ),
        None => (false, permit.reserved_wei),
    };
    if let Err(save) = breaker.lock().expect("breaker lock").record(
        utc_day(chrono::Utc::now()),
        permit,
        success,
        cost,
    ) {
        tracing::error!(error = %format!("{save:#}"), "circuit breaker state not saved");
    }
    cost
}

impl Submitter {
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        transport: &Transport,
        private_key: &str,
        executor: Address,
        breaker: SharedBreaker,
        lock: SendLock,
        safety: LiveSafety,
        sequencer_url: &str,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = private_key
            .trim()
            .parse()
            .context("PRIVATE_KEY is not a valid hex private key")?;
        let from = signer.address();
        let wallet = EthereumWallet::from(signer);
        let local_wallet = wallet.clone();
        let provider = match transport {
            Transport::Ws(url) => ProviderBuilder::new()
                .wallet(wallet)
                .connect_ws(WsConnect::new(url.clone()))
                .await?
                .erased(),
            Transport::Ipc(p) => ProviderBuilder::new()
                .wallet(wallet)
                .connect_ipc(IpcConnect::new(p.clone()))
                .await?
                .erased(),
        };
        let owner = IArbExecutor::new(executor, &provider)
            .owner()
            .call()
            .await
            .context("reading executor owner")?;
        if owner != from {
            bail!(
                "PRIVATE_KEY belongs to {from}, but the executor at {executor} is owned by {owner}"
            );
        }
        let chain_id = provider.get_chain_id().await.context("reading chain id")?;
        if chain_id != BASE_CHAIN_ID {
            return Err(IdentityError(format!(
                "the sending connection is on chain {chain_id}, not Base mainnet ({BASE_CHAIN_ID})"
            ))
            .into());
        }
        let sequencer = if safety.pinned_send {
            let url = sequencer_url
                .parse()
                .context("SEQUENCER_URL is not a valid URL")?;
            let sequencer = ProviderBuilder::new().connect_http(url).erased();
            check_chain(&sequencer, "SEQUENCER_URL").await?;
            Some(sequencer)
        } else {
            None
        };
        Ok(Submitter {
            provider,
            executor,
            from,
            breaker,
            lock,
            safety,
            wallet: local_wallet,
            chain_id,
            nonce: Arc::new(Mutex::new(None)),
            sequencer,
        })
    }

    pub fn pinned_enabled(&self) -> bool {
        self.sequencer.is_some()
    }

    /// Send one executor transaction pinned to `pins`, valid until
    /// `head + PIN_VALID_BLOCKS`, and wait until it is mined or has expired.
    pub async fn send_pinned(
        &self,
        req: SendRequest,
        pins: Vec<crate::pins::PoolPin>,
        head: u64,
        clearance: Clearance,
    ) -> Result<SendOutcome> {
        let Ok(guard) = self.lock.clone().try_lock_owned() else {
            return Ok(SendOutcome::Busy);
        };
        let me = self.clone();
        tokio::spawn(async move {
            let _held = guard;
            me.send_pinned_inner(req, pins, head, clearance).await
        })
        .await
        .context("pinned send task")?
    }

    fn release(&self, permit: Permit) {
        if let Err(save) = self.breaker.lock().expect("breaker lock").release(permit) {
            tracing::error!(error = %format!("{save:#}"), "circuit breaker state not saved");
        }
    }

    /// The next nonce, from the chain (at `tag`) if we don't know it.
    async fn next_nonce(&self, tag: BlockId) -> Result<u64> {
        if let Some(n) = *self.nonce.lock().expect("nonce lock") {
            return Ok(n);
        }
        let n = self
            .provider
            .get_transaction_count(self.from)
            .block_id(tag)
            .await
            .context("reading nonce")?;
        *self.nonce.lock().expect("nonce lock") = Some(n);
        Ok(n)
    }

    fn set_nonce(&self, n: Option<u64>) {
        *self.nonce.lock().expect("nonce lock") = n;
    }

    async fn send_pinned_inner(
        &self,
        req: SendRequest,
        pins: Vec<crate::pins::PoolPin>,
        head: u64,
        clearance: Clearance,
    ) -> Result<SendOutcome> {
        let Some(seq) = self.sequencer.clone() else {
            bail!("pinned send without a sequencer endpoint (PINNED_SEND is off)");
        };
        if pins.is_empty() {
            return Ok(SendOutcome::Aborted("no state pins".into()));
        }
        let priority = {
            let b = self.breaker.lock().expect("breaker lock");
            if b.is_paused() {
                return Ok(SendOutcome::Refused(Refusal::TooManyReverts {
                    consecutive: b.consecutive_reverts(),
                }));
            }
            req.wanted_priority_wei.min(b.config().max_priority_fee_wei)
        };
        let permit = match self.breaker.lock().expect("breaker lock").permit(
            utc_day(chrono::Utc::now()),
            req.gas_limit,
            req.base_fee_wei,
            req.wanted_priority_wei,
            req.l1_fee_wei,
        ) {
            Ok(p) => p,
            Err(r) => return Ok(SendOutcome::Refused(r)),
        };
        let nonce = match self.next_nonce(BlockId::latest()).await {
            Ok(n) => n,
            Err(e) => {
                self.release(permit);
                return Err(e);
            }
        };
        if let Err(why) = clearance.check() {
            self.release(permit);
            return Ok(SendOutcome::Voided(why));
        }
        let (hash, raw) = match self.sign(self.tx(&req, priority), nonce).await {
            Ok(signed) => signed,
            Err(e) => {
                self.release(permit);
                return Err(e);
            }
        };
        let last_block = head + self.safety.pin_valid_blocks;
        let options = crate::pins::validity_options(&pins, last_block);
        let broadcast = seq.root().raw_request::<_, serde_json::Value>(
            "base_sendRawTransactionValidity".into(),
            (raw, options),
        );
        let sent = match clearance.start(broadcast).await {
            Ok(sent) => sent,
            Err(why) => {
                self.release(permit);
                return Ok(SendOutcome::Voided(why));
            }
        };
        if let Err(e) = sent {
            // Refused by the sequencer: nothing can be included, nothing paid.
            self.release(permit);
            let mut msg = format!("sequencer refused the pinned transaction: {e}");
            msg.truncate(240);
            return Ok(SendOutcome::Aborted(msg));
        }

        match self.wait_pinned(hash, last_block).await {
            Some(r) => {
                self.set_nonce(Some(nonce + 1));
                let cost = settle(&self.breaker, permit, Some(&r), req.l1_fee_wei);
                Ok(SendOutcome::Mined {
                    hash,
                    success: r.success,
                    gas_cost_wei: cost,
                })
            }
            None => {
                // Expired? The nonce says for certain whether it was used.
                match self.provider.get_transaction_count(self.from).await {
                    Ok(n) if n <= nonce => {
                        self.release(permit);
                        Ok(SendOutcome::NotIncluded { hash })
                    }
                    other => {
                        // Included (or unknown): wait for its receipt as usual.
                        self.set_nonce(None);
                        if let Err(e) = other {
                            tracing::warn!(%hash, error = %format!("{e:#}"), "pinned send: nonce check failed");
                        }
                        let receipt =
                            wait_receipt(&self.provider, hash, self.safety.receipt_timeout).await;
                        let cost = settle(&self.breaker, permit, receipt.as_ref(), req.l1_fee_wei);
                        Ok(match receipt {
                            Some(r) => SendOutcome::Mined {
                                hash,
                                success: r.success,
                                gas_cost_wei: cost,
                            },
                            None => SendOutcome::ReceiptMissing { hash },
                        })
                    }
                }
            }
        }
    }

    /// Poll for the receipt until the chain is past `last_block` (the pins'
    /// expiry) plus one block, or a hard time limit. `None` = not seen.
    async fn wait_pinned(&self, hash: B256, last_block: u64) -> Option<ReceiptFees> {
        let blocks_left = last_block.saturating_sub(self.head_or(last_block).await) + 3;
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(200 * blocks_left)
            + Duration::from_secs(5);
        loop {
            if let Ok(Ok(v)) = tokio::time::timeout(
                Duration::from_secs(2),
                self.provider.root().raw_request::<_, serde_json::Value>(
                    "eth_getTransactionReceipt".into(),
                    (hash,),
                ),
            )
            .await
            {
                if let Some(r) = (!v.is_null()).then(|| ReceiptFees::from_json(&v)).flatten() {
                    return Some(r);
                }
            }
            if self.head_or(0).await > last_block + 1 || tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(PINNED_POLL).await;
        }
    }

    async fn head_or(&self, fallback: u64) -> u64 {
        self.provider.get_block_number().await.unwrap_or(fallback)
    }

    pub fn from(&self) -> Address {
        self.from
    }

    pub fn executor(&self) -> Address {
        self.executor
    }

    pub fn provider(&self) -> DynProvider {
        self.provider.clone()
    }

    pub fn is_paused(&self) -> bool {
        self.breaker.lock().expect("breaker lock").is_paused()
    }

    /// Sign with the next nonce. Returns the hash and the raw transaction.
    async fn sign(&self, tx: TransactionRequest, nonce: u64) -> Result<(B256, Bytes)> {
        let envelope = tx
            .with_nonce(nonce)
            .with_chain_id(self.chain_id)
            .build(&self.wallet)
            .await
            .context("signing the transaction")?;
        Ok((*envelope.tx_hash(), envelope.encoded_2718().into()))
    }

    /// Send one executor transaction and wait for it to be mined.
    pub async fn send(&self, req: SendRequest, clearance: Clearance) -> Result<SendOutcome> {
        let Ok(guard) = self.lock.clone().try_lock_owned() else {
            return Ok(SendOutcome::Busy);
        };
        let me = self.clone();
        // Its own task: cancelling the caller cannot interrupt it.
        tokio::spawn(async move {
            let _held = guard;
            me.send_inner(req, clearance).await
        })
        .await
        .context("send task")?
    }

    /// The transaction exactly as it will be signed (`sign` adds nonce and chain id).
    fn tx(&self, req: &SendRequest, priority_wei: u128) -> TransactionRequest {
        TransactionRequest::default()
            .with_from(self.from)
            .with_to(self.executor)
            .with_input(req.calldata.clone())
            .with_gas_limit(req.gas_limit)
            .with_max_priority_fee_per_gas(priority_wei)
            .with_max_fee_per_gas(
                req.base_fee_wei
                    .saturating_mul(2)
                    .saturating_add(priority_wei),
            )
    }

    async fn send_inner(&self, req: SendRequest, clearance: Clearance) -> Result<SendOutcome> {
        let priority = {
            let b = self.breaker.lock().expect("breaker lock");
            if b.is_paused() {
                return Ok(SendOutcome::Refused(Refusal::TooManyReverts {
                    consecutive: b.consecutive_reverts(),
                }));
            }
            req.wanted_priority_wei.min(b.config().max_priority_fee_wei)
        };
        let tx = self.tx(&req, priority);

        // Final gate: the exact transaction, at the latest block, with a deadline.
        let call = self
            .provider
            .root()
            .call(tx.clone())
            .block(BlockId::latest());
        if let Err(why) = final_gate(call, self.safety.final_sim_timeout).await {
            return Ok(SendOutcome::Aborted(why));
        }
        // Everything that waits for the network comes before the last look at
        // the market data, so nothing can change between that and the send.
        let nonce = self.next_nonce(BlockId::pending()).await?;
        if let Err(why) = clearance.check() {
            return Ok(SendOutcome::Voided(why));
        }
        let (hash, raw) = self.sign(tx, nonce).await?;

        let permit = match self.breaker.lock().expect("breaker lock").permit(
            utc_day(chrono::Utc::now()),
            req.gas_limit,
            req.base_fee_wei,
            req.wanted_priority_wei,
            req.l1_fee_wei,
        ) {
            Ok(p) => p,
            Err(r) => return Ok(SendOutcome::Refused(r)),
        };
        debug_assert_eq!(permit.priority_fee_wei, priority);

        let broadcast = self
            .provider
            .root()
            .raw_request::<_, B256>("eth_sendRawTransaction".into(), (raw,));
        let sent = match clearance.start(broadcast).await {
            Ok(sent) => sent,
            Err(why) => {
                self.release(permit);
                return Ok(SendOutcome::Voided(why));
            }
        };
        match sent {
            Ok(_) => self.set_nonce(Some(nonce + 1)),
            Err(e) => {
                self.set_nonce(None);
                if let Err(save) = self.breaker.lock().expect("breaker lock").record(
                    utc_day(chrono::Utc::now()),
                    permit,
                    false,
                    0,
                ) {
                    tracing::error!(error = %format!("{save:#}"), "circuit breaker state not saved");
                }
                return Err(e).context("sending transaction");
            }
        }
        let receipt = wait_receipt(&self.provider, hash, self.safety.receipt_timeout).await;
        let cost = settle(&self.breaker, permit, receipt.as_ref(), req.l1_fee_wei);
        Ok(match receipt {
            Some(r) => SendOutcome::Mined {
                hash,
                success: r.success,
                gas_cost_wei: cost,
            },
            None => {
                tracing::error!(%hash, timeout_s = self.safety.receipt_timeout.as_secs(), "no receipt in time; counted as a revert at its worst-case cost");
                // It may never land; don't build on its nonce.
                self.set_nonce(None);
                SendOutcome::ReceiptMissing { hash }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity::StateGate;
    use alloy::primitives::{address, b256};
    use alloy::rpc::client::RpcClient;
    use alloy::rpc::json_rpc::{RequestPacket, ResponsePacket};
    use alloy::transports::mock::Asserter;
    use alloy::transports::{TransportError, TransportFut};
    use arb_core::guard::{BreakerConfig, BreakerState};
    use std::path::PathBuf;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "submit-{name}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
        fn state(&self) -> PathBuf {
            self.0.join("breaker.json")
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cfg() -> BreakerConfig {
        BreakerConfig {
            max_consecutive_reverts: 3,
            max_priority_fee_wei: 1_000_000_000,
            daily_gas_budget_wei: 10u128.pow(17),
        }
    }

    fn breaker(t: &Tmp) -> SharedBreaker {
        let today = utc_day(chrono::Utc::now());
        PersistentBreaker::init(&t.state(), today).unwrap();
        Arc::new(Mutex::new(
            PersistentBreaker::open(&t.state(), cfg(), today).unwrap(),
        ))
    }

    fn mocked(asserter: &Asserter, breaker: SharedBreaker, safety: LiveSafety) -> Submitter {
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        over(provider.erased(), breaker, safety)
    }

    fn over(provider: DynProvider, breaker: SharedBreaker, safety: LiveSafety) -> Submitter {
        let signer = PrivateKeySigner::random();
        Submitter {
            provider,
            executor: address!("0x00000000000000000000000000000000000e0e0e"),
            from: signer.address(),
            breaker,
            lock: Arc::new(tokio::sync::Mutex::new(())),
            safety,
            wallet: EthereumWallet::from(signer),
            chain_id: 8453,
            nonce: Arc::new(Mutex::new(None)),
            sequencer: None,
        }
    }

    /// A submitter whose node and sequencer share one mock (answers in call order).
    fn pinned(asserter: &Asserter, breaker: SharedBreaker) -> Submitter {
        let mut s = mocked(
            asserter,
            breaker,
            LiveSafety {
                pinned_send: true,
                ..Default::default()
            },
        );
        s.sequencer = Some(s.provider.clone());
        s
    }

    fn a_pin() -> Vec<crate::pins::PoolPin> {
        vec![crate::pins::PoolPin {
            pool: address!("0x9c087Eb773291e50CF6c6a90ef0F4500e349B903"),
            pin: crate::pins::Pin {
                slot: alloy::primitives::U256::ZERO,
                mask: alloy::primitives::U256::MAX,
            },
            value: alloy::primitives::U256::from(1u64),
        }]
    }

    #[tokio::test]
    async fn pinned_send_that_expires_pays_nothing_and_keeps_its_nonce() {
        let t = Tmp::new("pinned-expired");
        let asserter = Asserter::new();
        asserter.push_success(&"0x7"); // nonce
        asserter.push_success(&HASH); // sequencer accepted
        asserter.push_success(&"0x64"); // head 100
        asserter.push_success(&serde_json::Value::Null); // no receipt yet
        asserter.push_success(&"0x6b"); // head 107: past 100 + 5 + 1
        asserter.push_success(&"0x7"); // nonce unused: not included
        let s = pinned(&asserter, breaker(&t));
        let out = s.send_pinned(req(), a_pin(), 100, cleared()).await.unwrap();
        assert!(matches!(out, SendOutcome::NotIncluded { .. }), "{out:?}");
        let reqs = asserter.take_requests();
        let methods: Vec<&str> = reqs.iter().map(|r| r.method()).collect();
        assert_eq!(methods[1], "base_sendRawTransactionValidity");
        assert!(
            !methods.contains(&"eth_call"),
            "no pre-send eth_call: {methods:?}"
        );
        let params = reqs[1].params().unwrap().get().to_string();
        assert!(params.contains("\"type\":\"storage\""));
        assert!(
            params.contains("\"value\":\"0x69\""),
            "block bound 105: {params}"
        );
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!((st.in_flight, st.consecutive_reverts), (0, 0));
        assert_eq!(
            (st.spent_today_wei.as_str(), st.in_flight_wei.as_str()),
            ("0", "0")
        );
        assert_eq!(*s.nonce.lock().unwrap(), Some(7));
    }

    #[tokio::test]
    async fn pinned_send_that_lands_and_reverts_counts_as_a_revert() {
        let t = Tmp::new("pinned-reverted");
        let asserter = Asserter::new();
        asserter.push_success(&"0x7");
        asserter.push_success(&HASH);
        asserter.push_success(&"0x64");
        asserter.push_success(&serde_json::json!({
            "status": "0x0", "gasUsed": "0x10", "effectiveGasPrice": "0x2", "l1Fee": "0x3"
        }));
        let s = pinned(&asserter, breaker(&t));
        let out = s.send_pinned(req(), a_pin(), 100, cleared()).await.unwrap();
        assert!(
            matches!(
                out,
                SendOutcome::Mined {
                    success: false,
                    gas_cost_wei: 35,
                    ..
                }
            ),
            "{out:?}"
        );
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!((st.in_flight, st.consecutive_reverts), (0, 1));
        assert_eq!(st.spent_today_wei, "35");
        assert_eq!(*s.nonce.lock().unwrap(), Some(8));
    }

    #[tokio::test]
    async fn pinned_send_refused_by_the_sequencer_releases_its_reservation() {
        let t = Tmp::new("pinned-refused");
        let asserter = Asserter::new();
        asserter.push_success(&"0x7");
        asserter.push_failure_msg("Invalid params");
        let s = pinned(&asserter, breaker(&t));
        let out = s.send_pinned(req(), a_pin(), 100, cleared()).await.unwrap();
        assert!(
            matches!(&out, SendOutcome::Aborted(m) if m.contains("sequencer refused")),
            "{out:?}"
        );
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!((st.in_flight, st.consecutive_reverts), (0, 0));
        assert_eq!(st.in_flight_wei, "0");
    }

    fn req() -> SendRequest {
        SendRequest {
            calldata: Bytes::from(vec![0xab; 100]),
            gas_limit: 400_000,
            base_fee_wei: 10_000_000,
            wanted_priority_wei: 1_000_000,
            l1_fee_wei: 5_000_000_000_000,
        }
    }

    const HASH: B256 = b256!("0x1111111111111111111111111111111111111111111111111111111111111111");

    #[tokio::test]
    async fn final_gate_aborts_on_timeout() {
        let never = std::future::pending::<std::result::Result<(), String>>();
        let started = std::time::Instant::now();
        let r = final_gate(never, Duration::from_millis(50)).await;
        assert!(r.unwrap_err().contains("timed out after 50 ms"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn final_gate_aborts_on_error_and_passes_on_success() {
        let err = async { Err::<(), _>("execution reverted: InsufficientProfit") };
        assert!(final_gate(err, Duration::from_secs(1))
            .await
            .unwrap_err()
            .contains("InsufficientProfit"));
        let ok = async { Ok::<_, String>(Bytes::new()) };
        assert!(final_gate(ok, Duration::from_secs(1)).await.is_ok());
    }

    #[tokio::test]
    async fn reverting_final_eth_call_broadcasts_nothing_and_reserves_nothing() {
        let t = Tmp::new("gate");
        let b = breaker(&t);
        let asserter = Asserter::new();
        asserter.push_failure_msg("execution reverted: InsufficientProfit(1, 2)");
        let s = mocked(&asserter, b.clone(), LiveSafety::default());
        let out = s.send(req(), cleared()).await.unwrap();
        assert!(matches!(out, SendOutcome::Aborted(ref m) if m.contains("InsufficientProfit")));
        // The only request made was the eth_call: no nonce read, no broadcast.
        let methods: Vec<String> = asserter
            .take_requests()
            .iter()
            .map(|r| r.method().to_string())
            .collect();
        assert_eq!(methods, vec!["eth_call".to_string()]);
        // ...at the latest block, with the exact calldata and fees.
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!((st.in_flight, st.consecutive_reverts), (0, 0));
        assert_eq!(st.spent_today_wei, "0");
    }

    #[tokio::test]
    async fn final_eth_call_uses_exact_tx_at_latest() {
        let t = Tmp::new("exact");
        let asserter = Asserter::new();
        asserter.push_failure_msg("stop here");
        let s = mocked(&asserter, breaker(&t), LiveSafety::default());
        let r = req();
        let _ = s.send(r.clone(), cleared()).await.unwrap();
        let sent = asserter.take_requests();
        let params: serde_json::Value =
            serde_json::from_str(sent[0].params().unwrap().get()).unwrap();
        let tx = &params[0];
        assert_eq!(params[1], "latest");
        assert_eq!(tx["input"], format!("0x{}", "ab".repeat(100)));
        assert_eq!(tx["gas"], "0x61a80"); // 400_000
        assert_eq!(tx["maxPriorityFeePerGas"], "0xf4240"); // 1_000_000 (under the cap)
        assert_eq!(tx["maxFeePerGas"], "0x1406f40"); // 2 x 10_000_000 + 1_000_000
        assert_eq!(tx["to"], "0x00000000000000000000000000000000000e0e0e");
    }

    #[tokio::test]
    async fn dynamic_tip_above_the_ceiling_is_capped_in_the_final_eth_call() {
        let t = Tmp::new("ceiling");
        let asserter = Asserter::new();
        asserter.push_failure_msg("stop here");
        let s = mocked(&asserter, breaker(&t), LiveSafety::default());
        let r = SendRequest {
            wanted_priority_wei: 5_000_000_000, // 5 gwei; MAX_PRIORITY_FEE_GWEI is 1
            ..req()
        };
        let _ = s.send(r, cleared()).await.unwrap();
        let sent = asserter.take_requests();
        let params: serde_json::Value =
            serde_json::from_str(sent[0].params().unwrap().get()).unwrap();
        assert_eq!(params[0]["maxPriorityFeePerGas"], "0x3b9aca00"); // 1 gwei
        assert_eq!(params[0]["maxFeePerGas"], "0x3ccbf700"); // 2 x 0.01 gwei + 1 gwei
    }

    #[test]
    fn budget_reserves_the_capped_dynamic_tip() {
        let t = Tmp::new("tipbudget");
        let b = breaker(&t);
        let today = utc_day(chrono::Utc::now());
        let p = b
            .lock()
            .unwrap()
            .permit(today, 200_000, 10_000_000, 5_000_000_000, 0)
            .unwrap();
        assert_eq!(p.priority_fee_wei, 1_000_000_000);
        assert_eq!(p.reserved_wei, (2 * 10_000_000 + 1_000_000_000) * 200_000);
    }

    #[tokio::test]
    async fn paused_breaker_refuses_before_any_rpc() {
        let t = Tmp::new("paused");
        let b = breaker(&t);
        for _ in 0..3 {
            let mut g = b.lock().unwrap();
            let p = g.permit(utc_day(chrono::Utc::now()), 10, 1, 1, 0).unwrap();
            g.record(utc_day(chrono::Utc::now()), p, false, 10).unwrap();
        }
        let asserter = Asserter::new();
        let s = mocked(&asserter, b, LiveSafety::default());
        assert!(matches!(
            s.send(req(), cleared()).await.unwrap(),
            SendOutcome::Refused(Refusal::TooManyReverts { consecutive: 3 })
        ));
        assert!(asserter.take_requests().is_empty());
    }

    #[test]
    fn missing_receipt_counts_as_worst_case_revert_and_three_pause() {
        let t = Tmp::new("receipt");
        let b = breaker(&t);
        let today = utc_day(chrono::Utc::now());
        for n in 1..=3u32 {
            let p = b.lock().unwrap().permit(today, 1000, 10, 5, 100).unwrap();
            assert_eq!(p.reserved_wei, 25_000 + 200);
            let cost = settle(&b, p, None, 100);
            assert_eq!(cost, 25_200);
            let st = BreakerState::load(&t.state()).unwrap();
            assert_eq!(st.consecutive_reverts, n);
            assert_eq!(st.in_flight, 0);
        }
        let st = BreakerState::load(&t.state()).unwrap();
        assert!(st.paused);
        assert_eq!(st.spent_today_wei, (3 * 25_200).to_string());
    }

    #[test]
    fn mined_receipt_records_l2_plus_l1_and_success_resets_streak() {
        let t = Tmp::new("mined");
        let b = breaker(&t);
        let today = utc_day(chrono::Utc::now());
        let p = b.lock().unwrap().permit(today, 1000, 10, 5, 100).unwrap();
        settle(&b, p, None, 100); // streak 1
        let p = b.lock().unwrap().permit(today, 1000, 10, 5, 100).unwrap();
        let r = ReceiptFees {
            success: true,
            gas_used: 800,
            effective_gas_price: 15,
            l1_fee: Some(90),
        };
        assert_eq!(settle(&b, p, Some(&r), 100), 12_000 + 90);
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!(st.consecutive_reverts, 0);
        assert_eq!(st.spent_today_wei, (25_200 + 12_090).to_string());
        // No l1Fee on the receipt: the reserved L1 estimate (2x) is recorded.
        let r = ReceiptFees { l1_fee: None, ..r };
        assert_eq!(r.total_cost_wei(200), 12_200);
    }

    #[test]
    fn receipt_fields_parse_including_base_l1_fee() {
        let v = serde_json::json!({
            "status": "0x0", "gasUsed": "0x3e8", "effectiveGasPrice": "0xa",
            "l1Fee": "0x64", "transactionHash": "0x11"
        });
        assert_eq!(
            ReceiptFees::from_json(&v),
            Some(ReceiptFees {
                success: false,
                gas_used: 1000,
                effective_gas_price: 10,
                l1_fee: Some(100)
            })
        );
        assert!(ReceiptFees::from_json(&serde_json::json!({"status": "0x1"})).is_none());
    }

    #[tokio::test]
    async fn wait_receipt_polls_until_found_or_times_out() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::Value::Null);
        asserter.push_success(&serde_json::json!({
            "status": "0x1", "gasUsed": "0x10", "effectiveGasPrice": "0x2", "l1Fee": "0x3"
        }));
        let p = ProviderBuilder::new()
            .connect_mocked_client(asserter.clone())
            .erased();
        let r = wait_receipt(&p, HASH, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(r.total_cost_wei(0), 0x10 * 2 + 3);

        // Nothing but "not yet" (and then errors from an empty mock): gives up in time.
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::Value::Null);
        let p = ProviderBuilder::new()
            .connect_mocked_client(asserter.clone())
            .erased();
        let started = std::time::Instant::now();
        assert!(wait_receipt(&p, HASH, Duration::from_millis(600))
            .await
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    // --- Market data doubted while a transaction is on its way out

    /// Pools 3 and 5 are on the route; nothing has been doubted.
    fn cleared() -> Clearance {
        let gate = Arc::new(StateGate::new(Default::default()));
        clearance(&gate)
    }

    fn clearance(gate: &Arc<StateGate>) -> Clearance {
        Clearance {
            gate: gate.clone(),
            epoch: gate.epoch(),
            pools: vec![3, 5],
        }
    }

    type Hook = Arc<dyn Fn(&str) + Send + Sync>;

    /// A node that answers every call well, and runs `hook` with the method's
    /// name while the bot waits for the answer. This puts a state change at an
    /// exact point of the submission path, with no sleeps or luck involved.
    #[derive(Clone)]
    struct Node {
        hook: Hook,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl tower::Service<RequestPacket> for Node {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), TransportError>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, packet: RequestPacket) -> Self::Future {
            let RequestPacket::Single(r) = packet else {
                panic!("no batches expected")
            };
            let method = r.method().to_string();
            self.seen.lock().unwrap().push(method.clone());
            let result = match method.as_str() {
                "eth_call" => serde_json::json!("0x"),
                "eth_getTransactionCount" => serde_json::json!("0x7"),
                "eth_blockNumber" => serde_json::json!("0x64"),
                "eth_getTransactionReceipt" => serde_json::json!({
                    "status": "0x1", "gasUsed": "0x10", "effectiveGasPrice": "0x2", "l1Fee": "0x3"
                }),
                _ => serde_json::json!(HASH),
            };
            let text = serde_json::json!({"jsonrpc": "2.0", "id": r.id(), "result": result});
            let hook = self.hook.clone();
            Box::pin(async move {
                hook(&method);
                Ok(serde_json::from_value(text).expect("a response"))
            })
        }
    }

    /// Send once over a [`Node`] with this hook; returns what came of it and
    /// the methods the node saw.
    async fn send_over(
        name: &str,
        pinned: bool,
        c: Clearance,
        hook: impl Fn(&str) + Send + Sync + 'static,
    ) -> (SendOutcome, Vec<String>) {
        let t = Tmp::new(name);
        let node = Node {
            hook: Arc::new(hook),
            seen: Default::default(),
        };
        let provider = ProviderBuilder::new()
            .connect_client(RpcClient::new(node.clone(), true))
            .erased();
        let safety = LiveSafety {
            pinned_send: pinned,
            ..Default::default()
        };
        let mut s = over(provider.clone(), breaker(&t), safety);
        let out = if pinned {
            s.sequencer = Some(provider);
            s.send_pinned(req(), a_pin(), 100, c).await.unwrap()
        } else {
            s.send(req(), c).await.unwrap()
        };
        let st = BreakerState::load(&t.state()).unwrap();
        assert_eq!((st.in_flight, st.in_flight_wei.as_str()), (0, "0"));
        if matches!(out, SendOutcome::Voided(_)) {
            // Nothing was sent, so nothing is spent and the nonce is unused.
            assert_eq!(st.spent_today_wei, "0");
            assert_eq!(st.consecutive_reverts, 0);
            assert_eq!(s.nonce.lock().unwrap().unwrap_or(7), 7);
        }
        let seen = node.seen.lock().unwrap().clone();
        (out, seen)
    }

    const BROADCASTS: [&str; 2] = ["eth_sendRawTransaction", "base_sendRawTransactionValidity"];

    fn broadcasts(seen: &[String]) -> usize {
        seen.iter()
            .filter(|m| BROADCASTS.contains(&m.as_str()))
            .count()
    }

    type Doubt = (&'static str, fn(&StateGate));

    /// Everything that can put the data behind a candidate in doubt.
    fn doubts() -> Vec<Doubt> {
        use crate::integrity::HaltReason as H;
        vec![
            ("provider disagreement", |g| {
                g.halt(H::ProvidersDisagree, "test")
            }),
            ("primary behind", |g| g.halt(H::PrimaryBehind, "test")),
            ("reconciling", |g| g.halt(H::Reconciling, "test")),
            ("silent headers", |g| g.halt(H::HeadersSilent, "test")),
            ("unconfirmed", |g| g.halt(H::Unconfirmed, "test")),
            ("events ahead", |g| g.halt(H::HeadersBehindEvents, "test")),
            ("halted and already resumed", |g| {
                g.halt(H::Reconciling, "test");
                assert!(g.clear(H::Reconciling));
            }),
            ("a route pool re-read", |g| g.block_pool(5, "test".into())),
            ("a route pool re-read and back", |g| {
                g.block_pool(5, "test".into());
                g.unblock_pool(5);
            }),
            ("a route pool's simulation was off", |g| g.doubt_pool(3)),
            ("the session ended", |g| g.close()),
        ]
    }

    #[tokio::test]
    async fn a_doubt_at_any_step_before_the_broadcast_stops_it() {
        for (name, doubt) in doubts() {
            for (pinned, steps) in [
                (false, &["eth_call", "eth_getTransactionCount"][..]),
                (true, &["eth_getTransactionCount"][..]),
            ] {
                for step in steps {
                    let gate = Arc::new(StateGate::new(Default::default()));
                    let c = clearance(&gate);
                    let (out, seen) = send_over("doubt", pinned, c, move |m| {
                        if m == *step {
                            doubt(&gate);
                        }
                    })
                    .await;
                    assert!(
                        matches!(out, SendOutcome::Voided(_)),
                        "{name} during {step} (pinned: {pinned}): {out:?}"
                    );
                    assert_eq!(broadcasts(&seen), 0, "{name} during {step}: {seen:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn work_from_before_a_halt_is_never_sent_after_it() {
        for (name, doubt) in doubts() {
            for pinned in [false, true] {
                let gate = Arc::new(StateGate::new(Default::default()));
                let c = clearance(&gate);
                doubt(&gate);
                let (out, seen) = send_over("before", pinned, c, |_| {}).await;
                assert!(matches!(out, SendOutcome::Voided(_)), "{name}: {out:?}");
                assert_eq!(broadcasts(&seen), 0, "{name}: {seen:?}");
            }
        }
    }

    #[tokio::test]
    async fn undoubted_work_and_other_pools_doubts_do_not_stop_a_send() {
        for pinned in [false, true] {
            let gate = Arc::new(StateGate::new(Default::default()));
            let c = clearance(&gate);
            let (out, seen) = send_over("fine", pinned, c, move |m| {
                if BROADCASTS.contains(&m) {
                    // The transaction reaches the connection while the gate
                    // is held, so no halt can slip in between.
                    assert!(gate.is_held(), "handed over outside the gate");
                } else {
                    gate.block_pool(4, "not on this route".into());
                }
            })
            .await;
            assert!(matches!(out, SendOutcome::Mined { .. }), "{out:?}");
            assert_eq!(broadcasts(&seen), 1, "{seen:?}");
        }
    }

    /// What has left can't be recalled: it is followed to its receipt.
    #[tokio::test]
    async fn a_halt_after_the_broadcast_still_accounts_for_the_transaction() {
        for pinned in [false, true] {
            let gate = Arc::new(StateGate::new(Default::default()));
            let c = clearance(&gate);
            let (stop, seen_by) = (gate.clone(), gate.clone());
            let (out, seen) = send_over("after", pinned, c, move |m| {
                if m == "eth_getTransactionReceipt" {
                    stop.halt(crate::integrity::HaltReason::ProvidersDisagree, "late");
                }
            })
            .await;
            assert!(matches!(out, SendOutcome::Mined { .. }), "{out:?}");
            assert_eq!(broadcasts(&seen), 1);
            assert!(!seen_by.healthy());
        }
    }
}
