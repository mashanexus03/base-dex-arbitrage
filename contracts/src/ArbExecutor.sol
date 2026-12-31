// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @notice Minimal ERC20 surface used by the executor.
interface IERC20 {
    function balanceOf(address account) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

/// @notice Balancer V2 Vault flash loan entry point (same address on every chain,
///         including Base: 0xBA12222222228d8Ba445958a75a0704d566BF2C8).
interface IBalancerVault {
    function flashLoan(address recipient, address[] memory tokens, uint256[] memory amounts, bytes memory userData)
        external;
}

/// @notice Swap surface shared by Uniswap V2 pairs and Aerodrome pools.
interface IPair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IUniV2Pair is IPair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
}

/// @dev Aerodrome pools compute their own output for both volatile and stable curves.
interface IAerodromePool is IPair {
    function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
}

/// @notice Uniswap V3 style concentrated-liquidity pool (also PancakeSwap V3, Aerodrome Slipstream).
interface IV3Pool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1);
}

/// @title ArbExecutor
/// @notice Borrows one token with a Balancer flash loan, routes it through 2+ pools
///         (Uniswap V2 forks, Aerodrome volatile/stable, Uniswap V3 forks) by calling
///         each pool's `swap()` directly, repays the loan, and keeps the profit.
///
///         Hard profit guard: after the loan is repaid the contract's balance of the
///         borrowed token must be at least `startingBalance + minProfit + gasCompensation`,
///         otherwise the entire transaction reverts and only gas is spent.
/// @dev    Only the owner can trade, withdraw or rescue. The flash-loan callback only
///         accepts the exact trade the owner just started, and the V3 swap callback
///         only pays the pool currently being swapped with.
contract ArbExecutor {
    uint8 internal constant KIND_UNIV2 = 0; // x*y=k, fee in bps from input
    uint8 internal constant KIND_AERODROME = 1; // pool.getAmountOut (volatile or stable)
    uint8 internal constant KIND_V3 = 2; // concentrated liquidity, swap callback

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    struct Hop {
        address pool;
        uint8 kind;
        uint16 feeBps; // KIND_UNIV2 only
        bool zeroForOne; // true: token0 in, token1 out
    }

    address public immutable owner;
    IBalancerVault public immutable vault;

    /// @dev Hash of the trade in flight; zero when idle.
    bytes32 private transient pendingTrade;
    /// @dev V3 pool we are swapping with right now; zero otherwise.
    address private transient activeV3Pool;

    event Executed(address indexed token, uint256 amount, uint256 profit);

    error NotOwner();
    error NotVault();
    error UnexpectedCallback();
    error BadRoute();
    error UnknownKind(uint8 kind);
    error InsufficientProfit(uint256 endingBalance, uint256 required);
    error TransferFailed();

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    constructor(address _owner, IBalancerVault _vault) {
        owner = _owner;
        vault = _vault;
    }

    /// @notice Run one arbitrage: borrow `amount` of `token`, swap along `hops`, repay, keep the profit.
    /// @param minProfit       smallest acceptable profit in `token` units
    /// @param gasCompensation gas cost of this transaction expressed in `token` units
    /// @return profit         increase in this contract's `token` balance
    function execute(address token, uint256 amount, Hop[] calldata hops, uint256 minProfit, uint256 gasCompensation)
        external
        onlyOwner
        returns (uint256 profit)
    {
        if (hops.length < 2) revert BadRoute();
        uint256 startingBalance = IERC20(token).balanceOf(address(this));

        bytes memory userData = abi.encode(hops);
        pendingTrade = keccak256(abi.encode(token, amount, userData));

        address[] memory tokens = new address[](1);
        tokens[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amount;
        vault.flashLoan(address(this), tokens, amounts, userData);

        // The callback clears pendingTrade; if it is still set the callback never ran.
        if (pendingTrade != bytes32(0)) revert UnexpectedCallback();

        uint256 endingBalance = IERC20(token).balanceOf(address(this));
        uint256 required = startingBalance + minProfit + gasCompensation;
        if (endingBalance < required) revert InsufficientProfit(endingBalance, required);

        profit = endingBalance - startingBalance;
        emit Executed(token, amount, profit);
    }

    /// @notice Balancer flash loan callback.
    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external {
        if (msg.sender != address(vault)) revert NotVault();
        if (tokens.length != 1 || pendingTrade != keccak256(abi.encode(tokens[0], amounts[0], userData))) {
            revert UnexpectedCallback();
        }
        pendingTrade = bytes32(0);

        Hop[] memory hops = abi.decode(userData, (Hop[]));
        address tokenIn = tokens[0];
        uint256 amountIn = amounts[0];
        for (uint256 i = 0; i < hops.length; i++) {
            (tokenIn, amountIn) = _swap(hops[i], tokenIn, amountIn);
        }
        if (tokenIn != tokens[0]) revert BadRoute();

        // Repay. If the route lost money this fails here or at the profit guard in execute().
        _transfer(tokens[0], address(vault), amounts[0] + feeAmounts[0]);
    }

    /// @notice Uniswap V3 swap callback: pay the pool what it is owed.
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    /// @notice PancakeSwap V3 uses the same callback under another name.
    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    /// @notice Move profits (or any stuck token) out of the contract.
    function withdraw(address token, address to, uint256 amount) external onlyOwner {
        _transfer(token, to, amount);
    }

    /// @notice Rescue native ETH sent to the contract by mistake.
    function rescueETH(address payable to, uint256 amount) external onlyOwner {
        (bool ok,) = to.call{value: amount}("");
        if (!ok) revert TransferFailed();
    }

    function _swap(Hop memory hop, address tokenIn, uint256 amountIn)
        internal
        returns (address tokenOut, uint256 amountOut)
    {
        if (hop.kind == KIND_V3) return _swapV3(hop, tokenIn, amountIn);

        IPair pair = IPair(hop.pool);
        address t0 = pair.token0();
        address t1 = pair.token1();
        if (tokenIn != (hop.zeroForOne ? t0 : t1)) revert BadRoute();
        tokenOut = hop.zeroForOne ? t1 : t0;

        if (hop.kind == KIND_UNIV2) {
            (uint112 r0, uint112 r1,) = IUniV2Pair(hop.pool).getReserves();
            (uint256 rIn, uint256 rOut) = hop.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
            uint256 inWithFee = amountIn * (10_000 - hop.feeBps);
            amountOut = (inWithFee * rOut) / (rIn * 10_000 + inWithFee);
        } else if (hop.kind == KIND_AERODROME) {
            amountOut = IAerodromePool(hop.pool).getAmountOut(amountIn, tokenIn);
        } else {
            revert UnknownKind(hop.kind);
        }

        _transfer(tokenIn, hop.pool, amountIn);
        (uint256 out0, uint256 out1) = hop.zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
        pair.swap(out0, out1, address(this), "");
    }

    function _swapV3(Hop memory hop, address tokenIn, uint256 amountIn)
        internal
        returns (address tokenOut, uint256 amountOut)
    {
        IV3Pool pool = IV3Pool(hop.pool);
        address t0 = pool.token0();
        address t1 = pool.token1();
        if (tokenIn != (hop.zeroForOne ? t0 : t1)) revert BadRoute();
        tokenOut = hop.zeroForOne ? t1 : t0;

        activeV3Pool = hop.pool;
        (int256 a0, int256 a1) = pool.swap(
            address(this),
            hop.zeroForOne,
            int256(amountIn),
            hop.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(tokenIn)
        );
        activeV3Pool = address(0);
        int256 outDelta = hop.zeroForOne ? a1 : a0;
        amountOut = uint256(-outDelta);
    }

    function _v3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) internal {
        if (msg.sender != activeV3Pool || activeV3Pool == address(0)) revert UnexpectedCallback();
        address tokenIn = abi.decode(data, (address));
        uint256 owed = amount0Delta > 0 ? uint256(amount0Delta) : uint256(amount1Delta);
        _transfer(tokenIn, msg.sender, owed);
    }

    /// @dev Transfer that works for tokens that return nothing as well as bool.
    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory data) = token.call(abi.encodeCall(IERC20.transfer, (to, amount)));
        if (!ok || (data.length != 0 && !abi.decode(data, (bool)))) revert TransferFailed();
    }
}
