pub use pony_acp as acp;
pub mod agent;

// 全局分配器**不在此声明**（B1795831358054）：库 crate 声明 `#[global_allocator]` 会把
// 分配器选择强加给所有链接方（含测试与嵌入宿主），也让 L1 库带上进程级全局决策。
// 现由各可执行入口自行声明：`crates/pony-tui/src/main.rs`、`crates/pony-cli/src/main.rs`、
// `src-tauri/src/main.rs`（长驻多线程进程用 mimalloc 的线程本地堆，理由见各入口注释）。

pub use pony_protocol::execution_policy;

pub use pony_protocol::{AutonomyMode, CollaborationMode};
