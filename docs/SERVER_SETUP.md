# Server setup (shadow mode)

## 0. A dedicated server, separate from your web apps

Run the engine on its **own** server, not on the VPS that hosts your web
apps, so neither competes with the other for CPU, RAM or network I/O.

| | Recommendation |
| --- | --- |
| Region | **US East: N. Virginia / Ashburn (`us-east-1`)**, close to Base's sequencer. Providers: AWS Lightsail/EC2, Vultr (New Jersey/Ashburn) or Latitude.sh. |
| Size for shadow mode | **4 vCPU, 8 GB RAM, 80–160 GB NVMe** (about $40–60/month). No full-node disk yet; that waits until shadow logs show real profit. |
| OS | Ubuntu 24.04 LTS (or 26.04 LTS). |
| RPC | A Base mainnet **WSS** endpoint. Since Base's 200 ms blocks (Denim upgrade, Nov 2026) the bot receives about 5 block headers per second, about 13M a month, plus pool logs. Providers bill every pushed message, so pick one that charges **per message, not per byte**. Measured on 2026-12-18: Dwellir Developer ($49/month, 25M responses) fits the shadow run; Alchemy, which bills by size, came out several times more expensive. Use `RPC_MAX_RPS` on small plans. The HTTPS URL of the same key is for the latency check below and the contract fork tests (`BASE_RPC_URL`). |

Running your own Base node later needs far more (16+ cores, 64 GB+ RAM,
2–4 TB NVMe); the engine then switches from `WS_URL` to `IPC_PATH`.

## 1. Measure latency first

```bash
curl -s -o /dev/null -w 'connect %{time_connect}s  total %{time_total}s\n' \
  -X POST -H 'content-type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}' \
  "https://base-mainnet.g.alchemy.com/v2/YOUR_KEY"
```

Single-digit milliseconds to connect is good. 70 ms or more means the server
is in the wrong region for competing on Base.

## 2. Install tools and build

```bash
sudo apt update && sudo apt install -y build-essential pkg-config git curl chrony
# chrony keeps the clock exact; the WebSocket lag metric compares it to block timestamps
chronyc tracking | grep 'System time'
# Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
# Foundry (forge)
curl -L https://foundry.paradigm.xyz | bash
source "$HOME/.bashrc" && foundryup

git clone https://github.com/mashanexus03/base-dex-arbitrage.git
cd base-dex-arbitrage
(cd contracts && forge build)
cargo build --release
cp config.example.toml config.toml
```

## 3. Secrets in a private env file

```bash
cat > ~/arb.env <<'EOF'
WS_URL=wss://base-mainnet.g.alchemy.com/v2/YOUR_KEY
SHADOW_MODE=true
# A second provider from another company; it checks the first one.
VERIFY_HTTP_URL=https://YOUR_SECOND_PROVIDER/YOUR_SECOND_KEY
# Only on a small/free RPC plan: stay under its requests-per-second limit.
RPC_MAX_RPS=10
EOF
chmod 600 ~/arb.env
```

`.env.example` in the repository lists every setting.

**Keys: none on this server during shadow mode.**

- Keep `SHADOW_MODE=true` written explicitly in the file (the bot warns if it
  is missing).
- Do **not** add `PRIVATE_KEY`. Shadow mode never signs anything: it
  simulates the contract with `eth_call` as a fixed placeholder owner address
  that has no key and no balance, which is stricter than a throwaway
  zero-balance wallet. If a `PRIVATE_KEY` is present while `SHADOW_MODE=true`,
  `arb run` refuses to start.
- A funded key comes only at step 4 (live), in the bot's own wallet, after the
  shadow numbers say go.

Check it works:

```bash
set -a; source ~/arb.env; set +a
./target/release/arb discover
```

## 4. Run it as a service

Replace `YOUR_USER` with your Linux user name:

```ini
# /etc/systemd/system/arb.service
[Unit]
Description=Base arbitrage engine (shadow mode)
After=network-online.target time-sync.target
Wants=network-online.target
# Stop retrying if it crashes 10 times in 10 minutes (a real bug: look at the logs).
StartLimitIntervalSec=600
StartLimitBurst=10

[Service]
User=YOUR_USER
WorkingDirectory=/home/YOUR_USER/base-dex-arbitrage
EnvironmentFile=/home/YOUR_USER/arb.env
ExecStart=/home/YOUR_USER/base-dex-arbitrage/target/release/arb run
# SIGTERM makes arb finish in-flight simulations (up to 15 s), flush its logs
# and write a "stop" health record. Only after 60 s is it killed.
KillSignal=SIGTERM
TimeoutStopSec=60
Restart=always
RestartSec=5
# Exit code 78 means "an operator must fix something" (a PRIVATE_KEY in shadow
# mode, another instance running, a paused breaker in live mode). Restarting
# would not help, so don't.
RestartPreventExitStatus=78

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now arb
journalctl -u arb -f
```

WebSocket drops and RPC errors do **not** restart the process: the worker
reconnects by itself and counts each reconnect. A systemd restart means the
process itself died, and the report will show that run as an unclean stop.

Keep the process log bounded (it is separate from the data in `data/`):

```bash
sudo mkdir -p /etc/systemd/journald.conf.d
printf '[Journal]\nSystemMaxUse=1G\n' | sudo tee /etc/systemd/journald.conf.d/size.conf
sudo systemctl restart systemd-journald
```

## 5. Check results

```bash
cd ~/base-dex-arbitrage && ./target/release/arb report
```

Logs are in `data/`: `opportunities-YYYY-MM-DD.jsonl` (one line per
candidate), `blocks-YYYY-MM-DD.jsonl` (one line per block) and
`health-YYYY-MM-DD.jsonl` (start, a heartbeat every minute, stop). The
report starts with **0. Data health** (runs, clean stops, block coverage,
records lost, verdict CLEAN or INCOMPLETE with reasons), then the four
go/no-go metrics:

1. **WebSocket event lag**: p50/p90/p99 time from a block's timestamp to the
   moment its last `Swap`/`Sync`/`Mint`/`Burn` log is in the pool mirror, the
   header arrival time for comparison, and our own processing time per block
   in microseconds. Base's millisecond timestamps are used where the provider
   sends them. They mark when the sequencer opened the block, so the absolute
   number includes block build and delivery time; use it to compare days and RPC providers. Our own
   processing should stay well under 1 ms.
2. **Simulation pass rate vs revert rate**: share of candidates where the
   real contract succeeded under `eth_call`, plus **model mismatches** (our
   math said profit but the contract reverted; should be near zero).
3. **One-block-later survival, net of fees**: of the trades live mode would
   have sent (net after fees at least `min_profit_eth`), what happened when the
   same transaction was simulated and priced again one block later: catchable,
   below threshold, loss after fees, reverted, fee estimate incomplete, or not
   re-checked. "Catchable" and its profit use the next-block net only.
4. **Net profit after real L1 + L2 gas**: p50/p90/p99 per opportunity at its
   own block and one block later, the fee and L1 data fee spread, a histogram
   from "loss" up to "0.1 ETH or more", and how many results used a fallback
   fee input or had no net value.
5. **Where results come from**: the same counts by route, pool, trade size,
   event lag of the block, and simulation outcome (revert reason), top 10 each.

Daily checks, retention, recovery and the go/no-go criteria are in
[SHADOW_RUNBOOK.md](SHADOW_RUNBOOK.md).
