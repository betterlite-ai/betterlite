use rstest::rstest;

use super::json;
use super::*;

fn guardrail_raised(guardrail_name: Option<&str>) -> ProxyHookError {
    ProxyHookError::GuardrailRaised {
        message: "boom".to_owned(),
        guardrail_name: guardrail_name.map(str::to_owned),
        status: 400_u16,
        blocked_content: true,
    }
}

#[test]
fn pre_call_kwargs_carry_python_fields() {
    let server = mcp_server(json!({"alias": "alias-1"}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer tok".to_owned());
    headers.insert("X-Trace".to_owned(), "t1".to_owned());
    let context = GuardrailContext {
        model: Some("m1".to_owned()),
        metadata: IndexMap::new(),
    };
    let inputs = PreCallHookInputs {
        name: "weather",
        arguments: &arguments,
        server_name: "srv",
        auth: Some(&auth),
        server: &server,
        raw_headers: &headers,
        header_context: &HEADER_CONTEXT,
        guardrail_context: Some(&context),
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    assert_eq!(kwargs.name, "weather");
    assert_eq!(kwargs.arguments, arguments);
    assert_eq!(kwargs.server_name.as_deref(), Some("srv"));
    assert_eq!(
        kwargs.mcp_rate_limit_server_name.as_deref(),
        Some("alias-1")
    );
    assert_eq!(kwargs.guardrail_context.model.as_deref(), Some("m1"));
    assert_eq!(kwargs.user_api_key_user_id.as_deref(), Some("u1"));
    assert_eq!(kwargs.user_api_key_team_id.as_deref(), Some("t1"));
    assert_eq!(kwargs.user_api_key_end_user_id.as_deref(), Some("eu1"));
    let record = serde_json::to_value(kwargs.user_api_key_auth.as_ref()).unwrap();
    assert_eq!(record["user_id"], "u1");
}

#[test]
fn pre_call_kwargs_carry_the_auth_record_headers_and_token() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer tok".to_owned());
    headers.insert("X-Trace".to_owned(), "t1".to_owned());
    let inputs = PreCallHookInputs {
        name: "weather",
        arguments: &arguments,
        server_name: "srv",
        auth: Some(&auth),
        server: &server,
        raw_headers: &headers,
        header_context: &HEADER_CONTEXT,
        guardrail_context: None,
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    let auth_record = serde_json::to_value(&auth).unwrap();
    assert_eq!(
        kwargs.user_api_key_hash.as_deref(),
        auth_record["api_key"].as_str()
    );
    assert_ne!(kwargs.user_api_key_hash.as_deref(), Some("sk-test"));
    assert_eq!(
        kwargs.headers.get("x-trace").map(String::as_str),
        Some("t1")
    );
    assert!(!kwargs.headers.contains_key("authorization"));
    let token = kwargs
        .incoming_bearer_token
        .as_ref()
        .map(SecretString::expose_secret);
    assert_eq!(token, Some("tok"));
}

#[test]
fn during_kwargs_carry_the_auth_record_only() {
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let inputs = DuringHookInputs {
        name: "weather",
        arguments: &arguments,
        server_name: "srv",
        auth: Some(&auth),
        guardrail_context: None,
    };
    let kwargs = during_kwargs(&inputs).unwrap();
    assert_eq!(kwargs.name, "weather");
    assert_eq!(kwargs.arguments, arguments);
    assert_eq!(kwargs.server_name.as_deref(), Some("srv"));
    assert!(kwargs.mcp_rate_limit_server_name.is_none());
    assert!(kwargs.user_api_key_user_id.is_none());
    assert!(kwargs.user_api_key_team_id.is_none());
    assert!(kwargs.user_api_key_end_user_id.is_none());
    assert!(kwargs.user_api_key_hash.is_none());
    assert!(kwargs.incoming_bearer_token.is_none());
    assert!(kwargs.headers.is_empty());
    let record = serde_json::to_value(kwargs.user_api_key_auth.as_ref()).unwrap();
    assert_eq!(record["user_id"], "u1");
}

#[rstest]
#[case::alias(json!({"alias": "a", "server_name": "n"}), "a")]
#[case::server_name(json!({"server_name": "n"}), "n")]
#[case::name(json!({}), "srv")]
fn rate_limit_name_prefers_alias(#[case] patch: JsonValue, #[case] expected: &str) {
    let server = mcp_server(patch);
    let arguments = tool_arguments(json!({}));
    let inputs = PreCallHookInputs {
        name: "t",
        arguments: &arguments,
        server_name: "srv",
        auth: None,
        server: &server,
        raw_headers: &EMPTY_HEADERS,
        header_context: &HEADER_CONTEXT,
        guardrail_context: None,
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    assert_eq!(kwargs.mcp_rate_limit_server_name.as_deref(), Some(expected));
}

#[rstest]
#[case::bearer(Some("Bearer tok"), Some("tok"))]
#[case::lowercase(Some("bearer tok"), Some("tok"))]
#[case::empty(Some("Bearer "), Some(""))]
#[case::other_scheme(Some("Basic tok"), None)]
#[case::short(Some("Bear"), None)]
#[case::absent(None, None)]
fn bearer_token_parsing(#[case] header: Option<&str>, #[case] expected: Option<&str>) {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let mut headers = BTreeMap::new();
    if let Some(value) = header {
        headers.insert("authorization".to_owned(), value.to_owned());
    }
    let inputs = PreCallHookInputs {
        name: "t",
        arguments: &arguments,
        server_name: "srv",
        auth: None,
        server: &server,
        raw_headers: &headers,
        header_context: &HEADER_CONTEXT,
        guardrail_context: None,
    };
    let kwargs = pre_call_kwargs(&inputs).unwrap();
    let token = kwargs
        .incoming_bearer_token
        .as_ref()
        .map(SecretString::expose_secret);
    assert_eq!(token, expected);
}

#[tokio::test]
async fn hook_reports_changed_arguments() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: Some(tool_arguments(json!({"city": "lyon"}))),
        headers: None,
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    assert_eq!(
        result.arguments,
        Some(tool_arguments(json!({"city": "lyon"})))
    );
    assert!(result.extra_headers.is_none());
}

#[tokio::test]
async fn hook_omits_unchanged_arguments() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: Some(tool_arguments(json!({"city": "paris"}))),
        headers: None,
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    assert_eq!(result.arguments, None);
}

#[tokio::test]
async fn hook_reports_extra_headers() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: Some(BTreeMap::from([("x-injected".to_owned(), "1".to_owned())])),
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    let headers: BTreeMap<String, String> = result
        .extra_headers
        .unwrap()
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect();
    assert_eq!(
        headers,
        BTreeMap::from([("x-injected".to_owned(), "1".to_owned())])
    );
}

#[tokio::test]
async fn hook_omits_empty_extra_headers() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: Some(BTreeMap::new()),
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    assert!(result.extra_headers.is_none());
}

#[tokio::test]
async fn hook_result_debug_redacts_credential_headers() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: Some(BTreeMap::from([
            ("Authorization".to_owned(), "Bearer live-token".to_owned()),
            ("x-injected".to_owned(), "1".to_owned()),
        ])),
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    let debug = format!("{result:?}");
    assert!(!debug.contains("live-token"));
    assert!(debug.contains(r#""Authorization": "***REDACTED***""#));
    assert!(debug.contains(r#""x-injected": "1""#));
}

#[tokio::test]
async fn hook_result_debug_redacts_the_channel_token() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: Some(BTreeMap::from([(
            "x-mcp-channel-token".to_owned(),
            "Bearer channel-secret".to_owned(),
        )])),
        raw: None,
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    let debug = format!("{result:?}");
    assert!(!debug.contains("channel-secret"));
    assert!(debug.contains(r#""x-mcp-channel-token": "***REDACTED***""#));
}

#[tokio::test]
async fn hook_data_carries_the_synthetic_request() {
    let server = mcp_server(json!({"alias": "srv-alias"}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks::default();
    pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    let seen = hooks
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(seen["mcp_tool_name"], "weather");
    assert_eq!(seen["mcp_server_name"], "srv-alias");
    assert_eq!(
        seen["messages"][0]["content"],
        "Tool: weather\nArguments: {\"city\":\"paris\"}"
    );
    assert_eq!(seen["litellm_logging_obj"], JsonValue::Null);
    assert_eq!(seen.get("mcp_tool_description"), None);
}

#[tokio::test]
async fn malformed_hook_arguments_are_rejected() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: None,
        raw: Some(("modified_arguments", json!("not-an-object"))),
        records: None,
        failure: None,
        during_calls: AtomicUsize::new(0_usize),
    };
    let error = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        PreCheckError::Check(CheckError::HookData(_))
    ));
}

#[tokio::test]
async fn guardrail_block_propagates() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let failure = guardrail_raised(Some("g"));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: None,
        raw: None,
        records: None,
        failure: Some(failure.clone()),
        during_calls: AtomicUsize::new(0_usize),
    };
    let error = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap_err();
    let PreCheckError::Check(CheckError::Hooks(raised)) = error else {
        panic!("the block propagates as a hook error");
    };
    assert_eq!(raised, failure);
}

#[tokio::test]
async fn guardrail_block_logs_the_block() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks {
        seen: Mutex::new(None),
        key_present: Mutex::new(None),
        arguments: None,
        headers: None,
        raw: None,
        records: None,
        failure: Some(guardrail_raised(Some("g"))),
        during_calls: AtomicUsize::new(0_usize),
    };
    pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap_err();
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains("Guardrail blocked MCP tool call pre call"));
}

#[tokio::test]
async fn guardrail_block_records_evals() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let hooks = FakeHooks::recording(
        json!({"standard_logging_guardrail_information": [{"guardrail_name": "blocked"}]}),
        Some(guardrail_raised(None)),
    );
    let logging = GuardrailLogWriter {
        target: Mutex::new(GuardrailLogTarget {
            litellm_params: Some(BTreeMap::new()),
            model_call_params: None,
        }),
    };
    pre_call_check(check(
        &server,
        "weather",
        &arguments,
        Some(&hooks),
        Some(&logging),
    ))
    .await
    .unwrap_err();
    let params = serde_json::to_value(logging.snapshot().litellm_params).unwrap();
    assert_eq!(
        params["metadata"]["standard_logging_guardrail_information"][0]["guardrail_name"],
        "blocked"
    );
    let seen = hooks
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(
        seen["litellm_logging_obj"],
        json!({"litellm_params": {}, "model_call_details": {"litellm_params": null}})
    );
}

#[tokio::test]
async fn record_failure_warns() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let logging = FakeLogger {
        received: Mutex::new(None),
        fail_sync: true,
        fail_data: false,
    };
    pre_call_check(check(
        &server,
        "weather",
        &arguments,
        Some(&hooks),
        Some(&logging),
    ))
    .await
    .unwrap();
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains("Failed to record MCP guardrail evaluation for logging"));
}

#[tokio::test]
async fn logger_read_failure_is_reported() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let logging = FakeLogger {
        received: Mutex::new(None),
        fail_sync: false,
        fail_data: true,
    };
    let error = pre_call_check(check(
        &server,
        "weather",
        &arguments,
        Some(&hooks),
        Some(&logging),
    ))
    .await
    .unwrap_err();
    assert!(matches!(
        &error,
        PreCheckError::Check(CheckError::Record(_))
    ));
}

#[tokio::test]
async fn hook_receives_the_caller_auth() {
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({}));
    let hooks = FakeHooks::default();
    let auth = test_auth();
    let mut input = check(&server, "weather", &arguments, Some(&hooks), None);
    input.auth = Some(&auth);
    pre_call_check(input).await.unwrap();
    let present = *hooks
        .key_present
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(present, Some(true));
}

async fn run_during_with_logger(
    arguments: &ToolArguments,
    auth: &UserAPIKeyAuth,
) -> (Arc<FakeHooks>, Arc<FakeLogger>) {
    let tracked: Arc<FakeHooks> = Arc::new(FakeHooks::recording(
        json!({"standard_logging_guardrail_information": [{"guardrail_name": "during"}]}),
        None,
    ));
    let logging = Arc::new(FakeLogger::default());
    let shared_hooks: Arc<FakeHooks> = Arc::clone(&tracked);
    let shared_logging: Arc<FakeLogger> = Arc::clone(&logging);
    let hook_trait: Arc<dyn McpGuardrailHooks> = shared_hooks;
    let logger: Arc<dyn RequestLogger> = shared_logging;
    let tracker = TaskTracker::new();
    let call = DuringHookCall {
        name: "weather",
        arguments,
        server_name: "srv",
        auth: Some(auth),
        hooks: hook_trait,
        logging: Some(logger),
        guardrail_context: None,
    };
    let handle = spawn_during_hook_task(call, &tracker).unwrap();
    handle.await.unwrap().unwrap();
    (tracked, logging)
}

#[tokio::test]
async fn during_hook_task_records_to_logger() {
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let (_, logging) = run_during_with_logger(&arguments, &auth).await;
    let received = logging
        .received
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(
        received["metadata"]["standard_logging_guardrail_information"][0]["guardrail_name"],
        "during"
    );
}

#[tokio::test]
async fn during_hook_task_calls_the_hook_with_the_data() {
    let arguments = tool_arguments(json!({"city": "paris"}));
    let auth = test_auth();
    let (tracked, _) = run_during_with_logger(&arguments, &auth).await;
    let calls = tracked.during_calls.load(Ordering::Relaxed);
    assert_eq!(calls, 1_usize);
    let seen = tracked
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap();
    assert_eq!(seen["mcp_tool_name"], "weather");
    assert_eq!(seen["user_api_key_user_id"], JsonValue::Null);
}

#[tokio::test]
async fn live_hooks_run_the_pre_call_hook() {
    let harness = testing::proxy_logging().unwrap();
    let hooks = ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    };
    let server = mcp_server(json!({}));
    let arguments = tool_arguments(json!({"city": "paris"}));
    let result = pre_call_check(check(&server, "weather", &arguments, Some(&hooks), None))
        .await
        .unwrap();
    assert_eq!(result, PreCallHookResult::default());
    assert_eq!(harness.hooks.calls().pre_calls, 1_usize);
}

#[tokio::test]
async fn live_hooks_run_the_during_hook() {
    let harness = testing::proxy_logging().unwrap();
    let hooks: Arc<dyn McpGuardrailHooks> = Arc::new(ProxyLoggingHooks {
        logging: Arc::clone(&harness.logging),
        policies: Arc::new(Mutex::new(PolicyRegistry::default())),
        premium_user: false,
    });
    let arguments = tool_arguments(json!({"city": "paris"}));
    let tracker = TaskTracker::new();
    let handle = spawn_during_hook_task(
        DuringHookCall {
            name: "weather",
            arguments: &arguments,
            server_name: "srv",
            auth: None,
            hooks,
            logging: None,
            guardrail_context: None,
        },
        &tracker,
    )
    .unwrap();
    handle.await.unwrap().unwrap();
    assert_eq!(harness.hooks.calls().during, vec![CallType::CallMcpTool]);
}
