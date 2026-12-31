//! 2027-01-01 协作模式/审批 follow-up 验收测试（K2/K3/K4/K5）。
//! 契约：`.tmp/dev-team/contract-collab-followups.md`（含 C4 R1 + **R2-1 审查修订**：
//! 单飞延迟续轮队列 + 「`sync_collaboration_mode` 不内联 drain」+ 在飞守卫入口去重入队）。
//!
//! 覆盖：
//! - C1（K2）：审批弹窗态 Shift+Tab 轮转协作模式（纯判定矩阵 + 模态分支路由护栏）
//! - C2（K3）：审批弹窗选项全中文（两条渲染路径：内联 `permission_panel` / `render/panels`）
//! - C4（K4-TUI / R1+R2）：
//!   - `sync_collaboration_mode_to_control_plane` 返回结构逐字段断言（`settled_ask_runs` /
//!     `settled_approvals`）+ 收审批覆盖层（m1：只允许退出一次覆盖层）+ 清句柄/状态；
//!   - 真实 `event_loop::sync_collaboration_mode` 行为断言：status_notice 计数口径 + 系统消息；
//!   - R2-1：sync **不**内联 drain —— 空闲 sync 后 `rx` 必须仍空、意图留在 `deferred_resume_turns`，
//!     显式 `drain_deferred_resume_turns` 才弹一条（≥3 条时 FIFO 不翻转）；
//!   - 单飞队列：入队/去重/保序、`drain_deferred_resume_turns` 空闲弹一条、忙时
//!     （`is_streaming` / `turn_loop_in_flight`）不弹且队列保留；
//!   - 在飞守卫：忙态调 `handle_approval_resume_turn` / `handle_ask_resume_turn` 必须
//!     返回 `KeyFlow::ContinueLoop`、不 spawn、不改状态、按 `(kind, run_id)` 去重入队；
//!   - 缺 `runId` 时 fail-closed（不入队、不投递事件、上屏中文提示）。
//! - C5（K5）：移除 `/ask`（命令表 / 未知命令拦截 / 状态栏徽标 / 通知文案 / 快捷键清单）
//!
//! 红相纪律：本文件在实施前必须**可编译**且断言真实失败；不 `#[ignore]`、不固定 sleep。

use super::*;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Once};

use pony_agent_core::agent::ask_persistence::{
    AskLifecycleState, AskPersistenceStore, PersistedAsk, open_in_memory_ask_store,
};
use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
use pony_agent_core::agent::dispatcher::{DispatchContext, GovernedDispatcher};
use pony_agent_core::agent::governed_executor::LegacyCompatiblePolicyEvaluator;
use pony_agent_core::agent::graph::GraphRunStore;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::tool_runtime::{
    FakeClock, InvocationOrigin, PendingControlRequestKind, PendingControlRequestState,
    RuntimeClock, ToolDispatchRequest,
};
use pony_agent_core::agent::tools::ToolRegistrySnapshot;

use crate::tui::event_loop::{
    KeyFlow, RedrawUrgency, drain_deferred_resume_turns, handle_approval_resume_turn,
    handle_ask_resume_turn, sync_collaboration_mode, EventLoopCtx,
};

// ─────────────────────────────────────────────────────────────────────────────
// 公共夹具
// ─────────────────────────────────────────────────────────────────────────────

/// 隔离进程级数据目录（`sync_collaboration_mode` 会 `persist_tui_preferences` 落盘）。
/// `Once` 保证只做一次，且早于任何偏好/control plane 构造。
fn isolate_process_data_dir() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let sandbox = std::env::temp_dir().join(format!(
            "pony-agent-tui-collab-followups-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&sandbox).expect("create isolated data dir");
        std::env::set_var("XDG_DATA_HOME", &sandbox);
        std::env::set_var("HOME", &sandbox);
        std::env::set_var("LOCALAPPDATA", &sandbox);
    });
}

fn approval_request_fixture(session_id: &str, request_id: &str) -> PermissionRequest {
    PermissionRequest {
        request_id: request_id.to_string(),
        session_id: session_id.to_string(),
        tool_name: "Read".to_string(),
        description: "读取工作区外文件 /tmp/outside/probe.txt".to_string(),
        command_or_path: Some("/tmp/outside/probe.txt".to_string()),
        approval_path: Some("/tmp/outside/probe.txt".to_string()),
        descriptor_id: Some("builtin:workspace_read_file".to_string()),
        timestamp_ms: 1_000,
    }
}

fn registry_and_clock() -> (Arc<ToolRegistrySnapshot>, Arc<dyn RuntimeClock>) {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin tool registry must construct"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(FakeClock::new(1_000));
    (registry, clock)
}

fn approval_dispatcher() -> Arc<GovernedDispatcher> {
    let (registry, clock) = registry_and_clock();
    Arc::new(GovernedDispatcher::new(registry, clock))
}

fn control_plane_with_dispatcher(dispatcher: Arc<GovernedDispatcher>) -> HostControlPlane {
    isolate_process_data_dir();
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(GraphRunStore::new())
        .ask_dispatcher(dispatcher)
        .build()
}

/// dispatcher + 内存 Ask store + 真实 HostControlPlane（C4 单飞队列需同时结算 Ask 与审批）。
fn control_plane_with_ask_and_approval(
    dispatcher: Arc<GovernedDispatcher>,
    ask_store: Arc<dyn AskPersistenceStore>,
) -> HostControlPlane {
    isolate_process_data_dir();
    dispatcher.set_ask_store(Arc::clone(&ask_store));
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(GraphRunStore::new())
        .ask_store(ask_store)
        .ask_dispatcher(dispatcher)
        .build()
}

/// 在 dispatcher 进程内 CAS store 里植入一条真实的 Pending `Approval` 控制请求
/// （走既有的 `hydrate_persisted_ask` 公共面，不绕过 CAS 字段）。
fn hydrate_pending_approval(
    dispatcher: &GovernedDispatcher,
    session_id: &str,
    request_id: &str,
    call_id: &str,
    run_id: Option<&str>,
    version: u64,
    nonce: &str,
) -> PendingUiRequest {
    let record = PersistedAsk {
        request_id: request_id.to_string(),
        version,
        nonce: nonce.to_string(),
        session_id: session_id.to_string(),
        run_id: run_id.map(str::to_string),
        turn_id: format!("turn-{call_id}"),
        call_id: call_id.to_string(),
        kind: PendingControlRequestKind::Approval,
        prompt: "允许读取工作区外文件？".to_string(),
        options: vec![
            "允许一次".to_string(),
            "本会话允许".to_string(),
            "拒绝执行".to_string(),
        ],
        multi_select: false,
        intent: None,
        state: AskLifecycleState::Pending,
        created_at_ms: 1_000,
        answered_at_ms: None,
    };
    let pending = dispatcher.hydrate_persisted_ask(&record, PendingControlRequestState::Pending);
    PendingUiRequest {
        request_id: pending.request_id,
        version: pending.version,
        run_id: pending.run_id,
        expires_at_ms: None,
        is_approval: true,
    }
}

/// 派发一条真实的 `ask_user` 工具调用，使其在持久 Ask store 落成 Pending Ask。
fn dispatch_pending_ask(
    dispatcher: &GovernedDispatcher,
    session_id: &str,
    call_id: &str,
    run_id: &str,
) {
    let outcome = dispatcher.dispatch_governed(
        ToolDispatchRequest {
            origin: InvocationOrigin::Model,
            descriptor_id: "builtin:ask_user".to_string(),
            call_id: call_id.to_string(),
            arguments: serde_json::json!({
                "question": "是否继续部署到生产环境？",
                "options": ["继续", "暂缓"],
                "description": "collab followups single-flight test",
            }),
        },
        &DispatchContext {
            session_id: Some(session_id.to_string()),
            run_id: Some(run_id.to_string()),
            turn_id: Some(format!("turn-{call_id}")),
            host_control_available: true,
            ..Default::default()
        },
    );
    assert!(
        outcome.control_outcome.is_some(),
        "前置：ask_user 必须产生控制结果（Pending Ask）"
    );
}

fn render_to_compact(width: u16, height: u16, draw: impl FnOnce(&mut Frame<'_>)) -> String {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("TestBackend 终端必须可创建");
    terminal.draw(draw).expect("draw 不得失败");
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..height {
        for x in 0..width {
            let sym = buf[(x, y)].symbol();
            if !sym.is_empty() {
                screen.push_str(sym);
            }
        }
        screen.push('\n');
    }
    screen.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 无 TTY 下构造真实 `EventLoopCtx` 的测试夹具：
/// - 终端用 `Viewport::Fixed`（不查询真实 tty 尺寸、不进 raw mode、不写任何字节）；
/// - `rx` 挂在 ctx 上，断言直接读 `ctx.rx.try_recv()` 捕获 `UiEvent`。
fn with_event_loop_ctx(
    state: TuiState,
    control_plane: Arc<HostControlPlane>,
    body: impl FnOnce(&mut EventLoopCtx<'_>),
) {
    let backend =
        ratatui::backend::CrosstermBackend::new(std::io::BufWriter::new(std::io::stdout()));
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("Fixed 视口终端不查询真实 tty 尺寸，必须可在无 TTY 环境构造");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut ctx = EventLoopCtx {
        terminal: &mut terminal,
        state,
        control_plane,
        rx,
        tx,
        current_turn_ids: Arc::new(Mutex::new(HashMap::new())),
        inflight_turns: Arc::new(Mutex::new(Vec::new())),
        goal_round_cancel: GoalRoundCancelToken::new(),
        goal_round_loop_lease: crate::tui::new_goal_round_loop_lease_registry(),
        turn_loop_in_flight: Arc::new(Mutex::new(HashSet::new())),
        dirty: false,
        redraw_urgency: RedrawUrgency::None,
        queue_dispatch_deadline: None,
        queue_dispatch_payload: None,
        rewind_esc_arm: crate::tui::rewind::RewindEscArm::default(),
        ctrl_c_exit_arm: CtrlCExitArm::default(),
        stop_sequence: pony_agent_core::agent::stop_sequence::StopSequenceState::new(
            crate::tui::STOP_SEQUENCE_MS,
        ),
        stop_sequence_generation: 0,
        stop_sequence_turn_id: None,
    };
    body(&mut ctx);
}

fn status_notice_text(ctx: &EventLoopCtx<'_>) -> Option<String> {
    ctx.state
        .status_notice
        .as_ref()
        .map(|(text, _)| text.clone())
}

// ─────────────────────────────────────────────────────────────────────────────
// C1（K2）：审批弹窗态 Shift+Tab 轮转协作模式
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn permission_mode_shortcut_accepts_tab_with_shift_reported_by_kitty_protocol() {
    // 契约 C1-1：kitty 键盘协议下 Shift+Tab 上报为 `Tab + SHIFT`，必须命中。
    assert!(
        is_permission_mode_shortcut(KeyCode::Tab, KeyModifiers::SHIFT),
        "C1：`Tab+SHIFT` 必须被识别为轮转协作模式快捷键"
    );
    // 既有口径逐字保留：BackTab（不判修饰键）与 Ctrl+P。
    assert!(is_permission_mode_shortcut(KeyCode::BackTab, KeyModifiers::NONE));
    assert!(is_permission_mode_shortcut(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert!(is_permission_mode_shortcut(
        KeyCode::Char('p'),
        KeyModifiers::CONTROL
    ));
    // 裸 Tab（模式内选项轮转）不得误命中。
    assert!(
        !is_permission_mode_shortcut(KeyCode::Tab, KeyModifiers::NONE),
        "C1：裸 Tab 必须留给模式内选项轮转，不得命中协作模式快捷键"
    );
    assert!(!is_permission_mode_shortcut(
        KeyCode::Tab,
        KeyModifiers::CONTROL
    ));
    assert!(!is_permission_mode_shortcut(KeyCode::Tab, KeyModifiers::ALT));
}

#[test]
fn global_permission_shortcut_matrix_covers_permission_approval_shift_tab() {
    use InteractionMode::{AskUserQuestion, Normal, PermissionApproval, SelectingModel};

    // 契约 C1-2：审批弹窗态下 BackTab 与 Tab+SHIFT 都由全局分支轮转协作模式。
    assert!(
        should_handle_global_permission_shortcut(
            &PermissionApproval,
            KeyCode::BackTab,
            KeyModifiers::NONE,
            false
        ),
        "C1：PermissionApproval 模态下 BackTab 必须走全局模式轮转"
    );
    assert!(
        should_handle_global_permission_shortcut(
            &PermissionApproval,
            KeyCode::Tab,
            KeyModifiers::SHIFT,
            false
        ),
        "C1：PermissionApproval 模态下 Tab+SHIFT 必须走全局模式轮转"
    );

    // 任务抽屉打开时：Shift+Tab 让位给抽屉切页签（既有语义，不得被打破）。
    assert!(
        !should_handle_global_permission_shortcut(
            &PermissionApproval,
            KeyCode::BackTab,
            KeyModifiers::NONE,
            true
        ),
        "C1：任务抽屉打开时 BackTab 必须让位给抽屉"
    );
    assert!(
        !should_handle_global_permission_shortcut(
            &PermissionApproval,
            KeyCode::Tab,
            KeyModifiers::SHIFT,
            true
        ),
        "C1：任务抽屉打开时 Tab+SHIFT 必须让位给抽屉"
    );

    // SelectingModel 模态保持既有语义：Shift+Tab / BackTab 不轮转协作模式。
    assert!(
        !should_handle_global_permission_shortcut(
            &SelectingModel,
            KeyCode::BackTab,
            KeyModifiers::NONE,
            false
        ),
        "C1：SelectingModel 模态下 BackTab 仍不得轮转协作模式"
    );
    assert!(
        !should_handle_global_permission_shortcut(
            &SelectingModel,
            KeyCode::Tab,
            KeyModifiers::SHIFT,
            false
        ),
        "C1：SelectingModel 模态下 Tab+SHIFT 仍不得轮转协作模式"
    );

    // 既有模态矩阵不回归。
    assert!(should_handle_global_permission_shortcut(
        &Normal,
        KeyCode::BackTab,
        KeyModifiers::NONE,
        false
    ));
    assert!(should_handle_global_permission_shortcut(
        &AskUserQuestion,
        KeyCode::BackTab,
        KeyModifiers::NONE,
        false
    ));

    // 裸 Tab 不归全局分支（必须落到模态分支的 next_choice）。
    assert!(
        !should_handle_global_permission_shortcut(
            &PermissionApproval,
            KeyCode::Tab,
            KeyModifiers::NONE,
            false
        ),
        "C1：PermissionApproval 模态下裸 Tab 必须留给模态分支 next_choice，不得被全局分支吞掉"
    );
    assert!(!should_handle_global_permission_shortcut(
        &Normal,
        KeyCode::Tab,
        KeyModifiers::NONE,
        false
    ));

    // Ctrl+P 分支不变（仅排除 SelectingModel）。
    assert!(should_handle_global_permission_shortcut(
        &PermissionApproval,
        KeyCode::Char('p'),
        KeyModifiers::CONTROL,
        false
    ));
    assert!(!should_handle_global_permission_shortcut(
        &SelectingModel,
        KeyCode::Char('p'),
        KeyModifiers::CONTROL,
        false
    ));
}

#[test]
fn permission_approval_modal_branch_leaves_shift_tab_to_global_rotation() {
    // 契约 C1-3：模态分支的选项轮转只处理裸 Tab / Down / Up；
    // BackTab 与 Tab+SHIFT 由全局模式轮转分支消费（模态分支不得再 prev_choice）。
    //
    // 结构性护栏（行为路径靠事件循环/harness 覆盖）：`handle_modal_key` 是
    // `event_loop::keys_modal` 的 `pub(super)` 私有条目（仅 `event_loop` 子树可见），
    // 测试模块无法直接驱动真实按键；真实按键路径须经 `tui_event_loop` 主循环（阻塞、永不返回），
    // 仓内无按键 harness。故此处只做最小结构断言，行为面由上方纯判定矩阵
    // （`is_permission_mode_shortcut` / `should_handle_global_permission_shortcut`）承担。
    let src = include_str!("../event_loop/keys_modal.rs");
    let start = src
        .find("if ctx.state.mode == InteractionMode::PermissionApproval")
        .expect("PermissionApproval 模态分支必须存在");
    let tail = &src[start..];
    let end = tail
        .find("if ctx.state.mode == InteractionMode::AskUserQuestion")
        .map(|i| start + i)
        .unwrap_or(src.len());
    let block = &src[start..end];

    assert!(
        block.contains("next_choice()"),
        "C1：审批模态分支必须保留 Tab/Down → next_choice()"
    );
    assert!(
        block.contains("prev_choice()"),
        "C1：审批模态分支必须保留 Up → prev_choice()"
    );
    assert!(
        block.contains("SHIFT"),
        "C1：审批模态的 Tab 轮转必须排除 SHIFT（否则 Tab+SHIFT 会被模态分支吞掉）"
    );

    let prev_idx = block
        .find("prev_choice()")
        .expect("审批模态分支必须存在 prev_choice()");
    let prev_window: String = block[..prev_idx]
        .chars()
        .rev()
        .take(200)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    assert!(
        !prev_window.contains("BackTab"),
        "C1：BackTab 必须交由全局模式轮转分支消费，模态分支不得再处理 BackTab 轮转选项；窗口 = {prev_window:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C2（K3）：审批弹窗选项全中文
// ─────────────────────────────────────────────────────────────────────────────

fn permission_popup_state(session_id: &str, request_id: &str) -> TuiState {
    let mut state = TuiState::default();
    state.start_permission_approval(approval_request_fixture(session_id, request_id));
    state
}

#[test]
fn inline_permission_panel_renders_chinese_choice_labels_without_enum_prefix() {
    let state = permission_popup_state("sess-render-inline", "control-render-inline-1");
    let compact = render_to_compact(100, 16, |f| {
        crate::tui::permission_panel::render_permission_inline(f, f.area(), &state);
    });

    for expected in ["允许一次", "本会话允许", "拒绝执行"] {
        assert!(
            compact.contains(expected),
            "C2：内联审批面板必须渲染中文选项「{expected}」，实际 = {compact}"
        );
    }
    for forbidden in ["AllowOnce", "AllowSession", "Deny"] {
        assert!(
            !compact.contains(forbidden),
            "C2：内联审批面板不得出现英文枚举前缀「{forbidden}」，实际 = {compact}"
        );
    }
}

#[test]
fn permission_dialog_stub_renders_chinese_choice_labels_without_enum_prefix() {
    let state = permission_popup_state("sess-render-dialog", "control-render-dialog-1");
    let compact = render_to_compact(90, 20, |f| {
        render_permission_dialog_stub(f, &state);
    });

    for expected in ["允许一次", "本会话允许", "拒绝执行"] {
        assert!(
            compact.contains(expected),
            "C2：审批对话框必须渲染中文选项「{expected}」，实际 = {compact}"
        );
    }
    for forbidden in ["AllowOnce", "AllowSession", "Deny"] {
        assert!(
            !compact.contains(forbidden),
            "C2：审批对话框不得出现英文枚举前缀「{forbidden}」，实际 = {compact}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// C4（K4-TUI / R1+R2）：切 Auto 收审批弹窗 + 单飞延迟续轮队列 + 在飞守卫
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn switching_to_auto_mode_settles_pending_approval_and_closes_permission_overlay() {
    let dispatcher = approval_dispatcher();
    let handle = hydrate_pending_approval(
        &dispatcher,
        "sess-approval-auto-1",
        "control-approval-auto-1",
        "call-approval-auto-1",
        Some("run-approval-auto-1"),
        1,
        "nonce-approval-auto-1",
    );
    let cp = control_plane_with_dispatcher(dispatcher);
    let mut state = TuiState {
        session_id: "sess-approval-auto-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        pending_request: Some(handle.clone()),
        ..TuiState::default()
    };
    // 覆盖层栈：Normal → Settings（下层非审批覆盖层）→ PermissionApproval。
    // m1 回归：审批结算只允许退出**一层**覆盖层；若结算路径双重 `end_overlay()`，
    // 会把下层的 Settings 一并弹掉（观察到的 mode 变 Normal）。
    state.begin_overlay(InteractionMode::Settings);
    state.start_permission_approval(approval_request_fixture(
        "sess-approval-auto-1",
        &handle.request_id,
    ));
    assert_eq!(
        state.mode,
        InteractionMode::PermissionApproval,
        "前置：审批覆盖层已打开"
    );
    assert!(
        state.permission_state.is_some(),
        "前置：permission_state 已装载"
    );
    assert_eq!(
        cp.list_pending_approvals("sess-approval-auto-1")
            .as_array()
            .map(Vec::len),
        Some(1),
        "前置：宿主侧存在 1 条待决审批"
    );

    let settled = sync_collaboration_mode_to_control_plane(&mut state, &cp)
        .expect("切至自动模式同步控制面应成功");

    // C4-2：返回结构字段逐字断言。
    assert!(
        settled.settled_ask_runs.is_empty(),
        "C4：本用例无待答 Ask，settled_ask_runs 必须为空，实际 = {:?}",
        settled.settled_ask_runs
    );
    assert_eq!(
        settled.settled_approvals.len(),
        1,
        "C4：settled_approvals 必须恰含 1 条被结算审批，实际 = {:?}",
        settled.settled_approvals
    );
    let approval = &settled.settled_approvals[0];
    assert_eq!(
        approval.request_id, "control-approval-auto-1",
        "C4：settled_approvals[0].request_id 必须逐字等于被结算请求"
    );
    assert_eq!(
        approval.run_id.as_deref(),
        Some("run-approval-auto-1"),
        "C4：settled_approvals[0].run_id 必须逐字等于被结算审批的 run 身份"
    );

    // C4 + m1：覆盖层只退一层 —— 下层 Settings 必须保留。
    assert_eq!(
        state.mode,
        InteractionMode::Settings,
        "C4/m1：审批结算只允许退出 PermissionApproval 这一层覆盖层（双重 end_overlay 会误弹下层的 Settings）"
    );
    assert!(
        state.pending_request.is_none(),
        "C4：is_approval 的 pending_request 句柄必须被清空，实际 = {:?}",
        state.pending_request
    );
    assert!(
        state.permission_state.is_none(),
        "C4：permission_state 必须被清空（不得残留待决审批视图）"
    );
    assert!(
        cp.list_pending_approvals("sess-approval-auto-1")
            .as_array()
            .is_some_and(Vec::is_empty),
        "C4：宿主侧待决审批必须已结算为空"
    );
}

#[test]
fn auto_mode_sync_notice_reports_settled_approval_count_and_system_message() {
    let dispatcher = approval_dispatcher();
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-notice-1",
        "control-approval-notice-1",
        "call-approval-notice-1",
        Some("run-approval-notice-1"),
        1,
        "nonce-approval-notice-1",
    );
    let cp = Arc::new(control_plane_with_dispatcher(dispatcher));
    let state = TuiState {
        session_id: "sess-loop-notice-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        let notice = status_notice_text(ctx).expect("announce=true 必须写入 status_notice");
        assert_eq!(
            notice, "协作模式已切换为: 自动（已自动放行 1 项待审批）",
            "C4：仅审批被结算时 notice 必须为「协作模式已切换为: {{label}}（已自动放行 {{m}} 项待审批）」；实际 = {notice:?}"
        );
        assert!(
            !notice.contains("项待答"),
            "C4：无待答 Ask 时 notice 不得列出「项待答」段，实际 = {notice:?}"
        );

        let system_message = ctx
            .state
            .messages
            .last()
            .expect("announce=true 必须追加系统消息");
        assert_eq!(
            system_message.role,
            MessageRole::System,
            "C4：切换播报必须是 System 角色消息"
        );
        assert!(
            system_message.content.contains("当前协作模式已设置为")
                && system_message.content.contains("自动"),
            "C4：系统消息必须宣告协作模式已设置为自动，实际 = {:?}",
            system_message.content
        );

        // 契约 C4（R2-1）：`sync_collaboration_mode` 不再内联 drain —— 空闲 sync 后事件队列
        // 必须仍为空、续轮意图留在 `deferred_resume_turns`（否则与主循环顶的 drain 叠加，
        // 同一空闲窗口弹两条，≥3 条时 FIFO 次序翻转）。
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（R2-1）：sync_collaboration_mode 不得内联 drain（空闲 sync 后不得已有续轮事件）"
        );
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-notice-1".to_string(),
            }]),
            "C4：入队内容必须精确为一条审批续轮（契约续轮文案 + 被结算审批的 run 身份）"
        );

        // 调用方/主循环显式 drain 才弹队，且一次只弹一条。
        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("空闲边界 drain 必须派发审批续轮事件") {
            UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                assert_eq!(
                    prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT,
                    "C4：审批续轮 prompt 必须是批准的续轮文案"
                );
                assert_eq!(
                    run_id, "run-approval-notice-1",
                    "C4：审批续轮必须携带被结算审批的 run 身份"
                );
            }
            other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：一条结算只允许派发一条审批续轮事件"
        );
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4：空闲弹出一条后延迟队列必须为空，实际 = {:?}",
            ctx.state.deferred_resume_turns
        );
    });
}

#[test]
fn auto_mode_sync_enqueues_two_approvals_and_drains_only_one_at_a_time() {
    let dispatcher = approval_dispatcher();
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-sf-1",
        "control-approval-sf-1",
        "call-approval-sf-1",
        Some("run-approval-sf-1"),
        1,
        "nonce-approval-sf-1",
    );
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-sf-1",
        "control-approval-sf-2",
        "call-approval-sf-2",
        Some("run-approval-sf-2"),
        1,
        "nonce-approval-sf-2",
    );
    let cp = Arc::new(control_plane_with_dispatcher(dispatcher));
    let mut state = TuiState {
        session_id: "sess-loop-sf-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };
    // 忙态下同步：只入队、不弹。
    state.is_streaming = true;

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        let expected_queue = std::collections::VecDeque::from(vec![
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-sf-1".to_string(),
            },
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-sf-2".to_string(),
            },
        ]);
        assert_eq!(
            ctx.state.deferred_resume_turns, expected_queue,
            "C4：忙态同步必须把 2 条审批续轮按序入队且弹出 0 条"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：忙态同步（is_streaming=true）不得投递任何续轮事件"
        );

        // 空闲边界：一次只弹一条。
        ctx.state.is_streaming = false;
        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("空闲 drain 必须弹一条续轮事件") {
            UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                assert_eq!(prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT);
                assert_eq!(
                    run_id, "run-approval-sf-1",
                    "C4：FIFO 首条必须是最先入队的审批续轮"
                );
            }
            other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（单飞）：一次 drain 只允许弹一条，不得一次派发 N 条续轮事件"
        );
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-sf-2".to_string(),
            }]),
            "C4（单飞）：弹出首条后队列必须保留第二条"
        );

        // 忙态（is_streaming）：drain 不弹、队列保留。
        ctx.state.is_streaming = true;
        drain_deferred_resume_turns(ctx);
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：is_streaming=true 时 drain 不得派发续轮事件"
        );
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            1,
            "C4：忙态 drain 不得丢弃队列元素"
        );

        // 忙态（turn_loop_in_flight 含当前会话）：drain 同样不弹。
        ctx.state.is_streaming = false;
        ctx.turn_loop_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(ctx.state.session_id.clone());
        drain_deferred_resume_turns(ctx);
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：turn_loop_in_flight 含当前会话时 drain 不得派发续轮事件"
        );
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            1,
            "C4：在飞会话下 drain 不得丢弃队列元素"
        );

        // 恢复空闲：弹出第二条，队列清空。
        ctx.turn_loop_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("恢复空闲后必须弹出剩余续轮事件") {
            UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                assert_eq!(prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT);
                assert_eq!(run_id, "run-approval-sf-2");
            }
            other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4：全部弹出后延迟队列必须为空"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：两条审批续轮合计只允许派发两条事件"
        );
    });
}

#[test]
fn auto_mode_sync_never_drains_and_preserves_fifo_order_for_three_approvals() {
    // 契约 C4（R2-1）：修复「sync 内联 drain + 主循环顶 drain 叠加 ⇒ ≥3 条时 FIFO 次序翻转」。
    // 空闲态下 sync 必须只入队（3 条），逐次显式 drain 才按 1→2→3 逐条弹出。
    let session = "sess-loop-fifo-3";
    let dispatcher = approval_dispatcher();
    for index in 1..=3 {
        hydrate_pending_approval(
            &dispatcher,
            session,
            &format!("control-approval-fifo-{index}"),
            &format!("call-approval-fifo-{index}"),
            Some(&format!("run-approval-fifo-{index}")),
            1,
            &format!("nonce-approval-fifo-{index}"),
        );
    }
    let cp = Arc::new(control_plane_with_dispatcher(dispatcher));
    let state = TuiState {
        session_id: session.to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        let expected_queue = std::collections::VecDeque::from(vec![
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-fifo-1".to_string(),
            },
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-fifo-2".to_string(),
            },
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-fifo-3".to_string(),
            },
        ]);
        assert_eq!(
            ctx.state.deferred_resume_turns, expected_queue,
            "C4（R2-1）：空闲 sync 必须只入队 3 条且一条都不弹（内联 drain 会多弹一条并翻转 FIFO）"
        );
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（R2-1）：空闲 sync 后事件队列必须为空"
        );

        // 每次 drain 只弹一条，顺序严格 1 → 2 → 3。
        for (step, expected_run) in [
            "run-approval-fifo-1",
            "run-approval-fifo-2",
            "run-approval-fifo-3",
        ]
        .into_iter()
        .enumerate()
        {
            drain_deferred_resume_turns(ctx);
            match ctx.rx.try_recv().expect("每次 drain 必须弹一条续轮事件") {
                UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                    assert_eq!(prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT);
                    assert_eq!(
                        run_id, expected_run,
                        "C4（R2-1）：第 {} 次 drain 必须弹出 FIFO 第 {} 条（次序不得翻转）",
                        step + 1,
                        step + 1
                    );
                }
                other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
            }
            assert!(
                ctx.rx.try_recv().is_err(),
                "C4（单飞）：第 {} 次 drain 只允许弹一条",
                step + 1
            );
        }
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4（R2-1）：3 条全部弹出后队列必须为空"
        );
        // 空队列再 drain 不得产生任何事件（幂等）。
        drain_deferred_resume_turns(ctx);
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4：空队列 drain 必须是空操作"
        );
    });
}

#[test]
fn auto_mode_sync_dedups_deferred_approvals_of_the_same_run() {
    let dispatcher = approval_dispatcher();
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-dup-1",
        "control-approval-dup-1",
        "call-approval-dup-1",
        Some("run-approval-dup-1"),
        1,
        "nonce-approval-dup-1",
    );
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-dup-1",
        "control-approval-dup-2",
        "call-approval-dup-2",
        Some("run-approval-dup-1"),
        1,
        "nonce-approval-dup-2",
    );
    let cp = Arc::new(control_plane_with_dispatcher(dispatcher));
    let mut state = TuiState {
        session_id: "sess-loop-dup-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };
    state.is_streaming = true;

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-dup-1".to_string(),
            }]),
            "C4（去重）：同 run 的两条审批续轮必须去重为一条入队"
        );
        assert!(ctx.rx.try_recv().is_err(), "C4：忙态不得投递事件");

        ctx.state.is_streaming = false;
        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("空闲后必须弹出唯一一条审批续轮") {
            UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                assert_eq!(prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT);
                assert_eq!(run_id, "run-approval-dup-1");
            }
            other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（去重）：同 run 只允许续轮一次，不得再派发第二条"
        );
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4（去重）：去重后队列不得残留元素"
        );
    });
}

#[test]
fn auto_mode_sync_without_run_identity_fails_closed_and_enqueues_nothing() {
    let dispatcher = approval_dispatcher();
    hydrate_pending_approval(
        &dispatcher,
        "sess-loop-none-1",
        "control-approval-none-1",
        "call-approval-none-1",
        None,
        1,
        "nonce-approval-none-1",
    );
    let cp = Arc::new(control_plane_with_dispatcher(dispatcher));
    let state = TuiState {
        session_id: "sess-loop-none-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（run_id=None）：缺 run 身份绝不得投递 ApprovalResumeTurn（不静默新起一轮）"
        );
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4（run_id=None）：缺 run 身份的审批不得入队，实际 = {:?}",
            ctx.state.deferred_resume_turns
        );
        let notice = status_notice_text(ctx).expect("fail-closed 必须上屏中文提示");
        assert!(
            notice.contains("缺少可恢复的执行上下文") && notice.contains("工具未被放行"),
            "C4（run_id=None）：必须走既有审批续轮 fail-closed 中文提示，实际 = {notice:?}"
        );
        assert!(
            ctx.state.messages.iter().any(|message| {
                message.role == MessageRole::System
                    && message.content.contains("缺少可恢复的执行上下文")
            }),
            "C4（run_id=None）：fail-closed 必须留下 System 消息（非静默），实际 = {:?}",
            ctx.state.messages
        );
    });
}

#[test]
fn auto_mode_sync_enqueues_ask_resume_before_approval_resume() {
    let (registry, clock) = registry_and_clock();
    let dispatcher = GovernedDispatcher::new(registry, clock);
    dispatcher.register_policy_evaluator(Arc::new(LegacyCompatiblePolicyEvaluator));
    let dispatcher = Arc::new(dispatcher);
    let ask_store: Arc<dyn AskPersistenceStore> =
        Arc::from(open_in_memory_ask_store().expect("in-memory ask store"));
    let cp = Arc::new(control_plane_with_ask_and_approval(
        Arc::clone(&dispatcher),
        Arc::clone(&ask_store),
    ));

    let session = "sess-loop-order-1";
    dispatch_pending_ask(&dispatcher, session, "call-ask-order-1", "run-ask-order-1");
    hydrate_pending_approval(
        &dispatcher,
        session,
        "control-approval-order-1",
        "call-approval-order-1",
        Some("run-approval-order-1"),
        1,
        "nonce-approval-order-1",
    );
    let mut state = TuiState {
        session_id: session.to_string(),
        permission_mode: PermissionMode::FullAccess,
        ..TuiState::default()
    };
    state.is_streaming = true;

    with_event_loop_ctx(state, cp, |ctx| {
        sync_collaboration_mode(ctx, true);

        let expected_queue = std::collections::VecDeque::from(vec![
            DeferredResumeTurn::Ask {
                run_id: "run-ask-order-1".to_string(),
            },
            DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-approval-order-1".to_string(),
            },
        ]);
        assert_eq!(
            ctx.state.deferred_resume_turns, expected_queue,
            "C4：入队保序 —— Ask 续轮在前、随后各审批续轮"
        );
        let notice = status_notice_text(ctx).expect("announce=true 必须写入 status_notice");
        assert_eq!(
            notice, "协作模式已切换为: 自动（已自动放行 1 项待答、1 项待审批）",
            "C4：两类都非零时 notice 必须用「、」连接两段；实际 = {notice:?}"
        );

        ctx.state.is_streaming = false;
        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("空闲后首条必须是 Ask 续轮") {
            UiEvent::AskResumeTurn { run_id } => {
                assert_eq!(
                    run_id, "run-ask-order-1",
                    "C4：Ask 续轮必须排在审批续轮之前（保序）"
                );
            }
            other => panic!("C4：首条续轮必须是 AskResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.rx.try_recv().is_err(),
            "C4（单飞）：Ask 续轮弹出一条后不得同轮再弹审批续轮"
        );

        drain_deferred_resume_turns(ctx);
        match ctx.rx.try_recv().expect("上一条收口后下一轮空闲边界必须弹审批续轮") {
            UiEvent::ApprovalResumeTurn { prompt, run_id } => {
                assert_eq!(prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT);
                assert_eq!(run_id, "run-approval-order-1");
            }
            other => panic!("C4：第二条续轮必须是 ApprovalResumeTurn，实际 = {other:?}"),
        }
        assert!(
            ctx.state.deferred_resume_turns.is_empty(),
            "C4：两条续轮全部弹出后队列必须为空"
        );
    });
}

#[test]
fn approval_resume_handler_in_flight_guard_requeues_without_spawning() {
    // 契约 C4（R2-1 MINOR-3）：忙态入口守卫 —— 不 spawn、不改状态、按 (kind, run_id) 去重回队，
    // 返回 KeyFlow::ContinueLoop。**只**测忙态（空闲路径会真的 spawn 轮次线程访问 control plane）。
    let cp = Arc::new(control_plane_with_dispatcher(approval_dispatcher()));
    let state = TuiState {
        session_id: "sess-guard-approval-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        is_streaming: true,
        ..TuiState::default()
    };

    with_event_loop_ctx(state, cp, |ctx| {
        let flow = handle_approval_resume_turn(ctx, APPROVAL_APPROVED_CONTINUATION_PROMPT, "run-guard-1");
        assert_eq!(
            flow,
            KeyFlow::ContinueLoop,
            "C4-R2 在飞守卫：忙态必须返回 ContinueLoop（不得走进 spawn 路径）"
        );
        assert!(
            ctx.state.streaming_turn_id.is_none(),
            "C4-R2 在飞守卫：忙态不得置 streaming_turn_id（未 spawn），实际 = {:?}",
            ctx.state.streaming_turn_id
        );
        assert!(
            ctx.state.turn_started_at.is_none(),
            "C4-R2 在飞守卫：忙态不得记录 turn_started_at（状态不得改写）"
        );
        assert_eq!(
            ctx.state.status_text, "Ready",
            "C4-R2 在飞守卫：忙态不得把 status_text 改成 Thinking..."
        );
        assert!(ctx.state.status_notice.is_none(), "C4-R2：忙态不得改写 status_notice");
        assert!(
            ctx.state.messages.is_empty(),
            "C4-R2 在飞守卫：忙态不得追加消息，实际 = {:?}",
            ctx.state.messages
        );
        assert!(
            ctx.current_turn_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：忙态不得登记 current_turn_id"
        );
        assert!(
            ctx.inflight_turns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：忙态绝不得 spawn 轮次线程（inflight_turns 必须为空）"
        );
        assert!(ctx.rx.try_recv().is_err(), "C4-R2：忙态守卫不再投递事件");
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-guard-1".to_string(),
            }]),
            "C4-R2 在飞守卫：忙态必须把续轮意图按 (Approval, run) 回队"
        );

        // 同 (kind, run_id) 重复调用：去重后仍只 1 条，且保留首次入队的 prompt。
        let dedup = handle_approval_resume_turn(ctx, "另一条续轮文案", "run-guard-1");
        assert_eq!(dedup, KeyFlow::ContinueLoop);
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Approval {
                prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                run_id: "run-guard-1".to_string(),
            }]),
            "C4-R2 在飞守卫：同 run 重复入队必须去重（队列仍 1 条、内容不变）"
        );

        // 不同 run：按 FIFO 追加。
        let appended = handle_approval_resume_turn(ctx, APPROVAL_APPROVED_CONTINUATION_PROMPT, "run-guard-2");
        assert_eq!(appended, KeyFlow::ContinueLoop);
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![
                DeferredResumeTurn::Approval {
                    prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                    run_id: "run-guard-1".to_string(),
                },
                DeferredResumeTurn::Approval {
                    prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                    run_id: "run-guard-2".to_string(),
                },
            ]),
            "C4-R2 在飞守卫：不同 run 的审批续轮按 FIFO 追加"
        );

        // 另一条忙判据：`is_streaming = false` 但 `turn_loop_in_flight` 注册了当前会话。
        ctx.state.is_streaming = false;
        ctx.turn_loop_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(ctx.state.session_id.clone());
        let in_flight_flow =
            handle_approval_resume_turn(ctx, APPROVAL_APPROVED_CONTINUATION_PROMPT, "run-guard-3");
        assert_eq!(
            in_flight_flow,
            KeyFlow::ContinueLoop,
            "C4-R2 在飞守卫：turn_loop_in_flight 含当前会话同样必须拦下"
        );
        assert!(
            ctx.state.streaming_turn_id.is_none(),
            "C4-R2 在飞守卫：turn_loop_in_flight 忙态不得 spawn"
        );
        assert!(
            ctx.state.turn_started_at.is_none(),
            "C4-R2 在飞守卫：turn_loop_in_flight 忙态不得改状态"
        );
        assert!(
            !ctx.state.is_streaming,
            "C4-R2 在飞守卫：守卫路径不得把 is_streaming 置真"
        );
        assert!(
            ctx.inflight_turns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：任何忙态都必须零 spawn"
        );
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            3,
            "C4-R2 在飞守卫：第三条不同 run 审批续轮入队后队列必须为 3 条"
        );
        assert!(ctx.rx.try_recv().is_err(), "C4-R2：守卫路径不得投递任何事件");
    });
}

#[test]
fn ask_resume_handler_in_flight_guard_requeues_without_spawning() {
    // 契约 C4（R2-1 MINOR-3）：Ask 续轮入口守卫与审批同纪律；**只**测忙态。
    let cp = Arc::new(control_plane_with_dispatcher(approval_dispatcher()));
    let state = TuiState {
        session_id: "sess-guard-ask-1".to_string(),
        permission_mode: PermissionMode::FullAccess,
        is_streaming: true,
        ..TuiState::default()
    };

    with_event_loop_ctx(state, cp, |ctx| {
        let flow = handle_ask_resume_turn(ctx, "run-guard-ask-1");
        assert_eq!(
            flow,
            KeyFlow::ContinueLoop,
            "C4-R2 在飞守卫：Ask 续轮忙态必须返回 ContinueLoop（不得走进 spawn 路径）"
        );
        assert!(
            ctx.state.streaming_turn_id.is_none(),
            "C4-R2 在飞守卫：Ask 忙态不得置 streaming_turn_id，实际 = {:?}",
            ctx.state.streaming_turn_id
        );
        assert!(
            ctx.state.turn_started_at.is_none(),
            "C4-R2 在飞守卫：Ask 忙态不得记录 turn_started_at"
        );
        assert_eq!(
            ctx.state.status_text, "Ready",
            "C4-R2 在飞守卫：Ask 忙态不得把 status_text 改成 Thinking..."
        );
        assert!(
            ctx.state.messages.is_empty(),
            "C4-R2 在飞守卫：Ask 忙态不得追加宿主续轮气泡/消息，实际 = {:?}",
            ctx.state.messages
        );
        assert!(
            ctx.current_turn_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：Ask 忙态不得登记 current_turn_id"
        );
        assert!(
            ctx.inflight_turns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：Ask 忙态绝不得 spawn 轮次线程"
        );
        assert!(ctx.rx.try_recv().is_err(), "C4-R2：忙态守卫不再投递事件");
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![DeferredResumeTurn::Ask {
                run_id: "run-guard-ask-1".to_string(),
            }]),
            "C4-R2 在飞守卫：Ask 忙态必须把续轮意图按 (Ask, run) 回队"
        );

        // kind 参与去重身份：同 run 但 kind=Approval 必须另占一条。
        let cross_kind = handle_approval_resume_turn(
            ctx,
            APPROVAL_APPROVED_CONTINUATION_PROMPT,
            "run-guard-ask-1",
        );
        assert_eq!(cross_kind, KeyFlow::ContinueLoop);
        assert_eq!(
            ctx.state.deferred_resume_turns,
            std::collections::VecDeque::from(vec![
                DeferredResumeTurn::Ask {
                    run_id: "run-guard-ask-1".to_string(),
                },
                DeferredResumeTurn::Approval {
                    prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
                    run_id: "run-guard-ask-1".to_string(),
                },
            ]),
            "C4-R2 在飞守卫：去重身份是 (kind, run_id)，同 run 的 Ask 与 Approval 互不去重"
        );

        // 同 (Ask, run) 重复调用去重。
        let dedup = handle_ask_resume_turn(ctx, "run-guard-ask-1");
        assert_eq!(dedup, KeyFlow::ContinueLoop);
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            2,
            "C4-R2 在飞守卫：同 (Ask, run) 重复入队必须去重"
        );

        // 新的 Ask run 按 FIFO 追加。
        assert_eq!(handle_ask_resume_turn(ctx, "run-guard-ask-2"), KeyFlow::ContinueLoop);
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            3,
            "C4-R2 在飞守卫：新 Ask run 必须追加到队尾"
        );
        assert!(
            ctx.inflight_turns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "C4-R2 在飞守卫：多次忙态调用后仍必须零 spawn"
        );

        // 另一条忙判据：turn_loop_in_flight 含当前会话。
        ctx.state.is_streaming = false;
        ctx.turn_loop_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(ctx.state.session_id.clone());
        assert_eq!(
            handle_ask_resume_turn(ctx, "run-guard-ask-3"),
            KeyFlow::ContinueLoop,
            "C4-R2 在飞守卫：turn_loop_in_flight 含当前会话时 Ask 续轮同样必须拦下"
        );
        assert!(
            ctx.state.streaming_turn_id.is_none(),
            "C4-R2 在飞守卫：turn_loop_in_flight 忙态不得 spawn"
        );
        assert!(!ctx.state.is_streaming, "C4-R2 在飞守卫：守卫路径不得把 is_streaming 置真");
        assert_eq!(
            ctx.state.deferred_resume_turns.len(),
            4,
            "C4-R2 在飞守卫：第四条 Ask 续轮入队后队列必须为 4 条"
        );
        assert!(ctx.rx.try_recv().is_err(), "C4-R2：守卫路径不得投递任何事件");
    });
}

#[test]
fn approval_resume_dispatch_emits_approval_resume_turn_with_contract_prompt() {
    let mut state = TuiState::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let run_id = "run-approval-resume-1".to_string();

    dispatch_approval_resume(
        &mut state,
        &tx,
        Some(APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string()),
        Some(run_id.clone()),
    );

    match rx.try_recv().expect("空闲时必须派发审批续轮事件") {
        UiEvent::ApprovalResumeTurn { prompt, run_id: got } => {
            assert_eq!(
                prompt, APPROVAL_APPROVED_CONTINUATION_PROMPT,
                "C4：审批续轮 prompt 必须是批准的续轮文案"
            );
            assert_eq!(got, run_id, "C4：审批续轮必须原样携带被结算审批的 run_id");
        }
        other => panic!("C4：必须派发 ApprovalResumeTurn，实际 = {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "C4：一次结算只允许派发一条审批续轮事件"
    );
}

#[test]
fn deferred_resume_turns_default_empty_and_reset_session_scope_clears_queue() {
    let mut state = TuiState::default();
    assert!(
        state.deferred_resume_turns.is_empty(),
        "C4：`TuiState::default()` 的 deferred_resume_turns 必须为空"
    );
    state
        .deferred_resume_turns
        .push_back(DeferredResumeTurn::Ask {
            run_id: "run-ask-reset-1".to_string(),
        });
    state
        .deferred_resume_turns
        .push_back(DeferredResumeTurn::Approval {
            prompt: APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string(),
            run_id: "run-approval-reset-1".to_string(),
        });
    assert_eq!(state.deferred_resume_turns.len(), 2, "前置：队列已写入 2 条");

    state.reset_session_scope();

    assert!(
        state.deferred_resume_turns.is_empty(),
        "C4：切会话 `reset_session_scope` 必须清空延迟续轮队列（不得把 A 会话续轮带到 B 会话），实际 = {:?}",
        state.deferred_resume_turns
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// C5（K5）：移除 `/ask`（保留 Alt+A）
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn ask_slash_command_is_removed_from_table_and_falls_into_unknown_command_path() {
    let commands: Vec<&str> = AVAILABLE_COMMANDS.iter().map(|(cmd, _)| *cmd).collect();
    assert!(
        !commands.contains(&"/ask"),
        "C5：命令表不得再含 `/ask`，实际 = {commands:?}"
    );
    assert_eq!(
        unknown_slash_command("/ask"),
        Some("/ask"),
        "C5：`/ask` 必须落入既有未知命令拦截路径（不再唤回提问面板）"
    );
    assert_eq!(
        unknown_slash_command("/ask 带参数"),
        Some("/ask"),
        "C5：`/ask` 带参数同样按未知命令拦截"
    );
    let notice = unknown_command_notice("/ask");
    assert!(
        notice.contains("/ask") && notice.contains("/help"),
        "C5：未知命令提示必须点名 `/ask` 并指向 /help，实际 = {notice:?}"
    );
}

#[test]
fn slash_dispatch_has_no_ask_branch() {
    // 结构性护栏（行为路径靠事件循环/harness 覆盖）：`slash_dispatch::handle_normal_enter`
    // 是 `event_loop::slash_dispatch` 的 `pub(super)` 条目（仅 `event_loop` 子树可见），
    // 测试模块无法从提交输入直驱 slash 分发；真实路径须经 `tui_event_loop` 主循环（阻塞、永不返回），
    // 仓内无 slash 输入 harness。行为面由
    // `ask_slash_command_is_removed_from_table_and_falls_into_unknown_command_path`
    // （未知命令拦截 + 命令表）承担。
    let src = include_str!("../event_loop/slash_dispatch.rs");
    assert!(
        !src.contains("Some(\"/ask\")"),
        "C5：`slash_dispatch.rs` 不得保留 `/ask` 分支"
    );
}

#[test]
fn minimized_pending_ask_badge_only_references_alt_a() {
    let mut ask = AskUserState::new(
        "control-ask-badge-1".to_string(),
        vec![AskUserQuestion {
            id: "q-1".to_string(),
            question: "是否继续部署到生产环境？".to_string(),
            header: None,
            options: vec![QuestionOption {
                label: "继续".to_string(),
                description: None,
            }],
            multi_select: false,
            plan_review: None,
        }],
    );
    ask.minimize();
    let mut state = TuiState {
        pending_request: Some(PendingUiRequest {
            request_id: "control-ask-badge-1".to_string(),
            version: 1,
            run_id: Some("run-ask-badge-1".to_string()),
            expires_at_ms: None,
            is_approval: false,
        }),
        ask_user_state: Some(ask),
        ..TuiState::default()
    };

    let badge =
        status_bar::minimized_pending_ask_badge(&state).expect("降级待答必须渲染状态栏徽标");
    assert_eq!(
        badge, "待答提问 · Alt+A 唤回",
        "C5：状态栏待答条文案由契约冻结为只提 Alt+A"
    );
    assert!(
        !badge.contains("/ask"),
        "C5：状态栏待答条不得再提 `/ask`，实际 = {badge:?}"
    );

    state
        .queued_user_messages
        .push("排队中的用户消息".to_string());
    let queued_badge =
        status_bar::minimized_pending_ask_badge(&state).expect("排队时仍必须渲染状态栏徽标");
    assert_eq!(
        queued_badge, "待答提问 · 排队 1 条 · Alt+A 唤回",
        "C5：排队态状态栏待答条文案由契约冻结为只提 Alt+A"
    );
    assert!(
        !queued_badge.contains("/ask"),
        "C5：排队态状态栏待答条不得再提 `/ask`，实际 = {queued_badge:?}"
    );
}

#[test]
fn ask_notice_texts_drop_the_ask_slash_command() {
    assert_eq!(
        ASK_TIMED_DEGRADED_NOTICE,
        "提问已超时转入后台待答 · 按 Alt+A 随时唤回作答",
        "C5：超时降级通知文案必须去掉「或输入 /ask」"
    );
    assert_eq!(
        ASK_MINIMIZED_NOTICE, "提问已暂存后台待答 · 按 Alt+A 随时唤回",
        "C5：暂存后台通知文案必须去掉「或输入 /ask」"
    );
    assert!(!ASK_TIMED_DEGRADED_NOTICE.contains("/ask"));
    assert!(!ASK_MINIMIZED_NOTICE.contains("/ask"));
}

#[test]
fn shortcuts_help_lists_alt_a_without_ask_slash() {
    let mut alt_a_description: Option<&'static str> = None;
    for section in crate::tui::shortcuts::SHORTCUT_SECTIONS {
        for item in section.items {
            assert!(
                !item.keys.contains("/ask"),
                "C5：快捷键清单键位列不得再提 `/ask`，实际 = {:?}",
                item.keys
            );
            assert!(
                !item.description.contains("/ask"),
                "C5：快捷键清单说明不得再提 `/ask`，实际 = {:?}",
                item.description
            );
            if item.keys == "Alt+A" {
                alt_a_description = Some(item.description);
            }
        }
    }
    assert_eq!(
        alt_a_description,
        Some("暂存或唤回待回答的提问面板"),
        "C5：Alt+A 条目键位与描述由契约冻结"
    );
}
