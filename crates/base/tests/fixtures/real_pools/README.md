# Real pool contracts for the local simulator tests

Creation bytecode (hex) used by the `local_sim` and `chain_tests` tests, so they run the same pool
code as Base does. Test use only; nothing here is deployed.

| File | Source |
| --- | --- |
| `UniswapV2Factory.hex` | npm `@uniswap/v2-core` 1.0.1, published build |
| `UniswapV3Factory.hex` | npm `@uniswap/v3-core` 1.0.1, published artifact |
| `PancakeV3Pool.hex` | npm `@pancakeswap/v3-core` 1.0.2, published artifact |
| `AerodromePool.hex`, `AerodromeFactory.hex` | `aerodrome-finance/contracts` (main, Dec 2026), solc 0.8.19, optimizer 200, OpenZeppelin 4.9.6 |
| `MockVault.hex` | `contracts/test/Mocks.sol`, solc 0.8.28 (Cancun, optimizer 200) |
| `ArbExecutor.hex` | `contracts/src/ArbExecutor.sol`, solc 0.8.28 (Cancun, optimizer 200) |
| `QuoteWorld.hex`, `QuoteToken.hex` | `QuoteWorld.sol` here, solc 0.8.28 (Cancun, optimizer 200) |
| `UniswapV2Router02.hex` | npm `@uniswap/v2-periphery` 1.1.0-beta.0, published build |
| `QuoterV2.hex` | npm `@uniswap/v3-periphery` 1.4.4, published artifact |
| `Multicall3.hex` | npm `viem` 2.58.16, `multicall3Bytecode` |
| `RealPools.hex` | `RealPools.sol` here, solc 0.8.28 (Cancun, optimizer 200) |

Rebuild `ArbExecutor.hex` when the executor changes. The compiled contracts
keep their authors' licences: see `THIRD_PARTY_NOTICES.md` in the repository root.
