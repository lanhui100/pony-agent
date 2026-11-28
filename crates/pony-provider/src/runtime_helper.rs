//! 共享 tokio 运行时的**运行时基础设施**（B1795831358054 子批 1）。
//!
//! 归属理由：本模块提供「无 reactor 线程上跑 future」的能力，属于运行时设施而非协议契约；
//! 迁移前它寄居在 L0 `pony-protocol`，迫使协议层依赖 `tokio(rt-multi-thread)`。
//! 现下沉到 `pony-provider`（`pony-tools` / `pony-agent-core` 均已依赖它，依赖方向单向）。

use std::sync::OnceLock;
use tokio::runtime::{Handle, Runtime};

/// 进程级共享运行时。
///
/// `Runtime::new()` 失败等同于进程无法继续（没有降级路径可走），故保留 `expect` 并写明理由。
#[expect(
    clippy::expect_used,
    reason = "自建 tokio 运行时失败即进程不可用，无降级路径"
)]
fn shared_runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime::new().expect("failed to create tokio runtime"))
}

/// 在已有 reactor 里复用其 handle，否则落到进程级共享运行时上阻塞执行。
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    if let Ok(handle) = Handle::try_current() {
        return handle.block_on(f);
    }
    shared_runtime().block_on(f)
}

/// 在当前线程上激活 tokio 运行时上下文；Drop 即退出上下文。使用进程级共享运行时。
///
/// 不实现 `Debug`：`tokio::runtime::EnterGuard` 本身没有 `Debug`，字段只是生命周期锚点，
/// 没有可打印语义（`missing_debug_implementations` 在此为刻意豁免，理由随 `#[expect]`）。
#[expect(
    missing_debug_implementations,
    reason = "EnterGuard 无 Debug；字段仅是生命周期锚点，无可打印语义"
)]
pub struct TestRuntimeGuard {
    _guard: tokio::runtime::EnterGuard<'static>,
    _rt: &'static Runtime,
}

impl Default for TestRuntimeGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl TestRuntimeGuard {
    pub fn new() -> Self {
        let rt = shared_runtime();
        Self {
            _guard: rt.enter(),
            _rt: rt,
        }
    }

    /// 创建 guard 并泄漏它，让运行时上下文在整个进程生命周期内保持激活。
    pub fn leak() {
        std::mem::forget(Self::new());
    }
}
