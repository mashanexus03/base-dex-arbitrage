//! Startup work (allowed to use RPC calls): connecting, token metadata,
//! pool discovery from factories, and full state snapshots.

use crate::bindings::*;
use crate::config::{BaseConfig, DexKind, Transport};
use alloy::eips::BlockId;
use alloy::primitives::{Address, U256};
use alloy::providers::{DynProvider, IpcConnect, Provider, ProviderBuilder, WsConnect};
use alloy::pubsub::{ConnectionHandle, PubSubConnect};
use alloy::rpc::client::ClientBuilder;
use alloy::rpc::json_rpc::RequestPacket;
use alloy::sol_types::{SolCall, SolValue};
use alloy::transports::{
    layers::{RetryBackoffLayer, ThrottleLayer},
    TransportResult,
};
use anyhow::{bail, Context, Result};
use arb_core::amm::{Pool, PoolKind};
use arb_core::health::{locked, RunHealth};
use arb_core::v3::{TickInfo, V3State};
use futures::{stream, StreamExt};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context as Context_, Poll};
use std::time::Duration;
use tower::{Layer, Service};

#[derive(Debug, Clone)]
pub struct TokenInfo {
    pub symbol: String,
    pub decimals: u8,
}

/// Client-side limits for RPC requests, read from the environment.
///
/// Hosted RPC plans cap compute units (or requests) per second and answer
/// bursts with HTTP/JSON-RPC 429. Startup (token checks, pool discovery,
/// snapshots) fires hundreds of calls at once, so without these limits a
/// small plan fails before the bot ever starts.
///
/// | Variable | Default | Meaning |
/// | --- | --- | --- |
/// | `RPC_MAX_RPS` | `0` (off) | Hard cap on requests per second sent by this process. |
/// | `RPC_MAX_RETRIES` | `10` | Retries of a rate-limited (429) request before giving up. |
/// | `RPC_RETRY_BACKOFF_MS` | `1000` | Base wait before each retry. |
/// | `RPC_COMPUTE_UNITS_PER_SEC` | `300` | Plan's CU/s budget, used to spread queued retries. |
/// | `SUB_BUFFER` | `16384` | Messages each subscription (logs, new heads) may queue before we read them. |
///
/// Subscription notifications (logs, new heads) are pushed by the server and
/// are not throttled; only requests are. They wait in a buffer until the
/// main loop reads them. alloy's default buffer holds only 16, and on
/// overflow it drops the oldest silently: at Base's 200 ms blocks, the
/// ~25 s startup snapshot alone overflowed it (the `skipped=108` headers,
/// and pool events with them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcLimits {
    pub max_rps: u32,
    pub max_retries: u32,
    pub backoff_ms: u64,
    pub compute_units_per_sec: u64,
    pub sub_buffer: usize,
}

impl Default for RpcLimits {
    fn default() -> Self {
        Self {
            max_rps: 0,
            max_retries: 10,
            backoff_ms: 1000,
            compute_units_per_sec: 300,
            sub_buffer: DEFAULT_SUB_BUFFER,
        }
    }
}

impl RpcLimits {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        fn num<T: std::str::FromStr>(
            get: &impl Fn(&str) -> Option<String>,
            key: &str,
            default: T,
        ) -> Result<T> {
            match get(key).map(|v| v.trim().to_string()) {
                None => Ok(default),
                Some(v) if v.is_empty() => Ok(default),
                Some(v) => v
                    .parse()
                    .map_err(|_| anyhow::anyhow!("{key}={v:?} is not a whole number")),
            }
        }
        let d = Self::default();
        let limits = Self {
            max_rps: num(&get, "RPC_MAX_RPS", d.max_rps)?,
            max_retries: num(&get, "RPC_MAX_RETRIES", d.max_retries)?,
            backoff_ms: num(&get, "RPC_RETRY_BACKOFF_MS", d.backoff_ms)?,
            compute_units_per_sec: num(&get, "RPC_COMPUTE_UNITS_PER_SEC", d.compute_units_per_sec)?,
            sub_buffer: num(&get, "SUB_BUFFER", d.sub_buffer)?,
        };
        if limits.compute_units_per_sec == 0 {
            bail!("RPC_COMPUTE_UNITS_PER_SEC must be above 0");
        }
        if limits.sub_buffer < 16 {
            bail!("SUB_BUFFER must be at least 16");
        }
        Ok(limits)
    }
}

/// Subscription buffer: about a minute of a busy pool set's events, so the
/// startup snapshot and brief stalls fit (a few MB of memory at most).
pub const DEFAULT_SUB_BUFFER: usize = 16384;

/// Which counter in the health records an RPC request goes to. Counts what
/// is really sent, retries included; subscription messages are not requests.
#[derive(Debug, Clone)]
pub enum RequestCounter {
    Primary(Arc<RunHealth>),
    Second(Arc<RunHealth>),
    Off,
}

impl RequestCounter {
    /// The same counter for outside the retry layer: requests as the bot made
    /// them. What was sent beyond that are retries.
    fn asked(&self) -> CountAsked {
        CountAsked(self.clone())
    }

    fn add_asked(&self, n: usize) {
        let c = match self {
            RequestCounter::Primary(h) => &h.rpc_asked,
            RequestCounter::Second(h) => &h.second_rpc_asked,
            RequestCounter::Off => return,
        };
        c.fetch_add(n as u64, Ordering::Relaxed);
    }

    fn add_sent(&self, req: &RequestPacket) {
        let (h, total, messages, methods) = match self {
            RequestCounter::Primary(h) => (h, &h.rpc_requests, &h.rpc_messages, &h.rpc_methods),
            RequestCounter::Second(h) => (
                h,
                &h.second_rpc_requests,
                &h.second_rpc_messages,
                &h.second_rpc_methods,
            ),
            RequestCounter::Off => return,
        };
        RunHealth::inc(messages);
        total.fetch_add(req.len() as u64, Ordering::Relaxed);
        if matches!(req, RequestPacket::Batch(_)) {
            RunHealth::inc(&h.rpc_batches);
        }
        let mut methods = locked(methods);
        for r in req.requests() {
            *methods.entry(r.method().to_string()).or_default() += 1;
        }
    }
}

#[derive(Debug, Clone)]
struct CountAsked(RequestCounter);

impl<S> Layer<S> for CountAsked {
    type Service = CountRequests<S>;
    fn layer(&self, inner: S) -> CountRequests<S> {
        CountRequests {
            inner,
            counter: self.0.clone(),
            before_retries: true,
        }
    }
}

impl<S> Layer<S> for RequestCounter {
    type Service = CountRequests<S>;
    fn layer(&self, inner: S) -> CountRequests<S> {
        CountRequests {
            inner,
            counter: self.clone(),
            before_retries: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CountRequests<S> {
    inner: S,
    counter: RequestCounter,
    before_retries: bool,
}

impl<S: Service<RequestPacket>> Service<RequestPacket> for CountRequests<S> {
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context_<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RequestPacket) -> S::Future {
        if self.before_retries {
            self.counter.add_asked(req.len());
        } else {
            self.counter.add_sent(&req);
        }
        self.inner.call(req)
    }
}

/// Counts reconnects. The client re-makes a lost connection (and its
/// subscriptions) by itself without telling anyone, and what the node sent
/// in between is lost.
struct Watched<C>(C, RequestCounter);

impl<C: PubSubConnect> PubSubConnect for Watched<C> {
    fn is_local(&self) -> bool {
        self.0.is_local()
    }

    async fn connect(&self) -> TransportResult<ConnectionHandle> {
        self.0.connect().await
    }

    async fn try_reconnect(&self) -> TransportResult<ConnectionHandle> {
        let handle = self.0.try_reconnect().await?;
        if let RequestCounter::Primary(h) = &self.1 {
            RunHealth::inc(&h.stream_reconnects);
        }
        Ok(handle)
    }
}

/// Connect to the primary provider and make sure it serves Base mainnet.
pub async fn connect(t: &Transport, count: RequestCounter) -> Result<DynProvider> {
    let provider = connect_with(t, RpcLimits::from_env()?, count).await?;
    crate::verify::check_chain(&provider, "the RPC provider").await?;
    Ok(provider)
}

/// A plain HTTP connection (second provider): no subscriptions, few retries.
pub fn connect_http(url: &str, count: RequestCounter) -> Result<DynProvider> {
    let url = url
        .parse()
        .map_err(|_| anyhow::anyhow!("VERIFY_HTTP_URL is not a valid URL"))?;
    let client = ClientBuilder::default()
        .layer(count.asked())
        .layer(RetryBackoffLayer::new(2, 500, 300))
        .layer(count)
        .http(url);
    Ok(ProviderBuilder::new().connect_client(client).erased())
}

pub async fn connect_with(
    t: &Transport,
    limits: RpcLimits,
    count: RequestCounter,
) -> Result<DynProvider> {
    tracing::info!(
        max_rps = limits.max_rps,
        max_retries = limits.max_retries,
        backoff_ms = limits.backoff_ms,
        compute_units_per_sec = limits.compute_units_per_sec,
        sub_buffer = limits.sub_buffer,
        "RPC client limits"
    );
    let retry = RetryBackoffLayer::new(
        limits.max_retries,
        limits.backoff_ms,
        limits.compute_units_per_sec,
    );
    // The retry layer is outermost, so retried requests also pass the throttle.
    let client = match (t, limits.max_rps) {
        (Transport::Ws(url), 0) => ClientBuilder::default()
            .layer(count.asked())
            .layer(retry)
            .layer(count.clone())
            .pubsub(Watched(WsConnect::new(url.clone()), count))
            .await
            .context("connecting WebSocket")?,
        (Transport::Ws(url), rps) => ClientBuilder::default()
            .layer(count.asked())
            .layer(retry)
            .layer(ThrottleLayer::new(rps))
            .layer(count.clone())
            .pubsub(Watched(WsConnect::new(url.clone()), count))
            .await
            .context("connecting WebSocket")?,
        (Transport::Ipc(path), 0) => ClientBuilder::default()
            .layer(count.asked())
            .layer(retry)
            .layer(count.clone())
            .pubsub(Watched(IpcConnect::new(path.clone()), count))
            .await
            .with_context(|| format!("connecting IPC {}", path.display()))?,
        (Transport::Ipc(path), rps) => ClientBuilder::default()
            .layer(count.asked())
            .layer(retry)
            .layer(ThrottleLayer::new(rps))
            .layer(count.clone())
            .pubsub(Watched(IpcConnect::new(path.clone()), count))
            .await
            .with_context(|| format!("connecting IPC {}", path.display()))?,
    };
    // Both transports are pub-sub. Set before any subscription is made: the
    // size is read when each subscription's channel is created.
    client.set_channel_size(limits.sub_buffer);
    Ok(ProviderBuilder::new().connect_client(client).erased())
}

/// Multicall3 address (same on Base and most EVM chains).
pub const MULTICALL3: Address =
    alloy::primitives::address!("cA11bde05977b3631167028862bE2a173976CA11");

/// Sub-calls per Multicall3 eth_call. Each tick read costs a few thousand gas,
/// so this stays far below RPC eth_call gas caps and response size limits.
const MULTICALL_CHUNK: usize = 400;

/// Run many view calls at one block, batched through Multicall3. Returns the
/// raw return data of each call in order, or `None` where that call reverted.
pub(crate) async fn multicall(
    provider: &DynProvider,
    at: BlockId,
    calls: Vec<(Address, Vec<u8>)>,
) -> Result<Vec<Option<alloy::primitives::Bytes>>> {
    let mc = IMulticall3::new(MULTICALL3, provider);
    let mut out = Vec::with_capacity(calls.len());
    for chunk in calls.chunks(MULTICALL_CHUNK) {
        let batch: Vec<IMulticall3::Call3> = chunk
            .iter()
            .map(|(target, data)| IMulticall3::Call3 {
                target: *target,
                allowFailure: true,
                callData: data.clone().into(),
            })
            .collect();
        let results = mc
            .aggregate3(batch)
            .block(at)
            .call()
            .await
            .context("Multicall3 aggregate3")?;
        if results.len() != chunk.len() {
            bail!(
                "Multicall3 returned {} results for {} calls",
                results.len(),
                chunk.len()
            );
        }
        out.extend(
            results
                .into_iter()
                .map(|r| r.success.then_some(r.returnData)),
        );
    }
    Ok(out)
}

/// [`multicall`] against one contract; any reverted call is an error.
async fn multicall_same_target(
    provider: &DynProvider,
    target: Address,
    at: BlockId,
    calls: Vec<Vec<u8>>,
) -> Result<Vec<alloy::primitives::Bytes>> {
    let res = multicall(
        provider,
        at,
        calls.into_iter().map(|d| (target, d)).collect(),
    )
    .await?;
    res.into_iter()
        .enumerate()
        .map(|(i, r)| {
            r.with_context(|| format!("call {i} of a Multicall3 batch to {target} reverted"))
        })
        .collect()
}

/// Read symbol/decimals of every configured token and check symbols match.
///
/// A token whose on-chain symbol differs from the config, or that cannot be
/// read, is skipped with a warning (it and its pools are left out). For a
/// borrowable token that is an error, because the flash-loan side needs it.
pub async fn load_tokens(
    provider: &DynProvider,
    cfg: &BaseConfig,
) -> Result<HashMap<Address, TokenInfo>> {
    let mut out = HashMap::new();
    for t in &cfg.tokens {
        let c = IERC20Meta::new(t.address, provider);
        let read = async {
            let symbol = c.symbol().call().await.context("reading symbol")?;
            let decimals = c.decimals().call().await.context("reading decimals")?;
            anyhow::Ok((symbol, decimals))
        };
        let problem = match read.await {
            Ok((symbol, decimals)) if symbol == t.symbol => {
                out.insert(t.address, TokenInfo { symbol, decimals });
                continue;
            }
            Ok((symbol, _)) => format!("reports symbol {symbol:?} on chain"),
            Err(e) => format!("could not be read: {e:#}"),
        };
        if t.borrowable {
            bail!(
                "token {} at {} {problem}; fix the config",
                t.symbol,
                t.address
            );
        }
        tracing::warn!(
            "token {} at {} {problem}; skipping it and its pools (fix the config)",
            t.symbol,
            t.address
        );
    }
    Ok(out)
}

/// One factory lookup for one token pair.
enum Lookup {
    V2 { dex: usize },
    Aero { dex: usize, stable: bool },
    V3 { dex: usize, fee: u32 },
}

/// Find every pool for every pair of configured tokens on every configured
/// DEX. Factory lookups (and Aerodrome fee reads) go through Multicall3.
pub async fn discover_pools(
    provider: &DynProvider,
    cfg: &BaseConfig,
    tokens: &HashMap<Address, TokenInfo>,
) -> Result<Vec<Pool>> {
    let usable: Vec<Address> = cfg
        .tokens
        .iter()
        .map(|t| t.address)
        .filter(|a| tokens.contains_key(a))
        .collect();
    let mut lookups: Vec<(Address, Address, Lookup)> = Vec::new();
    let mut calls: Vec<(Address, Vec<u8>)> = Vec::new();
    for (i, &a) in usable.iter().enumerate() {
        for &b in usable.iter().skip(i + 1) {
            for (d, dex) in cfg.dexes.iter().enumerate() {
                match dex.kind {
                    DexKind::UniV2 => {
                        calls.push((
                            dex.factory,
                            IUniswapV2Factory::getPairCall {
                                tokenA: a,
                                tokenB: b,
                            }
                            .abi_encode(),
                        ));
                        lookups.push((a, b, Lookup::V2 { dex: d }));
                    }
                    DexKind::Aerodrome => {
                        let kinds: &[bool] = if dex.include_stable {
                            &[false, true]
                        } else {
                            &[false]
                        };
                        for &stable in kinds {
                            calls.push((
                                dex.factory,
                                IAerodromeFactory::getPoolCall {
                                    tokenA: a,
                                    tokenB: b,
                                    stable,
                                }
                                .abi_encode(),
                            ));
                            lookups.push((a, b, Lookup::Aero { dex: d, stable }));
                        }
                    }
                    DexKind::UniV3 => {
                        for &fee in &dex.fee_tiers {
                            calls.push((
                                dex.factory,
                                IUniswapV3Factory::getPoolCall {
                                    tokenA: a,
                                    tokenB: b,
                                    fee: alloy::primitives::Uint::<24, 1>::from(fee),
                                }
                                .abi_encode(),
                            ));
                            lookups.push((a, b, Lookup::V3 { dex: d, fee }));
                        }
                    }
                }
            }
        }
    }
    tracing::info!(
        tokens = usable.len(),
        lookups = lookups.len(),
        "looking up pools in the DEX factories"
    );
    let at = BlockId::latest();
    let results = multicall(provider, at, calls).await?;

    // Pools found; Aerodrome fees are read in a second batch.
    let mut found: Vec<(Address, Address, &Lookup, Address)> = Vec::new();
    for ((a, b, l), r) in lookups.iter().zip(results) {
        let dex = match l {
            Lookup::V2 { dex } | Lookup::Aero { dex, .. } | Lookup::V3 { dex, .. } => {
                &cfg.dexes[*dex]
            }
        };
        let data = r.with_context(|| format!("{}: factory lookup reverted", dex.name))?;
        let pool = Address::abi_decode(&data)
            .with_context(|| format!("{}: decoding factory lookup", dex.name))?;
        if pool != Address::ZERO {
            found.push((*a, *b, l, pool));
        }
    }
    let fee_calls: Vec<(Address, Vec<u8>)> = found
        .iter()
        .filter_map(|(_, _, l, pool)| match l {
            Lookup::Aero { dex, stable } => Some((
                cfg.dexes[*dex].factory,
                IAerodromeFactory::getFeeCall {
                    pool: *pool,
                    stable: *stable,
                }
                .abi_encode(),
            )),
            _ => None,
        })
        .collect();
    let mut aero_fees = multicall(provider, at, fee_calls).await?.into_iter();

    let mut pools = Vec::with_capacity(found.len());
    for (a, b, l, pool) in found {
        let (t0, t1) = sorted(a, b);
        match *l {
            Lookup::V2 { dex } => {
                let dex = &cfg.dexes[dex];
                pools.push(Pool::new_cp(
                    &dex.name,
                    pool,
                    PoolKind::UniV2,
                    t0,
                    t1,
                    dex.fee_bps.unwrap_or(30),
                ));
            }
            Lookup::Aero { dex, stable } => {
                let dex = &cfg.dexes[dex];
                let data = aero_fees
                    .next()
                    .flatten()
                    .with_context(|| format!("{}: getFee reverted for {pool}", dex.name))?;
                let fee = decode_fee(&data).with_context(|| format!("{} {pool}", dex.name))?;
                let kind = if stable {
                    PoolKind::AerodromeStable
                } else {
                    PoolKind::AerodromeVolatile
                };
                pools.push(Pool::new_cp(&dex.name, pool, kind, t0, t1, fee));
            }
            Lookup::V3 { dex, fee } => {
                pools.push(Pool::new_cp(
                    &cfg.dexes[dex].name,
                    pool,
                    PoolKind::UniV3,
                    t0,
                    t1,
                    fee,
                ));
            }
        }
    }
    tracing::info!(pools = pools.len(), "pools found");
    for p in pools.iter_mut() {
        p.decimals0 = tokens[&p.token0].decimals;
        p.decimals1 = tokens[&p.token1].decimals;
    }
    Ok(pools)
}

fn sorted(a: Address, b: Address) -> (Address, Address) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// Read a pool's full state as of `block`.
pub async fn snapshot_pool(
    provider: &DynProvider,
    pool: &mut Pool,
    block: u64,
    window_words: i32,
) -> Result<()> {
    let at = BlockId::number(block);
    match pool.kind {
        PoolKind::UniV2 => {
            let r = IUniswapV2Pair::new(pool.address, provider)
                .getReserves()
                .block(at)
                .call()
                .await?;
            pool.reserve0 = U256::from(r.reserve0);
            pool.reserve1 = U256::from(r.reserve1);
        }
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable => {
            let r = IAerodromePool::new(pool.address, provider)
                .getReserves()
                .block(at)
                .call()
                .await?;
            pool.reserve0 = r.reserve0;
            pool.reserve1 = r.reserve1;
        }
        PoolKind::UniV3 => {
            pool.v3 = Some(snapshot_v3(provider, pool.address, at, window_words).await?);
        }
    }
    Ok(())
}

async fn snapshot_v3(
    provider: &DynProvider,
    address: Address,
    at: BlockId,
    window_words: i32,
) -> Result<V3State> {
    let c = IUniswapV3Pool::new(address, provider);
    let slot0 = c.slot0().block(at).call().await.context("slot0")?;
    let liquidity = c.liquidity().block(at).call().await.context("liquidity")?;
    let spacing: i32 = c
        .tickSpacing()
        .block(at)
        .call()
        .await
        .context("tickSpacing")?
        .as_i32();
    let tick: i32 = slot0.tick.as_i32();
    let word = tick.div_euclid(spacing).div_euclid(256);
    let words: Vec<i32> = (word - window_words..=word + window_words).collect();

    // Bitmaps and ticks are read in batches through Multicall3: one eth_call
    // per batch instead of one per tick, which matters on rate-limited plans.
    let bitmap_calls: Vec<Vec<u8>> = words
        .iter()
        .map(|&w| {
            IUniswapV3Pool::tickBitmapCall {
                wordPosition: w as i16,
            }
            .abi_encode()
        })
        .collect();
    let bitmaps = multicall_same_target(provider, address, at, bitmap_calls)
        .await
        .context("tickBitmap")?;
    let mut initialized = Vec::new();
    for (&w, data) in words.iter().zip(bitmaps) {
        let bm = IUniswapV3Pool::tickBitmapCall::abi_decode_returns(&data)
            .context("decoding tickBitmap")?;
        for bit in 0..256usize {
            if bm.bit(bit) {
                initialized.push((w * 256 + bit as i32) * spacing);
            }
        }
    }
    let tick_calls = initialized
        .iter()
        .map(|&t| {
            Ok(IUniswapV3Pool::ticksCall {
                tick: alloy::primitives::Signed::<24, 1>::try_from(t)?,
            }
            .abi_encode())
        })
        .collect::<Result<Vec<_>>>()?;
    let tick_data = multicall_same_target(provider, address, at, tick_calls)
        .await
        .context("ticks")?;
    let mut infos = Vec::with_capacity(initialized.len());
    for (&t, data) in initialized.iter().zip(tick_data) {
        let r = IUniswapV3Pool::ticksCall::abi_decode_returns(&data).context("decoding ticks")?;
        infos.push(Ok::<_, anyhow::Error>((
            t,
            TickInfo {
                liquidity_gross: r.liquidityGross,
                liquidity_net: r.liquidityNet,
            },
        )));
    }
    let mut ticks = BTreeMap::new();
    for r in infos {
        let (t, info) = r.context("ticks")?;
        if info.liquidity_gross > 0 {
            ticks.insert(t, info);
        }
    }
    Ok(V3State {
        sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
        tick,
        liquidity,
        tick_spacing: spacing,
        ticks,
        window_lo: (word - window_words) * 256 * spacing,
        window_hi: ((word + window_words) * 256 + 255) * spacing,
    })
}

/// Forget a pool's state, so that nothing can price it (it is not "live")
/// until it has been read again.
pub fn clear_state(pool: &mut Pool) {
    pool.reserve0 = U256::ZERO;
    pool.reserve1 = U256::ZERO;
    pool.v3 = None;
}

pub fn is_aerodrome(pool: &Pool) -> bool {
    matches!(
        pool.kind,
        PoolKind::AerodromeVolatile | PoolKind::AerodromeStable
    )
}

/// Read the current fee of every Aerodrome pool in `pools` (one batched call
/// per 400 pools). The factory can change a pool's own fee, which it
/// announces, and the default fees, which it does not.
pub async fn read_fees(
    provider: &DynProvider,
    cfg: &BaseConfig,
    pools: &[Pool],
    at: BlockId,
) -> Result<Vec<(usize, u32)>> {
    let mut of = Vec::new();
    let mut calls = Vec::new();
    for (i, p) in pools.iter().enumerate().filter(|(_, p)| is_aerodrome(p)) {
        let dex = cfg
            .dexes
            .iter()
            .find(|d| d.name == p.dex)
            .with_context(|| format!("no DEX called {}", p.dex))?;
        of.push(i);
        calls.push((
            dex.factory,
            IAerodromeFactory::getFeeCall {
                pool: p.address,
                stable: p.kind == PoolKind::AerodromeStable,
            }
            .abi_encode(),
        ));
    }
    let answers = multicall(provider, at, calls).await?;
    of.into_iter()
        .zip(answers)
        .map(|(i, r)| {
            let data = r.with_context(|| format!("getFee reverted for {}", pools[i].address))?;
            Ok((i, decode_fee(&data)?))
        })
        .collect()
}

/// An Aerodrome fee in basis points; anything at or above 100% is nonsense.
fn decode_fee(data: &[u8]) -> Result<u32> {
    let fee = U256::abi_decode(data).context("decoding getFee")?;
    u32::try_from(fee)
        .ok()
        .filter(|f| (*f as u64) < arb_core::amm::BPS)
        .with_context(|| format!("getFee returned {fee}"))
}

/// Rounds of reading before [`snapshot_all`] gives up on a pool.
const SNAPSHOT_ROUNDS: u32 = 2;

/// Snapshot many pools concurrently. Returns the pools that could not be
/// read, with the reason; their state is cleared, never left as it was.
pub async fn snapshot_all(
    provider: &DynProvider,
    pools: &mut [Pool],
    block: u64,
    window_words: i32,
) -> Vec<(usize, String)> {
    let total = pools.len();
    tracing::info!(pools = total, block, "reading pool state");
    let mut todo: Vec<usize> = (0..total).collect();
    let mut failed = Vec::new();
    for round in 1..=SNAPSHOT_ROUNDS {
        failed = snapshot_some(provider, pools, &todo, block, window_words).await;
        if failed.is_empty() || round == SNAPSHOT_ROUNDS {
            break;
        }
        todo = failed.iter().map(|(i, _)| *i).collect();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    for (i, why) in &failed {
        clear_state(&mut pools[*i]);
        tracing::warn!(pool = %pools[*i].address, error = %why, "pool state could not be read; pool not used");
    }
    failed
}

async fn snapshot_some(
    provider: &DynProvider,
    pools: &mut [Pool],
    which: &[usize],
    block: u64,
    window_words: i32,
) -> Vec<(usize, String)> {
    let total = which.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let done = &done;
    let todo: Vec<(usize, Pool)> = which.iter().map(|i| (*i, pools[*i].clone())).collect();
    let results: Vec<(usize, Result<Pool>)> = stream::iter(todo)
        .map(|(i, mut p)| async move {
            let r = snapshot_pool(provider, &mut p, block, window_words)
                .await
                .map(|_| p);
            let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n.is_multiple_of(10) || n == total {
                tracing::info!("pool state read: {n}/{total}");
            }
            (i, r)
        })
        .buffer_unordered(16)
        .collect()
        .await;
    let mut failed = Vec::new();
    for (i, r) in results {
        match r {
            Ok(p) => pools[i] = p,
            Err(e) => failed.push((i, format!("{e:#}"))),
        }
    }
    failed
}

#[cfg(test)]
mod rpc_limits_tests {
    use super::RpcLimits;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults_when_unset_or_blank() {
        assert_eq!(
            RpcLimits::from_lookup(lookup(&[])).unwrap(),
            RpcLimits::default()
        );
        assert_eq!(
            RpcLimits::from_lookup(lookup(&[("RPC_MAX_RPS", " ")])).unwrap(),
            RpcLimits::default()
        );
    }

    #[test]
    fn reads_values() {
        let l = RpcLimits::from_lookup(lookup(&[
            ("RPC_MAX_RPS", "10"),
            ("RPC_MAX_RETRIES", "20"),
            ("RPC_RETRY_BACKOFF_MS", "500"),
            ("RPC_COMPUTE_UNITS_PER_SEC", "300"),
        ]))
        .unwrap();
        assert_eq!(
            l,
            RpcLimits {
                max_rps: 10,
                max_retries: 20,
                backoff_ms: 500,
                compute_units_per_sec: 300,
                sub_buffer: super::DEFAULT_SUB_BUFFER,
            }
        );
    }

    #[test]
    fn rejects_bad_values() {
        assert!(RpcLimits::from_lookup(lookup(&[("RPC_MAX_RPS", "ten")])).is_err());
        assert!(RpcLimits::from_lookup(lookup(&[("RPC_MAX_RPS", "-1")])).is_err());
        assert!(RpcLimits::from_lookup(lookup(&[("RPC_COMPUTE_UNITS_PER_SEC", "0")])).is_err());
        assert!(RpcLimits::from_lookup(lookup(&[("SUB_BUFFER", "8")])).is_err());
        let l = RpcLimits::from_lookup(lookup(&[("SUB_BUFFER", "4096")])).unwrap();
        assert_eq!(l.sub_buffer, 4096);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Requests, HTTP messages, batches and retries are counted apart.
    #[tokio::test]
    async fn counts_calls_http_requests_batches_and_retries() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let served = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let n = served.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut got = Vec::new();
                let body = loop {
                    let mut buf = [0u8; 4096];
                    let k = s.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..k]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    if let Some((_, body)) = text.split_once("\r\n\r\n") {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
                            break v;
                        }
                    }
                };
                let answer = |r: &serde_json::Value| serde_json::json!({"jsonrpc": "2.0", "id": r["id"], "result": "0x1"});
                // The first request is refused, the rest are served.
                let (status, body) = match (n.fetch_add(1, Ordering::SeqCst), &body) {
                    (0, _) => ("429 Too Many Requests", serde_json::json!({})),
                    (_, serde_json::Value::Array(a)) => ("200 OK", a.iter().map(answer).collect()),
                    (_, r) => ("200 OK", answer(r)),
                };
                let body = body.to_string();
                let head = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                s.write_all((head + &body).as_bytes()).await.unwrap();
            }
        });
        let w = arb_core::health::HealthWriter::new(std::env::temp_dir(), "0", "test");
        let p = connect_http(&url, RequestCounter::Second(w.counters.clone())).unwrap();
        assert_eq!(p.get_block_number().await.unwrap(), 1);
        let mut batch = alloy::rpc::client::BatchRequest::new(p.client());
        let a = batch.add_call::<_, String>("eth_chainId", &()).unwrap();
        let b = batch.add_call::<_, String>("eth_blockNumber", &()).unwrap();
        batch.send().await.unwrap();
        a.await.unwrap();
        b.await.unwrap();
        let r = w.record("test");
        assert_eq!(served.load(Ordering::SeqCst), 3);
        assert_eq!(r.second_rpc_messages, 3);
        assert_eq!((r.second_rpc_requests, r.second_rpc_retries), (4, 1));
        assert_eq!(r.rpc_batches, 1);
        assert_eq!(r.second_rpc_methods["eth_blockNumber"], 3);
        assert_eq!(r.second_rpc_methods["eth_chainId"], 1);
        assert_eq!((r.rpc_requests, r.rpc_messages, r.rpc_retries), (0, 0, 0));
    }
}
