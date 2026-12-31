# Third-party code

The [MIT license](LICENSE) covers this project's own code. It does not cover
the files below, which are ported or compiled from other projects and keep
those projects' licences.

| Files | Comes from | Licence |
| --- | --- | --- |
| `crates/core/src/v3.rs` | Rust port of [Uniswap v3-core](https://github.com/Uniswap/v3-core) math, © Uniswap Labs. `FullMath` is © Remco Bloemen, [MIT](LICENSES/MIT-FullMath.txt) | [GPL-2.0](LICENSES/GPL-2.0.txt) or later. Parts of v3-core were under BUSL-1.1 until its change date, 2023-04-01 |
| `crates/core/src/stable.rs`, `crates/core/tests/fixtures/generator/StableDiff.sol` | Stable-pool functions of Aerodrome's [`Pool.sol`](https://github.com/aerodrome-finance/contracts/blob/main/contracts/Pool.sol) | [GPL-3.0](LICENSES/GPL-3.0.txt) or later |
| `crates/core/tests/fixtures/generator/V3Diff.sol`, `V3PoolHarness.sol` | Test harnesses that import Uniswap v3-core | GPL-2.0 or later |
| `crates/base/tests/fixtures/real_pools/*.hex` | Compiled exchange contracts, used only in tests. Sources and versions are in that folder's [README](crates/base/tests/fixtures/real_pools/README.md) | GPL-2.0 or later, or GPL-3.0 or later. `AerodromeFactory.hex` is [BUSL-1.1](LICENSES/BUSL-1.1-Aerodrome.txt), which does not allow production use |

**What this means for you:** the `arb` program includes `v3.rs` and
`stable.rs`, so if you distribute the built program, GPL-3.0-or-later applies to
it as a whole. The files under MIT can be reused on their own under MIT.

Rust dependencies are listed in `Cargo.lock` and keep their own licences.

This is a good-faith summary, not legal advice.
