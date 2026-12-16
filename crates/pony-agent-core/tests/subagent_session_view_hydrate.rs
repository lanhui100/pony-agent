//! 红相验收 · C1「子会话按需装载」。
//!
//! 契约：`.dev-team/contract-matrix-subagent-session-view.md` §C1
//! —— `HostControlPlane::load_session_runtime_view` 在 `session_id` 非空时必须
//! 先 `hydrate_session(id)` 再读快照，否则稀疏会话存储返回缺省（空）快照，
//! 表现为「点进子会话看不到历史」。
//!
//! 红相判据：实现前本用例必须**失败**（history / message_state 皆为空）。

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use pony_agent_core::agent::control_plane::{HostControlPlane, SessionRuntimeViewQuery};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::{
    HistoryCursor, SeparateTraceTableMode, SessionBackend, SessionState, SessionStore,
    TraceMigrationState, TurnHistoryMessage,
};
use pony_agent_core::agent::sqlite_session::SqliteSessionBackend;

/// 隔离夹具：库落在 `std::env::temp_dir()` 唯一目录，Drop 清理，绝不触碰用户数据目录。
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "pony-subsession-view-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock before unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create fixture root");
        Self { root }
    }

    fn db(&self) -> PathBuf {
        self.root.join("sessions.db")
    }

    fn backend(&self) -> SqliteSessionBackend {
        SqliteSessionBackend::new_with_trace_mode(self.db(), SeparateTraceTableMode::DualWrite)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn user_msg(content: &str, turn_id: &str) -> TurnHistoryMessage {
    TurnHistoryMessage {
        role: "user".to_string(),
        content: content.to_string(),
        turn_id: Some(turn_id.to_string()),
        ..Default::default()
    }
}

fn subagent_session(id: &str, at: u64) -> SessionState {
    SessionState {
        display_history: Vec::new(),
        replace_generation: 0,
        conversation_id: id.to_string(),
        title: "子智能体会话".to_string(),
        ai_title: None,
        last_compacted_trace_turn_id: None,
        summary: "子智能体完成了一次分析".to_string(),
        history: vec![
            user_msg("分析这个测试失败的原因", "t1"),
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "原因是断言口径不一致".to_string(),
                turn_id: Some("t1".to_string()),
                ..Default::default()
            },
        ],
        provider_native_transcript: Vec::new(),
        turn_trace_history: Vec::new(),
        trace_migration_state: TraceMigrationState::default(),
        turn_trace_refs: None,
        long_term_memory_entries: Vec::new(),
        memory_write_evidence: Vec::new(),
        memory_write_hook_trace_records: Vec::new(),
        history_state_evidence: Vec::new(),
        turn_count: 1,
        last_referenced_file: None,
        updated_at_ms: at,
        history_nodes: Vec::new(),
        history_branches: Vec::new(),
        history_cursor: HistoryCursor::default(),
        event_watermark: 0,
        last_commit_watermark: 0,
        workspace_id: None,
        title_override: None,
        archived: false,
    }
}

/// C1：稀疏存储下，未装载的子会话经 `load_session_runtime_view` 必须能看到历史。
#[test]
fn load_session_runtime_view_hydrates_sparse_subagent_session() {
    const SUBAGENT_ID: &str = "subagent-c1-fixture";

    let fx = Fixture::new("hydrate");
    let backend = fx.backend();
    assert!(
        backend.upsert_session(SUBAGENT_ID, &subagent_session(SUBAGENT_ID, 1_000)),
        "播种子会话必须成功"
    );

    // 稀疏装载：此时 SUBAGENT_ID 的内容**不在内存**（只有元数据索引）。
    let sparse = SessionStore::open_lazy_with_backend(Box::new(fx.backend()));
    assert!(
        sparse.is_sparse(),
        "前置失败：open_lazy_with_backend 必须进入稀疏模式"
    );
    assert!(
        sparse.get_session(SUBAGENT_ID).is_none(),
        "前置失败：稀疏模式下未装载会话的 get_session 必须为 None"
    );

    let shared = Arc::new(RwLock::new(sparse));
    let runtime = AgentRuntimeBuilder::new()
        .shared_session_store(Arc::clone(&shared))
        .build();
    let control_plane = HostControlPlane::with_runtime(runtime);

    let view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        turn_id: None,
        session_id: Some(SUBAGENT_ID.to_string()),
        node_id: None,
        run_id: None,
    });

    let history_len = view.session.history.len();
    let message_len = view.message_state.messages.len();
    assert!(
        history_len > 0 || message_len > 0,
        "C1 失败：load_session_runtime_view 必须先 hydrate_session 再读快照；\
         实际 history={history_len} message_state={message_len}（空 ⇒ 桌面端点开子会话看不到历史）"
    );
    assert!(
        view.message_state
            .messages
            .iter()
            .any(|entry| entry.content.contains("原因是断言口径不一致")),
        "C1 失败：装载后必须能看到子会话的 assistant 正文；实际消息={:?}",
        view.message_state
            .messages
            .iter()
            .map(|entry| entry.content.clone())
            .collect::<Vec<_>>()
    );
}

/// C1 回归保护：`session_id` 为空时行为不变（不得因新增 hydrate 而 panic）。
#[test]
fn load_session_runtime_view_without_session_id_does_not_panic() {
    let fx = Fixture::new("no-session");
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::open_lazy_with_backend(Box::new(fx.backend())))
        .build();
    let control_plane = HostControlPlane::with_runtime(runtime);

    let view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        turn_id: None,
        session_id: None,
        node_id: None,
        run_id: None,
    });
    // 只断言「不 panic 且返回结构可读」，不锁定具体空态内容。
    assert!(
        view.session.conversation_id.is_empty() || !view.session.conversation_id.is_empty(),
        "空 session_id 查询必须正常返回"
    );
}
