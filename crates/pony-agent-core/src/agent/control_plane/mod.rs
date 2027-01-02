use crate::agent::capability_bridge::{
    CapabilityInvocationMode, CapabilityKind, CapabilityRegistry, CapabilitySourceKind,
    CapabilitySourceView, CapabilityView, McpSourceSnapshot, SkillDescriptor, SkillSourceSnapshot,
    SkillSourceView,
};
use crate::agent::context::RetrievedContextState;
use crate::agent::dispatcher::{ControlRequestAuthorization, GovernedDispatcher};
use crate::agent::execution_control::{
    execution_checkpoint_contract_version, refresh_execution_checkpoint_projection,
    ExecutionCheckpoint, ExecutionControlRegistry, StopTurnResponse,
};
use crate::agent::frontend_diagnostics::{
    default_frontend_diagnostics_sqlite_path, FrontendDiagnosticsStore, FrontendStallSnapshot,
    FrontendTraceAppendCommand, FrontendTraceExportPayload, FrontendTraceQuery,
    FrontendTraceQueryResult,
};
use crate::agent::graph::{
    GraphDecision, GraphDecisionKind, GraphDecisionReason, GraphRun, GraphRunCheckpoint,
    GraphRunControlBoundaryEvidence, GraphRunEvent, GraphRunEventKind, GraphRunPhase,
    GraphRunStopReason, GraphRunStore, GraphRunner, GraphTurnHandoff,
};
use crate::agent::hooks::HistoryStateHookEvidence;
use crate::agent::hooks::{
    build_submission_plan_run_control_hook_envelope, CanonicalGraphRunEventType,
    RunControlCheckpointContext, RunControlHookEnvelope,
};
use crate::agent::planner::{DefaultGraphPlanner, GraphPlanner};
use crate::agent::runtime::{
    AgentRuntime, AgentRuntimeBuilder, TurnInput, TurnResult, TurnStreamEvent,
    SUSPENDED_TURN_PHASE,
};
use crate::agent::session::{
    build_missing_run_control_audit_summary, HistoryBranch,
    HistoryCheckoutMode as SessionHistoryCheckoutMode, HistoryCursor, HistoryNode,
    HistoryStateAuditSummary, RunControlAuditActionSummary, RunControlAuditCurrentContext,
    RunControlAuditSummary, SessionOverview, SessionSnapshot, SessionStore, TurnTraceRecord,
    WorkspaceRef,
};
use crate::agent::tool_runtime::{
    PendingControlRequest, PendingControlRequestKind, PendingControlRequestState, RuntimeClock,
    SystemClock,
};
use crate::agent::tools::ToolRegistrySnapshot;
use crate::agent::turn_flow::{ProviderEventMeta, TurnEventSink};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
mod agent_state_commands;
mod ask_plan_commands;
mod event_buffer;
mod ask_resume_commands;
mod capability_commands;
mod compaction_commands;
mod title_commands;
pub use title_commands::{active_auto_title_attempt_registry, with_auto_title_attempt_registry, AutoTitleAttemptRegistry};
mod graph_projection;
// O2（2026-11-27）：goal 续轮判据接线独立成文件（mod.rs 已计入文件行数棘轮）。
mod goal_round_loop;
mod history_commands;
mod message_projection;
mod path_authorization_commands;
mod query_commands;
// ADR 0113「撤回」：命令类型与编排独立成文件（mod.rs 已计入文件行数棘轮）。
pub mod rewind_commands;
mod trace_commands;
mod turn_closeout;
mod workspace_commands;

/// 默认 workspace root：`compute_default_workspace_root()`（Windows Documents~/pony_agent，
/// Unix ~/pony_agent）为优先；dirs 全解析失败时才以**进程 cwd** 作最后一级**瞬时**兜底
/// （仅用于展示/占位，绝不持久化为"默认工作区"——安装包进程 cwd=AppData，决不可落库）。
/// 告警与兜底逻辑复用 workspace 的 `default_root_or_cwd_with_warning` seam（W2，单一告警源）。
fn default_workspace_root() -> String {
    crate::agent::workspace::default_root_or_cwd_with_warning(
        crate::agent::workspace::compute_default_workspace_root(),
        || std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
    )
    .display()
    .to_string()
}

/// watchdog 兜底 failed trace 拿不到历史 user 消息时的占位（契约允许占位）。
const WATCHDOG_USER_MESSAGE_PLACEHOLDER: &str = "[watchdog-timeout]";

mod recording_sink;
mod types;
pub(crate) use recording_sink::RecordingTurnEventSink;
pub use types::*;

#[derive(Clone, Debug)]
pub struct ImportedPathAttachmentInfo {
    pub path: std::path::PathBuf,
    pub relative_path: Option<String>,
    pub name: String,
    pub size_bytes: u64,
    pub mime_type: String,
    pub route: String,
    pub data_url: Option<String>,
    pub content: Option<String>,
    pub truncated: bool,
}

pub struct HostControlPlane {
    runtime: RwLock<AgentRuntime>,
    sessions_rwlock: Arc<RwLock<SessionStore>>,
    execution_control: ExecutionControlRegistry,
    graph_runs: Arc<Mutex<GraphRunStore>>,
    graph_runner: GraphRunner,
    graph_planner: Box<dyn GraphPlanner>,
    capability_registry: Arc<RwLock<CapabilityRegistry>>,
    frontend_diagnostics: FrontendDiagnosticsStore,
    /// Governed dispatcher whose pending control-request store backs the Ask (`Interaction`)
    /// control surface (design.md Decision 5). Shared as `Arc` so the runtime executor and the
    /// host adapter can observe the same store.
    pub ask_dispatcher: Arc<GovernedDispatcher>,
    /// ADR 0074: durable Ask (`Interaction`) store (`sessions.db` `pending_asks` table). The
    /// pending Ask list/answer/cancel/GC surface reads and CASes against this store; `None` means
    /// the host wired a non-SQLite session backend and the dispatcher in-memory mirror is the only
    /// source (degraded, never silently claimed as persisted).
    ask_store: Option<Arc<dyn crate::agent::ask_persistence::AskPersistenceStore>>,
    /// PA-095 #3：本控制面的事件持久化通道句柄（会话绑定路由用）。
    /// 生产路径经 turn_flow 全局注册表消费；字段本身仅由下方测试面 getter 读取。
    #[cfg_attr(not(test), expect(dead_code, reason = "仅在测试目标中使用的内部辅助项"))]
    event_persist_channel: Arc<crate::agent::turn_flow::EventPersistFn>,
    /// PA-095 #3：本控制面的缓冲 flush 请求通道句柄（会话绑定路由用）。
    #[cfg_attr(not(test), expect(dead_code, reason = "仅在测试目标中使用的内部辅助项"))]
    event_flush_channel: Arc<crate::agent::turn_flow::EventFlushFn>,
    /// wave-60 C2：按 `turn_id` 注册的**立即应答**事件出口（`stop_turn` 被接受时同步派发
    /// `turn:stop_requested`）。`Send + Sync` 上界是硬要求：本控制面是宿主 managed state。
    turn_event_sinks:
        Mutex<HashMap<String, Arc<dyn crate::agent::turn_flow::TurnEventSink + Send + Sync>>>,
    /// wave-60 C5：宽限期收口监督者（与 `execution_control` 共用同一 registry 句柄）。
    stop_escalation: Arc<crate::agent::stop_escalation::StopEscalation>,
    /// P0-1：按控制面实例隔离的 Provider 冷却注册表（非进程级全局单例）。
    cooldown_registry: Arc<crate::agent::provider::ProviderCooldownRegistry>,
    /// P0-1：按控制面实例隔离的子代理并发作用域。
    subagent_scope: Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>,
    /// P0-2：结构化级联取消树（父会话取消即刻级联终止全部后代子代理与任务）。
    cancel_tree: Arc<crate::agent::cancel_tree::CancellationTree>,
    /// P0-3：单 Agent 权威 7 态运行状态与心跳租约追踪器。
    agent_state_tracker: Arc<crate::agent::agent_state_tracker::AgentStateTracker>,
    /// P0-C：实例级 Goal 存储与观察者作用域。
    goal_scope: Arc<pony_storage::goal::GoalStoreScope>,
    /// P1-A：是否由调用方显式注入了隔离 `goal_scope`（决定 `delete_session` 是否同步清理全局槽）。
    has_custom_goal_scope: bool,
    /// P1-B：按控制面实例隔离的幂等双模式信箱（静默塞纸条 / 唤醒投递）。
    mailbox: Arc<crate::agent::mailbox::SessionMailbox>,
    /// P1-C：可演进存储端口（默认内存/本地文件系统，未来可平滑切换 PostgreSQL/S3）。
    storage_port: Arc<dyn pony_storage::storage_port::StoragePort>,
    /// P1-C：热会话内存 LRU 闲置换出缓存。
    session_cache: Arc<pony_storage::session_lru::SessionLruCache<String>>,
    /// P2-A：实例级实时 SSE/控制面事件总线（按会话重放 + 分级过滤广播）。
    event_bus: Arc<crate::agent::sse_adapter::ControlPlaneEventBus>,
    plugin_sidecars: Arc<pony_tools::plugin_host::PluginSidecarManager>,
    /// P1-1：按控制面实例隔离的会话级工具白/黑名单与角色预设注册表。
    session_policies: Arc<pony_tools::governed_executor::SessionPolicyRegistry>,
    /// 会话级模型选择的两态状态（`pending` / `last_used`），进程内、按 `session_id` 隔离。
    ///
    /// 为什么挂在控制面上：它是「这个会话当前该用哪个模型」的唯一真相源，
    /// 生命周期与控制面一致；放进程级全局单例会让多个控制面互相污染。
    model_selection: Arc<crate::agent::model_selection::SessionModelSelectionRegistry>,
    /// 实例级团队/子智能体编排注册表（与 `runtime.team_registry()` 共享同一 `Arc`）。
    team_registry: Arc<crate::agent::orchestration_registry::TeamRegistry>,
}

impl std::fmt::Debug for HostControlPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("HostControlPlane").finish_non_exhaustive() }
}

impl HostControlPlane {

    /// PA-095 #3：取本控制面事件持久化通道句柄（测试面：会话绑定路由）。
    #[cfg(test)]
    pub fn event_persist_channel(&self) -> Arc<crate::agent::turn_flow::EventPersistFn> {
        Arc::clone(&self.event_persist_channel)
    }

    /// PA-095 #3：取本控制面缓冲 flush 通道句柄（测试面：会话绑定路由）。
    #[cfg(test)]
    pub fn event_flush_channel(&self) -> Arc<crate::agent::turn_flow::EventFlushFn> {
        Arc::clone(&self.event_flush_channel)
    }

    /// 会话级模型选择注册表句柄（只读入口：返回 clone 的 `Arc`）。
    ///
    /// 调用方拿到共享句柄后自行 `set_pending` / `record_used` / `current`；
    /// 控制面只负责持有与生命周期，不代做解析决策（解析优先级见契约 §1）。
    pub fn model_selection_registry(
        &self,
    ) -> Arc<crate::agent::model_selection::SessionModelSelectionRegistry> {
        Arc::clone(&self.model_selection)
    }
}

pub struct HostControlPlaneBuilder {
    runtime: Option<AgentRuntime>,
    runtime_builder: Option<AgentRuntimeBuilder>,
    host_approval_resume: bool,
    execution_control: Option<ExecutionControlRegistry>,
    graph_runs: Option<GraphRunStore>,
    graph_runner: Option<GraphRunner>,
    graph_planner: Option<Box<dyn GraphPlanner>>,
    ask_dispatcher: Option<Arc<GovernedDispatcher>>,
    ask_store: Option<Arc<dyn crate::agent::ask_persistence::AskPersistenceStore>>,
    /// wave-60 C5：宽限期收口参数/监督者注入（缺省 2000/250 ms + 共享 registry）。
    stop_escalation: Option<Arc<crate::agent::stop_escalation::StopEscalation>>,
    goal_scope: Option<Arc<pony_storage::goal::GoalStoreScope>>,
    subagent_queue_config: Option<crate::agent::priority_queue::SubagentQueueConfig>,
    storage_port: Option<Arc<dyn pony_storage::storage_port::StoragePort>>,
    session_cache_config: Option<pony_storage::session_lru::SessionLruConfig>,
    load_local_plugins: bool,
    load_mcp_sources: bool,
    mcp_workspace_root: Option<std::path::PathBuf>,
    lease_store_path: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for HostControlPlaneBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("HostControlPlaneBuilder").finish_non_exhaustive() }
}

fn wire_session_event_channels(
    sessions_rwlock: &Arc<RwLock<SessionStore>>,
) -> (
    Arc<crate::agent::turn_flow::EventPersistFn>,
    Arc<crate::agent::turn_flow::EventFlushFn>,
) {
    let event_persist_channel: Arc<crate::agent::turn_flow::EventPersistFn>;
    let event_flush_channel: Arc<crate::agent::turn_flow::EventFlushFn>;
            let sessions = Arc::downgrade(sessions_rwlock);
            let buffer: Arc<std::sync::Mutex<event_buffer::EventBufferState>> =
                Arc::new(std::sync::Mutex::new(event_buffer::EventBufferState::default()));
            // PA-095 #2：persist 与 flush-requester 两个闭包共享同一缓冲与 store（Weak 防 Arc 循环引用）。
            let buffer_for_flush = Arc::clone(&buffer);
            let sessions_for_flush = Arc::downgrade(sessions_rwlock);
            let persist = move |session_id: &str,
                                turn_id: &str,
                                event: crate::agent::turn_event::TurnEvent,
                                is_terminal: bool| {
                // wave-acp-delegate C6.2：**产生时刻在入缓冲的这一刻取**——persist 由发射方
                // 同步调用，此刻即事件真实产生时间；落库时逐事件写入 `created_at_ms`。
                // B239：`in_flight` 幂等键保证两路并发 flush 不会重复提交同一批；
                // 缓冲锁只覆盖入队/快照，提交（sessions.write）在锁外。
                let produced_at_ms = now_event_ms();
                let key = (session_id.to_string(), turn_id.to_string());
                let kind = if is_terminal {
                    event_buffer::EventKind::Terminal
                } else if event.requires_checkpoint_flush() {
                    event_buffer::EventKind::Checkpoint
                } else {
                    event_buffer::EventKind::Delta
                };
                let mut next_batch = event_buffer::enqueue(
                    &buffer,
                    &key,
                    event,
                    produced_at_ms,
                    kind,
                );
                while let Some(batch) = next_batch {
                    let committed = batch.events.len();
                    let finalize = batch.finalize;
                    let batch_finalize = if finalize {
                        BatchFinalize::Terminal
                    } else {
                        BatchFinalize::Incremental
                    };
                    let success = match sessions.upgrade() {
                        Some(sessions_strong) => {
                            flush_events(&sessions_strong, &key.0, &key.1, batch.events, batch_finalize)
                        }
                        None => false,
                    };
                    next_batch = event_buffer::finish_commit(
                        &buffer,
                        &key,
                        committed,
                        if success {
                            event_buffer::CommitOutcome::Committed { finalize }
                        } else {
                            event_buffer::CommitOutcome::Failed
                        },
                    );
                }
            };
            // PA-095 #3：通道句柄保留在本控制面上（会话绑定路由用）。
            let persist_channel: Arc<crate::agent::turn_flow::EventPersistFn> = Arc::new(persist);
            crate::agent::turn_flow::register_event_persist(Arc::clone(&persist_channel));
            event_persist_channel = persist_channel;
            // PA-095 #2：会话级 flush 请求通道——append_turn 物化前确保该会话的
            // 缓冲事件已提交事件表。逐 key 提交成功才移除（commit 先于 clear）。
            // 用 try_write：append_turn 在生产路径于 sessions 写锁内被调用，
            // 阻塞式 write 会自锁死锁——锁忙时返回 Err（fail loud）而非挂死。
            //
            // wave-acp-delegate C6.1：本通道同时是**step 边界增量落盘**的执行体
            //（`turn_flow::flush_step_boundary_events` → 同一 drain-on-success 语义）。
            //
            // B239：**快照在缓冲锁内、提交在锁外**——锁内只克隆各键批次并标记
            // `in_flight`，提交期间不持有进程级缓冲锁；提交成功后再短临界区摘掉
            // 已提交前缀。快照/提交间隙新入队的事件保留在尾部，不会被吞。
            let flush_requester = move |session_id: &str| -> Result<usize, String> {
                let mut snapshots = event_buffer::drain(&buffer_for_flush, session_id);
                if snapshots.is_empty() {
                    return Ok(0);
                }
                let Some(sessions_strong) = sessions_for_flush.upgrade() else {
                    event_buffer::release_in_flight(
                        &buffer_for_flush,
                        snapshots.iter().map(|(key, _, _)| key),
                    );
                    return Ok(0);
                };
                let Ok(mut sessions) = sessions_strong.try_write() else {
                    event_buffer::release_in_flight(
                        &buffer_for_flush,
                        snapshots.iter().map(|(key, _, _)| key),
                    );
                    return Err(
                        "sessions write lock busy while flushing buffered events (called under lock?)"
                            .to_string(),
                    );
                };
                let mut committed = 0usize;
                let total = snapshots.len();
                for index in 0..total {
                    let key = snapshots[index].0.clone();
                    let events = std::mem::take(&mut snapshots[index].1);
                    let finalize = snapshots[index].2;
                    let len = events.len();
                    let success =
                        commit_event_batch(
                            &mut sessions,
                            &key.0,
                            &key.1,
                            events,
                            if finalize {
                                BatchFinalize::Terminal
                            } else {
                                BatchFinalize::Incremental
                            },
                        );
                    let mut tail = event_buffer::finish_commit(
                        &buffer_for_flush,
                        &key,
                        len,
                        if success {
                            event_buffer::CommitOutcome::Committed { finalize }
                        } else {
                            event_buffer::CommitOutcome::Failed
                        },
                    );
                    let mut key_ok = success;
                    if key_ok {
                        committed += len;
                        while let Some(next) = tail {
                            let nlen = next.events.len();
                            let nfin = next.finalize;
                            let ok = commit_event_batch(
                                &mut sessions, &key.0, &key.1, next.events,
                                if nfin { BatchFinalize::Terminal } else { BatchFinalize::Incremental },
                            );
                            tail = event_buffer::finish_commit(
                                &buffer_for_flush, &key, nlen,
                                if ok { event_buffer::CommitOutcome::Committed { finalize: nfin } } else { event_buffer::CommitOutcome::Failed },
                            );
                            if ok { committed += nlen; } else { key_ok = false; break; }
                        }
                    }
                    if !key_ok {
                        event_buffer::release_in_flight(
                            &buffer_for_flush,
                            snapshots.iter().skip(index + 1).map(|(key, _, _)| key),
                        );
                        return Err(format!(
                            "event flush failed for session={session_id} turn={} (buffer retained)",
                            key.1
                        ));
                    }
                }
                Ok(committed)
            };
            // PA-095 #3：flush 通道句柄同样保留（会话绑定路由用）。
            let flush_channel: Arc<crate::agent::turn_flow::EventFlushFn> =
                Arc::new(flush_requester);
            crate::agent::turn_flow::register_event_flush(Arc::clone(&flush_channel));
            event_flush_channel = flush_channel;
            // B1795831358054：显式注入到本控制面持有的 SessionStore 实例，消除 L2 对 L0 全局注册表的反向依赖。
            if let Ok(mut store_guard) = sessions_rwlock.write() {
                store_guard.set_event_channels(
                    Some(Arc::clone(&event_persist_channel)),
                    Some(Arc::clone(&event_flush_channel)),
                );
            }
    (event_persist_channel, event_flush_channel)
}

impl HostControlPlaneBuilder {
    pub fn new() -> Self {
        Self {
            runtime: None,
            runtime_builder: None,
            host_approval_resume: false,
            execution_control: None,
            graph_runs: None,
            graph_runner: None,
            graph_planner: None,
            ask_dispatcher: None,
            ask_store: None,
            stop_escalation: None,
            goal_scope: None,
            subagent_queue_config: None,
            storage_port: None,
            session_cache_config: None,
            load_local_plugins: false,
            load_mcp_sources: false,
            mcp_workspace_root: None,
            lease_store_path: None,
        }
    }

    pub fn desktop() -> Self {
        Self::new().graph_run_store(default_graph_run_store())
    }

    #[must_use] pub fn runtime(mut self, runtime: AgentRuntime) -> Self {
        self.runtime = Some(runtime);
        self.runtime_builder = None;
        self
    }

    #[must_use] pub fn runtime_builder(mut self, runtime_builder: AgentRuntimeBuilder) -> Self {
        self.runtime_builder = Some(runtime_builder);
        self.runtime = None;
        self
    }

    #[must_use]
    pub fn with_host_approval_resume(mut self) -> Self {
        self.host_approval_resume = true;
        self
    }

    #[must_use] pub fn execution_control(mut self, execution_control: ExecutionControlRegistry) -> Self {
        self.execution_control = Some(execution_control);
        self
    }

    #[must_use] pub fn graph_run_store(mut self, graph_runs: GraphRunStore) -> Self {
        self.graph_runs = Some(graph_runs);
        self
    }

    #[must_use] pub fn graph_runner(mut self, graph_runner: GraphRunner) -> Self {
        self.graph_runner = Some(graph_runner);
        self
    }

    #[must_use] pub fn graph_planner(mut self, graph_planner: Box<dyn GraphPlanner>) -> Self {
        self.graph_planner = Some(graph_planner);
        self
    }

    #[must_use] pub fn ask_dispatcher(mut self, ask_dispatcher: Arc<GovernedDispatcher>) -> Self {
        self.ask_dispatcher = Some(ask_dispatcher);
        self
    }

    /// ADR 0074: inject the durable Ask store. Left unset, the builder adopts the store opened by
    /// the runtime's SQLite session store (`SessionStore::new()`), so pending Asks are recovered
    /// from the same `sessions.db` after a restart.
    #[must_use] pub fn ask_store(
        mut self,
        ask_store: Arc<dyn crate::agent::ask_persistence::AskPersistenceStore>,
    ) -> Self {
        self.ask_store = Some(ask_store);
        self
    }

    /// wave-60 C5：注入宽限期收口监督者（测试用毫秒级小值；生产用缺省 2000/250 ms）。
    #[must_use] pub fn stop_escalation(
        mut self,
        stop_escalation: Arc<crate::agent::stop_escalation::StopEscalation>,
    ) -> Self {
        self.stop_escalation = Some(stop_escalation);
        self
    }

    /// P0-C：注入实例级 Goal 存储作用域。
    #[must_use] pub fn goal_scope(
        mut self,
        goal_scope: Arc<pony_storage::goal::GoalStoreScope>,
    ) -> Self {
        self.goal_scope = Some(goal_scope);
        self
    }

    /// P1-A：显式配置本控制面的有界优先级子代理队列（深度与等待超时）。
    #[must_use] pub fn subagent_queue_config(
        mut self,
        config: crate::agent::priority_queue::SubagentQueueConfig,
    ) -> Self {
        self.subagent_queue_config = Some(config);
        self
    }

    /// P1-1：启用生产默认有界优先级排队队列（深度 32、等待 30s），替代超限直接 `subagent_busy` 拒单。
    #[must_use] pub fn with_default_subagent_queue(mut self) -> Self {
        self.subagent_queue_config =
            Some(crate::agent::priority_queue::SubagentQueueConfig::production_default());
        self
    }

    /// P1-C：注入自定义可演进存储端口（本地文件系统 / 内存 / 未来 PostgreSQL+S3）。
    #[must_use] pub fn storage_port(
        mut self,
        storage_port: Arc<dyn pony_storage::storage_port::StoragePort>,
    ) -> Self {
        self.storage_port = Some(storage_port);
        self
    }

    /// P1-3：启用单机默认 SQLite 单写队列快照 + 本地内容寻址 Blob 存储（位于 `sessions.db` 同目录）。
    #[must_use] pub fn with_default_local_storage(mut self) -> Self {
        let base = pony_storage::sqlite_session::default_sqlite_path();
        let db_path = base.with_file_name("session-snapshots.db");
        let blob_dir = base.with_file_name("blobs");
        match pony_storage::storage_port::CompositeStoragePort::local_sqlite(&db_path, blob_dir) {
            Ok(port) => {
                self.storage_port = Some(Arc::new(port));
            }
            Err(error) => {
                tracing::warn!(
                    target: "control_plane",
                    path = %db_path.display(),
                    error = %error,
                    "[pony-agent] failed to open local sqlite storage port; falling back to in-memory"
                );
            }
        }
        self
    }

    pub fn build(self) -> HostControlPlane {
        let has_custom_goal_scope = self.goal_scope.is_some();
        let session_policies = Arc::new(pony_tools::governed_executor::SessionPolicyRegistry::new());
        let runtime_builder = if self.host_approval_resume && self.runtime.is_none() {
            Some(
                self.runtime_builder
                    .unwrap_or_default()
                    .host_approval_resume(true),
            )
        } else {
            self.runtime_builder
        };
        let (cooldown_registry, subagent_scope, cancel_tree, agent_state_tracker, goal_scope, mut runtime) =
            agent_state_commands::build_p0_infra_and_runtime(
                self.runtime,
                runtime_builder,
                self.goal_scope,
                self.subagent_queue_config,
                Arc::clone(&session_policies),
                self.lease_store_path,
            );
        let capability_registry = runtime.capability_registry_handle();
        let sessions_rwlock = runtime.sessions_handle();
        // PA-091：注册事件持久化通道（缓冲 + turn 终态 flush）。
        // 闭包按 (session_id, turn_id) 累积事件，终态（completed/failed/cancelled）时经
        // SessionStore.persist_events 与快照同事务落盘；失败只记日志（contained）。
        // 审核 P1：key 用 (session_id, turn_id) 而非仅 turn_id——同一 control plane
        // 可并发处理不同 session 的同名 turn_id，仅按 turn_id 索引会跨 session 串数据。
        // PA-095 #3：通道句柄提升到外层作用域挂到 HostControlPlane 上
        // （会话绑定路由的测试面入口）。块内无条件唯一赋值，延迟初始化即可，
        // 无需 Option 支架与不可达的 expect 失败路径。
        let (event_persist_channel, event_flush_channel) = wire_session_event_channels(&sessions_rwlock);
        // The graph run store and the governed ask dispatcher are shared with the runtime so the
        // Ask control surface (`ask_answer` / `graph_resume_ask`) hits the exact pending-request
        // store and run bindings the runtime's turn loop persists (design.md Decision 5, P1-1).
        let graph_runs = Arc::new(Mutex::new(
            self.graph_runs.unwrap_or_default(),
        ));
        runtime.set_graph_run_store(Arc::clone(&graph_runs));
        // 会话级模型选择：宿主面写、runtime 读，必须是同一个 `Arc`，否则「切了模型不生效」。
        // 先在此建句柄并注入 runtime，再把它交给 `HostControlPlane`（构造字面量里复用同一份）。
        let model_selection = Arc::new(
            crate::agent::model_selection::SessionModelSelectionRegistry::new(),
        );
        runtime.set_model_selection_registry(Arc::clone(&model_selection));
        let ask_dispatcher = self.ask_dispatcher.or_else(|| runtime.governed_dispatcher()).unwrap_or_else(default_ask_dispatcher);
        // ADR 0074: one durable Ask store shared by the host surface and the dispatcher, so an Ask
        // created during a turn is persisted (version + nonce included) and recoverable after a
        // restart. Without a SQLite session store (in-memory/file test backends) the dispatcher
        // mirror is the only source and the host reports "not persisted" rather than pretending.
        let ask_store = self.ask_store.or_else(|| {
            sessions_rwlock
                .read()
                .unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                    e.into_inner()
                })
                .ask_store()
        });
        if let Some(store) = ask_store.as_ref() {
            ask_dispatcher.set_ask_store(Arc::clone(store));
        }
        let execution_control = self
            .execution_control
            .unwrap_or_default();
        let team_registry = Arc::clone(runtime.team_registry());
        let plane = HostControlPlane {
            runtime: RwLock::new(runtime),
            sessions_rwlock,
            execution_control: execution_control.clone(),
            graph_runs,
            graph_runner: self.graph_runner.unwrap_or_default(),
            graph_planner: self.graph_planner.unwrap_or_else(|| Box::new(DefaultGraphPlanner)),
            capability_registry,
            frontend_diagnostics: FrontendDiagnosticsStore::new(default_frontend_diagnostics_sqlite_path()),
            ask_dispatcher: Arc::clone(&ask_dispatcher),
            ask_store,
            // PA-095 #3：块内必然赋值（通道注册无条件执行）。
            event_persist_channel,
            event_flush_channel,
            turn_event_sinks: Mutex::new(HashMap::new()),
            stop_escalation: agent_state_commands::resolve_stop_escalation(self.stop_escalation, &execution_control),
            cooldown_registry,
            subagent_scope,
            cancel_tree,
            agent_state_tracker,
            goal_scope,
            has_custom_goal_scope,
            mailbox: Arc::new(crate::agent::mailbox::SessionMailbox::new()),
            storage_port: agent_state_commands::resolve_storage_port(self.storage_port),
            session_cache: agent_state_commands::resolve_session_cache(self.session_cache_config),
            event_bus: Arc::new(crate::agent::sse_adapter::ControlPlaneEventBus::new()),
            plugin_sidecars: agent_state_commands::init_plugin_sidecars(self.load_local_plugins.then(pony_tools::plugin_host::bundle::PluginRegistry::default_local), &ask_dispatcher),
            session_policies,
            model_selection,
            team_registry,
        };
        if self.load_mcp_sources {
            let ws = self.mcp_workspace_root.map(|p| p.display().to_string());
            let s = plane.load_mcp_sources(ws);
            tracing::info!(target: "control_plane", workspace_root = %s.workspace_root, servers = s.servers.len(), diagnostics = s.diagnostics.len(), "[pony-agent] MCP sources initialized");
        }
        plane
    }
}



impl Default for HostControlPlaneBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// wave-acp-delegate C6.1/C6.2：控制面事件缓冲项——事件本体 + **真实产生时刻**。
///
/// 缓冲项的 `produced_at_ms` 在 `persist` 闭包入口（= 发射方同步调用点）取值，
/// 落库时逐事件写入 `turn_events.created_at_ms`；旧记录/无时间戳的批回落批首时间。
#[derive(Clone, Debug)]
pub(crate) struct BufferedTurnEvent {
    pub event: crate::agent::turn_event::TurnEvent,
    pub produced_at_ms: u64,
}


/// 当前时刻（Unix ms），用作事件产生时刻与旧批回落时间。
#[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "受控数值转换及契约签名在领域边界内安全")]
pub(crate) fn now_event_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 批次收口类别（枚举替代 bool：`fn_params_excessive_bools` 是 0 容忍口径）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchFinalize {
    Incremental,
    Terminal,
}

/// PA-095 #2：单批事件提交核心（调用方已持 sessions 写锁）——persist 成功后
/// 同步水位；返回是否提交成功。
fn commit_event_batch(
    sessions: &mut crate::agent::session::SessionStore,
    session_id: &str,
    turn_id: &str,
    batch: Vec<BufferedTurnEvent>,
    finalize: BatchFinalize,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    if session_id.is_empty() {
        pony_observability::otel::log::emit_diagnostic_line(&format!("[pony-agent][runtime] event flush skipped: missing session_id turn={turn_id}"));
        return false;
    }
    // PA-095 #3（实施后审核 P1）：无事件后端（Memory/File）——事件无处可落，
    // "失败保留可重试"会变成不可满足的永久滞留（逐 turn 无界累积 + O(N) 重扫）。
    // 显式清除缓冲（contained 丢弃语义，与改造前行为对齐），仅记可观测日志。
    if !sessions.supports_turn_events() {
        pony_observability::otel::log::emit_diagnostic_line(&format!(
            "[pony-agent][runtime] event flush dropped: backend without event support session={session_id} turn={turn_id} events={}",
            batch.len()
        ));
        return true;
    }
    let branch_id = sessions
        .session_active_branch_id(session_id)
        .unwrap_or_else(|| "main".to_string());
    let (events, event_times_ms): (
        Vec<crate::agent::turn_event::TurnEvent>,
        Vec<u64>,
    ) = batch
        .into_iter()
        .map(|entry| (strip_protocol_from_persisted_event(entry.event), entry.produced_at_ms))
        .unzip();
    if !sessions.persist_events_with_times(
        session_id,
        turn_id,
        &branch_id,
        events.clone(),
        event_times_ms,
    ) {
        pony_observability::otel::log::emit_diagnostic_line(&format!(
            "[pony-agent][runtime] event flush failed: session={session_id} turn={turn_id} events={} first_type={}",
            events.len(),
            events
                .first()
                .map_or("none", pony_protocol::turn_event::TurnEvent::type_name)
        ));
        return false;
    }
    // PA-093：水位同步 + 节点引用化升级（幂等；失败只记日志）。
    //
    // B239：只在**终态批**提交成功后 finalize 一次——调用点是本轮 `append_turn`
    // 之前的终态 flush（或终态事件尚未提交时的 drain）。step 边界增量 flush 若也
    // finalize，会把上一轮节点的事件区间在第一个 hop 处提前冻结。
    if finalize == BatchFinalize::Terminal {
        sessions.finalize_event_watermark(session_id, turn_id);
    }
    // PA-095 #7（实施后审核 P2）：把本 turn 的 observation 引用附加到内存
    // trace 缓存行——异步 trace worker 整行 REPLACE 时带上引用，防止覆盖掉
    // flush 同事务回填的 ref。
    sessions.attach_observation_refs_to_turn_trace(session_id, turn_id);
    true
}

/// PA-091：事件缓冲 flush（与快照同事务由 SessionStore.persist_events 保证）。
/// 失败只记日志（contained，不阻断流）；session_id 缺失时丢弃并告警。
/// PA-095 #2：返回 persist 是否成功——调用方据此决定是否清空缓冲
/// （commit 先于 clear 的原子序保证；失败保留缓冲可重试）。
///
/// wave-acp-delegate C6.1/C6.2：入参是**带产生时刻**的缓冲项；终态 flush 与
/// step 边界增量 flush 共用本入口（同一 drain-on-success 语义）。
fn flush_events(
    sessions: &Arc<RwLock<crate::agent::session::SessionStore>>,
    session_id: &str,
    turn_id: &str,
    batch: Vec<BufferedTurnEvent>,
    finalize: BatchFinalize,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    // wave-interrupted-turn-resume RC3/C5（L3-C H2）：**落库边界**清洗。
    //
    // 解析层 `sanitize_dsml_protocol_text` 的语义（含 `［工具调用］` 占位）是给**展示**用的，
    // 不能改（`tui_session_resilience_chunk_split.rs` / `tui_session_resilience_acceptance.rs`
    // 钉住该断言）。但事件是持久化真源（→ `normalized_messages` / 折叠历史 / 续跑上下文），
    // 因此在此处把 assistant 正文的协议文本按持久化口径整块剥离：事件里不留占位符与残片。

    // PA-095 #3：阻塞式写锁（基线语义）——终态内联 flush 与 trace 持久化
    // worker 的毫秒级锁竞争等待即可；同线程自锁面已由 emit_global_event 改
    // 仅入缓冲（history 命令路径）结构性消除，此处不再需要 try_write。
    if finalize == BatchFinalize::Incremental {
        let Ok(mut sessions) = sessions.try_write() else {
            return false;
        };
        return commit_event_batch(&mut sessions, session_id, turn_id, batch, finalize);
    }
    let mut sessions = sessions.write().unwrap_or_else(|e| {
        tracing::warn!(target: "control_plane", error = %e, "[pony-agent][runtime] sessions lock poisoned");
        e.into_inner()
    });
    commit_event_batch(&mut sessions, session_id, turn_id, batch, finalize)
}

/// RC3/C5（落库边界）：把事件里的 assistant 正文换成**持久化口径**（整块丢弃协议文本、
/// 不注入占位符）。只动 `text` / `reasoning_content` 载荷，事件类型与字段形状不变。
fn strip_protocol_from_persisted_event(
    mut event: crate::agent::turn_event::TurnEvent,
) -> crate::agent::turn_event::TurnEvent {
    use crate::agent::turn_event::TurnEvent;
    match &mut event {
        TurnEvent::AssistantChunk { text, .. } => {
            *text = crate::agent::provider::strip_dsml_protocol_text(text);
        }
        TurnEvent::AssistantMessage {
            text,
            reasoning_content,
            ..
        } => {
            *text = crate::agent::provider::strip_dsml_protocol_text(text);
            if let Some(reasoning) = reasoning_content.as_mut() {
                *reasoning = crate::agent::provider::strip_dsml_protocol_text(reasoning);
            }
        }
        _ => {}
    }
    event
}

#[derive(Debug)] pub struct DesktopHostPreset;

impl DesktopHostPreset {
    pub fn builder() -> HostControlPlaneBuilder {
        HostControlPlaneBuilder::desktop()
    }

    pub fn build() -> HostControlPlane {
        Self::builder().build()
    }
}

/// wave-65 C3：宿主侧待决审批的 wire 投影（字段集合冻结于契约 §2 C3）。
///
/// **绝不**包含 `nonce` / `finalArgsDigest` / `policyDigest`：前两者是 CAS 凭据，第三个是策略
/// 内部摘要 —— 宿主面板只需要「能不能批准、批准的是什么」，不需要这些内部事实（INV-3）。
fn approval_pending_projection(
    request: &crate::agent::tool_runtime::PendingControlRequest,
) -> serde_json::Value {
    let option_labels: Vec<String> = request
        .options
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.get("label").and_then(serde_json::Value::as_str).map(str::to_string))
                        .or_else(|| v.get("id").and_then(serde_json::Value::as_str).map(str::to_string))
                })
                .collect()
        })
        .unwrap_or_default();
    let decision_summary = pony_protocol::attention::DecisionSummary::for_approval(
        &request.descriptor_id,
        request.prompt.as_deref().unwrap_or(""),
        &option_labels,
    );
    serde_json::json!({
        "requestId": request.request_id,
        "version": request.version,
        "requestKind": "approval",
        "attentionTier": pony_protocol::attention::EventAttentionTier::Decision,
        "decisionSummary": decision_summary,
        "sessionId": request.session_id,
        "runId": request.run_id,
        "turnId": request.turn_id,
        "callId": request.call_id,
        "descriptorId": request.descriptor_id,
        "prompt": request.prompt,
        "options": request.options,
        "expiresAtMs": request.expires_at_ms,
    })
}

/// ISSUE-20261111-001 / 去墙钟：待决审批是否**仍可列出**（唯一判据，纯函数便于单测）。
///
/// 判定：只要请求种类为 `Approval` 且状态仍是 `Pending`，即代表该审批仍在等待人类决议，必须向宿主列出。
/// 消除过度过滤（不再将非路径审批排除），防止前端/TUI 在 500ms 轮询对账中将其误判为 stale 并误报过期收口。
/// **不再带墙钟判据**：审批的 CAS（`can_consume`）不受 `expires_at_ms` 约束，过期时间只是惰性留痕。
/// `now_ms` 保留在签名里只为与既有调用点/单测同形，**不参与**判定。
pub(crate) fn approval_is_listable(
    request: &PendingControlRequest,
    _now_ms: u64,
) -> bool {
    request.state == PendingControlRequestState::Pending
        && request.request_kind == PendingControlRequestKind::Approval
}

impl HostControlPlane {
    pub fn new() -> Self {
        DesktopHostPreset::build()
    }

    pub fn builder() -> HostControlPlaneBuilder {
        DesktopHostPreset::builder()
    }

    pub fn with_runtime(runtime: AgentRuntime) -> Self {
        HostControlPlaneBuilder::new().runtime(runtime).build()
    }

    // ── wave-65 C3：审批（`Approval`）宿主面 ───────────────────────────────────────────────
    //
    // 契约：.dev-team/contract-matrix-approval-resume.md §2 C3。审批请求**只存在于** dispatcher
    // 的进程内 CAS store（`ask_dispatcher.pending_requests()`）；宿主投影刻意**不含** `nonce`
    // （INV-3：CAS 四元组由宿主内部持有，绝不下发）。

    /// 列出某会话内**待决**的审批请求（投影 `{requestId,version,requestKind:"approval",
    /// sessionId,runId,turnId,callId,descriptorId,prompt,options,expiresAtMs}`，**不含 nonce**）。
    ///
    /// 作用域强制（fail-closed）：空/空白 `session_id` 一律返回空数组并打一条日志 —— 无作用域的
    /// 列举会把别的会话的 `requestId`/`version` 泄漏给当前面板。
    /// **不再做过期过滤**：审批去墙钟后 `expires_at_ms` 只是留痕，判据见 `approval_is_listable`。
    pub fn list_pending_approvals(&self, session_id: &str) -> serde_json::Value {
        let scope = session_id.trim();
        if scope.is_empty() {
            eprintln!(
                "[pony-agent] approval_list_pending: approval_scope_required (unscoped listing is \
                 fail-closed)"
            );
            return serde_json::Value::Array(Vec::new());
        }
        // 时钟走 dispatcher 注入的 `RuntimeClock`（与 TTL 判定同源，便于测试注入）。
        let now_ms = self.ask_dispatcher.clock().now_ms();
        serde_json::Value::Array(
            self.ask_dispatcher
                .pending_requests()
                .into_iter()
                .filter(|request| {
                    request.session_id.as_deref() == Some(scope)
                        && approval_is_listable(request, now_ms)
                })
                .map(|request| approval_pending_projection(&request))
                .collect(),
        )
    }

    /// 拒绝（取消）一条审批请求：`ControlRequestAuthorization::for_request` +
    /// `dispatcher.cancel_control_request` ⇒ 状态转 `Cancelled`。
    ///
    /// **kind 闸门（R2，fail-closed）**：只允许取消 `Approval`。Ask 有自己的作用域取消面
    /// （`cancel_ask_in_session`，带持久化 store 的 CAS 与落地语义），经审批面取消会绕开那些约束。
    /// 与 [`Self::approve_control_request`] 同构（同一 CAS 闸门），区别只在目标终态：
    /// 取消后同一 `(request_id, version)` 既不能再批准也不能再取消（INV-4）。
    pub fn cancel_approval_request(
        &self,
        request_id: &str,
        expected_version: u64,
    ) -> Result<serde_json::Value, String> {
        let pending = self
            .ask_dispatcher
            .pending_request(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        if pending.request_kind != PendingControlRequestKind::Approval {
            return Err(format!(
                "approval_kind_mismatch: control request `{request_id}` is not an approval; \
                 refusing to cancel it through the approval surface"
            ));
        }
        self::ask_plan_commands::require_current_version(&pending, expected_version)?;
        let authorization = ControlRequestAuthorization::for_request(&pending, None);
        let cancelled = self
            .ask_dispatcher
            .cancel_control_request(request_id, &authorization)?;
        serde_json::to_value(&cancelled)
            .map_err(|error| format!("failed to serialize cancel result: {error}"))
    }

    /// 当前 workspace root（PA-078 附件导入/前端获取根路径；PA-079 注册表落地后改由
    /// 会话 `workspace_id` 解析，此处保留为默认回退）。
    /// 优先读注册表 default（`sessions.resolve_workspace_root(None)`），失败才回退
    /// `compute_default_workspace_root()`（dirs 失败再回退 cwd）；既有 default 登记永不迁移。
    pub fn get_workspace_root(&self) -> String {
        // 毒锁恢复（与本文件其他 sessions 读取点一致）：poison 时取内部 guard 继续读注册表。
        let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        if let Ok(root) = sessions.resolve_workspace_root(None) {
            return root;
        }
        drop(sessions);
        // 注册表未初始化：保留 runtime 显式 root（builder 注入）作为次级回退，
        // 否则走 compute_default（与 ToolRouter::new() 默认一致）。
        {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            if let Some(value) = runtime.workspace_root() {
                return value.to_string();
            }
        }
        default_workspace_root()
    }

    /// 附件导入（PA-078/PA-079）：base64 解码后由 `attachment_import` 写入受控导入目录。
    /// 目标 root 由 `workspace_id` 经注册表解析（缺省 → 默认 workspace root）；未注册 id → 错误。
    pub fn import_attachment(
        &self,
        name: &str,
        bytes_b64: &str,
        _mime_type: &str,
        workspace_id: Option<&str>,
        root_override: Option<&str>,
        _import_dir_override: Option<&str>,
    ) -> Result<crate::agent::attachment_import::ImportAttachmentResult, String> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(bytes_b64.trim())
            .map_err(|error| format!("[import_attachment_failed] base64 解码失败：{error}"))?;

        let workspace_root = match root_override {
            Some(value) if !value.trim().is_empty() => std::path::PathBuf::from(value),
            _ => {
                let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                    e.into_inner()
                });
                std::path::PathBuf::from(sessions.resolve_workspace_root(workspace_id)?)
            }
        };
        crate::agent::attachment_import::import_attachment_bytes(name, &bytes, &workspace_root)
    }

    /// 桌面端零拷贝路径导入：直接由宿主按路径复制到受控导入目录并返回前端构造
    /// `PendingAttachment` 所需的最小载荷（二进制文档零字节回传 IPC；图片附带 sniffed dataUrl；
    /// 文本文件附带截断至 64 KiB 的 UTF-8 内容）。
    pub fn import_attachment_from_path(
        &self,
        src_path: &str,
        workspace_id: Option<&str>,
    ) -> Result<ImportedPathAttachmentInfo, String> {
        use base64::Engine;

        const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
        const MAX_TEXT_BYTES: u64 = 1 * 1024 * 1024;
        const MAX_DOCUMENT_BYTES: u64 = 20 * 1024 * 1024;
        const TEXT_INJECT_MAX_BYTES: usize = 64 * 1024;

        let trimmed = src_path.trim();
        if trimmed.is_empty() {
            return Err("[import_attachment_failed] 源路径不能为空".into());
        }
        let src = std::path::Path::new(trimmed);
        let name = src
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "[import_attachment_invalid_name] 无法解析源文件名".to_string())?
            .to_string();

        let ext = std::path::Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        let (route, max_bytes, default_mime): (&str, u64, &str) = match ext.as_str() {
            "png" => ("image", MAX_IMAGE_BYTES, "image/png"),
            "jpg" | "jpeg" => ("image", MAX_IMAGE_BYTES, "image/jpeg"),
            "webp" => ("image", MAX_IMAGE_BYTES, "image/webp"),
            "gif" => ("image", MAX_IMAGE_BYTES, "image/gif"),
            "md" | "txt" | "ts" | "tsx" | "js" | "py" | "rs" | "vue" | "css" | "html" | "csv" => {
                ("text", MAX_TEXT_BYTES, "text/plain")
            }
            "json" => ("text", MAX_TEXT_BYTES, "application/json"),
            "pdf" => ("document", MAX_DOCUMENT_BYTES, "application/pdf"),
            "docx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            "pptx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ),
            "xlsx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            _ => {
                return Err(format!(
                    "[import_attachment_unsupported_type] 暂不支持该文件类型：{name}"
                ));
            }
        };

        // 图片魔数预检：先于拷贝拒绝对符号链接的读取并校验前 12 字节，避免非法文件污染/覆盖 `.tmp/imports/`。
        let pre_sniffed_image_mime: Option<&'static str> = if route == "image" {
            use std::io::Read;
            let src_meta = std::fs::symlink_metadata(src)
                .map_err(|error| format!("[import_attachment_failed] 无法读取源文件：{error}"))?;
            if src_meta.file_type().is_symlink() {
                return Err("[import_attachment_failed] 不支持导入符号链接".into());
            }
            if !src_meta.is_file() {
                return Err("[import_attachment_failed] 源路径不是常规文件".into());
            }
            let mut header = [0u8; 12];
            let mut file = std::fs::File::open(src)
                .map_err(|error| format!("[import_attachment_failed] 无法读取源文件：{error}"))?;
            let n = file
                .read(&mut header)
                .map_err(|error| format!("[import_attachment_failed] 读取文件头失败：{error}"))?;
            let slice = &header[..n];
            let sniffed = if slice.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                Some("image/png")
            } else if slice.starts_with(&[0xFF, 0xD8, 0xFF]) {
                Some("image/jpeg")
            } else if slice.len() >= 12 && &slice[0..4] == b"RIFF" && &slice[8..12] == b"WEBP" {
                Some("image/webp")
            } else if slice.starts_with(b"GIF8") {
                Some("image/gif")
            } else {
                None
            };
            Some(sniffed.ok_or_else(|| format!("[import_attachment_failed] 无效图片文件：{name}"))?)
        } else {
            None
        };

        let workspace_root = {
            let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            std::path::PathBuf::from(sessions.resolve_workspace_root(workspace_id)?)
        };

        let imported = crate::agent::attachment_import::import_attachment_from_path(
            src,
            &workspace_root,
            max_bytes,
        )?;
        let size_bytes = std::fs::metadata(&imported.path)
            .map_err(|error| format!("[import_attachment_failed] 无法读取目标文件元数据：{error}"))?
            .len();

        let mut mime_type = default_mime.to_string();
        let mut data_url: Option<String> = None;
        let mut content: Option<String> = None;
        let mut truncated = false;

        match route {
            "image" => {
                let bytes = std::fs::read(&imported.path).map_err(|error| {
                    format!("[import_attachment_failed] 读取导入图片失败：{error}")
                })?;
                if let Some(sniffed) = pre_sniffed_image_mime {
                    mime_type = sniffed.to_string();
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                data_url = Some(format!("data:{mime_type};base64,{b64}"));
            }
            "text" => {
                let bytes = std::fs::read(&imported.path).map_err(|error| {
                    format!("[import_attachment_failed] 读取导入文本失败：{error}")
                })?;
                let decoded = String::from_utf8_lossy(&bytes);
                if decoded.len() > TEXT_INJECT_MAX_BYTES {
                    let mut end = TEXT_INJECT_MAX_BYTES;
                    while end > 0 && !decoded.is_char_boundary(end) {
                        end -= 1;
                    }
                    content = Some(decoded[..end].to_string());
                    truncated = true;
                } else {
                    content = Some(decoded.into_owned());
                }
            }
            _ => {}
        }

        Ok(ImportedPathAttachmentInfo {
            path: imported.path,
            relative_path: imported.relative_path,
            name,
            size_bytes,
            mime_type,
            route: route.to_string(),
            data_url,
            content,
            truncated,
        })
    }

    pub fn health_snapshot(&self) -> HostHealthSnapshot {
        let runtime = self.runtime.read().expect("runtime lock poisoned");

        HostHealthSnapshot {
            app_name: "Pony Agent".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            runtime: runtime.name().to_string(),
            graph_engine: runtime.graph_engine().to_string(),
            graph_contract_version: runtime.graph_contract_version().to_string(),
        }
    }

    pub fn run_turn(&self, command: RunTurnCommand) -> TurnResult {
        let runtime = self.runtime.read().expect("runtime lock poisoned");
        // PA-095 #3：入口返回前补提交缓冲事件（终态发射时 sessions 锁可能被
        // trace 持久化 worker 占用而被 try_write 保留；此时锁已释放）。
        let session_id_for_flush = command
            .input
            .session_id
            .clone()
            .unwrap_or_else(|| crate::agent::session::DEFAULT_SESSION_ID.to_string());
        let state_guard = self.begin_tracked_session(&session_id_for_flush, "run_turn");
        // ADR 0074: a new user message supersedes the session's still-pending Ask — conversation
        // order, not the wall clock, is the staleness signal. Runs before the turn so the message
        // that makes the old question moot is the one that retires it.
        self.note_user_message_entry(&command.input);
        let result = runtime.run_turn(command.input);
        drop(runtime);
        let _ = crate::agent::turn_flow::flush_session_buffered_events(&session_id_for_flush);
        state_guard.finish_from_turn_phase(&result.phase, result.fallback_reason.clone());
        result
    }

    /// PA-095 #3：事件流读面（宿主/对拍测试用）——带契约校验的已落盘事件。
    pub fn load_turn_events_checked(
        &self,
        session_id: &str,
        up_to_seq: Option<u64>,
    ) -> Result<Vec<(u64, String, crate::agent::turn_event::TurnEvent)>, String> {
        self.sessions_rwlock
            .read()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .load_turn_events_checked(session_id, up_to_seq)
    }

    pub fn start_graph_run(
        &self,
        command: StartGraphRunCommand,
    ) -> Result<GraphRunTurnResponse, String> {
        let goal = command.goal.trim();
        if goal.is_empty() {
            return Err("Goal is empty.".to_string());
        }

        let run_id = command
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()).map_or_else(next_graph_run_id, str::to_string);

        let run = {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            runtime.start_graph_run(
                run_id.clone(),
                goal.to_string(),
                command.input.session_id.as_deref(),
            )
        };

        {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            if graph_runs.load_run(&run_id).is_some() {
                return Err(format!("Graph run `{run_id}` already exists."));
            }
            self.graph_runner.start_run(&mut graph_runs, run);
        }

        self.advance_graph_run(run_id, command.input)
    }

    pub fn continue_graph_run(
        &self,
        command: ContinueGraphRunCommand,
    ) -> Result<GraphRunTurnResponse, String> {
        let input = {
            let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let run = graph_runs
                .load_run(&command.run_id)
                .ok_or_else(|| format!("Graph run `{}` not found.", command.run_id))?;
            if matches!(
                run.phase,
                crate::agent::graph::GraphRunPhase::Completed
                    | crate::agent::graph::GraphRunPhase::Failed
                    | crate::agent::graph::GraphRunPhase::Cancelled
            ) {
                return Err(format!(
                    "Graph run `{}` is already terminal and cannot continue.",
                    command.run_id
                ));
            }

            let mut input = command.input;
            match (run.session_id.as_deref(), input.session_id.as_deref()) {
                (Some(expected), Some(actual)) if expected != actual => {
                    return Err(format!(
                        "Graph run `{}` is bound to session `{expected}`, but received `{actual}`.",
                        command.run_id
                    ));
                }
                (Some(expected), None) => {
                    input.session_id = Some(expected.to_string());
                }
                _ => {}
            }
            input
        };

        self.advance_graph_run(command.run_id, input)
    }

    pub fn resume_graph_run(
        &self,
        command: ResumeGraphRunCommand,
    ) -> Result<GraphRunTurnResponse, String> {
        let input = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let lifecycle = self
                .graph_runner
                .resume_run(
                    &mut graph_runs,
                    &command.run_id,
                    "Graph run resumed and ready for the next turn.",
                )
                .ok_or_else(|| format!("Graph run `{}` is not resumable.", command.run_id))?;
            let mut input = command.input;
            match (
                lifecycle.run.session_id.as_deref(),
                input.session_id.as_deref(),
            ) {
                (Some(expected), Some(actual)) if expected != actual => {
                    return Err(format!(
                        "Graph run `{}` is bound to session `{expected}`, but received `{actual}`.",
                        command.run_id
                    ));
                }
                (Some(expected), None) => {
                    input.session_id = Some(expected.to_string());
                }
                _ => {}
            }
            if let Some(evidence) = Self::build_graph_run_command_boundary_evidence(
                "resume_graph_run_stream",
                "run_resume",
                CanonicalGraphRunEventType::RunUpdated.as_str(),
                "control_plane.resume_graph_run",
                &lifecycle.run,
                "Graph run resume requested and ready to re-enter turn execution.",
            ) {
                let _ = self.graph_runner.record_control_boundary_evidence(
                    &mut graph_runs,
                    &command.run_id,
                    evidence,
                );
            }
            input
        };

        self.advance_graph_run(command.run_id, input)
    }

    pub fn prepare_start_graph_run_stream(
        &self,
        command: StartGraphRunStreamCommand,
    ) -> Result<(GraphRunStreamStartResponse, PreparedGraphRunStream), String> {
        let goal = command.goal.trim();
        if goal.is_empty() {
            return Err("Goal is empty.".to_string());
        }

        let run_id = command
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()).map_or_else(next_graph_run_id, str::to_string);

        let run = {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            runtime.start_graph_run(
                run_id.clone(),
                goal.to_string(),
                command.input.session_id.as_deref(),
            )
        };

        {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            if graph_runs.load_run(&run_id).is_some() {
                return Err(format!("Graph run `{run_id}` already exists."));
            }
            self.graph_runner.start_run(&mut graph_runs, run);
        }

        self.begin_graph_run_stream(run_id, command.turn_id, command.input, None)
    }

    pub fn prepare_continue_graph_run_stream(
        &self,
        command: ContinueGraphRunStreamCommand,
    ) -> Result<(GraphRunStreamStartResponse, PreparedGraphRunStream), String> {
        let input = {
            let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let run = graph_runs
                .load_run(&command.run_id)
                .ok_or_else(|| format!("Graph run `{}` not found.", command.run_id))?;
            if matches!(
                run.phase,
                crate::agent::graph::GraphRunPhase::Completed
                    | crate::agent::graph::GraphRunPhase::Failed
                    | crate::agent::graph::GraphRunPhase::Cancelled
            ) {
                return Err(format!(
                    "Graph run `{}` is already terminal and cannot continue.",
                    command.run_id
                ));
            }
            if run.active_turn_id.is_some() {
                return Err(format!(
                    "Graph run `{}` already has an active turn and cannot continue.",
                    command.run_id
                ));
            }

            let mut input = command.input;
            match (run.session_id.as_deref(), input.session_id.as_deref()) {
                (Some(expected), Some(actual)) if expected != actual => {
                    return Err(format!(
                        "Graph run `{}` is bound to session `{expected}`, but received `{actual}`.",
                        command.run_id
                    ));
                }
                (Some(expected), None) => {
                    input.session_id = Some(expected.to_string());
                }
                _ => {}
            }
            input
        };

        self.begin_graph_run_stream(command.run_id, command.turn_id, input, None)
    }

    pub fn prepare_resume_graph_run_stream(
        &self,
        command: ResumeGraphRunStreamCommand,
    ) -> Result<(GraphRunStreamStartResponse, PreparedGraphRunStream), String> {
        let (input, control_boundary_evidence) = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let lifecycle = self
                .graph_runner
                .resume_run(
                    &mut graph_runs,
                    &command.run_id,
                    "Graph run resumed and ready for the next turn.",
                )
                .ok_or_else(|| format!("Graph run `{}` is not resumable.", command.run_id))?;
            let mut input = command.input;
            match (
                lifecycle.run.session_id.as_deref(),
                input.session_id.as_deref(),
            ) {
                (Some(expected), Some(actual)) if expected != actual => {
                    return Err(format!(
                        "Graph run `{}` is bound to session `{expected}`, but received `{actual}`.",
                        command.run_id
                    ));
                }
                (Some(expected), None) => {
                    input.session_id = Some(expected.to_string());
                }
                _ => {}
            }
            let evidence = Self::build_graph_run_command_boundary_evidence(
                "resume_graph_run_stream",
                "run_resume",
                CanonicalGraphRunEventType::RunUpdated.as_str(),
                "control_plane.prepare_resume_graph_run_stream",
                &lifecycle.run,
                "Graph run resume requested and ready to re-enter streamed turn execution.",
            );
            if let Some(item) = evidence.as_ref() {
                let _ = self.graph_runner.record_control_boundary_evidence(
                    &mut graph_runs,
                    &command.run_id,
                    item.clone(),
                );
            }
            (input, evidence)
        };

        self.begin_graph_run_stream(
            command.run_id,
            command.turn_id,
            input,
            control_boundary_evidence,
        )
    }

    pub fn execute_graph_run_stream<S: TurnEventSink>(
        &self,
        sink: &S,
        mut prepared: PreparedGraphRunStream,
    ) -> Result<GraphRunTurnResponse, String> {
        // T7：本 run 的授权事实来自原始输入，续轮必须继承它（不能丢成 None）。
        let inherited_authorization_mode = prepared.input.tool_authorization_mode.clone();
        let inherited_workspace_mode = prepared.input.workspace_mode.clone();
        let mut state = goal_round_loop::ContinuationState::new();
        loop {
            let response = self.execute_tracked_graph_run_stream_step(sink, prepared)?;
            let pending_session = response.run.session_id.clone();
            // 判据真值源唯一：见 `goal_round_loop` 模块头注释（O2）。
            match goal_round_loop::after_goal_round(
                &response,
                &mut state,
                inherited_authorization_mode.as_deref(),
                inherited_workspace_mode.as_deref(),
                move || {
                    pending_session.as_deref().map_or((0, 0), |session| {
                        goal_round_loop::pending_host_request_counts(self, session)
                    })
                },
            ) {
                goal_round_loop::Advance::Stop => return Ok(response),
                goal_round_loop::Advance::Continue(input) => {
                    let next_cmd = ContinueGraphRunStreamCommand {
                        run_id: response.run.id.clone(),
                        turn_id: format!("{}-turn-{}", response.run.id, response.run.steps.len() + 1),
                        input: *input,
                    };
                    let Ok((_, next_prepared)) = self.prepare_continue_graph_run_stream(next_cmd)
                    else {
                        return Ok(response);
                    };
                    // O4：自动续轮显式声明类别（不靠文案嗅探）。
                    prepared = PreparedGraphRunStream {
                        turn_kind: Some(crate::agent::dispatcher::TurnKind::GoalRound),
                        ..next_prepared
                    };
                }
            }
        }
    }




    /// wave-65 C4（run-bound）：审批挂起没有 Ask wait，`bind_ask_wait` 不会清 active turn ⇒
    /// 先把本轮从 run 上释放（同 run 可续），否则宿主续轮只能另起一轮。Ask 挂起有 wait，
    /// 该调用在那种形态下是幂等 no-op（见 `GraphRunner::suspend_for_host_decision`）。
    ///
    /// 抽成独立方法：`execute_graph_run_stream_step` 已是规模门禁的存量超限函数，禁止再增长。
    fn release_approval_suspension_turn(&self, prepared: &PreparedGraphRunStream) {
        let Some(request_id) = self
            .ask_dispatcher
            .pending_requests()
            .into_iter()
            .find(|request| {
                request.request_kind == PendingControlRequestKind::Approval
                    && request.state == PendingControlRequestState::Pending
                    && request.turn_id == prepared.turn_id
            })
            .map(|request| request.request_id)
        else {
            return;
        };
        let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        if let Err(error) = self.graph_runner.suspend_for_host_decision(
            &mut graph_runs,
            &prepared.run_id,
            &prepared.turn_id,
            &request_id,
        ) {
            crate::agent::otel::log::log_json_with_fields(
                "warn",
                "approval suspension could not release the run's active turn; run-bound resume may be unavailable",
                None,
                &[
                    ("run_id", serde_json::json!(prepared.run_id.as_str())),
                    ("turn_id", serde_json::json!(prepared.turn_id.as_str())),
                    ("request_id", serde_json::json!(request_id)),
                    ("error", serde_json::json!(error)),
                ],
            );
        }
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")] fn execute_graph_run_stream_step<S: TurnEventSink>(
        &self,
        sink: &S,
        prepared: PreparedGraphRunStream,
    ) -> Result<GraphRunTurnResponse, String> {
        let (turn_result, handoff, decision) = {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            let recording_sink = RecordingTurnEventSink::new(sink);
            runtime.start_turn_stream_with_control_and_facts(
                &recording_sink,
                &self.execution_control,
                prepared.turn_id.clone(),
                prepared.input.clone(),
                graph_run_turn_facts(
                    &prepared.run_id,
                    &prepared.turn_id,
                    prepared.turn_kind,
                ),
            );
            if let Some((
                session_id,
                turn_id,
                event_id,
                event_type,
                event_version,
                sequence,
                emitted_at_ms,
            )) = recording_sink.terminal_trace_annotation()
            {
                let _ = runtime.annotate_turn_trace_terminal_event(
                    session_id.as_deref(),
                    &turn_id,
                    event_id,
                    event_type,
                    event_version,
                    sequence,
                    emitted_at_ms,
                );
            }
            let checkpoint = self
                .execution_control
                .load_checkpoint(Some(prepared.turn_id.as_str()), None);
            let run = {
                let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                graph_runs.load_run(&prepared.run_id).ok_or_else(|| {
                    format!(
                        "Graph run `{}` failed to load planner state.",
                        prepared.run_id
                    )
                })?
            };
            let session_summary_fallback = runtime
                .inspect_retrieved_context(
                    prepared.input.session_id.as_deref(),
                    Some(&run),
                    checkpoint.as_ref(),
                    prepared.input.workspace_mode.as_deref(),
                )
                .session_context
                .summary;
            let mut turn_result = recording_sink
                .build_turn_result(&prepared.input, session_summary_fallback)
                .ok_or_else(|| {
                    format!(
                        "Graph run `{}` finished without a terminal turn event.",
                        prepared.run_id
                    )
                })?;
            let handoff = runtime.build_graph_turn_handoff(
                Some(&run),
                Some(&prepared.turn_id),
                prepared.input.session_id.as_deref(),
                &turn_result,
                checkpoint.as_ref(),
                prepared.input.workspace_mode.as_deref(),
            );
            if turn_result.phase == SUSPENDED_TURN_PHASE {
                // The runtime already bound the Ask wait (run -> `WaitingUser`) and set the
                // WaitUser decision; no planner decision may run while an Ask wait is unresolved
                // (design.md Decision 5). The graph's `has_unresolved_ask_waits` guard keeps the
                // run in `WaitingUser` until the host answers and `resume_ask_wait` injects the
                // unique terminal result.
                let decision = run.last_decision.unwrap_or_else(|| GraphDecision {
                    kind: GraphDecisionKind::WaitUser,
                    reason: GraphDecisionReason::TurnCompletedAwaitingUser,
                    summary: format!(
                        "Ask awaits a host answer before run `{}` resumes.",
                        prepared.run_id
                    ),
                    target_phase: GraphRunPhase::WaitingUser,
                });
                (turn_result, handoff, decision)
            } else {
                let decision_outcome = runtime.decide_graph_after_turn_with_planner(
                    &run,
                    Some(&prepared.turn_id),
                    prepared.input.session_id.as_deref(),
                    &turn_result,
                    checkpoint.as_ref(),
                    prepared.input.workspace_mode.as_deref(),
                    self.graph_planner.as_ref(),
                )?;
                let decision = decision_outcome.decision;
                if let Some(trace_turn_id) = runtime
                    .load_session_snapshot(run.session_id.as_deref())
                    .turn_trace_history
                    .last()
                    .map(|trace| trace.turn_id.clone())
                {
                    if !decision_outcome.trace_records.is_empty() {
                        turn_result
                            .hook_trace_records
                            .extend(decision_outcome.trace_records.clone());
                        let _ = runtime.append_turn_trace_hook_records(
                            run.session_id.as_deref(),
                            &trace_turn_id,
                            decision_outcome.trace_records,
                        );
                    }
                    if let Some(record) = runtime.record_planner_graph_decision_trace(
                        run.session_id.as_deref(),
                        &trace_turn_id,
                        &run,
                        &decision,
                    ) {
                        turn_result.hook_trace_records.push(record);
                    }
                }
                (turn_result, handoff, decision)
            }
        };

        // PA-095 #3（实施后审核 P2）：graph 流式入口同 run_turn——返回前确定性补
        // 提交缓冲事件（终态内联 flush 失败时缓冲保留，此处锁已释放）。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(
            prepared
                .input
                .session_id
                .as_deref()
                .unwrap_or(crate::agent::session::DEFAULT_SESSION_ID),
        );
        if turn_result.phase == SUSPENDED_TURN_PHASE {
            self.release_approval_suspension_turn(&prepared);
            // The run is already `WaitingUser` with a bound Ask wait (design.md Decision 5): the
            // runtime set it via `bind_ask_wait` before the turn returned. No turn-result
            // application may run while the wait is unresolved (`apply_turn_result` rejects it
            // via `has_unresolved_ask_waits`), so return the suspension snapshot directly.
            let run = {
                let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                graph_runs.load_run(&prepared.run_id).ok_or_else(|| {
                    format!(
                        "Graph run `{}` failed to load after Ask suspension.",
                        prepared.run_id
                    )
                })?
            };
            let event = GraphRunEvent {
                run_id: run.id.clone(),
                kind: GraphRunEventKind::Updated,
                phase: GraphRunPhase::WaitingUser,
                summary: format!(
                    "Ask awaits a host answer before run `{}` resumes.",
                    prepared.run_id
                ),
                step_count: run.steps.len(),
                updated_at_ms: run.updated_at_ms,
                hook_point: None,
                canonical_event_type: None,
                canonical_phase: None,
            };
            return Ok(GraphRunTurnResponse {
                run,
                handoff,
                decision,
                event,
                turn_result,
            });
        }

        let advance = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            self.graph_runner
                .apply_turn_result(&mut graph_runs, &prepared.run_id, handoff, decision)
                .ok_or_else(|| {
                    format!(
                        "Graph run `{}` failed to record streamed turn result.",
                        prepared.run_id
                    )
                })?
        };

        Ok(GraphRunTurnResponse {
            run: advance.run,
            handoff: advance.handoff,
            decision: advance.decision,
            event: advance.event,
            turn_result,
        })
    }

    pub fn start_turn_stream<S: TurnEventSink>(&self, sink: &S, mut command: StartTurnStreamCommand) {
        self.inject_mailbox_into_turn_input(&mut command.input);
        // C1（ask-resume）：宿主流式轮现在在**真实 graph run** 内执行，从而挂起的 Ask 持有
        // run 身份、作答后可续轮。实现与"准备失败 ⇒ 回落旧无 run 事实路径"的兜底语义见
        // `ask_resume_commands.rs`（`start_ask_aware_turn_stream` / `start_turn_stream_legacy`）。
        // 本入口签名不变（无返回值）：错误由 ask-aware 实现自己落结构化日志；需要拿到 Result 的
        // 宿主（TUI 续轮）走 `continue_ask_resume_turn_stream`。
        let _ = self.start_ask_aware_turn_stream(sink, command);
    }

    /// PA-171 C1：**可观测终态**的宿主流式轮入口（`start_turn_stream` 的检查版）。
    ///
    /// 为什么必须另立入口：`start_turn_stream` 返回 `()`，续轮循环因此只能数「开了几轮」，
    /// 无法判定上一轮成败 —— 一次上游 429（每轮首个模型调用即失败）会被重放成 16 轮。
    ///
    /// 且**只拿 `Result` 不够**：429 轮是「执行成功 + `failed` 终态」（`execute_graph_run_stream_step`
    /// 返回 `Ok`），故本入口用 `RecordingTurnEventSink` 包住宿主 sink 采集该轮终态
    /// （`turn:completed|failed|cancelled|suspended` 的 phase/error；契约矩阵 §3.1 C1-A1/A3），
    /// 再归约为 [`TurnStreamOutcome`]。
    ///
    /// 失败语义与 `start_ask_aware_turn_stream` 逐字一致：`Err` = 该轮**已执行过**但单步收口失败
    /// （调用方不得重跑，只补终态）；`Ok(Unknown)` = 没有可采终态（含旧无 run 事实兜底路径），
    /// 调用方**不得**当作成功。
    pub fn start_turn_stream_checked<S: TurnEventSink>(
        &self,
        sink: &S,
        mut command: StartTurnStreamCommand,
    ) -> Result<TurnStreamOutcome, String> {
        self.inject_mailbox_into_turn_input(&mut command.input);
        let turn_id = command.turn_id.clone();
        let recording = RecordingTurnEventSink::new(sink);
        match self.start_ask_aware_turn_stream(&recording, command) {
            Ok(()) => Ok(self.reduce_turn_outcome(&recording, &turn_id)),
            Err(error) => Err(error),
        }
    }

    /// C4（2026-11-27）：把已采集的终态 + 该轮的 graph 决策归约为 [`TurnStreamOutcome`]。
    ///
    /// 单一归约点：`start_turn_stream_checked`（首轮）与 `ask_resume_commands` 的 checked
    /// 续轮变体（恢复轮）必须逐字共用本函数，否则「首轮成功、恢复轮失败」被判成成功，
    /// goal 循环会在一次 429 后继续烧预算。
    ///
    /// 归约口径（契约矩阵 §3.1 C1-A1）：终态 phase + **graph 决策**双真值判定；只看 phase
    /// 会把「WaitUser（模型挂起等用户）」当成 `Completed`，进而多开一轮。
    pub(crate) fn reduce_turn_outcome<S: TurnEventSink>(
        &self,
        recording: &RecordingTurnEventSink<'_, S>,
        turn_id: &str,
    ) -> TurnStreamOutcome {
        let decision = self.turn_graph_decision_for(turn_id);
        match recording.recorded_terminal_outcome() {
            Some((phase, error)) => turn_stream_outcome_from_terminal(&phase, error, decision),
            None => TurnStreamOutcome::Unknown,
        }
    }

    /// PA-171 C1-A1：该轮落库的 graph 决策（`None` = 无 run 事实的旧兜底路径）。
    ///
    /// 真值来源：`GraphRun.last_decision`（由 `GraphRunner::apply_turn_result` 按
    /// `decide_after_turn` 落库）+ `last_completed_turn_id` 定位本轮。
    pub(crate) fn turn_graph_decision_for(&self, turn_id: &str) -> Option<GraphDecisionKind> {
        let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        graph_runs
            .list_runs()
            .into_iter()
            .find(|run| {
                run.last_completed_turn_id.as_deref() == Some(turn_id)
                    || run.active_turn_id.as_deref() == Some(turn_id)
            })
            .and_then(|run| run.last_decision)
            .map(|decision| decision.kind)
    }

    /// wave-60 C2：注册某 turn 的**即时事件出口**（宿主角色的唯一注入点）。
    ///
    /// 语义（契约 §2 C2 / C5）：
    /// - `stop_turn` 被接受时**同步**经该 sink 派发**恰好一条** `turn:stop_requested`；
    /// - 注册同时为该 turn 绑定一个"经同一 sink 发 `turn:cancelled`"的终端发射器，故宿主
    ///   只需注入 sink 即可打通「停止受理 → 宽限期收口」整链（C5）。
    ///
    /// `Send + Sync + 'static` 上界是硬要求：本控制面是宿主 managed state（跨线程共享），
    /// 事件出口也允许在监督线程上被调用。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")] pub fn register_turn_event_sink<S>(&self, turn_id: &str, sink: Arc<S>)
    where
        S: crate::agent::turn_flow::TurnEventSink + Send + Sync + 'static,
    {
        {
            let mut sinks = self.turn_event_sinks.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] turn event sink lock poisoned");
                e.into_inner()
            });
            sinks.insert(
                turn_id.to_string(),
                Arc::clone(&sink) as Arc<dyn crate::agent::turn_flow::TurnEventSink + Send + Sync>,
            );
        }
        self.stop_escalation.register_emitter(
            turn_id,
            Arc::new(crate::agent::control_plane::turn_closeout::SupervisorCloseoutEmitter {
                sink,
                sessions: Arc::clone(&self.sessions_rwlock),
                execution_control: self.execution_control.clone(),
            }),
        );
    }

    /// wave-60 C2/C5：注销某 turn 的即时事件出口（turn 终态/宿主清理时调用；幂等）。
    ///
    /// 释放面必须与 `register_turn_event_sink` **成对**：注册时同时写入了
    /// `turn_event_sinks` 与监督者的 emitter 表，注销时两者都回收（否则 emitter 表
    /// 按 turn 无界增长 —— L3-P LEAK）。
    pub fn unregister_turn_event_sink(&self, turn_id: &str) {
        {
            let mut sinks = self.turn_event_sinks.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] turn event sink lock poisoned");
                e.into_inner()
            });
            sinks.remove(turn_id);
        }
        self.stop_escalation.unregister_emitter(turn_id);
    }

    /// wave-60 C1/C2：停止某轮（唯一入口）。
    ///
    /// 副作用顺序**固定**（契约 §2 C2 + §C6 的 core 侧对应）：
    /// 1. `request_stop`（唯一取消源：checkpoint 的 `stop_requested_at_ms` 即读通道/监督者
    ///    观测的取消位）——被接受时同步派发**恰好一条** `turn:stop_requested`，未被接受
    ///    则**不派发**；
    /// 2. 启动宽限期监督（C5）：宽限期内循环仍未退出 ⇒ 幂等收口 checkpoint + 一条终态。
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")] pub fn stop_turn(&self, command: StopTurnCommand) -> StopTurnResponse {
        let stop_reason = command
            .stop_reason
            .unwrap_or(crate::agent::stop_escalation::StopReason::User);
        let response = self.execution_control.request_stop(&command.turn_id, stop_reason);
        if !response.accepted {
            return response;
        }

        // ① 立即应答（同步、同一次调用内、终态之前）。
        let session_id = self
            .execution_control
            .load_checkpoint(Some(&command.turn_id), None)
            .and_then(|checkpoint| checkpoint.session_id);
        // L3-A BLOCKING-4 兜底：接受但**尚未注册 sink**（注册时序窗口）⇒ 必须留一条结构化
        // 告警，绝不静默丢事件（正确修法是把注册前移到"turn 可被 stop"之前，见 T3 宿主侧）。
        match self.turn_event_sink_for(&command.turn_id) {
            Some(sink) => {
                crate::agent::turn_flow::emit_stream_stop_requested(
                    sink.as_ref(),
                    command.turn_id.clone(),
                    session_id.clone(),
                    stop_reason,
                );
            }
            None => crate::agent::otel::log::log_json_with_fields(
                "warn",
                "stop accepted but no turn event sink registered; turn:stop_requested not dispatched",
                None,
                &[
                    ("turn_id", serde_json::json!(&command.turn_id)),
                    ("session_id", serde_json::json!(session_id)),
                    ("stop_reason", serde_json::json!(stop_reason.as_str())),
                ],
            ),
        }

        // ② 宽限期监督（C5）：与①同一取消源，到点仍未退出即由监督者收口。
        self.stop_escalation.on_stop_accepted(
            &command.turn_id,
            session_id.as_deref(),
            stop_reason,
        );
        if let Some(sid) = session_id.as_deref() {
            self.cancel_session_tree(sid);
        }
        response
    }

    /// 运行中轮内插队（mid-turn steer）：将用户新消息注入正在运行的 turn。
    pub fn steer_turn(&self, command: SteerTurnCommand) -> SteerTurnResponse {
        let accepted = self.execution_control.inject_steer(&command.turn_id, &command.message);
        SteerTurnResponse { turn_id: command.turn_id, accepted }
    }

    /// 取某 turn 注册的事件出口（**克隆后立即释放锁**，绝不在持锁时调用 sink）。
    fn turn_event_sink_for(
        &self,
        turn_id: &str,
    ) -> Option<Arc<dyn crate::agent::turn_flow::TurnEventSink + Send + Sync>> {
        let sinks = self.turn_event_sinks.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] turn event sink lock poisoned");
            e.into_inner()
        });
        sinks.get(turn_id).cloned()
    }

    /// watchdog 兜底（契约 watchdog-fix backend）：前端 watchdog 触发时立即按 turn_id
    /// 幂等落盘 failed trace + checkpoint failed + request_stop，可选同步 stop_graph_run。
    /// 与阻塞 provider 读解耦——不依赖流式任务内部 TurnEventSink（命令行无活 sink），
    /// 由 AgentRuntime::persist_watchdog_failed_turn（record_turn_trace 幂等 upsert +
    /// update_execution_checkpoint）+ execution_control.request_stop 组合完成。
    pub fn fail_turn_for_watchdog(&self, command: FailTurnForWatchdogCommand) -> StopTurnResponse {
        let error = if command.error.trim().is_empty() {
            "submission_watchdog_timeout".to_string()
        } else {
            command.error
        };
        if let Some(reason) = &command.reason {
            eprintln!(
                "[pony-agent][watchdog] fail_turn_for_watchdog turn_id={} reason={reason}",
                command.turn_id
            );
        }
        // checkpoint 优先取 provider 元数据 / session / run / 已有 trace 步。
        // O2：session_id 以 checkpoint 为权威（前台易传与会话切换残留的 session），
        // checkpoint 缺失时回退命令参数。
        let checkpoint = self
            .execution_control
            .load_checkpoint(Some(&command.turn_id), None);
        let session_id = checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.session_id.clone())
            .or(command.session_id.clone());
        let run_id = command
            .run_id
            .clone()
            .or_else(|| checkpoint.as_ref().and_then(|checkpoint| checkpoint.run_id.clone()));
        let provider_meta = checkpoint.as_ref().map(|checkpoint| ProviderEventMeta {
            requested_name: checkpoint
                .provider_requested_name
                .clone()
                .unwrap_or_else(|| checkpoint.provider_name.clone().unwrap_or_default()),
            provider_name: checkpoint.provider_name.clone().unwrap_or_default(),
            protocol: checkpoint.provider_protocol.clone().unwrap_or_default(),
            model: checkpoint.provider_model.clone().unwrap_or_default(),
            context_window_tokens: None,
        });
        let trace_steps = checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.trace_steps.clone())
            .unwrap_or_default();
        let tool_activities = checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.tool_activities.clone())
            .unwrap_or_default();
        let provider_source = checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.provider_source.clone());
        let provider_mode = checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.provider_mode.clone());
        let completed_hops = checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.completed_hops);
        let partial_assistant_text = checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.partial_assistant_text.clone());
        let resolved_turn_user = turn_closeout::resolve_watchdog_turn_user_message(
            checkpoint.as_ref(),
            &self.sessions_rwlock,
            session_id.as_deref(),
            &command.turn_id,
        );
        let user_message = resolved_turn_user
            .clone()
            .unwrap_or_else(|| self.watchdog_user_message(session_id.as_deref(), &command.turn_id));

        // 必需行为 3：request_stop（返回接受结果）。在 mark-failed 之前调用——
        // update_execution_checkpoint 会把 status 置 'failed'，若先置 failed 则
        // request_stop 的 "already_terminal" 守卫会让首次触发误返回 accepted=false；
        // 且尽早下发停止位，让仍阻塞在 provider 读的任务尽快感知停止。
        let response = self.stop_turn(StopTurnCommand {
            turn_id: command.turn_id.clone(),
            stop_reason: Some(crate::agent::stop_escalation::StopReason::Watchdog),
        });

        // O1（RACE_DOUBLE_WRITE_TERMINAL）：watchdog 与自然完成竞态——request_stop
        // 拒绝（already_terminal）或当前 checkpoint 已是终态（phase/status 属
        // completed/failed/cancelled）时，不得用 failed trace 覆盖已落盘的终态结果
        // （如正常 completed trace），仅返回响应。判断发生在 update_execution_checkpoint
        // 把 status 置 'failed' 之前，基于当前 checkpoint 状态。
        let checkpoint_after_stop = self
            .execution_control
            .load_checkpoint(Some(&command.turn_id), None);
        let turn_already_terminal = response.state == "already_terminal"
            || Self::checkpoint_is_terminal(checkpoint_after_stop.as_ref());

        if !turn_already_terminal {
            // 必需行为 1+2：幂等 upsert failed trace + checkpoint 置 failed。
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            runtime.persist_watchdog_failed_turn(
                &self.execution_control,
                session_id.as_deref(),
                &command.turn_id,
                &user_message,
                resolved_turn_user.as_deref(),
                partial_assistant_text.as_deref(),
                provider_meta.as_ref(),
                trace_steps,
                tool_activities,
                provider_source,
                provider_mode,
                completed_hops,
                error,
            );
            drop(runtime);
        }

        // 必需行为 4：runId 存在时同步 stop_graph_run。
        if let Some(run_id) = run_id {
            let _ = self.stop_graph_run(StopGraphRunCommand { run_id });
        }
        response
    }

    /// 从会话历史提取 failed trace 的 user_message（契约允许占位）：
    /// 1) 优先按 turnId 关联——若该 session 的 turn_trace_history 中已有本 turn 的
    ///    trace（其 title 由 user_message 派生），用之；
    /// 2) 回退最近一条 user 消息；
    /// 3) 最后用占位符。
    fn watchdog_user_message(&self, session_id: Option<&str>, turn_id: &str) -> String {
        let Some(session_id) = session_id else {
            return WATCHDOG_USER_MESSAGE_PLACEHOLDER.to_string();
        };
        let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let snapshot = sessions.snapshot_at_readonly(Some(session_id), None, &[]);
        if let Some(title) = snapshot
            .turn_trace_history
            .iter()
            .find(|trace| trace.turn_id == turn_id)
            .map(|trace| trace.title.trim().to_string())
            .filter(|title| !title.is_empty() && title != "空白输入")
        {
            return title;
        }
        snapshot
            .history
            .iter()
            .rev()
            .find(|message| message.role == "user")
            .and_then(|message| {
                let content = message.content.trim();
                (!content.is_empty()).then(|| content.to_string())
            })
            .unwrap_or_else(|| WATCHDOG_USER_MESSAGE_PLACEHOLDER.to_string())
    }

    /// phase/status 是否已是终态（O1 竞态保护：watchdog 不覆盖终态结果）。
    fn checkpoint_is_terminal(checkpoint: Option<&ExecutionCheckpoint>) -> bool {
        checkpoint.is_some_and(|checkpoint| {
            let phase = checkpoint.phase.trim().to_lowercase();
            let status = checkpoint.status.trim().to_lowercase();
            matches!(phase.as_str(), "completed" | "failed" | "cancelled")
                || matches!(status.as_str(), "completed" | "failed" | "cancelled")
        })
    }

    /// wave-64 R1：图运行停止必须让**活跃 turn** 享有与 `stop_turn` 相同的 C2/C5 语义。
    ///
    /// 锁序红线（blast `lock`）：`graph_runs` 锁内**只做只读快照**（存在性 / 终态判定 /
    /// 取活跃 turn id），**绝不**在锁内调用 `stop_turn` / 事件出口 / 宽限监督 —— 它们分别取
    /// `execution_control`、`turn_event_sinks`、`emitters`、`sessions` 的锁，与 `graph_runs`
    /// 构成反序死锁；且 `graph_runs` 是 `std::sync::Mutex`（非重入），锁内再经
    /// `load_execution_checkpoint` 的 graph-run 回退路径重入即**自死锁**。
    /// 故：先出锁，再受理 turn 停止，结果回填 `turn_stop`。
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")] pub fn stop_graph_run(
        &self,
        command: StopGraphRunCommand,
    ) -> Result<GraphRunControlResponse, String> {
        // ① 锁内只读快照：只取判定结果与活跃 turn id（克隆后立即出锁）。
        let active_turn_id = {
            let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let run = graph_runs
                .load_run(&command.run_id)
                .ok_or_else(|| format!("Graph run `{}` not found.", command.run_id))?;
            if matches!(
                run.phase,
                crate::agent::graph::GraphRunPhase::Completed
                    | crate::agent::graph::GraphRunPhase::Failed
                    | crate::agent::graph::GraphRunPhase::Cancelled
            ) {
                return Err(format!(
                    "Graph run `{}` is already terminal and cannot stop.",
                    command.run_id
                ));
            }
            (run.active_turn_id.clone(), run.session_id)
        };
        let (active_turn_id, run_session_id) = active_turn_id;

        // ② graph 侧受理（含终态校验）**先于**任何 turn 事件派发：本步失败 ⇒ 返回 Err 且零派发
        //    （wave-64 A3：快照与受理之间 run 可能已转终态，此时必须保持"Err ⇒ 无事件"）。
        let (lifecycle, control_boundary_evidence) = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let lifecycle = self
                .graph_runner
                .request_stop(
                    &mut graph_runs,
                    &command.run_id,
                    GraphRunStopReason::UserStop,
                    "Graph run stopped and waiting to resume.",
                )
                .ok_or_else(|| format!("Graph run `{}` cannot be stopped.", command.run_id))?;
            let evidence = Self::build_graph_run_command_boundary_evidence(
                "stop_graph_run",
                "stop_requested",
                CanonicalGraphRunEventType::StopRequested.as_str(),
                "control_plane.stop_graph_run",
                &lifecycle.run,
                "Graph run stop requested and awaiting resume handling.",
            );
            let persisted_evidence = evidence.as_ref().and_then(|item| {
                self.graph_runner.record_control_boundary_evidence(
                    &mut graph_runs,
                    &command.run_id,
                    item.clone(),
                )
            });
            let lifecycle = if let Some(run) = persisted_evidence {
                crate::agent::graph::GraphRunLifecycle {
                    run,
                    event: lifecycle.event,
                }
            } else {
                lifecycle
            };
            (lifecycle, evidence)
        };

        // ③ graph 侧已受理 ⇒ 才受理 turn 停止：复用 `stop_turn` 的唯一受理路径（C2 同步派发
        //    **恰好一条** `turn:stop_requested` + C5 宽限监督）。幂等由 `stop_turn` 自身保证：
        //    重复 stop / 已终态 / turn 不存在 ⇒ `accepted=false` ⇒ 零派发。
        let turn_stop = active_turn_id.as_deref().and_then(|turn_id| {
            if self
                .load_execution_checkpoint(ExecutionCheckpointQuery {
                    turn_id: Some(turn_id.to_string()),
                    session_id: None,
                })
                .is_none()
            {
                // wave-64 A5：活跃 turn 无 checkpoint（不存在/已回收）不得静默返回 Ok —— 留一条
                // 可见留痕（沿用结构化日志，不新增 eprintln 面），指示"图已停、轮未受理停止"。
                crate::agent::otel::log::log_json_with_fields(
                    "warn",
                    "stop_graph_run: active turn has no execution checkpoint; turn stop not accepted",
                    None,
                    &[
                        ("run_id", serde_json::json!(command.run_id)),
                        ("turn_id", serde_json::json!(turn_id)),
                    ],
                );
                return None;
            }
            Some(self.stop_turn(StopTurnCommand {
                turn_id: turn_id.to_string(),
                stop_reason: Some(crate::agent::stop_escalation::StopReason::User),
            }))
        });

        if let Some(sid) = run_session_id.as_deref() {
            self.cancel_session_tree(sid);
        }
        let checkpoint = lifecycle.run.active_turn_id.as_ref().and_then(|turn_id| {
            self.load_execution_checkpoint(ExecutionCheckpointQuery {
                turn_id: Some(turn_id.clone()),
                session_id: lifecycle.run.session_id.clone(),
            })
        });
        Ok(GraphRunControlResponse {
            run_control_audit_summary: Self::project_run_control_audit_summary(
                Some(&lifecycle.run),
                checkpoint.as_ref(),
                None,
                control_boundary_evidence.as_ref(),
            ),
            run: lifecycle.run,
            event: lifecycle.event,
            control_boundary_evidence,
            turn_stop,
        })
    }

    #[expect(clippy::map_unwrap_or, clippy::needless_pass_by_value, reason = "保持 map + unwrap_or 链式表达式以确保类型推导与可读性；保持既有参数值传递签名以维持跨模块与调用点兼容")]
    fn begin_graph_run_stream(
        &self,
        run_id: String,
        turn_id: String,
        input: TurnInput,
        control_boundary_evidence: Option<GraphRunControlBoundaryEvidence>,
    ) -> Result<(GraphRunStreamStartResponse, PreparedGraphRunStream), String> {
        // ADR 0074: user message in a streaming graph turn supersedes pending Asks of the session.
        self.note_user_message_entry(&input);
        self.execution_control
            .register_turn(&turn_id, input.session_id.as_deref(), Some(&run_id));
        let checkpoint_user = input
            .display_message
            .as_deref()
            .unwrap_or(input.message.as_str());
        self.execution_control
            .set_turn_user_message(&turn_id, checkpoint_user);

        let lifecycle = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            self.graph_runner
                .begin_turn(
                    &mut graph_runs,
                    &run_id,
                    &turn_id,
                    input.session_id.as_deref(),
                )
                .ok_or_else(|| format!("Graph run `{run_id}` cannot accept a new turn."))?
        };

        let checkpoint = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: Some(turn_id.clone()),
            session_id: input.session_id.clone(),
        });
        let submission_plan = Some(Self::build_graph_run_submission_plan(
            control_boundary_evidence
                .as_ref()
                .map(|item| {
                    item.hook_envelope
                        .command
                        .as_submission_command()
                        .to_string()
                })
                .unwrap_or_else(|| "start_graph_run_stream".to_string()),
            Some(lifecycle.run.id.clone()),
            "response",
            checkpoint.as_ref(),
        ));
        let response = GraphRunStreamStartResponse {
            control_boundary_evidence: control_boundary_evidence.clone(),
            run_control_audit_summary: Self::project_run_control_audit_summary(
                Some(&lifecycle.run),
                checkpoint.as_ref(),
                submission_plan.as_ref(),
                control_boundary_evidence.as_ref(),
            ),
            run: lifecycle.run,
            event: lifecycle.event,
            turn_id: turn_id.clone(),
        };
        let prepared = PreparedGraphRunStream {
            run_id,
            turn_id,
            input,
            // 新建/继续/恢复 run 的默认类别：未声明 ⇒ 运行时按文案嗅探兜底。
            turn_kind: None,
        };

        Ok((response, prepared))
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")] fn advance_graph_run(
        &self,
        run_id: String,
        mut input: TurnInput,
    ) -> Result<GraphRunTurnResponse, String> {
        // ADR 0074: entry point for a user-driven graph turn — a user message supersedes pending
        // Asks of the session. Deliberately outside the auto-continue loop below, whose synthetic
        // goal-round messages are not user messages.
        self.note_user_message_entry(&input);
        // T7：同上——续轮/推进继承原会话授权事实（无事实时按 read_only 兜底）。
        let inherited_authorization_mode = input.tool_authorization_mode.clone();
        let inherited_workspace_mode = input.workspace_mode.clone();
        // O2（2026-11-27）：与 `execute_graph_run_stream` 同一套判据（`goal_round_loop` 模块头注释）。
        let mut state = goal_round_loop::ContinuationState::new();
        // O4：首轮沿用调用方声明（人类直发轮为 `None` ⇒ 文案嗅探兜底）；一旦进入自动续轮，
        // 后续轮次恒为 `GoalRound`（只允许 complete/blocked，不授予 ghost 权威）。
        let mut turn_kind: Option<crate::agent::dispatcher::TurnKind> = None;
        loop {
            let response = self.execute_tracked_graph_run_advance_step(
                run_id.clone(),
                input,
                turn_kind,
            )?;
            let pending_session = response.run.session_id.clone();
            match goal_round_loop::after_goal_round(
                &response,
                &mut state,
                inherited_authorization_mode.as_deref(),
                inherited_workspace_mode.as_deref(),
                move || {
                    pending_session.as_deref().map_or((0, 0), |session| {
                        goal_round_loop::pending_host_request_counts(self, session)
                    })
                },
            ) {
                goal_round_loop::Advance::Stop => return Ok(response),
                goal_round_loop::Advance::Continue(next_input) => {
                    input = *next_input;
                    turn_kind = Some(crate::agent::dispatcher::TurnKind::GoalRound);
                }
            }
        }
    }


    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")] fn advance_graph_run_step(
        &self,
        run_id: String,
        input: TurnInput,
        turn_kind: Option<crate::agent::dispatcher::TurnKind>,
    ) -> Result<GraphRunTurnResponse, String> {
        let turn_id = {
            let next_turn_id = {
                let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                let run = graph_runs
                    .load_run(&run_id)
                    .ok_or_else(|| format!("Graph run `{run_id}` cannot accept a new turn."))?;
                format!("{}-turn-{}", run.id, run.steps.len() + 1)
            };
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            let lifecycle = self
                .graph_runner
                .begin_turn(
                    &mut graph_runs,
                    &run_id,
                    &next_turn_id,
                    input.session_id.as_deref(),
                )
                .ok_or_else(|| format!("Graph run `{run_id}` cannot accept a new turn."))?;
            lifecycle.run.active_turn_id.unwrap_or(next_turn_id)
        };

        let (turn_result, handoff, decision) = {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            let mut turn_result = runtime.run_turn_with_facts(
                input.clone(),
                graph_run_turn_facts(&run_id, &turn_id, turn_kind),
            );
            let run = {
                let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                graph_runs
                    .load_run(&run_id)
                    .ok_or_else(|| format!("Graph run `{run_id}` failed to load planner state."))?
            };
            let handoff = runtime.build_graph_turn_handoff(
                Some(&run),
                Some(&turn_id),
                input.session_id.as_deref(),
                &turn_result,
                None,
                input.workspace_mode.as_deref(),
            );
            if turn_result.phase == SUSPENDED_TURN_PHASE {
                // The runtime already bound the Ask wait (run -> `WaitingUser`) and set the
                // WaitUser decision; no planner decision or turn-result application may run while
                // an Ask wait is unresolved (design.md Decision 5).
                let decision = run.last_decision.unwrap_or_else(|| GraphDecision {
                    kind: GraphDecisionKind::WaitUser,
                    reason: GraphDecisionReason::TurnCompletedAwaitingUser,
                    summary: format!("Ask awaits a host answer before run `{run_id}` resumes."),
                    target_phase: GraphRunPhase::WaitingUser,
                });
                (turn_result, handoff, decision)
            } else {
                let decision_outcome = runtime.decide_graph_after_turn_with_planner(
                    &run,
                    Some(&turn_id),
                    input.session_id.as_deref(),
                    &turn_result,
                    None,
                    input.workspace_mode.as_deref(),
                    self.graph_planner.as_ref(),
                )?;
                let decision = decision_outcome.decision;
                if let Some(trace_turn_id) = runtime
                    .load_session_snapshot(run.session_id.as_deref())
                    .turn_trace_history
                    .last()
                    .map(|trace| trace.turn_id.clone())
                {
                    if !decision_outcome.trace_records.is_empty() {
                        turn_result
                            .hook_trace_records
                            .extend(decision_outcome.trace_records.clone());
                        let _ = runtime.append_turn_trace_hook_records(
                            run.session_id.as_deref(),
                            &trace_turn_id,
                            decision_outcome.trace_records,
                        );
                    }
                    if let Some(record) = runtime.record_planner_graph_decision_trace(
                        run.session_id.as_deref(),
                        &trace_turn_id,
                        &run,
                        &decision,
                    ) {
                        turn_result.hook_trace_records.push(record);
                    }
                }
                (turn_result, handoff, decision)
            }
        };

        // PA-095 #3（实施后审核 P2）：graph 同步入口同 run_turn——返回前确定性
        // 补提交缓冲事件（终态内联 flush 失败时缓冲保留，此处锁已释放）。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(
            input
                .session_id
                .as_deref()
                .unwrap_or(crate::agent::session::DEFAULT_SESSION_ID),
        );

        if turn_result.phase == SUSPENDED_TURN_PHASE {
            let run = {
                let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                graph_runs.load_run(&run_id).ok_or_else(|| {
                    format!("Graph run `{run_id}` failed to load after Ask suspension.")
                })?
            };
            let event = GraphRunEvent {
                run_id: run.id.clone(),
                kind: GraphRunEventKind::Updated,
                phase: GraphRunPhase::WaitingUser,
                summary: format!("Ask awaits a host answer before run `{run_id}` resumes."),
                step_count: run.steps.len(),
                updated_at_ms: run.updated_at_ms,
                hook_point: None,
                canonical_event_type: None,
                canonical_phase: None,
            };
            return Ok(GraphRunTurnResponse {
                run,
                handoff,
                decision,
                event,
                turn_result,
            });
        }

        let advance = {
            let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                e.into_inner()
            });
            self.graph_runner
                .apply_turn_result(&mut graph_runs, &run_id, handoff, decision)
                .ok_or_else(|| format!("Graph run `{run_id}` failed to record turn result."))?
        };

        Ok(GraphRunTurnResponse {
            run: advance.run,
            handoff: advance.handoff,
            decision: advance.decision,
            event: advance.event,
            turn_result,
        })
    }
}

impl Default for HostControlPlane {
    fn default() -> Self {
        Self::new()
    }
}

fn next_graph_run_id() -> String {
    format!("run-{}", now_timestamp_ms())
}

fn default_graph_run_store() -> GraphRunStore {
    #[cfg(test)]
    {
        GraphRunStore::new()
    }

    #[cfg(not(test))]
    {
        GraphRunStore::persistent(crate::agent::graph::default_graph_run_store_path())
    }
}

/// Default governed dispatcher backing the Ask control surface. Built from the builtin registry
/// so descriptor/snapshot/digest facts are real; the runtime may swap in the shared dispatcher it
/// executes through via [`HostControlPlaneBuilder::ask_dispatcher`] so both observe the same
/// pending-request store.
fn default_ask_dispatcher() -> Arc<GovernedDispatcher> {
    let registry =
        Arc::new(ToolRegistrySnapshot::builtin().expect("builtin registry must validate"));
    let clock: Arc<dyn RuntimeClock> = Arc::new(SystemClock);
    Arc::new(GovernedDispatcher::new(registry, clock))
}

fn validate_mcp_source_view(source: &CapabilitySourceView) -> Result<(), String> {
    if source.source_kind != CapabilitySourceKind::Mcp {
        return Err("Only MCP-backed sources may be registered through this command.".to_string());
    }
    if source.source_id.trim().is_empty() {
        return Err("Capability source id is empty.".to_string());
    }
    if source.display_name.trim().is_empty() {
        return Err("Capability source display name is empty.".to_string());
    }
    if source.transport_kind.trim().is_empty() {
        return Err("Capability source transport kind is empty.".to_string());
    }
    if source.server_identity.trim().is_empty() {
        return Err("Capability source server identity is empty.".to_string());
    }
    Ok(())
}

fn validate_mcp_capability_view(capability: &CapabilityView) -> Result<(), String> {
    if capability.source_kind != CapabilitySourceKind::Mcp {
        return Err(
            "Only MCP-backed capabilities may be registered through this command.".to_string(),
        );
    }
    if capability.capability_id.trim().is_empty() {
        return Err("Capability id is empty.".to_string());
    }
    if capability.source_id.trim().is_empty() {
        return Err("Capability source id is empty.".to_string());
    }
    if capability.label.trim().is_empty() {
        return Err("Capability label is empty.".to_string());
    }

    let expected_mode = match capability.kind {
        CapabilityKind::Tool => CapabilityInvocationMode::DirectToolCall,
        CapabilityKind::Resource => CapabilityInvocationMode::ReadOnlyFetch,
        CapabilityKind::PromptTemplate => CapabilityInvocationMode::PromptExpansion,
    };

    if capability.invocation_mode != expected_mode {
        return Err(format!(
            "Capability `{}` has incompatible invocation mode `{}` for kind `{}`.",
            capability.capability_id,
            capability.invocation_mode.as_str(),
            capability.kind.as_str()
        ));
    }

    Ok(())
}

fn validate_mcp_source_snapshot(snapshot: &McpSourceSnapshot) -> Result<(), String> {
    validate_mcp_source_view(&snapshot.source)?;
    for capability in &snapshot.capabilities {
        validate_mcp_capability_view(capability)?;
        if capability.source_id != snapshot.source.source_id {
            return Err(format!(
                "Capability `{}` does not belong to source `{}`.",
                capability.capability_id, snapshot.source.source_id
            ));
        }
    }
    Ok(())
}

fn validate_skill_source_view(source: &SkillSourceView) -> Result<(), String> {
    if source.source_id.trim().is_empty() {
        return Err("Skill source id is empty.".to_string());
    }
    if source.display_name.trim().is_empty() {
        return Err(format!(
            "Skill source `{}` is missing display_name.",
            source.source_id
        ));
    }
    if source.transport_kind.trim().is_empty() {
        return Err(format!(
            "Skill source `{}` is missing transport_kind.",
            source.source_id
        ));
    }
    if source.server_identity.trim().is_empty() {
        return Err(format!(
            "Skill source `{}` is missing server_identity.",
            source.source_id
        ));
    }
    Ok(())
}

fn validate_skill_descriptor(skill: &SkillDescriptor) -> Result<(), String> {
    if skill.skill_id.trim().is_empty() {
        return Err("Skill id is empty.".to_string());
    }
    if skill.source_id.trim().is_empty() {
        return Err(format!("Skill `{}` is missing source_id.", skill.skill_id));
    }
    if skill.label.trim().is_empty() {
        return Err(format!("Skill `{}` is missing label.", skill.skill_id));
    }
    if skill.composed_capability_refs.is_empty() {
        return Err(format!(
            "Skill `{}` must reference at least one capability.",
            skill.skill_id
        ));
    }
    Ok(())
}

fn validate_skill_source_snapshot(snapshot: &SkillSourceSnapshot) -> Result<(), String> {
    validate_skill_source_view(&snapshot.source)?;
    for skill in &snapshot.skills {
        validate_skill_descriptor(skill)?;
        if skill.source_id != snapshot.source.source_id {
            return Err(format!(
                "Skill `{}` does not belong to source `{}`.",
                skill.skill_id, snapshot.source.source_id
            ));
        }
    }
    Ok(())
}

fn normalize_skill_source_snapshot_against_capabilities(
    registry: &CapabilityRegistry,
    snapshot: SkillSourceSnapshot,
) -> Result<SkillSourceSnapshot, String> {
    registry.normalize_skill_source_snapshot(snapshot)
}

#[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "受控数值转换及契约签名在领域边界内安全")] fn now_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Default)]
struct AverageAccumulator {
    sum: u128,
    count: u64,
}

impl AverageAccumulator {
    fn push(&mut self, value: Option<u64>) {
        if let Some(value) = value {
            self.sum += u128::from(value);
            self.count += 1;
        }
    }

    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, reason = "受控数值转换及契约签名在领域边界内安全")] fn average(&self) -> Option<u64> {
        if self.count == 0 {
            None
        } else {
            Some((self.sum / u128::from(self.count)) as u64)
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SessionMetricsAggregate {
    request_count: u64,
    model_call_count: u64,
    tool_call_count: u64,
    hook_call_count: u64,
    blocked_hook_count: u64,
    failed_request_count: u64,
    retrieval_participation_count: u64,
    input_tokens: u64,
    cache_hit_input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    total_hook_duration_ms: u64,
    first_token_latency: AverageAccumulator,
    turn_duration: AverageAccumulator,
    hook_duration: AverageAccumulator,
}

#[derive(Clone, Debug, Default)]
struct MonitorAggregate {
    key: String,
    label: String,
    request_count: u64,
    model_call_count: u64,
    failed_request_count: u64,
    retrieval_participation_count: u64,
    input_tokens: u64,
    cache_hit_input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    first_token_latency: AverageAccumulator,
    turn_duration: AverageAccumulator,
}

impl MonitorAggregate {
    fn new(key: String, label: String) -> Self {
        Self {
            key,
            label,
            ..Self::default()
        }
    }

    fn add_trace(&mut self, trace: &crate::agent::session::TurnTraceRecord) {
        self.request_count += 1;
        self.model_call_count += count_model_calls(trace);
        self.failed_request_count += u64::from(trace.error.is_some());
        self.retrieval_participation_count += u64::from(trace_uses_retrieval(trace));
        self.input_tokens += trace.input_tokens.unwrap_or(0);
        self.cache_hit_input_tokens += provider_returned_cache_hit_input_tokens(trace);
        self.output_tokens += trace.output_tokens.unwrap_or(0);
        self.total_tokens += trace.total_tokens.unwrap_or(0);
        self.first_token_latency.push(trace.first_token_latency_ms);
        self.turn_duration.push(trace.turn_duration_ms);
    }

    fn into_row(self) -> ModelMonitorDimensionRow {
        ModelMonitorDimensionRow {
            key: self.key,
            label: self.label,
            request_count: self.request_count,
            model_call_count: self.model_call_count,
            failed_request_count: self.failed_request_count,
            retrieval_participation_count: self.retrieval_participation_count,
            input_tokens: self.input_tokens,
            cache_hit_input_tokens: self.cache_hit_input_tokens,
            output_tokens: self.output_tokens,
            total_tokens: self.total_tokens,
            avg_first_token_latency_ms: self.first_token_latency.average(),
            avg_turn_duration_ms: self.turn_duration.average(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ToolAggregate {
    key: String,
    label: String,
    call_count: u64,
    failed_call_count: u64,
    total_duration_ms: u64,
    duration: AverageAccumulator,
}

impl ToolAggregate {
    fn new(key: String, label: String) -> Self {
        Self {
            key,
            label,
            ..Self::default()
        }
    }

    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "受控数值转换及契约签名在领域边界内安全")]
    fn add_activity(&mut self, activity: &crate::agent::telemetry::TurnToolActivity) {
        self.call_count += 1;
        self.failed_call_count += u64::from(activity.status == "error");
        let duration_ms = activity
            .duration_seconds
            .map(|value| (value * 1000.0).round().max(0.0) as u64);
        self.duration.push(duration_ms);
        self.total_duration_ms += duration_ms.unwrap_or(0);
    }

    fn into_row(self) -> ModelMonitorToolRow {
        ModelMonitorToolRow {
            key: self.key,
            label: self.label,
            call_count: self.call_count,
            failed_call_count: self.failed_call_count,
            avg_duration_ms: self.duration.average(),
            total_duration_ms: self.total_duration_ms,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ActivityAggregate {
    key: String,
    label: String,
    call_count: u64,
    failed_call_count: u64,
    total_duration_ms: u64,
    duration: AverageAccumulator,
}

impl ActivityAggregate {
    fn new(key: String, label: String) -> Self {
        Self {
            key,
            label,
            ..Self::default()
        }
    }

    #[expect(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "受控数值转换及契约签名在领域边界内安全")]
    fn add_activity(&mut self, activity: &crate::agent::telemetry::TurnToolActivity) {
        self.call_count += 1;
        self.failed_call_count += u64::from(activity.status == "error");
        let duration_ms = activity
            .duration_seconds
            .map(|value| (value * 1000.0).round().max(0.0) as u64);
        self.duration.push(duration_ms);
        self.total_duration_ms += duration_ms.unwrap_or(0);
    }

    fn into_row(self) -> ModelMonitorActivityRow {
        ModelMonitorActivityRow {
            key: self.key,
            label: self.label,
            call_count: self.call_count,
            failed_call_count: self.failed_call_count,
            avg_duration_ms: self.duration.average(),
            total_duration_ms: self.total_duration_ms,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct HookAggregate {
    key: String,
    label: String,
    call_count: u64,
    blocked_call_count: u64,
    total_duration_ms: u64,
    duration: AverageAccumulator,
}

impl HookAggregate {
    fn new(key: String, label: String) -> Self {
        Self {
            key,
            label,
            ..Self::default()
        }
    }

    fn add_trace(&mut self, trace: &crate::agent::hooks::HookTraceRecord) {
        self.call_count += 1;
        self.blocked_call_count += u64::from(trace.blocked);
        self.duration.push(Some(trace.elapsed_ms));
        self.total_duration_ms += trace.elapsed_ms;
    }

    fn into_row(self) -> ModelMonitorHookRow {
        ModelMonitorHookRow {
            key: self.key,
            label: self.label,
            call_count: self.call_count,
            blocked_call_count: self.blocked_call_count,
            avg_duration_ms: self.duration.average(),
            total_duration_ms: self.total_duration_ms,
        }
    }
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
fn aggregate_session_metrics(session: &SessionSnapshot) -> SessionMetricsAggregate {
    let mut aggregate = SessionMetricsAggregate::default();
    for trace in &session.turn_trace_history {
        if !trace_has_canonical_terminal_envelope(trace) {
            continue;
        }
        aggregate.request_count += 1;
        aggregate.model_call_count += count_model_calls(trace);
        aggregate.tool_call_count += count_tool_calls(trace);
        aggregate.hook_call_count += trace.hook_trace_records.len() as u64;
        aggregate.blocked_hook_count += trace
            .hook_trace_records
            .iter()
            .filter(|record| record.blocked)
            .count() as u64;
        aggregate.failed_request_count += u64::from(trace.error.is_some());
        aggregate.retrieval_participation_count += u64::from(trace_uses_retrieval(trace));
        aggregate.input_tokens += trace.input_tokens.unwrap_or(0);
        aggregate.cache_hit_input_tokens += provider_returned_cache_hit_input_tokens(trace);
        aggregate.output_tokens += trace.output_tokens.unwrap_or(0);
        aggregate.total_tokens += trace.total_tokens.unwrap_or(0);
        for hook_trace in &trace.hook_trace_records {
            aggregate.hook_duration.push(Some(hook_trace.elapsed_ms));
            aggregate.total_hook_duration_ms += hook_trace.elapsed_ms;
        }
        aggregate
            .first_token_latency
            .push(trace.first_token_latency_ms);
        aggregate.turn_duration.push(trace.turn_duration_ms);
    }
    aggregate
}

fn trace_has_canonical_terminal_envelope(trace: &TurnTraceRecord) -> bool {
    let has_event_id = trace
        .event_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    let has_event_version = trace
        .event_version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    let is_terminal_event_type = matches!(
        trace.event_type.as_deref().map(str::trim),
        Some("turn.completed" | "turn.failed" | "turn.cancelled")
    );

    has_event_id
        && has_event_version
        && is_terminal_event_type
        && trace.sequence.is_some()
        && trace.emitted_at_ms.is_some()
}

fn merge_monitor_overview(
    overview: &mut ModelMonitorOverview,
    metrics: &SessionMetricsAggregate,
    first_token_latency: &mut AverageAccumulator,
    turn_duration: &mut AverageAccumulator,
    hook_duration: &mut AverageAccumulator,
) {
    overview.request_count += metrics.request_count;
    overview.model_call_count += metrics.model_call_count;
    overview.tool_call_count += metrics.tool_call_count;
    overview.hook_call_count += metrics.hook_call_count;
    overview.blocked_hook_count += metrics.blocked_hook_count;
    overview.failed_request_count += metrics.failed_request_count;
    overview.retrieval_participation_count += metrics.retrieval_participation_count;
    overview.input_tokens += metrics.input_tokens;
    overview.cache_hit_input_tokens += metrics.cache_hit_input_tokens;
    overview.output_tokens += metrics.output_tokens;
    overview.total_tokens += metrics.total_tokens;
    overview.total_hook_duration_ms += metrics.total_hook_duration_ms;
    first_token_latency.sum += metrics.first_token_latency.sum;
    first_token_latency.count += metrics.first_token_latency.count;
    turn_duration.sum += metrics.turn_duration.sum;
    turn_duration.count += metrics.turn_duration.count;
    hook_duration.sum += metrics.hook_duration.sum;
    hook_duration.count += metrics.hook_duration.count;
}

fn provider_dimension_key_and_label(
    trace: &crate::agent::session::TurnTraceRecord,
) -> (String, String) {
    let provider = trace
        .provider_name
        .as_deref()
        .or(trace.provider_requested_name.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty()).map_or_else(|| "unknown-provider".to_string(), str::to_string);
    (provider.clone(), provider)
}

fn model_dimension_key_and_label(
    trace: &crate::agent::session::TurnTraceRecord,
) -> (String, String) {
    let provider = trace
        .provider_name
        .as_deref()
        .or(trace.provider_requested_name.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let model = trace
        .provider_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    match (provider, model) {
        (Some(provider), Some(model)) => {
            let label = format!("{provider}/{model}");
            (label.clone(), label)
        }
        (None, Some(model)) => (model.clone(), model),
        (Some(provider), None) => (provider.clone(), provider),
        (None, None) => ("unknown-model".to_string(), "unknown-model".to_string()),
    }
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
fn count_model_calls(trace: &crate::agent::session::TurnTraceRecord) -> u64 {
    trace.provider_call_records.len().max(1) as u64
}

fn provider_returned_cache_hit_input_tokens(trace: &crate::agent::session::TurnTraceRecord) -> u64 {
    trace
        .provider_call_records
        .iter()
        .filter_map(|record| record.cache_hit_input_tokens)
        .sum()
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
fn count_tool_calls(trace: &crate::agent::session::TurnTraceRecord) -> u64 {
    trace.tool_activities.len() as u64
}

fn trace_uses_retrieval(trace: &crate::agent::session::TurnTraceRecord) -> bool {
    trace
        .build_context_observation
        .as_ref()
        .is_some_and(|observation| {
            // Wave-61 C3.7：已接线进程会多注入一条团队策略 System 消息，按实际条数抬高
            // `message_count > 2` 这个「用了检索」代理判定的阈值（与 trace_timeline 同源）。
            observation.message_count
                > 2 + crate::agent::context::reserved_system_message_extra_count()
                || !observation.prefix_mutation_reasons.is_empty()
                || !observation.semi_stable_context_text.trim().is_empty()
        })
}

fn append_tool_aggregates(
    trace: &crate::agent::session::TurnTraceRecord,
    tools: &mut std::collections::BTreeMap<String, ToolAggregate>,
) {
    for activity in &trace.tool_activities {
        tools.entry(activity.name.clone()).or_insert_with(|| ToolAggregate::new(activity.name.clone(), activity.name.clone())).add_activity(activity);
    }
}

fn append_hook_aggregates(
    trace: &crate::agent::session::TurnTraceRecord,
    hooks: &mut std::collections::BTreeMap<String, HookAggregate>,
) {
    for hook_trace in &trace.hook_trace_records {
        hooks
            .entry(hook_trace.hook_name.clone())
            .or_insert_with(|| {
                HookAggregate::new(hook_trace.hook_name.clone(), hook_trace.hook_name.clone())
            })
            .add_trace(hook_trace);
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wave65_r2_approval_tests;
