use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
use serde_json::Value;
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    process::Command,
};

const TARGET_CONTRACTS: &[&str] = &[
    "GetERC4626VaultDataBatchRequest",
    "GetTokenDecimalsBatchRequest",
    "GetBalancerV2PoolDataBatchRequest",
    "GetBalancerV2RatesBatchRequest",
    "GetBalancerV3PoolDataBatchRequest",
    "GetBalancerV3RatesBatchRequest",
    "WethValueInPools",
    "WethValueInPoolsBatchRequest",
    "GetUniswapV2PairsBatchRequest",
    "GetUniswapV2PoolDataBatchRequest",
    "GetUniswapV3PoolDataBatchRequest",
    "GetUniswapV3PoolSlot0BatchRequest",
    "GetUniswapV3PoolTickBitmapBatchRequest",
    "GetUniswapV3PoolTickDataBatchRequest",
    "GetUniswapV3PoolStaticMetaBatchRequest",
    // Curve
    "GetCurveNGPoolDataBatchRequest",
    "GetCurveNGStableSwapRuntimeDataBatchRequest",
    "GetCurveNGTwoCryptoRuntimeDataBatchRequest",
    "GetCurveNGTriCryptoRuntimeDataBatchRequest",
    "GetCurveLegacyPoolDataBatchRequest",
    // Ekubo
    "GetEkuboPoolStateBatchRequest",
    "GetEkuboTickBitmapBatchRequest",
    "GetEkuboTickDataBatchRequest",
    // Aerodrome V2
    "GetAerodromeV2PoolDataBatchRequest",
    // Aerodrome Slipstream
    "GetAerodromeSlipstreamSlot0BatchRequest",
    "GetAerodromeSlipstreamProbeBatchRequest",
    "GetAerodromeSlipstreamPoolTickDataBatchRequest",
    "GetAerodromeSlipstreamFeeConfigBatchRequest",
    // PancakeV3
    "GetPancakeV3PoolSlot0BatchRequest",
    // Algebra Integral
    "GetAlgebraPoolStaticMetaBatchRequest",
    "GetAlgebraPoolStateBatchRequest",
    "GetAlgebraPoolTickTableBatchRequest",
    "GetAlgebraPoolTickDataBatchRequest",
    // Pendle
    "GetPendlePoolDataBatchRequest",
    // Caliber
    "GetCaliberPropLadderBatchRequest",
    "GetBinaryFiPropStateBatchRequest",
    "GetFermiPropStateBatchRequest",
    "GetMetadexBasicPoolDataBatchRequest",
    "GetMetadexSlipstreamV3PoolDataBatchRequest",
    "GetMetadexSlipstreamV3PoolTickDataBatchRequest",
    // Metric
    "GetMetricPropPoolMetaBatchRequest",
    "GetMetricPropPoolBinsBatchRequest",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 只有在本仓库开发时显式开启 codegen 才调用 Foundry。仓库内的
    // .cargo/config.toml 会设置该变量；下游项目不会读取该配置，因此构建
    // amms 依赖时默认跳过 forge，直接使用已提交的 ABI/bytecode。
    println!("cargo:rerun-if-env-changed=AMMS_CODEGEN");
    let codegen_enabled = std::env::var("AMMS_CODEGEN")
        .map(|value| matches!(value.as_str(), "1" | "true"))
        .unwrap_or(false);
    if !codegen_enabled {
        println!("cargo:rerun-if-changed=build.rs");
        return Ok(());
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let status = Command::new("forge")
        .arg("build")
        .args(&["--skip", "test", "--skip", "script"])
        .current_dir("contracts")
        .status()?;

    if !status.success() {
        panic!("forge build failed");
    }

    let forge_out_dir = manifest_dir.join("contracts/out");
    let abi_out_dir = manifest_dir.join("src/amms/abi/");
    fs::create_dir_all(&abi_out_dir)?;

    TARGET_CONTRACTS.par_iter().for_each(|contract| {
        let new_abi = forge_out_dir
            .join(format!("{contract}.sol"))
            .join(format!("{contract}.json"));
        let prev_abi = abi_out_dir.join(format!("{contract}.json"));

        if !prev_abi.exists() {
            fs::copy(&new_abi, &prev_abi).unwrap();
            return;
        }

        let prev_contents: Value =
            serde_json::from_str(&fs::read_to_string(&prev_abi).unwrap()).unwrap();
        let new_contents: Value =
            serde_json::from_str(&fs::read_to_string(&new_abi).unwrap()).unwrap();

        let prev_bytecode = prev_contents["bytecode"]["object"]
            .as_str()
            .expect("Missing prev bytecode");
        let new_bytecode = new_contents["bytecode"]["object"]
            .as_str()
            .expect("Missing new bytecode");

        if hash(prev_bytecode) != hash(new_bytecode) {
            fs::copy(&new_abi, &prev_abi).unwrap();
        }
    });

    println!("cargo:rerun-if-changed=contracts");

    Ok(())
}

fn hash(value: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}
