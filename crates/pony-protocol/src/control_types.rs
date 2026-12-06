use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PendingControlRequestKind {
    Interaction,
    Approval,
    /// P1-2：泛化挂起——等待外部事件/Webhook/定时回调唤醒。
    ExternalEvent,
    /// P1-2：泛化挂起——等待后台子任务/子代理完成回传。
    SubtaskWait,
}
