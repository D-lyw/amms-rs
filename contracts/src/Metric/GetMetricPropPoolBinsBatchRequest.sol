//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

/**
 * @dev Not meant to be deployed. Use the deployment bytecode as eth_call
 *      payload.
 *
 *      Reads the requested bin storage words and both token decimals for a
 *      batch of already-classified supported pools. The caller builds each
 *      pool's exact bin slot list from getImmutables(), so the contract has no
 *      dependency on bin-range layout.
 */
contract GetMetricPropPoolBinsBatchRequest {
    constructor(
        address[] memory pools,
        address[] memory token0s,
        address[] memory token1s,
        bytes32[][] memory binSlots
    ) {
        uint256 n = pools.length;
        require(
            token0s.length == n && token1s.length == n && binSlots.length == n,
            "length mismatch"
        );

        bool[] memory success = new bool[](n);
        bytes32[][] memory binWords = new bytes32[][](n);
        uint256[] memory decimals0 = new uint256[](n);
        uint256[] memory decimals1 = new uint256[](n);

        for (uint256 i = 0; i < n; ++i) {
            bool ok = true;
            try IMetricOmmPoolBins(pools[i]).extsload(binSlots[i]) returns (
                bytes32[] memory values
            ) {
                binWords[i] = values;
            } catch {
                ok = false;
            }

            try IERC20Decimals(token0s[i]).decimals() returns (uint8 value) {
                decimals0[i] = uint256(value);
            } catch {
                ok = false;
            }

            try IERC20Decimals(token1s[i]).decimals() returns (uint8 value) {
                decimals1[i] = uint256(value);
            } catch {
                ok = false;
            }
            success[i] = ok;
        }

        bytes memory encoded = abi.encode(success, binWords, decimals0, decimals1);
        assembly {
            return(add(encoded, 0x20), mload(encoded))
        }
    }
}

interface IMetricOmmPoolBins {
    function extsload(bytes32[] calldata slots) external view returns (bytes32[] memory values);
}

interface IERC20Decimals {
    function decimals() external view returns (uint8);
}
