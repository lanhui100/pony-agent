//! 顶部指标条、运行态状态词与耗时标签渲染（Wave B：从 `tui.rs` 外移）。

use pony_agent_core::agent::retry::ProviderPhase;
use ratatui::style::Style;
use ratatui::text::Line;

use crate::tui::{
    MessageRole, RuntimeMode, SessionLiveView, StatusCandidate, StatusTone, StatusUrgency,
    SystemMessageSeverity, ToolActivity, TuiState, TurnLifecycle, TurnSpeedBasis, UpstreamIdle,
    clean_tool_name_display, context_ratio_for_window, ellipsize_width, faint, fmt_token_count,
    followup_phase_text, format_elapsed_seconds, format_unit_fraction_percent, muted, now_ms,
    status_bar, str_width, system_message_severity, theme, truncate_chars, truncate_width,
};

pub(crate) fn detect_home_dir() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|h| !h.trim().is_empty())
        })
        .map(|home| home.trim_end_matches(['/', '\\']).to_string())
        .filter(|home| !home.is_empty())
}

/// Header 工作区标签：`~/<文件夹名称>`（ADR 0078）。
///
/// header 是紧凑品牌锚点，只保留最后一级目录名；位于家目录下时加 `~/` 前缀，
/// 家目录本身显示 `~`，家目录之外仍退回裸文件夹名，不伪造 `~/`。
/// 工作区路径**只在 header 出现一次**（输入框下方不再重复展示路径）。
/// `home` 由调用方传入（`TuiState::home_dir` 快照），本函数保持纯函数。
pub fn workspace_header_label_with_home(
    workspace: &std::path::Path,
    home: Option<&str>,
) -> String {
    let display = workspace.display().to_string();
    let Some(name) = workspace
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
    else {
        return display;
    };
    let Some(home) = home
        .map(|h| h.trim_end_matches(['/', '\\']))
        .filter(|h| !h.is_empty())
    else {
        return name.to_string();
    };
    let full = display.trim_end_matches(['/', '\\']);
    if full == home {
        return "~".to_string();
    }
    if full
        .strip_prefix(home)
        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
    {
        return format!("~/{name}");
    }
    name.to_string()
}

/// wave-39 v3 §6 R7/R10/R11 / wave-41 S1：色带下方状态条 —— 任务摘要 + 提示/队列 + 模型·权限。
///
/// 2026-11-17 起本行不再承载数值指标（指标唯一家是 header 右槽），也不再与 Goal 做时间片交替：
/// Goal 可见性由状态条左槽的常驻摘要承担（ADR `2026-11-17-tui-task-visibility-bottom-drawer`）。
pub const METRICS_HOLD_MS: u64 = 8_000;

/// F1 I4（2026-11-17 改判，ADR 2026-11-17-tui-speed-segment-drop-annotations）：
/// 速度段只出「值 + 单位」——header 右槽是**扫读位**，速度数值之后不再挂任何注释文字
/// （口径 ` e2e` 与末端样本量 ` 剔突发N` 都不上屏）。
///
/// 逐字格式：一律 `{值} t/s`。`end_to_end` 时保留 `≈` 前缀（它修饰数值本身、不是注释文字），
/// 其余基线与 `basis` 缺席同形；`turnBurstExcluded > 0` 也不再追加末端说明。
///
/// 口径与样本量真值仍在快照（`turn_speed_basis` / `turn_calls` / `turn_burst_excluded`）里，
/// 桌面 tooltip 与 trace 照旧可取证；TUI header 不再呈现。
/// 值全部直取快照（I9/I10：TUI 侧不自算速度/口径/样本量）。
pub(crate) fn format_speed_segment(speed: f64, prefix: &str) -> String {
    format!("{prefix}{:.0} t/s", speed.round())
}

/// 指标段的**整段让位**优先级（`Ord` 越小越先被丢弃）。
///
/// 依据（ADR 2026-11-14-tui-header-metrics-overflow）：宽度不足时先牺牲静态比率
/// （缓存 → 上下文），再牺牲会话累计 token，最后才动轮级实时读数（速度 → 首token）——
/// 首 token 是「这一轮有没有卡在 prefill」的唯一读数，必须最后退出。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MetricsKind {
    Cache,
    Context,
    Tokens,
    Speed,
    FirstToken,
}

/// 一段指标：文本 + 让位优先级（优先级只用于宽度降级，不改变渲染顺序）。
pub(crate) struct MetricsSegment {
    kind: MetricsKind,
    text: String,
}

impl MetricsSegment {
    fn new(kind: MetricsKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }
}

pub(crate) fn join_metric_texts<'a>(segments: impl Iterator<Item = &'a MetricsSegment>) -> String {
    segments
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 数值指标段（**双口径**）：`↑in` = 当前上下文输入，`↓out` / 缓存 = 会话累计。
///
/// 口径矩阵（P0，与桌面端 `HomeSidebar.vue` 同源）：
/// - `↑in`：**当前上下文**（ADR 0035 S1：最近一次调用的上下文输入，禁止跨轮累加）；
/// - `↓out`：**会话累计** Σ per-call 输出（`SessionUsageLedger`，缺失时回退 legacy 累计字段）；
/// - `缓存 x%`：**会话累计**命中率 = Σ命中 / Σ上下文输入（`SessionUsageTotals::cache_hit_ratio`，
///   fail-closed；无会话台账时回退快照的单次调用比 / legacy 单轮比）；百分比文本一律由 core
///   `format_unit_fraction_percent` 出具——整数四舍五入，但**部分命中不得舍入成 100%**
///   （99.6% 不得显示成 100%，ADR 2026-11-12-metrics-percent-honesty）；
/// - `上下文 x%`：当前上下文 / 窗口；快照缺窗口时用调用方解析出的注册表真实窗口回退
///   （比例仍由 core 的 `context_ratio_for_window` 算出，TUI 不自写公式）；
/// - `t/s`、`首token`：per-call / 轮级快照段（设计如此，不参与会话累计）。
///
/// 交互反馈（排队、一次性提示）**不属于**本函数：它们由输入框下方的状态行
/// [`status_line`] 承担。header 右侧渲染本簇，见 [`header_metrics_text`]。
pub(crate) fn metrics_segments(state: &TuiState) -> Vec<MetricsSegment> {
    let mut segments: Vec<MetricsSegment> = Vec::new();
    let snapshot = state.live_metrics.as_ref();
    let session = state.session_usage.totals();

    // ---- ↑in：当前上下文输入（B116 下一跳投影优先 → 快照采样 → legacy 当前输入）----
    let projected_context = state.context_surface.projected_tokens();
    let current_context = projected_context
        .or_else(|| {
            snapshot.and_then(|metrics| metrics.context_input_tokens.or(metrics.input_tokens))
        })
        .unwrap_or(state.total_input_tokens);

    // ---- ↓out：会话累计输出（台账优先 → legacy 会话累计 → 本轮 Σ）----
    let session_output = if !session.is_empty() {
        session.output_tokens
    } else if state.total_output_tokens > 0 {
        state.total_output_tokens
    } else {
        snapshot.map_or(0, |metrics| metrics.turn_output_tokens)
    };

    // 有值才显示（v3 R11：无值不显示、不出占位符）；↑/↓ 成对渲染保持既有版式。
    if current_context > 0 || session_output > 0 {
        segments.push(MetricsSegment::new(
            MetricsKind::Tokens,
            format!(
                "↑{} ↓{}",
                fmt_token_count(current_context),
                fmt_token_count(session_output)
            ),
        ));
    }

    // ---- 缓存命中率：会话累计优先（Σ命中 / Σ上下文输入，fail-closed）----
    // 已有快照或会话台账时禁止跌落到 legacy 估算（避免未知缓存被伪造为 0% 或越界被 clamp 成 100%）。
    let cache_ratio = session
        .cache_hit_ratio()
        .or_else(|| snapshot.and_then(|metrics| metrics.cache_hit_ratio))
        .or_else(|| {
            if snapshot.is_some() || !session.is_empty() {
                return None;
            }
            // legacy 字段：单轮命中 / 当前上下文输入（仅在无快照且无会话台账时兼容旧事件）。
            (state.total_input_tokens > 0).then(|| {
                let cache_hits = if state.turn_cache_hit_tokens > 0 {
                    state.turn_cache_hit_tokens
                } else {
                    state.total_cache_hit_tokens
                };
                {
            let scaled = u128::from(cache_hits)
                .saturating_mul(10_000)
                / u128::from(state.total_input_tokens);
            let clamped = u32::try_from(scaled.min(10_000)).unwrap_or(10_000);
            f64::from(clamped) / 10_000.0
        }
            })
        });
    if let Some(text) = cache_ratio.and_then(format_unit_fraction_percent) {
        segments.push(MetricsSegment::new(MetricsKind::Cache, format!("缓存 {text}%")));
    }

    // ---- 上下文占用：快照比 → 快照缺窗口时用解析窗口回退 → legacy 计算 ----
    let window_tokens = snapshot
        .and_then(|metrics| metrics.context_window_tokens)
        .filter(|window| *window > 0)
        .or_else(|| (state.context_window_tokens > 0).then_some(u64::from(state.context_window_tokens)));
    let context_ratio = match projected_context {
        // B116：有投影且已知窗口时按投影重算比例（越界 fail-closed，不回退陈旧采样比）；
        // 仅在窗口未知时回退快照比。
        Some(projected) => match window_tokens {
            Some(window) => context_ratio_for_window(projected, window),
            None => snapshot.and_then(|metrics| metrics.context_ratio),
        },
        None => snapshot.and_then(|metrics| metrics.context_ratio).or_else(|| {
            // P2：快照缺窗口（provider_meta 未注册能力）或走 legacy 事件 ⇒ 用调用方解析出的
            // 注册表真实窗口回退；比例仍由 core `context_ratio_for_window` 算出（同源 fail-closed，
            // 越界 ⇒ 无值，不得 clamp 成 100%）。分子取**当前上下文**：快照优先 → 最近一次调用 → 当前输入。
            let context_tokens = snapshot
                .and_then(|metrics| metrics.context_input_tokens)
                .or_else(|| (state.last_context_tokens > 0).then_some(state.last_context_tokens))
                .or_else(|| (state.total_input_tokens > 0).then_some(state.total_input_tokens))?;
            context_ratio_for_window(context_tokens, window_tokens?)
        }),
    };
    if let Some(text) = context_ratio.and_then(format_unit_fraction_percent) {
        segments.push(MetricsSegment::new(MetricsKind::Context, format!("上下文 {text}%")));
    }

    // ---- per-call / 轮级快照段（设计上不参与会话累计）----
    if let Some(metrics) = snapshot {
        if let Some(speed) = metrics.turn_speed_tokens_per_second {
            // I9/I10：口径只从快照读，TUI 侧禁止另算；`end_to_end`（含排队+prefill，
            // 跨调用不可比）只保留 `≈` 前缀：数值之后的注释（`e2e` / `剔突发N`）不上屏。
            let prefix = match metrics.turn_speed_basis {
                Some(TurnSpeedBasis::EndToEnd) => "≈",
                _ => "",
            };
            segments.push(MetricsSegment::new(
                MetricsKind::Speed,
                format_speed_segment(speed, prefix),
            ));
        }
        if let Some(ttft_ms) = metrics.first_token_latency_ms {
            segments.push(MetricsSegment::new(
                MetricsKind::FirstToken,
                format!("首token {ttft_ms}ms"),
            ));
        }
    }

    // 右上角只展示纯数值指标，不追加「（上轮）」等轮次状态标注。
    segments
}

/// header 右侧：数值指标簇文本（`↑in ↓out · 缓存 x% · 上下文 y% · ≈t/s · 首token`）。
///
/// 无任何数值时返回**空串**（v3 R11：无值不显示，也不出占位符），header 只剩品牌 + 工作区。
pub(crate) fn header_metrics_text(state: &TuiState) -> String {
    join_metric_texts(metrics_segments(state).iter())
}

/// 指标簇发生整段让位时补在簇首的省略标记（让位可被看见，而不是静默消失）。
pub(crate) const OMITTED_HEAD: &str = "… ";

/// header 右槽宽度不足时的**整段**降级（ADR 2026-11-14-tui-header-metrics-overflow）。
///
/// 契约：
/// - 放得下 ⇒ 原样返回；
/// - 放不下 ⇒ 按 [`MetricsKind`] **整段**让位：先丢缓存/上下文，再丢累计 token，最后才丢
///   速度；首 token 最后退出。发生让位时在簇首用 `… ` 自描述；
/// - 绝不输出半段（`首t…`）、也不留悬挂的 ` · `；
/// - 连最后一段都放不下（极端窄屏）才退回 [`ellipsize_width`] 段内省略，此时省略号自身即标记。
///
/// 为什么不能从右往左砍：旧实现 `ellipsize_width` 直接截断整簇，先砍掉的恰好是最右的
/// `首token`（甚至砍成 `首t…`）；而速度段因 F1 I4 必须自带口径/样本量，砍半还会伪造语义。
pub(crate) fn header_metrics_text_within(state: &TuiState, budget: usize) -> String {
    let segments = metrics_segments(state);
    let full = join_metric_texts(segments.iter());
    if str_width(&full) <= budget {
        return full;
    }

    if segments.is_empty() {
        return String::new();
    }
    let content = &segments[..];
    let content_budget = budget.saturating_sub(str_width(OMITTED_HEAD));

    let mut keep = vec![true; content.len()];
    loop {
        let joined = join_metric_texts(
            content
                .iter()
                .zip(keep.iter())
                .filter(|(_, live)| **live)
                .map(|(segment, _)| segment),
        );
        if str_width(&joined) <= content_budget {
            return format!("{OMITTED_HEAD}{joined}");
        }
        let kept = keep.iter().filter(|live| **live).count();
        if kept <= 1 {
            // 极端窄屏：最后一段也只能段内省略；省略号自身即让位标记，故不再加 `… `。
            if budget == 0 {
                return String::new();
            }
            let only = content
                .iter()
                .zip(keep.iter())
                .find(|(_, live)| **live)
                .map(|(segment, _)| segment.text.as_str())
                .unwrap_or_default();
            return ellipsize_width(only, budget);
        }
        // 丢当前保留段里优先级最低的一段；同优先级丢最左（右侧更新的读数最后退出）。
        let victim = content
            .iter()
            .enumerate()
            .filter(|(index, _)| keep[*index])
            .min_by_key(|(index, segment)| (segment.kind, *index))
            .map(|(index, _)| index);
        match victim {
            Some(index) => keep[index] = false,
            None => return String::new(),
        }
    }
}

/// 状态条：任务摘要 + 提示/队列 + 模型·权限（唯一渲染真源 `tui/status_bar.rs`）。
///
/// 模型身份与权限**同时**可见，不再 3s/3s 时分轮播
///（ADR `2026-11-17-tui-task-visibility-bottom-drawer`）。
pub(crate) fn status_line(state: &TuiState, width: usize) -> Line<'static> {
    status_bar::status_line(state, width)
}

pub(crate) fn compact_status(st: &str) -> String {
    let st = st.trim();
    if st.is_empty() || st == "Ready" || st == "Turn completed" {
        return String::new();
    }
    if st == "Context cleared" {
        return "上下文已清空".to_string();
    }
    if st == "Interrupted" {
        return "已中断".to_string();
    }
    if st.starts_with("Thinking") {
        return "思考中".to_string();
    }
    if let Some(rest) = st.strip_prefix("Resumed ") {
        return format!("已恢复 {}", truncate_chars(rest, 18));
    }
    if let Some(rest) = st.strip_prefix("Added provider ") {
        return format!("已添加 {}", truncate_chars(rest, 18));
    }
    if let Some(rest) = st.strip_prefix("Switched model to ") {
        return format!("模型 · {}", truncate_chars(rest, 22));
    }
    if let Some(rest) = st.strip_prefix("Switched provider to ") {
        return format!("提供商 · {}", truncate_chars(rest, 20));
    }
    if st.starts_with("Turn failed") {
        return "失败".to_string();
    }
    if st.starts_with("模型列表拉取失败") {
        return "模型拉取失败".to_string();
    }
    truncate_width(st, 34)
}

/// 状态词语义色 → 终端样式（`StatusTone` 与 `theme` 的唯一映射点）。
pub(crate) fn status_tone_style(tone: StatusTone) -> Style {
    match tone {
        StatusTone::Muted => muted(),
        StatusTone::Faint => faint(),
        StatusTone::Warn => Style::default().fg(theme::WARN),
        StatusTone::Success => Style::default().fg(theme::SUCCESS),
        StatusTone::Danger => Style::default().fg(theme::DANGER),
    }
}

/// 轮次是否处于「进行中」：正文末尾状态行的**唯一**渲染门。
///
/// 为什么不以 `is_streaming` 为先决条件：该标志由**派发点**置位（提交消息 / Ask 续轮），
/// 而 goal 自动续轮等入口在轮次线程内直接开轮（`status_word_base` 有同一取舍说明），
/// 以它作门会让这些轮次整段没有「进行中」反馈。
///
/// 为什么工具执行期也渲染：非折叠态下工具行只随正文滚动可见（长输出会把它顶出视口），
/// 折叠态（`hide_process`）下更是完全没有工具行。deepseek harness 的 RunningStatus 在
/// **整个运行期**恒显且带实时耗时 —— 对齐后，长耗时工具/思考不会再被误判成会话停止。
pub(crate) fn should_render_running_status(state: &TuiState) -> bool {
    // 门与生命周期**同源**（B218）：只判一次，杜绝「门按 A 判、文案按 B 判」。
    turn_lifecycle(state) == TurnLifecycle::Running
}

/// `RuntimeMode` 自身的生命周期（**不含** `stopping_turn_id` / `provider_retry` 覆盖）。
///
/// 单独拆出的理由：抢占级别要区分「基座仍是终态、但此刻在报重试进度」这一特例
/// （见 [`status_urgency`]），本函数是该判定的唯一私有真源。
pub(crate) fn runtime_mode_lifecycle(mode: &RuntimeMode) -> TurnLifecycle {
    match mode {
        RuntimeMode::Connecting
        | RuntimeMode::Thinking
        | RuntimeMode::Responding
        | RuntimeMode::ExecutingTool(_) => TurnLifecycle::Running,
        RuntimeMode::Ready
        | RuntimeMode::Completed
        | RuntimeMode::Failed(_)
        | RuntimeMode::WaitingApproval => TurnLifecycle::Terminal,
    }
}

/// 运行态状态词所需的会话字段切片（`TuiState` 与后台 `SessionLiveView` 共用同一状态词真源）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunningStatusFields<'a> {
    runtime_mode: &'a RuntimeMode,
    stopping_turn_id: Option<&'a str>,
    status_text: &'a str,
    provider_retry: Option<(u32, u32)>,
    provider_phase: Option<&'a ProviderPhase>,
    upstream_idle: UpstreamIdle,
}

impl<'a> RunningStatusFields<'a> {
    pub(crate) fn from_state(state: &'a TuiState) -> Self {
        Self {
            runtime_mode: &state.runtime_mode,
            stopping_turn_id: state.stopping_turn_id.as_deref(),
            status_text: &state.status_text,
            provider_retry: state.provider_retry,
            provider_phase: state.provider_phase.as_ref(),
            upstream_idle: state.upstream_idle,
        }
    }

    pub(crate) fn from_live_view(view: &'a SessionLiveView) -> Self {
        Self {
            runtime_mode: &view.runtime_mode,
            stopping_turn_id: view.stopping_turn_id.as_deref(),
            status_text: &view.status_text,
            provider_retry: view.provider_retry,
            provider_phase: view.provider_phase.as_ref(),
            upstream_idle: view.upstream_idle,
        }
    }

    /// 轮次是否处于进行中：停止受理 / 重试 / 阶段 / 等待首字节覆盖基态生命周期。
    pub(crate) fn is_running(&self) -> bool {
        self.stopping_turn_id.is_some()
            || self.provider_retry.is_some()
            || self.provider_phase.is_some()
            || self.upstream_idle.awaiting_first_byte()
            || runtime_mode_lifecycle(self.runtime_mode) == TurnLifecycle::Running
    }
}

/// 轮次生命周期（**唯一**真源，B218）。
///
/// - `stopping_turn_id` / `provider_retry` / `provider_phase` 存在 ⇒ `Running`：停止请求受理与
///   重试进度都是「轮次仍在收口 / 仍在重试」，此时模型未必在产出，但界面必须持续给出反馈
///   （B197 现场：一次 provider follow-up 连续失败 75s+，界面整段无反馈被读成「无故停止」）；
/// - 其余按 [`runtime_mode_lifecycle`]。
///
/// 不拿 `is_streaming` 当门：该标志由**派发点**置位，而 goal 自动续轮等入口在轮次线程内
/// 直接开轮，以它作门会让这些轮次整段没有「进行中」反馈。
pub(crate) fn turn_lifecycle(state: &TuiState) -> TurnLifecycle {
    if RunningStatusFields::from_state(state).is_running() {
        TurnLifecycle::Running
    } else {
        runtime_mode_lifecycle(&state.runtime_mode)
    }
}

/// 运行期动效与「已耗时」刷新的**唯一**驱动门（每帧节拍是否推进）。
///
/// 必须与 [`should_render_running_status`] 同源：只改渲染门而不改这里，`is_streaming`
/// 未置位的续轮入口会出现「行画出来了，但秒数与动画定格」——视觉上仍是卡死，缺陷只是
/// 换了个位置复发。Ask 等待期另走低频呼吸（与运行态无关），故在此单独并入。
#[expect(clippy::fn_params_excessive_bools, reason = "运行态时钟判定保持布尔参数契约")]
pub(crate) fn should_drive_running_clock(state: &TuiState, awaiting_answer: bool) -> bool {
    awaiting_answer
        || should_render_running_status(state)
        || crate::tui::status_bar::has_running_background_jobs(state)
        || crate::tui::task_center::has_running_agents_in_drawer(state)
        || crate::tui::studio::interaction::has_active_studio_animation(state)
}

/// 底部状态词：克制到只有一个短语（耗时与动画只在正文活动行出现一次）。
///
/// C7（`tui-streaming-input`）：队列非空时把「排队 N 条」追加在同一行 —— 流式期的
/// `status_notice` 按契约 P-5 让位给进度短语，故排队可见性必须走这条**流式期也渲染**的通道。
pub(crate) fn status_word(state: &TuiState) -> (String, Style) {
    // C23：排队/反馈指示器统一由 `metrics_line` 经 `queue_indicator_line` 渲染
    //（流式 + 工具执行期 `status_word` 整行不渲染，挂在这里会出现「零渲染点」）。
    let candidate = status_line_candidate(state, usize::MAX);
    (candidate.text, status_tone_style(candidate.tone))
}

/// 状态候选的抢占级别：终态 / 用户动作反馈立即抢占，过程态受 min-dwell 约束。
///
/// 与渲染门**同源**（B218）：是否「进行中」只由 [`turn_lifecycle`] 判定，本函数不再重复
/// 罗列 `RuntimeMode`（重复的 `matches!` 正是两套口径分家的温床）。
pub(crate) fn status_urgency(state: &TuiState) -> StatusUrgency {
    if state.stopping_turn_id.is_some() {
        return StatusUrgency::Immediate;
    }
    match turn_lifecycle(state) {
        // 「就绪 + 重试进度」：生命周期因真实重试进入 Running，但基座仍是终态文案 ⇒
        // 这条候选替换的是「就绪 / 完成」这类终态词，立即抢占（B197 既有语义不变）。
        TurnLifecycle::Running
            if runtime_mode_lifecycle(&state.runtime_mode) == TurnLifecycle::Terminal =>
        {
            StatusUrgency::Immediate
        }
        TurnLifecycle::Running => StatusUrgency::Normal,
        TurnLifecycle::Terminal => StatusUrgency::Immediate,
    }
}

pub(crate) fn status_word_base(state: &TuiState) -> (String, StatusTone) {
    status_word_base_for(&RunningStatusFields::from_state(state))
}

fn status_word_base_for(fields: &RunningStatusFields<'_>) -> (String, StatusTone) {
    // wave-60 §C9：停止请求受理后，**流式行**优先呈现「正在停止…」（终态未到前不得伪造）。
    // 走本通道而非 `status_notice`：后者被 `should_render_status_notice` 在流式期抑制（P-5 契约）。
    if fields.stopping_turn_id.is_some() {
        // wave-63 §T3：stopping 期间若用户再次按键，`status_text` 被换成「等待安全收口」提示，
        // 该提示必须在流式行可见 —— 故 stopping 分支优先透出它，否则回落「正在停止…」。
        let transient = compact_status(fields.status_text);
        let word = if transient.contains("等待安全收口") {
            transient
        } else {
            "正在停止…".to_string()
        };
        return (word, StatusTone::Warn);
    }
    // 说明：一次性提示（status_notice）与非流式横幅由 `metrics_line` 渲染 —— 本函数只服务
    // 「流式进行中的那一行状态」，流式期按契约让位给进度短语，故这里不重复判定。
    //
    // 2026-11-14：上游重试进度**优先于**「思考中／生成中」——重试期模型并没有在产出，
    // 含糊的进度短语会让用户以为只是慢；此处用后端真实进度（已失败次数/尝试总数）替代。
    // 不拿 `is_streaming` 当门：goal 自动续轮等入口在轮次线程内直接开轮，`is_streaming`
    // 未必为真；进度位的生命周期由「写入 = 真发生重试」「清空 = 增量/终态/新轮」两端钉死，
    // 不靠派生标志猜测。
    if let Some((attempt, max_attempts)) = fields.provider_retry {
        return (
            format!("正在重试（{attempt}/{max_attempts}）…"),
            StatusTone::Warn,
        );
    }
    // B198：followup 阶段（断流转同步 / 首次同步尝试 / 本地兜底）此前整段无文案——
    // 一次交互可静默 ~190s，用户据此判定「无故停止」。阶段事实优先于「生成中」含糊短语；
    // 重试计数仍在时以计数为准（它是更精确的进度），故本分支排在 retry 之后。
    if let Some(phase) = fields.provider_phase {
        return (followup_phase_text(phase), StatusTone::Warn);
    }
    // 等待首字节：请求已发出、但还没有任何增量 ⇒ 状态词直接说「等待响应中」。
    // 用户只需要「在等」这一事实；「上游 / 首字节 / 已静默 Ns」属于工程细节（归运行日志与
    // trace），不得出现在状态消息里。等待时长由既有 elapsed 承担，不另造静默附注。
    if fields.upstream_idle.awaiting_first_byte() {
        return ("等待响应中…".to_string(), StatusTone::Muted);
    }
    let transient = compact_status(fields.status_text);
    match fields.runtime_mode {
        RuntimeMode::Ready => {
            if transient.is_empty() {
                ("就绪".to_string(), StatusTone::Faint)
            } else {
                // 判据与消息区同一真值源：`status_text` 在 StreamFailed 臂写入受控错误摘要，
                // 该文案不含「失败/错误」字样，旧关键词判定会把它渲染成 muted 灰。
                let tone = match system_message_severity(&transient) {
                    SystemMessageSeverity::Error => StatusTone::Danger,
                    SystemMessageSeverity::Warning => StatusTone::Warn,
                    SystemMessageSeverity::Info => StatusTone::Muted,
                };
                (transient, tone)
            }
        }
        RuntimeMode::Connecting => ("连接中".to_string(), StatusTone::Muted),
        RuntimeMode::Thinking => ("思考中".to_string(), StatusTone::Faint),
        RuntimeMode::Responding => ("生成中".to_string(), StatusTone::Muted),
        RuntimeMode::ExecutingTool(name) => (
            crate::tui::status_dwell::format_running_tool_status(&truncate_chars(
                &clean_tool_name_display(name),
                20,
            )),
            StatusTone::Faint,
        ),
        RuntimeMode::WaitingApproval => ("待确认".to_string(), StatusTone::Warn),
        RuntimeMode::Completed => ("完成".to_string(), StatusTone::Success),
        // 2026-11-14：终态错误**只**在状态行呈现一次（消息区不再重复同一句 System 消息），
        // 故这里必须给出受控摘要本体，而不是「失败」占位词 —— 否则错误正文会从界面上
        // 彻底消失（只剩运行日志）。配色仍是 DANGER，且不再额外加粗（警示色已足够）。
        RuntimeMode::Failed(summary) => (summary.clone(), StatusTone::Danger),
    }
}

/// 智能体卡片的运行态摘要（工坊等过程区缺位场景的唯一合成点，面向用户的「在做什么」）。
///
/// - 覆盖态（停止 / 重试 / 阶段 / 等首字节）⇒ 状态词本身；
/// - 工具执行期 ⇒ 工具调用 `description` 摘要（无描述时回落 `运行中 · 工具名`）；
/// - 思考 / 生成期 ⇒ 状态词本身（`思考中` / `生成中`，不追加工具计数）；
/// - 工具收口后转入生成期即撤下描述（描述只在工具真正执行期展示，生命周期与工具调用一致）。
///
/// 非运行态返回 `None`，由调用方回落静态摘要（空闲 / 异常等）。
pub(crate) fn running_agent_summary(
    fields: &RunningStatusFields<'_>,
    tool_activity: &ToolActivity,
) -> Option<String> {
    if !fields.is_running() {
        return None;
    }
    let (base, _tone) = status_word_base_for(fields);
    let has_override = fields.stopping_turn_id.is_some()
        || fields.provider_retry.is_some()
        || fields.provider_phase.is_some()
        || fields.upstream_idle.awaiting_first_byte();
    if has_override {
        return Some(base);
    }
    Some(match fields.runtime_mode {
        RuntimeMode::ExecutingTool(_) => match tool_activity.running_description() {
            Some(description) => description.to_string(),
            None => base,
        },
        _ => base,
    })
}

/// 装配状态行候选（**唯一**候选组装点）。
///
/// 折叠态（`hide_process`）下工具行不渲染，状态行必须承担「在跑什么 / 刚跑完什么」：
/// - 工具执行期：`运行中 · {工具名} · {参数摘要}`；
/// - 生成期：`生成中 · {N 个工具 · 最近 {工具}}`（宽度不足时按档位截短）；
/// - 思考中 / 等待响应中及停止、重试等覆盖态：仅保留状态词本身，不追加「N 个工具」。
///
/// 非折叠态：正文里已有工具行，状态行保持「一个短语」的克制口径（ADR 0043 §决策 3）。
pub(crate) fn status_line_candidate(state: &TuiState, budget: usize) -> StatusCandidate {
    let (base, tone) = status_word_base(state);
    let urgency = status_urgency(state);
    if !state.hide_process {
        let text = if budget == usize::MAX {
            base
        } else {
            truncate_status_text(&base, budget)
        };
        return StatusCandidate {
            text,
            urgency,
            tone,
        };
    }
    let has_override_status = state.stopping_turn_id.is_some()
        || state.provider_retry.is_some()
        || state.provider_phase.is_some()
        || state.upstream_idle.awaiting_first_byte();
    let text = if has_override_status {
        base
    } else {
        match state.runtime_mode {
            RuntimeMode::ExecutingTool(_) => state
                .tool_activity
                .running_label()
                .or_else(|| hidden_tool_status_text(state, budget))
                .unwrap_or(base),
            RuntimeMode::Responding => match state.tool_activity.summary() {
                Some(summary) => {
                    status_with_tool_context(&base, &summary, &state.tool_activity, budget)
                }
                None => base,
            },
            _ => base,
        }
    };
    StatusCandidate {
        text: truncate_status_text(&text, budget),
        urgency,
        tone,
    }
}

/// 截断状态行文本并清理截断后尾部悬空的 `·` 分隔符（避免窄屏切出 `"运行中 ·"`）。
fn truncate_status_text(text: &str, budget: usize) -> String {
    let truncated = truncate_width(text, budget.max(8));
    let cleaned = truncated.trim_end().trim_end_matches('·').trim_end();
    if cleaned.is_empty() {
        truncated
    } else {
        cleaned.to_string()
    }
}

/// 状态行宽度降档：优先保留「最近工具」，其次保留聚合计数，最后只剩状态词。
pub(crate) fn status_with_tool_context(
    base: &str,
    summary: &str,
    activity: &ToolActivity,
    budget: usize,
) -> String {
    let label = activity.running().or_else(|| activity.last());
    let count = activity
        .call_count()
        .max(u64::from(label.is_some()));
    let mut variants = vec![format!("{base} · {summary}")];
    if let Some(label) = label {
        variants.push(format!("{base} · {label}"));
    }
    if count > 0 {
        variants.push(format!("{base} · {count} 个工具"));
    }
    variants.push(base.to_string());
    variants
        .into_iter()
        .find(|text| str_width(text) <= budget)
        .unwrap_or_else(|| base.to_string())
}

/// 状态行唯一刷新点：喂候选 → 取受 min-dwell 约束的可见文本。
///
/// 每帧一次；工具事件**不**直接改可见文本，全部经这里收敛，避免「事件驱动即时覆盖」
/// 把毫秒级的工具态压成一闪而过。
pub(crate) fn status_line_now(state: &mut TuiState, budget: usize) -> (String, Style) {
    let candidate = status_line_candidate(state, budget);
    state.status_dwell.observe(now_ms(), candidate);
    match (
        state.status_dwell.visible_text(),
        state.status_dwell.visible_tone(),
    ) {
        (Some(text), Some(tone)) => (text.to_string(), status_tone_style(tone)),
        // 防御性回落：`observe` 之后可见文本必然存在。
        _ => status_word(state),
    }
}

/// 运行态状态行缺词时的稳定占位：`word` 为空白时不得把整行渲染成一串空白
/// （视觉上等价于「没有状态行」，正是 B218 要根治的缺陷）。
pub(crate) const RUNNING_STATUS_FALLBACK_WORD: &str = "处理中…";

/// 状态行文案的**唯一**合成点（B218）：渲染点与单测走同一函数。
///
/// 语义（时间一律由调用方注入字符串，函数本身不读时钟 ⇒ 可确定性断言）：
/// - 生命周期为 [`TurnLifecycle::Terminal`] ⇒ `None`（终态不残留一行假「进行中」）；
/// - `Running` ⇒ `Some(非空)`：`word` 空白时回落 [`RUNNING_STATUS_FALLBACK_WORD`]，
///   `elapsed` 非空时逐字包含（已自带同一 `elapsed` 结尾则不重复拼接）。
///
/// 状态行文案的**唯一**合成点（B218）：渲染点与单测走同一函数。
///
/// 语义（时间一律由调用方注入字符串，函数本身不读时钟 ⇒ 可确定性断言）：
/// - 生命周期为 [`TurnLifecycle::Terminal`] ⇒ `None`（终态不残留一行假「进行中」）；
/// - `Running` ⇒ `Some(非空)`：`word` 空白时回落 [`RUNNING_STATUS_FALLBACK_WORD`]，
///   `elapsed` 非空时逐字包含（已自带同一 `elapsed` 结尾则不重复拼接）。
///
/// B231：状态行只由「状态词 + 耗时」两段构成 —— 不追加「上游 / 首字节 / 已静默」这类
/// 工程细节附注（等待态由状态词本身表达，见 `status_word_base`）。
pub(crate) fn compose_running_status_text(
    state: &TuiState,
    word: &str,
    elapsed: &str,
) -> Option<String> {
    if turn_lifecycle(state) != TurnLifecycle::Running {
        return None;
    }
    let elapsed = elapsed.trim();
    let trimmed = word.trim();
    let fallback;
    let word = if trimmed.is_empty() {
        fallback = RUNNING_STATUS_FALLBACK_WORD.to_string();
        fallback.as_str()
    } else {
        trimmed
    };
    // 幂等：状态词本身可能已以同一 elapsed 结尾（工具摘要带秒数）⇒ 不得拼成「1m20s  1m20s」。
    let text = if elapsed.is_empty() || word.ends_with(elapsed) {
        word.to_string()
    } else {
        format!("{word}  {elapsed}")
    };
    Some(text)
}

/// 契约 C10：隐藏过程态的「当前工具信息」。
///
/// 工具执行期取**最近一次工具调用**的展示内容（`format_tool_display` 产出：工具名 +
/// 参数摘要）压成一行；事件层已把该产物写进 `tool_activity`（单点真值），
/// 旧路径（直接 `add_tool_event` 写消息）回落末条 `ToolCall`。非工具执行期返回 `None`
/// （状态行保持既有「思考中/生成中 · 秒数」口径）。
pub fn hidden_tool_status_text(state: &TuiState, width: usize) -> Option<String> {
    let tool_name = match &state.runtime_mode {
        RuntimeMode::ExecutingTool(name) => clean_tool_name_display(name),
        _ => return None,
    };
    let detail = state.tool_activity.running().map(str::to_string).or_else(|| {
        state
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::ToolCall)
            .map(|message| message.content.replace('\n', " "))
            .map(|content| content.trim().to_string())
            .filter(|content| !content.is_empty())
    });
    let text = match detail {
        Some(content) => crate::tui::status_dwell::format_running_tool_status(&content),
        None => crate::tui::status_dwell::format_running_tool_status(&tool_name),
    };
    Some(truncate_status_text(&text, width))
}

/// 契约 C8：把当前显示偏好落盘（`/settings` 与 `Ctrl+O` 共用同一写入点）。
///
pub(crate) fn elapsed_label(state: &TuiState) -> String {
    state
        .turn_started_at
        .map(|t| format_elapsed_seconds(u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)))
        .unwrap_or_default()
}
