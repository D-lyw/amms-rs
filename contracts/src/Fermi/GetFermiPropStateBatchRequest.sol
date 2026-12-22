//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

interface IFermiRouterBatch {
    function fermi() external view returns (address);
    function traderVault() external view returns (address);
}

interface IFermiEngineBatch {
    struct CurveSegment {
        int128 x;
        int128 y;
        int128 a;
        int128 b;
        int128 c;
        int128 d;
    }

    struct PairParams {
        uint128 a;
        uint16 b;
        uint128 c;
        uint128 d;
        uint128 e;
        uint16 f;
        uint128 g;
        uint128 h;
        CurveSegment[] c1;
        CurveSegment[] c2;
    }

    function getPairParams(address baseAsset, address quoteAsset)
        external
        view
        returns (PairParams memory);

    function isActive(address baseAsset, address quoteAsset)
        external
        view
        returns (bool);
}

/**
 * @dev Not meant to be deployed. Use a static call with the deployment bytecode
 *      as payload (deploy_builder().call_raw()).
 *
 * @notice Reads all public Fermi pair state in one eth_call:
 *         - router.fermi() / router.traderVault() (Oracle / shared vault)
 *         - oracle.getPairParams(base, quote)
 *         - oracle.isActive(base, quote)
 *         - token decimals + vault balance for both pair assets
 *
 *         Lane storage (flag/price/meta), maxOutput and last-trade slots are
 *         read separately via the shared bulk-SLOAD eth_call helper
 *         (`amms::evm_storage`), because the Oracle exposes no public getters
 *         for those slots.
 */
contract GetFermiPropStateBatchRequest {
    struct Snapshot {
        address oracle;
        address vault;
        IFermiEngineBatch.PairParams[] params;
        bool[] active;
        uint8[] decimalsA;
        uint8[] decimalsB;
        uint256[] vaultBalancesA;
        uint256[] vaultBalancesB;
    }

    constructor(
        address router,
        address[] memory bases,
        address[] memory quotes
    ) {
        require(bases.length == quotes.length, "FermiBatch: length");
        uint256 n = bases.length;
        IFermiRouterBatch r = IFermiRouterBatch(router);
        address oracle = r.fermi();
        address vault = r.traderVault();
        IFermiEngineBatch engine = IFermiEngineBatch(oracle);

        Snapshot memory snap;
        snap.oracle = oracle;
        snap.vault = vault;
        snap.params = new IFermiEngineBatch.PairParams[](n);
        snap.active = new bool[](n);
        snap.decimalsA = new uint8[](n);
        snap.decimalsB = new uint8[](n);
        snap.vaultBalancesA = new uint256[](n);
        snap.vaultBalancesB = new uint256[](n);

        for (uint256 i = 0; i < n; ++i) {
            snap.params[i] = engine.getPairParams(bases[i], quotes[i]);
            snap.active[i] = engine.isActive(bases[i], quotes[i]);
            (uint8 da, uint256 ba) = _readToken(bases[i], vault);
            (uint8 db, uint256 bb) = _readToken(quotes[i], vault);
            snap.decimalsA[i] = da;
            snap.decimalsB[i] = db;
            snap.vaultBalancesA[i] = ba;
            snap.vaultBalancesB[i] = bb;
        }

        bytes memory encoded = abi.encode(snap);
        assembly {
            return(add(encoded, 32), mload(encoded))
        }
    }

    function _readToken(address token, address vault)
        internal
        view
        returns (uint8 decimals, uint256 balance)
    {
        decimals = 18;
        (bool ok, bytes memory data) = token.staticcall(
            abi.encodeWithSignature("decimals()")
        );
        if (ok && data.length >= 32) {
            uint256 value = abi.decode(data, (uint256));
            if (value != 0 && value <= 30) {
                decimals = uint8(value);
            }
        }
        (ok, data) = token.staticcall(
            abi.encodeWithSignature("balanceOf(address)", vault)
        );
        if (ok && data.length >= 32) {
            balance = abi.decode(data, (uint256));
        }
    }
}
