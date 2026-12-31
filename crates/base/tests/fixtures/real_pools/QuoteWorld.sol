// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @dev Test token with any number of decimals; anyone may mint.
contract QuoteToken {
    uint8 public immutable decimals;
    string public symbol;
    mapping(address => uint256) public balanceOf;

    constructor(string memory s, uint8 d) { (symbol, decimals) = (s, d); }
    function mint(address to, uint256 a) external { balanceOf[to] += a; }
    function transfer(address to, uint256 a) external returns (bool) {
        balanceOf[msg.sender] -= a;
        balanceOf[to] += a;
        return true;
    }
}

interface IAnyPool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint256, uint256, uint256);
    function getAmountOut(uint256, address) external view returns (uint256);
    function swap(uint256, uint256, address, bytes calldata) external;
    function swap(address, bool, int256, uint160, bytes calldata) external returns (int256, int256);
}

/// @dev Owner of real Uniswap and Aerodrome contracts on a test chain: it can
///      call anything on them, and pays whatever a V3 pool asks for.
contract QuoteWorld {
    event Created(address at);

    function create(bytes calldata code) external {
        bytes memory c = code;
        address d;
        assembly { d := create(0, add(c, 32), mload(c)) }
        require(d != address(0), "create");
        emit Created(d);
    }

    function exec(address to, bytes calldata data) external {
        (bool ok, bytes memory out) = to.call(data);
        if (!ok) assembly { revert(add(out, 32), mload(out)) }
    }

    function voter() external view returns (address) { return address(this); }

    function _paid(address pool, bool zfo, uint256 amt) internal returns (address tin) {
        tin = zfo ? IAnyPool(pool).token0() : IAnyPool(pool).token1();
        QuoteToken(tin).mint(pool, amt);
    }

    function swapV2(address pool, bool zfo, uint256 amt) external {
        (uint256 r0, uint256 r1,) = IAnyPool(pool).getReserves();
        (uint256 rin, uint256 rout) = zfo ? (r0, r1) : (r1, r0);
        uint256 out = (amt * 997 * rout) / (rin * 1000 + amt * 997);
        _paid(pool, zfo, amt);
        IAnyPool(pool).swap(zfo ? 0 : out, zfo ? out : 0, address(this), "");
    }

    function swapAero(address pool, bool zfo, uint256 amt) external {
        address tin = zfo ? IAnyPool(pool).token0() : IAnyPool(pool).token1();
        uint256 out = IAnyPool(pool).getAmountOut(amt, tin);
        _paid(pool, zfo, amt);
        IAnyPool(pool).swap(zfo ? 0 : out, zfo ? out : 0, address(this), "");
    }

    function swapV3(address pool, bool zfo, uint256 amt) external {
        uint160 limit = zfo ? 4295128740 : 1461446703485210103287273052203988822378723970341;
        IAnyPool(pool).swap(address(this), zfo, int256(amt), limit, "");
    }

    function _pay(int256 x, int256 y) internal {
        if (x > 0) QuoteToken(IAnyPool(msg.sender).token0()).mint(msg.sender, uint256(x));
        if (y > 0) QuoteToken(IAnyPool(msg.sender).token1()).mint(msg.sender, uint256(y));
    }
    function uniswapV3MintCallback(uint256 x, uint256 y, bytes calldata) external { _pay(int256(x), int256(y)); }
    function uniswapV3SwapCallback(int256 x, int256 y, bytes calldata) external { _pay(x, y); }
}
