// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @dev Test token behind an upgradeable proxy: `upgrade(true)` switches it to
///      an implementation that burns 1% of every transfer.
contract TokenLogic {
    mapping(address => uint256) public balanceOf;
    uint256 internal constant BURN_BPS = 0;

    function burnBps() public pure virtual returns (uint256) { return 0; }
    function symbol() external pure returns (string memory) { return "TOK"; }
    function decimals() external pure returns (uint8) { return 18; }
    function mint(address to, uint256 a) external { balanceOf[to] += a; }
    function transfer(address to, uint256 a) external returns (bool) {
        balanceOf[msg.sender] -= a;
        balanceOf[to] += a - (a * burnBps()) / 10_000;
        return true;
    }
}

contract BurnLogic is TokenLogic {
    function burnBps() public pure override returns (uint256) { return 100; }
}

contract TokenProxy {
    // ERC-1967 implementation slot.
    bytes32 internal constant SLOT = 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;
    address internal immutable plain;
    address internal immutable burning;

    constructor(address _plain, address _burning) {
        (plain, burning) = (_plain, _burning);
        assembly { sstore(SLOT, _plain) }
    }
    function upgrade(bool burn) external {
        address to = burn ? burning : plain;
        assembly { sstore(SLOT, to) }
    }
    fallback() external {
        assembly {
            calldatacopy(0, 0, calldatasize())
            let ok := delegatecall(gas(), sload(SLOT), 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            switch ok case 0 { revert(0, returndatasize()) } default { return(0, returndatasize()) }
        }
    }
}

interface IAny {
    function createPair(address, address) external returns (address);
    function createPool(address, address, uint24) external returns (address);
    function createPool(address, address, bool) external returns (address);
    function setCustomFee(address, uint256) external;
    function setPauseState(bool) external;
    function initialize(uint160) external;
    function mint(address, int24, int24, uint128, bytes calldata) external returns (uint256, uint256);
    function burn(int24, int24, uint128) external returns (uint256, uint256);
    function mint(address) external returns (uint256);
    function swap(address, bool, int256, uint160, bytes calldata) external returns (int256, int256);
    function swap(uint256, uint256, address, bytes calldata) external;
    function getAmountOut(uint256, address) external view returns (uint256);
    function getReserves() external view returns (uint112, uint112, uint32);
}

/// @dev Deploys real Uniswap V2/V3, PancakeSwap V3 and Aerodrome pools for one
///      token pair from their creation code, and moves their state around.
contract RealPools {
    TokenLogic public a;
    TokenLogic public b;
    address public v2;
    address public u3;
    address public p3;
    address public av; // Aerodrome volatile
    address public st; // Aerodrome stable
    address public aeroFactory;

    constructor() {
        address plain = address(new TokenLogic());
        address burning = address(new BurnLogic());
        address x = address(new TokenProxy(plain, burning));
        address y = address(new TokenProxy(plain, burning));
        (a, b) = x < y ? (TokenLogic(x), TokenLogic(y)) : (TokenLogic(y), TokenLogic(x));
    }

    function _create(bytes memory code) internal returns (address d) {
        assembly { d := create(0, add(code, 32), mload(code)) }
        require(d != address(0), "create");
    }

    function makeV2(bytes calldata factoryCode) external {
        v2 = IAny(_create(bytes.concat(factoryCode, abi.encode(address(this))))).createPair(address(a), address(b));
        a.mint(v2, 103e21);
        b.mint(v2, 100e21);
        IAny(v2).mint(address(this));
    }

    function makeU3(bytes calldata factoryCode) external {
        u3 = IAny(_create(factoryCode)).createPool(address(a), address(b), uint24(500));
        IAny(u3).initialize(uint160(1 << 96));
        _positions(u3);
    }

    /// @dev PancakeSwap pools read their settings from the contract that deploys them.
    function parameters() external view returns (address, address, address, uint24, int24) {
        return (address(this), address(a), address(b), 500, 10);
    }

    function makeP3(bytes calldata poolCode) external {
        p3 = _create(poolCode);
        IAny(p3).initialize(uint160(1 << 96) + uint160(1 << 88)); // about 0.8% higher
        _positions(p3);
    }

    function makeAero(bytes calldata poolCode, bytes calldata factoryCode) external {
        aeroFactory = _create(bytes.concat(factoryCode, abi.encode(_create(poolCode))));
        av = IAny(aeroFactory).createPool(address(a), address(b), false);
        a.mint(av, 100e21);
        b.mint(av, 101e21);
        IAny(av).mint(address(this));
        st = IAny(aeroFactory).createPool(address(a), address(b), true);
        a.mint(st, 100e21);
        b.mint(st, 100e21);
        IAny(st).mint(address(this));
    }

    function voter() external view returns (address) { return address(this); }

    function _positions(address pool) internal {
        IAny(pool).mint(address(this), -600, 600, 1e24, "");
        IAny(pool).mint(address(this), -100, 100, 5e23, "");
    }

    function addPosition(address pool, int24 lo, int24 hi, uint128 l) external {
        IAny(pool).mint(address(this), lo, hi, l, "");
    }

    function removePosition(address pool, int24 lo, int24 hi, uint128 l) external {
        IAny(pool).burn(lo, hi, l);
    }

    function setAeroFee(address pool, uint256 fee) external { IAny(aeroFactory).setCustomFee(pool, fee); }
    function pauseAero(bool on) external { IAny(aeroFactory).setPauseState(on); }

    /// @dev Swap on every pool, token0 in when `zfo`.
    function moveAll(bool zfo, uint256 amt) external {
        uint160 limit = zfo ? 4295128740 : 1461446703485210103287273052203988822378723970341;
        IAny(u3).swap(address(this), zfo, int256(amt), limit, "");
        IAny(p3).swap(address(this), zfo, int256(amt), limit, "");
        TokenLogic tin = zfo ? a : b;
        (uint112 r0, uint112 r1,) = IAny(v2).getReserves();
        (uint256 rin, uint256 rout) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 out = (amt * 9970 * rout) / (rin * 10_000 + amt * 9970);
        tin.mint(v2, amt);
        IAny(v2).swap(zfo ? 0 : out, zfo ? out : 0, address(this), "");
        address[2] memory aero = [av, st];
        for (uint256 i = 0; i < 2; i++) {
            out = IAny(aero[i]).getAmountOut(amt, address(tin));
            tin.mint(aero[i], amt);
            IAny(aero[i]).swap(zfo ? 0 : out, zfo ? out : 0, address(this), "");
        }
    }

    function _pay(int256 x, int256 y) internal {
        if (x > 0) a.mint(msg.sender, uint256(x));
        if (y > 0) b.mint(msg.sender, uint256(y));
    }
    function uniswapV3MintCallback(uint256 x, uint256 y, bytes calldata) external { _pay(int256(x), int256(y)); }
    function pancakeV3MintCallback(uint256 x, uint256 y, bytes calldata) external { _pay(int256(x), int256(y)); }
    function uniswapV3SwapCallback(int256 x, int256 y, bytes calldata) external { _pay(x, y); }
    function pancakeV3SwapCallback(int256 x, int256 y, bytes calldata) external { _pay(x, y); }
}
