use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::sync::{Condvar, Mutex};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;
use uuid::Uuid;

use crate::agent::config::{ProviderRegistryStore, ResolvedProviderSelection};

pub(crate) type DeliveryDedupEntry = (HashMap<String, String>, VecDeque<String>);

pub use crate::agent::orchestration_registry::{default_team_registry, TeamRegistry};
#[cfg(test)]
type TeamState = TeamRegistry;
#[cfg(test)]
pub(crate) use crate::agent::orchestration_registry::DEFAULT_TEAM_REGISTRY as TEAM_STATE;

// ==========================================
// 1. Subagent (子智能体) 契约
// ==========================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentArgs {
    pub prompt: String,
    pub description: String,
    pub run_in_background: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_subagent_id: Option<String>,
    pub fork_context: Option<bool>,
    /// W2（additive）：可选 provider 覆盖；`None` = 继承宿主 provider。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// W2（additive）：可选 model 覆盖；`None` = 继承宿主 model。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// 可选工作区相对写域白名单；`None` = 继承父工作区全写权限，`Some([])` = 严格只读。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    /// 可选工具白名单（支持规范名或模型可见名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// 阶段 ③：可选为写型子智能体创建独立 Git Worktree 隔离目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_worktree: Option<bool>,
    /// 可选人类可读时间预算（如 `"5m"`、`"1h30m"`、`"1d"`）；与正数 `timeout_ms` 互斥。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// 可选壁钟超时（毫秒）；`None` 或 `Some(0)` 表示不设单独壁钟硬超时（仍继承父会话剩余时间预算）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capabilities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent: Option<String>,
    /// 可选子智能体简短名称（如英文人名或角色名，用于界面显示；勿填 UUID）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 可选极短任务说明标签（中文 2-4 字 / 英文 1-2 词，用于界面卡片标签展示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentResult {
    pub subagent_id: String,
    pub status: String,
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

// ==========================================
// 2. Workflow (DAG 任务流编排) 契约
// ==========================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStep {
    pub id: String,
    pub action: String,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowArgs {
    pub name: String,
    pub steps: Vec<WorkflowStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowResult {
    pub workflow_id: String,
    pub executed_steps: Vec<String>,
    pub status: String,
}

// ==========================================
// 3. Agent Teams (花名册 Roster + 邮箱 Mailbox + 消息调度) 契约
// ==========================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeammateStatus {
    /// 预留：异步创建（今天没有任何写入点，不得对外宣称已产生）。
    Provisioning,
    /// 空闲：已登记且有待驱动消息（或刚派生尚未开始跑）。
    Active,
    /// 有 turn 正在执行。
    Running,
    /// 空闲：上一轮 turn 正常收口。
    Inactive,
    /// 上一轮 turn 驱动返回错误（错误文本见 `TeammateMember::last_error`）。
    Failed,
    /// 被 `interrupt_agent` 在下一 drain 边界前停下。
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeammateMember {
    pub target: String,
    pub name: String,
    pub role: String,
    pub status: TeammateStatus,
    pub description: String,
    /// 读时快照：是否有后台驱动线程正在跑该 target（真值源是 `TeamState::driving` 单飞标记）。
    ///
    /// 只由 `list_agents` 在返回前填充；成员表里恒为 `false`，不参与持久化语义。
    #[serde(default)]
    pub is_driving: bool,
    /// 上一轮驱动失败的错误文本；成功收口或被重新驱动时清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// 该队友实际使用的模型名（来自路由解析结果；`None` = 继承默认或未解析）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 最近一轮驱动开始时刻（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// 最近一轮驱动结束时刻（Unix 毫秒；运行中为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    /// 读时快照：当前生效的工作区写域白名单（由 `list_agents` 填充，`Some([])` = 只读）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    /// 最近一条已完成/失败工具的单行摘要（用于实时进度展示；严禁写入 reasoning）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_completed_message: Option<String>,
    /// 当前运行态文案（终态时清空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_status_text: Option<String>,
    /// 最近一轮完成输出的单行摘要（严禁写入 reasoning）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
}

pub use write_scope::{update_teammate_scope_as, update_teammate_scope_as_for_host, UpdateTeammateScopeArgs, UpdateTeammateScopeResult};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnTeammateArgs {
    pub name: String,
    pub role: Option<String>,
    pub description: String,
    pub prompt: String,
    pub context: Option<String>, // fresh | fork
    /// 可选人类可读时间预算（如 `"15m"`、`"2h"`、`"1d"`），受父会话剩余时间单调约束。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// W2（additive）：可选 provider 覆盖；`None` = 继承宿主 provider。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    /// W2（additive）：可选 model 覆盖；`None` = 继承宿主 model。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// 可选工作区相对写域白名单；`None` = 继承父工作区全写权限，`Some([])` = 严格只读。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    /// 可选工具白名单（支持规范名或模型可见名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// P2-5：可选为写型队友创建独立 Git Worktree 隔离目录（并行编译/测试互不干扰，
    /// 改动留在 worktree 内待 Lead 审查合入）。`None`/`Some(false)` = 共享工作区。
    /// 队友的 `session_id` 跨轮固定，故 worktree 路径按它复用而非每轮新建。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capabilities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnTeammateResult {
    /// 返回时**回读**的成员快照（不是登记快照）：驱动已派发则为 `running`，
    /// 空 prompt / 引擎未接线则为 `active`，派生即失败的极端竞态可为 `inactive`。
    pub member: TeammateMember,
    /// 初始 prompt 的派发阶段：`driving`（已派发后台驱动）/ `queued`（仅入队）/
    /// `not_started`（空 prompt 或引擎未接线，未投递任何消息）/ `failed`（投递报错）。
    #[serde(default)]
    pub delivery_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListAgentsResult {
    pub agents: Vec<TeammateMember>,
    /// 当前宿主会话名下的子智能体运行记录（带会话上下文查询时填充）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<SubagentRunRecord>,
}

/// 投递优先级模式：普通排队 (Queue/Followup) vs 紧急插队 (Steer)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageDeliveryMode {
    Queue,
    Steer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageArgs {
    pub target: String,
    pub message: String,
    pub mode: Option<MessageDeliveryMode>, // 默认为 Queue (排队)，可指定 Steer (插队)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageResult {
    /// 消息 id。
    pub message_id: String,
    /// 是否已成功**入队**（历史语义，保持不变；不等于"已被引擎处理"）。
    pub delivered: bool,
    pub mode: MessageDeliveryMode,
    pub pending_inbox_len: usize,
    /// Wave-61 C10.2（additive）：本条消息是否已被引擎消费完成。
    ///
    /// 后台驱动是异步的，入队返回时恒为 `false`；调用方不得把 `delivered=true` 当作
    /// "已处理"。消费失败时整批消息会被放回收件箱（不丢失），并另投一条错误回执给 Lead。
    #[serde(default)]
    pub processed: bool,
    /// Wave-61 C10.2（additive）：投递阶段，`queued`（仅入队）/ `driving`（已派发驱动）。
    #[serde(default)]
    pub delivery_state: String,
}

/// Wave-61 C10.2：投递阶段取值（字符串化，避免新增枚举破坏 `SendMessageResult` 的向后兼容）。
pub const DELIVERY_STATE_QUEUED: &str = "queued";
/// Wave-61 C10.2：已派发后台驱动。
pub const DELIVERY_STATE_DRIVING: &str = "driving";
/// 派生阶段未投递任何消息（空 prompt 或引擎未接线）：不得被读成"已经在跑"。
pub const DELIVERY_STATE_NOT_STARTED: &str = "not_started";
/// 派生阶段投递报错（成员已登记，但初始 prompt 没进收件箱）。
pub const DELIVERY_STATE_FAILED: &str = "failed";
/// P1-B：静默塞纸条入队（不唤醒模型）。
pub const DELIVERY_STATE_SILENT: &str = "silent";
/// P1-B：`delivery_id` 幂等命中（重复投递未二次入队、未二次唤醒）。
pub const DELIVERY_STATE_DEDUPLICATED: &str = "deduplicated";

/// P1-B：带 `delivery_id` 幂等与静默/唤醒双模式的扩展投递参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageOptions {
    pub target: String,
    pub message: String,
    #[serde(default)]
    pub mode: Option<MessageDeliveryMode>,
    #[serde(default)]
    pub delivery_id: Option<String>,
    /// `true` = 静默塞纸条（仅入队不唤醒驱动）；`false` = 唤醒执行。
    #[serde(default)]
    pub silent: bool,
}

/// 单飞标记的 RAII 句柄：**任何**退出路径（成功 / 引擎错误 / panic 展开）都会清除标记；
/// 未显式 `disarm()` 即析构（例如 panic 展开）时，先在持有单飞槽期间将遗留 `Running` 收口为 `Failed`，再释放单飞标记。
struct DrivingGuard {
    target: String,
    disarmed: bool,
    registry: std::sync::Arc<crate::agent::orchestration_registry::TeamRegistry>,
}

impl DrivingGuard {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for DrivingGuard {
    fn drop(&mut self) {
        let mut recovered_panic = false;
        if !self.disarmed {
            let mut teammates = self.registry.teammates();
            if let Some(member) = teammates.as_mut().and_then(|m| m.get_mut(&self.target)) {
                if member.status == TeammateStatus::Running {
                    apply_teammate_status_transition(member, TeammateStatus::Failed);
                    if member.last_error.is_none() {
                        member.last_error = Some("teammate_driver_exited_unexpectedly".to_string());
                    }
                    recovered_panic = true;
                }
            }
        }
        {
            let mut lock = self.registry.driving();
            if let Some(set) = lock.as_mut() {
                set.remove(&self.target);
            }
        }
        {
            let mut lock = self.registry.teammate_last_active_ms();
            lock.get_or_insert_with(HashMap::new)
                .insert(self.target.clone(), now_unix_ms());
        }
        if recovered_panic {
            self.registry.bump_activity();
        }
    }
}

fn is_teammate_interrupted(target: &str) -> bool {
    let target = normalize_target(target);
    crate::agent::orchestration_registry::active_team_registry().interrupted().as_ref().is_some_and(|set| set.contains(&target))
        || crate::agent::orchestration_registry::active_team_registry().teammates().as_ref().and_then(|m| m.get(&target)).is_some_and(|m| m.status == TeammateStatus::Interrupted)
}

/// 尝试占据 target 的单飞标记；返回 `Some(guard)` 表示本次调用负责驱动。
fn begin_driving(target: &str) -> Option<DrivingGuard> {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let inserted = {
        let mut lock = team_reg.driving();
        let set = lock.get_or_insert_with(std::collections::HashSet::new);
        set.insert(target.to_string())
    };
    if !inserted {
        return None;
    }
    touch_teammate_activity(target);
    Some(DrivingGuard {
        target: target.to_string(),
        disarmed: false,
        registry: team_reg,
    })
}

/// 标记某队友被中断（由 `interrupt_agent` 调用），并立即触发该队友在飞 turn 的取消令牌。
/// 固定锁序：`interrupted` → `teammate_cancel_tokens`，消除与 `TeammateCancelGuard::register` 的 TOCTOU 竞态，
/// 并在释放全部锁后再调用 `token.cancel()`。
fn mark_interrupted(target: &str) {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let active_token = {
        let mut interrupted = team_reg.interrupted();
        interrupted
            .get_or_insert_with(std::collections::HashSet::new)
            .insert(target.to_string());
        let tokens = team_reg.teammate_cancel_tokens();
        tokens.as_ref().and_then(|map| map.get(target).map(std::sync::Arc::clone))
    };
    if let Some(token) = active_token {
        token.cancel();
    }
}

struct TeammateCancelGuard {
    target: String,
    token: std::sync::Arc<pony_protocol::budget::CancellationToken>,
}

impl TeammateCancelGuard {
    fn register(target: &str) -> Self {
        let token = std::sync::Arc::new(pony_protocol::budget::CancellationToken::new());
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let already_interrupted = {
            let interrupted = team_reg.interrupted();
            let mut tokens = team_reg.teammate_cancel_tokens();
            tokens
                .get_or_insert_with(HashMap::new)
                .insert(target.to_string(), std::sync::Arc::clone(&token));
            interrupted
                .as_ref()
                .is_some_and(|set| set.contains(target))
        };
        if already_interrupted {
            token.cancel();
        }
        Self {
            target: target.to_string(),
            token,
        }
    }
}

impl Drop for TeammateCancelGuard {
    fn drop(&mut self) {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut tokens = team_reg.teammate_cancel_tokens();
        if let Some(map) = tokens.as_mut() {
            if map
                .get(&self.target)
                .is_some_and(|existing| std::sync::Arc::ptr_eq(existing, &self.token))
            {
                map.remove(&self.target);
            }
        }
    }
}

/// 消费中断标记：返回 `true` 表示该 target 已被中断且标记 hereby 清除。
fn take_interrupted(target: &str) -> bool {
    crate::agent::orchestration_registry::active_team_registry()
        .interrupted()
        .as_mut()
        .is_some_and(|set| set.remove(target))
}

/// 该 target 是否已有驱动在跑（观测用）。
pub fn is_driving(target: &str) -> bool {
    crate::agent::orchestration_registry::active_team_registry()
        .driving()
        .as_ref()
        .is_some_and(|set| set.contains(target))
}

/// Wave-61 C10.2：把整批消息按**原顺序**放回收件箱队首（失败补偿，绝不丢消息）。
fn requeue_messages(target: &str, messages: &[QueuedMessage]) {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut inbox_lock = team_reg.inboxes();
    let inbox_map = inbox_lock.get_or_insert_with(HashMap::new);
    let deque = inbox_map
        .entry(target.to_string())
        .or_default();
    // 逆序 push_front ⇒ 回填后队首顺序与 drain 前一致。
    for message in messages.iter().rev() {
        deque.push_front(message.clone());
    }
    drop(inbox_lock);
    if !messages.is_empty() {
        bump_team_activity();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub content: String,
    pub is_steer: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterruptAgentArgs {
    pub target: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterruptAgentResult {
    pub success: bool,
    pub previous_status: TeammateStatus,
    pub new_status: TeammateStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadInboxArgs {
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadInboxResult {
    pub target: String,
    pub messages: Vec<QueuedMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitAgentArgs {
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitAgentNoProgress {
    pub reason: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitAgentResult {
    pub timed_out: bool,
    pub no_progress: Option<WaitAgentNoProgress>,
}

// ==========================================
// 全局状态管理与双向信道
// ==========================================

/// 当前 Unix 毫秒时间戳（系统时钟早于 UNIX_EPOCH 时退化为 0，不 panic）。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 团队活动边沿：成员状态、消息入队/出队、任务流转都会 bump 版本并唤醒 `wait_agent`。
///
/// 这是 `wait_agent` 的唯一事件来源：等待者记录基线版本，任一边沿发生即返回，
/// 超时返回 `timed_out=true`。绝不返回"没有事件却宣称有进展"的假信号。
#[cfg(test)]
struct TeamActivity {
    version: Mutex<u64>,
    changed: Condvar,
}

#[cfg(test)]
impl TeamActivity {
    fn new() -> Self {
        Self {
            version: Mutex::new(0),
            changed: Condvar::new(),
        }
    }
}

/// 发布一次团队边沿（版本 +1 并唤醒全部等待者，严格作用于当前 `TeamRegistry`）。
fn bump_team_activity() {
    crate::agent::orchestration_registry::active_team_registry().bump_activity();
}

/// 实例级 bump：供单测局部 `TeamActivity` 验证唤醒契约。
#[cfg(test)]
fn bump_activity_instance(activity: &TeamActivity) {
    let mut version = activity
        .version
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *version = version.wrapping_add(1);
    activity.changed.notify_all();
}

/// 读取当前团队活动版本（`wait_agent` 的基线，严格作用于当前 `TeamRegistry`）。
fn team_activity_version() -> u64 {
    crate::agent::orchestration_registry::active_team_registry().activity_version()
}

/// 阻塞等待团队边沿：`baseline` 之后任一次 bump 返回 `true`，超时返回 `false`。
fn wait_for_team_activity(baseline: u64, timeout: Duration) -> bool {
    crate::agent::orchestration_registry::active_team_registry().wait_for_activity(baseline, timeout)
}

/// 实例级等待（单测用局部实例验证"真等待/真唤醒"，不碰进程级全局状态）。
#[cfg(test)]
fn wait_on_team_activity(activity: &TeamActivity, baseline: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut version = activity
        .version
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if *version != baseline {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, _) = activity
            .changed
            .wait_timeout(version, deadline.saturating_duration_since(now))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        version = next;
    }
}

/// 默认子智能体 turn 超时：`0` 表示不设壁钟硬超时，由取消令牌与步数/Token 预算兜底。
const DEFAULT_SUBAGENT_TURN_TIMEOUT_MS: u64 = 0;
/// 名册里的 Lead 伪成员 target（与 `list_agents` / `spawn_teammate` 建队时同源）。
const LEAD_TARGET: &str = "lead";
/// W2：登记某 teammate 实际生效的 provider 选择（派生阶段调用）。
fn set_teammate_provider(target: &str, selection: ResolvedProviderSelection) {
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_providers()
        .get_or_insert_with(HashMap::new)
        .insert(target.to_string(), selection);
}

/// W2：读取某 teammate 的 provider 选择（驱动阶段调用）；无登记 ⇒ `None`（旧行为）。
pub(crate) fn teammate_provider_selection(target: &str) -> Option<ResolvedProviderSelection> {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.teammate_providers();
    lock.as_ref()?.get(target).cloned()
}

/// W3：登记 teammate 最近成功 turn 的子会话 id（`lead` 与空 id 一律忽略）。
///
/// 为什么忽略空 id：`SubagentRunOutcome.session_id` 由引擎给出，空串不构成可恢复会话，
/// 写进去只会让 UI 打开一个"存在但空白"的会话。
fn set_teammate_session(target: &str, session_id: &str) {
    let target = normalize_target(target);
    let session_id = session_id.trim();
    if target == LEAD_TARGET || session_id.is_empty() {
        return;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_sessions()
        .get_or_insert_with(HashMap::new)
        .insert(target, session_id.to_string());
}

/// W3：读取 teammate 最近成功 turn 的子会话 id；未成功运行过 ⇒ `None`。
///
/// `lead` 永无独立会话（`None`）—— 它本身就是宿主主会话。
pub fn teammate_session_id(target: &str) -> Option<String> {
    let target = normalize_target(target);
    if target == LEAD_TARGET {
        return None;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.teammate_sessions();
    lock.as_ref()?.get(&target).cloned()
}

/// D2 修复：由会话 id 反查其归属 teammate target（宿主会话 / 未登记 ⇒ `None`）。
///
/// 供工具层判定 `drain_inbox` 的调用者身份：队友成功 turn 的会话 id 由
/// `set_teammate_session` 登记；宿主会话从不登记 ⇒ 调用者回落 `lead`。
pub fn teammate_target_for_session(session_id: &str) -> Option<String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return None;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.teammate_sessions();
    let map = lock.as_ref()?;
    map.iter()
        .find(|(_, registered)| registered.as_str() == session_id)
        .map(|(target, _)| target.clone())
}

// ==========================================
// 1a. 会话隔离：teammate / team task 的宿主会话归属
// ==========================================

/// 登记 teammate 的宿主会话归属（派生阶段调用；空 host 忽略）。
pub fn set_teammate_host_session(target: &str, host_session_id: &str) {
    let target = normalize_target(target);
    let host_session_id = host_session_id.trim();
    if target.is_empty() || host_session_id.is_empty() || target == LEAD_TARGET {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut lock = team_reg.teammate_host_sessions();
    let map = lock.get_or_insert_with(HashMap::new);
    map.insert(target, host_session_id.to_string());
}

/// 读取 teammate 的宿主会话；无登记 ⇒ `None`（旧记录 / 库层直调）。
pub fn teammate_host_session(target: &str) -> Option<String> {
    let target = normalize_target(target);
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.teammate_host_sessions();
    lock.as_ref()?.get(&target).cloned()
}

/// 把**工具调用的会话 id**解析成「归属的宿主会话 id」。
///
/// - 宿主会话（TUI 主会话 / 桌面会话）⇒ 就是它自己；
/// - 队友子会话（`team-*`，`teammate_target_for_session` 可反查）⇒ 该队友的宿主会话；
/// - 反查不到且非空 ⇒ 自身（无归属的上游，保持可用）。
pub fn host_session_for_caller(session_id: Option<&str>) -> Option<String> {
    let session_id = session_id.map(str::trim).filter(|id| !id.is_empty())?;
    if let Some(target) = teammate_target_for_session(session_id) {
        return teammate_host_session(&target).or_else(|| Some(session_id.to_string()));
    }
    Some(session_id.to_string())
}

/// 某宿主会话名下的 teammate 名册（过滤掉伪成员 `lead` 与其他会话的队友）。
///
/// 与 [`list_agents`] 同源（同一 `TEAM_STATE.teammates` 表与 `is_driving` 判定），只是多一道归属过滤。
pub fn list_agents_for_session(host_session_id: &str) -> Result<ListAgentsResult, String> {
    let host_session_id = host_session_id.trim();
    if host_session_id.is_empty() {
        return list_agents();
    }
    let mut agents = list_agents()?.agents;
    agents.retain(|member| {
        member.target != LEAD_TARGET
            && teammate_host_session(&member.target).as_deref() == Some(host_session_id)
    });
    Ok(ListAgentsResult {
        agents,
        subagents: list_subagent_runs_for_session(host_session_id),
    })
}

/// W3 trace：登记 target 的宿主 traceparent（`lead`/空值/非法值忽略 —— fail-closed 保持 root）。
fn set_teammate_traceparent(target: &str, traceparent: Option<&str>) {
    let Some(traceparent) = traceparent.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    if target == LEAD_TARGET {
        return;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_traceparents()
        .get_or_insert_with(HashMap::new)
        .insert(target.to_string(), traceparent.to_string());
}

/// W3 trace：读取 target 的宿主 traceparent 快照；无登记 ⇒ `None`（队友 turn 自起 root）。
pub(crate) fn teammate_traceparent(target: &str) -> Option<String> {
    if target == LEAD_TARGET {
        return None;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.teammate_traceparents();
    lock.as_ref()?.get(target).cloned()
}

// ==========================================
// 1b. Subagent 运行注册表（TUI Agents 页签可见性）
// ==========================================

/// 子智能体一次运行的终态（`Running` 期间对用户可见为「● 运行中」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRunStatus {
    Running,
    WaitingApproval,
    Completed,
    Failed,
}

impl SubagentRunStatus {
    /// 是否仍在运行（TUI 状态条与页签计数的唯一判据）。
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }

    /// 是否「需要人看一眼」（失败或挂起等待人工审批均需关注）。
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Failed | Self::WaitingApproval)
    }
}

/// 一次子智能体运行的**可见性记录**（进程内，无正文、无输出）。
///
/// 为什么需要它：`subagent_in_workspace_with_context` 预分配了 `subagent-<uuid>` 会话 id，
/// 但此前没有登记到任何花名册 —— TUI 的 Agents 页签与状态条因此完全看不到子智能体
/// （见 ADR `2026-11-25-tui-drawer-ux-and-subagent-visibility`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRunRecord {
    /// 子会话 id（`subagent-<uuid>`；与宿主 `SessionStore` 中的真实历史同一个 id）。
    pub session_id: String,
    /// 面向用户的中文描述（`subagent` 的 `description` 参数）。
    pub description: String,
    pub status: SubagentRunStatus,
    /// 发起子代理的宿主会话 id；`None` = 无会话归属（内部直调，不串到任何 TUI 会话）。
    pub parent_session_id: Option<String>,
    /// 开始时刻（Unix 毫秒）。
    pub started_at_ms: u64,
    /// 失败原因（仅 `Failed` 有值）。
    pub error: Option<String>,
    /// 结束时刻（Unix 毫秒；运行中为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// 最终输出摘要（仅正常完成且非空时有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    /// 该子智能体实际使用的模型名（来自路由解析结果）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    /// 可选子智能体简短显示名称（来自 `SubagentArgs::name`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 可选极短任务说明标签（来自 `SubagentArgs::role`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// 最近一条已完成/失败工具的单行摘要（用于实时进度展示；严禁写入 reasoning）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_completed_message: Option<String>,
    /// 当前运行态文案（进入非运行终态时清空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_status_text: Option<String>,
}

/// 子智能体运行记录的保留上限：超出后淘汰**最早的非运行中**记录。
///
/// 运行中记录永不淘汰（否则「在跑的子代理」会从界面上凭空消失）。
const MAX_SUBAGENT_RUNS: usize = 64;

/// 登记一次「开始运行」的子代理（入口预分配 id 之后立即调用）。
pub fn register_subagent_run(session_id: &str, description: &str, parent_session_id: Option<&str>) {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return;
    }
    let record = SubagentRunRecord {
        session_id: session_id.to_string(),
        description: description.trim().to_string(),
        status: SubagentRunStatus::Running,
        parent_session_id: parent_session_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string),
        started_at_ms: now_unix_ms(),
        error: None,
        finished_at_ms: None,
        output_preview: None,
        model: None,
        preset_id: None,
        name: None,
        role: None,
        last_completed_message: None,
        runtime_status_text: None,
    };
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        let runs = lock.get_or_insert_with(VecDeque::new);
        if let Some(existing) = runs.iter_mut().find(|r| r.session_id == session_id) {
            let preserved_parent = existing.parent_session_id.clone().or(record.parent_session_id);
            *existing = SubagentRunRecord { parent_session_id: preserved_parent, ..record };
        } else {
            runs.push_back(record);
        }
        // 淘汰：只在超过上限时移除**最早的终态**记录；全是运行中则保留（宁可多留几行）。
        while runs.len() > MAX_SUBAGENT_RUNS {
            match runs.iter().position(|run| !run.status.is_running()) {
                Some(index) => {
                    runs.remove(index);
                }
                None => break,
            }
        }
    }
    bump_team_activity();
}


/// 为已登记的子代理运行补充实际解析出的模型名（未知 id 或空白静默忽略）。
pub fn set_subagent_run_model(session_id: &str, model: Option<&str>) {
    let target = session_id.trim();
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return;
    };
    if target.is_empty() {
        return;
    }
    let mut changed = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if record.model.as_deref() != Some(model) {
                record.model = Some(model.to_string());
                changed = true;
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

/// 为已登记的 `SubagentRunRecord` 写入 `name` 与 `role`（去除首尾空白、过滤空串）。
pub fn set_subagent_run_identity(session_id: &str, name: Option<&str>, role: Option<&str>) {
    let target = session_id.trim();
    if target.is_empty() {
        return;
    }
    let normalized_name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let normalized_role = role
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if normalized_name.is_none() && normalized_role.is_none() {
        return;
    }
    let mut changed = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if normalized_name.is_some() && record.name != normalized_name {
                record.name = normalized_name;
                changed = true;
            }
            if normalized_role.is_some() && record.role != normalized_role {
                record.role = normalized_role;
                changed = true;
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

fn normalize_single_line_activity(text: &str, max_chars: usize) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_preview(&collapsed, max_chars)
}

/// 按 `session_id` 同步更新 `SubagentRunRecord` 与 `TeammateMember` 的实时活动快照字段。
///
/// 语义：`Some(Some(s))` 写入截断后的非空单行摘要，`Some(None)` 清空，`None` 保持原值。
pub fn update_agent_live_activity(
    session_id: &str,
    last_completed_message: Option<Option<&str>>,
    runtime_status_text: Option<Option<&str>>,
    output_preview: Option<Option<&str>>,
) {
    let target = session_id.trim();
    if target.is_empty() {
        return;
    }
    let next_last_completed = last_completed_message
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 120)));
    let next_status_text = runtime_status_text
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 120)));
    let next_output_preview = output_preview
        .map(|opt| opt.and_then(|s| normalize_single_line_activity(s, 160)));
    let mut changed = false;
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    // 1. 更新 SubagentRunRecord（先持有 subagent_runs 锁，独立作用域释放）
    {
        let mut lock = team_reg.subagent_runs();
        if let Some(record) = lock
            .as_mut()
            .and_then(|runs| runs.iter_mut().rev().find(|run| run.session_id == target))
        {
            if let Some(ref value) = next_last_completed {
                if record.last_completed_message != *value {
                    record.last_completed_message.clone_from(value);
                    changed = true;
                }
            }
            if let Some(ref value) = next_status_text {
                if record.runtime_status_text != *value {
                    record.runtime_status_text.clone_from(value);
                    changed = true;
                }
            }
            if let Some(ref value) = next_output_preview {
                if record.output_preview != *value {
                    record.output_preview.clone_from(value);
                    changed = true;
                }
            }
        }
    }
    // 2. 先读取成员 target 列表再锁外经 teammate_session_id 匹配，避免跨锁嵌套
    let candidate_targets: Vec<String> = {
        let lock = team_reg.teammates();
        lock.as_ref()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    };
    let matched_targets: Vec<String> = candidate_targets
        .into_iter()
        .filter(|member_target| teammate_session_id(member_target).as_deref() == Some(target))
        .collect();
    if !matched_targets.is_empty() {
        let mut lock = team_reg.teammates();
        if let Some(map) = lock.as_mut() {
            for member_target in matched_targets {
                if let Some(member) = map.get_mut(&member_target) {
                    if let Some(ref value) = next_last_completed {
                        if member.last_completed_message != *value {
                            member.last_completed_message.clone_from(value);
                            changed = true;
                        }
                    }
                    if let Some(ref value) = next_status_text {
                        if member.runtime_status_text != *value {
                            member.runtime_status_text.clone_from(value);
                            changed = true;
                        }
                    }
                    if let Some(ref value) = next_output_preview {
                        if member.output_preview != *value {
                            member.output_preview.clone_from(value);
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    if changed {
        bump_team_activity();
    }
}

/// 读取子代理运行注册表中的当前状态（未知 id 返回 `None`）。
pub fn subagent_run_status(session_id: &str) -> Option<SubagentRunStatus> {
    let target = session_id.trim();
    if target.is_empty() {
        return None;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.subagent_runs();
    lock.as_ref()
        .and_then(|runs| runs.iter().find(|run| run.session_id == target))
        .map(|run| run.status)
}

/// 更新子代理运行态（支持切入 `WaitingApproval` 或恢复 `Running`）。
pub fn set_subagent_run_status(session_id: &str, status: SubagentRunStatus, error: Option<&str>) {
    finish_subagent_run_with_output(session_id, status, error, None);
}

/// 更新一次子代理运行的终态（`Completed` / `Failed`）；未知 id 静默忽略。
pub fn finish_subagent_run(session_id: &str, status: SubagentRunStatus, error: Option<&str>) {
    finish_subagent_run_with_output(session_id, status, error, None);
}

/// 更新一次子代理运行的终态及可选输出摘要，并触发团队活动版本号变更。
pub fn finish_subagent_run_with_output(
    session_id: &str,
    status: SubagentRunStatus,
    error: Option<&str>,
    output_preview: Option<&str>,
) {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return;
    }
    let mut updated = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(runs) = lock.as_mut() {
            if let Some(record) = runs.iter_mut().find(|run| run.session_id == session_id) {
                record.status = status;
                record.error = error.map(str::to_string);
                if status.is_running() {
                    record.finished_at_ms = None;
                } else {
                    if record.finished_at_ms.is_none() {
                        record.finished_at_ms = Some(now_unix_ms());
                    }
                    record.runtime_status_text = None;
                }
                if let Some(preview) = output_preview {
                    record.output_preview = Some(preview.to_string());
                }
                updated = true;
            }
        }
    }
    if updated {
        bump_team_activity();
    }
}

/// 把运行记录的会话 id 从预分配值迁到引擎回传的真实 id。
///
/// 为什么需要：Stub / 自定义引擎可能忽略预分配 id 而回传自己的会话 id；不迁移的话
/// 页签里会留一条**永不结束**的「运行中」记录（用户永远看不到它完成）。
pub fn rebind_subagent_run(from_session_id: &str, to_session_id: &str) {
    let from = from_session_id.trim();
    let to = to_session_id.trim();
    if from.is_empty() || to.is_empty() || from == to {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut lock = team_reg.subagent_runs();
    let Some(runs) = lock.as_mut() else {
        return;
    };
    if let Some(record) = runs.iter_mut().find(|run| run.session_id == from) {
        record.session_id = to.to_string();
    }
}

/// 单次持锁原子完成：rebind session_id + 检查既有态（保留 `WaitingApproval` / `Failed`）
/// + 写入终态与 `output_preview`，消除读-改-写之间的 TOCTOU 覆盖窗口。
pub(crate) fn settle_subagent_run_ok(
    from_session_id: &str,
    to_session_id: &str,
    output_preview: Option<&str>,
) -> (SubagentRunStatus, &'static str, Option<String>) {
    let from = from_session_id.trim();
    let to = to_session_id.trim();
    let target = if to.is_empty() { from } else { to };
    let mut result = (SubagentRunStatus::Completed, "completed", None);
    let mut updated = false;
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_runs();
        if let Some(runs) = lock.as_mut() {
            let record = if !from.is_empty() && !to.is_empty() && from != to {
                if let Some(rec) = runs.iter_mut().find(|run| run.session_id == from) {
                    rec.session_id = to.to_string();
                    Some(rec)
                } else {
                    runs.iter_mut().find(|run| run.session_id == target)
                }
            } else {
                runs.iter_mut().find(|run| run.session_id == target)
            };
            if let Some(record) = record {
                let (final_status, stop_reason, err) = match record.status {
                    SubagentRunStatus::WaitingApproval => (
                        SubagentRunStatus::WaitingApproval,
                        "waiting_approval",
                        record.error.clone(),
                    ),
                    SubagentRunStatus::Failed => {
                        let reason = classify_subagent_stop_reason(record.error.as_deref());
                        (SubagentRunStatus::Failed, reason, record.error.clone())
                    }
                    SubagentRunStatus::Running | SubagentRunStatus::Completed => {
                        (SubagentRunStatus::Completed, "completed", None)
                    }
                };
                record.status = final_status;
                record.error.clone_from(&err);
                if !final_status.is_running() {
                    if record.finished_at_ms.is_none() {
                        record.finished_at_ms = Some(now_unix_ms());
                    }
                    record.runtime_status_text = None;
                }
                if let Some(preview) = output_preview {
                    record.output_preview = Some(preview.to_string());
                }
                result = (final_status, stop_reason, err);
                updated = true;
            }
        }
    }
    if updated {
        bump_team_activity();
    }
    result
}

/// 某宿主会话名下的子代理运行记录（按开始时刻升序，运行中排在后面也无妨——由调用方排序）。
///
/// 无 `parent_session_id` 的记录**不**返回给任何具体会话：内部直调的子代理不得串到
/// TUI 会话的页签里（与 ACP 委派/作业归属同一条纪律）。
pub fn list_subagent_runs_for_session(parent_session_id: &str) -> Vec<SubagentRunRecord> {
    let target = parent_session_id.trim();
    if target.is_empty() {
        return Vec::new();
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = team_reg.subagent_runs();
    lock.as_ref()
        .map(|runs| {
            runs.iter()
                .filter(|run| run.parent_session_id.as_deref() == Some(target))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// wave-37 C3：真实子代理执行入口。
///
/// - 引擎槽为空 → 结构化错误（含 `capability_unavailable`），不再返回伪字符串；
/// - 引擎在位 → 错误（busy/oversize/timeout/引擎失败）原样透传；
/// - 同步调用：成功填 `status:"completed"` + `output:Some(final_text)`；
/// - `run_in_background=true`：spawn 线程执行并立即返回 `status:"running"` +
///   `output:None`，后台结果仅记录日志后丢弃。
///   `workflow()` 保持 wave-38 范围现状，勿动。
pub fn subagent(args: SubagentArgs) -> Result<SubagentResult, String> {
    subagent_in_workspace(args, None)
}

/// Wave-61 C8.3：显式工作区根的子代理入口（`None` = 引擎自行解析）。
///
/// 桌面宿主的真实工作区在 `ToolRouter.workspace_root`（`tools.rs:1358`），并不等于
/// `compute_default_workspace_root()`；由 tools 层把该根传进来，子代理才能继承父会话的
/// 项目指令与项目技能（wave-58 F1-5）。许可门与错误契约与 [`subagent`] 完全一致
/// （`subagent` 只是本函数 `None` 的薄封装，旧签名保留给既有测试）。
pub fn subagent_in_workspace(
    args: SubagentArgs,
    workspace_root: Option<&std::path::Path>,
) -> Result<SubagentResult, String> {
    subagent_in_workspace_with_provider(args, workspace_root, None)
}

/// W2：带宿主 provider 继承/显式覆盖的子代理入口（兼容包装）。
///
/// 不携带会话归属上下文：workspace id / 父会话 id 缺失，由引擎回落既有解析链。
/// 工具层入口应改用 [`subagent_in_workspace_with_context`]。
pub fn subagent_in_workspace_with_provider(
    args: SubagentArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
) -> Result<SubagentResult, String> {
    subagent_in_workspace_with_context(args, workspace_root, host_selection, None, None)
}

/// 带**完整会话归属**的子代理入口（实现体）。
///
/// 在 [`subagent_in_workspace_with_provider`] 之上补齐三件事：
/// - `session_id` 由本层预分配并下传引擎，`SubagentResult.subagent_id` 与真实子会话同一个 id；
/// - `parent_session_id` / `workspace_id` 让引擎继承父会话的 workspace 绑定；
/// - `args.fork_context` 原样进入请求，由引擎决定是否 seed 父历史。
///
/// 许可门 / 前后台语义 / provider 解析与旧入口逐字一致。
fn default_subagent_denied_tools() -> Vec<String> { crate::agent::subagent_runtime::DEFAULT_SUBAGENT_DENIED_TOOLS.iter().map(|s| (*s).to_string()).collect() }
fn normalize_optional_allowed_tools(tools: Option<Vec<String>>) -> Option<Vec<String>> { tools.map(|v| v.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()) }
pub(crate) use write_scope::peer_write_scopes_for_session;
use write_scope::{
    apply_teammate_timeout_to_policy, resolve_delegated_timeout_ms,
    set_teammate_allowed_tools, set_teammate_parent_policy, set_teammate_use_worktree,
    set_teammate_write_scopes, should_requeue_on_drive_error, teammate_allowed_tools,
    teammate_parent_policy, teammate_use_worktree, teammate_write_scopes, touch_teammate_activity,
};

pub fn subagent_in_workspace_with_context(
    args: SubagentArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
    parent_session_id: Option<&str>,
    workspace_id: Option<&str>,
) -> Result<SubagentResult, String> {
    subagent_in_workspace_with_cancellation(
        args,
        workspace_root,
        host_selection,
        parent_session_id,
        workspace_id,
        None,
    )
}

fn settle_background_subagent(
    bg_id: &str,
    bg_parent_session_id: Option<&str>,
    run_description: &str,
    result: Result<crate::agent::subagent_runtime::SubagentRunOutcome, String>,
) {
    let settled_at_ms = now_unix_ms();
    match result {
        Ok(outcome) => {
            let resolved_id = if outcome.session_id.trim().is_empty() {
                bg_id.to_string()
            } else {
                outcome.session_id
            };
            let preview = truncate_preview(&outcome.final_text, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS);
            let (_final_status, stop_reason, existing_error) =
                settle_subagent_run_ok(bg_id, &resolved_id, preview.as_deref());
            if let Some(parent_id) = bg_parent_session_id.map(str::trim).filter(|s| !s.is_empty()) {
                record_subagent_settlement(SubagentSettlementNotice {
                    parent_session_id: parent_id.to_string(),
                    subagent_id: resolved_id,
                    description: run_description.to_string(),
                    stop_reason: stop_reason.to_string(),
                    output_preview: preview,
                    error: existing_error,
                    settled_at_ms,
                    actor_kind: Some(SettlementActorKind::Subagent),
                });
            }
        }
        Err(err) => {
            eprintln!("[subagent] background turn failed ({bg_id}): {err}");
            finish_subagent_run_with_output(
                bg_id,
                SubagentRunStatus::Failed,
                Some(err.as_str()),
                None,
            );
            if let Some(parent_id) = bg_parent_session_id.map(str::trim).filter(|s| !s.is_empty()) {
                let stop_reason = classify_subagent_stop_reason(Some(err.as_str())).to_string();
                record_subagent_settlement(SubagentSettlementNotice {
                    parent_session_id: parent_id.to_string(),
                    subagent_id: bg_id.to_string(),
                    description: run_description.to_string(),
                    stop_reason,
                    output_preview: None,
                    error: Some(err),
                    settled_at_ms,
                    actor_kind: Some(SettlementActorKind::Subagent),
                });
            }
        }
    }
}

fn run_turn_request_catching_panic(
    engine: &dyn crate::agent::subagent_runtime::SubagentTurnEngine,
    request: &crate::agent::subagent_runtime::SubagentRunRequest<'_>,
    panic_prefix: &str,
) -> Result<crate::agent::subagent_runtime::SubagentRunOutcome, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        engine.run_turn_request(request)
    })) {
        Ok(res) => res,
        Err(payload) => Err(format_panic_error(panic_prefix, &*payload)),
    }
}

fn emit_teammate_settlement(
    target: &str,
    stop_reason: &str,
    output_preview: Option<String>,
    error: Option<String>,
) {
    let Some(host) = teammate_host_session(target) else {
        return;
    };
    let desc = crate::agent::orchestration_registry::active_team_registry()
        .teammates()
        .as_ref()
        .and_then(|m| m.get(target))
        .map_or_else(|| target.to_string(), |m| m.name.clone());
    let sid = teammate_session_id(target).unwrap_or_else(|| format!("teammate-{target}"));
    record_teammate_settlement(SubagentSettlementNotice {
        parent_session_id: host,
        subagent_id: sid,
        description: desc,
        stop_reason: stop_reason.to_string(),
        output_preview,
        error,
        settled_at_ms: now_unix_ms(),
        actor_kind: Some(SettlementActorKind::Teammate),
    });
}

pub fn subagent_in_workspace_with_cancellation(
    args: SubagentArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
    parent_session_id: Option<&str>,
    workspace_id: Option<&str>,
    parent_cancellation: Option<&std::sync::Arc<pony_protocol::budget::CancellationToken>>,
) -> Result<SubagentResult, String> {
    // 禁止嵌套派生兜底（即使工具面被绕过或直接调用编排入口，仍 fail-closed）。
    if crate::agent::subagent_runtime::current_subagent_depth()
        >= crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
    {
        return Err(format!(
            "subagent_recursion_denied: nested subagent spawning is disabled (max depth {})",
            crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
        ));
    }
    let plan = crate::agent::subagent_fork::plan_subagent_session_target(
        args.fork_from.as_deref(), args.fork_context, args.resume_subagent_id.as_deref(), parent_session_id, args.use_worktree.unwrap_or(false),
    )?;
    let in_mem_bound_preset = { let team_reg = crate::agent::orchestration_registry::active_team_registry(); let lock = team_reg.subagent_runs(); if let Some(runs) = lock.as_ref() { crate::agent::subagent_fork::validate_subagent_target_ownership(parent_session_id, &plan, runs.iter())?; runs.iter().find(|r| r.session_id == plan.session_id).and_then(|r| r.preset_id.clone()) } else { None } };
    let (subagent_id, fork_from_session_id, mut worktree_reuse, resume_existing) = (plan.session_id, plan.fork_from_session_id, plan.worktree_reuse, plan.resume_existing);
    let resume_bound_preset = if resume_existing { in_mem_bound_preset.or_else(|| crate::agent::subagent_runtime::active_subagent_engine().and_then(|e| e.bound_preset_id(&subagent_id))) } else { None };
    let call_mode = if fork_from_session_id.is_some() { crate::agent::subagent_preset::SubagentCallMode::Fork } else if resume_existing { crate::agent::subagent_preset::SubagentCallMode::Resume { bound_preset_id: resume_bound_preset.as_deref() } } else { crate::agent::subagent_preset::SubagentCallMode::Fresh };
    let resolved_preset = crate::agent::subagent_preset::resolve_subagent_call_preset(workspace_root, args.preset.as_deref(), call_mode)?;
    let ext_agent_id = external_agent::validate_external_agent_args(args.external_agent.as_deref(), args.provider_id.as_deref(), args.model_id.as_deref(), args.model.as_deref(), args.tier.as_deref(), args.fork_from.as_deref(), args.fork_context.unwrap_or(false), args.resume_subagent_id.as_deref(), None)?;
    let merged = crate::agent::subagent_preset::merge_preset_with_call(resolved_preset.as_ref(), default_subagent_denied_tools(), crate::agent::subagent_preset::PresetCallOverlay { write_scopes: args.write_scopes, use_worktree: args.use_worktree, allowed_tools: normalize_optional_allowed_tools(args.allowed_tools), model: args.model, tier: args.tier, reasoning_effort: args.reasoning_effort, max_tool_followups: None })?;
    let (normalized_write_scopes, use_worktree, normalized_allowed_tools, denied_tools, effective_max_followups) = (merged.write_scopes, merged.use_worktree, merged.allowed_tools, merged.denied_tools, merged.max_tool_followups);
    if resume_existing { worktree_reuse = use_worktree; }
    if let Some(ext_agent_id) = ext_agent_id { return external_agent::dispatch_external_subagent(ext_agent_id, subagent_id, args.prompt, args.description, args.run_in_background.unwrap_or(false), use_worktree, worktree_reuse, args.timeout.as_deref(), args.timeout_ms, resolved_preset.map(|p| p.id), workspace_root, parent_session_id, parent_cancellation); }
    let default_policy = if fork_from_session_id.is_some() || resume_existing { delegation_bridge::OrchestrationDelegationDefaultPolicy::PreserveHostSelection } else { delegation_bridge::OrchestrationDelegationDefaultPolicy::PreferWorkhorsePool };
    let delegation = delegation_bridge::resolve_orchestration_delegation(host_selection, &delegation_bridge::DelegationArgsOverlay { provider_id: args.provider_id.as_deref(), model_id: args.model_id.as_deref(), model: merged.model.as_deref(), tier: merged.tier.as_deref(), required_capabilities: args.required_capabilities.as_deref(), reasoning_effort: merged.reasoning_effort.as_deref(), default_policy })?;
    let (selection, resolved_model, resolved_tier, applied_effort, fallback_reason) = match delegation { Some(d) => (Some(d.selection), Some(d.resolved_model), d.resolved_tier, d.applied_reasoning_effort, d.fallback_reason), None => (None, None, None, None, None) };

    // W3 trace：**派发时**捕获宿主当前 turn 的 traceparent（同步与后台两条路径都继承同一 trace）。
    // P3：工具层若已预创建 `tool.call` span，这里拿到的是该 span —— 子 turn 因此成为工具的子节点。
    let parent_traceparent = crate::agent::otel::current_traceparent();

    let engine = crate::agent::subagent_runtime::active_subagent_engine().ok_or_else(|| {
        "capability_unavailable: subagent engine not wired (HostTurnEngine missing)".to_string()
    })?;
    // 入口门（oversize / busy）：**只对不自持门的引擎**生效。
    //
    // Wave-61 C.1：`HostTurnEngine::run_turn` 内部已持门（`gates_concurrency_internally()`
    // 返回 true），入口若再持门则一次调用扣两个许可 → 有效并发从 2 掉到 1。因此对自持引擎
    // 跳过入口门（许可唯一真源＝引擎）。
    // 注入式引擎（测试 Stub / 宿主自定义）默认不自持，入口门必须兜住 —— wave-37 C3.2
    // 契约要求「Stub 引擎注入场景下 busy/oversize 契约同样生效」（t3_j / t3_k 的锚点）。
    let gate = if engine.gates_concurrency_internally() {
        (None, None)
    } else if let Some(scope) = crate::agent::subagent_runtime::active_subagent_scope() {
        (Some(scope.gate_enter(&args.prompt)?), None)
    } else {
        (None, Some(crate::agent::subagent_runtime::subagent_gate_enter(&args.prompt)?))
    };
    let effective_timeout_ms = resolve_delegated_timeout_ms(args.timeout.as_deref(), args.timeout_ms)?;
    let is_bg = args.run_in_background.unwrap_or(false);
    let fork_context = fork_from_session_id.is_some();
    // TUI Agents 页签的可见性来源：预分配 id 之后立即登记「运行中」，两条路径收尾时更新终态。
    let run_description = args.description.clone();
    register_subagent_run(&subagent_id, &run_description, parent_session_id);
    set_subagent_run_identity(&subagent_id, args.name.as_deref(), args.role.as_deref());
    set_subagent_run_model(&subagent_id, resolved_model.as_deref());
    if let Some(p) = resolved_preset.as_ref() { if let Some(runs) = crate::agent::orchestration_registry::active_team_registry().subagent_runs().as_mut() { if let Some(r) = runs.iter_mut().find(|r| r.session_id == subagent_id) { r.preset_id = Some(p.id.clone()); } } }

    if is_bg {
        let bg_id = subagent_id.clone();
        let bg_root = workspace_root.map(std::path::Path::to_path_buf);
        let bg_prompt = args.prompt;
        let bg_parent_session_id = parent_session_id.map(str::to_string);
        let bg_workspace_id = workspace_id.map(str::to_string);
        let bg_write_scopes = normalized_write_scopes;
        let bg_allowed_tools = normalized_allowed_tools;
        let bg_denied_tools = denied_tools;
        let bg_cancellation = parent_cancellation.cloned();
        let bg_description = run_description;
        let inherited_isolation = crate::agent::runtime_isolation::active_isolation_scope();
        let inherited_team = crate::agent::orchestration_registry::active_team_registry();
        let inherited_scope = crate::agent::subagent_runtime::active_subagent_scope();
        let inherited_depth = crate::agent::subagent_runtime::current_subagent_depth();
        let bg_parent_policy = crate::agent::subagent_runtime::current_parent_execution_policy();
        std::thread::spawn(move || {
            let run_body = move || {
            let _scope_ctx = inherited_scope
                .map(crate::agent::subagent_runtime::enter_active_subagent_scope);
            let _depth_ctx = crate::agent::subagent_runtime::enter_subagent_depth(inherited_depth);
            // 后台 turn 全程占许可（仅非自持引擎会携带 Some）。
            let _gate = gate;
            let request = crate::agent::subagent_runtime::SubagentRunRequest {
                prompt: &bg_prompt,
                timeout_ms: effective_timeout_ms,
                workspace_root: bg_root.as_deref(),
                provider_selection: selection.as_ref(),
                parent_traceparent: parent_traceparent.as_deref(),
                session_id: Some(&bg_id),
                parent_session_id: bg_parent_session_id.as_deref(),
                workspace_id: bg_workspace_id.as_deref(),
                fork_context,
                fork_from_session_id: fork_from_session_id.as_deref(),
                resume_existing,
                priority: crate::agent::priority_queue::SubagentPriority::Normal,
                queue_wait: None,
                write_scopes: bg_write_scopes.as_deref(),
                allowed_tools: bg_allowed_tools.as_deref(),
                denied_tools: Some(bg_denied_tools.as_slice()),
                max_tool_followups: effective_max_followups,
                max_tokens: None,
                cancellation: bg_cancellation.as_ref(),
                use_worktree,
                worktree_reuse,
                role_preset: None,
                peer_write_scopes: None,
                parent_execution_policy: bg_parent_policy.as_ref(), is_teammate: false, preset: resolved_preset.as_ref(),
            };
            let result = run_turn_request_catching_panic(engine.as_ref(), &request, "subagent_panicked");
            settle_background_subagent(&bg_id, bg_parent_session_id.as_deref(), &bg_description, result);
            };
            if let Some(iso) = inherited_isolation {
                iso.enter_arc(run_body);
            } else {
                crate::agent::orchestration_registry::with_team_registry(inherited_team, run_body);
            }
        });
        return Ok(SubagentResult {
            subagent_id,
            status: "running".to_string(),
            output: None,
            resolved_model,
            resolved_tier,
            reasoning_effort: applied_effort,
            fallback_reason,
        });
    }

    // 同步路径：许可 guard 活到本次调用结束（仅非自持引擎会携带 Some）。
    let _gate = gate;
    let sync_parent_policy = crate::agent::subagent_runtime::current_parent_execution_policy();
    let request = crate::agent::subagent_runtime::SubagentRunRequest {
        prompt: &args.prompt,
        timeout_ms: effective_timeout_ms,
        workspace_root,
        provider_selection: selection.as_ref(),
        parent_traceparent: parent_traceparent.as_deref(),
        session_id: Some(&subagent_id),
        parent_session_id,
        workspace_id,
        fork_context,
        fork_from_session_id: fork_from_session_id.as_deref(),
        resume_existing,
        priority: crate::agent::priority_queue::SubagentPriority::Normal,
        queue_wait: None,
        write_scopes: normalized_write_scopes.as_deref(),
        allowed_tools: normalized_allowed_tools.as_deref(),
        denied_tools: Some(denied_tools.as_slice()),
        max_tool_followups: effective_max_followups,
        max_tokens: None,
        cancellation: parent_cancellation,
        use_worktree,
        worktree_reuse,
        role_preset: None,
        peer_write_scopes: None,
        parent_execution_policy: sync_parent_policy.as_ref(), is_teammate: false, preset: resolved_preset.as_ref(),
    };
    match run_turn_request_catching_panic(engine.as_ref(), &request, "subagent_panicked") {
        Ok(outcome) => {
            // P2：引擎回传真实会话 id 时以它为准（Stub 引擎可能忽略预分配 id）；
            // 为空才回落预分配值，保证返回值永远可检索。
            let resolved_id = if outcome.session_id.trim().is_empty() {
                subagent_id.clone()
            } else {
                outcome.session_id
            };
            // 引擎换 id 时把运行记录一并迁移（否则页签里会留一条永不结束的「运行中」）。
            let preview = truncate_preview(&outcome.final_text, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS);
            let (_final_status, status_label, _existing_error) =
                settle_subagent_run_ok(&subagent_id, &resolved_id, preview.as_deref());
            Ok(SubagentResult {
                subagent_id: resolved_id,
                status: status_label.to_string(),
                output: Some(outcome.final_text),
                resolved_model,
                resolved_tier,
                reasoning_effort: applied_effort,
                fallback_reason,
            })
        }
        Err(err) => {
            finish_subagent_run_with_output(
                &subagent_id,
                SubagentRunStatus::Failed,
                Some(err.as_str()),
                None,
            );
            Err(err)
        }
    }
}

/// W2：按宿主继承 + 显式覆盖解析子代理/队友实际使用的 provider 选择。
///
/// 语义（task-8 冻结契约）：
/// 1. 无显式 `provider_id`：`host` 必须存在，否则 `Err("missing_host_provider_selection")`；
///    存在则 clone 宿主（`model_id` 若给出再覆盖 model）。
/// 2. 显式 `provider_id` 且等于 `host.requested_name` / `host.provider_name`：用宿主 base
///    （同样只按 `model_id` 覆盖 model）。
/// 3. 显式 `provider_id` 指向其它 provider：在本机 provider 注册表
///    （[`ProviderRegistryStore::new`] 的 `load_view().providers`）里按 id 或 name 查找；
///    找不到 ⇒ `Err("unknown_provider")`；找到 ⇒ 用该 provider 的 id 走
///    [`ProviderRegistryStore::resolve_selection`]（`model_id` 一并作为入参）。
/// 4. 最后统一应用 `model_id` 覆盖（含宿主分支），保证“只换模型不换 provider”。
pub fn resolve_teammate_provider_selection(
    host: Option<&ResolvedProviderSelection>,
    provider_id: Option<&str>,
    model_id: Option<&str>,
) -> Result<ResolvedProviderSelection, String> {
    let requested_provider = provider_id.map(str::trim).filter(|value| !value.is_empty());
    let requested_model = model_id.map(str::trim).filter(|value| !value.is_empty());

    let mut selection = match (host, requested_provider) {
        (_, None) => host.cloned().ok_or_else(|| {
            "missing_host_provider_selection: 未注入宿主 provider 选择，且未显式指定 provider"
                .to_string()
        })?,
        (Some(host), Some(requested))
            if host.requested_name == requested || host.provider_name == requested =>
        {
            host.clone()
        }
        (_, Some(requested)) => {
            let store = ProviderRegistryStore::new();
            let view = store.load_view();
            let provider_id = view
                .providers
                .iter()
                .find(|provider| provider.id == requested || provider.name == requested)
                .map(|provider| provider.id.clone())
                .ok_or_else(|| {
                    format!("unknown_provider: provider `{requested}` 不在本机 provider 注册表中")
                })?;
            store.resolve_selection(Some(provider_id.as_str()), requested_model)
        }
    };

    if let Some(model) = requested_model {
        selection.model = model.to_string();
    }
    Ok(selection)
}

/// W2：`host_selection=None` 且无显式覆盖 ⇒ legacy（`None`，引擎自行解析）；
/// 其余情况必须解析成功（失败即 `Err`，调用方据此**前置失败**）。
fn resolve_optional_teammate_provider_selection(
    host_selection: Option<&ResolvedProviderSelection>,
    provider_id: Option<&str>,
    model_id: Option<&str>,
) -> Result<Option<ResolvedProviderSelection>, String> {
    let provider_id = provider_id.map(str::trim).filter(|value| !value.is_empty());
    let model_id = model_id.map(str::trim).filter(|value| !value.is_empty());
    if host_selection.is_none() && provider_id.is_none() && model_id.is_none() {
        return Ok(None);
    }
    resolve_teammate_provider_selection(host_selection, provider_id, model_id).map(Some)
}

pub fn workflow(_args: WorkflowArgs) -> Result<WorkflowResult, String> {
    if crate::agent::subagent_runtime::current_subagent_depth()
        >= crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
    {
        return Err(format!(
            "subagent_recursion_denied: nested workflow execution is disabled (max depth {})",
            crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
        ));
    }
    Err(
        "workflow_unimplemented: legacy workflow stub has been disabled; use pony-workflow crate instead"
            .to_string(),
    )
}

/// 派生队友（**纯登记**，不含投递/驱动）。
///
/// 库层语义保持 wave-61 之前不变：冻结用例
/// （`tests/pa110_teams_acceptance.rs:209`、`tests/teammate_e2e_communication_test.rs`）
/// 依赖「派生本身不往收件箱塞消息」这一可观测事实。模型可见的工具入口用
/// [`spawn_teammate_in_workspace`]（登记 + 投递初始 prompt + 驱动）。
pub fn spawn_teammate(args: SpawnTeammateArgs) -> Result<SpawnTeammateResult, String> {
    let (mut result, _target, _prompt) = register_teammate(args, &TeamCaller::lead())?;
    // 纯登记不做任何投递：显式声明「初始 prompt 未派发」，不靠默认值猜。
    result.delivery_state = DELIVERY_STATE_NOT_STARTED.to_string();
    Ok(result)
}

/// Wave-61 C7 + C8.3：派生队友并在引擎在位时**真实启动**它的首个 turn。
///
/// 注册成员后把 `args.prompt` 作为首条消息投递进该队友收件箱并（引擎在位时）后台驱动一次
/// —— 否则模型收到 `status:ok` 却没人真正开始工作，与 `workflow` 桩同类的假能力
/// （L3-A/L3-P 裁决 BLOCKING-1）。无引擎时保持纯登记（fail-closed，不伪造进展）。
pub fn spawn_teammate_in_workspace(
    args: SpawnTeammateArgs,
    workspace_root: Option<&std::path::Path>,
) -> Result<SpawnTeammateResult, String> {
    spawn_teammate_in_workspace_with_provider(args, workspace_root, None)
}

/// W2：带宿主 provider 继承/显式覆盖的队友生成入口（实现体）。
///
/// 与 [`spawn_teammate_in_workspace`] 的唯一差别是**先解析 provider 选择**：
/// - 解析失败 ⇒ 直接 `Err`，**不登记成员、不投递、不起后台驱动**（失败前置）；
/// - 解析成功 ⇒ 登记成员后把选择写入 `TeamState::teammate_providers`，后续
///   [`drive_teammate_turn_in`] 驱动该队友时按同一选择建栈；
/// - `host_selection=None` 且 `args` 无覆盖 ⇒ legacy（不写选择，引擎自行解析）。
pub fn spawn_teammate_in_workspace_with_provider(
    args: SpawnTeammateArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
) -> Result<SpawnTeammateResult, String> {
    spawn_teammate_in_workspace_with_provider_as(
        args,
        workspace_root,
        host_selection,
        &TeamCaller::lead(),
    )
}

/// 以显式调用者身份派生队友（**工具层必须走本入口**：只有 Team Lead 可派生）。
///
/// 为什么需要 `_as`：旧入口按 Lead 代理，工具层若沿用它，队友调用 `spawn_teammate`
/// 也会被当作 Lead 放行 —— 授权形同虚设（审计 P0-3 的同类问题）。
pub fn spawn_teammate_in_workspace_with_provider_as(
    args: SpawnTeammateArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
    caller: &TeamCaller,
) -> Result<SpawnTeammateResult, String> {
    spawn_teammate_in_workspace_with_provider_for_host_as(
        args,
        workspace_root,
        host_selection,
        None,
        caller,
    )
}

/// 带显式宿主会话归属的队友派生入口（在启动后台驱动前原子登记 `teammate_host_session`，消除 TOCTOU）。
pub fn spawn_teammate_in_workspace_with_provider_for_host_as(
    args: SpawnTeammateArgs,
    workspace_root: Option<&std::path::Path>,
    host_selection: Option<&ResolvedProviderSelection>,
    host_session_id: Option<&str>,
    caller: &TeamCaller,
) -> Result<SpawnTeammateResult, String> {
    // 0) 防嵌套派生兜底 + 写域白名单校验前置（fail-fast）。
    if crate::agent::subagent_runtime::current_subagent_depth()
        >= crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
    {
        return Err(format!(
            "subagent_recursion_denied: nested teammate spawning is disabled (max depth {})",
            crate::agent::subagent_runtime::SUBAGENT_RECURSION_DEPTH_LIMIT
        ));
    }
    let tm_mode = if args.context.as_deref().is_some_and(|c| c.trim().eq_ignore_ascii_case("fork")) { crate::agent::subagent_preset::SubagentCallMode::Fork } else { crate::agent::subagent_preset::SubagentCallMode::Fresh };
    let resolved_preset = crate::agent::subagent_preset::resolve_subagent_call_preset(workspace_root, args.preset.as_deref(), tm_mode)?;
    let merged = crate::agent::subagent_preset::merge_preset_with_call(resolved_preset.as_ref(), default_subagent_denied_tools(), crate::agent::subagent_preset::PresetCallOverlay { write_scopes: args.write_scopes.clone(), use_worktree: args.use_worktree, allowed_tools: normalize_optional_allowed_tools(args.allowed_tools.clone()), model: args.model.clone(), tier: args.tier.clone(), reasoning_effort: args.reasoning_effort.clone(), max_tool_followups: None })?;
    let (normalized_write_scopes, normalized_allowed_tools) = (merged.write_scopes, merged.allowed_tools);
    let ext_agent_id = external_agent::validate_external_agent_args(args.external_agent.as_deref(), args.provider_id.as_deref(), args.model_id.as_deref(), args.model.as_deref(), args.tier.as_deref(), None, false, None, args.context.as_deref())?;
    let (selection, resolved_model, resolved_tier, applied_effort, fallback_reason) = if let Some(ref ext_id) = ext_agent_id { (None, Some(format!("acp:{ext_id}")), None, None, None) } else {
        let default_policy = if args.context.as_deref().is_some_and(|c| c.trim().eq_ignore_ascii_case("fork")) { delegation_bridge::OrchestrationDelegationDefaultPolicy::PreserveHostSelection } else { delegation_bridge::OrchestrationDelegationDefaultPolicy::PreferWorkhorsePool };
        let delegation = delegation_bridge::resolve_orchestration_delegation(host_selection, &delegation_bridge::DelegationArgsOverlay { provider_id: args.provider_id.as_deref(), model_id: args.model_id.as_deref(), model: merged.model.as_deref(), tier: merged.tier.as_deref(), required_capabilities: args.required_capabilities.as_deref(), reasoning_effort: merged.reasoning_effort.as_deref(), default_policy })?;
        match delegation { Some(d) => (Some(d.selection), Some(d.resolved_model), d.resolved_tier, d.applied_reasoning_effort, d.fallback_reason), None => (None, None, None, None, None) }
    };
    // W3 trace：**派发时**捕获宿主当前 turn 的 traceparent（此刻仍在宿主 turn 的活动上下文内）。
    let parent_traceparent = crate::agent::otel::current_traceparent();

    // P1-1 TOCTOU 防护：在 register_teammate 向 TEAM_STATE.teammates 公开目标之前预写入写域与工具白名单（按规范 target 键）。
    let pre_target = normalize_target(&args.name);
    let prev_scopes = if pre_target.is_empty() { None } else { teammate_write_scopes(&pre_target) };
    let prev_tools = if pre_target.is_empty() { None } else { teammate_allowed_tools(&pre_target) };
    let prev_worktree = if pre_target.is_empty() { None } else { Some(teammate_use_worktree(&pre_target)) };
    let prev_parent_policy = if pre_target.is_empty() { None } else { teammate_parent_policy(&pre_target) };
    let prev_external_agent = if pre_target.is_empty() { None } else { external_agent::teammate_external_agent(&pre_target) };
    let captured_parent_policy = apply_teammate_timeout_to_policy(crate::agent::subagent_runtime::current_parent_execution_policy(), args.timeout.as_deref())?;
    let declared_use_worktree = if merged.use_worktree { Some(true) } else { args.use_worktree };
    if !pre_target.is_empty() {
        set_teammate_write_scopes(&pre_target, normalized_write_scopes.clone());
        set_teammate_allowed_tools(&pre_target, normalized_allowed_tools.clone());
        set_teammate_use_worktree(&pre_target, declared_use_worktree);
        set_teammate_parent_policy(&pre_target, captured_parent_policy.clone());
        external_agent::set_teammate_external_agent(&pre_target, ext_agent_id.clone());
    }
    let auto_drive = ext_agent_id.is_some() || crate::agent::subagent_runtime::active_subagent_engine().is_some();
    let (result, target, initial_prompt) = match register_teammate(args, caller) {
        Ok(ok) => ok,
        Err(err) => {
            if !pre_target.is_empty() {
                set_teammate_write_scopes(&pre_target, prev_scopes); set_teammate_allowed_tools(&pre_target, prev_tools);
                set_teammate_use_worktree(&pre_target, prev_worktree); set_teammate_parent_policy(&pre_target, prev_parent_policy);
                external_agent::set_teammate_external_agent(&pre_target, prev_external_agent);
            }
            return Err(err);
        }
    };
    external_agent::set_teammate_external_session(&target, None); external_agent::set_teammate_external_last_reply(&target, None);
    if let Some(host) = host_session_id { set_teammate_host_session(&target, host); }
    if let Some(selection) = selection { set_teammate_provider(&target, selection); }
    if let Some(model_name) = resolved_model.as_deref() { set_teammate_model(&target, Some(model_name)); }
    if target != pre_target {
        set_teammate_write_scopes(&target, normalized_write_scopes); set_teammate_allowed_tools(&target, normalized_allowed_tools);
        set_teammate_use_worktree(&target, declared_use_worktree); set_teammate_parent_policy(&target, captured_parent_policy);
        external_agent::set_teammate_external_agent(&target, ext_agent_id);
    }
    // W3 trace：同名 target 再派生时覆盖（与 provider/会话登记同源语义）。
    if let Some(parent_traceparent) = parent_traceparent {
        set_teammate_traceparent(&target, Some(parent_traceparent.as_str()));
    }

    // Wave-61 C7：引擎在位时把初始 prompt 投递并驱动（复用 send_message 的入队 + 后台
    // drive 通路，不新造存储；无引擎时保持纯登记，行为与既有 `spawn_teammate` 一致）。
    //
    // B1795535505312：投递结果（`queued` / `driving`）必须回传模型，否则「派生成功」会被
    // 读成「已经开始干活」——这正是原事故里 Lead 误判队友在跑的直接成因。
    let mut result = result;
    if auto_drive && !initial_prompt.trim().is_empty() {
        match send_message_in_workspace(
            SendMessageArgs {
                target: target.clone(),
                message: initial_prompt,
                mode: Some(MessageDeliveryMode::Queue),
            },
            workspace_root,
        ) {
            Ok(sent) => result.delivery_state = sent.delivery_state,
            Err(err) => {
                // 成员已登记但初始 prompt 没进收件箱：如实标记，不伪造成已派发。
                result.delivery_state = DELIVERY_STATE_FAILED.to_string();
                set_teammate_error(&target, Some(err));
            }
        }
    }

    // 回读运行态：`result.member` 是登记快照（恒 `active`），模型据此无法判断驱动是否真的
    // 起来了。这里在返回前用名册真值覆盖一次，`status` / `is_driving` / `last_error` 同源。
    if let Some(snapshot) = teammate_snapshot(&target) { result.member = snapshot; }
    result.resolved_model = resolved_model; result.resolved_tier = resolved_tier;
    result.reasoning_effort = applied_effort; result.fallback_reason = fallback_reason;
    Ok(result)
}

/// D1 修复：teammate target 的**唯一归一化规则**（trim + 小写 + 空格转连字符）。
///
/// 登记（`register_teammate`）与所有查找（send / interrupt / drain）必须逐字共用本函数：
/// 此前只有登记侧归一化，`list_agents` 又同时暴露 `name="Lead"` 与 `target="lead"`，
/// 模型拿 name 当 target 发送即 `Teammate target not found`（2026-11-07 trace 实证）。
pub fn normalize_target(raw: &str) -> String {
    raw.trim().to_lowercase().replace(' ', "-")
}

pub use naming::format_teammate_display_name;

/// 成员上限：防止递归派生把进程拖死。
const MAX_TEAM_MEMBERS: usize = 16;

/// 登记队友（成员表 + 独立收件箱）并返回 (结果, target, 初始 prompt)。
///
/// 仅 Lead 可派生；同名成员绝不静默覆盖；成员数量有硬上限。
fn register_teammate(
    args: SpawnTeammateArgs,
    caller: &TeamCaller,
) -> Result<(SpawnTeammateResult, String, String), String> {
    caller.require_resolved()?;
    if !caller.is_lead {
        return Err(format!(
            "spawn_teammate requires the Team Lead; caller `{}` is a teammate",
            caller.name
        ));
    }
    let initial_prompt = args.prompt.clone();
    let target = normalize_target(&args.name);
    if target.is_empty() {
        return Err("teammate name must not be empty".to_string());
    }
    if target == LEAD_TARGET {
        return Err("teammate name `lead` is reserved".to_string());
    }
    let member = TeammateMember {
        target: target.clone(),
        name: format_teammate_display_name(&args.name),
        role: args.role.unwrap_or_else(|| "teammate".to_string()),
        status: TeammateStatus::Active,
        description: args.description,
        is_driving: false,
        last_error: None,
        model: None,
        started_at_ms: None,
        finished_at_ms: None, preset_id: args.preset.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        write_scopes: None,
        last_completed_message: None,
        runtime_status_text: None,
        output_preview: None,
    };

    // 1. 在独立的作用域内先完成 `TEAM_STATE.teammates` 登记，立即释放锁
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.teammates();
        let map = lock.get_or_insert_with(HashMap::new);
        map.entry(LEAD_TARGET.to_string()).or_insert_with(|| TeammateMember {
            target: LEAD_TARGET.to_string(),
            name: "Lead".to_string(),
            role: "lead".to_string(),
            status: TeammateStatus::Running,
            description: "Team Lead Orchestrator".to_string(),
            is_driving: false,
            last_error: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None, preset_id: None,
            write_scopes: None,
            last_completed_message: None,
            runtime_status_text: None,
            output_preview: None,
        });
        if map.contains_key(&target) {
            return Err(format!(
                "teammate `{target}` already exists; names are not silently replaced"
            ));
        }
        let teammate_count = map.keys().filter(|key| key.as_str() != LEAD_TARGET).count();
        if teammate_count >= MAX_TEAM_MEMBERS {
            return Err(format!(
                "team member limit {MAX_TEAM_MEMBERS} reached; interrupt an existing teammate first"
            ));
        }
        map.insert(target.clone(), member.clone());
    }

    // 2. 初始化该 Agent 的独立收件箱（无锁嵌套，避免跨 Mutex 死锁）。
    //    Wave-61 C7：同时为 `lead` 建箱 —— 队友 turn 的回执与错误都要投递到 lead 收件箱，
    //    `lead` 是建队时必定存在的伪成员（与 `list_agents` 同源），其收件箱必须同源初始化。
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut inbox_lock = team_reg.inboxes();
        let inbox_map = inbox_lock.get_or_insert_with(HashMap::new);
        inbox_map
            .entry(LEAD_TARGET.to_string())
            .or_default();
        inbox_map.insert(target.clone(), VecDeque::new());
    }
    // P1-B：同名重建队友并重置收件箱时，同步清空旧生命周期的 delivery_id 去重记录。
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut dedup_lock = team_reg.delivery_dedups();
        if let Some(map) = dedup_lock.as_mut() {
            map.remove(&target);
        }
    }

    // 预分配并登记该队友的固定会话 id：
    // - 驱动每轮复用同一会话 ⇒ 队友跨轮保留上下文（不再是每轮失忆的新会话）；
    // - 首轮 turn 内部即可由 session_id 反查成员身份 ⇒ 队友调用团队工具时不会被当成 Lead 放行。
    let teammate_session = format!(
        "team-{}-{}",
        target,
        &Uuid::new_v4().simple().to_string()[..8]
    );
    set_teammate_session(&target, &teammate_session);

    bump_team_activity();
    Ok((
        SpawnTeammateResult {
            member,
            delivery_state: DELIVERY_STATE_NOT_STARTED.to_string(),
            resolved_model: None,
            resolved_tier: None,
            reasoning_effort: None,
            fallback_reason: None,
        },
        target,
        initial_prompt,
    ))
}

pub fn list_agents() -> Result<ListAgentsResult, String> {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut lock = team_reg.teammates();
    if lock.is_none() {
        let mut map = HashMap::new();
        map.insert(
            "lead".to_string(),
            TeammateMember {
                target: "lead".to_string(),
                name: "Lead".to_string(),
                role: "lead".to_string(),
                status: TeammateStatus::Running,
                description: "Team Lead Orchestrator".to_string(),
                is_driving: false,
                last_error: None,
                model: None,
                started_at_ms: None,
                finished_at_ms: None, preset_id: None,
                write_scopes: None,
                last_completed_message: None,
                runtime_status_text: None,
                output_preview: None,
            },
        );
        *lock = Some(map);
    }
    let mut agents: Vec<TeammateMember> = lock
        .get_or_insert_with(HashMap::new)
        .values()
        .cloned()
        .collect();
    // 锁已在此作用域结束后释放（下面 `drop`），避免与 `TEAM_STATE.driving` 形成嵌套。
    drop(lock);
    agents.sort_by(|left, right| left.target.cmp(&right.target));
    for member in &mut agents {
        member.is_driving = is_driving(&member.target);
        if member.target != LEAD_TARGET { member.write_scopes = teammate_write_scopes(&member.target); }
    }
    Ok(ListAgentsResult {
        agents,
        subagents: Vec::new(),
    })
}

/// 支持排队 (Queue) 与插队 (Steer) 发送消息。
///
/// Wave-61 C7.1：入队成功后，若子代理引擎在位则**后台**驱动一次队友 turn ——
/// 让 `send_message` 产生真实效果（不再是"只入队却永远没人跑"的假能力）。
/// 无引擎时仅入队（fail-closed）。工作区根见 [`send_message_in_workspace`]。
pub fn send_message(args: SendMessageArgs) -> Result<SendMessageResult, String> {
    send_message_in_workspace(args, None)
}

/// Wave-61 C7.1 + C8.3：入队后若子代理引擎在位，**后台**驱动一次队友 turn，
/// 让 `send_message` 在模型可见路径上产生真实效果（而不是只入队却永远没人跑）。
/// 无引擎时仅入队（保持 fail-closed，不伪造成功）。
/// 库层发送入口（**无**宿主归属上下文）：保留既有语义，供内部自投与既有库层调用方使用。
pub fn send_message_in_workspace(
    args: SendMessageArgs,
    workspace_root: Option<&std::path::Path>,
) -> Result<SendMessageResult, String> {
    send_message_in_workspace_inner(args, workspace_root, enqueue_message)
}

/// 带宿主会话归属校验的发送入口（**模型可见路径必须走这一支**）。
///
/// `caller_host` 为调用者的宿主会话：跨会话目标一律拒绝，杜绝会话 A 触发会话 B 的队友 turn。
pub fn send_message_in_workspace_for_host(
    args: SendMessageArgs,
    workspace_root: Option<&std::path::Path>,
    caller_host: Option<&str>,
) -> Result<SendMessageResult, String> {
    send_message_in_workspace_inner(args, workspace_root, |args| {
        enqueue_message_in_host(args, caller_host)
    })
}

fn run_teammate_drive_loop(
    drive_target: &str,
    owner: Option<&std::path::Path>,
    guard: DrivingGuard,
    inherited_scope: Option<std::sync::Arc<crate::agent::subagent_runtime::SubagentRuntimeScope>>,
    inherited_depth: u32,
    inherited_parent_policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
) {
    let _scope_ctx = inherited_scope
        .map(crate::agent::subagent_runtime::enter_active_subagent_scope);
    let _depth_ctx = crate::agent::subagent_runtime::enter_subagent_depth(inherited_depth);
    let _policy_ctx =
        crate::agent::subagent_runtime::enter_parent_execution_policy(inherited_parent_policy);
    let mut active_guard = Some(guard);
    while let Some(mut guard) = active_guard.take() {
        let loop_res = drive_loop_in(drive_target, owner);
        guard.disarm();
        drop(guard);
        match loop_res {
            Ok(()) => {
                // 消除「drain 返回空 → drop(guard)」窗口内的并发入队丢唤醒竞态。
                if inbox_pending_len(drive_target) > 0 && !is_teammate_interrupted(drive_target) {
                    active_guard = begin_driving(drive_target);
                }
            }
            Err(err) => {
                eprintln!("[team] teammate drive failed ({drive_target}): {err}");
                break;
            }
        }
    }
}

fn send_message_in_workspace_inner<F>(
    args: SendMessageArgs,
    workspace_root: Option<&std::path::Path>,
    enqueue: F,
) -> Result<SendMessageResult, String>
where
    F: FnOnce(SendMessageArgs) -> Result<(SendMessageResult, String), String>,
{
    let (mut result, drive_target) = enqueue(args)?;

    if drive_target != LEAD_TARGET && (external_agent::teammate_external_agent(&drive_target).is_some() || crate::agent::subagent_runtime::active_subagent_engine().is_some()) {
        // Wave-61 C10.1：**每 target 单飞**。已有驱动在跑时只入队并返回，由在跑的循环消费；
        // 绝不为同一 target 派生第二个 detached 线程（会造成并发多驱动与状态抖动）。
        if let Some(guard) = begin_driving(&drive_target) {
            // Wave-61 C10-A2：新驱动启动前清掉**残留**的中断标记，防止历史标记把本次驱动
            // 在检查点 #1 直接打断（空转地把消息留在收件箱、状态卡 `Running`）。
            let _ = take_interrupted(&drive_target);
            let owner = workspace_root.map(std::path::Path::to_path_buf);
            let inherited_isolation = crate::agent::runtime_isolation::active_isolation_scope();
            let inherited_team = crate::agent::orchestration_registry::active_team_registry();
            let inherited_scope = crate::agent::subagent_runtime::active_subagent_scope();
            let inherited_depth = crate::agent::subagent_runtime::current_subagent_depth();
            let inherited_parent_policy =
                crate::agent::subagent_runtime::current_parent_execution_policy();
            // C10.3：进入驱动前先置 `Running`（`Active` 由入队/派生阶段给出，收口回 `Inactive`）。
            set_teammate_status(&drive_target, TeammateStatus::Running);
            std::thread::spawn(move || {
                let run_driver = move || {
                    run_teammate_drive_loop(
                        &drive_target,
                        owner.as_deref(),
                        guard,
                        inherited_scope,
                        inherited_depth,
                        inherited_parent_policy,
                    );
                };
                if let Some(iso) = inherited_isolation {
                    iso.enter_arc(run_driver);
                } else {
                    crate::agent::orchestration_registry::with_team_registry(inherited_team, run_driver);
                }
            });
            result.delivery_state = DELIVERY_STATE_DRIVING.to_string();
        }
    }

    Ok(result)
}

/// P1-B：单次持锁原子预占 `(target, delivery_id)` 幂等槽。
/// 返回 `Err(existing_msg_id)` 表示命中历史重复投递；返回 `Ok(())` 表示已成功占位。
fn claim_team_dedup(target: &str, delivery_id: &str, claimed_msg_id: &str) -> Result<(), String> {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut guard = team_reg.delivery_dedups();
    let map = guard.get_or_insert_with(HashMap::new);
    let (entries, order) = map.entry(target.to_string()).or_default();
    if let Some(existing) = entries.get(delivery_id) {
        return Err(existing.clone());
    }
    while order.len() >= crate::agent::mailbox::MAX_DEDUP_IDS_PER_TARGET {
        if let Some(evicted) = order.pop_front() {
            entries.remove(&evicted);
        }
    }
    order.push_back(delivery_id.to_string());
    entries.insert(delivery_id.to_string(), claimed_msg_id.to_string());
    Ok(())
}

/// P1-B：入队失败时回滚先前占位的 `delivery_id`，避免失败调用永久污染重试。
fn rollback_team_dedup(target: &str, delivery_id: &str, claimed_msg_id: &str) {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut guard = team_reg.delivery_dedups();
    if let Some(map) = guard.as_mut() {
        if let Some((entries, order)) = map.get_mut(target) {
            if entries.get(delivery_id).map(String::as_str) == Some(claimed_msg_id) {
                entries.remove(delivery_id);
                order.retain(|id| id != delivery_id);
            }
        }
    }
}

/// P1-B：支持 `delivery_id` 并发原子幂等与 `silent`（静默塞纸条不唤醒）双模式的队友消息投递。
pub fn send_message_with_options(opts: SendMessageOptions) -> Result<SendMessageResult, String> {
    send_message_with_options_in_workspace(opts, None)
}

/// P1-B：工作区版双模式幂等队友消息投递。
pub fn send_message_with_options_in_workspace(
    opts: SendMessageOptions,
    workspace_root: Option<&std::path::Path>,
) -> Result<SendMessageResult, String> {
    let normalized_target = normalize_target(&opts.target);
    let mode = opts.mode.unwrap_or(MessageDeliveryMode::Queue);
    if opts.message.len() > MAX_TEAM_MESSAGE_BYTES {
        return Err(format!(
            "team message exceeds {MAX_TEAM_MESSAGE_BYTES} bytes"
        ));
    }
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let lock = team_reg.teammates();
        let map = lock.as_ref().ok_or_else(|| "No active team".to_string())?;
        if !map.contains_key(&normalized_target) {
            return Err(format!("Teammate target not found: {normalized_target}"));
        }
    }

    let delivery_id = opts
        .delivery_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let msg_id = format!("msg-{}", Uuid::new_v4());

    // 先在单锁内原子占位，消除多线程同 delivery_id 的 check-then-record TOCTOU 竞态。
    if let Some(ref did) = delivery_id {
        if let Err(existing_id) = claim_team_dedup(&normalized_target, did, &msg_id) {
            let pending = {
                let team_reg = crate::agent::orchestration_registry::active_team_registry();
                let inbox_lock = team_reg.inboxes();
                inbox_lock
                    .as_ref()
                    .and_then(|m| m.get(&normalized_target))
                    .map_or(0, VecDeque::len)
            };
            return Ok(SendMessageResult {
                message_id: existing_id,
                delivered: true,
                mode,
                pending_inbox_len: pending,
                processed: false,
                delivery_state: DELIVERY_STATE_DEDUPLICATED.to_string(),
            });
        }
    }

    if opts.silent {
        let push_res: Result<usize, String> = {
            let team_reg = crate::agent::orchestration_registry::active_team_registry();
            let mut inbox_lock = team_reg.inboxes();
            let inbox_map = inbox_lock.get_or_insert_with(HashMap::new);
            let deque = inbox_map
                .entry(normalized_target.clone())
                .or_default();
            if deque.len() >= crate::agent::mailbox::MAX_INBOX_DEPTH_PER_TARGET {
                Err("mailbox_full".to_string())
            } else {
                let queued_msg = QueuedMessage {
                    id: msg_id.clone(),
                    content: opts.message,
                    is_steer: mode == MessageDeliveryMode::Steer,
                };
                match mode {
                    MessageDeliveryMode::Steer => deque.push_front(queued_msg),
                    MessageDeliveryMode::Queue => deque.push_back(queued_msg),
                }
                Ok(deque.len())
            }
        };
        match push_res {
            Ok(len) => {
                bump_team_activity();
                return Ok(SendMessageResult {
                    message_id: msg_id,
                    delivered: true,
                    mode,
                    pending_inbox_len: len,
                    processed: false,
                    delivery_state: DELIVERY_STATE_SILENT.to_string(),
                });
            }
            Err(err) => {
                if let Some(ref did) = delivery_id {
                    rollback_team_dedup(&normalized_target, did, &msg_id);
                }
                return Err(err);
            }
        }
    }

    match send_message_in_workspace(
        SendMessageArgs {
            target: normalized_target.clone(),
            message: opts.message,
            mode: Some(mode),
        },
        workspace_root,
    ) {
        Ok(res) => {
            if let Some(ref did) = delivery_id {
                let team_reg = crate::agent::orchestration_registry::active_team_registry();
                let mut guard = team_reg.delivery_dedups();
                if let Some((entries, _)) = guard.as_mut().and_then(|m| m.get_mut(&normalized_target)) {
                    entries.insert(did.clone(), res.message_id.clone());
                }
            }
            Ok(res)
        }
        Err(err) => {
            if let Some(ref did) = delivery_id {
                rollback_team_dedup(&normalized_target, did, &msg_id);
            }
            Err(err)
        }
    }
}

/// Wave-61 C10.1：驱动循环（由后台线程执行，配合 [`DrivingGuard`] 单飞）。
///
/// `loop { drain → 空则退出 → run_turn → 投递回执 }`，直到收件箱为空才结束；失败由
/// [`drive_teammate_turn_in`] 做「放回队首 + 置 Inactive + 投递错误回执」补偿后返回 Err，
/// 本循环随即停止（把剩下的工作留给下一次 `send_message` 触发）。
#[expect(clippy::needless_continue, reason = "显式 continue 标注循环跳过分支以增强控制流可读性")]
fn drive_loop_in(target: &str, workspace_root: Option<&std::path::Path>) -> Result<(), String> {
    // Wave-61 C10-A2：以「收件箱为空」为**唯一**正常退出条件。
    // - 成功：处理完一批后继续 drain —— turn 在途期间新到的消息（因 `TEAM_STATE.driving` 单飞不会
    //   另起驱动）由此被同一循环消费，绝不滞留；
    // - 失败：`drive_teammate_turn_in` 已按 C10.2 把整批原序放回队首并置 `Inactive`，
    //   这里立即 `?` 退出（避免 `subagent_busy` / `prompt_too_large` 这类确定性失败自旋），
    //   消息留在收件箱等待下一次 `send_message` 或外部驱动；
    // - 中断：`take_interrupted` 命中时单批驱动返回 `Ok(None)`，循环随之结束；
    // - `TEAM_STATE.driving` 标记由调用方持有的 `DrivingGuard` 清除，覆盖成功/失败/panic 全部路径。
    loop {
        match drive_teammate_turn_in(target, workspace_root)? {
            Some(_reply) => continue,
            None => return Ok(()),
        }
    }
}

/// 纯入队 seam：只把消息写进目标收件箱，**不触发**任何驱动/状态机副作用。
///
/// 这是队列层入口：`send_message_in_workspace`（以及库层 `send_message`）在调用本函数
/// 拿到结果后，才按需把 `Running` 置位并派生后台 drive；因此：
/// - 需要「只验证排队 / 插队顺序」的调用方（含契约测试）用本 seam，观测面不含驱动竞态；
/// - 需要「入队即真实驱动」的调用方用 `send_message_in_workspace`。
///
/// 返回 `(入队结果, 目标 target)`，便于驱动方复用同一 target 文本。
/// 库层入队入口（**无**宿主归属上下文）：保留既有语义，供内部自投（驱动循环回执、
/// settlement、派生初始 prompt）与既有库层调用方使用。
///
/// 跨会话归属门只作用于**模型可见入口**（`enqueue_message_in_host` /
/// `send_message_in_workspace_for_host`）——工具层才拿得到调用者的宿主会话，
/// 归属判定必须在那一层做，不能在无上下文的库层默认拒绝。
pub fn enqueue_message(args: SendMessageArgs) -> Result<(SendMessageResult, String), String> {
    enqueue_message_unchecked(args)
}

/// 带宿主会话归属校验的入队入口（**模型可见路径必须走这一支**）。
///
/// `caller_host` 为调用者的宿主会话；`None` ⇒ 拒绝触碰任何具名 teammate。
pub fn enqueue_message_in_host(
    args: SendMessageArgs,
    caller_host: Option<&str>,
) -> Result<(SendMessageResult, String), String> {
    ensure_target_in_caller_host(caller_host, &args.target)?;
    enqueue_message_unchecked(args)
}

/// 内部入队（**不**做宿主归属校验）：仅供已在本进程内确证归属的调用方使用。
fn enqueue_message_unchecked(
    args: SendMessageArgs,
) -> Result<(SendMessageResult, String), String> {
    // D1 修复：查找前按登记侧同一规则归一化（"Lead"/"Probe Agent" 等 name 写法亦可命中）。
    let mut args = args;
    args.target = normalize_target(&args.target);
    if args.message.len() > MAX_TEAM_MESSAGE_BYTES {
        return Err(format!(
            "team message exceeds {MAX_TEAM_MESSAGE_BYTES} bytes"
        ));
    }
    let mode = args.mode.unwrap_or(MessageDeliveryMode::Queue);
    let msg_id = format!("msg-{}", Uuid::new_v4());

    // 1. 检验目标并更新状态，立即释放 `TEAM_STATE.teammates` 锁
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.teammates();
        let map = lock.as_mut().ok_or_else(|| "No active team".to_string())?;
        let member = map
            .get_mut(&args.target)
            .ok_or_else(|| format!("Teammate target not found: {}", args.target))?;

        // 新消息一律把「无 turn 在跑」的成员拉回可驱动状态：`Inactive`（上一轮成功）、
        // `Failed`（上一轮报错）、`Interrupted`（被中断）都允许重试；只有 `Running`
        // 保持不动（在途 turn 由当前驱动的 drain 边界消费新消息）。
        match mode {
            MessageDeliveryMode::Steer => {
                if member.status != TeammateStatus::Running
                    && member.status != TeammateStatus::Provisioning
                {
                    apply_teammate_status_transition(member, TeammateStatus::Running);
                }
            }
            MessageDeliveryMode::Queue => {
                if member.status == TeammateStatus::Inactive
                    || member.status == TeammateStatus::Failed
                    || member.status == TeammateStatus::Interrupted
                {
                    member.status = TeammateStatus::Active;
                }
            }
        }
    }

    // 2. 独立获取 `TEAM_STATE.inboxes` 锁并推入队列，绝不与 `TEAM_STATE.teammates` 双重嵌套
    let len = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut inbox_lock = team_reg.inboxes();
        let inbox_map = inbox_lock.get_or_insert_with(HashMap::new);
        let deque = inbox_map
            .entry(args.target.clone())
            .or_default();

        let queued_msg = QueuedMessage {
            id: msg_id.clone(),
            content: args.message,
            is_steer: mode == MessageDeliveryMode::Steer,
        };

        match mode {
            MessageDeliveryMode::Steer => {
                deque.push_front(queued_msg);
            }
            MessageDeliveryMode::Queue => {
                deque.push_back(queued_msg);
            }
        }
        deque.len()
    };

    bump_team_activity();

    Ok((
        SendMessageResult {
            message_id: msg_id,
            delivered: true,
            mode,
            pending_inbox_len: len,
            processed: false,
            delivery_state: DELIVERY_STATE_QUEUED.to_string(),
        },
        args.target,
    ))
}

/// 统一队友状态迁移与计时维护：进入 `Running` 时重置起止时间，进入终态时冻结 `finished_at_ms`。
fn apply_teammate_status_transition(member: &mut TeammateMember, next: TeammateStatus) -> bool {
    if next == TeammateStatus::Running {
        if member.status == TeammateStatus::Running
            && member.started_at_ms.is_some()
            && member.finished_at_ms.is_none()
        {
            return false;
        }
        member.started_at_ms = Some(now_unix_ms());
        member.finished_at_ms = None;
        member.status = next;
        return true;
    }
    let mut changed = member.status != next;
    if matches!(
        next,
        TeammateStatus::Inactive | TeammateStatus::Failed | TeammateStatus::Interrupted
    ) && member.started_at_ms.is_some()
        && member.finished_at_ms.is_none()
    {
        member.finished_at_ms = Some(now_unix_ms());
        changed = true;
    }
    member.status = next;
    changed
}

/// 队友状态写入（独立作用域持锁，绝不与收件箱锁嵌套，避免锁序反转）。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
fn set_teammate_status(target: &str, status: TeammateStatus) {
    let mut touch_activity = false;
    update_teammate(target, |member| {
        let was_running = member.status == TeammateStatus::Running;
        if !apply_teammate_status_transition(member, status.clone()) {
            return false;
        }
        if status == TeammateStatus::Running || was_running {
            touch_activity = true;
        }
        true
    });
    if touch_activity {
        touch_teammate_activity(target);
    }
}

/// 记录队友实际解析出的模型名；与状态写入同源、同一把锁。
fn set_teammate_model(target: &str, model: Option<&str>) {
    let next = model
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);
    update_teammate(target, |member| {
        if member.model == next {
            return false;
        }
        member.model.clone_from(&next);
        true
    });
}

/// 记录（或清空）上一轮驱动的失败文本；与状态写入同源、同一把锁。
fn set_teammate_error(target: &str, error: Option<String>) {
    update_teammate(target, |member| {
        if member.last_error == error {
            return false;
        }
        member.last_error = error;
        true
    });
}

/// 单点成员变更入口：`mutate` 返回 `true` 才算「有变化」，并统一 bump 团队活动版本
/// （`wait_agent` 的边沿等待依赖它）。
fn update_teammate(target: &str, mutate: impl FnOnce(&mut TeammateMember) -> bool) {
    let mut changed = false;
    if let Some(map) = crate::agent::orchestration_registry::active_team_registry().teammates().as_mut() {
        if let Some(member) = map.get_mut(target) {
            changed = mutate(member);
        }
    }
    if changed {
        bump_team_activity();
    }
}

/// 成员读时快照：克隆成员表里的登记项，并按 `TEAM_STATE.driving` 单飞标记填充 `is_driving`。
///
/// 锁序：先取 `TEAM_STATE.teammates` 克隆后**释放**，再取 `TEAM_STATE.driving` —— 与
/// `interrupt_agent_as`「先 is_driving 再 teammates」的既有顺序一起保证永不嵌套。
fn teammate_snapshot(target: &str) -> Option<TeammateMember> {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut member = team_reg.teammates().as_ref()?.get(target).cloned()?;
    member.is_driving = is_driving(target);
    Some(member)
}

/// 打断正在运行的智能体（保留其信箱队列）
pub fn interrupt_agent(args: InterruptAgentArgs) -> Result<InterruptAgentResult, String> {
    interrupt_agent_as(args, &TeamCaller::lead())
}

/// 以显式调用者身份中断队友：**只有 Team Lead 可中断**（队友不得中断 Lead 或兄弟成员）。
///
/// 库层入口（无宿主上下文），供 Tauri / 旧库调用方使用。
pub fn interrupt_agent_as(
    args: InterruptAgentArgs,
    caller: &TeamCaller,
) -> Result<InterruptAgentResult, String> {
    interrupt_agent_inner(args, caller, None, HostEnforcement::Unchecked)
}

/// 带宿主会话归属校验的中断入口（**模型可见路径必须走这一支**）。
///
/// 与 [`interrupt_agent_as`] 的差异：强制开启宿主校验（fail-closed）：
/// - `caller_host` 缺失或空白 ⇒ 拒绝（绝不因为缺宿主上下文而跳过归属门）；
/// - 命中后台 subagent ⇒ 核对 `subagent_run.parent_session_id == caller_host`（不走 `teammate_host_sessions`，
///   避免误拒同宿主的后台 subagent）；
/// - 命中队友 ⇒ 走 `ensure_target_in_caller_host`。
pub fn interrupt_agent_as_for_host(
    args: InterruptAgentArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
) -> Result<InterruptAgentResult, String> {
    interrupt_agent_inner(args, caller, caller_host, HostEnforcement::Enforce)
}

fn interrupt_agent_inner(
    args: InterruptAgentArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
    host_enforcement: HostEnforcement,
) -> Result<InterruptAgentResult, String> {
    caller.require_resolved()?;
    if !caller.is_lead {
        return Err(format!(
            "interrupt_agent requires the Team Lead; caller `{}` is a teammate",
            caller.name
        ));
    }
    let verified_host = if matches!(host_enforcement, HostEnforcement::Enforce) {
        let host = caller_host
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                "team tool requires a known host session; refusing to interrupt agents without verified ownership"
                    .to_string()
            })?;
        Some(host)
    } else {
        None
    };
    let raw_target = args.target.trim().to_string();
    let normalized_target = normalize_target(&args.target);
    // subagent 分支与队友分支共用**同一归一化口径**（此前 subagent 用未归一化的 raw_target，
    // 同一 target 文本在两条分支匹配结果可能不一致）。
    let matched_subagent: Option<(String, bool, Option<String>)> = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let lock = team_reg.subagent_runs();
        lock.as_ref().and_then(|runs| {
            runs.iter()
                .find(|run| {
                    run.session_id == raw_target
                        || normalize_target(&run.session_id) == normalized_target
                })
                .map(|run| {
                    (
                        run.session_id.clone(),
                        run.status.is_running(),
                        run.parent_session_id.clone(),
                    )
                })
        })
    };
    if let Some((subagent_id, was_running, parent_session_id)) = matched_subagent {
        if let Some(host) = verified_host {
            match parent_session_id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
                Some(owner) if owner == host => {}
                Some(owner) => {
                    return Err(format!(
                        "subagent `{subagent_id}` belongs to another host session (`{owner}`); cross-session access is denied"
                    ));
                }
                None => {
                    return Err(format!(
                        "subagent `{subagent_id}` has no host session registration; refusing cross-session access"
                    ));
                }
            }
        }
        if let Some(engine) = crate::agent::subagent_runtime::active_subagent_engine() {
            let _ = engine.cancel_session(&subagent_id);
        }
        if was_running {
            finish_subagent_run_with_output(
                &subagent_id,
                SubagentRunStatus::Failed,
                Some("subagent_cancelled"),
                None,
            );
        }
        return Ok(InterruptAgentResult {
            success: true,
            previous_status: if was_running {
                TeammateStatus::Running
            } else {
                TeammateStatus::Inactive
            },
            new_status: TeammateStatus::Interrupted,
        });
    }

    // 未命中 subagent 时再校验 teammate 归属（若误放于 subagent 之前，后台 subagent 会被当成无主 teammate 拒掉）。
    if let Some(host) = verified_host {
        ensure_target_in_caller_host(Some(host), &normalized_target)?;
    }

    // D1 修复：与登记侧同一归一化（is_driving / 成员表 / 中断标记三处共用同一 target）。
    let mut args = args;
    args.target = normalize_target(&args.target);
    // Wave-61 C10-A2 回归修正：先读「是否真有驱动在跑」。
    // - 在跑：置一次性中断标记，驱动循环会在下一次 drain 边界前停下（C7.4）；
    // - 空闲：**只**翻状态位，不写标记 —— 否则残留标记会被下一次 `send_message` 派生的
    //   驱动在检查点 #1 误消费，导致消息滞留、成员永久卡 `Running`。
    // 说明：`is_driving` 使用独立的 `driving` 字段锁，且在取 `teammates` 字段锁**之前**调用，
    // 避免与驱动线程形成锁嵌套（无锁序反转）。
    let inflight_drive = is_driving(&args.target);

    let (prev, new_status) = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.teammates();
        let map = lock.as_mut().ok_or_else(|| "No active team".to_string())?;
        let member = map
            .get_mut(&args.target)
            .ok_or_else(|| format!("Teammate target not found: {}", args.target))?;
        let prev = member.status.clone();
        // B1795535505312：中断是独立终态，不得与「正常收口」共用 `Inactive`。
        apply_teammate_status_transition(member, TeammateStatus::Interrupted);
        (prev, TeammateStatus::Interrupted)
    };

    if inflight_drive {
        mark_interrupted(&args.target);
    }

    Ok(InterruptAgentResult {
        success: true,
        previous_status: prev,
        new_status,
    })
}

/// 读取并消费目标智能体收件箱的消息
pub fn drain_inbox(args: ReadInboxArgs) -> Result<ReadInboxResult, String> {
    // D1 修复：与登记侧同一归一化（成员判定与信箱键共用同一 target）。
    let mut args = args;
    args.target = normalize_target(&args.target);
    // Wave-61 C7：`lead` 等**已存在成员**可能还没有独立信箱（历史上只有 spawn 的 target 才会
    // 建箱），此时惰性建空箱并返回空结果，而不是把「团队健在但某人还没收过信」误报成错误。
    // 完全不认识的 target 仍保持原错误语义（fail-closed，不放宽到任意字符串）。
    let known_member = {
        // 独立作用域持 `teammates` 字段锁，绝不与收件箱锁嵌套（防锁序反转）。
        crate::agent::orchestration_registry::active_team_registry()
            .teammates()
            .as_ref()
            .is_some_and(|map| map.contains_key(&args.target))
    };

    let team_reg = crate::agent::orchestration_registry::active_team_registry();

    let mut inbox_lock = team_reg.inboxes();
    let inbox_map = inbox_lock
        .as_mut()
        .ok_or_else(|| "No inboxes".to_string())?;
    if !inbox_map.contains_key(&args.target) {
        if !known_member {
            return Err(format!("No inbox for {}", args.target));
        }
        inbox_map.insert(args.target.clone(), VecDeque::new());
    }
    let deque = inbox_map
        .get_mut(&args.target)
        .ok_or_else(|| format!("No inbox for {}", args.target))?;

    let messages: Vec<QueuedMessage> = deque.drain(..).collect();
    drop(inbox_lock);
    if !messages.is_empty() {
        bump_team_activity();
    }
    Ok(ReadInboxResult {
        target: args.target,
        messages,
    })
}

/// Wave-61 C10-A2 配套（additive，只读）：某队友收件箱里**待消费**的消息条数。
///
/// 供外部观察者（测试 / UI / 观测）等待"收件箱已空"而**不**像 [`drain_inbox`] 那样
/// 破坏性消费消息 —— 后者会把驱动循环应消费的消息抢走（C7d 的竞态根因）。
pub fn inbox_pending_len(target: &str) -> usize {
    crate::agent::orchestration_registry::active_team_registry()
        .inboxes()
        .as_ref()
        .and_then(|map| map.get(target))
        .map_or(0, VecDeque::len)
}

/// 单条团队消息的字节上限：避免一次消息把队友 prompt 撑爆。
const MAX_TEAM_MESSAGE_BYTES: usize = 64 * 1024;

/// 跨会话归属门：目标 teammate 必须与调用者同属一个宿主会话。
///
/// `TEAM_STATE` 是**进程级**静态量，桌面端可同时开多个会话。历史实现里模型可见的
/// `send_message` / `interrupt_agent` 只校验「target 是否在成员表」，不校验 target 的宿主
/// 归属 ⇒ 会话 A 的模型可以给会话 B 的队友投递消息并触发其 turn，或把它打断。
///
/// 规则：
/// - 调用者宿主未知（`None`）⇒ 拒绝（fail-closed，避免「无归属即全权」）；
/// - 目标是 `lead` 伪成员 ⇒ 放行（`lead` 无独立会话，不存在跨会话语义）；
/// - 目标无宿主登记 ⇒ 拒绝（登记缺失意味着归属不可证，不放行）；
/// - 目标宿主 ≠ 调用者宿主 ⇒ 拒绝。
fn ensure_target_in_caller_host(caller_host: Option<&str>, target: &str) -> Result<(), String> {
    let target = normalize_target(target);
    if target == LEAD_TARGET {
        return Ok(());
    }
    let Some(caller_host) = caller_host.map(str::trim).filter(|id| !id.is_empty()) else {
        return Err(
            "team tool requires a known host session; refusing to touch teammates without verified ownership"
                .to_string(),
        );
    };
    match teammate_host_session(&target) {
        Some(target_host) if target_host == caller_host => Ok(()),
        Some(target_host) => Err(format!(
            "teammate `{target}` belongs to another host session (`{target_host}`); cross-session access is denied"
        )),
        None => Err(format!(
            "teammate `{target}` has no host session registration; refusing cross-session access"
        )),
    }
}

/// 任务变更的调用者身份：`lead` 或具名 teammate。
#[derive(Debug, Clone)]
pub struct TeamCaller {
    pub name: String,
    pub is_lead: bool,
    /// 身份是否已确证。
    ///
    /// `false` 表示「会话 id 形如队友子会话（`team-*`）却反查不到成员登记」——典型成因是
    /// 引擎回传了与预分配值不同的 session id、或映射被覆盖。这类调用者**既不是 Lead 也不是
    /// 已知队友**，任何需要授权的团队操作都必须拒绝（fail-closed），不能当作 Lead 放行。
    pub resolved: bool,
}

/// 队友子会话 id 的固定前缀（与 `register_teammate` 的 `team-{target}-{8hex}` 同源）。
const TEAMMATE_SESSION_PREFIX: &str = "team-";

impl TeamCaller {
    /// 用户界面 / Tauri 命令 / 旧库调用：一律按 Lead 代理处理。
    pub fn lead() -> Self {
        Self {
            name: LEAD_TARGET.to_string(),
            is_lead: true,
            resolved: true,
        }
    }

    /// 由工具调用会话反查成员身份。
    ///
    /// - 命中成员登记 ⇒ 该队友（`resolved = true`）；
    /// - 反查不到但 id 形如队友子会话（`team-*`）⇒ **身份未确证**（`resolved = false`，
    ///   `is_lead = false`）：授权面一律拒绝，不再默认当 Lead；
    /// - 反查不到且非队友会话形态 ⇒ 宿主主会话本身，按 Lead 处理（与既有语义一致）。
    pub fn from_session(session_id: Option<&str>) -> Self {
        if let Some(target) = session_id.and_then(teammate_target_for_session) {
            Self {
                name: target,
                is_lead: false,
                resolved: true,
            }
        } else {
            let looks_like_teammate = session_id
                .map(str::trim)
                .is_some_and(|id| id.starts_with(TEAMMATE_SESSION_PREFIX));
            if looks_like_teammate {
                Self {
                    name: String::new(),
                    is_lead: false,
                    resolved: false,
                }
            } else {
                Self::lead()
            }
        }
    }

    /// 授权前置：身份未确证的调用者一律拒绝（fail-closed）。
    pub fn require_resolved(&self) -> Result<(), String> {
        if self.resolved {
            Ok(())
        } else {
            Err(
                "team tool requires a verified Team member identity; this session looks like a teammate session but is not registered as one"
                    .to_string(),
            )
        }
    }
}

/// 等待队友活动（对齐 DSH wait_agent 边沿机制）
pub fn wait_agent(args: WaitAgentArgs) -> Result<WaitAgentResult, String> {
    wait_agent_as(args, &TeamCaller::lead())
}

/// 以显式调用者身份等待团队边沿：调用者自己不计入「活跃同伴」。
pub fn wait_agent_as(args: WaitAgentArgs, caller: &TeamCaller) -> Result<WaitAgentResult, String> {
    wait_agent_for_session(args, caller, None)
}

/// 按宿主会话上下文等待团队、运行中子智能体或后台作业的下一次边沿变化。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub fn wait_agent_for_session(
    args: WaitAgentArgs,
    caller: &TeamCaller,
    host_session_id: Option<&str>,
) -> Result<WaitAgentResult, String> {
    Ok(settlement::wait_agent_for_session_impl(&args, caller, host_session_id))
}

/// 自动驱动队员处理消息的循环执行回路：若在位真实引擎则驱动真实 Turn，并可回信给 sender/lead
pub fn drive_teammate_turn(target: &str) -> Result<Option<String>, String> {
    drive_teammate_turn_in(target, None)
}

fn execute_teammate_turn_with_engine(
    engine: &dyn crate::agent::subagent_runtime::SubagentTurnEngine,
    target: &str,
    workspace_root: Option<&std::path::Path>,
    combined_prompt: &str,
    selection: Option<&ResolvedProviderSelection>,
    parent_traceparent: Option<&str>,
    drained_messages: &[QueuedMessage],
) -> Result<Option<String>, String> {
    // 会话延续：复用 register_teammate 预分配的固定 session_id。引擎以同一 id 建栈/续写
    // ⇒ 队友跨轮保留上下文；该 id 也已登记，turn 内工具调用可按 session 反查成员身份。
    let teammate_session = teammate_session_id(target);
    let persisted_write_scopes = teammate_write_scopes(target);
    let persisted_allowed_tools = teammate_allowed_tools(target);
    let effective_parent_policy = match (
        teammate_parent_policy(target),
        crate::agent::subagent_runtime::current_parent_execution_policy(),
    ) {
        (Some(a), Some(b)) => Some(a.narrow(&b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let tm_preset_id = team_reg
        .teammates()
        .as_ref()
        .and_then(|m| m.get(target))
        .and_then(|m| m.preset_id.clone());
    let resolved_preset = match tm_preset_id
        .as_deref()
        .map(|id| crate::agent::subagent_preset::resolve_preset(workspace_root, id))
        .transpose()
    {
        Ok(p) => p,
        Err(err) => {
            set_teammate_status(target, TeammateStatus::Failed);
            set_teammate_error(target, Some(err.clone()));
            return Err(err);
        }
    };
    let mut denied_tools = default_subagent_denied_tools();
    if let Some(p) = resolved_preset.as_ref() {
        for t in &p.disallowed_tools {
            if !denied_tools.contains(t) {
                denied_tools.push(t.clone());
            }
        }
    }
    let cancel_guard = TeammateCancelGuard::register(target);
    let request = crate::agent::subagent_runtime::SubagentRunRequest {
        prompt: combined_prompt,
        timeout_ms: DEFAULT_SUBAGENT_TURN_TIMEOUT_MS,
        workspace_root,
        provider_selection: selection,
        parent_traceparent,
        session_id: teammate_session.as_deref(),
        parent_session_id: None,
        workspace_id: None,
        fork_context: false,
        fork_from_session_id: None,
        resume_existing: false,
        priority: crate::agent::priority_queue::SubagentPriority::Normal,
        queue_wait: None,
        write_scopes: persisted_write_scopes.as_deref(),
        allowed_tools: persisted_allowed_tools.as_deref(),
        denied_tools: Some(denied_tools.as_slice()),
        max_tool_followups: resolved_preset.as_ref().and_then(|p| p.max_tool_followups),
        max_tokens: None,
        cancellation: Some(&cancel_guard.token),
        // P2-5：队友可声明独立 worktree；跨轮 session_id 固定 ⇒ 必须复用而非新建。
        use_worktree: teammate_use_worktree(target),
        worktree_reuse: true,
        role_preset: None,
        peer_write_scopes: None,
        parent_execution_policy: effective_parent_policy.as_ref(),
        is_teammate: true,
        preset: resolved_preset.as_ref(),
    };
    match run_turn_request_catching_panic(engine, &request, "teammate_panicked") {
        Ok(outcome) => {
            // W3：成功 turn 的会话 id 登记进进程内可见性缓存（失败路径不写：避免
            // `/agents` 把一次失败的孤儿会话当成可进入的子会话）。
            set_teammate_session(target, &outcome.session_id);
            Ok(Some(outcome.final_text))
        }
        Err(err) => {
            if cancel_guard.token.is_cancelled() || take_interrupted(target) {
                set_teammate_status(target, TeammateStatus::Interrupted);
                return Ok(None);
            }
            // Wave-61 C10.2 失败补偿：仅可重试/未执行失败放回队首；后置校验或确定性策略拒绝禁止重放。
            let requeued = should_requeue_on_drive_error(&err);
            if requeued {
                requeue_messages(target, drained_messages);
            }
            set_teammate_status(target, TeammateStatus::Failed);
            set_teammate_error(target, Some(err.clone()));
            if target != LEAD_TARGET {
                let note = if requeued {
                    format!("{} message(s) requeued", drained_messages.len())
                } else {
                    "not requeued".to_string()
                };
                let _ = send_message(SendMessageArgs {
                    target: LEAD_TARGET.to_string(),
                    message: format!("Teammate '{target}' turn failed ({note}): {err}"),
                    mode: Some(MessageDeliveryMode::Queue),
                });
                if !requeued {
                    emit_teammate_settlement(
                        target,
                        classify_subagent_stop_reason(Some(&err)),
                        None,
                        Some(err.clone()),
                    );
                }
            }
            Err(err)
        }
    }
}

/// Wave-61 C7 + C8.3：显式工作区根版本的队友驱动回路。
///
/// 状态机（C7.2）：`Running`（进入）→ 执行 turn → `Inactive`（收口，成功与失败都收口）。
/// - `interrupt_agent` 只需把状态翻成 `Inactive`，本函数在两个检查点观察它并提前返回；
/// - 已知限制（C7.4）：引擎无 stop API，**已经进入**的 turn 无法中途打断，只能在其返回后
///   由收口状态机覆盖 —— 这是当前引擎契约的硬边界，不做伪 stop；
/// - 失败不再伪造成 `[Execution error]` 文本回执，而是把错误文本投递到 Lead 收件箱并返回
///   `Err`（`drain_inbox` 可取），让上层看到真实失败。
pub fn drive_teammate_turn_in(
    target: &str,
    workspace_root: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    let target = normalize_target(target);
    let target = target.as_str();

    // 检查点 #1（drain 之前）：已被 `interrupt_agent` 标记 → 消费标记并停止本轮驱动
    // （C7.4：中断在下一次 drain 边界前生效；引擎无回合内 stop API）。
    //
    // 真·在途中断的收口口径与 C10.2 一致：本检查点尚未 drain，故无消息需要回填；但必须
    // 显式把成员状态收到 `Inactive`，绝不留在 `Running`（否则名单里会永久显示"运行中"）。
    // 若本检查点被挪到 drain 之后调用，则同样先 `requeue_messages` 再收口（见检查点 #2）。
    if take_interrupted(target) {
        set_teammate_status(target, TeammateStatus::Interrupted);
        return Ok(None);
    }

    let result = drain_inbox(ReadInboxArgs {
        target: target.to_string(),
    })?;
    if result.messages.is_empty() {
        // 收件箱为空＝唯一退出条件（Wave-61 C10-A2）；仅在收件箱仍为空时把预置 Running 收口回 Inactive，
        // 避免覆盖窗口内并发 Steer 刚写入的状态。
        if inbox_pending_len(target) == 0
            && crate::agent::orchestration_registry::active_team_registry()
                .teammates()
                .as_ref()
                .and_then(|m| m.get(target))
                .is_some_and(|m| m.status == TeammateStatus::Running)
        {
            set_teammate_status(target, TeammateStatus::Inactive);
        }
        return Ok(None);
    }

    // 检查点 #2（引擎调用之前）：drain 期间到来的中断 → 整批原序放回队首后停止，
    // 不丢弃任何消息、也不跑一个"已被要求停下"的 turn。
    if take_interrupted(target) {
        requeue_messages(target, &result.messages);
        set_teammate_status(target, TeammateStatus::Interrupted);
        return Ok(None);
    }

    // 启动前置：成员置为 Running 并清掉上一轮失败文本（对 `list_agents` 可见；
    // C10.3 迁移序 Active → Running → Inactive/Failed/Interrupted）。
    set_teammate_status(target, TeammateStatus::Running);
    set_teammate_error(target, None);

    // 整合收件箱内的消息内容
    let mut combined_prompt = format!("You are teammate '{target}'. Incoming messages:\n");
    for msg in &result.messages {
        let _ = std::fmt::Write::write_fmt(&mut combined_prompt, format_args!("- {}\n", msg.content));
    }
    combined_prompt
        .push_str("\nProcess these messages and provide your response or action report.");

    // Phase 1B：若该队友绑定了外部 ACP agent，优先走 Host-Driven 外部会话驱动（无需 HostTurnEngine）。
    let ext_agent = external_agent::teammate_external_agent(target);
    // 如果挂载了真实模型引擎，则执行真实 Turn（C8：以父会话工作区根建栈）。
    let engine = crate::agent::subagent_runtime::active_subagent_engine();
    let engine_was_wired = ext_agent.is_some() || engine.is_some();
    // W2：派生阶段登记的 provider 选择在此消费；无登记 ⇒ `None`（引擎走 `run_turn_in` 旧链）。
    let selection = teammate_provider_selection(target);
    // W3 trace：派发时捕获的宿主 traceparent 在此消费；无登记 ⇒ `None`（队友 turn 自起 root）。
    let parent_traceparent = teammate_traceparent(target);
    let final_reply = if let Some(ext_agent_id) = ext_agent {
        let Some(reply) = external_agent::execute_teammate_turn_with_external_agent(&ext_agent_id, target, workspace_root, &combined_prompt)? else { return Ok(None); };
        reply
    } else if let Some(engine) = engine { match execute_teammate_turn_with_engine(
        engine.as_ref(),
        target,
        workspace_root,
        &combined_prompt,
        selection.as_ref(),
        parent_traceparent.as_deref(),
        &result.messages,
    )? {
        Some(reply) => reply,
        None => return Ok(None),
    } } else {
        // 无引擎：保持既有降级回执与状态口径（fail-closed，不驱动真实 turn）。
        // 注意：`Running → Inactive` 收口只适用于**引擎真正执行**的路径（C7.2）；
        // 无引擎时沿用既有 `Active` 口径，避免与冻结的 e2e 用例
        // （`tests/teammate_e2e_communication_test.rs` 第 5 步）冲突。
        set_teammate_status(target, TeammateStatus::Active);
        format!(
            "Processed {} message(s) for teammate {}",
            result.messages.len(),
            target
        )
    };

    // 检查点 #3（引擎执行期间收到中断）：保留 Interrupted，不得被收口覆写回 Inactive。
    if take_interrupted(target) {
        set_teammate_status(target, TeammateStatus::Interrupted);
        return Ok(None);
    }

    // 收口（C7.2）：引擎真正执行过 → `Running → Inactive`；无引擎的降级路径沿用既有
    // `Active` 口径（见上方 None 分支注释，避免与冻结 e2e 用例冲突）。
    set_teammate_status(
        target,
        if engine_was_wired {
            TeammateStatus::Inactive
        } else {
            TeammateStatus::Active
        },
    );
    set_teammate_error(target, None);

    // 将产出的答复作为回执发送给 lead（经既有 `TEAM_STATE.inboxes` 投递，`drain_inbox` 可取）。
    if target != LEAD_TARGET {
        let _ = send_message(SendMessageArgs {
            target: LEAD_TARGET.to_string(),
            message: format!("Teammate '{target}' finished turn:\n{final_reply}"),
            mode: Some(MessageDeliveryMode::Queue),
        });
        if engine_was_wired {
            emit_teammate_settlement(
                target,
                "completed",
                truncate_output_preview(&final_reply, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS),
                None,
            );
        }
    }

    Ok(Some(final_reply))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostEnforcement {
    Enforce,
    Unchecked,
}

pub(crate) mod settlement;
pub use settlement::{
    bind_session_team_registry, drain_subagent_settlements_for_session, ensure_job_settlement_bridge_installed,
    format_settlement_timeline_label, format_subagent_settlement_message,
    has_pending_settlements_for_session, record_subagent_settlement,
    register_settlement_signal_listener, settlement_notices_need_lead_wakeup,
    unregister_settlement_signal_listener,
    SettlementActorKind, SettlementSignalListener, SubagentSettlementNotice,
    is_settlement_notification_text, settlement_notification_block,
    LEGACY_SETTLEMENT_NOTICE_TEXT, SUBAGENT_SETTLEMENT_BODY_SIGNATURE, SUBAGENT_SETTLEMENT_HEADER,
};
use settlement::{
    classify_subagent_stop_reason, format_panic_error, record_teammate_settlement,
    truncate_output_preview, truncate_preview, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS,
};
#[cfg(test)]
use settlement::format_single_settlement_line;
mod tasks;
#[cfg(test)]
use tasks::normalize_write_scopes;
pub(crate) mod delegation_bridge;
pub use tasks::{
    set_team_task_host_session, task_write_scope_overlap_warnings,
    task_write_scope_overlap_warnings_for_session, team_task_create, team_task_create_as,
    team_task_create_as_for_host,
    team_task_get, team_task_get_for_session, team_task_list, team_task_list_for_session,
    team_task_update, team_task_update_as, team_task_update_as_for_host, TeamTaskAction,
    TeamTaskCreateArgs, TeamTaskGetArgs, TeamTaskItem, TeamTaskListResult, TeamTaskUpdateArgs,
};
#[cfg(test)]
use tasks::{
    authorize_task, has_dependency_cycle, task_ready, validate_dependencies, validate_task_text,
    MAX_TASK_DESCRIPTION_CHARS, MAX_TASK_SUBJECT_CHARS,
};

/// 内联测试模块：为守住 3000 行文件门禁，从本文件机械外移至 `orchestration/tests.rs`
/// （658 行、零外部代码消费者）。测试随 `--lib` 一并编译运行，覆盖不变。
#[cfg(test)]
mod tests;

mod external_agent;
mod naming;
mod write_scope;

#[cfg(test)]
mod wave1_teammate_cancel_tests {
    use super::*;

    #[test]
    fn mark_interrupted_cancels_registered_teammate_token() {
        let target = "wave1-cancel-test-worker";
        let _ = take_interrupted(target);
        let guard = TeammateCancelGuard::register(target);
        assert!(!guard.token.is_cancelled());
        mark_interrupted(target);
        assert!(guard.token.is_cancelled());
        drop(guard);
        let _ = take_interrupted(target);
    }
}
