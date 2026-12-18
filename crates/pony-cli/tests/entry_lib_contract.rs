//! L2-T 库面契约（C3）：`pony_cli::entry::run(program_name, args) -> i32`。
//!
//! 契约真值源：`.dev-team/contract-matrix-single-binary-pony.md` §1 C3。
//! 本文件**只**测库函数面（不 spawn 任何二进制；`CARGO_BIN_EXE_pony` 仅注入给 `pony-tui` 包测试），
//! 进程级行为（C5–C7/C9）见 `crates/pony-tui/tests/single_binary_entry.rs`。
//!
//! 判据：注入参数（不含 argv[0]）走完解析错误早退路径后**以返回值**给出退出码 2，
//! 不得终止进程（若实现里仍残留 `process::exit`，本测试进程会以 2 退出并被 cargo 判红），
//! 也不得直读 `std::env::args()`（否则会解析到测试进程自己的 argv 而拿不到 2）。

#[test]
fn c3_entry_run_returns_usage_exit_code_for_unknown_argument() {
    // Arrange：C3 冻结签名（编译期断言）+ 注入参数（args 不含 argv[0]）
    let entry: fn(&str, &[String]) -> i32 = pony_cli::entry::run;
    let args = vec!["--bogus".to_string()];

    // Act
    let code = entry("pony", &args);

    // Assert：CLI Usage 退出码 = 2（C7 同口径），且以返回值交付而非 process::exit
    assert_eq!(code, 2, "未知参数路径必须返回 Usage 退出码 2，实际 {code}");
}
