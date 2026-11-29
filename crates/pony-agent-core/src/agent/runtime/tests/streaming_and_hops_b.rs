use super::super::*;
use super::*;

#[test]
fn start_turn_stream_sync_fallback_for_initial_decision_does_not_emit_fake_ttft() {
    let server = MockHttpServer::start(vec![
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "最终答案。",
                        "reasoning_content": "先想一下。"
                    }
                }
            ]
        })),
        json_response(json!({
            "choices": [
                {
                    "message": {
                        "role": "assistant",
                        "content": "最终答案。",
                        "reasoning_content": "先想一下。"
                    }
                }
            ]
        })),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-sync-fallback-no-fake-ttft".to_string(),
        TurnInput {
            message: "请直接回答。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-sync-fallback-no-fake-ttft".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    let events = sink.events.borrow();
    let first_delta = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:delta").then_some(payload.clone()))
        .expect("first delta event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");

    assert_eq!(first_delta.first_token_latency_ms, None);
    assert_eq!(completed.first_token_latency_ms, None);
    let streamed_decision_request: Value =
        serde_json::from_str(&requests[0]).expect("decision request should be json");
    let fallback_decision_request: Value =
        serde_json::from_str(&requests[1]).expect("fallback decision request should be json");
    assert_eq!(
        streamed_decision_request
            .get("stream")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        fallback_decision_request
            .get("stream")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        completed.provider_source.as_deref(),
        Some("provider_decision")
    );
}

#[test]
fn start_turn_stream_measures_first_token_latency_from_turn_start_across_tool_hops() {
    let final_text = "工具调用后返回最终答案。";
    let server = MockHttpServer::start(vec![
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": "{\"path\":\".\",\"limit\":40}"
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 40,
                    "completion_tokens": 20,
                    "total_tokens": 60
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(SlowToolExecutor { delay_ms: 40 }),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-tool-hop-latency".to_string(),
        TurnInput {
            message: "先调用工具再回答".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-tool-hop-latency".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let _ = server.finish();
    let events = sink.events.borrow();
    let first_delta = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:delta").then_some(payload.clone()))
        .expect("first delta event");
    let tool_completed = events
        .iter()
        .find_map(|(name, payload)| {
            (name == "turn:tool"
                && payload.event_type.as_deref() == Some("turn.tool_call_completed"))
            .then_some(payload.clone())
        })
        .expect("tool completed event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");

    assert!(first_delta.first_token_latency_ms.unwrap_or_default() >= 40);
    assert_eq!(
        completed.first_token_latency_ms,
        first_delta.first_token_latency_ms
    );
    assert_hook_boundary_alignment(
        &tool_completed,
        TurnHookPoint::ToolCallEnd,
        "turn.tool_call_completed",
        "tool_result_integrating",
    );
    assert_hook_boundary_alignment(
        &completed,
        TurnHookPoint::TurnFinalizeEnd,
        "turn.completed",
        "completed",
    );
}

#[test]
fn start_turn_stream_uses_live_stream_for_deepseek_tool_followup() {
    let final_text = "deepseek follow-up completed";
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "need workspace listing before answering"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "call a tool first",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_list_files",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_list_files",
                                        "arguments": "{\"path\":\".\",\"limit\":40}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "tool output is sufficient"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 60,
                    "completion_tokens": 24,
                    "total_tokens": 84
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(deepseek_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-deepseek-followup-compat".to_string(),
        TurnInput {
            message: "read Cargo.toml then answer".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("deepseek-followup-compat".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    let events = sink.events.borrow();
    let text_delta = events
        .iter()
        .filter_map(|(name, payload)| (name == "turn:delta").then_some(payload.clone()))
        .find(|payload| payload.text.as_deref() == Some(final_text))
        .expect("text delta event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");

    assert_eq!(requests.len(), 2);
    let decision_request: Value =
        serde_json::from_str(&requests[0]).expect("decision request should be json");
    let followup_request: Value =
        serde_json::from_str(&requests[1]).expect("followup request should be json");
    assert_eq!(
        decision_request.get("stream").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        followup_request.get("stream").and_then(Value::as_bool),
        Some(true)
    );
    assert!(followup_request.get("stream_options").is_some());
    let replayed_assistant_message = followup_request
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(|calls| !calls.is_empty())
                        .unwrap_or(false)
            })
        })
        .expect("follow-up request should replay assistant tool call message");
    assert_eq!(
        replayed_assistant_message
            .get("reasoning_content")
            .and_then(Value::as_str),
        Some("need workspace listing before answering")
    );
    assert_eq!(text_delta.text.as_deref(), Some(final_text));
    assert_eq!(completed.phase.as_deref(), Some("completed"));
    assert_eq!(
        completed.provider_source.as_deref(),
        Some("provider_followup_stream")
    );
    assert_eq!(completed.fallback_reason, None);
    let provider_calls = completed
        .provider_call_records
        .as_ref()
        .expect("provider call records");
    assert_eq!(provider_calls.len(), 2);
    assert!(provider_calls
        .iter()
        .all(|record| record.latency_kind == ProviderLatencyKind::ProviderStream));
    assert!(provider_calls
        .iter()
        .all(|record| record.first_token_latency_ms.is_some()));
}

#[test]
fn start_turn_stream_streams_duplicate_tool_recovery_answer() {
    let final_text = "根据已读取的内容，tauri.conf.json 中 productName 是 Pony Agent。";
    let duplicate_args = "{\"path\":\"tauri.conf.json\"}";
    // 计数闸契约（契约矩阵 C1/C5-5）：默认允许 2 次执行 ⇒ 第 3 个同参 tool_call 才触发闸，
    // 故队列 = 3 个同参决策响应 + 1 个恢复式收尾的总结响应 = 4 个响应、4 次请求。
    let server = MockHttpServer::start(vec![
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "先读取配置文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "还想重复读取同一个文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file_again",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "第三次同参读取同一文件。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_read_file_third",
                                "type": "function",
                                "function": {
                                    "name": "workspace_read_file",
                                    "arguments": duplicate_args
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "重复工具调用已停止，直接总结。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-duplicate-tool-recovery-stream".to_string(),
        TurnInput {
            message: "读取 tauri.conf.json 并回答 productName".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-duplicate-tool-recovery".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    let events = sink.events.borrow();
    let text_delta = events
        .iter()
        .filter_map(|(name, payload)| (name == "turn:delta").then_some(payload.clone()))
        .find(|payload| payload.text.as_deref() == Some(final_text))
        .expect("recovery answer should be streamed as delta");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");

    // 计数闸口径（契约矩阵 C5-5）：3 个同参决策响应全部被消费（前 2 次放行执行、
    // 第 3 次命中闸），第 4 次请求是恢复式收尾的总结请求。
    assert_eq!(
        requests.len(),
        4,
        "同签名计数闸：3 个同参 tool_call + 1 次恢复式收尾 = 4 次请求"
    );
    assert!(text_delta.trace_timeline.is_none());
    assert_eq!(completed.text.as_deref(), Some(final_text));
    assert_eq!(
        completed.provider_source.as_deref(),
        Some("provider_followup_stream")
    );
    let provider_calls = completed
        .provider_call_records
        .as_ref()
        .expect("provider call records");
    assert_eq!(
        provider_calls.last().map(|record| &record.latency_kind),
        Some(&ProviderLatencyKind::ProviderStream)
    );
    assert!(provider_calls
        .last()
        .and_then(|record| record.first_token_latency_ms)
        .is_some());
}

#[test]
fn start_turn_stream_accumulates_token_usage_across_tool_followups() {
    let final_text = "流式回合已累计整轮 token usage。";
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "需要先执行 workspace_list_files。",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_list_files",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_list_files",
                                        "arguments": "{\"path\":\".\",\"limit\":40}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 100,
                    "prompt_cache_hit_tokens": 30,
                    "prompt_cache_miss_tokens": 70,
                    "completion_tokens": 20,
                    "total_tokens": 120,
                    "completion_tokens_details": {
                        "reasoning_tokens": 7
                    }
                }
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "目录已找到。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "继续读取 tauri.conf.json。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_read_file",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_read_file",
                                        "arguments": "{\"path\":\"tauri.conf.json\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 80,
                    "prompt_cache_hit_tokens": 25,
                    "prompt_cache_miss_tokens": 55,
                    "completion_tokens": 10,
                    "total_tokens": 90,
                    "completion_tokens_details": {
                        "reasoning_tokens": 3
                    }
                }
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "已经整理完最终结果。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 60,
                    "prompt_cache_hit_tokens": 15,
                    "prompt_cache_miss_tokens": 45,
                    "completion_tokens": 40,
                    "total_tokens": 100,
                    "completion_tokens_details": {
                        "reasoning_tokens": 2
                    }
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-usage-accumulated".to_string(),
        TurnInput {
            message: "继续读取 tauri.conf.json 第三行".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-usage-accumulated".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let events = sink.events.borrow();
    let completed = events
        .iter()
        .find_map(|(name, payload)| {
            if name == "turn:completed" {
                Some(payload.clone())
            } else {
                None
            }
        })
        .expect("stream completed event");

    assert_eq!(completed.text.as_deref(), Some(final_text));
    assert_eq!(completed.input_tokens, Some(240));
    assert_eq!(completed.cache_hit_input_tokens, Some(70));
    assert_eq!(completed.reasoning_tokens, Some(12));
    assert_eq!(completed.output_tokens, Some(70));
    assert_eq!(completed.total_tokens, Some(310));

    let snapshot = runtime.load_session_snapshot(Some("stream-usage-accumulated"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("stream accumulated trace");
    assert_eq!(trace.input_tokens, Some(240));
    assert_eq!(trace.cache_hit_input_tokens, Some(70));
    assert_eq!(trace.reasoning_tokens, Some(12));
    assert_eq!(trace.output_tokens, Some(70));
    assert_eq!(trace.total_tokens, Some(310));
    assert_eq!(trace.provider_call_records.len(), 3);
    assert_eq!(
        trace.provider_call_records[0].request_kind,
        ProviderRequestKind::InitialRequest
    );
    assert_eq!(
        trace.provider_call_records[1].request_kind,
        ProviderRequestKind::ToolFollowup
    );
    assert_eq!(
        trace.provider_call_records[2].cache_miss_input_tokens,
        Some(45)
    );

    let _ = server.finish();
}

#[test]
fn start_turn_stream_repairs_blank_tool_name_in_followup_stream() {
    let final_text = "tauri.conf.json 已在流式回合中成功读取。";
    let server = MockHttpServer::start(vec![
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "reasoning_content": "需要先执行 workspace_list_files。",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_workspace_list_files",
                                "type": "function",
                                "function": {
                                    "name": "workspace_list_files",
                                    "arguments": "{\"path\":\".\",\"limit\":40}"
                                }
                            }
                        ]
                    }
                }
            ]
        })]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "继续读取文件内容。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_blank_name_stream",
                                    "type": "function",
                                    "function": {
                                        "name": "",
                                        "arguments": "{\"path\":\"tauri.conf.json\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[json!({
            "choices": [
                {
                    "delta": {
                        "content": final_text
                    }
                }
            ]
        })]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-repair-blank-stream".to_string(),
        TurnInput {
            message: "继续读取 tauri.conf.json".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("repair-blank-tool-stream".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let request_bodies = server.finish();
    let events = sink.events.borrow();
    let completed = events
        .iter()
        .find_map(|(name, payload)| {
            if name == "turn:completed" {
                Some(payload.clone())
            } else {
                None
            }
        })
        .expect("completed event");

    assert_eq!(completed.text.as_deref(), Some(final_text));
    assert!(events.iter().any(|(name, payload)| {
        name == "turn:tool"
            && payload
                .tool_activities
                .as_ref()
                .map(|activities| activities.iter().any(|activity| activity.name == "Read"))
                .unwrap_or(false)
    }));
    assert_eq!(request_bodies.len(), 3);
}

#[test]
fn stream_trace_keeps_each_model_hop_before_its_tool() {
    let provider_meta = ProviderEventMeta {
        requested_name: "OpenAI".to_string(),
        provider_name: "OpenAI".to_string(),
        protocol: "openai".to_string(),
        model: "gpt-5".to_string(),
        context_window_tokens: None,
    };
    let observation = BuildContextObservation {
        request_format: "responses".to_string(),
        message_count: 1,
        image_count: 0,
        tool_count: 1,
        temperature: 0.0,
        max_output_tokens: 1024,
        stable_prefix_text: String::new(),
        semi_stable_context_text: String::new(),
        volatile_input_text: "inspect".to_string(),
        prefix_mutation_reasons: Vec::new(),
        context_refresh_reason: None,
        instruction_scope_sources: Vec::new(),
        conversation_carry_mode: None,
        request_messages_text: "user: inspect".to_string(),
        tool_definitions_text: "Read(path)".to_string(),
    };
    let completed_model_hops = vec![
        ModelHopTraceContent {
            text: "first model output".to_string(),
            reasoning_content: Some("first reasoning".to_string()),
        },
        ModelHopTraceContent {
            text: "second model output".to_string(),
            reasoning_content: Some("second reasoning".to_string()),
        },
    ];

    let timeline = build_stream_progress_trace_timeline(
        "inspect",
        &provider_meta,
        None,
        None,
        &observation,
        &[],
        &completed_model_hops,
        Some("second model output"),
        Some("second reasoning"),
        None,
        "calling_tool",
    );
    let model_entries = timeline
        .iter()
        .filter(|entry| entry.kind == "call_model")
        .collect::<Vec<_>>();

    assert_eq!(model_entries.len(), 2);
    assert_eq!(model_entries[0].text.as_deref(), Some("first model output"));
    assert_eq!(
        model_entries[0].reasoning_content.as_deref(),
        Some("first reasoning")
    );
    assert_eq!(
        model_entries[1].text.as_deref(),
        Some("second model output")
    );
    assert_eq!(
        model_entries[1].reasoning_content.as_deref(),
        Some("second reasoning")
    );
}

#[test]
fn deepseek_tool_followup_uses_live_stream() {
    let final_text = "deepseek follow-up completed";
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "need workspace listing before answering"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "call a tool first",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_list_files",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_list_files",
                                        "arguments": "{\"path\":\".\",\"limit\":40}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "tool output is sufficient"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 60,
                    "completion_tokens": 24,
                    "total_tokens": 84
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(deepseek_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-deepseek-followup-compat".to_string(),
        TurnInput {
            message: "read Cargo.toml then answer".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("deepseek-followup-compat".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    let events = sink.events.borrow();
    let text_delta = events
        .iter()
        .filter_map(|(name, payload)| (name == "turn:delta").then_some(payload.clone()))
        .find(|payload| payload.text.as_deref() == Some(final_text))
        .expect("text delta event");
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("completed event");

    assert_eq!(requests.len(), 2);
    let decision_request: Value =
        serde_json::from_str(&requests[0]).expect("decision request should be json");
    let followup_request: Value =
        serde_json::from_str(&requests[1]).expect("followup request should be json");
    assert_eq!(
        decision_request.get("stream").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        followup_request.get("stream").and_then(Value::as_bool),
        Some(true)
    );
    assert!(followup_request.get("stream_options").is_some());
    let replayed_assistant_message = followup_request
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(|calls| !calls.is_empty())
                        .unwrap_or(false)
            })
        })
        .expect("follow-up request should replay assistant tool call message");
    assert_eq!(
        replayed_assistant_message
            .get("reasoning_content")
            .and_then(Value::as_str),
        Some("need workspace listing before answering")
    );
    assert_eq!(text_delta.text.as_deref(), Some(final_text));
    assert_eq!(completed.phase.as_deref(), Some("completed"));
    assert_eq!(
        completed.provider_source.as_deref(),
        Some("provider_followup_stream")
    );
    assert_eq!(completed.fallback_reason, None);
    let provider_calls = completed
        .provider_call_records
        .as_ref()
        .expect("provider call records");
    assert_eq!(provider_calls.len(), 2);
    assert!(provider_calls
        .iter()
        .all(|record| record.first_token_latency_ms.is_some()));
}

#[test]
fn deepseek_followup_replays_full_reasoning_from_fragmented_sse() {
    // 真实 DeepSeek 以多个 SSE chunk 流式返回 reasoning_content，
    // follow-up 请求必须回传完整累计文本（DeepSeek thinking 模式校验）。
    let final_text = "deepseek fragmented follow-up completed";
    let full_reasoning = "第一步检查版本迁移，第二步执行搜索。";
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [{"delta": {"reasoning_content": "第一步检查"}}]
            }),
            json!({
                "choices": [{"delta": {"reasoning_content": "版本迁移，"}}]
            }),
            json!({
                "choices": [{"delta": {"reasoning_content": "第二步执行搜索。"}}]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "call a tool first",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_web_search",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_search_text",
                                        "arguments": "{\"query\":\"migration\",\"path\":\".\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [{"delta": {"content": final_text}}]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 60,
                    "completion_tokens": 24,
                    "total_tokens": 84
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(deepseek_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-deepseek-fragmented".to_string(),
        TurnInput {
            message: "搜索迁移指南".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("deepseek-fragmented".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let followup_request: Value =
        serde_json::from_str(&requests[1]).expect("followup request should be json");
    let messages = followup_request
        .get("messages")
        .and_then(Value::as_array)
        .expect("messages");
    let replayed = messages
        .iter()
        .find(|message| {
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| !calls.is_empty())
                    .unwrap_or(false)
        })
        .expect("follow-up should replay assistant tool call message");
    assert_eq!(
        replayed.get("reasoning_content").and_then(Value::as_str),
        Some(full_reasoning),
        "follow-up 必须回传完整 reasoning_content，而不是首个分片"
    );
}

#[test]
fn deepseek_multi_hop_followup_preserves_structured_reasoning_content() {
    let final_text = "deepseek structured follow-up completed";
    let first_reasoning = json!([
        { "type": "reasoning", "text": "need workspace listing before answering" }
    ]);
    let second_reasoning = json!([
        { "type": "reasoning", "text": "need Cargo.toml content before answering" }
    ]);
    let final_reasoning = json!([
        { "type": "reasoning", "text": "tool output is sufficient" }
    ]);
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": first_reasoning.clone()
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "call a tool first",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_list_files",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_list_files",
                                        "arguments": "{\"path\":\".\",\"limit\":40}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": second_reasoning.clone()
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "read Cargo.toml next",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_read_file",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_read_file",
                                        "arguments": "{\"path\":\"Cargo.toml\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": final_reasoning.clone()
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 36,
                    "total_tokens": 156
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(deepseek_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-deepseek-structured-followup".to_string(),
        TurnInput {
            message: "inspect workspace then read Cargo.toml".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("deepseek-structured-followup".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let requests = server.finish();
    assert_eq!(requests.len(), 3);
    let first_followup: Value =
        serde_json::from_str(&requests[1]).expect("first followup request should be json");
    let second_followup: Value =
        serde_json::from_str(&requests[2]).expect("second followup request should be json");

    let first_replayed = first_followup
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(|calls| !calls.is_empty())
                        .unwrap_or(false)
            })
        })
        .and_then(|message| message.get("reasoning_content"))
        .cloned()
        .expect("first followup should replay structured reasoning");
    let second_replayed = second_followup
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages.iter().rev().find(|message| {
                message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(|calls| !calls.is_empty())
                        .unwrap_or(false)
            })
        })
        .and_then(|message| message.get("reasoning_content"))
        .cloned()
        .expect("second followup should replay structured reasoning");

    assert_eq!(
        first_replayed,
        json!([{ "type": "reasoning", "text": "need workspace listing before answering" }])
    );
    assert_eq!(
        second_replayed,
        json!([{ "type": "reasoning", "text": "need Cargo.toml content before answering" }])
    );
}

// ── Ask suspension in the governed sync turn loop (PA-076 P1-1) ─────────────────────

#[test]
fn governed_ask_suspends_turn_and_binds_waiting_user_without_provider_followup() {
    let _guard = crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("ask-suspend-loop");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let mut store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask-loop",
            "ask flow",
            Some("session-ask-loop"),
        ),
    );
    let store_arc = Arc::new(Mutex::new(store));
    // A fake provider that would panic if `provider_followup` is called after Ask — the
    // MockHttpServer with empty responses causes any follow-up connection to fail, which
    // would produce a failed (not suspended) TurnResult.
    let server = MockHttpServer::start(Vec::new());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(ForcedToolPlanner {
            tool_name: "Ask".to_string(),
            // `question` becomes the prompt surfaced in the persisted request (P2-9).
            arguments: json!({ "question": "继续吗？", "description": "test" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_graph_run_store(Arc::clone(&store_arc));

    let result = runtime.run_turn_with_facts(
        TurnInput {
            message: "hi".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-loop".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-loop".to_string()),
            turn_id: Some("turn-ask-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );

    // 1. The turn is suspended, not failed or completed.
    assert_eq!(result.phase, SUSPENDED_TURN_PHASE);
    assert!(result
        .fallback_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("control_outcome_pending")));

    // 2. The pending request is persisted against the real session/run/turn.
    let dispatcher = runtime
        .governed_dispatcher()
        .expect("governed dispatcher must be present");
    let pending = dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].request_kind,
        PendingControlRequestKind::Interaction
    );
    assert_eq!(pending[0].session_id.as_deref(), Some("session-ask-loop"));
    assert_eq!(pending[0].run_id.as_deref(), Some("run-ask-loop"));
    assert_eq!(pending[0].turn_id, "turn-ask-1");
    assert_eq!(pending[0].prompt.as_deref(), Some("继续吗？"));

    // 3. The graph run is WaitingUser with a bound ask wait.
    let store = store_arc.lock().unwrap();
    let run = store.load_run("run-ask-loop").expect("run must exist");
    assert_eq!(run.phase, GraphRunPhase::WaitingUser);
    let waits = GraphRunner::new().list_ask_waits(&store, "run-ask-loop");
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].request_id, pending[0].request_id);
    assert_eq!(waits[0].expected_version, pending[0].version);
    drop(store);

    // 4. The provider was never contacted — no follow-up request after Ask suspension.
    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "provider should not have been called: {requests:?}"
    );
}

#[test]
fn governed_ask_stream_suspends_turn_and_binds_waiting_user_without_provider_followup() {
    // PA-076 P1-1: the stream path (`start_turn_stream_with_control_and_facts` →
    // `handle_stream_tool_turn`) must pause on a `control_outcome_pending` result exactly
    // like the sync path: bind the Ask wait to the graph run (→ `WaitingUser`), persist
    // the pending request against the real run/turn facts, emit the terminal
    // `turn:suspended` event, and never feed the marker back to the provider.
    let _guard = crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("ask-stream-suspend-loop");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let mut store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask-stream",
            "ask stream flow",
            Some("session-ask-stream"),
        ),
    );
    let store_arc = Arc::new(Mutex::new(store));
    // A fake provider that would panic if `provider_followup_stream` is called after Ask —
    // with zero queued responses the mock server's listener exits immediately, so any
    // follow-up connection is refused and the turn would fail instead of suspending.
    let server = MockHttpServer::start(Vec::new());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(ForcedToolPlanner {
            tool_name: "Ask".to_string(),
            arguments: json!({ "question": "继续吗？", "description": "test" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_graph_run_store(Arc::clone(&store_arc));

    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    control.register_turn(
        "turn-ask-stream-1",
        Some("session-ask-stream"),
        Some("run-ask-stream"),
    );
    runtime.start_turn_stream_with_control_and_facts(
        &sink,
        &control,
        "turn-ask-stream-1".to_string(),
        TurnInput {
            message: "hi".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-stream".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-stream".to_string()),
            turn_id: Some("turn-ask-stream-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );

    // 1. The stream emitted a terminal `turn:suspended` event (never a completed/failed
    //    terminal) carrying the suspended phase.
    let events = sink.events.borrow();
    let event_names = || {
        events
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };
    assert!(
        events.iter().any(|(name, payload)| {
            name == "turn:suspended" && payload.phase.as_deref() == Some(SUSPENDED_TURN_PHASE)
        }),
        "stream should emit turn:suspended, got: {:?}",
        event_names()
    );
    assert!(
        !events.iter().any(|(name, _)| name == "turn:completed"),
        "stream must not emit turn:completed after Ask suspension: {:?}",
        event_names()
    );
    assert!(
        !events.iter().any(|(name, _)| name == "turn:failed"),
        "stream must not emit turn:failed after Ask suspension: {:?}",
        event_names()
    );
    drop(events);

    // 2. The pending request is persisted against the real session/run/turn.
    let dispatcher = runtime
        .governed_dispatcher()
        .expect("governed dispatcher must be present");
    let pending = dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].request_kind,
        PendingControlRequestKind::Interaction
    );
    assert_eq!(pending[0].session_id.as_deref(), Some("session-ask-stream"));
    assert_eq!(pending[0].run_id.as_deref(), Some("run-ask-stream"));
    assert_eq!(pending[0].turn_id, "turn-ask-stream-1");
    assert_eq!(pending[0].prompt.as_deref(), Some("继续吗？"));

    // 3. The graph run is WaitingUser with a bound ask wait.
    let store = store_arc.lock().unwrap();
    let run = store.load_run("run-ask-stream").expect("run must exist");
    assert_eq!(run.phase, GraphRunPhase::WaitingUser);
    let waits = GraphRunner::new().list_ask_waits(&store, "run-ask-stream");
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].request_id, pending[0].request_id);
    assert_eq!(waits[0].expected_version, pending[0].version);
    drop(store);

    // 4. The provider was never contacted — no follow-up request after Ask suspension.
    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "provider should not have been called: {requests:?}"
    );
}

#[test]
fn governed_stream_normal_glob_tool_turn_completes() {
    // Regression: a normal (non-Ask) workspace tool
    // turn through the app's stream path must complete, not hang.
    let _guard = crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("repro-glob-stream");
    std::fs::write(workspace.join("a.txt"), "hello").expect("write file");
    std::fs::write(workspace.join("b.md"), "world").expect("write file");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    // One followup response (the assistant's final answer after the tool executes).
    let server = MockHttpServer::start(vec![sse_response(&[json!({
        "choices": [{ "delta": { "content": "done listing files" }, "finish_reason": "stop" }]
    })])]);
    let runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(ForcedToolPlanner {
            tool_name: "workspace_glob_files".to_string(),
            arguments: json!({ "pattern": "**/*" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    control.register_turn(
        "turn-repro-glob-1",
        Some("session-repro-glob"),
        Some("run-repro-glob"),
    );
    runtime.start_turn_stream_with_control_and_facts(
        &sink,
        &control,
        "turn-repro-glob-1".to_string(),
        TurnInput {
            message: "list files".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-repro-glob".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
        RunTurnFacts {
            run_id: Some("run-repro-glob".to_string()),
            turn_id: Some("turn-repro-glob-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );
    let events = sink.events.borrow();
    let names = || {
        events
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };
    assert!(
        events.iter().any(|(name, _)| name == "turn:completed"),
        "stream should complete a normal tool turn; got: {:?}",
        names()
    );
}

#[test]
fn governed_ask_stream_host_answer_resumes_injects_unique_terminal_result_with_original_call_id() {
    // PA-076 P1-1 end-to-end stream resume: the host answers the persisted Ask through the
    // shared dispatcher, then `resume_ask_wait` injects exactly one terminal result keyed
    // to the original assistant tool-call id.
    let _guard = crate::agent::runtime_helper::TestRuntimeGuard::leak();
    let workspace = temp_workspace_dir("ask-stream-resume-loop");
    let executor = build_governed_executor(Some(workspace.clone()), None);
    let mut store = GraphRunStore::new();
    GraphRunner::new().start_run(
        &mut store,
        GraphEngine::new("state-machine-v1").start_run(
            "run-ask-stream-resume",
            "ask stream resume flow",
            Some("session-ask-stream-resume"),
        ),
    );
    let store_arc = Arc::new(Mutex::new(store));
    let server = MockHttpServer::start(Vec::new());
    let mut runtime = AgentRuntime::with_dependencies(
        SessionStore::memory_only(),
        Box::new(StaticResolver {
            selection: test_chat_provider_selection(server.base_url.clone()),
        }),
        Box::new(executor),
        Box::new(ForcedToolPlanner {
            tool_name: "Ask".to_string(),
            arguments: json!({ "question": "确认？", "description": "test" }),
        }),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    runtime.set_graph_run_store(Arc::clone(&store_arc));

    let sink = RecordingTurnEventSink::new();
    let control = ExecutionControlRegistry::new();
    control.register_turn(
        "turn-ask-stream-resume-1",
        Some("session-ask-stream-resume"),
        Some("run-ask-stream-resume"),
    );
    runtime.start_turn_stream_with_control_and_facts(
        &sink,
        &control,
        "turn-ask-stream-resume-1".to_string(),
        TurnInput {
            message: "ask stream resume test".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-ask-stream-resume".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
        RunTurnFacts {
            run_id: Some("run-ask-stream-resume".to_string()),
            turn_id: Some("turn-ask-stream-resume-1".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            turn_kind: None,
        },
    );
    assert!(
        sink.events.borrow().iter().any(|(name, payload)| {
            name == "turn:suspended" && payload.phase.as_deref() == Some(SUSPENDED_TURN_PHASE)
        }),
        "stream should emit turn:suspended"
    );

    let dispatcher = runtime
        .governed_dispatcher()
        .expect("governed dispatcher must be present");
    let pending = dispatcher.pending_requests();
    assert_eq!(pending.len(), 1);
    let request_id = pending[0].request_id.clone();
    let expected_version = pending[0].version;
    let original_call_id = pending[0].call_id.clone();

    // Host answers the Ask via the shared dispatcher.
    let authorization = crate::agent::dispatcher::ControlRequestAuthorization::for_request(
        &pending[0],
        Some(json!("确认继续")),
    );
    let consumed = dispatcher
        .answer_control_request(&request_id, &authorization)
        .expect("answer must succeed on shared dispatcher");
    assert_eq!(consumed.request.state, PendingControlRequestState::Consumed);
    assert_eq!(
        consumed.answer.as_ref().and_then(Value::as_str),
        Some("确认继续")
    );

    // Graph resume injects exactly one terminal result for the original call_id.
    let mut store = store_arc.lock().unwrap();
    let outcome = GraphRunner::new()
        .resume_ask_wait(
            &mut store,
            "run-ask-stream-resume",
            &request_id,
            expected_version,
            json!("确认继续"),
        )
        .expect("graph resume must succeed");
    assert_eq!(outcome.call_id, original_call_id);
    assert_eq!(
        outcome.terminal_result["toolCallId"].as_str(),
        Some(original_call_id.as_str())
    );
    assert_eq!(
        outcome.terminal_result["output"]["answer"].as_str(),
        Some("确认继续")
    );
    assert!(GraphRunner::new()
        .list_ask_waits(&store, "run-ask-stream-resume")
        .is_empty());
    drop(store);

    // The provider was never called (no follow-up after suspension).
    let requests = server.finish();
    assert!(
        requests.is_empty(),
        "provider should not have been called: {requests:?}"
    );
}

#[test]
fn wave15_multihop_stream_exposes_per_call_metrics_in_hop_events_and_persisted_timeline() {
    let final_text = "wave-15 三跳回合已返回最终答案。";
    let server = MockHttpServer::start(vec![
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "需要先执行 workspace_list_files。",
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_list_files",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_list_files",
                                        "arguments": "{\"path\":\".\",\"limit\":40}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 350000,
                    "completion_tokens": 50,
                    "total_tokens": 350050
                }
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "目录已找到。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": "继续读取 tauri.conf.json。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "call_workspace_read_file",
                                    "type": "function",
                                    "function": {
                                        "name": "workspace_read_file",
                                        "arguments": "{\"path\":\"tauri.conf.json\"}"
                                    }
                                }
                            ]
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 360000,
                    "completion_tokens": 60,
                    "total_tokens": 360060
                }
            }),
        ]),
        sse_response(&[
            json!({
                "choices": [
                    {
                        "delta": {
                            "reasoning_content": "已经整理完最终结果。"
                        }
                    }
                ]
            }),
            json!({
                "choices": [
                    {
                        "delta": {
                            "content": final_text
                        }
                    }
                ]
            }),
            json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 370000,
                    "completion_tokens": 100,
                    "total_tokens": 370100
                }
            }),
        ]),
    ]);
    let mut runtime = build_runtime_for_test(test_provider_selection(server.base_url.clone()));
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-wave15-wire".to_string(),
        TurnInput {
            message: "wave-15 三跳 token 口径验收".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("session-wave15-wire".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );

    let events = sink.events.borrow();
    let hop_events: Vec<serde_json::Value> = events
        .iter()
        .filter(|(name, _)| name == "turn:hop_complete")
        .map(|(_, payload)| serde_json::to_value(payload).expect("serialize hop event"))
        .collect();
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("turn:completed event");
    let output_end = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:output_end").then_some(payload.clone()))
        .expect("turn:output_end event");

    let snapshot = runtime.load_session_snapshot(Some("session-wave15-wire"));
    let trace = snapshot
        .turn_trace_history
        .last()
        .expect("wave15 persisted trace")
        .clone();

    // ---- 物理凭证：真实 wire 事件序列 + 持久化 timeline（先落盘后断言） ----
    let wire_events: Vec<serde_json::Value> = events
        .iter()
        .map(|(name, payload)| {
            json!({
                "name": name,
                "payload": serde_json::to_value(payload).expect("serialize wave15 event"),
            })
        })
        .collect();
    let wire = json!({
        "wave": "wave-15",
        "phase": "red",
        "turnId": "turn-wave15-wire",
        "sessionId": "session-wave15-wire",
        "expectation": {
            "hopInputs": WAVE15_HOP_INPUTS,
            "hopOutputs": WAVE15_HOP_OUTPUTS,
            "hopFirstTokenLatencyMs": WAVE15_HOP_TTFT_MS,
            "aggregateInputTokens": WAVE15_AGGREGATE_INPUT,
            "aggregateOutputTokens": WAVE15_AGGREGATE_OUTPUT,
        },
        "turnAggregate": {
            "inputTokens": completed.input_tokens,
            "outputTokens": completed.output_tokens,
            "totalTokens": completed.total_tokens,
        },
        "events": wire_events,
        "persistedTimeline": serde_json::to_value(&trace.trace_timeline)
            .expect("serialize persisted timeline"),
        "persistedTurnTrace": serde_json::to_value(&trace).expect("serialize persisted trace"),
    });
    wave15_write_evidence("wire-red.json", &wire);
    if !wave15_evidence_dir().join("wire-red-frozen.json").exists() {
        wave15_write_evidence("wire-red-frozen.json", &wire);
    }

    // ---- R1（契约 §7.10，不变量 I1/I2/I3）：turn:hop_complete 载荷语义 ----
    // 协议事实：hop_complete 只在「该次模型调用后仍需执行工具」时发出（工具跳），
    // 末次模型调用直接走 turn:output_end / turn:completed；本回合 3 次调用 → 2 个 hop_complete。
    // 映射（§7.10）：hop_complete #k（0-based）的 records.last() = 第 k+1 次调用。
    assert_eq!(
        hop_events.len(),
        2,
        "三跳回合（其中 2 跳触发工具）必须产生 2 个 turn:hop_complete，实际 {}",
        hop_events.len()
    );
    let mut previous_record_len = 0_usize;
    for (index, payload) in hop_events.iter().enumerate() {
        let records = payload
            .get("providerCallRecords")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| {
                panic!(
                    "hop {index} 的 turn:hop_complete 未携带 providerCallRecords（契约 R1/§7.10）；实际载荷: {payload}"
                )
            });

        // I1 集合一致：Σ records[i].input_tokens == payload.inputTokens（output 同理）。
        // 该断言必须先于 I2/I3，使滞后实现（records[..len-1]）的失败原因落在 I1。
        let payload_input = payload
            .get("inputTokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("hop {index} 的 turn:hop_complete 必须携带累加 inputTokens"));
        let payload_output = payload
            .get("outputTokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("hop {index} 的 turn:hop_complete 必须携带累加 outputTokens"));
        let sum_input: u64 = records
            .iter()
            .map(|record| {
                record
                    .get("inputTokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_else(|| {
                        panic!("hop {index} 的 records[{record:?}] 缺少 inputTokens（§7.10 I1）")
                    })
            })
            .sum();
        let sum_output: u64 = records
            .iter()
            .map(|record| {
                record
                    .get("outputTokens")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_else(|| {
                        panic!("hop {index} 的 records[{record:?}] 缺少 outputTokens（§7.10 I1）")
                    })
            })
            .sum();
        assert_eq!(
            sum_input, payload_input,
            "hop {index} 违反 §7.10 I1：Σ records[i].input_tokens ({sum_input}) != payload.inputTokens ({payload_input}) \
             —— records 必须是「截至该事件已完成的全部调用」，禁止排除末条（滞后一跳）"
        );
        assert_eq!(
            sum_output, payload_output,
            "hop {index} 违反 §7.10 I1：Σ records[i].output_tokens ({sum_output}) != payload.outputTokens ({payload_output})"
        );

        // I3 有序前缀：长度按 hop 单调 +1（首个 hop 至少含 2 次调用：call#0 + call#1）。
        let expected_record_len = if index == 0 { 2 } else { previous_record_len + 1 };
        assert_eq!(
            records.len(),
            expected_record_len,
            "hop {index} 违反 §7.10 I3：records 长度应为 {expected_record_len}（首 hop 起始为 2，之后每 hop +1），实际 {}（上一 hop {previous_record_len}）",
            records.len()
        );
        previous_record_len = records.len();

        // I2 末条即最新已完成调用：hop #k 的末条 = 第 k+1 次调用（hopInputs[k+1]）。
        let last = records
            .last()
            .unwrap_or_else(|| panic!("hop {index} 的 providerCallRecords 为空（契约 R1）"));
        assert_eq!(
            last.get("inputTokens").and_then(serde_json::Value::as_u64),
            Some(WAVE15_HOP_INPUTS[index + 1]),
            "hop {index} 违反 §7.10 I2：末条记录的 inputTokens 必须是第 {} 次调用（{}）",
            index + 1,
            WAVE15_HOP_INPUTS[index + 1]
        );
        assert_eq!(
            last.get("outputTokens").and_then(serde_json::Value::as_u64),
            Some(WAVE15_HOP_OUTPUTS[index + 1]),
            "hop {index} 违反 §7.10 I2：末条记录的 outputTokens 必须是第 {} 次调用（{}）",
            index + 1,
            WAVE15_HOP_OUTPUTS[index + 1]
        );
        assert_eq!(
            records[0].get("inputTokens").and_then(serde_json::Value::as_u64),
            Some(WAVE15_HOP_INPUTS[0]),
            "hop {index} 违反 §7.10 I3：records 必须从第 0 次调用起的有序前缀"
        );

        let record_duration = last
            .get("turnDurationMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| {
                panic!("hop {index} 的 per-call turnDurationMs（本次调用耗时）必须存在")
            });
        assert!(
            record_duration > 0,
            "hop {index} 的 per-call turnDurationMs 必须为有效正值"
        );
        let record_ttft = last
            .get("firstTokenLatencyMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| panic!("hop {index} 的 per-call firstTokenLatencyMs 必须存在"));
        assert!(
            record_ttft > 0,
            "hop {index} 的 per-call firstTokenLatencyMs 必须为有效正值"
        );
        // per-call TTFT 与「轮级 TTFT」的可比性边界（wave-15 偶发红的根因）：
        // 轮级 TTFT（`payload.firstTokenLatencyMs`）是**整轮单次采样**——「turn 起点 → 本回合
        // 第一个 delta」（`turn_stream.rs` 里 `first_token_latency` 跨 hop 只写一次）；而本
        // hop 的 `last()` 是**第 k+1 次调用**（§7.10 I2），它的 per-call TTFT 是「第 k+1 次
        // 调用起点 → 该次调用第一个 delta」。两者是**不同区间**，因此「轮级 ≥ per-call」
        // 不是不变量：并行负载下后者完全可能更慢（实测红：
        // `hop 0 的 per-call TTFT (80ms) 不得大于轮级 TTFT (71ms)`，复现率 1/15）。
        // 注意：即便是 records[0]（第 0 次调用）与轮级 TTFT 也只是**两次独立采样**
        // （起点不同、读取时刻相差若干指令），跨调度抢占后仍无逻辑保证 → 一律不做跨区间比较。
        // 改为断言两条同区间、逻辑恒真的不变量（鉴别力更强，且不依赖负载）：
        // (a) 轮级 TTFT 必须存在且为正（「TTFT 可信门控」真正要保护的东西）；
        // (b) 任一条 per-call TTFT ≤ 该条自身的 turnDurationMs（同一起点、后者到调用结束）；
        //     若有人把 per-call TTFT 改成从 turn 起点或整轮聚合值回填，这条必然红。
        // 另加 records[0] 的流式门控断言，避免「首条记录悄悄退化为 buffered（无 TTFT）」。
        let turn_level_ttft = payload
            .get("firstTokenLatencyMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(|| {
                panic!("hop {index} 的 turn:hop_complete 必须携带可用的轮级 firstTokenLatencyMs")
            });
        assert!(
            turn_level_ttft > 0,
            "hop {index} 的轮级 TTFT 必须为有效正值（TTFT 可信门控 §7.2）"
        );
        assert_eq!(
            records[0].get("latencyKind"),
            Some(&serde_json::to_value(ProviderLatencyKind::ProviderStream).unwrap()),
            "hop {index} 的 records[0]（第 0 次调用）latencyKind 必须为 provider_stream"
        );
        assert!(
            records[0]
                .get("firstTokenLatencyMs")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|value| value > 0),
            "hop {index} 的 records[0]（第 0 次调用）必须携带正值 per-call firstTokenLatencyMs"
        );
        for (record_index, record) in records.iter().enumerate() {
            let (Some(ttft), Some(duration)) = (
                record
                    .get("firstTokenLatencyMs")
                    .and_then(serde_json::Value::as_u64),
                record
                    .get("turnDurationMs")
                    .and_then(serde_json::Value::as_u64),
            ) else {
                continue;
            };
            assert!(
                ttft <= duration,
                "hop {index} 的 records[{record_index}] per-call TTFT ({ttft}ms) 不得大于该次调用\
                 总耗时 ({duration}ms)——同一起点，TTFT 必须落在调用区间内"
            );
        }
        assert_eq!(
            last.get("latencyKind"),
            Some(&serde_json::to_value(ProviderLatencyKind::ProviderStream).unwrap()),
            "hop {index} 的 per-call latencyKind 必须为 provider_stream（TTFT 可信门控 §7.2）"
        );
    }

    // ---- R1（§7.10）turn:output_end 载荷：I1 + I3（长度 == 调用总数） ----
    let output_end_records = output_end
        .provider_call_records
        .as_ref()
        .expect("turn:output_end 必须携带 provider_call_records（§7.10）");
    assert_eq!(
        output_end_records.len(),
        3,
        "§7.10 I3：turn:output_end 的 records 长度必须等于调用总数（3）"
    );
    let output_end_sum_input: u64 = output_end_records
        .iter()
        .map(|record| record.input_tokens.unwrap_or(0))
        .sum();
    let output_end_sum_output: u64 = output_end_records
        .iter()
        .map(|record| record.output_tokens.unwrap_or(0))
        .sum();
    assert_eq!(
        Some(output_end_sum_input),
        output_end.input_tokens,
        "§7.10 I1：turn:output_end 的 Σ records.input_tokens 必须等于其累加 inputTokens"
    );
    assert_eq!(
        Some(output_end_sum_output),
        output_end.output_tokens,
        "§7.10 I1：turn:output_end 的 Σ records.output_tokens 必须等于其累加 outputTokens"
    );
    assert_eq!(
        output_end_records.last().and_then(|record| record.input_tokens),
        Some(WAVE15_HOP_INPUTS[2]),
        "§7.10 I2：turn:output_end 的末条记录必须是末次调用（370000）"
    );

    // 轮级累加语义（S2）不得被改动；末次调用的 per-call 记录由 turn:completed 承载。
    assert_eq!(completed.input_tokens, Some(WAVE15_AGGREGATE_INPUT));
    assert_eq!(completed.output_tokens, Some(WAVE15_AGGREGATE_OUTPUT));
    assert_eq!(trace.input_tokens, Some(WAVE15_AGGREGATE_INPUT));
    let completed_records = completed
        .provider_call_records
        .as_ref()
        .expect("turn:completed 必须携带 provider_call_records（R5 既有语义）");
    assert_eq!(completed_records.len(), 3, "三跳轮应留下 3 条 per-call 记录");
    for (index, record) in completed_records.iter().enumerate() {
        assert_eq!(
            record.input_tokens,
            Some(WAVE15_HOP_INPUTS[index]),
            "第 {index} 条 per-call 记录的 input_tokens 必须是该次调用自身值"
        );
        assert_eq!(
            record.output_tokens,
            Some(WAVE15_HOP_OUTPUTS[index]),
            "第 {index} 条 per-call 记录的 output_tokens 必须是该次调用自身值"
        );
    }

    // ---- R2 / T6：持久化 timeline 每条 call_model 为自身值，聚合只落 checkpoint_persist ----
    let model_entries: Vec<_> = trace
        .trace_timeline
        .iter()
        .filter(|entry| entry.kind.as_str() == "call_model")
        .collect();
    assert_eq!(
        model_entries.len(),
        3,
        "三跳轮持久化 timeline 必须含 3 条 call_model 条目"
    );
    for (index, entry) in model_entries.iter().enumerate() {
        assert_eq!(
            entry.input_tokens,
            Some(WAVE15_HOP_INPUTS[index]),
            "第 {index} 条 call_model 的 input_tokens 必须是其自身调用值（R2 / RC2）"
        );
        assert_eq!(
            entry.output_tokens,
            Some(WAVE15_HOP_OUTPUTS[index]),
            "第 {index} 条 call_model 的 output_tokens 必须是其自身调用值（R2 / RC2）"
        );
        assert!(
            entry.turn_duration_ms.is_some_and(|value| value > 0),
            "第 {index} 条 call_model 必须携带自身 turn_duration_ms（R2）"
        );
    }
    assert_ne!(
        model_entries[2].input_tokens,
        Some(WAVE15_AGGREGATE_INPUT),
        "末条 call_model 严禁被整轮聚合覆盖（RC2）"
    );

    let checkpoint = trace
        .trace_timeline
        .iter()
        .find(|entry| entry.kind.as_str() == "checkpoint_persist")
        .expect("completed 轮必须存在 checkpoint_persist 条目承载整轮聚合");
    assert_eq!(checkpoint.input_tokens, Some(WAVE15_AGGREGATE_INPUT));
    assert_eq!(checkpoint.output_tokens, Some(WAVE15_AGGREGATE_OUTPUT));

    let _ = server.finish();
}

/// 2026-11-27 修订：整批 followup（N > 1）的 transport 随 `supports_streaming()` 对齐 `stream` / `buffered`。
#[test]
fn batch_followup_transport_matches_streaming_capability() {
    let mut streaming_selection = d2_batch_provider_selection("http://127.0.0.1:9/v1".to_string());
    streaming_selection.capabilities.supports_streaming = true;
    let streaming_provider = ProviderManager::new(streaming_selection);

    let mut buffered_selection = d2_batch_provider_selection("http://127.0.0.1:9/v1".to_string());
    buffered_selection.capabilities.supports_streaming = false;
    let buffered_provider = ProviderManager::new(buffered_selection);

    assert_eq!(crate::agent::turn_flow::batch_followup_transport_for(&streaming_provider), crate::agent::otel::LLM_REQUEST_TRANSPORT_STREAM);
    assert_eq!(crate::agent::turn_flow::batch_followup_transport_for(&buffered_provider), crate::agent::otel::LLM_REQUEST_TRANSPORT_BUFFERED);

    let stream_attributes = crate::agent::otel::llm_request_shape_attributes(
        crate::agent::turn_flow::LlmRequestMode::ToolFollowup.as_str(),
        2,
        true,
        crate::agent::turn_flow::batch_followup_transport_for(&streaming_provider),
    );
    assert_eq!(stream_attributes.len(), 4, "四键同生同灭：{stream_attributes:?}");
    assert_eq!(stream_attributes[3], ("llm.request.transport".to_string(), crate::agent::otel::AttrValue::Str("stream".to_string())));
}

/// D3b ①：流式决策一次返回 2 个 `tool_calls` ⇒ **两个工具都执行**（两份工具结果、两条 hop），
/// 且批后**一次** followup 的请求体是「1 条 assistant（含全部 tool_calls）+ 2 条 `role=tool`」。
#[test]
fn start_turn_stream_executes_batch_of_tool_calls_and_backfills_one_assistant_plus_n_tool_messages() {
    let final_text = "流式批内两个工具都已执行完成。";
    let server = MockHttpServer::start(vec![
        sse_decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ]),
        // N>1 且 supports_streaming=true 的批后 followup 走真流式 SSE ⇒ 该响应是 SSE 流。
        sse_completion(final_text),
    ]);
    let executed: Arc<Mutex<Vec<ToolCall>>> = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(RecordingToolExecutor {
            calls: Arc::clone(&executed),
        }),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-stream-batch".to_string(),
        TurnInput {
            message: "先看目录再读配置。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-batch-tool-calls".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );
    let request_bodies = server.finish();

    // ① 两个调用都执行，且顺序 = 上游顺序。
    let recorded = executed.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        2,
        "批内两个调用都必须执行，实际 {recorded:?}"
    );
    assert_eq!(recorded[0].name, "workspace_list_files");
    assert_eq!(recorded[1].name, "workspace_read_file");

    // ② 两份工具结果 ⇒ 两条顶层工具活动；逐调用一条 hop/工具事件（per-call 语义不放宽）。
    {
        let events = sink.events.borrow();
        let completed = events
            .iter()
            .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
            .expect("流式批执行必须收口到 turn:completed");
        let activities = completed
            .tool_activities
            .as_ref()
            .expect("turn:completed 必须携带工具活动");
        assert_eq!(activities.len(), 2, "两份工具结果 ⇒ 两条工具活动");
        assert_eq!(activities[0].name, "List");
        assert_eq!(activities[1].name, "Read");
        let per_call_tool_ends = events
            .iter()
            .filter(|(name, payload)| {
                name == "turn:tool" && payload.phase.as_deref() == Some("tool_result_integrating")
            })
            .count();
        assert_eq!(
            per_call_tool_ends, 2,
            "逐调用一条 hop/工具事件（批不吞掉第二个调用的事件）"
        );
    }

    // ③ 批后只有**一次** followup（初始决策 1 + 批后 1 = 2），形状为 1 assistant + N tool。
    assert_eq!(
        request_bodies.len(),
        2,
        "批执行后应只发一次 followup，实际请求数 {}",
        request_bodies.len()
    );
    let followup: serde_json::Value =
        serde_json::from_str(&request_bodies[1]).expect("followup 请求体必须是 JSON");
    let messages = followup["messages"]
        .as_array()
        .expect("followup 请求体必须带 messages 数组");
    let assistant_with_tool_calls: Vec<&serde_json::Value> = messages
        .iter()
        .filter(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .collect();
    assert_eq!(
        assistant_with_tool_calls.len(),
        1,
        "回填必须恰为一条 assistant 消息（携带全部 tool_calls），实际 messages={messages:?}"
    );
    let assistant_tool_calls = assistant_with_tool_calls[0]["tool_calls"]
        .as_array()
        .expect("assistant 消息的 tool_calls 必须是数组");
    assert_eq!(
        assistant_tool_calls.len(),
        2,
        "assistant 消息必须携带批内全部 2 个 tool_calls，实际 {assistant_tool_calls:?}"
    );
    let tool_messages: Vec<&serde_json::Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(
        tool_messages.len(),
        2,
        "N 个结果必须各占一条 role=tool 消息，实际 messages={messages:?}"
    );
    assert_eq!(tool_messages[0]["tool_call_id"], "call_workspace_list_files");
    assert_eq!(tool_messages[1]["tool_call_id"], "call_workspace_read_file");
}

/// D3b ③：流式批内出现 Ask（`ToolKind::Interactive`）⇒ 执行到 Ask 即悬挂，**剩余调用不执行**。
#[test]
fn start_turn_stream_stops_batch_at_interactive_ask_and_leaves_remaining_calls_unexecuted() {
    let server = MockHttpServer::start(vec![sse_decision_tool_calls_batch(&[
        ("workspace_list_files", json!({"path": ".", "limit": 40})),
        ("ask_user", json!({"question": "继续吗？"})),
        ("workspace_read_file", json!({"path": "tauri.conf.json"})),
    ])]);
    let executed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(AskPendingToolExecutor {
            executed: Arc::clone(&executed),
        }),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-stream-batch-ask".to_string(),
        TurnInput {
            message: "先看目录，再问我，最后读配置。".to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: None,
            session_id: Some("stream-batch-ask-terminator".to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: None,
            plan_execution_approval: None,
        },
    );
    let request_bodies = server.finish();

    // Ask 之后的第三个调用**不得**执行：执行次数恰为 2（List + ask_user）。
    let recorded = executed.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["workspace_list_files".to_string(), "ask_user".to_string()],
        "批必须在 Ask 处终止，剩余调用不得执行"
    );
    assert!(
        !recorded.iter().any(|name| name == "workspace_read_file"),
        "Ask 之后的调用绝不允许执行，实际 {recorded:?}"
    );

    // 挂起（既非完成也非失败），且没有发出 followup 请求。
    {
        let events = sink.events.borrow();
        let event_names = || {
            events
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        };
        assert!(
            events.iter().any(|(name, payload)| {
                name == "turn:suspended" && payload.phase.as_deref() == Some(SUSPENDED_TURN_PHASE)
            }),
            "流式批到 Ask 必须悬挂，实际事件 {:?}",
            event_names()
        );
        assert!(
            !events.iter().any(|(name, _)| name == "turn:completed"),
            "Ask 挂起后不得 emit turn:completed：{:?}",
            event_names()
        );
        assert!(
            !events.iter().any(|(name, _)| name == "turn:failed"),
            "Ask 挂起后不得 emit turn:failed：{:?}",
            event_names()
        );
    }
    assert_eq!(
        request_bodies.len(),
        1,
        "Ask 挂起后不得再发 followup，实际请求数 {}",
        request_bodies.len()
    );
}

/// D4 ①（流式主路径）：开关**开** + 2 个并发安全调用 ⇒ 都执行、并发确实发生、回填保序。
#[test]
fn start_turn_stream_parallel_tools_executes_concurrent_safe_segment_concurrently() {
    let _flag = with_parallel_tools(true);
    let final_text = "流式批内两个工具都已执行完成。";
    let server = MockHttpServer::start(vec![
        sse_decision_tool_calls_batch(&[
            ("workspace_list_files", json!({"path": ".", "limit": 40})),
            ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ]),
        sse_completion(final_text),
    ]);
    let probe = ConcurrencyProbeToolExecutor::new(2, PARALLEL_PROBE_RENDEZVOUS_BUDGET);
    let observed = ConcurrencyProbeToolExecutor {
        entries: Arc::clone(&probe.entries),
        active: Arc::clone(&probe.active),
        peak: Arc::clone(&probe.peak),
        expected_peak: probe.expected_peak,
        wait_budget: probe.wait_budget,
        rendezvous: Arc::clone(&probe.rendezvous),
    };
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(observed),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-stream-parallel".to_string(),
        parallel_batch_turn_input("先看目录再读配置。", "stream-parallel-tools"),
    );
    let request_bodies = server.finish();

    assert_eq!(
        probe.executed_names(),
        vec![
            "workspace_list_files".to_string(),
            "workspace_read_file".to_string()
        ]
    );
    assert!(
        probe.peak() >= 2,
        "流式路径的并发段也必须真的重叠执行，实测峰值 {}",
        probe.peak()
    );
    assert_eq!(request_bodies.len(), 2, "批后只发一次 followup");
    assert_eq!(
        followup_tool_call_ids(&request_bodies[1]),
        vec![
            "call_workspace_list_files".to_string(),
            "call_workspace_read_file".to_string()
        ]
    );
    // 结果与调用一一对应（并发保序回填）。
    let tool_messages = followup_tool_messages(&request_bodies[1]);
    assert!(
        tool_messages[0].1.contains("workspace_list_files")
            && tool_messages[1].1.contains("workspace_read_file"),
        "并发段的结果必须按原序对回各自调用，实际 {tool_messages:?}"
    );
    // per-call 语义不丢：逐调用一条工具事件（批不吞掉第二个调用的事件）。
    let events = sink.events.borrow();
    let per_call_tool_ends = events
        .iter()
        .filter(|(name, payload)| {
            name == "turn:tool" && payload.phase.as_deref() == Some("tool_result_integrating")
        })
        .count();
    assert_eq!(per_call_tool_ends, 2);
    let completed = events
        .iter()
        .find_map(|(name, payload)| (name == "turn:completed").then_some(payload.clone()))
        .expect("流式并发批执行必须收口到 turn:completed");
    assert_eq!(
        completed
            .tool_activities
            .as_ref()
            .map(|activities| activities.len()),
        Some(2)
    );
}

/// D4 ④（流式主路径）：开关**开** + 批内含 Ask ⇒ Ask **不进并发段**（独占执行、在途并发恒 1），
/// 且仍是批终止符（其后调用不执行、本轮悬挂、不发 followup）。
#[test]
fn start_turn_stream_parallel_tools_keeps_ask_out_of_parallel_segment_and_still_terminates_batch() {
    let _flag = with_parallel_tools(true);
    let server = MockHttpServer::start(vec![sse_decision_tool_calls_batch(&[
        ("workspace_list_files", json!({"path": ".", "limit": 40})),
        ("workspace_read_file", json!({"path": "tauri.conf.json"})),
        ("ask_user", json!({"question": "继续吗？"})),
    ])]);
    let probe = ConcurrencyProbeToolExecutor::new(2, PARALLEL_PROBE_RENDEZVOUS_BUDGET);
    let observed = ConcurrencyProbeToolExecutor {
        entries: Arc::clone(&probe.entries),
        active: Arc::clone(&probe.active),
        peak: Arc::clone(&probe.peak),
        expected_peak: probe.expected_peak,
        wait_budget: probe.wait_budget,
        rendezvous: Arc::clone(&probe.rendezvous),
    };
    let mut runtime = build_runtime_for_test_with_tool_executor(
        test_provider_selection(server.base_url.clone()),
        Box::new(observed),
    );
    let sink = RecordingTurnEventSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-stream-parallel-ask".to_string(),
        parallel_batch_turn_input(
            "先看目录、再读配置，最后问我。",
            "stream-parallel-ask",
        ),
    );
    let request_bodies = server.finish();

    assert_eq!(
        probe.executed_names(),
        vec![
            "ask_user".to_string(),
            "workspace_list_files".to_string(),
            "workspace_read_file".to_string()
        ]
    );
    // 安全段确实并发（List + Read），Ask 独占。
    assert!(
        probe.peak() >= 2,
        "安全段必须并发执行，实测峰值 {}",
        probe.peak()
    );
    assert_eq!(
        probe.entry_concurrency_of("ask_user"),
        vec![1],
        "交互类工具（批终止符）绝不进并发段"
    );
    let events = sink.events.borrow();
    assert!(
        events.iter().any(|(name, payload)| {
            name == "turn:suspended" && payload.phase.as_deref() == Some(SUSPENDED_TURN_PHASE)
        }),
        "批到 Ask 必须悬挂"
    );
    assert!(!events.iter().any(|(name, _)| name == "turn:completed"));
    assert!(!events.iter().any(|(name, _)| name == "turn:failed"));
    drop(events);
    assert_eq!(
        request_bodies.len(),
        1,
        "Ask 挂起后不得再发 followup，实际请求数 {}",
        request_bodies.len()
    );
}
