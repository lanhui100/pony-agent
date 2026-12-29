// compaction_commands: 手动上下文压缩控制面命令（桌面 /compact、TUI /compact 共用入口）。
// 由 control_plane/mod.rs 的 HostControlPlane 巨型 impl 拆分而来，行为与结构保持一致。
use super::{HostControlPlane, Arc};
use crate::agent::runtime::{
    compact_session_with_sessions_and_context, last_session_provider_identity,
    ManualCompactionOutcome,
};
use crate::agent::session::DEFAULT_SESSION_ID;

impl HostControlPlane {
    /// 手动压缩会话上下文。
    ///
    /// `session_id == None` 回落默认会话（与 `SessionStore` 既有默认一致）；
    /// 语义见 `AgentRuntime::compact_session`（C-1）。
    ///
    /// **锁纪律（审查 F2a）**：先用短读锁从 `sessions` 取最近一轮 `(provider, model)` 提示并释放，
    /// 再用短读锁在 `runtime` 解析 provider 与 Prefix-Fork 上下文（零嵌套持锁），
    /// 摘要网络调用期间既不持 `runtime` 锁也不持 `sessions` 锁。
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    pub fn compact_session(
        &self,
        session_id: Option<&str>,
        force: bool,
    ) -> Result<ManualCompactionOutcome, String> {
        let session_key = session_id.unwrap_or(DEFAULT_SESSION_ID);
        let sessions = Arc::clone(&self.sessions_rwlock);
        let provider_hint = last_session_provider_identity(&sessions, session_key);
        let (provider, prefix_ctx) = {
            let runtime = self.runtime.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] runtime rwlock poisoned");
                e.into_inner()
            });
            let provider = runtime.resolve_compaction_provider(provider_hint.as_ref());
            let harness_mode =
                crate::agent::minimal_mode::resolve_session_harness_mode(session_key);
            let prefix_ctx = runtime.compaction_prefix_context(&provider, harness_mode, None);
            (provider, prefix_ctx)
        };
        compact_session_with_sessions_and_context(
            &sessions,
            provider,
            session_key,
            force,
            &prefix_ctx,
        )
    }
}
