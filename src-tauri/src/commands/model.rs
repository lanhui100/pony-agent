//! 会话级模型选择命令（契约 `model-selection-l2-l3` §1.2 / A5）。
//!
//! 为什么需要这条命令：桌面端切模型时，`providers.json` 的 `selected_model_id` 只是
//! **用户级偏好**（落盘、跨重启），它说明「下次启动默认用哪个」；而「本会话下一跳用哪个」
//! 是**另一份**进程内两态状态（`pending` / `last_used`）。只写前者，会话中途切换就永远
//! 不生效——消息流提示「已切换模型」，实际这一轮仍用旧模型。
//!
//! 本命令只负责写入那份额外事实，不碰落盘（落盘由前端既有的 `save_provider_registry` 负责）。

#![expect(clippy::needless_pass_by_value, reason = "Tauri command 参数反序列化要求按值传入")]

use tauri::State;

use crate::agent::control_plane::HostControlPlane;

/// 把「用户已选、尚未被真实调用消费」的模型选择写进会话级注册表。
///
/// 参数名（camelCase）与前端 `invoke("set_session_model_selection", {...})` 逐字对齐；
/// 改参数名会让前端静默失效（Tauri 参数缺失报的是运行时错误，不是编译错误）。
///
/// # 校验（契约 A5）
///
/// 三个身份字段任一为空/纯空白 ⇒ 返回 `Err` 且**不写入**。
/// 为什么不靠注册表内部的空值守卫兜底：那是最后一道防线（防静默污染），
/// 而 IPC 边界必须给出可诊断的失败——前端 fail-soft 会吞掉错误，只留一条 warn 日志，
/// 所以这里的错误文案是唯一的线索。
///
/// `reasoning_effort` 传非法字符串时按 `None` 处理而不是报错：它是**可选**信息，
/// 取值域由 provider 能力面演化（新增档位不该让旧前端整条写入失败），
/// 且 `None` 的语义是「未指定、交给 provider 默认」，不是「最低档」。
#[tauri::command]
pub(crate) fn set_session_model_selection(
    control_plane: State<'_, HostControlPlane>,
    session_id: String,
    provider_id: String,
    model_id: String,
    reasoning_effort: Option<String>,
) -> Result<(), String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err("set_session_model_selection: session_id 不能为空".to_string());
    }
    let provider_id = provider_id.trim();
    if provider_id.is_empty() {
        return Err("set_session_model_selection: provider_id 不能为空".to_string());
    }
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err("set_session_model_selection: model_id 不能为空".to_string());
    }

    control_plane
        .model_selection_registry()
        .set_pending(
            session_id,
            pony_agent_core::agent::model_selection::ModelSelection {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
                reasoning_effort: parse_reasoning_effort(reasoning_effort.as_deref()),
            },
        );
    Ok(())
}

/// 字符串 → 思考强度档位（大小写不敏感；未知值 ⇒ `None`）。
///
/// 大小写不敏感是为了容错前端历史值（`"High"`），而 `None` 而不是报错见命令文档。
///
/// 用 `ProviderReasoningEffort` 而不是 `pony_protocol::model_selection::ReasoningEffort`：
/// 本 crate 不直接依赖 `pony-protocol`，而前者是同一类型的公开别名
/// （`pony-provider` 的 `config::capabilities` 重导出），赋值处无需转换。
fn parse_reasoning_effort(raw: Option<&str>) -> Option<crate::agent::config::ProviderReasoningEffort> {
    use crate::agent::config::ProviderReasoningEffort;
    match raw?.trim().to_ascii_lowercase().as_str() {
        "low" => Some(ProviderReasoningEffort::Low),
        "medium" => Some(ProviderReasoningEffort::Medium),
        "high" => Some(ProviderReasoningEffort::High),
        "max" => Some(ProviderReasoningEffort::Max),
        _ => None,
    }
}
