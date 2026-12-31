// SPDX-License-Identifier: MIT
// Test fixture for the ignored Anvil test in crates/base/src/worker.rs
// (`anvil_reload_replay_and_drift`). A minimal V3-shaped pool whose price and
// liquidity can be moved and that emits Uniswap V3 `Mint` events.
// Rebuild MovingPool.bin with: solc 0.8.28 --bin MovingPool.sol (MovingPool part); Multicall3.bin-runtime with --bin-runtime
pragma solidity 0.8.28;

contract MovingPool {
    event Mint(
        address sender,
        address indexed owner,
        int24 indexed tickLower,
        int24 indexed tickUpper,
        uint128 amount,
        uint256 amount0,
        uint256 amount1
    );

    uint160 sp = uint160(1) << 96;
    int24 t;
    uint128 public liquidity = 1000;
    int24 public tickSpacing = 10;

    function slot0() external view returns (uint160, int24, uint16, uint16, uint16, uint8, bool) {
        return (sp, t, 0, 1, 1, 0, true);
    }

    function tickBitmap(int16) external pure returns (uint256) {
        return 0;
    }

    function ticks(int24) external pure returns (uint128, int128, uint256, uint256, int56, uint160, uint32, bool) {
        return (0, 0, 0, 0, 0, 0, 0, false);
    }

    /// Add liquidity over [-100, 100), which contains the current tick 0.
    function mint(uint128 amount) external {
        liquidity += amount;
        emit Mint(msg.sender, msg.sender, -100, 100, amount, 0, 0);
    }

    /// Move the price without an event (what a missed event looks like to the bot).
    function move(uint160 s, int24 tk) external {
        sp = s;
        t = tk;
    }
}

/// Minimal Multicall3 (aggregate3 only) for Anvil, installed with
/// anvil_setCode at the canonical address. Rebuild Multicall3.bin-runtime with:
/// solc 0.8.28 --bin-runtime MovingPool.sol
contract Multicall3 {
    struct Call3 {
        address target;
        bool allowFailure;
        bytes callData;
    }

    struct Result {
        bool success;
        bytes returnData;
    }

    function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory r) {
        r = new Result[](calls.length);
        for (uint256 i; i < calls.length; i++) {
            (bool ok, bytes memory d) = calls[i].target.staticcall(calls[i].callData);
            require(ok || calls[i].allowFailure, "call failed");
            r[i] = Result(ok, d);
        }
    }
}
