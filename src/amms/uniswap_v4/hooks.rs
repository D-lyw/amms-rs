use alloy::primitives::U256;
use serde::{Deserialize, Serialize};

/// V4 hook 收费建模（白名单制，只建模影响用户本地 swap 模拟结果的逻辑）。
///
/// 设计约束（对应 v4-core 记账语义）：
/// - `AfterSwapProportional`：池子核心做市状态（sqrtPrice / tick / liquidity）按
///   “无 hook 的核心 swap”演化，只调整用户侧的净得 / 实付。
/// - `QuoteSideProportional`：`beforeSwap` 返回的 delta 会改变进入 core 的指定
///   金额——zeroForOne exact-in 时 core 只看到净输入，oneForZero exact-out 时
///   需要先把净输出 gross-up 再交给 core。本模型严格调整该 core 入/出量。
/// - 一个 hook 是否被支持由上层（索引 / 池加载）按地址白名单判定：白名单内且
///   完成本模型参数装配的池子才能进入模拟；未建模的带 hook 池子必须被过滤，
///   否则本地模拟会漏掉 hook 对 swap 结果的影响。
///
/// 当前建模类别：
/// - [`AfterSwapProportional`]：afterSwap 按核心 swap“非指定侧”毛额收取比例
///   费用（Flaunch 式 Internal Swap Pool / PonsV2MemeHook 类）。
///   对齐证据：v4-core `Hooks.afterSwap` 将 hook 返回 delta 记到 hook 地址并
///   从 caller delta 中扣除（`swapDelta = coreDelta - hookDelta`），因此：
///   - exact-input：用户净得 = 毛输出 − Σ floor(毛输出 × c_i / 10000)
///   - exact-output：用户实付 = 毛输入 + Σ floor(毛输入 × c_i / 10000)
///   费率按“组件”表达而不是单值：PonsV2MemeHook 在链上把 hookFeeBps 与
///   creatorTaxBps 分开各自向下取整后再相加（feeAmount / taxAmount 分开
///   计提），合并成一个 bps 单次截断会在进位时差 1 wei；逐组件截断与其
///   链上舍入语义完全一致（已由真实主网 fork 对照测试验证）。
/// - [`QuoteSideProportional`]：beforeSwap/afterSwap 始终在 quote（currency0）
///   侧收取 ppm 比例费，PadHook / Community Hook 类。语义与 v4-core
///   `Hooks.beforeSwap/afterSwap` 的 delta 一致：
///   - zeroForOne exact-in：fee = floor(input × f / 1e6)，core 只收到 input−fee；
///   - oneForZero exact-in：fee = floor(gross_out × f / 1e6)，用户收 gross_out−fee；
///   - zeroForOne exact-out：fee = floor(gross_in × f / (1e6−f))，用户付 gross_in+fee；
///   - oneForZero exact-out：fee = floor(net_out × f / (1e6−f))，core 需产出 net_out+fee。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum V4HookFee {
    #[default]
    /// 无 hook 或白名单内已审计为“不改变 swap 结果”的 hook。
    None,
    /// afterSwap 比例收费。
    /// 语义以 pool 的 zeroForOne 方向表达：zero_for_one_bps 是用户支付
    /// currency0（swap currency0→currency1）时的费率组件集合。
    AfterSwapProportional {
        /// 费率组件（bps）列表：zeroForOne 方向（用户以 currency0 换 currency1）。
        zero_for_one_bps: Vec<u16>,
        /// 费率组件（bps）列表：oneForZero 方向（用户以 currency1 换 currency0）。
        one_for_zero_bps: Vec<u16>,
    },
    /// 始终在 quote（currency0）侧收取的比例费（PadHook / Community Hook）。
    ///
    /// 数值使用链上原生 ppm（百万分之一），`fee_ppm = 20000` 即 2%。
    /// `fee_ppm` 必须小于 `1_000_000`；当前 PadHook 工厂上限为 30000（3%）。
    QuoteSideProportional {
        /// 以 quote 侧毛额计的总费率，单位 ppm。
        fee_ppm: u32,
    },
}

const HOOK_FEE_PPM_DENOMINATOR: u64 = 1_000_000;

#[inline]
fn ppm_fee(amount: U256, fee_ppm: u32) -> U256 {
    if amount.is_zero() || fee_ppm == 0 {
        return U256::ZERO;
    }
    amount * U256::from(fee_ppm) / U256::from(HOOK_FEE_PPM_DENOMINATOR)
}

/// `fee = floor(base × fee_ppm / (1_000_000 − fee_ppm))`（链上 gross-up 公式）。
///
/// PadHook 当前档位最高 3%；这里对越界值做 clamp，避免除零 panic。调用方
/// 应在装配配置时校验 `fee_ppm < 1_000_000`。
#[inline]
fn ppm_gross_up_fee(base: U256, fee_ppm: u32) -> U256 {
    if base.is_zero() || fee_ppm == 0 {
        return U256::ZERO;
    }
    let fee_ppm = fee_ppm.min(HOOK_FEE_PPM_DENOMINATOR as u32 - 1);
    base * U256::from(fee_ppm) / U256::from(HOOK_FEE_PPM_DENOMINATOR - u64::from(fee_ppm))
}

impl V4HookFee {
    /// 指定方向的费率组件切片（空 = 该方向不收费）。
    ///
    /// 注意：`QuoteSideProportional` 不使用 bps 组件，调用方应使用
    /// [`Self::quote_side_fee_ppm`] 或本模型的 exact-in/exact-out 辅助函数。
    #[inline]
    pub fn components(&self, zero_for_one: bool) -> &[u16] {
        match self {
            V4HookFee::None => &[],
            V4HookFee::AfterSwapProportional {
                zero_for_one_bps,
                one_for_zero_bps,
            } => {
                if zero_for_one {
                    zero_for_one_bps
                } else {
                    one_for_zero_bps
                }
            }
            V4HookFee::QuoteSideProportional { .. } => &[],
        }
    }

    /// 指定方向合计费率 bps（0 表示该方向不收费）。
    ///
    /// 对 `QuoteSideProportional` 返回 ppm 向上取整到 bps 的保守值，仅用于
    /// gas 判零/展示等非精确金额场景；精确计算请使用 `fee_ppm` 相关方法。
    #[inline]
    pub fn rate_bps(&self, zero_for_one: bool) -> u32 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => (*fee_ppm + 99) / 100,
            _ => self
                .components(zero_for_one)
                .iter()
                .map(|c| *c as u32)
                .sum(),
        }
    }

    #[inline]
    pub fn is_none(&self) -> bool {
        matches!(self, V4HookFee::None)
    }

    /// 是否需要在本地模拟中调整用户侧金额。
    #[inline]
    pub fn applies(&self, zero_for_one: bool) -> bool {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => *fee_ppm > 0,
            _ => !self.components(zero_for_one).is_empty(),
        }
    }

    /// 按组件逐个向下取整求和：Σ floor(gross × c_i / 10000)，与链上
    /// feeAmount / taxAmount 分开计提后的总扣费完全一致。
    ///
    /// 对 `QuoteSideProportional` 返回 `floor(gross × fee_ppm / 1e6)`；
    /// exact-out 的 gross-up 见 [`Self::apply_exact_out`]。
    #[inline]
    pub fn total_fee(&self, zero_for_one: bool, gross: U256) -> U256 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => ppm_fee(gross, *fee_ppm),
            _ => {
                let mut total = U256::ZERO;
                for c in self.components(zero_for_one) {
                    if *c != 0 && !gross.is_zero() {
                        total += gross * U256::from(*c) / U256::from(10_000u64);
                    }
                }
                total
            }
        }
    }

    /// exact-input：core 毛输出 → 用户净得。
    ///
    /// - `AfterSwapProportional`：在毛输出上扣除 bps 组件费用。
    /// - `QuoteSideProportional`：zeroForOne 的费已在 core 输入侧扣除，这里原样返回；
    ///   oneForZero 才在毛输出上扣除 quote 费用。
    #[inline]
    pub fn apply_exact_in(&self, zero_for_one: bool, gross_out: U256) -> U256 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => {
                if zero_for_one {
                    gross_out
                } else {
                    gross_out.saturating_sub(ppm_fee(gross_out, *fee_ppm))
                }
            }
            _ => gross_out.saturating_sub(self.total_fee(zero_for_one, gross_out)),
        }
    }

    /// exact-output：core 毛输入 → 用户实付。
    ///
    /// - `AfterSwapProportional`：在毛输入上追加 bps 组件费用。
    /// - `QuoteSideProportional`：zeroForOne 在毛输入上按链上 gross-up
    ///   `floor(gross_in × f / (1e6−f))` 加费；oneForZero 的费已在 core 输出侧
    ///   处理，这里原样返回。
    #[inline]
    pub fn apply_exact_out(&self, zero_for_one: bool, gross_in: U256) -> U256 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => {
                if zero_for_one {
                    gross_in + ppm_gross_up_fee(gross_in, *fee_ppm)
                } else {
                    gross_in
                }
            }
            _ => gross_in + self.total_fee(zero_for_one, gross_in),
        }
    }

    /// `QuoteSideProportional` 的 ppm 费率；其他模型返回 `None`。
    #[inline]
    pub fn quote_side_fee_ppm(&self) -> Option<u32> {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } => Some(*fee_ppm),
            _ => None,
        }
    }

    /// exact-in 时进入 core 的输入额。
    ///
    /// PadHook 的 beforeSwap delta 在 zeroForOne 时从指定输入中扣费，因此 core
    /// 看到的是 net input；本方法把该部分显式化。其他模型/方向不变。
    #[inline]
    pub fn core_input_for_exact_in(&self, zero_for_one: bool, amount_in: U256) -> U256 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } if zero_for_one => {
                amount_in.saturating_sub(ppm_fee(amount_in, *fee_ppm))
            }
            _ => amount_in,
        }
    }

    /// exact-out 时 core 必须产出的毛输出额。
    ///
    /// PadHook 在 oneForZero 时对用户净输出要求做 gross-up（fee 从 quote 输出侧
    /// 扣），因此 core 需多产出 `fee`；zeroForOne 的输出是 token 侧，不受此影响。
    #[inline]
    pub fn core_output_for_exact_out(&self, zero_for_one: bool, amount_out: U256) -> U256 {
        match self {
            V4HookFee::QuoteSideProportional { fee_ppm } if !zero_for_one => {
                amount_out + ppm_gross_up_fee(amount_out, *fee_ppm)
            }
            _ => amount_out,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn total_fee_floors_each_component_separately() {
        let fee = V4HookFee::AfterSwapProportional {
            zero_for_one_bps: vec![100, 250],
            one_for_zero_bps: vec![],
        };
        // 999000999000999×100/10000=9990009990009（floor），
        // 999000999000999×250/10000=24975024975024（floor）→ 和 = 34965034965033；
        // 合并 350bps 单次截断会得 34965034965034（差 1）。
        let gross = U256::from(999_000_999_000_999u128);
        assert_eq!(
            fee.total_fee(true, gross),
            U256::from(34_965_034_965_033u128)
        );
        assert_eq!(
            fee.apply_exact_in(true, gross),
            U256::from(964_035_964_035_966u128)
        );
        assert_eq!(
            fee.apply_exact_out(true, gross),
            U256::from(1_033_966_033_966_032u128)
        );
    }

    #[test]
    fn quote_side_fee_exact_in_uses_quote_side_only() {
        let fee = V4HookFee::QuoteSideProportional { fee_ppm: 20_000 };
        let gross = U256::from(1_000_000_000_000_000_000u128);
        let expected_fee = gross / U256::from(50u64); // 2%

        // exact-in zeroForOne：费从 quote 输入扣；输出侧原样返回。
        assert_eq!(
            fee.core_input_for_exact_in(true, gross),
            gross - expected_fee
        );
        assert_eq!(fee.apply_exact_in(true, gross), gross);

        // exact-in oneForZero：core 输入不变；费从 quote 毛输出扣。
        assert_eq!(fee.core_input_for_exact_in(false, gross), gross);
        assert_eq!(fee.apply_exact_in(false, gross), gross - expected_fee);
    }

    #[test]
    fn quote_side_fee_exact_out_uses_chain_gross_up() {
        let fee = V4HookFee::QuoteSideProportional { fee_ppm: 20_000 };
        let amount = U256::from(1_000_000_000_000_000_000u128);
        let gross_up = amount / U256::from(49u64); // floor(amount × 2% / 98%) = floor(amount / 49)

        // exact-out zeroForOne：quote 是输入，用户实付 = core 毛输入 + gross-up。
        assert_eq!(fee.apply_exact_out(true, amount), amount + gross_up);
        assert_eq!(fee.core_output_for_exact_out(true, amount), amount);

        // exact-out oneForZero：quote 是输出，core 需产出 净输出 + gross-up。
        assert_eq!(fee.apply_exact_out(false, amount), amount);
        assert_eq!(
            fee.core_output_for_exact_out(false, amount),
            amount + gross_up
        );
    }

    #[test]
    fn quote_side_fee_zero_and_rounding() {
        let zero = V4HookFee::QuoteSideProportional { fee_ppm: 0 };
        let amount = U256::from(999_999_999_999_999_999u128);
        assert_eq!(zero.apply_exact_in(false, amount), amount);
        assert_eq!(zero.apply_exact_out(true, amount), amount);
        assert_eq!(zero.core_input_for_exact_in(true, amount), amount);
        assert_eq!(zero.core_output_for_exact_out(false, amount), amount);

        // 2% 的 exact-out gross-up 用链上 floor(base × f/(1e6−f))，不是 204 bps。
        let fee = V4HookFee::QuoteSideProportional { fee_ppm: 20_000 };
        let small = U256::from(100u128);
        assert_eq!(fee.apply_exact_in(false, small), U256::from(98u128));
        assert_eq!(fee.apply_exact_out(true, small), U256::from(102u128));
        assert_eq!(
            fee.core_output_for_exact_out(false, small),
            U256::from(102u128)
        );

        // 非 100 ppm 整数倍也能精确表达（当前 PadHook 档位均为 100 ppm 倍数）。
        let odd = V4HookFee::QuoteSideProportional { fee_ppm: 3_000 };
        let ten_thousand = U256::from(10_000u128);
        assert_eq!(
            odd.apply_exact_in(false, ten_thousand),
            U256::from(9_970u128)
        );
        assert_eq!(
            odd.core_output_for_exact_out(false, ten_thousand),
            U256::from(10_030u128)
        );
    }
}
