use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_create::error::ListingFailure;
use betterlite_core::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing as _, ToolListingRequest, ToolsetLookupRequest,
};
use betterlite_core::api::responses_mcp_dispatch::interception::DispatchPolicy as _;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use chrono::Utc;
use tower::ServiceExt as _;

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
    let upstream = serve_each(answers).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-store".to_owned()),
        ("OPENAI_API_BASE".to_owned(), base.clone()),
    ]);
    let config = ConfigLoader { lookup: lookup.clone() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: '{base}', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n"
    )).unwrap();
    let server = state_in(&config, lookup);
    *server.shared.vector_stores.stores.write().unwrap() = registry;
    let app = router(server, Router::new(), Router::new());
    let request = Request::post(path)
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(payload.to_owned()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    (body, upstream.finish().unwrap())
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
