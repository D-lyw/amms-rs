//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/**
 * @dev Not meant to be deployed. Use `GetMetricPropPoolMetaBatchRequest`
 *      deployment bytecode as eth_call payload (alloy deploy_builder().call_raw()).
 *
 *      Reads each pool's getImmutables() and the four fixed slots
 *      (slot0 / binTotals / notionalAccumulators / priceProvider) in one call.
 *      A failing pool is isolated with success=false instead of reverting the
 *      whole batch.
 */
contract GetMetricPropPoolMetaBatchRequest {
    constructor(address[] memory pools) {
        uint256 n = pools.length;
        bool[] memory success = new bool[](n);
        IMetricOmmPoolMeta.PoolImmutables[] memory immutables =
            new IMetricOmmPoolMeta.PoolImmutables[](n);
        bytes32[][] memory fixedSlots = new bytes32[][](n);

        bytes32[] memory slots = new bytes32[](4);
        slots[0] = bytes32(uint256(0));
        slots[1] = bytes32(uint256(1));
        slots[2] = bytes32(uint256(2));
        slots[3] = bytes32(uint256(3));

        for (uint256 i = 0; i < n; ++i) {
            IMetricOmmPoolMeta pool = IMetricOmmPoolMeta(pools[i]);
            try pool.getImmutables() returns (IMetricOmmPoolMeta.PoolImmutables memory imm) {
                try pool.extsload(slots) returns (bytes32[] memory values) {
                    if (values.length == 4) {
                        immutables[i] = imm;
                        fixedSlots[i] = values;
                        success[i] = true;
                    }
                } catch {}
            } catch {}
        }

        bytes memory encoded = abi.encode(success, immutables, fixedSlots);
        assembly {
            return(add(encoded, 0x20), mload(encoded))
        }
    }
}

interface IMetricOmmPoolMeta {
    struct PoolImmutables {
        address factory;
        address token0;
        address token1;
        uint256 token0ScaleMultiplier;
        uint256 token1ScaleMultiplier;
        uint256 initialScaledToken0PerShareE18;
        uint256 initialScaledToken1PerShareE18;
        uint256 minimalOperationalLiquidity;
        address immutablePriceProvider;
        int256 lowestBin;
        int256 highestBin;
        address extension1;
        address extension2;
        address extension3;
        address extension4;
        address extension5;
        address extension6;
        address extension7;
        uint256 beforeAddLiquidityOrder;
        uint256 afterAddLiquidityOrder;
        uint256 beforeRemoveLiquidityOrder;
        uint256 afterRemoveLiquidityOrder;
        uint256 beforeSwapOrder;
        uint256 afterSwapOrder;
    }

    function getImmutables() external view returns (PoolImmutables memory);

    function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory values);
}
