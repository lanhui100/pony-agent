//! 全局 TUI 国际化（i18n）基础接口层（预留未来多语言专项扩展）。
//!
//! 设计契约：
//! - 位于 `crate::tui::i18n`（全局而非仅限工坊模式），供消息流、工坊模式、状态条、抽屉等统一复用；
//! - 本轮仅建立极简、零堆分配的静态文案表接口（`Locale` + `UiStrings` + 角色名本地化映射），
//!   默认采用简体中文（`Locale::ZhCn`），不改变内部协议键（`agent_key` / `target` / `session_id`）。

/// TUI 支持的语言区域（默认简体中文，预留英文等后续专项扩展）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Locale {
    #[default]
    ZhCn,
    EnUs,
}

impl Locale {
    /// 从标准语言标签（如 `zh-CN` / `zh_CN.UTF-8` / `en-US`）解析语言区域，未知值回退中文。
    #[must_use]
    pub fn from_tag(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.starts_with("en") {
            Self::EnUs
        } else {
            Self::ZhCn
        }
    }

    /// 从环境变量 `PONY_LOCALE` 探测语言区域；未设置时默认 `ZhCn`。
    #[must_use]
    pub fn detect_from_env() -> Self {
        std::env::var("PONY_LOCALE")
            .ok()
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map_or(Self::ZhCn, Self::from_tag)
    }
}

/// 智能体角色文案表。
#[derive(Debug, Clone, Copy)]
pub struct RoleStrings {
    pub lead: &'static str,
    pub teammate: &'static str,
    pub subagent: &'static str,
}

/// 智能体运行态简短状态词表（用于卡片首行状态徽标与状态条复用）。
#[derive(Debug, Clone, Copy)]
pub struct AgentStateStrings {
    pub needs_you: &'static str,
    pub thinking: &'static str,
    pub waiting_response: &'static str,
    pub generating: &'static str,
    pub running: &'static str,
    pub preparing: &'static str,
    pub stopping: &'static str,
    pub error: &'static str,
    pub interrupted: &'static str,
    pub idle: &'static str,
}

/// 全局 TUI 文案表入口（未来多语言专项可按模块逐步扩充字段）。
#[derive(Debug, Clone, Copy)]
pub struct UiStrings {
    pub roles: RoleStrings,
    pub agent_state: AgentStateStrings,
}

const ZH_CN_STRINGS: UiStrings = UiStrings {
    roles: RoleStrings {
        lead: "主理",
        teammate: "搭档",
        subagent: "外援",
    },
    agent_state: AgentStateStrings {
        needs_you: "待拍板",
        thinking: "思考中",
        waiting_response: "等待响应",
        generating: "生成中",
        running: "执行中",
        preparing: "准备中",
        stopping: "收口中",
        error: "异常",
        interrupted: "已中断",
        idle: "空闲",
    },
};

const EN_US_STRINGS: UiStrings = UiStrings {
    roles: RoleStrings {
        lead: "Lead",
        teammate: "Teammate",
        subagent: "Subagent",
    },
    agent_state: AgentStateStrings {
        needs_you: "Needs you",
        thinking: "Thinking",
        waiting_response: "Waiting",
        generating: "Generating",
        running: "Running",
        preparing: "Preparing",
        stopping: "Stopping",
        error: "Error",
        interrupted: "Interrupted",
        idle: "Idle",
    },
};

/// 获取指定语言区域的全局静态文案表。
#[must_use]
pub const fn ui_strings(locale: Locale) -> &'static UiStrings {
    match locale {
        Locale::ZhCn => &ZH_CN_STRINGS,
        Locale::EnUs => &EN_US_STRINGS,
    }
}

/// 将常见内置英文默认角色词映射为中文展示名（仅作用于展示层，绝不改动内部路由键）。
fn builtin_role_zh(token: &str) -> Option<&'static str> {
    match token {
        "lead" | "coordinator" | "orchestrator" => Some("主理"),
        "architect" => Some("架构师"),
        "researcher" | "explorer" => Some("研究员"),
        "reviewer" | "auditor" => Some("审查员"),
        "coder" | "developer" | "engineer" | "implementer" => Some("开发"),
        "frontend" | "ui" => Some("前端"),
        "backend" => Some("后端"),
        "tester" | "qa" => Some("测试"),
        "planner" => Some("规划师"),
        "writer" | "docs" | "doc" => Some("文档"),
        "security" | "sec" => Some("安全"),
        "analyst" => Some("分析师"),
        "debugger" => Some("排障"),
        "devops" | "infra" => Some("运维"),
        "worker" | "agent" | "helper" | "assistant" => Some("协作者"),
        _ => None,
    }
}

/// 将智能体展示名按当前语言区域本地化：
/// - `is_lead = true` 时直接返回当前语言的主理角色名（中文「主理」/ 英文 `Lead`）；
/// - 简体中文下，若原始名为内置英文角色词（或带 `-1`/`_2` 编号后缀，如 `researcher-1`），
///   映射为中文名（`研究员-1`）；用户自定义名称或中文名称原样保留。
#[must_use]
pub fn localize_agent_name(
    locale: Locale,
    raw_name: &str,
    fallback_role: &'static str,
    is_lead: bool,
) -> String {
    let strings = ui_strings(locale);
    if is_lead {
        return strings.roles.lead.to_string();
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return fallback_role.to_string();
    }
    if locale != Locale::ZhCn {
        return trimmed.to_string();
    }

    let lower = trimmed.to_ascii_lowercase();
    if let Some(zh) = builtin_role_zh(&lower) {
        return zh.to_string();
    }

    // 支持 `researcher-1` / `coder_2` 等带纯数字后缀的内置角色命名
    for sep in ['-', '_'] {
        if let Some((head, tail)) = lower.rsplit_once(sep) {
            if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(zh) = builtin_role_zh(head) {
                    return format!("{zh}{sep}{tail}");
                }
            }
        }
    }

    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_from_tag_defaults_to_zh_and_recognizes_en() {
        assert_eq!(Locale::from_tag(""), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("zh_CN.UTF-8"), Locale::ZhCn);
        assert_eq!(Locale::from_tag("en-US"), Locale::EnUs);
        assert_eq!(Locale::from_tag("en_GB"), Locale::EnUs);
    }

    #[test]
    fn localize_agent_name_maps_lead_and_builtin_roles_without_clobbering_custom_names() {
        assert_eq!(
            localize_agent_name(Locale::ZhCn, "Lead", "搭档", true),
            "主理"
        );
        assert_eq!(
            localize_agent_name(Locale::EnUs, "Lead", "Teammate", true),
            "Lead"
        );
        assert_eq!(
            localize_agent_name(Locale::ZhCn, "frontend", "搭档", false),
            "前端"
        );
        assert_eq!(
            localize_agent_name(Locale::ZhCn, "researcher-2", "外援", false),
            "研究员-2"
        );
        assert_eq!(
            localize_agent_name(Locale::ZhCn, "订单专家", "搭档", false),
            "订单专家"
        );
        assert_eq!(
            localize_agent_name(Locale::ZhCn, "alpha", "搭档", false),
            "alpha"
        );
        assert_eq!(
            localize_agent_name(Locale::EnUs, "frontend", "Teammate", false),
            "frontend"
        );
    }
}
