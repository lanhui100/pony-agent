//! `ponycli` 兼容壳宿主入口（契约矩阵 C9）：只保留全局分配器与退出码传导。
//!
//! 全部 CLI 逻辑在库模块 `pony_cli::entry` 中（与单二进制 `pony` 共用同一入口实现）。

/// 全局分配器：替代 glibc malloc（只在可执行入口声明，B1795831358054）。
///
/// 长驻多线程进程里 glibc 会为每个线程分配独立 malloc arena 且跨线程 free 的内存无法归还 OS；
/// mimalloc 用线程本地堆并按阈值主动 purge，会话空闲后能把内存还给系统。
#[cfg(not(test))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(pony_cli::entry::run("ponycli", &args));
}
