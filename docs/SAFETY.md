# Safety rules

These protect your money. They are not optional.

1. **One wallet for the bot, used for nothing else.** Create a brand-new
   wallet for the bot. Only ever put the gas float in it (start with ~$100 of
   ETH on Base). Your main funds never touch it.
2. **Never paste a private key into a chat, a GitHub file, an issue or a
   website.** Keys live only on the server, in an environment file readable by
   the bot's user (`chmod 600`). `.env` files are git-ignored.
3. **Never run "MEV bot" code from strangers.** Videos and posts offering free
   or paid arbitrage bots are a very common scam that drains your wallet.
   Only run code from this repository.
4. **The contract keeps profits, the owner withdraws them.** Only the owner
   address can start a trade or withdraw. Anyone else's call reverts.
5. **Every trade is "profit or revert".** If the route doesn't end with at
   least the loan, the fee and the minimum profit, the whole transaction is
   cancelled; the only cost is gas.
6. **Circuit breakers are always on in live mode:** the bot pauses after
   `MAX_CONSECUTIVE_REVERTS` failed trades in a row (default 3), never bids
   more than `MAX_PRIORITY_FEE_GWEI`, and never spends more than
   `DAILY_GAS_BUDGET_ETH` on gas per day. Stopping the service is the kill switch.
   Their state (today's spend, the revert streak, a pause) is saved in
   `BREAKER_STATE_FILE` before every send, so a crash, a reboot or systemd's
   automatic restart cannot reset them. Live mode refuses to start if that
   file is missing, unreadable or paused (exit code 78, which systemd does
   not restart). A transaction that was in flight when the process died is
   counted as a revert at its worst-case cost. Only `arb breaker reset --yes`
   clears a pause, and it never gives back gas already spent today. Deleting
   the file by hand is the one way around this: don't.

   What counts toward the revert streak: a transaction that reverted on
   chain, a broadcast the node rejected, and a transaction whose receipt did
   not arrive within `RECEIPT_TIMEOUT_S` (default 30 s; counted at its
   worst-case cost). A failed pre-send `eth_call` (below) does **not** count:
   nothing was broadcast and no gas was paid. The streak goes back to 0 after
   a successful trade, but only while the breaker is not yet paused; once
   paused, only `arb breaker reset --yes` clears it.

   The daily gas budget counts everything a Base transaction pays: L2
   execution gas **and** the L1 data fee. Before sending it reserves
   `(2 x base fee + priority) x gas limit + 2 x the GasPriceOracle L1 fee`;
   after mining it records `gasUsed x effectiveGasPrice + l1Fee` from the receipt.
6a. **Last check before every send.** Right before signing, the bot
   `eth_call`s the exact transaction it is about to broadcast (same calldata,
   gas limit and fees) against the `latest` block. If that call reverts,
   errors or takes longer than `FINAL_SIM_TIMEOUT_MS` (default 400 ms), the
   trade is dropped. Candidates more than `MAX_CANDIDATE_AGE_BLOCKS` (default
   2) behind the chain head are dropped too.
6b. **Gas buffer.** The contract's `gasCompensation` is the measured L2 gas
   plus L1 data fee, times `1 + GAS_BUFFER_PCT/100` (default +25%), and
   `minProfit` comes on top. A trade is only sent when every fee was measured
   for that transaction (no fallback values).
6c. **Profit-share tip (off by default).** With `profit_share_bps` > 0 in
   `config.toml`, the priority fee is that share of the trade's net expected
   profit (after base-fee gas and the L1 fee) per gas, never below
   `priority_fee_gwei` and never above `MAX_PRIORITY_FEE_GWEI`. The same tip
   is used for `maxFeePerGas`, the gas compensation and buffer, the last
   `eth_call` and the daily budget. A trade with no profit before the tip
   bids the flat tip and is then skipped by the profit check.
6d. **Pinned send (off by default).** With `PINNED_SEND=true`, a route
   whose pools all have a known price slot (see `crates/base/src/pins.rs`)
   is sent straight after our own math, without the two pre-send
   `eth_call`s, through Base's `base_sendRawTransactionValidity` at
   `SEQUENCER_URL` (default `https://mainnet.base.org`). Each route pool's
   price word is pinned to the exact value our math used, and the
   transaction is valid for `PIN_VALID_BLOCKS` blocks (default 5, 1 s).
   - If any pin stops holding, Base never includes the transaction and
     nothing is paid. Its reservation is released; the revert streak and
     the daily spend are unchanged. The nonce is checked on chain before a
     send is called "not included".
   - Exceptions to 6a/6b on this path: there is no last `eth_call`, gas is a
     fixed 160,000 per hop (limit 1.5x that) instead of `eth_estimateGas`,
     and the L1 fee is the latest GasPriceOracle reading rather than one for
     this exact transaction. Until the oracle has answered once, nothing is
     sent. The executor's on-chain profit guard, `GAS_BUFFER_PCT`, the
     priority-fee cap, the daily budget and the revert breaker all still
     apply to every pinned send.
   - What pins don't cover: a V3 pool's liquidity and tick map. A change
     there alone can let a pinned trade land and revert; that counts as a
     revert like any other.
   - Routes not pinned yet take the normal path (6a) while their slots are
     located in the background.
   - The L1 fee is re-read once a minute for the longest route. A reading
     older than 5 minutes no longer counts as measured, so nothing is sent.
6e. **Local simulation (off by default).** With `SIM_BACKEND=revm`, the real
   executor bytecode runs in revm on this machine before a pinned send, on
   the bot's own pool copies plus contract code and storage downloaded in
   the background (`crates/base/src/state_cache.rs`). A trade that reverts
   there is not sent, and gas is what the run used (limit 1.5x) instead of
   160,000 per hop.
   - Live mode refuses to start with `SIM_BACKEND=revm` unless
     `PINNED_SEND=true`, and always refuses `hybrid`.
   - State that is not downloaded is never treated as zero. The route is
     skipped (`skipped: local state not ready`) and loaded in the background.
     The same applies when the refresh (`STATE_REFRESH_S`) has failed for five
     periods, and to routes whose price pins are not known.
   - A pool is used only after its raw storage matched its own view
     functions. Base-native (B20) tokens can't run in revm and are left out.
   - What it can't see: a pool copy that is itself out of date (the pins
     cover the price), and a token upgrade, pause or fee change since the
     last refresh. Those can land and revert, like any other revert.
   - Do not use it live before a long `SIM_BACKEND=hybrid` shadow run shows
     no "revm passed, network reverted" in at least 300 comparisons.
7. **No key on the server during shadow mode.** Shadow mode signs nothing,
   so `PRIVATE_KEY` stays unset; the bot refuses to start if it finds one
   while `SHADOW_MODE=true`. A funded key arrives only when going live.
8. **RPC URLs are secrets too.** They usually contain an API key. Set them as
   the `WS_URL` environment variable, not in `config.toml`. The bot never
   logs them. In CI, `BASE_RPC_URL` is a repository secret; the fork-test job
   also redacts URLs from its log and uploads no artifacts.
9. **No trading on data that is not known to be right.** The bot halts
   (evaluates nothing, sends nothing, drops what it had found) when:

   | Doubt | How it resumes |
   | --- | --- |
   | A block header is missing, or a block was replaced (parent hash) | The main provider is asked what happened in those blocks; pools with events we missed, or from a replaced block, are re-read first |
   | The connection was lost and re-made | The same, for the blocks around it |
   | No header for `HEAD_SILENCE_MS`, or pool events run ahead of headers | A header arrives; after three times that, the bot reconnects |
   | The second provider has another block at the same height, or is far ahead | Two answers in a row agree and the pool events were compared (else every pool is re-read) |
   | Live only: nobody confirmed our chain for `VERIFY_MAX_AGE_S` | The second provider confirms it |

   One pool alone is taken out of all routes when its state or fee could not
   be read, an event of it was missed, or its quote was wrong. It returns
   after a successful re-read (after a wrong quote: once a quote matches).
   The report's section 0b counts all of this.
10. **Right network, right contract.** Every connection must be on chain 8453,
   and in live mode the code at `EXECUTOR_ADDRESS` must be this repository's
   ArbExecutor using Balancer's vault. Otherwise the bot stops with exit code
   78 and does not retry.
11. **Shadow results are not proof of profit.** They show what our math and
   the real contract say about blocks that already happened. They cannot show
   that our transaction would have been included first.
