# Atomic DEX Arbitrage (Base first, Sui-ready)

An open-source arbitrage bot for [Base](https://base.org), written in Rust and
Solidity. It watches exchange pools in memory, finds loops of 2 or 3 trades that
would end with more than they started with, and checks each one against a
flash-loan contract that **reverts unless the trade is profitable**.

> **It has never traded live and has never made money.** It has only run in
> shadow mode, which simulates trades and sends nothing. By our own
> measurements it would lose money on Base as it stands. We stopped running it
> on 31 December 2026 and published it in case someone can take it further.

## What works, and what doesn't

| | State |
| --- | --- |
| Following pools live, finding and sizing trades, simulating them | Works in shadow mode on Base mainnet |
| Swap maths (Uniswap V2 and V3, PancakeSwap V3, Aerodrome) | Tested bit for bit against the exchanges' own code. On Base, 628 of 629 quotes matched exactly and the pool refused the other. PancakeSwap is not checked on Base |
| Trading contract | Unit tests pass. Never deployed to Base, never audited, and its tests against a copy of real Base have not been run |
| Live trading | Written and tested on a local chain only. No real trade was ever sent |
| Beating other bots | **Doesn't work.** See below |

## What we measured

All of this is from December 2026. The samples are small, and a few trades make
up most of the money, so treat the figures as rough.

**One shadow run of 10.7 hours (30–31 December).** The bot found 9 separate
opportunities, worth 0.0017 ETH together. Every one was gone by the next block.
Over the same hours we counted other bots' loop trades on the pairs we follow,
including pools we don't support:

- They made 323 such trades, worth 0.073 ETH before fees.
- 96% of that value was taken **in the same block** as the trade that created
  the opportunity. This bot only reacts once a block is out, so it can't reach it.
- What was left for the next block came to 0.0008 ETH after fees, about $1.30
  for all bots together. Our data feed cost about $10 over the same run.

An earlier run of 11 hours (18–19 December) did flag 31 trades that still paid one
block later, worth 0.009 ETH. In that run 37% of simulations disagreed with the
bot's own maths because its copy of a pool had fallen behind. That was fixed, and
later runs found nothing it could have caught.

**A replay of four days (27–30 December).** Suppose you caught every same-block
trade and no rival responded. The most you could make was about $12 a day on
the pool types supported here, or about $55 with Aerodrome Slipstream added.
The data feed costs about $22 a day.

## The open question: why don't our waiting orders run?

Base has [validity transactions](https://docs.base.org/specifications/build-transaction/validity-transactions),
which we call waiting orders. You send one in advance, and it should run
when a condition on the chain becomes true. That looks like the way into the
same block, and the order of transactions in winning blocks suggests that rivals
use them. We inferred that; we haven't proven it.

Ours never ran. On 31 December 2026 we tested them on mainnet with tiny orders
that trade nothing:

- We sent 30 orders: 20 waited for a value in our own contract to change, and 10
  waited for the price of a real pool to move. Bids were 0.002 to 1 gwei.
- **0 of 30 ran.** Base accepted 28 and refused 2 with `txpool is full`.
- All four changes to our own contract landed while the orders were live, with at
  least 38 blocks to spare. Those blocks were at most 10% full and included far
  lower bids. The orders could pay their fees and would have succeeded.
- Only 1 of the 10 pool orders was a fair test, because the price had
  already moved when the other 9 were placed.
- An earlier run also gave 0 of 30, but it used `mainnet.base.org` instead of
  Base's transaction address, `mainnet-sequencer.base.org`, so we don't count it.

Someone else reports the same on mainnet, with orders that ran 20 out of 20 times
on Base's test network: [base/base issue 7176](https://github.com/base/base/issues/7176).
We didn't try bids above 1 gwei or the test network, so a mistake in our orders is
unlikely but not ruled out.

**If you know why, please open an issue.** The test program is not on the
`main` branch; ask in an issue if you want it.

## Where help would matter most

1. Getting waiting orders to run on Base mainnet. Without that, faster code
   gains very little.
2. Aerodrome Slipstream pools, where much of the money is.
3. A leaner contract. Ours used about 256,000 gas where rivals used 137,000–156,000.
4. Sending each route as soon as it is found. Today every route touched by a block
   is computed first.
5. The default `SEQUENCER_URL`. It is still `https://mainnet.base.org`; set it to
   `https://mainnet-sequencer.base.org` before trying `PINNED_SEND`.

## Before you run it

- Shadow mode is the default. It needs no private key and no ETH, but it does need
  a Base data provider, which can cost real money.
- Don't put a funded wallet behind this code, or behind anyone's "improved"
  version of it, unless you have read and understood the changes. Fake trading bots
  are a common way to steal crypto.
- Never post a private key or a provider URL containing a key in an issue.
- Nothing here is financial advice.

## Layout

| Path | What it is |
| --- | --- |
| `contracts/` | Foundry project. `ArbExecutor`: Balancer V2 flash loan → direct pool `swap()` calls (Uniswap V2 forks, Aerodrome volatile/stable, Uniswap/PancakeSwap V3) → repay. Hard guard: `endingBalance ≥ startingBalance + minProfit + gasCompensation`. Owner-only withdraw/rescue. Unit tests with mocks, fork tests against real Base. |
| `crates/core/` | Chain-agnostic engine: exact integer AMM math (x·y=k, Aerodrome stable x³y+y³x, Uniswap V3 tick math), 2/3-hop cycle enumeration, golden-section optimal sizing, pricing, pool filters, circuit breakers, non-blocking JSONL journal, `ChainWorker` trait. |
| `crates/base/` | Base worker: WebSocket **or** IPC transport, pool discovery, event-driven pool mirror (`Sync`, `Swap`, `Mint`, `Burn`), eth_call simulation with state override, optional local simulation in revm (`SIM_BACKEND`, off by default), live submitter. |
| `crates/sui/` | Placeholder `ChainWorker` for the future Sui PTB + hot-potato flash-loan worker. |
| `crates/runner/` | The `arb` binary: `discover`, `run`, `report`, `breaker`. |
| `docs/` | [Shadow runbook and go/no-go criteria](docs/SHADOW_RUNBOOK.md), [plan](docs/PLAN.md), [safety rules](docs/SAFETY.md), [server setup](docs/SERVER_SETUP.md). |

## How a block is handled

1. Pool state was loaded once at startup (the only RPC reads of pool state).
2. Logs stream in over WebSocket/IPC and update the in-memory pools.
   Re-orged logs and V3 pools near the edge of their indexed tick range are
   re-read in the background, never in the hot path.
3. When a block's logs are in (next block's first log, or a 15 ms quiet
   period), only the cycles that use a changed pool are re-evaluated: exact
   output, optimal borrow size, net of L2 gas and the L1 data fee.
4. The best candidates go through a bounded channel to simulation tasks:
   `eth_call` of the executor at that block, gas estimate, the L1 data fee
   from Base's `GasPriceOracle` (`0x42…0F`, `getL1Fee`), giving a net profit
   after L2 gas and the L1 fee. In shadow mode the same transaction is then
   simulated again one block later and **priced again** with its own gas
   estimate, the newer base fee and that block's L1 fee (`next_net_eth`).
   Only a trade that clears the live threshold (`min_profit_eth`) at both
   blocks, with every fee input measured, counts as "catchable". The measured
   L1 fee also feeds the hot path's next estimates.
5. Results go to `data/opportunities-YYYY-MM-DD.jsonl`, and per-block timing
   (WebSocket event lag, mirror processing time) to
   `data/blocks-YYYY-MM-DD.jsonl`, via background writers. Every record that
   could not be written (queue full, disk error) is counted, and a heartbeat
   with those counts goes to `data/health-YYYY-MM-DD.jsonl` every minute and
   at start and stop, so `arb report` can say how complete the data is.
6. In live mode a candidate is sent only if the simulation was profitable and
   the circuit breakers allow it.

## Quick start (shadow mode)

```bash
(cd contracts && forge build)          # the simulator runs the real contract bytecode
cp config.example.toml config.toml
export WS_URL="wss://base-mainnet.g.alchemy.com/v2/YOUR_KEY"   # or IPC_PATH=/path/to/node.ipc

export SHADOW_MODE=true

cargo run --release -- discover        # pools, liquidity, which ones the filter uses
cargo run --release -- run             # shadow mode; Ctrl-C or SIGTERM stops it cleanly
cargo run --release -- report          # data health + the four go/no-go metrics
cargo run --release -- report --strict --from 2026-12-01   # exit 3 if any data is missing
```

For a sustained run on a server, follow [docs/SERVER_SETUP.md](docs/SERVER_SETUP.md)
and then [docs/SHADOW_RUNBOOK.md](docs/SHADOW_RUNBOOK.md).

## Commands

| Command | What it does |
| --- | --- |
| `arb discover` | Connects, lists every discovered pool with liquidity and whether the filter uses it. Read-only. |
| `arb run` | Runs the Base worker until SIGINT/SIGTERM. Takes a lock on the data folder, so a second instance refuses to start. On stop it lets in-flight simulations finish (up to 15 s), flushes the logs and writes a `stop` health record. |
| `arb report [--dir D] [--from DAY] [--to DAY] [--strict]` | Data-health verdict, block coverage, then the four metrics. `--strict` exits 3 if anything is incomplete. |
| `arb breaker status \| init \| reset --yes` | Live mode only: the circuit breaker's saved state. Not needed for shadow mode. |

Exit codes: `0` ok, `1` error, `3` `report --strict` found incomplete
data, `78` an operator has to fix something first (a key in shadow mode,
missing or paused breaker state, another instance running). The systemd
unit does not restart on `78`.

## Environment variables

[`.env.example`](.env.example) is a template with placeholders, shadow and live
settings apart.

| Variable | Default | Meaning |
| --- | --- | --- |
| `WS_URL` / `IPC_PATH` | – | Node connection (IPC wins if both are set). |
| `VERIFY_HTTP_URL` | – | Second provider (HTTPS), from another company than `WS_URL`. It confirms the first one's blocks and pool events every `VERIFY_INTERVAL_S` (30). Live mode refuses to start without it. Shadow mode runs on one provider, and the report then says that provider agreement was NOT CHECKED. |
| `VERIFY_TIMEOUT_MS`, `VERIFY_DEPTH_BLOCKS`, `VERIFY_MAX_LAG_BLOCKS`, `VERIFY_MAX_AGE_S` | `3000`, `10`, `25`, `120` | Its time limit, how far behind the head blocks are compared, how far ahead it may be, and how long live mode goes on without its confirmation. |
| `LOGS_RANGE_BLOCKS`, `VERIFY_LOGS_RANGE` | `10`, `500` | Blocks per `eth_getLogs` request at the first / second provider. |
| `HEAD_SILENCE_MS` | `5000` | No block header for this long halts trading; three times this reconnects. |
| `AERO_FEE_REFRESH_S` | `60` | How often Aerodrome fees are re-read (announced changes: at once). |
| `QUOTE_CHECK_S`, `QUOTE_TOLERANCE_PPM` | `300`, `0` | How often a few quotes are compared with the exchanges' own, and the difference allowed in millionths. |
| `REDISCOVER_HOURS` | `6` | A reconnect reuses the pool list if it is younger than this. |
| `SHADOW_MODE` | `true` | `false` = live trading. Set it explicitly. |
| `EXECUTOR_ARTIFACT` | `contracts/out/ArbExecutor.sol/ArbExecutor.json` | Contract used for shadow simulation. |
| `EXECUTOR_ADDRESS`, `PRIVATE_KEY` | – | Live only. The key must own the executor. With `SHADOW_MODE=true`, a `PRIVATE_KEY` makes `arb run` refuse to start: shadow mode needs no key. |
| `MAX_CONSECUTIVE_REVERTS` | `3` | Pause after this many failed trades in a row. |
| `MAX_PRIORITY_FEE_GWEI` | `1` | Hard cap on the priority fee. |
| `DAILY_GAS_BUDGET_ETH` | `0.01` | Hard cap on gas spent per UTC day (worst case reserved before sending). |
| `RPC_MAX_RPS` | `0` (off) | Cap on RPC requests per second. Set it on small hosted plans (e.g. `10` on Alchemy's free plan) so startup does not hit the plan's rate limit. |
| `RPC_MAX_RETRIES` | `10` | Retries of a rate-limited (429) request. |
| `RPC_RETRY_BACKOFF_MS` | `1000` | Base wait before each retry. |
| `RPC_COMPUTE_UNITS_PER_SEC` | `300` | The plan's compute units per second, used to spread queued retries. |
| `SUB_BUFFER` | `16384` | Pool events / block headers each subscription can hold while the bot is busy (for example during the startup snapshot). If it overflows, the report shows "dropped by our buffer" and the session restarts. |
| `PREFILTER_MIN_NET_ETH` | config `min_predicted_net_eth` (`0.00001`) | Local pre-filter: only candidates predicted to net at least this after estimated L2 gas + L1 fee are simulated. |
| `SIM_WORKERS` | config `sim_workers` (`8`) | Parallel simulations. |
| `SIM_QUEUE_CAPACITY` | config `sim_queue_capacity` (`64`) | Candidates that may wait for a simulation; more are dropped and counted as "queue full". |
| `WATCH_PROFILE` | – | Pick a named pool selection from `[watch_profiles.<name>]` in config.toml (e.g. `longtail`). |
| `ALLOW_MAJOR_BRIDGE_HOPS` | `false` | Let the filter's `bridge_pairs` (e.g. WETH/USDC) be middle hops of a cycle; a cycle made only of them is never evaluated. |
| `BREAKER_STATE_FILE` | `state/breaker.json` | Live only: where the breaker keeps today's gas spend, the revert streak and any pause, so a restart cannot reset them. Must exist before a live run (`arb breaker init`). |
| `RUST_LOG` | `info` | Log level for the process log (journald). Never contains the RPC URL or key. |

## How the math is verified

The Rust swap math is tested bit for bit against the protocols' own code run
in an EVM (see `crates/core/tests/fixtures/`): Uniswap v3-core `TickMath` and
`SwapMath`, full `UniswapV3Pool` swaps that cross and drain multiple tick
ranges, and Aerodrome's stable-curve functions on 6/8/18-decimal pairs. In
production, a few of our quotes are compared with the exchanges' own quoters
every five minutes (`arb check-quotes` compares them for every pool, tick
boundaries included; pools whose exchange has no verified quoter, today
PancakeSwap, are reported as not covered), every candidate is also simulated against the real contract, and
`arb report` counts any disagreement as a "model mismatch".

## Tests

```bash
# Whole bot on a local chain with real exchange contracts and injected faults:
anvil --chain-id 8453 &
cargo test -p arb-base -- --ignored anvil_ --test-threads=1

cargo test --workspace                 # math, cycles, sizing, filters, breakers (incl. restarts),
                                       # journal loss accounting, health, report, CLI exit codes
cd contracts
forge test --no-match-path 'test/fork/*'                       # executor unit tests (mocks)
BASE_RPC_URL=https://... FORK_TESTS_REQUIRED=true \
  forge test --match-path 'test/fork/*'                        # fork tests against real Base pools
```

Without `BASE_RPC_URL` the fork tests are reported as **SKIPPED**, never as
passed. With `FORK_TESTS_REQUIRED=true` a missing URL is a failure.

In CI, **Rust workspace**, **Whole bot on a local chain** and **Solidity
contracts** (unit tests) need no secrets, and none of them is a Base
integration test. **Base fork tests** runs only when the `BASE_RPC_URL`
repository secret is set; otherwise the job shows as **skipped**, with a "NOT
RUN" warning, and never as green. When it does run, it fails unless every fork
test actually passed. What has and has not been tested: `docs/READINESS.md`.

## How profit is measured

Every net figure in the logs and the report uses one function
(`crates/core/src/profit.rs`), so the existing-block simulation, the
next-block recheck and the live send decision agree on units and costs:

- **Profit**: the executor's balance increase, in the borrowed token's
  smallest unit, converted with that token's decimals and valued in ETH at our
  own pool price at the candidate's block (WETH = 1).
- **L2 gas**: `eth_estimateGas` of the same call × (latest base fee + our
  priority fee). The priority fee is `priority_fee_gwei` capped by
  `MAX_PRIORITY_FEE_GWEI`, as the live breaker caps it.
- **L1 data fee**: `GasPriceOracle.getL1Fee` of the transaction as it would be
  sent (non-zero guard arguments, so the size matches).
- The contract guard (`minProfit + gasCompensation`) is a threshold on the same
  gross profit, not another cost, so it is not subtracted twice.

When an input cannot be measured the record says so instead of using zero:
a failed gas estimate falls back to `gas_units_estimate` and a failed oracle
call to the last measured L1 fee (or `l1_fee_eth` before the first one); both
are listed in `sim_fee_issues` / `next_fee_issues`, and such trades are never
counted as catchable. A missing base fee or token price leaves the net value
empty (`null`). Live mode never sends a trade with an unknown net.

Opportunity log fields (one JSON line per simulated candidate):

| Field | Meaning |
| --- | --- |
| `predicted_net_eth`, `gas_cost_eth` | Hot-path prediction used for ranking (configured gas units). Not a measurement. |
| `sim_ok`, `sim_net_eth`, `sim_gas_cost_eth`, `l1_fee_eth`, `sim_fee_issues` | Existing block: simulation result, net after fees, fees subtracted. |
| `next_block`, `next_sim_ok`, `next_net_eth`, `next_gas_cost_eth`, `next_l1_fee_eth`, `next_fee_issues`, `next_sim_error` | Same transaction one block later, priced again. |
| `still_open_next_block` | **Legacy, gross only** (call passed with profit > 0, fees ignored). Still written for older tooling; the report no longer uses it. |
| `token_price_weth`, `amount_in_eth`, `min_profit_eth` | Valuation price, trade size in ETH, live threshold in force. |

Records written before this change have no `next_*` fields; the report shows
them as "older record, gross-only check" and does not count them as catchable.

## Known limits

- Shadow results do not show that our transaction would have won the block:
  ordering, priority-fee competition and private order flow are not
  modelled. Fees are estimates: the base fee is the latest header's (not the
  inclusion block's), gas is `eth_estimateGas` (usually above gas used), and
  the priority fee is our configured bid, which may be too low to win. See "What the report can and cannot prove" in the runbook.
- Uniswap V4 (singleton PoolManager) and Aerodrome Slipstream are not
  integrated yet; they need their own hop types.
- V3 pools are indexed ±4 bitmap words around the current tick; a quote that
  would leave that range is skipped rather than guessed.
- Fee-on-transfer / rebasing tokens are not supported: put them in
  `filter.deny_tokens`.
- Balancer must hold enough of the borrowed token; otherwise the simulation
  fails and the record says why.

## License

This project's own code is under the [MIT license](LICENSE). Some files are ported
from Uniswap and Aerodrome and stay under the GPL, so a built `arb` program is
covered by GPL-3.0-or-later as a whole. See
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
