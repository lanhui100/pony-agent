//! C7 工作区作用域：`workspace_scope_matches` 与 protocol 真源 `normalize_session_workspace_id` 的对拍。
//!
//! 为什么必须对拍：`resume_list::normalize_scope_id` 是**纯函数镜像**（不打印告警、不读全局），
//! 归一化真源在 `pony_protocol::workspace_types::normalize_session_workspace_id`。两处口径一旦分叉
//! （典型：`None` 与 `"default"` 被当成不同工作区，或一侧偷偷 trim），`/resume` 会在本区视图下
//! **静默藏掉**老会话——用户看不到也打不开。这条测试是机械守卫，不是重复实现。

use super::*;

use pony_agent_core::agent::workspace::{
    DEFAULT_WORKSPACE_ID, WorkspaceRecord, normalize_session_workspace_id,
};

/// 注册表夹具：默认工作区 + 一个自定义工作区。
fn workspace_records() -> Vec<WorkspaceRecord> {
    vec![
        WorkspaceRecord {
            id: DEFAULT_WORKSPACE_ID.to_string(),
            name: "默认".to_string(),
            root_path: "/tmp/pony-default".to_string(),
        },
        WorkspaceRecord {
            id: "ws-alpha".to_string(),
            name: "阿尔法".to_string(),
            root_path: "/tmp/pony-alpha".to_string(),
        },
    ]
}

#[test]
fn scope_matches_protocol_normalization_verbatim() {
    let records = workspace_records();
    let registered: Vec<&str> = records.iter().map(|record| record.id.as_str()).collect();

    // 会话侧 id 全集：None / default / 已注册 / 未注册死 id / 空白 / 空串 / 带尾空格（不得 trim）。
    let candidates: [Option<&str>; 7] = [
        None,
        Some(DEFAULT_WORKSPACE_ID),
        Some("ws-alpha"),
        Some("ws-dead-long-gone"),
        Some("   "),
        Some(""),
        Some("ws-alpha "),
    ];

    for session_ws in candidates {
        // 当前区固定 default：镜像判定必须与 protocol 归一结果逐字一致。
        let expected = normalize_session_workspace_id(
            &records,
            session_ws.unwrap_or(DEFAULT_WORKSPACE_ID),
        ) == DEFAULT_WORKSPACE_ID;
        let actual = resume_list::workspace_scope_matches(
            session_ws,
            Some(DEFAULT_WORKSPACE_ID),
            &registered,
            false,
        );

        assert_eq!(
            actual, expected,
            "C7 对拍：session={session_ws:?} 与 protocol 归一化结果不一致（镜像分叉）"
        );
    }
}

#[test]
fn show_all_short_circuits_scope() {
    // `w` 切到全部区后，任何归属都必须可见（否则「全部区」是假承诺）。
    for session_ws in [None, Some(DEFAULT_WORKSPACE_ID), Some("ws-other")] {
        assert!(
            resume_list::workspace_scope_matches(
                session_ws,
                Some(DEFAULT_WORKSPACE_ID),
                &["ws-alpha"],
                true,
            ),
            "C7: show_all=true 时必须恒真，session={session_ws:?}"
        );
    }
}
