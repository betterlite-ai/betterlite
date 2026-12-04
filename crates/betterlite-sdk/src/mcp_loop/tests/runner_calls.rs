#[test]
fn runner_loop_executes_the_tool_and_returns_the_follow_up() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![]),
        );
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&answer), "done");
        let calls = target.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|request| skipped(request, false)));
        assert!(request_has_text(&calls[1], "called search"));
        assert_eq!(
            server
                .methods()
                .iter()
                .filter(|method| *method == "tools/list")
                .count(),
            1
        );
        let calls_made: Vec<_> = server
            .requests()
            .into_iter()
            .filter(|recorded| recorded.method.as_deref() == Some("tools/call"))
            .collect();
        assert_eq!(calls_made.len(), 1);
        assert_eq!(calls_made[0].tool.as_deref(), Some("search"));
        assert_eq!(calls_made[0].arguments, object(r#"{"q": "x"}"#));
    });
}

#[test]
fn runner_loop_serves_two_calls_in_a_row() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let first = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let second = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![]),
        );
        let CallOutcome::Response(first_answer) = runner.run(&call, &first, true).await.unwrap()
        else {
            panic!("a completion arrives");
        };
        let CallOutcome::Response(second_answer) = runner.run(&call, &second, true).await.unwrap()
        else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&first_answer), "done");
        assert_eq!(content_of(&second_answer), "done");
        assert_eq!(
            server
                .methods()
                .iter()
                .filter(|method| *method == "tools/call")
                .count(),
            2
        );
    });
}

#[test]
fn runner_loop_serves_concurrent_calls() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let first = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let second = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![]),
        );
        let (left, right) = tokio::join!(
            runner.run(&call, &first, true),
            runner.run(&call, &second, true),
        );
        let CallOutcome::Response(left_answer) = left.unwrap() else {
            panic!("a completion arrives");
        };
        let CallOutcome::Response(right_answer) = right.unwrap() else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&left_answer), "done");
        assert_eq!(content_of(&right_answer), "done");
        assert_eq!(
            server
                .methods()
                .iter()
                .filter(|method| *method == "tools/call")
                .count(),
            2
        );
    });
}

#[test]
fn runner_loop_sends_the_request_mcp_auth_header() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let secret_fields = object(r#"{"raw_headers": {"x-mcp-auth": "req-token"}}"#);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![("secret_fields", secret_fields)]),
        );
        drop(runner.run(&call, &target, true).await.unwrap());
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(
            recorded
                .iter()
                .all(|request| request.authorization.as_deref() == Some("Bearer req-token"))
        );
    });
}

#[test]
fn runner_skip_marks_a_metadata_reply() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&answer), "hi");
        let fields = provider_fields(&answer).expect("the metadata is attached");
        let Some(Json::List(listed)) = support::field(fields, "mcp_list_tools") else {
            panic!("the offered tools are recorded");
        };
        assert_eq!(listed.len(), 1);
        let function =
            support::field(&listed[0], "function").expect("the tool is an OpenAI function");
        assert_eq!(
            support::field(function, "name"),
            Some(&Json::Text("fake-search".to_owned()))
        );
        let calls = target.calls();
        assert_eq!(calls.len(), 1);
        assert!(skipped(&calls[0], false));
        assert!(server.methods().iter().any(|method| method == "tools/list"));
        assert!(!server.methods().iter().any(|method| method == "tools/call"));
    });
}

#[test]
fn runner_stream_follow_up_is_a_chat_stream() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(stream_reply(vec![
                stream_chunk(&stream_tool_calls("fake-search"), None),
                stream_chunk(&empty_delta(), Some("tool_calls")),
            ])),
            Ok(stream_reply(vec![stream_chunk(
                &stream_content("done"),
                Some("stop"),
            )])),
        ]);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            true,
            kwargs(vec![]),
        );
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::ChatStream(stream) = outcome else {
            panic!("a stream arrives");
        };
        let Json::List(chunks) = stream.model_response else {
            panic!("the stream carries chunks");
        };
        let encoded = serde_json::to_string(&chunks).expect("the chunks serialize");
        assert!(encoded.contains("mcp_list_tools"));
        assert!(encoded.contains("mcp_call_results"));
        assert!(encoded.contains("done"));
        let calls = target.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|request| skipped(request, true)));
        assert!(request_has_text(&calls[1], "called search"));
        assert_eq!(
            server
                .methods()
                .iter()
                .filter(|method| *method == "tools/call")
                .count(),
            1
        );
    });
}

#[test]
fn runner_stream_metadata_attaches_to_the_final_chunk() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(stream_reply(vec![stream_chunk(
            &stream_content("hi"),
            Some("stop"),
        )]))]);
        let call = prepared(Some(vec![tool("fake", None)]), true, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::ChatStream(stream) = outcome else {
            panic!("a stream arrives");
        };
        let Json::List(chunks) = stream.model_response else {
            panic!("the stream carries chunks");
        };
        let encoded = serde_json::to_string(&chunks).expect("the chunks serialize");
        assert!(encoded.contains("mcp_list_tools"));
        let final_chunk = chunks.last().expect("the stream has chunks");
        let Some(Json::List(choices)) = support::field(final_chunk, "choices") else {
            panic!("the final chunk carries choices");
        };
        let delta = support::field(&choices[0], "delta").expect("the choice carries a delta");
        let fields =
            support::field(delta, "provider_specific_fields").expect("the metadata is attached");
        assert!(support::field(fields, "mcp_list_tools").is_some());
    });
}

#[test]
fn runner_plain_call_without_mcp_tools() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(None, false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&answer), "hi");
        let calls = target.calls();
        assert_eq!(calls.len(), 1);
        assert!(skipped(&calls[0], false));
        assert!(provider_fields(&answer).is_none());
        assert!(server.methods().is_empty());
    });
}

#[tokio::test]
async fn runner_plain_keeps_request_parameters_and_prepared_kwargs() {
    let temperature = number(0.3);
    let prepared_top_p = number(0.9);
    let request_top_p = number(0.1);
    let request = kwargs(vec![
        ("model", Json::Text("other".to_owned())),
        ("messages", Json::List(Vec::new())),
        ("stream", Json::Bool(true)),
        ("temperature", temperature.clone()),
        ("top_p", request_top_p),
    ]);
    let call = prepared(None, false, kwargs(vec![("top_p", prepared_top_p.clone())]));
    let enriched = enrich_prepared(PreparedCompletion::McpLoop(call), &request);
    let PreparedCompletion::McpLoop(mcp_call) = enriched else {
        panic!("the MCP loop call survives");
    };
    assert!(mcp_call.stream);
    assert_eq!(mcp_call.kwargs.get("temperature"), Some(&temperature));
    assert_eq!(mcp_call.kwargs.get("top_p"), Some(&prepared_top_p));
    assert!(!mcp_call.kwargs.contains_key("model"));
    assert!(!mcp_call.kwargs.contains_key("messages"));
    assert!(!mcp_call.kwargs.contains_key("stream"));
}

#[tokio::test]
async fn runner_plain_leaves_other_calls_alone() {
    let request = kwargs(vec![("stream", Json::Bool(true))]);
    let call = prepared(None, false, kwargs(vec![]));
    let enriched = enrich_prepared(PreparedCompletion::Dispatch(call), &request);
    assert!(matches!(enriched, PreparedCompletion::Dispatch(_)));
}

#[test]
fn runner_plain_denies_an_authenticated_unknown_server() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![]);
        let auth = object(r#"{"api_key": "k"}"#);
        let call = prepared(
            Some(vec![tool("missing", None)]),
            false,
            kwargs(vec![("user_api_key_auth", auth)]),
        );
        let error = runner.run(&call, &target, true).await.unwrap_err();
        let CompletionCallError::Dispatch(DispatchError::Rejected {
            status,
            error_type,
            code,
            message,
            ..
        }) = error
        else {
            panic!("the denial is a rejected dispatch");
        };
        assert_eq!(status, 403);
        assert_eq!(error_type, "permission_error");
        assert_eq!(code, "403");
        assert!(message.contains("missing"));
    });
}

#[test]
fn runner_plain_unauthenticated_unknown_server_lists_nothing() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("missing", None)]), false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert_eq!(content_of(&answer), "hi");
        assert!(provider_fields(&answer).is_none());
        assert!(server.methods().is_empty());
    });
}

#[test]
fn runner_plain_allowed_tools_keep_their_names() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let mut entry = settings(&server.url(), None);
        entry.allowed_tools = Some(vec!["search".to_owned()]);
        let runner = runner(entry, runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        let fields = provider_fields(&answer).expect("the metadata is attached");
        let Some(Json::List(listed)) = support::field(fields, "mcp_list_tools") else {
            panic!("the allowed tool is offered");
        };
        assert_eq!(listed.len(), 1);
    });
}

#[test]
fn runner_plain_disallowed_tools_are_dropped() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let mut entry = settings(&server.url(), None);
        entry.disallowed_tools = Some(vec!["search".to_owned()]);
        let runner = runner(entry, runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert!(provider_fields(&answer).is_none());
    });
}

#[test]
fn runner_plain_matches_server_names_without_case() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("FAKE", None)]), false, kwargs(vec![]));
        let outcome = runner.run(&call, &target, true).await.unwrap();
        let CallOutcome::Response(answer) = outcome else {
            panic!("a completion arrives");
        };
        assert!(provider_fields(&answer).is_some());
    });
}

#[tokio::test]
async fn runner_plain_reports_no_database() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    assert!(!McpToolListing::has_database(&service));
    assert!(!ToolsetCatalog::has_database(&service));
}

#[test]
fn runner_plain_rejects_bad_server_settings() {
    let runtime = support::test_runtime();
    assert!(matches!(
        attempt(runtime.handle(), r#"{"url": ""}"#),
        Err(McpLoopSetupError::MissingUrl { .. })
    ));
    assert!(matches!(
        attempt(
            runtime.handle(),
            r#"{"url": "http://127.0.0.1:1/mcp", "transport": "stdio"}"#
        ),
        Err(McpLoopSetupError::Unsupported {
            feature: "transport",
            ..
        })
    ));
    assert!(matches!(
        attempt(
            runtime.handle(),
            r#"{"url": "http://127.0.0.1:1/mcp", "auth_type": "aws_sigv4"}"#
        ),
        Err(McpLoopSetupError::Unsupported {
            feature: "auth_type",
            ..
        })
    ));
    assert!(matches!(
        attempt(
            runtime.handle(),
            r#"{"url": "http://127.0.0.1:1/mcp", "protocol_version": "1999-01-01"}"#
        ),
        Err(McpLoopSetupError::Invalid {
            feature: "protocol_version",
            ..
        })
    ));
    assert!(matches!(
        attempt(
            runtime.handle(),
            r#"{"url": "http://127.0.0.1:1/mcp", "timeout": -1}"#
        ),
        Err(McpLoopSetupError::Invalid {
            feature: "timeout",
            ..
        })
    ));
    drop(attempt(runtime.handle(),
        r#"{"url": "http://127.0.0.1:1/mcp", "transport": "sse", "timeout": 2.5, "protocol_version": "2025-06-18"}"#,
    )
    .expect("a reachable set of settings builds"));
}
