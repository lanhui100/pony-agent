use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PendingControlRequestKind {
    Interaction,
    Approval,
    /// P1-2：泛化挂起——等待外部事件/Webhook/定时回调唤醒。
    ExternalEvent,
    /// P1-2：泛化挂起——等待后台子任务/子代理完成回传。
    SubtaskWait,
}

/// O1-A（B1795745933149）：`ask_user` timed 形态默认前台等待秒数（120 秒）。
pub const DEFAULT_ASK_TIMEOUT_SECONDS: i64 = 120;

/// O1-A（B1795745933149）：`ask_user` 硬等（挂起本轮）哨兵值（`-1`）。
pub const ASK_HARD_WAIT_TIMEOUT_SECONDS: i64 = -1;

/// O1-A（B1795745933149）：`ask_user` timed 等待上限（3600 秒 / 1 小时）。
pub const MAX_ASK_TIMEOUT_SECONDS: i64 = 3600;

/// O1-A（B1795745933149）：`ask_user` 的等待语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskWaitMode {
    /// 传统硬等：立即以 `WaitingHost` 挂起本轮，直至宿主提交回答并恢复。
    HardWait,
    /// 有界前台等待：最多等待 `timeout_secs` 秒；若超时仍未回答，返回 `{pending: true, callId, requestId, message}`
    /// 让模型继续独立工作，同时问题保持 `Pending` 状态供用户随时作答。
    Timed { timeout_secs: u64 },
}

/// 解析 `ask_user` 入参中的 `timeoutSeconds`（缺省回退至 `default_timeout_seconds`）。
///
/// 约定：
/// - `-1`（或缺省且 `default_timeout_seconds` 为 `None`/`Some(-1)`）=> [`AskWaitMode::HardWait`]
/// - `0..=3600` => [`AskWaitMode::Timed`]
/// - 其他整数或非整数类型 => `Err(...)`（fail-closed）
pub fn parse_ask_wait_mode(
    arguments: &serde_json::Value,
    default_timeout_seconds: Option<i64>,
) -> Result<AskWaitMode, String> {
    let raw = match arguments.get("timeoutSeconds") {
        None | Some(serde_json::Value::Null) => default_timeout_seconds,
        Some(value) => {
            let Some(secs) = value.as_i64() else {
                return Err(format!(
                    "`timeoutSeconds` must be -1 or an integer in 0..={MAX_ASK_TIMEOUT_SECONDS}"
                ));
            };
            Some(secs)
        }
    };
    match raw {
        None | Some(ASK_HARD_WAIT_TIMEOUT_SECONDS) => Ok(AskWaitMode::HardWait),
        Some(secs) if (0..=MAX_ASK_TIMEOUT_SECONDS).contains(&secs) => {
            Ok(AskWaitMode::Timed { timeout_secs: u64::try_from(secs).unwrap_or(0) })
        }
        Some(other) => Err(format!(
            "`timeoutSeconds` value {other} is out of range (expected -1 or 0..={MAX_ASK_TIMEOUT_SECONDS})"
        )),
    }
}

#[cfg(test)]
mod ask_wait_mode_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_ask_wait_mode_handles_defaults_hard_wait_timed_and_invalid() {
        assert_eq!(parse_ask_wait_mode(&json!({"question": "hi"}), None), Ok(AskWaitMode::HardWait));
        assert_eq!(
            parse_ask_wait_mode(&json!({"question": "hi"}), Some(DEFAULT_ASK_TIMEOUT_SECONDS)),
            Ok(AskWaitMode::Timed { timeout_secs: 120 })
        );
        assert_eq!(
            parse_ask_wait_mode(
                &json!({"question": "hi", "timeoutSeconds": -1}),
                Some(DEFAULT_ASK_TIMEOUT_SECONDS)
            ),
            Ok(AskWaitMode::HardWait)
        );
        assert_eq!(
            parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": 0}), None),
            Ok(AskWaitMode::Timed { timeout_secs: 0 })
        );
        assert_eq!(
            parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": 3600}), None),
            Ok(AskWaitMode::Timed { timeout_secs: 3600 })
        );
        assert!(parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": -2}), None).is_err());
        assert!(parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": 3601}), None).is_err());
        assert!(parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": "120"}), None).is_err());
        assert!(parse_ask_wait_mode(&json!({"question": "hi", "timeoutSeconds": 1.5}), None).is_err());
    }
}
