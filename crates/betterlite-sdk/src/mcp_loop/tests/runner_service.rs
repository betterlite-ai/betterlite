#[test]
fn runner_failure_tool_text_reaches_the_follow_up() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::refusing().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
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
        assert!(request_has_text(&calls[1], "the tool refused"));
    });
}

#[test]
fn runner_failure_model_call_is_a_litellm_error() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(settings(&server.url(), None), runtime.handle());
        let failure = CallError::from(plain_error("provider down"));
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Err(failure.clone()),
        ]);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![]),
        );
        let error = runner.run(&call, &target, true).await.unwrap_err();
        let CompletionCallError::Call(reported) = error else {
            panic!("the provider failure surfaces unchanged");
        };
        assert_eq!(reported, failure);
    });
}

#[test]
fn runner_plain_sends_the_server_auth_value() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            settings(&server.url(), Some("configured")),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        drop(runner.run(&call, &target, true).await.unwrap());
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(
            recorded
                .iter()
                .all(|request| request.authorization.as_deref() == Some("Bearer configured"))
        );
    });
}

#[test]
fn runner_plain_reads_the_server_settings() {
    let default_entry = settings("http://127.0.0.1:1/mcp", None);
    let mut short_entry = settings("http://127.0.0.1:2/mcp", None);
    short_entry.timeout = Some(2.5_f64);
    let servers = resolve_servers(BTreeMap::from([
        ("default".to_owned(), default_entry),
        ("short".to_owned(), short_entry),
    ]))
    .expect("both servers resolve");
    assert_eq!(servers[0].timeout, Duration::from_secs(60));
    assert_eq!(
        servers[1].timeout,
        Duration::try_from_secs_f64(2.5).expect("2.5 seconds is a valid timeout")
    );
}

#[tokio::test]
async fn runner_plain_lists_registered_servers() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let registered = McpServerRegistry::registered_servers(&service);
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].fields.name, "fake");
    let names = ["fake".to_owned()];
    let request: AllowedServersRequest<'_, Json> = AllowedServersRequest {
        auth: None,
        permissions: None,
        servers: Some(&names),
    };
    let allowed = McpToolListing::allowed_servers(&service, &request)
        .await
        .expect("the allowed servers resolve");
    assert_eq!(allowed.len(), 1);
    assert_eq!(allowed[0].fields.name, "fake");
}

#[tokio::test]
async fn runner_plain_has_no_toolsets() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let toolset = ToolsetCatalog::toolset_by_name_cached(&service, "ts")
        .await
        .expect("the catalog never fails");
    assert!(toolset.is_none());
    let permissions =
        ToolsetPermissionSource::resolve_toolset_permissions(&service, &["ts".to_owned()])
            .await
            .expect("the permission source never fails");
    assert!(permissions.is_empty());
}

#[tokio::test]
async fn runner_plain_resolves_server_names() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let found = McpToolExecution::get_mcp_server_by_name(&service, "fake")
        .await
        .expect("the lookup never fails")
        .expect("the server is registered");
    assert_eq!(found.fields.name, "fake");
    let missing = McpToolExecution::get_mcp_server_by_name(&service, "other")
        .await
        .expect("the lookup never fails");
    assert!(missing.is_none());
    let from_tool = McpToolExecution::get_server_from_tool_name(&service, "fake-search")
        .await
        .expect("the lookup never fails")
        .expect("the tool name carries its server");
    assert_eq!(from_tool.fields.name, "fake");
    let unknown_tool = McpToolExecution::get_server_from_tool_name(&service, "other-search")
        .await
        .expect("the lookup never fails");
    assert!(unknown_tool.is_none());
    let display = McpToolExecution::resolve_display_name(&service, "fake-search", &found)
        .await
        .expect("the display name resolves");
    assert_eq!(display, "fake-search");
}

#[test]
fn runner_plain_stamps_logs_from_the_session_clock() {
    let servers = resolve_servers(BTreeMap::from([(
        "fake".to_owned(),
        settings("http://127.0.0.1:1/mcp", None),
    )]))
    .expect("the server resolves");
    let service = McpService::new(&transports(), servers, fixed_clock);
    let stamped = ExecutionLog::now(&service);
    let expected: DateTime<Utc> =
        DateTime::from_timestamp(fixed_clock(), 0).expect("the fixed clock is a valid timestamp");
    assert_eq!(stamped, expected);
    let call_id = ExecutionLog::new_call_id(&service);
    let parsed = Uuid::parse_str(&call_id).expect("the call id is a UUID");
    assert_eq!(parsed.to_string(), call_id);
}

#[test]
fn runner_plain_reads_text_tags() {
    assert_eq!(
        super::outcome::as_text(&Json::Text("tag".to_owned())),
        Some("tag")
    );
    assert_eq!(super::outcome::as_text(&Json::Bool(false)), None);
}

#[test]
fn runner_plain_prefers_the_authentication_token() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let mut entry = settings(&server.url(), Some("configured"));
        entry.authentication_token = Some(SecretString::from("token-secret"));
        let runner = runner(entry, runtime.handle());
        let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(completion("hi")))]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        drop(runner.run(&call, &target, true).await.unwrap());
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(
            recorded
                .iter()
                .all(|request| request.authorization.as_deref() == Some("Bearer token-secret"))
        );
    });
}

#[tokio::test]
async fn runner_plain_answers_to_the_config_key() {
    let mut entry = settings("http://127.0.0.1:1/mcp", None);
    entry.server_id = Some("pinned".to_owned());
    let servers =
        resolve_servers(BTreeMap::from([("fake".to_owned(), entry)])).expect("the server resolves");
    assert_eq!(
        servers[0].record.fields.server_name.as_deref(),
        Some("fake")
    );
    let per_server = BTreeMap::from([(
        "fake".to_owned(),
        BTreeMap::from([("authorization".to_owned(), SecretString::from("per-server"))]),
    )]);
    let chosen = server_auth_header(&servers[0].record, Some(&per_server), None);
    assert!(matches!(chosen, Some(ServerAuthHeader::PerServer(_))));
    let service = McpService::new(&transports(), servers, fixed_clock);
    let found = McpToolExecution::get_mcp_server_by_name(&service, "fake")
        .await
        .expect("the lookup never fails");
    assert!(found.is_some());
}

#[test]
fn runner_loop_forwards_declared_extra_headers() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let mut entry = settings(&server.url(), None);
        entry.extra_headers = Some(vec!["X-Tenant".to_owned()]);
        let runner = runner(entry, runtime.handle());
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let secret_fields =
            object(r#"{"raw_headers": {"x-tenant": "acme", "x-other": "private"}}"#);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![("secret_fields", secret_fields)]),
        );
        let outcome = runner
            .run(&call, &target, true)
            .await
            .expect("the loop answers");
        drop(outcome);
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|request| {
            request.headers.get("x-tenant").map(String::as_str) == Some("acme")
                && !request.headers.contains_key("x-other")
        }));
    });
}

fn caller_headers_settings(url: &str, auth_type: AuthType) -> McpServerSettings {
    let mut entry = settings(url, None);
    entry.auth_type = Some(auth_type);
    entry.extra_headers = Some(vec!["Authorization".to_owned(), "X-Tenant".to_owned()]);
    entry
}

#[test]
fn runner_loop_strips_the_caller_bearer_for_token_exchange() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            caller_headers_settings(&server.url(), AuthType::Oauth2TokenExchange),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let secret_fields =
            object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![("secret_fields", secret_fields)]),
        );
        drop(
            runner
                .run(&call, &target, true)
                .await
                .expect("the loop answers"),
        );
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|request| {
            !request.headers.contains_key("authorization")
                && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
        }));
    });
}

#[test]
fn runner_loop_strips_the_caller_bearer_for_oauth2() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            caller_headers_settings(&server.url(), AuthType::Oauth2),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let secret_fields =
            object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![("secret_fields", secret_fields)]),
        );
        drop(
            runner
                .run(&call, &target, true)
                .await
                .expect("the loop answers"),
        );
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|request| {
            !request.headers.contains_key("authorization")
                && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
        }));
    });
}

#[test]
fn runner_loop_forwards_the_caller_bearer_for_a_bearer_server() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let server = RawMcpServer::start().await;
        let runner = runner(
            caller_headers_settings(&server.url(), AuthType::BearerToken),
            runtime.handle(),
        );
        let target = ScriptedTarget::new(vec![
            Ok(CallOutcome::Response(tool_call("fake-search"))),
            Ok(CallOutcome::Response(completion("done"))),
        ]);
        let secret_fields =
            object(r#"{"raw_headers": {"authorization": "Bearer subject", "x-tenant": "acme"}}"#);
        let call = prepared(
            Some(vec![tool("fake", Some("never"))]),
            false,
            kwargs(vec![("secret_fields", secret_fields)]),
        );
        drop(
            runner
                .run(&call, &target, true)
                .await
                .expect("the loop answers"),
        );
        let recorded = server.requests();
        assert!(!recorded.is_empty());
        assert!(recorded.iter().all(|request| {
            request.authorization.as_deref() == Some("Bearer subject")
                && request.headers.get("x-tenant").map(String::as_str) == Some("acme")
        }));
    });
}

#[test]
fn runner_plain_rejects_unknown_server_settings() {
    let error = serde_json::from_str::<McpServerSettings>(
        r#"{"url": "http://127.0.0.1:1/mcp", "allowed_params": {"search": ["q"]}}"#,
    )
    .expect_err("the unsupported setting is refused");
    assert!(error.to_string().contains("allowed_params"), "{error}");
}

#[rstest]
#[case::token("token-secret")]
#[case::header("header-secret")]
#[case::static_header("static-secret")]
fn runner_plain_redacts_credential_settings(#[case] secret: &str) {
    let entry: McpServerSettings = serde_json::from_str(
        r#"{"url": "http://127.0.0.1:1/mcp", "authentication_token": "token-secret", "auth_value": {"authorization": "header-secret"}, "static_headers": {"x-api-key": "static-secret"}}"#,
    )
    .expect("the settings parse");
    let rendered = format!("{entry:?}");
    assert!(
        !rendered.contains(secret),
        "the Debug output hides {secret}"
    );
}

#[tokio::test]
async fn runner_plain_keeps_the_loop_error_source() {
    let failure = ChatMcpError::Completion(ChatError::Timeout);
    let stream = stream::iter([Err::<StreamChunk, ChatMcpError>(failure)]).boxed();
    let error = outcome_of_loop(ChatMcpLoopResult::Stream(stream))
        .await
        .expect_err("the loop's failure surfaces");
    let CompletionCallError::McpLoop(typed) = error else {
        panic!("the loop failure keeps its typed source");
    };
    assert!(matches!(
        *typed,
        ChatMcpError::Completion(ChatError::Timeout)
    ));
}

#[test]
fn runner_plain_closes_its_sessions_when_it_drops() {
    let runtime = support::test_runtime();
    let runner = runner(settings("http://127.0.0.1:1/mcp", None), runtime.handle());
    let service = runner.service.clone();
    let client = service.session(&service.servers[0], None, None);
    assert!(!client.caller_cancelled.is_cancelled());
    assert!(!service.tracker.is_closed());
    drop(runner);
    assert!(client.caller_cancelled.is_cancelled());
    assert!(service.tracker.is_closed());
}

#[test]
fn runner_plain_teardown_finishes_delayed_cleanup() {
    let runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    let settings = BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
    let runner = ChatMcpRunner::new(
        settings,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        runtime.handle().clone(),
    )
    .expect("the runner builds");
    let finished = Arc::new(AtomicBool::new(false));
    let cleanup_finished = Arc::clone(&finished);
    let cleanup = {
        let _entered = runtime.enter();
        runner.service.tracker.spawn(async move {
            sleep(Duration::from_millis(30)).await;
            cleanup_finished.store(true, Ordering::SeqCst);
        })
    };
    let caller_runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    let service = runner.service.clone();
    drop(runner);
    caller_runtime.block_on(service.tracker.wait());
    assert!(cleanup.is_finished());
    assert!(finished.load(Ordering::SeqCst));
    assert!(service.cancelled.is_cancelled());
    assert!(service.tracker.is_closed());
}

#[test]
fn runner_plain_teardown_yields_on_current_thread_runtime() {
    let worker_runtime = Builder::new_multi_thread().enable_all().build().unwrap();
    let caller_runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let settings = BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
    let runner = ChatMcpRunner::new(
        settings,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        worker_runtime.handle().clone(),
    )
    .expect("the runner builds");
    let finished = Arc::new(AtomicBool::new(false));
    let cleanup_finished = Arc::clone(&finished);
    let release = Arc::new(Notify::new());
    let cleanup_release = Arc::clone(&release);
    let cleanup = {
        let _entered = worker_runtime.enter();
        runner.service.tracker.spawn(async move {
            cleanup_release.notified().await;
            cleanup_finished.store(true, Ordering::SeqCst);
        })
    };
    let service = runner.service.clone();
    caller_runtime.block_on(async {
        drop(runner);
        let ((), ()) = tokio::join!(service.tracker.wait(), async {
            yield_now().await;
            assert!(!finished.load(Ordering::SeqCst));
            release.notify_one();
        });
    });
    assert!(cleanup.is_finished());
    assert!(finished.load(Ordering::SeqCst));
    assert!(service.cancelled.is_cancelled());
    assert!(service.tracker.is_closed());
}

#[test]
fn runner_plain_rejects_an_unrepresentable_clock() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let servers =
            BTreeMap::from([("fake".to_owned(), settings("http://127.0.0.1:1/mcp", None))]);
        let runner = ChatMcpRunner::new(
            servers,
            &transports(),
            || i64::MAX,
            ApiLimits::default(),
            runtime.handle().clone(),
        )
        .expect("the runner builds");
        let target = ScriptedTarget::new(vec![]);
        let call = prepared(None, false, kwargs(vec![]));
        let error = runner
            .run(&call, &target, true)
            .await
            .expect_err("the clock value is refused");
        assert!(matches!(
            error,
            CompletionCallError::Clock { value } if value == i64::MAX
        ));
    });
}

#[test]
fn runner_rejects_current_thread_runtime() {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let servers = BTreeMap::new();
    let result = ChatMcpRunner::new(
        servers,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        runtime.handle().clone(),
    );
    assert!(matches!(result, Err(McpLoopSetupError::RuntimeFlavor)));
}

#[test]
fn runner_plain_cancelled_call_finishes_real_cleanup() {
    let runtime = support::test_runtime();
    let server = runtime.block_on(RawMcpServer::delayed_cleanup(None));
    let runner = runner(settings(&server.url(), None), runtime.handle());
    let target = ScriptedTarget::new(vec![Ok(CallOutcome::Response(tool_call("fake-search")))]);
    let call = prepared(
        Some(vec![tool("fake", Some("never"))]),
        false,
        kwargs(vec![]),
    );
    runtime.block_on(async {
        let mut operation = Box::pin(runner.run(&call, &target, true));
        tokio::select! {
            () = server.tool_call_started() => {}
            result = &mut operation => panic!("the delayed MCP tool call is still pending: {result:?}"),
        }
        drop(operation);
    });
    let caller_runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let drop_started = Instant::now();
    caller_runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(4), async {
            while server.completed_deletes.load(Ordering::SeqCst) != 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cancelled call finishes its bounded cleanup");
    });
    assert!(!runner.service.cancelled.is_cancelled());
    assert!(!runner.service.tracker.is_closed());
    assert!(drop_started.elapsed() < Duration::from_secs(4));
    assert_eq!(server.completed_deletes.load(Ordering::SeqCst), 2);
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.http_method == "DELETE")
    );
}

#[test]
fn runner_plain_drop_does_not_wait() {
    let runtime = support::test_runtime();
    let caller = Builder::new_current_thread().enable_all().build().unwrap();
    let runner = runner(settings("http://127.0.0.1:1/mcp", None), runtime.handle());
    let tracker = runner.service.tracker.clone();
    let release = Arc::new(Notify::new());
    let cleanup_release = Arc::clone(&release);
    let cleanup = tracker.spawn_on(
        async move { cleanup_release.notified().await },
        runtime.handle(),
    );
    caller.block_on(async {
        drop(runner);
        assert!(!cleanup.is_finished());
        release.notify_one();
        tracker.wait().await;
    });
    assert!(tracker.is_closed());
}

#[test]
fn runner_failure_cancelled_wait_keeps_cleanup_tracked() {
    let runtime = support::test_runtime();
    runtime.block_on(async {
        let release = Arc::new(Notify::new());
        let server = RawMcpServer::delayed_cleanup(Some(Arc::clone(&release))).await;
        let mut runner = runner(settings(&server.url(), None), runtime.handle());
        runner.plan_timeout = Duration::from_millis(500);
        let target = ScriptedTarget::new(vec![]);
        let call = prepared(Some(vec![tool("fake", None)]), false, kwargs(vec![]));
        let _elapsed =
            tokio::time::timeout(Duration::from_millis(750), runner.run(&call, &target, true))
                .await
                .expect_err("the caller times out while the planner's DELETE remains pending");
        assert_eq!(server.completed_deletes.load(Ordering::SeqCst), 0);
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.http_method == "DELETE")
        );
        runner.service.tracker.close();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), runner.service.tracker.wait())
                .await
                .is_err()
        );
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), runner.service.tracker.wait())
            .await
            .expect("the session tracker drains the cancelled caller's cleanup");
        assert_eq!(server.completed_deletes.load(Ordering::SeqCst), 1);
    });
}
