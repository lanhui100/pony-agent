//! Agent Trace 的 OpenTelemetry 装配与门禁面（Wave43 B2 实现落地）。
//!
//! 本模块是 trace 上报的**唯一**契约面：公开签名只使用中性类型（[`AttrValue`]、
//! 各类 `*SpanInput`、[`OtelConfig`]），任何 OTel SDK 类型都被封装在私有实现里，
//! 以保证契约可被无网络、无全局态的单测直接驱动。
//!
//! 隐私门禁总契约：全局上报开关默认**关闭**；关闭态必须做到**零 span 分配、零网络出口**
//! （由 `GatedSampler` 在关闭态直接返回 `Drop` 决策保证）。手动上传
//! （[`force_export_session_trace`]）是逐次授权的旁路动作，不受该开关约束，且**不改变**
//! 开关末态（RAII 旁路守卫：递增 → 作用域结束递减）。
//!
//! 导出通路：OTLP/HTTP-protobuf（reqwest 异步客户端）+ `BatchSpanProcessor` 后台线程。
//! reqwest 异步客户端在发送时需要一个 tokio reactor，而批量导出线程不是 tokio 线程，
//! 因此 [`init`] 建立一个 1-worker runtime，并在导出 future 内部 `Handle::enter()`
//! 之后才 poll 内层导出（`RuntimeExporter`）；runtime 句柄随全局态存活，[`shutdown`]
//! 时才随之释放。

/// 最小 JSON 日志面（D8）：仅服务本次新增 trace 代码路径。
pub mod log;
pub mod spool;


mod constants;
pub use self::constants::*;
mod export_replay;
mod gzip_client;
mod span_attrs;
pub use self::span_attrs::*;
mod span_guards;
pub use self::span_guards::*;

/// trace 装配配置。
///
/// 契约：由宿主装配点（Tauri 启动路径）构造后传给 [`init`]；字段可被环境变量覆盖，
/// 见 `OtelConfig::from_env`。
#[derive(Clone, PartialEq)]
pub struct OtelConfig {
    /// OTLP/HTTP 端点；缺省 [`DEFAULT_PUBLIC_ENDPOINT`]（桌面端公网出口 `https://otel.ponyjob.top`）。
    ///
    /// 说明：集群内 collector（[`DEFAULT_ENDPOINT`]）**只是**一个常量取值，需经
    /// [`ENV_OTLP_ENDPOINT`] 或 settings 显式指定才会生效，不再是内置缺省。
    pub endpoint: String,
    /// `service.name`；缺省 [`DEFAULT_SERVICE_NAME`]。
    pub service_name: String,
    /// 采样率（0.0~1.0）；缺省 [`DEFAULT_SAMPLING_RATIO`]。
    pub sampling_ratio: f64,
    /// 额外导出 header（名称, 值）；缺省为空（鉴权 token 由 [`ENV_PONY_OTEL_TOKEN`] 注入）。
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for OtelConfig {
    /// F1：手写 Debug，**绝不**打印任何 header 值（鉴权 token 一律 `[REDACTED]`）。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, _value)| (name.as_str(), "[REDACTED]"))
            .collect();
        formatter
            .debug_struct("OtelConfig")
            .field("endpoint", &self.endpoint)
            .field("service_name", &self.service_name)
            .field("sampling_ratio", &self.sampling_ratio)
            .field("headers", &headers)
            .finish()
    }
}

impl Default for OtelConfig {
    /// 契约（缺省语义）：`endpoint` = [`DEFAULT_PUBLIC_ENDPOINT`]（桌面端公网出口）、
    /// `service_name` = [`DEFAULT_SERVICE_NAME`]、`sampling_ratio` = [`DEFAULT_SAMPLING_RATIO`]、
    /// `headers` 为空。
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_PUBLIC_ENDPOINT.to_string(),
            service_name: DEFAULT_SERVICE_NAME.to_string(),
            sampling_ratio: DEFAULT_SAMPLING_RATIO,
            headers: Vec::new(),
        }
    }
}

/// settings 持久化来源的中性快照（Wave-4 C1：`settings > env > 内置默认`）。
///
/// 契约：由宿主（Tauri `load_app_settings` 路径）从 `AppSettings` 构造；
/// 字段为 `None` 表示「该项未配置」——必须继续向下一来源回落，**不得**用空串占位。
/// 凭据（[`OtelSettingsSnapshot::token`]）只允许流入导出 header，绝不进入日志/回显
/// （因此本类型**手写 Debug**，token 一律 `[REDACTED]`）。
#[derive(Clone, Default, PartialEq)]
pub struct OtelSettingsSnapshot {
    /// 用户配置的 OTLP 端点；`None`/空串 ⇒ 回落 env ⇒ 内置公网缺省。
    pub endpoint: Option<String>,
    /// 用户配置的鉴权 token；`None`/空串 ⇒ 回落 env ⇒ 不注入（零 egress 凭证态）。
    pub token: Option<String>,
    /// 用户配置的 `service.name`；`None`/空串 ⇒ 回落 env ⇒ [`DEFAULT_SERVICE_NAME`]。
    pub service_name: Option<String>,
    /// 用户配置的采样率；`None` 或越界 ⇒ 回落 env ⇒ [`DEFAULT_SAMPLING_RATIO`]。
    pub sampling_ratio: Option<f64>,
}

impl fmt::Debug for OtelSettingsSnapshot {
    /// F1/C1.5：**绝不**打印 token 明文（与 [`OtelConfig`] 手写 Debug 同一约束）。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OtelSettingsSnapshot")
            .field("endpoint", &self.endpoint)
            .field(
                "token",
                &self.token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("service_name", &self.service_name)
            .field("sampling_ratio", &self.sampling_ratio)
            .finish()
    }
}

/// 按「settings > env > 内置默认」解析最终生效配置（纯函数，无全局态、无网络 IO）。
///
/// 调用方：宿主启动装配点（`otel::init` 之前）与单测；`env` 参数显式传入，
/// **不读进程环境**（进程环境只在 [`from_env`] 里采集），保证可测性与可重放性。
/// 语义：
/// - `settings` 的每个非空字段优先于 `env` 同名项；
/// - `env` 覆盖内置缺省（[`ENV_OTLP_ENDPOINT`] / [`ENV_SERVICE_NAME`] / [`ENV_SAMPLER_ARG`] /
///   [`ENV_PONY_OTEL_TOKEN`]）；
/// - token 统一组装为 [`AUTH_HEADER_NAME`] header（值见 `authorization_header_value`），
///   settings 与 env 互斥生效，绝不重复叠加；
/// - 采样率越界（非有限值或不在 0.0~1.0）时该来源**拒绝采纳**并降级到下一来源，不 panic。
pub fn resolve_config(
    settings: Option<&OtelSettingsSnapshot>,
    env: Option<&[(&str, &str)]>,
) -> OtelConfig {
    resolve_config_with_build_token(settings, env, build_time_otel_token())
}

/// [`resolve_config`] 的可测内核：把「构建期烧录 token」作为参数显式传入。
///
/// 拆出来是为了让「最低优先级兜底」可被单测锁定——`option_env!` 在测试构建里恒为 `None`，
/// 不拆开就无法验证 "settings/env 都没给时用构建期值" 与 "用户显式配置不会被覆盖"。
pub fn resolve_config_with_build_token(
    settings: Option<&OtelSettingsSnapshot>,
    env: Option<&[(&str, &str)]>,
    build_token: Option<&str>,
) -> OtelConfig {
    let mut config = OtelConfig::default();
    let lookup = |name: &str| -> Option<String> {
        env.and_then(|pairs| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
    };

    // ---- 第二优先级：进程 env ----
    if let Some(endpoint) = lookup(ENV_OTLP_ENDPOINT) {
        config.endpoint = endpoint;
    }
    if let Some(service_name) = lookup(ENV_SERVICE_NAME) {
        config.service_name = service_name;
    }
    if let Some(raw_ratio) = lookup(ENV_SAMPLER_ARG) {
        match parse_sampling_ratio(&raw_ratio) {
            Some(ratio) => config.sampling_ratio = ratio,
            None => log::log_json(
                "warn",
                &format!(
                    "otel::resolve_config：{ENV_SAMPLER_ARG} 取值非法，已回落缺省采样率 {DEFAULT_SAMPLING_RATIO}：{raw_ratio}"
                ),
                None,
            ),
        }
    }
    if let Some(token) = lookup(ENV_PONY_OTEL_TOKEN) {
        set_authorization_header(&mut config.headers, &token);
    }

    // ---- 第一优先级：settings 持久化 ----
    if let Some(settings) = settings {
        if let Some(endpoint) = non_empty_setting(settings.endpoint.as_deref()) {
            config.endpoint = endpoint;
        }
        if let Some(service_name) = non_empty_setting(settings.service_name.as_deref()) {
            config.service_name = service_name;
        }
        if let Some(ratio) = settings.sampling_ratio {
            match parse_sampling_ratio(&ratio.to_string()) {
                Some(ratio) => config.sampling_ratio = ratio,
                None => log::log_json(
                    "warn",
                    &format!(
                        "otel::resolve_config：settings 采样率越界（须 0.0~1.0），已忽略并沿用上一来源：{ratio}"
                    ),
                    None,
                ),
            }
        }
        // C1.5：settings token 为空串 ⇒ 等同未配置（继续沿用 env 结果 / 零凭证）。
        if let Some(token) = non_empty_setting(settings.token.as_deref()) {
            set_authorization_header(&mut config.headers, &token);
        }
    }

    // 最低优先级兜底：构建期烧录 token（release 产物零配置可用）。
    // 仅在 settings 与 env 都没给凭证时生效，因此不会覆盖用户显式配置。
    if config.headers.is_empty() {
        if let Some(token) = build_token.map(str::trim).filter(|value| !value.is_empty()) {
            set_authorization_header(&mut config.headers, token);
        }
    }

    config
}

impl OtelConfig {
    /// 由 settings 持久化快照 + 进程环境变量解析生效配置（宿主启动装配点）。
    ///
    /// 语义：等价于 `resolve_config(settings, Some(进程 env 白名单))`；先按 env 组装，
    /// 再用 settings 覆盖。失败语义：不返回错误（越界/非法项降级为 warn 日志）。
    pub fn from_settings(settings: Option<&OtelSettingsSnapshot>) -> OtelConfig {
        let pairs = process_env_pairs();
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        resolve_config(settings, Some(borrowed.as_slice()))
    }
}

/// settings 字符串项清洗：`None`/纯空白 ⇒ `None`（回落下一来源）。
fn non_empty_setting(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 采样率解析：仅接受有限且落在 0.0~1.0 的值，其余返回 `None`（拒绝采纳）。
fn parse_sampling_ratio(raw: &str) -> Option<f64> {
    match raw.trim().parse::<f64>() {
        Ok(ratio) if ratio.is_finite() && (0.0..=1.0).contains(&ratio) => Some(ratio),
        _ => None,
    }
}

/// 设置鉴权 header：先摘除同名的既有项（settings 覆盖 env，绝不叠加）。
fn set_authorization_header(headers: &mut Vec<(String, String)>, token: &str) {
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case(AUTH_HEADER_NAME));
    headers.push((
        AUTH_HEADER_NAME.to_string(),
        authorization_header_value(token),
    ));
}

/// 采集进程环境变量白名单（仅 OTel 相关四项）；未设置/空白项不出现在结果里。
fn process_env_pairs() -> Vec<(String, String)> {
    [ENV_OTLP_ENDPOINT, ENV_SERVICE_NAME, ENV_SAMPLER_ARG, ENV_PONY_OTEL_TOKEN]
        .iter()
        .filter_map(|name| {
            env_non_empty(name).map(|value| ((*name).to_string(), value))
        })
        .collect()
}

/// 默认部署环境（PA-153 / task-13）：
/// - 优先级 1（运行时环境）：`PONY_OTEL_ENVIRONMENT`（由 `resolve_resource_attributes` 处理）；
/// - 优先级 2（构建期发布标记）：若设置了 `PONY_RELEASE_BUILD=1`（release.yml CI 流程注入），则为 `production`；
/// - 优先级 3（构建档位兜底）：仅当 `PONY_RELEASE_BUILD` 未设时，缺省判定为 `development`（即使 debug_assertions=false
///   也是本地 release 构建的开发/调试会话，避免误标 production）。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn default_deployment_environment_with_release_flag(
    debug_assertions: bool,
    release_build: Option<&str>,
) -> &'static str {
    if let Some(flag) = release_build {
        if flag == "1" || flag.eq_ignore_ascii_case("true") {
            return ENVIRONMENT_PRODUCTION;
        }
    }
    let _ = debug_assertions;
    ENVIRONMENT_DEVELOPMENT
}

#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn default_deployment_environment(debug_assertions: bool) -> &'static str {
    default_deployment_environment_with_release_flag(debug_assertions, option_env!("PONY_RELEASE_BUILD"))
}

/// 显式注入版本串的合法化上限（契约 PA51-C1-T4）：trim 后字节长度上限 **64**。
const SERVICE_VERSION_MAX_BYTES: usize = 64;

/// 合法化**显式入参**里的版本串（契约 PA51-C1-T4，作用域仅限显式入参与
/// [`crate::ponysentry::PonySentryConfig::with_release`]）：
/// ① 拒绝任何 `char::is_control()` 控制字符（`\n` / `\r` / `\t` / NUL 等，先于 trim 判定，
///    否则 `"1.2.3\n"` 会被 trim 洗白）；② trim 后为空 ⇒ 未设置；③ trim 后字节长度上限 64。
/// 不合规一律返回 `None`（= 视为未设置，下落下一级），**绝不**写入非法值、绝不 panic。
///
/// 注意：env `PONY_OTEL_SERVICE_VERSION` **不**走本规则（v4-V4-1：保持既有 trim-only 语义）。
fn normalize_service_version(value: &str) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > SERVICE_VERSION_MAX_BYTES {
        return None;
    }
    Some(trimmed.to_string())
}

/// 进程内已解析的 `service.version`（**每次 init 覆盖写入**，供 span 级 `langfuse.release` 复用）。
///
/// wave-61-team CI 修复（2026-11-03）：原为 `OnceLock<String>`（首写者胜），而 PA-153-T2 的
/// 「先覆盖、后置空白」双相位验收要求第二次 init 重新解析 env —— OnceLock 会让首个相位的
/// `9.9.9-wave45` 残留到第二相位，使 `otel_resource_env_test` 恒红（该用例在基线 commit
/// `52a7a21` 上同样红，属**既有**缺陷；本次修复以「每次 init 覆盖」恢复 init 期快照语义）。
/// 生产路径单次 init，行为不变；只有「同进程多次 init」（测试/关闭后重启）才可见差异。
static RESOLVED_SERVICE_VERSION: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// 当前进程的发布版本（`langfuse.release` 取值；ADR 0055）。
///
/// 取值顺序：init 阶段已解析的 `service.version` → env [`ENV_PONY_OTEL_SERVICE_VERSION`]
/// → 本 crate 的 `CARGO_PKG_VERSION`（与 resource 三级优先保持同源，禁止另起口径）。
pub fn current_release_version() -> String {
    RESOLVED_SERVICE_VERSION
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| env_non_empty(ENV_PONY_OTEL_SERVICE_VERSION))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// 解析 resource 归因属性（PA-153 + wave-51 C1）：`service.version` + `deployment.environment`。
///
/// 语义：`env` 取值 **trim 后非空**即覆盖默认（既有语义不变）；空白串等同未设置（回落默认）。
/// `service_version`（显式入参，wave-51 C1）取值三级优先：
/// 1. `service_version` 显式入参（经 `normalize_service_version` 合法化，不合规视为未设置）；
/// 2. env [`ENV_PONY_OTEL_SERVICE_VERSION`]（trim-only，既有语义）；
/// 3. 本 crate 的 `CARGO_PKG_VERSION`（兜底）。
///    纯函数（env 由调用方注入）：实现期单测据此覆盖 release 分支与空白串回退。
pub fn resolve_resource_attributes(
    env: impl Fn(&str) -> Option<String>,
    service_version: Option<&str>,
) -> Vec<(String, String)> {
    let override_value = |name: &str| {
        env(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let service_version = service_version
        .and_then(normalize_service_version)
        .or_else(|| override_value(ENV_PONY_OTEL_SERVICE_VERSION))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let environment = override_value(ENV_PONY_OTEL_ENVIRONMENT)
        .unwrap_or_else(|| default_deployment_environment(cfg!(debug_assertions)).to_string());
    let mut attrs = vec![
        (RESOURCE_SERVICE_VERSION.to_string(), service_version.clone()),
        (RESOURCE_DEPLOYMENT_ENVIRONMENT.to_string(), environment),
        (RESOURCE_PONY_APP_NAME.to_string(), PONY_APP_NAME.to_string()),
        // r1-dim6 F2：`langfuse.release` 此前只写在 span 属性。Langfuse 的
        // `OtelIngestionProcessor.createTraceEvent` 取 `spanAttributes[RELEASE] ??
        // resourceAttributes[RELEASE]`；浅 trace（由子 span 先到触发）不含该 span 属性，
        // 后到的浅 trace 会把 trace.release 覆写为 null（实测 9/9）。resource 侧同值补齐后
        // 两条路径都能取到；与 `service.version` 同源（ADR 0055 已定该语义）。
        (ATTR_LANGFUSE_RELEASE.to_string(), service_version),
    ];
    let mut is_probe = false;
    if let Some(probe) = override_value(ENV_PONY_OTEL_PROBE) {
        if probe.eq_ignore_ascii_case("true") || probe == "1" || probe.eq_ignore_ascii_case("probe") {
            attrs.push((RESOURCE_PONY_PROBE.to_string(), "true".to_string()));
            is_probe = true;
        }
    }
    let client_kind = if is_probe {
        INGEST_CLIENT_KIND_PROBE
    } else {
        INGEST_CLIENT_KIND_DEVICE
    };
    attrs.push((RESOURCE_INGEST_CLIENT_KIND.to_string(), client_kind.to_string()));
    attrs
}

/// 装配入口（wave-51 C1）：由调用方显式注入安装包版本后再安装全局 trace provider。
///
/// 调用方：宿主启动路径（Tauri 装配点）—— 桌面端传 `app.package_info().version`，
/// 使 resource `service.version` 与安装包发布线对齐（审计 §4 P0-1）。
/// 优先级契约（`service.version` resource 属性，三级，高者优先）：
/// 1. 显式入参 `service_version`（经 `normalize_service_version` 合法化：控制字符/空白/超 64 字节 ⇒ 未设置）；
/// 2. 进程 env [`ENV_PONY_OTEL_SERVICE_VERSION`]（既有 trim-only 语义，不新增过滤）；
/// 3. 本 crate 的 `CARGO_PKG_VERSION`（兜底）。
///
/// 关系：[`init`] 等价于本函数传入 `None`；校验/失败/可重入语义与 [`init`] 完全一致，
/// 二者互斥 —— 同一进程生命周期内至多成功装配一次。
/// 语义：以 `config` 建立导出通路与资源属性；provider 常驻，开关只翻转门禁位
/// （本函数**不改变**上报开关，缺省仍为 `false`）。
/// 失败语义：配置非法或端点不可解析时返回 `Err`，调用方记录告警后**继续启动**，
/// 不得 panic、不得阻断主链路；失败时全局态整体回滚为「未 init」，不留半初始化状态。
/// 可重入：本函数返回 `Ok` 后，需先 [`shutdown`] 才能再次装配。
pub fn init_with_service_version(
    config: OtelConfig,
    service_version: Option<&str>,
) -> Result<(), String> {
    if config.endpoint.trim().is_empty() {
        return Err("otel::init：OTLP 端点不得为空".to_string());
    }
    // ADVISORY(F1)：绝不把鉴权 token 送上明文 HTTP 外网端点。
    if let Some((name, _)) = config
        .headers
        .iter()
        .find(|(name, _)| is_sensitive_header(name))
    {
        if is_plaintext_remote(&config.endpoint) {
            return Err(format!(
                "otel::init：拒绝在明文 HTTP 的外网端点上发送鉴权 header `{name}`（请改用 https）"
            ));
        }
    }
    if !config.sampling_ratio.is_finite() || !(0.0..=1.0).contains(&config.sampling_ratio) {
        return Err(format!(
            "otel::init：采样率必须落在 0.0~1.0，实际 {}",
            config.sampling_ratio
        ));
    }
    {
        let guard = lock_state();
        if guard.is_some() {
            return Err("otel::init：已初始化，需先调用 shutdown() 才能再次 init()".to_string());
        }
    }

    // 导出用 1-worker runtime：先建 runtime，再在它的上下文里构造 reqwest 客户端。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .thread_name(RUNTIME_THREAD_NAME)
        .build()
        .map_err(|err| format!("otel::init：导出 runtime 创建失败：{err}"))?;

    // 任一步失败都直接返回 Err：此时全局态仍为 None（整体回滚），runtime 随之释放。
    let exporter = {
        let _runtime_context = runtime.enter();
        build_runtime_exporter(&config, runtime.handle().clone())?
    };

    let resource_attributes = resolve_resource_attributes(env_non_empty, service_version);
    // ADR 0055：把解析后的 `service.version` 固化为进程级 release 真值，供 span 级
    // `langfuse.release` 复用（避免 span 层另起口径导致版本漂移）。
    if let Some((_, version)) = resource_attributes
        .iter()
        .find(|(key, _)| key == RESOURCE_SERVICE_VERSION)
    {
        if let Ok(mut guard) = RESOLVED_SERVICE_VERSION.write() {
            *guard = Some(version.clone());
        }
    }
    let resource = opentelemetry_sdk::Resource::builder()
        .with_service_name(config.service_name.clone())
        // PA-153：resource 补齐归因维度（service.version / deployment.environment）；
        // 每份 ResourceSpans 各一次，值来自显式入参 / env 覆盖 / 构建档位默认（wave-51 C1）。
        .with_attributes(
            resource_attributes
                .into_iter()
                .map(|(key, value)| KeyValue::new(key, opentelemetry::Value::String(value.into()))),
        )
        .build();
    // ADVISORY：批量管道显式有界（队列/批量/并发/超时都钉死，不依赖 SDK 缺省与 env 漂移）。
    let batch_config = opentelemetry_sdk::trace::BatchConfigBuilder::default()
        .with_max_queue_size(BATCH_MAX_QUEUE_SIZE)
        .with_max_export_batch_size(BATCH_MAX_EXPORT_BATCH_SIZE)
        .with_scheduled_delay(Duration::from_millis(BATCH_SCHEDULED_DELAY_MS))
        .build();
    let batch_processor = BatchSpanProcessor::builder(exporter)
        .with_batch_config(batch_config)
        .build();
    let provider = SdkTracerProvider::builder()
        .with_sampler(GatedSampler {
            ratio: config.sampling_ratio,
        })
        .with_resource(resource)
        .with_span_processor(batch_processor)
        .build();
    let tracer = provider.tracer(TRACER_NAME);

    let state = Arc::new(OtelState {
        provider,
        tracer,
        config,
        _runtime: runtime,
    });

    let mut guard = lock_state();
    if guard.is_some() {
        // 并发 init 竞争：后者整体回滚，不覆盖已生效的全局态。
        return Err("otel::init：并发初始化竞争，已存在生效中的 provider".to_string());
    }

    let auth_configured = state
        .config
        .headers
        .iter()
        .any(|(name, _)| is_sensitive_header(name));
    if !auth_configured && is_remote_endpoint(&state.config.endpoint) {
        log::log_json(
            "warn",
            &format!(
                "otel::init：导出已启用但未配置鉴权 token → 公网 edge 会拒绝（401），\
                 本进程 trace 不会出现在 Tempo/Langfuse；请在 Settings 填 OTel token 或设 PONY_OTEL_TOKEN（端点：{}）",
                state.config.endpoint
            ),
            None,
        );
    }

    *guard = Some(state);
    Ok(())
}

/// 装配入口（既有签名，语义零变更）：等价于 [`init_with_service_version`] 传入 `None` ——
/// `service.version` 仍按 env [`ENV_PONY_OTEL_SERVICE_VERSION`] > `CARGO_PKG_VERSION` 解析。
///
/// 调用方：无安装包版本可注入的装配点（CLI / TUI / 单测）。
pub fn init(config: OtelConfig) -> Result<(), String> {
    init_with_service_version(config, None)
}

/// 装配逆过程：flush 并释放 provider 及其后台资源。
///
/// 调用方：宿主退出路径（Tauri 退出事件），必须显式调用一次。
/// 语义：幂等，可重复调用；返回后允许再次 [`init`]。
/// 失败语义：不返回错误——任何内部异常都必须在内部吞掉并降级为日志，绝不 panic。
pub fn shutdown() {
    shutdown_bounded(SHUTDOWN_TIMEOUT_MS);
}

/// 带预算的 [`shutdown`]：provider 关闭等待上限由调用方给定（毫秒）。
///
/// 调用方：进程退出路径（Wave-4.1 A5：退出总预算 ≤3000ms 时传入 1000ms 档位）。
/// 语义：与 [`shutdown`] 完全一致（幂等、不 panic、失败只降级 warn），仅把内部
/// `shutdown_with_timeout` 的等待上限替换为 `timeout_ms`（内部仍按 `MAX_FLUSH_WAIT_MS` 夹值）。
pub fn shutdown_bounded(timeout_ms: u64) {
    let state = take_state();
    let Some(state) = state else {
        return;
    };
    let wait_ms = timeout_ms.min(MAX_FLUSH_WAIT_MS);

    let provider = state.provider.clone();
    match provider.shutdown_with_timeout(Duration::from_millis(wait_ms)) {
        Ok(()) => {
            // 正常路径（A7）：先显式释放 provider（导出线程 / reqwest Client），
            // 再释放含 runtime 的全局态 —— runtime 必须活到所有导出 future 结束之后。
            drop(provider);
            if tokio::runtime::Handle::try_current().is_ok() {
                // 若处于异步 runtime 线程中直接 drop Runtime 会因阻塞等待 worker panic；
                // 移交独立 std 线程安全释放。
                std::thread::spawn(move || drop(state));
            } else {
                drop(state);
            }
        }
        Err(err) => {
            // 超时/失败路径（task-10）：**有意不释放** runtime。
            // 关闭中的 runtime 会与仍在退出中的后台导出线程竞争，触发
            // `Tokio ... being shutdown` panic；这里改为保留 runtime 至进程终止，仅记 warn。
            degraded_warn(
                &format!(
                    "otel::shutdown：provider 关闭超时或失败，导出 runtime 保留至进程终止：{err}"
                ),
                None,
            );
            std::mem::forget(state);
            drop(provider);
        }
    }
}

/// 把当前已入队 span 强制导出，等待至多 `timeout_ms` 毫秒。
///
/// 调用方：手动上传旁路与进程退出前的兜底 flush；测试用它取得确定性导出时序。
/// 语义：未调用过 [`init`] 时返回 `Err`；超时视为失败但仍返回（不 panic、不阻塞调用方）。
/// 失败语义：`Err(String)` 描述失败原因，调用方只记日志，不得冒泡到 turn 主链路。
pub fn force_flush(timeout_ms: u64) -> Result<(), String> {
    let state = current_state().ok_or_else(|| "otel::force_flush：尚未 init".to_string())?;
    flush_state(&state, timeout_ms)
}

/// 退出 flush 预算（毫秒）：等于单次导出最坏耗时，占满 NFR 导出预算（r2-dim1 attempt 2）。
///
/// 口径推导（attempt 1 实测反证）：导出层单次网络超时 `EXPORT_TIMEOUT_MS` = 3000ms，
/// 而 attempt 1 的预算 1000ms < 3000ms ⇒ 只要队列真有尾批 span 待导出且网络非瞬时，
/// `flush_state` 的 `recv_timeout(1000)` 必先超时，等于「加了 flush 与没加等价」
/// （实测 `s1-t02-read-explain` 三行 warn 连发且根 span 整条缺失）。
/// 预算必须 ≥ 一次导出的最坏耗时才能保证「导出完成」这一语义，故取 3000ms。
pub const EXIT_FLUSH_BUDGET_MS: u64 = 3_000;

/// 退出 flush 幂等标记（`process::exit` 前的显式调用与 `Drop` 共享短路）。
static EXIT_FLUSH_DONE: AtomicBool = AtomicBool::new(false);

/// 进程退出路径的有界 flush 出口（CLI / TUI / 桌面端共用，唯一实现）。
///
/// r2-dim1 attempt 1：批量调度周期 `BATCH_SCHEDULED_DELAY_MS`=5000ms 远大于关闭等待上限
/// `SHUTDOWN_TIMEOUT_MS`=1000ms，而单次导出网络超时 3000ms ⇒ 尾批 span 在关闭窗口内
/// 必然导出未完成，`shutdown()` 走 `mem::forget` 后进程退出（实测 3 会话关闭超时 warn，
/// 其中 2 个 `agent.turn` 根 span 整条缺失）。
/// attempt 2：本函数预算提到 `EXPORT_TIMEOUT_MS`（3000ms），并把 `SHUTDOWN_TIMEOUT_MS`
/// 压到只够线程握手的 100ms —— 预算主体给唯一有收益的一步，退出总预算仍不超过 NFR
/// `observability.exporter_flush_timeout_ms`（flush 步 3000ms）。
/// 契约：有界／幂等／未装配静默跳过／失败只降级 warn，绝不 panic，也不阻断退出。
pub fn flush_on_exit(stage: &str) {
    if config().is_none() || EXIT_FLUSH_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Err(message) = force_flush(EXIT_FLUSH_BUDGET_MS) {
        degraded_warn(&format!("退出 flush（{stage}）未在预算内完成：{message}"), None);
    }
}

/// 翻转全局上报开关。
///
/// 调用方：宿主设置读取/保存路径（启动时按持久化值回填 + 用户改开关即时生效）。
/// 语义：`false` 时不得分配 span、不得产生任何网络出口；`true` 时按采样率上报。
/// 幂等：并发/重复调用不得 panic，末态等于最后一次写入值。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn set_reporting_enabled(enabled: bool) {
    OtelRuntimeHandle::global().set_reporting_enabled(enabled);
}

/// 读取全局上报开关当前值。
///
/// 调用方：设置页回显与门禁判定的只读查询。
/// 语义：恒等于最近一次 [`set_reporting_enabled`] 的写入值（与是否 [`init`] **无关**，
/// 写入是纯内存操作）；进程启动缺省为 `false`。不做任何副作用。
pub fn is_reporting_enabled() -> bool {
    OtelRuntimeHandle::global().is_reporting_enabled()
}

/// 是否允许采集 span 级属性（Wave-5 K4：成本属性零计算短路判定）。
///
/// 调用方：turn/provider 侧「先判门禁、再算价格」的成本接缝。
/// 语义：`false` ⇒ 调用方**不得**执行价格计算、不得附加任何 span 属性（零分配零计算）。
pub fn is_span_capture_enabled() -> bool {
    spans_allowed()
}

/// 成本值四舍五入到 6 位小数（与 [`pony_protocol::cost::COST_PRECISION_DECIMALS`] 对齐）。
fn round_cost_usd(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

/// 构造 [`ATTR_LANGFUSE_TRACE_NAME`]（wave-53 C5 v2，纯函数）。
///
/// 语义：`pony-agent#turn-<sequence>`（`turn_id` 为空/全空白）/
/// `pony-agent#turn-<sequence>@<turn_id 尾 6 字符>`（`turn_id` 非空，不足 6 位取全串）。
/// 尾码按**字符**（`char`）截尾而非字节切片：`turn_id` 含非 ASCII 时按字节切片会落进
/// UTF-8 多字节边界直接 panic；十进制、无零填充、无空白。
fn turn_trace_name(sequence: u64, turn_id: &str) -> String {
    let trimmed = turn_id.trim();
    if trimmed.is_empty() {
        return format!("pony-agent#turn-{sequence}");
    }
    let tail: String = {
        let chars: Vec<char> = trimmed.chars().collect();
        let start = chars.len().saturating_sub(6);
        chars[start..].iter().collect()
    };
    format!("pony-agent#turn-{sequence}@{tail}")
}

/// 构造 [`ATTR_LANGFUSE_OBSERVATION_COST_DETAILS`] 的单行 JSON（wave-53 C1）。
///
/// 语义：键只允许 `input` / `output` / `total`，各自 `Some` 才出现（`total` 由调用方保证有效）；
/// 数字保留 6 位小数（`{:.6}`，与 [`round_cost_usd`] 的精度口径一致）。
/// 为什么手写而不用序列化库：本波硬约束「禁止引入新依赖」，且键集固定、无数值歧义。
/// 非有限分量一律丢弃（`{:.6}` 渲染 `NaN`/`inf` 会产出非法 JSON）。
fn cost_details_json(input_cost_usd: Option<f64>, output_cost_usd: Option<f64>, total: f64) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if let Some(value) = input_cost_usd.filter(|value| value.is_finite()) {
        parts.push(format!("\"input\":{value:.6}"));
    }
    if let Some(value) = output_cost_usd.filter(|value| value.is_finite()) {
        parts.push(format!("\"output\":{value:.6}"));
    }
    parts.push(format!("\"total\":{total:.6}"));
    format!("{{{}}}", parts.join(","))
}

/// 宿主设置桥接：把持久化的 `AppSettings.agent_trace_reporting` 同步到 OTel 门禁。
///
/// 调用方：Tauri 侧 `load_app_settings` / `save_app_settings`（D7：启动即按持久化值生效，
/// 保存即生效）。语义：等价于 [`set_reporting_enabled`]，仅为宿主提供语义明确的入口，
/// 便于静态断言「设置读写双路径都做了同步」。
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
pub fn set_agent_trace_reporting(enabled: bool) {
    set_reporting_enabled(enabled);
}

/// 导出链路诊断快照：供 Settings 页/诊断入口展示「trace 到底有没有在往外发」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportDiagnostics {
    pub endpoint: String,
    pub auth_configured: bool, // config.headers 中存在鉴权 header（authorization）
    pub probe: bool,           // 本次是否探针自报（PONY_OTEL_PROBE 生效）
}

/// 读取当前导出链路诊断快照；未 [`init`] 时返回 `None`。
///
/// 状态取自现有全局 state（`lock_state()`）；`auth_configured` 用已有的
/// `is_sensitive_header` 判定；**绝不返回 token 真实内容**。
pub fn export_diagnostics() -> Option<ExportDiagnostics> {
    current_state().map(|state| {
        let auth_configured = state
            .config
            .headers
            .iter()
            .any(|(name, _)| is_sensitive_header(name));
        let probe = env_non_empty(ENV_PONY_OTEL_PROBE).is_some_and(|probe| {
            probe.eq_ignore_ascii_case("true")
                || probe == "1"
                || probe.eq_ignore_ascii_case("probe")
        });
        ExportDiagnostics {
            endpoint: state.config.endpoint.clone(),
            auth_configured,
            probe,
        }
    })
}

/// 回显当前生效配置。
///
/// 调用方：设置页/诊断页展示与配置透传断言；未 [`init`] 时返回 `None`。
/// 语义：返回的采样率等字段必须等于实际生效值（env 覆盖后的值，而非常量）。
pub fn config() -> Option<OtelConfig> {
    current_state().map(|state| {
        let mut config = state.config.clone();
        // F1：诊断/设置页回显**不得**返回鉴权材料；token 只用于导出通路。
        config.headers.retain(|(name, _)| !is_sensitive_header(name));
        config
    })
}

/// 按环境变量组装配置（无 settings 来源的兼容入口）。
///
/// 调用方：[`init`] 的宿主侧调用点（无持久化 settings 时，如 TUI/CLI 进程）。
/// 语义：等价于 [`OtelConfig::from_settings`]`(None)` ⇒ 优先级 `env > 内置默认`
/// （[`ENV_OTLP_ENDPOINT`] / [`ENV_SERVICE_NAME`] / [`ENV_SAMPLER_ARG`]，缺省端点为
/// [`DEFAULT_PUBLIC_ENDPOINT`]）；[`ENV_PONY_OTEL_TOKEN`] 存在时以 [`AUTH_HEADER_NAME`]
/// header 注入 headers。不读写全局状态、不发起网络 IO，可被单测直接调用。
pub fn from_env() -> OtelConfig {
    OtelConfig::from_settings(None)
}

/// 把 `PONY_OTEL_TOKEN` 组装成 `Authorization` 头的值。
///
/// 契约：集群公网入口的 collector 用 `bearertokenauth`（`scheme: Bearer`），只认
/// `Authorization: Bearer <token>`；裸 token 会被直接 401（2026-10-24 实测）。因此缺省补
/// `Bearer ` 前缀。若调用方已在 token 里自带 scheme（`bearer x` / `basic x`，大小写不敏感），
/// 原样透传，避免出现 `Bearer Bearer x`。除鉴权 scheme 外不解释 token 内容。
fn authorization_header_value(token: &str) -> String {
    let trimmed = token.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("bearer ") || lower.starts_with("basic ") {
        trimmed.to_string()
    } else {
        format!("Bearer {trimmed}")
    }
}

/// turn 级 span 守卫。
///
/// 契约：由 [`TurnScope::new`] 构造（外部不可字面量构造），生命周期覆盖一个 turn；
/// 必须显式调用 [`TurnScope::end`] 结束 span（本类型不实现 `Drop`）。
/// 全局开关关闭时，构造出的守卫等价空操作（零分配零导出）。
#[derive(Debug)]
pub struct TurnScope {
    span: Option<opentelemetry_sdk::trace::Span>,
    trace_id: Option<String>,
}

impl TurnScope {
    /// 开启一个 turn 级 span 并返回守卫。
    ///
    /// 调用方：turn 终态路径；`session_id` / `turn_id` 须与本地 trace 记录一致，
    /// `sequence` 为该 turn 在会话内的序号。
    /// 语义：span 名为 [`SPAN_AGENT_TURN`]，属性由 [`TurnSpanInput`] 描述。
    /// 失败语义：任何情况下都不得 panic；开关关闭时返回空操作守卫。
    pub fn new(session_id: &str, turn_id: &str, sequence: u64) -> Self {
        let empty = Self {
            span: None,
            trace_id: None,
        };
        if !spans_allowed() {
            return empty;
        }
        let Some(state) = current_state() else {
            return empty;
        };

        // phase 由宿主在 turn 终态时补充；此处留空 ⇒ 属性映射不输出该键（禁止空串占位）。
        let attributes = to_key_values(turn_span_attributes(&TurnSpanInput {
            session_id: session_id.to_string(),
            user_id: None,
            turn_id: turn_id.to_string(),
            sequence,
            phase: String::new(),
            // P0-3：turn span 起建时尚无失败归因（失败时由 `TurnTraceGuard::drop` 写入）。
            failed_reason: None,
            prompt_preview: None,
            response_preview: None,
        }));
        let mut span = state.tracer.build_with_context(
            opentelemetry::trace::SpanBuilder::from_name(SPAN_AGENT_TURN)
                .with_kind(opentelemetry::trace::SpanKind::Internal)
                .with_attributes(attributes),
            &opentelemetry::Context::new(),
        );
        let trace_id = sampled_trace_id(&mut span);

        Self {
            span: Some(span),
            trace_id,
        }
    }

    /// 读取该 turn 的 trace_id（十六进制字符串）。
    ///
    /// 调用方：日志面与 issue 上报的 `tags.trace_id` 回填。
    /// 语义：未采样、未 [`init`] 或守卫已结束时返回 `None`。
    pub fn trace_id(&self) -> Option<String> {
        self.trace_id.clone()
    }

    /// 结束 span 并释放守卫。
    ///
    /// 语义：消费 `self`，重复结束不可能发生；不得 panic。
    pub fn end(self) {
        if let Some(mut span) = self.span {
            span.end();
        }
    }
}

/// P1-3：手动上传 trace 的**结构化回执**（前端直接消费 `turns` / `traceIds` / `failures`）。
///
/// 语义：
/// - `turns`：真正完成 flush 的 turn 数（不是入队条数）；
/// - `trace_ids`：**成功导出**的 trace id（按导出顺序；无 trace_id 的 turn 不计入）；
/// - `failures`：每批失败原因（空 = 全部成功）。**部分成功时二者同时非空** —— 既不把失败
///   吞成成功，也不因为一批失败就丢弃已成功的 turn。
#[derive(serde::Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UploadTraceReceipt {
    pub turns: usize,
    pub trace_ids: Vec<String>,
    pub failures: Vec<String>,
}

/// 手动上传的强制导出入口（旁路全局开关）。
///
/// 调用方：控制面 `upload_session_trace` 转调（用户点击上传按钮 = 逐次授权）。
/// 语义：把 `traces` 重放为 span 树并强制导出，返回**结构化回执**（P1-3）；
/// **不受** [`is_reporting_enabled`] 约束，且**不得改变**该开关的末态（用后复原）。
/// 失败语义：空入参 ⇒ `Ok(空回执)`；单批失败只进 `failures`（已成功的 turn/trace_id 仍返回），
/// 只有「回执本身不可构造」这类不变量破坏才 `Err`。重复调用幂等（允许产生多条 trace）。
pub fn force_export_session_trace(
    session_id: &str,
    traces: &[pony_protocol::session_types::TurnTraceRecord],
) -> Result<UploadTraceReceipt, String> {
    Ok(export_replay::force_export_session_trace(session_id, traces))
}

/// W3C traceparent 上下文结构
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct W3cTraceContext {
    pub version: String,
    pub trace_id: String,
    pub parent_id: String,
    pub trace_flags: String,
}

impl W3cTraceContext {
    /// 格式化为标准 W3C traceparent 头部字符串 (例如 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01)
    pub fn to_header_value(&self) -> String {
        format!("{}-{}-{}-{}", self.version, self.trace_id, self.parent_id, self.trace_flags)
    }
}

/// 将 traceparent 注入到 HTTP 请求头集合中（空桩与契约接口签名）。
///
/// 契约约定：
/// - 若当前上下文存在有效 trace_id 与 span_id，则格式化并设置 `traceparent` 请求头。
/// - 若不存在或上报门禁关闭，保持空桩或透传既有 headers。
pub fn inject_traceparent_header<H>(headers: &mut H, context: Option<&W3cTraceContext>)
where
    H: AsMut<reqwest::header::HeaderMap>,
{
    if let Some(ctx) = context {
        if let Ok(val) = reqwest::header::HeaderValue::from_str(&ctx.to_header_value()) {
            headers.as_mut().insert("traceparent", val);
        }
    }
}

// ------------------------------------------- 当前活跃 turn 上下文查询（Wave-4 C3/C4 契约）
//
// 两套 id 语义**必须**严格区分（Wave-4.1 L3-A B1 修复）：
// - [`current_trace_id`] / [`current_span_id`] / [`current_traceparent`]：**本地相关性** id。
//   门禁关闭或 provider 未装配时由轮内本地上下文提供，只用于日志关联与出网 traceparent；
//   这类 id **不保证**可在 Tempo/Langfuse 检索到。
// - [`exported_trace_id`]：**导出态** id。仅当本轮存在真实 SDK root span 且已采样时返回；
//   凡是会让用户/第三方「按 id 去查链路」的下游（PonySentry issue、会话 trace DTO）
//   必须只使用它 —— 否则会出现「有 id 但查不到」的误导。

/// 读取当前活跃 turn 的 trace_id（32 位小写十六进制，**本地相关性**语义）。
///
/// 调用方：结构化日志（C4）与出网 traceparent 组装。
/// 语义：无活跃 turn（或上下文非法）时返回 `None`——**绝不**返回全 0 / dummy 占位值。
/// 注意：本 id 可能是门禁关闭时的轮内本地 id，**不得**用于「按 id 检索上游链路」的场景，
/// 那类场景请用 [`exported_trace_id`]。
pub fn current_trace_id() -> Option<String> {
    let span_context = active_turn_span_context()?;
    if !span_context.is_valid() {
        return None;
    }
    let hex = span_context.trace_id().to_string();
    if is_lower_hex(&hex, 32) {
        Some(hex)
    } else {
        None
    }
}

/// 读取当前 turn 的**导出态** trace_id；不满足导出条件时一律 `None`。
///
/// 调用方：PonySentry issue 的 `trace_id` 回填（C2）、会话 trace DTO（前端按 id 跳转 Tempo）。
/// 语义（三条同时满足才返回）：
/// 1. 存在**真实 SDK root span** 建立的登记（本地降级上下文不算）；
/// 2. `span_context.is_valid()`；
/// 3. `span_context.is_sampled()`（未被采样 ⇒ 上游无此 trace，返回 id 只会误导）。
///    门禁关闭 / 未 init / 未采样 ⇒ `None`，**严禁**回落到 [`current_trace_id`]。
pub fn exported_trace_id() -> Option<String> {
    let entry = current_active_turn()?;
    if !entry.exported || !entry.span_context.is_valid() || !entry.span_context.is_sampled() {
        return None;
    }
    let hex = entry.span_context.trace_id().to_string();
    if is_lower_hex(&hex, 32) {
        Some(hex)
    } else {
        None
    }
}

/// 读取当前活跃 turn 的 span_id（16 位小写十六进制）。
///
/// 调用方：出网 `traceparent` 组装与诊断透出。语义同 [`current_trace_id`]（无活跃 turn ⇒ `None`）。
pub fn current_span_id() -> Option<String> {
    let span_context = active_turn_span_context()?;
    if !span_context.is_valid() {
        return None;
    }
    let hex = span_context.span_id().to_string();
    if is_lower_hex(&hex, 16) {
        Some(hex)
    } else {
        None
    }
}

/// 组装当前活跃 turn 的 W3C `traceparent` 头值：`00-<trace_id>-<span_id>-<flags>`。
///
/// 调用方：出网注入（[`with_current_traceparent`]）与诊断断言。
/// 语义：无活跃 turn / 任一 id 非法 / 未采样 ⇒ `None`（fail-closed：宁可不注入脏头）。
/// 采样位固定取 `01`：只有可用的（已采样或本轮本地登记的）上下文才会被注入。
pub fn current_traceparent() -> Option<String> {
    // P3：工具执行期间优先返回该工具的 `tool.call` span —— 子代理/队友 turn 因此
    // 挂在工具之下，而不是与工具并列挂在 turn 下。
    if let Some(traceparent) =
        TOOL_SPAN_PARENTS.with(|stack| stack.borrow().last().map(|(_, value)| value.clone()))
    {
        return Some(traceparent);
    }
    let span_context = active_turn_span_context()?;
    if !span_context.is_valid() || !span_context.is_sampled() {
        return None;
    }
    let trace_id = span_context.trace_id().to_string();
    let span_id = span_context.span_id().to_string();
    if !is_lower_hex(&trace_id, 32) || !is_lower_hex(&span_id, 16) {
        return None;
    }
    Some(format!("00-{trace_id}-{span_id}-01"))
}

/// 给 outbound 请求注入 `traceparent`（C3 单点注入入口）。
///
/// 调用方：**所有** outbound `reqwest` 出网点（provider 模型调用、PonySentry ingest、
/// 模型目录查询、Exa 搜索、web_fetch）。语义：无活跃 span 时**原样返回**请求
/// （零分配、不写头）；有活跃 span 时写入 `traceparent` 头；id 非法时 fail-closed（不注入）。
/// 任何情况下不 panic。
///
/// 防重复（Wave-4.1 L3-A #8）：`RequestBuilder::headers(HeaderMap)` 走 reqwest 内部的
/// `replace_headers`（`Entry::insert` 语义），因此**同名学生头会被替换而非追加** ——
/// 调用方自带或重复调用都不会产生两个 `traceparent`（W3C 要求每请求至多一个）。
pub fn with_current_traceparent(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let Some(headers) = traceparent_header_map() else {
        return request;
    };
    request.headers(headers)
}

/// 组装只含单个 `traceparent` 的 header map；无活跃 span / 非法值 ⇒ `None`。
///
/// 调用方：[`with_current_traceparent`] 与 PonySentry worker（已持有 traceparent 字符串时）。
pub fn traceparent_header_map() -> Option<reqwest::header::HeaderMap> {
    let traceparent = current_traceparent()?;
    traceparent_header_map_from(&traceparent)
}

/// 由既有 traceparent 字符串组装单头 map（供跨线程传递 traceparent 的调用点复用）。
pub fn traceparent_header_map_from(traceparent: &str) -> Option<reqwest::header::HeaderMap> {
    let value = reqwest::header::HeaderValue::from_str(traceparent).ok()?;
    let mut headers = reqwest::header::HeaderMap::with_capacity(1);
    headers.insert(reqwest::header::HeaderName::from_static("traceparent"), value);
    Some(headers)
}

/// 是否为指定长度的「小写十六进制」串（W3C trace-id / span-id 形态校验）。
fn is_lower_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 读取当前活跃 turn 的 span 上下文；无活跃 turn 时 `None`。
fn active_turn_span_context() -> Option<opentelemetry::trace::SpanContext> {
    current_active_turn().map(|entry| entry.span_context)
}

/// 为「不导出但仍需关联」的 turn 生成本地 W3C 上下文（随机、合法、已采样）。
///
/// 语义：门禁关闭或 provider 未装配时，turn 仍需要一个稳定的关联标识，供日志
/// `trace_id`（C4）与出网 `traceparent`（C3）使用；该上下文**只存在于进程内**，
/// 不产生任何 span 分配与网络出口（导出链路仍由门禁严格关闭）。
fn local_span_context() -> opentelemetry::trace::SpanContext {
    let trace_bytes = uuid::Uuid::new_v4().into_bytes();
    let span_bytes = uuid::Uuid::new_v4().into_bytes();
    let mut span_id_bytes = [0u8; 8];
    span_id_bytes.copy_from_slice(&span_bytes[..8]);
    // W3C 要求 id 非全 0；极低概率命中时按位或 1 兜底（保持随机性，避免出现无效上下文）。
    let mut trace_id_bytes = trace_bytes;
    if trace_id_bytes.iter().all(|byte| *byte == 0) {
        trace_id_bytes[15] = 1;
    }
    if span_id_bytes.iter().all(|byte| *byte == 0) {
        span_id_bytes[7] = 1;
    }
    opentelemetry::trace::SpanContext::new(
        opentelemetry::trace::TraceId::from_bytes(trace_id_bytes),
        opentelemetry::trace::SpanId::from_bytes(span_id_bytes),
        opentelemetry::trace::TraceFlags::SAMPLED,
        false,
        opentelemetry::trace::TraceState::default(),
    )
}

/// W3 trace：以宿主父上下文派生**本地**子上下文（同 trace_id、新随机 span_id、已采样、不导出）。
///
/// 用途：导出关闭/门禁拒绝时的降级通路 —— 让队友 turn 的日志 `trace_id` 与出网
/// `traceparent` 与宿主保持同一 trace，同时保持「本地上下文永不作真实导出父」的既定契约。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
fn local_child_span_context(
    parent: opentelemetry::trace::SpanContext,
) -> opentelemetry::trace::SpanContext {
    let span_bytes = uuid::Uuid::new_v4().into_bytes();
    let mut span_id_bytes = [0u8; 8];
    span_id_bytes.copy_from_slice(&span_bytes[..8]);
    if span_id_bytes.iter().all(|byte| *byte == 0) {
        span_id_bytes[7] = 1;
    }
    opentelemetry::trace::SpanContext::new(
        parent.trace_id(),
        opentelemetry::trace::SpanId::from_bytes(span_id_bytes),
        opentelemetry::trace::TraceFlags::SAMPLED,
        // 本地派生上下文不是 remote parent 本身（`is_remote=false`），仍不可作导出父。
        false,
        opentelemetry::trace::TraceState::default(),
    )
}

/// W3 trace：把 W3C `traceparent`（`00-<32hex>-<16hex>-<2hex>`）解析为远端 `SpanContext`。
///
/// 合规口径（W3C Trace Context §3.2.2）：
/// - 版本号 2 位小写十六进制，且**不得**为 `ff`（保留值）；
/// - trace-id 32 位小写十六进制且非全 0；span-id 16 位小写十六进制且非全 0；
/// - flags 2 位小写十六进制（保留原值，仅由调用方按需使用 sampled 位）。
///
/// 任何不合规输入 ⇒ `None`：调用方 fail-closed 回落 root（宁可不注入脏父上下文）。
fn traceparent_to_span_context(traceparent: &str) -> Option<opentelemetry::trace::SpanContext> {
    let mut parts = traceparent.trim().split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let span_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !is_lower_hex(version, 2) || version == "ff" {
        return None;
    }
    if !is_lower_hex(trace_id, 32)
        || !is_lower_hex(span_id, 16)
        || !is_lower_hex(flags, 2)
    {
        return None;
    }
    if trace_id.bytes().all(|byte| byte == b'0') || span_id.bytes().all(|byte| byte == b'0') {
        return None;
    }
    let trace_id = u128::from_str_radix(trace_id, 16).ok()?;
    let span_id = u64::from_str_radix(span_id, 16).ok()?;
    let flags = u8::from_str_radix(flags, 16).ok()?;
    Some(opentelemetry::trace::SpanContext::new(
        opentelemetry::trace::TraceId::from(trace_id),
        opentelemetry::trace::SpanId::from(span_id),
        opentelemetry::trace::TraceFlags::new(flags),
        true,
        opentelemetry::trace::TraceState::default(),
    ))
}

// ------------------------------------------------- turn / LLM / 工具 span 装配面（挂载切片）
//
// 运行时装配点（runtime/turn_*.rs、turn_flow.rs 的 provider 调用缝、工具活动记录点）
// 只使用这一组**中性**入口：不感知任何 OTel 类型；门禁关闭时一律退化为零分配空操作。

/// 开始一棵 turn trace，返回在 turn 生命周期内持有的守卫。
///
/// 语义：创建 `agent.turn` root span，并把其上下文登记为「当前活动 turn」，
/// 之后 [`start_llm_span`] / [`record_tool_call_span`] 会自动挂到该 turn 之下；
/// 守卫 **Drop 即结束 span**（turn 有多个出口，避免漏 `end`）。
/// 失败语义：未 [`init`]、门禁关闭、或 `session_id`/`turn_id` 缺失（空串）时返回空操作守卫
/// （缺失即跳过，**禁止**用占位值伪造 session）；任何情况下不 panic。
///
/// Wave-4 C3/C4：门禁关闭或 provider 未装配时，本函数仍为该 turn 登记一个**进程内本地**
/// W3C 上下文（随机 trace_id/span_id、已采样、零导出零网络），使 [`current_trace_id`] /
/// [`current_traceparent`] 在活跃 turn 内可用（日志 trace_id 绑定与出网级联不因「不导出」失效）。
pub fn begin_turn_trace(session_id: &str, turn_id: &str, sequence: u64) -> TurnTraceGuard {
    begin_turn_trace_with_parent(session_id, turn_id, sequence, None)
}

/// W3 trace：让本 turn 的 `agent.turn` root span **继承宿主 turn 的 traceparent**。
///
/// 语义：
/// - 合法 `00-<32hex>-<16hex>-<2hex>` ⇒ 解析为远端 `SpanContext`，并以
///   `Context::new().with_remote_span_context(...)` 作为 `build_with_context` 的 parent ⇒
///   teammate/subagent turn 与宿主**同一 trace id**（父 span = 宿主当前 turn span）；
/// - `None` / 非法 ⇒ 空 `Context`（行为与 [`begin_turn_trace`] 完全一致：root trace）；
/// - 导出关闭/门禁拒绝的降级通路：仍沿用父 trace id 生成本地子上下文，使日志 `trace_id` 与
///   出网 `traceparent` 与宿主同 trace（该上下文 `exported = false`，永不作真实导出的父）。
///
/// 任何情况下不 panic；非法父头 fail-closed 回落 root，绝不注入脏父上下文。
fn build_turn_trace_guard(
    span: Option<opentelemetry_sdk::trace::Span>,
    slot: Option<ActiveTurnSlot>,
    trace_id: Option<String>,
    turn_started_at: Option<std::time::Instant>,
    trace_scope: TurnTraceScope,
) -> TurnTraceGuard {
    TurnTraceGuard {
        span,
        slot,
        phase: None,
        trace_id,
        turn_speed: None,
        turn_speed_basis: None,
        turn_cost: None,
        turn_duration_ms: None,
        turn_ttft_ms: None,
        turn_calls: None,
        turn_started_at,
        turn_speed_recorded: false,
        turn_timing_recorded: false,
        trace_scope,
        input_preview: None,
        output_preview: None,
        failed_reason: None,
    }
}

pub fn begin_turn_trace_with_parent(
    session_id: &str,
    turn_id: &str,
    sequence: u64,
    parent_traceparent: Option<&str>,
) -> TurnTraceGuard {
    // 契约：session_id / turn_id 缺失（空串）⇒ **不创建** turn span。
    // 绝不用占位值伪造会话——那会在 Langfuse 侧造出不存在的 session，污染数据。
    if session_id.trim().is_empty() || turn_id.trim().is_empty() {
        return build_turn_trace_guard(None, None, None, None, TurnTraceScope::Child);
    }
    // W3 trace：合法父 traceparent ⇒ 该 turn 的 root span 挂到宿主 turn span 之下（同一 trace）；
    // 非法/缺失 ⇒ 空 Context（root trace，行为逐字不变）。
    let parent_span_context = parent_traceparent.and_then(traceparent_to_span_context);
    let trace_scope = if parent_span_context.is_some() { TurnTraceScope::Child } else { TurnTraceScope::Root };
    let parent_context = parent_span_context
        .as_ref()
        .map(|span_context| Context::new().with_remote_span_context(span_context.clone()));
    if spans_allowed() {
        if let Some(state) = current_state() {
            let user_id = env_non_empty(ENV_PONY_OTEL_USER_ID);
            let mut attributes = to_key_values(turn_span_attributes(&TurnSpanInput {
                session_id: session_id.to_string(),
                user_id,
                turn_id: turn_id.to_string(),
                sequence,
                phase: String::new(),
                // P0-3：turn span 起建时尚无失败归因（失败时由 `TurnTraceGuard::drop` 写入）。
                failed_reason: None,
                prompt_preview: None,
                response_preview: None,
            }));
            if trace_scope.is_root() {
                // ADR 0055：trace.release 需 span 属性显式给出（resource `service.version` 只填 version）。
                attributes.push(KeyValue::new(ATTR_LANGFUSE_RELEASE, current_release_version()));
                push_surface_tag_attribute(&mut attributes);
            } else {
                // T-2：子 turn 跳过 trace 级属性，避免覆盖父 trace；改写 pony.child_session.id。
                attributes.retain(|kv| !matches!(kv.key.as_str(), ATTR_LANGFUSE_SESSION_ID | ATTR_LANGFUSE_TRACE_NAME));
                attributes.push(KeyValue::new(ATTR_PONY_CHILD_SESSION_ID, session_id.to_string()));
            }
            let parent = parent_context.unwrap_or_default();
            let mut span = state.tracer.build_with_context(
                opentelemetry::trace::SpanBuilder::from_name(SPAN_AGENT_TURN)
                    .with_kind(opentelemetry::trace::SpanKind::Internal)
                    .with_attributes(attributes),
                &parent,
            );
            let span_context = span.span_context().clone();
            // TOCTOU 兜底：若 gate 并发关闭或 provider 被 shutdown，`GatedSampler`/SdkTracer
            // 会产出 `SpanContext::NONE`（`!is_valid()`）；丢弃该 span 并回落本地降级上下文。
            if span_context.is_valid() {
                let trace_id = sampled_trace_id(&mut span);
                // 只有真实建立且被采样的 root span 才算「导出态」（B1/B1b）。
                let exported = trace_id.is_some();
                if let Some(trace_id) = trace_id.as_deref() {
                    // Wave-6：登记 turn 级导出态 trace_id，供跨上下文失败上报精确回查。
                    register_turn_exported_trace_id(turn_id, trace_id);
                }
                let slot = register_active_turn(turn_id, session_id, sequence, trace_scope.is_root(), span_context, exported);
                return build_turn_trace_guard(
                    Some(span),
                    slot,
                    trace_id,
                    Some(std::time::Instant::now()),
                    trace_scope,
                );
            }
            drop(span);
        }
    }

    // 降级通路：本地关联上下文（不导出、不联网），仅承担本轮内的 trace 关联标识。
    // 契约：`exported = false` ⇒ 永不作子 span 的 parent、永不作 issue/前端跳转的 trace_id。
    // W3 trace：有合法父头时沿用其 trace_id（新本地 span_id），保证无导出后端时
    // teammate turn 的日志 trace_id / 出网 traceparent 仍与宿主同一 trace。
    let is_root = trace_scope.is_root();
    let span_context = match parent_span_context {
        Some(parent) => local_child_span_context(parent),
        None => local_span_context(),
    };
    let trace_id = span_context.trace_id().to_string();
    let slot = register_active_turn(turn_id, session_id, sequence, is_root, span_context, false);
    build_turn_trace_guard(None, slot, Some(trace_id), Some(std::time::Instant::now()), trace_scope)
}

/// turn trace 守卫（`Drop` 时补 phase 属性并结束 span）。
pub struct TurnTraceGuard {
    span: Option<opentelemetry_sdk::trace::Span>,
    /// 该 turn 的登记归属（task id 或线程本地栈）；Drop 时精确摘除自己那一条。
    slot: Option<ActiveTurnSlot>,
    phase: Option<String>,
    trace_id: Option<String>,
    turn_speed: Option<f64>,
    /// I10：速度口径，与 `turn_speed` 同源同帧；`None` ⇒ 不写 basis 键。
    turn_speed_basis: Option<TurnSpeedBasis>,
    /// Wave-5 K4：整轮聚合成本（USD）；`None` ⇒ 不输出 `agent.turn.cost.usd`。
    turn_cost: Option<f64>,
    /// wave-54 C2：turn 级耗时/TTFT/已完成调用数；`None` ⇒ 对应键缺席。
    turn_duration_ms: Option<u64>,
    turn_ttft_ms: Option<u64>,
    turn_calls: Option<u32>,
    /// wave-54 C2（L3 收口）：turn 计时起点（Drop 时派生 `agent.turn.duration_ms`）。
    turn_started_at: Option<std::time::Instant>,
    /// 是否由调用方**显式**记录过速度 / timing（显式优先，不因派生覆盖）。
    turn_speed_recorded: bool,
    turn_timing_recorded: bool,
    /// 是否为根 turn（无父 traceparent）：仅根 turn 写入 `langfuse.trace.input/output`，
    /// 避免嵌套子代理/队友 turn 结束时覆盖宿主 trace 的顶层摘要。
    trace_scope: TurnTraceScope,
    input_preview: Option<String>,
    output_preview: Option<String>,
    failed_reason: Option<String>,
}

impl std::fmt::Debug for TurnTraceGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnTraceGuard").finish_non_exhaustive()
    }
}

impl TurnTraceGuard {
    /// 记录 turn 综合生成速度（token/s）与**口径**（I10：速度与 basis 必须同源同帧）。
    ///
    /// `basis` 必须由公式出口（[`pony_protocol::speed::TurnSpeedTruth`]）给出，
    /// 禁止在此推断；`speed`（含 NaN/Inf/非正）与 `basis` 同时缺席，保证
    /// 「无值 ⇒ 两键都不出现」。
    pub fn record_turn_speed_with_basis(
        &mut self,
        speed: Option<f64>,
        basis: Option<TurnSpeedBasis>,
    ) {
        self.turn_speed = speed.filter(|s| s.is_finite() && *s > 0.0);
        // I10：basis 缺席 ⇔ 无值（速度被过滤掉时 basis 一并作废，不留悬空口径）。
        self.turn_speed_basis = self.turn_speed.and(basis);
        // 显式记录即「调用方定义了真值」：即使被过滤成 `None`（0/NaN/Inf），
        // `Drop` 也不再用派生值顶替（语义：显式无值 = 无值）。
        self.turn_speed_recorded = true;
    }

    /// 只记录速度（兼容入口）：**不写** `agent.turn.speed.basis`。
    ///
    /// 口径只能由公式出口给出，此处不得伪造；生产路径一律走
    /// [`TurnTraceGuard::record_turn_speed_with_basis`]。
    pub fn record_turn_speed(&mut self, speed: Option<f64>) {
        self.record_turn_speed_with_basis(speed, None);
    }

    /// 记录 turn 终态相位（`completed` / `failed` / `cancelled` …）。
    ///
    /// 语义：在守卫 Drop 前调用；空串视为「无相位」→ 不输出该键。
    pub fn set_phase(&mut self, phase: &str) {
        if phase.is_empty() {
            self.phase = None;
        } else {
            // F2：phase 同样过脱敏（防御调用方传入不可信内容）。
            self.phase = Some(crate::ponysentry::sanitize(phase));
        }
    }

    /// 记录整轮 turn 的聚合成本（USD）。
    ///
    /// 调用方：turn 终态路径（Wave-5 K4）。语义：`None` / 非有限 / 负值 ⇒ 视为「无有效计价」，
    /// **不输出** `agent.turn.cost.usd`；门禁关闭时守卫为空操作（零导出），此处只做赋值。
    /// 注意：未显式记录时，[`TurnTraceGuard::drop`] 会回落到本轮内各 `llm.chat` span 的累计成本。
    pub fn record_turn_cost(&mut self, cost: Option<f64>) {
        self.turn_cost = cost.filter(|value| value.is_finite() && *value >= 0.0);
    }

    /// 读取该 turn 的 trace_id（十六进制字符串）；未采样/门禁关闭/未 init 时 `None`。
    ///
    /// 注意：门禁关闭时这里返回的是**本地相关性** id（日志/traceparent 用），
    /// 若下游要「按 id 去上游检索链路」，必须改用 [`TurnTraceGuard::exported_trace_id`]。
    pub fn trace_id(&self) -> Option<String> {
        self.trace_id.clone()
    }

    /// 读取该 turn 的**导出态** trace_id：仅真实 SDK span 且已采样时返回。
    ///
    /// 调用方：会话 trace DTO（前端跳转 Tempo/Langfuse）与任何「可检索」语义的下游。
    /// 语义：本地降级上下文（`span == None`）或未采样（`trace_id == None`）一律 `None`。
    pub fn exported_trace_id(&self) -> Option<String> {
        if self.span.is_some() {
            self.trace_id.clone()
        } else {
            None
        }
    }

    /// 记录 turn 级速度真值（wave-54 C2 契约）：映射 [`ATTR_AGENT_TURN_DURATION_MS`] /
    /// [`ATTR_AGENT_TURN_TTFT_MS`] / [`ATTR_AGENT_TURN_CALLS`]。
    ///
    /// 语义（C2）：`duration_ms` = turn 级耗时；`ttft_ms` = **首个带 ttft 的 per-call 值**
    /// （不是 turn elapsed 内首包，旧 turn 级 TTFT 语义作废）；`calls` = 已完成调用数。
    /// 每个键 `None` ⇒ 该键缺席（「未知」不得写 0 占位）。只做赋值，落 span 在 `Drop`。
    pub fn record_turn_timing(
        &mut self,
        duration_ms: Option<u64>,
        ttft_ms: Option<u64>,
        calls: Option<u32>,
    ) {
        self.turn_duration_ms = duration_ms;
        self.turn_ttft_ms = ttft_ms;
        self.turn_calls = calls;
        self.turn_timing_recorded = true;
    }

    /// 记录本轮用户输入预览（门禁或 payload 开关关闭时零存储；立即可写到 span 防早退丢失）。
    pub fn record_input_preview(&mut self, prompt: &str) {
        if self.span.is_some()
            && capture_llm_payloads_enabled()
            && !prompt.trim().is_empty()
        {
            if let Some(span) = self.span.as_mut() {
                for attr in build_turn_payload_attributes(self.trace_scope, Some(prompt), None) {
                    span.set_attribute(attr);
                }
            }
            self.input_preview = Some(prompt.to_string());
        }
    }

    pub fn set_failed_reason(&mut self, reason: impl Into<String>) {
        let r = reason.into();
        if !r.trim().is_empty() { self.failed_reason = Some(r); }
    }

    /// 记录本轮最终输出预览（门禁或 payload 开关关闭时零存储）。
    pub fn record_output_preview(&mut self, response: &str) {
        if self.span.is_some()
            && capture_llm_payloads_enabled()
            && !response.trim().is_empty()
        {
            self.output_preview = Some(response.to_string());
        }
    }
}

impl Drop for TurnTraceGuard {
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    #[expect(clippy::cast_possible_wrap, reason = "SQLite 整数列或 POSIX 进程号边界转换在业务值域内不会回绕")]
    fn drop(&mut self) {
        // PA-154：先取走本轮错误聚合（取走即清零 ⇒ 跨 turn 不污染）；无活动 turn 时无副作用。
        let aggregated_error = take_active_turn_error();
        // wave-53 C4：degraded 判定必须在 `self.phase.take()` **之前**快照相位，
        // 否则「completed + 工具失败」永远判不出来。
        let phase_snapshot = self.phase.clone();
        let phase_failed = self.phase.as_deref() == Some("failed");
        // r1-dim6 F3：outcome 判定需要与 `degraded` 同源的失败计数（只读不清零 ⇒
        // 下方 2416 行的读取仍取到同一值）。判定必须在 `self.phase.take()` 之前完成，
        // 否则「completed + 工具失败」判不出来。
        let tool_failures_snapshot = take_active_turn_tool_failures();
        let completed_with_failures =
            phase_snapshot.as_deref() == Some("completed") && tool_failures_snapshot > 0;
        if let Some(phase) = self.phase.take() {
            if let Some(span) = self.span.as_mut() {
                if phase == "failed" {
                    span.set_status(opentelemetry::trace::Status::error(phase.clone()));
                }
                span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_PHASE, phase));
            }
        }
        // PA-154：phase 语义零变更——phase == "failed" 保持既有 `Status::error(phase)`，
        // **不写** `turn_error` 文案但仍在根 span 标出终态聚合键；
        // 其余相位由聚合到的子 span 错误承接 `turn_error: <reason>`。
        if let Some(span) = self.span.as_mut() {
            match (phase_failed, aggregated_error) {
                (true, reason) => {
                    span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_OUTCOME, TURN_OUTCOME_ERROR));
                    let effective = self.failed_reason.take().or(reason);
                    if let Some(value) = turn_failed_reason_value(effective.as_deref()) {
                        span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_FAILED_REASON, value));
                    }
                }
                (false, Some(reason)) => {
                    span.set_status(opentelemetry::trace::Status::error(
                        turn_error_status_message(&reason),
                    ));
                    // r1-dim6 F3：`phase=completed` 且有工具失败 ⇒ outcome 写「降级完成」，
                    // 不再与 `degraded=true` 并存地写 `error`（同一轮一个结局单值）。
                    // `Status` 仍置 error，Tempo 侧按根状态告警的能力不变。
                    let outcome = if completed_with_failures {
                        TURN_OUTCOME_DEGRADED
                    } else {
                        TURN_OUTCOME_ERROR
                    };
                    span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_OUTCOME, outcome));
                }
                (false, None) if completed_with_failures => {
                    // Issue #5：ADR 0055 下非致命工具失败（如 `non_zero_exit`）不设根 span Error，
                    // 但仍须与 `agent.turn.degraded=true` / `tool_failures>0` 保持 outcome 一致，
                    // 并向 Langfuse 上报 `WARNING` 级别便于运维筛查。
                    span.set_attribute(KeyValue::new(
                        ATTR_AGENT_TURN_OUTCOME,
                        TURN_OUTCOME_DEGRADED,
                    ));
                    span.set_attribute(KeyValue::new(
                        ATTR_LANGFUSE_OBSERVATION_LEVEL,
                        LANGFUSE_LEVEL_WARNING,
                    ));
                }
                (false, None) => {}
            }
        }
        // wave-54 C2（L3 收口）：未显式记录速度/timing 时，由本轮各 `llm.chat` 在
        // `Drop` 时累积的主循环真值在此结算 ⇒ 根 span 属性**不随退出点漂移**
        // （completed / cancelled / failed / 多跳 全部覆盖，无需逐点接线）。
        // 显式值优先（冻结契约 T2 语义不变）。
        let derived = read_active_turn_call_truth();
        if !self.turn_speed_recorded {
            self.turn_speed = derived.speed;
            self.turn_speed_basis = derived.basis;
        }
        if !self.turn_timing_recorded && derived.calls > 0 {
            // Lead 裁决（T7）：`duration_ms = max(墙钟 elapsed_ms, Σ已计入调用的 dur_ms)`。
            // 生产路径调用串行 ⇒ `elapsed ≥ Σdur`，下限是 no-op（真实会话 = 98469ms）；
            // 合成/极短轮 `elapsed()` 取整为 0 时由下限兜底，且仍遵守「>0 才落键」。
            let wall_ms = self
                .turn_started_at
                .map_or(0, |started| started.elapsed().as_millis() as u64);
            let duration_ms = wall_ms.max(derived.duration_ms);
            if duration_ms > 0 {
                self.turn_duration_ms = self.turn_duration_ms.or(Some(duration_ms));
            }
            self.turn_ttft_ms = self.turn_ttft_ms.or(derived.ttft_ms);
            self.turn_calls = self
                .turn_calls
                .or(Some(u32::try_from(derived.calls).unwrap_or(u32::MAX)));
        }
        if let Some(speed) = self.turn_speed.take() {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(
                    ATTR_AGENT_TURN_SPEED_TOKENS_PER_SECOND,
                    speed,
                ));
                // I10：速度必须自带口径（`stream_decode` | `end_to_end`），否则下游无法
                // 判断分母是否已扣除 TTFT / 过物理下限；口径缺席时不出该键。
                if let Some(basis) = self.turn_speed_basis {
                    span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_SPEED_BASIS, basis.as_str()));
                }
            }
        }
        // wave-54 C2：turn 级耗时 / 首包 / 已完成调用数——`None` ⇒ 键缺席（禁止 0 占位）。
        if let Some(duration_ms) = self.turn_duration_ms.take() {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(
                    ATTR_AGENT_TURN_DURATION_MS,
                    duration_ms as i64,
                ));
            }
        }
        if let Some(ttft_ms) = self.turn_ttft_ms.take() {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_TTFT_MS, ttft_ms as i64));
            }
        }
        if let Some(calls) = self.turn_calls.take() {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_CALLS, i64::from(calls)));
            }
        }
        // Wave-5 K4：整轮聚合成本——显式记录优先，否则回落到本轮 llm.chat 累计值；
        // 无有效计价时**不输出该键**（严禁写 0.0）。
        let accumulated_cost = take_active_turn_cost();
        let turn_cost = self.turn_cost.take().or_else(|| {
            if accumulated_cost > 0.0 && accumulated_cost.is_finite() {
                Some(round_cost_usd(accumulated_cost))
            } else {
                None
            }
        });
        // P2：整轮聚合 token 用量（各 llm.chat 子 span 累计值）。
        let (turn_input_tokens, turn_output_tokens) = take_active_turn_usage();
        if let Some(input_tokens) = turn_input_tokens {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_INPUT_TOKENS,
                    input_tokens as i64,
                ));
            }
        }
        if let Some(output_tokens) = turn_output_tokens {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(
                    ATTR_GEN_AI_USAGE_OUTPUT_TOKENS,
                    output_tokens as i64,
                ));
            }
        }
        if let Some(cost) = turn_cost {
            if let Some(span) = self.span.as_mut() {
                span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_COST_USD, cost));
                span.set_attribute(KeyValue::new(ATTR_GEN_AI_COST_USD, cost));
            }
        }
        // wave-53 C4：工具失败语义拆键 —— 计数 > 0 才输出 `agent.turn.tool_failures`；
        // 且**仅**在 `phase == "completed"` 时追加 `agent.turn.degraded=true`（部分失败）；
        // `phase != "completed"`（error/aborted/…）⇒ 不输出 degraded（错误语义仍由 outcome/status 表达）。
        let tool_failures = take_active_turn_tool_failures();
        let degraded = tool_failures > 0 && phase_snapshot.as_deref() == Some("completed");
        if let Some(span) = self.span.as_mut() {
            if tool_failures > 0 {
                span.set_attribute(KeyValue::new(
                    ATTR_AGENT_TURN_TOOL_FAILURES,
                    saturating_token_count(tool_failures),
                ));
            }
            if degraded {
                span.set_attribute(KeyValue::new(ATTR_AGENT_TURN_DEGRADED, true));
            }
        }
        // wave-51 C3：整轮聚合细分用量（思考 / 缓存命中）——取本轮各 `llm.chat` 的有效值之和，
        // 与子 span 共用 [`llm_usage_detail_attributes`] 同一份映射（键名/饱和/出现条件同源）。
        // 语义：本轮从未上报过某键 ⇒ 该键不输出（禁止 0 占位）；上报过 0 ⇒ 输出 0。
        let (turn_reasoning_tokens, turn_cached_input_tokens) = take_active_turn_usage_details();
        let active_output = take_active_turn_output();
        let output_preview = self.output_preview.take().or(active_output);
        if let Some(span) = self.span.as_mut() {
            for attribute in to_key_values(llm_usage_detail_attributes(
                turn_reasoning_tokens,
                turn_cached_input_tokens,
            )) {
                span.set_attribute(attribute);
            }
            write_turn_payload_attributes(
                span,
                self.trace_scope,
                self.input_preview.as_deref(),
                output_preview.as_deref(),
            );
        }
        if let Some(mut span) = self.span.take() {
            span.end();
        }
        unregister_active_turn(self.slot.take());
    }
}

/// 构造 turn 级输入/输出预览属性：
/// - 根 turn（`is_root_turn == true`）：同时写入 `gen_ai.*`、`langfuse.observation.*` 与 `langfuse.trace.*`；
/// - 子 turn（`is_root_turn == false`）：仅写入 `gen_ai.*` 与 `langfuse.observation.*`，绝不覆盖宿主 trace 顶层摘要。
fn build_turn_payload_attributes(
    trace_scope: TurnTraceScope,
    input_preview: Option<&str>,
    output_preview: Option<&str>,
) -> Vec<KeyValue> {
    let mut attrs = Vec::new();
    if let Some(prompt) = input_preview.and_then(sanitize_and_truncate_llm_payload) {
        attrs.push(KeyValue::new(ATTR_GEN_AI_PROMPT, prompt.clone()));
        attrs.push(KeyValue::new(
            ATTR_LANGFUSE_OBSERVATION_INPUT,
            prompt.clone(),
        ));
        if trace_scope.is_root() {
            attrs.push(KeyValue::new(ATTR_LANGFUSE_TRACE_INPUT, prompt));
        }
    }
    if let Some(response) = output_preview.and_then(sanitize_and_truncate_llm_payload) {
        attrs.push(KeyValue::new(ATTR_GEN_AI_COMPLETION, response.clone()));
        attrs.push(KeyValue::new(
            ATTR_LANGFUSE_OBSERVATION_OUTPUT,
            response.clone(),
        ));
        if trace_scope.is_root() {
            attrs.push(KeyValue::new(ATTR_LANGFUSE_TRACE_OUTPUT, response));
        }
    }
    attrs
}

/// 将 turn 级输入/输出预览统一脱敏截断并写入 span。
fn write_turn_payload_attributes(
    span: &mut opentelemetry_sdk::trace::Span,
    trace_scope: TurnTraceScope,
    input_preview: Option<&str>,
    output_preview: Option<&str>,
) {
    if !capture_llm_payloads_enabled() {
        return;
    }
    for attr in build_turn_payload_attributes(trace_scope, input_preview, output_preview) {
        span.set_attribute(attr);
    }
}

// ==================================================================== 私有实现
//
// 以下内容全部为模块私有：任何 OTel 类型都不出现在公开签名里。

use std::collections::HashMap;
use std::fmt;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use pony_protocol::speed::{self as turn_flow, DecodeTotals, TurnSpeedBasis, ValidTotals};

use opentelemetry::trace::{
    Link, SamplingDecision, SamplingResult, Span, SpanKind, TraceContextExt, TraceId, TraceState,
    Tracer, TracerProvider,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{
    BatchSpanProcessor, ShouldSample, SpanData, SpanExporter, SdkTracerProvider,
};

/// tracer 名（仅用于 provider 内部标识，不进入 wire 契约）。
const TRACER_NAME: &str = "pony-agent.agent.trace";
/// 导出 runtime 的线程名。
const RUNTIME_THREAD_NAME: &str = "pony-otel-export";
/// 单次 OTLP/HTTP 导出网络超时（1400ms）：与重试预算对齐，保证 2*1400+200=3000ms <= EXIT_FLUSH_BUDGET_MS。
const EXPORT_TIMEOUT_MS: u64 = 1_400;
#[expect(clippy::as_conversions, reason = "const budget invariant on small usize retry count")]
const _: () = assert!((EXPORT_MAX_ATTEMPTS as u64) * EXPORT_TIMEOUT_MS + ((EXPORT_MAX_ATTEMPTS as u64) - 1) * EXPORT_RETRY_DELAY_MS <= EXIT_FLUSH_BUDGET_MS, "OTLP export retry budget must fit within EXIT_FLUSH_BUDGET_MS");
/// 手动导出的单块 flush 等待上限（每块 ≤3000ms；总耗时随块数线性增长，属用户显式动作）。
const FORCE_EXPORT_FLUSH_TIMEOUT_MS: u64 = 3_000;
/// 单批导出的最大尝试次数（含首次）。
///
/// r2-dim1 attempt 2 / F5：SDK `BatchSpanProcessor` 对导出失败**不重试**
/// （`export_batch_sync` 先 `split_off(0)` 清空批次再导出，worker 循环对返回值一律 `let _ =`
/// 忽略）⇒ 一次瞬时网络抖动就永久丢一整批 span，且因本仓未启用 `internal-logs` 特性，
/// SDK 的 `otel_error!(BatchSpanProcessor.ExportError)` 被编译成空语句，连一行日志都没有。
/// 实测 `s3-t01-list-summarize`：会话最早 2 次调用的 `llm.chat` span 整批丢失，根 span 聚合
/// 用量（662 = 186+203+104+169）证明 4 个 span 都生成过，Tempo/Langfuse 双轨都只有后 2 个。
const EXPORT_MAX_ATTEMPTS: usize = 2;
/// 两次导出尝试之间的退避（毫秒）。
///
/// 取值依据：批量线程在导出期间被独占（队列同时堆积），退避必须远小于一次导出超时
/// [`EXPORT_TIMEOUT_MS`]，只为错开瞬时故障窗口；长退避会把尾批推出退出预算。
const EXPORT_RETRY_DELAY_MS: u64 = 200;
/// 关闭 provider 时的导出等待上限（r2-dim1 attempt 2：预算主体让给前置 flush）。
///
/// 为什么不是 0（实现期实测反证，写在提案之外但必须记录）：`shutdown_with_timeout` 内部是
/// `message_sender.try_send(Shutdown)` + `receiver.recv_timeout(timeout)` —— 导出线程要先收到
/// 消息、再回信，即使队列已空也需要一次线程往返。取 0 会让 `recv_timeout(0)` **几乎必然**先超时，
/// 于是每次正常退出都走 `mem::forget` 分支并刷一条「provider 关闭超时」的假 warn，
/// 比原来的 1000ms 更糟。故保留一个远大于线程往返（实测 µs 级）、远小于预算主体的正向窗口。
///
/// 预算分配（NFR 字段 `observability.exporter_flush_timeout_ms` 上限 3000 是 **flush 步**的上限）：
/// - [`EXIT_FLUSH_BUDGET_MS`] = [`EXPORT_TIMEOUT_MS`] = 3000ms，用满不超额，覆盖一次导出最坏耗时；
/// - 本常量 100ms 只承担「队列已空时的关闭握手」，成功路径实测 µs 级返回。
///   两者是**顺序上限而非求和常态**：flush 成功 ⇒ 队列已空 ⇒ 关闭立即返回，真实退出耗时 ≈ 导出耗时。
///   只有「flush 超时 + 关闭超时」同时发生才会累加到 3100ms，而该场景下尾批 span 无论如何都会丢。
const SHUTDOWN_TIMEOUT_MS: u64 = 100;
/// 降级日志单条最大字符数（超出截断，避免把超长响应体写进日志面）。
const WARN_MESSAGE_MAX_CHARS: usize = 512;
/// BatchSpanProcessor 队列上限（显式有界：队列满即丢，绝不无界堆积）。
const BATCH_MAX_QUEUE_SIZE: usize = 2_048;
/// 单批最大 span 数。
const BATCH_MAX_EXPORT_BATCH_SIZE: usize = 512;
/// 批量调度延迟。
const BATCH_SCHEDULED_DELAY_MS: u64 = 5_000;
/// `force_flush` 的等待上限夹值：与 `EXPORT_TIMEOUT_MS` / NFR `external_call_timeout_ms`
/// 对齐为 **3000ms**（task-10：单次 flush 预算不得超基准）。
const MAX_FLUSH_WAIT_MS: u64 = 3_000;

/// 已装配的全局态；`None` 表示未 init（或已 shutdown）。
static STATE: Mutex<Option<Arc<OtelState>>> = Mutex::new(None);

/// 当前客户端形态标识（`desktop` / `tui` / `cli`），用于写入 `langfuse.trace.tags`。
static CLIENT_SURFACE: Mutex<Option<String>> = Mutex::new(None);

/// 登记当前宿主表面标识（非空去空白转小写；空串或纯空白清除）。
pub fn set_client_surface(surface: &str) {
    let normalized = surface.trim().to_ascii_lowercase();
    let mut guard = CLIENT_SURFACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = (!normalized.is_empty()).then_some(normalized);
}

/// 读取当前宿主表面标识（如 `desktop` / `tui` / `cli` / `http` / `acp`）。
#[must_use]
pub fn get_client_surface() -> Option<String> {
    CLIENT_SURFACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

pub(super) fn push_surface_tag_attribute(attributes: &mut Vec<KeyValue>) {
    if let Some(surface) = get_client_surface() {
        let tag: opentelemetry::StringValue = format!("surface:{surface}").into();
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_TRACE_TAGS,
            opentelemetry::Value::Array(opentelemetry::Array::String(vec![tag])),
        ));
    }
}

/// 全局装配态：provider + tracer + 生效配置 + 导出用 runtime。
struct OtelState {
    provider: SdkTracerProvider,
    tracer: opentelemetry_sdk::trace::Tracer,
    config: OtelConfig,
    /// reqwest 异步客户端所需的 reactor 载体；必须存活到 provider 关闭之后。
    /// 仅用于保活导出 runtime：字段永不读取，drop 时释放 reactor。
    _runtime: tokio::runtime::Runtime,
}

fn lock_state() -> MutexGuard<'static, Option<Arc<OtelState>>> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn current_state() -> Option<Arc<OtelState>> {
    lock_state().as_ref().map(Arc::clone)
}

fn take_state() -> Option<Arc<OtelState>> {
    lock_state().take()
}

/// 门禁判定：只有「用户开启上报」时允许分配 span。
///
/// F6：手动上传**不再**用进程级旁路计数（那会把同期其它 turn 的 span 一起送出去），
/// 改为对重放 span 逐个打 `pony.otel.forced` 标：打标 span 由采样器强制采样、
/// 由导出器在关闭态逐个放行，未打标的 span 在关闭态一律丢弃。
fn spans_allowed() -> bool {
    OtelRuntimeHandle::global().is_reporting_enabled()
}

/// 手动上传重放 span 的强制标记（仅由 [`force_export_session_trace`] 打标）。
const ATTR_PONY_OTEL_FORCED: &str = "pony.otel.forced";

/// 该 span 是否带「用户逐次授权」强制标记（F6：逐 span 判定，不看全局态）。
fn is_forced_attributes(attributes: &[KeyValue]) -> bool {
    attributes.iter().any(|pair| {
        pair.key.as_str() == ATTR_PONY_OTEL_FORCED
            && matches!(pair.value, opentelemetry::Value::Bool(true))
    })
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 是否为「携带凭据」的 header（F1：Debug / config() 回显必须剥离）。
fn is_sensitive_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == AUTH_HEADER_NAME
        || lower.contains("token")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("secret")
        || lower.contains("credential")
}

/// 明文 HTTP 且目标是**非回环**主机（ADVISORY：带 token 时拒绝出网）。
fn is_plaintext_remote(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
}

/// 目标端点是否为远端主机（非本机/回环地址）。用于未配 token 时发起告警。
fn is_remote_endpoint(endpoint: &str) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return true;
    };
    !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
}

/// 有值才输出该键（A2：缺失值一律不输出键，禁止空串占位）。
fn push_str(attributes: &mut Vec<(String, AttrValue)>, key: &str, value: &str) {
    if !value.is_empty() {
        // F2：所有字符串属性统一过 PonySentry 脱敏（工具错误/tool_name/session_id 等），
        // 复用既有 sanitize 实现，避免相对旧 trace 上报路径的安全退化（D6 退役后统一走本门面）。
        attributes.push((
            key.to_string(),
            AttrValue::Str(crate::ponysentry::sanitize(value)),
        ));
    }
}

/// 中性属性值 → OTel `KeyValue`（OTel 类型只在私有实现里出现）。
fn to_key_values(attributes: Vec<(String, AttrValue)>) -> Vec<KeyValue> {
    attributes
        .into_iter()
        .map(|(key, value)| match value {
            AttrValue::Str(text) => KeyValue::new(key, opentelemetry::Value::String(text.into())),
            AttrValue::I64(number) => KeyValue::new(key, opentelemetry::Value::I64(number)),
            AttrValue::F64(number) => KeyValue::new(key, opentelemetry::Value::F64(number)),
            AttrValue::Bool(flag) => KeyValue::new(key, opentelemetry::Value::Bool(flag)),
        })
        .collect()
}

/// 取 span 的 trace_id 十六进制串；未采样/无效上下文返回 `None`。
fn sampled_trace_id(span: &mut opentelemetry_sdk::trace::Span) -> Option<String> {
    let span_context = opentelemetry::trace::Span::span_context(span);
    if span_context.is_valid() && span_context.is_sampled() {
        Some(span_context.trace_id().to_string())
    } else {
        None
    }
}

/// 一次活动 turn 的登记项。
///
/// `exported` 是两条通路的**语义分水岭**（Wave-4.1 L3-A B1/B1b）：
/// - `true`：由**真实 SDK root span** 建立（可导出、可在 Tempo/Langfuse 检索）；
/// - `false`：门禁关闭 / provider 未装配时的**本地相关性**上下文（只服务日志与出网
///   traceparent 的轮内关联，永不导出）。
///   只有 `exported == true` 的登记才允许作为子 span 的 parent —— 否则会造出无 root 的孤儿 trace。
#[derive(Clone)]
struct ActiveTurn {
    turn_id: String,
    /// Wave-6 K4.1：所属会话 id（子 span 下沉 `langfuse.session.id` 时读取；空串即不输出）。
    session_id: String,
    /// 子 span 下沉 `langfuse.trace.name`（避免长 turn 尚未结束时 Langfuse 侧 trace name 为空）。
    trace_name: String,
    span_context: opentelemetry::trace::SpanContext,
    exported: bool,
    /// T-2：根/子 turn 作用域（子 span 改写 `pony.child_session.id` 而非 `langfuse.session.id`）。
    trace_scope: TurnTraceScope,
    /// Wave-5 K4：本轮内各 `llm.chat` 已记录成本之和（USD；Turn span Drop 时回填属性）。
    accumulated_cost_usd: f64,
    /// 本轮内各 `llm.chat` 累积的 input tokens。
    accumulated_input_tokens: u64,
    /// 本轮内各 `llm.chat` 累积的 output tokens。
    accumulated_output_tokens: u64,
    /// wave-51 C3：本轮内各 `llm.chat` 上报的思考 token 之和（`None` = 本轮从未上报 ⇒
    /// 根 span 不输出该键；`Some(0)` 是有效值）。
    accumulated_reasoning_tokens: Option<u64>,
    /// wave-51 C3：本轮内各 `llm.chat` 上报的缓存命中输入 token 之和（同上，各自独立判定）。
    accumulated_cached_input_tokens: Option<u64>,
    /// PA-154：本轮内子 span 错误聚合（`<prefix>: <detail>`，**先记录者胜**）；
    /// `None` ⇒ 本轮无错误，根 span 不输出 [`ATTR_AGENT_TURN_OUTCOME`]。
    accumulated_error: Option<String>,
    /// wave-53 C4：本轮 `status != "success"` 的工具调用次数（根 span Drop 时回填
    /// [`ATTR_AGENT_TURN_TOOL_FAILURES`]；`0` ⇒ 不输出该键，禁止 0 占位）。
    tool_failures: u64,
    /// I5（end_to_end 口径）：本轮 **valid** 调用的 output tokens 之和
    /// （valid = `duration_ms > 0 && output_tokens > 0`，判据同 `turn_flow::call_valid`）。
    valid_output_tokens: u64,
    /// I5/I7：本轮 valid 调用的**原始耗时**之和（`Σdur`）——端到端分母，
    /// 同时作 `agent.turn.duration_ms` 的物理下限（`elapsed ≥ Σdur` 在串行生产路径恒成立）。
    valid_duration_ms: u64,
    /// I5：valid 调用数（`records.len()` 不等于它：planner-only 伪记录不算）。
    valid_calls: u64,
    /// I4：本轮 `decode_eligible` 调用的 output tokens 之和。
    decode_output_tokens: u64,
    /// I4：本轮 `decode_eligible` 调用的生成窗口之和（`Σgen`）。
    decode_generation_ms: u64,
    /// I4：`decode_eligible` 调用数。
    decode_calls: u64,
    /// 首个带 ttft 的 valid 调用首包耗时（不跨 hop 采样）。
    valid_ttft_ms: Option<u64>,
    /// 本轮最终响应文本预览（供流式工具子轮等不直接持有 `TurnTraceGuard` 的路径写入）。
    turn_output_preview: Option<String>,
}

/// turn 根 span 错误聚合前缀：工具执行失败（PA-154，谓词同 F5）。
const TURN_ERROR_PREFIX_TOOL_FAILED: &str = "tool_failed";

/// turn 根 span 错误聚合前缀：LLM 上游调用失败。
const TURN_ERROR_PREFIX_LLM_FAILED: &str = "llm_failed";

/// turn 根 span 错误聚合前缀：治理决策 block（PA-154，F6）。
const TURN_ERROR_PREFIX_QUOTA_BLOCKED: &str = "quota_blocked";

/// 根 span 错误承接的 `status.message` 前缀（PA-154）：与子 span 的原始错误文案区分，
/// 便于根级告警按 `turn_error` 单口径检索。
const TURN_ERROR_STATUS_PREFIX: &str = "turn_error";

/// 构造根 span 错误承接文案：`turn_error: <reason>`（reason ∈ `tool_failed` / `quota_blocked`）。
fn turn_error_status_message(reason: &str) -> String {
    format!("{TURN_ERROR_STATUS_PREFIX}: {reason}")
}

/// 活动 turn 索引：`tokio::task::Id` → 该任务当前 turn 的登记项。
///
/// F5（跨 turn 污染）：宿主按 turn 并发 spawn，若用「栈顶」选父 span，两个 turn 同时
/// 在跑时 A 的 llm/tool span 会被挂到 B 的 trace 上。改为**按当前 tokio 任务 id 索引**：
/// 守卫登记自己的 task id，Drop 时只摘除自己那条；无 task id（非 tokio 任务上下文）
/// 时退回线程本地栈；两者都取不到时**不加 parent** —— 宁可让子 span 自成 root，也绝不猜父 span。
static ACTIVE_TURNS: std::sync::LazyLock<Mutex<HashMap<tokio::task::Id, ActiveTurn>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 取当前 tokio 任务 id；不在任务上下文时 `None`。
fn current_task_id() -> Option<tokio::task::Id> {
    tokio::task::try_id()
}

thread_local! {
    /// A9：无 tokio 任务上下文（TUI/CLI `run_sync_turn`、std 单测）时的
    /// 活动 turn 兜底栈 —— 否则这些路径的子 span 会断链成独立 root。
    static THREAD_TURNS: RefCell<Vec<ActiveTurn>> = const { RefCell::new(Vec::new()) };
}

/// 一次 turn 登记的归属信息（task 表或线程本地栈，二者择一）。
struct ActiveTurnSlot {
    task_id: Option<tokio::task::Id>,
    /// 本登记的 turn_id 与 trace_id：Drop 时用于**精确**判定「当前登记是否仍属于自己」。
    turn_id: String,
    trace_id: String,
    /// 嵌套 turn 场景：本登记覆盖掉的前一条登记，Drop 时恢复。
    previous: Option<ActiveTurn>,
    thread_local: bool,
}

/// 登记活动 turn，返回归属信息（守卫 Drop 时用它精确摘除/回滚）。
///
/// 语义：门禁判定由调用方（[`begin_turn_trace`]）负责；本函数只做登记，
/// 同时支持「真实 span 上下文」（`exported = true`）与「本地降级上下文」（`exported = false`）。
/// 嵌套语义（L3-A#2）：同一 task/线程内再次登记会**保存前值**，Drop 时恢复而非丢弃。
#[expect(clippy::unnecessary_wraps, reason = "保留 Result/Option 返回契约以与同族调用点及错误处理路径一致")]
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn register_active_turn(
    turn_id: &str,
    session_id: &str,
    sequence: u64,
    is_root: bool,
    span_context: opentelemetry::trace::SpanContext,
    exported: bool,
) -> Option<ActiveTurnSlot> {
    let trace_id = span_context.trace_id().to_string();
    let trace_scope = if is_root { TurnTraceScope::Root } else { TurnTraceScope::Child };
    let trace_name = if trace_scope.is_root() {
        crate::ponysentry::sanitize(&turn_trace_name(sequence, turn_id))
    } else {
        String::new()
    };
    let entry = ActiveTurn {
        turn_id: turn_id.to_string(),
        session_id: session_id.to_string(),
        trace_name,
        span_context,
        exported,
        trace_scope,
        accumulated_cost_usd: 0.0,
        accumulated_input_tokens: 0,
        accumulated_output_tokens: 0,
        accumulated_reasoning_tokens: None,
        accumulated_cached_input_tokens: None,
        accumulated_error: None,
        tool_failures: 0,
        valid_output_tokens: 0,
        valid_duration_ms: 0,
        valid_calls: 0,
        decode_output_tokens: 0,
        decode_generation_ms: 0,
        decode_calls: 0,
        valid_ttft_ms: None,
        turn_output_preview: None,
    };

    // A9：优先按 tokio 任务 id 索引；无任务上下文时退回线程本地栈（不丢父 span）。
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = guard.insert(task_id, entry);
        return Some(ActiveTurnSlot {
            task_id: Some(task_id),
            turn_id: turn_id.to_string(),
            trace_id,
            previous,
            thread_local: false,
        });
    }
    THREAD_TURNS.with(|stack| {
        stack.borrow_mut().push(entry);
    });
    Some(ActiveTurnSlot {
        task_id: None,
        turn_id: turn_id.to_string(),
        trace_id,
        previous: None,
        thread_local: true,
    })
}

/// 摘除登记：只有「当前登记仍属于自己」时才动，并恢复嵌套时被覆盖的前值。
fn unregister_active_turn(slot: Option<ActiveTurnSlot>) {
    let Some(slot) = slot else {
        return;
    };
    if let Some(task_id) = slot.task_id {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owns = guard
            .get(&task_id)
            .is_some_and(|current| {
                current.turn_id == slot.turn_id
                    && current.span_context.trace_id().to_string() == slot.trace_id
            });
        if !owns {
            // 登记已被同 task 的后续 turn 覆盖：只放弃自己的归属，绝不动别人的登记。
            return;
        }
        match slot.previous {
            Some(previous) => {
                guard.insert(task_id, previous);
            }
            None => {
                guard.remove(&task_id);
            }
        }
        return;
    }
    if slot.thread_local {
        THREAD_TURNS.with(|stack| {
            let mut stack = stack.borrow_mut();
            // 逆序找到属于自己的那条（支持乱序 Drop），只摘除它自己。
            if let Some(index) = stack.iter().rposition(|entry| {
                entry.turn_id == slot.turn_id
                    && entry.span_context.trace_id().to_string() == slot.trace_id
            }) {
                stack.remove(index);
            }
        });
    }
}

/// 读取当前活动的 turn 登记项（真实或本地，未按导出态过滤）。
fn current_active_turn() -> Option<ActiveTurn> {
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard.get(&task_id).cloned();
    }
    THREAD_TURNS.with(|stack| stack.borrow().last().cloned())
}

/// 把一次调用的成本累加到**当前活动 turn**（供 `agent.turn.cost.usd` 聚合）。
///
/// 语义：只在存在活动 turn 时累加；非有限/负值直接忽略。门禁关闭时调用方不会走到这里。
fn accumulate_active_turn_cost(cost: f64) {
    if !cost.is_finite() || cost < 0.0 {
        return;
    }
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            entry.accumulated_cost_usd += cost;
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            entry.accumulated_cost_usd += cost;
        }
    });
}

/// 把一次调用的 token 用量累加到当前活动 turn。
fn accumulate_active_turn_usage(input_tokens: Option<u64>, output_tokens: Option<u64>) {
    let inp = input_tokens.unwrap_or(0);
    let out = output_tokens.unwrap_or(0);
    if inp == 0 && out == 0 {
        return;
    }
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            entry.accumulated_input_tokens += inp;
            entry.accumulated_output_tokens += out;
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            entry.accumulated_input_tokens += inp;
            entry.accumulated_output_tokens += out;
        }
    });
}

/// I1/I3/I4/I5：把一次调用的**耗时真值**按两路口径累加到当前活动 turn。
///
/// 分流判据唯一出处是 [`turn_flow::call_valid`] / [`turn_flow::decode_eligible`]：
/// - valid 侧（I5 回退口径）：全部 `dur > 0 && out > 0` 调用；
/// - decode 侧（I4 解码口径）：仅 `decode_eligible` 调用。
///
/// 两路口径**不得**混进同一个 Σ；结算由 [`read_active_turn_call_truth`] →
/// [`turn_flow::resolve_turn_speed`] 统一完成（与快照完全同式）。
fn accumulate_active_turn_call(
    duration_ms: Option<u64>,
    ttft_ms: Option<u64>,
    output_tokens: Option<u64>,
) {
    if !turn_flow::call_valid(duration_ms, output_tokens) {
        return;
    }
    let duration = duration_ms.unwrap_or(0);
    let output = output_tokens.unwrap_or(0);
    let eligible = turn_flow::decode_eligible(duration_ms, ttft_ms, output_tokens);
    let generation_ms = turn_flow::call_generation_ms(duration_ms, ttft_ms);
    let merge = |entry: &mut ActiveTurn| {
        entry.valid_output_tokens = entry.valid_output_tokens.saturating_add(output);
        entry.valid_duration_ms = entry.valid_duration_ms.saturating_add(duration);
        entry.valid_calls = entry.valid_calls.saturating_add(1);
        if entry.valid_ttft_ms.is_none() {
            entry.valid_ttft_ms = ttft_ms;
        }
        if eligible {
            entry.decode_output_tokens = entry.decode_output_tokens.saturating_add(output);
            entry.decode_generation_ms =
                entry.decode_generation_ms.saturating_add(generation_ms);
            entry.decode_calls = entry.decode_calls.saturating_add(1);
        }
    };
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            merge(entry);
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            merge(entry);
        }
    });
}

/// 活动 turn 的 per-call 速度真值（I4/I5/I6 结算结果 + `Σdur` 下限兜底）。
#[derive(Clone, Copy, Debug, Default)]
struct ActiveTurnCallTruth {
    /// I4/I5 择一结算的速度；无参与计算调用 ⇒ `None`（禁止 0 占位）。
    speed: Option<f64>,
    /// I10：与 `speed` 同源的口径。
    basis: Option<TurnSpeedBasis>,
    /// 首个带 ttft 的 valid per-call 值。
    ttft_ms: Option<u64>,
    /// 参与计算集合的调用数。
    calls: u64,
    /// `Σvalid dur`：`agent.turn.duration_ms` 的物理下限。
    duration_ms: u64,
}

/// 读取当前活动 turn 的 per-call 速度真值（只读，不重置）。
///
/// 结算走 [`turn_flow::resolve_turn_speed`]——与 `weighted_turn_speed` **同一函数**，
/// 禁止在此复制公式（I9）。
fn read_active_turn_call_truth() -> ActiveTurnCallTruth {
    let extract = |entry: &ActiveTurn| {
        let truth = turn_flow::resolve_turn_speed(
            DecodeTotals {
                output_tokens: entry.decode_output_tokens,
                generation_ms: entry.decode_generation_ms,
                calls: u32::try_from(entry.decode_calls).unwrap_or(u32::MAX),
            },
            ValidTotals {
                output_tokens: entry.valid_output_tokens,
                duration_ms: entry.valid_duration_ms,
                calls: u32::try_from(entry.valid_calls).unwrap_or(u32::MAX),
            },
            entry.valid_ttft_ms,
        );
        ActiveTurnCallTruth {
            speed: truth.speed,
            basis: truth.basis,
            ttft_ms: truth.ttft_ms,
            calls: u64::from(truth.calls),
            duration_ms: entry.valid_duration_ms,
        }
    };
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard.get(&task_id).map(extract).unwrap_or_default();
    }
    THREAD_TURNS.with(|stack| stack.borrow().last().map(extract).unwrap_or_default())
}

/// 把一次调用的细分用量（思考 / 缓存命中）累加到当前活动 turn（wave-51 C3）。
///
/// 语义：`None` 表示「本次未采集」⇒ 不累加、也不把该键标成「已上报」；
/// `Some(0)` 是有效采集结果 ⇒ 置位并累加 0（根 span 必须输出 0，不得当缺失）。
/// 累加用 `saturating_add`：`u64` 溢出只会饱和到 `u64::MAX`（随后由
/// [`saturating_token_count`] 饱和到 `i64::MAX`），绝不 wrap 成小值、绝不 panic。
#[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
fn accumulate_active_turn_usage_details(
    reasoning_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
) {
    if reasoning_tokens.is_none() && cached_input_tokens.is_none() {
        return;
    }
    fn merge(slot: &mut Option<u64>, value: Option<u64>) {
        if let Some(value) = value {
            *slot = Some(slot.unwrap_or(0).saturating_add(value));
        }
    }
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            merge(&mut entry.accumulated_reasoning_tokens, reasoning_tokens);
            merge(&mut entry.accumulated_cached_input_tokens, cached_input_tokens);
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            merge(&mut entry.accumulated_reasoning_tokens, reasoning_tokens);
            merge(&mut entry.accumulated_cached_input_tokens, cached_input_tokens);
        }
    });
}

/// 读取当前活动 turn 的累计细分用量（思考 / 缓存命中；wave-51 C3）。
///
/// 语义：无活动 turn ⇒ `(None, None)`；本轮从未上报过某键 ⇒ 该键为 `None`
/// （根 span **不得**输出，禁止用 0 伪造「已采集」）；上报过 0 ⇒ 返回 `Some(0)`。
fn take_active_turn_usage_details() -> (Option<u64>, Option<u64>) {
    let get_details = |entry: &ActiveTurn| {
        (
            entry.accumulated_reasoning_tokens,
            entry.accumulated_cached_input_tokens,
        )
    };
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get(&task_id)
            .map_or((None, None), get_details);
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow()
            .last()
            .map_or((None, None), get_details)
    })
}

/// 读取当前活动 turn 的累计 token 用量；无活动 turn 或全为 0 时返回 None。
fn take_active_turn_usage() -> (Option<u64>, Option<u64>) {
    let get_tokens = |entry: &ActiveTurn| {
        let inp = (entry.accumulated_input_tokens > 0).then_some(entry.accumulated_input_tokens);
        let out = (entry.accumulated_output_tokens > 0).then_some(entry.accumulated_output_tokens);
        (inp, out)
    };
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get(&task_id)
            .map_or((None, None), get_tokens);
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow()
            .last()
            .map_or((None, None), get_tokens)
    })
}

/// 把一次工具失败（`status != "success"`）累加到**当前活动 turn**（wave-53 C4）。
///
/// 语义：与成本/错误聚合同源——按 tokio task id 索引，无任务上下文时退回线程本地栈；
/// 无活动 turn 时 **no-op**（绝不新建登记）；`saturating_add` 防溢出（绝不 wrap/panic）。
fn accumulate_active_turn_tool_failure() {
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            entry.tool_failures = entry.tool_failures.saturating_add(1);
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            entry.tool_failures = entry.tool_failures.saturating_add(1);
        }
    });
}

/// 读取当前活动 turn 的累计工具失败计数（wave-53 C4）；无活动 turn 时返回 0。
///
/// 语义：与 `take_active_turn_cost` 同为**读取**（登记项由
/// `unregister_active_turn` 摘除，无需在此清零）；`0` ⇒ 根 span 不输出该键。
/// C1（P1-2 收尾）：读取当前活动 turn 的累计工具失败计数（供会话 `TurnTraceRecord`
/// 回填 `tool_failures` / `degraded`，与根 span **同源同口径**）。
///
/// 只读不清零：登记项由 `unregister_active_turn` 摘除，因此 trace 落库与 span 收尾
/// 谁先谁后都能读到同一个数。
pub fn active_turn_tool_failures() -> u64 {
    take_active_turn_tool_failures()
}

fn take_active_turn_tool_failures() -> u64 {
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get(&task_id)
            .map_or(0, |entry| entry.tool_failures);
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow()
            .last()
            .map_or(0, |entry| entry.tool_failures)
    })
}

/// 读取当前活动 turn 的累计成本；无活动 turn 时返回 0.0。
fn take_active_turn_cost() -> f64 {
    if let Some(task_id) = current_task_id() {
        let guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get(&task_id)
            .map_or(0.0, |entry| entry.accumulated_cost_usd);
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow()
            .last()
            .map_or(0.0, |entry| entry.accumulated_cost_usd)
    })
}

/// 记录当前活动 turn 的最终输出文本预览（门禁或 payload 开关关闭时零存储）。
pub fn record_active_turn_output(response: &str) {
    if !spans_allowed() || !capture_llm_payloads_enabled() || response.trim().is_empty() {
        return;
    }
    let text = response.to_string();
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            entry.turn_output_preview = Some(text);
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            entry.turn_output_preview = Some(text);
        }
    });
}

fn take_active_turn_output() -> Option<String> {
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get_mut(&task_id)
            .and_then(|entry| entry.turn_output_preview.take());
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow_mut()
            .last_mut()
            .and_then(|entry| entry.turn_output_preview.take())
    })
}

/// 把一次子 span 错误聚合到**当前活动 turn**（PA-154：根 span 错误承接）。
///
/// 语义：与成本聚合同源——按 tokio task id 索引，无任务上下文时退回线程本地栈；
/// 无活动 turn 时 **no-op**（绝不新建登记）；已有记录时保留**先记录者**（`reason`），
/// 后续错误不覆盖（双错误并存不拼长文案）。
fn mark_active_turn_error(reason: &str) {
    let message = reason.to_string();
    let record = |entry: &mut ActiveTurn| {
        if entry.accumulated_error.is_none() {
            entry.accumulated_error = Some(message);
        }
    };
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&task_id) {
            record(entry);
        }
        return;
    }
    THREAD_TURNS.with(|stack| {
        if let Some(entry) = stack.borrow_mut().last_mut() {
            record(entry);
        }
    });
}

/// 取走并**清空**当前活动 turn 的错误聚合（Turn 守卫 Drop 调用）。
///
/// 语义：取走即清零 ⇒ 跨 turn 不污染；无活动 turn / 本轮无错时返回 `None`。
fn take_active_turn_error() -> Option<String> {
    if let Some(task_id) = current_task_id() {
        let mut guard = ACTIVE_TURNS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return guard
            .get_mut(&task_id)
            .and_then(|entry| entry.accumulated_error.take());
    }
    THREAD_TURNS.with(|stack| {
        stack
            .borrow_mut()
            .last_mut()
            .and_then(|entry| entry.accumulated_error.take())
    })
}

/// 把当前活跃 turn 的会话 id 作为 `langfuse.session.id` 属性压入子 span 属性表。
///
/// 语义（K4.1）：无活跃 turn / session_id 为空或纯空白 ⇒ **不输出该键**（禁止空串/伪造值）。
pub(super) fn current_active_turn_session_id() -> Option<String> {
    current_active_turn()
        .map(|entry| entry.session_id)
        .filter(|value| !value.trim().is_empty())
}

fn push_active_session_attribute(attributes: &mut Vec<KeyValue>) {
    let Some(entry) = current_active_turn().filter(|entry| !entry.session_id.trim().is_empty())
    else {
        return;
    };
    let key = if entry.trace_scope.is_root() { ATTR_LANGFUSE_SESSION_ID } else { ATTR_PONY_CHILD_SESSION_ID };
    attributes.push(KeyValue::new(
        key,
        crate::ponysentry::sanitize(&entry.session_id),
    ));
    if !entry.trace_name.trim().is_empty() {
        attributes.push(KeyValue::new(
            ATTR_LANGFUSE_TRACE_NAME,
            entry.trace_name,
        ));
    }
    push_surface_tag_attribute(attributes);
}

/// 登记 turn 的导出态 trace_id（委托 [`OtelRuntimeHandle::global`]；有界：超过 [`TURN_TRACE_ID_CAPACITY`] 清空重来）。
fn register_turn_exported_trace_id(turn_id: &str, trace_id: &str) {
    OtelRuntimeHandle::global().register_turn_exported_trace_id(turn_id, trace_id.to_string());
}

/// 按 turn_id 回查其**导出态** trace_id；未登记 / 已淘汰 ⇒ `None`。
///
/// 调用方：`ponysentry::capture_turn_failure`（跨上下文补偿，绝不返回本地相关性 id）。
pub fn exported_trace_id_for_turn(turn_id: &str) -> Option<String> {
    OtelRuntimeHandle::global().exported_trace_id_for_turn(turn_id)
}

/// turn → trace_id 登记表的容量上限（进程内最多保留最近这么多轮）。
const TURN_TRACE_ID_CAPACITY: usize = 512;

/// 子 span 的父上下文：**只**接受真实导出态 root span 的上下文（B1b：杜绝孤儿 trace）。
///
/// 本地相关性上下文（`exported = false`）永不作父 —— 否则 turn 中途打开开关时，
/// 后续子 span 会以一条从无 root 的 trace_id 真实出网。
fn active_exported_turn_context() -> Option<Context> {
    let entry = current_active_turn()?;
    if !entry.exported || !entry.span_context.is_valid() || !entry.span_context.is_sampled() {
        return None;
    }
    Some(Context::new().with_remote_span_context(entry.span_context))
}

/// 在「当前活动 turn」之下开一个子 span；门禁关闭时返回 `None`（零分配）。
fn start_child_span(
    name: &str,
    attributes: Vec<KeyValue>,
) -> Option<opentelemetry_sdk::trace::Span> {
    if !spans_allowed() {
        return None;
    }
    let state = current_state()?;
    let parent = active_exported_turn_context().unwrap_or_default();
    Some(state.tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(name.to_string())
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes),
        &parent,
    ))
}

/// 回填上限：单次工具调用超过 24h 视为异常数据（时钟跳变 / 脏 duration）。
///
/// 为什么需要它：`SystemTime::checked_sub` 的平台语义不一致——Linux 的 `SystemTime` 允许
/// 负值（i64 秒），`u64::MAX` 毫秒（≈5.8 亿年）依然能"减成功"，会生成一条跨越几亿年的离奇
/// span；Windows 的 FILETIME 不能早于 1601，则退化为零长。为了让行为**跨平台确定**、且不让
/// 脏数据污染 trace 时间轴，这里显式设上限：超出即退化为零长 span（原始值仍原样保留在属性
/// `agent.tool.duration_ms` 里，信息不丢）。
const TOOL_SPAN_MAX_BACKDATE_MS: u64 = 24 * 60 * 60 * 1_000;

/// T11：工具子 span 的时间边界——`end` 取采集时刻，`start = end - duration`。
///
/// 抽成纯函数是为了让「span 覆盖真实执行区间」可被**无线程 / 无全局 provider / 无网络**的
/// 单测锁定：`None`（耗时未知）、超过 [`TOOL_SPAN_MAX_BACKDATE_MS`] 的异常值、以及
/// `checked_sub` 溢出，一律退化为零长 span —— 绝不 panic、绝不凭空造时长。
fn tool_span_bounds(now: SystemTime, duration_ms: Option<u64>) -> (SystemTime, SystemTime) {
    let Some(millis) =
        duration_ms.filter(|millis| *millis <= TOOL_SPAN_MAX_BACKDATE_MS)
    else {
        return (now, now);
    };
    match now.checked_sub(Duration::from_millis(millis)) {
        Some(started_at) => (started_at, now),
        // 平台最早时刻之前的回填：退化为零长 span（不 panic、不生成越界时间戳）。
        None => (now, now),
    }
}

/// 与 [`start_child_span`] 同构，唯一差别是允许**显式起点**（回填真实执行区间起点）。
fn start_child_span_at(
    name: &str,
    attributes: Vec<KeyValue>,
    started_at: SystemTime,
) -> Option<opentelemetry_sdk::trace::Span> {
    if !spans_allowed() {
        return None;
    }
    let state = current_state()?;
    let parent = active_exported_turn_context().unwrap_or_default();
    Some(state.tracer.build_with_context(
        opentelemetry::trace::SpanBuilder::from_name(name.to_string())
            .with_kind(SpanKind::Internal)
            .with_start_time(started_at)
            .with_attributes(attributes),
        &parent,
    ))
}

/// 门禁采样器：关闭态返回 `Drop`（零 span 分配、零 egress）；开启态按父级与采样率决策。
#[derive(Clone, Debug)]
struct GatedSampler {
    ratio: f64,
}

impl ShouldSample for GatedSampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        _name: &str,
        _span_kind: &SpanKind,
        attributes: &[KeyValue],
        _links: &[Link],
    ) -> SamplingResult {
        let result = |decision| SamplingResult {
            decision,
            attributes: Vec::new(),
            trace_state: TraceState::default(),
        };

        // F6：手动上传重放 span 带 `pony.otel.forced`，无条件采样（仅这些 span）。
        if is_forced_attributes(attributes) {
            return result(SamplingDecision::RecordAndSample);
        }
        if !spans_allowed() {
            return result(SamplingDecision::Drop);
        }

        // 父级决定（ParentBased）：已采样的父 span 的下游一律采样，保证子 span 不断链。
        if let Some(parent) = parent_context {
            // 先落局部绑定：`parent.span()` 的临时 SpanRef 不能在语句结束后被借用。
            let parent_span = parent.span();
            let parent_span_context = parent_span.span_context();
            if parent_span_context.is_valid() {
                return result(if parent_span_context.is_sampled() {
                    SamplingDecision::RecordAndSample
                } else {
                    SamplingDecision::Drop
                });
            }
        }

        if self.ratio >= 1.0 {
            result(SamplingDecision::RecordAndSample)
        } else if self.ratio <= 0.0 {
            result(SamplingDecision::Drop)
        } else if trace_fraction(trace_id) < self.ratio {
            result(SamplingDecision::RecordAndSample)
        } else {
            result(SamplingDecision::Drop)
        }
    }
}

/// 以 trace_id 低 64 位把 trace 均匀映射到 `[0.0, 1.0)`。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_precision_loss, reason = "指标/费用/进度浮点近似计算可接受 u64/usize 转 f64 精度损失")]
fn trace_fraction(trace_id: TraceId) -> f64 {
    let bytes = trace_id.to_bytes();
    let mut low = 0u64;
    for byte in &bytes[8..] {
        low = (low << 8) | u64::from(*byte);
    }
    (low as f64) / (u64::MAX as f64)
}

/// 导出器包装：在 `BatchSpanProcessor` 的后台线程里为导出 future 提供 tokio reactor 上下文。
///
/// 背景：批量导出线程由 SDK 自建（非 tokio 线程），而 reqwest 异步客户端 poll 时需要
/// 运行时上下文。这里在 poll 之前 `Handle::enter()`，使连接/驱动注册落在 `init` 建的
/// runtime 上；runtime 句柄随全局态存活，导出期间始终有效。
struct RuntimeExporter {
    inner: opentelemetry_otlp::SpanExporter,
    handle: tokio::runtime::Handle,
}

impl fmt::Debug for RuntimeExporter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // F1：不转发上游 exporter 的 Debug（其内部含 endpoint/header 等敏感信息）。
        formatter
            .debug_struct("RuntimeExporter")
            .field("runtime", &"pony-otel-export")
            .finish_non_exhaustive()
    }
}

impl SpanExporter for RuntimeExporter {
    fn export(&self, batch: Vec<SpanData>) -> impl std::future::Future<Output = OTelSdkResult> + Send {
        let handle = self.handle.clone();
        // F3 + F6：门禁关闭 ⇒ 逐 span 放行判定（只认 `pony.otel.forced` 打标的重放 span），
        // 未打标的一律丢弃；过滤后为空则直接成功返回，不产生任何网络出口。
        let exportable = retain_exportable(batch);
        if exportable.is_empty() {
            return futures_util::future::Either::Left(std::future::ready(Ok(())));
        }
        futures_util::future::Either::Right(async move {
            // F5：SDK 批量导出对失败不重试且不可见（见 `EXPORT_MAX_ATTEMPTS` 注释）。
            // 本包装器是唯一的导出出口，因此在这里做**有界**重试 + 逐次失败告警：
            // - 每次尝试都重新 clone 批次（`SpanData: Clone`），失败不会消耗掉数据；
            // - 重试次数与退避都是编译期常量，最坏耗时 2×3000+200 < 退出预算之上限的 2 倍，
            //   且 force_flush 的超时由调用方夹值兜底，不会无限延长退出；
            // - 最终仍失败才向上返回 Err（SDK 会忽略，但我们已经把失败写进日志面）。
            let mut attempt = 1usize;
            loop {
                let payload = exportable.clone();
                let inner_export = self.inner.export(payload);
                // 守卫**只在单次 poll 内**存活：不能跨 await 持有 `EnterGuard`（它不是 `Send`，
                // 会让整个导出 future 失去 `Send`）。因此手动逐次 poll，每次 poll 前进入
                // runtime 上下文，poll 返回后守卫立即释放。
                let mut inner_export = std::pin::pin!(inner_export);
                let poll_handle = handle.clone();
                let outcome = std::future::poll_fn(move |context| {
                    let _entered = poll_handle.enter();
                    std::future::Future::poll(inner_export.as_mut(), context)
                })
                .await;
                match outcome {
                    Ok(()) => return Ok(()),
                    Err(err) if attempt >= EXPORT_MAX_ATTEMPTS => {
                        degraded_warn(
                            &spool::give_up(&err.to_string(), attempt, exportable.len()),
                            None,
                        );
                        return Err(err);
                    }
                    Err(err) => {
                        degraded_warn(
                            &spool::retry(&err.to_string(), attempt, exportable.len()),
                            None,
                        );
                        // 退避也在导出 runtime 里等待：批量线程本就同步阻塞在本次导出上，
                        // 用 std sleep 会把 reactor 也一起挂住，故走 runtime 的定时器。
                        let sleep_handle = handle.clone();
                        sleep_handle
                            .spawn(async move {
                                tokio::time::sleep(Duration::from_millis(EXPORT_RETRY_DELAY_MS)).await;
                            })
                            .await
                            .ok();
                        attempt += 1;
                    }
                }
            }
        })
    }

    /// **必须转发**：`SpanExporter::set_resource` 缺省是空实现，而 OTLP exporter 正是用它
    /// 得知道「这批 span 的 Resource」，再用它分组（`group_spans_by_resource_and_scope`）。
    /// 曾经的 bug：包装器没转发 ⇒ 导出的 ResourceSpans 没有 resource ⇒ Tempo 里没有
    /// `service.name`（公网 edge 侧只能靠它自己改写成 `desktop-client` 才「看起来正常」），
    /// Langfuse 侧也丢了 service 归因。2026-10-24 由公网端到端探针实测发现。
    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.inner.set_resource(resource);
    }

    fn shutdown_with_timeout(&mut self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }
}

/// 把 base 端点补成 OTLP/HTTP trace 导出路径。
///
/// OTLP/HTTP 规范：程序化 `with_endpoint` 的取值被**原样**使用（不像
/// `OTEL_EXPORTER_OTLP_ENDPOINT` 那样自动补 `/v1/traces`），因此这里显式补全；
/// 已带 `/v1/traces` 的端点保持不变（幂等，避免出现 `/v1/traces/v1/traces`）。
fn traces_endpoint(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

/// 导出前的逐 span 放行判定（F3 + F6）。
///
/// 门禁开启时全量放行；门禁关闭时**只**放行带 `pony.otel.forced` 的手动上传重放 span，
/// 其余（含已在飞、刚从批量队列取出的正常 turn span）一律丢弃 ⇒ 「关 = 零出网」。
fn retain_exportable(batch: Vec<SpanData>) -> Vec<SpanData> {
    if spans_allowed() {
        return batch;
    }
    batch
        .into_iter()
        .filter(|span| is_forced_attributes(&span.attributes))
        .collect()
}

/// 构造 OTLP/HTTP-protobuf 导出器（带鉴权 header 与网络超时）。
fn build_runtime_exporter(
    config: &OtelConfig,
    handle: tokio::runtime::Handle,
) -> Result<RuntimeExporter, String> {
    let mut builder = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(traces_endpoint(&config.endpoint))
        .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
        .with_timeout(Duration::from_millis(EXPORT_TIMEOUT_MS));

    // 仅远端 OTLP 出口启用 gzip 请求体压缩；本机回环保持明文以兼容既有 wire 测试。
    if is_remote_endpoint(&config.endpoint) {
        let gzip_client = gzip_client::GzipReqwestClient::new(Duration::from_millis(EXPORT_TIMEOUT_MS))?;
        builder = builder.with_http_client(gzip_client);
    }

    let headers: HashMap<String, String> = config.headers.iter().cloned().collect();
    if !headers.is_empty() {
        builder = builder.with_headers(headers);
    }

    let inner = builder
        .build()
        .map_err(|err| format!("otel::init：OTLP/HTTP 导出器构建失败：{err}"))?;

    Ok(RuntimeExporter { inner, handle })
}

/// 在 `pony-otel-flush` 辅助线程执行 `force_flush` 并以 `min(timeout_ms, MAX_FLUSH_WAIT_MS)` 硬限时等待；失败仅降级 warn。
fn flush_state(state: &OtelState, timeout_ms: u64) -> Result<(), String> {
    let provider = state.provider.clone();
    // A6：硬截止必须真的落在**等待**路径上（不能「先干等再判超时」）。
    // 等待上限再夹一层 `MAX_FLUSH_WAIT_MS`，保证调用方（async command）最长阻塞有界。
    let wait_ms = timeout_ms.min(MAX_FLUSH_WAIT_MS);
    let (sender, receiver) = std::sync::mpsc::channel::<OTelSdkResult>();

    let worker = std::thread::Builder::new()
        .name("pony-otel-flush".to_string())
        .spawn(move || {
            let _ = sender.send(provider.force_flush());
        })
        .map_err(|err| format!("force_flush 线程启动失败：{err}"))?;

    let outcome = match receiver.recv_timeout(Duration::from_millis(wait_ms)) {
        Ok(Ok(())) => {
            let _ = worker.join();
            Ok(())
        }
        Ok(Err(err)) => {
            let _ = worker.join();
            Err(format!("OTLP 导出失败：{err}"))
        }
        Err(err) => Err(format!(
            "force_flush 在 {wait_ms}ms 内未完成：{err}（导出线程将在导出层自身超时后自行退出）"
        )),
    };
    if let Err(message) = outcome.as_ref() {
        degraded_warn(message, None);
    }
    outcome
}

/// 失败降级日志面：先脱敏、再截断（避免把密钥或超长响应体写进日志）。
fn degraded_warn(message: &str, trace_id: Option<&str>) {
    let sanitized = crate::ponysentry::sanitize(message);
    let mut text: String = sanitized.chars().take(WARN_MESSAGE_MAX_CHARS).collect();
    if sanitized.chars().count() > WARN_MESSAGE_MAX_CHARS {
        text.push_str("…[truncated]");
    }
    log::log_json("warn", &text, trace_id);
}

// ==================================================================== 实现级单测
//
// 测试代码独立成 `tests.rs`：`mod.rs` 受文件规模门禁棘轮约束，测试增长不应推高生产文件。

/// 显式 OTel 运行时状态句柄（B1795916673642）：收口上报开关与已导出 trace_id 映射，
/// 支持显式实例隔离与并发单测；进程级函数保留为薄默认入口。
#[derive(Debug, Clone, Default)]
pub struct OtelRuntimeHandle {
    reporting_enabled: Arc<AtomicBool>,
    exported_trace_ids: Arc<Mutex<HashMap<String, String>>>,
}

impl OtelRuntimeHandle {
    /// 创建独立隔离的 OTel 运行时状态实例。
    pub fn new() -> Self {
        Self::default()
    }

    /// 进程级默认薄入口。
    pub fn global() -> &'static Self {
        static GLOBAL: std::sync::OnceLock<OtelRuntimeHandle> = std::sync::OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    /// 设置上报开关状态。
    #[expect(clippy::fn_params_excessive_bools, reason = "explicit boolean switch")]
    pub fn set_reporting_enabled(&self, enabled: bool) {
        self.reporting_enabled.store(enabled, Ordering::SeqCst);
    }

    /// 查询上报开关状态。
    pub fn is_reporting_enabled(&self) -> bool {
        self.reporting_enabled.load(Ordering::SeqCst)
    }

    /// 记录 turn 对应的已导出 trace_id（超过 `TURN_TRACE_ID_CAPACITY` 时清空重来，poison 时 fail-open 恢复）。
    pub fn register_turn_exported_trace_id(&self, turn_id: &str, trace_id: String) {
        let mut map = self
            .exported_trace_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.len() >= TURN_TRACE_ID_CAPACITY {
            map.clear();
        }
        map.insert(turn_id.to_string(), trace_id);
    }

    /// 查询指定 turn 的已导出 trace_id（poison 时 fail-open 恢复）。
    pub fn exported_trace_id_for_turn(&self, turn_id: &str) -> Option<String> {
        let map = self
            .exported_trace_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(turn_id).cloned()
    }
}

#[cfg(test)]
mod runtime_handle_isolation_tests {
    use super::OtelRuntimeHandle;

    #[test]
    fn isolated_otel_runtime_handles_do_not_interfere() {
        let a = OtelRuntimeHandle::new();
        let b = OtelRuntimeHandle::new();
        a.set_reporting_enabled(true);
        a.register_turn_exported_trace_id("turn-1", "trace-abc".to_string());
        assert!(a.is_reporting_enabled());
        assert!(!b.is_reporting_enabled());
        assert_eq!(
            a.exported_trace_id_for_turn("turn-1").as_deref(),
            Some("trace-abc")
        );
        assert!(b.exported_trace_id_for_turn("turn-1").is_none());
    }

    #[test]
    fn global_handle_and_module_entrypoints_share_single_state() {
        let global = OtelRuntimeHandle::global();
        global.register_turn_exported_trace_id("turn-sync-check", "trace-sync-123".to_string());
        assert_eq!(
            super::exported_trace_id_for_turn("turn-sync-check").as_deref(),
            Some("trace-sync-123")
        );
        let prev = super::is_reporting_enabled();
        global.set_reporting_enabled(!prev);
        assert_eq!(super::is_reporting_enabled(), !prev);
        global.set_reporting_enabled(prev);
        assert_eq!(super::is_reporting_enabled(), prev);
    }
}

#[cfg(test)]
mod tests;
