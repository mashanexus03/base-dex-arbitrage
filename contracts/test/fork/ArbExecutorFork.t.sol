// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ArbExecutor, IBalancerVault} from "../../src/ArbExecutor.sol";

/// @dev Cheatcodes used by the fork tests.
interface Vm {
    function envOr(string calldata name, string calldata defaultValue) external view returns (string memory);
    function envOr(string calldata name, bool defaultValue) external view returns (bool);
    function skip(bool skipTest) external;
    function createSelectFork(string calldata urlOrAlias) external returns (uint256);
    function deal(address account, uint256 newBalance) external;
}

interface IWETH {
    function deposit() external payable;
    function transfer(address to, uint256 amount) external returns (bool);
    function balanceOf(address) external view returns (uint256);
}

interface IV2Factory {
    function getPair(address a, address b) external view returns (address);
}

interface IAeroFactory {
    function getPool(address a, address b, bool stable) external view returns (address);
}

interface IV3Factory {
    function getPool(address a, address b, uint24 fee) external view returns (address);
}

interface ISyncPair {
    function token0() external view returns (address);
    function getReserves() external view returns (uint112, uint112, uint32);
    function sync() external;
}

/// @notice Runs the executor against real Base pools on a local fork.
///         Set BASE_RPC_URL (a Base mainnet HTTPS endpoint) to run them.
///         Without it every test is reported as SKIPPED, never as passed.
///         With FORK_TESTS_REQUIRED=true a missing BASE_RPC_URL is a failure
///         instead (the dedicated CI fork job sets it).
contract ArbExecutorForkTest {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address internal constant VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant WETH = 0x4200000000000000000000000000000000000006;
    address internal constant USDC = 0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913;
    address internal constant UNIV2_FACTORY = 0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6;
    address internal constant AERO_FACTORY = 0x420DD381b31aEf6683db6B902084cB0FFECe40Da;
    address internal constant UNIV3_FACTORY = 0x33128a8fC17869897dcE68Ed026d694621f6FDfD;

    ArbExecutor internal executor;
    bool internal forked;

    function setUp() public {
        string memory url = vm.envOr("BASE_RPC_URL", string(""));
        if (bytes(url).length == 0) {
            require(!vm.envOr("FORK_TESTS_REQUIRED", false), "FORK_TESTS_REQUIRED=true but BASE_RPC_URL is empty");
            return;
        }
        vm.createSelectFork(url);
        forked = true;
        executor = new ArbExecutor(address(this), IBalancerVault(VAULT));
    }

    /// Report the test as skipped (not passed) when there is no fork.
    modifier onlyForked() {
        if (!forked) vm.skip(true);
        _;
    }

    function _hop(address pool, uint8 kind, uint16 feeBps, bool zeroForOne) internal pure returns (ArbExecutor.Hop memory) {
        return ArbExecutor.Hop({pool: pool, kind: kind, feeBps: feeBps, zeroForOne: zeroForOne});
    }

    /// Make WETH cheap in the Uniswap V2 WETH/USDC pair by donating 10% of its WETH and syncing.
    /// Returns the pair and a borrow size that fits it.
    function _dislocateUniV2() internal returns (address pair, uint256 borrow) {
        pair = IV2Factory(UNIV2_FACTORY).getPair(WETH, USDC);
        require(pair != address(0), "no univ2 pair");
        (uint112 r0, uint112 r1,) = ISyncPair(pair).getReserves();
        uint256 wethReserve = ISyncPair(pair).token0() == WETH ? r0 : r1;
        uint256 donation = wethReserve / 10;
        vm.deal(address(this), donation);
        IWETH(WETH).deposit{value: donation}();
        IWETH(WETH).transfer(pair, donation);
        ISyncPair(pair).sync();
        borrow = wethReserve / 100;
    }

    function test_fork_roundTripWithoutGapReverts() public onlyForked {
        address v2 = IV2Factory(UNIV2_FACTORY).getPair(WETH, USDC);
        address aero = IAeroFactory(AERO_FACTORY).getPool(WETH, USDC, false);
        bool wethIs0 = ISyncPair(v2).token0() == WETH;
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(v2, 0, 30, wethIs0);
        hops[1] = _hop(aero, 1, 0, !wethIs0);
        // Without a real price gap, fees make the round trip lose money: it must revert.
        try executor.execute(WETH, 0.01 ether, hops, 0, 0) {
            revert("unprofitable trade succeeded");
        } catch {}
    }

    function test_fork_capturesDislocationAerodromeToUniV2() public onlyForked {
        (address v2, uint256 borrow) = _dislocateUniV2();
        address aero = IAeroFactory(AERO_FACTORY).getPool(WETH, USDC, false);
        require(aero != address(0), "no aerodrome pool");
        bool wethIs0 = ISyncPair(v2).token0() == WETH;
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(aero, 1, 0, wethIs0); // sell WETH where it is fairly priced
        hops[1] = _hop(v2, 0, 30, !wethIs0); // buy it back where it is cheap
        uint256 profit = executor.execute(WETH, borrow, hops, 0, 0);
        require(profit > 0, "no profit");
        require(IWETH(WETH).balanceOf(address(executor)) == profit, "profit not kept");
    }

    function test_fork_capturesDislocationUniV3ToUniV2() public onlyForked {
        (address v2, uint256 borrow) = _dislocateUniV2();
        address v3 = IV3Factory(UNIV3_FACTORY).getPool(WETH, USDC, 500);
        require(v3 != address(0), "no v3 pool");
        bool wethIs0 = ISyncPair(v2).token0() == WETH;
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(v3, 2, 0, wethIs0);
        hops[1] = _hop(v2, 0, 30, !wethIs0);
        uint256 profit = executor.execute(WETH, borrow, hops, 0, 0);
        require(profit > 0, "no profit");
    }
}
