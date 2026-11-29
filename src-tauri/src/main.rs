#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// 全局分配器：替代 glibc malloc。
///
/// 长驻多线程进程（TUI 会话实测 27–45 线程）在 glibc 下会为每个线程分配独立的 malloc arena，
/// arena 以 mmap 大块增长，跨线程 free 的内存无法归还 OS；实测单进程膨胀到 8.5GB
/// （628 个匿名 VMA、大量整段 128MB），4 个会话耗尽 30GB 内存 + 32GB swap。
/// mimalloc 用线程本地堆并按阈值主动 purge，会话空闲后能把内存还给系统。
///
/// 归属：**只在可执行入口声明**（B1795831358054）。库 crate 声明会把分配器选择强加给
/// 所有链接方（含测试与嵌入宿主），所以它从 `pony-agent-core` 下移到这里。
#[cfg(not(test))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // 安装全局 Panic Hook 捕获致命崩溃并上报至 PonySentry (PonySentry A1)
    pony_agent_core::agent::ponysentry::install_panic_hook();

    // 确保主线程处于活动的 Tokio 1.x Reactor 运行时上下文中，
    // 避免 WebView2 处理网络请求/IPC 时发生 "there is no reactor running" panic。
    let _rt = tokio::runtime::Runtime::new().expect("failed to start tokio runtime");
    let _guard = _rt.enter();
    pony_agent_lib::run();
}
