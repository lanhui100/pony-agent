//! 进程内 Rust 闭包 Hook 执行器（零序列化开销）。

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use pony_protocol::unified_hooks::{
    HookDecision, HookError, HookEvent, HookExecutor, HookFuture, HookPoint, HookTransport,
};

type AsyncHookFn =
    Arc<dyn Fn(&HookEvent) -> HookFuture<'static, Result<HookDecision, HookError>> + Send + Sync>;

/// 进程内同步/异步闭包封装的 `HookExecutor`。
pub struct InProcessHookExecutor {
    id: String,
    points: Vec<HookPoint>,
    transport: HookTransport,
    handler: AsyncHookFn,
}

impl fmt::Debug for InProcessHookExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InProcessHookExecutor")
            .field("id", &self.id)
            .field("points", &self.points)
            .finish_non_exhaustive()
    }
}

impl InProcessHookExecutor {
    /// 从同步闭包构造进程内 Hook 执行器。
    pub fn from_sync<F>(id: impl Into<String>, points: Vec<HookPoint>, f: F) -> Self
    where
        F: Fn(&HookEvent) -> Result<HookDecision, HookError> + Send + Sync + 'static,
    {
        let shared = Arc::new(f);
        let handler: AsyncHookFn = Arc::new(move |event| {
            let result = shared(event);
            Box::pin(async move { result })
        });
        Self {
            id: id.into(),
            points,
            transport: HookTransport::InProcess,
            handler,
        }
    }

    /// 从异步闭包构造进程内 Hook 执行器。
    pub fn from_async<F, Fut>(id: impl Into<String>, points: Vec<HookPoint>, f: F) -> Self
    where
        F: Fn(HookEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<HookDecision, HookError>> + Send + 'static,
    {
        let shared = Arc::new(f);
        let handler: AsyncHookFn = Arc::new(move |event| {
            let fut = shared(event.clone());
            Box::pin(fut)
        });
        Self {
            id: id.into(),
            points,
            transport: HookTransport::InProcess,
            handler,
        }
    }
}

impl HookExecutor for InProcessHookExecutor {
    fn id(&self) -> &str {
        &self.id
    }

    fn transport(&self) -> &HookTransport {
        &self.transport
    }

    fn supported_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>> {
        let fut = (self.handler)(event);
        Box::pin(fut)
    }
}
