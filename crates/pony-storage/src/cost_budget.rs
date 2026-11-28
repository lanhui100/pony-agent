//! 会话成本预算的**进程级配置缓存**（B1795831358054 子批 1）。
//!
//! 归属理由：`pony-protocol` 是 L0 纯契约/纯计算层，不该持有进程级可变状态。预算只用于
//! 「软告警」（不参与拦截/限流），由宿主（Tauri 设置读写、TUI/CLI 启动装配）注入、核心只读
//! ——这是**配置缓存**，与 `pony-storage` 的 `usage_governance` 同层。
//!
//! 语义逐条对齐迁移前实现：`None` / `<= 0` / 非有限值一律视为「未设置」，用 `0` 位模式表达。

use std::sync::atomic::{AtomicU64, Ordering};

/// `0` 位模式 = 未设置（与 `budget <= 0` 视为未设置的语义一致）。
static BUDGET_USD_BITS: AtomicU64 = AtomicU64::new(0);

/// 设置会话成本预算（`None` / `<= 0` / 非有限 ⇒ 视为未设置）。
pub fn set_budget_usd(budget: Option<f64>) {
    let bits = match budget {
        Some(value) if value.is_finite() && value > 0.0 => value.to_bits(),
        _ => 0,
    };
    BUDGET_USD_BITS.store(bits, Ordering::SeqCst);
}

/// 读取当前生效的会话成本预算；未设置返回 `None`。
pub fn budget_usd() -> Option<f64> {
    let bits = BUDGET_USD_BITS.load(Ordering::SeqCst);
    if bits == 0 {
        None
    } else {
        Some(f64::from_bits(bits))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非正数 / 非有限值都不得写成「已设置」。
    #[test]
    fn invalid_values_clear_the_budget() {
        set_budget_usd(Some(12.5));
        assert_eq!(budget_usd(), Some(12.5));

        for invalid in [None, Some(0.0), Some(-1.0), Some(f64::NAN), Some(f64::INFINITY)] {
            set_budget_usd(invalid);
            assert_eq!(budget_usd(), None, "非法预算必须视为未设置：{invalid:?}");
        }
    }
}
