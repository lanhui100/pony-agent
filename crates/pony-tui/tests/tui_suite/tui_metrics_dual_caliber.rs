//! 2027-01-01 用户口径回归：TUI header 指标 = **末次模型调用 hop** 口径。
//!
//! 契约（ADR `.agents/notes/implemented/bug-fix/2027-01-01-tui-header-metrics-hop.md`）：
//! - `↑in ↓out` 数值 token 段已移除（不再上 header）；
//! - `缓存 x.x%` = **末次接口返回**的缓存命中率（`TurnMetricsSnapshot::cache_hit_ratio`，
//!   官方 `cache_hit_input_tokens / context_input_tokens` 同源），一位小数；
//!   快照缺席（旧事件 / 恢复会话）才用**同一 hop** 的命中 / 输入计算兜底；
//!   快照在但无值不展示（未知 ≠ 0%）；
//! - `上下文 [bar] y%` = **末次模型调用 hop 返回的输入** / 模型上下文窗口；12 格进度条
//!   （向下取整，部分占用绝不满格）+ 百分比；
//! - 轮首沿用上一轮末值（不抖动），新快照到达即刷新；右上角不显示「（上轮）」标注。
//!
//! 取行口径：ADR 0078 起指标簇在 header(row 0)；底面最后一行只承载模型身份。

use pony_tui as tui;

use pony_agent_core::agent::metrics_snapshot::{build_turn_metrics_snapshot, TurnMetricsSnapshot};
use pony_agent_core::agent::telemetry::{ProviderCallCacheRecord, ProviderRequestKind};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;

fn screen(state: &mut tui::TuiState, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| tui::ui(f, state)).unwrap();
    terminal.backend().buffer().clone()
}

fn disp_width(ch: char) -> usize {
    let cp = ch as u32;
    let wide = matches!(cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD);
    if wide {
        2
    } else {
        1
    }
}

fn row_text(buf: &Buffer, y: u16) -> String {
    let mut out = String::new();
    let mut skip_placeholder = false;
    for x in 0..buf.area.width {
        if skip_placeholder {
            skip_placeholder = false;
            continue;
        }
        let sym = buf[(x, y)].symbol();
        out.push_str(sym);
        let ch = sym.chars().next().unwrap_or(' ');
        if disp_width(ch) == 2 {
            skip_placeholder = true;
        }
    }
    out
}

fn header_row(state: &mut tui::TuiState) -> String {
    let buf = screen(state, 110, 30);
    row_text(&buf, 0)
}

/// 一轮快照夹具：per-call 段 + 轮级 Σ 段（header 只吃 per-call，会话台账只吃 Σ 段）。
fn turn_snapshot(
    current_context: u64,
    turn_context: u64,
    turn_cache: u64,
    turn_output: u64,
    cache_ratio: Option<f64>,
) -> TurnMetricsSnapshot {
    TurnMetricsSnapshot {
        context_input_tokens: Some(current_context),
        context_window_tokens: Some(100_000),
        context_ratio: Some(current_context as f64 / 100_000.0),
        cache_hit_ratio: cache_ratio,
        output_tokens: Some(turn_output),
        turn_output_tokens: turn_output,
        turn_context_input_tokens: turn_context,
        turn_cache_hit_input_tokens: turn_cache,
        turn_calls: 1,
        turn_calls_with_cache: u32::from(turn_cache > 0),
        provider: "fixture-provider".to_string(),
        model: "fixture-model-unpriced".to_string(),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// P0-1：输入输出 token 段移除；缓存 + 上下文按 hop 口径渲染
// ---------------------------------------------------------------------------
#[test]
fn header_never_shows_input_output_token_counts() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(20_000, 20_000, 8_000, 500, Some(0.4)));

    let header = header_row(&mut state);
    assert!(
        !header.contains('↑') && !header.contains('↓'),
        "输入/输出 token 段必须已移除，实际 {header:?}"
    );
    assert!(
        header.contains("缓存 40.0%"),
        "缓存段必须来自快照 cache_hit_ratio 且一位小数，实际 {header:?}"
    );
    assert!(
        header.contains("上下文 ▬▬⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯ 20%"),
        "上下文 = hop 输入 20000 / 窗口 100000 = 20%，12 格条向下取整 2 格，实际 {header:?}"
    );
}

// ---------------------------------------------------------------------------
// P0-2：缓存段是**末次调用（hop）**命中率，不是会话累计
// ---------------------------------------------------------------------------
#[test]
fn cache_segment_uses_last_hop_ratio_with_one_decimal() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(10_000, 10_000, 8_000, 100, Some(0.8)));
    state.begin_turn_usage();
    // 第 2 轮单次比 0.05；会话累计会是 8500/20000 = 42.5%，header 不得显示它。
    state.apply_live_metrics(turn_snapshot(10_000, 10_000, 500, 100, Some(0.05)));

    let header = header_row(&mut state);
    assert!(
        header.contains("缓存 5.0%"),
        "缓存段必须是末次 hop 比 0.05 ⇒ 5.0%（一位小数），实际 {header:?}"
    );
    for banned in ["缓存 43.0%", "缓存 42.5%", "缓存 43%"] {
        assert!(
            !header.contains(banned),
            "禁止用会话累计比冒充 hop 命中率 {banned:?}：{header:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// P0-3：一位小数的诚实性 —— 部分命中绝不舍入成 100.0%
// ---------------------------------------------------------------------------
#[test]
fn cache_one_decimal_honesty_partial_never_rounds_up_to_full() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(10_000, 10_000, 9_996, 100, Some(0.9996)));
    let partial = header_row(&mut state);
    assert!(
        partial.contains("缓存 99.9%"),
        "0.9996 一位小数四舍五入会到 100.0，必须向下取整显示 99.9%，实际 {partial:?}"
    );
    assert!(
        !partial.contains("缓存 100.0%"),
        "部分命中绝不能显示 100.0%，实际 {partial:?}"
    );

    let mut full = tui::TuiState::default();
    full.apply_live_metrics(turn_snapshot(10_000, 10_000, 10_000, 100, Some(1.0)));
    let full_header = header_row(&mut full);
    assert!(
        full_header.contains("缓存 100.0%"),
        "真全命中（ratio == 1.0）才显示 100.0%，实际 {full_header:?}"
    );
}

// ---------------------------------------------------------------------------
// P0-4：无快照（旧事件 / 恢复会话）—— 计算兜底用**同一 hop** 的命中 / 输入
// ---------------------------------------------------------------------------
#[test]
fn cache_legacy_fallback_computes_per_call_ratio_without_snapshot() {
    let mut state = tui::TuiState::default();
    state.apply_turn_usage(1_200, 100, 600, 1_300);

    let header = header_row(&mut state);
    assert!(
        header.contains("缓存 50.0%"),
        "无快照时兜底按 600/1200 计算并一位小数 ⇒ 50.0%，实际 {header:?}"
    );

    // 量纲矛盾（命中 > 输入）⇒ fail-closed 不展示，不 clamp 成 100%。
    let mut broken = tui::TuiState::default();
    broken.apply_turn_usage(1_000, 0, 1_500, 1_000);
    let broken_header = header_row(&mut broken);
    assert!(
        !broken_header.contains("缓存"),
        "命中 > 输入时缓存段必须 fail-closed 隐藏：{broken_header:?}"
    );
}

#[test]
fn cache_ratio_does_not_fall_through_to_legacy_when_snapshot_has_no_cache() {
    let mut state = tui::TuiState::default();
    // 模拟 legacy 字段已有输入，但当前快照未上报缓存命中（未知 != 0%）
    state.total_input_tokens = 10_000;
    state.total_cache_hit_tokens = 0;
    state.apply_live_metrics(turn_snapshot(10_000, 10_000, 0, 200, None));

    let header = header_row(&mut state);
    assert!(
        !header.contains("缓存"),
        "快照未上报缓存命中时不得跌落 legacy 伪造 0%：{header:?}"
    );
}

// ---------------------------------------------------------------------------
// P0-5：上下文段 = hop 输入 / 窗口，进度条 + 百分比
// ---------------------------------------------------------------------------
#[test]
fn context_segment_shows_progress_bar_and_percent_from_hop_input() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(25_000, 25_000, 0, 100, None));

    let header = header_row(&mut state);
    assert!(
        header.contains("上下文 ▬▬▬⋯⋯⋯⋯⋯⋯⋯⋯⋯ 25%"),
        "25000/100000 = 25%，12 格条向下取整 3 格，实际 {header:?}"
    );
}

#[test]
fn context_reading_ignores_projection_ledger() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(80_000, 80_000, 0, 200, None));
    // 工具结果追加 30k 推动下一跳投影 —— 但 2027-01-01 口径：header 只认 hop 返回的输入。
    state.context_surface.note_surface_append(30_000);

    let header = header_row(&mut state);
    assert!(
        header.contains("上下文 ▬▬▬▬▬▬▬▬▬⋯⋯⋯ 80%"),
        "上下文必须仍取 hop 输入 80000/100000 = 80%，不受投影账本影响，实际 {header:?}"
    );
}

#[test]
fn context_bar_never_fills_for_partial_occupancy() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(99_900, 99_900, 0, 100, None));
    let partial = header_row(&mut state);
    assert!(
        partial.contains("上下文 ▬▬▬▬▬▬▬▬▬▬▬⋯ 99.9%"),
        "部分占用（0.999）必须 11 格 + 99.9%（不得满格/100%），实际 {partial:?}"
    );
    assert!(
        !partial.contains("▬▬▬▬▬▬▬▬▬▬▬▬"),
        "部分占用绝不满格，实际 {partial:?}"
    );

    let mut full = tui::TuiState::default();
    full.apply_live_metrics(turn_snapshot(100_000, 100_000, 0, 100, None));
    let full_header = header_row(&mut full);
    assert!(
        full_header.contains("上下文 ▬▬▬▬▬▬▬▬▬▬▬▬ 100%"),
        "真满窗口（ratio == 1.0）才满格 100%，实际 {full_header:?}"
    );
}

// ---------------------------------------------------------------------------
// P1-1：轮首沿用上一轮末值（不抖动），新快照到达即刷新
// ---------------------------------------------------------------------------
#[test]
fn turn_start_keeps_last_values_and_new_snapshot_refreshes() {
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(turn_snapshot(20_000, 20_000, 5_000, 400, Some(0.25)));
    let first = header_row(&mut state);
    assert!(first.contains("缓存 25.0%"), "第 1 轮缓存 25.0%：{first:?}");
    assert!(
        first.contains("上下文 ▬▬⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯ 20%"),
        "第 1 轮上下文 20000/100000 = 20%：{first:?}"
    );

    state.begin_turn_usage();
    let stale = header_row(&mut state);
    assert!(
        stale.contains("缓存 25.0%") && stale.contains("上下文 ▬▬⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯ 20%"),
        "轮首必须保留上一轮末值（整行消失会造成抖动），实际 {stale:?}"
    );
    assert!(
        !stale.contains("（上轮）"),
        "右上角只显示指标数值，不得显示「（上轮）」等状态标注，实际 {stale:?}"
    );

    state.apply_live_metrics(turn_snapshot(50_000, 50_000, 25_000, 100, Some(0.5)));
    let fresh = header_row(&mut state);
    assert!(
        !fresh.contains("（上轮）"),
        "新快照到达后 stale 标注必须消失，实际 {fresh:?}"
    );
    assert!(fresh.contains("缓存 50.0%"), "新快照刷新缓存：{fresh:?}");
    assert!(
        fresh.contains("上下文 ▬▬▬▬▬▬⋯⋯⋯⋯⋯⋯ 50%"),
        "新快照刷新上下文到 50000/100000 = 50%，实际 {fresh:?}"
    );
}

// ---------------------------------------------------------------------------
// P1-2：恢复会话回填（`/resume` 无快照）—— 末次 hop 的缓存命中 + 上下文
// ---------------------------------------------------------------------------
#[test]
fn restored_session_without_snapshot_shows_last_hop_cache_and_context() {
    let mut state = tui::TuiState::default();
    // 模拟 hydrate_state_from_session：无本轮快照，回填末次调用的输入与缓存命中。
    state.total_input_tokens = 12_000;
    state.last_context_tokens = 12_000;
    state.last_cache_hit_tokens = Some(6_000);
    state.context_window_tokens = 100_000;

    let header = header_row(&mut state);
    assert!(
        header.contains("缓存 50.0%"),
        "恢复后缓存 = 末次 hop 6000/12000 = 50.0%，实际 {header:?}"
    );
    assert!(
        header.contains("上下文 ▬⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯ 12%"),
        "恢复后上下文 = 12000/100000 = 12%，实际 {header:?}"
    );
}

// ---------------------------------------------------------------------------
// P2：快照缺窗口 ⇒ 回退调用方解析的真实窗口（比例仍由 core 计算）
// ---------------------------------------------------------------------------
#[test]
fn snapshot_without_window_falls_back_to_resolved_window() {
    let mut snapshot = turn_snapshot(25_000, 25_000, 0, 1_000, None);
    snapshot.context_window_tokens = None;
    snapshot.context_ratio = None;

    let mut unknown = tui::TuiState::default();
    unknown.apply_live_metrics(snapshot.clone());
    let without = header_row(&mut unknown);
    assert!(
        !without.contains("上下文"),
        "快照缺窗口且调用方无窗口时必须无值（禁止猜 200k 常量），实际 {without:?}"
    );

    let mut resolved = tui::TuiState::default();
    resolved.context_window_tokens = 100_000;
    resolved.apply_live_metrics(snapshot);
    let with = header_row(&mut resolved);
    assert!(
        with.contains("上下文 ▬▬▬⋯⋯⋯⋯⋯⋯⋯⋯⋯ 25%"),
        "回退真实窗口后 25000/100000 ⇒ 25% + 3 格进度条，实际 {with:?}"
    );
}

// ---------------------------------------------------------------------------
// P0-4：快照生产侧轮级 Σ 仍在（会话台账的唯一原料；header 不消费它）
// ---------------------------------------------------------------------------
fn record(
    input: Option<u64>,
    context_input: Option<u64>,
    cache: Option<u64>,
    output: Option<u64>,
) -> ProviderCallCacheRecord {
    ProviderCallCacheRecord {
        request_kind: ProviderRequestKind::default(),
        input_tokens: input,
        context_input_tokens: context_input,
        cache_hit_input_tokens: cache,
        output_tokens: output,
        turn_duration_ms: Some(100),
        ..Default::default()
    }
}

#[test]
fn snapshot_turn_level_sums_still_exposed_for_session_ledger() {
    let records = vec![
        record(Some(100), Some(120), Some(80), Some(10)),
        // 「未知缓存」调用：计入 Σ输入，但不计入命中分母
        record(Some(200), None, None, Some(20)),
    ];
    let snapshot = build_turn_metrics_snapshot(&records, Some(100_000), None)
        .expect("非空 records 必须产出快照");

    assert_eq!(
        snapshot.turn_context_input_tokens, 320,
        "Σ上下文输入必须逐条相加（120 + 200），不是末次调用 200"
    );
    assert_eq!(
        snapshot.turn_cache_hit_input_tokens, 80,
        "Σ缓存命中 = 80（未知命中不得当 0 也不得伪造）"
    );
    assert_eq!(
        snapshot.turn_calls_with_cache, 1,
        "只有上报了命中的调用计入命中率分母"
    );

    // header 只吃末次 hop：末次调用未上报缓存命中 ⇒ 不显示缓存段（session Σ 不再进 header）。
    let mut state = tui::TuiState::default();
    state.apply_live_metrics(snapshot);
    let header = header_row(&mut state);
    assert!(
        !header.contains("缓存"),
        "末次调用未上报命中时 header 不得用轮级 Σ 冒充 hop 缓存：{header:?}"
    );
    assert!(
        header.contains("上下文 ⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯⋯ 0%"),
        "上下文取末次 hop 输入 200/100000 ⇒ 0.2% 诚实地整数舍入为 0%：{header:?}"
    );
}
