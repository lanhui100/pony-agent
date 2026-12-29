//! 单测：`/approve` 宿主审查入口（ADR 2026-11-27-plan-mode-dsh-alignment-and-task-count）。
//!
//! 回归面：Plan 模式会锁死所有写/执行类工具，解锁只能靠「用户批准模型通过 `ExitPlanMode`
//! 提交的方案」或「`/plan off`」。TUI 此前没有任何审查入口，用户只能看着模型反复请求批准。
//!
//! 本文件锁住 `/approve` 的四个可观测行为：
//! 1. 不在 Plan 模式 ⇒ 如实说清现状（不是错误、不是空白）；
//! 2. 在 Plan 模式但方案还没提交 ⇒ 说清「等模型提交方案」；
//! 3. 有已提交方案 ⇒ 真的批准并退出模式（写权限解锁）；
//! 4. 批准后再次执行 ⇒ 状态行不再声称「已批准」（幂等且如实）。

use super::*;

/// 隔离进程级数据目录（`Once` 保证只做一次，且早于任何 control plane 构造）。
fn isolate_process_data_dir() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sandbox = std::env::temp_dir().join(format!(
            "pony-agent-tui-plan-approve-{}-{}",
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

fn isolated_control_plane() -> HostControlPlane {
    isolate_process_data_dir();
    HostControlPlane::new()
}

/// 每例唯一会话 id（Plan 模式注册表是进程级单例，靠会话键隔离）。
fn session(label: &str) -> String {
    format!("{label}-{}", uuid::Uuid::new_v4())
}

/// 让会话进入 Plan 模式并提交一份方案（模拟模型调用 `ExitPlanMode`）。
fn enter_plan_mode_with_plan(control_plane: &HostControlPlane, session_id: &str) {
    control_plane
        .plan_mode_set(session_id, pony_agent_core::agent::plan_mode::ModeToggle::Enter)
        .expect("enter plan mode");
    control_plane.plan_mode_commit(session_id);
    pony_agent_core::agent::plan_mode::submit_plan(session_id, "# 待批准的方案\n- 第一步");
}

#[test]
fn approve_outside_plan_mode_reports_state_instead_of_failing() {
    let control_plane = isolated_control_plane();
    let session = session("approve-outside");

    let notice = approve_pending_plan(&control_plane, &session);

    // 空会话是常态（用户随时可能敲 /approve）：必须是可读的现状说明，而不是错误或空白。
    assert!(
        notice.contains("不在 Plan 模式"),
        "/approve 在非 Plan 模式时必须说清现状，实际 = {notice:?}"
    );
    assert!(
        !notice.contains("失败"),
        "/approve 在非 Plan 模式时不得报「失败」（那不是错误），实际 = {notice:?}"
    );
}

#[test]
fn approve_without_a_submitted_plan_reports_state_instead_of_failing() {
    let control_plane = isolated_control_plane();
    let session = session("approve-no-plan");
    control_plane
        .plan_mode_set(&session, pony_agent_core::agent::plan_mode::ModeToggle::Enter)
        .expect("enter plan mode");
    control_plane.plan_mode_commit(&session);

    let notice = approve_pending_plan(&control_plane, &session);

    assert!(
        notice.contains("还没有提交待审方案"),
        "方案未提交时必须说清「等模型提交」，实际 = {notice:?}"
    );
    assert!(
        !notice.contains("失败"),
        "方案未提交不是错误，不得报「失败」，实际 = {notice:?}"
    );
}

#[test]
fn approve_exits_plan_mode_and_unlocks_writes() {
    let control_plane = isolated_control_plane();
    let session = session("approve-ok");
    enter_plan_mode_with_plan(&control_plane, &session);

    let notice = approve_pending_plan(&control_plane, &session);

    assert!(
        notice.contains("已批准"),
        "/approve 必须报告成功，实际 = {notice:?}"
    );
    let state = control_plane.plan_mode_get(&session);
    assert_eq!(
        state["active"].as_bool(),
        Some(false),
        "批准后必须退出 Plan 模式（写/执行解锁）：{state}"
    );
    assert_eq!(
        state["planApproved"].as_bool(),
        Some(true),
        "批准后方案必须标记为已批准：{state}"
    );
}

#[test]
fn approve_is_not_reported_twice_after_the_mode_is_left() {
    let control_plane = isolated_control_plane();
    let session = session("approve-twice");
    enter_plan_mode_with_plan(&control_plane, &session);
    approve_pending_plan(&control_plane, &session);

    let notice = approve_pending_plan(&control_plane, &session);

    assert!(
        notice.contains("不在 Plan 模式"),
        "批准后再次 /approve 必须如实说明已不在模式内（不得重复声称批准），实际 = {notice:?}"
    );
}


#[test]
fn p1_plan_review_intent_narrows_and_renders_dedicated_decision_panel() {
    let pending = serde_json::json!({
        "requestId": "req-plan-1",
        "prompt": "批准方案「重构计划」并退出 Plan 模式？",
        "options": ["批准执行", "继续规划"],
        "intent": {
            "kind": "plan_review",
            "approveLabel": "批准执行",
            "keepPlanningLabel": "继续规划",
            "plan": "# 重构计划\n- 第一步：补齐挂起闭环\n- 第二步：渲染专用决策面板",
            "callId": "call-plan-1"
        }
    });
    let question = ask_question_from_pending(&pending);
    assert!(question.plan_review.is_some(), "合法 plan_review 意图必须命中收窄");

    // 缺少 plan 正文时必须回退通用 Ask（绝不让用户批准看不见的方案）
    let bad = serde_json::json!({
        "requestId": "req-plan-bad",
        "prompt": "批准？",
        "options": ["批准执行", "继续规划"],
        "intent": { "kind": "plan_review", "approveLabel": "批准执行", "plan": "   " }
    });
    assert!(ask_question_from_pending(&bad).plan_review.is_none());

    // 渲染验证：应出现「方案审阅」、三路动作提示与方案正文
    let mut state = TuiState::default();
    state.start_ask_user("req-plan-1".to_string(), vec![question]);
    assert!(inline_ask_height(&state, 80) >= 8);

    let backend = ratatui::backend::TestBackend::new(90, 20);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|f| render_ask_inline(f, f.area(), &state))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..20 {
        for x in 0..90 {
            let sym = buf[(x, y)].symbol();
            if !sym.is_empty() {
                screen.push_str(sym);
            }
        }
        screen.push('\n');
    }
    let compact: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(compact.contains("方案审阅"), "应渲染专用方案审阅标题: {screen}");
    assert!(compact.contains("[A]批准执行"), "应渲染批准快捷键: {screen}");
    assert!(compact.contains("[R]要求修改"), "应渲染要求修改快捷键: {screen}");
    assert!(compact.contains("暂不审批"), "应渲染自由对话退路: {screen}");
    assert!(compact.contains("#重构计划"), "应渲染方案正文: {screen}");
}


#[test]
fn p1_adversarial_plan_review_feedback_narrowing_scroll_and_narrow_viewport() {
    for adversarial in ["批准执行", "approve", "APPROVE", " 批准执行 "] {
        let payload = super::runtime_bridge::plan_review_answer_json(
            super::runtime_bridge::PlanReviewAction::KeepPlanning,
            "批准执行",
            "继续规划",
            Some(adversarial),
        );
        assert!(
            !pony_agent_core::agent::plan_mode::answer_is_approval(&payload),
            "要求修改的反馈不得被误判为批准: {payload}"
        );
        assert_eq!(
            pony_agent_core::agent::plan_mode::extract_review_feedback(&payload).as_deref(),
            Some(adversarial.trim())
        );
    }

    for bad_opts in [
        serde_json::json!(["批准执行", "继续规划", "仅导出补丁"]),
        serde_json::json!(["批准执行"]),
    ] {
        let pending = serde_json::json!({
            "requestId": "req-narrow",
            "prompt": "批准？",
            "options": bad_opts,
            "intent": { "kind": "plan_review", "approveLabel": "批准执行", "keepPlanningLabel": "继续规划", "plan": "# 方案" }
        });
        assert!(ask_question_from_pending(&pending).plan_review.is_none());
    }
    let conflict = serde_json::json!({
        "requestId": "req-conflict",
        "prompt": "批准？",
        "options": ["批准执行", "继续规划"],
        "intent": { "kind": "plan_review", "approveLabel": "批准执行", "keepPlanningLabel": "批准执行", "plan": "# 方案" }
    });
    assert!(ask_question_from_pending(&conflict).plan_review.is_none());

    let long_plan = (1..=25)
        .map(|i| format!("- 第 {i} 步实施细节"))
        .collect::<Vec<_>>()
        .join("\n");
    let pending = serde_json::json!({
        "requestId": "req-scroll",
        "prompt": "批准？",
        "options": ["批准执行", "继续规划"],
        "intent": {
            "kind": "plan_review",
            "approveLabel": "批准执行",
            "keepPlanningLabel": "继续规划",
            "plan": format!("# 超长方案\n{long_plan}")
        }
    });
    let q = ask_question_from_pending(&pending);
    assert!(q.plan_review.is_some());
    let mut state = TuiState::default();
    state.start_ask_user("req-scroll".to_string(), vec![q]);

    let backend = ratatui::backend::TestBackend::new(20, 8);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|f| render_ask_inline(f, f.area(), &state))
        .expect("draw 20x8");
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..8 {
        for x in 0..20 {
            screen.push_str(buf[(x, y)].symbol());
        }
    }
    let compact: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(compact.contains("[A]批"), "极窄屏必须保留批准操作: {screen}");
    assert!(compact.contains("[R]改"), "极窄屏必须保留修改操作: {screen}");
    assert!(compact.contains("[Esc]退"), "极窄屏必须保留退出操作: {screen}");

    let ask = state.ask_user_state.as_mut().unwrap();
    let max_s = ask.plan_max_scroll.get();
    assert!(max_s > 0);
    for _ in 0..10 {
        ask.scroll_plan_down(6);
    }
    assert_eq!(ask.plan_scroll, max_s, "向下滚动必须钳位在 max_scroll");
    ask.scroll_plan_up(1);
    assert_eq!(ask.plan_scroll, max_s - 1, "触底后单次上滚必须立即响应");
}


#[test]
fn p2_plan_panel_wraps_and_scrolls_full_plan_without_12_line_truncation() {
    let mut state = TuiState::default();
    let long_plan = (1..=35)
        .map(|i| format!("- 第 {i:02} 步：这是一段用于验证完整折行与滚动阅读的详细实施说明"))
        .collect::<Vec<_>>()
        .join("\n");
    state.plan_state = Some(PlanModeState {
        active: true,
        plan: Some(format!("# 完整实施方案\n{long_plan}")),
        plan_approved: false,
        revision: 2,
    });
    state.toggle_plan_mode();

    let backend = ratatui::backend::TestBackend::new(90, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|f| render_plan_panel_stub(f, &state))
        .expect("draw top");
    let max_s = state.plan_panel_max_scroll.get();
    assert!(max_s > 10, "35 行方案在 24 行终端下必须可滚动 (max_s={max_s})");

    // 滚动到底部后必须能看到第 35 步（旧实现在 12 行后永久不可见）
    state.scroll_plan_panel_bottom();
    assert_eq!(state.plan_panel_scroll, max_s);
    terminal
        .draw(|f| render_plan_panel_stub(f, &state))
        .expect("draw bottom");
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..24 {
        for x in 0..90 {
            screen.push_str(buf[(x, y)].symbol());
        }
    }
    let compact: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        compact.contains("第35步"),
        "滚动到底部后必须能完整阅读第 35 步: {screen}"
    );
    // 触底后单次上滚必须立即回退 1 行
    state.scroll_plan_panel_up(1);
    assert_eq!(state.plan_panel_scroll, max_s - 1);
}


#[test]
fn p2_plan_panel_handles_extreme_viewports_and_resets_scroll_on_update_or_session_reset() {
    let mut state = TuiState {
        plan_state: Some(PlanModeState {
        active: true,
        plan: Some("# 极窄测试\n- 第一步\n- 第二步\n- 第三步".to_string()),
        plan_approved: false,
        revision: 1,
    }),
        ..Default::default()
    };
    state.toggle_plan_mode();

    for (w, h) in [(0, 0), (10, 4), (16, 6), (24, 10), (80, 8)] {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| render_plan_panel_stub(f, &state))
            .expect("extreme viewport must never panic");
    }

    state.plan_panel_scroll = 15;
    state.plan_panel_max_scroll.set(30);
    state.update_plan(PlanModeState {
        active: true,
        plan: Some("# 新方案 v2\n- 步骤 A".to_string()),
        plan_approved: false,
        revision: 2,
    });
    assert_eq!(state.plan_panel_scroll, 0);
    assert_eq!(state.plan_panel_max_scroll.get(), 0);

    state.plan_panel_scroll = 12;
    state.plan_panel_max_scroll.set(20);
    state.reset_session_scope();
    assert_eq!(state.plan_panel_scroll, 0);
    assert_eq!(state.plan_panel_max_scroll.get(), 0);
}
