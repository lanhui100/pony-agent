//! ask_plan_commands: Ask (`Interaction`) and Plan host control-plane surface (PA-076 task 4.4).
//!
//! These are the host-agnostic read/write adapters the Tauri command layer calls. Ask
//! list/answer/cancel/expire delegate to `ask_control` (which drives the dispatcher's
//! compare-and-swap control-request store); Plan 模式的 读取/进入/退出/审核 委托给
//! `pony_tools::plan_mode` 的进程级注册表（Plan 是会话级协作模式，不是步骤清单）；the graph
//! Ask wait bind/resume surface wires a run's `wait_user` suspension to a
//! `PendingControlRequest` (design.md Decision 5). Everything returns serializable
//! `serde_json::Value` projections so no Tauri type leaks into core.
use super::{HostControlPlane};
use crate::agent::ask_control;
use crate::agent::ask_persistence::{AskLifecycleState, PersistedAsk};
use crate::agent::dispatcher::ControlRequestAuthorization;
use crate::agent::graph::{GraphAskResumeInjection, GraphAskWaitBinding};
use crate::agent::tool_runtime::PendingControlRequestState;
use serde_json::{json, Value};

// ADR 0092 回归：宿主续轮文案不得让仍在等待作答的 Ask 过期（见同目录子模块）。
#[cfg(test)]
mod goal_round_prompt_tests;

impl HostControlPlane {
    // ── Ask control surface (design.md Decision 5 / ADR 0074) ────────────────────────────

    /// Snapshot of pending `Interaction` (Ask) requests **inside one session scope**.
    ///
    /// Contract §5/§4: the session scope is mandatory. An unscoped call returns an empty array
    /// (`ask_scope_required` is logged) instead of leaking other sessions' `requestId`/`version`;
    /// the projection never carries `nonce` (a server-held CAS credential). The durable store is
    /// the only source — a request that exists only in a process-local mirror is not "pending".
    pub fn list_pending_asks(&self, session_id: Option<&str>) -> Value {
        let Some(session_id) = session_id.map(str::trim).filter(|scope| !scope.is_empty()) else {
            eprintln!(
                "[pony-agent] ask_list_pending: ask_scope_required (unscoped listing is fail-closed)"
            );
            return Value::Array(Vec::new());
        };
        let Some(store) = self.ask_store.as_ref() else {
            eprintln!(
                "[pony-agent] ask_list_pending: ask_scope_required (host has no durable Ask store)"
            );
            return Value::Array(Vec::new());
        };
        // Landing self-heal (contract §5): a crashed/partial answer is rebuilt from the durable
        // `Answered` record instead of being lost. Cheap (indexed, usually zero rows).
        let _ = self.sweep_unlanded_answer_landings(session_id);
        match store.load_pending(session_id) {
            Ok(records) => Value::Array(
                records
                    .iter()
                    .filter(|record| record.session_id == session_id)
                    .map(persisted_ask_projection)
                    .collect(),
            ),
            Err(error) => {
                // Fail closed: an unreadable store must not silently fall back to process memory.
                eprintln!(
                    "[pony-agent] ask_list_pending: read failed for `{session_id}`: {error}"
                );
                Value::Array(Vec::new())
            }
        }
    }

    /// Returns the persisted lifecycle state for an Ask, if it exists.
    ///
    /// ADR 0074 / DSH alignment: an Ask is session state and never expires by wall clock. The
    /// persisted `state` is the only truth — a caller must **not** infer "expired" from the
    /// request disappearing out of the pending snapshot (that snapshot only lists `Pending`).
    ///
    /// `Err` is reserved for **read failures** (IO / lock / missing scope) so a UI can tell
    /// "the truth could not be read" apart from "there is no record", and therefore keep a live
    /// panel open instead of silently closing the user's question.
    pub fn get_ask_lifecycle_state(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<AskLifecycleState>, String> {
        let session_id = session_id.trim();
        let request_id = request_id.trim();
        if session_id.is_empty() || request_id.is_empty() {
            return Err(format!(
                "ask_scope_required: reading the lifecycle of `{request_id}` requires a non-empty session scope"
            ));
        }
        if let Some(store) = self.ask_store.as_ref() {
            match store.load_ask(session_id, request_id) {
                Ok(Some(record)) if record.session_id == session_id => {
                    return Ok(Some(record.state));
                }
                Ok(_) => {}
                Err(error) => return Err(error),
            }
        }
        // No durable store (or no durable record): the dispatcher mirror is the only witness.
        Ok(self
            .ask_dispatcher
            .pending_request(request_id)
            .filter(|req| req.session_id.as_deref() == Some(session_id))
            .and_then(|req| match req.state {
                crate::agent::tool_runtime::PendingControlRequestState::Pending => {
                    Some(AskLifecycleState::Pending)
                }
                crate::agent::tool_runtime::PendingControlRequestState::Consumed => {
                    Some(AskLifecycleState::Answered)
                }
                crate::agent::tool_runtime::PendingControlRequestState::Cancelled => {
                    Some(AskLifecycleState::Cancelled)
                }
                crate::agent::tool_runtime::PendingControlRequestState::Expired => {
                    // Ask has no wall-clock TTL (ADR 0074): `Expired` is an Approval-only mirror
                    // state. Never translate it into `Superseded` — that would tell the user "a
                    // newer message replaced your question", which is not what happened.
                    eprintln!(
                        "[pony-agent] ask_lifecycle: dispatcher reported Expired for Ask `{request_id}` (unexpected: Ask has no wall-clock TTL)"
                    );
                    None
                }
            }))
    }

    /// Legacy unscoped entry: **always fails closed** (`ask_scope_required`).
    ///
    /// Contract §4: answering requires a session scope so a record can never be consumed from
    /// another session's context. Kept only for API compatibility; hosts call
    /// [`Self::answer_ask_in_session`]. It never touches the record or the dispatcher mirror.
    pub fn answer_ask(
        &self,
        request_id: &str,
        _expected_version: u64,
        _answer: Value,
    ) -> Result<Value, String> {
        self.unscoped_ask_error("answering", request_id)
    }

    /// Answer an Ask inside an explicit session scope (contract §4 four-tuple CAS).
    ///
    /// `nonce` is **server-held**: it is read from the durable record, never supplied by the
    /// caller. The CAS is `(session_id, request_id, version, nonce, state)` and is committed on
    /// disk first; a missing durable record is `ask_not_found` (no memory-mirror fallback).
    pub fn answer_ask_in_session(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
        answer: Value,
    ) -> Result<Value, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(format!(
                "ask_scope_required: answering `{request_id}` requires a non-empty session scope"
            ));
        }
        let store = self.ask_store.as_ref().ok_or_else(|| {
            "ask_scope_required: host has no durable Ask store; refusing memory-only answer"
                .to_string()
        })?;
        let record = store
            .load_ask(session_id, request_id)?
            .filter(|record| record.session_id == session_id)
            .ok_or_else(|| {
                format!("ask_not_found: no persisted Ask `{request_id}` in session `{session_id}`")
            })?;
        // Contract §4/§5: the user's answer is committed **in the same transaction** as the
        // `Pending → Answered` transition, so a sweep can replay the real payload later.
        let is_plan_review = pony_tools::plan_mode::is_plan_review_intent(record.intent.as_ref());
        let expected_plan_rev = pony_tools::plan_mode::plan_review_revision(record.intent.as_ref());
        let (plan_review_decision, effective_answer) = if is_plan_review {
            let (decision, model_payload) =
                pony_tools::plan_mode::build_plan_review_model_payload(&answer);
            (
                Some((
                    decision,
                    if decision.is_approved() {
                        "approve"
                    } else {
                        "keep_planning"
                    },
                )),
                model_payload,
            )
        } else {
            (None, answer.clone())
        };
        let updated = store.transition_scoped_with_answer(
            session_id,
            request_id,
            expected_version,
            &record.nonce,
            AskLifecycleState::Pending,
            AskLifecycleState::Answered,
            &answer,
        )?;
        // Durable commit 已落盘：立即按当前 revision 结算 Plan 模式状态，防止后续 mirror sync
        // 失败或提前返回导致写门禁永久锁死（旧审阅自动 no-op，不越权解锁新周期）。
        if let Some((decision, _)) = plan_review_decision {
            pony_tools::plan_mode::resolve_review_if_current(
                session_id,
                decision,
                expected_plan_rev,
            );
        }
        let mut pre_transition = updated.clone();
        pre_transition.version = expected_version;
        let mirror = match self
            .ask_dispatcher
            .pending_request(request_id)
            .filter(|pending| pending.session_id.as_deref() == Some(session_id))
        {
            Some(pending) => pending,
            None => self
                .ask_dispatcher
                .hydrate_persisted_ask(&pre_transition, PendingControlRequestState::Pending),
        };
        let authorization = ControlRequestAuthorization::for_request(&mirror, Some(answer));
        let consumed = match ask_control::answer_ask(&self.ask_dispatcher, request_id, &authorization)
        {
            Ok(consumed) => consumed,
            Err(error) => {
                // Durable-first compensation (T8): the record is already `Answered` on disk, so a
                // failing dispatcher CAS must not be reported as "nothing happened". Make the
                // mirror state truthful and surface the divergence instead of a bogus success.
                self.ask_dispatcher
                    .hydrate_persisted_ask(&updated, PendingControlRequestState::Consumed);
                eprintln!(
                    "[pony-agent] ask answer: durable commit succeeded but dispatcher mirror sync \
                     failed for `{request_id}`: {error}"
                );
                return Err(format!(
                    "ask_mirror_sync_failed: answer was persisted ({:?}) but the runtime mirror \
                     rejected the CAS: {error}",
                    updated.state
                ));
            }
        };
        let plan_review_decision = plan_review_decision.map(|(_, label)| label);
        let resume_tool = AskResumeTool::from_intent(record.intent.as_ref());
        let landing = self.land_answered_ask(
            &updated.session_id,
            &updated.request_id,
            updated.run_id.as_deref(),
            &updated.turn_id,
            &updated.call_id,
            expected_version,
            &effective_answer,
            resume_tool,
        );
        // A bound answer is landed by the client's `graph_resume_ask`; only a queued answer is
        // landed here. Anything else stays unlanded so the sweep retries it.
        if landing == AskLanding::Queue {
            self.mark_answer_landed(&updated);
        }
        let mut value = serde_json::to_value(&consumed)
            .map_err(|error| format!("failed to serialize answer result: {error}"))?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "state".to_string(),
                json!(consumed.request.state),
            );
            object.insert("lifecycleState".to_string(), json!("answered"));
            object.insert("answeredAtMs".to_string(), json!(updated.answered_at_ms));
            object.insert("sessionId".to_string(), json!(updated.session_id));
            object.insert("landed".to_string(), json!(landing.as_str()));
            if let Some(decision) = plan_review_decision {
                object.insert("planReviewDecision".to_string(), json!(decision));
                object.insert("planMode".to_string(), plan_mode_value(session_id));
            }
        }
        Ok(value)
    }

    /// Layer 2：判断指定会话（及可选 run）当前是否仍有活跃执行中的 turn。
    ///
    /// 同时检查 `execution_control` 活跃轮次表与 `graph_runs` 中目标 run / 同会话 run 的
    /// `phase == Running || active_turn_id.is_some()`，任一为真即视为活跃态（避免并发撞 turn）。
    pub fn is_session_turn_active(&self, session_id: &str, run_id: Option<&str>) -> bool {
        let scoped = session_id.trim();
        if !scoped.is_empty()
            && !self
                .execution_control
                .active_turn_ids_for_session(scoped)
                .is_empty()
        {
            return true;
        }
        let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        if let Some(rid) = run_id.map(str::trim).filter(|r| !r.is_empty()) {
            if let Some(run) = graph_runs.load_run(rid) {
                if run.phase == crate::agent::graph::GraphRunPhase::Running
                    || run.active_turn_id.is_some()
                {
                    return true;
                }
            }
        }
        if scoped.is_empty() {
            return false;
        }
        graph_runs.list_runs().iter().any(|run| {
            run.session_id.as_deref() == Some(scoped)
                && (run.phase == crate::agent::graph::GraphRunPhase::Running
                    || run.active_turn_id.is_some())
        })
    }

    /// Returns `true` when `request_id` is currently bound to a `Suspended` graph run via
    /// `ask_wait` (HardWait mode). Timed asks that timed out and returned `{ pending: true }`
    /// do NOT hold a `Suspended` `ask_wait` binding, so TUI Layer 3 uses this to guarantee a
    /// HardWait ask is never degraded into a background badge by a late stream event.
    pub fn is_ask_hard_waiting(
        &self,
        session_id: &str,
        request_id: &str,
        run_id: Option<&str>,
    ) -> bool {
        let scoped = session_id.trim();
        let req_id = request_id.trim();
        if scoped.is_empty() || req_id.is_empty() {
            return false;
        }
        let graph_runs = self
            .graph_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(target_run_id) = run_id.map(str::trim).filter(|id| !id.is_empty()) {
            return self
                .graph_runner
                .list_ask_waits(&graph_runs, target_run_id)
                .iter()
                .any(|wait| wait.request_id == req_id);
        }
        graph_runs.list_runs().iter().any(|run| {
            run.session_id.as_deref() == Some(scoped)
                && self
                    .graph_runner
                    .list_ask_waits(&graph_runs, &run.id)
                    .iter()
                    .any(|wait| wait.request_id == req_id)
        })
    }

    /// Approve an Approval control request by stable `request_id` with a compare-and-swap `expected_version`.
    pub fn approve_control_request(
        &self,
        request_id: &str,
        expected_version: u64,
    ) -> Result<Value, String> {
        let pending = self
            .ask_dispatcher
            .pending_request(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        require_current_version(&pending, expected_version)?;
        let authorization = ControlRequestAuthorization::for_request(&pending, None);
        let consumed = self
            .ask_dispatcher
            .approve_control_request(request_id, &authorization)?;
        serde_json::to_value(&consumed)
            .map_err(|error| format!("failed to serialize approve result: {error}"))
    }

    /// P2-A：按会话作用域校验归属与类型后再批准审批请求（阻断跨会话越权审批）。
    pub fn approve_control_request_in_session(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
    ) -> Result<Value, String> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err("approval_scope_required: session_id cannot be empty".to_string());
        }
        let pending = self
            .ask_dispatcher
            .pending_request(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        if pending.request_kind != super::PendingControlRequestKind::Approval {
            return Err(format!(
                "approval_kind_mismatch: control request `{request_id}` is not an approval"
            ));
        }
        if pending.session_id.as_deref() != Some(sid) {
            return Err(format!(
                "approval_session_mismatch: control request `{request_id}` does not belong to session `{sid}`"
            ));
        }
        require_current_version(&pending, expected_version)?;
        let authorization = ControlRequestAuthorization::for_request(&pending, None);
        let consumed = self
            .ask_dispatcher
            .approve_control_request(request_id, &authorization)?;
        serde_json::to_value(&consumed)
            .map_err(|error| format!("failed to serialize approve result: {error}"))
    }

    /// P2-A：按会话作用域校验归属与类型后再拒绝/取消审批请求（阻断跨会话越权取消）。
    pub fn cancel_approval_request_in_session(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
    ) -> Result<Value, String> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err("approval_scope_required: session_id cannot be empty".to_string());
        }
        let pending = self
            .ask_dispatcher
            .pending_request(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        if pending.request_kind != super::PendingControlRequestKind::Approval {
            return Err(format!(
                "approval_kind_mismatch: control request `{request_id}` is not an approval"
            ));
        }
        if pending.session_id.as_deref() != Some(sid) {
            return Err(format!(
                "approval_session_mismatch: control request `{request_id}` does not belong to session `{sid}`"
            ));
        }
        require_current_version(&pending, expected_version)?;
        let authorization = ControlRequestAuthorization::for_request(&pending, None);
        let cancelled = self
            .ask_dispatcher
            .cancel_control_request(request_id, &authorization)?;
        serde_json::to_value(&cancelled)
            .map_err(|error| format!("failed to serialize cancel result: {error}"))
    }

    /// Legacy unscoped entry: **always fails closed** (`ask_scope_required`).
    pub fn cancel_ask(&self, request_id: &str, _expected_version: u64) -> Result<Value, String> {
        self.unscoped_ask_error("cancelling", request_id)
    }

    /// Cancel (explicit ignore) an Ask inside an explicit session scope.
    ///
    /// Same four-tuple CAS as [`Self::answer_ask_in_session`]; the durable record moves to
    /// `Cancelled` (never `Superseded`/`Orphaned`).
    pub fn cancel_ask_in_session(
        &self,
        session_id: &str,
        request_id: &str,
        expected_version: u64,
    ) -> Result<Value, String> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return Err(format!(
                "ask_scope_required: cancelling `{request_id}` requires a non-empty session scope"
            ));
        }
        let store = self.ask_store.as_ref().ok_or_else(|| {
            "ask_scope_required: host has no durable Ask store; refusing memory-only cancel"
                .to_string()
        })?;
        let record = store
            .load_ask(session_id, request_id)?
            .filter(|record| record.session_id == session_id)
            .ok_or_else(|| {
                format!("ask_not_found: no persisted Ask `{request_id}` in session `{session_id}`")
            })?;
        let is_plan_review = pony_tools::plan_mode::is_plan_review_intent(record.intent.as_ref());
        let expected_plan_rev = pony_tools::plan_mode::plan_review_revision(record.intent.as_ref());
        let updated = store.transition_scoped(
            session_id,
            request_id,
            expected_version,
            &record.nonce,
            AskLifecycleState::Pending,
            AskLifecycleState::Cancelled,
        )?;
        // 仅在仍处于当前 Plan 周期时维持未批准态；已退出 Plan 模式时严格 no-op，绝不重激活。
        if is_plan_review {
            pony_tools::plan_mode::resolve_review_if_current(
                session_id,
                pony_tools::plan_mode::PlanReviewDecision::KeepPlanning,
                expected_plan_rev,
            );
        }
        let mut pre_transition = updated.clone();
        pre_transition.version = expected_version;
        let mirror = match self
            .ask_dispatcher
            .pending_request(request_id)
            .filter(|pending| pending.session_id.as_deref() == Some(session_id))
        {
            Some(pending) => pending,
            None => self
                .ask_dispatcher
                .hydrate_persisted_ask(&pre_transition, PendingControlRequestState::Pending),
        };
        let authorization = ControlRequestAuthorization::for_request(&mirror, None);
        let consumed = match ask_control::cancel_ask(&self.ask_dispatcher, request_id, &authorization)
        {
            Ok(consumed) => consumed,
            Err(error) => {
                self.ask_dispatcher
                    .hydrate_persisted_ask(&updated, PendingControlRequestState::Cancelled);
                eprintln!(
                    "[pony-agent] ask cancel: durable commit succeeded but dispatcher mirror sync \
                     failed for `{request_id}`: {error}"
                );
                return Err(format!(
                    "ask_mirror_sync_failed: cancel was persisted ({:?}) but the runtime mirror \
                     rejected the CAS: {error}",
                    updated.state
                ));
            }
        };
        let mut value = serde_json::to_value(&consumed)
            .map_err(|error| format!("failed to serialize cancel result: {error}"))?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "state".to_string(),
                json!(consumed.request.state),
            );
            object.insert("lifecycleState".to_string(), json!("cancelled"));
            object.insert("sessionId".to_string(), json!(updated.session_id));
            if is_plan_review {
                object.insert("planReviewDecision".to_string(), json!("dismissed"));
                object.insert("planMode".to_string(), plan_mode_value(session_id));
            }
        }
        Ok(value)
    }

    /// Record the landing in the durable ledger (contract §5). Failure is contained: the record
    /// stays `Answered` with `landed_at_ms = NULL`, so the next sweep rebuilds the landing.
    fn mark_answer_landed(&self, record: &PersistedAsk) {
        let Some(store) = self.ask_store.as_ref() else {
            return;
        };
        if let Err(error) = store.mark_landed(
            &record.session_id,
            &record.request_id,
            self.ask_dispatcher.clock().now_ms(),
        ) {
            eprintln!(
                "[pony-agent] answer landing ledger write failed for `{}`: {error}",
                record.request_id
            );
        }
    }

    /// Answer landing (ADR 0074 §5): with a graph ask-wait binding the client's
    /// `graph_resume_ask` resumes the run; **without** one the answer is queued as a one-shot
    /// session injection that the next turn consumes via `take_pending_ask_injection`, so an
    /// answer is never silently dropped.
    #[expect(clippy::too_many_arguments, reason = "保持既有内部调用签名以维持跨模块契约")]
    fn land_answered_ask(
        &self,
        session_id: &str,
        request_id: &str,
        run_id: Option<&str>,
        turn_id: &str,
        call_id: &str,
        answered_version: u64,
        answer: &Value,
        resume_tool: AskResumeTool,
    ) -> AskLanding {
        let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        // The durable record's `run_id` may be the turn's run context, not the run that owns the
        // ask-wait binding — scan the live bindings instead of trusting one id.
        let bound = self
            .find_ask_wait_binding(&graph_runs, request_id)
            .is_some();
        if bound {
            // The bound run is resumed by the host (`graph_resume_ask`), which records the
            // landing then. Do **not** mark it landed here (T15: unlanded until resume).
            return AskLanding::Resume;
        }
        let injection = build_session_injection(
            session_id,
            request_id,
            run_id,
            turn_id,
            call_id,
            answered_version,
            answer,
            resume_tool,
        );
        graph_runs.queue_ask_injection_for_session(session_id, injection);
        eprintln!(
            "[pony-agent] ask answer landed: source=session session={session_id} request={request_id} call={call_id}"
        );
        AskLanding::Queue
    }

    /// Sweep the durable landing ledger (contract §5): `Answered` records whose injection was
    /// never queued (crash between disk CAS and landing, or a mirror-sync failure) are rebuilt
    /// from disk and marked landed. Pending records are never touched.
    pub fn sweep_unlanded_answer_landings(&self, session_id: &str) -> usize {
        let Some(store) = self.ask_store.as_ref() else {
            return 0;
        };
        let payloads = match store.load_unlanded_answered_payloads(session_id) {
            Ok(payloads) => payloads,
            Err(error) => {
                eprintln!(
                    "[pony-agent] answer landing sweep read failed for `{session_id}`: {error}"
                );
                return 0;
            }
        };
        let mut rebuilt = 0;
        for (record, answer) in payloads {
            if answer.is_null() {
                // Never invent a payload: a record without a durable answer (legacy/partial write)
                // stays unlanded and is reported instead of being rebuilt with a null answer.
                eprintln!(
                    "[pony-agent] answer landing sweep skipped request={} reason=missing_durable_answer",
                    record.request_id
                );
                continue;
            }
            let is_plan_review =
                pony_tools::plan_mode::is_plan_review_intent(record.intent.as_ref());
            let effective_answer = if is_plan_review {
                let (decision, model_payload) =
                    pony_tools::plan_mode::build_plan_review_model_payload(&answer);
                let expected_rev =
                    pony_tools::plan_mode::plan_review_revision(record.intent.as_ref());
                pony_tools::plan_mode::resolve_review_if_current(
                    &record.session_id,
                    decision,
                    expected_rev,
                );
                model_payload
            } else {
                answer
            };
            let landing = {
                let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
                    e.into_inner()
                });
                let binding = self.find_ask_wait_binding(&graph_runs, &record.request_id);
                if let (_, Some((run_id, expected_version))) = (record.run_id.as_deref(), binding) {
                    match self.graph_runner.resume_ask_wait(
                        &mut graph_runs,
                        &run_id,
                        &record.request_id,
                        expected_version,
                        effective_answer.clone(),
                    ) {
                        Ok(_) => AskLanding::Resume,
                        Err(error) => {
                            // Bound resume failed (run gone / stale binding): degrade to the
                            // session queue so the answer still reaches the next turn.
                            eprintln!(
                                "[pony-agent] answer landing sweep: bound resume failed for \
                                 `{}` ({error}); degrading to session queue",
                                record.request_id
                            );
                            let injection = build_session_injection(
                                &record.session_id,
                                &record.request_id,
                                record.run_id.as_deref(),
                                &record.turn_id,
                                &record.call_id,
                                record.version,
                                &effective_answer,
                                AskResumeTool::from_intent(record.intent.as_ref()),
                            );
                            graph_runs.queue_ask_injection_for_session(
                                &record.session_id,
                                injection,
                            );
                            AskLanding::Queue
                        }
                    }
                } else {
                    let injection = build_session_injection(
                        &record.session_id,
                        &record.request_id,
                        record.run_id.as_deref(),
                        &record.turn_id,
                        &record.call_id,
                        record.version,
                        &effective_answer,
                        AskResumeTool::from_intent(record.intent.as_ref()),
                    );
                    graph_runs
                        .queue_ask_injection_for_session(&record.session_id, injection);
                    AskLanding::Queue
                }
            };
            if let Err(error) = store.mark_landed(
                &record.session_id,
                &record.request_id,
                self.ask_dispatcher.clock().now_ms(),
            ) {
                eprintln!(
                    "[pony-agent] answer landing sweep could not mark `{}` landed: {error}",
                    record.request_id
                );
            }
            eprintln!(
                "[pony-agent] answer landing sweep rebuilt request={} landed={}",
                record.request_id,
                landing.as_str()
            );
            rebuilt += 1;
        }
        rebuilt
    }

    /// Stable fail-closed error for an unscoped legacy mutation.
    ///
    /// Contract §4: a session scope is mandatory. To keep the rejection diagnosable the durable
    /// store is consulted **read-only**: a record owned by some session yields
    /// `ask_state_conflict` (plus the `ask_scope_required` hint), no record at all yields
    /// `ask_not_found`. No mutation and no mirror consumption ever happens on this path.
    fn unscoped_ask_error(&self, action: &str, request_id: &str) -> Result<Value, String> {
        let scope_hint = format!(
            "ask_scope_required: {action} `{request_id}` requires a session scope (use the \
             *_in_session entry point)"
        );
        match self.ask_store.as_ref() {
            None => Err(scope_hint),
            Some(store) => match store.find_ask(request_id) {
                Ok(Some(record)) => Err(format!(
                    "ask_state_conflict: Ask `{request_id}` belongs to session `{}` and cannot be \
                     {action} outside that scope; {scope_hint}",
                    record.session_id
                )),
                Ok(None) => Err(format!(
                    "ask_not_found: no persisted Ask `{request_id}`; {scope_hint}"
                )),
                Err(error) => Err(format!("{scope_hint}; durable lookup failed: {error}")),
            },
        }
    }

    /// Retired as a product verdict — this is now **GC only** (ADR 0074 §5).
    ///
    /// Time alone never reclaims a pending Ask: only archived/deleted sessions produce `Orphaned`
    /// records. `now_ms` defaults to the dispatcher clock and is passed to the GC pass as
    /// bookkeeping only. `expired` is now always 0: wall-clock TTL is retired for **both** Ask and
    /// Approval (this wave) — nothing is transitioned to `Expired` by time.
    pub fn expire_asks(&self, now_ms: Option<u64>) -> Value {
        let now = now_ms.unwrap_or_else(|| self.ask_dispatcher.clock().now_ms());
        let archived = self.archived_session_ids();
        let orphaned = self.gc_orphan_asks(&archived, now);
        let expired = ask_control::expire_asks(&self.ask_dispatcher, now);
        // Retention GC for **terminal** records only (never Pending — a pending Ask is session
        // state, not a timer resource).
        let reclaimed = match self.ask_store.as_ref() {
            Some(store) => {
                let before_ms = now.saturating_sub(ASK_TERMINAL_RETENTION_MS);
                match store.gc_terminal_records(before_ms) {
                    Ok(count) => count,
                    Err(error) => {
                        tracing::error!(target: "pony_core", error = %error, "[pony-agent] ask terminal GC failed");
                        0
                    }
                }
            }
            None => 0,
        };
        json!({
            "expired": expired,
            "orphaned": orphaned,
            "reclaimed": reclaimed,
            "nowMs": now
        })
    }

    /// Record that a user message entered a session: every still-pending Ask of that session is
    /// superseded. Called from the host turn entry points (plain + graph, streaming + non-streaming)
    /// before the turn runs, so the message that makes an older question moot retires it.
    pub(crate) fn note_user_message_entry(&self, input: &crate::agent::runtime::TurnInput) {
        if input.message.trim().is_empty() {
            return;
        }
        // 只有「人」的消息才让旧提问过期（ADR 0074 §3：对话顺序而非墙钟是陈旧信号）。
        // 宿主注入的续轮文案（goal 续轮 / Ask 恢复 / 审批恢复）不是人类新输入：它们同样经过
        // turn 入口，若被当成新消息，正在等待作答的 Ask 会在下一轮开始前被 supersede ——
        // 面板随后显示「该提问已失效」并进入自锁循环（用户永远抢不到可作答的那个提问）。
        if crate::agent::session::is_host_continuation_prompt(&input.message)
            || input
                .display_message
                .as_deref()
                .is_some_and(crate::agent::session::is_host_continuation_prompt)
        {
            return;
        }
        let session_id = input
            .session_id
            .clone()
            .unwrap_or_else(|| crate::agent::session::DEFAULT_SESSION_ID.to_string());
        self.supersede_pending_asks_for_session(&session_id);
    }

    /// A new user message entered the session: every still-pending Ask of that session becomes
    /// `Superseded` (ADR 0074 §3). Conversation order, not the wall clock, is the staleness signal.
    pub fn supersede_pending_asks_for_session(&self, session_id: &str) -> usize {
        let at_ms = self.ask_dispatcher.clock().now_ms();
        let mut superseded = 0;
        let durable_written = match self.ask_store.as_ref() {
            Some(store) => match store.supersede_pending_on_user_message(session_id, at_ms) {
                Ok(moved) => {
                    superseded = moved;
                    true
                }
                Err(error) => {
                    // Disk is the single truth (contract §7): a failed durable write must not
                    // advance the in-memory mirror to a terminal state (that divergence would
                    // close the panel while the record is still answerable).
                    eprintln!(
                        "[pony-agent] supersede_pending_asks_for_session `{session_id}` failed; \
                         mirror left untouched: {error}"
                    );
                    false
                }
            },
            None => true,
        };
        if durable_written {
            self.ask_dispatcher
                .close_pending_asks_of_session(session_id);
        }
        superseded
    }

    /// Find the live ask-wait binding for a request across all graph runs (the binding's run id
    /// may differ from the durable record's `run_id`).
    fn find_ask_wait_binding(
        &self,
        graph_runs: &crate::agent::graph::GraphRunStore,
        request_id: &str,
    ) -> Option<(String, u64)> {
        for run in graph_runs.list_runs() {
            if let Some(wait) = self
                .graph_runner
                .list_ask_waits(graph_runs, &run.id)
                .into_iter()
                .find(|wait| wait.request_id == request_id)
            {
                return Some((wait.run_id, wait.expected_version));
            }
        }
        None
    }

    /// GC pass for archived/deleted sessions: their pending Asks become `Orphaned` (never
    /// `Expired`). Returns how many records were reclaimed.
    pub(crate) fn gc_orphan_asks(&self, session_ids: &[String], now_ms: u64) -> usize {
        if session_ids.is_empty() {
            return 0;
        }
        let mut orphaned = 0;
        let durable_written = match self.ask_store.as_ref() {
            Some(store) => match store.gc_orphans(session_ids, now_ms) {
                Ok(moved) => {
                    orphaned = moved;
                    true
                }
                Err(error) => {
                    // Disk is the single truth (contract §7): a failed GC must not close the
                    // in-memory mirror (that would hide a still-answerable record).
                    eprintln!(
                        "[pony-agent] gc_orphan_asks failed; mirror left untouched: {error}"
                    );
                    false
                }
            },
            None => true,
        };
        if durable_written {
            for session_id in session_ids {
                self.ask_dispatcher
                    .close_pending_asks_of_session(session_id);
            }
        }
        orphaned
    }

    /// Ids of sessions currently archived (the only source of `Orphaned`).
    fn archived_session_ids(&self) -> Vec<String> {
        self.sessions_rwlock
            .read()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .list_sessions()
            .into_iter()
            .filter(|overview| overview.archived)
            .map(|overview| overview.conversation_id)
            .collect()
    }

    // ── Plan 模式宿主控制面（ADR 2026-11-27-plan-mode-dsh-alignment-and-task-count）─────
    //
    // Plan 是**会话级协作模式**，不是步骤清单：这里只有 读取 / 进入 / 退出 / 审核 四个动作。
    // 旧的 plan_create / plan_replace / plan_merge / plan_complete_step /
    // plan_execution_approve / plan_list / plan_get 一并下线（步骤进度归 TodoWrite）。

    /// 读取会话的 Plan 模式状态（`active` / `pending` / 方案正文 / 是否已批准 / `revision`）。
    pub fn plan_mode_get(&self, session_id: &str) -> Value {
        plan_mode_value(session_id)
    }

    /// 进入 / 退出 Plan 模式（`ModeToggle::Enter` 走下一轮 pre-step 生效；
    /// `ModeToggle::Exit` 立即生效，对应宿主 `/plan off`）。
    pub fn plan_mode_set(
        &self,
        session_id: &str,
        toggle: pony_tools::plan_mode::ModeToggle,
    ) -> Result<Value, String> {
        let session = require_session(session_id, "plan_mode_set")?;
        if toggle.is_enter() {
            pony_tools::plan_mode::request_toggle(&session, toggle);
        } else {
            pony_tools::plan_mode::set_active(&session, toggle);
            // 手动 `/plan off` 退出时，同步作废本会话下未决的 `plan_review` 审批请求，
            // 防止旧审批卡片残留或后续误点触发过期裁决。
            if let Some(store) = self.ask_store.as_ref() {
                if let Ok(pending_asks) = store.load_pending(&session) {
                    for ask in pending_asks {
                        if pony_tools::plan_mode::is_plan_review_intent(ask.intent.as_ref()) {
                            let _ = store.transition_scoped(
                                &session,
                                &ask.request_id,
                                ask.version,
                                &ask.nonce,
                                AskLifecycleState::Pending,
                                AskLifecycleState::Superseded,
                            );
                            if let Some(mirror) = self.ask_dispatcher.pending_request(&ask.request_id) {
                                let auth = ControlRequestAuthorization::for_request(&mirror, None);
                                let _ = ask_control::cancel_ask(
                                    &self.ask_dispatcher,
                                    &ask.request_id,
                                    &auth,
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(plan_mode_value(&session))
    }

    /// 把用户上一轮表达的切换意图落地（宿主在每次 pre-step 前调用；幂等）。
    pub fn plan_mode_commit(&self, session_id: &str) -> Value {
        let session = session_id.trim();
        if session.is_empty() {
            return plan_mode_value(session);
        }
        pony_tools::plan_mode::commit_pending(session);
        plan_mode_value(session)
    }

    /// 用户在方案审核卡片上的决定：`Approve` 退出模式并解锁写/执行；
    /// `KeepPlanning` 保持激活、方案标记为未批准。
    pub fn plan_mode_review(
        &self,
        session_id: &str,
        decision: pony_tools::plan_mode::PlanReviewDecision,
    ) -> Result<Value, String> {
        let session = require_session(session_id, "plan_mode_review")?;
        let state = pony_tools::plan_mode::plan_mode_state(&session);
        if state.plan.is_none() {
            return Err(
                "plan_review_no_plan: no plan has been submitted for this session yet".to_string(),
            );
        }
        pony_tools::plan_mode::resolve_review(&session, decision);
        Ok(plan_mode_value(&session))
    }

    // ── Autonomy / Collaboration Mode surface ─────────────────────────────────────────────

    /// 读取会话的自治模式状态（`interactive` / `autonomous` + `revision`）。
    pub fn autonomy_mode_get(&self, session_id: &str) -> Value {
        let state = pony_tools::autonomy_mode::autonomy_mode_state(session_id);
        serde_json::json!({
            "sessionId": session_id.trim(),
            "mode": state.mode.as_str(),
            "autonomous": state.is_autonomous(),
            "revision": state.revision,
        })
    }

    /// 设置会话自治模式；切入 `Autonomous` 时自动结算本会话所有未决 `Pending` Ask，
    /// 避免会话卡死在 `Suspended` 态。
    pub fn autonomy_mode_set(
        &self,
        session_id: &str,
        mode: pony_protocol::AutonomyMode,
    ) -> Result<Value, String> {
        let session = require_session(session_id, "autonomy_mode_set")?;
        let state = pony_tools::autonomy_mode::set_mode(&session, mode);
        let settled_asks = if mode.is_autonomous() {
            self.settle_pending_asks_for_auto_mode(&session)
        } else {
            Vec::new()
        };
        Ok(serde_json::json!({
            "sessionId": session,
            "mode": state.mode.as_str(),
            "autonomous": state.is_autonomous(),
            "revision": state.revision,
            "settledAsks": settled_asks,
        }))
    }

    /// 读取会话统一三态协作模式（`standard` 审批 / `auto` 自动 / `plan` 规划）。
    pub fn collaboration_mode_get(&self, session_id: &str) -> Value {
        let trimmed = session_id.trim();
        let plan_state = pony_tools::plan_mode::plan_mode_state(trimmed);
        let autonomy_state = pony_tools::autonomy_mode::autonomy_mode_state(trimmed);
        let mode = if plan_state.effective_active() {
            pony_protocol::CollaborationMode::Plan
        } else if autonomy_state.is_autonomous() {
            pony_protocol::CollaborationMode::Auto
        } else {
            pony_protocol::CollaborationMode::Standard
        };
        serde_json::json!({
            "sessionId": trimmed,
            "mode": mode.as_str(),
            "labelZh": mode.label_zh(),
            "toolAuthorizationMode": mode.tool_authorization_mode(),
            "autonomous": autonomy_state.is_autonomous(),
            "planActive": plan_state.effective_active(),
            "revision": plan_state.revision.saturating_add(autonomy_state.revision),
        })
    }

    /// 切换会话统一三态协作模式：
    /// - `Plan`（规划）：关闭 `Autonomous` + 立即激活 `PlanMode`；
    /// - `Standard`（审批）：关闭 `Autonomous` + 退出 `PlanMode`；
    /// - `Auto`（自动）：退出 `PlanMode` + 开启 `Autonomous` + 自动结算未决 `Pending` Ask。
    pub fn collaboration_mode_set(
        &self,
        session_id: &str,
        mode: pony_protocol::CollaborationMode,
    ) -> Result<Value, String> {
        let session = require_session(session_id, "collaboration_mode_set")?;
        let (settled_asks, settled_approvals) = match mode {
            pony_protocol::CollaborationMode::Plan => {
                pony_tools::autonomy_mode::set_mode(&session, pony_protocol::AutonomyMode::Interactive);
                pony_tools::plan_mode::set_active(&session, pony_tools::plan_mode::ModeToggle::Enter);
                (Vec::new(), Vec::new())
            }
            pony_protocol::CollaborationMode::Standard => {
                pony_tools::autonomy_mode::set_mode(&session, pony_protocol::AutonomyMode::Interactive);
                if pony_tools::plan_mode::plan_mode_state(&session).effective_active() {
                    let _ = self.plan_mode_set(&session, pony_tools::plan_mode::ModeToggle::Exit);
                }
                (Vec::new(), Vec::new())
            }
            pony_protocol::CollaborationMode::Auto => {
                if pony_tools::plan_mode::plan_mode_state(&session).effective_active() {
                    let _ = self.plan_mode_set(&session, pony_tools::plan_mode::ModeToggle::Exit);
                }
                pony_tools::autonomy_mode::set_mode(&session, pony_protocol::AutonomyMode::Autonomous);
                let settled_asks = self.settle_pending_asks_for_auto_mode(&session);
                let settled_approvals = self.settle_pending_approvals_for_auto_mode(&session);
                (settled_asks, settled_approvals)
            }
        };
        let mut projection = self.collaboration_mode_get(&session);
        if let Some(obj) = projection.as_object_mut() {
            obj.insert("settledAsks".to_string(), Value::Array(settled_asks));
            obj.insert("settledApprovals".to_string(), Value::Array(settled_approvals));
        }
        Ok(projection)
    }

    /// 切换至 `Auto` 模式时结算本会话 pending `Approval` 控制请求（契约 C3）。
    ///
    /// 判据与 [`Self::list_pending_approvals`] 同源：会话匹配 + `approval_is_listable`
    /// （`request_kind == Approval` 且仍在 `Pending`），`now_ms` 取 dispatcher 注入时钟。
    /// 逐条经 [`Self::approve_control_request_in_session`] 走既有会话作用域 CAS（kind 闸门与
    /// 版本校验不绕过）；单条失败只跳过该条，不中断整次切换。**不写入**任何
    /// `authorize_path` / 会话级授权（INV-1：Auto 已是 FullAccess + Autonomous）。
    fn settle_pending_approvals_for_auto_mode(&self, session_id: &str) -> Vec<Value> {
        let scope = session_id.trim();
        if scope.is_empty() {
            return Vec::new();
        }
        let now_ms = self.ask_dispatcher.clock().now_ms();
        let candidates: Vec<_> = self
            .ask_dispatcher
            .pending_requests()
            .into_iter()
            .filter(|request| {
                request.session_id.as_deref() == Some(scope)
                    && super::approval_is_listable(request, now_ms)
            })
            .collect();
        let mut settled = Vec::new();
        for request in candidates {
            let outcome = self.approve_control_request_in_session(
                scope,
                &request.request_id,
                request.version,
            );
            match outcome {
                Ok(_) => settled.push(json!({
                    "requestId": request.request_id,
                    "runId": request.run_id,
                    "callId": request.call_id,
                    "version": request.version,
                })),
                Err(error) => {
                    eprintln!(
                        "[pony-agent] auto_mode_settle_approval: skipping `{}` for `{scope}`: {error}",
                        request.request_id
                    );
                }
            }
        }
        settled
    }

    /// 切换至 `Auto` 模式时，自动以合成回答消费本会话下所有未决 `Pending` Ask（跳过已作废项），
    /// 返回已结算记录摘要（含 `requestId` / `runId`）供宿主决定是否触发图恢复。
    fn settle_pending_asks_for_auto_mode(&self, session_id: &str) -> Vec<Value> {
        let Some(store) = self.ask_store.as_ref() else {
            return Vec::new();
        };
        let Ok(pending_asks) = store.load_pending(session_id) else {
            return Vec::new();
        };
        let mut settled = Vec::new();
        for ask in pending_asks {
            let answer = Value::String(
                pony_tools::autonomy_mode::AUTO_MODE_SETTLE_ASK_ANSWER.to_string(),
            );
            let outcome =
                self.answer_ask_in_session(session_id, &ask.request_id, ask.version, answer);
            // `ask_mirror_sync_failed:` 表示持久化存储已原子提交 `Answered`，仅内存镜像未命中
            // （例如重启历史加载的未决 Ask），仍必须计入 settledAsks 以便宿主触发空闲续轮。
            let durable_committed = match &outcome {
                Ok(_) => true,
                Err(err) => err.starts_with("ask_mirror_sync_failed:"),
            };
            if durable_committed {
                settled.push(serde_json::json!({
                    "requestId": ask.request_id,
                    "runId": ask.run_id,
                    "callId": ask.call_id,
                }));
            }
        }
        settled
    }

    // ── graph Ask wait surface (design.md Decision 5) ─────────────────────────────────────

    /// Snapshot of every Ask wait currently bound to a graph run.
    pub fn graph_list_ask_waits(&self, run_id: &str) -> Value {
        let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        let waits = self.graph_runner.list_ask_waits(&graph_runs, run_id);
        serde_json::to_value(&waits).unwrap_or_else(|_| Value::Array(Vec::new()))
    }

    /// Bind an Ask `PendingControlRequest` to a run's `wait_user` suspension.
    pub fn graph_bind_ask_wait(
        &self,
        run_id: &str,
        binding: GraphAskWaitBinding,
    ) -> Result<Value, String> {
        let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        let run = self
            .graph_runner
            .bind_ask_wait(&mut graph_runs, run_id, binding)?;
        serde_json::to_value(&run)
            .map_err(|error| format!("failed to serialize bound graph run: {error}"))
    }

    /// Resolve a bound Ask wait and inject exactly one terminal tool result for the original
    /// call id, moving the run back to `Ready`. A stale version is rejected. The dispatcher's
    /// pending request must already have been CAS-consumed (through `answer_ask` / `cancel_ask`):
    /// resuming a request that is still `Pending` would let an arbitrary answer bypass the single
    /// consumption entry point (phase-4 P1-2).
    pub fn graph_resume_ask(
        &self,
        run_id: &str,
        request_id: &str,
        expected_version: u64,
        answer: Value,
    ) -> Result<Value, String> {
        let pending = self
            .ask_dispatcher
            .pending_request(request_id)
            .ok_or_else(|| format!("unknown control request `{request_id}`"))?;
        // Idempotent resume (contract §5): an already-landed answer is a successful no-op, never
        // an error — the client may call resume after the landing already happened.
        if let (Some(store), Some(session_id)) =
            (self.ask_store.as_ref(), pending.session_id.as_deref())
        {
            if matches!(store.is_landed(session_id, request_id), Ok(true)) {
                return Ok(json!({
                    "requestId": request_id,
                    "runId": run_id,
                    "resumed": false,
                    "landed": "already_landed",
                }));
            }
        }
        if pending.state != crate::agent::tool_runtime::PendingControlRequestState::Consumed {
            return Err(format!(
                "Ask `{request_id}` cannot resume: the pending control request has not been \
                 CAS-consumed (state {:?}); answer or cancel it first.",
                pending.state
            ));
        }
        let mut graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        // ADR 0074: an answered Ask with no graph wait binding does not resume a run — the answer
        // already landed through the session-scoped injection (`answer_ask`). Report the landing
        // instead of surfacing a host-internal failure to the client.
        let bound = self
            .graph_runner
            .list_ask_waits(&graph_runs, run_id)
            .iter()
            .any(|wait| wait.request_id == request_id);
        if !bound {
            let landed = pending
                .session_id
                .as_deref()
                .is_some_and(|session_id| {
                    graph_runs
                        .peek_ask_injection_for_session(session_id)
                        .is_some_and(|injection| injection.request_id == request_id)
                });
            if landed {
                return Ok(json!({
                    "requestId": request_id,
                    "runId": run_id,
                    "resumed": false,
                    "landed": "session_injection",
                }));
            }
        }
        let effective_answer = if pony_tools::plan_mode::is_plan_review_intent(pending.intent.as_ref())
        {
            let (decision, model_payload) =
                pony_tools::plan_mode::build_plan_review_model_payload(&answer);
            if let Some(session_id) = pending.session_id.as_deref() {
                let expected_rev =
                    pony_tools::plan_mode::plan_review_revision(pending.intent.as_ref());
                pony_tools::plan_mode::resolve_review_if_current(
                    session_id,
                    decision,
                    expected_rev,
                );
            }
            model_payload
        } else {
            answer
        };
        let outcome = self.graph_runner.resume_ask_wait(
            &mut graph_runs,
            run_id,
            request_id,
            expected_version,
            effective_answer,
        )?;
        drop(graph_runs);
        // The bound answer is landed only now: mark the durable ledger so the sweep stops
        // retrying and a second resume is idempotent.
        if let (Some(store), Some(session_id)) =
            (self.ask_store.as_ref(), pending.session_id.as_deref())
        {
            if let Err(error) = store.mark_landed(
                session_id,
                request_id,
                self.ask_dispatcher.clock().now_ms(),
            ) {
                eprintln!(
                    "[pony-agent] graph_resume_ask: landing ledger write failed for `{request_id}`: \
                     {error}"
                );
            }
        }
        let mut value = serde_json::to_value(&outcome)
            .map_err(|error| format!("failed to serialize ask resume outcome: {error}"))?;
        if let Some(object) = value.as_object_mut() {
            // `resumed` 是**唯一**的「要不要新起续轮」契约位，与另两条 `resumed: false` 分支
            // 对称：调用方读它，不读 `Ok(_)`。`landed` 只描述答案落点，取值保持不变（已有冻结
            // 验收测试按字面量断言 `resume` / `session_injection` / `already_landed`）。
            object.insert("resumed".to_string(), json!(true));
            object.insert("landed".to_string(), json!("resume"));
        }
        Ok(value)
    }
}

/// Fail-closed stale-version gate used by every Ask mutation. The pending request's version is
/// the CAS truth; a caller presenting any other version cannot be the version the binding was
/// created with.
pub(super) fn require_current_version(pending: &crate::agent::tool_runtime::PendingControlRequest, expected_version: u64) -> Result<(), String> {
    if pending.version != expected_version {
        return Err(format!(
            "Ask `{}` expected version {expected_version} but current version is {}; stale mutation rejected.",
            pending.request_id, pending.version
        ));
    }
    Ok(())
}

/// Plan 模式状态的宿主投影（camelCase，前端 `src/stores/plan.ts` 直接消费）。
///
/// 不含任何步骤清单：Plan 只有模式开关与方案正文（步骤归 TodoWrite）。
fn plan_mode_value(session_id: &str) -> Value {
    let session = session_id.trim();
    if session.is_empty() {
        return json!({
            "sessionId": "",
            "active": false,
            "plan": Value::Null,
            "planApproved": false,
            "revision": 0,
        });
    }
    let state = pony_tools::plan_mode::plan_mode_state(session);
    json!({
        "sessionId": session,
        "active": state.effective_active(),
        "committedActive": state.active,
        "pending": state.pending,
        "plan": state.plan,
        "planApproved": state.plan_approved,
        "revision": state.revision,
        "policy": pony_tools::plan_mode::PLAN_MODE_POLICY,
        "reviewOptions": [
            pony_tools::plan_mode::PLAN_REVIEW_APPROVE,
            pony_tools::plan_mode::PLAN_REVIEW_KEEP_PLANNING,
        ],
    })
}

/// Plan 模式变更必须有非空会话作用域（空会话会让状态落到空键上，无法回读）。
fn require_session(session_id: &str, action: &str) -> Result<String, String> {
    let session = session_id.trim();
    if session.is_empty() {
        return Err(format!(
            "plan_scope_required: `{action}` requires a non-empty session scope"
        ));
    }
    Ok(session.to_string())
}

/// Wire projection of a durable Ask record for the host panel.
///
/// Mirrors the frozen `PersistedAsk` camelCase shape and additionally carries `requestKind` (the
/// key every host adapter — TUI + desktop — already reads) plus the lifecycle fields, so a panel
/// rebuilt from disk renders exactly like one built from the in-memory mirror.
fn persisted_ask_projection(record: &PersistedAsk) -> Value {
    let kind = serde_json::to_value(&record.kind).unwrap_or_else(|_| json!("interaction"));
    let mut payload = json!({
        "requestId": record.request_id,
        "version": record.version,
        "sessionId": record.session_id,
        "runId": record.run_id,
        "turnId": record.turn_id,
        "callId": record.call_id,
        "requestKind": kind,
        "kind": kind,
        "prompt": record.prompt,
        "options": record.options,
        "state": record.state,
        "lifecycleState": record.state,
        "createdAtMs": record.created_at_ms,
        "answeredAtMs": record.answered_at_ms,
        "persisted": true,
    });
    if let Some(obj) = payload.as_object_mut() {
        if record.multi_select {
            obj.insert("multiSelect".to_string(), json!(true));
        }
        if let Some(intent) = &record.intent {
            obj.insert("intent".to_string(), intent.clone());
        }
    }
    payload
}

/// Terminal-record retention before `ask_expire` reclaims it (7 days). Pending records are never
/// reclaimed by time — only explicit answer/ignore/supersede/archive moves them.
const ASK_TERMINAL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

/// Where an answered Ask was landed (contract §5). `Resume` means the durable record stays
/// unlanded until the host's `graph_resume_ask` succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AskLanding {
    Resume,
    Queue,
}

impl AskLanding {
    fn as_str(self) -> &'static str {
        match self {
            AskLanding::Resume => "resume",
            AskLanding::Queue => "queue",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum AskResumeTool {
    AskUser,
    PlanControl,
}

impl AskResumeTool {
    fn from_intent(intent: Option<&Value>) -> Self {
        if pony_tools::plan_mode::is_plan_review_intent(intent) {
            Self::PlanControl
        } else {
            Self::AskUser
        }
    }

    /// 底层注册面 primitive 名（`ask_user` / `plan_control`）。常量真源在
    /// `pony_protocol::tool_contract::tool_ids`，本方法只负责「哪个 Ask 形态」的选型。
    fn primitive_name(self) -> &'static str {
        match self {
            Self::AskUser => pony_protocol::tool_contract::TOOL_ASK_USER,
            Self::PlanControl => pony_protocol::tool_contract::TOOL_PLAN_CONTROL,
        }
    }

    /// **模型可见（线缆）工具名**：`Ask` / `ExitPlanMode`。
    ///
    /// 复用 `pony_protocol::tool_contract::product_visible_tool_name` 作为单点真源，传入
    /// `primitive_name()`（primitive 名，**不是**产品名）：该函数内部先过
    /// `canonical_tool_name` 归一，因此 primitive 名与产品名都收敛到同一个模型可见名；未登记
    /// 的名字原样透传，外部/动态工具不会被误改名。
    ///
    /// 这里**绝不能**再返回描述符 id（`builtin:ask_user` 之类）：注入会被拼成一对原生
    /// assistant tool_call + tool result 直接上线缆，而 `openai_safe_tool_name` 只做 `.` →
    /// `__dot__` 的字符替换、不做语义映射，描述符 id 会被上游以 `INVALID_TOOL_CALL` 拒绝
    /// （事故与决策见 ADR `2026-12-15-ask-resume-injection-toolname-and-false-resume`）。
    fn model_visible_name(self) -> String {
        pony_protocol::tool_contract::product_visible_tool_name(self.primitive_name())
    }
}

/// Build the one-shot session injection for an answered Ask (the answer payload is the durable
/// user answer, never a placeholder).
#[expect(
    clippy::too_many_arguments,
    reason = "Internal helper assembling GraphAskResumeInjection from durable ask record fields"
)]
fn build_session_injection(
    session_id: &str,
    request_id: &str,
    run_id: Option<&str>,
    turn_id: &str,
    call_id: &str,
    answered_version: u64,
    answer: &Value,
    resume_tool: AskResumeTool,
) -> GraphAskResumeInjection {
    let _ = session_id;
    // 线缆工具名必须是模型可见名（`Ask` / `ExitPlanMode`），不能是描述符 id：这对合成消息
    // 会原样作为 `function.name` 发出（见 `model_visible_name` 的注释与 2026-12-15 ADR）。
    let tool_name = resume_tool.model_visible_name();
    GraphAskResumeInjection {
        request_id: request_id.to_string(),
        run_id: run_id.unwrap_or_default().to_string(),
        turn_id: turn_id.to_string(),
        call_id: call_id.to_string(),
        tool_name: tool_name.clone(),
        assistant_transcript: Value::Null,
        terminal_result: json!({
            "toolCallId": call_id,
            "toolName": tool_name,
            "status": "ok",
            "output": {
                "ok": true,
                "requestId": request_id,
                "version": answered_version,
                "kind": "waiting_user",
                "answer": answer,
            },
        }),
    }
}
