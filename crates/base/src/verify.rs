//! Asking nodes whether the bot's picture of the chain is right.
//!
//! - [`check_chain`] / [`check_executor`]: are we on Base, and is the
//!   configured executor really ours?
//! - [`reconcile`]: after missing or replaced blocks, ask the primary
//!   provider which blocks are canonical and which pool events they hold.
//! - [`ask_second`] / [`ProviderPolicy`]: the second, independent provider.
//!   Every [`IntegritySettings::verify_interval`] it is asked for one block
//!   header and the pool events since the last check. No second stream.

use crate::config::IntegritySettings;
use crate::discovery::{self, RequestCounter};
use crate::integrity::{EventId, HaltReason};
use crate::mirror::Mirror;
use crate::sim::{BALANCER_VAULT, BASE_CHAIN_ID};
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::{Filter, Log};
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::time::{Duration, Instant};

/// The node or the executor is not what the settings say. Retrying cannot
/// help, so the bot stops and asks for an operator.
#[derive(Debug)]
pub struct IdentityError(pub String);

impl std::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for IdentityError {}

/// Fail unless `provider` serves Base mainnet. An unanswered question is an
/// ordinary error (retried); a wrong answer is an [`IdentityError`].
pub async fn check_chain(provider: &DynProvider, what: &str) -> Result<()> {
    let id = provider
        .get_chain_id()
        .await
        .with_context(|| format!("asking {what} for its chain ID"))?;
    if id != BASE_CHAIN_ID {
        return Err(IdentityError(format!(
            "{what} is on chain {id}, not Base mainnet ({BASE_CHAIN_ID}); check its URL"
        ))
        .into());
    }
    Ok(())
}

/// Live mode: the contract at `executor` must be our ArbExecutor, using the
/// real Balancer vault. (Its owner is compared with the key when sending is
/// set up.)
pub async fn check_executor(
    provider: &DynProvider,
    executor: Address,
    artifact: &Path,
) -> Result<()> {
    let wrong = |why: String| IdentityError(format!("EXECUTOR_ADDRESS {executor}: {why}"));
    let code = provider
        .get_code_at(executor)
        .await
        .context("reading the executor's code")?;
    if code.is_empty() {
        return Err(wrong("there is no contract at this address".into()).into());
    }
    let (want, immutables) = runtime_code(artifact)?;
    if !same_code(&code, &want, &immutables) {
        return Err(wrong(format!(
            "its code is not the ArbExecutor in {}",
            artifact.display()
        ))
        .into());
    }
    let vault = crate::bindings::IArbExecutor::new(executor, provider)
        .vault()
        .call()
        .await
        .context("reading the executor's vault")?;
    if vault != BALANCER_VAULT {
        return Err(wrong(format!("it borrows from {vault}, not Balancer's vault")).into());
    }
    Ok(())
}

/// Start and length of a stretch of code.
type Span = (usize, usize);

/// Runtime code from a Foundry artifact, and the (start, length) of the
/// values filled in at deployment (owner, vault).
fn runtime_code(artifact: &Path) -> Result<(Vec<u8>, Vec<Span>)> {
    let text = std::fs::read_to_string(artifact).with_context(|| {
        format!(
            "reading {} (run `forge build` in contracts/)",
            artifact.display()
        )
    })?;
    let json: serde_json::Value = serde_json::from_str(&text)?;
    let code = json["deployedBytecode"]["object"]
        .as_str()
        .context("artifact has no deployedBytecode.object")?;
    let code = alloy::primitives::hex::decode(code)?;
    let mut spots = Vec::new();
    if let Some(refs) = json["deployedBytecode"]["immutableReferences"].as_object() {
        for r in refs.values().filter_map(|v| v.as_array()).flatten() {
            if let (Some(s), Some(l)) = (r["start"].as_u64(), r["length"].as_u64()) {
                spots.push((s as usize, l as usize));
            }
        }
    }
    Ok((code, spots))
}

fn same_code(chain: &[u8], want: &[u8], immutables: &[Span]) -> bool {
    let blank = |code: &[u8]| {
        let mut c = code.to_vec();
        for (s, l) in immutables {
            if let Some(part) = c.get_mut(*s..s + l) {
                part.fill(0);
            }
        }
        c
    };
    !want.is_empty() && blank(chain) == blank(want)
}

async fn block_hash(provider: &DynProvider, number: u64) -> Result<Option<B256>> {
    Ok(provider
        .get_block_by_number(number.into())
        .await?
        .map(|b| b.header.hash))
}

/// Pool events of blocks `from..=to`, in chain order, `range` blocks per
/// request (small plans refuse wide ranges).
pub async fn fetch_logs(
    provider: &DynProvider,
    filter: &Filter,
    from: u64,
    to: u64,
    range: u64,
) -> Result<Vec<Log>> {
    let mut out = Vec::new();
    let mut at = from;
    while at <= to {
        let end = to.min(at + range.max(1) - 1);
        let logs = provider
            .get_logs(&filter.clone().from_block(at).to_block(end))
            .await
            .with_context(|| format!("reading pool events of blocks {at}-{end}"))?;
        out.extend(logs);
        at = end + 1;
    }
    out.sort_by_key(|l| (l.block_number, l.log_index));
    Ok(out)
}

/// The [`EventId`]s of a node's logs, for the pools in `mirror`.
pub fn event_ids(mirror: &Mirror, logs: &[Log]) -> Vec<EventId> {
    logs.iter().filter_map(|l| mirror.event_id(l)).collect()
}

/// What the primary provider says about blocks we missed or that changed.
#[derive(Debug, Default)]
pub struct Reconciled {
    /// Canonical hashes of tracked blocks that were replaced, newest first.
    pub replaced: Vec<(u64, B256)>,
    /// The missing blocks and the pool events they hold.
    pub gap: Option<(u64, u64, Vec<Log>)>,
}

/// Tries before giving up on [`reconcile`] (the session then restarts and
/// re-reads every pool).
const RECONCILE_ATTEMPTS: u32 = 4;
const RECONCILE_TIMEOUT: Duration = Duration::from_secs(10);

/// Walk back from the newest known block until the node agrees on a hash,
/// then read the pool events of the missing blocks `gap`.
pub async fn reconcile(
    provider: DynProvider,
    known: Vec<(u64, B256)>,
    gap: Option<(u64, u64)>,
    filter: Filter,
    range: u64,
) -> Result<Reconciled> {
    let mut pause = Duration::from_millis(250);
    let mut last = None;
    for attempt in 1..=RECONCILE_ATTEMPTS {
        let one = reconcile_once(&provider, &known, gap, &filter, range);
        match tokio::time::timeout(RECONCILE_TIMEOUT, one).await {
            Ok(Ok(r)) => return Ok(r),
            Ok(Err(e)) => last = Some(e),
            Err(_) => last = Some(anyhow::anyhow!("no answer in time")),
        }
        if attempt < RECONCILE_ATTEMPTS {
            tokio::time::sleep(pause).await;
            pause *= 2;
        }
    }
    Err(last.expect("tried")).context("reconciling missed blocks")
}

async fn reconcile_once(
    provider: &DynProvider,
    known: &[(u64, B256)],
    gap: Option<(u64, u64)>,
    filter: &Filter,
    range: u64,
) -> Result<Reconciled> {
    let mut out = Reconciled::default();
    let mut met = known.is_empty();
    for (n, ours) in known {
        let theirs = block_hash(provider, *n)
            .await?
            .with_context(|| format!("the node does not have block {n} yet"))?;
        if theirs == *ours {
            met = true;
            break;
        }
        out.replaced.push((*n, theirs));
    }
    if !met {
        bail!(
            "the chain was re-organised deeper than {} blocks",
            known.len()
        );
    }
    if let Some((from, to)) = gap {
        // A node that is behind answers with an empty list, not an error.
        block_hash(provider, to)
            .await?
            .with_context(|| format!("the node does not have block {to} yet"))?;
        out.gap = Some((
            from,
            to,
            fetch_logs(provider, filter, from, to, range).await?,
        ));
    }
    Ok(out)
}

/// Connect to the second provider over plain HTTP.
pub async fn connect_second(url: &str, counter: RequestCounter) -> Result<DynProvider> {
    let p = discovery::connect_http(url, counter)?;
    tokio::time::timeout(Duration::from_secs(10), check_chain(&p, "VERIFY_HTTP_URL"))
        .await
        .context("the second provider did not answer")??;
    Ok(p)
}

/// One question to the second provider.
#[derive(Debug, Clone)]
pub struct Question {
    /// A block a little behind the head, and our hash for it.
    pub block: u64,
    pub ours: B256,
    /// Our newest block when asking.
    pub newest: u64,
    /// First block whose pool events have not been compared yet.
    pub from: u64,
}

/// Its answer; each part can fail on its own.
#[derive(Debug)]
pub struct Answer {
    pub question: Question,
    pub head: Result<u64>,
    pub hash: Result<Option<B256>>,
    pub logs: Result<Vec<Log>>,
    pub took: Duration,
}

pub async fn ask_second(
    provider: DynProvider,
    q: Question,
    filter: Filter,
    s: IntegritySettings,
) -> Answer {
    let started = Instant::now();
    let head = bounded(s.verify_timeout, || async {
        Ok(provider.get_block_number().await?)
    })
    .await;
    // Nothing answered: don't spend two more timeouts on it.
    let (hash, logs) = if head.is_err() {
        let skip = || anyhow::anyhow!("not asked");
        (Err(skip()), Err(skip()))
    } else {
        let hash = bounded(s.verify_timeout, || block_hash(&provider, q.block)).await;
        let logs = match hash {
            Ok(Some(h)) if h == q.ours => {
                bounded(s.verify_timeout * 2, || {
                    fetch_logs(&provider, &filter, q.from, q.block, s.verify_logs_range)
                })
                .await
            }
            _ => Err(anyhow::anyhow!("not asked: no matching block")),
        };
        (hash, logs)
    };
    Answer {
        question: q,
        head,
        hash,
        logs,
        took: started.elapsed(),
    }
}

/// Up to two tries, each with a time limit.
async fn bounded<T, F, Fut>(limit: Duration, f: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let one = || async {
        tokio::time::timeout(limit, f())
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out after {} ms", limit.as_millis())))
    };
    match one().await {
        Ok(v) => Ok(v),
        Err(_) => one().await,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Agree,
    /// Another block at the same height.
    Disagree(String),
    /// The second provider's head is too far past ours.
    PrimaryBehind(String),
    /// No usable answer (error, timeout, or it lacks the block).
    NoAnswer(String),
}

/// The error text can hold the URL, and with it a key.
pub fn no_answer(e: &anyhow::Error) -> Verdict {
    Verdict::NoAnswer(crate::config::hide_urls(&format!("{e:#}")))
}

pub fn judge(a: &Answer, max_lag: u64) -> Verdict {
    let q = &a.question;
    let head = match &a.head {
        Ok(h) => *h,
        Err(e) => return no_answer(e),
    };
    if head > q.newest + max_lag {
        return Verdict::PrimaryBehind(format!(
            "the second provider is at block {head}, the primary at {}",
            q.newest
        ));
    }
    match &a.hash {
        Err(e) => no_answer(e),
        Ok(None) => Verdict::NoAnswer(format!(
            "the second provider (at block {head}) does not have block {} yet",
            q.block
        )),
        Ok(Some(h)) if *h == q.ours => Verdict::Agree,
        Ok(Some(h)) => Verdict::Disagree(format!(
            "block {} is {} at the primary and {h} at the second provider",
            q.block, q.ours
        )),
    }
}

/// Matching answers in a row needed to resume after a disagreement.
const AGREE_TO_RESUME: u32 = 2;
/// First pause before asking again while the answer is not good.
const RECHECK: Duration = Duration::from_secs(2);

/// What to do after an answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Step {
    pub halt: Option<(HaltReason, String)>,
    pub clear: Vec<HaltReason>,
}

/// Turns answers into halts and resumptions.
#[derive(Debug)]
pub struct ProviderPolicy {
    s: IntegritySettings,
    live: bool,
    agreed: u32,
    /// Halted for a disagreement or a lagging primary.
    tripped: bool,
    last_agreed: Instant,
    pause: Duration,
}

impl ProviderPolicy {
    pub fn new(s: IntegritySettings, live: bool) -> Self {
        ProviderPolicy {
            pause: s.verify_interval,
            s,
            live,
            agreed: 0,
            tripped: false,
            last_agreed: Instant::now(),
        }
    }

    /// Wait this long before the next question.
    pub fn pause(&self) -> Duration {
        self.pause
    }

    pub fn step(&mut self, v: &Verdict) -> Step {
        let mut out = Step::default();
        match v {
            Verdict::Agree => {
                self.agreed += 1;
                self.last_agreed = Instant::now();
                out.clear.push(HaltReason::Unconfirmed);
                if self.tripped && self.agreed < AGREE_TO_RESUME {
                    self.pause = RECHECK;
                    return out;
                }
                self.tripped = false;
                out.clear
                    .extend([HaltReason::ProvidersDisagree, HaltReason::PrimaryBehind]);
                self.pause = self.s.verify_interval;
            }
            Verdict::Disagree(why) | Verdict::PrimaryBehind(why) => {
                self.back_off(!self.tripped);
                self.tripped = true;
                let reason = match v {
                    Verdict::Disagree(_) => HaltReason::ProvidersDisagree,
                    _ => HaltReason::PrimaryBehind,
                };
                out.halt = Some((reason, why.clone()));
            }
            Verdict::NoAnswer(why) => {
                self.back_off(self.agreed > 0);
                // Silence is not a disagreement: shadow mode carries on
                // unconfirmed (and counts it); live mode may not for long.
                if self.live && self.last_agreed.elapsed() > self.s.verify_max_age {
                    out.halt = Some((HaltReason::Unconfirmed, why.clone()));
                }
            }
        }
        out
    }

    /// Ask again soon, then less and less often up to the normal interval.
    fn back_off(&mut self, first: bool) {
        self.agreed = 0;
        self.pause = if first { RECHECK } else { self.pause * 2 }.min(self.s.verify_interval);
    }
}

/// The primary's latest block, with its hash.
pub async fn head_block(provider: &DynProvider) -> Result<(u64, B256)> {
    let b = provider
        .get_block(BlockId::latest())
        .await?
        .context("the node has no latest block")?;
    Ok((b.header.number, b.header.hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(x: u8) -> B256 {
        B256::repeat_byte(x)
    }

    fn answer(head: Result<u64>, hash: Result<Option<B256>>) -> Answer {
        Answer {
            question: Question {
                block: 90,
                ours: h(9),
                newest: 100,
                from: 80,
            },
            head,
            hash,
            logs: Ok(vec![]),
            took: Duration::ZERO,
        }
    }

    #[test]
    fn answers_are_judged() {
        let j = |head, hash| judge(&answer(head, hash), 25);
        assert_eq!(j(Ok(101), Ok(Some(h(9)))), Verdict::Agree);
        assert!(matches!(j(Ok(101), Ok(Some(h(8)))), Verdict::Disagree(_)));
        assert!(matches!(
            j(Ok(126), Ok(Some(h(9)))),
            Verdict::PrimaryBehind(_)
        ));
        // It lags: no usable answer, not a disagreement.
        assert!(matches!(j(Ok(80), Ok(None)), Verdict::NoAnswer(_)));
        let t = || Err(anyhow::anyhow!("timed out"));
        assert!(matches!(j(t(), Ok(Some(h(9)))), Verdict::NoAnswer(_)));
        assert!(matches!(
            judge(&answer(Ok(100), Err(anyhow::anyhow!("x"))), 25),
            Verdict::NoAnswer(_)
        ));
    }

    #[test]
    fn a_disagreement_halts_until_two_answers_agree() {
        let s = IntegritySettings::default();
        let mut p = ProviderPolicy::new(s.clone(), false);
        assert_eq!(p.step(&Verdict::Agree).halt, None);
        assert_eq!(p.pause(), s.verify_interval);
        let bad = Verdict::Disagree("x".into());
        assert_eq!(
            p.step(&bad).halt,
            Some((HaltReason::ProvidersDisagree, "x".into()))
        );
        assert_eq!(p.pause(), RECHECK);
        p.step(&bad);
        assert_eq!(p.pause(), RECHECK * 2, "rechecks slow down");
        for _ in 0..10 {
            p.step(&bad);
        }
        assert_eq!(p.pause(), s.verify_interval, "but stay bounded");
        assert!(!p
            .step(&Verdict::Agree)
            .clear
            .contains(&HaltReason::ProvidersDisagree));
        // A break in between starts the count again.
        p.step(&Verdict::NoAnswer("t".into()));
        assert!(!p
            .step(&Verdict::Agree)
            .clear
            .contains(&HaltReason::ProvidersDisagree));
        assert!(p
            .step(&Verdict::Agree)
            .clear
            .contains(&HaltReason::ProvidersDisagree));
    }

    #[test]
    fn silence_halts_live_mode_only_after_a_while() {
        let s = IntegritySettings::default();
        let quiet = Verdict::NoAnswer("timed out".into());
        for live in [false, true] {
            let mut p = ProviderPolicy::new(s.clone(), live);
            assert_eq!(p.step(&quiet).halt, None);
            p.last_agreed = Instant::now() - s.verify_max_age - Duration::from_secs(1);
            assert_eq!(p.step(&quiet).halt.is_some(), live);
        }
    }

    #[test]
    fn code_is_compared_without_the_deployment_values() {
        let want = [1, 2, 0, 0, 5];
        assert!(same_code(&[1, 2, 7, 8, 5], &want, &[(2, 2)]));
        assert!(!same_code(&[1, 3, 7, 8, 5], &want, &[(2, 2)]));
        assert!(!same_code(&[1, 2, 7, 8, 5, 6], &want, &[(2, 2)]));
        assert!(!same_code(&[], &[], &[]));
    }

    #[tokio::test]
    async fn a_silent_node_is_given_up_on_after_two_bounded_tries() {
        let tries = std::sync::atomic::AtomicU32::new(0);
        let started = Instant::now();
        let r: Result<()> = bounded(Duration::from_millis(50), || async {
            tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::pending().await
        })
        .await;
        assert!(r.unwrap_err().to_string().contains("timed out"));
        assert_eq!(tries.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
