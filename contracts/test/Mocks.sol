// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @dev Plain ERC20 with an open mint, for tests only.
contract MockToken {
    mapping(address => uint256) public balanceOf;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        require(balanceOf[msg.sender] >= amount, "balance");
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

/// @dev Constant-product pair that enforces the Uniswap V2 fee-adjusted K check.
///      With `aerodromeMath` it also exposes Aerodrome's getAmountOut.
contract MockPair {
    address public token0;
    address public token1;
    uint112 internal reserve0;
    uint112 internal reserve1;
    uint256 public feeBps;

    constructor(address _token0, address _token1, uint256 _feeBps) {
        token0 = _token0;
        token1 = _token1;
        feeBps = _feeBps;
    }

    function sync() public {
        reserve0 = uint112(MockToken(token0).balanceOf(address(this)));
        reserve1 = uint112(MockToken(token1).balanceOf(address(this)));
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, 0);
    }

    /// @dev Aerodrome volatile formula: fee first, then x*y=k.
    function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256) {
        (uint256 rIn, uint256 rOut) = tokenIn == token0 ? (reserve0, reserve1) : (reserve1, reserve0);
        amountIn -= (amountIn * feeBps) / 10_000;
        return (amountIn * rOut) / (rIn + amountIn);
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        if (amount0Out > 0) MockToken(token0).transfer(to, amount0Out);
        if (amount1Out > 0) MockToken(token1).transfer(to, amount1Out);
        uint256 b0 = MockToken(token0).balanceOf(address(this));
        uint256 b1 = MockToken(token1).balanceOf(address(this));
        uint256 in0 = b0 > reserve0 - amount0Out ? b0 - (reserve0 - amount0Out) : 0;
        uint256 in1 = b1 > reserve1 - amount1Out ? b1 - (reserve1 - amount1Out) : 0;
        require(in0 > 0 || in1 > 0, "no input");
        uint256 adj0 = b0 * 10_000 - in0 * feeBps;
        uint256 adj1 = b1 * 10_000 - in1 * feeBps;
        require(adj0 * adj1 >= uint256(reserve0) * reserve1 * 1e8, "K");
        sync();
    }
}

interface IFlashLoanRecipient {
    function receiveFlashLoan(
        address[] memory tokens,
        uint256[] memory amounts,
        uint256[] memory feeAmounts,
        bytes memory userData
    ) external;
}

/// @dev Balancer-like vault: lends, calls back, then checks it was repaid (plus fee).
contract MockVault {
    uint256 public feeBps;

    function setFeeBps(uint256 _feeBps) external {
        feeBps = _feeBps;
    }

    function flashLoan(address recipient, address[] memory tokens, uint256[] memory amounts, bytes memory userData)
        external
    {
        uint256[] memory fees = new uint256[](tokens.length);
        uint256[] memory before = new uint256[](tokens.length);
        for (uint256 i = 0; i < tokens.length; i++) {
            before[i] = MockToken(tokens[i]).balanceOf(address(this));
            fees[i] = (amounts[i] * feeBps) / 10_000;
            MockToken(tokens[i]).transfer(recipient, amounts[i]);
        }
        IFlashLoanRecipient(recipient).receiveFlashLoan(tokens, amounts, fees, userData);
        for (uint256 i = 0; i < tokens.length; i++) {
            require(MockToken(tokens[i]).balanceOf(address(this)) >= before[i] + fees[i], "not repaid");
        }
    }
}

interface IV3SwapCallback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

/// @dev Uniswap V3 shaped pool backed by constant-product math (fee in bps).
///      Sends output first, calls back, then checks it was paid, like the real pool.
contract MockV3Pool {
    address public token0;
    address public token1;
    uint256 public feeBps;

    constructor(address _token0, address _token1, uint256 _feeBps) {
        token0 = _token0;
        token1 = _token1;
        feeBps = _feeBps;
    }

    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1)
    {
        require(amountSpecified > 0, "exact input only");
        uint256 amountIn = uint256(amountSpecified);
        address tIn = zeroForOne ? token0 : token1;
        uint256 rIn = MockToken(tIn).balanceOf(address(this));
        uint256 out = _quote(tIn, zeroForOne ? token1 : token0, amountIn, rIn);
        MockToken(zeroForOne ? token1 : token0).transfer(recipient, out);
        (amount0, amount1) = zeroForOne ? (int256(amountIn), -int256(out)) : (-int256(out), int256(amountIn));
        IV3SwapCallback(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        require(MockToken(tIn).balanceOf(address(this)) >= rIn + amountIn, "IIA");
    }

    function _quote(address, address tOut, uint256 amountIn, uint256 rIn) internal view returns (uint256) {
        uint256 rOut = MockToken(tOut).balanceOf(address(this));
        uint256 inWithFee = amountIn * (10_000 - feeBps);
        return (inWithFee * rOut) / (rIn * 10_000 + inWithFee);
    }
}
