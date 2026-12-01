//! P1-B：幂等双模式子代理/会话信箱（实例级隔离，无全局单例）。
//!
//! 核心原语：
//! - **双投递模式**：
//!   - `WakeExecute`（唤醒投递）：写入收件箱并返回 `should_wake = true`，通知调度层唤醒/驱动目标；
//!   - `SilentInject`（静默塞纸条）：写入收件箱但返回 `should_wake = false`，不唤醒模型，留待下轮消费。
//! - **`delivery_id` 幂等去重**：同一目标会话下重复提交相同 `delivery_id` 时直接返回原 `message_id`、
//!   `deduplicated = true`、`should_wake = false`，绝不重复入队或重复唤醒；
//! - **有界防泄漏**：每目标收件箱深度受 `MAX_INBOX_DEPTH_PER_TARGET` 限制，去重环受
//!   `MAX_DEDUP_IDS_PER_TARGET` 限制，消息体积受 `MAX_MAILBOX_MESSAGE_BYTES` 限制。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 单条信箱消息最大字节数。
pub const MAX_MAILBOX_MESSAGE_BYTES: usize = 200_000;
/// 单个目标收件箱最大未读深度（超限背压返回 `mailbox_full`）。
pub const MAX_INBOX_DEPTH_PER_TARGET: usize = 256;
/// 单个目标保留的幂等 `delivery_id` 环形窗口大小。
pub const MAX_DEDUP_IDS_PER_TARGET: usize = 512;
/// 信箱保留的最大目标槽位数（超限时优先淘汰空队列目标，防一次性子代理 ID 导致内存单调增长）。
pub const MAX_MAILBOX_TARGETS: usize = 1024;

/// 双模式投递语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MailboxDeliveryMode {
    /// 唤醒执行：入队并指示调度层唤醒目标代理。
    #[default]
    WakeExecute,
    /// 静默塞纸条：仅写入收件箱，不唤醒模型，留待目标下一回合自然消费。
    SilentInject,
}

/// 投递请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxDeliverRequest {
    pub target: String,
    pub content: String,
    #[serde(default)]
    pub sender: Option<String>,
    /// 可选幂等键：同一 target 下相同 `delivery_id` 仅生效一次。
    #[serde(default)]
    pub delivery_id: Option<String>,
    #[serde(default)]
    pub mode: MailboxDeliveryMode,
    /// 是否插队到收件箱队首（Steer）。
    #[serde(default)]
    pub steer: bool,
}

/// 收件箱内的一条待消费消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxMessage {
    pub message_id: String,
    pub delivery_id: Option<String>,
    pub sender: Option<String>,
    pub target: String,
    pub content: String,
    pub mode: MailboxDeliveryMode,
    pub steer: bool,
    pub created_at_ms: u64,
}

/// 投递回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxDeliverOutcome {
    pub message_id: String,
    pub deduplicated: bool,
    pub should_wake: bool,
    pub pending_inbox_len: usize,
    pub mode: MailboxDeliveryMode,
}

#[derive(Default)]
struct TargetMailbox {
    queue: VecDeque<MailboxMessage>,
    /// `delivery_id -> message_id`
    dedup_map: HashMap<String, String>,
    /// FIFO 淘汰队列，维持 `dedup_map.len() <= MAX_DEDUP_IDS_PER_TARGET`
    dedup_order: VecDeque<String>,
}

impl TargetMailbox {
    fn record_dedup(&mut self, delivery_id: String, message_id: String) {
        if self.dedup_map.contains_key(&delivery_id) {
            return;
        }
        while self.dedup_order.len() >= MAX_DEDUP_IDS_PER_TARGET {
            if let Some(evicted) = self.dedup_order.pop_front() {
                self.dedup_map.remove(&evicted);
            }
        }
        self.dedup_order.push_back(delivery_id.clone());
        self.dedup_map.insert(delivery_id, message_id);
    }
}

/// 按 `HostControlPlane` 实例隔离的幂等双模式信箱。
#[derive(Default)]
pub struct SessionMailbox {
    targets: Mutex<HashMap<String, TargetMailbox>>,
}

impl std::fmt::Debug for SessionMailbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .targets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("SessionMailbox")
            .field("active_targets", &count)
            .finish()
    }
}

impl SessionMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// 投递消息：支持 `delivery_id` 幂等去重与 `SilentInject` / `WakeExecute` 双模式。
    pub fn deliver(
        &self,
        req: MailboxDeliverRequest,
        now_ms: u64,
    ) -> Result<MailboxDeliverOutcome, String> {
        let target = req.target.trim().to_string();
        if target.is_empty() {
            return Err("mailbox target cannot be empty".to_string());
        }
        if req.content.len() > MAX_MAILBOX_MESSAGE_BYTES {
            return Err(format!(
                "mailbox message exceeds {MAX_MAILBOX_MESSAGE_BYTES} bytes"
            ));
        }
        let delivery_id = req
            .delivery_id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());

        let mut guard = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.contains_key(&target) && guard.len() >= MAX_MAILBOX_TARGETS {
            if let Some(empty_key) = guard
                .iter()
                .find(|(_, b)| b.queue.is_empty())
                .map(|(k, _)| k.clone())
            {
                guard.remove(&empty_key);
            }
        }
        let box_state = guard.entry(target.clone()).or_default();

        // 1. 幂等校验：命中历史 delivery_id 直接返回原 message_id，不重复入队、不重复唤醒。
        if let Some(ref did) = delivery_id {
            if let Some(existing_msg_id) = box_state.dedup_map.get(did) {
                return Ok(MailboxDeliverOutcome {
                    message_id: existing_msg_id.clone(),
                    deduplicated: true,
                    should_wake: false,
                    pending_inbox_len: box_state.queue.len(),
                    mode: req.mode,
                });
            }
        }

        // 2. 有界队列深度背压。
        if box_state.queue.len() >= MAX_INBOX_DEPTH_PER_TARGET {
            return Err("mailbox_full".to_string());
        }

        let message_id = format!("mbx-{}", Uuid::new_v4());
        if let Some(ref did) = delivery_id {
            box_state.record_dedup(did.clone(), message_id.clone());
        }

        let msg = MailboxMessage {
            message_id: message_id.clone(),
            delivery_id,
            sender: req.sender,
            target,
            content: req.content,
            mode: req.mode,
            steer: req.steer,
            created_at_ms: now_ms,
        };
        if req.steer {
            box_state.queue.push_front(msg);
        } else {
            box_state.queue.push_back(msg);
        }

        Ok(MailboxDeliverOutcome {
            message_id,
            deduplicated: false,
            should_wake: req.mode == MailboxDeliveryMode::WakeExecute,
            pending_inbox_len: box_state.queue.len(),
            mode: req.mode,
        })
    }

    /// 一次性取出目标会话当前全部待消费消息（保持队首 steer 优先、队尾 FIFO 顺序）。
    pub fn drain(&self, target: &str) -> Vec<MailboxMessage> {
        let key = target.trim();
        let mut guard = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(box_state) = guard.get_mut(key) else {
            return Vec::new();
        };
        box_state.queue.drain(..).collect()
    }

    /// 查询目标会话当前待消费消息数。
    pub fn pending_len(&self, target: &str) -> usize {
        let key = target.trim();
        let guard = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        guard.get(key).map(|b| b.queue.len()).unwrap_or(0)
    }

    /// 会话删除时清理收件箱与去重记录，防止内存残留。
    pub fn clear_target(&self, target: &str) {
        let key = target.trim();
        let mut guard = self.targets.lock().unwrap_or_else(PoisonError::into_inner);
        guard.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_inject_does_not_wake_and_delivery_id_is_idempotent() {
        let mailbox = SessionMailbox::new();

        // 1. 静默塞纸条：入队但 should_wake == false
        let silent = mailbox
            .deliver(
                MailboxDeliverRequest {
                    target: "agent-1".to_string(),
                    content: "FYI: rate limit approaching".to_string(),
                    sender: Some("lead".to_string()),
                    delivery_id: Some("deliv-001".to_string()),
                    mode: MailboxDeliveryMode::SilentInject,
                    steer: false,
                },
                1_000,
            )
            .expect("silent deliver");
        assert!(!silent.deduplicated);
        assert!(!silent.should_wake);
        assert_eq!(silent.pending_inbox_len, 1);

        // 2. 相同 delivery_id 重复投递（即便改为 WakeExecute）：幂等去重，不重复入队、不唤醒
        let dup = mailbox
            .deliver(
                MailboxDeliverRequest {
                    target: "agent-1".to_string(),
                    content: "duplicate".to_string(),
                    sender: Some("lead".to_string()),
                    delivery_id: Some("deliv-001".to_string()),
                    mode: MailboxDeliveryMode::WakeExecute,
                    steer: false,
                },
                1_100,
            )
            .expect("dup deliver");
        assert!(dup.deduplicated);
        assert!(!dup.should_wake);
        assert_eq!(dup.message_id, silent.message_id);
        assert_eq!(dup.pending_inbox_len, 1);

        // 3. 新 delivery_id 唤醒投递 + steer 插队到队首
        let wake = mailbox
            .deliver(
                MailboxDeliverRequest {
                    target: "agent-1".to_string(),
                    content: "URGENT: stop and summarize".to_string(),
                    sender: Some("lead".to_string()),
                    delivery_id: Some("deliv-002".to_string()),
                    mode: MailboxDeliveryMode::WakeExecute,
                    steer: true,
                },
                1_200,
            )
            .expect("wake deliver");
        assert!(!wake.deduplicated);
        assert!(wake.should_wake);
        assert_eq!(wake.pending_inbox_len, 2);

        let drained = mailbox.drain("agent-1");
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].content, "URGENT: stop and summarize");
        assert_eq!(drained[1].content, "FYI: rate limit approaching");
        assert_eq!(mailbox.pending_len("agent-1"), 0);
    }

    #[test]
    fn enforces_bounded_inbox_depth_and_dedup_eviction() {
        let mailbox = SessionMailbox::new();
        for i in 0..MAX_INBOX_DEPTH_PER_TARGET {
            mailbox
                .deliver(
                    MailboxDeliverRequest {
                        target: "busy-agent".to_string(),
                        content: format!("msg-{i}"),
                        sender: None,
                        delivery_id: Some(format!("id-{i}")),
                        mode: MailboxDeliveryMode::SilentInject,
                        steer: false,
                    },
                    i as u64,
                )
                .expect("within depth");
        }
        let full = mailbox.deliver(
            MailboxDeliverRequest {
                target: "busy-agent".to_string(),
                content: "overflow".to_string(),
                sender: None,
                delivery_id: Some("id-overflow".to_string()),
                mode: MailboxDeliveryMode::WakeExecute,
                steer: false,
            },
            9_999,
        );
        assert_eq!(full.err().as_deref(), Some("mailbox_full"));
    }

    #[test]
    fn dedup_ring_evicts_oldest_id_after_512_entries() {
        let mailbox = SessionMailbox::new();
        for i in 0..MAX_DEDUP_IDS_PER_TARGET {
            mailbox
                .deliver(
                    MailboxDeliverRequest {
                        target: "ring-agent".to_string(),
                        content: format!("m-{i}"),
                        sender: None,
                        delivery_id: Some(format!("ring-{i}")),
                        mode: MailboxDeliveryMode::SilentInject,
                        steer: false,
                    },
                    i as u64,
                )
                .expect("deliver");
            if i % 128 == 127 {
                let _ = mailbox.drain("ring-agent");
            }
        }
        // 第 513 个新 delivery_id 挤出最早的 ring-0
        mailbox
            .deliver(
                MailboxDeliverRequest {
                    target: "ring-agent".to_string(),
                    content: "m-512".to_string(),
                    sender: None,
                    delivery_id: Some("ring-512".to_string()),
                    mode: MailboxDeliveryMode::SilentInject,
                    steer: false,
                },
                10_000,
            )
            .expect("deliver 512");
        let reaccepted = mailbox
            .deliver(
                MailboxDeliverRequest {
                    target: "ring-agent".to_string(),
                    content: "ring-0-again".to_string(),
                    sender: None,
                    delivery_id: Some("ring-0".to_string()),
                    mode: MailboxDeliveryMode::SilentInject,
                    steer: false,
                },
                10_001,
            )
            .expect("evicted ring-0 can be re-delivered");
        assert!(!reaccepted.deduplicated);
    }
}
