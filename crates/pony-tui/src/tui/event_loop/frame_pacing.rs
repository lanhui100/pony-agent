//! TUI 帧节拍、事件合帧与无效鼠标事件过滤（B1797654294296）。
//!
//! 纯函数模块：无 TTY 依赖，单测可直接锁定以下契约：
//! 1. 仅转发有视觉或交互语义的鼠标事件（过滤 `MouseEventKind::Moved` 等空事件）；
//! 2. 区分「即时重绘（按键/粘贴/缩放/滚轮/终态）」与「节拍合帧（流式增量/动效/抽屉刷新）」；
//! 3. 节拍未到期时返回 `Defer(remaining)`，由主循环收紧 `recv_timeout` 保证尾帧准点落屏。

use std::time::Duration;

use crossterm::event::{MouseButton, MouseEventKind};

use crate::tui::UiEvent;

/// 流式/动画合帧最小间隔（约 30 FPS）：兼顾本地流畅度与 SSH+herdr 链路带宽压力。
pub(crate) const STREAMING_FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// 单轮主循环 `try_recv` 排空上限：防止极端高频事件流饿死渲染与 `SHUTDOWN_REQUESTED` 检测。
pub(crate) const MAX_EVENT_DRAIN_PER_TICK: usize = 256;

/// 重绘紧迫度（单调格：`None < Coalesced < Immediate`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedrawUrgency {
    /// 无需重绘。
    None,
    /// 可按 [`STREAMING_FRAME_INTERVAL`] 合帧的高频增量（流式块、思考增量、动效、后台摘要）。
    Coalesced,
    /// 必须立即落屏的交互/状态跃迁（按键、粘贴、点击/拖拽、缩放、轮次终态、弹窗）。
    Immediate,
}

impl RedrawUrgency {
    #[must_use]
    pub(crate) const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Immediate, _) | (_, Self::Immediate) => Self::Immediate,
            (Self::Coalesced, _) | (_, Self::Coalesced) => Self::Coalesced,
            (Self::None, Self::None) => Self::None,
        }
    }
}

/// 帧绘制裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DrawDecision {
    /// 当前无脏状态，跳过绘制。
    Skip,
    /// 立即执行一次同步绘制。
    DrawNow,
    /// 处于流式合帧窗口内，延迟指定时长后再绘制（调用方须将下次等待超时收紧至此值）。
    Defer(Duration),
}

/// 输入泵鼠标事件过滤：仅放行主循环实际消费的滚轮与左键按下/拖拽/抬起。
///
/// `MouseEventKind::Moved`、右键/中键、水平滚轮等事件在 TUI 中无任何视觉或状态副作用，
/// 在输入泵直接丢弃可避免唤醒主循环及触发空重绘。
#[must_use]
pub(crate) const fn should_forward_mouse_event(kind: MouseEventKind) -> bool {
    matches!(
        kind,
        MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::Down(MouseButton::Left)
            | MouseEventKind::Drag(MouseButton::Left)
            | MouseEventKind::Up(MouseButton::Left)
    )
}

/// 按事件语义判定默认重绘紧迫度。
///
/// - 后台会话流由 `route_background_session_stream` 按需置脏（此处返回 `None`）；
/// - `InputMouse` 由主循环命中分支按需置 `Immediate`（未命中空白区不重绘）；
/// - 高频流式事件归入 `Coalesced`，其余交互/终态事件归入 `Immediate`。
#[must_use]
pub(crate) fn classify_ui_event_urgency(
    event: &UiEvent,
    active_session_id: &str,
) -> RedrawUrgency {
    match event {
        UiEvent::SessionStream { session_id, event } => {
            if session_id == active_session_id {
                classify_inner_stream_urgency(event)
            } else {
                RedrawUrgency::None
            }
        }
        UiEvent::InputMouse(_) | UiEvent::SettlementReady { .. } => RedrawUrgency::None,
        other => classify_inner_stream_urgency(other),
    }
}

fn classify_inner_stream_urgency(event: &UiEvent) -> RedrawUrgency {
    match event {
        UiEvent::StreamSurfaceAppend(_) => RedrawUrgency::Coalesced,
        // 以下事件由各自消费分支在通过过期/跨会话/命中过滤后按需调用 mark_coalesced / mark_immediate：
        UiEvent::InputMouse(_)
        | UiEvent::SettlementReady { .. }
        | UiEvent::StreamDelta(_)
        | UiEvent::StreamReasoning(_)
        | UiEvent::StreamToolCall(_)
        | UiEvent::StreamToolResult(_)
        | UiEvent::ProviderPhase(_)
        | UiEvent::ProviderRetry { .. }
        | UiEvent::GoalUpdated { .. }
        | UiEvent::GoalRoundsStopped { .. }
        | UiEvent::AutoTitleFinished { .. } => RedrawUrgency::None,
        _ => RedrawUrgency::Immediate,
    }
}

/// 根据当前脏紧迫度与距上次绘制耗时，决定本轮立即绘制还是合帧延迟。
#[must_use]
pub(crate) fn decide_draw(
    urgency: RedrawUrgency,
    elapsed_since_draw: Duration,
    min_interval: Duration,
) -> DrawDecision {
    match urgency {
        RedrawUrgency::None => DrawDecision::Skip,
        RedrawUrgency::Immediate => DrawDecision::DrawNow,
        RedrawUrgency::Coalesced => {
            if elapsed_since_draw >= min_interval {
                DrawDecision::DrawNow
            } else {
                DrawDecision::Defer(min_interval.saturating_sub(elapsed_since_draw))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

    #[test]
    fn mouse_filter_drops_moved_and_unhandled_buttons() {
        assert!(!should_forward_mouse_event(MouseEventKind::Moved));
        assert!(!should_forward_mouse_event(MouseEventKind::Down(
            MouseButton::Right
        )));
        assert!(!should_forward_mouse_event(MouseEventKind::Down(
            MouseButton::Middle
        )));
        assert!(!should_forward_mouse_event(MouseEventKind::ScrollLeft));
        assert!(!should_forward_mouse_event(MouseEventKind::ScrollRight));

        assert!(should_forward_mouse_event(MouseEventKind::ScrollUp));
        assert!(should_forward_mouse_event(MouseEventKind::ScrollDown));
        assert!(should_forward_mouse_event(MouseEventKind::Down(
            MouseButton::Left
        )));
        assert!(should_forward_mouse_event(MouseEventKind::Drag(
            MouseButton::Left
        )));
        assert!(should_forward_mouse_event(MouseEventKind::Up(
            MouseButton::Left
        )));
    }

    #[test]
    fn urgency_merge_prefers_immediate_over_coalesced() {
        assert_eq!(
            RedrawUrgency::None.merge(RedrawUrgency::None),
            RedrawUrgency::None
        );
        assert_eq!(
            RedrawUrgency::None.merge(RedrawUrgency::Coalesced),
            RedrawUrgency::Coalesced
        );
        assert_eq!(
            RedrawUrgency::Coalesced.merge(RedrawUrgency::Immediate),
            RedrawUrgency::Immediate
        );
        assert_eq!(
            RedrawUrgency::Immediate.merge(RedrawUrgency::Coalesced),
            RedrawUrgency::Immediate
        );
    }

    #[test]
    fn classify_separates_streaming_input_mouse_and_background_sessions() {
        let key_evt = UiEvent::InputKey(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(
            classify_ui_event_urgency(&key_evt, "s1"),
            RedrawUrgency::Immediate
        );

        let delta_evt = UiEvent::StreamDelta("hi".to_string());
        assert_eq!(
            classify_ui_event_urgency(&delta_evt, "s1"),
            RedrawUrgency::None
        );

        let surface_evt = UiEvent::SessionStream {
            session_id: "s1".to_string(),
            event: Box::new(UiEvent::StreamSurfaceAppend(42)),
        };
        assert_eq!(
            classify_ui_event_urgency(&surface_evt, "s1"),
            RedrawUrgency::Coalesced
        );

        let fg_completed = UiEvent::SessionStream {
            session_id: "s1".to_string(),
            event: Box::new(UiEvent::StreamCompleted),
        };
        assert_eq!(
            classify_ui_event_urgency(&fg_completed, "s1"),
            RedrawUrgency::Immediate
        );

        let bg_wrapped = UiEvent::SessionStream {
            session_id: "s2".to_string(),
            event: Box::new(UiEvent::StreamDelta("bg".to_string())),
        };
        assert_eq!(
            classify_ui_event_urgency(&bg_wrapped, "s1"),
            RedrawUrgency::None
        );

        let mouse_evt = UiEvent::InputMouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(
            classify_ui_event_urgency(&mouse_evt, "s1"),
            RedrawUrgency::None
        );
    }

    #[test]
    fn decide_draw_paces_coalesced_and_never_delays_immediate() {
        let interval = Duration::from_millis(33);
        assert_eq!(
            decide_draw(RedrawUrgency::None, Duration::ZERO, interval),
            DrawDecision::Skip
        );
        assert_eq!(
            decide_draw(RedrawUrgency::Immediate, Duration::from_millis(1), interval),
            DrawDecision::DrawNow
        );
        assert_eq!(
            decide_draw(RedrawUrgency::Coalesced, Duration::from_millis(10), interval),
            DrawDecision::Defer(Duration::from_millis(23))
        );
        assert_eq!(
            decide_draw(RedrawUrgency::Coalesced, Duration::from_millis(33), interval),
            DrawDecision::DrawNow
        );
    }
}
