//! 会话级模型选择注册表（进程内两态状态的唯一持有者）。
//!
//! 为什么在这里：`pony-protocol` 只提供**纯值域与纯折叠函数**（`ModelSelection` /
//! `ModelSelectionState` / `fold_pending` / `fold_retired` / `current_selection`），
//! 不带任何可变状态——协议层不能持有锁，也不能被 IO 语义污染。
//! 本模块补上「谁持有这份状态」：按 `session_id` 分桶的进程内 `RwLock<HashMap<..>>`。
//!
//! # 为什么是进程内
//!
//! 落盘的模型偏好真源是 `providers.json` 的 `selected_model_id`（用户级）。
//! 这里的两态状态只服务于「本进程内这个会话当前该用哪个模型」，
//! 进程重启即失效，回落注册表选中项。刻意不落盘：两份真相源必然漂移。
//!
//! # 折叠逻辑不重复实现
//!
//! 写入走 `fold_pending` / `fold_retired`，读出走 `current_selection`——
//! 全部复用协议层纯函数，本模块只负责「取锁 → 折叠 → 放回」。
//! 一旦各调用点各自拼装两态，`pending` / `last_used` 的语义就会二次演化。

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

pub use pony_protocol::model_selection::{
    current_selection, fold_pending, fold_retired, ModelSelection, ModelSelectionState,
};

/// 按会话隔离的模型选择注册表。
///
/// 与 `pony_tools::governed_executor::SessionPolicyRegistry` 同构：同一把 `RwLock`、
/// 同样的空键守卫、同样的中毒恢复策略（`PoisonError::into_inner`——状态是纯数据，
/// 中毒后继续读比整条链路 panic 更安全）。
#[derive(Debug, Default)]
pub struct SessionModelSelectionRegistry {
    states: RwLock<HashMap<String, ModelSelectionState>>,
}

impl SessionModelSelectionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录「用户已选」：写入 `pending`，`last_used` 原样保留。
    ///
    /// 空 / 纯空白 `session_id` 直接返回：这是**对抗注入 A1** 的守卫。
    /// 空键若被写入，所有未绑定会话的调用会共享同一桶状态，
    /// 一次误写就污染全局解析结果。
    ///
    /// 身份不全（`provider_id` / `model_id` 为空或纯空白）同样直接返回：
    /// 半有效身份一旦落库，读路径会把它原样返回，既覆盖掉用户此前有效的选择，
    /// 又让下游拿到不可用的模型标识。
    ///
    /// 校验通过后落的是 **`trim()` 之后的值**（见 [`normalize_identity`]）：
    /// 只判空不裁值会让 `"  p-a  "` 通过校验却在注册表精确比较时失配
    /// （`resolve_provider_selection` 按 `id` 全等匹配 ⇒ 找不到 provider，静默回落默认项）。
    pub fn set_pending(&self, session_id: &str, selection: ModelSelection) {
        let key = session_id.trim();
        let shape = IdentityShape::of(&selection);
        if key.is_empty() {
            warn_rejected_write("set_pending", "empty session_id", shape);
            return;
        }
        let Some(selection) = normalize_identity(selection) else {
            warn_rejected_write("set_pending", "incomplete identity", shape);
            return;
        };
        let mut guard = self.states.write().unwrap_or_else(PoisonError::into_inner);
        let next = match guard.get(key) {
            Some(state) => fold_pending(state, selection),
            // 未记录过的会话：从空态折叠，语义与 `fold_pending(Default::default(), ..)` 一致。
            None => fold_pending(&ModelSelectionState::default(), selection),
        };
        guard.insert(key.to_string(), next);
    }

    /// 记录「已生效」：本次 `selection` 真的发出去过请求，写入 `last_used` 并清空 `pending`。
    ///
    /// 与 `set_pending` 同款守卫：空会话标识不构成可归因的调用事实，
    /// 身份不全的选择也不构成——它会把 `last_used` 污染成不可用的模型。
    pub fn record_used(&self, session_id: &str, selection: ModelSelection) {
        let key = session_id.trim();
        let shape = IdentityShape::of(&selection);
        if key.is_empty() {
            warn_rejected_write("record_used", "empty session_id", shape);
            return;
        }
        let Some(selection) = normalize_identity(selection) else {
            warn_rejected_write("record_used", "incomplete identity", shape);
            return;
        };
        let mut guard = self.states.write().unwrap_or_else(PoisonError::into_inner);
        let next = match guard.get(key) {
            Some(state) => fold_retired(state, selection),
            None => fold_retired(&ModelSelectionState::default(), selection),
        };
        guard.insert(key.to_string(), next);
    }

    /// 读路径：`pending ?? last_used`。
    ///
    /// 未记录 ⇒ `None`。**不得**在此伪造默认值：那会把「用户没选过」
    /// 伪装成「用户选了默认项」，让后续切换失去可判定性。
    pub fn current(&self, session_id: &str) -> Option<ModelSelection> {
        let key = session_id.trim();
        if key.is_empty() {
            return None;
        }
        let guard = self.states.read().unwrap_or_else(PoisonError::into_inner);
        guard.get(key).and_then(current_selection).cloned()
    }

    /// 两态快照：`pending` 与 `last_used` 分开读出（`current()` 只能看到合并后的结果）。
    ///
    /// 为什么必须有这条读路径：UI 要区分「已选」与「已生效」，而审查 P1 要求
    /// 「没真正发出过请求的选择不得进 `last_used`」——只靠 `current()`（`pending ?? last_used`）
    /// 无法判定退休是否被误触发，测试也就无法证明两态不变量成立。
    pub fn state(&self, session_id: &str) -> Option<ModelSelectionState> {
        let key = session_id.trim();
        if key.is_empty() {
            return None;
        }
        let guard = self.states.read().unwrap_or_else(PoisonError::into_inner);
        guard.get(key).cloned()
    }

    /// 清空某会话的两态状态（会话销毁 / 用户显式重置时调用）。
    ///
    /// 不存在时幂等无副作用（**对抗注入 A4**）：`HashMap::remove` 天然如此，
    /// 不额外判存在——多一次 `contains_key` 只是多一次哈希查找。
    pub fn clear_session(&self, session_id: &str) {
        let key = session_id.trim();
        if key.is_empty() {
            return;
        }
        let mut guard = self.states.write().unwrap_or_else(PoisonError::into_inner);
        guard.remove(key);
    }
}

/// 身份归一化：裁掉首尾空白后仍非空才返回 `Some`。
///
/// 判定与落值必须同源，否则「校验通过、落原值」会让 `"  p-a  "` 通过校验却在
/// 下游精确比较时失配（`resolve_provider_selection` 按 provider `id` 全等匹配，
/// 带空白必然找不到，静默回落默认项——用户选择凭空消失且无任何线索）。
/// 故本函数是**唯一**的判定 + 归一出口：调用点拿到的就是最终要落的值。
///
/// `reasoning_effort` 不参与判定——`None` 是合法取值（表示未指定，交给 provider 默认），
/// 不是身份缺失。
fn normalize_identity(selection: ModelSelection) -> Option<ModelSelection> {
    // 解构即消费：三个字段整体移出，调用方不必再持有一份已校验过的旧值。
    let ModelSelection {
        provider_id,
        model_id,
        reasoning_effort,
    } = selection;
    let provider_id = provider_id.trim().to_string();
    let model_id = model_id.trim().to_string();
    if provider_id.is_empty() || model_id.is_empty() {
        return None;
    }
    Some(ModelSelection {
        provider_id,
        model_id,
        reasoning_effort,
    })
}

/// 被拒写入的身份形状（两个长度）。
///
/// 为什么要单独取一份：`normalize_identity` 消费 `selection`，而拒绝分支必须在
/// 消费之后仍能留痕。这里只取长度——拒绝原因（空会话键 / 身份不全）已足以定位
/// A1 类注入，不必把模型内容写进日志。
#[derive(Clone, Copy)]
struct IdentityShape {
    provider_id_len: usize,
    model_id_len: usize,
}

impl IdentityShape {
    fn of(selection: &ModelSelection) -> Self {
        Self {
            provider_id_len: selection.provider_id.len(),
            model_id_len: selection.model_id.len(),
        }
    }
}

/// 非法写入的留痕：A1 类注入此前是**静默 return**，排查时看不出「写被拒」还是
/// 「根本没写」。这里只记拒绝原因与身份形状，不落模型内容之外的任何用户数据。
fn warn_rejected_write(entry: &str, reason: &str, shape: IdentityShape) {
    tracing::warn!(
        target: "model_selection",
        entry,
        reason,
        provider_id_len = shape.provider_id_len,
        model_id_len = shape.model_id_len,
        "[pony-agent] session model selection write rejected"
    );
}

#[cfg(test)]
mod tests;
