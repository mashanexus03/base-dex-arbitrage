//! Runs the executor contract locally in revm (`SIM_BACKEND=revm|hybrid`).
//!
//! The contract, the pools, the tokens and the Balancer vault are the real
//! bytecode. State comes from [`crate::state_cache`]: a background download
//! plus the candidate's own pool copies. A simulation makes no network call;
//! if it needs anything that isn't loaded it returns
//! [`LocalResult::NotReady`], and the missing piece is loaded afterwards.
//!
//! What this can't see: a pool copy that is itself out of date (revm reads
//! the same mirror as our math). The drift check and the price pins cover that.

use crate::pins::PinBook;
use crate::sim::{SimOutcome, BALANCER_VAULT};
use crate::state_cache::{self as cache, BalanceMap, BaseState, Need, SlotIndex, View};
use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, TxKind, U256};
use alloy::providers::{DynProvider, Provider};
use anyhow::{Context as _, Result};
use arb_core::amm::{Pool, PoolKind};
use arb_core::health::RunHealth;
use revm::context::result::{EVMError, ExecutionResult};
use revm::context::TxEnv;
use revm::primitives::hardfork::SpecId;
use revm::{Context, ExecuteEvm, MainBuilder, MainContext};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Gas allowed for one local run (3 hops use about 450K).
const LOCAL_GAS_LIMIT: u64 = 5_000_000;
/// Rounds of "run, download what was missing" before giving up on a route.
const MAX_WARM_ROUNDS: usize = 150;
/// Probes run with the clock this far ahead (seconds): pools read more state
/// when time has passed since their last trade (V2 price counters, V3 and
/// Aerodrome observations, the latter after 30 minutes), and all of it must
/// be loaded before a real trade needs it.
const PROBE_CLOCK_AHEAD: u64 = 3600;
/// State not re-read for this many refresh periods is not used.
const MAX_MISSED_REFRESHES: u32 = 5;
/// Pause before retrying a failed first load.
const LOAD_RETRY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalResult {
    Pass,
    Revert(String),
    /// The local state is incomplete for this route; nothing is known about it.
    NotReady(String),
}

#[derive(Debug, Clone)]
pub struct LocalOutcome {
    pub result: LocalResult,
    /// Gross profit returned by the executor.
    pub profit: U256,
    /// Gas paid for (after refunds).
    pub gas_used: u64,
    /// Gas needed at the peak (before refunds): what a gas limit must cover.
    pub gas_needed: u64,
    pub micros: f64,
}

impl LocalOutcome {
    pub fn passed(&self) -> bool {
        self.result == LocalResult::Pass
    }

    /// In the shape the rest of the pipeline uses.
    pub fn as_sim(&self) -> SimOutcome {
        SimOutcome {
            ok: self.passed(),
            profit: self.profit,
            gas_used: self.passed().then_some(self.gas_used),
            error: match &self.result {
                LocalResult::Pass => None,
                LocalResult::Revert(e) | LocalResult::NotReady(e) => Some(e.clone()),
            },
            answered: !matches!(self.result, LocalResult::NotReady(_)),
        }
    }
}

/// Block fields a simulation runs with.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlockInfo {
    pub number: u64,
    pub timestamp: u64,
}

fn call(
    view: View<'_>,
    from: Address,
    to: Address,
    data: Bytes,
    block: BlockInfo,
) -> Result<ExecutionResult, Need> {
    // Base runs the Osaka instruction set (Azul upgrade). Fees are zero, as
    // in an eth_call without fee fields; they are priced separately.
    let mut evm = Context::mainnet()
        .with_db(view)
        .modify_cfg_chained(|c| {
            c.set_spec_and_mainnet_gas_params(SpecId::OSAKA);
            c.chain_id = crate::sim::BASE_CHAIN_ID;
            c.disable_nonce_check = true;
        })
        .modify_block_chained(|b| {
            b.number = U256::from(block.number);
            b.timestamp = U256::from(block.timestamp);
            b.gas_limit = LOCAL_GAS_LIMIT * 2;
        })
        .build_mainnet();
    let tx = TxEnv::builder()
        .caller(from)
        .kind(TxKind::Call(to))
        .data(data)
        .gas_limit(LOCAL_GAS_LIMIT)
        .gas_price(0)
        .chain_id(Some(crate::sim::BASE_CHAIN_ID))
        .build()
        .map_err(|e| Need::Never(format!("building the local call: {e:?}")))?;
    match evm.transact(tx) {
        Ok(r) => Ok(r.result),
        Err(EVMError::Database(n)) => Err(n),
        Err(e) => Err(Need::Never(format!("revm: {e:?}"))),
    }
}

/// Something to run until all the state it touches is loaded.
#[derive(Clone)]
enum Probe {
    Route {
        data: Bytes,
        pools: Vec<Pool>,
    },
    /// Finds the token's balance mapping.
    Balance(Address),
    /// Aerodrome's current fee for a pool, from its factory.
    Fee {
        factory: Address,
        pool: Box<Pool>,
    },
}

/// A route whose state is missing, for the background loader.
pub struct Missing {
    data: Bytes,
    pools: Vec<Pool>,
}

pub struct LocalSim {
    executor: Address,
    from: Address,
    state: RwLock<Arc<BaseState>>,
    index: SlotIndex,
    max_age: Duration,
    missing_tx: mpsc::Sender<Missing>,
}

impl LocalSim {
    pub fn new(
        executor: Address,
        from: Address,
        refresh: Duration,
    ) -> (Arc<Self>, mpsc::Receiver<Missing>) {
        let (missing_tx, rx) = mpsc::channel(256);
        let sim = LocalSim {
            executor,
            from,
            state: Default::default(),
            index: SlotIndex::default(),
            max_age: refresh * MAX_MISSED_REFRESHES,
            missing_tx,
        };
        (Arc::new(sim), rx)
    }

    fn state(&self) -> Arc<BaseState> {
        self.state.read().expect("state lock").clone()
    }

    fn publish(&self, s: &BaseState) {
        *self.state.write().expect("state lock") = Arc::new(s.clone());
    }

    /// Run `data` on the executor with `pools` as the route's pool state.
    pub fn simulate(&self, data: Bytes, pools: &[Pool], block: BlockInfo) -> LocalOutcome {
        let started = Instant::now();
        let state = self.state();
        let fresh = state.refreshed.is_some_and(|t| t.elapsed() <= self.max_age);
        let ran = if fresh {
            self.run(&state, data.clone(), pools, block)
        } else if state.refreshed.is_none() {
            Err(Need::Never("local state still loading".into()))
        } else {
            Err(Need::Never("local state not refreshed recently".into()))
        };
        if let Err(Need::Account(_) | Need::Slot(..)) = &ran {
            // Loaded in the background; a full queue just means "next time".
            let _ = self.missing_tx.try_send(Missing {
                data,
                pools: pools.to_vec(),
            });
        }
        let mut out = LocalOutcome {
            result: LocalResult::Pass,
            profit: U256::ZERO,
            gas_used: 0,
            gas_needed: 0,
            micros: 0.0,
        };
        match ran {
            Err(n) => out.result = LocalResult::NotReady(n.to_string()),
            Ok(r) => {
                out.gas_used = r.gas().tx_gas_used();
                out.gas_needed = r.gas().total_gas_spent();
                match r {
                    ExecutionResult::Success { output, .. } => {
                        let d = output.into_data();
                        if d.len() == 32 {
                            out.profit = U256::from_be_slice(&d);
                        } else {
                            out.result = LocalResult::Revert("no profit returned".into());
                        }
                    }
                    ExecutionResult::Revert { output, .. } => {
                        let mut hex = alloy::primitives::hex::encode(&output);
                        hex.truncate(200);
                        out.result = LocalResult::Revert(format!("execution reverted: 0x{hex}"));
                    }
                    ExecutionResult::Halt { reason, .. } => {
                        out.result = LocalResult::Revert(format!("halted: {reason:?}"));
                    }
                }
            }
        }
        out.micros = started.elapsed().as_secs_f64() * 1e6;
        out
    }

    fn run(
        &self,
        state: &BaseState,
        data: Bytes,
        pools: &[Pool],
        block: BlockInfo,
    ) -> Result<ExecutionResult, Need> {
        let view = View::new(state, &self.index, self.from, pools)?;
        call(view, self.from, self.executor, data, block)
    }

    fn view_call(
        &self,
        state: &BaseState,
        to: Address,
        data: Bytes,
        block: BlockInfo,
    ) -> Result<ExecutionResult, Need> {
        let view = View::new(state, &self.index, self.from, [])?;
        call(view, self.from, to, data, block)
    }

    /// Run each probe once. Returns those that still miss state, and what.
    fn warm_round(
        &self,
        state: &mut BaseState,
        probes: Vec<Probe>,
        block: BlockInfo,
    ) -> (Vec<Probe>, BTreeSet<Need>) {
        let block = BlockInfo {
            timestamp: block.timestamp + PROBE_CLOCK_AHEAD,
            ..block
        };
        let mut needs = BTreeSet::new();
        let mut left = Vec::new();
        for probe in probes {
            let r = match &probe {
                Probe::Route { data, pools } => self.run(state, data.clone(), pools, block),
                Probe::Balance(t) => {
                    self.view_call(state, *t, cache::balance_of(cache::PROBE_HOLDER), block)
                }
                Probe::Fee { factory, pool } => {
                    self.view_call(state, *factory, cache::aerodrome_fee_call(pool), block)
                }
            };
            match (r, &probe) {
                (Err(Need::Slot(a, slot)), Probe::Balance(t)) if a == *t => {
                    match BalanceMap::find(slot, cache::PROBE_HOLDER) {
                        Some(m) => {
                            state.balances.insert(*t, m);
                        }
                        None => {
                            needs.insert(Need::Slot(a, slot));
                            left.push(probe);
                        }
                    }
                }
                (Err(n @ (Need::Account(_) | Need::Slot(..))), _) => {
                    needs.insert(n);
                    left.push(probe);
                }
                _ => {}
            }
        }
        (left, needs)
    }

    /// Run every probe, download what was missing, repeat until all complete.
    async fn warm(
        &self,
        p: &DynProvider,
        state: &mut BaseState,
        mut probes: Vec<Probe>,
        block: BlockInfo,
    ) -> Result<()> {
        for _ in 0..MAX_WARM_ROUNDS {
            let (left, needs) = self.warm_round(state, probes, block);
            tokio::task::yield_now().await;
            if left.is_empty() {
                return Ok(());
            }
            cache::fetch(p, state, block.number, &needs).await?;
            probes = left;
        }
        tracing::warn!(
            routes = probes.len(),
            "local simulator: some routes still miss state after many rounds"
        );
        Ok(())
    }
}

/// Everything the background loader needs.
pub struct LoadPlan {
    pub provider: DynProvider,
    /// The executor's runtime code, when it is not deployed (shadow mode).
    pub executor_code: Option<Bytes>,
    pub pools: Vec<Pool>,
    /// (calldata, pools) of routes that together use every tradable pool.
    pub routes: Vec<(Bytes, Vec<Pool>)>,
    /// DEX name -> Aerodrome factory.
    pub aerodrome_factories: Vec<(String, Address)>,
    pub refresh: Duration,
    /// Verified price slots go here, ready for pinned sends.
    pub pins: Arc<PinBook>,
    pub health: Arc<RunHealth>,
    /// The Aerodrome fees our math uses now, by pool.
    pub fees: Arc<RwLock<HashMap<Address, u32>>>,
    /// Signalled when state should be re-read before the next refresh.
    pub refresh_now: Arc<tokio::sync::Notify>,
}

impl LoadPlan {
    fn probes(&self) -> Vec<Probe> {
        let routes = self.routes.iter().map(|(data, pools)| Probe::Route {
            data: data.clone(),
            pools: pools.clone(),
        });
        routes.chain(self.fee_probes()).collect()
    }

    fn fee_probes(&self) -> impl Iterator<Item = Probe> + '_ {
        self.pools.iter().filter_map(|p| {
            let factory = self.factory(p)?;
            Some(Probe::Fee {
                factory,
                pool: Box::new(p.clone()),
            })
        })
    }

    fn factory(&self, p: &Pool) -> Option<Address> {
        matches!(
            p.kind,
            PoolKind::AerodromeVolatile | PoolKind::AerodromeStable
        )
        .then(|| self.aerodrome_factories.iter().find(|(d, _)| *d == p.dex))
        .flatten()
        .map(|(_, a)| *a)
    }
}

async fn head(p: &DynProvider) -> Result<BlockInfo> {
    use alloy::consensus::BlockHeader;
    let b = p
        .get_block(BlockId::latest())
        .await?
        .context("no latest block")?;
    Ok(BlockInfo {
        number: b.header.number(),
        timestamp: b.header.timestamp(),
    })
}

impl LocalSim {
    async fn first_load(&self, plan: &LoadPlan) -> Result<BaseState> {
        let p = &plan.provider;
        let at = head(p).await?;
        let mut state = BaseState::default();
        let mut accounts: BTreeSet<Need> = BTreeSet::from([Need::Account(BALANCER_VAULT)]);
        match &plan.executor_code {
            Some(code) => state.insert_code(self.executor, code.clone()),
            None => {
                accounts.insert(Need::Account(self.executor));
            }
        }
        let mut tokens = BTreeSet::new();
        for pool in &plan.pools {
            accounts.insert(Need::Account(pool.address));
            tokens.extend([pool.token0, pool.token1]);
        }
        accounts.extend(tokens.iter().map(|t| Need::Account(*t)));
        cache::fetch(p, &mut state, at.number, &accounts).await?;
        let probes = tokens.into_iter().map(Probe::Balance).collect();
        self.warm(p, &mut state, probes, at).await?;
        // A fresh block: hosted nodes may drop the state of older ones.
        let at = head(p).await?;
        cache::verify_layouts(p, &mut state, at.number, &plan.pools).await?;
        cache::load_tick_extras(p, &mut state, at.number, &plan.pools).await?;
        let at = head(p).await?;
        self.load_observations(plan, &mut state, at).await?;
        self.warm(p, &mut state, plan.probes(), at).await?;
        state.refreshed = Some(Instant::now());
        Ok(state)
    }

    /// Re-read everything but tick fee counters, then load whatever the
    /// routes newly need (a token upgraded to new code, for example).
    async fn refresh(&self, plan: &LoadPlan, state: &mut BaseState) -> Result<()> {
        let started = Instant::now();
        let at = head(&plan.provider).await?;
        let list = state.refresh_list();
        let values = cache::read_slots(&plan.provider, at.number, &list).await?;
        for ((a, s), v) in list.into_iter().zip(values) {
            state.insert_slot(a, s, v);
        }
        self.load_observations(plan, state, at).await?;
        self.warm(&plan.provider, state, plan.probes(), at).await?;
        state.refreshed = Some(started);
        Ok(())
    }

    async fn load_observations(
        &self,
        plan: &LoadPlan,
        state: &mut BaseState,
        at: BlockInfo,
    ) -> Result<()> {
        let mut want = cache::observation_slots(state, &plan.pools);
        want.retain(|(a, s)| state.slot(*a, *s).is_none());
        let needs = want.into_iter().map(|(a, s)| Need::Slot(a, s)).collect();
        cache::fetch(&plan.provider, state, at.number, &needs).await
    }

    /// Warn when an Aerodrome fee differs from the one our math uses.
    fn check_fees(
        &self,
        plan: &LoadPlan,
        state: &BaseState,
        warned: &mut HashSet<(Address, U256)>,
    ) {
        for pool in &plan.pools {
            let Some(factory) = plan.factory(pool) else {
                continue;
            };
            let call = cache::aerodrome_fee_call(pool);
            let Ok(r) = self.view_call(state, factory, call, BlockInfo::default()) else {
                continue;
            };
            let Some(fee) = r.output().filter(|o| r.is_success() && o.len() == 32) else {
                continue;
            };
            let fee = U256::from_be_slice(fee);
            let ours = plan
                .fees
                .read()
                .expect("fee lock")
                .get(&pool.address)
                .copied();
            let ours = ours.unwrap_or(pool.fee);
            if fee != U256::from(ours) && warned.insert((pool.address, fee)) {
                RunHealth::inc(&plan.health.local_fee_mismatches);
                tracing::warn!(pool = %pool.address, ours, local = %fee, "the local simulator and our math use different Aerodrome fees until the next refresh");
            }
        }
    }

    /// The background loader: first load, then a refresh every
    /// `plan.refresh`, and missing routes as they turn up. Never returns.
    pub async fn keep_loaded(
        self: Arc<Self>,
        plan: LoadPlan,
        mut missing: mpsc::Receiver<Missing>,
    ) {
        let mut state = loop {
            match self.first_load(&plan).await {
                Ok(s) => break s,
                Err(e) => {
                    RunHealth::inc(&plan.health.local_state_failures);
                    tracing::warn!(error = %format!("{e:#}"), "local simulator: loading state failed; retrying");
                    tokio::time::sleep(LOAD_RETRY).await;
                }
            }
        };
        for (pool, layout) in &state.layouts {
            plan.pins.set(*pool, layout.pin());
        }
        for (a, why) in &state.excluded {
            tracing::warn!(address = %a, %why, "local simulator: not used for routes through this address");
        }
        let (accounts, slots) = state.len();
        tracing::info!(
            pools_ready = state.layouts.len(),
            pools = plan.pools.len(),
            accounts,
            slots,
            "local simulator ready"
        );
        self.publish(&state);
        let mut warned = HashSet::new();
        self.check_fees(&plan, &state, &mut warned);
        let mut tick = tokio::time::interval(plan.refresh);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            // Work on a copy, so a failed update never leaves a half-read state.
            let mut next = state.clone();
            let done = tokio::select! {
                _ = tick.tick() => self.refresh(&plan, &mut next).await,
                _ = plan.refresh_now.notified() => self.refresh(&plan, &mut next).await,
                Some(m) = missing.recv() => {
                    let mut probes = vec![Probe::Route { data: m.data, pools: m.pools }];
                    while let Ok(m) = missing.try_recv() {
                        probes.push(Probe::Route { data: m.data, pools: m.pools });
                    }
                    match head(&plan.provider).await {
                        Ok(at) => self.warm(&plan.provider, &mut next, probes, at).await,
                        Err(e) => Err(e),
                    }
                }
            };
            match done {
                Ok(()) => {
                    state = next;
                    self.publish(&state);
                    self.check_fees(&plan, &state, &mut warned);
                }
                Err(e) => {
                    RunHealth::inc(&plan.health.local_state_failures);
                    tracing::warn!(error = %format!("{e:#}"), "local simulator: refreshing state failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::{IArbExecutor, IUniswapV3Pool};
    use crate::sim::{Simulator, SIM_EXECUTOR, SIM_OWNER};
    use crate::state_cache::Layout;
    use alloy::primitives::aliases::I24;
    use alloy::sol;
    use alloy::sol_types::{SolCall, SolValue};
    use arb_core::v3::{TickInfo, V3State};
    use revm::context::result::Output;
    use revm::database::{CacheDB, DatabaseRef, EmptyDB};
    use revm::state::AccountInfo;
    use revm::ExecuteCommitEvm;

    sol! {
        #[sol(rpc)]
        interface IRealPools {
            function a() external view returns (address);
            function b() external view returns (address);
            function v2() external view returns (address);
            function u3() external view returns (address);
            function p3() external view returns (address);
            function av() external view returns (address);
            function st() external view returns (address);
            function aeroFactory() external view returns (address);
            function makeV2(bytes factoryCode) external;
            function makeU3(bytes factoryCode) external;
            function makeP3(bytes poolCode) external;
            function makeAero(bytes poolCode, bytes factoryCode) external;
            function addPosition(address pool, int24 lo, int24 hi, uint128 l) external;
            function removePosition(address pool, int24 lo, int24 hi, uint128 l) external;
            function setAeroFee(address pool, uint256 fee) external;
            function pauseAero(bool on) external;
            function moveAll(bool zfo, uint256 amt) external;
            function upgrade(bool burn) external;
            function mint(address to, uint256 a) external;
        }
        function getReserves() external view returns (uint256 r0, uint256 r1, uint256 t);
    }

    fn code(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/real_pools")
            .join(format!("{name}.hex"));
        alloy::primitives::hex::decode(std::fs::read_to_string(p).unwrap().trim()).unwrap()
    }

    fn e21(n: u64) -> U256 {
        U256::from(n) * U256::from(10).pow(U256::from(21))
    }

    fn eth(milli: u64) -> U256 {
        U256::from(milli) * U256::from(10).pow(U256::from(15))
    }

    const DEV: Address = Address::repeat_byte(0xde);
    const FACTORY_DEX: &str = "aerodrome";

    /// A small in-memory chain with one real pool of each kind.
    struct Chain {
        db: CacheDB<EmptyDB>,
        world: Address,
        time: u64,
    }

    impl Chain {
        fn exec(&mut self, kind: TxKind, data: Vec<u8>) -> ExecutionResult {
            let time = self.time;
            let mut evm = Context::mainnet()
                .with_db(&mut self.db)
                .modify_cfg_chained(|c| {
                    c.set_spec_and_mainnet_gas_params(SpecId::OSAKA);
                    c.disable_nonce_check = true;
                    c.tx_gas_limit_cap = Some(u64::MAX);
                })
                .modify_block_chained(|b| {
                    b.timestamp = U256::from(time);
                    b.gas_limit = u64::MAX;
                })
                .build_mainnet();
            let tx = TxEnv::builder()
                .caller(DEV)
                .kind(kind)
                .data(data.into())
                .gas_limit(50_000_000)
                .gas_price(0)
                .build()
                .unwrap();
            evm.transact_commit(tx).unwrap()
        }

        fn send(&mut self, to: Address, data: Vec<u8>) {
            let r = self.exec(TxKind::Call(to), data);
            assert!(r.is_success(), "{r:?}");
        }

        fn deploy(&mut self, code: Vec<u8>) -> Address {
            match self.exec(TxKind::Create, code) {
                ExecutionResult::Success {
                    output: Output::Create(_, Some(a)),
                    ..
                } => a,
                r => panic!("deploy failed: {r:?}"),
            }
        }

        fn view(&mut self, to: Address, data: Vec<u8>) -> Vec<u8> {
            let r = self.exec(TxKind::Call(to), data);
            assert!(r.is_success(), "{r:?}");
            r.output().unwrap().to_vec()
        }

        fn addr(&mut self, call: impl SolCall) -> Address {
            Address::from_slice(&self.view(self.world, call.abi_encode())[12..])
        }

        fn account(&mut self, at: Address, runtime_of: Vec<u8>) {
            let made = self.deploy(runtime_of);
            let info = self.db.basic_ref(made).unwrap().unwrap();
            self.db.insert_account_info(at, info);
        }

        fn new() -> Chain {
            let mut c = Chain {
                db: CacheDB::default(),
                world: Address::ZERO,
                time: 1_800_000_000,
            };
            c.db.insert_account_info(DEV, AccountInfo::default());
            c.account(BALANCER_VAULT, code("MockVault"));
            let mut exec = code("ArbExecutor");
            exec.extend((SIM_OWNER, BALANCER_VAULT).abi_encode_params());
            c.account(SIM_EXECUTOR, exec);
            c.world = c.deploy(code("RealPools"));
            for data in [
                IRealPools::makeV2Call {
                    factoryCode: code("UniswapV2Factory").into(),
                }
                .abi_encode(),
                IRealPools::makeU3Call {
                    factoryCode: code("UniswapV3Factory").into(),
                }
                .abi_encode(),
                IRealPools::makeP3Call {
                    poolCode: code("PancakeV3Pool").into(),
                }
                .abi_encode(),
                IRealPools::makeAeroCall {
                    poolCode: code("AerodromePool").into(),
                    factoryCode: code("AerodromeFactory").into(),
                }
                .abi_encode(),
            ] {
                c.send(c.world, data);
            }
            // The vault can lend, and the executor holds enough to repay a
            // losing route, so a loss shows its exact size in the revert.
            for t in [c.addr(IRealPools::aCall {}), c.addr(IRealPools::bCall {})] {
                for to in [BALANCER_VAULT, SIM_EXECUTOR] {
                    let a = e21(1000);
                    c.send(t, IRealPools::mintCall { to, a }.abi_encode());
                }
            }
            c
        }

        /// The pools as the mirror would hold them now.
        fn pools(&mut self, ticks: &[i32]) -> Vec<Pool> {
            let (t0, t1) = (
                self.addr(IRealPools::aCall {}),
                self.addr(IRealPools::bCall {}),
            );
            let list = [
                (
                    "uniswap_v2",
                    self.addr(IRealPools::v2Call {}),
                    PoolKind::UniV2,
                    30,
                ),
                (
                    "uniswap_v3",
                    self.addr(IRealPools::u3Call {}),
                    PoolKind::UniV3,
                    500,
                ),
                (
                    "pancakeswap_v3",
                    self.addr(IRealPools::p3Call {}),
                    PoolKind::UniV3,
                    500,
                ),
                (
                    FACTORY_DEX,
                    self.addr(IRealPools::avCall {}),
                    PoolKind::AerodromeVolatile,
                    30,
                ),
                (
                    FACTORY_DEX,
                    self.addr(IRealPools::stCall {}),
                    PoolKind::AerodromeStable,
                    5,
                ),
            ];
            list.map(|(dex, at, kind, fee)| {
                let mut p = Pool::new_cp(dex, at, kind, t0, t1, fee);
                if kind != PoolKind::UniV3 {
                    let r = getReservesCall::abi_decode_returns(
                        &self.view(at, getReservesCall {}.abi_encode()),
                    )
                    .unwrap();
                    (p.reserve0, p.reserve1) = (r.r0, r.r1);
                    return p;
                }
                let s = self.view(at, IUniswapV3Pool::slot0Call {}.abi_encode());
                let s = IUniswapV3Pool::slot0Call::abi_decode_returns(&s).unwrap();
                let l = self.view(at, IUniswapV3Pool::liquidityCall {}.abi_encode());
                let info = ticks.iter().map(|&t| {
                    let tick = I24::try_from(t).unwrap();
                    let i = self.view(at, IUniswapV3Pool::ticksCall { tick }.abi_encode());
                    let i = IUniswapV3Pool::ticksCall::abi_decode_returns(&i).unwrap();
                    let i = TickInfo {
                        liquidity_gross: i.liquidityGross,
                        liquidity_net: i.liquidityNet,
                    };
                    (t, i)
                });
                p.v3 = Some(V3State {
                    ticks: info.filter(|(_, i)| i.liquidity_gross > 0).collect(),
                    sqrt_price_x96: U256::from(s.sqrtPriceX96),
                    tick: s.tick.as_i32(),
                    liquidity: IUniswapV3Pool::liquidityCall::abi_decode_returns(&l).unwrap(),
                    tick_spacing: 10,
                    window_lo: -2 * 2560,
                    window_hi: 2 * 2560 - 10,
                });
                p
            })
            .to_vec()
        }

        fn load(&self, state: &mut BaseState, needs: BTreeSet<Need>) {
            for n in needs {
                match n {
                    Need::Account(a) => {
                        let i = self.db.basic_ref(a).unwrap().unwrap_or_default();
                        let code = i.code.map(|c| c.original_bytes()).unwrap_or_default();
                        state.insert_code(a, code);
                    }
                    Need::Slot(a, s) => state.insert_slot(a, s, self.db.storage_ref(a, s).unwrap()),
                    Need::Never(why) => panic!("{why}"),
                }
            }
        }
    }

    fn hop(p: &Pool, zfo: bool) -> IArbExecutor::Hop {
        IArbExecutor::Hop {
            pool: p.address,
            kind: p.kind.executor_kind(),
            feeBps: if p.kind == PoolKind::UniV2 {
                p.fee as u16
            } else {
                0
            },
            zeroForOne: zfo,
        }
    }

    /// Borrow token0, sell it on `x`, buy it back on `y`.
    fn route(x: &Pool, y: &Pool, amount: U256) -> (Bytes, Vec<Pool>) {
        let hops = vec![hop(x, true), hop(y, false)];
        let data = Simulator::calldata(x.token0, amount, hops, U256::ZERO, U256::ZERO);
        (data, vec![x.clone(), y.clone()])
    }

    fn pairs(pools: &[Pool]) -> Vec<(&Pool, &Pool)> {
        let all = pools.iter().flat_map(|x| pools.iter().map(move |y| (x, y)));
        all.filter(|(x, y)| x.address != y.address).collect()
    }

    const TICKS: [i32; 4] = [-600, -100, 100, 600];

    /// A chain, and a local simulator loaded from it the way the loader does.
    fn setup() -> (Chain, Arc<LocalSim>, BaseState, Vec<Pool>) {
        let mut c = Chain::new();
        let pools = c.pools(&TICKS);
        let (sim, _rx) = LocalSim::new(SIM_EXECUTOR, SIM_OWNER, Duration::from_secs(60));
        let mut state = BaseState::default();
        let layouts = [
            Layout::UniV2,
            Layout::UniV3,
            Layout::PancakeV3,
            Layout::Aerodrome,
            Layout::Aerodrome,
        ];
        for (p, l) in pools.iter().zip(layouts) {
            state.layouts.insert(p.address, l);
        }
        let tokens = [pools[0].token0, pools[0].token1];
        warm(&c, &sim, &mut state, tokens.map(Probe::Balance).to_vec());
        assert_eq!(state.balances.len(), 2);
        let extras = cache::tick_extra_slots(&state, &pools);
        assert_eq!(extras.len(), 2 * 3 * TICKS.len());
        let extras = extras.into_iter().map(|(a, s)| Need::Slot(a, s));
        c.load(&mut state, extras.collect());
        warm(&c, &sim, &mut state, all_routes(&pools));
        (c, sim, state, pools)
    }

    /// Every pair of pools, small enough to stay in range and large enough to
    /// cross ticks in both V3 pools.
    fn all_routes(pools: &[Pool]) -> Vec<Probe> {
        let sized = [eth(1000), e21(9), e21(18)].map(|amount| {
            pairs(pools).into_iter().map(move |(x, y)| {
                let (data, pools) = route(x, y, amount);
                Probe::Route { data, pools }
            })
        });
        sized.into_iter().flatten().collect()
    }

    fn warm(c: &Chain, sim: &LocalSim, state: &mut BaseState, mut probes: Vec<Probe>) {
        let block = BlockInfo {
            number: 1,
            timestamp: c.time,
        };
        for _ in 0..MAX_WARM_ROUNDS {
            let (left, needs) = sim.warm_round(state, probes, block);
            if left.is_empty() {
                return;
            }
            c.load(state, needs);
            probes = left;
        }
        panic!("still missing state");
    }

    /// The same call with the chain's full state: the truth.
    fn truth(c: &Chain, data: Bytes) -> ExecutionResult {
        let mut evm = Context::mainnet()
            .with_db(c.db.clone())
            .modify_cfg_chained(|x| {
                x.set_spec_and_mainnet_gas_params(SpecId::OSAKA);
                x.disable_nonce_check = true;
            })
            .modify_block_chained(|b| b.timestamp = U256::from(c.time))
            .build_mainnet();
        let tx = TxEnv::builder()
            .caller(SIM_OWNER)
            .kind(TxKind::Call(SIM_EXECUTOR))
            .data(data)
            .gas_limit(LOCAL_GAS_LIMIT)
            .gas_price(0)
            .build()
            .unwrap();
        evm.transact(tx).unwrap().result
    }

    /// The pools move after the state was loaded; only the mirror's copies
    /// follow. Every route must still give the chain's exact answer, and our
    /// own math's.
    #[test]
    fn local_results_equal_the_chain_for_every_pool_kind() {
        let (mut c, sim, state, _) = setup();
        let mut compared = 0;
        let (mut passed, mut crossed) = (0, 0);
        for (zfo, size) in [(true, e21(8)), (false, e21(10)), (true, e21(9))] {
            c.time += 7;
            let amt = size;
            c.send(c.world, IRealPools::moveAllCall { zfo, amt }.abi_encode());
            let pools = c.pools(&TICKS);
            let block = BlockInfo {
                number: 1,
                timestamp: c.time,
            };
            for amount in [eth(1000), e21(9), e21(18)] {
                for (x, y) in pairs(&pools) {
                    let (data, route) = route(x, y, amount);
                    let want = truth(&c, data.clone());
                    let got = sim
                        .run(&state, data, &route, block)
                        .unwrap_or_else(|n| panic!("{} > {}: {n}", x.dex, y.dex));
                    let label = format!("{} > {}, {amount}", x.dex, y.dex);
                    assert_eq!(got.is_success(), want.is_success(), "{label}");
                    assert_eq!(got.output(), want.output(), "{label}");
                    // Final balance = 1000e21 + (what our math returns) - amount.
                    let back = y.amount_out(false, x.amount_out(true, amount));
                    let words: Vec<U256> = if want.is_success() {
                        passed += 1;
                        vec![e21(1000) + U256::from_be_slice(want.output().unwrap())]
                    } else {
                        let o = &want.output().unwrap()[4..];
                        o.chunks(32).map(U256::from_be_slice).collect()
                    };
                    assert_eq!(words[0], e21(1000) + back - amount, "math: {label}");
                    crossed += usize::from(amount > e21(8) && x.kind == PoolKind::UniV3);
                    compared += 1;
                }
            }
        }
        assert_eq!(compared, 180);
        assert!(passed > 20 && crossed > 20, "{passed} {crossed}");
    }

    /// A position minted on new ticks after the load: the ticks' fee counters
    /// are missing, which must surface as "not ready", then load and match.
    #[test]
    fn new_ticks_are_not_ready_until_loaded() {
        let (mut c, sim, mut state, _) = setup();
        for pool in [c.addr(IRealPools::u3Call {}), c.addr(IRealPools::p3Call {})] {
            let (lo, hi) = (I24::try_from(-50).unwrap(), I24::try_from(200).unwrap());
            let l = 7 * 10u128.pow(23);
            c.send(
                c.world,
                IRealPools::addPositionCall { pool, lo, hi, l }.abi_encode(),
            );
            let (lo, hi) = (I24::try_from(-100).unwrap(), I24::try_from(100).unwrap());
            let l = 5 * 10u128.pow(23);
            c.send(
                c.world,
                IRealPools::removePositionCall { pool, lo, hi, l }.abi_encode(),
            );
        }
        let pools = c.pools(&[-600, -100, -50, 100, 200, 600]);
        assert!(!pools[1].v3.as_ref().unwrap().ticks.contains_key(&-100));
        let block = BlockInfo {
            number: 1,
            timestamp: c.time,
        };
        for (x, y) in [(&pools[1], &pools[0]), (&pools[2], &pools[0])] {
            let (data, route) = route(x, y, e21(30));
            let first = sim.run(&state, data.clone(), &route, block);
            assert!(
                matches!(first, Err(Need::Slot(a, _)) if a == x.address),
                "{first:?}"
            );
            let probe = Probe::Route {
                data: data.clone(),
                pools: route.clone(),
            };
            warm(&c, &sim, &mut state, vec![probe]);
            let got = sim.run(&state, data.clone(), &route, block).unwrap();
            assert_eq!(got.output(), truth(&c, data).output());
        }
    }

    /// Token upgrades, transfer fees, a paused DEX and a changed fee are seen
    /// after the periodic re-read, because the real contracts run.
    #[test]
    fn contract_level_changes_are_seen_after_a_refresh() {
        let refresh = |c: &Chain, sim: &LocalSim, state: &mut BaseState, pools: &[Pool]| {
            let needs = state
                .refresh_list()
                .into_iter()
                .map(|(a, s)| Need::Slot(a, s));
            c.load(state, needs.collect());
            warm(c, sim, state, all_routes(pools));
        };
        let (mut c, sim, mut state, pools) = setup();
        let block = BlockInfo {
            number: 1,
            timestamp: c.time,
        };
        let check = |c: &Chain, state: &BaseState| {
            for (x, y) in pairs(&pools) {
                let (data, route) = route(x, y, eth(1000));
                let got = sim.run(state, data.clone(), &route, block).unwrap();
                assert_eq!(
                    got.output(),
                    truth(c, data).output(),
                    "{} > {}",
                    x.dex,
                    y.dex
                );
            }
        };
        check(&c, &state);

        // Token1 starts burning 1% of each transfer: V2-style second legs fail.
        let token = pools[0].token1;
        c.send(token, IRealPools::upgradeCall { burn: true }.abi_encode());
        refresh(&c, &sim, &mut state, &pools);
        check(&c, &state);
        let (data, r) = route(&pools[1], &pools[0], eth(1000));
        let out = sim.run(&state, data, &r, block).unwrap();
        assert!(!out.is_success());
        assert!(!out
            .output()
            .unwrap()
            .starts_with(&revert_id("InsufficientProfit(uint256,uint256)")));
        c.send(token, IRealPools::upgradeCall { burn: false }.abi_encode());

        let pool = pools[3].address;
        let fee = U256::from(100);
        c.send(
            c.world,
            IRealPools::setAeroFeeCall { pool, fee }.abi_encode(),
        );
        refresh(&c, &sim, &mut state, &pools);
        check(&c, &state);

        c.send(c.world, IRealPools::pauseAeroCall { on: true }.abi_encode());
        refresh(&c, &sim, &mut state, &pools);
        check(&c, &state);
        let (data, r) = route(&pools[3], &pools[0], eth(1000));
        assert!(!sim.run(&state, data, &r, block).unwrap().is_success());
    }

    fn revert_id(sig: &str) -> [u8; 4] {
        alloy::primitives::keccak256(sig)[..4].try_into().unwrap()
    }

    /// The lender running short of the token is a revert, not a pass.
    #[test]
    fn an_empty_lender_reverts() {
        let (c, sim, state, pools) = setup();
        let (data, r) = route(&pools[0], &pools[1], e21(1001));
        let block = BlockInfo {
            number: 1,
            timestamp: c.time,
        };
        assert!(!sim.run(&state, data, &r, block).unwrap().is_success());
    }

    #[test]
    fn nothing_is_answered_before_loading_or_with_old_state() {
        let (c, _, state, pools) = setup();
        let (sim, mut rx) = LocalSim::new(SIM_EXECUTOR, SIM_OWNER, Duration::from_millis(40));
        let (data, r) = route(&pools[1], &pools[0], eth(1000));
        let block = BlockInfo {
            number: 1,
            timestamp: c.time,
        };
        let run = || sim.simulate(data.clone(), &r, block);
        assert!(matches!(run().result, LocalResult::NotReady(ref w) if w.contains("loading")));
        let mut state = state;
        state.refreshed = Some(Instant::now());
        sim.publish(&state);
        let out = run();
        assert!(!matches!(out.result, LocalResult::NotReady(_)), "{out:?}");
        assert!(out.gas_needed >= out.gas_used && out.gas_used > 100_000);
        std::thread::sleep(Duration::from_millis(250));
        assert!(matches!(run().result, LocalResult::NotReady(ref w) if w.contains("recently")));
        assert!(rx.try_recv().is_err()); // nothing to download for these
    }

    /// End to end against a local Anvil (not run in CI): the real background
    /// loader downloads and verifies everything over RPC, the pools move, and
    /// each local answer is compared with `eth_call` at the same block.
    /// `anvil &` then `cargo test -p arb-base -- --ignored anvil_ --test-threads=1`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a local anvil"]
    async fn anvil_revm_matches_eth_call() {
        use crate::discovery;
        use alloy::network::TransactionBuilder;
        use alloy::providers::ProviderBuilder;
        use alloy::rpc::types::TransactionRequest;
        use arb_core::record::Parity;

        let url = std::env::var("ANVIL_WS").unwrap_or_else(|_| "ws://127.0.0.1:8545".into());
        let p = ProviderBuilder::new().connect(&url).await.unwrap().erased();
        let from = p.get_accounts().await.unwrap()[0];
        let send = |tx: TransactionRequest| {
            let p = p.clone();
            async move {
                let sent = p.send_transaction(tx.with_from(from)).await.unwrap();
                let r = sent.get_receipt().await.unwrap();
                assert!(r.status());
                r
            }
        };
        let set_code = |at: Address, code: String| {
            let p = p.clone();
            async move {
                let _: serde_json::Value = p
                    .raw_request("anvil_setCode".into(), (at, code))
                    .await
                    .unwrap();
            }
        };
        let mc = include_str!("../tests/fixtures/Multicall3.bin-runtime").trim();
        set_code(crate::discovery::MULTICALL3, format!("0x{mc}")).await;
        let deploy = |c: Vec<u8>| send(TransactionRequest::default().with_deploy_code(c));
        let vault = deploy(code("MockVault")).await.contract_address.unwrap();
        let vault = p.get_code_at(vault).await.unwrap();
        set_code(BALANCER_VAULT, vault.to_string()).await;
        let world = deploy(code("RealPools")).await.contract_address.unwrap();
        let world = IRealPools::new(world, &p);
        let v2 = world.makeV2(code("UniswapV2Factory").into());
        send(v2.into_transaction_request()).await;
        let u3 = world.makeU3(code("UniswapV3Factory").into());
        send(u3.into_transaction_request()).await;
        let p3 = world.makeP3(code("PancakeV3Pool").into());
        send(p3.into_transaction_request()).await;
        let aero = world.makeAero(
            code("AerodromePool").into(),
            code("AerodromeFactory").into(),
        );
        send(aero.into_transaction_request()).await;
        let (a, b) = (
            world.a().call().await.unwrap(),
            world.b().call().await.unwrap(),
        );
        let token = IRealPools::new(a, &p);
        let lend = token.mint(BALANCER_VAULT, e21(1000));
        send(lend.into_transaction_request()).await;

        let list = [
            (
                "uniswap_v2",
                world.v2().call().await.unwrap(),
                PoolKind::UniV2,
                30,
            ),
            (
                "uniswap_v3",
                world.u3().call().await.unwrap(),
                PoolKind::UniV3,
                500,
            ),
            (
                "pancakeswap_v3",
                world.p3().call().await.unwrap(),
                PoolKind::UniV3,
                500,
            ),
            (
                FACTORY_DEX,
                world.av().call().await.unwrap(),
                PoolKind::AerodromeVolatile,
                30,
            ),
            (
                FACTORY_DEX,
                world.st().call().await.unwrap(),
                PoolKind::AerodromeStable,
                5,
            ),
        ];
        let snapshot = || {
            let p = p.clone();
            async move {
                let at = p.get_block_number().await.unwrap();
                let mut pools = Vec::new();
                for (dex, addr, kind, fee) in list {
                    let mut pool = Pool::new_cp(dex, addr, kind, a, b, fee);
                    discovery::snapshot_pool(&p, &mut pool, at, 2)
                        .await
                        .unwrap();
                    pools.push(pool);
                }
                (at, pools)
            }
        };

        // The executor exists only as an eth_call override, as in shadow mode.
        let artifact = std::env::temp_dir().join(format!("arb-exec-{}.json", std::process::id()));
        let hex = alloy::primitives::hex::encode(code("ArbExecutor"));
        std::fs::write(
            &artifact,
            format!("{{\"bytecode\":{{\"object\":\"0x{hex}\"}}}}"),
        )
        .unwrap();
        let rpc = Simulator::shadow(p.clone(), &artifact).await.unwrap();
        let _ = std::fs::remove_file(&artifact);

        let (_, pools) = snapshot().await;
        // One entry whose storage is not a pool's: it must be excluded.
        let mut fake = Pool::new_cp("uniswap_v2", *world.address(), PoolKind::UniV2, a, b, 30);
        (fake.reserve0, fake.reserve1) = (e21(1), e21(2));
        let mut tracked = pools.clone();
        tracked.push(fake.clone());
        let pins = Arc::new(PinBook::default());
        let health = Arc::new(RunHealth::default());
        let (local, rx) = LocalSim::new(rpc.executor(), rpc.from(), Duration::from_secs(2));
        let mut routes = Vec::new();
        for (x, y) in pairs(&pools) {
            routes.push(route(x, y, eth(1000)));
        }
        let plan = LoadPlan {
            provider: p.clone(),
            executor_code: rpc.executor_code(),
            pools: tracked,
            routes,
            aerodrome_factories: vec![(
                FACTORY_DEX.into(),
                world.aeroFactory().call().await.unwrap(),
            )],
            refresh: Duration::from_secs(2),
            pins: pins.clone(),
            health: health.clone(),
            fees: Default::default(),
            refresh_now: Default::default(),
        };
        let loader = tokio::spawn(local.clone().keep_loaded(plan, rx));
        let started = Instant::now();
        while local.state().refreshed.is_none() {
            assert!(started.elapsed() < Duration::from_secs(60), "not loaded");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let state = local.state();
        assert_eq!(state.layouts.len(), 5, "{:?}", state.excluded);
        assert_eq!(state.layouts[&pools[1].address], Layout::UniV3);
        assert_eq!(state.layouts[&pools[2].address], Layout::PancakeV3);
        assert!(state.excluded.contains_key(&fake.address));

        let (data, r) = route(&pools[1], &fake, eth(1000));
        let out = local.simulate(data, &r, head(&p).await.unwrap());
        assert!(!out.as_sim().answered, "{out:?}");

        let mut micros = Vec::new();
        let (mut passed, mut compared) = (0, 0);
        for (zfo, amt) in [(true, e21(8)), (false, e21(10)), (true, e21(9))] {
            send(world.moveAll(zfo, amt).into_transaction_request()).await;
            let (at, pools) = snapshot().await;
            // The pins the loader found hold on the chain at this block.
            let book = pins.cached(&pools).expect("every pool pinned");
            assert_eq!(crate::pins::all_hold(&p, &book, at).await, Some(true));
            let block = head(&p).await.unwrap();
            for amount in [eth(1000), e21(9), e21(18)] {
                for (x, y) in pairs(&pools) {
                    let (data, r) = route(x, y, amount);
                    let want = rpc.simulate(data.clone(), at).await;
                    let got = local.simulate(data, &r, block);
                    let label = format!("{} > {}, {amount}: {got:?} {want:?}", x.dex, y.dex);
                    assert!(want.answered && got.as_sim().answered, "{label}");
                    let parity = Parity::of(
                        got.passed().then_some(got.profit),
                        want.ok.then_some(want.profit),
                    );
                    assert_eq!(parity, Parity::Match, "{label}");
                    if let Some(gas) = want.gas_used {
                        passed += 1;
                        let ratio = got.gas_needed as f64 * 1.5 / gas as f64;
                        assert!(ratio > 1.2, "gas limit too tight: {label}");
                    }
                    micros.push(got.micros);
                    compared += 1;
                }
            }
        }
        micros.sort_by(f64::total_cmp);
        println!(
            "compared {compared}, passed {passed}, p50 {:.0} us",
            micros[micros.len() / 2]
        );
        assert!(compared == 180 && passed > 20);

        // An Aerodrome fee change is noticed at the next refresh, and the
        // local answer follows it.
        let av = pools[3].address;
        send(
            world
                .setAeroFee(av, U256::from(100))
                .into_transaction_request(),
        )
        .await;
        let started = Instant::now();
        while health
            .local_fee_mismatches
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "fee change missed"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (at, pools) = snapshot().await;
        let (data, r) = route(&pools[1], &pools[3], eth(1000));
        let want = rpc.simulate(data.clone(), at).await;
        let got = local.simulate(data, &r, head(&p).await.unwrap());
        assert_eq!((got.passed(), got.profit), (want.ok, want.profit));
        assert_eq!(
            health
                .local_state_failures
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        loader.abort();
    }
}
