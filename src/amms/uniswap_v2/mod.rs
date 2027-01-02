use crate::core::{
    amm::AutomatedMarketMaker,
    amm::SyncAction,
    consts::{
        MIN_POOL_RESERVE, MPFR_T_PRECISION, U128_0X10000000000000000, U256_0X100, U256_0X10000,
        U256_0X100000000, U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF,
        U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF, U256_1, U256_100000, U256_128,
        U256_16, U256_191, U256_192, U256_2, U256_255, U256_32, U256_4, U256_64, U256_8,
    },
    error::AMMError,
    fot,
    Token,
};
use crate::dispatch::{
    amm::AMM,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
};
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, Bytes, B256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::{SolCall, SolEvent, SolValue},
};
use futures::{stream::FuturesUnordered, StreamExt};
use itertools::Itertools;
use rug::ops::Pow;
use rug::Float;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, future::Future, hash::Hash};
use thiserror::Error;
use tracing::info;
pub use IGetUniswapV2PoolDataBatchRequest::IGetUniswapV2PoolDataBatchRequestInstance;

use IUniswapV2Factory::IUniswapV2FactoryInstance;

sol!(
// UniswapV2Factory
#[allow(missing_docs)]
#[derive(Debug)]
#[sol(rpc)]
contract IUniswapV2Factory {
    event PairCreated(address indexed token0, address indexed token1, address pair, uint256);
    function allPairs(uint256) external view returns (address pair);
    function allPairsLength() external view returns (uint256);

}

#[derive(Debug, PartialEq, Eq)]
#[sol(rpc)]
contract IUniswapV2Pair {
    event Sync(uint112 reserve0, uint112 reserve1);
    // pair 即 LP Token 合约：本事件的 from/to/value 描述的是 LP Token 的转移
    event Transfer(address indexed from, address indexed to, uint256 value);
    function token0() external view returns (address);
    function token1() external view returns (address);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
});

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    IGetUniswapV2PairsBatchRequest,
    "src/core/abi/GetUniswapV2PairsBatchRequest.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    IGetUniswapV2PoolDataBatchRequest,
    "src/core/abi/GetUniswapV2PoolDataBatchRequest.json"
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    GetV2LikeReservesProbeBatchRequest,
    "src/core/abi/GetV2LikeReservesProbeBatchRequest.json"
);

#[derive(Error, Debug)]
pub enum UniswapV2Error {
    #[error("Division by zero")]
    DivisionByZero,
    #[error("Rounding Error")]
    RoundingError,
    /// `total_supply` 为 0：可能是未锚定（旧快照缺失字段默认为 0）或空池。
    /// 此时无法换算 LP 份额，`simulate_burn` 必须报错而不是算出错误数量。
    #[error("Total supply unavailable (uninitialized or empty pool)")]
    TotalSupplyUnavailable,
    #[error("LP amount exceeds total supply")]
    LpAmountExceedsTotalSupply,
    #[error("Arithmetic overflow in burn simulation")]
    ArithmeticOverflow,
    #[error("Pool has zero reserves")]
    InsufficientReserves,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniswapV2Pool {
    pub address: Address,
    #[serde(default)]
    pub last_synced_block: u64,
    pub token_a: Token,
    pub token_b: Token,
    pub reserve_0: u128,
    pub reserve_1: u128,
    /// pair 自身 LP Token 的 `totalSupply()`，与 reserves 在同一区块锚定。
    ///
    /// `#[serde(default)]`：旧快照缺失时为 `U256::ZERO`（不可用状态），
    /// `simulate_burn` 必须返回错误，不能算出错误数量。
    /// 实时维护：由 pair 自身发出的 LP `Transfer` 事件增减（见 `sync`）。
    #[serde(default)]
    pub total_supply: U256,
    pub fee: usize,
    #[serde(default)]
    pub token_a_price: f64, // Price of 1 TokenA in terms of TokenB
    #[serde(default)]
    pub token_b_price: f64, // Price of 1 TokenB in terms of TokenA
}

impl AutomatedMarketMaker for UniswapV2Pool {
    fn address(&self) -> Address {
        self.address
    }

    fn last_synced_block(&self) -> u64 {
        self.last_synced_block
    }

    fn set_last_synced_block(&mut self, block_number: u64) {
        self.last_synced_block = self.last_synced_block.max(block_number);
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            IUniswapV2Pair::Sync::SIGNATURE_HASH,
            IUniswapV2Pair::Transfer::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError> {
        let signature = log.topics()[0];
        if signature == IUniswapV2Pair::Sync::SIGNATURE_HASH {
            let sync_event = IUniswapV2Pair::Sync::decode_log(&log.inner)?;

            let (reserve_0, reserve_1) = (
                sync_event.reserve0.to::<u128>(),
                sync_event.reserve1.to::<u128>(),
            );

            info!(
                target = "amms::uniswap_v2::sync",
                block_number = ?log.block_number,
                address = ?self.address,
                reserve_0, reserve_1, "Sync"
            );

            self.reserve_0 = reserve_0;
            self.reserve_1 = reserve_1;

            if let Ok(p) = self.calculate_price(self.token_a.address, self.token_b.address) {
                self.token_a_price = p;
                if p != 0.0 {
                    self.token_b_price = 1.0 / p;
                } else {
                    self.token_b_price = 0.0;
                }
            }
        } else if signature == IUniswapV2Pair::Transfer::SIGNATURE_HASH {
            // 地址守卫：只处理本 pair 自己发出的 LP Token Transfer，
            // 不处理底层 token 的 Transfer（R3）。
            if log.address() == self.address {
                let transfer = IUniswapV2Pair::Transfer::decode_log(&log.inner)?;
                let value = transfer.value;

                if transfer.from.is_zero() {
                    // mint：覆盖普通 mint、fee LP mint，以及首次添加流动性时
                    // `_mint(address(0), MINIMUM_LIQUIDITY)` 产生的 Transfer(0, 0, x)
                    // —— 双零按 mint 处理，增加 total_supply（R3 陷阱）。
                    match self.total_supply.checked_add(value) {
                        Some(s) => {
                            info!(
                                target = "amms::uniswap_v2::sync",
                                block_number = ?log.block_number,
                                address = ?self.address,
                                minted = %value,
                                total_supply = %s,
                                "LP mint"
                            );
                            self.total_supply = s;
                        }
                        None => {
                            tracing::warn!(
                                target = "amms::uniswap_v2::sync",
                                block_number = ?log.block_number,
                                address = ?self.address,
                                "total_supply overflow on LP mint; requiring resync"
                            );
                            return Ok(SyncAction::Resync);
                        }
                    }
                } else if transfer.to.is_zero() {
                    // burn：pair._burn 会发出 Transfer(pair, 0, liquidity)
                    match self.total_supply.checked_sub(value) {
                        Some(s) => {
                            info!(
                                target = "amms::uniswap_v2::sync",
                                block_number = ?log.block_number,
                                address = ?self.address,
                                burned = %value,
                                total_supply = %s,
                                "LP burn"
                            );
                            self.total_supply = s;
                        }
                        None => {
                            // supply 不可用（如旧快照未锚定）或状态漂移：
                            // 报警并交给框架重新拉取链上状态，绝不静默算错。
                            tracing::warn!(
                                target = "amms::uniswap_v2::sync",
                                block_number = ?log.block_number,
                                address = ?self.address,
                                value = %value,
                                total_supply = %self.total_supply,
                                "LP burn underflow on total_supply; requiring resync"
                            );
                            return Ok(SyncAction::Resync);
                        }
                    }
                }
                // from != 0 && to != 0：普通 LP 转账，总供应量不变
            }
        }
        Ok(SyncAction::None)
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        // 输入侧 FoT：仅税种对该池生效时扣税（BuySell 仅主池扣 sell_fee，
        // 池子实收 net 参与 math；FlatRate 输入侧不扣全额入池）。
        // `amount_in` 语义 = 名义金额：hop N+1 的输入 = hop N 输出（fot_net
        // 后实收）作为**名义**再被输入侧扣一次——链上引擎中转每 hop 一次
        // transfer 各扣一次税，0.97 × 0.97 正是链上真实语义，不是双重扣税。
        let input_token = if self.token_a.address == base_token {
            &self.token_a
        } else {
            &self.token_b
        };
        let net_in = input_token.fot_input_net_for(self.address, amount_in);
        // swapBack 预交易（BuySell 主池卖出且合约余额 >= 阈值时）：
        // 先以合约全部累积余额砸入池子（swapping 豁免不扣税），
        // 返回砸盘后的 reserve 再算用户主 swap。
        let (r_in, r_out) = self.fot_swap_back_reserves(input_token, base_token);
        let gross = self.get_amount_out(net_in, r_in, r_out);
        // 输出侧 FoT：仅税种对该池生效时扣税（BuySell 扣 buy_fee）
        Ok(self
            .output_token(base_token, quote_token)
            .fot_net_for(self.address, gross))
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        let input_token = if self.token_a.address == base_token {
            self.token_a.clone()
        } else {
            self.token_b.clone()
        };
        // 输入侧扣税后池子实收净额（仅税种对该池生效时）
        let net_in = input_token.fot_input_net_for(self.address, amount_in);

        // swapBack 预交易：砸盘后的 reserve 写回 self
        let (r_in, r_out) = self.fot_swap_back_reserves(&input_token, base_token);
        if self.token_a.address == base_token {
            self.reserve_0 = r_in.to::<u128>();
            self.reserve_1 = r_out.to::<u128>();
        } else {
            self.reserve_0 = r_out.to::<u128>();
            self.reserve_1 = r_in.to::<u128>();
        }

        // 用户主 swap：池子实收 net_in（balance 增量），付出 gross（reserve 减量）
        let amount_out = if self.token_a.address == base_token {
            self.get_amount_out(
                net_in,
                U256::from(self.reserve_0),
                U256::from(self.reserve_1),
            )
        } else {
            self.get_amount_out(
                net_in,
                U256::from(self.reserve_1),
                U256::from(self.reserve_0),
            )
        };

        let amount_in_u128: u128 = net_in.try_into().map_err(|_| {
            AMMError::Msg("amount_in exceeds u128 in simulate_swap_mut".to_string())
        })?;
        let amount_out_u128: u128 = amount_out.try_into().map_err(|_| {
            AMMError::Msg("amount_out exceeds u128 in simulate_swap_mut".to_string())
        })?;

        if self.token_a.address == base_token {
            self.reserve_0 = self
                .reserve_0
                .checked_add(amount_in_u128)
                .ok_or(AMMError::Msg("reserve_0 overflow".to_string()))?;
            self.reserve_1 = self
                .reserve_1
                .checked_sub(amount_out_u128)
                .ok_or(AMMError::Msg("reserve_1 underflow".to_string()))?;
        } else {
            self.reserve_0 = self
                .reserve_0
                .checked_sub(amount_out_u128)
                .ok_or(AMMError::Msg("reserve_0 underflow".to_string()))?;
            self.reserve_1 = self
                .reserve_1
                .checked_add(amount_in_u128)
                .ok_or(AMMError::Msg("reserve_1 overflow".to_string()))?;
        }

        // 刷新缓存 spot price（reserve 已更新为 swap 后状态）
        if let Ok(p) = self.calculate_price(self.token_a.address, self.token_b.address) {
            self.token_a_price = p;
            if p != 0.0 {
                self.token_b_price = 1.0 / p;
            } else {
                self.token_b_price = 0.0;
            }
        }

        // 输出侧 FoT：仅税种对该池生效时扣税（BuySell 扣 buy_fee）
        Ok(self
            .output_token(base_token, quote_token)
            .fot_net_for(self.address, amount_out))
    }

    fn simulate_swap_exact_out(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_out: U256,
    ) -> Result<U256, AMMError> {
        // amount_out 是接收方到手 net；池子 math 必须先输出 gross，
        // transfer 扣税后接收方才能拿到 net，因此先 gross-up
        // （仅税种对该池生效时；BuySell 非主池返回原值）。
        let gross_out = self
            .output_token(base_token, quote_token)
            .fot_gross_up_for(self.address, amount_out);
        // 卖该 token 进主池的 exact-out：swapBack 预交易同样先砸盘
        let input_token = if self.token_a.address == base_token {
            &self.token_a
        } else {
            &self.token_b
        };
        let (r_in, r_out) = self.fot_swap_back_reserves(input_token, base_token);
        let amount_in = self.get_amount_in(gross_out, r_in, r_out)?;
        // 输入侧：get_amount_in 返回池子实收需求（net），用户需转 gross-up
        // 名义以覆盖输入侧扣税（仅税种对该池生效时；FlatRate 返回原值）
        Ok(input_token.fot_input_gross_up_for(self.address, amount_in))
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_a.address, self.token_b.address]
    }

    fn calculate_price(&self, base_token: Address, _quote_token: Address) -> Result<f64, AMMError> {
        if self.reserve_0 < MIN_POOL_RESERVE || self.reserve_1 < MIN_POOL_RESERVE {
            return Ok(0.0);
        }

        let r0_str = self.reserve_0.to_string();
        let r0_val = Float::parse_radix(&r0_str, 10)
            .map_err(|e| AMMError::Msg(format!("Float parse error: {}", e)))?;
        let r0 = Float::with_val(MPFR_T_PRECISION, r0_val);

        let r1_str = self.reserve_1.to_string();
        let r1_val = Float::parse_radix(&r1_str, 10)
            .map_err(|e| AMMError::Msg(format!("Float parse error: {}", e)))?;
        let r1 = Float::with_val(MPFR_T_PRECISION, r1_val);

        let shift = self.token_a.decimals as i32 - self.token_b.decimals as i32;
        let scale_factor = Float::with_val(MPFR_T_PRECISION, 10).pow(shift);

        let price_a: Float = (r1 / r0) * scale_factor;
        let price_a_f64 = price_a.to_f64();

        if base_token == self.token_a.address {
            Ok(price_a_f64)
        } else {
            if price_a_f64 == 0.0 {
                Ok(0.0)
            } else {
                Ok(1.0 / price_a_f64)
            }
        }
    }

    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // 必须验证 BOTH base_token AND quote_token 都存在于池子中
        let base_is_a = base_token == self.token_a.address;
        let base_is_b = base_token == self.token_b.address;
        let quote_is_a = quote_token == self.token_a.address;
        let quote_is_b = quote_token == self.token_b.address;

        if !base_is_a && !base_is_b {
            return Err(AMMError::TokenNotFound(base_token));
        }
        if !quote_is_a && !quote_is_b {
            return Err(AMMError::TokenNotFound(quote_token));
        }
        if base_token == quote_token {
            return Err(AMMError::Msg(
                "base and quote tokens are the same".to_string(),
            ));
        }

        // base_token -> quote_token 的价格
        let price = if base_is_a {
            self.token_a_price // token_a -> token_b
        } else {
            self.token_b_price // token_b -> token_a
        };

        // 价格有效性校验：0 或非有限值表示价格未初始化或计算失败
        if price <= 0.0 || !price.is_finite() {
            return Err(AMMError::Msg("Invalid cached spot price".to_string()));
        }

        Ok(price)
    }

    fn has_sufficient_liquidity(&self) -> bool {
        self.token_a.has_sufficient_liquidity(self.reserve_0)
            && self.token_b.has_sufficient_liquidity(self.reserve_1)
    }

    fn decimals(&self, token: Address) -> u8 {
        if token == self.token_a.address {
            self.token_a.decimals
        } else if token == self.token_b.address {
            self.token_b.decimals
        } else {
            0
        }
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let deployer = IGetUniswapV2PoolDataBatchRequestInstance::deploy_builder(
            provider.clone(),
            vec![self.address()],
        );

        let res = deployer.call_raw().block(block_number).await?;

        let pool_data = <Vec<(
            Address,
            Address,
            u128,
            u128,
            u32,
            u32,
            U256,
        )> as SolValue>::abi_decode(&res)?[0];

        if pool_data.0.is_zero() {
            todo!("Return error");
        }

        self.token_a = Token::new_with_decimals(pool_data.0, pool_data.4 as u8);
        self.token_b = Token::new_with_decimals(pool_data.1, pool_data.5 as u8);
        fot::apply_to_token(&mut self.token_a);
        fot::apply_to_token(&mut self.token_b);
        self.reserve_0 = pool_data.2;
        self.reserve_1 = pool_data.3;
        // totalSupply 与 reserves 同一 RPC、同一 block 锚定（R2/R7）
        self.total_supply = pool_data.6;

        // If fee is zero (default), set it to 300 (0.3%) which is the standard Uniswap V2 fee.
        if self.fee == 0 {
            self.fee = 300;
        }

        if self.reserve_0 > 0 && self.reserve_1 > 0 {
            if let Ok(price) = self.calculate_price(self.token_a.address, self.token_b.address) {
                self.token_a_price = price;
                if price != 0.0 {
                    self.token_b_price = 1.0 / price;
                } else {
                    self.token_b_price = 0.0;
                }
            }
        }

        Ok(self)
    }
}

pub fn u128_to_float(num: u128) -> Result<Float, AMMError> {
    let value_string = num.to_string();
    let parsed_value = Float::parse_radix(value_string, 10)?;
    Ok(Float::with_val(MPFR_T_PRECISION, parsed_value))
}

impl UniswapV2Pool {
    // Create a new, unsynced UniswapV2 pool
    // TODO: update the init function to derive the fee
    pub fn new(address: Address) -> Self {
        Self {
            address,
            token_a_price: 0.0,
            token_b_price: 0.0,
            ..Default::default()
        }
    }

    /// Calculates the amount received for a given `amount_in` `reserve_in` and `reserve_out`.
    pub fn get_amount_out(&self, amount_in: U256, reserve_in: U256, reserve_out: U256) -> U256 {
        if amount_in.is_zero() || reserve_in.is_zero() || reserve_out.is_zero() {
            return U256::ZERO;
        }
        let fee = U256_100000 - U256::from(self.fee);
        let amount_in = amount_in * fee;
        let numerator = amount_in * reserve_out;
        let denominator = reserve_in * U256_100000 + amount_in;

        numerator / denominator
    }

    /// Calculates the minimum amount_in required to receive `amount_out`.
    pub fn get_amount_in(
        &self,
        amount_out: U256,
        reserve_in: U256,
        reserve_out: U256,
    ) -> Result<U256, AMMError> {
        if amount_out.is_zero() {
            return Ok(U256::ZERO);
        }
        if reserve_in.is_zero() || reserve_out.is_zero() || amount_out >= reserve_out {
            return Err(AMMError::Msg(
                "insufficient liquidity for exact out".to_string(),
            ));
        }

        let fee_base = U256_100000;
        let fee_factor = fee_base
            .checked_sub(U256::from(self.fee))
            .ok_or(AMMError::ArithmeticError)?;
        if fee_factor.is_zero() {
            return Err(AMMError::ArithmeticError);
        }

        let numerator = reserve_in
            .checked_mul(fee_base)
            .and_then(|v| v.checked_mul(amount_out))
            .ok_or(AMMError::ArithmeticError)?;
        let denominator = reserve_out
            .checked_sub(amount_out)
            .and_then(|v| v.checked_mul(fee_factor))
            .ok_or(AMMError::ArithmeticError)?;

        Ok(Self::ceil_div_u256(numerator, denominator))
    }

    fn ceil_div_u256(numerator: U256, denominator: U256) -> U256 {
        let (q, r) = (numerator / denominator, numerator % denominator);
        if r.is_zero() {
            q
        } else {
            q + U256_1
        }
    }

    /// 纯读取 LP 赎回（remove liquidity）模拟：`lp_amount` 赎回得到的
    /// `(token0 数量, token1 数量)`，均为 ERC20 原始整数数量（不做 decimals 归一化）。
    ///
    /// 计算口径与 Uniswap V2 pair `burn()` 一致（整数除法向下取整）：
    /// `amount = lp * reserve / total_supply`，不收取 swap fee。
    ///
    /// 语义约束（R5）：
    /// - 只返回计算结果，不修改 `total_supply` / reserves / 价格缓存 /
    ///   `last_synced_block`，`&self` 可并发只读调用；
    /// - 不发任何 RPC：结果完全由已同步到本地的池子状态计算。
    ///
    /// 边界（R6）：
    /// - `lp_amount == 0`：固定返回 `Ok((0, 0))`；
    /// - `total_supply == 0`（含旧快照未锚定）：`Err(TotalSupplyUnavailable)`；
    /// - `lp_amount > total_supply`：`Err(LpAmountExceedsTotalSupply)`；
    /// - 任一储备为 0：`Err(InsufficientReserves)`；
    /// - 乘法溢出：`Err(ArithmeticOverflow)`（checked arithmetic）。
    ///
    /// 已知边界（R8）：模拟使用 `Sync` 事件给出的储备；若存在直接转入 pair
    /// 尚未 `Sync` 的 token（donation），真实 `burn()` 按 `balanceOf` 计算会
    /// 包含这部分余额，本模拟会低估。标准状态（balance == reserve）下逐 wei
    /// 一致；FoT / rebasing token / 自定义 fork 行为超出最小范围。
    pub fn simulate_burn(&self, lp_amount: U256) -> Result<(U256, U256), AMMError> {
        if self.total_supply.is_zero() {
            return Err(UniswapV2Error::TotalSupplyUnavailable.into());
        }
        if lp_amount.is_zero() {
            return Ok((U256::ZERO, U256::ZERO));
        }
        if lp_amount > self.total_supply {
            return Err(UniswapV2Error::LpAmountExceedsTotalSupply.into());
        }
        if self.reserve_0 == 0 || self.reserve_1 == 0 {
            return Err(UniswapV2Error::InsufficientReserves.into());
        }

        let amount0 = lp_amount
            .checked_mul(U256::from(self.reserve_0))
            .map(|v| v / self.total_supply)
            .ok_or(UniswapV2Error::ArithmeticOverflow)?;
        let amount1 = lp_amount
            .checked_mul(U256::from(self.reserve_1))
            .map(|v| v / self.total_supply)
            .ok_or(UniswapV2Error::ArithmeticOverflow)?;

        Ok((amount0, amount1))
    }

    /// Calculates the price of the base token in terms of the quote token.
    ///
    /// Returned as a Q64 fixed point number.
    pub fn calculate_price_64_x_64(&self, base_token: Address) -> Result<u128, AMMError> {
        let decimal_shift = self.token_a.decimals as i8 - self.token_b.decimals as i8;

        let (r_0, r_1) = if decimal_shift < 0 {
            (
                U256::from(self.reserve_0)
                    * U256::from(10u128.pow(decimal_shift.unsigned_abs() as u32)),
                U256::from(self.reserve_1),
            )
        } else {
            (
                U256::from(self.reserve_0),
                U256::from(self.reserve_1) * U256::from(10u128.pow(decimal_shift as u32)),
            )
        };

        if base_token == self.token_a.address {
            if r_0.is_zero() {
                Ok(U128_0X10000000000000000)
            } else {
                div_uu(r_1, r_0)
            }
        } else if r_1.is_zero() {
            Ok(U128_0X10000000000000000)
        } else {
            div_uu(r_0, r_1)
        }
    }

    pub fn swap_calldata(
        &self,
        amount_0_out: U256,
        amount_1_out: U256,
        to: Address,
        calldata: Vec<u8>,
    ) -> Result<Bytes, AMMError> {
        Ok(IUniswapV2Pair::swapCall {
            amount0Out: amount_0_out,
            amount1Out: amount_1_out,
            to,
            data: calldata.into(),
        }
        .abi_encode()
        .into())
    }

    /// 确定输出侧 token：`quote_token` 优先；若无效（未传入池中任一 token），
    /// 取 `base_token` 之外的另一个 token。
    fn output_token(&self, base_token: Address, quote_token: Address) -> &Token {
        if quote_token == self.token_a.address {
            &self.token_a
        } else if quote_token == self.token_b.address {
            &self.token_b
        } else if self.token_a.address == base_token {
            &self.token_b
        } else {
            &self.token_a
        }
    }

    /// swapBack 预交易砸盘后的 reserve（纯函数，不改 self）
    ///
    /// 条件：输入 token 为 [`fot::FotTaxType::BuySell`] **且本池即白名单主池**，
    /// 且合约自身持有余额（[`fot::swap_back_balance`]）>= `swap_back_threshold`。
    /// 命中时以合约全部累积余额先卖入池子（`swapping = true` 豁免扣税，
    /// 池子实收全额），输出全额给分红分发器（不参与用户路径），
    /// 返回砸盘后的 `(r_in, r_out)`（in 侧 = `base_token`）。
    ///
    /// 非主池 / 非 BuySell / 余额不足 / 零储备时返回原 reserve。
    fn fot_swap_back_reserves(&self, input_token: &Token, base_token: Address) -> (U256, U256) {
        let (r0, r1) = if self.token_a.address == base_token {
            (U256::from(self.reserve_0), U256::from(self.reserve_1))
        } else {
            (U256::from(self.reserve_1), U256::from(self.reserve_0))
        };
        let Some(fot::FotTaxType::BuySell {
            pairs,
            swap_back_threshold,
            ..
        }) = input_token.fot_tax.as_ref()
        else {
            return (r0, r1);
        };
        if !pairs.contains(&self.address) || r0.is_zero() || r1.is_zero() {
            return (r0, r1);
        }
        let sb_balance = fot::swap_back_balance(base_token);
        if sb_balance < *swap_back_threshold {
            return (r0, r1);
        }
        let sb_out = self.get_amount_out(sb_balance, r0, r1);
        if sb_out.is_zero() {
            return (r0, r1);
        }
        (r0 + sb_balance, r1 - sb_out)
    }
}

pub fn div_uu(x: U256, y: U256) -> Result<u128, AMMError> {
    if !y.is_zero() {
        let mut answer;

        if x <= U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF {
            answer = (x << U256_64) / y;
        } else {
            let mut msb = U256_192;
            let mut xc = x >> U256_192;

            if xc >= U256_0X100000000 {
                xc >>= U256_32;
                msb += U256_32;
            }

            if xc >= U256_0X10000 {
                xc >>= U256_16;
                msb += U256_16;
            }

            if xc >= U256_0X100 {
                xc >>= U256_8;
                msb += U256_8;
            }

            if xc >= U256_16 {
                xc >>= U256_4;
                msb += U256_4;
            }

            if xc >= U256_4 {
                xc >>= U256_2;
                msb += U256_2;
            }

            if xc >= U256_2 {
                msb += U256_1;
            }

            answer = (x << (U256_255 - msb)) / (((y - U256_1) >> (msb - U256_191)) + U256_1);
        }

        if answer > U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF {
            return Ok(0);
        }

        let hi = answer * (y >> U256_128);
        let mut lo = answer * (y & U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF);

        let mut xh = x >> U256_192;
        let mut xl = x << U256_64;

        if xl < lo {
            xh -= U256_1;
        }

        xl = xl.overflowing_sub(lo).0;
        lo = hi << U256_128;

        if xl < lo {
            xh -= U256_1;
        }

        xl = xl.overflowing_sub(lo).0;

        if xh != hi >> U256_128 {
            return Err(UniswapV2Error::RoundingError.into());
        }

        answer += xl / y;

        if answer > U256_0XFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF {
            return Ok(0_u128);
        }

        Ok(answer.to::<u128>())
    } else {
        Err(UniswapV2Error::DivisionByZero.into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct UniswapV2Factory {
    pub address: Address,
    pub fee: usize,
    pub creation_block: u64,
}

impl UniswapV2Factory {
    pub fn new(address: Address, fee: usize, creation_block: u64) -> Self {
        Self {
            address,
            creation_block,
            fee,
        }
    }

    pub async fn get_all_pairs<N, P>(
        factory_address: Address,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<Address>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let factory = IUniswapV2FactoryInstance::new(factory_address, provider.clone());
        let pairs_length = factory
            .allPairsLength()
            .call()
            .block(block_number)
            .await?
            .to::<usize>();

        let step = 200;
        let mut futures_unordered = FuturesUnordered::new();
        let mut i = 0usize;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(20));

        let mut pairs = Vec::new();
        loop {
            tokio::select! {
                _ = interval.tick(), if i < pairs_length => {
                    let provider = provider.clone();
                    let deployer = IGetUniswapV2PairsBatchRequest::deploy_builder(
                        provider,
                        U256::from(i),
                        U256::from(step),
                        factory_address,
                    );

                    futures_unordered.push(async move {
                        let res = deployer.call_raw().block(block_number).await?;
                        let return_data = <Vec<Address> as SolValue>::abi_decode(&res)?;

                        Ok::<Vec<Address>, AMMError>(return_data)
                    });

                    i = i.saturating_add(step);
                },
                res = futures_unordered.next(), if !futures_unordered.is_empty() => {
                    if let Some(res) = res {
                        let tokens = res?;
                        for token in tokens {
                            if !token.is_zero() {
                                pairs.push(token);
                            }
                        }
                    }
                }
            }

            if i >= pairs_length && futures_unordered.is_empty() {
                break;
            }
        }

        Ok(pairs)
    }

    pub async fn sync_all_pools<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        if amms.is_empty() {
            return Ok(vec![]);
        }

        let step = 120;
        let pairs = amms
            .iter()
            .chunks(step)
            .into_iter()
            .map(|chunk| chunk.map(|amm| amm.address()).collect())
            .collect::<Vec<Vec<Address>>>();

        let mut futures_unordered = FuturesUnordered::new();
        for group in pairs {
            let deployer = IGetUniswapV2PoolDataBatchRequestInstance::deploy_builder(
                provider.clone(),
                group.clone(),
            );

            futures_unordered.push(async move {
                let res = deployer.call_raw().block(block_number).await?;

                let return_data = <Vec<(
                    Address,
                    Address,
                    u128,
                    u128,
                    u32,
                    u32,
                    U256,
                )> as SolValue>::abi_decode(&res)?;

                Ok::<(
                    Vec<Address>,
                    Vec<(Address, Address, u128, u128, u32, u32, U256)>,
                ), AMMError>((
                    group,
                    return_data,
                ))
            });
        }

        let mut amms = amms
            .into_iter()
            .map(|amm| (amm.address(), amm))
            .collect::<HashMap<_, _>>();

        while let Some(res) = futures_unordered.next().await {
            let (group, return_data) = res?;
            for (pool_data, pool_address) in return_data.iter().zip(group.iter()) {
                if pool_data.0.is_zero() {
                    continue;
                }

                let amm = amms.get_mut(pool_address).unwrap();

                let AMM::UniswapV2Pool(pool) = amm else {
                    panic!("Unexpected pool type")
                };

                if pool.token_a.address.is_zero() || pool.token_b.address.is_zero() {
                    let d0 = pool_data.4 as u8;
                    let d1 = pool_data.5 as u8;
                    if d0 == 0 || d1 == 0 {
                        tracing::warn!(
                            ?pool_address,
                            "Skipping pool with 0 decimals (A: {}, B: {})",
                            d0,
                            d1
                        );
                        continue;
                    }
                    pool.token_a = Token::new_with_decimals(pool_data.0, d0);
                    pool.token_b = Token::new_with_decimals(pool_data.1, d1);
                    fot::apply_to_token(&mut pool.token_a);
                    fot::apply_to_token(&mut pool.token_b);
                } else {
                    if pool.token_a.decimals == 0 {
                        let d0 = pool_data.4 as u8;
                        if d0 == 0 {
                            tracing::warn!(
                                ?pool_address,
                                "Skipping pool update with 0 decimals for Token A"
                            );
                            continue;
                        }
                        pool.token_a.decimals = d0;
                    }
                    if pool.token_b.decimals == 0 {
                        let d1 = pool_data.5 as u8;
                        if d1 == 0 {
                            tracing::warn!(
                                ?pool_address,
                                "Skipping pool update with 0 decimals for Token B"
                            );
                            continue;
                        }
                        pool.token_b.decimals = d1;
                    }
                }

                pool.reserve_0 = pool_data.2;
                pool.reserve_1 = pool_data.3;

                // total_supply 漂移检测（R7）：事件增量维护的本地值与链上锚定值
                // 偏差即告警，覆盖本身就是自愈。
                if !pool.total_supply.is_zero() && pool.total_supply != pool_data.6 {
                    tracing::warn!(
                        target = "amms::uniswap_v2::sync_all_pools",
                        address = ?pool_address,
                        local = %pool.total_supply,
                        chain = %pool_data.6,
                        "total_supply drift detected; overwriting with chain value"
                    );
                }
                pool.total_supply = pool_data.6;

                if pool.reserve_0 > 0 && pool.reserve_1 > 0 {
                    if let Ok(price) =
                        pool.calculate_price(pool.token_a.address, pool.token_b.address)
                    {
                        pool.token_a_price = price;
                        if price != 0.0 {
                            pool.token_b_price = 1.0 / price;
                        } else {
                            pool.token_b_price = 0.0;
                        }
                    }
                }

                if pool.fee == 0 {
                    pool.fee = 300;
                }
            }
        }

        let (valid_amms, invalid_amms): (Vec<_>, Vec<_>) = amms
            .into_iter()
            .partition(|(_, amm)| !amm.tokens().iter().any(|t| t.is_zero()));

        if !invalid_amms.is_empty() {
            for (_, amm) in &invalid_amms {
                tracing::warn!(
                    target: "amms::uniswap_v2::sync",
                    address = ?amm.address(),
                    tokens = ?amm.tokens(),
                    "Filtering out V2 pool with zero address token"
                );
            }
        }

        let amms: Vec<AMM> = valid_amms.into_iter().map(|(_, amm)| amm).collect();

        Ok(amms)
    }

    pub async fn init_batch<N, P>(
        amms: Vec<AMM>,
        block_number: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let total = amms.len();
        let step = 120;
        let pairs = amms
            .iter()
            .chunks(step)
            .into_iter()
            .map(|chunk| chunk.map(|amm| amm.address()).collect())
            .collect::<Vec<Vec<Address>>>();

        let mut futures_unordered = FuturesUnordered::new();
        for group in pairs {
            let deployer = IGetUniswapV2PoolDataBatchRequestInstance::deploy_builder(
                provider.clone(),
                group.clone(),
            );

            futures_unordered.push(async move {
                let res = deployer.call_raw().block(block_number).await?;

                let return_data = <Vec<(
                    Address,
                    Address,
                    u128,
                    u128,
                    u32,
                    u32,
                    U256,
                )> as SolValue>::abi_decode(&res)?;

                Ok::<(
                    Vec<Address>,
                    Vec<(Address, Address, u128, u128, u32, u32, U256)>,
                ), AMMError>((
                    group,
                    return_data,
                ))
            });
        }

        let mut amms = amms
            .into_iter()
            .map(|amm| (amm.address(), amm))
            .collect::<HashMap<_, _>>();

        while let Some(res) = futures_unordered.next().await {
            let (group, return_data) = res?;
            for (pool_data, pool_address) in return_data.iter().zip(group.iter()) {
                // If the pool token A is not zero, signaling that the pool data was polulated

                if pool_data.0.is_zero() {
                    continue;
                }

                let amm = amms.get_mut(pool_address).unwrap();

                let AMM::UniswapV2Pool(pool) = amm else {
                    // TODO:: We should never receive a non UniswapV2Pool AMM here, we can handle this more gracefully in the future
                    panic!("Unexpected pool type")
                };

                let d0 = pool_data.4 as u8;
                let d1 = pool_data.5 as u8;
                if d0 == 0 || d1 == 0 {
                    tracing::warn!(
                        ?pool_address,
                        "Skipping init pool with 0 decimals (A: {}, B: {})",
                        d0,
                        d1
                    );
                    continue;
                }
                pool.token_a = Token::new_with_decimals(pool_data.0, d0);
                pool.token_b = Token::new_with_decimals(pool_data.1, d1);
                fot::apply_to_token(&mut pool.token_a);
                fot::apply_to_token(&mut pool.token_b);
                pool.reserve_0 = pool_data.2;
                pool.reserve_1 = pool_data.3;

                // init/re-sync 锚定：与 reserves 同块（R7）。非零旧值与新值不一致
                // 说明此前事件维护漂移，告警后覆盖。
                if !pool.total_supply.is_zero() && pool.total_supply != pool_data.6 {
                    tracing::warn!(
                        target = "amms::uniswap_v2::init_batch",
                        address = ?pool_address,
                        local = %pool.total_supply,
                        chain = %pool_data.6,
                        "total_supply drift detected; overwriting with chain value"
                    );
                }
                pool.total_supply = pool_data.6;

                if pool.fee == 0 {
                    pool.fee = 300;
                }

                if let Ok(p) = pool.calculate_price(pool.token_a.address, pool.token_b.address) {
                    pool.token_a_price = p;
                    if p != 0.0 {
                        pool.token_b_price = 1.0 / p;
                    } else {
                        pool.token_b_price = 0.0;
                    }
                }
            }
        }

        let (valid_amms, invalid_amms): (Vec<_>, Vec<_>) = amms
            .into_iter()
            .partition(|(_, amm)| !amm.tokens().iter().any(|t| t.is_zero()));

        if !invalid_amms.is_empty() {
            for (_, amm) in &invalid_amms {
                tracing::warn!(
                    target: "amms::uniswap_v2::init_batch",
                    address = ?amm.address(),
                    tokens = ?amm.tokens(),
                    "Filtering out V2 pool with zero address token"
                );
            }
        }

        let amms: Vec<AMM> = valid_amms.into_iter().map(|(_, amm)| amm).collect();

        let valid = amms.len();
        let invalid = invalid_amms.len();
        info!(
            target: "amms::uniswap_v2::init_batch",
            total = total,
            valid = valid,
            invalid = invalid,
            "Batch initialization complete"
        );

        Ok(amms)
    }
}

impl AutomatedMarketMakerFactory for UniswapV2Factory {
    type PoolVariant = UniswapV2Pool;

    fn address(&self) -> Address {
        self.address
    }

    fn pool_creation_event(&self) -> B256 {
        IUniswapV2Factory::PairCreated::SIGNATURE_HASH
    }

    fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
        let event = IUniswapV2Factory::PairCreated::decode_log(&log.inner)?;
        Ok(AMM::UniswapV2Pool(UniswapV2Pool {
            address: event.pair,
            last_synced_block: 0,
            token_a: event.token0.into(),
            token_b: event.token1.into(),
            reserve_0: 0,
            reserve_1: 0,
            total_supply: U256::ZERO,
            fee: self.fee,
            token_a_price: 0.0,
            token_b_price: 0.0,
        }))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }
}

impl DiscoverySync for UniswapV2Factory {
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        info!(
            target = "amms::uniswap_v2::discover",
            address = ?self.address,
            "Discovering all pools"
        );

        let provider = provider.clone();
        async move {
            let pairs =
                UniswapV2Factory::get_all_pairs(self.address, to_block, provider.clone()).await?;

            Ok(pairs
                .into_iter()
                .map(|pair| {
                    AMM::UniswapV2Pool(UniswapV2Pool {
                        address: pair,
                        last_synced_block: 0,
                        token_a: Address::default().into(),
                        token_b: Address::default().into(),
                        reserve_0: 0,
                        reserve_1: 0,
                        total_supply: U256::ZERO,
                        fee: self.fee,
                        token_a_price: 0.0,
                        token_b_price: 0.0,
                    })
                })
                .collect())
        }
    }

    fn sync<N, P>(
        &self,
        amms: Vec<AMM>,
        to_block: BlockId,
        provider: P,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        info!(
            target: "amms::uniswap_v2::sync",
            address = ?self.address,
            "Syncing all pools"
        );

        UniswapV2Factory::init_batch(amms, to_block, provider)
    }
}

#[cfg(test)]
mod tests {
    use crate::core::{
        amm::AutomatedMarketMaker,
        consts::U256_100000,
        Token,
    };
    use crate::amms::uniswap_v2::UniswapV2Pool;
    use alloy::eips::BlockId;
    use alloy::primitives::{address, Address, U256};
    use alloy::providers::{Provider, ProviderBuilder};
    use alloy::rpc::client::ClientBuilder;
    use alloy::sol;
    use alloy::transports::layers::{RetryBackoffLayer, ThrottleLayer};

    sol! {
        #[sol(rpc)]
        contract IUniswapV2Router02 {
            function getAmountsIn(uint amountOut, address[] calldata path) external view returns (uint[] memory amounts);
        }
    }

    #[tokio::test]
    async fn test_calculate_price_with_init() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = ProviderBuilder::new().connect_client(client);

        // USDC/WETH V2 Pool
        let pool_address = address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
        // Using the same block as V3 test for consistency, or we can use latest.
        // Let's use a specific block to be safe, but we don't know the exact price.
        // For now, we'll check sanity.
        let block_number = BlockId::from(22000114);

        let pool = UniswapV2Pool::new(pool_address)
            .init(block_number, provider.clone())
            .await?;

        let float_price_a = pool.calculate_price(pool.token_a.address, Address::default())?;
        let float_price_b = pool.calculate_price(pool.token_b.address, Address::default())?;

        println!("V2 Token A ({}): {}", pool.token_a.symbol, float_price_a);
        println!("V2 Token B ({}): {}", pool.token_b.symbol, float_price_b);

        assert!(float_price_a > 0.0);
        assert!(float_price_b > 0.0);

        // Basic consistency check: price_a should be approx 1/price_b
        // Allow for small floating point error
        let product = float_price_a * float_price_b;
        assert!(
            product > 0.99 && product < 1.01,
            "Prices should be inverse of each other"
        );

        Ok(())
    }

    #[test]
    fn test_get_amount_out() {
        let fees = [125, 150, 300, 1000]; // 0.125%, 0.15%, 0.3%, 1%
        let amount_in = U256::from(10).pow(U256::from(18));
        let reserve_in = U256::from(100).pow(U256::from(18));
        let reserve_out = U256::from(100).pow(U256::from(18));
        let amount_out_no_fee = (reserve_out * amount_in) / (reserve_in + amount_in);
        for fee in fees {
            let pool = UniswapV2Pool {
                fee,
                token_a_price: 0.0,
                token_b_price: 0.0,
                ..Default::default()
            };

            let res = pool.get_amount_out(amount_in, reserve_in, reserve_out);
            assert!(amount_out_no_fee * (U256_100000 - U256::from(fee)) / U256_100000 == res);
        }
    }

    #[test]
    fn test_get_amount_in_exact_out_inverse() {
        let pool = UniswapV2Pool {
            fee: 300,
            token_a_price: 0.0,
            token_b_price: 0.0,
            ..Default::default()
        };

        let reserve_in = U256::from(1_000_000u64);
        let reserve_out = U256::from(2_000_000u64);
        let target_out = U256::from(123_456u64);

        let amount_in = pool
            .get_amount_in(target_out, reserve_in, reserve_out)
            .expect("exact out should be solvable");

        let out_with_in = pool.get_amount_out(amount_in, reserve_in, reserve_out);
        assert!(out_with_in >= target_out);

        if amount_in > U256::ZERO {
            let out_with_less =
                pool.get_amount_out(amount_in - U256::from(1u8), reserve_in, reserve_out);
            assert!(out_with_less < target_out);
        }
    }

    #[test]
    fn test_get_amount_in_insufficient_liquidity() {
        let pool = UniswapV2Pool {
            fee: 300,
            token_a_price: 0.0,
            token_b_price: 0.0,
            ..Default::default()
        };

        let err = pool
            .get_amount_in(U256::from(100u64), U256::from(1000u64), U256::from(100u64))
            .expect_err("must fail when amount_out >= reserve_out");
        assert!(format!("{err}").contains("insufficient liquidity"));
    }

    // ==================== FoT (fee-on-transfer) 测试 ====================
    // 使用链上取证 token：XLS (0x64AF27d32F7b6FabeFeFC128a365128dF36BC1A5, 3% tax)
    // 取证交易 0xf90b9c...：gross 656445408742641273262 → net 636752046480362035065

    fn fot_pool() -> UniswapV2Pool {
        UniswapV2Pool {
            address: address!("a70e64138f1c70f0aa5ce7a5ddde78ecdb49a144"),
            last_synced_block: 0,
            token_a: Token::new_with_decimals(
                address!("d97b1de3619ed2c6be5c4a5f8f0a3f1c3e4f5a6b"),
                6,
            ), // USDT
            token_b: Token {
                address: address!("64af27d32f7b6fabefefc128a365128df36bc1a5"),
                decimals: 18,
                fot_tax: Some(crate::core::fot::FotTaxType::FlatRate { fee_bps: 300 }),
                ..Default::default()
            }, // XLS (3% FoT)
            reserve_0: 5_000_000_000_000,          // 5M USDT
            reserve_1: 5_000_000 * 10u128.pow(18), // 5M XLS
            total_supply: U256::ZERO,
            fee: 300,
            token_a_price: 0.0,
            token_b_price: 0.0,
        }
    }

    #[test]
    fn test_simulate_swap_fot_discounts_output() {
        let pool = fot_pool();
        let amount_in = U256::from(100_000u64) * U256::from(10u64).pow(U256::from(6)); // 100k USDT

        // 池子 math 输出 gross
        let gross = pool.get_amount_out(
            amount_in,
            U256::from(pool.reserve_0),
            U256::from(pool.reserve_1),
        );
        assert!(gross > U256::ZERO);

        // simulate_swap 返回扣税后 net = gross - floor(gross×fee/10000)（链上语义）
        let net = pool
            .simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)
            .unwrap();
        assert_eq!(
            net,
            gross - gross * U256::from(300u16) / U256::from(10000u16)
        );
        assert!(net < gross);

        // 无 FoT 时回归：返回 gross（不打折）
        let no_fot = UniswapV2Pool {
            token_b: Token::new_with_decimals(pool.token_b.address, 18),
            ..pool.clone()
        };
        let nf = no_fot
            .simulate_swap(pool.token_a.address, pool.token_b.address, amount_in)
            .unwrap();
        assert_eq!(nf, gross);
    }

    #[test]
    fn test_simulate_swap_mut_fot_reserves_stay_gross() {
        let mut pool = fot_pool();
        let amount_in = U256::from(100_000u64) * U256::from(10u64).pow(U256::from(6));
        let gross = pool.get_amount_out(
            amount_in,
            U256::from(pool.reserve_0),
            U256::from(pool.reserve_1),
        );
        let pre_reserve_1 = pool.reserve_1;

        // 返回值 = net
        let net = pool
            .simulate_swap_mut(pool.token_a.address, pool.token_b.address, amount_in)
            .unwrap();
        assert_eq!(
            net,
            gross - gross * U256::from(300u16) / U256::from(10000u16)
        );

        // reserve 变化量 = gross（与链上 Sync 口径一致，扣税不反映在池子余额上）
        let gross_u128: u128 = gross.try_into().unwrap();
        assert_eq!(pool.reserve_1, pre_reserve_1 - gross_u128);

        // 缓存 spot price 已刷新为 swap 后状态（与重新计算一致）
        let expect_a = pool
            .calculate_price(pool.token_a.address, pool.token_b.address)
            .unwrap();
        assert_eq!(
            pool.spot_price(pool.token_a.address, pool.token_b.address)
                .unwrap(),
            expect_a
        );
        let expect_b = pool
            .calculate_price(pool.token_b.address, pool.token_a.address)
            .unwrap();
        assert_eq!(
            pool.spot_price(pool.token_b.address, pool.token_a.address)
                .unwrap(),
            expect_b
        );
    }

    #[test]
    fn test_simulate_swap_exact_out_fot_gross_up() {
        let pool = fot_pool();
        // 目标输出为接收方到手 net
        let target_net = U256::from(1000u64) * U256::from(10u64).pow(U256::from(18)); // 1000 XLS

        let amount_in = pool
            .simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, target_net)
            .unwrap();
        assert!(amount_in > U256::ZERO);

        // 输入 amount_in 后池子输出 gross，扣税后到手 >= target_net（ceil 保证可达）
        let gross_out = pool.get_amount_out(
            amount_in,
            U256::from(pool.reserve_0),
            U256::from(pool.reserve_1),
        );
        let net_out = pool.token_b.fot_net(gross_out);
        assert!(net_out >= target_net);

        // 无 FoT 时回归：exact_out == get_amount_in(target)
        let no_fot = UniswapV2Pool {
            token_b: Token::new_with_decimals(pool.token_b.address, 18),
            ..pool.clone()
        };
        let nf = no_fot
            .simulate_swap_exact_out(pool.token_a.address, pool.token_b.address, target_net)
            .unwrap();
        assert_eq!(
            nf,
            no_fot
                .get_amount_in(
                    target_net,
                    U256::from(no_fot.reserve_0),
                    U256::from(no_fot.reserve_1),
                )
                .unwrap()
        );
    }

    // ==================== BothSides（双向扣税）测试 ====================
    // 链上实测（交易 0xf90b9c...，block 66864081）：
    //   a70e6413 转出名义 656445408742641273262 XLS → 输入侧池子 3d49cdd2 实收
    //   636752046480362035065（97.0000%），K 检查按 balanceOf 差值（实收净额）记账。
    //
    // hop 链语义：`amount_in` = 名义金额。hop N 输出侧扣一次税（fot_net 实收），
    // hop N+1 以该实收值作为**名义**输入再扣一次（input_net）——链上引擎中转
    // 每 hop 一次 transfer 各扣一次税，0.97 × 0.97 是真实语义，不是双重扣税。

    fn fot_both_sides_pool() -> UniswapV2Pool {
        let mut pool = fot_pool();
        pool.token_b.fot_tax = Some(crate::core::fot::FotTaxType::BothSides { fee_bps: 300 });
        pool
    }

    #[test]
    fn test_simulate_swap_both_sides_input_taxed() {
        let pool = fot_both_sides_pool();
        // hop 链场景：amount_in = 名义（hop N 输出实收值），输入侧再扣 3%，
        // 净额参与 math（链上 3d49cdd2 实收 = 名义的 97%）
        let nominal_in = U256::from(656_445_408_742_641_273_262u128); // 名义
        let net_in = nominal_in - nominal_in * U256::from(300u16) / U256::from(10000u16); // 97%
        let expected_out = pool.get_amount_out(
            net_in,
            U256::from(pool.reserve_1),
            U256::from(pool.reserve_0),
        );
        let out = pool
            .simulate_swap(pool.token_b.address, pool.token_a.address, nominal_in)
            .unwrap();
        assert_eq!(out, expected_out);

        // 输出侧同为 XLS 时（token_a → token_b）：返回按 97% 折扣（同 FlatRate）
        let in_a = U256::from(100_000u64) * U256::from(10u64).pow(U256::from(6));
        let gross_b =
            pool.get_amount_out(in_a, U256::from(pool.reserve_0), U256::from(pool.reserve_1));
        let out_b = pool
            .simulate_swap(pool.token_a.address, pool.token_b.address, in_a)
            .unwrap();
        assert_eq!(
            out_b,
            gross_b - gross_b * U256::from(300u16) / U256::from(10000u16)
        );
    }

    #[test]
    fn test_simulate_swap_mut_both_sides_input_taxed() {
        let mut pool = fot_both_sides_pool();
        // 输入 = 名义：reserve 增量 = 扣税后净额（链上 balance 增量 = 实收 97%）
        let nominal_in = U256::from(656_445_408_742_641_273_262u128);
        let net_in = nominal_in - nominal_in * U256::from(300u16) / U256::from(10000u16);
        let pre_reserve_0 = pool.reserve_0;
        let pre_reserve_1 = pool.reserve_1;

        let expected_out = pool.get_amount_out(
            net_in,
            U256::from(pool.reserve_1),
            U256::from(pool.reserve_0),
        );
        let amount_out = pool
            .simulate_swap_mut(pool.token_b.address, pool.token_a.address, nominal_in)
            .unwrap();
        assert_eq!(amount_out, expected_out);

        // reserve_1（XLS）增量 = 扣税后净额（实收值）
        assert_eq!(
            U256::from(pool.reserve_1),
            U256::from(pre_reserve_1) + net_in
        );
        // reserve_0（USDT）减少 = 输出 gross
        assert_eq!(
            U256::from(pool.reserve_0),
            U256::from(pre_reserve_0) - expected_out
        );
    }

    #[test]
    fn test_simulate_swap_exact_out_both_sides_input_gross_up() {
        let pool = fot_both_sides_pool();
        // 输入侧 XLS：exact-out 输出 USDT，输入需 gross-up 覆盖输入侧扣税
        let target_out = U256::from(10_000u64) * U256::from(10u64).pow(U256::from(6)); // 10k USDT

        let amount_in = pool
            .simulate_swap_exact_out(pool.token_b.address, pool.token_a.address, target_out)
            .unwrap();

        let raw_in = pool
            .get_amount_in(
                target_out,
                U256::from(pool.reserve_1),
                U256::from(pool.reserve_0),
            )
            .unwrap();
        // 3% 双向：名义 = ceil((raw_in-1)×10000/9700)+1 > raw_in
        let expected_ceil = (raw_in - U256::from(1u8)) * U256::from(10000u16) / U256::from(9700u16)
            + U256::from(1u8);
        assert_eq!(amount_in, expected_ceil);
        assert!(amount_in > raw_in);

        // 无 FoT 回归：返回 raw_in 原值
        let no_fot = UniswapV2Pool {
            token_b: Token::new_with_decimals(pool.token_b.address, 18),
            ..pool.clone()
        };
        let nf = no_fot
            .simulate_swap_exact_out(pool.token_b.address, pool.token_a.address, target_out)
            .unwrap();
        assert_eq!(nf, raw_in);
    }

    #[test]
    fn test_calculate_price_edge_case() {
        let token_a = address!("0d500b1d8e8ef31e21c99d1db9a6444d3adf1270");
        let token_b = address!("8f18dc399594b451eda8c5da02d0563c0b2d0f16");
        let pool = UniswapV2Pool {
            address: address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
            last_synced_block: 0,
            token_a: Token::new_with_decimals(
                address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                6,
            ),
            token_b: Token::new_with_decimals(
                address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                18,
            ),
            reserve_0: 23595096345912178729927,
            reserve_1: 154664232014390554564,
            total_supply: U256::ZERO,
            fee: 300,
            token_a_price: 1658.3725965327264, // Not used but needed for init
            token_b_price: 0.0006030007985483893,
        };

        assert!(pool.calculate_price(token_a, Address::default()).unwrap() != 0.0);
        assert!(pool.calculate_price(token_b, Address::default()).unwrap() != 0.0);
    }

    #[tokio::test]
    async fn test_calculate_price() {
        let pool = UniswapV2Pool {
            address: address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
            last_synced_block: 0,
            token_a: Token::new_with_decimals(
                address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                6,
            ),
            token_b: Token::new_with_decimals(
                address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                18,
            ),
            reserve_0: 47092140895915,
            reserve_1: 28396598565590008529300,
            total_supply: U256::ZERO,
            fee: 300,
            token_a_price: 1658.3725965327264, // Not used but needed for init
            token_b_price: 0.0006030007985483893,
        };

        let price_a_64_x = pool
            .calculate_price(pool.token_a.address, Address::default())
            .unwrap();
        let price_b_64_x = pool
            .calculate_price(pool.token_b.address, Address::default())
            .unwrap();

        // No precision loss: 30591574867092394336528 / 2**64
        assert_eq!(1658.3725965327264, price_b_64_x);
        // Precision loss: 11123401407064628 / 2**64
        assert_eq!(0.0006030007985483893, price_a_64_x);
    }

    #[tokio::test]
    async fn test_calculate_price_64_x_64() {
        let pool = UniswapV2Pool {
            address: address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"),
            last_synced_block: 0,
            token_a: Token::new_with_decimals(
                address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                6,
            ),
            token_b: Token::new_with_decimals(
                address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                18,
            ),
            reserve_0: 47092140895915,
            reserve_1: 28396598565590008529300,
            total_supply: U256::ZERO,
            fee: 300,
            token_a_price: 1658.3725965327264, // Not used but needed for init
            token_b_price: 0.0006030007985483893,
        };

        let price_a_64_x = pool.calculate_price_64_x_64(pool.token_a.address).unwrap();
        let price_b_64_x = pool.calculate_price_64_x_64(pool.token_b.address).unwrap();

        assert_eq!(30591574867092394336528, price_b_64_x);
        assert_eq!(11123401407064628, price_a_64_x);
    }

    #[tokio::test]
    async fn test_simulate_swap_exact_out_matches_router() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);
        let provider = ProviderBuilder::new().connect_client(client);

        let router = IUniswapV2Router02::new(
            address!("7a250d5630B4cF539739dF2C5dAcb4c659F2488D"),
            provider.clone(),
        );
        let block = BlockId::from(provider.get_block_number().await?);

        // Source: local DB query (2026-03-24)
        // psql -d pools_index
        // SELECT address FROM pools WHERE dex_type='uniswap_v2' AND chain_id=1
        //   AND token0/token1 in {USDC,USDT,WETH,WBTC,DAI}
        let pool_addresses = [
            address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"), // USDC/WETH
            address!("0d4a11d5EEaaC28EC3F61d100daF4d40471f1852"), // WETH/USDT
            address!("A478c2975Ab1Ea89e8196811F51A7B7Ade33eB11"), // DAI/WETH
            address!("BB2b8038a1640196FbE3e38816F3e67Cba72D940"), // WBTC/WETH
            address!("3041CbD36888bECc7bbCBc0045E3B1f144466f5f"), // USDC/USDT
        ];

        for pool_address in pool_addresses {
            let pool = UniswapV2Pool::new(pool_address)
                .init(block, provider.clone())
                .await?;

            let unit_a = U256::from(10u64).pow(U256::from(pool.token_a.decimals));
            let unit_b = U256::from(10u64).pow(U256::from(pool.token_b.decimals));
            let reserve_a = U256::from(pool.reserve_0);
            let reserve_b = U256::from(pool.reserve_1);

            let amount_out_ab = std::cmp::max(
                U256::from(1u8),
                std::cmp::min(
                    unit_b / U256::from(1_000u64),
                    reserve_b / U256::from(100_000u64),
                ),
            );
            let amount_out_ba = std::cmp::max(
                U256::from(1u8),
                std::cmp::min(
                    unit_a / U256::from(1_000u64),
                    reserve_a / U256::from(100_000u64),
                ),
            );

            if amount_out_ab > U256::ZERO {
                let local_in = pool.simulate_swap_exact_out(
                    pool.token_a.address,
                    pool.token_b.address,
                    amount_out_ab,
                )?;
                let path = vec![pool.token_a.address, pool.token_b.address];
                let chain = router
                    .getAmountsIn(amount_out_ab, path)
                    .block(block)
                    .call()
                    .await?;
                assert_eq!(local_in, chain[0], "pool={} direction=a->b", pool.address);
            }

            if amount_out_ba > U256::ZERO {
                let local_in = pool.simulate_swap_exact_out(
                    pool.token_b.address,
                    pool.token_a.address,
                    amount_out_ba,
                )?;
                let path = vec![pool.token_b.address, pool.token_a.address];
                let chain = router
                    .getAmountsIn(amount_out_ba, path)
                    .block(block)
                    .call()
                    .await?;
                assert_eq!(local_in, chain[0], "pool={} direction=b->a", pool.address);
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests_price {
    use super::*;
    use alloy::{
        primitives::address,
        providers::ProviderBuilder,
        rpc::client::ClientBuilder,
        transports::layers::{RetryBackoffLayer, ThrottleLayer},
    };

    #[tokio::test]
    async fn test_calculate_price() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = ProviderBuilder::new().connect_client(client);

        let block_number = BlockId::from(18000000); // Fixed block for deterministic results
        let mut pool = UniswapV2Pool::new(address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc"));
        pool = pool.init(block_number, provider.clone()).await?;

        let price_a = pool.calculate_price(pool.token_a.address, Address::default())?;
        let price_b = pool.calculate_price(pool.token_b.address, Address::default())?;

        // WETH/USDC prices at block 18000000
        // WETH (token0) decimals 18
        // USDC (token1) decimals 6
        // Reserve0 (WETH): ~...
        // Reserve1 (USDC): ~...
        // Price should be roughly 1600 USDC per ETH

        println!("Token A (WETH) Price: {}", price_a);
        println!("Token B (USDC) Price: {}", price_b);

        assert!(price_a > 1000.0 && price_a < 2000.0); // Rough sanity check for block 18000000
        assert!(price_b > 0.0005 && price_b < 0.001);

        Ok(())
    }
}

#[cfg(test)]
mod tests_burn {
    use super::*;
    use alloy::primitives::address;

    const POOL_ADDR: Address = address!("B4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc");
    const HOLDER: Address = address!("1111111111111111111111111111111111111111");
    const HOLDER_B: Address = address!("2222222222222222222222222222222222222222");
    const FEE_TO: Address = address!("3333333333333333333333333333333333333333");
    /// Uniswap V2 `MINIMUM_LIQUIDITY`
    const MINIMUM_LIQUIDITY: u64 = 1000;

    fn supply_pool() -> UniswapV2Pool {
        UniswapV2Pool {
            address: POOL_ADDR,
            last_synced_block: 12345,
            token_a: Token::new_with_decimals(
                address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
                6,
            ),
            token_b: Token::new_with_decimals(
                address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
                18,
            ),
            reserve_0: 1_000_000u128,
            reserve_1: 2_000_000u128,
            total_supply: U256::from(10_000u64),
            fee: 300,
            token_a_price: 2.0,
            token_b_price: 0.5,
        }
    }

    fn lp_transfer_log(from: Address, to: Address, value: U256) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: POOL_ADDR,
                data: IUniswapV2Pair::Transfer { from, to, value }.encode_log_data(),
            },
            block_number: Some(1000),
            ..Default::default()
        }
    }

    fn sync_log(reserve_0: u64, reserve_1: u64) -> Log {
        Log {
            inner: alloy::primitives::Log {
                address: POOL_ADDR,
                data: IUniswapV2Pair::Sync {
                    reserve0: alloy::primitives::Uint::<112, 2>::from(reserve_0),
                    reserve1: alloy::primitives::Uint::<112, 2>::from(reserve_1),
                }
                .encode_log_data(),
            },
            block_number: Some(1001),
            ..Default::default()
        }
    }

    // ---------- simulate_burn：公式 / 纯读取 / 边界 ----------

    #[test]
    fn test_simulate_burn_formula() {
        let pool = supply_pool();

        // 25% 份额：amount0 = 2500 * 1_000_000 / 10_000 = 250_000
        let (a0, a1) = pool
            .simulate_burn(U256::from(2_500u64))
            .expect("burn should succeed");
        assert_eq!(a0, U256::from(250_000u64));
        assert_eq!(a1, U256::from(500_000u64));
        // 顺序约定：第一个值对应 token0 / token_a
        assert!(a0 <= U256::from(pool.reserve_0) && a1 <= U256::from(pool.reserve_1));

        // floor 取整：9999 * 1000 / 10000 = 999
        let mut p = pool.clone();
        p.reserve_0 = 1000;
        let (a0, _) = p.simulate_burn(U256::from(9_999u64)).unwrap();
        assert_eq!(a0, U256::from(999u64));

        // lp == 0：固定返回 (0, 0)（R6 文档口径）
        assert_eq!(
            pool.simulate_burn(U256::ZERO).unwrap(),
            (U256::ZERO, U256::ZERO)
        );

        // 全额赎回：恰好拿走全部储备
        let (a0, a1) = pool.simulate_burn(U256::from(10_000u64)).unwrap();
        assert_eq!(a0, U256::from(pool.reserve_0));
        assert_eq!(a1, U256::from(pool.reserve_1));
    }

    #[test]
    fn test_simulate_burn_is_pure_read() {
        let pool = supply_pool();
        let before = pool.clone();
        let _ = pool.simulate_burn(U256::from(5_000u64)).unwrap();
        assert_eq!(pool.total_supply, before.total_supply);
        assert_eq!(pool.reserve_0, before.reserve_0);
        assert_eq!(pool.reserve_1, before.reserve_1);
        assert_eq!(pool.token_a_price, before.token_a_price);
        assert_eq!(pool.token_b_price, before.token_b_price);
        assert_eq!(pool.last_synced_block, before.last_synced_block);
    }

    #[test]
    fn test_simulate_burn_errors() {
        // supply == 0（旧快照缺失 / 空池）：不可用，报错
        let mut p = supply_pool();
        p.total_supply = U256::ZERO;
        assert!(matches!(
            p.simulate_burn(U256::from(1u64)),
            Err(AMMError::UniswapV2Error(
                UniswapV2Error::TotalSupplyUnavailable
            ))
        ));

        // lp > supply
        let p = supply_pool();
        assert!(matches!(
            p.simulate_burn(U256::from(10_001u64)),
            Err(AMMError::UniswapV2Error(
                UniswapV2Error::LpAmountExceedsTotalSupply
            ))
        ));

        // 零储备
        let mut p = supply_pool();
        p.reserve_1 = 0;
        assert!(matches!(
            p.simulate_burn(U256::from(1u64)),
            Err(AMMError::UniswapV2Error(
                UniswapV2Error::InsufficientReserves
            ))
        ));

        // 乘法溢出：supply ≈ 2^256 × reserve = u128::MAX
        let mut p = supply_pool();
        p.total_supply = U256::MAX;
        p.reserve_0 = u128::MAX;
        p.reserve_1 = 1;
        assert!(matches!(
            p.simulate_burn(U256::MAX),
            Err(AMMError::UniswapV2Error(UniswapV2Error::ArithmeticOverflow))
        ));
    }

    #[test]
    fn test_serde_old_snapshot_without_total_supply() {
        let pool = supply_pool();
        let json = serde_json::to_string(&pool).unwrap();
        assert!(json.contains("total_supply"));

        // 模拟旧版本快照：移除 total_supply 字段
        let mut map: serde_json::Value = serde_json::from_str(&json).unwrap();
        map.as_object_mut().unwrap().remove("total_supply");
        let old: UniswapV2Pool = serde_json::from_value(map).unwrap();
        assert_eq!(old.total_supply, U256::ZERO);

        // 旧快照不可用于 burn：报错而不是算出错误数量（R1）
        assert!(old.simulate_burn(U256::from(1u64)).is_err());
        // swap 路径不受影响
        assert!(old
            .simulate_swap(old.token_a.address, old.token_b.address, U256::from(1u64))
            .is_ok());

        // 新结构 round-trip 保值
        let rt: UniswapV2Pool = serde_json::from_str(&json).unwrap();
        assert_eq!(rt.total_supply, pool.total_supply);
    }

    // ---------- sync：LP Transfer 维护 total_supply ----------

    #[test]
    fn test_sync_lp_transfer_updates_total_supply() {
        let mut p = supply_pool();

        // mint：Transfer(0, holder, x) → supply += x
        p.sync(&lp_transfer_log(Address::ZERO, HOLDER, U256::from(500u64)))
            .unwrap();
        assert_eq!(p.total_supply, U256::from(10_500u64));

        // burn：Transfer(holder, 0, x) → supply -= x
        p.sync(&lp_transfer_log(HOLDER, Address::ZERO, U256::from(300u64)))
            .unwrap();
        assert_eq!(p.total_supply, U256::from(10_200u64));

        // 普通 LP 转账：supply 不变
        p.sync(&lp_transfer_log(HOLDER, HOLDER_B, U256::from(100u64)))
            .unwrap();
        assert_eq!(p.total_supply, U256::from(10_200u64));

        // MINIMUM_LIQUIDITY：Transfer(0, 0, 1000) 仍是 mint（R3 陷阱）
        p.sync(&lp_transfer_log(
            Address::ZERO,
            Address::ZERO,
            U256::from(MINIMUM_LIQUIDITY),
        ))
        .unwrap();
        assert_eq!(p.total_supply, U256::from(11_200u64));

        // fee LP mint：Transfer(0, feeTo, x) → supply += x
        p.sync(&lp_transfer_log(Address::ZERO, FEE_TO, U256::from(123u64)))
            .unwrap();
        assert_eq!(p.total_supply, U256::from(11_323u64));

        // reserves / 价格缓存不受 Transfer 影响
        assert_eq!(p.reserve_0, 1_000_000);
        assert_eq!(p.reserve_1, 2_000_000);
    }

    #[test]
    fn test_sync_lp_transfer_from_wrong_address_ignored() {
        let mut p = supply_pool();
        // 非 pair 地址发出的 Transfer（如底层 token 日志误投）不得改动 supply
        let log = Log {
            inner: alloy::primitives::Log {
                address: HOLDER,
                data: IUniswapV2Pair::Transfer {
                    from: Address::ZERO,
                    to: HOLDER,
                    value: U256::from(999u64),
                }
                .encode_log_data(),
            },
            block_number: Some(1000),
            ..Default::default()
        };
        p.sync(&log).unwrap();
        assert_eq!(p.total_supply, U256::from(10_000u64));
    }

    #[test]
    fn test_sync_burn_on_unavailable_supply_returns_resync() {
        let mut p = supply_pool();
        p.total_supply = U256::ZERO; // 旧快照未锚定的不可用状态
        let action = p
            .sync(&lp_transfer_log(HOLDER, Address::ZERO, U256::from(100u64)))
            .unwrap();
        // 不可应用：报警走 Resync 通道，绝不静默算错（R7）
        assert_eq!(action, SyncAction::Resync);
        assert_eq!(p.total_supply, U256::ZERO);
    }

    #[test]
    fn test_sync_sync_event_does_not_touch_total_supply() {
        let mut p = supply_pool();
        p.sync(&sync_log(5_000_000, 6_000_000)).unwrap();
        assert_eq!(p.total_supply, U256::from(10_000u64));
        assert_eq!(p.reserve_0, 5_000_000);
        assert_eq!(p.reserve_1, 6_000_000);
    }

    #[test]
    fn test_sync_events_include_transfer() {
        let p = supply_pool();
        let events = p.sync_events();
        assert!(events.contains(&IUniswapV2Pair::Sync::SIGNATURE_HASH));
        assert!(events.contains(&IUniswapV2Pair::Transfer::SIGNATURE_HASH));
    }

    // ---------- 网络测试：初始化锚定 ----------

    #[tokio::test]
    async fn test_init_total_supply_matches_chain() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;
        let client = alloy::rpc::client::ClientBuilder::default()
            .layer(alloy::transports::layers::ThrottleLayer::new(250))
            .layer(alloy::transports::layers::RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);
        let provider = alloy::providers::ProviderBuilder::new().connect_client(client);

        sol! {
            #[sol(rpc)]
            contract IERC20TotalSupply {
                function totalSupply() external view returns (uint256);
            }
        }

        let pool = UniswapV2Pool::new(POOL_ADDR)
            .init(BlockId::latest(), provider.clone())
            .await?;

        let pair = IERC20TotalSupply::new(POOL_ADDR, provider);
        let chain_supply = pair.totalSupply().call().await?;

        assert!(pool.total_supply > U256::ZERO);
        assert_eq!(pool.total_supply, chain_supply);
        Ok(())
    }

    // ---------- 实时同步回归（验收 6.3）：真实链上事件区间回放 ----------
    //
    // 在 (head-N, head] 区间内回放 pair 的**真实** Sync + LP Transfer 日志，
    // 要求回放后 reserves 与 total_supply 与链上最新状态逐 wei 一致，
    // 且全程无不可应用事件（sync 不触发 Resync）。
    // 运行：ETHEREUM_PROVIDER=<rpc> cargo test --lib \
    //   uniswap_v2::tests_burn::test_realtime_event_replay_matches_chain
    #[tokio::test]
    async fn test_realtime_event_replay_matches_chain() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;
        let client = alloy::rpc::client::ClientBuilder::default()
            .layer(alloy::transports::layers::RetryBackoffLayer::new(10, 1000, 330))
            .http(rpc_endpoint.parse()?);
        let provider = alloy::providers::ProviderBuilder::new().connect_client(client);

        sol! {
            #[sol(rpc)]
            contract IReservesSupply {
                function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
                function totalSupply() external view returns (uint256);
            }
        }
        let pair = IReservesSupply::new(POOL_ADDR, provider.clone());

        let head = provider.get_block_number().await?;
        // 部分供应商有 getLogs 块范围限制：跨度递减重试
        let (anchor, logs) = {
            let mut span = 2_000u64;
            loop {
                let anchor = head.saturating_sub(span);
                let filter = alloy::rpc::types::Filter::new()
                    .address(POOL_ADDR)
                    .event_signature(vec![
                        IUniswapV2Pair::Sync::SIGNATURE_HASH,
                        IUniswapV2Pair::Transfer::SIGNATURE_HASH,
                    ])
                    .from_block(anchor + 1)
                    .to_block(head);
                match provider.get_logs(&filter).await {
                    Ok(logs) => break (anchor, logs),
                    Err(e) if span > 400 => {
                        println!("get_logs span={span} failed, halving: {e}");
                        span /= 2;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        };

        // 锚定块初始化（reserves + totalSupply 同块锚定）
        let mut pool = UniswapV2Pool::new(POOL_ADDR)
            .init(BlockId::from(anchor), provider.clone())
            .await?;
        assert!(pool.total_supply > U256::ZERO);

        // 逐条回放真实事件
        let mut sync_count = 0usize;
        let mut transfer_count = 0usize;
        for log in &logs {
            let action = pool.sync(log)?;
            assert_eq!(
                action,
                SyncAction::None,
                "unexpected Resync during replay at block {:?}",
                log.block_number
            );
            if log.topics()[0] == IUniswapV2Pair::Sync::SIGNATURE_HASH {
                sync_count += 1;
            } else {
                transfer_count += 1;
            }
        }
        println!(
            "replayed {sync_count} Sync + {transfer_count} LP Transfer events over (block {anchor}, {head}]"
        );
        assert!(transfer_count > 0, "no LP Transfer events in range; pick an active pair");

        // 回放结果与链上最新状态逐 wei 对比
        let reserves = pair.getReserves().call().await?;
        let chain_supply = pair.totalSupply().call().await?;
        assert_eq!(
            pool.reserve_0,
            reserves.reserve0.to::<u128>(),
            "reserve_0 drift after replay"
        );
        assert_eq!(
            pool.reserve_1,
            reserves.reserve1.to::<u128>(),
            "reserve_1 drift after replay"
        );
        assert_eq!(pool.total_supply, chain_supply, "total_supply drift after replay");

        // 回放后的状态上做一次 simulate_burn（0.1% 份额）验证可用性
        let lp = pool.total_supply / U256::from(1_000u16);
        let (a0, a1) = pool.simulate_burn(lp)?;
        assert!(a0 > U256::ZERO && a1 > U256::ZERO);
        println!("simulate_burn(0.1%) = ({a0}, {a1})");
        Ok(())
    }

    // ---------- 主网 fork 对照测试（验收 6.2） ----------
    //
    // 需要 anvil + ETHEREUM_PROVIDER：
    //   PATH=~/.foundry/bin:$PATH ETHEREUM_PROVIDER=<rpc> \
    //     cargo test --lib uniswap_v2::tests_burn -- --ignored --nocapture

    async fn anvil_rpc(
        url: &str,
        method: &str,
        params: serde_json::Value,
    ) -> eyre::Result<serde_json::Value> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let response = reqwest::Client::new()
            .post(url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        if let Some(error) = response.get("error") {
            eyre::bail!("anvil {method} failed: {error}");
        }
        Ok(response
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    fn hex_addr(value: Address) -> String {
        format!("0x{}", alloy::hex::encode(value.as_slice()))
    }

    #[tokio::test]
    #[ignore = "requires anvil and ETHEREUM_PROVIDER"]
    async fn test_simulate_burn_matches_onchain_burn_on_fork() -> eyre::Result<()> {
        dotenv::dotenv().ok();
        let rpc = std::env::var("ETHEREUM_PROVIDER")?;

        // 保证 anvil 可被找到（默认安装于 ~/.foundry/bin）
        if let Ok(home) = std::env::var("HOME") {
            if let Ok(cur) = std::env::var("PATH") {
                let foundry_bin = format!("{home}/.foundry/bin");
                if !cur.contains(&foundry_bin) {
                    std::env::set_var("PATH", format!("{foundry_bin}:{cur}"));
                }
            }
        }

        let anvil = alloy_node_bindings::Anvil::new().fork(rpc).spawn();
        let url = anvil.endpoint_url().to_string();
        let provider = alloy::providers::ProviderBuilder::new().connect_http(anvil.endpoint_url());

        sol! {
            #[sol(rpc)]
            contract IV2PairFork {
                function transfer(address to, uint256 value) external returns (bool);
                function burn(address to) external;
                function balanceOf(address) external view returns (uint256);
                function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
                function totalSupply() external view returns (uint256);
                event Transfer(address indexed from, address indexed to, uint256 value);
                // 真实 v2-core Burn 事件为 4 参数（topic0 = 0xdccd412f…）
                event Burn(address indexed sender, uint256 amount0, uint256 amount1, address indexed to);
            }
        }

        let pair = IV2PairFork::new(POOL_ADDR, provider.clone());
        let fork_block = provider.get_block_number().await?;
        println!("forked at block {fork_block}");

        // 本地池子初始化（batch 合约 7 元组，与 reserves 同块锚定）
        let pool = UniswapV2Pool::new(POOL_ADDR)
            .init(BlockId::from(fork_block), provider.clone())
            .await?;
        assert!(pool.total_supply > U256::ZERO);
        let init_supply = pool.total_supply;

        // LP 持有人：向新地址直接注入 LP 余额。UniswapV2Pair 继承 UniswapV2ERC20，
        // 存储布局：slot 0 = totalSupply，slot 1 = balanceOf 映射，slot 2 = allowance。
        // 注入槽位：`keccak256(abi.encode(holder, 1))`。避免依赖历史 Transfer
        // 日志寻找持有人——公共 fork RPC 通常没有 archive 权限。
        // 注入不改变 totalSupply：burn 数学用真实 totalSupply，lp ≤ supply 仍成立。
        let holder = address!("4444444444444444444444444444444444444444");
        let granted = init_supply / U256::from(2u8);
        let balance_slot = alloy::primitives::keccak256(<(
            Address,
            U256,
        ) as SolValue>::abi_encode(&(holder, U256::from(1u8))));
        anvil_rpc(
            &url,
            "anvil_setStorageAt",
            serde_json::json!([
                hex_addr(POOL_ADDR),
                format!("0x{}", alloy::hex::encode(balance_slot)),
                format!("0x{}", alloy::hex::encode(granted.to_be_bytes::<32>()))
            ]),
        )
        .await?;

        let holder_balance = pair.balanceOf(holder).call().await?;
        assert_eq!(holder_balance, granted, "LP balance injection failed");

        // impersonate + gas
        anvil_rpc(
            &url,
            "anvil_impersonateAccount",
            serde_json::json!([hex_addr(holder)]),
        )
        .await?;
        anvil_rpc(
            &url,
            "anvil_setBalance",
            serde_json::json!([hex_addr(holder), "0xde0b6b3a7640000"]),
        )
        .await?;

        // 两个场景：小额、大额（持有人余额的 99%）
        for lp_amount in [
            U256::from(10u64).pow(U256::from(12)),
            granted * U256::from(99u8) / U256::from(100u8),
        ] {
            if lp_amount.is_zero() || lp_amount > init_supply {
                continue;
            }

            // 本地状态快照（fork 上无外部交易，transfer 前后 reserves/supply 不变）
            let reserves = pair.getReserves().call().await?;
            let supply_now = pair.totalSupply().call().await?;
            let mut local = pool.clone();
            local.reserve_0 = reserves.reserve0.to::<u128>();
            local.reserve_1 = reserves.reserve1.to::<u128>();
            local.total_supply = supply_now;

            // 链上执行：LP.transfer(pair, lp) → pair.burn(holder)
            let transfer_data =
                IV2PairFork::transferCall { to: POOL_ADDR, value: lp_amount }.abi_encode();
            let hash: String = anvil_rpc(
                &url,
                "eth_sendTransaction",
                serde_json::json!([{
                    "from": hex_addr(holder),
                    "to": hex_addr(POOL_ADDR),
                    "data": format!("0x{}", alloy::hex::encode(&transfer_data)),
                    "gas": "0x1e8480",
                }]),
            )
            .await?
            .as_str()
            .map(|s| s.to_string())
            .ok_or(eyre::eyre!("eth_sendTransaction returned non-string"))?;
            let hash: alloy::primitives::B256 = hash.parse()?;
            // anvil 自动出块，但收据查询偶发竞态：轮询等待
            let mut receipt = None;
            for _ in 0..20 {
                if let Some(r) = provider.get_transaction_receipt(hash).await? {
                    receipt = Some(r);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let transfer_receipt = receipt.ok_or(eyre::eyre!("transfer receipt missing"))?;
            assert!(
                transfer_receipt.status(),
                "transfer tx reverted: {hash}"
            );

            // pair.burn() 销毁的是 pair 的**全部** LP 余额（含历史误转 dust），
            // 对照口径以转账后 pair 实际持有的 LP 数量为准
            let effective_lp = pair.balanceOf(POOL_ADDR).call().await?;
            assert!(effective_lp >= lp_amount);

            let burn_data = IV2PairFork::burnCall { to: holder }.abi_encode();
            let hash: String = anvil_rpc(
                &url,
                "eth_sendTransaction",
                serde_json::json!([{
                    "from": hex_addr(holder),
                    "to": hex_addr(POOL_ADDR),
                    "data": format!("0x{}", alloy::hex::encode(&burn_data)),
                    "gas": "0x1e8480",
                }]),
            )
            .await?
            .as_str()
            .map(|s| s.to_string())
            .ok_or(eyre::eyre!("eth_sendTransaction returned non-string"))?;
            let hash: alloy::primitives::B256 = hash.parse()?;
            let mut receipt = None;
            for _ in 0..20 {
                if let Some(r) = provider.get_transaction_receipt(hash).await? {
                    receipt = Some(r);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let receipt = receipt.ok_or(eyre::eyre!("burn receipt missing"))?;
            assert!(receipt.status(), "burn tx reverted: {hash}");

            // 链上真实 burn 输出来自 Burn 事件
            let mut onchain = None;
            let logs = receipt.inner.logs();
            println!("burn receipt: status={} logs={}", receipt.status(), logs.len());
            for log in logs {
                match IV2PairFork::Burn::decode_log(&log.inner) {
                    Ok(ev) => {
                        onchain = Some((ev.amount0, ev.amount1));
                        break;
                    }
                    Err(e) => println!("log decode: {e}"),
                }
            }
            let (onchain0, onchain1) =
                onchain.ok_or(eyre::eyre!("Burn event not found in receipt"))?;

            // 对照口径：burn() 在计算份额前会先执行 _mintFee（k 增长的协议费
            // LP 铸造，收据中的 LP Transfer(0, feeTo, x) 即它），且 _burn 在
            // 计算之后才扣减 supply ⇒ 计算时 supply = burn 后 supply + effective_lp。
            // reserves 在计算时与刷新值一致（fee mint 不动 token 余额，fork 上
            // 无外部交易）。
            let chain_supply_after = pair.totalSupply().call().await?;
            local.total_supply = chain_supply_after + effective_lp;
            let (local0, local1) = local.simulate_burn(effective_lp)?;

            println!(
                "lp={lp_amount} effective_lp={effective_lp} supply_at_compute={chain_supply_after}+{effective_lp} local=({local0},{local1}) onchain=({onchain0},{onchain1})"
            );
            assert_eq!(local0, onchain0, "amount0 mismatch for lp={effective_lp}");
            assert_eq!(local1, onchain1, "amount1 mismatch for lp={effective_lp}");
        }

        Ok(())
    }
}
