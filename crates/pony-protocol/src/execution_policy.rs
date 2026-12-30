//! 纯值执行策略契约（Wave 1a）。
//!
//! 定义宿主交互能力（[`HostInteraction`]）、权限档位（[`PermissionProfile`]）、
//! 工具匹配模式（[`ToolSpecPattern`]）、执行预算（[`ExecutionBudget`]）与统一策略对象
//! （[`ExecutionPolicy`]），并提供单调收紧组合函数 [`ExecutionPolicy::narrow`]。
//!
//! 本模块仅含纯值类型与纯函数，严禁反向依赖 `pony-tools` 或 `pony-agent-core`。

use std::collections::HashSet;
use std::fmt::Write as _;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::subagent_preset::normalize_skill_name;
use crate::tool_contract::names::{canonical_tool_name, model_visible_tool_name_opt};

/// 宿主交互能力：区分可人工响应审批/提问的交互式宿主与无应答方的非交互宿主。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HostInteraction {
    /// 桌面/TUI/Server 等可向人工展示 Ask / Approval 面板并恢复轮次的宿主。
    #[default]
    Interactive,
    /// CI / 无头 CLI / 后台子智能体 / 本地无审批 UI 的 REPL：严禁挂起等待人工应答。
    NonInteractive,
}

impl HostInteraction {
    #[must_use]
    pub const fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }

    /// 单调收紧：`NonInteractive` 具有传染性。
    #[must_use]
    pub const fn narrow(self, other: Self) -> Self {
        match (self, other) {
            (Self::Interactive, Self::Interactive) => Self::Interactive,
            _ => Self::NonInteractive,
        }
    }
}

/// 权限档位（同时作为 `pony_agent_core::agent::headless::PermissionMode` 的真值源）。
///
/// 严格偏序：`ReadOnly < WorkspaceWrite < FullAccess`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionProfile {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    FullAccess,
}

impl FromStr for PermissionProfile {
    type Err = String;

    /// 解析 CLI 传入的 `--permission-mode` 取值。
    ///
    /// 接受：`deny` / `read-only` / `read_only` → [`PermissionProfile::ReadOnly`]；
    /// `workspace-write` / `workspace_write` → [`PermissionProfile::WorkspaceWrite`]；
    /// `full-access` / `full_access` → [`PermissionProfile::FullAccess`]；其余一律 `Err`（fail-closed）。
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "deny" | "read-only" | "read_only" => Ok(Self::ReadOnly),
            "workspace-write" | "workspace_write" => Ok(Self::WorkspaceWrite),
            "full-access" | "full_access" => Ok(Self::FullAccess),
            other => Err(format!(
                "无效的 --permission-mode 取值 `{other}`（可选：deny | read-only | read_only | \
                 workspace-write | workspace_write | full-access | full_access）"
            )),
        }
    }
}

impl PermissionProfile {
    /// 映射为宿主 `tool_authorization_mode` 的字符串取值：
    /// `"read_only"` / `"workspace_write"` / `"full_access"`。
    #[must_use]
    pub const fn tool_authorization_mode(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::FullAccess => "full_access",
        }
    }

    /// 从既有 `tool_authorization_mode` 字符串解析权限档位（未知值返回 `None`）。
    #[must_use]
    pub fn from_authorization_mode(mode: &str) -> Option<Self> {
        match mode.trim() {
            "read_only" | "read-only" | "deny" => Some(Self::ReadOnly),
            "workspace_write" | "workspace-write" => Some(Self::WorkspaceWrite),
            "full_access" | "full-access" => Some(Self::FullAccess),
            _ => None,
        }
    }

    /// 是否允许工作区外文件读取（取代散落的 `== Some("full_access")` 硬编码）。
    #[must_use]
    pub const fn allows_external_read(self) -> bool {
        matches!(self, Self::FullAccess)
    }

    /// 单调收紧：取较严档位（`ReadOnly < WorkspaceWrite < FullAccess`）。
    #[must_use]
    pub const fn narrow(self, other: Self) -> Self {
        match (self, other) {
            (Self::ReadOnly, _) | (_, Self::ReadOnly) => Self::ReadOnly,
            (Self::WorkspaceWrite, _) | (_, Self::WorkspaceWrite) => Self::WorkspaceWrite,
            (Self::FullAccess, Self::FullAccess) => Self::FullAccess,
        }
    }
}

/// 纯值工具匹配模式（不含任何 Shell 语法解析逻辑）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSpecPattern {
    ToolName(String),
}

impl ToolSpecPattern {
    #[must_use]
    pub fn tool_name(name: impl Into<String>) -> Self {
        Self::ToolName(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::ToolName(s) => s.as_str(),
        }
    }

    /// 按模型名、原语名、descriptor_id 或 canonical 名做大小写不敏感精确匹配。
    ///
    /// 注意：具体原语模式（如 `"workspace_gather_context"`）绝不经由 `model_name` 的胜者
    /// canonical 化去匹配共享同一产品名的兄弟原语（如 `"workspace_read_file"`）；只有显式
    /// 产品别名（如 `"Read"` / `"Ask"`）才按 `model_name` 匹配。
    #[must_use]
    pub fn matches(&self, model_name: &str, primitive_name: &str, descriptor_id: &str) -> bool {
        let trimmed = self.as_str().trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.eq_ignore_ascii_case(primitive_name)
            || trimmed.eq_ignore_ascii_case(descriptor_id)
        {
            return true;
        }
        if self.is_product_alias() {
            return trimmed.eq_ignore_ascii_case(model_name);
        }
        if trimmed.eq_ignore_ascii_case(model_name) {
            return true;
        }
        let entry_canon = canonical_tool_name(trimmed).unwrap_or(trimmed);
        let prim_canon = canonical_tool_name(primitive_name).unwrap_or(primitive_name);
        entry_canon.eq_ignore_ascii_case(prim_canon)
    }

    fn canonical_key(&self) -> String {
        let trimmed = self.as_str().trim();
        canonical_tool_name(trimmed)
            .unwrap_or(trimmed)
            .to_ascii_lowercase()
    }

    /// 判断该模式是否为多原语共享或高层产品名别名（如 `"Read"` / `"Ask"` / `"List"` / `"Run"`），
    /// 而非精确原语名（如 `"workspace_gather_context"` / `"ask_user"`）。
    fn is_product_alias(&self) -> bool {
        let trimmed = self.as_str().trim();
        let Some(canon) = canonical_tool_name(trimmed) else {
            return false;
        };
        if trimmed.eq_ignore_ascii_case(canon) {
            return false;
        }
        model_visible_tool_name_opt(canon)
            .is_some_and(|model| trimmed.eq_ignore_ascii_case(model))
    }

    /// 判断 `self` 是否覆盖 `other`（`self` 至少与 `other` 一样宽）：
    /// - 若 `other` 是产品别名而 `self` 是具体原语，则 `self` 严格更窄，返回 `false`（防止交集时把单原语放宽为产品名）；
    /// - 若 `self` 是产品别名且 `other` 属于该产品名，返回 `true`；
    /// - 其余情况按 canonical key 精确比较。
    fn covers(&self, other: &Self) -> bool {
        let self_trimmed = self.as_str().trim();
        let other_trimmed = other.as_str().trim();
        if self_trimmed.is_empty() || other_trimmed.is_empty() {
            return false;
        }
        if self_trimmed.eq_ignore_ascii_case(other_trimmed) {
            return true;
        }
        let self_is_alias = self.is_product_alias();
        let other_is_alias = other.is_product_alias();
        if !self_is_alias && other_is_alias {
            // 具体原语（如 workspace_gather_context）绝不覆盖产品别名（如 Read）
            return false;
        }
        if self_is_alias {
            if let Some(other_model) = model_visible_tool_name_opt(other_trimmed) {
                if self_trimmed.eq_ignore_ascii_case(other_model) {
                    return true;
                }
            }
        }
        self.canonical_key() == other.canonical_key()
    }
}

/// 人类可读时长上限（30 天 = 2,592,000 秒）：防止无上限预算形同虚设。
pub const MAX_HUMAN_DURATION_SECS: u64 = 30 * 24 * 60 * 60;

/// 解析人类可读时长字符串为秒数（正整数，`1..=MAX_HUMAN_DURATION_SECS`）。
///
/// 支持格式：
/// - 纯非负整数（向后兼容秒数，如 `"300"` / `"1800"`）；
/// - 大小写不敏感的单位后缀：`s`/`sec`/`secs`/`second`/`seconds`、`m`/`min`/`mins`/`minute`/`minutes`、
///   `h`/`hr`/`hrs`/`hour`/`hours`、`d`/`day`/`days`；
/// - 组合写法（中间允许空格，同一单位不可重复）：如 `"30m"`、`"2h"`、`"1d"`、`"1h30m"`、`"1d 12h 30m"`。
/// - 拒绝空串、0、负数、未知单位、重复单位、溢出或超过 `30d`。
pub fn parse_human_duration_secs(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("时长不能为空（示例：30s、30m、2h、1d、1h30m）".to_string());
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let secs = trimmed.parse::<u64>().map_err(|_| {
            format!("时长 `{trimmed}` 数值溢出（允许范围：1s..=30d）")
        })?;
        return validate_duration_bounds(trimmed, secs);
    }

    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    let mut total_secs = 0u64;
    let mut seen_units = 0u8;
    let mut parsed_any = false;

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let num_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == num_start {
            return Err(format!(
                "无效的时长 `{trimmed}`：期望数字加单位（支持 s/m/h/d 及其组合，如 30m、1h30m、1d）"
            ));
        }
        let num_str = &trimmed[num_start..idx];
        let value = num_str
            .parse::<u64>()
            .map_err(|_| format!("时长 `{trimmed}` 数值溢出（允许范围：1s..=30d）"))?;

        let unit_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
            idx += 1;
        }
        if idx == unit_start {
            return Err(format!(
                "无效的时长 `{trimmed}`：数字 `{num_str}` 缺少单位（支持 s/m/h/d，例如 30m、1h30m）"
            ));
        }
        let unit = trimmed[unit_start..idx].to_ascii_lowercase();
        let (unit_bit, multiplier): (u8, u64) = match unit.as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => (1 << 0, 1),
            "m" | "min" | "mins" | "minute" | "minutes" => (1 << 1, 60),
            "h" | "hr" | "hrs" | "hour" | "hours" => (1 << 2, 3_600),
            "d" | "day" | "days" => (1 << 3, 86_400),
            _ => {
                return Err(format!(
                    "无效的时长单位 `{}`（在 `{trimmed}` 中；仅支持 s/m/h/d）",
                    &trimmed[unit_start..idx]
                ));
            }
        };
        if (seen_units & unit_bit) != 0 {
            return Err(format!(
                "无效的时长 `{trimmed}`：单位 `{}` 重复出现",
                &trimmed[unit_start..idx]
            ));
        }
        seen_units |= unit_bit;

        let part = value
            .checked_mul(multiplier)
            .ok_or_else(|| format!("时长 `{trimmed}` 数值溢出（允许范围：1s..=30d）"))?;
        total_secs = total_secs
            .checked_add(part)
            .ok_or_else(|| format!("时长 `{trimmed}` 数值溢出（允许范围：1s..=30d）"))?;
        parsed_any = true;
    }

    if !parsed_any {
        return Err(format!(
            "无效的时长 `{trimmed}`（示例：30s、30m、2h、1d、1h30m）"
        ));
    }
    validate_duration_bounds(trimmed, total_secs)
}

fn validate_duration_bounds(raw: &str, secs: u64) -> Result<u64, String> {
    if secs == 0 {
        return Err(format!("时长 `{raw}` 必须大于 0（最小 1s）"));
    }
    if secs > MAX_HUMAN_DURATION_SECS {
        return Err(format!(
            "时长 `{raw}`（{secs}s）超出上限 {MAX_HUMAN_DURATION_SECS}s（30d）；请给出真实可兑现的预算"
        ));
    }
    Ok(secs)
}

/// 将秒数格式化为紧凑人类可读时长（如 `45s`、`30m`、`1h30m`、`1d2h`；`0` 输出 `"0s"`）。
#[must_use]
pub fn format_human_duration_secs(total_secs: u64) -> String {
    if total_secs == 0 {
        return "0s".to_string();
    }
    let days = total_secs / 86_400;
    let rem_d = total_secs % 86_400;
    let hours = rem_d / 3_600;
    let rem_h = rem_d % 3_600;
    let mins = rem_h / 60;
    let secs = rem_h % 60;

    let mut out = String::new();
    if days > 0 {
        let _ = write!(out, "{days}d");
    }
    if hours > 0 {
        let _ = write!(out, "{hours}h");
    }
    if mins > 0 {
        let _ = write!(out, "{mins}m");
    }
    if secs > 0 {
        let _ = write!(out, "{secs}s");
    }
    out
}

/// 执行预算：保留两个独立正交的步数上限门（`max_tool_hops` 与 `max_tool_followups`），
/// 以及时间预算（`timeout_secs` + 共享绝对截止线 `deadline_unix_ms`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// 共享绝对截止时间戳（Unix 毫秒）：用于父会话、子智能体与团队成员对齐同一时间预算截止线。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_hops: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_followups: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

impl ExecutionBudget {
    /// 单调收紧：各数值字段独立取小（有界覆盖 `None`，双有界取 `min`）。
    #[must_use]
    pub fn narrow(&self, child: &Self) -> Self {
        Self {
            timeout_secs: min_opt_u64(self.timeout_secs, child.timeout_secs),
            deadline_unix_ms: min_opt_u64(self.deadline_unix_ms, child.deadline_unix_ms),
            max_tool_hops: min_opt_usize(self.max_tool_hops, child.max_tool_hops),
            max_tool_followups: min_opt_usize(self.max_tool_followups, child.max_tool_followups),
            max_tokens: min_opt_u64(self.max_tokens, child.max_tokens),
        }
    }

    /// 若设置了 `timeout_secs`（> 0）且尚未锚定 `deadline_unix_ms`，则以 `now_unix_ms` 锚定共享截止线。
    #[must_use]
    pub fn with_anchored_deadline(mut self, now_unix_ms: u64) -> Self {
        if self.deadline_unix_ms.is_none() {
            if let Some(secs) = self.timeout_secs.filter(|&s| s > 0) {
                self.deadline_unix_ms =
                    Some(now_unix_ms.saturating_add(secs.saturating_mul(1_000)));
            }
        }
        self
    }

    /// 计算在 `now_unix_ms` 时刻距离共享截止线的剩余毫秒数；无截止线返回 `None`，已到期返回 `Some(0)`。
    #[must_use]
    pub const fn remaining_ms_at(&self, now_unix_ms: u64) -> Option<u64> {
        match self.deadline_unix_ms {
            Some(deadline) => Some(deadline.saturating_sub(now_unix_ms)),
            None => None,
        }
    }

    /// 若存在共享截止线，将 `timeout_secs` 收窄至不超过当前剩余秒数（保证子会话视角的总预算与剩余时间一致）。
    #[must_use]
    pub fn clamp_timeout_to_deadline(mut self, now_unix_ms: u64) -> Self {
        if let Some(rem_ms) = self.remaining_ms_at(now_unix_ms) {
            let rem_secs = rem_ms.div_ceil(1_000);
            self.timeout_secs = Some(match self.timeout_secs {
                Some(existing) => existing.min(rem_secs),
                None => rem_secs,
            });
        }
        self
    }
}

fn min_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn min_opt_usize(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn default_allow_global_skill_symlink_escape() -> bool {
    false
}

/// 统一执行策略契约：组合根注入，子会话 / 子智能体 / 队友 / workflow / ACP 强制单调收紧。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionPolicy {
    #[serde(default)]
    pub interaction: HostInteraction,
    #[serde(default)]
    pub profile: PermissionProfile,
    /// 前置准入交集：`None` = 不限；`Some(...)` = 仅允许命中此集合的工具进入后续门禁。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<ToolSpecPattern>>,
    /// 最高优先级拒绝黑名单。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<ToolSpecPattern>,
    /// 技能前置准入白名单：`None` = 不限；`Some([])` = 禁止全部技能；`Some([...])` = 仅允许命中集合（按归一化名比对）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_skills: Option<Vec<String>>,
    /// 最高优先级技能黑名单（按归一化名比对）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_skills: Vec<String>,
    /// 全局技能根是否允许符号链接越界（桌面交互默认 `true`，`NonInteractive` 默认 `false`）。
    #[serde(default = "default_allow_global_skill_symlink_escape")]
    pub allow_global_skill_symlink_escape: bool,
    #[serde(default)]
    pub budget: ExecutionBudget,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self::interactive_default()
    }
}

impl ExecutionPolicy {
    #[must_use]
    pub fn interactive_default() -> Self {
        Self {
            interaction: HostInteraction::Interactive,
            profile: PermissionProfile::WorkspaceWrite,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            allowed_skills: None,
            disallowed_skills: Vec::new(),
            allow_global_skill_symlink_escape: true,
            budget: ExecutionBudget::default(),
        }
    }

    #[must_use]
    pub fn non_interactive(profile: PermissionProfile) -> Self {
        Self {
            interaction: HostInteraction::NonInteractive,
            profile,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            allowed_skills: None,
            disallowed_skills: Vec::new(),
            allow_global_skill_symlink_escape: false,
            budget: ExecutionBudget::default(),
        }
    }

    #[must_use]
    pub const fn is_interactive(&self) -> bool {
        self.interaction.is_interactive()
    }

    #[must_use]
    pub const fn allows_external_read(&self) -> bool {
        self.profile.allows_external_read()
    }

    /// 命中 `disallowed_tools` 返回 `true`（最高优先级拒绝）。
    #[must_use]
    pub fn is_tool_disallowed(
        &self,
        model_name: &str,
        primitive_name: &str,
        descriptor_id: &str,
    ) -> bool {
        self.disallowed_tools
            .iter()
            .any(|p| p.matches(model_name, primitive_name, descriptor_id))
    }

    /// 当 `allowed_tools` 为 `Some(...)` 时检查是否命中准入集合；`None` 时返回 `true`。
    #[must_use]
    pub fn is_tool_in_allowed_set(
        &self,
        model_name: &str,
        primitive_name: &str,
        descriptor_id: &str,
    ) -> bool {
        match self.allowed_tools.as_deref() {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|p| p.matches(model_name, primitive_name, descriptor_id)),
        }
    }

    /// 是否存在技能准入或黑名单限制。
    #[must_use]
    pub fn has_skill_restrictions(&self) -> bool {
        self.allowed_skills.is_some() || !self.disallowed_skills.is_empty()
    }

    /// 判定指定技能名是否被当前执行策略允许（`disallowed_skills` 最高优先级拒绝，
    /// `allowed_skills` 为 `Some([])` 时拒绝全部技能；统一经 `normalize_skill_name` 比对）。
    #[must_use]
    pub fn is_skill_allowed(&self, skill_name: &str) -> bool {
        let norm = normalize_skill_name(skill_name);
        if norm.is_empty() {
            return false;
        }
        if self
            .disallowed_skills
            .iter()
            .any(|d| normalize_skill_name(d) == norm)
        {
            return false;
        }
        match self.allowed_skills.as_deref() {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|a| normalize_skill_name(a) == norm),
        }
    }

    /// 单调收紧：合并父级策略与子级策略，只可收紧、绝不可放宽。
    #[must_use]
    pub fn narrow(&self, child: &Self) -> Self {
        let interaction = self.interaction.narrow(child.interaction);
        let profile = self.profile.narrow(child.profile);

        // disallowed_tools 取并集（按 (is_product_alias, canonical_key) 去重，防止精确原语遮蔽同名产品别名）
        let mut seen_disallowed = HashSet::new();
        let mut disallowed_tools = Vec::new();
        for pat in self
            .disallowed_tools
            .iter()
            .chain(child.disallowed_tools.iter())
        {
            let key = pat.canonical_key();
            if !key.is_empty() && seen_disallowed.insert((pat.is_product_alias(), key)) {
                disallowed_tools.push(pat.clone());
            }
        }

        // allowed_tools 取交集
        let allowed_tools = match (&self.allowed_tools, &child.allowed_tools) {
            (None, None) => None,
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (Some(a), Some(b)) => {
                // 取较窄者：若 a 含产品名 Read、b 含原语 workspace_read_file，则交集保留更窄的 workspace_read_file。
                let mut seen = HashSet::new();
                let mut intersected = Vec::new();
                for pat_a in a {
                    if b.iter().any(|pat_b| pat_b.covers(pat_a)) {
                        let key = pat_a.canonical_key();
                        if !key.is_empty() && seen.insert(key) {
                            intersected.push(pat_a.clone());
                        }
                    }
                }
                for pat_b in b {
                    if a.iter().any(|pat_a| pat_a.covers(pat_b)) {
                        let key = pat_b.canonical_key();
                        if !key.is_empty() && seen.insert(key) {
                            intersected.push(pat_b.clone());
                        }
                    }
                }
                Some(intersected)
            }
        };

        // disallowed_skills 取并集（按归一化名去重）
        let mut seen_disallowed_skills = HashSet::new();
        let mut disallowed_skills = Vec::new();
        for raw in self
            .disallowed_skills
            .iter()
            .chain(child.disallowed_skills.iter())
        {
            let key = normalize_skill_name(raw);
            if !key.is_empty() && seen_disallowed_skills.insert(key.clone()) {
                disallowed_skills.push(key);
            }
        }

        // allowed_skills 取交集（不相交收敛为 Some(vec![]) 即全拒，绝不放宽为 None）
        let norm_dedup = |list: &[String]| -> Vec<String> {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for raw in list {
                let key = normalize_skill_name(raw);
                if !key.is_empty() && seen.insert(key.clone()) {
                    out.push(key);
                }
            }
            out
        };
        let allowed_skills = match (&self.allowed_skills, &child.allowed_skills) {
            (None, None) => None,
            (Some(a), None) => Some(norm_dedup(a)),
            (None, Some(b)) => Some(norm_dedup(b)),
            (Some(a), Some(b)) => {
                let set_b: HashSet<String> = norm_dedup(b).into_iter().collect();
                let intersected = norm_dedup(a)
                    .into_iter()
                    .filter(|k| set_b.contains(k))
                    .collect();
                Some(intersected)
            }
        };

        Self {
            interaction,
            profile,
            allowed_tools,
            disallowed_tools,
            allowed_skills,
            disallowed_skills,
            allow_global_skill_symlink_escape: self.allow_global_skill_symlink_escape
                && child.allow_global_skill_symlink_escape,
            budget: self.budget.narrow(&child.budget),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_profile_from_str_accepts_all_aliases_and_rejects_unknown() {
        for alias in ["deny", "read-only", "read_only"] {
            assert_eq!(
                PermissionProfile::from_str(alias).unwrap(),
                PermissionProfile::ReadOnly
            );
        }
        for alias in ["workspace-write", "workspace_write"] {
            assert_eq!(
                PermissionProfile::from_str(alias).unwrap(),
                PermissionProfile::WorkspaceWrite
            );
        }
        for alias in ["full-access", "full_access"] {
            assert_eq!(
                PermissionProfile::from_str(alias).unwrap(),
                PermissionProfile::FullAccess
            );
        }
        assert!(PermissionProfile::from_str("bypass").is_err());
        assert!(PermissionProfile::from_str("").is_err());
    }

    #[test]
    fn permission_profile_external_read_and_mode_strings() {
        assert_eq!(PermissionProfile::ReadOnly.tool_authorization_mode(), "read_only");
        assert!(!PermissionProfile::ReadOnly.allows_external_read());
        assert_eq!(
            PermissionProfile::WorkspaceWrite.tool_authorization_mode(),
            "workspace_write"
        );
        assert!(!PermissionProfile::WorkspaceWrite.allows_external_read());
        assert_eq!(
            PermissionProfile::FullAccess.tool_authorization_mode(),
            "full_access"
        );
        assert!(PermissionProfile::FullAccess.allows_external_read());
    }

    #[test]
    fn execution_policy_narrow_is_strictly_monotonic() {
        let parent = ExecutionPolicy {
            interaction: HostInteraction::NonInteractive,
            profile: PermissionProfile::ReadOnly,
            allowed_tools: Some(vec![
                ToolSpecPattern::tool_name("Read"),
                ToolSpecPattern::tool_name("Search"),
            ]),
            disallowed_tools: vec![ToolSpecPattern::tool_name("Run")],
            allowed_skills: None,
            disallowed_skills: Vec::new(),
            allow_global_skill_symlink_escape: false,
            budget: ExecutionBudget {
                timeout_secs: Some(120),
                deadline_unix_ms: Some(1_700_000_120_000),
                max_tool_hops: Some(10),
                max_tool_followups: None,
                max_tokens: Some(50_000),
            },
        };
        let child_trying_to_widen = ExecutionPolicy {
            interaction: HostInteraction::Interactive,
            profile: PermissionProfile::FullAccess,
            allowed_tools: Some(vec![
                ToolSpecPattern::tool_name("workspace_read_file"),
                ToolSpecPattern::tool_name("Write"),
            ]),
            disallowed_tools: vec![ToolSpecPattern::tool_name("WebFetch")],
            allowed_skills: None,
            disallowed_skills: Vec::new(),
            allow_global_skill_symlink_escape: true,
            budget: ExecutionBudget {
                timeout_secs: Some(300),
                deadline_unix_ms: Some(1_700_000_300_000),
                max_tool_hops: None,
                max_tool_followups: Some(8),
                max_tokens: Some(10_000),
            },
        };

        let narrowed = parent.narrow(&child_trying_to_widen);
        assert_eq!(narrowed.interaction, HostInteraction::NonInteractive);
        assert_eq!(narrowed.profile, PermissionProfile::ReadOnly);
        assert!(!narrowed.allow_global_skill_symlink_escape);
        assert_eq!(narrowed.budget.timeout_secs, Some(120));
        assert_eq!(narrowed.budget.deadline_unix_ms, Some(1_700_000_120_000));
        assert_eq!(narrowed.budget.max_tool_hops, Some(10));
        assert_eq!(narrowed.budget.max_tool_followups, Some(8));
        assert_eq!(narrowed.budget.max_tokens, Some(10_000));
        assert!(narrowed.is_tool_disallowed("Run", "workspace_run_command", "builtin:workspace_run_command"));
        assert!(narrowed.is_tool_disallowed("WebFetch", "web_fetch_url", "builtin:web_fetch_url"));
        assert!(narrowed.is_tool_in_allowed_set("Read", "workspace_read_file", "builtin:workspace_read_file"));
        assert!(!narrowed.is_tool_in_allowed_set("Write", "workspace_write_file", "builtin:workspace_write_file"));
        assert!(!narrowed.is_tool_in_allowed_set("Search", "workspace_search_text", "builtin:workspace_search_text"));
    }

    #[test]
    fn narrow_never_widens_primitive_to_multi_primitive_product_alias() {
        let parent = ExecutionPolicy {
            allowed_tools: Some(vec![
                ToolSpecPattern::tool_name("Read"),
                ToolSpecPattern::tool_name("Ask"),
            ]),
            ..Default::default()
        };
        let child = ExecutionPolicy {
            allowed_tools: Some(vec![
                ToolSpecPattern::tool_name("workspace_gather_context"),
                ToolSpecPattern::tool_name("ask_user"),
            ]),
            ..Default::default()
        };
        let narrowed = parent.narrow(&child);
        // Must allow the explicitly intersected primitives
        assert!(narrowed.is_tool_in_allowed_set("Read", "workspace_gather_context", "builtin:workspace_gather_context"));
        assert!(narrowed.is_tool_in_allowed_set("Ask", "ask_user", "builtin:ask_user"));
        // Must NOT widen to sibling primitives sharing the same product name!
        assert!(!narrowed.is_tool_in_allowed_set("Read", "workspace_read_file", "builtin:workspace_read_file"));
        assert!(!narrowed.is_tool_in_allowed_set("Read", "workspace_read_file_segment", "builtin:workspace_read_file_segment"));
        assert!(!narrowed.is_tool_in_allowed_set("Ask", "echo_input", "builtin:echo_input"));
    }

    #[test]
    fn execution_policy_narrow_disallowed_primitive_does_not_shadow_product_alias() {
        let parent = ExecutionPolicy {
            disallowed_tools: vec![ToolSpecPattern::tool_name("workspace_gather_context")],
            ..ExecutionPolicy::interactive_default()
        };
        let child = ExecutionPolicy {
            disallowed_tools: vec![ToolSpecPattern::tool_name("Read")],
            ..ExecutionPolicy::interactive_default()
        };

        let merged = parent.narrow(&child);
        assert!(merged.is_tool_disallowed(
            "Read",
            "workspace_gather_context",
            "builtin:workspace_gather_context"
        ));
        assert!(merged.is_tool_disallowed(
            "Read",
            "workspace_read_file",
            "builtin:workspace_read_file"
        ));
        assert!(merged.is_tool_disallowed(
            "Read",
            "workspace_read_file_segment",
            "builtin:workspace_read_file_segment"
        ));
    }

    #[test]
    fn narrow_intersects_allowed_skills_and_unions_disallowed_skills() {
        let mut parent = ExecutionPolicy::interactive_default();
        parent.allowed_skills = Some(vec!["Code_Review".to_string(), "docs".to_string()]);
        parent.disallowed_skills = vec!["deploy_prod".to_string()];

        let mut child = ExecutionPolicy::interactive_default();
        child.allowed_skills = Some(vec!["code-review".to_string(), "testing".to_string()]);
        child.disallowed_skills = vec!["secrets".to_string()];

        let narrowed = parent.narrow(&child);
        assert_eq!(narrowed.allowed_skills, Some(vec!["code-review".to_string()]));
        assert_eq!(
            narrowed.disallowed_skills,
            vec!["deploy-prod".to_string(), "secrets".to_string()]
        );
        assert!(narrowed.is_skill_allowed("Code Review"));
        assert!(!narrowed.is_skill_allowed("docs"));
        assert!(!narrowed.is_skill_allowed("deploy-prod"));
        assert!(!narrowed.is_skill_allowed("SECRETS"));
    }

    #[test]
    fn narrow_disjoint_allowed_skills_becomes_deny_all_not_unrestricted() {
        let mut parent = ExecutionPolicy::interactive_default();
        parent.allowed_skills = Some(vec!["alpha".to_string()]);
        let mut child = ExecutionPolicy::interactive_default();
        child.allowed_skills = Some(vec!["beta".to_string()]);

        let narrowed = parent.narrow(&child);
        assert_eq!(narrowed.allowed_skills, Some(vec![]));
        assert!(!narrowed.is_skill_allowed("alpha"));
        assert!(!narrowed.is_skill_allowed("beta"));
    }

    #[test]
    fn parse_human_duration_supports_units_combinations_and_bare_secs() {
        assert_eq!(parse_human_duration_secs("30").unwrap(), 30);
        assert_eq!(parse_human_duration_secs("1800").unwrap(), 1_800);
        assert_eq!(parse_human_duration_secs("45s").unwrap(), 45);
        assert_eq!(parse_human_duration_secs("30m").unwrap(), 1_800);
        assert_eq!(parse_human_duration_secs("30M").unwrap(), 1_800);
        assert_eq!(parse_human_duration_secs("2h").unwrap(), 7_200);
        assert_eq!(parse_human_duration_secs("1d").unwrap(), 86_400);
        assert_eq!(parse_human_duration_secs("1h30m").unwrap(), 5_400);
        assert_eq!(parse_human_duration_secs("1d 2h 3m 4s").unwrap(), 93_784);
        assert_eq!(parse_human_duration_secs("2mins").unwrap(), 120);
        assert_eq!(parse_human_duration_secs("30d").unwrap(), MAX_HUMAN_DURATION_SECS);

        for invalid in [
            "",
            "   ",
            "0",
            "0s",
            "0m",
            "-5m",
            "+10s",
            "30mm",
            "1h30",
            "1m2m",
            "1.5h",
            "31d",
            "2592001",
            "99999999999999999999999d",
            "abc",
        ] {
            assert!(
                parse_human_duration_secs(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
    }

    #[test]
    fn format_human_duration_roundtrips_with_parser() {
        assert_eq!(format_human_duration_secs(0), "0s");
        assert_eq!(format_human_duration_secs(45), "45s");
        assert_eq!(format_human_duration_secs(120), "2m");
        assert_eq!(format_human_duration_secs(125), "2m5s");
        assert_eq!(format_human_duration_secs(1_800), "30m");
        assert_eq!(format_human_duration_secs(5_400), "1h30m");
        assert_eq!(format_human_duration_secs(86_400), "1d");
        assert_eq!(format_human_duration_secs(90_061), "1d1h1m1s");
        for sample in [1, 30, 60, 125, 1_800, 3_600, 5_400, 86_400, 93_784, MAX_HUMAN_DURATION_SECS]
        {
            let formatted = format_human_duration_secs(sample);
            assert_eq!(parse_human_duration_secs(&formatted).unwrap(), sample);
        }
    }

    #[test]
    fn execution_budget_deadline_anchor_and_clamp() {
        let now = 1_700_000_000_000u64;
        let anchored = ExecutionBudget {
            timeout_secs: Some(1_800),
            ..ExecutionBudget::default()
        }
        .with_anchored_deadline(now);
        assert_eq!(anchored.deadline_unix_ms, Some(now + 1_800_000));
        assert_eq!(anchored.remaining_ms_at(now + 600_000), Some(1_200_000));
        assert_eq!(anchored.remaining_ms_at(now + 2_000_000), Some(0));

        // Child starting 25 minutes later inherits remaining 5 minutes as its budget.
        let child_started = now + 1_500_000;
        let narrowed = anchored
            .narrow(&ExecutionBudget::default())
            .clamp_timeout_to_deadline(child_started);
        assert_eq!(narrowed.deadline_unix_ms, Some(now + 1_800_000));
        assert_eq!(narrowed.timeout_secs, Some(300));
    }
}
