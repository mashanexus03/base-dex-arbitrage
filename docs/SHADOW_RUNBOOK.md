# Shadow-mode runbook

How to run the 2–3 week shadow evaluation on Base, keep its data
trustworthy, and decide go or no-go. Server installation is in
[SERVER_SETUP.md](SERVER_SETUP.md).

Shadow mode reads the chain and calls the real `ArbExecutor` bytecode with
`eth_call` (no deployment). It needs no private key and never signs or
sends a transaction. `arb run` refuses to start (exit 78) if `PRIVATE_KEY`
is set while `SHADOW_MODE=true`.

## 1. Before starting

| Check | Command | Expect |
| --- | --- | --- |
| Clock synced (the lag metric depends on it) | `chronyc tracking \| grep 'System time'` | under 0.01 s |
| Shadow mode explicit, no key | `grep -E '^(SHADOW_MODE\|PRIVATE_KEY)' ~/arb.env` | only `SHADOW_MODE=true` |
| Env file private | `stat -c '%a' ~/arb.env` | `600` |
| Contract artifact built | `ls contracts/out/ArbExecutor.sol/ArbExecutor.json` | exists |
| Our quotes are right | `set -a; source ~/arb.env; set +a; ./target/release/arb check-quotes` | `RESULT: COMPLETE`, or `PARTIAL` with only PancakeSwap not checked. Never `FAILED` |
| Pools look right | `set -a; source ~/arb.env; set +a; ./target/release/arb discover` | the pools you expect, `used = yes` on liquid ones |
| Disk space | `df -h ~` | 20 GB+ free |

Write down the git commit you are running (`git rev-parse --short HEAD`).
Health records carry the package version, not the commit, so keep a short
log of upgrades with their date and time.

## 2. Start and stop

```bash
sudo systemctl enable --now arb      # start (and on every boot)
sudo systemctl stop arb              # clean stop: SIGTERM, flush, "stop" record
sudo systemctl restart arb           # clean stop + start (e.g. after an upgrade)
journalctl -u arb -n 100             # recent process log
```

A clean stop finishes in-flight simulations (up to 15 s), flushes the
logs and writes a `stop` health record. Only one `arb run` may use a data
folder: a second one exits with code 78.

Upgrading: `git pull && (cd contracts && forge build) && cargo build --release && sudo systemctl restart arb`.
A restart costs a few seconds of blocks; the report shows it as a gap.

## 3. Daily check (5 minutes)

```bash
systemctl status arb --no-pager | head -5               # active (running)?
cd ~/base-dex-arbitrage
./target/release/arb report --strict --from "$(date -u -d yesterday +%F)" --to "$(date -u -d yesterday +%F)"
echo "exit $?"                                          # 0 = CLEAN, 3 = INCOMPLETE
du -sh data/
```

Read section **0. Data health** first. Look at:

- **runs / stopped cleanly**: each restart starts a new run. A run without a
  clean stop crashed or was killed; look at `journalctl -u arb` around its
  "last seen" time.
- **block coverage**: share of blocks between the first and last one seen
  that have a record. Gaps come from downtime, restarts and dropped WebSocket
  headers. No opportunities were looked for in missing blocks.
- **records lost**: opportunity or block records that never reached the
  disk (writer queue full, disk errors). Should be 0.
- **candidates not simulated**: dropped because the simulation queue was
  full, or still running at shutdown. Should be 0 or close to it.
- **skipped by pre-filter**: candidates whose predicted net (after estimated
  L2 gas + L1 fee) was below `min_predicted_net_eth`. Intended, not a loss.
- **headers skipped by RPC**: blocks whose `newHeads` message never arrived.
  When the report lists **missing block ranges** and this count explains
  them with 0 records lost on our side, the gaps are the provider's.
  **duplicate block numbers** are listed by number. Before v0.2.6 this
  count also included headers our own buffer dropped (the ~108 at every
  startup), so older reports overstate the provider's share.
- **dropped by our buffer**: pool events and headers our subscription
  buffer (`SUB_BUFFER`) had to drop because the bot fell behind. Should be
  0. A dropped pool event restarts the session so every pool is re-read.
- **reconnects / resync fails**: WebSocket or RPC trouble. Frequent
  reconnects point to the RPC plan or provider.
- **verdict**: `CLEAN` means these files show no known loss. `INCOMPLETE`
  lists every reason. The metrics below it still print, but they undercount.

To make this automatic, run the same command from cron and alert on a
non-zero exit code.

## 4. Weekly review

```bash
mkdir -p reports
./target/release/arb report --from 2026-12-15 --to 2026-12-21 > reports/week1.txt
```

Keep each weekly report file. Compare weeks: coverage, the four metrics,
and whether the same few routes produce all the profit (section 5 breaks
results down by route, pool, trade size, event lag and revert reason).

How to read section 3:

- **would be sent**: passed simulation and net after L2 gas + L1 fee at least
  `min_profit_eth` at its own block.
- **catchable**: of those, the same transaction simulated one block later
  still cleared the threshold after its own fees, with every fee input
  measured. Its profit is the **next-block** net, not the first one.
- **catchable but fee estimate incomplete**: the gas estimate or the L1 fee
  oracle failed and a fallback was used. Not counted. If this line is large,
  look at RPC errors before trusting the totals.
- **older record, gross-only check**: data from before the net-of-fee recheck.
  Not counted; do not mix such days into a go/no-go window.

## 5. When something goes wrong

| Symptom | What it means | What to do |
| --- | --- | --- |
| Service `failed`, exit code 78 | An operator must act: key in shadow mode, a second instance, bad env value. | `journalctl -u arb -n 20` shows the reason. Fix it, then `sudo systemctl restart arb`. |
| Service `failed` after 10 quick crashes | Crash loop (a bug). | Save `journalctl -u arb --since -1h`, then report it. Do not just restart in a loop. |
| Report: unclean run | Crash, OOM kill, `kill -9` or power loss. | Check `journalctl -u arb` and `dmesg \| grep -i oom`. Nothing to repair: a line cut off by the crash is closed off on restart and counted as "cut-off line". |
| Report: records lost with I/O errors | Disk full or failing. | Free space (`df -h`). The writer reopens its file by itself; lost records stay counted. |
| Report: many reconnects or big gaps | RPC drops or rate limits. | Check the provider dashboard; consider a better plan or provider. |
| Report: model mismatches rising | Our math disagrees with the contract. | Stop and investigate before trusting any profit number. Check the two lines under it: "state drift" means the bot's copy of a pool was out of date (a missed or late event; the pool is re-read at once, and the pools are listed); "pools matched the chain" points at the math or a V3 tick map. |
| Report 0b: provider agreement NOT CHECKED | `VERIFY_HTTP_URL` is not set. Expected while the bot runs on Alchemy only. | Nothing for a shadow run, but quote its numbers with that caveat. Live mode needs a second provider. |
| Report 0b: quote coverage PARTIAL | Some pools were never compared with the exchange's own quote; the line below names them. | Expected for PancakeSwap (`docs/READINESS.md`). Do not read "0 wrong" as covering those pools. |
| Report 0b: many halts or disagreements | A provider skips blocks, lags or is on another chain. | `journalctl -u arb \| grep "trading halted"` gives each reason. Many "no answer" from the second provider: it is rate limiting; raise `VERIFY_INTERVAL_S` or lower `VERIFY_LOGS_RANGE`. |
| Report 0b: wrong quotes | Our math or our pool copy differs from the exchange. | Save `data/quotes-*.jsonl`, run `./target/release/arb check-quotes`, and report it before trusting any number. |
| Report: duplicate blocks | Two writers on one data folder (should be impossible with the lock). | Check for copies of the folder being merged. |

## 6. Log retention and backups

- The bot never deletes or rotates its data. One file per kind per UTC day.
- Expected size per day: `blocks` about 10 MB, `health` about 1 MB,
  `opportunities` depends on `min_predicted_net_eth` (the example config
  also logs near misses). Check with `du -sh data/` after day one and plan
  disk for the whole evaluation.
- Keep every file until the go/no-go decision is made and written down.
  They are the evidence.
- Copy `data/` off the server at least weekly, e.g.
  `rsync -a server:base-dex-arbitrage/data/ ./shadow-data/`. One disk
  should not hold the only copy.
- After the decision, archive with `tar --zstd -cf shadow-YYYY-MM.tar.zst data/`
  and delete old days from the server if space is needed.
- The process log (journald) is separate and capped at 1 GB by the setup
  guide. It never contains the RPC URL or a key.

## 7. What the report can and cannot prove

It **can** show, for the blocks it saw:

- how quickly pool updates reach us, and how much of that is our own processing;
- whether our local math agrees with the real contract (model mismatches);
- how many opportunities the real contract says were profitable after L2 gas
  and the measured L1 data fee, at what size, on which routes;
- how often the same trade still cleared the live threshold one block later,
  after that block's own gas estimate, base fee and L1 data fee.

It **cannot** show:

- that our transaction would have been included first. Ordering, other
  bots' priority fees and private order flow are not modelled.
  "Catchable" is an upper bound, not expected income;
- realised profit. Values are in ETH at our own pool prices at the
  candidate's block (also for the next-block recheck), and token prices move;
- the fee we would really pay. The base fee is the latest header's rather than
  the inclusion block's, gas is `eth_estimateGas` (usually above gas used),
  and the priority fee is our configured bid; a bid that wins against other
  bots would likely be higher;
- anything about blocks it did not see (check coverage);
- live-mode safety. The live path (signing, nonce handling, receipts,
  the persistent breaker under real failures) is not exercised in shadow mode;
- that the contract is safe to deploy. That needs the fork tests to have
  actually run (CI shows "Fork tests: RAN"; a skipped job means they did not) and a review.

## 8. Go/no-go criteria

Decide at the end of the evaluation, from `arb report` over the whole
window plus the weekly reports. These thresholds are the recommended
defaults. Change them before the evaluation starts, not after seeing the
numbers.

**A. The data is good enough to judge (all must hold):**

1. At least 14 days of shadow data, with the service running the whole
   time.
2. Block coverage of 99.5% or more over the window.
3. 0 opportunity records lost, and candidates not simulated below 0.1% of
   candidates logged.
4. Every unclean run explained (in the upgrade/incident log).
5. Clock offset stayed under 10 ms (spot checks).
5a. In section 3, "catchable but fee estimate incomplete" plus "net
    unavailable" are under 1% of "would be sent", and there are no "older
    record, gross-only check" lines (the whole window uses the net-of-fee
    recheck).

If A fails, the result is **"no decision yet"**: fix the cause and extend the
run. Do not judge profit from incomplete data.

**B. The engine is right (all must hold):**

6. Model mismatches at most 1% of simulated candidates.
7. Our own processing (`our processing per block`) p99 under 1 ms.
8. CI's fork-test job shows **RAN** (not NOT RUN) with all tests passing
   on the commit being evaluated.

**C. The opportunity is worth it (all must hold for "go"):**

9. Catchable net profit (the next-block net after fees, as `arb report`
   prints it; never the gross or existing-block figure), scaled to 30 days,
   is at least **3×** the monthly
   running cost (server + RPC) at the ETH price on decision day. The 3×
   margin stands in for the share we would lose to faster bots, which shadow
   mode cannot measure.
10. On average 5 or more catchable opportunities per day, on at least 3
    different routes.
11. No single opportunity makes up more than 25% of the catchable total
    (the result is not one lucky outlier).
12. Weekly catchable profit is not falling week over week.

**Decision:**

- **Go** (all of A, B and C hold): proceed to step 3 only, with the
  contract deployed and live mode run at the smallest limits in
  [SAFETY.md](SAFETY.md). A "go" is not evidence that live trading is
  profitable or safe; that has to be measured again live.
- **No-go** (A and B hold but C fails): stop, or change the strategy (other
  pools, tokens, DEXes) and run a new shadow evaluation.
- **No decision yet** (A or B fails): fix and extend the run.

## Checking the local simulator (`SIM_BACKEND=hybrid`)

Add `SIM_BACKEND=hybrid` to the env file and restart the bot. The log says
`local simulator ready` once the contract state is downloaded; until then,
candidates are simply checked with `eth_call` as before. A warning names any
pool it leaves out and why.

`arb report` then has a section 7:

- **time per simulation**: how long revm took, in microseconds.
- **disagreed**: revm and `eth_call` gave different answers for the same trade
  at the same block. "revm passed, network reverted" is the one that would
  cost money. "stale pool copy" means our data was behind, not revm.
- **not compared**: never counted as agreement.
- **ready for live revm?** needs 300 comparisons with no false pass.

Remove the line (or set `SIM_BACKEND=rpc`) to go back.
