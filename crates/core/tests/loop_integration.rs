use std::fs;
use std::sync::Arc;
use std::time::Duration;

use openo1_core::ChatCompletionsClient;
use openo1_core::ModelClient;
use openo1_core::ModelRequest;
use openo1_core::ModelResponse;
use openo1_core::ProviderConfig;
use openo1_core::ResponsesApiClient;
use openo1_core::ScriptedMockModelClient;
use openo1_core::Session;
use openo1_core::SessionConfig;
use openo1_core::WireApi;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::EventMsg;
use openo1_protocol::Op;
use openo1_protocol::ResponseItem;
use openo1_protocol::ReviewDecision;
use openo1_protocol::Role;
use openo1_protocol::SandboxPolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::TurnAbortReason;
use openo1_protocol::UserInputItem;
use openo1_tools::ApplyPatchMode;
use openo1_tools::ToolSpec;
use openo1_tools::build_default_registry;
use serde_json::Value;
use serde_json::json;
use tempfile::tempdir;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn multi_step_coding_loop_end_to_end() {
    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("lib.txt"), "version = 1\n").unwrap();

    let mock = Arc::new(ScriptedMockModelClient::new());

    // Turn 1: parallel list_dir + read_file
    mock.push_response(ModelResponse {
        items: vec![
            ResponseItem::FunctionCall {
                call_id: "c_list".into(),
                name: "list_dir".into(),
                arguments: json!({"dir_path": "."}).to_string(),
            },
            ResponseItem::FunctionCall {
                call_id: "c_read".into(),
                name: "read_file".into(),
                arguments: json!({"file_path": "lib.txt"}).to_string(),
            },
        ],
        usage: TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            cached_input_tokens: 0,
            total_tokens: 120,
        },
    })
    .await;

    // Turn 2: update_plan + apply_patch (Freeform)
    mock.push_response(ModelResponse {
        items: vec![
            ResponseItem::FunctionCall {
                call_id: "c_plan".into(),
                name: "update_plan".into(),
                arguments: json!({
                    "explanation": "Update version",
                    "plan": [
                        {"step": "Inspect files", "status": "completed"},
                        {"step": "Patch lib.txt", "status": "in_progress"},
                        {"step": "Verify with shell", "status": "pending"}
                    ]
                })
                .to_string(),
            },
            ResponseItem::CustomToolCall {
                call_id: "c_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: lib.txt\n@@\n-version = 1\n+version = 2\n*** End Patch".into(),
            },
        ],
        usage: TokenUsage {
            input_tokens: 150,
            output_tokens: 40,
            cached_input_tokens: 50,
            total_tokens: 190,
        },
    })
    .await;

    // Turn 3: exec_command verify
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: "c_exec".into(),
            name: "exec_command".into(),
            arguments: json!({"cmd": "dir"}).to_string(),
        }],
        usage: TokenUsage {
            input_tokens: 180,
            output_tokens: 15,
            cached_input_tokens: 100,
            total_tokens: 195,
        },
    })
    .await;

    // Turn 4: final answer
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(
            Role::Assistant,
            "Updated lib.txt to version = 2 and verified workspace.",
        )],
        usage: TokenUsage {
            input_tokens: 200,
            output_tokens: 25,
            cached_input_tokens: 150,
            total_tokens: 225,
        },
    })
    .await;

    let mut cfg = SessionConfig::new(root.clone(), "mock-codex");
    cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = Session::spawn(cfg, mock.clone(), None);

    handle
        .submit(Op::UserTurn {
            items: vec![UserInputItem::text("Bump version in lib.txt to 2")],
            cwd: root.clone(),
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    let mut saw_plan = false;
    let mut final_msg = None;
    let mut final_usage = None;
    let mut final_calls = 0;

    while let Some(evt) = handle.next_event().await {
        match evt.msg {
            EventMsg::PlanUpdate(_) => saw_plan = true,
            EventMsg::TurnComplete {
                last_agent_message,
                usage,
                tool_calls_count,
                ..
            } => {
                final_msg = last_agent_message;
                final_usage = Some(usage);
                final_calls = tool_calls_count;
                break;
            }
            EventMsg::TurnAborted { reason, .. } => {
                panic!("unexpected TurnAborted: {reason:?}");
            }
            _ => {}
        }
    }

    assert!(saw_plan);
    assert_eq!(
        final_msg.as_deref(),
        Some("Updated lib.txt to version = 2 and verified workspace.")
    );
    assert_eq!(final_calls, 5);
    assert_eq!(final_usage.unwrap().total_tokens, 730);
    assert_eq!(
        fs::read_to_string(root.join("lib.txt")).unwrap(),
        "version = 2\n"
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_pause_and_resume_over_submission_and_event_channels() {
    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("target.txt"), "before\n").unwrap();

    let mock = Arc::new(ScriptedMockModelClient::new());
    let patch_text =
        "*** Begin Patch\n*** Update File: target.txt\n@@\n-before\n+after\n*** End Patch";

    // Turn 1: requests patch -> user denies -> model responds denied
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::CustomToolCall {
            call_id: "call_deny".into(),
            name: "apply_patch".into(),
            input: patch_text.into(),
        }],
        usage: TokenUsage::default(),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(
            Role::Assistant,
            "Patch was denied, nothing changed.",
        )],
        usage: TokenUsage::default(),
    })
    .await;

    // Turn 2: requests patch -> user approves -> model finishes
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::CustomToolCall {
            call_id: "call_ok".into(),
            name: "apply_patch".into(),
            input: patch_text.into(),
        }],
        usage: TokenUsage::default(),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "Patch applied.")],
        usage: TokenUsage::default(),
    })
    .await;

    let mut cfg = SessionConfig::new(root.clone(), "mock-codex");
    cfg.approval_policy = ApprovalPolicy::UnlessTrusted;
    cfg.sandbox_policy = SandboxPolicy::WorkspaceWrite {
        writable_roots: vec![],
        network_access: false,
    };
    let mut handle = Session::spawn(cfg, mock.clone(), None);

    // 1. Denied flow
    handle
        .submit(Op::UserTurn {
            items: vec![UserInputItem::text("Try edit 1")],
            cwd: root.clone(),
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    loop {
        let evt = handle.next_event().await.unwrap();
        match evt.msg {
            EventMsg::ApprovalRequested {
                approval_id,
                call_id,
                ..
            } => {
                assert!(!approval_id.is_empty());
                handle
                    .submit(Op::ExecApproval {
                        approval_id,
                        call_id,
                        decision: ReviewDecision::Denied,
                    })
                    .unwrap();
            }
            EventMsg::TurnComplete {
                last_agent_message, ..
            } => {
                assert_eq!(
                    last_agent_message.as_deref(),
                    Some("Patch was denied, nothing changed.")
                );
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        fs::read_to_string(root.join("target.txt")).unwrap(),
        "before\n"
    );

    // 2. Approved flow
    handle
        .submit(Op::UserTurn {
            items: vec![UserInputItem::text("Try edit 2")],
            cwd: root.clone(),
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    loop {
        let evt = handle.next_event().await.unwrap();
        match evt.msg {
            EventMsg::ApprovalRequested {
                approval_id,
                call_id,
                ..
            } => {
                assert!(!approval_id.is_empty());
                handle
                    .submit(Op::ExecApproval {
                        approval_id,
                        call_id,
                        decision: ReviewDecision::Approved,
                    })
                    .unwrap();
            }
            EventMsg::TurnComplete {
                last_agent_message, ..
            } => {
                assert_eq!(last_agent_message.as_deref(), Some("Patch applied."));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        fs::read_to_string(root.join("target.txt")).unwrap(),
        "after\n"
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_mid_tool_and_followup_turn_succeeds() {
    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();

    let mock = Arc::new(ScriptedMockModelClient::new());
    let sleep_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 10"
    } else {
        "sleep 10"
    };
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: "slow_call".into(),
            name: "shell_command".into(),
            arguments: json!({"command": sleep_cmd, "timeout_ms": 15000}).to_string(),
        }],
        usage: TokenUsage::default(),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "Recovered cleanly.")],
        usage: TokenUsage::default(),
    })
    .await;

    let mut cfg = SessionConfig::new(root.clone(), "mock-codex");
    cfg.approval_policy = ApprovalPolicy::Never;
    let mut handle = Session::spawn(cfg, mock.clone(), None);

    handle
        .submit(Op::UserTurn {
            items: vec![UserInputItem::text("Run slow command")],
            cwd: root.clone(),
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    // Wait for ToolCallBegin, then send Interrupt immediately
    loop {
        let evt = handle.next_event().await.unwrap();
        match evt.msg {
            EventMsg::ToolCallBegin { .. } => {
                handle.submit(Op::Interrupt).unwrap();
            }
            EventMsg::TurnAborted { reason, .. } => {
                assert_eq!(reason, TurnAbortReason::Interrupted);
                break;
            }
            EventMsg::TurnComplete { .. } => panic!("expected TurnAborted"),
            _ => {}
        }
    }

    // Follow-up turn on the same session must succeed and retain paired history
    handle
        .submit(Op::UserTurn {
            items: vec![UserInputItem::text("Continue")],
            cwd: root.clone(),
            approval_policy: None,
            sandbox_policy: None,
            model: None,
            max_turns: None,
        })
        .unwrap();

    loop {
        let evt = handle.next_event().await.unwrap();
        if let EventMsg::TurnComplete {
            last_agent_message, ..
        } = evt.msg
        {
            assert_eq!(last_agent_message.as_deref(), Some("Recovered cleanly."));
            break;
        }
    }

    let recorded = mock.recorded_requests().await;
    assert_eq!(recorded.len(), 2);
    let second_input = &recorded[1].input;
    assert!(second_input.iter().any(|item| matches!(
        item,
        ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "slow_call"
    )));

    handle.shutdown().await.unwrap();
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut content_length = 0usize;
    let mut header_end = None;

    loop {
        let n = socket.read(&mut tmp).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let headers_str = String::from_utf8_lossy(&buf[..pos + 4]);
            for line in headers_str.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && buf.len() >= end + content_length
        {
            break;
        }
    }

    let end = header_end.unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[end..]).into_owned()
}

#[tokio::test]
async fn http_wire_adapters_responses_and_chat_completions_sse() {
    // 1. Mock Responses API SSE server
    let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resp_addr = resp_listener.local_addr().unwrap();

    let resp_server = tokio::spawn(async move {
        let (mut socket, _) = resp_listener.accept().await.unwrap();
        let body = read_http_request(&mut socket).await;
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["stream"], true);
        assert!(
            parsed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["type"] == "custom" && t["name"] == "apply_patch")
        );

        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo中文\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Hello中文\"}]}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"custom_tool_call\",\"call_id\":\"ct_1\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\\n*** End Patch\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":8,\"total_tokens\":20}}}\n\n",
            "data: [DONE]\n\n"
        );
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            sse.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        // Split right inside the 3-byte UTF-8 CJK character '中' to prove byte-buffered SSE framing
        let split_at = sse.find('中').unwrap() + 1;
        socket.write_all(&sse.as_bytes()[..split_at]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        socket.write_all(&sse.as_bytes()[split_at..]).await.unwrap();
    });

    let resp_client = ResponsesApiClient::new(ProviderConfig::new(
        format!("http://{resp_addr}/v1"),
        "test-key",
        "gpt-5.2-codex",
        WireApi::Responses,
    ))
    .unwrap();
    let specs: Vec<ToolSpec> = build_default_registry(ApplyPatchMode::Freeform).specs();
    let deltas = Arc::new(tokio::sync::Mutex::new(String::new()));
    let deltas_cb = deltas.clone();
    let out = resp_client
        .generate(
            ModelRequest {
                session_scope: None,
                model: "gpt-5.2-codex".into(),
                instructions: "be helpful".into(),
                input: vec![ResponseItem::message(Role::User, "hi")],
                tools: specs,
                parallel_tool_calls: true,
                max_output_tokens: Some(256),
                reasoning_effort: Some(openo1_protocol::ReasoningEffort::Medium),
                temperature: None,
                sampling_defaults: None,
            },
            Some(Arc::new(move |d| {
                if let Ok(mut guard) = deltas_cb.try_lock() {
                    guard.push_str(&d);
                }
            })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    resp_server.await.unwrap();

    assert_eq!(*deltas.lock().await, "Hello中文");
    assert_eq!(out.usage.total_tokens, 20);
    assert_eq!(out.items.len(), 2);
    assert!(matches!(
        &out.items[1],
        ResponseItem::CustomToolCall { call_id, name, .. } if call_id == "ct_1" && name == "apply_patch"
    ));

    // 2. Mock Chat Completions SSE server (DeepSeek dialect: split UTF-8 CJK + reasoning_content + cache hit)
    let chat_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chat_addr = chat_listener.local_addr().unwrap();

    let chat_server = tokio::spawn(async move {
        let (mut socket, _) = chat_listener.accept().await.unwrap();
        let body = read_http_request(&mut socket).await;
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["stream"], true);
        assert_eq!(parsed["messages"][0]["role"], "system");
        assert_eq!(parsed["reasoning_effort"], "high");
        assert!(parsed.get("max_completion_tokens").is_none());

        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"深度思考\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Checking \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"文件\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"file_path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"prompt_cache_hit_tokens\":8,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            sse.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        // Split right inside multi-byte CJK character '文'
        let split_at = sse.find('文').unwrap() + 2;
        socket.write_all(&sse.as_bytes()[..split_at]).await.unwrap();
        socket.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        socket.write_all(&sse.as_bytes()[split_at..]).await.unwrap();
    });

    let chat_client = ChatCompletionsClient::new(
        ProviderConfig::new(
            format!("http://{chat_addr}/v1"),
            "test-key",
            "deepseek-reasoner",
            WireApi::ChatCompletions,
        )
        .with_dialect(openo1_protocol::ProviderDialect::DeepSeek),
    )
    .unwrap();
    let chat_specs: Vec<ToolSpec> = build_default_registry(ApplyPatchMode::Function).specs();
    let reasoning_deltas = Arc::new(tokio::sync::Mutex::new(String::new()));
    let reasoning_cb = reasoning_deltas.clone();
    let chat_out = chat_client
        .generate_with_reasoning(
            ModelRequest {
                session_scope: None,
                model: "deepseek-reasoner".into(),
                instructions: "sys".into(),
                input: vec![ResponseItem::message(Role::User, "read a.txt")],
                tools: chat_specs,
                parallel_tool_calls: true,
                max_output_tokens: Some(512),
                reasoning_effort: Some(openo1_protocol::ReasoningEffort::High),
                temperature: Some(0.2),
                sampling_defaults: None,
            },
            None,
            Some(Arc::new(move |d| {
                if let Ok(mut guard) = reasoning_cb.try_lock() {
                    guard.push_str(&d);
                }
            })),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    chat_server.await.unwrap();

    assert_eq!(*reasoning_deltas.lock().await, "深度思考");
    assert_eq!(chat_out.usage.total_tokens, 15);
    assert_eq!(chat_out.usage.cached_input_tokens, 8);
    assert_eq!(chat_out.items[0].reasoning_text(), Some("深度思考"));
    assert_eq!(
        chat_out.items[1].message_text().as_deref(),
        Some("Checking 文件")
    );
    assert!(matches!(
        &chat_out.items[2],
        ResponseItem::FunctionCall { call_id, name, arguments }
            if call_id == "tc_1" && name == "read_file" && arguments == "{\"file_path\":\"a.txt\"}"
    ));

    // Suppress unused Duration warning if timeout not needed
    let _ = Duration::from_secs(1);
}

#[tokio::test]
async fn http_wire_adapters_public_reasoning_is_live_only() {
    // An array is an SSE transcript. An object is a complete JSON reply.
    async fn check(wire: WireApi, reply: Value, expected: &str) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body = read_http_request(&mut socket).await;
            assert!(!body.contains("encrypted_content"));
            let (mime, payload) = if let Some(events) = reply.as_array() {
                let mut data = events
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect::<String>();
                data.push_str("data: [DONE]\n\n");
                ("text/event-stream", data)
            } else {
                ("application/json", reply.to_string())
            };
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            socket.write_all(http.as_bytes()).await.unwrap();
        });
        let config = ProviderConfig::new(format!("http://{addr}/v1"), "local", "alias", wire);
        let client: Box<dyn ModelClient> = match wire {
            WireApi::Responses => Box::new(ResponsesApiClient::new(config).unwrap()),
            WireApi::ChatCompletions => Box::new(ChatCompletionsClient::new(config).unwrap()),
        };
        let display = Arc::new(std::sync::Mutex::new(String::new()));
        let updates = display.clone();
        let out = client
            .generate_with_reasoning(
                ModelRequest::new(
                    "alias",
                    "",
                    vec![ResponseItem::message(Role::User, "hi")],
                    vec![],
                ),
                None,
                Some(Arc::new(move |delta| {
                    updates.lock().unwrap().push_str(&delta)
                })),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(*display.lock().unwrap(), expected);
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].message_text().as_deref(), Some("正文"));
    }

    let reasoning = json!({
        "type":"reasoning", "encrypted_content":"ignored", "content":[{"text":"ignored"}],
        "summary":[
            {"type":"summary_text","text":"公开摘要"},
            {"type":"summary_text","text":"第二段"},
            {"type":"summary_text","text":"ignored","hidden":true},
            {"type":"reasoning_text","text":"ignored"}
        ]
    });
    let answer = json!({"type":"message","role":"assistant","content":[
        {"type":"output_text","text":"正文"},
        {"type":"reasoning_text","text":"ignored"}
    ]});
    let response = json!({"status":"completed","output":[reasoning,answer]});
    let completed = json!({"type":"response.completed","response":response});
    check(
        WireApi::Responses,
        json!([
            {"type":"response.reasoning.delta","delta":"ignored"},
            {"type":"response.reasoning_summary_text.delta","delta":"ignored","private":true},
            {"type":"response.reasoning_summary_text.delta","delta":"公开"},
            {"type":"response.reasoning_summary_text.done","text":"公开摘要"},
            {"type":"response.reasoning_summary_part.done","part":reasoning["summary"][0]},
            {"type":"response.output_item.done","item":reasoning},
            completed
        ]),
        "公开摘要\n第二段",
    )
    .await;
    check(WireApi::Responses, json!([completed]), "公开摘要\n第二段").await;
    check(
        WireApi::Responses,
        json!([{"type":"response.completed","response":response,"private":true}]),
        "",
    )
    .await;
    check(WireApi::Responses, response, "公开摘要\n第二段").await;

    let chat = json!({
        "role":"assistant","reasoning":"ignored","reasoning_content":"duplicate",
        "reasoning_details":[
            {"type":"reasoning.text","text":"duplicate","signature":"ignored"},
            {"type":"reasoning.summary","summary":"公开摘要"},
            {"type":"reasoning.summary","summary":"ignored","visibility":"private"},
            {"type":"reasoning.encrypted","data":"ignored"}
        ],
        "content":"正文"
    });
    check(
        WireApi::ChatCompletions,
        json!({"choices":[{"message":chat,"finish_reason":"stop"}]}),
        "公开摘要",
    )
    .await;
    check(
        WireApi::ChatCompletions,
        json!([
            {"choices":[{"delta":{"reasoning_content":"ignored"},"hidden":true}]},
            {"choices":[{"delta":{"reasoning_content":"ignored","reasoning_details":[
                {"type":"reasoning.encrypted","data":"ignored"}
            ]}}]},
            {"choices":[{"delta":{"reasoning_details":[
                {"type":"reasoning.text","text":"公开","signature":"ignored"}
            ]}}]},
            {"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"文本"}]}}]},
            {"choices":[{"delta":{"reasoning_content":"duplicate","content":"正文"},"finish_reason":"stop"}]}
        ]),
        "公开文本",
    ).await;
    check(
        WireApi::ChatCompletions,
        json!({"choices":[{"message":{
            "reasoning_details":[],"reasoning_content":"公开文本","content":"正文"
        },"finish_reason":"stop"}]}),
        "公开文本",
    )
    .await;
    check(
        WireApi::ChatCompletions,
        json!([
            {"choices":[{"delta":{"reasoning":"ignored","private":true}}]},
            {"choices":[{"delta":{"reasoning":{"text":"ignored"}}}]},
            {"choices":[{"delta":{"reasoning_content":"  ","reasoning":"第一段"}}]},
            {"choices":[{"delta":{"reasoning":"\n"}}]},
            {"choices":[{"delta":{"reasoning":"第二段","reasoning_content":"duplicate"}}]},
            {"choices":[{"delta":{"content":"正文"},"finish_reason":"stop"}]}
        ]),
        "第一段\n第二段",
    )
    .await;
    check(
        WireApi::ChatCompletions,
        json!({"choices":[{"message":{"reasoning":"公开文本","content":"正文"},"finish_reason":"stop"}]}),
        "公开文本",
    )
    .await;
}

#[tokio::test]
async fn turn_hook_appends_runtime_receipt_footer_to_model_visible_output() {
    use async_trait::async_trait;
    use openo1_core::ApprovalBroker;
    use openo1_core::ContextManager;
    use openo1_core::TurnHook;
    use openo1_core::TurnParams;
    use openo1_core::run_turn_with_hooks;
    use openo1_protocol::TruncationPolicy;
    use openo1_tools::SessionApprovals;
    use openo1_tools::ToolCall;
    use openo1_tools::ToolCallRuntime;
    use openo1_tools::ToolResult;
    use openo1_tools::ToolRouter;
    use tokio::sync::Mutex;
    use tokio::sync::mpsc;

    struct ReceiptFooterHook;
    #[async_trait]
    impl TurnHook for ReceiptFooterHook {
        async fn on_tool_result(
            &self,
            _step: usize,
            call: &ToolCall,
            _result: &ToolResult,
        ) -> Option<String> {
            Some(format!("[runtime_receipt_id: rcpt_{}]", call.call_id))
        }
    }

    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    fs::write(root.join("hello.txt"), "openo1\n").unwrap();

    let mock = Arc::new(ScriptedMockModelClient::new());
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: "r1".into(),
            name: "read_file".into(),
            arguments: json!({"file_path": "hello.txt"}).to_string(),
        }],
        usage: TokenUsage::default(),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "Observed receipt.")],
        usage: TokenUsage::default(),
    })
    .await;

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let registry = build_default_registry(ApplyPatchMode::Freeform);
    let runtime = ToolCallRuntime::new(Arc::new(ToolRouter::new(registry)));
    let outcome = run_turn_with_hooks(
        TurnParams {
            submission_id: "turn-hook-test".into(),
            items: vec![UserInputItem::text("read hello.txt")],
            cwd: root.clone(),
            workspace_root: root,
            role_tag: "worker".into(),
            scope_id: "worker-1".into(),
            model: "mock".into(),
            instructions: "test".into(),
            approval_policy: ApprovalPolicy::Never,
            sandbox_policy: SandboxPolicy::default(),
            truncation_policy: TruncationPolicy::default(),
            max_turns: Some(4),
            max_history_tokens: 100_000,
            max_output_tokens: None,
            reasoning_effort: None,
            temperature: None,
            sampling_defaults: None,
            model_client: mock.clone(),
            runtime,
            history: Arc::new(Mutex::new(ContextManager::new())),
            approvals: Arc::new(SessionApprovals::new()),
            approval_broker: Arc::new(ApprovalBroker::new()),
            plan_state: Arc::new(Mutex::new(None)),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            event_tx,
            cancel: CancellationToken::new(),
            emit_turn_lifecycle: true,
            emit_agent_messages: true,
        },
        vec![Arc::new(ReceiptFooterHook)],
    )
    .await;

    assert!(outcome.completed);
    let recorded = mock.recorded_requests().await;
    assert_eq!(recorded.len(), 2);
    let saw_footer = recorded[1].input.iter().any(|item| {
        matches!(
            item,
            ResponseItem::FunctionCallOutput { output, .. }
                if output.content.contains("[runtime_receipt_id: rcpt_r1]")
        )
    });
    assert!(saw_footer);
}
