//! `pony-cli` 库入口（契约矩阵 C3）：`pony` 与兼容壳 `ponycli` 共用的唯一 CLI 执行入口。
//!
//! 纯契约空桩：由 Protocol Agent 冻结签名，实现由 Executor 完成。

/// 执行 CLI 入口并返回进程退出码。
///
/// `program_name` 为用户可见的程序名（`"pony"` / `"ponycli"`）；`args` 为不含 argv[0] 的参数。
/// 本函数不直接终止进程：退出码由宿主 bin 负责退出。
pub fn run(program_name: &str, args: &[String]) -> i32 {
    let _ = (program_name, args);
    unimplemented!("pony_cli::entry::run 契约空桩：由 Executor 实现")
}
