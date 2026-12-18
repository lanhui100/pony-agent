//! B239 / Phase 1：事件缓冲的并发去重、有界写后窗口与检查点即时落盘状态。
//!
//! 从 `mod.rs` 的 `build()` 闭包外移：`build` 有函数行数棘轮，且这里的
//! 「快照 → 提交 → 移除」协议本身就值得单独钉住。锁纪律：
//! 缓冲锁只在快照/收口两个短临界区持有，**绝不跨越 `sessions.write`**。

use super::BufferedTurnEvent;
use crate::agent::turn_event::TurnEvent;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

pub(super) type BufferKey = (String, String);
/// 一次待提交快照：`(键, 事件批, 是否终态批)`。
pub(super) type Snapshot = (BufferKey, Vec<BufferedTurnEvent>, bool);

/// 有界写后（bounded write-behind）阈值：单 turn 未落盘事件数上限。
pub(super) const WRITE_BEHIND_MAX_EVENTS: usize = 32;
/// 有界写后（bounded write-behind）阈值：单 turn 聚合文本字节数上限（8 KiB）。
pub(super) const WRITE_BEHIND_MAX_CHUNK_BYTES: usize = 8 * 1024;

/// 入队事件的持久化级别（用枚举替代 bool 形参：`fn_params_excessive_bools` 是 0 容忍）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum EventKind {
    /// 高频过程事件（如 `AssistantChunk`、`StepStart`、`ProviderUsage`）：
    /// 写时聚合，达到有界写后阈值或遇下一检查点/终态时一并落盘。
    Delta,
    /// 关键状态跃迁检查点（`UserMessage`、带 `tool_calls` 或 `interrupted` 的
    /// `AssistantMessage`、`ToolCall`、`ToolResult`、`HistorySquash` 等）：
    /// 入队即触发增量 flush（不推进 `last_commit_watermark`）。
    Checkpoint,
    /// 轮次终态事件（`TurnEnd`）：入队即触发终态 flush 并推进水位。
    Terminal,
}

/// 需要立即提交的批次快照及其 finalize 语义。
pub(super) struct FlushBatch {
    pub(super) events: Vec<BufferedTurnEvent>,
    pub(super) finalize: bool,
}

/// 提交结果（成功可携带「是否终态批」；失败只释放幂等键）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitOutcome {
    Committed { finalize: bool },
    Failed,
}

/// 进程级事件缓冲的键状态。
///
/// - `batches`：尚未提交的事件批次；
/// - `in_flight`：已快照、提交尚未完成的幂等键。并发的第二路 flush 见到即跳过，
///   保证同一批事件不会被提交两次；
/// - `checkpoint_pending`：该键在途提交期间又收到了新的检查点或达到写后阈值，
///   当前提交收口后必须立即接力刷出尾部，防止关键事件滞留内存；
/// - `terminal_pending`：该键已收到终态事件但 finalize 尚未执行。`finalize` 只在
///   终态提交成功后做一次（此时尚未 `append_turn`），增量 flush 不得提前冻结水位。
#[derive(Default)]
pub(super) struct EventBufferState {
    batches: HashMap<BufferKey, Vec<BufferedTurnEvent>>,
    in_flight: HashSet<BufferKey>,
    checkpoint_pending: HashSet<BufferKey>,
    terminal_pending: HashSet<BufferKey>,
}

fn lock(buffer: &Mutex<EventBufferState>) -> MutexGuard<'_, EventBufferState> {
    buffer.lock().unwrap_or_else(|error| {
        eprintln!("[pony-agent][runtime] event buffer lock poisoned: {error}, recovering");
        error.into_inner()
    })
}

fn exceeds_write_behind_window(batch: &[BufferedTurnEvent]) -> bool {
    if batch.len() >= WRITE_BEHIND_MAX_EVENTS {
        return true;
    }
    let chunk_bytes: usize = batch
        .iter()
        .map(|entry| match &entry.event {
            TurnEvent::AssistantChunk { text, .. } => text.len(),
            _ => 0,
        })
        .sum();
    chunk_bytes >= WRITE_BEHIND_MAX_CHUNK_BYTES
}

/// 入队一条事件；若触发检查点/终态/有界写后阈值且该键没有在途提交，返回需立即提交的快照。
pub(super) fn enqueue(
    buffer: &Mutex<EventBufferState>,
    key: &BufferKey,
    event: TurnEvent,
    produced_at_ms: u64,
    kind: EventKind,
) -> Option<FlushBatch> {
    let mut state = lock(buffer);
    let is_terminal = kind == EventKind::Terminal;
    if is_terminal {
        state.terminal_pending.insert(key.clone());
    } else if kind == EventKind::Checkpoint {
        state.checkpoint_pending.insert(key.clone());
    }
    // 写时聚合：同一 turn 且同 step 的连续 AssistantChunk 合并为一条。仅在键不在 in-flight
    // 时合并——快照里的末条 chunk 可能正在提交，再往它尾巴追加会把「已提交内容」
    // 改写成未提交版本。聚合段保留**首条** chunk 的产生时刻（时间下界）。
    let mut merged_chunk = false;
    if !state.in_flight.contains(key) {
        if let TurnEvent::AssistantChunk { step, text, .. } = &event {
            if let Some(last) = state.batches.get_mut(key).and_then(|batch| batch.last_mut()) {
                if let TurnEvent::AssistantChunk {
                    step: last_step,
                    text: last_text,
                    ..
                } = &mut last.event
                {
                    if *last_step == *step {
                        last_text.push_str(text);
                        merged_chunk = true;
                    }
                }
            }
        }
    }
    if !merged_chunk {
        state
            .batches
            .entry(key.clone())
            .or_default()
            .push(BufferedTurnEvent {
                event,
                produced_at_ms,
            });
    }
    let window_exceeded = state
        .batches
        .get(key)
        .is_some_and(|batch| exceeds_write_behind_window(batch));
    if window_exceeded && !is_terminal {
        state.checkpoint_pending.insert(key.clone());
    }
    let should_flush = is_terminal || kind == EventKind::Checkpoint || window_exceeded;
    if should_flush && !state.in_flight.contains(key) {
        let events = state.batches.get(key).cloned().unwrap_or_default();
        if !events.is_empty() {
            let finalize = state.terminal_pending.contains(key);
            state.in_flight.insert(key.clone());
            state.checkpoint_pending.remove(key);
            return Some(FlushBatch { events, finalize });
        }
    }
    None
}

/// 快照某会话所有未在途的批次并标记 in-flight（缓冲锁内完成，提交在锁外）。
pub(super) fn drain(buffer: &Mutex<EventBufferState>, session_id: &str) -> Vec<Snapshot> {
    let mut state = lock(buffer);
    let mut keys: Vec<BufferKey> = state
        .batches
        .keys()
        .filter(|(sid, _)| sid == session_id)
        .cloned()
        .collect();
    // 稳定顺序：多 turn 提交顺序只由键排序决定，不随 HashMap 迭代顺序抖动。
    keys.sort();
    let mut snapshots = Vec::new();
    for key in keys {
        if state.in_flight.contains(&key) {
            continue;
        }
        let events = state.batches.get(&key).cloned().unwrap_or_default();
        if events.is_empty() {
            continue;
        }
        let finalize = state.terminal_pending.contains(&key);
        state.in_flight.insert(key.clone());
        state.checkpoint_pending.remove(&key);
        snapshots.push((key, events, finalize));
    }
    snapshots
}

/// 提交结束后的收口：成功只摘掉快照覆盖的**前缀**（快照与提交之间新入队的事件
/// 必须留在尾部），失败只释放幂等键、保留缓冲可重试。
///
/// 若提交成功且在途期间尾部又积攒了新的检查点/终态事件，直接返回接力快照并保持
/// `in_flight` 占坑，防止并发 flush 把关键检查点遗留在内存中。
pub(super) fn finish_commit(
    buffer: &Mutex<EventBufferState>,
    key: &BufferKey,
    committed: usize,
    outcome: CommitOutcome,
) -> Option<FlushBatch> {
    let mut state = lock(buffer);
    let (success, finalize) = match outcome {
        CommitOutcome::Committed { finalize } => (true, finalize),
        CommitOutcome::Failed => (false, false),
    };
    if success {
        let mut empty = false;
        if let Some(batch) = state.batches.get_mut(key) {
            let prefix = committed.min(batch.len());
            batch.drain(..prefix);
            empty = batch.is_empty();
        }
        if empty {
            state.batches.remove(key);
        }
        if finalize {
            state.terminal_pending.remove(key);
        }
        // 在途期间若有新的检查点或终态事件到达，立即接力刷出剩余尾部。
        if !empty
            && (state.terminal_pending.contains(key) || state.checkpoint_pending.contains(key))
        {
            let events = state.batches.get(key).cloned().unwrap_or_default();
            if !events.is_empty() {
                let next_finalize = state.terminal_pending.contains(key);
                state.checkpoint_pending.remove(key);
                return Some(FlushBatch {
                    events,
                    finalize: next_finalize,
                });
            }
        }
    }
    state.in_flight.remove(key);
    None
}

/// 提交失败/拿不到写锁时释放尚未提交的快照标记（缓冲保留可重试）。
pub(super) fn release_in_flight<'a>(
    buffer: &Mutex<EventBufferState>,
    keys: impl Iterator<Item = &'a BufferKey>,
) {
    let mut state = lock(buffer);
    for key in keys {
        state.in_flight.remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::turn_event::SerializedToolCall;

    #[test]
    fn checkpoint_event_flushes_immediately_without_finalizing() {
        let buf = Mutex::new(EventBufferState::default());
        let key = ("s1".to_string(), "t1".to_string());
        // Delta stays buffered
        assert!(enqueue(
            &buf,
            &key,
            TurnEvent::TurnStart { turn_id: "t1".into() },
            10,
            EventKind::Delta
        )
        .is_none());
        // Checkpoint flushes accumulated prefix + itself as non-terminal (finalize = false)
        let batch = enqueue(
            &buf,
            &key,
            TurnEvent::UserMessage {
                turn_id: "t1".into(),
                text: "hi".into(),
                attachments: Vec::new(),
                role: None,
                display_text: None,
            },
            11,
            EventKind::Checkpoint,
        )
        .expect("checkpoint must trigger immediate flush");
        assert!(!batch.finalize);
        assert_eq!(batch.events.len(), 2);
        let tail = finish_commit(
            &buf,
            &key,
            batch.events.len(),
            CommitOutcome::Committed { finalize: false },
        );
        assert!(tail.is_none());
    }

    #[test]
    fn in_flight_checkpoint_hands_off_tail_on_finish_commit() {
        let buf = Mutex::new(EventBufferState::default());
        let key = ("s1".to_string(), "t1".to_string());
        let first = enqueue(
            &buf,
            &key,
            TurnEvent::AssistantMessage {
                turn_id: "t1".into(),
                step: 0,
                text: "calling tool".into(),
                reasoning_content: None,
                usage: None,
                chunk_missing: None,
                tool_calls: vec![SerializedToolCall {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
                interrupted: None,
                protocol_replay_state: None,
            },
            100,
            EventKind::Checkpoint,
        )
        .expect("first checkpoint flushes");
        assert_eq!(first.events.len(), 1);
        // While first is in-flight, ToolCall checkpoint arrives -> queued, returns None
        assert!(enqueue(
            &buf,
            &key,
            TurnEvent::ToolCall {
                turn_id: "t1".into(),
                step: 0,
                call_id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                started_at_ms: Some(101),
                description: None,
                parent_activity_id: None,
            },
            101,
            EventKind::Checkpoint,
        )
        .is_none());
        // finish_commit hands off the queued checkpoint tail immediately!
        let tail = finish_commit(
            &buf,
            &key,
            first.events.len(),
            CommitOutcome::Committed { finalize: false },
        )
        .expect("queued checkpoint must be handed off immediately");
        assert!(!tail.finalize);
        assert_eq!(tail.events.len(), 1);
        assert_eq!(tail.events[0].event.type_name(), "tool/call");
        assert!(finish_commit(
            &buf,
            &key,
            tail.events.len(),
            CommitOutcome::Committed { finalize: false },
        )
        .is_none());
    }

    #[test]
    fn write_behind_window_flushes_large_assistant_chunks() {
        let buf = Mutex::new(EventBufferState::default());
        let key = ("s1".to_string(), "t1".to_string());
        let half = "a".repeat(WRITE_BEHIND_MAX_CHUNK_BYTES / 2);
        assert!(enqueue(
            &buf,
            &key,
            TurnEvent::AssistantChunk {
                turn_id: "t1".into(),
                step: 0,
                text: half.clone(),
            },
            1,
            EventKind::Delta,
        )
        .is_none());
        let flushed = enqueue(
            &buf,
            &key,
            TurnEvent::AssistantChunk {
                turn_id: "t1".into(),
                step: 0,
                text: half,
            },
            2,
            EventKind::Delta,
        )
        .expect("exceeding byte threshold must trigger incremental flush");
        assert!(!flushed.finalize);
        assert_eq!(flushed.events.len(), 1);
    }

    #[test]
    fn assistant_chunks_do_not_merge_across_different_steps() {
        let buf = Mutex::new(EventBufferState::default());
        let key = ("s1".to_string(), "t1".to_string());
        assert!(enqueue(
            &buf,
            &key,
            TurnEvent::AssistantChunk {
                turn_id: "t1".into(),
                step: 0,
                text: "step0".into(),
            },
            1,
            EventKind::Delta,
        )
        .is_none());
        assert!(enqueue(
            &buf,
            &key,
            TurnEvent::AssistantChunk {
                turn_id: "t1".into(),
                step: 1,
                text: "step1".into(),
            },
            2,
            EventKind::Delta,
        )
        .is_none());
        let drained = drain(&buf, "s1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].1.len(), 2);
    }
}
