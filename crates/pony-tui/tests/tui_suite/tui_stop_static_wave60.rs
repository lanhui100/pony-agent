// wave-60 C9：TUI 停止链路静态契约回归（覆盖全量 TUI 源码，防止局部扫描假绿）。

/// 被 C9 明令禁止的本地伪造终态文案。
const FAKE_TERMINAL_MESSAGE: &str = "已中断本轮生成。";

const TUI_ALL_SOURCES: &[(&str, &str)] = &[
    ("tui.rs", include_str!("../../src/tui.rs")),
    ("state.rs", include_str!("../../src/tui/state.rs")),
    ("runtime_bridge/turn_sink.rs", include_str!("../../src/tui/runtime_bridge/turn_sink.rs")),
    ("runtime_bridge/bootstrap.rs", include_str!("../../src/tui/runtime_bridge/bootstrap.rs")),
    ("runtime_bridge/control_requests.rs", include_str!("../../src/tui/runtime_bridge/control_requests.rs")),
    ("runtime_bridge/session_ops.rs", include_str!("../../src/tui/runtime_bridge/session_ops.rs")),
    ("runtime_bridge/goal_runner.rs", include_str!("../../src/tui/runtime_bridge/goal_runner.rs")),
    ("event_loop/mod.rs", include_str!("../../src/tui/event_loop/mod.rs")),
    ("event_loop/host_events.rs", include_str!("../../src/tui/event_loop/host_events.rs")),
    ("event_loop/keys_modal.rs", include_str!("../../src/tui/event_loop/keys_modal.rs")),
    ("event_loop/slash_dispatch.rs", include_str!("../../src/tui/event_loop/slash_dispatch.rs")),
    ("render/mod.rs", include_str!("../../src/tui/render/mod.rs")),
    ("render/metrics.rs", include_str!("../../src/tui/render/metrics.rs")),
];

const STATE_SOURCE: &str = include_str!("../../src/tui/state.rs");
const METRICS_SOURCE: &str = include_str!("../../src/tui/render/metrics.rs");
const RUNTIME_BRIDGE_SOURCE: &str = include_str!("../../src/tui/runtime_bridge/turn_sink.rs");

fn code_lines_contain(src: &str, needle: &str) -> bool {
    src.lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with("//"))
        .any(|line| line.contains(needle))
}

/// C9（结构级）：按键处理与全部 TUI 源码均不得再打印本地伪造的终态文案。
#[test]
fn c9_source_has_no_locally_fabricated_terminal_message() {
    for (file, src) in TUI_ALL_SOURCES {
        let occurrences = src.matches(FAKE_TERMINAL_MESSAGE).count();
        assert_eq!(
            occurrences, 0,
            "C9：`{file}` 不得再出现「{FAKE_TERMINAL_MESSAGE}」（本地伪造终态）；\
             终态呈现必须由 turn:cancelled 事件驱动，状态行改为「已停止」"
        );
    }
}

/// C9（结构级）：停止两态的呈现文案必须存在于真实非注释代码行中（请求后 / 终态后）。
#[test]
fn c9_source_defines_stopping_and_stopped_labels() {
    let has_stopping =
        code_lines_contain(STATE_SOURCE, "正在停止") || code_lines_contain(METRICS_SOURCE, "正在停止");
    let has_stopped =
        code_lines_contain(STATE_SOURCE, "已停止") || code_lines_contain(METRICS_SOURCE, "已停止");

    assert!(
        has_stopping,
        "C9：TUI 状态/指标代码必须能呈现「正在停止…」（双击 Esc / Ctrl+C 发出停止请求后的状态行）"
    );
    assert!(
        has_stopped,
        "C9：TUI 状态/指标代码必须能呈现「已停止」（收到 turn:cancelled 后的状态行）"
    );
}

/// C9（结构级）：TUI 的 sink 必须消费 `turn:stop_requested` 与 `turn:cancelled`。
#[test]
fn c9_source_handles_stop_requested_and_cancelled_events() {
    let handles_stop_requested = code_lines_contain(RUNTIME_BRIDGE_SOURCE, "turn:stop_requested");
    let handles_cancelled = code_lines_contain(RUNTIME_BRIDGE_SOURCE, "turn:cancelled");

    assert!(
        handles_stop_requested,
        "C9：TUI 事件桥必须消费 `turn:stop_requested`（进入「正在停止…」）"
    );
    assert!(
        handles_cancelled,
        "C9：TUI 事件桥必须消费 `turn:cancelled`（由事件驱动「已停止」终态）"
    );
}
