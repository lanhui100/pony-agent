//! 流式事件桥（`TuiTurnSink`）、Provider 选择解析与 Turn 输入构造。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use pony_agent_core::agent::control_plane::HostControlPlane;

use crate::tui::{
    ProviderRegistryStore, ProviderSelectionResolver, ResolvedProviderSelection, TuiState,
    TurnEventSink, TurnInput, TurnStreamEvent, UiEvent, UpstreamPolicy,
    estimate_tool_roundtrip_surface_tokens, format_tool_display, pick_active_provider_id,
    plain_text_detail, sanitize_model_protocol_text, truncate_chars,
};

/// 工具活动的面向用户描述：空串或协议兜底占位句（无 description 时的默认句）⇒ `None`。
fn non_placeholder_description(description: &str) -> Option<&str> {
    let trimmed = description.trim();
    if trimmed.is_empty() || crate::tui::is_placeholder_tool_description(trimmed) {
        None
    } else {
        Some(trimmed)
    }
}

pub struct DynamicProviderResolver {
    pub gateway_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub registry: ProviderRegistryStore,
}

impl std::fmt::Debug for DynamicProviderResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicProviderResolver")
            .field("gateway_url", &self.gateway_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ProviderSelectionResolver for DynamicProviderResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        // wave-36b（修订）：注册表优先——只要 provider_id 能在注册表命中（含 "ponyllm"），
        // 一律走 registry.resolve_selection（base_url/api_key_value 全部来自注册表配置）；
        // 仅当注册表无该 provider 时才回落 gateway_url + 环境变量 key 的兜底分支。
        // 旧实现 pid=="ponyllm" 时强制硬编码分支，忽略注册表 key/base_url → 必然 401。
        if let Some(pid) = provider_id {
            let view = self.registry.load_view();
            if view.providers.iter().any(|p| p.id == pid) {
                return self.registry.resolve_selection(Some(pid), model_id);
            }
        } else if self.registry.load_view().selected_provider_id.is_some() {
            return self.registry.resolve_selection(None, model_id);
        }

        // 兜底形状单源在 `pony_agent_core::agent::config::gateway_fallback_selection`
        // （与 CLI 共用）；本处只决定「是否走到兜底」这一策略。
        pony_agent_core::agent::config::gateway_fallback_selection(
            &self.gateway_url,
            self.api_key.clone(),
            model_id.unwrap_or(&self.model),
        )
    }

    /// PA-172 §3.5 W1（生产注入闭环）：上游时限/重试策略**必须**由注册表真实提供。
    ///
    /// 不覆写 ⇒ trait 默认实现恒返回 [`UpstreamPolicy::default`]，生产装配出的
    /// `ProviderManager` 永远拿默认值、用户配置静默失效。这里逐字转发内部
    /// `ProviderRegistryStore`（配置面真值源），不在此处做任何二次解释/兜底。
    fn upstream_policy(&self) -> UpstreamPolicy {
        self.registry.upstream_policy()
    }

    /// PA-172 §3.5 W1：故障转移候选链同样必须转发注册表 —— 不覆写 ⇒ 链恒空 ⇒
    /// 换手在生产**永久不触发**（矩阵 F5/W1 审查 A/BLOCKING-7）。
    fn resolve_failover_chain(
        &self,
        primary: &ResolvedProviderSelection,
    ) -> Vec<ResolvedProviderSelection> {
        self.registry.resolve_failover_chain(primary)
    }
}

const SINK_TRACKING_MAX_ENTRIES: usize = 2048;

/// 有界 FIFO 去重集合：超限时仅淘汰最旧单条，避免整表 `clear()` 导致热条目去重失效。
#[derive(Debug)]
pub(crate) struct BoundedDedupSet {
    set: std::collections::HashSet<String>,
    order: std::collections::VecDeque<String>,
    max_entries: usize,
}

impl BoundedDedupSet {
    fn new(max_entries: usize) -> Self {
        Self {
            set: std::collections::HashSet::new(),
            order: std::collections::VecDeque::new(),
            max_entries: max_entries.max(1),
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }

    fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() >= self.max_entries {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.set.insert(key)
    }
}

pub(crate) struct TuiTurnSink {
    pub(crate) tx: Sender<UiEvent>,
    /// 缺省会话 id（生产轮次 sink 显式绑定，测试用 `TuiTurnSink::new` 为 `None`）。
    pub(crate) default_session_id: Option<String>,
    /// 是否强制要求 `payload.session_id` 非空（用于全局 `SubagentEventObserver`，fail-closed 防串台）。
    pub(crate) require_payload_session_id: bool,
    /// B116：已计入「请求表面」估算的工具活动 id。
    ///
    /// 同一工具的完成态可能经多条事件名（`turn:tool` 完成相位 / 旧 `turn:tool_result`）
    /// 抵达；按 `(session_id, activity_id)` 去重，保证**每次真实工具往返只计一次**追加。
    pub(crate) surface_counted: std::sync::Mutex<BoundedDedupSet>,
    /// 按 `(session_id, turn_id)` 作用域隔离的终态封口集合：收到 `turn:cancelled` / `turn:completed` / `turn:failed`
    /// 后封口该轮，丢弃同一轮后续迟到的 `turn:delta` 与工具事件，同时不误杀其他会话或 goal 续轮的新 `turn_id`。
    pub(crate) sealed_turn_ids: std::sync::Mutex<BoundedDedupSet>,
}

impl TuiTurnSink {
    #[cfg(test)]
    pub(crate) fn new(tx: Sender<UiEvent>) -> Self {
        Self {
            tx,
            default_session_id: None,
            require_payload_session_id: false,
            surface_counted: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
            sealed_turn_ids: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
        }
    }

    /// 构造绑定到指定会话的流式 sink（所有外发流式事件自动带 `session_id` 信封）。
    pub(crate) fn for_session(tx: Sender<UiEvent>, session_id: impl Into<String>) -> Self {
        let trimmed = session_id.into().trim().to_string();
        let default_session_id = (!trimmed.is_empty()).then_some(trimmed);
        Self {
            tx,
            default_session_id,
            require_payload_session_id: false,
            surface_counted: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
            sealed_turn_ids: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
        }
    }

    /// 构造用于进程级 `SubagentEventObserver` 的多会话镜像 sink（严格要求载荷携带非空 `session_id`）。
    pub(crate) fn for_subagent_observer(tx: Sender<UiEvent>) -> Self {
        Self {
            tx,
            default_session_id: None,
            require_payload_session_id: true,
            surface_counted: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
            sealed_turn_ids: std::sync::Mutex::new(BoundedDedupSet::new(SINK_TRACKING_MAX_ENTRIES)),
        }
    }

    fn resolve_event_session_id<'a>(&'a self, payload: &'a TurnStreamEvent) -> Option<&'a str> {
        let from_payload = payload
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if self.require_payload_session_id {
            return from_payload;
        }
        from_payload.or(self.default_session_id.as_deref())
    }

    fn send_ui_event(&self, session_id: Option<&str>, event: UiEvent) {
        let wrapped = match session_id {
            Some(sid) if !sid.trim().is_empty() => UiEvent::for_session(sid, event),
            _ => event,
        };
        let _ = self.tx.send(wrapped);
    }

    /// B116：把「本次工具往返新追加的请求表面」投递给 UI 投影账本。
    ///
    /// 只认**完成态**（`running` / `planned` 尚无结果，下一跳还没成型）；估算口径统一由
    /// `agent::session::estimate_tool_roundtrip_surface_tokens` 出具，本函数不另算公式。
    pub(crate) fn note_tool_surface(
        &self,
        session_id: Option<&str>,
        id: &str,
        status: &str,
        arguments: Option<&str>,
        result: Option<&str>,
    ) {
        if status == "running" || status == "planned" {
            return;
        }
        let tokens = estimate_tool_roundtrip_surface_tokens(arguments, result);
        if tokens == 0 {
            return;
        }
        let key = match session_id {
            Some(sid) => format!("{sid}:{id}"),
            None => id.to_string(),
        };
        let mut counted = self
            .surface_counted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !counted.insert(key) {
            return;
        }
        drop(counted);
        self.send_ui_event(session_id, UiEvent::StreamSurfaceAppend(tokens));
    }
}

/// TUI 实例级子代理实时事件观察者 RAII 守卫（退出事件循环时在同注册表上按对象身份安全摘除）。
pub(crate) struct SubagentEventObserverGuard {
    observer: pony_agent_core::agent::subagent_runtime::SubagentEventObserver,
    team_registry: Arc<pony_agent_core::agent::orchestration_registry::TeamRegistry>,
}

impl Drop for SubagentEventObserverGuard {
    fn drop(&mut self) {
        pony_agent_core::agent::orchestration_registry::with_team_registry(
            Arc::clone(&self.team_registry),
            || {
                let _ =
                    pony_agent_core::agent::subagent_runtime::clear_subagent_event_observer_if_same(
                        &self.observer,
                    );
            },
        );
    }
}

/// 将运行中的子智能体/队友流式事件镜像到 TUI 事件通道（绑定到指定 `TeamRegistry`）。
pub(crate) fn register_tui_subagent_event_observer_in(
    tx: Sender<UiEvent>,
    team_registry: Arc<pony_agent_core::agent::orchestration_registry::TeamRegistry>,
) -> SubagentEventObserverGuard {
    let observer: pony_agent_core::agent::subagent_runtime::SubagentEventObserver =
        Arc::new(TuiTurnSink::for_subagent_observer(tx));
    pony_agent_core::agent::orchestration_registry::with_team_registry(
        Arc::clone(&team_registry),
        || {
            pony_agent_core::agent::subagent_runtime::set_subagent_event_observer(Arc::clone(
                &observer,
            ));
        },
    );
    SubagentEventObserverGuard {
        observer,
        team_registry,
    }
}

/// 将运行中的子智能体/队友流式事件镜像到 TUI 事件通道（使用当前活跃 `TeamRegistry`，供单测与兼容入口复用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn register_tui_subagent_event_observer(
    tx: Sender<UiEvent>,
) -> SubagentEventObserverGuard {
    register_tui_subagent_event_observer_in(
        tx,
        pony_agent_core::agent::orchestration_registry::active_team_registry(),
    )
}

/// 2026-11-14：「上游重试进度 → 状态行」的**唯一装配点**。
#[cfg(test)]
pub(crate) fn install_tui_retry_observer(
    tx: Sender<UiEvent>,
) -> pony_agent_core::agent::retry::RetryObserverGuard {
    install_tui_retry_observer_for_session(tx, None)
}

/// 会话作用域重试观察者：将 `ProviderRetry` 包裹在 `SessionStream` 信封内，防止切入子会话时串台。
pub(crate) fn install_tui_retry_observer_for_session(
    tx: Sender<UiEvent>,
    session_id: Option<String>,
) -> pony_agent_core::agent::retry::RetryObserverGuard {
    pony_agent_core::agent::retry::install_retry_observer(Box::new(
        move |notice: &pony_agent_core::agent::retry::RetryNotice| {
            let event = UiEvent::ProviderRetry {
                attempt: notice.attempt,
                max_attempts: notice.max_attempts,
            };
            let outbound = match session_id.as_deref() {
                Some(sid) if !sid.trim().is_empty() => UiEvent::for_session(sid, event),
                _ => event,
            };
            let _ = tx.send(outbound);
        },
    ))
}

/// 会话作用域阶段观察者：将 `ProviderPhase` 包裹在 `SessionStream` 信封内，防止切入子会话时串台。
pub(crate) fn install_tui_phase_observer_for_session(
    tx: Sender<UiEvent>,
    session_id: Option<String>,
) -> pony_agent_core::agent::retry::PhaseObserverGuard {
    pony_agent_core::agent::retry::install_phase_observer(Box::new(
        move |phase: &pony_agent_core::agent::retry::ProviderPhase| {
            let event = UiEvent::ProviderPhase(phase.clone());
            let outbound = match session_id.as_deref() {
                Some(sid) if !sid.trim().is_empty() => UiEvent::for_session(sid, event),
                _ => event,
            };
            let _ = tx.send(outbound);
        },
    ))
}

/// 每轮 sink/emitter 的成对生命周期；注册发生在 turn id 对事件循环发布之前。
pub(crate) struct TuiTurnSinkGuard {
    pub(crate) control_plane: Arc<HostControlPlane>,
    pub(crate) turn_id: String,
}

impl TuiTurnSinkGuard {
    pub(crate) fn new(
        control_plane: &Arc<HostControlPlane>,
        turn_id: &str,
        sink: Arc<TuiTurnSink>,
    ) -> Self {
        control_plane.register_turn_event_sink(turn_id, sink);
        Self {
            control_plane: Arc::clone(control_plane),
            turn_id: turn_id.to_string(),
        }
    }
}

impl Drop for TuiTurnSinkGuard {
    fn drop(&mut self) {
        self.control_plane.unregister_turn_event_sink(&self.turn_id);
    }
}

/// C11：从 `catch_unwind` 的负载里取出可读原因（`&str` / `String` / 未知名）。
///
/// panic 是终态的一种：文案只给一句摘要，原始 panic 栈仍走 stderr → 运行日志。
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "未知 panic 负载".to_string()
    }
}

/// C10 / PA-172 §8 B3（遗留 #8）：**按会话分区**的轮次线程在飞注册表（派发闸门第 4 判据的真值）。
///
/// 元素 = 当前有轮次线程活着的 `session_id`。单 bool 的旧实现有跨会话误清风险：A 会话的
/// 轮次线程提前 `return` 会把**全局**标志置 false，于是 B 会话明明在飞却被判「空闲」，
/// 排队消息被误派发（两个会话的轮交错）。
pub type TurnLoopInFlightRegistry = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

/// 按 `session_id` 分区的活跃 `turn_id` 注册表（防止主会话与子会话并发流式时 Esc/Ctrl+C/steer 误操作跨会话 turn）。
pub type CurrentTurnIdRegistry =
    Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>;

pub(crate) fn set_current_turn_id(
    registry: &CurrentTurnIdRegistry,
    session_id: &str,
    turn_id: String,
) {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session_id.to_string(), turn_id);
}

pub(crate) fn get_current_turn_id(
    registry: &CurrentTurnIdRegistry,
    session_id: &str,
) -> Option<String> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session_id)
        .cloned()
}

pub(crate) fn take_current_turn_id(
    registry: &CurrentTurnIdRegistry,
    session_id: &str,
) -> Option<String> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session_id)
}

pub(crate) fn clear_current_turn_id_if_matches(
    registry: &CurrentTurnIdRegistry,
    session_id: &str,
    turn_id: &str,
) {
    let mut map = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.get(session_id).is_some_and(|current| current == turn_id) {
        map.remove(session_id);
    }
}

/// 按会话分区的 `current_turn_id` RAII 守卫：注册即写入，线程正常退出、挂起、中止或 panic 时仅在匹配本轮 `turn_id` 时自动清理。
pub(crate) struct CurrentTurnIdGuard {
    registry: CurrentTurnIdRegistry,
    session_id: String,
    turn_id: String,
}

impl CurrentTurnIdGuard {
    pub(crate) fn new(
        registry: &CurrentTurnIdRegistry,
        session_id: &str,
        turn_id: String,
    ) -> Self {
        set_current_turn_id(registry, session_id, turn_id.clone());
        Self {
            registry: Arc::clone(registry),
            session_id: session_id.to_string(),
            turn_id,
        }
    }
}

impl Drop for CurrentTurnIdGuard {
    fn drop(&mut self) {
        clear_current_turn_id_if_matches(&self.registry, &self.session_id, &self.turn_id);
    }
}

pub(crate) fn take_all_current_turn_ids(registry: &CurrentTurnIdRegistry) -> Vec<String> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, turn_id)| turn_id)
        .collect()
}

/// C10：轮次线程存活标志的 RAII 守卫（派发闸门的第 4 判据的真值）。
///
/// 契约修订（2026-11-06 Lead）：判据是「**本会话是否真有一个轮次线程活着**」，
/// 不是「有没有 armed goal」——goal armed 但续轮没在跑时，只看 goal 存在会让排队消息
/// 永不自动派发（用户感知为卡住）。
///
/// PA-172 §8 B3：按 `session_id` 分区（`HashSet`）替代单 bool —— `Drop` **只释放本会话**，
/// 跨会话互不影响；读取点语义为「当前会话是否在飞」。
///
/// 不变量：`Drop` 在**正常返回与 panic 展开**两条路径上都会执行 ⇒ 本会话条目绝不会永驻
/// （与 C11 的轮次线程 panic 兜底同一条不变量）。
pub(crate) struct TurnLoopInFlightGuard {
    pub(crate) registry: TurnLoopInFlightRegistry,
    pub(crate) session_id: String,
}

impl TurnLoopInFlightGuard {
    /// 进入轮次线程即刻置位（插入本会话 id）；返回的 guard 生命周期 = 线程体
    /// （含 goal 续轮循环）生命周期。锚点：**必须先算出 `session_id` 再 enter**
    /// （旧实现把 enter 放在 session_id 计算之前）。
    pub(crate) fn enter(registry: TurnLoopInFlightRegistry, session_id: &str) -> Self {
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string());
        Self {
            registry,
            session_id: session_id.to_string(),
        }
    }

    /// 本守卫所属会话 id（日志/断言用；不参与派发判据）。
    #[expect(dead_code, reason = "保留供测试与运行时统计读取")]
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for TurnLoopInFlightGuard {
    fn drop(&mut self) {
        // 只释放**本会话**：绝不清另一会话的在飞语义。
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
    }
}

impl TurnEventSink for TuiTurnSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        let session_id = self.resolve_event_session_id(&payload).map(str::to_string);
        if self.require_payload_session_id && session_id.is_none() {
            return;
        }
        let sid_ref = session_id.as_deref();
        let is_terminal = matches!(name, "turn:cancelled" | "turn:completed" | "turn:failed");
        let trimmed_turn_id = payload.turn_id.trim();
        if !trimmed_turn_id.is_empty() {
            let seal_key = match sid_ref {
                Some(sid) => format!("{sid}:{trimmed_turn_id}"),
                None => trimmed_turn_id.to_string(),
            };
            let mut sealed = self
                .sealed_turn_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if is_terminal {
                if !sealed.insert(seal_key) {
                    return;
                }
            } else if sealed.contains(&seal_key) {
                return;
            }
        }
        // P0（单一附着点消费）：凡载荷携带快照的事件（hop_complete / output_end / completed /
        // phase_changed …）都先投递快照，驱动指标行实时更新；`metrics` 为 `None` 时不投递，
        // 旧事件路径（I7）行为逐字不变。此处必须在 `match name` **之前**，否则会漏掉非 usage 事件。
        if let Some(metrics) = payload.metrics.as_ref() {
            self.send_ui_event(sid_ref, UiEvent::StreamMetrics(metrics.clone()));
        }
        match name {
            "turn:trace" => {
                if payload.phase.as_deref() == Some("calling_model") {
                    self.send_ui_event(sid_ref, UiEvent::ModelCallStarted);
                }
            }
            "turn:started" => {
                self.send_ui_event(sid_ref, UiEvent::TurnStarted);
            }
            "turn:subagent_settled" => {
                if let Some(text) = payload.text.filter(|t| !t.trim().is_empty()) {
                    self.send_ui_event(sid_ref, UiEvent::SubagentSettled(text));
                }
            }
            "turn:delta" => {
                let ui = stream_delta_ui_payload(&payload);
                if let Some(reasoning) = ui.reasoning {
                    self.send_ui_event(sid_ref, UiEvent::StreamReasoning(reasoning));
                }
                if let Some(text) = ui.text {
                    self.send_ui_event(sid_ref, UiEvent::StreamDelta(text));
                }
            }
            "turn:tool" => {
                if let Some(activities) = &payload.tool_activities {
                    if let Some(act) = activities.last() {
                        let is_running = act.status == "running" || act.status == "planned";
                        self.note_tool_surface(
                            sid_ref,
                            &act.id,
                            &act.status,
                            act.arguments_text.as_deref(),
                            act.result_text.as_deref(),
                        );
                        let desc_text = non_placeholder_description(&act.description)
                            .map(str::to_string)
                            .or_else(|| {
                                plain_text_detail(
                                    act.arguments_text.as_deref(),
                                    act.result_text.as_deref(),
                                )
                            });
                        let short_desc = desc_text.and_then(|d| {
                            let t = d.trim();
                            if t.is_empty() {
                                None
                            } else {
                                Some(truncate_chars(t, 60))
                            }
                        });
                        let formatted = format_tool_display(
                            &act.name,
                            act.display_name_zh.as_deref(),
                            short_desc.as_deref(),
                            Some(&act.status),
                        );
                        if is_running {
                            self.send_ui_event(sid_ref, UiEvent::StreamToolCall(formatted));
                        } else {
                            self.send_ui_event(sid_ref, UiEvent::StreamToolResult(formatted));
                        }
                        return;
                    }
                }
                if let Some(text) = payload.text {
                    let formatted = format_tool_display("Tool", None, Some(&text), None);
                    self.send_ui_event(sid_ref, UiEvent::StreamToolCall(formatted));
                }
            }
            "turn:tool_call" => {
                if let Some(activities) = &payload.tool_activities {
                    if let Some(act) = activities.last() {
                        let formatted = format_tool_display(
                            &act.name,
                            act.display_name_zh.as_deref(),
                            non_placeholder_description(&act.description),
                            Some(&act.status),
                        );
                        self.send_ui_event(sid_ref, UiEvent::StreamToolCall(formatted));
                        return;
                    }
                }
                if let Some(text) = payload.text {
                    let formatted = format_tool_display("Tool", None, Some(&text), None);
                    self.send_ui_event(sid_ref, UiEvent::StreamToolCall(formatted));
                }
            }
            "turn:tool_result" => {
                if let Some(act) = payload
                    .tool_activities
                    .as_ref()
                    .and_then(|activities| activities.last())
                {
                    self.note_tool_surface(
                        sid_ref,
                        &act.id,
                        &act.status,
                        act.arguments_text.as_deref(),
                        act.result_text.as_deref(),
                    );
                }
                let (name, display_zh, status, detail) = payload
                    .tool_activities
                    .as_ref()
                    .and_then(|a| a.last())
                    .map_or_else(
                        || ("Tool".to_string(), None, "ok".to_string(), String::new()),
                        |act| {
                            let desc = non_placeholder_description(&act.description)
                                .map_or_else(
                                    || {
                                        plain_text_detail(
                                            act.arguments_text.as_deref(),
                                            act.result_text.as_deref(),
                                        )
                                        .unwrap_or_default()
                                    },
                                    str::to_string,
                                );
                            (
                                act.name.clone(),
                                act.display_name_zh.clone(),
                                act.status.clone(),
                                desc,
                            )
                        },
                    );
                let short_detail = truncate_chars(&detail, 60);
                let formatted = format_tool_display(&name, display_zh.as_deref(), Some(&short_detail), Some(&status));
                self.send_ui_event(sid_ref, UiEvent::StreamToolResult(formatted));
            }
            "turn:suspended" => {
                self.send_ui_event(sid_ref, UiEvent::TurnSuspended { run_id: None });
            }
            "turn:stop_requested" => {
                self.send_ui_event(
                    sid_ref,
                    UiEvent::StopRequested {
                        turn_id: payload.turn_id,
                    },
                );
            }
            "turn:cancelled" => {
                self.send_ui_event(
                    sid_ref,
                    UiEvent::StopTerminal {
                        turn_id: payload.turn_id,
                        stop_reason: payload.stop_reason,
                    },
                );
            }
            "turn:completed" | "turn:output_end" => {
                if let Some(event) = stream_usage_event(name, &payload) {
                    self.send_ui_event(sid_ref, event);
                }
                self.send_ui_event(sid_ref, UiEvent::StreamCompleted);
            }
            "turn:failed" => {
                let err = payload.error.unwrap_or_else(|| "Unknown error".to_string());
                self.send_ui_event(sid_ref, UiEvent::StreamFailed(err));
            }
            _ => {}
        }
    }
}

/// 契约 C1/C2/C3（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：`turn:delta` 载荷的
/// 「正文 / 思考」双通道取载结果。两条通道各自独立，任一为空即为 `None`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeltaUiPayload {
    pub text: Option<String>,
    pub reasoning: Option<String>,
}

/// 契约 C1：`turn:delta` 取载唯一面（`TuiTurnSink` 只允许经它取载）。
///
/// 规则（契约 C2/C3）：
/// - `text` 沿用 DSML 净化 `sanitize_model_protocol_text`，净化后为空 ⇒ `None`；
/// - `reasoning` 原样透传（不是工具协议通道，不做 DSML 净化），`trim()` 为空 ⇒ `None`。
pub fn stream_delta_ui_payload(payload: &TurnStreamEvent) -> DeltaUiPayload {
    // C3（L3-A F6 修订）：正文通道沿用 DSML 净化；判空口径与 HEAD 一致 = **净化后空串**才丢。
    // 不得加 `trim()`：纯空白正文增量（"\n\n"）是合法的段落/换行，吞掉会丢排版。
    // DSML 分片净化结果仍是空串，故 "净化后为空 ⇒ None" 的语义不变。
    let text = payload.text.as_deref().and_then(|raw| {
        let (cleaned, _incomplete) = sanitize_model_protocol_text(raw);
        (!cleaned.is_empty()).then_some(cleaned)
    });
    // C3：思考通道原样透传（不是工具协议通道，不做 DSML 净化），仅纯空白丢弃。
    let reasoning = payload
        .reasoning_content
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .map(str::to_string);
    DeltaUiPayload { text, reasoning }
}

/// wave-39 R8' / wave-41 S1：仅 `turn:output_end` 是 usage 权威事件；
/// 输入 token 遵循 ADR 0035 S1 规范：多跳时从 provider_call_records 末条提取单次上下文输入，
/// 严禁跨跳跨轮求和；无 records 时回退 payload.input_tokens。
pub fn stream_usage_event(event_name: &str, payload: &TurnStreamEvent) -> Option<UiEvent> {
    if event_name != "turn:output_end" {
        return None;
    }
    if payload.input_tokens.is_none()
        && payload.output_tokens.is_none()
        && payload.cache_hit_input_tokens.is_none()
        && payload.total_tokens.is_none()
        && payload.provider_call_records.is_none()
    {
        return None;
    }

    // ADR 0035 S1：优先从末次 provider call record 提取真实单次上下文输入
    let context_input = payload
        .provider_call_records
        .as_ref()
        .and_then(|records| records.last())
        .and_then(|rec| rec.input_tokens)
        .or(payload.input_tokens)
        .unwrap_or(0);

    Some(UiEvent::StreamUsage {
        input_tokens: context_input,
        output_tokens: payload.output_tokens.unwrap_or(0),
        cache_hit_input_tokens: payload.cache_hit_input_tokens.unwrap_or(0),
        total_tokens: payload.total_tokens.unwrap_or(0),
    })
}

/// wave-35c / 契约 P-1：解析当前活跃 provider id。
///
/// 口径改为 [`pick_active_provider_id`]：**state.current_provider_id 优先**（用户刚在 /provider
/// 里选的必须立刻生效），其后注册表选中项，最后首个 provider。注册表句柄取自 state
/// （路径可注入），不再在热路径上硬编码用户目录。
pub fn resolve_active_provider_id(state: &TuiState) -> Option<String> {
    let view = state.registry_store().load_view();
    let provider_ids: Vec<&str> = view.providers.iter().map(|p| p.id.as_str()).collect();
    pick_active_provider_id(
        Some(state.current_provider_id.as_str()),
        view.selected_provider_id.as_deref(),
        &provider_ids,
    )
}

/// wave-35c：启动同步——把 TuiState 的 current_provider_id / model 对齐注册表
/// 选中项与 selected_model_id，使 header/状态一致，并保证后续 discovery 能命中。
// 已于 wave-slash-1 批6 接线（`run_tui` 启动时调用）：注册表里持久化的选中 provider / model
// 必须真正生效，否则 header 显示与发送口径分叉（此前只有 /models、/provider 面板读注册表）。
pub(crate) fn sync_state_with_registry(state: &mut TuiState) {
    if let Some(id) = resolve_active_provider_id(state) {
        state.current_provider_id = id;
    }
    let registry = state.registry_store();
    let view = registry.load_view();
    crate::sync_model_preferences_from_view(state, &view);
    if let Some(p) = view.providers.iter().find(|p| p.id == state.current_provider_id) {
        if let Some(sel) = p.selected_model_id.as_ref() {
            if p.models.iter().any(|m| &m.id == sel) {
                state.model = sel.clone();
            }
        }
    }
}

/// `/approve`：批准当前会话**已提交待审**的 Plan 方案（宿主盖章面，ADR 2026-11-27）。
///
/// Plan 模式下写/执行工具被硬拦截，唯一解锁路径是「用户批准 ExitPlanMode 提交的方案」
/// 或 `/plan off`。本函数就是那句"宿主盖章"：只有用户显式执行它才会发生，
/// 模型工具参数永远无法伪造。
///
/// 返回写入状态行的一次性提示文案（失败也不 panic：面板照常可用）。
pub fn approve_pending_plan(control_plane: &HostControlPlane, session_id: &str) -> String {
    let state = control_plane.plan_mode_get(session_id);
    let active = state.get("active").and_then(serde_json::Value::as_bool) == Some(true);
    let has_plan = state
        .get("plan")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|plan| !plan.trim().is_empty());
    if !active {
        return "当前会话不在 Plan 模式（/plan 进入）".to_string();
    }
    if !has_plan {
        return "当前会话还没有提交待审方案（模型调用 ExitPlanMode 后即可批准）".to_string();
    }
    match control_plane.plan_mode_review(
        session_id,
        pony_agent_core::agent::plan_mode::PlanReviewDecision::Approve,
    ) {
        Ok(_) => "已批准方案：Plan 模式已退出，写文件/跑命令已解锁".to_string(),
        Err(error) => format!("批准方案失败：{error}"),
    }
}

/// `/approve` 的落地实现：先批准方案，再把最新模式状态推给面板（失败也不 panic）。
pub(crate) fn handle_approve_command(control_plane: &HostControlPlane, state: &mut TuiState) {
    let notice = approve_pending_plan(control_plane, &state.session_id);
    state.set_status_notice(notice);
    let projection = control_plane.plan_mode_get(&state.session_id);
    state.update_plan_from_projection(&projection);
}

/// wave-38 R1.4 可测接缝：由 `TuiState` 组装发送给 `start_turn_stream` 的唯一 `TurnInput`。
///
/// 契约口径（逐字对齐现发送点，勿增删字段语义）：
/// - `workspace_id` 取 `state.active_workspace_id.clone()`（本期修复的唯一目的字段）；
/// - `provider_id` / `model_id` 见下「会话级交棒」；
/// - 其余字段与现发送点一致：`message` 透传、`display_message: None`、
///   `reasoning_effort: state.reasoning_effort`、`workspace_mode: None`、
///   `session_id: Some(state.session_id.clone())`、`node_id: None`、
///   `history`/`images` 为空 Vec、`plan_execution_approval: None`。
///
/// # 会话级交棒（契约 §1.3，L2 生效的关键）
///
/// 旧实现恒传 `Some(provider_id)/Some(model_id)`，而 `resolve_provider_for_session` 的
/// **显式值优先**语义会把会话级分支永久短路——用户在会话中途切模型，下一跳永远仍用旧模型。
/// 但不能简单改成 `None`：那会改变「用户从未切过」时的首跳行为（回归风险）。
///
/// 故按「是否已发生会话内偏离」判定：
/// - registry 为空 / 该会话无记录 / 记录与界面当前选择**一致** ⇒ 传显式值（逐字保持既有行为）；
/// - 记录存在且与界面当前选择**不同** ⇒ 两者都传 `None`，把决定权交回会话级分支
///   （「下一跳生效」由 hop 边界重解析实现，W-B）。
///
/// 比较前两边都 `trim()`：注册表落的是归一化后的值（见 `normalize_identity`），
/// 拿未裁白的界面值直接比会让 `"m-a "` 与 `"m-a"` 被判成偏离，触发无谓的交棒。
pub fn build_turn_input(
    state: &TuiState,
    message: String,
    provider_id: String,
    model_id: String,
) -> TurnInput {
    let session_selection_diverged = state
        .model_selection_registry
        .as_ref()
        .and_then(|registry| registry.current(&state.session_id))
        .is_some_and(|current| {
            current.provider_id.trim() != provider_id.trim()
                || current.model_id.trim() != model_id.trim()
        });
    let (provider_id, model_id) = if session_selection_diverged {
        (None, None)
    } else {
        (Some(provider_id), Some(model_id))
    };
    TurnInput {
        message,
        display_message: None,
        provider_id,
        model_id,
        reasoning_effort: state.reasoning_effort,
        workspace_mode: None,
        session_id: Some(state.session_id.clone()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: state.active_workspace_id.clone(),
        tool_authorization_mode: Some(state.permission_mode.tool_authorization_mode().to_string()),
        harness_mode: state.harness_mode,
    }
}

/// 跨会话隔离（fail-closed）：轮次线程必须知道自己属于**哪个会话**。
///
/// 旧实现回落字面量 `"default"`：无会话事实的轮次会被注册进 `default` 分区，并让
/// `run_goal_rounds` 去读 `default` 桶里**别的会话**的目标继续跑。缺会话事实 ⇒ 直接失败
/// （调用方补发可见终态），绝不替用户挑一个会话。
pub(crate) fn require_turn_session_id(turn_input: &TurnInput) -> Result<String, String> {
    turn_input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            "本轮流式缺少 session_id：已中止（目标与续轮都不得跨会话借用）".to_string()
        })
}

/// wave-38 D1 纯函数：恢复历史会话时的 workspace 绑定解析。
///
/// 契约口径（§5.D1，逐条对齐 E8–E12）：
/// - `session_workspace_id` 为 **已注册** id（命中 `registered_workspace_ids`）→
///   返回 `(Some(id), env cwd 对应的 PathBuf)`；`session_env_cwd` 缺失/空白 → PathBuf 回退
///   `startup_workspace_path`；
/// - `session_workspace_id` 为 `None` / 空串 / 死 id（未注册）→ 回退启动目录绑定
///   `(startup_workspace_id.map(str::to_string), startup_workspace_path.to_path_buf())`；
/// - 不产生任何写入/迁移：会话已有归属原样保留（跨表面静默迁移仍被禁止）。
pub fn resolve_resumed_workspace_binding(
    session_workspace_id: Option<&str>,
    session_env_cwd: Option<&str>,
    registered_workspace_ids: &[String],
    startup_workspace_id: Option<&str>,
    startup_workspace_path: &std::path::Path,
) -> (Option<String>, PathBuf) {
    let registered_id = session_workspace_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter(|id| registered_workspace_ids.iter().any(|registered| registered == id));
    match registered_id {
        Some(id) => {
            // 已注册归属：header root 取会话 env cwd；缺失/空白才回退启动目录。
            let path = session_env_cwd
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map_or_else(|| startup_workspace_path.to_path_buf(), PathBuf::from);
            (Some(id.to_string()), path)
        }
        // 无归属 / 空 id / 死 id：复用启动目录绑定（死 id 不得沿用会话残留 env cwd）。
        None => (
            startup_workspace_id.map(str::to_string),
            startup_workspace_path.to_path_buf(),
        ),
    }
}

#[cfg(test)]
mod terminal_seal_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn tui_turn_sink_drops_late_reasoning_and_delta_after_turn_cancelled() {
        let (tx, rx) = mpsc::channel();
        let sink = TuiTurnSink::new(tx);

        let cancelled: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "eventType": "turn:cancelled",
            "turnId": "turn-seal-1",
            "kind": "cancelled",
            "stopReason": "user"
        }))
        .expect("valid cancelled event");
        sink.emit("turn:cancelled", cancelled);

        let late_reasoning: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "eventType": "turn:delta",
            "turnId": "turn-seal-1",
            "kind": "delta",
            "reasoningContent": "迟到的思考消息",
            "text": "迟到的正文"
        }))
        .expect("valid delta event");
        sink.emit("turn:delta", late_reasoning);

        let events: Vec<UiEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 1, "终态之后迟到的 delta/reasoning 必须被封口丢弃");
        assert!(matches!(events[0], UiEvent::StopTerminal { .. }));
    }

    #[test]
    fn tui_turn_sink_allows_next_turn_id_when_reused_for_goal_continuation() {
        let (tx, rx) = mpsc::channel();
        let sink = TuiTurnSink::new(tx);

        let done_1: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "eventType": "turn:completed",
            "turnId": "goal-turn-1",
            "kind": "completed"
        }))
        .unwrap();
        sink.emit("turn:completed", done_1);

        let late_1: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "eventType": "turn:delta",
            "turnId": "goal-turn-1",
            "kind": "delta",
            "reasoningContent": "旧轮迟到思考"
        }))
        .unwrap();
        sink.emit("turn:delta", late_1);

        let next_2: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "eventType": "turn:delta",
            "turnId": "goal-turn-2",
            "kind": "delta",
            "text": "续轮正常正文"
        }))
        .unwrap();
        sink.emit("turn:delta", next_2);

        let events: Vec<UiEvent> = rx.try_iter().collect();
        assert_eq!(events.len(), 2, "旧轮迟到应被封口，新轮 goal-turn-2 事件必须正常透传");
        assert!(matches!(events[0], UiEvent::StreamCompleted));
        assert!(matches!(events[1], UiEvent::StreamDelta(_)));
    }

    #[test]
    fn subagent_settled_event_routes_to_ui_timeline_without_touching_user_queue() {
        let (tx, rx) = std::sync::mpsc::channel();
        let sink = TuiTurnSink::new(tx);
        let settled: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "turnId": "turn-live-1",
            "kind": "subagent_settled",
            "phase": "subagent_settled",
            "text": "✓ 「代码审查」已完成，结果已交给主会话",
        }))
        .expect("deserialize subagent_settled");
        sink.emit("turn:subagent_settled", settled);

        match rx.try_recv().expect("must emit UiEvent::SubagentSettled") {
            UiEvent::SubagentSettled(text) => {
                assert_eq!(text, "✓ 「代码审查」已完成，结果已交给主会话");
            }
            other => panic!("unexpected UiEvent: {other:?}"),
        }

        let mut state = crate::tui::TuiState::default();
        state.append_assistant_chunk("前半段回答");
        state.push_subagent_settled_notice("✓ 「代码审查」已完成，结果已交给主会话");
        state.append_assistant_chunk("后半段汇总");
        assert!(state.queued_user_messages.is_empty(), "结算通知不得进入人类排队队列");
        assert_eq!(state.messages.len(), 3);
        assert_eq!(state.messages[1].role, crate::tui::MessageRole::System);
        assert_eq!(state.messages[1].content, "✓ 「代码审查」已完成，结果已交给主会话");
        assert_eq!(state.messages[2].role, crate::tui::MessageRole::Assistant);
        assert_eq!(state.messages[2].content, "后半段汇总");

        state.streaming_turn_id = Some("t1".to_string());
        state.apply_stop_terminal("t1", Some("user"));
        assert_eq!(
            state.settlement_wakeup,
            crate::tui::SettlementAutoWakePolicy::SuppressedAfterUserStop
        );
        state.add_user_message("继续吧");
        assert_eq!(
            state.settlement_wakeup,
            crate::tui::SettlementAutoWakePolicy::Allowed
        );

        // 非用户停止（如 watchdog/legacy）不抑制后续自动唤醒
        state.streaming_turn_id = Some("t2".to_string());
        state.apply_stop_terminal("t2", Some("watchdog"));
        assert_eq!(
            state.settlement_wakeup,
            crate::tui::SettlementAutoWakePolicy::Allowed
        );

        // 用户停止后 clear_messages / reset_session_scope 复位唤醒策略
        state.streaming_turn_id = Some("t3".to_string());
        state.apply_stop_terminal("t3", Some("user"));
        assert_eq!(
            state.settlement_wakeup,
            crate::tui::SettlementAutoWakePolicy::SuppressedAfterUserStop
        );
        state.clear_messages();
        assert_eq!(
            state.settlement_wakeup,
            crate::tui::SettlementAutoWakePolicy::Allowed
        );
    }

    #[test]
    fn placeholder_descriptions_are_not_treated_as_user_summaries() {
        assert_eq!(
            non_placeholder_description(" 查看配置 "),
            Some("查看配置")
        );
        assert_eq!(non_placeholder_description("Tool call in progress."), None);
        assert_eq!(
            non_placeholder_description("Tool call finished with status: ok."),
            None
        );
        assert_eq!(
            non_placeholder_description("汇总项目结构 当前待执行 3 个子调用。"),
            None
        );
        assert_eq!(non_placeholder_description("   "), None);
    }
}
