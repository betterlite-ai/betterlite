#![cfg(test)]

mod blocked_create_body_and_stream;
mod call_hooks;
mod create_route_aliases;
mod create_stream_failure_and_security;
mod emulated_file_search;
mod failure_log;
mod failure_reporter;
mod live_keys;
mod polling_admission_and_owner;
mod router_recovery;
mod session_history;
mod subscription;
mod success_log;
mod tool_call_scopes;

use self::create_stream_failure_and_security::{Pace, Terminal, parse_events};

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::str::from_utf8;
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_core::cost::prepare::BillingTokenCounter as _;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::tests::router;
use crate::routes::tests::{state_for as bare_state, state_in};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;

use crate::app::inference::router_calls::calls_over;
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_http_fixture::server::serve_each;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use std::sync::Arc;
use std::{net::SocketAddr, sync::Mutex};

fn install(state: &ServerState) {
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
}

fn state_for(config: &Config) -> Arc<ServerState> {
    let state = bare_state(config);
    install(&state);
    state
}

// intake keeps a client mock_response only for a key or team whose metadata allows it, never for the master key, as add_litellm_data_to_request does
const MOCK_KEY: &str = r#"{"metadata":{"allow_client_mock_response":true}}"#;

const RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","phase":null,"content":[{"type":"output_text","text":"hello","annotations":[],"logprobs":null}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;

#[tokio::test]
async fn openai_provider_operation() {
    provider_exchange("openai/gpt-4o", "/v1/responses", Some("sk-provider")).await;
    create_stream_failure_and_security::stream_exchange(Terminal::Completed, Pace::Immediate).await;
}

#[tokio::test]
async fn hosted_vllm_provider_operation() {
    provider_exchange("hosted_vllm/test-responses", "/v1/responses", None).await;
}

async fn provider_exchange(model: &str, path: &str, key: Option<&str>) {
    let (router, upstream) = provider_fixture(model, key);
    let response = router
        .oneshot(
            Request::post(path)
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .header("x-litellm-call-id", "call-a")
                .body(Body::from(format!(
                    r#"{{"model":"{model}","input":"hello","enable_tag_filtering":true,"tools":[{{"type":"file_search","vector_store_ids":["vs_a"]}}]}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_provider_response(response, model).await;
    assert_provider_request(&upstream.finish().unwrap(), key);
}

// Keyless and non-bearer requests are answered by the shared auth stage around the route.
#[rstest]
#[case::missing_input(
    None,
    "{}",
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::null_input(
    None,
    r#"{"input":null}"#,
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::background_missing_input(
    None,
    r#"{"background":true}"#,
    (400, "invalid_request_error", "input", "/responses: Missing required parameter: 'input'.")
)]
#[case::empty_input(
    Some(MOCK_KEY),
    r#"{"model":"gpt-4o","input":"","mock_response":"hello"}"#,
    (200, "", "", "")
)]
#[tokio::test]
async fn create_auth_and_required_input(
    #[case] caller: Option<&str>,
    #[case] body: &str,
    #[case] expected_fields: (u16, &str, &str, &str),
) {
    let (status, kind, param, message) = expected_fields;
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("model_list:\n  - model_name: gpt-4o\n    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider}\ngeneral_settings:\n  master_key: sk-test-master\n  dangerously_allow_mock_testing_request_params: true\nlitellm_settings:\n  responses:\n    background_mode:\n      polling_via_cache: all\nrouter_settings:\n  redis_url: redis://127.0.0.1:1\n").unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let builder = Request::post("/v1/responses").header("content-type", "application/json");
    // the auth stage keeps a caller the server already admitted
    let request = match caller {
        Some(fields) => builder.extension(caller_through_key_stage(fields)),
        None => builder.header("authorization", "Bearer sk-test-master"),
    };
    let response = app
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    if status == 200 {
        assert!(
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .contains("output_text")
        );
        return;
    }
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"{kind}","param":"{param}","code":"{status}"}}}}"#)).unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::queued("queued", 500, false)]
#[case::in_progress("in_progress", 500, false)]
#[case::completed("completed", 200, false)]
#[case::stream("completed", 200, true)]
#[tokio::test]
async fn native_background_without_managed_hook(
    #[case] status: &str,
    #[case] expected: u16,
    #[case] streaming: bool,
) {
    let upstream = background_fixture(status, streaming);
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello","background":true,"stream":{streaming}}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    if expected == 500 {
        assert_enterprise_failure(&bytes);
    }
    let captured = upstream.finish().unwrap();
    let sent: Json = serde_json::from_str(&captured.body).unwrap();
    let Json::Object(fields) = sent else {
        panic!("expected a request object")
    };
    assert_eq!(fields.get("background"), Some(&Json::Bool(true)));
}

fn provider_fixture(model: &str, key: Option<&str>) -> (Router, Serving) {
    response_fixture(model, key, RESPONSE)
}

fn response_fixture(model: &str, key: Option<&str>, response: &str) -> (Router, Serving) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], response),
        Duration::ZERO,
    )
    .unwrap();
    let credentials = key.map_or_else(String::new, |value| format!(", api_key: {value}"));
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: '{model}'\n    litellm_params: {{model: '{model}', api_base: 'http://{}/v1/'{credentials}}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let router = router(state_for(&config), Router::new(), Router::new());
    (router, upstream)
}

async fn assert_provider_response(response: Response, client_model: &str) {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "call-a"
    );
    assert_eq!(
        response.headers().get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        response
            .headers()
            .get("x-litellm-model-api-base")
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with("/v1/")
    );
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(RESPONSE).unwrap();
    let Json::Object(fields) = body else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(client_model.to_owned()))
    );
    let Json::Object(original) = expected else {
        panic!("expected a fixture object")
    };
    assert_eq!(fields.get("output"), original.get("output"));
}

fn assert_provider_request(captured: &CapturedRequest, key: Option<&str>) {
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
    assert!(captured.body.contains("hello"));
    assert!(captured.body.contains("file_search"));
    assert!(captured.body.contains("vs_a"));
    assert!(!captured.body.contains("enable_tag_filtering"));
    assert!(
        captured
            .head
            .contains(&format!("Bearer {}", key.unwrap_or("fake-api-key")))
    );
}

async fn answer_for(router: Router, model: &str) -> Response {
    router
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"{model}","input":"hello"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn typed_response_without_a_model_takes_the_client_model() {
    let missing = RESPONSE.replace(r#""model":"gpt-4o","#, "");
    assert!(!missing.contains(r#""model""#));
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), &missing);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn aliased_model_answers_with_the_client_model() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1/', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  model_alias_map:\n    client-model: gpt-4o\n", upstream.address
    )).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let response = answer_for(app, "client-model").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a Responses object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("client-model")))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn undecodable_response_keeps_its_fields_and_takes_the_client_model() {
    let body = r#"{"id":7,"created_at":1741476542,"model":"provider-model","output":[]}"#;
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), body);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let Json::Object(fields) = serde_json::from_slice::<Json>(&bytes).unwrap() else {
        panic!("expected a raw response object")
    };
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        fields.get("id"),
        Some(&Json::Number(serde_json::Number::from(7_i32)))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn undecodable_response_without_a_model_is_relayed_verbatim() {
    let body = r#"{"z":7,"id":7,"created_at":1741476542,"output":[]}"#;
    let (router, upstream) = response_fixture("gpt-4o", Some("sk-provider"), body);
    let response = answer_for(router, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), body);
    upstream.finish().unwrap();
}

fn background_fixture(status: &str, streaming: bool) -> Serving {
    let body = if streaming {
        format!(
            "data: {{\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\ndata: [DONE]\n\n"
        )
    } else {
        RESPONSE.replace("completed", status)
    };
    let content_type = if streaming {
        "text/event-stream"
    } else {
        "application/json"
    };
    serve(
        reply("200 OK", &[("content-type", content_type)], &body),
        Duration::ZERO,
    )
    .unwrap()
}

fn assert_enterprise_failure(bytes: &[u8]) {
    let actual: Json = serde_json::from_slice(bytes).unwrap();
    let message = format!("No module named '{}{}'", "litellm_", "enterprise");
    let failure: Json = serde_json::from_str(&format!(r#"{{"error":{{"message":"{message}","type":"internal_server_error","param":null,"code":"500"}}}}"#)).unwrap();
    assert_eq!(actual, failure);
}

// A terminal event without usage: LiteLLM estimates from the request input and the streamed text.
const BARE_RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto"}"#;

// A carried usage keeps the provider's detail object, and exclude_none drops only its null entry.
const CARRIED_RESPONSE: &str = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"input_tokens_details":{"cached_tokens":null},"output_tokens":3,"total_tokens":5}}"#;

const TEXT_DELTA: &str = r#"{"type":"response.output_text.delta","sequence_number":1,"item_id":"msg_a","output_index":0,"content_index":0,"delta":"hello"}"#;
const ARGS_DELTA: &str = r#"{"type":"response.function_call_arguments.delta","sequence_number":1,"item_id":"fc_a","output_index":1,"delta":"hello"}"#;

#[rstest]
#[case::completed("response.completed")]
#[case::incomplete("response.incomplete")]
#[tokio::test]
async fn stream_usage_estimate(#[case] terminal: &str) {
    let (events, _counter) =
        estimate_exchange(terminal, Some(TEXT_DELTA), None, BARE_RESPONSE).await;
    assert_terminal_usage(&events, 8, 1, "0.00003");
    let (args, _) =
        estimate_exchange("response.completed", Some(ARGS_DELTA), None, BARE_RESPONSE).await;
    assert_terminal_usage(&args, 8, 1, "0.00003");
    let (instructed, _) = estimate_exchange(
        "response.completed",
        Some(TEXT_DELTA),
        Some("hello"),
        BARE_RESPONSE,
    )
    .await;
    assert_terminal_usage(&instructed, 13, 1, "0.0000425");
    let (carried, _) = estimate_exchange(
        "response.completed",
        Some(TEXT_DELTA),
        None,
        CARRIED_RESPONSE,
    )
    .await;
    assert_carried_usage(&carried);
    let (failed, _) =
        estimate_exchange("response.failed", Some(TEXT_DELTA), None, BARE_RESPONSE).await;
    assert_no_terminal_usage(&failed);
    let (_, counter) =
        estimate_exchange("response.completed", Some(TEXT_DELTA), None, BARE_RESPONSE).await;
    let tokenizer = TokenizerCounter { counter };
    assert_eq!(
        tokenizer.count_text("gpt-4o", "hello world").await.unwrap(),
        2
    );
    assert_eq!(tokenizer.count_text("gpt-4o", "").await.unwrap(), 0);
}

async fn estimate_exchange(
    terminal_type: &str,
    delta: Option<&str>,
    instructions: Option<&str>,
    terminal_response: &str,
) -> (Vec<Json>, Arc<Counter>) {
    let stream = estimate_stream(terminal_type, delta, terminal_response);
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let state = state_for(&config);
    let counter = Arc::new(
        runtime_counter(
            &config,
            &Arc::new(state.executor.client.clone()),
            &Arc::new(CatalogStore::bundled()),
        )
        .unwrap(),
    );
    let app = router(state, Router::new(), Router::new()).layer(Extension(Arc::clone(&counter)));
    let instructions_field =
        instructions.map_or_else(String::new, |text| format!(r#","instructions":"{text}""#));
    let body = format!(r#"{{"model":"gpt-4o","input":"hello","stream":true{instructions_field}}}"#);
    let events = post_events(app, &body).await;
    upstream.finish().unwrap();
    (events, counter)
}

fn estimate_stream(terminal_type: &str, delta: Option<&str>, terminal_response: &str) -> String {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{BARE_RESPONSE}}}"#);
    let delta_frame = delta.map_or_else(String::new, |piece| format!("data: {piece}\n\n"));
    let terminal = format!(
        r#"{{"type":"{terminal_type}","sequence_number":2,"response":{terminal_response}}}"#
    );
    format!("data: {created}\n\n{delta_frame}data: {terminal}\n\ndata: [DONE]\n\n")
}

fn terminal_usage(events: &[Json]) -> &IndexMap<String, Json> {
    let Some(Json::Object(terminal)) = events.last() else {
        panic!("expected a terminal event")
    };
    let Some(Json::Object(response)) = terminal.get("response") else {
        panic!("expected a response body")
    };
    let Some(Json::Object(usage)) = response.get("usage") else {
        panic!("expected usage")
    };
    usage
}

fn assert_terminal_usage(events: &[Json], input_tokens: i64, output_tokens: i64, cost: &str) {
    let usage = terminal_usage(events);
    assert_eq!(usage.len(), 4);
    assert_eq!(
        usage.get("input_tokens"),
        Some(&Json::Number(serde_json::Number::from(input_tokens)))
    );
    assert_eq!(
        usage.get("output_tokens"),
        Some(&Json::Number(serde_json::Number::from(output_tokens)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(serde_json::Number::from(
            input_tokens.saturating_add(output_tokens)
        )))
    );
    assert_cost(usage, cost);
}

// The cost's decimal scale follows the rate scales, so its value is compared as a decimal number.
fn assert_cost(usage: &IndexMap<String, Json>, cost: &str) {
    let Some(Json::Number(number)) = usage.get("cost") else {
        panic!("expected a cost")
    };
    assert_eq!(
        Decimal::from_str(&number.to_string()).unwrap(),
        Decimal::from_str(cost).unwrap()
    );
}

fn assert_carried_usage(events: &[Json]) {
    let usage = terminal_usage(events);
    assert_eq!(usage.len(), 5);
    let Some(Json::Object(details)) = usage.get("input_tokens_details") else {
        panic!("expected the provider's token details")
    };
    assert!(details.is_empty());
    assert_eq!(
        usage.get("input_tokens"),
        Some(&Json::Number(serde_json::Number::from(2_i64)))
    );
    assert_eq!(
        usage.get("output_tokens"),
        Some(&Json::Number(serde_json::Number::from(3_i64)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(serde_json::Number::from(5_i64)))
    );
    assert_cost(usage, "0.000035");
}

fn assert_no_terminal_usage(events: &[Json]) {
    let Some(Json::Object(terminal)) = events.last() else {
        panic!("expected a terminal event")
    };
    let Some(Json::Object(response)) = terminal.get("response") else {
        panic!("expected a response body")
    };
    assert!(!response.contains_key("usage"));
}

fn cached_call_write() -> CacheWrite {
    CacheWrite {
        key: String::from("call_1"),
        value: ToolCallRecord {
            id: String::from("call_1"),
            kind: String::from("function"),
            function: FunctionRecord {
                name: String::from("lookup"),
                arguments: Json::Text(String::from("{}")),
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    }
}

fn master_view(state: &ServerState) -> Arc<DualLocalCache> {
    let caller = master_caller();
    let auth = caller
        .principal
        .source_key
        .0
        .as_ref()
        .expect("the master record");
    caller_tool_calls(
        &state.shared.tool_calls,
        state.config.general_settings.master_key.is_some(),
        Some(auth),
    )
}

fn other_key_view(state: &ServerState, api_key: &str) -> Arc<DualLocalCache> {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        String::from("api_key"),
        JsonData::String(api_key.to_owned()),
    )])))
    .expect("the key auth builds");
    caller_tool_calls(
        &state.shared.tool_calls,
        state.config.general_settings.master_key.is_some(),
        Some(&auth),
    )
}

async fn post_events(app: Router, body: &str) -> Vec<Json> {
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    parse_events(from_utf8(&bytes).unwrap())
}

#[tokio::test]
async fn input_tokens_route_reads_the_shared_tool_calls_cache() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let state = state_for(&config);
    store_tool_calls(master_view(&state).as_ref(), vec![cached_call_write()]);
    let app = router(state, Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses/input_tokens")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json =
        serde_json::from_str(r#"{"object":"response.input_tokens","input_tokens":16}"#).unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn stream_estimate_reads_the_shared_tool_calls_cache() {
    let stream = estimate_stream("response.completed", Some(TEXT_DELTA), BARE_RESPONSE);
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let state = state_for(&config);
    store_tool_calls(master_view(&state).as_ref(), vec![cached_call_write()]);
    let counter = Arc::new(
        runtime_counter(
            &config,
            &Arc::new(state.executor.client.clone()),
            &Arc::new(CatalogStore::bundled()),
        )
        .unwrap(),
    );
    let app = router(Arc::clone(&state), Router::new(), Router::new())
        .layer(Extension(Arc::clone(&counter)));
    let events = post_events(
        app,
        r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}],"stream":true}"#,
    )
    .await;
    upstream.finish().unwrap();
    assert_terminal_usage(&events, 16, 1, "0.00005");
}

const FAILURE: &str = r#"{"error":{"message":"try again","type":"server_error"}}"#;
const JSON_TYPE: [(&str, &str); 1] = [("content-type", "application/json")];

fn routed_server(primary: SocketAddr, backup: Option<SocketAddr>) -> Arc<ServerState> {
    let settings = if backup.is_some() {
        "num_retries: 0, fallbacks: [{primary: [backup]}]"
    } else {
        "num_retries: 1"
    };
    state_for(&router_config(primary, backup, settings))
}

fn router_config(primary: SocketAddr, backup: Option<SocketAddr>, settings: &str) -> Config {
    let secondary = backup.map_or_else(String::new,|address|format!(
        "  - model_name: backup\n    model_info: {{id: backup-id}}\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: http://{address}/v1, api_key: sk-backup}}\n"
    ));
    ConfigLoader {lookup:BTreeMap::<String,String>::new()}.load(&format!(
        "general_settings: {{master_key: sk-test-master, allow_client_side_credentials: true}}\nmodel_list:\n  - model_name: primary\n    model_info: {{id: primary-id}}\n    litellm_params: {{model: openai/gpt-4o, api_base: http://{primary}/v1, api_key: sk-primary}}\n{secondary}router_settings: {{retry_after: 0, {settings}}}\n"
    )).unwrap()
}

#[tokio::test]
async fn router_create_retries_a_server_error() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &JSON_TYPE, FAILURE),
        reply("200 OK", &JSON_TYPE, RESPONSE),
    ])
    .unwrap();
    let state = routed_server(upstream.address, None);
    let response = answer_for(router(state, Router::new(), Router::new()), "primary").await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(headers["x-litellm-model-id"], "primary-id");
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    assert!(headers.contains_key("x-litellm-response-cost"));
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert!(text.contains("hello"));
    assert!(!text.contains("_hidden_params"));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn router_create_falls_back_to_the_backup() {
    let primary = serve(
        reply("500 Internal Server Error", &JSON_TYPE, FAILURE),
        Duration::ZERO,
    )
    .unwrap();
    let backup = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let state = routed_server(primary.address, Some(backup.address));
    let response = answer_for(router(state, Router::new(), Router::new()), "primary").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    assert!(primary.finish().unwrap().head.contains("Bearer sk-primary"));
    assert!(backup.finish().unwrap().head.contains("Bearer sk-backup"));
}

#[tokio::test]
async fn router_create_reads_a_deployment_added_after_startup() {
    let backup = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let primary = SocketAddr::from(([127, 0, 0, 1], 1));
    let state = routed_server(primary, None);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let live = state.shared.router.get().unwrap();
    let updated = routed_server(primary, Some(backup.address));
    let new_router = updated.shared.router.get().unwrap();
    *live.catalog.write().unwrap() = new_router.catalog_snapshot();
    *live.indexes.write().unwrap() = new_router.indexes_snapshot();
    let response = answer_for(app, "backup").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    let captured = backup.finish().unwrap();
    assert!(captured.head.contains("Bearer sk-backup"));
    assert!(captured.body.contains("gpt-4o-mini"));
}

#[tokio::test]
async fn router_create_preserves_provider_failure_headers() {
    let headers = [
        JSON_TYPE[0],
        ("x-request-id", "failed-call"),
        ("x-ratelimit-remaining-requests", "3"),
    ];
    let upstream = serve(reply("400 Bad Request", &headers, FAILURE), Duration::ZERO).unwrap();
    let state = routed_server(upstream.address, None);
    let response = answer_for(router(state, Router::new(), Router::new()), "primary").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "failed-call"
    );
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "3");
    assert_eq!(response.headers()["x-litellm-model-id"], "primary-id");
    upstream.finish().unwrap();
}

#[rstest]
#[case::ordinary(false)]
#[case::early_end(true)]
#[tokio::test]
async fn router_create_stream_reaches_the_client(#[case] early: bool) {
    let events = estimate_stream("response.completed", Some(TEXT_DELTA), RESPONSE);
    let data = if early {
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"discarded\"}}\n\ndata: [DONE]\n\n"
    } else {
        &events
    };
    let headers = [("content-type", "text/event-stream")];
    let primary = serve(reply("200 OK", &headers, data), Duration::ZERO).unwrap();
    let backup = early.then(|| serve(reply("200 OK", &headers, &events), Duration::ZERO).unwrap());
    let state = routed_server(
        primary.address,
        backup.as_ref().map(|server| server.address),
    );
    let app = router(state, Router::new(), Router::new());
    let request = Request::post("/responses")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"primary","input":"hello","stream":true}"#,
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_stream_headers(&response, early);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body = from_utf8(&bytes).unwrap();
    assert!(body.contains("response.completed"), "{body}");
    assert!(body.contains("response.output_text.delta"));
    assert!(!body.contains("response.failed"));
    assert_eq!(parse_events(body).len(), 3);
    assert_eq!(
        primary.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
    if let Some(server) = backup {
        assert!(server.finish().unwrap().head.contains("Bearer sk-backup"));
    }
}

fn assert_stream_headers(response: &Response, early: bool) {
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    if early {
        assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    }
    let id = if early { "backup-id" } else { "primary-id" };
    assert_eq!(response.headers()["x-litellm-model-id"], id);
    let group = if early { "backup" } else { "primary" };
    assert_eq!(response.headers()["x-litellm-model-group"], group);
}

struct InspectCreate {
    inner: Arc<dyn GenericCallExecutor>,
    observed: Arc<Mutex<AttemptScope>>,
}

#[async_trait]
impl GenericCallExecutor for InspectCreate {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        *self.observed.lock().unwrap() = AttemptScope {
            caller: request.caller.clone(),
            logging: request.logging.clone(),
        };
        self.inner.call(request).await
    }
}

fn capture_attempt(state: &Arc<ServerState>) -> Arc<Mutex<AttemptScope>> {
    let seam = proxy_seam(state).unwrap();
    let mut calls = calls_over(state, &seam, router_completion(state).unwrap()).unwrap();
    let table = Arc::get_mut(&mut calls.call_types).unwrap();
    let observed = Arc::new(Mutex::new(AttemptScope::default()));
    let probe = InspectCreate {
        inner: table.executors.executor("aresponses").unwrap(),
        observed: Arc::clone(&observed),
    };
    table.executors =
        GenericExecutors::new(vec![("aresponses".to_owned(), Arc::new(probe))]).unwrap();
    state
        .shared
        .router_calls
        .set(calls)
        .map_err(|_| "router already initialized")
        .unwrap();
    observed
}

#[rstest]
#[case::authenticated(Some(r#"{"user_id":"user-a","team_id":"team-a"}"#))]
#[case::anonymous(None)]
#[tokio::test]
async fn router_create_passes_the_caller(#[case] caller: Option<&str>) {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let mut config = router_config(upstream.address, None, "num_retries: 0");
    if caller.is_none() {
        config.general_settings.master_key = None;
    }
    let state = state_for(&config);
    let observed = capture_attempt(&state);
    let mut request = Request::post("/openai/v1/responses")
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "observed-create");
    if let Some(key) = caller {
        request = request.extension(caller_through_key_stage(key));
    }
    let response = router(state, Router::new(), Router::new())
        .oneshot(
            request
                .body(Body::from(r#"{"model":"primary","input":"hello"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    upstream.finish().unwrap();
    let scope = observed.lock().unwrap().clone();
    assert_eq!(scope.caller.is_some(), caller.is_some());
    assert_eq!(
        scope.caller.as_deref().and_then(team_id),
        caller.map(|_| "team-a")
    );
    let handle = scope.logging.unwrap();
    let log = handle.state.lock().unwrap();
    assert_eq!(log.litellm_call_id, "observed-create");
    assert_eq!(model_info_id(&log.litellm_params), Some("primary-id"));
}

#[tokio::test]
async fn router_create_checks_the_request_router_configuration() {
    let state = routed_server(SocketAddr::from(([127, 0, 0, 1], 1)), None);
    let app = router(state, Router::new(), Router::new());
    let body = r#"{"model":"private","input":"hello","user_config":{"model_list":[{"model_name":"private","litellm_params":{"model":"openai/gpt-4o","api_key":"os.environ/OPENAI_API_KEY"}}]}}"#;
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(
        from_utf8(&bytes)
            .unwrap()
            .contains("Environment variable references")
    );
}

#[tokio::test]
async fn router_create_uses_the_specific_deployment_name_for_the_group_header() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let state = routed_server(upstream.address, None);
    let app = router(state, Router::new(), Router::new());
    let response = answer_for(app, "openai/gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "primary-id");
    assert_eq!(response.headers()["x-litellm-model-group"], "openai/gpt-4o");
    upstream.finish().unwrap();
}

#[tokio::test]
async fn router_create_direct_uses_supplied_credentials_without_a_router() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let app = direct_app(upstream.address);
    let body = r#"{"model":"openai/gpt-4o","input":"hello","api_key":"sk-direct"}"#;
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-litellm-model-group"));
    let captured = upstream.finish().unwrap();
    assert!(captured.head.contains("Bearer sk-direct"));
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
}

fn direct_app(address: SocketAddr) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test-master, allow_client_side_credentials: true}")
    .unwrap();
    let env = BTreeMap::from([("OPENAI_BASE_URL".to_owned(), format!("http://{address}/v1"))]);
    let state = state_in(&config, env);
    assert!(state.shared.router.get().is_none());
    router(state, Router::new(), Router::new())
}
