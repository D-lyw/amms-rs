use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
};
use eyre::Result;

use super::error::AMMError;

/// Action required after syncing a log
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    /// No further action needed
    None,
    /// Pool requires asynchronous update (e.g. fetching external price)
    AsyncUpdate,
    /// Pool state is invalid/incomplete, requires full re-sync
    Resync,
}

#[allow(async_fn_in_trait)]
pub trait AutomatedMarketMaker: Send + Sync + 'static {
    /// Address of the AMM
    fn address(&self) -> Address;

    /// Returns the list of supported chain IDs for this AMM.
    /// If None, it supports all chains (chain-agnostic).
    /// If Some(chains), it only supports the chains in the list.
    fn supported_chains(&self) -> Option<Vec<u64>> {
        None
    }

    /// 块级水位：本地状态**已一致到**的链上块号（不是“新鲜度”）。
    ///
    /// 消费者只用它做幂等去重、reorg/回卷保护与写回单调判断；不要用它判断
    /// “某个字段是否新鲜”（见 `docs/dynamic_state_sync_principles.md` 规则 2）。
    fn last_synced_block(&self) -> u64;

    /// 推进块级水位，**必须单调不回退**。实现一律写成：
    ///
    /// ```ignore
    /// self.last_synced_block = self.last_synced_block.max(block_number);
    /// ```
    ///
    /// 原因：写回路径（`state_space::maintenance` 的 AsyncUpdate / Resync、日志
    /// 回放）会拿它与本地已推进的水位做 max 再落地。若实现是普通赋值，传入更旧
    /// 的块号会把水位**回退**，导致后续旧块日志被重新应用（重复消费/双计），或
    /// 让 `DeferredStale` 新鲜度守卫失效（旧快照覆盖更新的实时状态）。
    fn set_last_synced_block(&mut self, block_number: u64);

    /// Event signatures that indicate when the AMM should be synced
    fn sync_events(&self) -> Vec<B256>;

    /// Syncs the AMM state
    fn sync(&mut self, log: &Log) -> Result<SyncAction, AMMError>;

    /// Returns a list of token addresses used in the AMM
    fn tokens(&self) -> Vec<Address>;

    /// Calculates the price of `base_token` in terms of `quote_token`
    fn calculate_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError>;

    /// Returns the cached spot price of `base_token` in terms of `quote_token`
    /// This is an O(1) operation using pre-calculated values.
    fn spot_price(&self, base_token: Address, quote_token: Address) -> Result<f64, AMMError> {
        // Default implementation falls back to calculate_price for unoptimized AMMs
        self.calculate_price(base_token, quote_token)
    }

    /// Checks if the pool has sufficient liquidity to be considered for arbitrage.
    /// Used to filter out "zombie" or dust pools that distort price calculations.
    fn has_sufficient_liquidity(&self) -> bool {
        true
    }

    /// Returns the decimals of the token in the pool
    fn decimals(&self, token: Address) -> u8;

    /// Simulate a swap
    /// Returns the amount_out in `quote token` for a given `amount_in` of `base_token`
    fn simulate_swap(
        &self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError>;

    /// Simulate a swap, mutating the AMM state
    /// Returns the amount_out in `quote token` for a given `amount_in` of `base_token`
    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError>;

    /// Simulate a swap with an exact output amount.
    /// Returns the amount_in in `base token` required to receive `amount_out` of `quote token`.
    fn simulate_swap_exact_out(
        &self,
        _base_token: Address,
        _quote_token: Address,
        _amount_out: U256,
    ) -> Result<U256, AMMError> {
        Err(AMMError::UnsupportedSwapExactOut)
    }

    /// Initializes an empty pool and syncs state up to `block_number`
    async fn init<N, P>(self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        Self: Sized,
        N: Network,
        P: Provider<N> + Clone;

    /// Updates the AMM state asynchronously (e.g. fetching external parameters like Oracle prices)
    /// This is called after `sync` (log application) to allow for expensive/async updates.
    async fn update<N, P>(&mut self, _provider: P) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        Ok(())
    }
}
