//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

interface IMetadexSlipstreamV3Pool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function factory() external view returns (address);
    function tickSpacing() external view returns (int24);
    function liquidity() external view returns (uint128);
    function slot0()
        external
        view
        returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            bool unlocked
        );
}

interface IMetadexSlipstreamV3Factory {
    function tickSpacingToFee(int24 tickSpacing) external view returns (uint24);
    function defaultSwapHook() external view returns (address);
    function poolSwapHook(address pool) external view returns (address);
    function getPoolSwapHook(address pool) external view returns (address);
}

interface IMetadexSlipstreamV3Hook {
    function dynamicFeeConfig(address pool)
        external
        view
        returns (
            uint24 baseFee,
            uint24 feeCap,
            uint64 scalingFactor,
            bool initialFeeEnabled,
            uint24 initialFee
        );
    function defaultScalingFactor() external view returns (uint256);
    function defaultFeeCap() external view returns (uint256);
    function secondsAgo() external view returns (uint32);
    function mevTaxModule() external view returns (address);
}

interface IMetadexSlipstreamV3MevTaxModule {
    function priorityFeeMultiplier() external view returns (uint64);
    function minThreshold() external view returns (uint96);
    function baseFeeFactor() external view returns (uint96);
    function MEV_TAX_CAP() external view returns (uint24);
    function PRECISION() external view returns (uint256);
}

interface IMetadexSlipstreamV3ERC20 {
    function decimals() external view returns (uint8);
}

contract GetMetadexSlipstreamV3PoolDataBatchRequest {
    struct Slot0Data {
        uint256 sqrtPriceX96;
        int256 tick;
        uint256 liquidity;
        uint256 observationIndex;
        uint256 observationCardinality;
        uint256 observationCardinalityNext;
    }

    struct FeeConfigData {
        bool hookConfigOk;
        uint256 baseFee;
        uint256 feeCap;
        uint256 scalingFactor;
        bool initialFeeEnabled;
        uint256 initialFee;
        uint256 defaultScalingFactor;
        uint256 defaultFeeCap;
        uint256 secondsAgo;
        address mevTaxModule;
        bool mevTaxParsed;
        uint256 mevPriorityFeeMultiplier;
        uint256 mevMinThreshold;
        uint256 mevBaseFeeFactor;
        uint256 mevTaxCap;
        uint256 mevPrecision;
    }

    struct PoolData {
        bool ok;
        address token0;
        address token1;
        uint256 decimals0;
        uint256 decimals1;
        address factory;
        int256 tickSpacing;
        Slot0Data slot0;
        uint256 tickSpacingFee;
        address defaultSwapHook;
        address poolSwapHook;
        address swapHook;
        FeeConfigData fee;
        uint256 blockTimestamp;
    }

    constructor(address[] memory pools) {
        PoolData[] memory all = new PoolData[](pools.length);

        for (uint256 i = 0; i < pools.length; ++i) {
            address poolAddress = pools[i];
            if (poolAddress.code.length == 0) continue;

            PoolData memory data;

            address t0;
            address t1;
            try IMetadexSlipstreamV3Pool(poolAddress).token0() returns (address v) {
                t0 = v;
            } catch {
                continue;
            }
            try IMetadexSlipstreamV3Pool(poolAddress).token1() returns (address v) {
                t1 = v;
            } catch {
                continue;
            }
            if (t0 == address(0) || t1 == address(0)) continue;
            data.token0 = t0;
            data.token1 = t1;

            try IMetadexSlipstreamV3ERC20(t0).decimals() returns (uint8 d) {
                data.decimals0 = d;
            } catch {
                continue;
            }
            try IMetadexSlipstreamV3ERC20(t1).decimals() returns (uint8 d) {
                data.decimals1 = d;
            } catch {
                continue;
            }

            address factory;
            try IMetadexSlipstreamV3Pool(poolAddress).factory() returns (address v) {
                factory = v;
                data.factory = v;
            } catch {
                continue;
            }

            int24 tickSpacing;
            try IMetadexSlipstreamV3Pool(poolAddress).tickSpacing() returns (int24 v) {
                tickSpacing = v;
                data.tickSpacing = int256(v);
            } catch {
                continue;
            }

            try IMetadexSlipstreamV3Pool(poolAddress).slot0() returns (
                uint160 sqrtPriceX96,
                int24 tick,
                uint16 observationIndex,
                uint16 observationCardinality,
                uint16 observationCardinalityNext,
                bool
            ) {
                data.slot0.sqrtPriceX96 = sqrtPriceX96;
                data.slot0.tick = int256(tick);
                data.slot0.observationIndex = observationIndex;
                data.slot0.observationCardinality = observationCardinality;
                data.slot0.observationCardinalityNext = observationCardinalityNext;
            } catch {
                continue;
            }

            try IMetadexSlipstreamV3Pool(poolAddress).liquidity() returns (uint128 v) {
                data.slot0.liquidity = v;
            } catch {
                continue;
            }

            try IMetadexSlipstreamV3Factory(factory).tickSpacingToFee(tickSpacing) returns (uint24 v) {
                data.tickSpacingFee = v;
            } catch {}

            try IMetadexSlipstreamV3Factory(factory).defaultSwapHook() returns (address v) {
                data.defaultSwapHook = v;
            } catch {}

            try IMetadexSlipstreamV3Factory(factory).poolSwapHook(poolAddress) returns (address v) {
                data.poolSwapHook = v;
            } catch {}

            address hook;
            try IMetadexSlipstreamV3Factory(factory).getPoolSwapHook(poolAddress) returns (address v) {
                hook = v;
                data.swapHook = v;
            } catch {
                continue;
            }

            bool hookConfigOk = true;
            if (hook != address(0)) {
                try IMetadexSlipstreamV3Hook(hook).dynamicFeeConfig(poolAddress) returns (
                    uint24 baseFee,
                    uint24 feeCap,
                    uint64 scalingFactor,
                    bool initialFeeEnabled,
                    uint24 initialFee
                ) {
                    data.fee.baseFee = baseFee;
                    data.fee.feeCap = feeCap;
                    data.fee.scalingFactor = scalingFactor;
                    data.fee.initialFeeEnabled = initialFeeEnabled;
                    data.fee.initialFee = initialFee;
                } catch {
                    hookConfigOk = false;
                }
                try IMetadexSlipstreamV3Hook(hook).defaultScalingFactor() returns (uint256 v) {
                    data.fee.defaultScalingFactor = v;
                } catch {
                    hookConfigOk = false;
                }
                try IMetadexSlipstreamV3Hook(hook).defaultFeeCap() returns (uint256 v) {
                    data.fee.defaultFeeCap = v;
                } catch {
                    hookConfigOk = false;
                }
                try IMetadexSlipstreamV3Hook(hook).secondsAgo() returns (uint32 v) {
                    data.fee.secondsAgo = v;
                } catch {
                    hookConfigOk = false;
                }
                if (hookConfigOk) {
                    try IMetadexSlipstreamV3Hook(hook).mevTaxModule() returns (address mm) {
                        data.fee.mevTaxModule = mm;
                        if (mm != address(0)) {
                            try IMetadexSlipstreamV3MevTaxModule(mm).priorityFeeMultiplier() returns (uint64 m) {
                                try IMetadexSlipstreamV3MevTaxModule(mm).minThreshold() returns (uint96 mt) {
                                    try IMetadexSlipstreamV3MevTaxModule(mm).baseFeeFactor() returns (uint96 bf) {
                                        try IMetadexSlipstreamV3MevTaxModule(mm).MEV_TAX_CAP() returns (uint24 cap) {
                                            try IMetadexSlipstreamV3MevTaxModule(mm).PRECISION() returns (uint256 p) {
                                                data.fee.mevPriorityFeeMultiplier = m;
                                                data.fee.mevMinThreshold = mt;
                                                data.fee.mevBaseFeeFactor = bf;
                                                data.fee.mevTaxCap = cap;
                                                data.fee.mevPrecision = p;
                                                data.fee.mevTaxParsed = true;
                                            } catch {}
                                        } catch {}
                                    } catch {}
                                } catch {}
                            } catch {}
                        }
                    } catch {}
                }
            }
            data.fee.hookConfigOk = hookConfigOk;
            data.blockTimestamp = block.timestamp;
            data.ok = true;
            all[i] = data;
        }

        bytes memory abiEncodedData = abi.encode(all);
        assembly {
            let dataStart := add(abiEncodedData, 0x20)
            return(dataStart, sub(msize(), dataStart))
        }
    }
}
