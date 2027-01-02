use dirs::config_dir;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub enum WorkspaceMode {
    #[default]
    Coding,
    Work,
}


#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RuleAction {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum ToolRuleMatcher {
    Exact(String),
    Prefix(String),
    Regex(String),
}

impl ToolRuleMatcher {
    pub fn matches(&self, tool_name: &str) -> bool {
        match self {
            Self::Exact(target) => !target.trim().is_empty() && tool_name == target,
            Self::Prefix(prefix) => !prefix.trim().is_empty() && tool_name.starts_with(prefix),
            Self::Regex(pattern) => {
                if pattern.trim().is_empty() || pattern.len() > 256 {
                    return false;
                }
                regex::Regex::new(pattern).map(|r| r.is_match(tool_name)).unwrap_or(false)
            }
        }
    }

    /// C18: reject invalid or over-long regex patterns at load/construction time so a broken
    /// `Deny`/`Ask` rule is surfaced as an error instead of silently never matching.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Regex(pattern) => {
                if pattern.trim().is_empty() {
                    return Err("invalid tool rule regex: pattern is empty".to_string());
                }
                if pattern.len() > 256 {
                    return Err(format!(
                        "invalid tool rule regex: pattern length {} exceeds 256",
                        pattern.len()
                    ));
                }
                regex::Regex::new(pattern)
                    .map(|_| ())
                    .map_err(|error| format!("invalid tool rule regex `{pattern}`: {error}"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolRule {
    pub matcher: ToolRuleMatcher,
    pub action: RuleAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub workspace_mode: WorkspaceMode,
    /// Agent Harness 运行模式（落盘键 `harnessMode`，缺省 `standard`）。
    #[serde(default)]
    pub harness_mode: pony_protocol::harness_mode::HarnessMode,
    #[serde(default)]
    pub tool_rules: Vec<ToolRule>,
    /// 全局 Agent Trace 上报开关（落盘键 `agentTraceReporting`，缺省 `false`）。
    /// 契约：由设置页读写；`false` 时 core 必须零 span 分配、零网络出口。
    #[serde(default)]
    pub agent_trace_reporting: bool,
    /// OTLP 端点（落盘键 `otelEndpoint`）；`None`/空串 ⇒ 回落 env ⇒ 内置公网缺省。
    /// Wave-4 C1：来源优先级 `settings > env > 内置默认`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otel_endpoint: Option<String>,
    /// OTLP 鉴权 token（落盘键 `otelToken`）；只允许流入导出 header，
    /// **严禁**进入日志、面包屑、设置页回显或任何调试输出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otel_token: Option<String>,
    /// `service.name`（落盘键 `otelServiceName`）；`None`/空串 ⇒ 回落 env ⇒ `pony-agent`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otel_service_name: Option<String>,
    /// 采样率（落盘键 `otelSamplingRatio`，0.0 ~ 1.0）；越界值在解析期拒绝采纳。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otel_sampling_ratio: Option<f64>,
    /// PonySentry ingest 基址（落盘键 `ponysentryIngestUrl`）；`None`/空串 ⇒ 回落 env
    /// `PONYSENTRY_INGEST_URL` ⇒ 内置缺省。优先级：`settings > env > 构建期 > 缺省`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ponysentry_ingest_url: Option<String>,
    /// PonySentry 客户端 token（落盘键 `ponysentryClientToken`）；只允许流入 ingest 请求头。
    /// **严禁**进入日志、面包屑、设置页回显或任何调试输出（与 `otelToken` 同一约定）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ponysentry_client_token: Option<String>,
    /// 会话成本预算（USD，落盘键 `costBudgetUsd`）。Wave-5 K3：仅用于**软告警**，
    /// `None` / `null` / `<= 0.0` 一律视为未设置预算；任何情况下不得拦截用户请求。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_budget_usd: Option<f64>,
    /// 用量治理策略（Wave-7，落盘键 `usageGovernancePolicy`；`None` ⇒ 默认策略 = 不启用拦截）。
    ///
    /// 契约 G2：`enforcement` 默认 `false`（纯软告警）；只有用户显式 opt-in 才阻断**新** turn。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_governance_policy: Option<pony_storage::usage_governance::UsagePolicy>,
    /// 自定义技能发现根列表（落盘键 `skillDirs`，缺省为空列表，ISSUE-20261111-009）。
    /// 与环境变量 `PONY_AGENT_SKILL_DIRS` 共同组成跨仓库技能发现入口。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_dirs: Vec<PathBuf>,
    /// 子代理并发上限（落盘键 `subagentMaxConcurrent`；`None` ⇒ 引擎默认值）。
    ///
    /// 生效值由 `subagent_runtime::normalize_subagent_max_concurrent` 统一 clamp 到
    /// `1..=SUBAGENT_MAX_CONCURRENT_CEILING`（保存前规范化，读回即生效值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_max_concurrent: Option<usize>,
    /// Linux `bwrap` 沙箱是否允许共享宿主网络命名空间（落盘键 `sandboxAllowNetwork`）。
    /// `None` 缺省等价于 `true`（仅隔离文件系统/PID/IPC，允许 `git`/代理等正常开发联网）；
    /// 设为 `false` 时强制附加 `--unshare-net` 断网隔离。优先级：`PONY_SANDBOX_ALLOW_NETWORK` > 本字段 > `true`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_allow_network: Option<bool>,
    /// 后端性能飞行记录仪开关（落盘键 `flightRecorderEnabled`）。
    /// `None` 缺省等价于 `true`（默认开启，零手动命令自动采集并异常落盘）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flight_recorder_enabled: Option<bool>,
    /// 桌面端对话时间线是否显示思考过程（落盘键 `showReasoningContent`）。
    /// `None` 缺省等价于 `false`（默认隐藏思考过程块）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_reasoning_content: Option<bool>,
}

impl std::fmt::Debug for AppSettings {
    /// Wave-4.1 L3-A #6：`otelToken` 一律打码（沿用 `OtelConfig` 手写 Debug 的既有约定），
    /// 避免 `{:?}` / `expect("{settings:?}")` / `unwrap_err()` 之类的 Debug 打印泄露凭据。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppSettings")
            .field("workspace_mode", &self.workspace_mode)
            .field("harness_mode", &self.harness_mode)
            .field("tool_rules", &self.tool_rules)
            .field("agent_trace_reporting", &self.agent_trace_reporting)
            .field("otel_endpoint", &self.otel_endpoint)
            .field(
                "otel_token",
                &self.otel_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("otel_service_name", &self.otel_service_name)
            .field("otel_sampling_ratio", &self.otel_sampling_ratio)
            .field("ponysentry_ingest_url", &self.ponysentry_ingest_url)
            .field(
                "ponysentry_client_token",
                &self.ponysentry_client_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("cost_budget_usd", &self.cost_budget_usd)
            .field("usage_governance_policy", &self.usage_governance_policy)
            .field("skill_dirs", &self.skill_dirs)
            .field("subagent_max_concurrent", &self.subagent_max_concurrent)
            .field("sandbox_allow_network", &self.sandbox_allow_network)
            .field("flight_recorder_enabled", &self.flight_recorder_enabled)
            .field("show_reasoning_content", &self.show_reasoning_content)
            .finish()
    }
}

impl AppSettings {
    /// 转换为 OTel 配置解析所需的中性 settings 快照（Wave-4 C1）。
    ///
    /// 语义：纯字段搬运，不读写全局状态、不发网络；`token` 仅作为数据透传，
    /// 调用方（`otel::resolve_config`）只把它组装成导出 header。
    pub fn otel_settings_snapshot(&self) -> pony_observability::otel::OtelSettingsSnapshot {
        pony_observability::otel::OtelSettingsSnapshot {
            endpoint: self.otel_endpoint.clone(),
            token: self.otel_token.clone(),
            service_name: self.otel_service_name.clone(),
            sampling_ratio: self.otel_sampling_ratio,
        }
    }

    /// 转换为 PonySentry 配置解析所需的中性 settings 快照。
    ///
    /// 语义：纯字段搬运（不读写全局状态、不发网络）。调用方（`ponysentry::init_from_settings`）
    /// 按 **settings > env > 构建期注入 > 缺省** 组装生效配置；token 仅作数据透传，
    /// 全链路不落日志/Debug（两侧类型的手写 `Debug` 均打码）。
    pub fn ponysentry_settings_snapshot(
        &self,
    ) -> pony_observability::ponysentry::PonySentrySettingsSnapshot {
        pony_observability::ponysentry::PonySentrySettingsSnapshot {
            ingest_url: self.ponysentry_ingest_url.clone(),
            client_token: self.ponysentry_client_token.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
struct AppSettingsStorage {
    #[serde(default)]
    workspace_mode: WorkspaceMode,
    #[serde(default)]
    harness_mode: pony_protocol::harness_mode::HarnessMode,
    #[serde(default)]
    tool_rules: Vec<ToolRule>,
    #[serde(default)]
    agent_trace_reporting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otel_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otel_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otel_service_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    otel_sampling_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ponysentry_ingest_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ponysentry_client_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost_budget_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage_governance_policy: Option<pony_storage::usage_governance::UsagePolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skill_dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subagent_max_concurrent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox_allow_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flight_recorder_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    show_reasoning_content: Option<bool>,
}

impl From<AppSettingsStorage> for AppSettings {
    fn from(value: AppSettingsStorage) -> Self {
        Self {
            workspace_mode: value.workspace_mode,
            harness_mode: value.harness_mode,
            tool_rules: value.tool_rules,
            agent_trace_reporting: value.agent_trace_reporting,
            otel_endpoint: value.otel_endpoint,
            otel_token: value.otel_token,
            otel_service_name: value.otel_service_name,
            otel_sampling_ratio: value.otel_sampling_ratio,
            ponysentry_ingest_url: value.ponysentry_ingest_url,
            ponysentry_client_token: value.ponysentry_client_token,
            cost_budget_usd: value.cost_budget_usd,
            usage_governance_policy: value.usage_governance_policy,
            skill_dirs: value.skill_dirs,
            subagent_max_concurrent: value.subagent_max_concurrent,
            sandbox_allow_network: value.sandbox_allow_network,
            flight_recorder_enabled: value.flight_recorder_enabled,
            show_reasoning_content: value.show_reasoning_content,
        }
    }
}

impl From<AppSettings> for AppSettingsStorage {
    fn from(value: AppSettings) -> Self {
        Self {
            workspace_mode: value.workspace_mode,
            harness_mode: value.harness_mode,
            tool_rules: value.tool_rules,
            agent_trace_reporting: value.agent_trace_reporting,
            otel_endpoint: value.otel_endpoint,
            otel_token: value.otel_token,
            otel_service_name: value.otel_service_name,
            otel_sampling_ratio: value.otel_sampling_ratio,
            ponysentry_ingest_url: value.ponysentry_ingest_url,
            ponysentry_client_token: value.ponysentry_client_token,
            cost_budget_usd: value.cost_budget_usd,
            usage_governance_policy: value.usage_governance_policy,
            skill_dirs: value.skill_dirs,
            subagent_max_concurrent: value.subagent_max_concurrent,
            sandbox_allow_network: value.sandbox_allow_network,
            flight_recorder_enabled: value.flight_recorder_enabled,
            show_reasoning_content: value.show_reasoning_content,
        }
    }
}

/// 沙箱网络放行环境变量覆盖键（优先级高于 `settings.json` 中的 `sandboxAllowNetwork`）。
pub const SANDBOX_ALLOW_NETWORK_ENV: &str = "PONY_SANDBOX_ALLOW_NETWORK";

/// 解析生效的沙箱网络放行策略（`PONY_SANDBOX_ALLOW_NETWORK` > `settings.sandboxAllowNetwork` > 默认 `true`）。
///
/// 安全兜底：若环境变量被设为非空但无法识别的拼写（如 `flase`），一律 fail-closed 返回 `false`，
/// 防止用户试图收紧网络隔离时因拼写错误而静默放行。
pub fn resolve_sandbox_allow_network_with_env(
    settings_value: Option<bool>,
    env_value: Option<&str>,
) -> bool {
    if let Some(raw) = env_value {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            // 仅显式真值放行；显式假值（0/false/no/off）与任何非法拼写统一 fail-closed 为 false。
            return matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
    }
    settings_value.unwrap_or(true)
}

/// 读取当前进程环境与 `AppSettings.sandbox_allow_network` 计算生效的沙箱网络策略。
/// 若环境变量含非法 UTF-8 字节序列，同样 fail-closed 返回 `false`。
pub fn resolve_sandbox_allow_network(settings_value: Option<bool>) -> bool {
    match std::env::var_os(SANDBOX_ALLOW_NETWORK_ENV) {
        Some(raw) => match raw.to_str() {
            Some(text) => resolve_sandbox_allow_network_with_env(settings_value, Some(text)),
            None => false,
        },
        None => resolve_sandbox_allow_network_with_env(settings_value, None),
    }
}

#[derive(Debug)]
pub struct AppSettingsStore {
    path: PathBuf,
}

impl Default for AppSettingsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AppSettingsStore {
    pub fn new() -> Self {
        let mut path = config_dir().unwrap_or_else(|| PathBuf::from("."));
        path.push("pony-agent");
        path.push("settings.json");
        Self::with_path(path)
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn load_view(&self) -> AppSettings {
        match self.try_load_view() {
            Ok(view) => view,
            Err(error) => {
                eprintln!("[pony-agent] app settings load rejected: {error}");
                AppSettings::default()
            }
        }
    }

    /// C18: fallible load path that validates persisted `ToolRule` regexes before returning them.
    pub fn try_load_view(&self) -> Result<AppSettings, String> {
        let storage = self.load_storage_checked()?;
        validate_tool_rules(&storage.tool_rules)?;
        Ok(storage.into())
    }

    pub fn save_view(&self, mut view: AppSettings) -> Result<AppSettings, String> {
        // C18: reject invalid/over-long tool rule regexes instead of persisting a rule that can
        // never match (a silent Deny bypass).
        validate_tool_rules(&view.tool_rules)?;
        // B125：并发上限在落盘前规范化（单一真源 = `subagent_runtime`），读回即生效值。
        // 越界值不拒绝整包保存：clamp 到 `1..=硬顶`，避免「输入 0/99 导致所有设置存不进去」。
        view.subagent_max_concurrent =
            pony_protocol::constants::normalize_subagent_max_concurrent(
                view.subagent_max_concurrent,
            );
        let storage: AppSettingsStorage = view.into();
        self.write_storage(&storage)?;
        Ok(storage.into())
    }

    fn load_storage_checked(&self) -> Result<AppSettingsStorage, String> {
        match fs::read_to_string(&self.path) {
            Ok(content) => serde_json::from_str::<AppSettingsStorage>(&content).map_err(|error| {
                format!(
                    "parse app settings `{}` failed (fail-closed to protect toolRules): {error}",
                    self.path.display()
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(AppSettingsStorage::default())
            }
            Err(error) => Err(format!(
                "read app settings `{}` failed: {error}",
                self.path.display()
            )),
        }
    }

    fn write_storage(&self, storage: &AppSettingsStorage) -> Result<(), String> {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create app settings directory failed: {error}"))?;
        }

        let json = serde_json::to_string_pretty(storage)
            .map_err(|error| format!("serialize app settings failed: {error}"))?;

        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp_path = self
            .path
            .with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
        {
            use std::io::Write;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp_path)
                .map_err(|error| format!("create temp app settings failed: {error}"))?;
            file.write_all(json.as_bytes())
                .map_err(|error| format!("write temp app settings failed: {error}"))?;
            file.sync_all()
                .map_err(|error| format!("sync temp app settings failed: {error}"))?;
        }
        fs::rename(&tmp_path, &self.path).map_err(|error| {
            let _ = fs::remove_file(&tmp_path);
            format!("commit app settings failed: {error}")
        })?;

        // Wave-4.1 L3-B #3：文件含凭据时收紧为仅属主可读写 0600。
        // task-14：`ponysentryClientToken` 与 `otelToken` 同属凭据，必须一并触发收紧。
        // 语义：**best-effort** —— 设置权限失败只降级为 warn 日志，绝不让保存失败。
        // Windows：NTFS ACL 由用户目录继承策略决定，本函数不做额外收紧（见上契约说明）。
        let has_credential = [
            storage.otel_token.as_deref(),
            storage.ponysentry_client_token.as_deref(),
        ]
        .into_iter()
        .any(|token| {
            token
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .is_some()
        });
        if has_credential {
            restrict_to_owner(&self.path);
        }

        Ok(())
    }
}

/// C18: shared validation for persisted/incoming `ToolRule` regexes.
fn validate_tool_rules(rules: &[ToolRule]) -> Result<(), String> {
    for (index, rule) in rules.iter().enumerate() {
        rule.matcher
            .validate()
            .map_err(|message| format!("tool_rules[{index}]: {message}"))?;
    }
    Ok(())
}

/// 把文件权限收紧到仅属主可读写（unix 0600）；非 unix 或失败时静默降级。
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            // 降级：不阻断保存、不 panic（日志面在 otel 模块，此处仅静默或 stderr 之外不新增边界）。
            let _ = error;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn _settings_file_path(base_path: &Path) -> PathBuf {
    base_path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_settings_dir(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pony-settings-{tag}-{stamp}"));
        fs::create_dir_all(&dir).expect("mkdir temp settings dir");
        dir
    }

    /// L3-A #6：`AppSettings` 的 Debug 必须对 `otelToken` 打码。
    #[test]
    fn app_settings_debug_redacts_otel_token() {
        let settings = AppSettings {
            otel_token: Some("SUPER_SECRET_SETTINGS_TOKEN".to_string()),
            otel_endpoint: Some("https://otel.example".to_string()),
            ..Default::default()
        };
        let shown = format!("{settings:?}");
        assert!(
            !shown.contains("SUPER_SECRET_SETTINGS_TOKEN"),
            "L3-A#6：AppSettings Debug 泄漏 otelToken：{shown}"
        );
        assert!(shown.contains("[REDACTED]"), "必须显式标出脱敏位：{shown}");
    }

    /// C1：四个 otel 字段按 camelCase 落盘、可双向读回。
    #[test]
    fn otel_settings_fields_roundtrip_with_camel_case_keys() {
        let dir = temp_settings_dir("camel");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let saved = store
            .save_view(AppSettings {
                otel_endpoint: Some("https://user-otel.example".to_string()),
                otel_token: Some("user-token".to_string()),
                otel_service_name: Some("custom-svc".to_string()),
                otel_sampling_ratio: Some(0.25),
                ..Default::default()
            })
            .expect("save_view 必须成功");
        assert_eq!(saved.otel_service_name.as_deref(), Some("custom-svc"));
        assert_eq!(saved.otel_sampling_ratio, Some(0.25));

        let raw = fs::read_to_string(&path).expect("settings.json readable");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(
            json.get("otelEndpoint").and_then(|value| value.as_str()),
            Some("https://user-otel.example")
        );
        assert_eq!(
            json.get("otelSamplingRatio").and_then(|value| value.as_f64()),
            Some(0.25)
        );
        assert!(json.get("otel_endpoint").is_none(), "不得写出 snake_case 键");

        let loaded = store.load_view();
        assert_eq!(loaded.otel_token.as_deref(), Some("user-token"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// task-14：PonySentry 两个 settings 字段按 camelCase 落盘、可双向读回，且能搬运为快照。
    #[test]
    fn ponysentry_settings_fields_roundtrip_with_camel_case_keys() {
        let dir = temp_settings_dir("ponysentry-camel");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let saved = store
            .save_view(AppSettings {
                ponysentry_ingest_url: Some("https://ingest.example".to_string()),
                ponysentry_client_token: Some("ps-settings-token".to_string()),
                ..Default::default()
            })
            .expect("save_view 必须成功");
        assert_eq!(
            saved.ponysentry_ingest_url.as_deref(),
            Some("https://ingest.example")
        );

        let raw = fs::read_to_string(&path).expect("settings.json readable");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(
            json.get("ponysentryIngestUrl").and_then(|value| value.as_str()),
            Some("https://ingest.example"),
            "落盘键必须是 camelCase `ponysentryIngestUrl`"
        );
        assert_eq!(
            json.get("ponysentryClientToken").and_then(|value| value.as_str()),
            Some("ps-settings-token"),
            "落盘键必须是 camelCase `ponysentryClientToken`"
        );
        assert!(
            json.get("ponysentry_ingest_url").is_none()
                && json.get("ponysentry_client_token").is_none(),
            "不得写出 snake_case 键"
        );

        let loaded = store.load_view();
        assert_eq!(
            loaded.ponysentry_client_token.as_deref(),
            Some("ps-settings-token"),
            "From(AppSettingsStorage) 必须搬运 ponysentryClientToken"
        );

        // 快照搬运：字段一一对应（token 仅作数据透传）。
        let snapshot = loaded.ponysentry_settings_snapshot();
        assert_eq!(
            snapshot.ingest_url.as_deref(),
            Some("https://ingest.example")
        );
        assert_eq!(snapshot.client_token.as_deref(), Some("ps-settings-token"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// task-14：`AppSettings` 的 Debug 必须对 `ponysentryClientToken` 打码。
    #[test]
    fn app_settings_debug_redacts_ponysentry_token() {
        let settings = AppSettings {
            ponysentry_client_token: Some("PONYSENTRY_SECRET_SETTINGS".to_string()),
            ponysentry_ingest_url: Some("https://ingest.example".to_string()),
            ..Default::default()
        };
        let shown = format!("{settings:?}");
        assert!(
            !shown.contains("PONYSENTRY_SECRET_SETTINGS"),
            "task-14：AppSettings Debug 泄漏 ponysentryClientToken：{shown}"
        );
        assert!(shown.contains("[REDACTED]"), "必须显式标出脱敏位：{shown}");
    }

    /// task-14：`ponysentryClientToken` 与 `otelToken` 同属凭据 —— 落盘必须同样收紧为 0600。
    #[cfg(unix)]
    #[test]
    fn settings_file_with_ponysentry_token_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_settings_dir("ponysentry-perm");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        store
            .save_view(AppSettings {
                ponysentry_client_token: Some("owner-only-ps-token".to_string()),
                ..Default::default()
            })
            .expect("save_view 必须成功");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "含 ponysentryClientToken 的 settings.json 必须是 0600，实际 {mode:o}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// L3-B #3：含 token 时 settings.json 权限收紧为 0600（best-effort，unix 断言）。
    #[cfg(unix)]
    #[test]
    fn settings_file_with_token_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_settings_dir("perm");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        store
            .save_view(AppSettings {
                otel_token: Some("owner-only-token".to_string()),
                ..Default::default()
            })
            .expect("save_view 必须成功");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "含 token 的 settings.json 必须是 0600，实际 {mode:o}");

        // 无 token 时不做额外收紧（沿用系统默认，不阻断保存）。
        store
            .save_view(AppSettings::default())
            .expect("无 token 保存必须成功");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skill_dirs_settings_roundtrip_with_camel_case_key() {
        let dir = temp_settings_dir("skill_dirs_roundtrip");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let target_dirs = vec![
            PathBuf::from("/custom/skills/team-alpha"),
            PathBuf::from("/custom/skills/team-beta"),
        ];

        let saved = store
            .save_view(AppSettings {
                skill_dirs: target_dirs.clone(),
                ..Default::default()
            })
            .expect("save_view with skill_dirs should succeed");

        assert_eq!(saved.skill_dirs, target_dirs);

        let content = fs::read_to_string(&path).expect("read settings.json");
        assert!(
            content.contains("\"skillDirs\""),
            "settings.json must serialize skill_dirs as skillDirs: {content}"
        );

        let loaded = store.load_view();
        assert_eq!(loaded.skill_dirs, target_dirs);

        let _ = fs::remove_dir_all(&dir);
    }

    /// B125：并发上限按 camelCase 落盘、保存期 clamp 回显、未配置时不写键。
    #[test]
    fn subagent_max_concurrent_roundtrips_with_camel_case_and_clamps() {
        let dir = temp_settings_dir("subagent-concurrency");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let saved = store
            .save_view(AppSettings {
                subagent_max_concurrent: Some(99),
                ..Default::default()
            })
            .expect("save_view 必须成功");
        assert_eq!(
            saved.subagent_max_concurrent,
            Some(pony_protocol::constants::SUBAGENT_MAX_CONCURRENT_CEILING),
            "越界值必须在保存期 clamp 并回显生效值"
        );

        let raw = fs::read_to_string(&path).expect("settings.json readable");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(
            json.get("subagentMaxConcurrent")
                .and_then(|value| value.as_u64()),
            Some(8)
        );
        assert!(
            json.get("subagent_max_concurrent").is_none(),
            "不得写出 snake_case 键"
        );

        let loaded = store.load_view();
        assert_eq!(loaded.subagent_max_concurrent, Some(8));

        // 未配置 ⇒ 不写键、读回 None（引擎回落默认值）。
        let cleared = store
            .save_view(AppSettings {
                subagent_max_concurrent: None,
                ..Default::default()
            })
            .expect("save_view 必须成功");
        assert_eq!(cleared.subagent_max_concurrent, None);
        let raw = fs::read_to_string(&path).expect("settings.json readable");
        assert!(
            !raw.contains("subagentMaxConcurrent"),
            "None 不应写出键：{raw}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_load_view_fails_closed_on_corrupt_json() {
        let dir = temp_settings_dir("corrupt-json");
        let path = dir.join("settings.json");
        fs::write(&path, "{ invalid json").expect("write corrupt settings");
        let store = AppSettingsStore::with_path(path);
        let err = store
            .try_load_view()
            .expect_err("corrupt settings.json must fail closed");
        assert!(err.contains("fail-closed"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sandbox_allow_network_round_trip_and_resolution_precedence() {
        let dir = temp_settings_dir("sandbox-allow-network");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        // 默认不写键且解析为 true
        let default_view = store.load_view();
        assert_eq!(default_view.sandbox_allow_network, None);
        assert!(resolve_sandbox_allow_network_with_env(
            default_view.sandbox_allow_network,
            None
        ));

        // 显式关闭联网落盘并回读
        let saved_false = store
            .save_view(AppSettings {
                sandbox_allow_network: Some(false),
                ..Default::default()
            })
            .expect("save false");
        assert_eq!(saved_false.sandbox_allow_network, Some(false));
        let raw_false = fs::read_to_string(&path).expect("read settings.json");
        assert!(
            raw_false.contains(r#""sandboxAllowNetwork": false"#),
            "missing camelCase key: {raw_false}"
        );
        assert!(!resolve_sandbox_allow_network_with_env(
            saved_false.sandbox_allow_network,
            None
        ));

        // 环境变量优先级高于 settings.json，且非法值 fail-closed 为 false
        assert!(resolve_sandbox_allow_network_with_env(Some(false), Some("1")));
        assert!(resolve_sandbox_allow_network_with_env(Some(false), Some("TRUE")));
        assert!(resolve_sandbox_allow_network_with_env(Some(false), Some(" yes ")));
        assert!(!resolve_sandbox_allow_network_with_env(Some(true), Some("0")));
        assert!(!resolve_sandbox_allow_network_with_env(Some(true), Some("false")));
        assert!(!resolve_sandbox_allow_network_with_env(Some(true), Some("off")));
        assert!(!resolve_sandbox_allow_network_with_env(Some(true), Some("flase")));
        assert!(!resolve_sandbox_allow_network_with_env(None, Some("invalid")));
        // 空串 / 纯空白视为未设置，回落 settings.json
        assert!(!resolve_sandbox_allow_network_with_env(Some(false), Some("   ")));
        assert!(resolve_sandbox_allow_network_with_env(None, Some("")));

        // 清空为 None 后不再写出该键
        let cleared = store
            .save_view(AppSettings {
                sandbox_allow_network: None,
                ..Default::default()
            })
            .expect("save None");
        assert_eq!(cleared.sandbox_allow_network, None);
        let raw_cleared = fs::read_to_string(&path).expect("read cleared settings.json");
        assert!(
            !raw_cleared.contains("sandboxAllowNetwork"),
            "None should omit key: {raw_cleared}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flight_recorder_enabled_roundtrips_with_camel_case_key() {
        let dir = temp_settings_dir("flight-recorder-enabled");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let default_view = store.load_view();
        assert_eq!(default_view.flight_recorder_enabled, None);
        assert!(default_view.flight_recorder_enabled.unwrap_or(true));

        let saved_false = store
            .save_view(AppSettings {
                flight_recorder_enabled: Some(false),
                ..Default::default()
            })
            .expect("save false");
        assert_eq!(saved_false.flight_recorder_enabled, Some(false));
        let raw_false = fs::read_to_string(&path).expect("read settings.json");
        assert!(
            raw_false.contains(r#""flightRecorderEnabled": false"#),
            "missing camelCase key: {raw_false}"
        );
        assert_eq!(store.load_view().flight_recorder_enabled, Some(false));

        let cleared = store
            .save_view(AppSettings {
                flight_recorder_enabled: None,
                ..Default::default()
            })
            .expect("save None");
        assert_eq!(cleared.flight_recorder_enabled, None);
        let raw_cleared = fs::read_to_string(&path).expect("read cleared settings.json");
        assert!(
            !raw_cleared.contains("flightRecorderEnabled"),
            "None should omit key: {raw_cleared}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_reasoning_content_roundtrips_with_camel_case_key() {
        let dir = temp_settings_dir("show-reasoning-content");
        let path = dir.join("settings.json");
        let store = AppSettingsStore::with_path(path.clone());

        let default_view = store.load_view();
        assert_eq!(default_view.show_reasoning_content, None);
        assert!(!default_view.show_reasoning_content.unwrap_or(false));

        let saved_true = store
            .save_view(AppSettings {
                show_reasoning_content: Some(true),
                ..Default::default()
            })
            .expect("save true");
        assert_eq!(saved_true.show_reasoning_content, Some(true));
        let raw_true = fs::read_to_string(&path).expect("read settings.json");
        assert!(
            raw_true.contains(r#""showReasoningContent": true"#),
            "missing camelCase key: {raw_true}"
        );
        assert_eq!(store.load_view().show_reasoning_content, Some(true));

        let cleared = store
            .save_view(AppSettings {
                show_reasoning_content: None,
                ..Default::default()
            })
            .expect("save None");
        assert_eq!(cleared.show_reasoning_content, None);
        let raw_cleared = fs::read_to_string(&path).expect("read cleared settings.json");
        assert!(
            !raw_cleared.contains("showReasoningContent"),
            "None should omit key: {raw_cleared}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
