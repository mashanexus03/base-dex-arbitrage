//! The bot's whole event loop against a local Anvil running the real
//! Uniswap V2, Uniswap V3 and Aerodrome contracts, behind a proxy that can
//! lose headers and events, fail calls and lie. Not run by a plain
//! `cargo test`; CI runs them in their own job:
//!
//! ```text
//! anvil --chain-id 8453 &
//! cargo test -p arb-base -- --ignored anvil_ --test-threads=1
//! ```

use super::*;
use crate::bindings::{IArbExecutor, IUniswapV3Pool};
use crate::config::{IntegritySettings, Transport};
use crate::sim::BALANCER_VAULT;
use alloy::network::TransactionBuilder;
use alloy::providers::ProviderBuilder;
use alloy::rpc::types::TransactionRequest;
use alloy::sol;
use alloy::sol_types::{abi::TokenSeq, SolCall, SolType, SolValue};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

sol! {
    #[sol(rpc)]
    interface IQuoteWorld {
        event Created(address at);
        function create(bytes calldata code) external;
        function exec(address to, bytes calldata data) external;
        function swapV2(address pool, bool zfo, uint256 amt) external;
        function swapAero(address pool, bool zfo, uint256 amt) external;
        function swapV3(address pool, bool zfo, uint256 amt) external;
    }
    #[sol(rpc)]
    interface ISetup {
        function mint(address to, uint256 a) external;
        function mint(address to) external returns (uint256);
        function mint(address to, int24 lo, int24 hi, uint128 l, bytes calldata d) external;
        function createPair(address a, address b) external returns (address);
        function createPool(address a, address b, uint24 fee) external returns (address);
        function createPool(address a, address b, bool stable) external returns (address);
        function getPair(address a, address b) external view returns (address);
        function getPool(address a, address b, uint24 fee) external view returns (address);
        function getPool(address a, address b, bool stable) external view returns (address);
        function initialize(uint160 price) external;
        function setCustomFee(address pool, uint256 fee) external;
        function setFee(bool stable, uint256 fee) external;
        function balanceOf(address of) external view returns (uint256);
    }
}

fn code(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/real_pools")
        .join(format!("{name}.hex"));
    alloy::hex::decode(std::fs::read_to_string(p).unwrap().trim()).unwrap()
}

fn with_args<A: SolValue>(name: &str, args: A) -> Vec<u8>
where
    for<'a> <A::SolType as SolType>::Token<'a>: TokenSeq<'a>,
{
    let mut c = code(name);
    c.extend(args.abi_encode_params());
    c
}

/// `n` units of a token with `decimals` decimals.
fn units(n: u64, decimals: u32) -> U256 {
    U256::from(n) * U256::from(10).pow(U256::from(decimals))
}

fn anvil_ws() -> String {
    std::env::var("ANVIL_WS").unwrap_or_else(|_| "ws://127.0.0.1:8545".into())
}

/// Tokens and pools on the test chain: WETH (18 decimals), USDC (6), DAI (18).
struct World {
    p: DynProvider,
    from: Address,
    world: Address,
    aero_factory: Address,
    cfg: BaseConfig,
    v2: Address,
    v3: Address,
    volatile: Address,
    stable: Address,
    /// WETH is token0 of the WETH/USDC pools.
    weth_is_0: bool,
}

const V3_FEE: u32 = 500;

impl World {
    async fn new() -> World {
        let p = ProviderBuilder::new()
            .connect(&anvil_ws())
            .await
            .expect("start anvil first: anvil --chain-id 8453")
            .erased();
        let from = p.get_accounts().await.unwrap()[0];
        let mut w = World {
            from,
            world: Address::ZERO,
            aero_factory: Address::ZERO,
            v2: Address::ZERO,
            v3: Address::ZERO,
            volatile: Address::ZERO,
            stable: Address::ZERO,
            weth_is_0: false,
            cfg: toml::from_str("tokens = []\ndexes = []").unwrap(),
            p,
        };
        // The V3 quoter needs the real one, which does not use static calls.
        let mc = w.deploy(code("Multicall3")).await;
        let mc = w.p.get_code_at(mc).await.unwrap();
        w.set_code(discovery::MULTICALL3, mc.to_string()).await;
        let vault = w.deploy(code("MockVault")).await;
        let vault = w.p.get_code_at(vault).await.unwrap();
        w.set_code(BALANCER_VAULT, vault.to_string()).await;

        w.world = w.deploy(code("QuoteWorld")).await;
        let weth = w.deploy(with_args(
            "QuoteToken",
            ("WETH".to_string(), U256::from(18)),
        ));
        let weth = weth.await;
        let usdc = w.deploy(with_args("QuoteToken", ("USDC".to_string(), U256::from(6))));
        let usdc = usdc.await;
        let dai = w.deploy(with_args("QuoteToken", ("DAI".to_string(), U256::from(18))));
        let dai = dai.await;
        w.weth_is_0 = weth < usdc;

        let v2_factory = w.deploy(with_args("UniswapV2Factory", (w.world,))).await;
        let router = with_args("UniswapV2Router02", (v2_factory, weth));
        let router = w.deploy(router).await;
        // What the lender can lend, and what the bot's borrows are paid from.
        for (token, a) in [
            (weth, units(10_000, 18)),
            (usdc, units(30_000_000, 6)),
            (dai, units(30_000_000, 18)),
        ] {
            let mint = ISetup::mint_0Call {
                to: BALANCER_VAULT,
                a,
            };
            w.exec(token, mint).await;
        }
        w.exec(v2_factory, ISetup::createPairCall { a: weth, b: usdc })
            .await;
        let get = ISetup::new(v2_factory, &w.p);
        w.v2 = get.getPair(weth, usdc).call().await.unwrap();
        // 1 WETH = 3000 USDC everywhere, more or less.
        w.fund(
            w.v2,
            &[(weth, units(1_000, 18)), (usdc, units(3_000_000, 6))],
        )
        .await;

        w.exec(v2_factory, ISetup::createPairCall { a: weth, b: dai })
            .await;
        let weth_dai = get.getPair(weth, dai).call().await.unwrap();
        w.fund(
            weth_dai,
            &[(weth, units(100, 18)), (dai, units(300_000, 18))],
        )
        .await;

        let v3_factory = w.create(code("UniswapV3Factory")).await;
        let quoter = w.deploy(with_args("QuoterV2", (v3_factory, weth))).await;
        let fee = alloy::primitives::aliases::U24::from(V3_FEE);
        w.exec(
            v3_factory,
            ISetup::createPool_0Call {
                a: weth,
                b: usdc,
                fee,
            },
        )
        .await;
        let get = ISetup::new(v3_factory, &w.p);
        w.v3 = get.getPool_0(weth, usdc, fee).call().await.unwrap();
        let price = if w.weth_is_0 {
            3_030e6 / 1e18
        } else {
            1e18 / 3_030e6
        };
        let tick = (f64::ln(price) / f64::ln(1.0001)).round() as i32;
        let mid = tick.div_euclid(10) * 10;
        let sqrt = arb_core::v3::sqrt_ratio_at_tick(tick).unwrap();
        w.exec(w.v3, ISetup::initializeCall { price: sqrt.to() })
            .await;
        // Overlapping positions, so swaps cross ticks where liquidity changes.
        for (lo, hi, l) in [
            (-6000, 6000, 5 * 10u128.pow(16)),
            (-100, 100, 3 * 10u128.pow(16)),
            (-300, -50, 10u128.pow(16)),
            (40, 500, 2 * 10u128.pow(16)),
        ] {
            let t = |x: i32| alloy::primitives::aliases::I24::try_from(mid + x).unwrap();
            w.exec(
                w.v3,
                ISetup::mint_2Call {
                    to: w.world,
                    lo: t(lo),
                    hi: t(hi),
                    l,
                    d: Default::default(),
                },
            )
            .await;
        }

        let implementation = w.deploy(code("AerodromePool")).await;
        w.aero_factory = w
            .create(with_args("AerodromeFactory", (implementation,)))
            .await;
        let get = ISetup::new(w.aero_factory, &w.p);
        for (x, y, stable) in [(weth, usdc, false), (dai, usdc, true)] {
            w.exec(
                w.aero_factory,
                ISetup::createPool_1Call { a: x, b: y, stable },
            )
            .await;
            let at = get.getPool_1(x, y, stable).call().await.unwrap();
            if stable {
                w.stable = at;
                w.fund(at, &[(dai, units(500_000, 18)), (usdc, units(500_000, 6))])
                    .await;
                // Off balance, where the stable curve is not trivial.
                w.to_world(IQuoteWorld::swapAeroCall {
                    pool: at,
                    zfo: true,
                    amt: if dai < usdc {
                        units(60_000, 18)
                    } else {
                        units(60_000, 6)
                    },
                })
                .await;
            } else {
                w.volatile = at;
                w.fund(at, &[(weth, units(700, 18)), (usdc, units(2_090_000, 6))])
                    .await;
            }
        }

        w.cfg = toml::from_str(&format!(
            r#"
max_hops = 2
eval_debounce_ms = 5
v3_tick_window_words = 2
min_predicted_net_eth = 0.0
[filter]
min_liquidity_weth = 1.0
[[tokens]]
symbol = "WETH"
address = "{weth}"
borrowable = true
max_borrow = 50.0
[[tokens]]
symbol = "USDC"
address = "{usdc}"
[[tokens]]
symbol = "DAI"
address = "{dai}"
borrowable = true
max_borrow = 150000.0
[[dexes]]
name = "uniswap_v2"
kind = "uni_v2"
factory = "{v2_factory}"
fee_bps = 30
quoter = "{router}"
[[dexes]]
name = "uniswap_v3"
kind = "uni_v3"
factory = "{v3_factory}"
fee_tiers = [{V3_FEE}]
quoter = "{quoter}"
[[dexes]]
name = "aerodrome"
kind = "aerodrome"
factory = "{}"
"#,
            w.aero_factory
        ))
        .unwrap();
        w.cfg.validate().unwrap();
        w
    }

    async fn rpc(&self, method: &'static str, params: Value) -> Value {
        self.p
            .raw_request(method.into(), params)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    async fn set_code(&self, at: Address, code: String) {
        self.rpc("anvil_setCode", json!([at, code])).await;
    }

    async fn send(&self, tx: TransactionRequest) -> alloy::rpc::types::TransactionReceipt {
        // Alloy remembers the last nonce, which a re-org takes back.
        let nonce = self.p.get_transaction_count(self.from).await.unwrap();
        let tx = tx
            .with_from(self.from)
            .with_nonce(nonce)
            .with_gas_limit(12_000_000);
        let hash = *self.p.send_transaction(tx).await.unwrap().tx_hash();
        for _ in 0..500 {
            if let Some(r) = self.p.get_transaction_receipt(hash).await.unwrap() {
                assert!(r.status(), "transaction failed");
                return r;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no receipt");
    }

    async fn deploy(&self, code: Vec<u8>) -> Address {
        let tx = TransactionRequest::default().with_deploy_code(code);
        self.send(tx).await.contract_address.unwrap()
    }

    /// Deploy with the test world as the creator (it becomes the owner).
    async fn create(&self, code: Vec<u8>) -> Address {
        let call = IQuoteWorld::createCall { code: code.into() };
        let r = self.to_world(call).await;
        let log = r.decoded_log::<IQuoteWorld::Created>().unwrap();
        log.at
    }

    async fn to_world(&self, call: impl SolCall) -> alloy::rpc::types::TransactionReceipt {
        self.send(
            TransactionRequest::default()
                .with_to(self.world)
                .with_input(call.abi_encode()),
        )
        .await
    }

    async fn exec(&self, to: Address, call: impl SolCall) {
        let data = call.abi_encode().into();
        self.to_world(IQuoteWorld::execCall { to, data }).await;
    }

    /// Give a constant-product pool its first reserves.
    async fn fund(&self, pool: Address, amounts: &[(Address, U256)]) {
        for (token, a) in amounts {
            self.exec(*token, ISetup::mint_0Call { to: pool, a: *a })
                .await;
        }
        self.exec(pool, ISetup::mint_1Call { to: self.world }).await;
    }

    /// Sell `amt` WETH into a WETH/USDC pool, or buy with `amt` USDC.
    fn swap(&self, pool: Address, sell_weth: bool, amt: u64) -> TransactionRequest {
        let zfo = sell_weth == self.weth_is_0;
        let amt = units(amt, if sell_weth { 18 } else { 6 });
        let data = if pool == self.v3 {
            IQuoteWorld::swapV3Call { pool, zfo, amt }.abi_encode()
        } else if pool == self.v2 {
            IQuoteWorld::swapV2Call { pool, zfo, amt }.abi_encode()
        } else {
            IQuoteWorld::swapAeroCall { pool, zfo, amt }.abi_encode()
        };
        TransactionRequest::default()
            .with_from(self.from)
            .with_to(self.world)
            .with_input(data)
    }

    /// One swap in a block of its own on each WETH/USDC pool.
    async fn trade(&self, sell_weth: bool, weth: u64) {
        let amt = if sell_weth { weth } else { weth * 3000 };
        for pool in [self.v3, self.v2, self.volatile] {
            self.send(self.swap(pool, sell_weth, amt)).await;
        }
    }

    async fn mine(&self, n: u64) {
        self.rpc("anvil_mine", json!([format!("0x{n:x}")])).await;
    }

    /// The pools as the chain has them now.
    async fn truth(&self) -> Vec<Pool> {
        let tokens = discovery::load_tokens(&self.p, &self.cfg).await.unwrap();
        let mut pools = discovery::discover_pools(&self.p, &self.cfg, &tokens)
            .await
            .unwrap();
        let at = self.p.get_block_number().await.unwrap();
        for p in &mut pools {
            discovery::snapshot_pool(&self.p, p, at, 2).await.unwrap();
        }
        assert_eq!(pools.len(), 5);
        pools
    }

    /// The bot's copies must equal the chain, field by field.
    async fn assert_exact(&self, bot: &Mirror) {
        let truth = self.truth().await;
        assert_eq!(bot.pools.len(), truth.len());
        for t in &truth {
            let ours = &bot.pools[bot.index_of(t.address).unwrap()];
            let show = |p: &Pool| {
                let v3 = p.v3.as_ref().map(|s| {
                    let ticks: Vec<_> = s.ticks.iter().map(|(t, i)| (*t, *i)).collect();
                    (s.sqrt_price_x96, s.tick, s.liquidity, ticks)
                });
                format!("{} {} {} {v3:?}", p.fee, p.reserve0, p.reserve1)
            };
            assert_eq!(show(ours), show(t), "{} {}", t.dex, t.address);
        }
    }

    /// The executor's creation code as a Forge artifact, for shadow mode.
    fn artifact() -> PathBuf {
        let at = std::env::temp_dir().join(format!("arb-chain-tests-{}.json", std::process::id()));
        let hex = alloy::hex::encode(code("ArbExecutor"));
        std::fs::write(&at, json!({"bytecode": {"object": hex}}).to_string()).unwrap();
        at
    }
}

/// What the proxy in front of Anvil does wrong.
#[derive(Default)]
struct Faults {
    /// Headers to lose.
    drop_headers: u32,
    /// Pool events to lose.
    drop_logs: u32,
    /// No headers at all for now.
    silence_headers: bool,
    /// Fail this many `eth_call`s whose text contains this.
    fail: Option<(String, u32)>,
    chain_id: Option<u64>,
    /// Hold back `eth_call`s at `latest` (the submitter's final simulation)
    /// for as long as this is set.
    hold_final_call: bool,
    /// How many were held back.
    held: u32,
    /// Times every connection was dropped.
    cuts: u32,
    /// Requests seen, by method.
    requests: BTreeMap<String, u64>,
}

impl Faults {
    /// Transactions the bot broadcast.
    fn sent(&self) -> u64 {
        let n = self.requests.get("eth_sendRawTransaction");
        n.copied().unwrap_or(0)
    }
}

type Shared = Arc<Mutex<Faults>>;

/// A WebSocket proxy to Anvil.
async fn proxy() -> (String, Shared) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let faults = Shared::default();
    let shared = faults.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(relay(socket, shared.clone()));
        }
    });
    (url, faults)
}

async fn relay(socket: tokio::net::TcpStream, faults: Shared) {
    let bot = tokio_tungstenite::accept_async(socket).await.unwrap();
    let target = anvil_ws();
    let tcp = tokio::net::TcpStream::connect(target.trim_start_matches("ws://"))
        .await
        .unwrap();
    let (node, _) = tokio_tungstenite::client_async(&target, tcp).await.unwrap();
    let (mut to_bot, mut from_bot) = bot.split();
    let (mut to_node, mut from_node) = node.split();
    let cuts = faults.lock().unwrap().cuts;
    let mut beat = tokio::time::interval(Duration::from_millis(20));
    let mut held = Vec::new();
    loop {
        tokio::select! {
            _ = beat.tick() => {
                let (cut, release) = {
                    let f = faults.lock().unwrap();
                    (f.cuts > cuts, !f.hold_final_call)
                };
                if cut {
                    return; // dropping the sockets hangs up
                }
                if release {
                    for m in held.drain(..) {
                        if to_node.send(m).await.is_err() {
                            return;
                        }
                    }
                }
            }
            m = from_bot.next() => {
                let Some(Ok(m)) = m else { return };
                if m.to_text().is_ok_and(|t| t.contains("\"eth_call\"") && t.contains("\"latest\"")) {
                    let mut f = faults.lock().unwrap();
                    if f.hold_final_call {
                        f.held += 1;
                        held.push(m);
                        continue;
                    }
                }
                let answer = m.to_text().ok().and_then(|t| intercept(t, &faults));
                let sent = match answer {
                    Some(a) => to_bot.send(Message::text(a)).await,
                    None => to_node.send(m).await,
                };
                if sent.is_err() {
                    return;
                }
            }
            m = from_node.next() => {
                let Some(Ok(m)) = m else { return };
                if m.to_text().is_ok_and(|t| lost(t, &faults)) {
                    continue;
                }
                if to_bot.send(m).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Answer a request in the node's place, if a fault says so.
fn intercept(text: &str, faults: &Shared) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    let method = v["method"].as_str()?.to_string();
    let mut f = faults.lock().unwrap();
    *f.requests.entry(method.clone()).or_default() += 1;
    if let Some((_, n)) = f
        .fail
        .as_mut()
        .filter(|(what, n)| method == "eth_call" && *n > 0 && text.contains(what.as_str()))
    {
        *n -= 1;
        return Some(
            json!({"jsonrpc": "2.0", "id": v["id"], "error": {"code": -32000, "message": "made to fail"}})
                .to_string(),
        );
    }
    let id = f.chain_id.filter(|_| method == "eth_chainId")?;
    Some(json!({"jsonrpc": "2.0", "id": v["id"], "result": format!("0x{id:x}")}).to_string())
}

/// Should this message from the node get lost?
fn lost(text: &str, faults: &Shared) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let mut f = faults.lock().unwrap();
    let r = &v["params"]["result"];
    if r["parentHash"].is_string() {
        if f.drop_headers > 0 {
            f.drop_headers -= 1;
            return true;
        }
        return f.silence_headers;
    }
    if r["topics"].is_array() && f.drop_logs > 0 {
        f.drop_logs -= 1;
        return true;
    }
    false
}

/// How the second provider behaves.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Second {
    Honest,
    /// Reports another hash for every block.
    OtherChain,
    /// Accepts requests and never answers.
    Silent,
    /// Its head is this many blocks past the primary's.
    Ahead(u64),
    WrongNetwork,
    /// Stuck this many blocks behind: newer blocks do not exist for it.
    Stale(u64),
    /// Says no pool events happened.
    NoLogs,
    /// Leaves out one pool event of every answer.
    SomeLogs,
    /// Refuses to list pool events.
    LogsRefused,
    /// Answers with the block before the one asked for.
    OtherBlock,
    /// Says that no block exists.
    NoBlock,
    /// Block answers that make no sense.
    Garbage,
}

/// A second provider over HTTP: Anvil's answers, bent as told.
async fn second_provider() -> (String, Arc<Mutex<Second>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let mode = Arc::new(Mutex::new(Second::Honest));
    let shared = mode.clone();
    let node = ProviderBuilder::new()
        .connect(&anvil_ws())
        .await
        .unwrap()
        .erased();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (node, mode) = (node.clone(), shared.clone());
            tokio::spawn(async move {
                while let Some(body) = http_body(&mut socket).await {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let now = *mode.lock().unwrap();
                    if now == Second::Silent {
                        std::future::pending::<()>().await;
                    }
                    let method = v["method"].as_str().unwrap().to_string();
                    if (now, method.as_str()) == (Second::LogsRefused, "eth_getLogs") {
                        let error = json!({"code": -32600, "message": "range too large"});
                        let out = json!({"jsonrpc": "2.0", "id": v["id"], "error": error});
                        if reply(&mut socket, &out).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    let mut result: Value = node
                        .raw_request(method.clone().into(), v["params"].clone())
                        .await
                        .unwrap();
                    match (now, method.as_str()) {
                        (Second::OtherChain, "eth_getBlockByNumber") if !result.is_null() => {
                            result["hash"] = json!(B256::repeat_byte(0xbb));
                        }
                        (Second::Ahead(n), "eth_blockNumber") => {
                            let h: U256 = serde_json::from_value(result).unwrap();
                            result = json!(h + U256::from(n));
                        }
                        (Second::WrongNetwork, "eth_chainId") => result = json!("0x1"),
                        (Second::Stale(n), "eth_blockNumber") => {
                            let h: U256 = serde_json::from_value(result).unwrap();
                            result = json!(h.saturating_sub(U256::from(n)));
                        }
                        (Second::Stale(_) | Second::NoBlock, "eth_getBlockByNumber") => {
                            result = Value::Null;
                        }
                        (Second::NoLogs, "eth_getLogs") => result = json!([]),
                        (Second::SomeLogs, "eth_getLogs") => {
                            result.as_array_mut().unwrap().pop();
                        }
                        (Second::OtherBlock, "eth_getBlockByNumber") if !result.is_null() => {
                            result["hash"] = result["parentHash"].clone();
                        }
                        (Second::Garbage, "eth_getBlockByNumber") => {
                            result = json!({"number": "yes"});
                        }
                        _ => {}
                    }
                    let out = json!({"jsonrpc": "2.0", "id": v["id"], "result": result});
                    if reply(&mut socket, &out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, mode)
}

async fn reply(socket: &mut tokio::net::TcpStream, out: &Value) -> std::io::Result<()> {
    let out = out.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        out.len()
    );
    socket.write_all((head + &out).as_bytes()).await
}

async fn http_body(s: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut got = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&got[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))?
                .trim()
                .parse()
                .ok()?;
            if got.len() >= end + 4 + len {
                return Some(got[end + 4..end + 4 + len].to_vec());
            }
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        got.extend_from_slice(&chunk[..n]);
    }
}

/// Quick checks, so tests don't wait minutes.
fn quick() -> IntegritySettings {
    IntegritySettings {
        verify_interval: Duration::from_millis(500),
        verify_timeout: Duration::from_millis(300),
        verify_depth: 1,
        head_silence: Duration::from_secs(600),
        fee_refresh: Duration::from_secs(1),
        quote_check: Duration::ZERO,
        ..Default::default()
    }
}

/// One running session of the bot.
struct Bot {
    health: Arc<RunHealth>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<(Result<()>, SessionCache)>,
}

impl Bot {
    fn start(w: &World, url: &str, integrity: IntegritySettings, cache: SessionCache) -> Bot {
        let mut settings = super::tests::settings(1_000_000_000);
        settings.transport = Transport::Ws(url.to_string());
        settings.executor_artifact = World::artifact();
        settings.integrity = integrity;
        Bot::run(w.cfg.clone(), settings, None, cache)
    }

    fn run(
        cfg: BaseConfig,
        settings: Settings,
        breaker: Option<SharedBreaker>,
        cache: SessionCache,
    ) -> Bot {
        // `RUST_LOG=info` with `--nocapture` shows what the bot does.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
        let health = Arc::new(RunHealth::default());
        let counters = health.clone();
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut cache = cache;
            let dir = std::env::temp_dir().join(format!("arb-chain-{}", std::process::id()));
            let (a, _t1) = Journal::spawn(dir.clone(), "opportunities", 64);
            let (b, _t2) = Journal::spawn(dir.clone(), "blocks", 64);
            let (c, _t3) = Journal::spawn(dir, "quotes", 64);
            let r = session(
                &cfg,
                &settings,
                breaker,
                Default::default(),
                a,
                b,
                c,
                counters,
                stopped,
                &mut cache,
            )
            .await;
            (r, cache)
        });
        Bot { health, stop, task }
    }

    /// Start and wait until every pool is usable.
    async fn ready(w: &World, url: &str, integrity: IntegritySettings) -> Bot {
        let bot = Bot::start(w, url, integrity, SessionCache::default());
        // Aerodrome fees are read once the loop runs; the first pool update
        // after that is evaluated.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        w.mine(1).await;
        until("the bot to follow the chain", || {
            bot.get(|h| &h.head_block) > 0
        })
        .await;
        bot
    }

    fn get(&self, f: impl Fn(&RunHealth) -> &std::sync::atomic::AtomicU64) -> u64 {
        f(&self.health).load(Ordering::Relaxed)
    }

    /// Stop, and hand back what the bot kept for a next session.
    async fn stop(self) -> SessionCache {
        // Let events on their way arrive.
        tokio::time::sleep(Duration::from_millis(700)).await;
        self.stop.send(true).unwrap();
        let (r, cache) = self.end().await;
        r.unwrap();
        cache
    }

    async fn end(self) -> (Result<()>, SessionCache) {
        // `self.stop` lives until the task is done.
        tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .expect("the session should end")
            .unwrap()
    }
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let started = Instant::now();
    while !f() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited too long for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Repeat `step` until `done`.
async fn while_doing<F: std::future::Future<Output = ()>>(
    what: &str,
    step: impl Fn() -> F,
    mut done: impl FnMut() -> bool,
) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "waited too long for {what}"
        );
        step().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The kept pool copies, which must exist and equal the chain.
async fn assert_kept_exact(w: &World, cache: &SessionCache) {
    let kept = cache.resume.as_ref().expect("the state should be kept");
    assert!(kept.rs.blocked.is_empty(), "blocked: {:?}", kept.rs.blocked);
    w.assert_exact(&kept.mirror).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_quotes_match_the_exchanges() {
    let w = World::new().await;
    // Each quoter must name the factory our pools come from.
    let ids = quoter::identify(&w.p, &w.cfg).await.unwrap();
    assert!(ids.iter().all(|q| q.right()), "{ids:?}");
    assert!(ids.iter().any(|q| q.says.is_some()));
    let mut cfg = w.cfg.clone();
    for d in &mut cfg.dexes {
        d.factory = Address::repeat_byte(1);
    }
    let ids = quoter::identify(&w.p, &cfg).await.unwrap();
    assert!(ids.iter().all(|q| q.quoter.is_none() || !q.right()));
    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (sell, amt) in [(true, 3), (false, 20), (true, 60), (false, 9)] {
        w.trade(sell, amt).await;
        let pools = w.truth().await;
        let block = w.p.get_block_number().await.unwrap();
        let quotes: Vec<_> = pools
            .iter()
            .enumerate()
            .flat_map(|(i, p)| quoter::sample(i, p, 3))
            .collect();
        let asked = quotes.len();
        let checked = quoter::check(&w.p, &w.cfg, &pools, quotes, block)
            .await
            .unwrap();
        assert_eq!(checked.len(), asked);
        for c in &checked {
            let p = &pools[c.quote.pool];
            assert_eq!(c.off_ppm(), Some(0), "{} {c:?}", p.dex);
            let edges = p.v3.as_ref().map_or(0, |s| {
                let e = s.boundary_inputs(c.quote.zero_for_one, p.fee, 3);
                usize::from(e.contains(&c.quote.amount_in))
            });
            let n = counts.entry(format!("{} {:?}", p.dex, p.kind)).or_default();
            *n = (n.0 + 1, n.1 + edges);
        }
        // A wrong fee must be caught, on every kind of pool.
        let mut off = pools.clone();
        for p in &mut off {
            p.fee += 1;
        }
        let quotes: Vec<_> = off
            .iter()
            .enumerate()
            .flat_map(|(i, p)| quoter::sample(i, p, 1))
            .collect();
        let checked = quoter::check(&w.p, &w.cfg, &pools, quotes, block)
            .await
            .unwrap();
        for i in 0..off.len() {
            assert!(checked.iter().any(|c| c.quote.pool == i && !c.within(0)));
        }
    }
    println!("exact quotes (all, ending exactly on a tick): {counts:?}");
    assert_eq!(counts.len(), 4);
    assert!(counts["uniswap_v3 UniV3"].1 >= 16);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_healthy_run_is_exact_and_confirmed() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let (second, _) = second_provider().await;
    let bot = Bot::ready(
        &w,
        &url,
        IntegritySettings {
            verify_url: Some(second),
            quote_check: Duration::from_millis(500),
            ..quick()
        },
    )
    .await;
    for n in 1..=4 {
        w.trade(n % 2 == 0, 5 * n).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    while_doing(
        "agreement and quote checks",
        || w.trade_one(),
        || bot.get(|h| &h.second_checks) >= 2 && bot.get(|h| &h.quotes_checked) > 0,
    )
    .await;
    assert_eq!(bot.get(|h| &h.state_halts), 0);
    assert_eq!(bot.get(|h| &h.pools_invalidated), 0);
    assert_eq!(bot.get(|h| &h.quotes_wrong), 0);
    assert_eq!(bot.get(|h| &h.second_disagreements), 0);
    // Our own request count is what the node really got.
    let seen: u64 = {
        let f = faults.lock().unwrap();
        println!("requests by method: {:?}", f.requests);
        f.requests.values().sum()
    };
    assert_eq!(bot.get(|h| &h.rpc_requests), seen);
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_missing_blocks_halt_and_are_repaired() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let bot = Bot::ready(&w, &url, quick()).await;
    // Two blocks vanish: their headers and the V3 swap in one of them.
    {
        let mut f = faults.lock().unwrap();
        (f.drop_headers, f.drop_logs) = (2, 1);
    }
    w.send(w.swap(w.v3, true, 12)).await;
    w.mine(1).await;
    assert_eq!(bot.get(|h| &h.state_halts), 0);
    w.mine(1).await;
    until("the halt", || bot.get(|h| &h.state_halts) == 1).await;
    until("the repair", || bot.get(|h| &h.pools_resynced) >= 1).await;
    assert_eq!(bot.get(|h| &h.headers_skipped), 2);
    assert_eq!(bot.get(|h| &h.missed_events), 1);
    until("resuming", || bot.get(|h| &h.halted_ms) > 0).await;
    println!(
        "halted {} ms, pool re-read {} ms",
        bot.get(|h| &h.halted_ms),
        bot.get(|h| &h.resync_ms)
    );
    w.trade(false, 7).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// The WebSocket library re-makes a lost connection without telling the bot;
/// the jump in block numbers gives it away.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_dropped_connection_loses_nothing() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let bot = Bot::ready(&w, &url, quick()).await;
    // The last header before the cut arrives, its event does not.
    faults.lock().unwrap().drop_logs = 1;
    w.send(w.swap(w.v2, true, 5)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    faults.lock().unwrap().cuts += 1;
    w.trade(false, 8).await; // while nobody listens
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    w.trade(true, 3).await;
    until("the halt", || bot.get(|h| &h.state_halts) == 1).await;
    until("resuming", || bot.get(|h| &h.halted_ms) > 0).await;
    w.trade(true, 3).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_reorg_rereads_what_it_touched() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let bot = Bot::ready(&w, &url, quick()).await;
    w.send(w.swap(w.v3, true, 15)).await;
    w.send(w.swap(w.v2, true, 15)).await;
    w.mine(1).await;
    let head = w.p.get_block_number().await.unwrap();
    until("the head", || bot.get(|h| &h.head_block) == head).await;
    // The last three blocks are replaced by empty ones: both swaps vanish.
    w.rpc("anvil_reorg", json!([3, []])).await;
    w.mine(2).await;
    until("the re-org to be seen", || bot.get(|h| &h.reorgs) >= 1).await;
    until("the re-reads", || bot.get(|h| &h.pools_resynced) >= 2).await;
    assert!(bot.get(|h| &h.state_halts) >= 1);
    w.trade(false, 7).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_an_event_only_the_second_provider_saw_is_found() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let (second, _) = second_provider().await;
    let bot = Bot::ready(
        &w,
        &url,
        IntegritySettings {
            verify_url: Some(second),
            ..quick()
        },
    )
    .await;
    // Every header arrives, but one pool event does not.
    faults.lock().unwrap().drop_logs = 1;
    w.send(w.swap(w.volatile, true, 11)).await;
    w.mine(3).await;
    until("the comparison to find it", || {
        bot.get(|h| &h.missed_events) == 1
    })
    .await;
    until("the re-read", || bot.get(|h| &h.pools_resynced) >= 1).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_provider_disagreement_halts_until_they_agree() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let (second, mode) = second_provider().await;
    let integrity = IntegritySettings {
        verify_url: Some(second),
        ..quick()
    };
    let bot = Bot::ready(&w, &url, integrity).await;
    let mut halts = 0;
    for bad in [Second::OtherChain, Second::Ahead(1_000)] {
        *mode.lock().unwrap() = bad;
        w.mine(2).await;
        halts += 1;
        until("the halt", || bot.get(|h| &h.state_halts) == halts).await;
        // Nothing is evaluated meanwhile, though events keep coming.
        let before = bot.get(|h| &h.evals_skipped_halted);
        w.trade(true, 4).await;
        w.mine(1).await;
        until("evaluations to be put off", || {
            bot.get(|h| &h.evals_skipped_halted) > before
        })
        .await;
        *mode.lock().unwrap() = Second::Honest;
        let halted = bot.get(|h| &h.halted_ms);
        while_doing(
            "resuming",
            || w.mine(2),
            || bot.get(|h| &h.halted_ms) > halted,
        )
        .await;
    }
    // Silence is counted but does not stop shadow mode.
    *mode.lock().unwrap() = Second::Silent;
    w.mine(2).await;
    until("a timeout", || bot.get(|h| &h.second_no_answer) >= 1).await;
    assert_eq!(bot.get(|h| &h.state_halts), halts);
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// A second provider that left out pool events (all, or one) puts the pools
/// in doubt; they stay out of use until the primary was read again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_pools_with_unconfirmed_events_stay_out_until_reread() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let (second, mode) = second_provider().await;
    let integrity = IntegritySettings {
        verify_url: Some(second),
        ..quick()
    };
    let bot = Bot::ready(&w, &url, integrity).await;
    let mut reread = 0;
    for bad in [Second::NoLogs, Second::SomeLogs] {
        // The re-read (slot0 of the V3 pool) can't succeed yet either.
        faults.lock().unwrap().fail = Some(("3850c7bd".into(), u32::MAX));
        *mode.lock().unwrap() = bad;
        let doubted = bot.get(|h| &h.pools_invalidated);
        w.send(w.swap(w.v3, true, 6)).await;
        w.mine(2).await;
        until("the doubt", || bot.get(|h| &h.pools_invalidated) > doubted).await;
        *mode.lock().unwrap() = Second::Honest;
        // Its routes are not priced, whatever else the providers agree on.
        for _ in 0..5 {
            let skipped = bot.get(|h| &h.routes_skipped_untrusted);
            w.trade_one().await;
            until("routes to be skipped", || {
                bot.get(|h| &h.routes_skipped_untrusted) > skipped
            })
            .await;
        }
        assert_eq!(bot.get(|h| &h.pools_resynced), reread, "{bad:?}");
        faults.lock().unwrap().fail = None;
        until("the re-read", || bot.get(|h| &h.pools_resynced) > reread).await;
        reread = bot.get(|h| &h.pools_resynced);
    }
    assert_eq!(bot.get(|h| &h.missed_events), 2);
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// After a disagreement, only two full agreements in a row lift the halt:
/// not silence, a stale answer, no block or nonsense.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_only_agreement_lifts_a_disagreement() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let (second, mode) = second_provider().await;
    let integrity = IntegritySettings {
        verify_url: Some(second),
        ..quick()
    };
    let bot = Bot::ready(&w, &url, integrity).await;
    // The hash of another block is a disagreement too.
    *mode.lock().unwrap() = Second::OtherBlock;
    while_doing(
        "the halt",
        || w.mine(1),
        || bot.get(|h| &h.state_halts) == 1,
    )
    .await;
    for unhelpful in [
        Second::Silent,
        Second::Stale(50),
        Second::NoBlock,
        Second::Garbage,
    ] {
        *mode.lock().unwrap() = unhelpful;
        let answers = bot.get(|h| &h.second_no_answer);
        while_doing(
            "two useless answers",
            || w.trade_one(),
            || bot.get(|h| &h.second_no_answer) >= answers + 2,
        )
        .await;
        assert_eq!(bot.get(|h| &h.halted_ms), 0, "resumed after {unhelpful:?}");
    }
    let skipped = bot.get(|h| &h.evals_skipped_halted);
    assert!(skipped > 0);
    let agreed = bot.get(|h| &h.second_checks);
    *mode.lock().unwrap() = Second::Honest;
    while_doing("resuming", || w.mine(2), || bot.get(|h| &h.halted_ms) > 0).await;
    assert!(bot.get(|h| &h.second_checks) >= agreed + 2);
    assert_eq!(bot.get(|h| &h.state_halts), 1);
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// The providers agree on blocks again, but nobody can say which events were
/// missed: the bot starts over and reads every pool.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_agreement_without_events_rereads_everything() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let (second, mode) = second_provider().await;
    let integrity = IntegritySettings {
        verify_url: Some(second),
        ..quick()
    };
    let bot = Bot::ready(&w, &url, integrity).await;
    *mode.lock().unwrap() = Second::OtherChain;
    while_doing(
        "the halt",
        || w.mine(1),
        || bot.get(|h| &h.state_halts) == 1,
    )
    .await;
    *mode.lock().unwrap() = Second::LogsRefused;
    while_doing("the end", || w.mine(1), || bot.task.is_finished()).await;
    let halted = bot.health.halted_ms.load(Ordering::Relaxed);
    let (r, cache) = bot.end().await;
    let e = r.unwrap_err().to_string();
    assert!(e.contains("could not be compared"), "{e}");
    assert_eq!(halted, 0, "never resumed");
    assert!(cache.resume.is_none(), "no old pool copy is kept");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_silent_headers_halt_then_reconnect() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let bot = Bot::ready(
        &w,
        &url,
        IntegritySettings {
            head_silence: Duration::from_secs(3),
            ..quick()
        },
    )
    .await;
    faults.lock().unwrap().silence_headers = true;
    // Events keep arriving; the headers of their blocks do not.
    for _ in 0..3 {
        w.trade(true, 2).await;
    }
    until("the halt", || bot.get(|h| &h.state_halts) == 1).await;
    let (r, cache) = bot.end().await;
    assert!(r.unwrap_err().to_string().contains("no block header"));
    faults.lock().unwrap().silence_headers = false;

    // The next session picks up from the kept state without reading pools.
    w.trade(false, 6).await;
    let bot = Bot::start(&w, &url, quick(), cache);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    w.trade(true, 3).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_reconnect_catches_up_with_few_requests() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let bot = Bot::ready(&w, &url, quick()).await;
    let first = bot.get(|h| &h.rpc_requests);
    let cache = bot.stop().await;
    // Swaps while nobody listens.
    w.trade(true, 9).await;
    w.trade(false, 2).await;
    let bot = Bot::start(&w, &url, quick(), cache);
    until("the session", || bot.get(|h| &h.rpc_requests) > 0).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let again = bot.get(|h| &h.rpc_requests);
    println!("requests: first start {first}, reconnect {again}");
    assert_eq!(bot.get(|h| &h.pools_invalidated), 0);
    assert!(again < first, "{again} >= {first}");
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// The defect found in the audit: the second startup read of a pool fails and
/// the bot goes on with the state of the first.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_failed_startup_read_leaves_no_stale_pool() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let old = w.truth().await;
    w.trade(true, 25).await;
    let p = discovery::connect(&Transport::Ws(url.clone()), RequestCounter::Off)
        .await
        .unwrap();
    let at = p.get_block_number().await.unwrap();
    let fail = |n| {
        let who = alloy::hex::encode(w.v3);
        faults.lock().unwrap().fail = Some((who, n));
    };
    let mut pools = old.clone();
    fail(1_000);
    let failed = discovery::snapshot_all(&p, &mut pools, at, 2).await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    let bad = &pools[failed[0].0];
    assert_eq!(bad.address, w.v3);
    assert!(!bad.is_live(), "the old state must be gone");

    // In a session: a full read at startup fails for that pool, then works.
    fail(0);
    let bot = Bot::ready(&w, &url, quick()).await;
    let mut cache = bot.stop().await;
    cache.resume = None;
    fail(1_000);
    let bot = Bot::start(&w, &url, quick(), cache);
    until("the pool to be given up on", || {
        bot.get(|h| &h.pools_invalidated) == 1
    })
    .await;
    fail(0);
    until("its re-read", || bot.get(|h| &h.pools_resynced) == 1).await;
    w.trade(false, 3).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_aerodrome_fee_changes_are_used() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    let bot = Bot::ready(&w, &url, quick()).await;
    // Announced by an event.
    let fee = U256::from(77);
    let pool = w.volatile;
    w.exec(w.aero_factory, ISetup::setCustomFeeCall { pool, fee })
        .await;
    until("the custom fee", || bot.get(|h| &h.aero_fee_changes) == 1).await;
    // A new default fee has no event: only the regular read finds it.
    let (stable, fee) = (true, U256::from(9));
    w.exec(w.aero_factory, ISetup::setFeeCall { stable, fee })
        .await;
    until("the default fee", || bot.get(|h| &h.aero_fee_changes) == 2).await;

    // Fees that can no longer be read: Aerodrome pools are not used.
    let selector = "cc56b2c5"; // getFee(address,bool)
    faults.lock().unwrap().fail = Some((selector.into(), 1_000));
    tokio::time::sleep(Duration::from_millis(6_500)).await;
    let before = bot.get(|h| &h.routes_skipped_untrusted);
    w.trade(true, 6).await;
    until("routes to be skipped", || {
        bot.get(|h| &h.routes_skipped_untrusted) > before
    })
    .await;
    faults.lock().unwrap().fail = None;
    tokio::time::sleep(Duration::from_millis(6_000)).await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
    let kept = &cache.resume.as_ref().unwrap().mirror;
    let fee = |a| kept.pools[kept.index_of(a).unwrap()].fee;
    assert_eq!((fee(w.volatile), fee(w.stable)), (77, 9));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_a_wrong_quote_quarantines_the_pool() {
    let w = World::new().await;
    let (url, _) = proxy().await;
    let bot = Bot::ready(
        &w,
        &url,
        IntegritySettings {
            quote_check: Duration::from_millis(300),
            ..quick()
        },
    )
    .await;
    // The pool's price changes without any event: only a quote can tell.
    let slot = IUniswapV3Pool::new(w.v3, &w.p)
        .slot0()
        .call()
        .await
        .unwrap();
    let slot0 = w.p.get_storage_at(w.v3, U256::ZERO).await.unwrap();
    let moved = slot0 - U256::from(slot.sqrtPriceX96) / U256::from(100_000_000);
    w.rpc(
        "anvil_setStorageAt",
        json!([w.v3, "0x0", B256::from(moved)]),
    )
    .await;
    while_doing(
        "the wrong quote",
        || w.trade_one(),
        || bot.get(|h| &h.quotes_wrong) > 0,
    )
    .await;
    until("the re-read", || bot.get(|h| &h.pools_resynced) > 0).await;
    let checked = bot.get(|h| &h.quotes_checked);
    while_doing(
        "quotes to match again",
        || w.trade_one(),
        || bot.get(|h| &h.quotes_checked) > checked + 40,
    )
    .await;
    let cache = bot.stop().await;
    assert_kept_exact(&w, &cache).await;
}

/// Lopsided, tiny and huge stable pools: Aerodrome's contract refuses some
/// sizes there (its own arithmetic overflows). We must refuse exactly those.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_stable_pools_refuse_what_the_contract_refuses() {
    let w = World::new().await;
    let truth = w.truth().await;
    let real = truth.iter().find(|p| p.address == w.stable).unwrap();
    for (slot, v) in [(20, real.reserve0), (21, real.reserve1)] {
        let got = w.p.get_storage_at(w.stable, U256::from(slot)).await;
        assert_eq!(got.unwrap(), v, "reserve slots");
    }
    let mut seed = 11u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let (mut answered, mut refused) = (0, 0);
    for _ in 0..1_000 {
        let size = 10f64.powf(random() * 8.0 - 1.0);
        let ratio = 10f64.powf(random() * 14.0 - 7.0);
        let raw = |x: f64, decimals: u8| U256::from((x * 10f64.powi(decimals.into())) as u128);
        let mut p = real.clone();
        p.reserve0 = raw(size, p.decimals0);
        p.reserve1 = raw(size * ratio, p.decimals1);
        for (slot, v) in [(20, p.reserve0), (21, p.reserve1)] {
            let slot = U256::from(slot);
            w.rpc("anvil_setStorageAt", json!([w.stable, slot, B256::from(v)]))
                .await;
        }
        w.rpc("anvil_mine", json!([1])).await;
        let block = w.p.get_block_number().await.unwrap();
        let quotes = quoter::sample(0, &p, 1);
        let pools = [p];
        for c in quoter::check(&w.p, &w.cfg, &pools, quotes, block)
            .await
            .unwrap()
        {
            assert!(
                c.within(0),
                "{} {} {c:?}",
                pools[0].reserve0,
                pools[0].reserve1
            );
            if c.both_refuse() {
                refused += 1;
            } else {
                answered += 1;
            }
        }
    }
    println!("{answered} quotes equal, {refused} refused by both");
    assert!(answered > 3_000 && refused > 100);
}

/// Where the tiny differences in `anvil_a_wrong_quote_quarantines_the_pool`
/// come from: only the price the test changed behind the bot's back. With that
/// one number corrected every quote is exact again, so rounding, ticks, fees
/// and quote parameters are ruled out.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_tiny_v3_differences_are_only_the_injected_price() {
    // Which token comes first depends on the addresses: do both.
    let mut done = [false; 2];
    for _ in 0..40 {
        let w = World::new().await;
        let seen = &mut done[usize::from(w.weth_is_0)];
        if !std::mem::replace(seen, true) {
            injected_price_explains_all(&w).await;
        }
        if done == [true; 2] {
            return;
        }
    }
    panic!("only one token order in 40 worlds");
}

async fn injected_price_explains_all(w: &World) {
    w.trade(true, 7).await;
    let stale = w.truth().await;
    let i = stale.iter().position(|p| p.address == w.v3).unwrap();
    let old = stale[i].v3.clone().unwrap();
    let slot0 = w.p.get_storage_at(w.v3, U256::ZERO).await.unwrap();
    let moved = slot0 - old.sqrt_price_x96 / U256::from(100_000_000);
    w.rpc(
        "anvil_setStorageAt",
        json!([w.v3, "0x0", B256::from(moved)]),
    )
    .await;
    w.rpc("anvil_mine", json!([1])).await;
    let truth = w.truth().await;
    let new = truth[i].v3.clone().unwrap();
    assert_ne!(old.sqrt_price_x96, new.sqrt_price_x96);
    assert_eq!((old.tick, old.liquidity), (new.tick, new.liquidity));
    assert_eq!(stale[i].fee, truth[i].fee);
    let block = w.p.get_block_number().await.unwrap();
    // The same inputs for both, so only our side changes.
    let amounts = quoter::sample(i, &stale[i], 3);
    let ask = |pools: Vec<Pool>| {
        let quotes: Vec<_> = amounts
            .iter()
            .map(|q| quoter::Quote {
                ours: pools[i].amount_out(q.zero_for_one, q.amount_in),
                ..q.clone()
            })
            .collect();
        let (p, cfg) = (w.p.clone(), w.cfg.clone());
        async move {
            quoter::check(&p, &cfg, &pools, quotes, block)
                .await
                .unwrap()
        }
    };
    let off = ask(stale.clone()).await;
    let wrong = off.iter().filter(|c| !c.within(0)).count();
    let worst = off.iter().filter_map(|c| c.off_ppm()).max();
    assert!(
        worst <= Some(1),
        "a hundred-millionth of price: {worst:?} ppm"
    );
    assert!(wrong > 0);
    let mut fixed = stale;
    fixed[i].v3.as_mut().unwrap().sqrt_price_x96 = new.sqrt_price_x96;
    let right = ask(fixed).await;
    // The largest sizes no longer fit the altered pool. Either they are more
    // than it can fill: the quoter then answers for a part and we refuse (0),
    // on purpose. Or it would owe more than it holds, as no token moved with
    // the price, and the quoter reverts. Neither is a number to compare.
    let most = new
        .boundary_inputs(true, truth[i].fee, 1_000)
        .pop()
        .unwrap();
    let mut held = Vec::new();
    for t in [truth[i].token1, truth[i].token0] {
        let t = ISetup::new(t, &w.p);
        held.push(t.balanceOf(w.v3).call().await.unwrap());
    }
    let (mut exact, mut unfit) = (0, 0);
    for c in &right {
        let zfo = c.quote.zero_for_one;
        match c.chain {
            None => {
                assert!(c.quote.ours > held[usize::from(!zfo)], "{c:?}");
                unfit += 1;
            }
            Some(_) if zfo && c.quote.amount_in > most => {
                assert!(c.quote.ours.is_zero(), "{c:?}");
                unfit += 1;
            }
            Some(_) => {
                assert_eq!(c.off_ppm(), Some(0), "{c:?}");
                exact += 1;
            }
        }
    }
    assert!(exact >= 20 && unfit <= 2, "{exact} {unfit}");
    println!(
        "WETH first {}: {wrong} of {} quotes differed or failed; with the chain's price {exact} exact, {unfit} do not fit the pool",
        w.weth_is_0,
        off.len()
    );
}

impl World {
    /// Open a price gap worth trading, back and forth.
    async fn gap(&self) {
        let nonce = self.p.get_transaction_count(self.from).await.unwrap();
        self.send(self.swap(self.v2, nonce % 2 == 0, 40)).await;
    }

    async fn trade_one(&self) {
        self.send(self.swap(self.v2, true, 1)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_the_wrong_network_stops_the_bot() {
    let w = World::new().await;
    let (url, faults) = proxy().await;
    faults.lock().unwrap().chain_id = Some(1);
    let bot = Bot::start(&w, &url, quick(), SessionCache::default());
    let e = bot.end().await.0.unwrap_err();
    assert!(e.downcast_ref::<IdentityError>().is_some(), "{e:#}");
    faults.lock().unwrap().chain_id = None;

    let (second, mode) = second_provider().await;
    *mode.lock().unwrap() = Second::WrongNetwork;
    let integrity = IntegritySettings {
        verify_url: Some(second),
        ..quick()
    };
    let bot = Bot::start(&w, &url, integrity, SessionCache::default());
    let e = bot.end().await.0.unwrap_err();
    assert!(e.downcast_ref::<IdentityError>().is_some(), "{e:#}");
}

/// Our executor on the test chain, and the Forge artifact that describes it.
async fn deploy_executor(w: &World, owner: Address) -> (Address, PathBuf) {
    let deploy = |owner: Address, vault: Address| async move {
        let at = w.deploy(with_args("ArbExecutor", (owner, vault))).await;
        (at, w.p.get_code_at(at).await.unwrap().to_vec())
    };
    let (ours, real) = deploy(owner, BALANCER_VAULT).await;
    let (_, blank) = deploy(Address::repeat_byte(0xff), Address::repeat_byte(0xff)).await;
    // The Forge artifact lists where owner and vault go; find them here.
    let mut refs = Vec::new();
    let mut i = 0;
    while i < blank.len() {
        if blank[i..].starts_with(&[0xff; 20]) {
            refs.push(json!({"start": i - 12, "length": 32}));
            i += 20;
        }
        i += 1;
    }
    assert!(refs.len() >= 2);
    let artifact = std::env::temp_dir().join(format!("arb-identity-{}.json", std::process::id()));
    let json = json!({"deployedBytecode": {
        "object": alloy::hex::encode(&real), "immutableReferences": {"1": refs}
    }});
    std::fs::write(&artifact, json.to_string()).unwrap();
    (ours, artifact)
}

/// A bot in live mode on the test chain, with a key made up on the spot.
async fn live_bot(w: &World, max_age: Duration) -> (Bot, Shared, Arc<Mutex<Second>>) {
    let signer = alloy::signers::local::PrivateKeySigner::random();
    let ten = format!("0x{:x}", units(10, 18));
    w.rpc("anvil_setBalance", json!([signer.address(), ten]))
        .await;
    let (executor, artifact) = deploy_executor(w, signer.address()).await;
    // Base's fee oracle: always answers 1 wei.
    let oracle = "0x600160005260206000f3".to_string();
    w.set_code(crate::sim::GAS_PRICE_ORACLE, oracle).await;

    let (url, faults) = proxy().await;
    let (second, mode) = second_provider().await;
    let mut settings = super::tests::settings(1_000_000_000);
    settings.transport = Transport::Ws(url);
    settings.mode = Mode::Live;
    settings.executor_artifact = artifact;
    settings.executor_address = Some(executor);
    settings.private_key = Some(alloy::hex::encode(signer.to_bytes()));
    settings.live.final_sim_timeout = Duration::from_secs(25);
    settings.live.max_candidate_age_blocks = 1_000;
    settings.breaker.daily_gas_budget_wei = 10u128.pow(18);
    settings.integrity = IntegritySettings {
        verify_url: Some(second),
        verify_max_age: max_age,
        ..quick()
    };
    let state = std::env::temp_dir().join(format!("arb-live-{}.json", signer.address()));
    let today = arb_core::guard::utc_day(chrono::Utc::now());
    arb_core::guard::PersistentBreaker::init(&state, today).unwrap();
    let breaker = arb_core::guard::PersistentBreaker::open(&state, settings.breaker, today);
    let breaker = Arc::new(Mutex::new(breaker.unwrap()));
    let bot = Bot::run(
        w.cfg.clone(),
        settings,
        Some(breaker),
        SessionCache::default(),
    );
    // Live mode starts halted, until the second provider has agreed.
    assert_eq!(faults.lock().unwrap().sent(), 0);
    while_doing(
        "the first agreement",
        || w.mine(2),
        || bot.get(|h| &h.halted_ms) > 0,
    )
    .await;
    (bot, faults, mode)
}

/// The sending path end to end, with a throwaway key on the test chain: a
/// trade that passed every check waits for its final simulation when the
/// providers start to disagree. It must never be broadcast.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_an_approved_trade_is_not_sent_once_providers_disagree() {
    let w = World::new().await;
    let (bot, faults, mode) = live_bot(&w, Duration::from_secs(120)).await;
    let sent = || faults.lock().unwrap().sent();
    // A price gap is found, checked and traded: the path works.
    while_doing("a trade", || w.gap(), || sent() > 0).await;
    until("its receipt", || {
        faults
            .lock()
            .unwrap()
            .requests
            .contains_key("eth_getTransactionReceipt")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // The next one passes its checks and waits for its final simulation...
    faults.lock().unwrap().hold_final_call = true;
    while_doing(
        "an approved trade",
        || w.gap(),
        || faults.lock().unwrap().held > 0,
    )
    .await;
    let before = (sent(), bot.get(|h| &h.candidates_rejected_stale));
    // ...while the providers begin to disagree.
    let halts = bot.get(|h| &h.state_halts);
    *mode.lock().unwrap() = Second::OtherChain;
    while_doing(
        "the halt",
        || w.mine(1),
        || bot.get(|h| &h.state_halts) > halts,
    )
    .await;
    faults.lock().unwrap().hold_final_call = false;
    until("the trade to be dropped", || {
        bot.get(|h| &h.candidates_rejected_stale) > before.1
    })
    .await;
    // Nor does anything else leave while they disagree.
    for _ in 0..5 {
        w.gap().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(sent(), before.0, "sent during the disagreement");

    // Agreement again: trading resumes, with new work.
    *mode.lock().unwrap() = Second::Honest;
    while_doing("a trade after the halt", || w.gap(), || sent() > before.0).await;
    bot.stop().await;
}

/// Live mode needs the second provider: when it only times out, trading
/// stops after VERIFY_MAX_AGE_S and resumes with its first good answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_live_mode_stops_when_the_second_provider_keeps_timing_out() {
    let w = World::new().await;
    let (bot, faults, mode) = live_bot(&w, Duration::from_secs(4)).await;
    let sent = || faults.lock().unwrap().sent();
    while_doing("a trade", || w.gap(), || sent() > 0).await;
    let (halts, silent) = (
        bot.get(|h| &h.state_halts),
        bot.get(|h| &h.second_no_answer),
    );
    *mode.lock().unwrap() = Second::Silent;
    while_doing(
        "the halt",
        || w.mine(1),
        || bot.get(|h| &h.state_halts) > halts,
    )
    .await;
    assert!(bot.get(|h| &h.second_no_answer) >= silent + 2, "repeated");
    // A send that left just before may still be on its way to the node.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = sent();
    for _ in 0..10 {
        w.gap().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(sent(), before, "sent without confirmation");
    *mode.lock().unwrap() = Second::Honest;
    while_doing("a trade after the halt", || w.gap(), || sent() > before).await;
    bot.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a local anvil"]
async fn anvil_only_our_executor_is_accepted() {
    let w = World::new().await;
    let (ours, artifact) = deploy_executor(&w, w.from).await;

    let check = |at: Address| verify::check_executor(&w.p, at, &artifact);
    check(ours).await.unwrap();
    assert_eq!(
        IArbExecutor::new(ours, &w.p).owner().call().await.unwrap(),
        w.from
    );
    let other_vault = w.deploy(with_args("ArbExecutor", (w.from, w.world))).await;
    for (at, why) in [
        (w.from, "no contract"),
        (w.world, "not the ArbExecutor"),
        (other_vault, "it borrows from"),
    ] {
        let e = check(at).await.unwrap_err();
        assert!(e.downcast_ref::<IdentityError>().is_some());
        assert!(e.to_string().contains(why), "{e}");
    }
}
