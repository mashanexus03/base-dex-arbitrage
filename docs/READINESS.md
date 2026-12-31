# Operational readiness

State of v0.3.1 on 2026-12-31, when work stopped. Five separate milestones. Passing one
says nothing about the next.

| Milestone | Status | What it rests on |
| --- | --- | --- |
| 1. Locally tested | **Done** | Unit tests, and the whole bot on a local chain (Anvil) with real Uniswap contracts, Aerodrome pools and injected faults |
| 2. Tested on a Base fork | **NOT RUN** | Needs the `BASE_RPC_URL` GitHub secret. Until then the CI job shows as skipped, which is not a pass |
| 3. Tested against an actual Base RPC | **PARTLY** | `arb check-quotes` on Base with v0.3.1: 628 of 629 quotes exact, 0 wrong, 1 refused by the pool and by us. PARTIAL, because PancakeSwap has no quoter. The shadow run below compared 7,285 quotes, 0 wrong |
| 4. Shadow-mode validated | **NOT DONE** | v0.3.1 made one shadow run of 10.7 hours on Base (30–31 December) and found nothing it could have caught. The 14-day run was cancelled, because the measurements in the [README](../README.md) showed no profit to validate |
| 5. Live execution validated | **NOT DONE** | Signing, sending and receipts ran only on the local chain with a throwaway key. No real transaction was ever sent |

## Providers

For now the bot uses one provider (Alchemy). In shadow mode it runs without
`VERIFY_HTTP_URL`; the report then says `provider agreement: NOT CHECKED`. That
is true of every shadow result made this way: missing blocks, replaced blocks
and silence are still caught, but a provider that is consistently wrong or
leaves out events is caught only by the drift and quote checks, which ask that
same provider. Live mode still refuses to start without a second provider.

## Quoters

| Exchange | Address on Base | Official source | Quote method | Independently validated | Automated checks |
| --- | --- | --- | --- | --- | --- |
| Uniswap V3 | QuoterV2 `0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a` | [Uniswap deployments](https://developers.uniswap.org/docs/protocols/v3/deployments/v3-base-deployments), [Base docs](https://docs.base.org/chain/contracts) | `quoteExactInputSingle` | Address: yes, two official pages. On chain: yes, right factory | Yes |
| Uniswap V2 | Router02 `0x4752ba5dbc23f44d87826276bf6fd6b1c372ad24` | [Base docs](https://docs.base.org/chain/contracts) | `getAmountsOut` | Address: yes, one official page. On chain: yes, right factory | Yes |
| Aerodrome (volatile and stable) | each pool itself, found through PoolFactory `0x420DD381b31aEf6683db6B902084cB0FFECe40Da` | [Aerodrome contracts](https://raw.githubusercontent.com/aerodrome-finance/contracts/main/README.md) | the pool's [`getAmountOut`](https://raw.githubusercontent.com/aerodrome-finance/contracts/main/contracts/interfaces/IPool.sol) | Address: yes. On chain: 185 of 186 quotes exact, one refused by the pool | Yes |
| PancakeSwap V3 | **none configured** (candidate: QuoterV2 `0xB048Bbc1Ee6b733FFfCFb9e9CeF7375518e25997`) | [PancakeSwap addresses](https://developer.pancake.xyz/contracts/v3/addresses) | `quoteExactInputSingle` | **No** | **No, excluded** |

"On chain" means that somebody asked the contract on Base which factory it works
for and got the factory our pools come from. `arb check-quotes` does that first,
and compares nothing if the answer is wrong. It ran on Base on 2026-12-30: both
Uniswap quoters named the right factory.

Coverage is never silent:

- `arb check-quotes` ends with `COMPLETE` (exit 0), `PARTIAL` (exit 5, some pools
  have no quoter) or `FAILED` (exit 4).
- `arb report` section 0b prints `quote coverage` and names the exchanges that
  were `NEVER COMPARED`. With the example configuration it is always PARTIAL,
  because of PancakeSwap.

To admit PancakeSwap: check on Base that the candidate's `factory()` is
`0x0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865`, add it to the configuration, and
let `arb check-quotes` compare every PancakeSwap pool with tolerance 0.

### Sizes a pool refuses

In some Aerodrome stable pools, mostly small or lopsided ones with a 6-decimal
token, the contract's own arithmetic overflows at certain sizes and it reverts.
Up to v0.3.0 our maths wrapped around there and gave a price. It now refuses the
same sizes (`anvil_stable_pools_refuse_what_the_contract_refuses`).
`arb check-quotes` counts these as `both refuse`. If only the exchange refuses,
that is `NO ANSWER`, the pool is named, and the result is FAILED.

### The tiny V3 differences in one test

They are a state difference that the test makes on purpose. It lowers the pool's
stored price by one hundred-millionth without an event, to see whether the bot
notices. `anvil_tiny_v3_differences_are_only_the_injected_price` proves it: with
only that price corrected, every quote the pool can fill is exact again, on the
same amounts, ticks, fee and parameters. The two largest sizes no longer fit
the altered pool: either it cannot fill them (we refuse, on purpose) or it would
owe more than it holds (the quoter reverts). The test checks both reasons.
Rounding, tick calculations, fees and quote parameters are ruled out as the
cause. The tolerance is still 0.

## RPC use, measured

One run of 10.5 minutes on 2026-12-30, on a **local chain**, not on Base: 5 pools,
200 ms blocks (3,150 of them), one trade a second, trade simulations off, no
faults. A proxy between the bot and the node counted every message; its figures
and the bot's own counters were identical.

| | Alchemy-only setup (main provider) | Second provider, when set |
| --- | --- | --- |
| JSON-RPC calls | 39 (3.7 a minute) | 64 (6.1 a minute) |
| Sent as | 39 WebSocket messages, 0 HTTP requests | 64 HTTP requests |
| JSON-RPC batches | 0 | 0 |
| Retries | 0 | 0 |
| By method | 31 `eth_call`, 4 `eth_getBlockByNumber`, 2 `eth_subscribe`, 1 `eth_getLogs`, 1 `eth_chainId` | 21 each of `eth_blockNumber`, `eth_getBlockByNumber` and `eth_getLogs`, 1 `eth_chainId` |
| Streamed messages received | 4,330 (3,150 headers, 1,180 pool events) | 0, there is no second stream |
| Provider compute units | **not available**: a local chain bills nothing | not available |

- The target was about six verification requests a minute without a second full
  stream. Measured: 6.1, and no stream. The main provider's requests are the
  same with and without the second one.
- Many reads are packed into one Multicall3 `eth_call`, so one call can hold
  hundreds of reads. JSON-RPC batches are not used.
- The run had no retries, so none were measured there. That they are counted
  apart is tested with a server that refuses the first request.
- These are not production figures. Base has more pools and events, and
  simulations add calls per candidate. The bot now records calls, messages,
  batches, retries and methods itself; `arb report` section 0b shows them for
  every run, and the methods can be valued with the provider's price list.
- The live sending connection is not counted yet.

## Known limits

- A transaction already handed to the connection cannot be recalled.
- A halt takes effect when the bot has processed the message that causes it.
- Everything in the list of milestones that is not "Done".
