// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {ArbExecutor, IBalancerVault} from "../src/ArbExecutor.sol";
import {MockToken, MockPair, MockVault, MockV3Pool} from "./Mocks.sol";

/// @dev The few Foundry cheatcodes these tests use (no forge-std dependency).
interface Vm {
    function prank(address sender) external;
    function deal(address account, uint256 newBalance) external;
    function expectRevert(bytes4 selector) external;
    function expectRevert() external;
}

contract ArbExecutorTest {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address internal constant OWNER = address(0xA11CE);
    address internal constant STRANGER = address(0xBAD);

    MockToken internal weth;
    MockToken internal usdc;
    MockPair internal cheapPool; // WETH is cheap here (2700 USDC)
    MockPair internal dearPool; // WETH is dear here (3000 USDC)
    MockV3Pool internal cheapV3; // V3-shaped pool, WETH cheap
    MockVault internal vault;
    ArbExecutor internal executor;

    function setUp() public {
        weth = new MockToken();
        usdc = new MockToken();
        vault = new MockVault();
        executor = new ArbExecutor(OWNER, IBalancerVault(address(vault)));

        // token0 = WETH, token1 = USDC everywhere.
        dearPool = new MockPair(address(weth), address(usdc), 30);
        cheapPool = new MockPair(address(weth), address(usdc), 30);
        cheapV3 = new MockV3Pool(address(weth), address(usdc), 30);
        weth.mint(address(dearPool), 1_000e18);
        usdc.mint(address(dearPool), 3_000_000e18);
        dearPool.sync();
        weth.mint(address(cheapPool), 1_000e18);
        usdc.mint(address(cheapPool), 2_700_000e18);
        cheapPool.sync();
        weth.mint(address(cheapV3), 1_000e18);
        usdc.mint(address(cheapV3), 2_700_000e18);

        weth.mint(address(vault), 10_000e18);
    }

    function _hop(address pool, uint8 kind, bool zeroForOne) internal pure returns (ArbExecutor.Hop memory) {
        return ArbExecutor.Hop({pool: pool, kind: kind, feeBps: 30, zeroForOne: zeroForOne});
    }

    /// Borrow WETH, sell it where it is dear (for USDC), buy it back where it is cheap.
    function _route(address buyBack, uint8 buyBackKind) internal view returns (ArbExecutor.Hop[] memory hops) {
        hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(address(dearPool), 0, true);
        hops[1] = _hop(buyBack, buyBackKind, false);
    }

    function _check(bool ok, string memory why) internal pure {
        require(ok, why);
    }

    function test_profitableTradeKeepsProfit() public {
        vm.prank(OWNER);
        uint256 profit = executor.execute(address(weth), 20e18, _route(address(cheapPool), 0), 0, 0);
        _check(profit > 0, "no profit");
        _check(weth.balanceOf(address(executor)) == profit, "profit not kept");
        _check(weth.balanceOf(address(vault)) == 10_000e18, "vault not repaid");
    }

    function test_aerodromeKindWorks() public {
        vm.prank(OWNER);
        uint256 profit = executor.execute(address(weth), 20e18, _route(address(cheapPool), 1), 0, 0);
        _check(profit > 0, "no profit");
    }

    function test_v3KindWorks() public {
        vm.prank(OWNER);
        uint256 profit = executor.execute(address(weth), 20e18, _route(address(cheapV3), 2), 0, 0);
        _check(profit > 0, "no profit");
        _check(weth.balanceOf(address(vault)) == 10_000e18, "vault not repaid");
    }

    function test_revertsWhenProfitBelowMinimum() public {
        vm.prank(OWNER);
        vm.expectRevert();
        executor.execute(address(weth), 20e18, _route(address(cheapPool), 0), 1_000e18, 0);
    }

    function test_gasCompensationCountsAgainstProfit() public {
        vm.prank(OWNER);
        vm.expectRevert();
        executor.execute(address(weth), 20e18, _route(address(cheapPool), 0), 0, 1_000e18);
    }

    function test_revertsWhenRouteLosesMoney() public {
        // Reverse direction: sell where cheap, buy where dear.
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(address(cheapPool), 0, true);
        hops[1] = _hop(address(dearPool), 0, false);
        vm.prank(OWNER);
        vm.expectRevert();
        executor.execute(address(weth), 20e18, hops, 0, 0);
    }

    function test_existingBalanceCannotSubsidiseALoss() public {
        // Profits already in the contract must not be spent to cover a losing route.
        weth.mint(address(executor), 100e18);
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(address(cheapPool), 0, true);
        hops[1] = _hop(address(dearPool), 0, false);
        vm.prank(OWNER);
        try executor.execute(address(weth), 20e18, hops, 0, 0) {
            revert("loss was subsidised");
        } catch (bytes memory err) {
            _check(bytes4(err) == ArbExecutor.InsufficientProfit.selector, "wrong revert");
        }
        _check(weth.balanceOf(address(executor)) == 100e18, "balance changed");
    }

    function test_accountsForFlashLoanFee() public {
        vault.setFeeBps(10_000); // absurd 100% fee: no route can cover it
        vm.prank(OWNER);
        vm.expectRevert();
        executor.execute(address(weth), 20e18, _route(address(cheapPool), 0), 0, 0);
    }

    function test_onlyOwnerCanExecute() public {
        ArbExecutor.Hop[] memory hops = _route(address(cheapPool), 0);
        vm.prank(STRANGER);
        vm.expectRevert(ArbExecutor.NotOwner.selector);
        executor.execute(address(weth), 20e18, hops, 0, 0);
    }

    function test_callbackRejectsNonVault() public {
        address[] memory tokens = new address[](1);
        uint256[] memory amounts = new uint256[](1);
        vm.expectRevert(ArbExecutor.NotVault.selector);
        executor.receiveFlashLoan(tokens, amounts, amounts, "");
    }

    function test_callbackRejectsUnrequestedLoan() public {
        address[] memory tokens = new address[](1);
        tokens[0] = address(weth);
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = 1e18;
        vm.expectRevert();
        vault.flashLoan(address(executor), tokens, amounts, abi.encode(_route(address(cheapPool), 0)));
    }

    function test_v3CallbackRejectsStrangers() public {
        weth.mint(address(executor), 5e18);
        vm.prank(STRANGER);
        vm.expectRevert(ArbExecutor.UnexpectedCallback.selector);
        executor.uniswapV3SwapCallback(int256(5e18), 0, abi.encode(address(weth)));
    }

    function test_rejectsRouteNotEndingInBorrowedToken() public {
        ArbExecutor.Hop[] memory hops = new ArbExecutor.Hop[](2);
        hops[0] = _hop(address(dearPool), 0, true);
        hops[1] = _hop(address(cheapPool), 0, true);
        vm.prank(OWNER);
        vm.expectRevert(ArbExecutor.BadRoute.selector);
        executor.execute(address(weth), 20e18, hops, 0, 0);
    }

    function test_ownerCanWithdrawProfit() public {
        vm.prank(OWNER);
        uint256 profit = executor.execute(address(weth), 20e18, _route(address(cheapPool), 0), 0, 0);
        vm.prank(OWNER);
        executor.withdraw(address(weth), OWNER, profit);
        _check(weth.balanceOf(OWNER) == profit, "withdraw failed");
    }

    function test_strangerCannotWithdrawOrRescue() public {
        vm.prank(STRANGER);
        vm.expectRevert(ArbExecutor.NotOwner.selector);
        executor.withdraw(address(weth), STRANGER, 1);
        vm.prank(STRANGER);
        vm.expectRevert(ArbExecutor.NotOwner.selector);
        executor.rescueETH(payable(STRANGER), 1);
    }

    function test_ownerCanRescueETH() public {
        vm.deal(address(executor), 1 ether);
        vm.prank(OWNER);
        executor.rescueETH(payable(OWNER), 1 ether);
        _check(OWNER.balance == 1 ether, "rescue failed");
    }
}
