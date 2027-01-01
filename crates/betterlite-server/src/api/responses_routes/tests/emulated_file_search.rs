use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, response::Parts};
use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_create::error::{
    InterceptionCause, InterceptionError, ListingFailure, RoundError,
};
use betterlite_core::api::responses_file_search_loop::error::FileSearchLoopError;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing as _, ToolListingRequest, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_dispatch::{
    error::ResponsesMcpDispatchError, interception::DispatchPolicy as _,
};
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::routes::CallType;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use chrono::Utc;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::api::responses_routes::continuation::{ContinuationError, logging};
use crate::api::responses_routes::dispatch::model_rejection;
use crate::api::responses_routes::file_search::{SearchListing, discovery};
use crate::app::mcp::llm_tools::McpLlmTools;
use crate::app::mcp::state::McpState;
use crate::routes::chat::call_hooks::tests::json;
use crate::routes::tests::{empty_config, router, state_for, state_in, state_over};
use crate::shared_ports::tests::support::dead_store;

const FIRST: &str = r#"{
    "id":"chatcmpl-first","object":"chat.completion","created":1741476542,"model":"gpt-4o",
    "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[
        {"id":"call_1","type":"function","function":{"name":"litellm_file_search",
        "arguments":"{\"queries\":[\"opening times\"],\"vector_store_id\":\"vs_a\"}"}}
    ]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}
}"#;
const PAGE: &str = r#"{
    "object":"vector_store.search_results.page","search_query":"opening times",
    "data":[{"score":0.875,"file_id":"file_1","filename":"hours.txt","attributes":{},
    "content":[{"type":"text","text":"Weekdays from nine to five"}]}]
}"#;
const LAST: &str = r#"{
    "id":"chatcmpl-last","object":"chat.completion","created":1741476543,"model":"gpt-4o",
    "choices":[{"index":0,"message":{"role":"assistant","content":"Final answer"},"finish_reason":"stop"}],
    "usage":{"prompt_tokens":7,"completion_tokens":2,"total_tokens":9}
}"#;
const REQUEST: &str = r#"{
    "model":"gpt-4o","input":"When are you open?","use_chat_completions_api":true,
    "tools":[{"type":"file_search","vector_store_ids":["vs_a"]}],"include":["file_search_call.results"]
}"#;
const JSON: &[(&str, &str)] = &[("content-type", "application/json")];

async fn exchange(
    path: &str,
    payload: &str,
    answers: Vec<Vec<u8>>,
    registry: Option<VectorStoreRegistry>,
) -> (JsonValue, Vec<Captured>) {
    let (parts, body, calls) = post(path, payload, answers, registry, "openai/gpt-4o").await;
    assert_eq!(parts.status, StatusCode::OK, "{body}");
    (body, calls)
}

async fn post(
    path: &str,
    payload: &str,
    answers: Vec<Vec<u8>>,
    registry: Option<VectorStoreRegistry>,
    model: &str,
) -> (Parts, JsonValue, Vec<Captured>) {
    let upstream = serve_each(answers).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-store".to_owned()),
        ("OPENAI_API_BASE".to_owned(), base.clone()),
    ]);
    let config = ConfigLoader { lookup: lookup.clone() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: {model}, api_base: '{base}', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nrouter_settings: {{num_retries: 0}}\n"
    )).unwrap();
    let server = state_in(&config, lookup);
    super::install(&server);
    *server.shared.vector_stores.stores.write().unwrap() = registry;
    let app = router(server, Router::new(), Router::new());
    let request = Request::post(path)
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let (parts, response) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(response, 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    (parts, body, upstream.finish().unwrap())
}

fn script(page: Vec<u8>) -> Vec<Vec<u8>> {
    vec![
        reply("200 OK", JSON, FIRST),
        page,
        reply("200 OK", JSON, LAST),
    ]
}

fn assert_rounds(calls: &[Captured], key: &str, output: &str) {
    let [first, store, last] = calls else {
        panic!("expected chat, search, chat")
    };
    assert_eq!(first.line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(last.line, first.line);
    assert!(first.head.contains("Bearer sk-provider"));
    assert!(last.head.contains("Bearer sk-provider"));
    let initial: JsonValue = serde_json::from_str(&first.body).unwrap();
    assert_eq!(initial["tools"][0]["type"], "function");
    assert_eq!(
        initial["tools"][0]["function"]["name"],
        "litellm_file_search"
    );
    assert_eq!(initial["model"], "gpt-4o");
    assert_eq!(store.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert!(store.head.contains(&format!("Bearer {key}\r\n")));
    assert!(
        store
            .head
            .to_ascii_lowercase()
            .contains("openai-beta: assistants=v2")
    );
    let sent: JsonValue = serde_json::from_str(&store.body).unwrap();
    assert_eq!(
        sent,
        json!({"query":"opening times","filters":null,"max_num_results":null,"ranking_options":null,"rewrite_query":null})
    );
    let follow: JsonValue = serde_json::from_str(&last.body).unwrap();
    assert_eq!(follow["model"], "gpt-4o");
    let tool = follow["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(tool["role"], "tool");
    assert_eq!(tool["tool_call_id"], "call_1");
    assert_eq!(tool["content"], output);
}

const TOOL_OUTPUT: &str =
    "[Result 1 | hours.txt | file_id=file_1 | score=0.875]\nWeekdays from nine to five";

#[tokio::test]
async fn emulated_search_reaches_store() {
    let (answer, calls) = exchange(
        "/v1/responses",
        REQUEST,
        script(reply("200 OK", JSON, PAGE)),
        None,
    )
    .await;
    assert_rounds(&calls, "sk-store", TOOL_OUTPUT);
    let output = &answer["output"];
    assert_eq!(output[0]["type"], "file_search_call");
    assert_eq!(output[0]["status"], "completed");
    assert_eq!(output[0]["queries"], json!(["opening times"]));
    assert_eq!(
        output[0]["search_results"][0]["text"],
        "Weekdays from nine to five"
    );
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[1]["content"][0]["text"], "Final answer");
    assert_eq!(
        output[1]["content"][0]["annotations"][0]["file_id"],
        "file_1"
    );
}

#[tokio::test]
async fn emulated_search_failure_is_skipped() {
    let error = reply(
        "500 Internal Server Error",
        JSON,
        r#"{"error":{"message":"unavailable"}}"#,
    );
    let (answer, calls) = exchange("/responses", REQUEST, script(error), None).await;
    assert_rounds(&calls, "sk-store", "No results found in the vector store.");
    assert_eq!(answer["output"][0]["type"], "file_search_call");
    assert!(answer["output"][0]["search_results"].is_null());
    let part = &answer["output"][1]["content"][0];
    assert_eq!(part["text"], "Final answer");
    assert_eq!(part["annotations"], json!([]));
}

#[tokio::test]
async fn registered_store_credentials_reach_search() {
    let entry = CredentialEntry {
        credential_name: "notes".to_owned(),
        credential_values: serde_json::from_str(r#"{"api_key":"sk-registered"}"#).unwrap(),
    };
    let registry = VectorStoreRegistry {
        stores: serde_json::from_str(r#"[{"vector_store_id":"vs_a","custom_llm_provider":"openai","litellm_credential_name":"notes"}]"#).unwrap(),
        credentials: Arc::new(CredentialSnapshot::new(vec![entry])),
        clock: Arc::new(Utc::now),
    };
    let (_, calls) = exchange(
        "/openai/v1/responses",
        REQUEST,
        script(reply("200 OK", JSON, PAGE)),
        Some(registry),
    )
    .await;
    assert_rounds(&calls, "sk-registered", TOOL_OUTPUT);
}

#[tokio::test]
async fn unrequested_store_is_replaced() {
    let outside = FIRST.replace("vs_a", "vs_unrequested");
    let answers = vec![
        reply("200 OK", JSON, &outside),
        reply("200 OK", JSON, PAGE),
        reply("200 OK", JSON, LAST),
    ];
    let (_, calls) = exchange("/v1/responses", REQUEST, answers, None).await;
    assert_rounds(&calls, "sk-store", TOOL_OUTPUT);
}

#[tokio::test]
async fn no_function_call_needs_only_one_round() {
    let (answer, calls) = exchange(
        "/responses",
        REQUEST,
        vec![reply("200 OK", JSON, LAST)],
        None,
    )
    .await;
    assert_eq!(calls.len(), 1);
    assert_eq!(answer["output"][0]["type"], "file_search_call");
    assert_eq!(answer["output"][1]["content"][0]["text"], "Final answer");
}

#[tokio::test]
async fn search_listing_preserves_principal_and_database() {
    let stores = RoutedStores::writer_only(Arc::new(dead_store()));
    let state = state_over(&empty_config(), Some(stores));
    let area = McpState::shared(&state);
    let mut tools = McpLlmTools::from_state(&state);
    tools.snapshot(&area).await;
    let fields = serde_json::from_str(r#"{"team_id":"ops","user_id":"member"}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    tools.key = Some(Arc::new(key));
    let listing = discovery(&tools, ApiLimits::default()).listing;
    assert!(listing.has_database());
    let mut facts = PrincipalFacts::default();
    listing.principal(&mut facts).unwrap();
    assert_eq!(facts.team_id.as_deref(), Some("ops"));
    assert_eq!(facts.user_id.as_deref(), Some("member"));
}

#[tokio::test]
async fn search_listing_propagates_missing_mcp_access() {
    let state = state_for(&empty_config());
    let tools = McpLlmTools::from_state(&state);
    let listing = discovery(&tools, ApiLimits::default()).listing;
    drop(state);
    assert!(!listing.has_database());
    let request = ToolListingRequest {
        auth: None,
        permissions: None,
        servers: None,
        mcp_auth_header: None,
        mcp_server_auth_headers: None,
        raw_headers: None,
        litellm_trace_id: None,
        request_tags: &[],
        log_list_tools_to_spendlogs: false,
        list_tools_log_source: "responses",
    };
    let servers = AllowedServersRequest {
        auth: None,
        permissions: None,
        servers: None,
    };
    let toolset = ToolsetLookupRequest {
        auth: None,
        name: "notes",
    };
    let failure = listing.list_tools(&request).await.unwrap_err();
    assert!(matches!(
        SearchListing::listing(failure),
        ListingFailure::Access(_)
    ));
    assert!(listing.allowed_servers(&servers).await.is_err());
    assert!(listing.lookup_toolset(&toolset).await.is_err());
}

#[tokio::test]
async fn native_search_stays_on_responses() {
    let payload = REQUEST.replace("true", "false");
    let answers = vec![reply("200 OK", JSON, super::RESPONSE)];
    let (_, calls) = exchange("/v1/responses", &payload, answers, None).await;
    let [call] = calls.as_slice() else {
        panic!("expected a single native request")
    };
    assert_eq!(call.line, "POST /v1/responses HTTP/1.1");
    let sent: JsonValue = serde_json::from_str(&call.body).unwrap();
    assert_eq!(sent["tools"][0]["type"], "file_search");
    assert_eq!(sent["tools"][0]["vector_store_ids"], json!(["vs_a"]));
}

#[tokio::test]
async fn queries_search_only_the_requested_stores_in_order() {
    let payload = REQUEST.replace("vs_a", r#"vs_a","vs_b"#);
    let initial = FIRST
        .replace("vs_a", "unrequested")
        .replace("opening times", r#"opening times\",\"closing times"#);
    let answers = vec![
        reply("200 OK", JSON, &initial),
        reply(
            "500 Internal Server Error",
            JSON,
            r#"{"error":{"message":"unavailable"}}"#,
        ),
        reply("200 OK", JSON, PAGE),
        reply("200 OK", JSON, PAGE),
        reply("200 OK", JSON, PAGE),
        reply("200 OK", JSON, LAST),
    ];
    let (answer, calls) = exchange("/responses", &payload, answers, None).await;
    let [_, first, second, third, fourth, _] = calls.as_slice() else {
        panic!("expected two searches per query")
    };
    assert_eq!(first.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert_eq!(second.line, "POST /v1/vector_stores/vs_b/search HTTP/1.1");
    assert_eq!(third.line, first.line);
    assert_eq!(fourth.line, second.line);
    assert_eq!(first.body, second.body);
    assert_eq!(third.body, fourth.body);
    let opening: JsonValue = serde_json::from_str(&first.body).unwrap();
    let closing: JsonValue = serde_json::from_str(&third.body).unwrap();
    assert_eq!(opening["query"], "opening times");
    assert_eq!(closing["query"], "closing times");
    let results = answer["output"][0]["search_results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
}

async fn fireworks_rejection(mut answers: Vec<Vec<u8>>) -> Vec<Captured> {
    let rejected = [
        JSON[0],
        ("x-request-id", "fireworks-rejected"),
        ("x-ratelimit-remaining-requests", "0"),
    ];
    answers.push(reply(
        "429 Too Many Requests",
        &rejected,
        r#"{"error":{"message":"slow down"}}"#,
    ));
    let model = "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct";
    let payload = REQUEST.replace("true", "false");
    let (parts, body, calls) = post("/v1/responses", &payload, answers, None, model).await;
    assert_eq!(parts.status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(
        parts.headers["llm_provider-x-request-id"],
        "fireworks-rejected"
    );
    assert_eq!(parts.headers["x-ratelimit-remaining-requests"], "0");
    let error = &body["error"];
    assert_eq!(error["type"], "rate_limit_error");
    assert_eq!(error["code"], "429");
    assert!(error["param"].is_null());
    assert!(error["message"].as_str().unwrap().contains("slow down"));
    calls
}

#[tokio::test]
async fn rejected_first_model_round() {
    let calls = fireworks_rejection(Vec::new()).await;
    let [first] = calls.as_slice() else {
        panic!("a failed first round must end the request")
    };
    assert_eq!(first.line, "POST /v1/responses HTTP/1.1");
    let sent: JsonValue = serde_json::from_str(&first.body).unwrap();
    assert_eq!(sent["tools"][0]["name"], "litellm_file_search");
}

#[tokio::test]
async fn rejected_follow_up_model_round() {
    let initial = r#"{
        "id":"resp_first","object":"response","created_at":1741476542,"status":"completed",
        "model":"accounts/fireworks/models/llama-v3p1-8b-instruct",
        "output":[{"type":"function_call","id":"fc_fs","call_id":"call_1","status":"completed",
        "name":"litellm_file_search","arguments":"{\"queries\":[\"opening times\"]}"}],
        "parallel_tool_calls":true,"tools":[],"tool_choice":"auto",
        "usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}
    }"#;
    let accepted = [
        JSON[0],
        ("x-request-id", "fireworks-accepted"),
        ("x-ratelimit-remaining-requests", "1"),
    ];
    let calls = fireworks_rejection(vec![
        reply("200 OK", &accepted, initial),
        reply("200 OK", JSON, PAGE),
    ])
    .await;
    let [first, store, last] = calls.as_slice() else {
        panic!("expected both model calls and the intervening search")
    };
    assert_eq!(first.line, "POST /v1/responses HTTP/1.1");
    assert_eq!(store.line, "POST /v1/vector_stores/vs_a/search HTTP/1.1");
    assert_eq!(last.line, first.line);
    assert!(last.body.contains("Weekdays from nine to five"));
}

#[test]
fn rejection_keeps_provider_fields() {
    let rejected = DispatchError::Rejected {
        status: 422,
        error_type: "invalid_request_error".to_owned(),
        param: Some("input".to_owned()),
        code: "unsupported_input".to_owned(),
        message: "unsupported content".to_owned(),
    };
    let failed = FileSearchLoopError::FollowUp(RoundError::Dispatch(rejected));
    let source = InterceptionCause::Dispatch(ResponsesMcpDispatchError::FileSearch(failed));
    let failure = model_rejection(&InterceptionError {
        message: source.to_string(),
        source: Some(Box::new(source)),
    })
    .unwrap();
    assert_eq!(failure.status, 422);
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(failure.param.as_deref(), Some("input"));
    assert_eq!(failure.code.as_deref(), Some("unsupported_input"));
    assert_eq!(failure.message, "unsupported content");
    assert!(failure.not_built.is_none());
}

#[test]
fn empty_rejection_type_is_absent() {
    let rejected = DispatchError::Rejected {
        status: 429,
        error_type: String::new(),
        param: None,
        code: "429".to_owned(),
        message: "slow down".to_owned(),
    };
    let failed = FileSearchLoopError::FirstCall(RoundError::Dispatch(rejected));
    let source = InterceptionCause::Dispatch(ResponsesMcpDispatchError::FileSearch(failed));
    let rejection = InterceptionError {
        message: source.to_string(),
        source: Some(Box::new(source)),
    };
    let failure = model_rejection(&rejection).unwrap();
    assert!(failure.error_type.is_none());
    assert!(failure.param.is_none());
    assert_eq!(failure.status, 429);
    assert_eq!(failure.code.as_deref(), Some("429"));
}

#[test]
fn other_errors_keep_sdk_projection() {
    let failed = FileSearchLoopError::FirstCall(RoundError::Dispatch(DispatchError::NotBuilt {
        entry: "example",
    }));
    let source = InterceptionCause::Dispatch(ResponsesMcpDispatchError::FileSearch(failed));
    let mut error = InterceptionError {
        message: source.to_string(),
        source: Some(Box::new(source)),
    };
    assert!(model_rejection(&error).is_none());
    error.source = Some(Box::new(InterceptionCause::Dispatch(
        ResponsesMcpDispatchError::FileSearch(FileSearchLoopError::ArgumentsNotObject),
    )));
    assert!(model_rejection(&error).is_none());
    error.source = None;
    assert!(model_rejection(&error).is_none());
}

#[tokio::test]
async fn nested_logs_use_gateway_sources() {
    let mut server = state_for(&empty_config());
    let state = Arc::get_mut(&mut server).unwrap();
    let executor = Arc::get_mut(&mut state.executor).unwrap();
    executor.clock = || 1_706_745_600;
    executor.next_id = || Uuid::from_u128(42);
    let expected = Uuid::from_u128(42).to_string();
    let search = logging(&server, "", CallType::Asearch, None).unwrap();
    assert_eq!(search.call_type, "asearch");
    assert_eq!(search.start_time.timestamp(), 1_706_745_600);
    assert_eq!(search.litellm_call_id, expected);
    assert_eq!(search.function_id, expected);
    assert_eq!(search.litellm_trace_id, expected);
    let continuation = logging(&server, "gpt-4o", CallType::Aresponses, Some("parent")).unwrap();
    assert_eq!(continuation.call_type, "aresponses");
    assert_eq!(continuation.start_time, search.start_time);
    assert_eq!(continuation.litellm_call_id, "parent");
    assert_eq!(continuation.function_id, expected);
    assert_eq!(continuation.litellm_trace_id, expected);
}

#[tokio::test]
async fn invalid_log_time_is_an_error() {
    let mut server = state_for(&empty_config());
    let state = Arc::get_mut(&mut server).unwrap();
    Arc::get_mut(&mut state.executor).unwrap().clock = || u64::MAX;
    assert!(matches!(
        logging(&server, "", CallType::Asearch, None),
        Err(ContinuationError::Timestamp)
    ));
}
