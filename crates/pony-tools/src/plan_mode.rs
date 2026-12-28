//! 会话级 **Plan 模式**（协作模式），对齐 DeepSeek Harness `packages/plan/plan-mode`。
//!
//! ## 为什么不是步骤清单
//!
//! 旧实现（`plan_state.rs`）把「Plan」做成了带 `steps[]` / `complete_step` / `revision` CAS
//! 的第二套任务清单，于是模型与用户长期在「Plan 还是 Todo」之间串名：`TodoWrite` 的进度被
//! `context.rs` 回灌成 `Plan: x/y completed`，而模型又要为「Plan」维护另一份步骤表。
//!
//! DSH 的口径是：**Plan 是一种会话级协作模式**——先调研、出方案，用户批准后才动手。
//! 它只有 `active: boolean`、一份 Markdown 方案正文与「待生效的切换意图（`pending`）」，
//! 不承载任何步骤进度；步骤进度一律归 `TodoWrite`（单智能体）或 `team_task_*`（团队）。
//!
//! ## 生命周期
//!
//! - **进入**：宿主 `/plan`（或前端开关）→ [`request_toggle`] 写 `pending = Some(true)`；
//!   下一轮 pre-step 由 [`commit_pending`] 落到 `active`（本回合内的工具调用看到的仍是旧值，
//!   与 DSH「用户选择在下一次 pre-step 生效」一致）。
//! - **退出（审核）**：模型调用 `ExitPlanMode`（primitive `plan_control`）提交 Markdown 方案；
//!   该工具走宿主 Ask 通道（`WaitingHost`），用户批准后由
//!   [`resolve_review`] 关闭模式并记录已批准方案；「继续规划」则保持激活。
//! - **退出（直接）**：宿主 `/plan off` → [`request_toggle(false)`]。
//!
//! ## 持久化
//!
//! 进程内 `Mutex` 注册表 + JSON sidecar（`*.tmp` + rename 原子写），键为 session id，
//! 由 `PONY_AGENT_PLAN_MODE_STORE_PATH` 覆盖路径。恢复语义：同一路径下重启后
//! `plan_mode_state(session).active` 与已批准方案保持一致。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// 激活期注入动态上下文的策略段（`plan:policy`）。
///
/// 只进**动态层**（`context.rs::volatile_context_notes`），因此稳定层提示词前缀缓存不受影响。
pub const PLAN_MODE_POLICY: &str = "Plan mode is active: research and produce a written plan only. Write and execute tools are blocked until the user approves the plan through ExitPlanMode; keep each step list in TodoWrite.";

/// 审核问句的两个固定选项（宿主 Ask 卡片按此渲染按钮）。
pub const PLAN_REVIEW_APPROVE: &str = "批准执行";
pub const PLAN_REVIEW_KEEP_PLANNING: &str = "继续规划";
/// 呈现意图标识（对齐 DSH `intent: { kind: 'plan-review' }`）。
pub const PLAN_REVIEW_INTENT_KIND: &str = "plan_review";

/// Plan 模式的切换意图（枚举替代 `bool` 入参：本仓 `clippy::fn_params_excessive_bools`
/// 阈值为 0，新增 bool 形参即判红；调用点 `request_toggle(s, ModeToggle::Enter)` 也比
/// `request_toggle(s, true)` 可读）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeToggle {
    /// 进入模式（下一轮 pre-step 生效）。
    Enter,
    /// 退出模式（`/plan off`，立即生效）。
    Exit,
}

impl ModeToggle {
    pub fn is_enter(self) -> bool {
        matches!(self, Self::Enter)
    }
}

/// 方案审核结果（同上：枚举替代 `bool`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanReviewDecision {
    /// 批准执行：退出模式并标记方案已批准。
    Approve,
    /// 继续规划：保持激活，方案仍未批准。
    KeepPlanning,
}

impl PlanReviewDecision {
    pub fn is_approved(self) -> bool {
        matches!(self, Self::Approve)
    }
}

/// 一条会话的 Plan 模式状态。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanModeState {
    /// 已生效的模式开关。
    pub active: bool,
    /// 用户在本回合内表达的切换意图，下一轮 pre-step 落盘（DSH「选择待提交」语义）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<bool>,
    /// 最近一次提交审核的方案正文（Markdown）。批准后保留为「已批准方案」供 UI 展示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// 该方案是否已获用户批准（`false` = 仍在规划中）。
    #[serde(default)]
    pub plan_approved: bool,
    /// 每次状态迁移自增，宿主可据此判断是否需要刷新。
    #[serde(default)]
    pub revision: u64,
}

impl PlanModeState {
    /// 生效值：`pending` 优先（尚未 commit 时按用户最新意图回答，避免 UI 与实际开关错位）。
    pub fn effective_active(&self) -> bool {
        self.pending.unwrap_or(self.active)
    }
}

/// 显式 Plan Mode 会话状态句柄（B1795916673642）：支持显式实例隔离，进程级入口保留为薄默认。
#[derive(Debug, Clone, Default)]
pub struct PlanModeStore {
    inner: std::sync::Arc<Mutex<BTreeMap<String, PlanModeState>>>,
}

impl PlanModeStore {
    /// 创建独立隔离的 Plan Mode 存储实例。
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// 进程级默认薄入口。
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<PlanModeStore> = OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    /// 读取指定会话的 Plan Mode 状态快照（锁中毒时 fail-open 恢复）。
    pub fn get(&self, session_id: &str) -> Option<PlanModeState> {
        let map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(session_id).cloned()
    }

    /// 写入指定会话的 Plan Mode 状态（锁中毒时 fail-open 恢复）。
    pub fn set(&self, session_id: impl Into<String>, state: PlanModeState) {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(session_id.into(), state);
    }

    /// 指定会话当前是否处于有效 Plan Mode。
    pub fn is_effective_active(&self, session_id: &str) -> bool {
        self.get(session_id)
            .is_some_and(|state| state.effective_active())
    }

    /// 移除指定会话状态（锁中毒时 fail-open 恢复）。
    pub fn remove(&self, session_id: &str) -> Option<PlanModeState> {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(session_id)
    }
}

fn store() -> &'static Mutex<BTreeMap<String, PlanModeState>> {
    PlanModeStore::global().inner.as_ref()
}

/// sidecar 路径真值：env 覆盖优先，缺省落在数据目录旁的 `plan_mode_store.json`。
pub fn plan_mode_store_path() -> PathBuf {
    if let Ok(raw) = std::env::var("PONY_AGENT_PLAN_MODE_STORE_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let base = dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("pony-agent").join("plan_mode_store.json")
}

fn sidecar_loaded() -> &'static Mutex<bool> {
    static LOADED: OnceLock<Mutex<bool>> = OnceLock::new();
    LOADED.get_or_init(|| Mutex::new(false))
}

fn lock_loaded() -> std::sync::MutexGuard<'static, bool> {
    sidecar_loaded()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_store() -> std::sync::MutexGuard<'static, BTreeMap<String, PlanModeState>> {
    store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 首次访问时把 sidecar 读进进程内注册表；仅在明确 NotFound 或解析成功后置位 loaded，
/// 避免瞬时 IO/解析失败导致整个进程生命周期内永久 fail-open。
fn ensure_loaded() {
    let mut loaded = lock_loaded();
    if *loaded {
        return;
    }
    let path = plan_mode_store_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<BTreeMap<String, PlanModeState>>(&text) {
            Ok(parsed) => {
                let mut map = lock_store();
                map.extend(parsed);
                *loaded = true;
            }
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "plan mode sidecar JSON parse failed; will retry on next access");
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            *loaded = true;
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "plan mode sidecar read failed; will retry on next access");
        }
    }
}

/// 原子写：`*.tmp` + rename（沿用 goal sidecar 的写入纪律）。
fn persist(map: &BTreeMap<String, PlanModeState>) {
    let path = plan_mode_store_path();
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            tracing::warn!(path = %parent.display(), error = %err, "plan mode persist create_dir_all failed");
            return;
        }
    }
    let body = match serde_json::to_string_pretty(map) {
        Ok(body) => body,
        Err(err) => {
            tracing::warn!(error = %err, "plan mode persist serialize failed");
            return;
        }
    };
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, body) {
        tracing::warn!(path = %tmp.display(), error = %err, "plan mode persist temp write failed");
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        tracing::warn!(from = %tmp.display(), to = %path.display(), error = %err, "plan mode persist rename failed");
    }
}

fn mutate<F: FnOnce(&mut PlanModeState)>(session_id: &str, apply: F) -> PlanModeState {
    ensure_loaded();
    let mut map = lock_store();
    let entry = map.entry(session_id.to_string()).or_default();
    apply(entry);
    entry.revision = entry.revision.saturating_add(1);
    let snapshot = entry.clone();
    persist(&map);
    snapshot
}

/// 读取一条会话的 Plan 模式状态（未知会话返回缺省值，不写盘）。
pub fn plan_mode_state(session_id: &str) -> PlanModeState {
    ensure_loaded();
    let map = lock_store();
    map.get(session_id).cloned().unwrap_or_default()
}

/// 模式是否生效（`pending` 优先）。
pub fn is_active(session_id: &str) -> bool {
    plan_mode_state(session_id).effective_active()
}

/// 激活期动态上下文策略段（仅在 Plan 模式生效时返回，不污染稳定层系统提示词前缀缓存）。
pub fn volatile_policy_note(session_id: &str) -> Option<&'static str> {
    let trimmed = session_id.trim();
    (!trimmed.is_empty() && is_active(trimmed)).then_some(PLAN_MODE_POLICY)
}

/// 表达切换意图：写入 `pending`，下一轮 pre-step 由 [`commit_pending`] 落地。
///
/// 重新进入（`active = true`）会**清掉上一份方案的已批准标记**：批准是一次性状态迁移，
/// 新一次规划必须重新提交方案并重新走宿主审核（否则上一份批准会变成长期通行证）。
pub fn request_toggle(session_id: &str, toggle: ModeToggle) -> PlanModeState {
    mutate(session_id, |state| {
        state.pending = Some(toggle.is_enter());
        if toggle.is_enter() {
            state.plan_approved = false;
        }
    })
}

/// 立即切换（宿主 `/plan off` 与审核批准都走这里：不再等下一轮）。
pub fn set_active(session_id: &str, toggle: ModeToggle) -> PlanModeState {
    mutate(session_id, |state| {
        state.active = toggle.is_enter();
        state.pending = None;
    })
}

/// 把 `pending` 落到 `active`；返回是否发生了切换。
pub fn commit_pending(session_id: &str) -> bool {
    let current = plan_mode_state(session_id);
    let Some(pending) = current.pending else {
        return false;
    };
    mutate(session_id, |state| {
        state.active = pending;
        state.pending = None;
    });
    true
}

/// 记录模型提交的方案（尚未批准）。
pub fn submit_plan(session_id: &str, plan: &str) -> PlanModeState {
    mutate(session_id, |state| {
        state.plan = Some(plan.to_string());
        state.plan_approved = false;
    })
}

/// 审核结果落地：`Approve` 关闭模式并标记方案已批准；`KeepPlanning` 仅清除批准标记、
/// 不得将已退出的模式重新激活（防止过期审阅卡片取消/继续规划意外锁死写工具）。
pub fn resolve_review(session_id: &str, decision: PlanReviewDecision) -> PlanModeState {
    mutate(session_id, |state| {
        if decision.is_approved() {
            state.active = false;
            state.pending = None;
            state.plan_approved = true;
        } else {
            state.plan_approved = false;
        }
    })
}

/// 仅当会话仍处于有效 Plan 模式且 revision 匹配（未过期）时落地审核结果；
/// 返回 `true` 表示发生了有效状态迁移，过期审阅直接 no-op（防旧审批越权解锁新周期）。
pub fn resolve_review_if_current(
    session_id: &str,
    decision: PlanReviewDecision,
    expected_revision: Option<u64>,
) -> bool {
    ensure_loaded();
    let mut map = lock_store();
    let Some(entry) = map.get_mut(session_id) else {
        return false;
    };
    if !entry.effective_active() {
        return false;
    }
    if let Some(expected) = expected_revision {
        if entry.revision != expected {
            return false;
        }
    }
    if decision.is_approved() {
        entry.active = false;
        entry.pending = None;
        entry.plan_approved = true;
    } else {
        entry.plan_approved = false;
    }
    entry.revision = entry.revision.saturating_add(1);
    persist(&map);
    true
}

/// 持久化失败时的状态补偿：将指定会话回滚至提交前快照。
pub fn restore_state(session_id: &str, previous: PlanModeState) {
    ensure_loaded();
    let mut map = lock_store();
    map.insert(session_id.to_string(), previous);
    persist(&map);
}

/// 构造 `ExitPlanMode` 的 Ask 呈现意图载荷（携带 `planRevision` 防旧审阅越权解锁新周期）。
pub fn plan_review_intent(plan: &str, call_id: &str, plan_revision: u64) -> serde_json::Value {
    serde_json::json!({
        "kind": PLAN_REVIEW_INTENT_KIND,
        "approveLabel": PLAN_REVIEW_APPROVE,
        "keepPlanningLabel": PLAN_REVIEW_KEEP_PLANNING,
        "plan": plan,
        "callId": call_id,
        "planRevision": plan_revision,
    })
}

/// 判断一个 Ask 的 `intent` 是否为方案审核意图。
pub fn is_plan_review_intent(intent: Option<&serde_json::Value>) -> bool {
    intent
        .and_then(|value| value.get("kind"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind == PLAN_REVIEW_INTENT_KIND)
}

/// 读取 `plan_review` 意图中绑定的方案提交 revision。
pub fn plan_review_revision(intent: Option<&serde_json::Value>) -> Option<u64> {
    intent
        .and_then(|value| value.get("planRevision"))
        .and_then(serde_json::Value::as_u64)
}

/// 从 Markdown 方案正文提取首行标题，拼装面向用户的审阅提示语。
pub fn plan_review_prompt(plan: &str) -> String {
    let title = plan
        .lines()
        .map(str::trim)
        .find_map(|line| {
            let rest = line.trim_start_matches('#');
            if rest.len() < line.len() && rest.starts_with(char::is_whitespace) {
                let heading = rest.trim();
                (!heading.is_empty()).then_some(heading)
            } else {
                None
            }
        });
    match title {
        Some(heading) => format!("批准方案「{heading}」并退出 Plan 模式？"),
        None => "批准此方案并退出 Plan 模式？".to_string(),
    }
}

/// 从宿主回填的 Ask 答案中提取用户的修改意见（若有）。
pub fn extract_review_feedback(answer: &serde_json::Value) -> Option<String> {
    if let Some(map) = answer.as_object() {
        for key in ["feedback", "custom", "comment"] {
            if let Some(text) = map.get(key).and_then(serde_json::Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    let primary = extract_answer_text(answer)?;
    let trimmed = primary.trim();
    if trimmed.is_empty()
        || trimmed == PLAN_REVIEW_APPROVE
        || trimmed.eq_ignore_ascii_case("approve")
        || trimmed == PLAN_REVIEW_KEEP_PLANNING
        || trimmed.eq_ignore_ascii_case("keep planning")
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn is_non_empty_json_value(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(_) => true,
        serde_json::Value::String(s) => !s.trim().is_empty(),
        serde_json::Value::Array(items) => items.iter().any(is_non_empty_json_value),
        serde_json::Value::Object(map) => map.values().any(is_non_empty_json_value),
    }
}

/// 递归扫描整个答案载荷，只要任意层级存在明确否决信号（非空 feedback/custom/comment、
/// `approved == false`、或长度 != 1 的多选数组 `values`/`answers`/`selected`），一律返回 true。
fn has_disqualifying_approval_signal(value: &serde_json::Value, depth: usize) -> bool {
    if depth > 8 {
        return true;
    }
    match value {
        serde_json::Value::Array(items) => {
            items.len() != 1
                || items
                    .iter()
                    .any(|item| has_disqualifying_approval_signal(item, depth + 1))
        }
        serde_json::Value::Object(map) => {
            for key in ["feedback", "custom", "comment"] {
                if map.get(key).is_some_and(is_non_empty_json_value) {
                    return true;
                }
            }
            if matches!(map.get("approved"), Some(serde_json::Value::Bool(false))) {
                return true;
            }
            for key in ["values", "answers", "selected"] {
                if let Some(serde_json::Value::Array(items)) = map.get(key) {
                    if items.len() != 1 {
                        return true;
                    }
                }
            }
            map.values()
                .any(|v| has_disqualifying_approval_signal(v, depth + 1))
        }
        _ => false,
    }
}

fn is_exact_approve_label(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed == PLAN_REVIEW_APPROVE || trimmed.eq_ignore_ascii_case("approve")
}

fn extract_answer_text(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(text) => Some(text.as_str()),
        serde_json::Value::Object(map) => ["answer", "text", "value", "selected", "values", "answers"]
            .iter()
            .find_map(|key| map.get(*key).and_then(extract_answer_text)),
        serde_json::Value::Array(items) => {
            if items.len() == 1 {
                extract_answer_text(&items[0])
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 严格递归校验答案载荷的每一候选键：同一对象内所有非 null 候选键都必须精确匹配批准标签。
fn strictly_matches_approval(value: &serde_json::Value, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    match value {
        serde_json::Value::String(text) => is_exact_approve_label(text),
        serde_json::Value::Array(items) => {
            items.len() == 1 && strictly_matches_approval(&items[0], depth + 1)
        }
        serde_json::Value::Object(map) => {
            let mut matched_any = false;
            for key in ["answer", "text", "value", "selected", "values", "answers"] {
                if let Some(val) = map.get(key) {
                    if val.is_null() {
                        continue;
                    }
                    if !strictly_matches_approval(val, depth + 1) {
                        return false;
                    }
                    matched_any = true;
                }
            }
            matched_any
        }
        _ => false,
    }
}

/// 宿主答案 → 是否「批准执行」。
///
/// fail-closed：空答案、任意层级附带自定义反馈、`approved: false`、多选数组或存在冲突键
/// 均视为「继续规划」，绝不放大权限。
pub fn answer_is_approval(answer: &serde_json::Value) -> bool {
    if has_disqualifying_approval_signal(answer, 0) {
        return false;
    }
    strictly_matches_approval(answer, 0)
}

/// 统一将宿主提交的原始 Ask 答案转换为 `(PlanReviewDecision, 面向模型的结构化结果载荷)`。
/// 供 `answer_ask_in_session`、`graph_resume_ask` 与 `sweep_unlanded_answer_landings` 共享同一口径。
pub fn build_plan_review_model_payload(
    answer: &serde_json::Value,
) -> (PlanReviewDecision, serde_json::Value) {
    let approved = answer_is_approval(answer);
    let decision = if approved {
        PlanReviewDecision::Approve
    } else {
        PlanReviewDecision::KeepPlanning
    };
    let feedback = extract_review_feedback(answer);
    let payload = if approved {
        serde_json::json!({
            "approved": true,
            "planModeActive": false,
            "message": "Plan approved — plan mode exited; write and execute tools are now unlocked. Carry out the plan starting with your next step."
        })
    } else {
        let msg = match feedback.as_deref() {
            Some(fb) => format!(
                "The user chose to keep planning; plan mode remains active. User feedback: {fb}"
            ),
            None => "The user chose to keep planning; plan mode remains active. Revise the plan and present it again through ExitPlanMode.".to_string(),
        };
        serde_json::json!({
            "approved": false,
            "planModeActive": true,
            "feedback": feedback,
            "message": msg
        })
    };
    (decision, payload)
}

/// 测试接缝：清空进程内注册表并强制下次访问重新读盘。
pub fn reset_plan_mode_store_for_test() {
    if let Ok(mut map) = store().lock() {
        map.clear();
    }
    if let Ok(mut loaded) = sidecar_loaded().lock() {
        *loaded = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 隔离 sidecar 路径（进程级一次性设置）。
    ///
    /// 注意**不要**在每例里 `reset_plan_mode_store_for_test()`：注册表是进程级单例，
    /// 并行测试共享它，清空会互相踩（表现为随机失败）。每例改用唯一 session id 隔离即可。
    fn isolate() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let dir = std::env::temp_dir().join(format!(
                "pony-agent-plan-mode-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            std::env::set_var("PONY_AGENT_PLAN_MODE_STORE_PATH", dir.join("plan_mode.json"));
        });
    }

    /// 每例唯一会话 id（进程级注册表的并行隔离手段）。
    fn session_id(label: &str) -> String {
        format!("{label}-{}", uuid::Uuid::new_v4())
    }

    #[test]
    fn pending_toggle_takes_effect_only_after_commit() {
        isolate();
        let session = session_id("s-pending");
        let session = session.as_str();
        assert!(!is_active(session));

        request_toggle(session, ModeToggle::Enter);
        assert!(
            plan_mode_state(session).effective_active(),
            "pending 期间生效值必须按用户最新意图回答"
        );
        assert!(
            !plan_mode_state(session).active,
            "commit 前不得改写已生效开关（本回合工具仍按旧值判定）"
        );

        assert!(commit_pending(session));
        assert!(plan_mode_state(session).active);
        assert!(!commit_pending(session), "无 pending 时 commit 必须是幂等空操作");
    }

    #[test]
    fn approval_closes_mode_and_keeps_the_approved_plan() {
        isolate();
        let session = session_id("s-review");
        let session = session.as_str();
        set_active(session, ModeToggle::Enter);
        submit_plan(session, "# 方案\n- 步骤一");

        resolve_review(session, PlanReviewDecision::Approve);
        let state = plan_mode_state(session);
        assert!(!state.active, "批准后必须退出 Plan 模式（解锁写权限）");
        assert!(state.plan_approved);
        assert_eq!(state.plan.as_deref(), Some("# 方案\n- 步骤一"));
    }

    #[test]
    fn keep_planning_keeps_the_mode_active_and_plan_unapproved() {
        isolate();
        let session = session_id("s-keep");
        let session = session.as_str();
        set_active(session, ModeToggle::Enter);
        submit_plan(session, "# 方案");

        resolve_review(session, PlanReviewDecision::KeepPlanning);
        let state = plan_mode_state(session);
        assert!(state.active);
        assert!(!state.plan_approved);
    }

    #[test]
    fn answer_shapes_resolve_to_approval_or_keep_planning() {
        isolate();
        assert!(answer_is_approval(&serde_json::json!({"answer": "批准执行"})));
        assert!(answer_is_approval(&serde_json::json!("批准执行")));
        assert!(answer_is_approval(&serde_json::json!({"selected": ["批准执行"]})));
        assert!(!answer_is_approval(&serde_json::json!({"answer": "继续规划"})));
        assert!(
            !answer_is_approval(&serde_json::json!({})),
            "空答案必须落回「继续规划」：默认不放大权限"
        );
        assert!(
            !answer_is_approval(&serde_json::json!({"answer": "不要批准执行，请先修改架构"})),
            "包含子串但非精确匹配的否定文本不得误判为批准"
        );
        assert!(
            !answer_is_approval(&serde_json::json!({"answer": "批准执行", "feedback": "还需要补充回滚方案"})),
            "附带修改意见时不得判为直接批准"
        );
        assert_eq!(
            extract_review_feedback(&serde_json::json!({"answer": "继续规划", "feedback": "请补齐回滚步骤"})).as_deref(),
            Some("请补齐回滚步骤")
        );
        assert_eq!(
            extract_review_feedback(&serde_json::json!({"answer": "批准执行"})),
            None
        );
        assert_eq!(
            plan_review_prompt("# 重构 Plan 面板\n- 步骤一"),
            "批准方案「重构 Plan 面板」并退出 Plan 模式？"
        );
        for bypass in [
            serde_json::json!([{"answer": "批准执行", "feedback": "请先补充回滚"}]),
            serde_json::json!({"answer": {"value": "批准执行", "feedback": "不要直接执行"}}),
            serde_json::json!({"answer": "批准执行", "feedback": ["请改架构"]}),
            serde_json::json!({"answer": "批准执行", "values": ["批准执行", "继续规划"]}),
            serde_json::json!({"answer": "批准执行", "text": "继续规划"}),
            serde_json::json!({"answer": ["继续规划", "意见"], "selected": "approve"}),
            serde_json::json!({"answer": "批准执行", "approved": false}),
        ] {
            assert!(
                !answer_is_approval(&bypass),
                "绕过载荷不得判为批准: {bypass}"
            );
        }
    }

    /// 持久化：状态必须写进 sidecar（重启恢复的物理前提）。
    ///
    /// 为什么不断言「清空注册表后能读回」：注册表是**进程级单例**，`reset` 会踩到并行
    /// 运行的其他用例（随机失败）。改为直接校验 sidecar 内容——它才是跨重启的载体。
    #[test]
    fn state_is_persisted_to_the_sidecar() {
        isolate();
        let session = session_id("s-persist");
        let session = session.as_str();
        set_active(session, ModeToggle::Enter);
        submit_plan(session, "# 持久化方案");

        let body = std::fs::read_to_string(plan_mode_store_path()).expect("sidecar must exist");
        let parsed: BTreeMap<String, PlanModeState> =
            serde_json::from_str(&body).expect("sidecar must be valid json");
        let persisted = parsed.get(session).expect("本会话必须落在 sidecar 里");
        assert!(persisted.active, "模式开关必须写入 sidecar");
        assert_eq!(persisted.plan.as_deref(), Some("# 持久化方案"));
    }
}

#[cfg(test)]
mod store_handle_isolation_tests {
    use super::{PlanModeState, PlanModeStore};

    #[test]
    fn isolated_plan_mode_stores_do_not_interfere() {
        let a = PlanModeStore::new();
        let b = PlanModeStore::new();
        a.set(
            "sess-1",
            PlanModeState {
                active: true,
                ..PlanModeState::default()
            },
        );
        assert!(a.is_effective_active("sess-1"));
        assert!(!b.is_effective_active("sess-1"));
        assert!(a.remove("sess-1").is_some());
        assert!(!a.is_effective_active("sess-1"));
    }
}
