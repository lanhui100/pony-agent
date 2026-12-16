//! 会话级模型选择的两态状态机（`pending` / `last_used`）。
//!
//! 对标 `deepseek-harness` 的 `model/selection` 投影：用户「已选」与轮次「已生效」是
//! 两个不同的事实，必须先分开表达，否则 UI 只能笼统说一句「已切换模型」，
//! 而 trace 里也答不出「这一跳用的哪个模型」。
//!
//! # 为什么是两态
//!
//! - `pending`：用户**已选**、但尚未被任何一次真实 provider 调用消费。语义等价于
//!   「下一次请求将使用它」。
//! - `last_used`：最近一次**真正发出**过请求的选择。它是「已生效」的证据。
//!
//! 两态分离的直接收益：一次切换在数据上可被判定为「未生效」——只要 `pending` 仍在。
//! 折叠规则由 [`fold_pending`] / [`fold_retired`] 两个纯函数单点定义，
//! 读路径由 [`current_selection`] 单点定义，避免各调用点各自拼装。
//!
//! # 为什么不落盘
//!
//! 本状态机的唯一消费者是「hop 边界重解析 provider」（后续批次）。在此之前它没有
//! 任何跨进程语义，落盘只会制造两份互相漂移的真相源：用户级偏好已经由
//! `providers.json` 的 `selected_model_id` 承担。故两态状态**只活在进程内**，
//! 进程重启后 `pending` 自然丢失，回落 `providers.json` 的选中项。
//!
//! 这条边界是刻意的：先建立正确的读路径与写入点，再谈持久化，避免
//! 「先落盘、后改语义」造成的二次迁移。

use serde::{Deserialize, Serialize};

/// 思考强度档位（`low` / `medium` / `high` / `max`）。
///
/// # 为什么定义在这里
///
/// 本枚举是 provider 能力面与协议面共用的**纯值域**，没有任何 IO 与注册表状态。
/// 依赖方向是 `pony-provider → pony-protocol`，所以它必须住在下游可复用的这一层，
/// 否则协议类型无法引用它（反向引用会形成 crate 循环依赖）。
///
/// wire 形状（`lowercase`）与既有 `pony-provider` 侧同名类型逐字一致，
/// 因此这是纯位置迁移，不是协议变更。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Max,
}

/// 一次模型选择的完整身份：换 provider、换模型、换思考强度都算「换选择」。
///
/// 三者必须一起携带，否则「同模型不同强度」会被误判成同一次选择，
/// 从而漏掉前缀缓存失效的判定。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    /// provider 注册表键（`providers.json` 中的 provider id）。
    pub provider_id: String,
    /// provider 侧模型标识（上游 `model` 字段的取值）。
    pub model_id: String,
    /// 思考强度。`None` 表示未指定（交给 provider 默认），不等同于任何一档。
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// 会话级两态状态：`last_used` 是已生效事实，`pending` 是已选未用事实。
///
/// 两态皆空 ⇒ 该会话尚未做过任何选择，读路径必须返回 `None`
/// 并回落到注册表默认选中项，**不得**在此处伪造默认值。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelectionState {
    /// 最近一次真正发出过请求的选择。
    pub last_used: Option<ModelSelection>,
    /// 用户已选、但尚未被任何真实调用消费的选择。
    pub pending: Option<ModelSelection>,
}

/// 记录一次「用户已选」：写入 `pending`，`last_used` 原样保留。
///
/// 幂等：同一 `selection` 连续调用两次，结果完全相同（无累加、无历史）。
/// 之所以不把 `last_used` 一起改掉：选择尚未生效，把旧事实覆盖掉会让
/// 「当前实际在用的模型」失去证据。
pub fn fold_pending(state: &ModelSelectionState, selection: ModelSelection) -> ModelSelectionState {
    ModelSelectionState {
        last_used: state.last_used.clone(),
        pending: Some(selection),
    }
}

/// 退休一次「已生效」：把 `used` 记入 `last_used`，并清空 `pending`。
///
/// 调用时机是「请求真的发出去了」——此刻选择才成为事实。
/// `pending` 必须清空：它表达的是「尚未生效」，保留会让读路径继续返回旧值。
///
/// `state` 只参与签名一致性（两个折叠函数形状对称，调用方可互换），
/// 本折叠的输出完全由 `used` 决定；参数故意保留以便未来加入「从旧态继承」的字段。
pub fn fold_retired(_state: &ModelSelectionState, used: ModelSelection) -> ModelSelectionState {
    ModelSelectionState {
        last_used: Some(used),
        pending: None,
    }
}

/// 读路径：返回当前应生效的选择（`pending` 优先，其次 `last_used`）。
///
/// 两态皆空返回 `None`，由调用方回落到注册表默认选中项。
/// 这里**不得**回落到任何默认值：那会把「用户没选过」伪装成「用户选了默认项」，
/// 使后续切换失去可判定性。
pub fn current_selection(state: &ModelSelectionState) -> Option<&ModelSelection> {
    state.pending.as_ref().or(state.last_used.as_ref())
}
