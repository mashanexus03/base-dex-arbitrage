// SPDX-License-Identifier: GPL-2.0-or-later
pragma solidity =0.7.6;
import './UniswapV3Factory.sol';
import './interfaces/IUniswapV3Pool.sol';
import './libraries/TickMath.sol';
contract Tok {
    mapping(address => uint256) public balanceOf;
    function mint(address to, uint256 a) external { balanceOf[to] += a; }
    function transfer(address to, uint256 a) external returns (bool) { require(balanceOf[msg.sender] >= a, 'bal'); balanceOf[msg.sender] -= a; balanceOf[to] += a; return true; }
}
contract Harness {
    UniswapV3Factory public f;
    IUniswapV3Pool public pool;
    constructor(UniswapV3Factory _f) { f = _f; }
    function setup(uint24 fee, uint160 sqrtP, int24[6] calldata lowers, int24[6] calldata uppers, uint128[6] calldata amts) external {
        Tok a = new Tok(); Tok b = new Tok();
        pool = IUniswapV3Pool(f.createPool(address(a), address(b), fee));
        pool.initialize(sqrtP);
        for (uint i = 0; i < 6; i++) if (amts[i] > 0) pool.mint(address(this), lowers[i], uppers[i], amts[i], '');
    }
    function uniswapV3MintCallback(uint256 a0, uint256 a1, bytes calldata) external { Tok(pool.token0()).mint(msg.sender, a0); Tok(pool.token1()).mint(msg.sender, a1); }
    function uniswapV3SwapCallback(int256 d0, int256 d1, bytes calldata) external { if (d0 > 0) Tok(pool.token0()).mint(msg.sender, uint256(d0)); if (d1 > 0) Tok(pool.token1()).mint(msg.sender, uint256(d1)); }
    function state() external view returns (uint160 sqrtP, int24 tick, uint128 liq, int24 spacing) { (sqrtP, tick,,,,,) = pool.slot0(); liq = pool.liquidity(); spacing = pool.tickSpacing(); }
    function tickInfo(int24 t) external view returns (uint128 gross, int128 net) { (gross, net,,,,,,) = pool.ticks(t); }
    function swap(bool zfo, int256 amt) external returns (int256 a0, int256 a1) { return pool.swap(address(this), zfo, amt, zfo ? TickMath.MIN_SQRT_RATIO + 1 : TickMath.MAX_SQRT_RATIO - 1, ''); }
}
