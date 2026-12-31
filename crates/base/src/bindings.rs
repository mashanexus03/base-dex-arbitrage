//! Contract interfaces used on Base.
//!
//! Some view functions are declared with fewer return values than the real
//! contract (e.g. `slot0`, `ticks`): ABI decoding only reads the leading
//! words, which keeps one binding working for Uniswap and PancakeSwap pools.
#![allow(clippy::too_many_arguments)]

use alloy::sol;

sol! {
    #[sol(rpc)]
    interface IUniswapV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address pair);
    }

    #[sol(rpc)]
    interface IAerodromeFactory {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address pool);
        function getFee(address pool, bool stable) external view returns (uint256 fee);
        event SetCustomFee(address indexed pool, uint256 fee);
    }

    #[sol(rpc)]
    interface IUniswapV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IUniswapV2Pair {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
        event Sync(uint112 reserve0, uint112 reserve1);
    }

    #[sol(rpc)]
    interface IAerodromePool {
        function getReserves() external view returns (uint256 reserve0, uint256 reserve1, uint256 blockTimestampLast);
        function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256 amountOut);
        event Sync(uint256 reserve0, uint256 reserve1);
    }

    #[sol(rpc)]
    interface IUniswapV3Pool {
        function slot0() external view returns (uint160 sqrtPriceX96, int24 tick);
        function liquidity() external view returns (uint128);
        function tickSpacing() external view returns (int24);
        function tickBitmap(int16 wordPosition) external view returns (uint256);
        function ticks(int24 tick) external view returns (uint128 liquidityGross, int128 liquidityNet);
        event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick);
        event Mint(address sender, address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
        event Burn(address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
    }

    /// Uniswap V2 Router02 (its quote for a pair's current reserves).
    interface IUniswapV2Router {
        function getAmountsOut(uint256 amountIn, address[] path) external view returns (uint256[] amounts);
    }

    /// Uniswap V3 QuoterV2: runs the pool's own swap and reverts it.
    interface IQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }
        function factory() external view returns (address);
        function quoteExactInputSingle(QuoteExactInputSingleParams params) external returns (uint256 amountOut, uint160 sqrtPriceX96After, uint32 initializedTicksCrossed, uint256 gasEstimate);
    }

    interface IPancakeV3Pool {
        event Swap(address indexed sender, address indexed recipient, int256 amount0, int256 amount1, uint160 sqrtPriceX96, uint128 liquidity, int24 tick, uint128 protocolFeesToken0, uint128 protocolFeesToken1);
    }

    #[sol(rpc)]
    interface IERC20Meta {
        function symbol() external view returns (string);
        function decimals() external view returns (uint8);
    }

    /// Multicall3, deployed at the same address on Base and most EVM chains
    /// (0xcA11bde05977b3631167028862bE2a173976CA11).
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }

    /// OP Stack predeploy at 0x420000000000000000000000000000000000000F.
    #[sol(rpc)]
    interface IGasPriceOracle {
        function getL1Fee(bytes _data) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IArbExecutor {
        struct Hop {
            address pool;
            uint8 kind;
            uint16 feeBps;
            bool zeroForOne;
        }
        function owner() external view returns (address);
        function vault() external view returns (address);
        function execute(address token, uint256 amount, Hop[] hops, uint256 minProfit, uint256 gasCompensation) external returns (uint256 profit);
    }
}
