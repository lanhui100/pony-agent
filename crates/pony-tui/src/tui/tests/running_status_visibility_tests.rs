//! 2026-11-16：正文末尾「进行中」状态行的可见性契约（backlog:B197）。
//!
//! 现场证据：会话 `pa_01a1df2f-8315` 第一轮 16.9 min、35 次工具调用，末段一次 provider
//! follow-up 连续失败（SSE 解码失败 75.5s → 同步兜底 connect 31s → 4×21.2s 超时 → 预算耗尽），
//! 期间界面底部**没有任何进行中反馈**，用户据此判定「会话无故停止」。
//!
//! 三条不变量：
//! 1. 门是「轮次进行中」，不是 `is_streaming`（派发点标志）：goal 续轮等入口在轮次线程内
//!    直接开轮，`is_streaming` 未必为真 ⇒ 以它作门会让整段没有反馈；
//! 2. 工具执行期同样渲染：非折叠态下工具行只随正文滚动可见（长输出会顶出视口），
//!    折叠态（`hide_process`）下完全没有工具行 ⇒ 该行是唯一的过程信号；
//! 3. 终态（就绪 / 完成 / 失败 / 待确认）不渲染：终态由 `status_notice`、消息区与
//!    Ask 面板承载，避免残留一行假「进行中」。
//!
//! 对齐面：deepseek harness 的 `RunningStatus` 在整个运行期恒显并带 1s 实时耗时。

use super::*;

fn state_in(mode: RuntimeMode) -> TuiState {
    let mut state = TuiState::default();
    state.transition_runtime_mode(mode);
    state.turn_started_at = Some(std::time::Instant::now());
    state
}

/// 现场回归：工具执行期且过程可见（默认 `hide_process=false`）必须有进行中状态行。
#[test]
fn tool_execution_keeps_running_status_visible() {
    let mut state = state_in(RuntimeMode::ExecutingTool("Run".to_string()));
    state.is_streaming = true;
    assert!(
        !state.hide_process,
        "前提：默认过程可见，工具行随正文滚动 —— 正是「工具行被顶出视口」场景"
    );

    assert!(
        should_render_running_status(&state),
        "工具执行期不得整行抑制：长工具调用期间这是底部唯一的进行中信号"
    );
    let (text, _tone) = status_word_base(&state);
    assert!(
        text.starts_with("运行中 · ") && text.contains("Run"),
        "工具执行期状态词必须以「运行中 · 」开头并点名在跑什么，实际 = {text:?}"
    );
}

/// 折叠态（过程隐藏）不得因工具执行而丢失进行中反馈。
#[test]
fn collapsed_process_keeps_running_status_visible() {
    let mut state = state_in(RuntimeMode::ExecutingTool("Run".to_string()));
    state.hide_process = true;

    assert!(
        should_render_running_status(&state),
        "折叠态下完全没有工具行，状态行是唯一过程信号"
    );
}

/// 思考 / 生成 / 连接三态在运行期恒显（长静默 = 仍在跑，不是停止）。
#[test]
fn in_flight_modes_keep_running_status_visible() {
    for mode in [
        RuntimeMode::Connecting,
        RuntimeMode::Thinking,
        RuntimeMode::Responding,
    ] {
        let state = state_in(mode.clone());
        assert!(
            should_render_running_status(&state),
            "进行中态 {mode:?} 必须渲染状态行"
        );
    }
}

/// 门不依赖 `is_streaming`：goal 自动续轮在轮次线程内直接开轮。
#[test]
fn gate_does_not_depend_on_is_streaming() {
    let mut state = state_in(RuntimeMode::Thinking);
    state.is_streaming = false;

    assert!(
        should_render_running_status(&state),
        "`is_streaming` 只是派发点标志，不得当作渲染门"
    );
}

/// 终态不渲染：避免「完成/失败/待确认」时残留一行进行中。
#[test]
fn terminal_modes_hide_running_status() {
    for mode in [
        RuntimeMode::Ready,
        RuntimeMode::Completed,
        RuntimeMode::Failed("失败摘要".to_string()),
        RuntimeMode::WaitingApproval,
    ] {
        let state = state_in(mode.clone());
        assert!(
            !should_render_running_status(&state),
            "终态 {mode:?} 不得渲染进行中状态行"
        );
    }
}

/// 重试进度与停止请求是「用户此刻唯一关心的事实」：独立于运行态强制可见。
#[test]
fn retry_and_stopping_force_visible() {
    let mut retrying = state_in(RuntimeMode::Ready);
    retrying.note_provider_retry(2, 5);
    assert!(
        should_render_running_status(&retrying),
        "重试进度必须可见（此时模型并未在产出）"
    );

    let mut stopping = state_in(RuntimeMode::Ready);
    stopping.stopping_turn_id = Some("turn-x".to_string());
    assert!(
        should_render_running_status(&stopping),
        "停止请求受理后必须可见「正在停止…」"
    );
}

/// 时钟驱动门必须与渲染门同源：`is_streaming=false` 的续轮入口也要走节拍。
///
/// 只修渲染门的反例：行画出来了，但 `spinner_tick`/`elapsed_label` 不再刷新 ——
/// 用户看到的是「17 分钟前开始、秒数不动」的一行，与没有这一行同样被读成卡死。
#[test]
fn running_clock_drives_without_is_streaming() {
    let mut state = state_in(RuntimeMode::Thinking);
    state.is_streaming = false;
    assert!(
        should_drive_running_clock(&state, false),
        "续轮入口未置 is_streaming 时，计时/动效仍必须走帧节拍"
    );
}

/// 工具执行期同样要驱动计时：非折叠态且无流式时，秒数不得停在进入工具的那一刻。
#[test]
fn running_clock_drives_during_tool_execution_without_streaming() {
    let mut state = state_in(RuntimeMode::ExecutingTool("Run".to_string()));
    state.is_streaming = false;
    assert!(!state.hide_process, "前提：默认过程可见");
    assert!(
        should_drive_running_clock(&state, false),
        "长工具调用期间即使没有流式增量，已耗时也必须继续走"
    );
}

/// 终态不再走节拍：不制造假进行中，也不为空转做全屏重绘。
#[test]
fn running_clock_idles_in_terminal_modes() {
    for mode in [
        RuntimeMode::Ready,
        RuntimeMode::Completed,
        RuntimeMode::Failed("失败摘要".to_string()),
        RuntimeMode::WaitingApproval,
    ] {
        let state = state_in(mode.clone());
        assert!(
            !should_drive_running_clock(&state, false),
            "终态 {mode:?} 不得继续驱动运行期节拍"
        );
    }
}

/// Ask 等待期独立驱动（与运行态无关的既有低频呼吸）。
#[test]
fn running_clock_drives_while_awaiting_answer() {
    let state = state_in(RuntimeMode::Ready);
    assert!(
        should_drive_running_clock(&state, true),
        "问答等待期的呼吸提醒不得被运行态门吞掉"
    );
}

/// 空闲态只要存在运行中后台作业，时钟门必须开启以驱动底栏 `◈` ↔ `◇` 低频呼吸；
/// 若只有失败/完成作业则保持静止，不空转重绘。
#[test]
fn running_clock_drives_while_background_job_is_running() {
    let mut state = state_in(RuntimeMode::Ready);
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: "bg-1".to_string(),
            command: "sleep 10".to_string(),
            description: None,
            status: jobs_panel::JobStatus::Running,
            started_at: 0,
            ended_at: None,
        }],
    });
    assert!(
        should_drive_running_clock(&state, false),
        "主对话空闲但存在运行中后台作业时，必须驱动低频呼吸节拍"
    );

    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: "bg-2".to_string(),
            command: "false".to_string(),
            description: None,
            status: jobs_panel::JobStatus::Failed,
            started_at: 0,
            ended_at: None,
        }],
    });
    assert!(
        !should_drive_running_clock(&state, false),
        "仅有失败后台作业时不得空转驱动节拍"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// B218：状态行生命周期门 + 合成纯函数（本段为新增验收，不得改动上方 B197 已冻结用例）
//
// 红线：`should_render_running_status` 与「生命周期」必须同源（唯一门），渲染文案由
// `compose_running_status_text` 单点合成 —— 杜绝「门开了但文案为空」「终态残留进行中」
// 「折叠态丢工具名」三类复发。时间不取自真实时钟：已耗时一律由调用方注入字符串。
// ─────────────────────────────────────────────────────────────────────────────

/// 只经由公开的状态迁移入口进入运行态；不写 `turn_started_at`，避免用例依赖真实时钟。
fn b218_state_in(mode: RuntimeMode) -> TuiState {
    let mut state = TuiState::default();
    state.transition_runtime_mode(mode);
    state
}

/// 运行态模式下「生产侧同一状态词真源」产出的状态词（与渲染点同源，不自造文案）。
fn b218_word(state: &TuiState) -> String {
    status_word_base(state).0
}

/// 现场回归（B218 主症）：工具执行期、非折叠、`is_streaming=false` 且**无任何事件流入**时，
/// 状态行必须是可渲染的非空文本，且逐字点名工具与已耗时。
#[test]
fn b218_tool_execution_line_non_empty_with_elapsed() {
    // Arrange：只进入工具执行态，不投递任何 UI 事件、不置 is_streaming。
    let mut state = b218_state_in(RuntimeMode::ExecutingTool("Bash".to_string()));
    state.is_streaming = false;
    assert!(
        !state.hide_process,
        "前提：默认过程可见（工具行随正文滚动，这正是长输出顶出视口的现场）"
    );
    let word = b218_word(&state);

    // Act
    let text = compose_running_status_text(&state, &word, "1m20s").expect(
        "轮次进行中（ExecutingTool）必须合成状态行：返回 None 就等于整段工具执行期零反馈",
    );

    // Assert
    assert!(!text.trim().is_empty(), "状态行不得为空白，实际 = {text:?}");
    assert!(
        text.contains("Bash"),
        "状态行必须点名正在执行的工具，实际 = {text:?}"
    );
    assert!(
        text.contains("1m20s"),
        "elapsed 非空时必须逐字出现在状态行，实际 = {text:?}"
    );
    assert!(
        should_render_running_status(&state),
        "工具执行期渲染门必须为开，否则纯函数算得出、渲染点却不画"
    );
}

/// 反向门禁：`is_streaming` 不是生命周期门。非流式续轮入口（goal 自动续轮）同样要有
/// 状态行与逐字耗时，防止「以 is_streaming 当门」的缺陷换个入口复发。
#[test]
fn b218_non_streaming_continuation_keeps_line() {
    // Arrange
    let mut state = b218_state_in(RuntimeMode::Thinking);
    state.is_streaming = false;
    let word = b218_word(&state);

    // Act
    let text = compose_running_status_text(&state, &word, "5s")
        .expect("思考期即便没有流式增量，轮次仍在进行中，状态行不得缺席");

    // Assert
    assert!(!text.trim().is_empty(), "状态行不得为空白，实际 = {text:?}");
    assert!(
        text.contains("5s"),
        "非流式续轮也必须带上已耗时（秒数定格会被读成卡死），实际 = {text:?}"
    );
    assert!(
        should_render_running_status(&state),
        "非流式续轮的渲染门必须为开"
    );
}

/// 折叠态（`hide_process=true`）没有任何工具行，状态行是唯一过程信号：不得因折叠而丢工具名。
#[test]
fn b218_collapsed_process_keeps_tool_line() {
    // Arrange
    let mut state = b218_state_in(RuntimeMode::ExecutingTool("Bash".to_string()));
    state.hide_process = true;
    state.is_streaming = false;
    assert!(state.hide_process, "前提：折叠态下工具行整块不渲染");
    let word = b218_word(&state);

    // Act
    let text = compose_running_status_text(&state, &word, "2s")
        .expect("折叠态必须合成状态行：此时界面没有其他过程信号");

    // Assert
    assert!(!text.trim().is_empty(), "状态行不得为空白，实际 = {text:?}");
    assert!(
        text.contains("Bash"),
        "折叠态状态行必须点名工具（否则用户只看到一句无内容的副词），实际 = {text:?}"
    );
}

/// 终态四态一律不合成、不渲染：终态由 status_notice / 消息区 / Ask 面板承载。
#[test]
fn b218_terminal_lifecycle_hides_line() {
    for mode in [
        RuntimeMode::Ready,
        RuntimeMode::Completed,
        RuntimeMode::Failed("x".to_string()),
        RuntimeMode::WaitingApproval,
    ] {
        // Arrange
        let state = b218_state_in(mode.clone());
        let word = "处理中";

        // Act
        let text = compose_running_status_text(&state, word, "3s");

        // Assert
        assert_eq!(
            text,
            None,
            "终态 {mode:?} 不得合成进行中状态行（否则残留一行假「进行中」）"
        );
        assert!(
            !should_render_running_status(&state),
            "终态 {mode:?} 渲染门必须为关"
        );
    }
}

/// 门与生命周期同源：运行态 ⇒ Running + 门开；终态 ⇒ Terminal + 门关。
///
/// 两套口径分家时会出现「门按 A 判、文案按 B 判」——本用例逐态钉住两边同源。
#[test]
fn b218_turn_lifecycle_matches_gate() {
    for mode in [
        RuntimeMode::Connecting,
        RuntimeMode::Thinking,
        RuntimeMode::Responding,
        RuntimeMode::ExecutingTool("Bash".to_string()),
    ] {
        let state = b218_state_in(mode.clone());
        assert!(
            matches!(turn_lifecycle(&state), TurnLifecycle::Running),
            "运行态 {mode:?} 的生命周期必须是 Running"
        );
        assert!(
            should_render_running_status(&state),
            "运行态 {mode:?} 的渲染门必须与 Running 同源为开"
        );
    }

    for mode in [
        RuntimeMode::Ready,
        RuntimeMode::Completed,
        RuntimeMode::Failed("x".to_string()),
        RuntimeMode::WaitingApproval,
    ] {
        let state = b218_state_in(mode.clone());
        assert!(
            matches!(turn_lifecycle(&state), TurnLifecycle::Terminal),
            "终态 {mode:?} 的生命周期必须是 Terminal"
        );
        assert!(
            !should_render_running_status(&state),
            "终态 {mode:?} 的渲染门必须与 Terminal 同源为关"
        );
    }
}

/// `word` 为空白时必须回落非空占位：空词不得把整行变成一串空白（视觉等价于没有状态行）。
#[test]
fn b218_blank_word_falls_back_to_placeholder() {
    // Arrange：轮次进行中（门开），但调用方这次拿到的状态词是空白。
    let state = b218_state_in(RuntimeMode::Thinking);
    assert!(
        should_render_running_status(&state),
        "前提：思考期渲染门为开，空白状态词必须由合成纯函数兜住"
    );

    // Act
    let text = compose_running_status_text(&state, "   ", "")
        .expect("运行态即便入参全空也必须给出占位状态行");

    // Assert
    assert!(
        !text.trim().is_empty(),
        "word 为空白时不得产出空白行，实际 = {text:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// B231：等待首字节的用户可见文案（`status_dwell` 的 `UpstreamIdle` + 状态词）
//
// 现场：请求已发出、上游尚无任何增量时，状态行显示「思考中 45s · 仍在等待上游首字节…
// （已静默 40s）」——「上游 / 首字节 / 静默秒数」是工程细节，用户只想知道「在等」。
// 本段钉住三件事：等待窗口内状态词 = 「等待响应中…」、状态行不含任何工程细节、
// 窗口只由真实事件（请求已发出 / 增量 / 工具执行 / 收口）推进，不伪造等待态。
// ─────────────────────────────────────────────────────────────────────────────

/// 等待窗口内状态词必须是等待态（而不是「思考中」或任何上游/首字节措辞）。
#[test]
fn b231_waiting_word_when_awaiting_first_byte() {
    // Arrange：本轮进行中 + 真实「请求已发出」事件。
    let mut state = state_in(RuntimeMode::Thinking);
    state.upstream_idle.note_request_sent();
    assert!(
        state.upstream_idle.awaiting_first_byte(),
        "前提：请求已发出且尚无增量 ⇒ 必须处于等待窗口"
    );

    // Act
    let (word, tone) = status_word_base(&state);

    // Assert
    assert_eq!(
        word, "等待响应中…",
        "等待首字节只呈现「在等」这一事实，实际 = {word:?}"
    );
    assert_eq!(tone, StatusTone::Muted, "等待态是中性信息色，不是告警");
}

/// 状态行（状态词 + 耗时）不得出现任何工程细节：上游 / 首字节 / 静默 / token。
#[test]
fn b231_status_line_has_no_engineering_details() {
    // Arrange
    let mut state = state_in(RuntimeMode::Thinking);
    state.upstream_idle.note_request_sent();

    // Act
    let (word, _) = status_word_base(&state);
    let text = compose_running_status_text(&state, &word, "12s").expect("运行态必须给出状态行");

    // Assert：等待词 + 耗时，且无工程附注。
    assert!(text.contains("等待响应中"), "实际 = {text:?}");
    assert!(text.contains("12s"), "等待时长仍由既有耗时承担，实际 = {text:?}");
    for banned in ["上游", "首字节", "静默", "token", "TTFT"] {
        assert!(
            !text.contains(banned),
            "状态行不得含工程细节 {banned:?}，实际 = {text:?}"
        );
    }
}

/// 首个增量即退出等待窗口：状态词回到本轮真实进度，不残留等待词。
#[test]
fn b231_first_delta_leaves_waiting_window() {
    // Arrange
    let mut state = state_in(RuntimeMode::Thinking);
    state.upstream_idle.note_request_sent();

    // Act
    state.upstream_idle.note_delta();

    // Assert
    assert!(
        !state.upstream_idle.awaiting_first_byte(),
        "已有增量 ⇒ 不得仍判为等待首字节"
    );
    let (word, _) = status_word_base(&state);
    assert_ne!(
        word, "等待响应中…",
        "首增量后必须回到真实进度词，实际 = {word:?}"
    );
}

/// 窗口只由真实事件推进：无事件不伪造等待态，工具执行期与收口必须退出窗口。
#[test]
fn b231_waiting_window_is_event_driven() {
    // Assert 1：无 `calling_model` 事件 ⇒ 不在等待窗口，状态词保持既有进度词。
    let mut state = state_in(RuntimeMode::Thinking);
    assert!(
        !state.upstream_idle.awaiting_first_byte(),
        "无真实事件时不得伪造等待态"
    );
    let (word, _) = status_word_base(&state);
    assert_ne!(word, "等待响应中…", "无事件时实际 = {word:?}");

    // Assert 2：工具执行期不等待上游 ⇒ 窗口退出，状态词点名工具。
    state.upstream_idle.note_request_sent();
    state.transition_runtime_mode(RuntimeMode::ExecutingTool("Run".to_string()));
    state.upstream_idle.reset();
    assert!(
        !state.upstream_idle.awaiting_first_byte(),
        "工具执行期不得残留等待态"
    );

    // Assert 3：复位（轮次边界 / 终态 / 换会话共用同一入口）后窗口必须关闭。
    state.upstream_idle.note_request_sent();
    state.upstream_idle.reset();
    assert!(
        !state.upstream_idle.awaiting_first_byte(),
        "reset 后不得残留等待态"
    );
}

// ── B198：followup 阶段位（断流→首次同步→本地兜底）──────────────────────────

/// 阶段位必须让生命周期保持 Running：即使 `runtime_mode` 已回终态（Ready/Completed），
/// 只要兜底链路还在跑，底部就必须有进行中反馈——这是 B198 现场的直接回归。
#[test]
fn b198_phase_keeps_running_status_visible() {
    use pony_agent_core::agent::retry::ProviderPhase;

    let mut state = state_in(RuntimeMode::Ready);
    assert!(
        !should_render_running_status(&state),
        "前提：无任何在途信号时终态不渲染进行中行"
    );

    state.note_provider_phase(ProviderPhase::SyncAttempt { attempt: 1 });

    assert!(
        should_render_running_status(&state),
        "首次同步兜底尝试没有重试计数，阶段位是唯一在途信号"
    );
    let (text, _tone) = status_word_base(&state);
    assert!(
        text.contains("重试中") && text.contains('1'),
        "状态词必须点名阶段与真实尝试序号，实际 = {text:?}"
    );
}

/// 三阶段文案互不混淆，且「本地兜底」是可识别的降级收尾（不是正常生成）。
#[test]
fn b198_phase_texts_are_distinguishable() {
    use pony_agent_core::agent::retry::ProviderPhase;

    let mut state = state_in(RuntimeMode::Responding);
    state.note_provider_phase(ProviderPhase::StreamFallback);
    let (stream, _) = status_word_base(&state);

    state.note_provider_phase(ProviderPhase::LocalFallback);
    let (local, tone) = status_word_base(&state);

    // B254 契约变更：三阶段文案改为朴素短语（禁用「兜底/SSE/同步」等技术词），
    // 仍要求可区分且降级收尾带警示色。
    assert!(stream.contains("重试中"), "实际 = {stream:?}");
    assert!(local.contains("未能完成"), "实际 = {local:?}");
    assert_ne!(stream, local, "过程中断与降级收尾必须可区分");
    assert!(
        matches!(tone, StatusTone::Warn),
        "降级收尾必须用警示色，不得读成正常输出"
    );
}

/// 重试计数比阶段更精确 ⇒ 同时存在时以计数为准；二者生命周期同源，一起清空。
#[test]
fn b198_retry_outranks_phase_and_both_clear_together() {
    use pony_agent_core::agent::retry::ProviderPhase;

    let mut state = state_in(RuntimeMode::Responding);
    state.note_provider_retry(2, 5);
    state.note_provider_phase(ProviderPhase::SyncAttempt { attempt: 2 });

    let (text, _tone) = status_word_base(&state);
    assert!(
        text.contains("正在重试"),
        "重试计数在场时必须优先显示真实进度，实际 = {text:?}"
    );

    state.clear_provider_retry();
    assert!(state.provider_phase.is_none(), "阶段位必须与重试位一并摘除");
    let (after, _tone) = status_word_base(&state);
    assert!(
        !after.contains("正在重试") && !after.contains("重试中"),
        "两处都清空后不得残留进度文案，实际 = {after:?}"
    );
}

/// 折叠态下「思考中」与「等待响应中…」不得追加「N 个工具」后缀。
#[test]
fn thinking_and_waiting_status_omit_tool_count() {
    // 1. 思考中 + 已有工具调用记录 ⇒ 只显示「思考中」
    let mut thinking = state_in(RuntimeMode::Thinking);
    thinking.hide_process = true;
    thinking.tool_activity.record_call("读取 · Cargo.toml");
    thinking.tool_activity.complete("读取 · Cargo.toml");
    let candidate = status_line_candidate(&thinking, 120);
    assert_eq!(candidate.text, "思考中");
    assert!(!candidate.text.contains("个工具"));

    // 2. 等待响应中（即便 runtime_mode 为 Responding 且有工具记录）⇒ 只显示「等待响应中…」
    let mut waiting = state_in(RuntimeMode::Responding);
    waiting.hide_process = true;
    waiting.upstream_idle.note_request_sent();
    waiting.tool_activity.record_call("读取 · Cargo.toml");
    waiting.tool_activity.complete("读取 · Cargo.toml");
    let candidate = status_line_candidate(&waiting, 120);
    assert_eq!(candidate.text, "等待响应中…");
    assert!(!candidate.text.contains("个工具"));

    // 3. 生成中（非等待态）仍保留工具活动摘要
    waiting.upstream_idle.note_delta();
    let candidate = status_line_candidate(&waiting, 120);
    assert!(
        candidate.text.contains("生成中") && candidate.text.contains("1 个工具"),
        "生成期应保留工具活动，实际 = {:?}",
        candidate.text
    );
}

/// 状态行盲文使用 4 点高旋转帧，与工具行弧光 loading 区分视觉层级。
#[test]
fn status_line_uses_four_dot_braille_distinct_from_tool_loading() {
    let exec_mode = RuntimeMode::ExecutingTool("Run".to_string());
    for tick in 0..scroll_motion::AGENT_RUNNING_FRAMES.len() {
        let expected = scroll_motion::AGENT_RUNNING_FRAMES[tick];
        assert_eq!(
            mode_status_icon(&RuntimeMode::Responding, tick),
            expected,
            "生成期状态行应使用 4 点高盲文帧"
        );
        assert_eq!(
            mode_status_icon(&exec_mode, tick),
            expected,
            "工具执行期状态行应使用 4 点高盲文帧"
        );
        assert_ne!(
            executing_tool_frame(tick),
            expected,
            "消息流中工具行保留弧光 loading，不得与状态行盲文撞形"
        );
    }
}

/// 从 ratatui `Buffer` 提取可读行（跳过宽字符续格，避免 CJK 字间出现伪空格）。
fn buffer_rows(buf: &ratatui::buffer::Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            let mut row = String::new();
            let mut skip_next = false;
            for x in 0..buf.area.width {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                row.push_str(sym);
                if crate::tui::str_width(sym) >= 2 {
                    skip_next = true;
                }
            }
            row
        })
        .collect()
}

/// 真实 `ui()` 渲染到 ratatui Buffer：同帧中末条运行中工具行保留弧光 loading，
/// 底部状态行使用 4 点高盲文 + 「运行中 · ...」 + 耗时，互不撞形。
#[test]
fn rendered_frame_separates_tool_arc_loading_and_status_four_dot_braille() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut state = state_in(RuntimeMode::ExecutingTool("读取文件".to_string()));
    state.hide_process = false;
    state.is_streaming = true;
    state.spinner_tick = 2;
    state.add_user_message("检查配置");
    state.add_tool_event(true, "读取文件 · Cargo.toml");

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|f| crate::tui::ui(f, &mut state))
        .expect("draw frame");

    let rows = buffer_rows(terminal.backend().buffer());
    let tool_glyph = executing_tool_frame(state.spinner_tick);
    let status_glyph = scroll_motion::AGENT_RUNNING_FRAMES[state.spinner_tick];

    let tool_row = rows
        .iter()
        .find(|row| row.contains("读取文件 · Cargo.toml"))
        .unwrap_or_else(|| panic!("未找到运行中工具行，屏幕 = {rows:#?}"));
    assert!(
        tool_row.contains(tool_glyph),
        "末条工具行必须保留弧光 loading `{tool_glyph}`，实际行 = {tool_row:?}"
    );
    assert!(
        !tool_row.contains(status_glyph),
        "工具行不得使用状态行盲文 `{status_glyph}`，实际行 = {tool_row:?}"
    );

    let status_row = rows
        .iter()
        .find(|row| row.contains("运行中 · 读取文件"))
        .unwrap_or_else(|| panic!("未找到底部状态行，屏幕 = {rows:#?}"));
    assert!(
        status_row.contains(status_glyph),
        "底部状态行必须使用 4 点高盲文 `{status_glyph}`，实际行 = {status_row:?}"
    );
    assert!(
        status_row.contains("秒"),
        "底部状态行必须携带实时耗时，实际行 = {status_row:?}"
    );
}

/// 边界覆盖：Run 中文名「运行」消重、空工具名、多行描述、以及窄终端截断不残留悬空 `·`。
#[test]
fn running_tool_status_handles_tautology_empty_multiline_and_narrow_width() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    // 1. Run 工具中文名叠词消重
    assert_eq!(
        crate::tui::status_dwell::format_running_tool_status("运行 · git status"),
        "运行中 · git status"
    );
    assert_eq!(
        crate::tui::status_dwell::format_running_tool_status("运行"),
        "运行中 · 命令"
    );

    // 2. 空串与多行输入规范化
    assert_eq!(
        crate::tui::status_dwell::format_running_tool_status("   \n\r  "),
        "运行中"
    );
    assert_eq!(
        crate::tui::status_dwell::format_running_tool_status("shell · echo hi\nsecond line"),
        "运行中 · shell · echo hi second line"
    );

    // 3. 窄终端（24x10）折叠态与非折叠态均不得产出悬空 `"运行中 ·"`
    for hide_process in [false, true] {
        let mut state = state_in(RuntimeMode::ExecutingTool("shell".to_string()));
        state.hide_process = hide_process;
        state.is_streaming = true;
        state.add_user_message("hi");
        state.add_tool_event(true, "shell · cargo test --workspace");
        state.tool_activity.record_call("shell · cargo test --workspace");

        let backend = TestBackend::new(24, 10);
        let mut terminal = Terminal::new(backend).expect("create narrow terminal");
        terminal
            .draw(|f| crate::tui::ui(f, &mut state))
            .expect("draw narrow frame");

        let screen_text = buffer_rows(terminal.backend().buffer()).join("\n");
        assert!(
            !screen_text.contains("运行中 ·  "),
            "窄终端 (hide_process={hide_process}) 不得出现悬空分隔符 `运行中 ·  `，屏幕 =\n{screen_text}"
        );
    }
}


#[test]
fn waiting_response_status_uses_four_dot_braille_and_settlement_system_row_has_no_leading_dot() {
    // 1. 「等待响应中…」在 Thinking/Connecting 模式下也必须使用 4 点高盲文动效帧
    let mut state = state_in(RuntimeMode::Thinking);
    state.spinner_tick = 2;
    state.upstream_idle.note_request_sent();
    state.push_subagent_settled_notice("✓\u{fe0e} 子智能体「代码审查」任务完成，已报告 lead");
    state.push_subagent_settled_notice("✘ 队友「reviewer」任务失败，已报告 lead");

    let backend = ratatui::backend::TestBackend::new(100, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal.draw(|f| ui(f, &mut state)).expect("渲染界面");
    let rows = buffer_rows(terminal.backend().buffer());

    let waiting_row = rows
        .iter()
        .find(|r| r.contains("等待响应中"))
        .unwrap_or_else(|| panic!("未找到等待响应中状态行：{rows:#?}"));
    let expected_braille = scroll_motion::AGENT_RUNNING_FRAMES[2];
    assert!(
        waiting_row.contains(expected_braille),
        "等待响应中前缀必须使用 4 点高盲文帧 {expected_braille}，实际 = {waiting_row:?}"
    );

    let done_row = rows
        .iter()
        .find(|r| r.contains("子智能体「代码审查」任务完成，已报告 lead"))
        .unwrap_or_else(|| panic!("未找到子智能体完成消息行：{rows:#?}"));
    assert!(
        !done_row.contains("· ✓") && !done_row.contains("·✓"),
        "消息线中子智能体完成条目状态图标前不得有额外的点：{done_row:?}"
    );
    assert!(
        done_row.trim_start().starts_with('✓'),
        "状态图标应直接位于行首：{done_row:?}"
    );

    let fail_row = rows
        .iter()
        .find(|r| r.contains("队友「reviewer」任务失败，已报告 lead"))
        .unwrap_or_else(|| panic!("未找到队友失败消息行：{rows:#?}"));
    assert!(
        !fail_row.contains("✘ ✘"),
        "失败结算条目不得重复渲染双 ✘ 图标：{fail_row:?}"
    );
}

#[test]
fn settlement_system_row_color_alignment_and_stopping_status_guard() {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    // 1. 完成条目即使标题含「失败」，正文不得被关键词表误染红；超时条目必须整行危险色；
    //    旧格式 `⏳ ` 必须归一化为单宽 `‖` 且普通系统消息保留 `· ` 前缀。
    let mut state = state_in(RuntimeMode::Connecting);
    state.spinner_tick = 3;
    state.upstream_idle.note_request_sent();
    state.push_subagent_settled_notice("✓\u{fe0e} 子智能体「排查登录失败原因」任务完成，已报告 lead");
    state.push_subagent_settled_notice("✘ 队友「单测验证」任务超时，已报告 lead");
    state.push_subagent_settled_notice("⏳ 队友「部署审批」等待你的审批");
    state.push_subagent_settled_notice("普通系统提示");

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal.draw(|f| ui(f, &mut state)).expect("draw frame");
    let buf = terminal.backend().buffer();
    let rows = buffer_rows(buf);

    // Connecting 模式显示「等待响应中…」使用 4 点高盲文
    let waiting_row = rows
        .iter()
        .find(|r| r.contains("等待响应中"))
        .unwrap_or_else(|| panic!("未找到等待响应中行：{rows:#?}"));
    assert!(
        waiting_row.contains(scroll_motion::AGENT_RUNNING_FRAMES[3]),
        "Connecting 模式下等待响应中必须使用 4 点高盲文：{waiting_row:?}"
    );

    // 完成条目含「失败」但正文颜色不得为 DANGER
    let done_y = rows
        .iter()
        .position(|r| r.contains("排查登录失败原因"))
        .expect("应找到完成条目");
    let done_text_x = (0..buf.area.width)
        .find(|&x| buf[(x, done_y as u16)].symbol() == "子")
        .expect("应找到正文首字");
    assert_ne!(
        buf[(done_text_x, done_y as u16)].fg,
        crate::tui::theme::DANGER,
        "已完成条目即使描述含「失败」也不得染成错误红"
    );

    // 超时条目正文必须为 DANGER
    let timeout_y = rows
        .iter()
        .position(|r| r.contains("任务超时，已报告 lead"))
        .expect("应找到超时条目");
    let timeout_text_x = (0..buf.area.width)
        .find(|&x| buf[(x, timeout_y as u16)].symbol() == "队")
        .expect("应找到超时正文首字");
    assert_eq!(
        buf[(timeout_text_x, timeout_y as u16)].fg,
        crate::tui::theme::DANGER,
        "超时失败条目正文应使用危险色"
    );

    // 旧格式 `⏳ ` 归一化为 `‖` 且无 `⏳` 残留
    let appr_row = rows
        .iter()
        .find(|r| r.contains("部署审批"))
        .expect("应找到审批条目");
    assert!(appr_row.trim_start().starts_with('‖'), "应归一化为 ‖：{appr_row:?}");
    assert!(!appr_row.contains('⏳'), "不得残留宽字符 ⏳：{appr_row:?}");

    // 普通系统消息仍保留 `· ` 前缀
    let plain_row = rows
        .iter()
        .find(|r| r.contains("普通系统提示"))
        .expect("应找到普通系统消息");
    assert!(plain_row.trim_start().starts_with("· "), "普通系统消息应保留 `· `：{plain_row:?}");

    // 2. 等待首字节期间用户点停止（正在停止…）不得误用 4 点高盲文
    let mut stopping = state_in(RuntimeMode::Thinking);
    stopping.spinner_tick = 1;
    stopping.upstream_idle.note_request_sent();
    stopping.add_user_message("hi");
    stopping.stopping_turn_id = Some("turn-stop-1".to_string());
    let backend2 = TestBackend::new(100, 24);
    let mut terminal2 = Terminal::new(backend2).expect("create test terminal");
    terminal2.draw(|f| ui(f, &mut stopping)).expect("draw frame");
    let rows2 = buffer_rows(terminal2.backend().buffer());
    let stop_row = rows2
        .iter()
        .find(|r| r.contains("正在停止"))
        .unwrap_or_else(|| panic!("未找到正在停止行：{rows2:#?}"));
    assert!(
        !stop_row.contains(scroll_motion::AGENT_RUNNING_FRAMES[1]),
        "正在停止态不得因 awaiting_first_byte 误用 4 点盲文：{stop_row:?}"
    );
}
