// SPDX-License-Identifier: GPL-2.0-or-later
pragma solidity =0.7.6;
import "/tmp/v3lib/TickMath.sol";
import "/tmp/v3lib/SwapMath.sol";
contract V3Diff {
    function tick(int24 t) external pure returns (uint160) { return TickMath.getSqrtRatioAtTick(t); }
    function step(uint160 cur, uint160 target, uint128 liq, int256 rem, uint24 fee) external pure returns (uint160 next, uint256 ain, uint256 aout, uint256 f) {
        return SwapMath.computeSwapStep(cur, target, liq, rem, fee);
    }
}
