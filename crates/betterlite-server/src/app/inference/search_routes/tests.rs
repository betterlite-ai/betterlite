#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::auth_team_lookup::error::{TeamFailure, TeamLookupError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::search::records::SearchResponse;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_ops::search_call_routes::ports::{
    SearchTeamLookup, SearchToolChecks as _, SearchToolSource as _,
};
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants as _;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource as _, SearchMetadataValue, SearchRequestMetadata,
};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::access::{
    CachedTeamLookup, KeySearchGrants, KeySearchMetadata, SearchGrantChecks, SearchGrantError,
    ServerTeams,
};
use super::tools::RouterSearchTools;
use crate::api::video_content_remix_routes::tests::error_fields;
use crate::app::inference;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth_context::AuthContext;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::source::model_group_info;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, executor_and_shared, router as server_router, state_for};
use crate::state::ServerState;

mod live_secrets;
mod user_config;

const RESTRICTED_KEY: &str = r#"{"api_key":"hashed-key","key_alias":"search-key","team_id":"team-1","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["allowed-tool"]}}"#;

const RESTRICTED_TEAM: &str = r#"{"team_id":"team-1","object_permission":{"object_permission_id":"perm-team","search_tools":["allowed-tool"]}}"#;

const SESSION_KEY: &str =
    r#"{"api_key":"hashed-key","key_alias":"dashboard","is_session_token":true}"#;

fn user_key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

// the raw JSON B1106 wrote under one metadata name
fn raw_entry<'entries>(
    entries: &'entries SearchRequestMetadata,
    name: &str,
) -> Option<&'entries str> {
    match entries.get(name) {
        Some(SearchMetadataValue::Json(raw)) => Some(raw.get()),
        Some(
            SearchMetadataValue::Text(_)
            | SearchMetadataValue::Null
            | SearchMetadataValue::Span(_)
            | SearchMetadataValue::Caller(_),
        )
        | None => None,
    }
}

// the shared ports without a database, so get_team_object answers NoDatabase
fn grants() -> KeySearchGrants {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .unwrap();
    KeySearchGrants {
        key: Arc::new(user_key(RESTRICTED_KEY)),
        teams: Arc::clone(&ports.team_lookup),
    }
}

#[rstest::rstest]
#[case::granted("allowed-tool", None)]
#[case::denied(
    "other-tool",
    Some("Key not allowed to access search tool: other-tool. Allowed search tools: allowed-tool")
)]
#[tokio::test]
async fn the_key_check_reads_the_key_permission(#[case] name: &str, #[case] denial: Option<&str>) {
    let answer = grants().check_key(name, &SearchCaller::default()).await;
    assert_eq!(
        answer.err().map(|error| error.to_string()).as_deref(),
        denial
    );
    let route = SearchGrantChecks.can_key_call_search_tool(name, &user_key(RESTRICTED_KEY));
    assert_eq!(
        route.err().map(|error| error.to_string()).as_deref(),
        denial
    );
}

#[rstest::rstest]
#[case::granted("allowed-tool", None)]
#[case::denied(
    "other-tool",
    Some("Team not allowed to access search tool: other-tool. Allowed search tools: allowed-tool")
)]
#[tokio::test]
async fn the_team_check_reads_the_team_permission(
    #[case] name: &str,
    #[case] denial: Option<&str>,
) {
    let team = LiteLLMTeamTableCachedObj {
        team: serde_json::from_str(RESTRICTED_TEAM).unwrap(),
        last_refreshed_at: None,
    };
    let answer = grants().check_team(name, &team).await;
    assert_eq!(
        answer.err().map(|error| error.to_string()).as_deref(),
        denial
    );
    let route = SearchGrantChecks.can_team_call_search_tool(name, Some(&team.team));
    assert_eq!(
        route.err().map(|error| error.to_string()).as_deref(),
        denial
    );
}

#[rstest::rstest]
#[case::no_span(None)]
#[case::span(Some(ParentOtelSpan::from(tracing::Span::none())))]
#[tokio::test]
async fn the_team_read_goes_through_get_team_object(#[case] span: Option<ParentOtelSpan>) {
    let ports = grants();
    let answer = ports.load_team("team-1", span.as_ref()).await;
    assert!(matches!(
        answer,
        Err(SearchGrantError::Team(TeamLookupError::NoDatabase))
    ));
    let route = CachedTeamLookup {
        teams: Arc::clone(&ports.teams),
    };
    assert!(matches!(
        route.team_object("team-1").await,
        Err(TeamLookupError::NoDatabase)
    ));
}

fn search_tool(name: &str) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: Some(format!("{name}-id")),
        search_tool_name: Some(name.to_owned()),
        litellm_params: SearchToolParams {
            search_provider: Some("tavily".to_owned()),
            api_key: None,
            api_base: None,
            extra: IndexMap::new(),
        },
        search_tool_info: None,
    }
}

fn listed_names(source: &RouterSearchTools) -> Vec<Option<String>> {
    let entries = source.entries().unwrap();
    entries
        .iter()
        .map(|entry| entry.search_tool_name.clone())
        .collect()
}

#[test]
fn the_tool_source_lists_nothing_without_a_router() {
    let source = RouterSearchTools {
        router: Arc::new(RouterHandle::new(None)),
    };
    assert!(listed_names(&source).is_empty());
}

// the database sync replaces the router's list in place, so the next request must see the new tools
#[test]
fn the_tool_source_reads_the_current_router_list() {
    let mut parts = RouterParts::from_config(&empty_config(), false, RouterConstruction::default());
    parts.search_tools.push(search_tool("web"));
    let router = ProxyRouter::build(parts).unwrap();
    let handle = Arc::new(RouterHandle::new(Some(router)));
    let source = RouterSearchTools {
        router: Arc::clone(&handle),
    };
    assert_eq!(listed_names(&source), vec![Some("web".to_owned())]);
    let installed = handle.get().unwrap();
    installed
        .search_tools
        .replace(vec![search_tool("news"), search_tool("docs")]);
    assert_eq!(
        listed_names(&source),
        vec![Some("news".to_owned()), Some("docs".to_owned())]
    );
}

#[rstest::rstest]
#[case::key(RESTRICTED_KEY, "hashed-key", "search-key")]
#[case::session_token(SESSION_KEY, "dashboard", "dashboard")]
fn the_metadata_carries_the_sanitized_key_facts(
    #[case] fields: &str,
    #[case] logged: &str,
    #[case] alias: &str,
) {
    let metadata = KeySearchMetadata::new(&user_key(fields)).unwrap();
    let caller = SearchCaller::default();
    assert_eq!(metadata.logged_api_key(&caller).as_deref(), Some(logged));
    let entries = metadata.sanitized_key_metadata(&caller);
    let quoted = |text: &str| format!("\"{text}\"");
    assert_eq!(
        raw_entry(&entries, "user_api_key_hash").map(str::to_owned),
        Some(quoted(logged))
    );
    assert_eq!(
        raw_entry(&entries, "user_api_key_alias").map(str::to_owned),
        Some(quoted(alias))
    );
}

#[test]
fn the_metadata_keeps_the_team_and_the_spend() {
    let metadata = KeySearchMetadata::new(&user_key(RESTRICTED_KEY)).unwrap();
    let entries = metadata.sanitized_key_metadata(&SearchCaller::default());
    assert_eq!(
        raw_entry(&entries, "user_api_key_team_id"),
        Some(r#""team-1""#)
    );
    // UserAPIKeyAuth declares spend a float, so a whole amount logs as 4.0
    assert_eq!(raw_entry(&entries, "user_api_key_spend"), Some("4.0"));
    assert_eq!(
        raw_entry(&entries, "user_api_key_auth_metadata"),
        Some("{}")
    );
}

#[test]
fn decision_picker_parameters() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "model_list:\n  - model_name: guardrail-decider\n    litellm_params: {model: openai/gpt-6-luna, api_key: sk-provider}\n",
    )
    .unwrap();
    let router = Arc::new(router_from_config(&config, false));
    let group = model_group_info(&router, "guardrail-decider")
        .unwrap()
        .unwrap();
    let names = group.supported_openai_params.unwrap();
    assert_eq!(names.first().map(String::as_str), Some("logprobs"));
    assert!(names.contains(&"top_logprobs".to_owned()));
    assert!(names.contains(&"top_p".to_owned()));
    assert!(names.contains(&"tool_choice".to_owned()));
}

const LIST_BODY: &str = r#"[{"model":"decider","input":"hello"}]"#;

// B1100 rejects the list during authentication, before the decisions validator runs.
#[tokio::test]
async fn decisions_list_during_auth() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: oracle-master\n")
    .unwrap();
    let application = server_router(state_for(&config), Router::new(), Router::new());
    let request = Request::post("/v1/decisions")
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(LIST_BODY))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    error_fields(&bytes, "invalid_request_error", Some("request_body"), "400");
}

// With an authenticated caller already installed, B8276 handles the same list on all four paths.
#[rstest::rstest]
#[case::systemone("/systemone")]
#[case::v1_systemone("/v1/systemone")]
#[case::decisions("/decisions")]
#[case::v1_decisions("/v1/decisions")]
#[tokio::test]
async fn the_inference_mount_answers_the_decisions_paths(#[case] path: &str) {
    let state = state_for(&empty_config());
    let (status, bytes) = send(mounted(&state, master_caller()), path, Some(LIST_BODY)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains("Invalid Decisions request"), "{text}");
}

const SEARCH_REPLY: &str =
    r#"{"results":[{"title":"Rust","url":"https://example.org/rust","content":"Found"}]}"#;
const SEARCH_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn mounted(state: &Arc<ServerState>, caller: AuthContext) -> Router {
    let calls = router_calls(state).unwrap();
    let app = inference::mount(Router::new(), state, &calls);
    app.layer(Extension(caller))
}

fn install_tools(state: &ServerState, tools: Vec<SearchToolEntry>) {
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.search_tools = tools;
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

async fn send(app: Router, path: &str, body: Option<&str>) -> (StatusCode, Bytes) {
    let request = body
        .map_or_else(
            || Request::get(path).body(Body::empty()),
            |text| {
                Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(text.to_owned()))
            },
        )
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, bytes)
}

#[rstest::rstest]
#[case::short("/search/tools")]
#[case::versioned("/v1/search/tools")]
#[tokio::test]
async fn lists_live_tools(#[case] path: &str) {
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    let (status, before) = send(app.clone(), path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before.as_ref(), br#"{"object":"list","data":[]}"#);
    install_tools(&state, vec![search_tool("docs")]);
    let (listed, after) = send(app, path, None).await;
    assert_eq!(listed, StatusCode::OK);
    assert_eq!(
        after.as_ref(),
        br#"{"object":"list","data":[{"search_tool_name":"docs","search_provider":"tavily"}]}"#
    );
}

#[rstest::rstest]
#[case::named("/search/docs", "other")]
#[case::versioned_named("/v1/search/docs", "other")]
#[case::body("/search", "docs")]
#[case::versioned_body("/v1/search", "docs")]
#[tokio::test]
async fn routes_search(#[case] path: &str, #[case] name: &str) {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let state = state_for(&empty_config());
    let mut tool = search_tool("docs");
    tool.litellm_params.api_base = Some(format!("http://{}/chosen", mock.address));
    tool.litellm_params.api_key = Some(SecretString::from("chosen-key"));
    tool.litellm_params.extra =
        serde_json::from_str(r#"{"max_results":5,"topic":"news"}"#).unwrap();
    install_tools(&state, vec![tool]);
    let request = format!(
        r#"{{"search_tool_name":"{name}","search_provider":"other","query":["rust","news"],"max_results":2,"model_group_retry_policy":{{"docs":{{"RateLimitErrorRetries":1}}}},"country":"US","search_domain_filter":["example.org"]}}"#
    );
    let (status, bytes) = send(mounted(&state, master_caller()), path, Some(&request)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let answer: SearchResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.results.first().unwrap().snippet, "Found");
    assert!(!answer.extra.contains_key("_hidden_params"));
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /chosen/search HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer chosen-key")
    );
    let body: IndexMap<String, JsonData> = serde_json::from_str(&sent.body).unwrap();
    let expected = r#"{"query":"rust news","max_results":2,"country":"us","include_domains":["example.org"],"topic":"news"}"#;
    assert_eq!(
        body,
        serde_json::from_str::<IndexMap<String, JsonData>>(expected).unwrap()
    );
}

#[tokio::test]
async fn direct_search_uses_live_key() {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    state.shared.live_secrets.environment.lock().await.extend([
        (
            "TAVILY_API_BASE".to_owned(),
            format!("http://{}", mock.address),
        ),
        ("TAVILY_API_KEY".to_owned(), "live-key".to_owned()),
    ]);
    let body = r#"{"search_provider":"tavily","query":"rust"}"#;
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /search HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer live-key")
    );
}

#[tokio::test]
async fn unknown_tool_runs_failure_hook() {
    let state = state_for(&empty_config());
    install_tools(&state, Vec::new());
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let app = mounted(&state, master_caller());
    let body = Some(r#"{"query":"rust","num_retries":0}"#);
    let (status, bytes) = send(app.clone(), "/v1/search/missing", body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{bytes:?}");
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains("missing"), "{text}");
    assert!(text.contains("internal_server_error"), "{text}");
    let recorded = hooks.calls();
    assert_eq!(
        recorded.during,
        vec![HookCallType::Known(CallType::Asearch)]
    );
    assert_eq!(recorded.failures, 1);
    hooks.set_failure(Some(HttpException {
        status: 403,
        detail: "denied".to_owned(),
    }));
    let (replacement, denied) = send(app, "/search/missing", body).await;
    assert_eq!(replacement, StatusCode::FORBIDDEN);
    assert!(str::from_utf8(&denied).unwrap().contains("denied"));
}

#[tokio::test]
async fn search_hooks_can_refuse() {
    let state = state_for(&empty_config());
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(ProxyHookError::Http {
        status: 429,
        detail: "rate limited".to_owned(),
    }));
    install_hooks_service(&state.shared.proxy_logging, hooks);
    let (status, bytes) = send(
        mounted(&state, master_caller()),
        "/search",
        Some(r#"{"query":"rust"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{bytes:?}");
}

#[tokio::test]
async fn search_checks_mock_gate() {
    let state = state_for(&empty_config());
    let body = r#"{"query":"rust","mock_testing_fallbacks":true}"#;
    let (status, bytes) = send(mounted(&state, master_caller()), "/search/web", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    assert!(
        str::from_utf8(&bytes)
            .unwrap()
            .contains("mock_testing_fallbacks")
    );
}

#[tokio::test]
async fn team_read_needs_the_database() {
    let teams = ServerTeams {
        server: state_for(&empty_config()),
    };
    assert!(matches!(
        teams.team_object("team-1").await,
        Err(TeamLookupError::NoDatabase)
    ));
}

#[rstest::rstest]
#[case::named("/search/other-tool")]
#[case::model("/search")]
#[tokio::test]
async fn denied_tool_stays_denied(#[case] path: &str) {
    let state = state_for(&empty_config());
    install_tools(&state, vec![search_tool("other-tool")]);
    let caller = caller_through_key_stage(RESTRICTED_KEY);
    let body = r#"{"model":"other-tool","query":"q","num_retries":0}"#;
    let (status, bytes) = send(mounted(&state, caller), path, Some(body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{bytes:?}");
    let message = str::from_utf8(&bytes).unwrap();
    assert!(message.contains("key_model_access_denied"), "{message}");
    assert!(message.contains("search_tool_name"), "{message}");
}

#[rstest::rstest]
#[case::missing_provider(r#"{"query":"rust"}"#, "search_provider")]
#[case::body_url(
    r#"{"query":"rust","search_provider":"tavily","api_base":"https://example.org"}"#,
    "api_base"
)]
#[case::missing_query(r#"{"search_provider":"tavily"}"#, "query")]
#[case::bad_timeout(
    r#"{"search_provider":"tavily","query":"rust","timeout":-1}"#,
    "timeout"
)]
#[case::bad_limit(
    r#"{"search_provider":"tavily","query":"rust","max_results":"all"}"#,
    "max_results"
)]
#[tokio::test]
async fn invalid_direct_search(#[case] body: &str, #[case] field: &str) {
    let state = state_for(&empty_config());
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/v1/search", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    let message = str::from_utf8(&bytes).unwrap();
    assert!(message.contains(field), "{message}");
}

#[tokio::test]
async fn search_retries_another_tool() {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let state = state_for(&empty_config());
    let mut tool = search_tool("docs");
    tool.litellm_params.api_base = Some(format!("http://{}", mock.address));
    tool.litellm_params.api_key = Some(SecretString::from("chosen-key"));
    install_tools(&state, vec![tool]);
    let app = mounted(&state, master_caller());
    let body = r#"{"query":"rust","num_retries":0,"router_settings_override":{"fallbacks":[{"missing":["docs"]}]}}"#;
    let (status, bytes) = send(app, "/search/missing", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let upstream = mock.finish().unwrap();
    assert_eq!(upstream.line, "POST /search HTTP/1.1");
    assert!(!upstream.body.contains("missing"), "{}", upstream.body);
}

#[tokio::test]
async fn direct_search_uses_cli_base() {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.cli.cli_overrides.api_base = Some(format!("http://{}/cli", mock.address));
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_success(Ok(JsonValue::String("checked".to_owned())));
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let app = mounted(&state, master_caller());
    let body = r#"{"query":"rust","search_provider":"tavily","api_key":"caller-key","api_base":"https://example.org"}"#;
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(bytes.as_ref(), br#""checked""#);
    assert_eq!(hooks.calls().successes, 1);
    let upstream = mock.finish().unwrap();
    assert_eq!(upstream.line, "POST /cli/search HTTP/1.1");
    assert!(
        upstream
            .head
            .to_lowercase()
            .contains("authorization: bearer caller-key")
    );
}

#[tokio::test]
async fn model_only_checks_the_team() {
    let state = state_for(&empty_config());
    install_tools(&state, Vec::new());
    let caller = caller_through_key_stage(RESTRICTED_KEY);
    let body = r#"{"model":"allowed-tool","query":"q","num_retries":0}"#;
    let (status, bytes) = send(mounted(&state, caller), "/search", Some(body)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{bytes:?}");
    let message = str::from_utf8(&bytes).unwrap();
    assert!(message.contains("No DB Connected"), "{message}");
}

#[tokio::test]
async fn empty_tool_cannot_pick_a_model() {
    let state = state_for(&empty_config());
    install_tools(&state, Vec::new());
    let body = r#"{"search_tool_name":"","model":"docs","query":"q","num_retries":0}"#;
    let app = mounted(&state, master_caller());
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{bytes:?}");
    let message = str::from_utf8(&bytes).unwrap();
    assert!(
        message.contains("search_tool_name or model parameter is required"),
        "{message}"
    );
}

enum TeamAnswer {
    Granted,
    Missing,
    Ambiguous,
    Unavailable,
}

#[async_trait]
impl SearchTeamLookup for TeamAnswer {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        assert_eq!(team_id, "team-1");
        match self {
            Self::Granted => Ok(LiteLLMTeamTableCachedObj {
                team: serde_json::from_str(RESTRICTED_TEAM).unwrap(),
                last_refreshed_at: None,
            }),
            Self::Missing => Err(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            }),
            Self::Ambiguous => Err(TeamLookupError::AliasAmbiguous {
                team_alias: "ambiguous".to_owned(),
            }),
            Self::Unavailable => Err(TeamLookupError::AccessPolicyUnavailable {
                access_group_id: "group".to_owned(),
                cause: Box::new(TeamFailure::Throttled),
            }),
        }
    }
}

fn team_app(state: &Arc<ServerState>, answer: TeamAnswer) -> Router {
    let calls = router_calls(state).unwrap();
    let users = Arc::new(UserRouterSource {
        state: Arc::clone(state),
    });
    let app = super::search_router(users, &calls, Arc::new(answer));
    app.layer(Extension(caller_through_key_stage(RESTRICTED_KEY)))
}

#[rstest::rstest]
#[case::absent(r#"{"query":"rust"}"#)]
#[case::null(r#"{"model":null,"query":"rust"}"#)]
#[tokio::test]
async fn team_default_search(#[case] body: &str) {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let state = state_for(&empty_config());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let deployment = r#"{
        "model_name":"internal",
        "litellm_params":{"model":"openai/gpt-4o","api_key":"deployment-key"},
        "model_info":{"id":"team-deployment","team_id":"team-1","team_public_model_name":"allowed-tool"}
    }"#;
    parts
        .entries
        .push(serde_json::from_str(deployment).unwrap());
    let mut tool = search_tool("allowed-tool");
    tool.litellm_params.api_base = Some(format!("http://{}/team", mock.address));
    tool.litellm_params.api_key = Some(SecretString::from("team-key"));
    parts.search_tools.push(tool);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let app = team_app(&state, TeamAnswer::Granted);
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /team/search HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer team-key")
    );
}

#[derive(Deserialize)]
struct SearchFailure {
    error: SearchFailureBody,
}

#[derive(Deserialize)]
struct SearchFailureBody {
    message: String,
    code: String,
}

#[rstest::rstest]
#[case::missing(
    TeamAnswer::Missing,
    StatusCode::NOT_FOUND,
    r#"{"error":"Team doesn't exist in db. Team=team-1. Create team via `/team/new` call."}"#
)]
#[case::ambiguous(
    TeamAnswer::Ambiguous,
    StatusCode::BAD_REQUEST,
    r#"{"error":"Multiple teams found with alias 'ambiguous'. Please use team_id_jwt_field instead or ensure team aliases are unique."}"#
)]
#[case::unavailable(
    TeamAnswer::Unavailable,
    StatusCode::SERVICE_UNAVAILABLE,
    "Access group policy is unavailable"
)]
#[tokio::test]
async fn model_search_team_failure(
    #[case] answer: TeamAnswer,
    #[case] expected: StatusCode,
    #[case] detail: &str,
) {
    let state = state_for(&empty_config());
    install_tools(&state, Vec::new());
    let body = r#"{"model":"allowed-tool","query":"q","num_retries":0}"#;
    let app = team_app(&state, answer);
    let (status, bytes) = send(app, "/search", Some(body)).await;
    assert_eq!(status, expected, "{bytes:?}");
    let response: SearchFailure = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response.error.message, detail);
    assert_eq!(response.error.code, expected.as_str());
}
