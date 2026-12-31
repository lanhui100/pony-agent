//! L3-3 停写后的旧自动记忆写入兼容性测试壳。
//! 仅在 `#[cfg(test)]` 下编译以保留 hook guard/transform 与 evidence 持久化合约测试。

use super::{
    extract_long_term_memory_from_user_message, memory_record_identity, LongTermMemoryRecord,
    MemoryWriteHookExecutor, SessionState,
};
use pony_protocol::hooks::{
    merge_patch_results, HookPatchConflictPolicy, HookPatchOperationKind, HookPatchTarget,
    HookStructuredResult, MemoryWriteHookEnvelope, MemoryWriteHookPoint, MemoryWriteIntentRecord,
    MemoryWriteOperation, MemoryWriteTarget, PersistedEffectEvidence,
};

pub(in crate::session) fn update_long_term_memory_from_user_message(
    session: &mut SessionState,
    user_message: &str,
    hook_executor: &dyn MemoryWriteHookExecutor,
) -> bool {
    let extracted_entries = extract_long_term_memory_from_user_message(user_message);
    if extracted_entries.is_empty() {
        return false;
    }

    let existing_entries = session.long_term_memory_entries.clone();
    let mut planned_writes = plan_memory_write_intents(&existing_entries, &extracted_entries);
    if let Some(envelope) = build_memory_write_hook_envelope(
        &session.conversation_id,
        user_message,
        planned_writes.clone(),
    ) {
        let hook_results = hook_executor.execute(&envelope).unwrap_or_default();
        session.memory_write_hook_trace_records.extend(
            hook_results
                .iter()
                .map(pony_protocol::hooks::HookExecutionResult::to_trace_record),
        );
        let hook_outcome =
            apply_memory_write_hook_results(&existing_entries, &mut planned_writes, &hook_results);
        if hook_outcome.blocked {
            return false;
        }
    }

    recalculate_planned_memory_write_operations(&existing_entries, &mut planned_writes);
    if let Some(envelope) = build_memory_write_hook_envelope(
        &session.conversation_id,
        user_message,
        planned_writes.clone(),
    ) {
        session.memory_write_evidence.extend(
            planned_writes
                .iter()
                .filter(|planned| planned.operation != MemoryWriteOperation::Noop)
                .map(|planned| build_persisted_memory_write_evidence(&envelope, planned)),
        );
    }

    let mut changed = false;
    for planned in planned_writes {
        let entry = planned.entry;
        match session
            .long_term_memory_entries
            .iter_mut()
            .find(|existing| memory_record_identity(existing) == memory_record_identity(&entry))
        {
            Some(existing)
                if existing.content == entry.content && existing.source == entry.source => {}
            Some(existing) => {
                *existing = entry;
                changed = true;
            }
            None => {
                session.long_term_memory_entries.push(entry);
                changed = true;
            }
        }
    }

    changed
}

#[derive(Default)]
struct MemoryWriteHookApplicationOutcome {
    blocked: bool,
}

#[derive(Clone)]
struct PlannedMemoryWrite {
    key: String,
    entry: LongTermMemoryRecord,
    operation: MemoryWriteOperation,
}

fn plan_memory_write_intents(
    existing_entries: &[LongTermMemoryRecord],
    extracted_entries: &[LongTermMemoryRecord],
) -> Vec<PlannedMemoryWrite> {
    extracted_entries
        .iter()
        .cloned()
        .map(|entry| {
            let operation = match existing_entries
                .iter()
                .find(|existing| memory_record_identity(existing) == memory_record_identity(&entry))
            {
                Some(existing)
                    if existing.content == entry.content && existing.source == entry.source =>
                {
                    MemoryWriteOperation::Noop
                }
                Some(_) => MemoryWriteOperation::Update,
                None => MemoryWriteOperation::Insert,
            };
            PlannedMemoryWrite {
                key: memory_record_identity(&entry),
                entry,
                operation,
            }
        })
        .collect()
}

fn recalculate_planned_memory_write_operations(
    existing_entries: &[LongTermMemoryRecord],
    planned_writes: &mut [PlannedMemoryWrite],
) {
    for planned in planned_writes {
        planned.operation = match existing_entries.iter().find(|existing| {
            memory_record_identity(existing) == memory_record_identity(&planned.entry)
        }) {
            Some(existing)
                if existing.content == planned.entry.content
                    && existing.source == planned.entry.source =>
            {
                MemoryWriteOperation::Noop
            }
            Some(_) => MemoryWriteOperation::Update,
            None => MemoryWriteOperation::Insert,
        };
        planned.key = memory_record_identity(&planned.entry);
    }
}

#[expect(clippy::manual_let_else, reason = "保持既有控制流分支结构以提高错误与回退路径可读性")]
fn apply_memory_write_hook_results(
    existing_entries: &[LongTermMemoryRecord],
    planned_writes: &mut [PlannedMemoryWrite],
    hook_results: &[pony_protocol::hooks::HookExecutionResult],
) -> MemoryWriteHookApplicationOutcome {
    for result in hook_results {
        if result.blocked {
            return MemoryWriteHookApplicationOutcome { blocked: true };
        }
        if matches!(result.structured_result, HookStructuredResult::Deny(_)) {
            return MemoryWriteHookApplicationOutcome { blocked: true };
        }
    }

    let transform_results = hook_results
        .iter()
        .filter(|result| result.result_kind == pony_protocol::hooks::HookResultKind::Patch)
        .cloned()
        .collect::<Vec<_>>();
    if transform_results.is_empty() {
        return MemoryWriteHookApplicationOutcome { blocked: false };
    }

    let merged =
        match merge_patch_results(&transform_results, HookPatchConflictPolicy::LastWriteWins) {
            Ok(merged) => merged,
            Err(_) => return MemoryWriteHookApplicationOutcome { blocked: false },
        };

    for operation in merged.operations {
        let patch = operation.operation;
        if patch.target != HookPatchTarget::MemoryWriteIntent {
            continue;
        }
        if patch.operation != HookPatchOperationKind::Set {
            continue;
        }

        let Some((index, field)) = parse_memory_write_patch_path(&patch.path) else {
            continue;
        };
        let Some(planned) = planned_writes.get_mut(index) else {
            continue;
        };
        let Some(value_text) = patch
            .value_text
            .clone()
            .or_else(|| patch.value_summary.clone())
        else {
            continue;
        };

        match field {
            MemoryWritePatchField::Kind => planned.entry.kind = value_text,
            MemoryWritePatchField::Content => planned.entry.content = value_text,
            MemoryWritePatchField::Source => planned.entry.source = value_text,
            MemoryWritePatchField::Operation => {
                if let Some(operation) = parse_memory_write_operation(&value_text) {
                    planned.operation = operation;
                }
            }
        }
    }

    recalculate_planned_memory_write_operations(existing_entries, planned_writes);
    MemoryWriteHookApplicationOutcome { blocked: false }
}

#[derive(Clone, Copy)]
enum MemoryWritePatchField {
    Kind,
    Content,
    Source,
    Operation,
}

fn parse_memory_write_patch_path(path: &str) -> Option<(usize, MemoryWritePatchField)> {
    let suffix = path.strip_prefix("writes[")?;
    let (index_text, field_text) = suffix.split_once("].")?;
    let index = index_text.parse::<usize>().ok()?;
    let field = match field_text {
        "kind" => MemoryWritePatchField::Kind,
        "content" => MemoryWritePatchField::Content,
        "source" => MemoryWritePatchField::Source,
        "operation" => MemoryWritePatchField::Operation,
        _ => return None,
    };
    Some((index, field))
}

fn parse_memory_write_operation(value: &str) -> Option<MemoryWriteOperation> {
    match value.trim().to_ascii_lowercase().as_str() {
        "insert" => Some(MemoryWriteOperation::Insert),
        "update" => Some(MemoryWriteOperation::Update),
        "noop" => Some(MemoryWriteOperation::Noop),
        _ => None,
    }
}

fn build_memory_write_hook_envelope(
    session_id: &str,
    user_message: &str,
    planned_writes: Vec<PlannedMemoryWrite>,
) -> Option<MemoryWriteHookEnvelope> {
    if planned_writes.is_empty() {
        return None;
    }

    Some(MemoryWriteHookEnvelope {
        session_id: Some(session_id.to_string()),
        hook_point: MemoryWriteHookPoint::LongTermMemoryWrite,
        target: MemoryWriteTarget::LongTermMemory,
        source_boundary: "session.update_long_term_memory_from_user_message".to_string(),
        user_message_summary: summarize_memory_text(user_message),
        writes: planned_writes
            .into_iter()
            .map(|planned| MemoryWriteIntentRecord {
                key: planned.key,
                kind: planned.entry.kind,
                content_summary: summarize_memory_text(&planned.entry.content),
                content: planned.entry.content,
                source: planned.entry.source,
                operation: planned.operation,
            })
            .collect(),
    })
}

fn build_persisted_memory_write_evidence(
    envelope: &MemoryWriteHookEnvelope,
    planned: &PlannedMemoryWrite,
) -> PersistedEffectEvidence {
    PersistedEffectEvidence {
        evidence_id: format!(
            "memory-write:{}:{}",
            planned.key, planned.entry.updated_at_ms
        ),
        effect_kind: "memory_write.long_term_memory".to_string(),
        boundary: "session.update_long_term_memory_from_user_message".to_string(),
        target_session_id: envelope.session_id.clone(),
        source_history_node_id: None,
        target_summary: format!(
            "{}:{}",
            planned.entry.kind,
            summarize_memory_text(&planned.entry.content)
        ),
        persistence_ref: format!("long_term_memory_entries/{}", planned.key),
        replay_decision_basis:
            "persisted memory write evidence is required to avoid replaying side effects"
                .to_string(),
        persisted_at_ms: planned.entry.updated_at_ms,
        replay_required_if_missing: true,
    }
}

fn summarize_memory_text(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = normalized.trim();
    if normalized.chars().count() <= 80 {
        return normalized.to_string();
    }
    let mut summary = String::new();
    for (index, ch) in normalized.chars().enumerate() {
        if index >= 77 {
            break;
        }
        summary.push(ch);
    }
    summary.push_str("...");
    summary
}

