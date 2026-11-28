//! 成本域的**唯一对外的家**（B1795831358054 子批 1）。
//!
//! 拆分口径：
//! - 计价契约与纯计算在 L0 [`pony_protocol::cost`]（价格表、协议归一、精度口径）；
//! - 进程级预算缓存（宿主注入、核心只读）在 [`pony_storage::cost_budget`]。
//!
//! 本模块只做聚合再导出，不复制任何实现——调用方继续用 `agent::cost::*`，
//! 避免 20+ 处调用点因归属调整而漂移。

pub use pony_protocol::cost::*;
pub use pony_storage::cost_budget::{budget_usd, set_budget_usd};
