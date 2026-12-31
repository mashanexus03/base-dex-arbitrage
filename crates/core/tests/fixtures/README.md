# Reference vectors

`reference_vectors.json` holds outputs of the **real protocol code**, run in an
EVM, that the Rust math is tested against bit for bit:

| Key | Source | Count |
| --- | --- | --- |
| `ticks` | Uniswap v3-core `TickMath.getSqrtRatioAtTick` (solc 0.7.6) | 300 |
| `steps` | Uniswap v3-core `SwapMath.computeSwapStep` | 400 |
| `v3_swaps` | Full `UniswapV3Pool.swap` on pools with 6 overlapping positions; most swaps cross initialized ticks and many drain every range | 60 |
| `stable` | Aerodrome `Pool.sol` `_k`, `_f`, `_d`, `_get_y`, `_getAmountOut` (stable branch, copied verbatim) on 6/8/18-decimal pairs | 400 |

Tests: `crates/core/src/v3.rs` and `crates/core/src/stable.rs`.

## Regenerating

`generator/` has the harness contracts and Node scripts used. They expect:

- Uniswap v3-core sources (`contracts/` from github.com/Uniswap/v3-core) and
  Aerodrome `contracts/Pool.sol` (github.com/aerodrome-finance/contracts);
- npm packages `solc@0.8.28`, `solc@0.7.6` (as `solc07`) and `@ethereumjs/vm`.

Adjust the paths at the top of each script, then:

```bash
node gen_math.mjs reference_vectors.json        # ticks, steps, stable
node gen_pool_swaps.mjs reference_vectors.json  # adds v3_swaps
```

The inputs come from a fixed-seed generator, so the vectors are reproducible.
