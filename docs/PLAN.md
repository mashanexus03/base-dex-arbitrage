# Plan

> **Stopped at step 2 on 31 December 2026.** Shadow mode showed no profit after
> costs, so steps 3 and 4 were never started. The reasons are in the
> [README](../README.md). The plan below is kept as it was written.

Goal: a live, profitable atomic arbitrage bot on Base. We aim high, but every
step has to prove itself with data before money is put at risk.

## Step 1: Foundation ✅
- Monorepo per the architecture spec: `contracts/` + `crates/{core,base,sui,runner}`.
- Event-driven pool mirror, exact V2/Aerodrome/V3 math, 2–3 hop cycles,
  eth_call shadow simulation, circuit breakers, executor contract, tests, CI.
- Hardening for a long shadow run: persistent breaker state, counted data
  loss and run heartbeats, clean SIGTERM shutdown, honest fork-test status.
- Server: a US East VPS close to Base's sequencer.
- A fresh wallet used only by the bot (needed from step 3; not used yet).

## Step 2: Shadow mode (2–3 weeks), the go/no-go gate
- Run `arb run` with `SHADOW_MODE=true` 24/7 on the server as a systemd
  service (docs/SERVER_SETUP.md). No private key on the server.
- Daily: `arb report --strict --from <yesterday> --to <yesterday>` for data
  health. Weekly: the full `arb report` (docs/SHADOW_RUNBOOK.md).
- Widen coverage based on what we see: more tokens, more DEXes, V3 pools.
- **Decision:** apply the go/no-go criteria in docs/SHADOW_RUNBOOK.md. If the
  data is incomplete, or catchable profit doesn't clearly beat running costs,
  stop or change strategy before spending more.

## Step 3: Trading contract (1–2 weeks), only after a "go"
Already in the repo: `ArbExecutor`, its unit tests, fork tests against real
Base pools, and `eth_call` simulation of the real bytecode in shadow mode.
Still to do at this step:
- Run the fork tests in CI with a `BASE_RPC_URL` secret and review them.
- Have the contract reviewed, then deploy it to Base from a fresh wallet.
- `arb breaker init` on the server before the first live start.

## Step 4: Go live small, then scale
- Live trades with hard limits: priority-fee cap, daily gas budget and
  revert-streak pause (persisted across restarts), and the service stop as
  the off switch.
- Focus on long-tail pools where large bots aren't camped.
- Upgrade to a dedicated server / own Base node only when numbers justify it.

## Budget (recommendation)
| Stage | Monthly | One-off |
| --- | --- | --- |
| Steps 1–2 | ~$30–60 (VPS + RPC plan) | – |
| Steps 3–4 | same | ~$100 of ETH on Base as gas float |
| Scaling (only if profitable) | ~$150–350 (dedicated server / own node) | – |
