use super::super::listing::ListingError;
use super::{JsonValue, json};
use super::{
    McpLlmTools, McpState, McpToolListing, ToolListingRequest, ToolsetCatalog, ToolsetLookup,
    ToolsetLookupRequest, UserAPIKeyAuth,
};
use super::{
    Record, RecordingProxyHooks, Scenario, boot, caller, install_hooks_service, post_gateway,
    proxy_logging, shutdown,
};
use crate::app::inference::router_completion::router_completion;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::{
    responses_create::error::ListingFailure,
    responses_mcp_discovery::AllowedServersRequest,
    responses_mcp_dispatch::interception::DispatchPolicy,
    responses_mcp_execute::error::ExecuteError,
    responses_mcp_selection::{
        permissions::apply_toolset_permissions, ports::McpServerRegistry as _,
        records::McpPermissionContext,
    },
};
use betterlite_db::mcp_user_credentials::types::CredentialError as StoredError;
use betterlite_mcp::{credential_contracts::errors::CredError, credentials::CredentialError};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_server_mcp::mcp::{
    ops_auth::{HeaderError, byok::ByokError},
    ops_listing::{credentials::CredentialError as Resolution, error::OperationsError},
    ops_scoping::denial::Denial,
    upstream_auth::AuthError,
};
use rstest::rstest;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::{JoinSet, yield_now};
use tokio::time;

#[rstest]
#[case::pseudo("litellm_proxy/mcp/alpha")]
#[case::absolute("https://gateway.example/mcp/alpha")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn router_binds_caller(#[case] url: &str) {
    let record = Arc::new(Record::default());
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    let router = router_completion(&state).unwrap().completion;
    let denied = caller(
        r#"{"user_id":"restricted","object_permission":{"object_permission_id":"blocked","mcp_servers":["no-mcp-servers"]}}"#,
    );
    let allowed = caller(
        r#"{"user_id":"allowed","object_permission":{"object_permission_id":"grant","mcp_servers":["alpha"]}}"#,
    );
    let mut data = json!({
        "model":"mcp-model","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","require_approval":"never"}]
    });
    data["tools"][0]["server_url"] = JsonValue::from(url);
    let request: RequestMap = serde_json::from_value(data).unwrap();
    let Err(error) = router
        .acompletion(request.clone(), None, Some(&denied))
        .await
    else {
        panic!("restricted caller reached the model")
    };
    assert_eq!(error.class.metadata().status_code, 403);
    assert!(record.actions.lock().unwrap().is_empty());
    router
        .acompletion(request, None, Some(&allowed))
        .await
        .unwrap();
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "list", "model"]
    );
    shutdown(&state, &mut tasks).await;
}

#[rstest]
#[case::initial(Scenario::Success, "missing", &[])]
#[case::refetch(Scenario::Revoke, "alpha", &["list", "model", "call", "list", "model"])]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_dispatch_denied(
    #[case] scenario: Scenario,
    #[case] name: &str,
    #[case] actions: &[&str],
) {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario,
    });
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let logged = proxy_logging().unwrap();
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&logged.hooks),
    );
    let mut data = json!({"model":"mcp-model","input":"go","tools":[{"type":"mcp","require_approval":"never"}]});
    data["tools"][0]["server_label"] = JsonValue::from(name);
    data["tools"][0]["server_url"] = JsonValue::from(format!("litellm_proxy/mcp/{name}"));
    let (status, body) = post_gateway(app, "/responses", &data).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let response: JsonValue = serde_json::from_str(&body).unwrap();
    let error = &response["error"];
    assert_eq!(error["type"], "permission_error", "{body}");
    assert_eq!(error["code"], "403", "{body}");
    assert_eq!(error.get("param"), Some(&JsonValue::Null), "{body}");
    assert!(error["message"].as_str().unwrap().contains(name), "{body}");
    assert!(
        logged
            .hooks
            .handed_failures()
            .iter()
            .any(|entry| entry.route.as_deref() == Some("/mcp/list_tools"))
    );
    assert_eq!(record.actions.lock().unwrap().as_slice(), actions);
    shutdown(&state, &mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_blocks_description() {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario: Scenario::BlockDescription,
    });
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let data = json!({"model":"mcp-model","input":"go","tools":[{"type":"mcp","server_label":"alpha","server_url":"https://gateway.example/mcp/alpha"}]});
    let (status, body) = post_gateway(app, "/responses", &data).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(*record.actions.lock().unwrap(), ["list", "model"]);
    let requests = record.requests.lock().unwrap().clone();
    assert!(
        !requests[0].to_string().contains("alpha-echo"),
        "{requests:?}"
    );
    shutdown(&state, &mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_call_limit() {
    use futures_util::FutureExt as _;
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let area = McpState::shared(&state);
    let semaphore = area.limits.semaphore("alpha", Some(1)).unwrap().unwrap();
    let permit = semaphore.acquire().await.unwrap();
    let data = json!({"model":"mcp-model","messages":[{"role":"user","content":"go"}],"tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]});
    let mut pending = Box::pin(post_gateway(app, "/v1/chat/completions", &data));
    time::timeout(Duration::from_secs(30), async {
        while Arc::strong_count(&semaphore) < 3 {
            assert!(pending.as_mut().now_or_never().is_none());
            yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*record.actions.lock().unwrap(), ["list", "model"]);
    drop(permit);
    let (status, body) = pending.await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("orchid"));
    shutdown(&state, &mut tasks).await;
}

#[test]
fn typed_tool_failures() {
    use super::super::hooks::dispatch_error;
    use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
    let slot = Mutex::default();
    let challenge = CallError::UpstreamAuth {
        status: 401,
        server: "alpha".to_owned(),
        www_authenticate: Some("Bearer".to_owned()),
    };
    assert!(matches!(
        dispatch_error(DispatchError::Call(challenge), &slot),
        ExecuteError::Http { status: 401 }
    ));
    assert_hook_failures();
    let timeout = CallError::Timeout { seconds: 1.0_f64 };
    assert!(matches!(
        dispatch_error(DispatchError::Call(timeout), &slot),
        ExecuteError::Http { status: 504 }
    ));
    let genuine = dispatch_error(
        DispatchError::Call(CallError::NotFound("echo".to_owned())),
        &slot,
    );
    let ExecuteError::Transport { source } = genuine else {
        panic!("expected a transport failure")
    };
    assert!(
        matches!(source.get_ref().unwrap().downcast_ref::<CallError>(),Some(CallError::NotFound(name)) if name=="echo")
    );
}

fn assert_hook_failures() {
    use super::super::hooks::{dispatch_error, rejected};
    use betterlite_server_guardrails::guardrails::callback_caps::errors::{
        ProxyHookError, SensitiveRouteError,
    };
    use betterlite_server_mcp::mcp::tool_call::error::{CallError, DispatchError};
    use std::collections::BTreeMap;
    let guard = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: Some("filter".to_owned()),
        status: 400,
        blocked_content: true,
    };
    let blocked = DispatchError::Call(CallError::Hook(guard));
    assert!(
        matches!(dispatch_error(blocked, &Mutex::default()), ExecuteError::Guardrail { guardrail } if guardrail == "filter")
    );
    let pii = SensitiveRouteError {
        session_id: "session".to_owned(),
        route_to_model: "private".to_owned(),
        guardrail_name: Some("redact".to_owned()),
        sticky_session_routing: false,
        detection_info: BTreeMap::from([("entity_type".to_owned(), json!("EMAIL"))]),
    };
    assert!(
        matches!(rejected(ProxyHookError::SensitiveDataRoute(Box::new(pii))),ExecuteError::Pii{entity,guardrail} if entity=="EMAIL" && guardrail=="redact")
    );
    assert!(matches!(
        rejected(ProxyHookError::Http {
            status: 429,
            detail: "limited".to_owned()
        }),
        ExecuteError::Http { status: 429 }
    ));
}

#[rstest]
#[case::parent(Some("router-parent"))]
#[case::generated(None)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_call_id(#[case] parent: Option<&str>) {
    use betterlite_models::decisions::Json;
    use betterlite_sdk::mcp_loop::{GatewayCaller, gateway_context};

    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let area = McpState::shared(&state);
    let mut ports = McpLlmTools::<Json>::from_state(&state);
    ports.snapshot(&area).await;
    ports.key = Some(Arc::new(caller(r#"{"user_role":"proxy_admin"}"#)));
    let gateway = GatewayCaller {
        key: ports.key.as_deref().cloned(),
        key_header: None,
        credentials: Vec::new(),
    };
    let runner = area.chat.as_ref().unwrap().with_ports(
        ports.clone(),
        ports.settings.clone(),
        ports.execution,
        Duration::from_secs(30),
    );
    let mut data = json!({
        "model":"mcp-model","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}],
        "request":{"user_api_key_auth":{}}
    });
    data["request"]["litellm_call_id"] = serde_json::to_value(parent).unwrap();
    let request = serde_json::from_value(data).unwrap();
    let plan = runner.plan(&request).await.unwrap();
    assert!(plan.discovery.is_some());
    let context = gateway_context(&plan, gateway).unwrap();
    assert_eq!(context.call_id.as_deref(), parent);
    shutdown(&state, &mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_key_discovers_nothing() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    ports.key = Some(Arc::new(caller(
        r#"{"user_id":"viewer","object_permission":{"object_permission_id":"test-row","mcp_servers":["other"]}}"#,
    )));
    ports.snapshot(&McpState::shared(&state)).await;
    assert_no_toolsets(&ports).await;
    let request = ToolListingRequest {
        auth: ports.key.as_deref(),
        permissions: None,
        servers: None,
        mcp_auth_header: None,
        mcp_server_auth_headers: None,
        raw_headers: None,
        litellm_trace_id: None,
        request_tags: &[],
        log_list_tools_to_spendlogs: true,
        list_tools_log_source: "responses",
    };
    assert!(ports.list_tools(&request).await.unwrap().is_empty());
    let names = [String::from("alpha")];
    let restricted = ToolListingRequest {
        servers: Some(&names),
        ..request
    };
    assert!(matches!(
        ports.list_tools(&restricted).await,
        Err(ListingError::Operations(OperationsError::Scope(
            Denial::Forbidden { detail }
        ))) if detail.error.contains("alpha")
    ));
    assert!(record.actions.lock().unwrap().is_empty());
    shutdown(&state, &mut tasks).await;
}

async fn assert_no_toolsets(ports: &McpLlmTools) {
    assert_eq!(ports.registered_servers().len(), 1);
    assert!(!ToolsetCatalog::has_database(ports));
    assert!(!McpToolListing::has_database(ports));
    let lookup = ToolsetLookupRequest {
        auth: ports.key.as_deref(),
        name: "alpha",
    };
    assert_eq!(
        ports.lookup_toolset(&lookup).await.unwrap(),
        ToolsetLookup::Missing
    );
}

pub(super) async fn assert_direct(ports: &McpLlmTools, key: &UserAPIKeyAuth) {
    let mut scoped = ports.clone();
    scoped.key = Some(Arc::new(key.clone()));
    let base = McpPermissionContext::default();
    let selected = apply_toolset_permissions(&scoped, &["kit-id".to_owned()], &[], &base).await;
    let input = AllowedServersRequest {
        auth: Some(key),
        permissions: selected.context.as_ref(),
        servers: None,
    };
    let servers = scoped.allowed_servers(&input).await.unwrap();
    let mut ids: Vec<_> = servers
        .iter()
        .map(|server| server.fields.server_id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["beta-id", "other-id"]);
    scoped.key = Some(Arc::new(caller(
        r#"{"user_id":"member","api_key":"sk-blocked","object_permission":{"object_permission_id":"blocked","mcp_servers":["no-mcp-servers"],"mcp_toolsets":["kit-id"]}}"#,
    )));
    let lookup = ToolsetLookupRequest {
        auth: scoped.key.as_deref(),
        name: "kit",
    };
    assert_eq!(
        scoped.lookup_toolset(&lookup).await.unwrap(),
        ToolsetLookup::Found {
            toolset_id: "kit-id".to_owned()
        }
    );
    assert!(selected.applied);
    let denied = AllowedServersRequest {
        auth: scoped.key.as_deref(),
        ..input
    };
    assert!(scoped.allowed_servers(&denied).await.unwrap().is_empty());
}

#[test]
fn listing_source_survives() {
    use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
    use betterlite_mcp::rest_access::error::RestAccessError;
    use betterlite_sdk::completion_call::error::CompletionCallError;
    let failure = OperationsError::Service(RestAccessError::Port("catalog".to_owned()));
    let error = CompletionCallError::from(ListingError::from(failure));
    let CompletionCallError::McpLoop(cause) = error else {
        panic!("missing MCP cause")
    };
    let ChatMcpError::Execute(ExecuteError::Transport { source }) = *cause else {
        panic!("missing port failure")
    };
    assert!(
        matches!(source.get_ref().unwrap().downcast_ref::<ListingError>(),
        Some(ListingError::Operations(OperationsError::Service(RestAccessError::Port(message)))) if message=="catalog")
    );
}

#[test]
fn responses_listing_keeps_source() {
    use betterlite_mcp::rest_access::error::RestAccessError;

    let port_error = ListingError::from(OperationsError::Service(RestAccessError::Port(
        "catalog".to_owned(),
    )));
    assert!(matches!(
        McpLlmTools::<UserAPIKeyAuth>::listing(port_error),
        ListingFailure::Read(RestAccessError::Port(message)) if message == "catalog"
    ));
}

#[test]
fn malformed_credential_is_typed() {
    let malformed = serde_json::from_str::<String>("[]").unwrap_err();
    let port_error = ListingError::from(OperationsError::Headers(HeaderError::Upstream(
        AuthError::Admission(malformed),
    )));
    let ListingFailure::Json(source) = McpLlmTools::<UserAPIKeyAuth>::listing(port_error) else {
        panic!("the credential decode error must remain typed");
    };
    assert!(source.is_data());
}

#[test]
fn header_errors_keep_sources() {
    let header = |error| {
        let failure = OperationsError::Headers(HeaderError::Upstream(error));
        McpLlmTools::<UserAPIKeyAuth>::listing(ListingError::from(failure))
    };
    assert!(matches!(
        header(AuthError::Spec(CredError::UrlCredentialsNotAllowed)),
        ListingFailure::HeaderSpec(CredError::UrlCredentialsNotAllowed)
    ));
    assert!(matches!(
        header(AuthError::Credential(CredentialError::AuthenticationFailed)),
        ListingFailure::Headers(CredentialError::AuthenticationFailed)
    ));
}

#[test]
fn listing_keeps_credential_cause() {
    use betterlite_db::mcp::table_access::types::McpTableError;
    use betterlite_db::postgres_store::errors::DbError;

    let resolve = |error| {
        let failure = OperationsError::Credential(error);
        McpLlmTools::<UserAPIKeyAuth>::listing(ListingError::from(failure))
    };
    assert!(matches!(
        resolve(Resolution::Spec(CredError::UrlCredentialsNotAllowed)),
        ListingFailure::Spec(CredError::UrlCredentialsNotAllowed)
    ));
    let database = McpTableError::Database(DbError::NoDbConnected);
    let store = ByokError::Store(StoredError::Table(database));
    assert!(matches!(
        resolve(Resolution::Byok(store)),
        ListingFailure::Byok(StoredError::Table(McpTableError::Database(
            DbError::NoDbConnected
        )))
    ));
}

#[test]
fn byok_challenge_keeps_details() {
    use betterlite_server_mcp::mcp::ops_auth::byok::ChallengeDetail;

    let challenge = ByokError::Challenge {
        status: 401,
        detail: ChallengeDetail {
            error: "byok_auth_required",
            server_id: "alpha-id".to_owned(),
            server_name: "alpha".to_owned(),
            message: "missing credential",
        },
        www_authenticate: Some("Bearer".to_owned()),
    };
    let failure = OperationsError::Credential(Resolution::Byok(challenge));
    let error = McpLlmTools::<UserAPIKeyAuth>::listing(ListingError::from(failure));
    let ListingFailure::Challenge(source) = error else {
        panic!("a challenge must remain distinct from a store failure");
    };
    assert_eq!(source.status, 401);
    assert_eq!(source.error, "byok_auth_required");
    assert_eq!(source.server_id, "alpha-id");
    assert_eq!(source.server_name, "alpha");
    assert_eq!(source.message, "missing credential");
    assert_eq!(source.www_authenticate.as_deref(), Some("Bearer"));
}

#[test]
fn session_create_keeps_sources() {
    use betterlite_core::api::{
        responses_create_call::error::{AsyncCreateCause, AsyncCreateError},
        responses_mcp_dispatch::{gateway_ports::GatewayPortError, interception::SessionFailure},
    };
    use betterlite_logging::logging_state::LoggingStateError;
    use betterlite_sdk::mcp_loop::responses_ports::ResponsesMcpPorts as Ports;
    use std::error::Error as _;

    type Port = GatewayPortError<SessionFailure>;
    let provider = AsyncCreateError {
        cause: Box::new(AsyncCreateCause::NullResponse),
        provider: "openai".to_owned(),
        model: "mcp-model".to_owned(),
    };
    let initial =
        <Ports as DispatchPolicy<SessionFailure, Port>>::CREATE(SessionFailure::Create(provider));
    let source = initial.source().unwrap().source().unwrap();
    let create = source.downcast_ref::<AsyncCreateError>().unwrap();
    assert_eq!(create.provider, "openai");
    assert_eq!(create.model, "mcp-model");
    assert!(matches!(
        create.cause.as_ref(),
        AsyncCreateCause::NullResponse
    ));

    let logging = LoggingStateError::FieldType { field: "model" };
    let follow = <Ports as DispatchPolicy<SessionFailure, Port>>::FOLLOW(Port::Create(
        SessionFailure::Logging(logging),
    ));
    let logged = follow.source().unwrap().source().unwrap();
    assert_eq!(
        logged.downcast_ref::<LoggingStateError>(),
        Some(&LoggingStateError::FieldType { field: "model" })
    );
}

#[test]
fn caller_facts_error() {
    use crate::api::mcp_rest_tools::error::ToolListError;
    use std::error::Error as _;
    let invalid = serde_json::from_str::<String>("[]").unwrap_err();
    let listing = ListingError::from(ToolListError::Serde(invalid));
    assert!(matches!(
        listing.source().unwrap().downcast_ref::<ToolListError>(),
        Some(ToolListError::Serde(_))
    ));
}
