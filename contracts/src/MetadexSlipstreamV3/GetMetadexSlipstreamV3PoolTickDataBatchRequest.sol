//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/**
 * @dev Batch fetch tick data for MetaDEX03 Slipstream V3 pools.
 *      The new Tick.Info struct has 10 fields; only liquidityGross/liquidityNet/
 *      initialized are needed for local swap simulation.
 */
contract GetMetadexSlipstreamV3PoolTickDataBatchRequest {
    struct TickDataInfo {
        address pool;
        int24[] ticks;
    }

    struct TickInfo {
        uint128 liquidityGross;
        int128 liquidityNet;
        bool initialized;
    }

    constructor(TickDataInfo[] memory allPoolInfo) {
        TickInfo[][] memory tickInfoReturn = new TickInfo[][](allPoolInfo.length);

        for (uint256 i = 0; i < allPoolInfo.length; ++i) {
            TickInfo[] memory tickInfo = new TickInfo[](allPoolInfo[i].ticks.length);
            for (uint256 j = 0; j < allPoolInfo[i].ticks.length; ++j) {
                try ICLPoolTick(allPoolInfo[i].pool).ticks(allPoolInfo[i].ticks[j]) returns (
                    uint128 liquidityGross,
                    int128 liquidityNet,
                    int128,
                    uint256,
                    uint256,
                    uint256,
                    int56,
                    uint160,
                    uint32,
                    bool initialized
                ) {
                    tickInfo[j] = TickInfo({
                        liquidityGross: liquidityGross,
                        liquidityNet: liquidityNet,
                        initialized: initialized
                    });
                } catch {
                    continue;
                }
            }
            tickInfoReturn[i] = tickInfo;
        }

        bytes memory abiEncodedData = abi.encode(tickInfoReturn);
        assembly {
            let dataStart := add(abiEncodedData, 0x20)
            return(dataStart, sub(msize(), dataStart))
        }
    }
}

interface ICLPoolTick {
    function ticks(int24 tick)
        external
        view
        returns (
            uint128 liquidityGross,
            int128 liquidityNet,
            int128 stakedLiquidityNet,
            uint256 feeGrowthOutside0X128,
            uint256 feeGrowthOutside1X128,
            uint256 rewardGrowthOutsideX128,
            int56 tickCumulativeOutside,
            uint160 secondsPerLiquidityOutsideX128,
            uint32 secondsOutside,
            bool initialized
        );
}
