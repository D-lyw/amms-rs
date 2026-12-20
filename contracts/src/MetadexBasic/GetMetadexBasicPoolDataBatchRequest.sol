//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

interface IMetadexBasicPool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function metadata()
        external
        view
        returns (uint256 dec0, uint256 dec1, uint256 r0, uint256 r1, address t0, address t1);
    function factory() external view returns (address);
    function POOL_TYPE() external view returns (bytes32);
}

interface IMetadexBasicFactory {
    function getBaseFee(
        address _pool,
        address _caller,
        uint256 _amount0In,
        uint256 _amount1In,
        uint256 _reserve0,
        uint256 _reserve1
    ) external view returns (uint256);

    function defaultFee() external view returns (uint256);
    function feeModule() external view returns (address);
    function mevTaxModule() external view returns (address);
    function isPaused() external view returns (bool);
}

interface IMetadexBasicFeeModule {
    function customFee(address _pool) external view returns (uint24);
}

interface IMetadexBasicMevTaxModule {
    function priorityFeeMultiplier() external view returns (uint64);
    function minThreshold() external view returns (uint96);
    function baseFeeFactor() external view returns (uint96);
    function MEV_TAX_CAP() external view returns (uint24);
    function PRECISION() external view returns (uint256);
}

interface IMetadexBasicERC20 {
    function decimals() external view returns (uint8);
}

/**
 * @dev Batch-fetches the MetaDEX03 Basic (V2 stable / volatile) pool state needed by
 *      local swap simulation. Not meant to be deployed: use the constructor as
 *      eth_call deployment payload (same pattern as the other batch request contracts).
 */
contract GetMetadexBasicPoolDataBatchRequest {
    struct PoolData {
        bool ok;
        address token0;
        address token1;
        uint256 reserve0;
        uint256 reserve1;
        uint256 decimals0;
        uint256 decimals1;
        address factory;
        uint256 baseFee;
        uint256 defaultFee;
        uint256 customFee;
        bool customFeeOk;
        address feeModule;
        address mevTaxModule;
        bool paused;
        bool stable;
        bool mevTaxParsed;
        uint256 mevPriorityFeeMultiplier;
        uint256 mevMinThreshold;
        uint256 mevBaseFeeFactor;
        uint256 mevTaxCap;
        uint256 mevPrecision;
    }

    constructor(address[] memory pools) {
        PoolData[] memory all = new PoolData[](pools.length);

        for (uint256 i = 0; i < pools.length; ++i) {
            address poolAddress = pools[i];
            if (poolAddress.code.length == 0) continue;

            PoolData memory data;

            try IMetadexBasicPool(poolAddress).metadata() returns (
                uint256,
                uint256,
                uint256 r0,
                uint256 r1,
                address t0,
                address t1
            ) {
                if (t0 == address(0) || t1 == address(0)) continue;
                data.token0 = t0;
                data.token1 = t1;
                data.reserve0 = r0;
                data.reserve1 = r1;

                try IMetadexBasicERC20(t0).decimals() returns (uint8 d0) {
                    data.decimals0 = d0;
                } catch {
                    continue;
                }
                try IMetadexBasicERC20(t1).decimals() returns (uint8 d1) {
                    data.decimals1 = d1;
                } catch {
                    continue;
                }
            } catch {
                continue;
            }

            address factory;
            try IMetadexBasicPool(poolAddress).factory() returns (address f) {
                factory = f;
                data.factory = f;
            } catch {
                continue;
            }

            try IMetadexBasicPool(poolAddress).POOL_TYPE() returns (bytes32 pt) {
                data.stable = pt == bytes32("V2_STABLE");
            } catch {
                // leave stable=false; caller can still override locally
            }

            try IMetadexBasicFactory(factory).getBaseFee(poolAddress, address(0), 0, 0, data.reserve0, data.reserve1)
                returns (uint256 fee)
            {
                data.baseFee = fee;
            } catch {
                continue;
            }

            try IMetadexBasicFactory(factory).defaultFee() returns (uint256 fee) {
                data.defaultFee = fee;
            } catch {}

            try IMetadexBasicFactory(factory).feeModule() returns (address fm) {
                data.feeModule = fm;
                if (fm != address(0)) {
                    try IMetadexBasicFeeModule(fm).customFee(poolAddress) returns (uint24 cf) {
                        data.customFee = cf;
                        data.customFeeOk = true;
                    } catch {}
                }
            } catch {}

            try IMetadexBasicFactory(factory).isPaused() returns (bool paused) {
                data.paused = paused;
            } catch {}

            try IMetadexBasicFactory(factory).mevTaxModule() returns (address mm) {
                data.mevTaxModule = mm;
                if (mm != address(0)) {
                    try IMetadexBasicMevTaxModule(mm).priorityFeeMultiplier() returns (uint64 m) {
                        try IMetadexBasicMevTaxModule(mm).minThreshold() returns (uint96 mt) {
                            try IMetadexBasicMevTaxModule(mm).baseFeeFactor() returns (uint96 bf) {
                                try IMetadexBasicMevTaxModule(mm).MEV_TAX_CAP() returns (uint24 cap) {
                                    try IMetadexBasicMevTaxModule(mm).PRECISION() returns (uint256 p) {
                                        data.mevPriorityFeeMultiplier = m;
                                        data.mevMinThreshold = mt;
                                        data.mevBaseFeeFactor = bf;
                                        data.mevTaxCap = cap;
                                        data.mevPrecision = p;
                                        data.mevTaxParsed = true;
                                    } catch {}
                                } catch {}
                            } catch {}
                        } catch {}
                    } catch {}
                }
            } catch {}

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
