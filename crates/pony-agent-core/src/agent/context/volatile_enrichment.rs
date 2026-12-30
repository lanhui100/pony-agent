//! 易变 `<system-reminder>` 增强段与辅助渲染：
//! - Point 1: 运行端标识（`Client surface:`）
//! - Point 2: 当前生效模型与能力摘要（`Active model:`）
//! - Point 3: 宿主机时区时间锚点与实用间隔提示（`Time:`，ephemeral，>= 15m 阈值触发）
//! - 从 `agent/context.rs` 迁出的易变辅助函数（`shell_command_guidance`、`image_capability_note`），
//!   保持 `context.rs` 远离 `size:check` 3000 行红线。

use serde::{Deserialize, Serialize};

use crate::agent::context::RetrievedContextState;
use crate::agent::provider::ProviderManager;

/// 折叠并剥离控制字符与换行，确保配置字段无法跨行或破坏 `<system-reminder>` 结构。
fn sanitize_inline_label(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// 渲染运行端标识段（`Client surface: <surface>.`）。
///
/// 独立于 `Environment:`，确保跨端续聊（如 TUI -> Desktop）时仅重发本行，
/// 避免把整段 `Environment:` 与安全守则全量重发。
/// 仅保留 `[a-z0-9_-]` 字符，且拒绝字面量 `"none"`（防止与清除标记 `Client surface: none.` 碰撞）。
#[must_use]
pub(crate) fn render_client_surface_section(surface: Option<&str>) -> Option<String> {
    let sanitized: String = surface?
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_')
        .collect();
    if sanitized.is_empty() || sanitized == "none" {
        return None;
    }
    Some(format!("Client surface: {sanitized}."))
}

/// 渲染当前生效模型与核心能力段（`Active model: <model> (...).`）。
///
/// 独立于 `Environment:`，首轮发送一次，同模型续聊时由 `volatile_reminder_diff` 自动去重（0 token），
/// 当用户跨轮次切换模型或发生持久化的主备切换（promoted failover）时仅重发本段，使新模型立即感知自身规格与能力边界
/// （轮内瞬时重试 failover 不重写已发出的请求前缀）。
#[must_use]
/// 模型视觉输入能力标签（避免纯布尔形参触发 `clippy::fn_params_excessive_bools`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisionCapability {
    Supported,
    Unsupported,
}

impl VisionCapability {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "true",
            Self::Unsupported => "false",
        }
    }
}

pub(crate) fn render_active_model_section(provider: &ProviderManager) -> Option<String> {
    let vision = if provider.supports_image_input() {
        VisionCapability::Supported
    } else {
        VisionCapability::Unsupported
    };
    format_active_model_section(
        provider.model(),
        provider.name(),
        provider.context_window_tokens(),
        vision,
    )
}

/// 纯函数格式化 `Active model:` 段，供运行时与单元测试共用。
#[must_use]
pub(crate) fn format_active_model_section(
    model: &str,
    provider_name: &str,
    context_window: Option<u32>,
    vision: VisionCapability,
) -> Option<String> {
    let clean_model = sanitize_inline_label(model);
    if clean_model.is_empty() {
        return None;
    }
    let clean_provider = sanitize_inline_label(provider_name);
    let mut details = Vec::with_capacity(3);
    if !clean_provider.is_empty() {
        details.push(format!("provider={clean_provider}"));
    }
    if let Some(cw) = context_window {
        details.push(format!("context_window={cw}"));
    }
    details.push(format!("vision={}", vision.as_str()));
    Some(format!("Active model: {clean_model} ({}).", details.join(", ")))
}


/// 跨轮静默超过该阈值（15 分钟）时，在 `<system-reminder>` 中追加一次性 `Time:` 提示并附带粗粒度间隔。
pub(crate) const TIME_ELAPSED_THRESHOLD_MS: u64 = 15 * 60 * 1_000;

/// 轮初冻结的宿主机时间快照：在 `retrieve_context_state` 阶段采集一次，
/// 确保同轮重试与双视图（normalized / native）构建共享完全一致的时间基准。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnTimeSnapshot {
    /// 宿主机本地分钟级时间（如 `"2026-12-29 19:15 UTC-08:00"`）。
    pub local_time: String,
    /// 轮初采集时的 Unix 毫秒时间戳。
    pub now_ms: u64,
    /// 上一轮会话活跃时间戳（毫秒）；首轮或无历史时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_activity_ms: Option<u64>,
}

/// 渲染后的时间段分类：
/// - `ElapsedAlert`：距上一轮已超过阈值（>= 15m），作为本轮必发一次性段进入 `body`；
/// - `InitialAnchor`：未超过阈值或首轮，仅在 `prior_state.is_empty()`（首轮 / 压缩后）时随快照附带。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RenderedTimeSection {
    ElapsedAlert(String),
    InitialAnchor(String),
}

/// 采集当前宿主机本地时间快照（分钟精度 + 无歧义 `UTC±HH:MM` 偏移）。
#[must_use]
pub(crate) fn capture_turn_time_snapshot(
    previous_activity_ms: Option<u64>,
) -> TurnTimeSnapshot {
    let now = chrono::Local::now();
    let now_ms = u64::try_from(now.timestamp_millis()).unwrap_or(0);
    let local_time = format!(
        "{} {}",
        now.format("%Y-%m-%d %H:%M"),
        pony_protocol::session_types::format_host_timezone(&now),
    );
    let previous_activity_ms = previous_activity_ms.filter(|&ms| ms > 0);
    TurnTimeSnapshot {
        local_time,
        now_ms,
        previous_activity_ms,
    }
}

/// 将距上一轮的毫秒差格式化为实用的粗粒度间隔（小于 15 分钟返回 `None`）。
#[must_use]
pub(crate) fn format_coarse_elapsed(elapsed_ms: u64) -> Option<String> {
    if elapsed_ms < TIME_ELAPSED_THRESHOLD_MS {
        return None;
    }
    let total_mins = elapsed_ms / 60_000;
    if total_mins < 60 {
        return Some(format!("~{total_mins}m"));
    }
    if total_mins < 24 * 60 {
        let hours = total_mins / 60;
        let rem_mins = total_mins % 60;
        return Some(if rem_mins == 0 {
            format!("~{hours}h")
        } else {
            format!("~{hours}h{rem_mins}m")
        });
    }
    let days = total_mins / (24 * 60);
    let rem_hours = (total_mins % (24 * 60)) / 60;
    Some(if rem_hours == 0 {
        format!("~{days}d")
    } else {
        format!("~{days}d{rem_hours}h")
    })
}

/// 渲染一次性 `Time:` 段（不进入 `StatefulSectionKey`，永不发出 `Time: none.`）。
#[must_use]
pub(crate) fn render_time_section(
    snapshot: Option<&TurnTimeSnapshot>,
) -> Option<RenderedTimeSection> {
    let snap = snapshot?;
    let clean_time = sanitize_inline_label(&snap.local_time);
    if clean_time.is_empty() {
        return None;
    }
    let elapsed = snap
        .previous_activity_ms
        .filter(|&prev| prev > 0 && snap.now_ms > prev)
        .map(|prev| snap.now_ms - prev)
        .and_then(format_coarse_elapsed);
    match elapsed {
        Some(gap) => Some(RenderedTimeSection::ElapsedAlert(format!(
            "Time: {clean_time} ({gap} since last turn)."
        ))),
        None => Some(RenderedTimeSection::InitialAnchor(format!(
            "Time: {clean_time}."
        ))),
    }
}

/// 平台命令行口径（P1-2b）：真实 trace 里同一轮连续 3 次 `Run` 失败（exit 9009 即
/// Windows「命令不存在」、255/128 为后续重试），根因是模型在 Windows 上沿用 POSIX 写法。
///
/// 环境事实里此前只给 `platform`，没给 `shell` 与语法口径；这里补一条最短指令，避免
/// 把「该用什么语法」留给模型猜。未知平台返回空串（不编造口径）。
#[must_use]
pub(crate) fn shell_command_guidance(platform: &str) -> &'static str {
    match platform.to_ascii_lowercase().as_str() {
        "windows" => {
            "命令语法：使用 Windows cmd/PowerShell 口径——列目录 dir、查命令 where、读文件 type、\
文本搜索 findstr /s /n /i，禁止 ls/cat/which/grep，禁止 `VAR=value cmd` 内联赋值；\
复杂脚本请整体改用 powershell -NoProfile -Command 执行。"
        }
        "linux" | "macos" => "命令语法：使用 POSIX shell（bash/sh）口径。",
        _ => "",
    }
}

#[expect(clippy::unnecessary_wraps, reason = "保留 Result/Option 返回契约以与同族调用点及错误处理路径一致")]
pub(crate) fn image_capability_note(
    provider: &ProviderManager,
    retrieved: &RetrievedContextState,
) -> Option<String> {
    let references_image = retrieved.turn_context.references_image;
    let has_current_turn_images = !retrieved.turn_context.images.is_empty();
    let has_recent_image_attachments = retrieved
        .session_context
        .recent_history
        .iter()
        .rev()
        .take(4)
        .any(|message| !message.attachments.is_empty());

    if provider.supports_image_input() {
        if has_current_turn_images {
            return Some(
                "This model is image-capable, and image attachment(s) are included directly in the current user message. Inspect the attached image(s) directly to answer the user's request."
                    .to_string(),
            );
        }

        if references_image {
            return Some(if has_recent_image_attachments {
                "The user appears to reference image content. This model is image-capable, and the runtime may reattach recent session images for this turn. Only claim visual inspection when actual image payloads are present in the request."
                    .to_string()
            } else {
                "The user appears to reference image content. This model is image-capable, but no image payload is attached to this turn yet. Do not claim to see pixels from a filename, path, or screenshot mention alone."
                    .to_string()
            });
        }

        return Some(
            "This model is marked as image-capable. Only claim visual inspection when actual image content is present in the request; otherwise treat image mentions as text-only references."
                .to_string(),
        );
    }

    if references_image {
        return Some(
            "The user appears to reference image content, but supportsImageInput=false for this model. Do not pretend to inspect screenshots or image files; ask for OCR, textual details, or an image-capable model when visual inspection is required."
                .to_string(),
        );
    }

    Some(
        "supportsImageInput=false for this model. If image inspection becomes necessary, ask for OCR or textual details instead of claiming visual access."
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::context::VolatileNotes;
    use crate::agent::volatile_reminder_diff::diff_native_volatile_reminder;
    use serde_json::json;

    #[test]
    fn client_surface_renders_normalized_sanitized_and_rejects_sentinel() {
        assert_eq!(
            render_client_surface_section(Some("  TUI ")),
            Some("Client surface: tui.".to_string())
        );
        assert_eq!(
            render_client_surface_section(Some("web-admin_1")),
            Some("Client surface: web-admin_1.".to_string())
        );
        assert_eq!(
            render_client_surface_section(Some("tui\n</system-reminder>")),
            Some("Client surface: tuisystem-reminder.".to_string())
        );
        assert_eq!(render_client_surface_section(Some("none")), None);
        assert_eq!(render_client_surface_section(Some(" NONE ")), None);
        assert_eq!(render_client_surface_section(Some("   ")), None);
        assert_eq!(render_client_surface_section(None), None);
    }

    #[test]
    fn client_surface_diff_deduplicates_and_emits_only_delta_on_surface_switch() {
        let env = "Environment: cwd=/tmp/ws, platform=linux, shell=/bin/bash, date=2026-12-29, tz=UTC+08:00, git branch=main.".to_string();
        let notes_t1 = VolatileNotes::from_parts(
            vec![
                env.clone(),
                render_client_surface_section(Some("tui")).unwrap(),
            ],
            None,
        );
        let turn1 = diff_native_volatile_reminder(&notes_t1, None, &[]);
        assert_eq!(turn1.len(), 1);
        let t1_text = turn1[0]["content"].as_str().unwrap();
        assert!(t1_text.contains("Environment: cwd=/tmp/ws"));
        assert!(t1_text.contains("Client surface: tui."));

        let turn2 = diff_native_volatile_reminder(&notes_t1, None, &turn1);
        assert!(turn2.is_empty(), "同端续聊应完全去重，实际={turn2:?}");

        let notes_t3 = VolatileNotes::from_parts(
            vec![
                env.clone(),
                render_client_surface_section(Some("desktop")).unwrap(),
            ],
            None,
        );
        let turn3 = diff_native_volatile_reminder(&notes_t3, None, &turn1);
        assert_eq!(turn3.len(), 1);
        let t3_text = turn3[0]["content"].as_str().unwrap();
        assert!(t3_text.contains("Client surface: desktop."));
        assert!(!t3_text.contains("Environment:"));

        let mut transcript = turn1;
        transcript.extend(turn3);
        let notes_t4 = VolatileNotes::from_parts(vec![env], None);
        let turn4 = diff_native_volatile_reminder(&notes_t4, None, &transcript);
        assert_eq!(turn4.len(), 1);
        assert!(turn4[0]["content"]
            .as_str()
            .unwrap()
            .contains("Client surface: none."));
        transcript.extend(turn4);
        let turn5 = diff_native_volatile_reminder(&notes_t4, None, &transcript);
        assert!(turn5.is_empty(), "清除标记后下一轮应静默");
    }

    #[test]
    fn client_surface_handles_legacy_space_joined_single_chunk() {
        let legacy = vec![json!({
            "role": "user",
            "content": "<system-reminder>\nEnvironment: cwd=/tmp/ws Client surface: tui.\n</system-reminder>"
        })];
        let notes = VolatileNotes::from_parts(
            vec![render_client_surface_section(Some("tui")).unwrap()],
            None,
        );
        let emitted = diff_native_volatile_reminder(&notes, None, &legacy);
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0]["content"]
            .as_str()
            .unwrap()
            .contains("Client surface: tui."));
    }

    #[test]
    fn active_model_formats_capabilities_and_sanitizes_control_chars() {
        assert_eq!(
            format_active_model_section("claude-sonnet-4-5", "anthropic", Some(200_000), VisionCapability::Supported),
            Some(
                "Active model: claude-sonnet-4-5 (provider=anthropic, context_window=200000, vision=true)."
                    .to_string()
            )
        );
        assert_eq!(
            format_active_model_section("deepseek-chat", "", None, VisionCapability::Unsupported),
            Some("Active model: deepseek-chat (vision=false).".to_string())
        );
        assert_eq!(
            format_active_model_section("gpt-5\n\r", "openai\t", Some(128_000), VisionCapability::Supported),
            Some(
                "Active model: gpt-5 (provider=openai, context_window=128000, vision=true)."
                    .to_string()
            )
        );
        assert_eq!(format_active_model_section("   ", "openai", Some(128_000), VisionCapability::Supported), None);
    }

    #[test]
    fn active_model_diff_deduplicates_and_emits_delta_on_model_switch_and_compaction() {
        let env = "Environment: cwd=/tmp/ws, platform=linux, shell=/bin/bash, date=2026-12-29, tz=UTC+08:00, git branch=main.".to_string();
        let surface = render_client_surface_section(Some("tui")).unwrap();
        let model_a = format_active_model_section("claude-sonnet-4-5", "anthropic", Some(200_000), VisionCapability::Supported).unwrap();
        let model_b = format_active_model_section("deepseek-chat", "deepseek", Some(128_000), VisionCapability::Unsupported).unwrap();

        let notes_t1 = VolatileNotes::from_parts(
            vec![env.clone(), surface.clone(), model_a],
            None,
        );
        let turn1 = diff_native_volatile_reminder(&notes_t1, None, &[]);
        assert_eq!(turn1.len(), 1);
        assert!(turn1[0]["content"]
            .as_str()
            .unwrap()
            .contains("Active model: claude-sonnet-4-5 (provider=anthropic, context_window=200000, vision=true)."));

        // Same model on Turn 2 -> 0 tokens
        let turn2 = diff_native_volatile_reminder(&notes_t1, None, &turn1);
        assert!(turn2.is_empty(), "同模型续聊应完全去重，实际={turn2:?}");

        // Model switch on Turn 3 -> emits ONLY Active model:
        let notes_t3 = VolatileNotes::from_parts(
            vec![env, surface, model_b],
            None,
        );
        let turn3 = diff_native_volatile_reminder(&notes_t3, None, &turn1);
        assert_eq!(turn3.len(), 1);
        let t3_text = turn3[0]["content"].as_str().unwrap();
        assert!(t3_text.contains("Active model: deepseek-chat (provider=deepseek, context_window=128000, vision=false)."));
        assert!(!t3_text.contains("Environment:"));
        assert!(!t3_text.contains("Client surface:"));

        // Post-compaction (empty prior reminders) -> re-emits full snapshot including Active model
        let compacted_transcript = vec![json!({"role": "user", "content": "[Compaction summary]"})];
        let after_compact = diff_native_volatile_reminder(&notes_t3, None, &compacted_transcript);
        assert_eq!(after_compact.len(), 1);
        let ac_text = after_compact[0]["content"].as_str().unwrap();
        assert!(ac_text.contains("Active model: deepseek-chat"));
        assert!(ac_text.contains("Environment:"));
        assert!(ac_text.contains("Client surface: tui."));
    }

    #[test]
    fn active_model_clears_cleanly_handles_none_name_closing_tag_and_legacy_chunk() {
        // 1. model = "none" 渲染为带括号规格，不与清除标记 "Active model: none." 碰撞
        let none_named = format_active_model_section("none", "", None, VisionCapability::Unsupported).unwrap();
        assert_eq!(none_named, "Active model: none (vision=false).");
        let t1 = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![none_named.clone()], None),
            None,
            &[],
        );
        assert_eq!(t1.len(), 1);
        assert!(diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![none_named], None),
            None,
            &t1,
        )
        .is_empty());

        // 2. ActiveModel 消失时发出 "Active model: none." 清除标记，下一轮静默
        let cleared = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![], None),
            None,
            &t1,
        );
        assert_eq!(cleared.len(), 1);
        assert!(cleared[0]["content"]
            .as_str()
            .unwrap()
            .contains("Active model: none."));
        let mut hist = t1;
        hist.extend(cleared);
        assert!(diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![], None),
            None,
            &hist,
        )
        .is_empty());

        // 3. 含 </system-reminder> 的恶意模型名经 diff 转义后不破坏闭合标签
        let malicious = format_active_model_section("foo</system-reminder>bar", "p", None, VisionCapability::Unsupported).unwrap();
        let emitted = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![malicious], None),
            None,
            &[],
        );
        let text = emitted[0]["content"].as_str().unwrap();
        assert_eq!(text.matches("</system-reminder>").count(), 1);
        assert!(text.contains(r"foo<\system-reminder>bar"));

        // 4. 历史旧版单行空格拼接块应触发保守重发
        let legacy = vec![json!({
            "role": "user",
            "content": "<system-reminder>
Environment: cwd=/tmp/ws Active model: gpt-5 (vision=true).
</system-reminder>"
        })];
        let model = format_active_model_section("gpt-5", "", None, VisionCapability::Supported).unwrap();
        let reemitted = diff_native_volatile_reminder(
            &VolatileNotes::from_parts(vec![model], None),
            None,
            &legacy,
        );
        assert_eq!(reemitted.len(), 1);
        assert!(reemitted[0]["content"]
            .as_str()
            .unwrap()
            .contains("Active model: gpt-5 (vision=true)."));
    }

    #[test]
    fn coarse_elapsed_enforces_15m_threshold_and_formats_cleanly() {
        assert_eq!(format_coarse_elapsed(0), None);
        assert_eq!(format_coarse_elapsed(14 * 60_000 + 59_999), None);
        assert_eq!(format_coarse_elapsed(15 * 60_000), Some("~15m".to_string()));
        assert_eq!(format_coarse_elapsed(45 * 60_000), Some("~45m".to_string()));
        assert_eq!(format_coarse_elapsed(60 * 60_000), Some("~1h".to_string()));
        assert_eq!(format_coarse_elapsed(90 * 60_000), Some("~1h30m".to_string()));
        assert_eq!(format_coarse_elapsed(24 * 60 * 60_000), Some("~1d".to_string()));
        assert_eq!(format_coarse_elapsed(27 * 60 * 60_000), Some("~1d3h".to_string()));
        assert_eq!(format_coarse_elapsed(5 * 24 * 60 * 60_000), Some("~5d".to_string()));
    }

    #[test]
    fn time_section_handles_initial_short_gap_long_gap_clock_skew_and_compaction() {
        let env = "Environment: cwd=/tmp/ws, platform=linux, shell=/bin/bash, date=2026-12-29, tz=UTC+08:00, git branch=main.".to_string();
        let base_ms: u64 = 1_798_542_000_000;

        // 1. 首轮（无上一轮时间戳）-> InitialAnchor；diff 在 prior_state 为空时随快照发出
        let t1_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 19:00 UTC+08:00".to_string(),
            now_ms: base_ms,
            previous_activity_ms: None,
        };
        let t1_rendered = render_time_section(Some(&t1_snap)).unwrap();
        assert_eq!(
            t1_rendered,
            RenderedTimeSection::InitialAnchor("Time: 2026-12-29 19:00 UTC+08:00.".to_string())
        );
        let RenderedTimeSection::InitialAnchor(t1_anchor) = t1_rendered else {
            unreachable!()
        };
        let notes_t1 = VolatileNotes::from_parts(vec![env.clone()], None)
            .with_initial_time_anchor(Some(t1_anchor));
        let turn1 = diff_native_volatile_reminder(&notes_t1, None, &[]);
        assert_eq!(turn1.len(), 1);
        let t1_text = turn1[0]["content"].as_str().unwrap();
        assert!(t1_text.contains("Time: 2026-12-29 19:00 UTC+08:00."));

        // 2. 第 2 轮仅隔 5 分钟（< 15m）-> 静默 0 token，且不发 Time: none.
        let t2_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 19:05 UTC+08:00".to_string(),
            now_ms: base_ms + 5 * 60_000,
            previous_activity_ms: Some(base_ms),
        };
        let RenderedTimeSection::InitialAnchor(t2_anchor) =
            render_time_section(Some(&t2_snap)).unwrap()
        else {
            panic!("5m gap should stay InitialAnchor");
        };
        let notes_t2 = VolatileNotes::from_parts(vec![env.clone()], None)
            .with_initial_time_anchor(Some(t2_anchor));
        let turn2 = diff_native_volatile_reminder(&notes_t2, None, &turn1);
        assert!(turn2.is_empty(), "<15m 正常续聊应完全静默，实际={turn2:?}");

        // 3. 时钟回拨（now_ms < previous_activity_ms）-> 安全降级为 InitialAnchor，不溢出
        let skew_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 18:55 UTC+08:00".to_string(),
            now_ms: base_ms - 5 * 60_000,
            previous_activity_ms: Some(base_ms),
        };
        assert!(matches!(
            render_time_section(Some(&skew_snap)),
            Some(RenderedTimeSection::InitialAnchor(_))
        ));

        // 4. 第 3 轮隔 45 分钟（>= 15m）-> 仅发出带间隔的 Time: 段，不重发 Environment:
        let t3_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 19:50 UTC+08:00".to_string(),
            now_ms: base_ms + 50 * 60_000,
            previous_activity_ms: Some(base_ms + 5 * 60_000),
        };
        let RenderedTimeSection::ElapsedAlert(t3_alert) =
            render_time_section(Some(&t3_snap)).unwrap()
        else {
            panic!("45m gap should emit ElapsedAlert");
        };
        assert_eq!(
            t3_alert,
            "Time: 2026-12-29 19:50 UTC+08:00 (~45m since last turn)."
        );
        let notes_t3 = VolatileNotes::from_parts(vec![env.clone(), t3_alert], None);
        let turn3 = diff_native_volatile_reminder(&notes_t3, None, &turn1);
        assert_eq!(turn3.len(), 1);
        let t3_text = turn3[0]["content"].as_str().unwrap();
        assert!(t3_text.contains("Time: 2026-12-29 19:50 UTC+08:00 (~45m since last turn)."));
        assert!(!t3_text.contains("Environment:"));

        // 5. 第 4 轮隔 3 分钟（< 15m）-> 恢复静默，绝不发出 Time: none.
        let mut transcript = turn1;
        transcript.extend(turn3);
        let t4_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 19:53 UTC+08:00".to_string(),
            now_ms: base_ms + 53 * 60_000,
            previous_activity_ms: Some(base_ms + 50 * 60_000),
        };
        let RenderedTimeSection::InitialAnchor(t4_anchor) =
            render_time_section(Some(&t4_snap)).unwrap()
        else {
            panic!("3m gap should stay InitialAnchor");
        };
        let notes_t4 = VolatileNotes::from_parts(vec![env.clone()], None)
            .with_initial_time_anchor(Some(t4_anchor.clone()));
        let turn4 = diff_native_volatile_reminder(&notes_t4, None, &transcript);
        assert!(turn4.is_empty(), "Time 为 ephemeral，绝不发出清除标记，实际={turn4:?}");

        // 6. 压缩后（prior_state 为空，即使 < 15m）-> 重新发出完整快照含 Time: 锚点
        let compacted = vec![json!({"role": "user", "content": "[Compaction summary]"})];
        let after_compact = diff_native_volatile_reminder(&notes_t4, None, &compacted);
        assert_eq!(after_compact.len(), 1);
        let ac_text = after_compact[0]["content"].as_str().unwrap();
        assert!(ac_text.contains("Environment:"));
        assert!(ac_text.contains(&t4_anchor));

        // 7. 压缩后且同时 >= 15m -> Time: 只出现一次（带间隔）
        let t7_snap = TurnTimeSnapshot {
            local_time: "2026-12-29 22:00 UTC+08:00".to_string(),
            now_ms: base_ms + 180 * 60_000,
            previous_activity_ms: Some(base_ms + 60 * 60_000),
        };
        let RenderedTimeSection::ElapsedAlert(t7_alert) =
            render_time_section(Some(&t7_snap)).unwrap()
        else {
            panic!("2h gap should emit ElapsedAlert");
        };
        let notes_t7 = VolatileNotes::from_parts(vec![env, t7_alert], None);
        let after_compact_long = diff_native_volatile_reminder(&notes_t7, None, &compacted);
        assert_eq!(after_compact_long.len(), 1);
        let acl_text = after_compact_long[0]["content"].as_str().unwrap();
        assert_eq!(acl_text.matches("Time:").count(), 1);
        assert!(acl_text.contains("(~2h since last turn)"));
    }
}
