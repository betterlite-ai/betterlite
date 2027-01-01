#![cfg(test)]

#[path = "tests/router_selection.rs"]
pub(super) mod router_selection;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::{Config, RouterSettings};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde_json::Number;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

use self::router_selection::routed;
use super::TokenCountRequest;
use super::TokenCountResponse;
use super::UtilityRouteError;
use super::error_response;
use super::listing::ListingFilters;
use super::model_info;
use super::supported_params;
use super::token_counter;
use super::transform;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

pub(super) fn request(model: &str) -> TokenCountRequest {
    TokenCountRequest {
        model: model.to_owned(),
        prompt: None,
        messages: None,
        contents: None,
        tools: None,
        system: None,
    }
}

pub(super) fn message(role: &str, content: &str) -> JsonObject {
    IndexMap::from([
        (String::from("role"), Json::Text(role.to_owned())),
        (String::from("content"), Json::Text(content.to_owned())),
    ])
}

fn tool() -> JsonObject {
    IndexMap::from([
        (String::from("type"), Json::Text(String::from("function"))),
        (
            String::from("function"),
            Json::Object(IndexMap::from([
                (
                    String::from("name"),
                    Json::Text(String::from("get_weather")),
                ),
                (
                    String::from("description"),
                    Json::Text(String::from("weather for a city")),
                ),
                (
                    String::from("parameters"),
                    Json::Object(IndexMap::from([(
                        String::from("type"),
                        Json::Text(String::from("object")),
                    )])),
                ),
            ])),
        ),
    ])
}

pub(super) fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .expect("the test config parses")
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
}

async fn counted(state: &ServerState, request: &TokenCountRequest) -> TokenCountResponse {
    token_counter(state, request, false)
        .await
        .expect("the local tokenizer counts")
}

#[tokio::test]
async fn token_counter_requires_prompt_messages_or_contents() {
    let state = state_for(&empty_config());
    let error = token_counter(&state, &request("gpt-4"), false)
        .await
        .expect_err("an empty request is refused");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"prompt or messages or contents must be provided"}"#
    );
}

#[tokio::test]
async fn token_counter_counts_text_locally() {
    let state = state_for(&empty_config());
    let mut held = request("gpt-4");
    held.prompt = Some(String::from("hello world"));
    let answer = counted(&state, &held).await;
    assert!(answer.total_tokens > 0);
    assert_eq!(answer.request_model, "gpt-4");
    assert_eq!(answer.model_used, "gpt-4");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
    assert!(!answer.error);
}

#[tokio::test]
async fn token_counter_uses_the_deployment_model_after_its_first_slash() {
    let config = config(
        "model_list:\n  - model_name: public-model\n    litellm_params:\n      model: azure/gpt-4o\n",
    );
    let state = routed(&config);
    let mut held = request("public-model");
    held.prompt = Some(String::from("hello world"));
    let answer = counted(&state, &held).await;
    assert_eq!(answer.model_used, "gpt-4o");
    assert_eq!(answer.request_model, "public-model");
}

#[tokio::test]
async fn token_counter_answers_503_when_counting_is_disabled() {
    let config = config("litellm_settings:\n  disable_token_counter: true\n");
    let state = state_for(&config);
    let mut held = request("gpt-4");
    held.prompt = Some(String::from("hello"));
    let error = token_counter(&state, &held, false)
        .await
        .expect_err("the disabled counter refuses");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = body_text(response).await;
    assert!(body.contains("token_counting_disabled"));
    assert!(body.contains("Token counting is disabled and no provider API result available"));
}

#[tokio::test]
async fn token_counter_prepends_a_system_message_only_to_messages() {
    let state = state_for(&empty_config());
    let mut plain = request("gpt-4");
    plain.messages = Some(vec![message("user", "hello there")]);
    let without = counted(&state, &plain).await;
    let mut with_system = plain.clone();
    with_system.system = Some(Json::Text(String::from("You are a terse assistant.")));
    let with = counted(&state, &with_system).await;
    assert!(with.total_tokens > without.total_tokens);
    let mut prompt = request("gpt-4");
    prompt.prompt = Some(String::from("hello there"));
    let text_only = counted(&state, &prompt).await;
    prompt.system = Some(Json::Text(String::from("You are a terse assistant.")));
    let text_with_system = counted(&state, &prompt).await;
    assert_eq!(text_only.total_tokens, text_with_system.total_tokens);
}

#[tokio::test]
async fn token_counter_counts_tools_only_with_messages() {
    let state = state_for(&empty_config());
    let mut plain = request("gpt-4");
    plain.messages = Some(vec![message("user", "hello there")]);
    let without = counted(&state, &plain).await;
    let mut tooled = plain.clone();
    tooled.tools = Some(vec![tool()]);
    let with = counted(&state, &tooled).await;
    assert!(with.total_tokens > without.total_tokens);
    let mut prompt = request("gpt-4");
    prompt.prompt = Some(String::from("hello there"));
    let text_only = counted(&state, &prompt).await;
    prompt.tools = Some(vec![tool()]);
    let text_with_tools = counted(&state, &prompt).await;
    assert_eq!(text_only.total_tokens, text_with_tools.total_tokens);
}

#[tokio::test]
async fn supported_openai_params_lists_the_openai_parameters() {
    let state = state_for(&empty_config());
    let params = supported_params::lookup(&state, "gpt-4o").expect("gpt-4o maps");
    let listed = params.expect("gpt-4o supports OpenAI parameters");
    assert!(listed.iter().any(|name| name == "temperature"));
    assert!(listed.iter().any(|name| name == "tools"));
}

#[tokio::test]
async fn supported_openai_params_rejects_an_unmappable_model() {
    let state = state_for(&empty_config());
    let error = supported_params::lookup(&state, "definitely-not-a-real-model-xyz")
        .expect_err("an unknown model cannot be mapped");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Could not map model=definitely-not-a-real-model-xyz"}}"#
    );
}

#[tokio::test]
async fn model_info_answers_the_cost_map_entry() {
    let state = state_for(&empty_config());
    let answer = model_info::lookup(&state, "gpt-4o", Some("openai"))
        .await
        .expect("gpt-4o is in the cost map");
    assert_eq!(answer.model, "gpt-4o");
    assert_eq!(answer.custom_llm_provider, "openai");
    let Json::Object(fields) = &answer.model_info else {
        panic!("model_info is an object");
    };
    assert!(fields.contains_key("input_cost_per_token"));
    assert!(fields.contains_key("max_tokens"));
    assert_eq!(
        fields.get("source"),
        Some(&Json::Text(String::from(
            "https://developers.openai.com/api/docs/pricing"
        )))
    );
    let Some(Json::List(params)) = fields.get("supported_openai_params") else {
        panic!("supported_openai_params is a list");
    };
    assert!(params.contains(&Json::Text(String::from("temperature"))));
}

#[tokio::test]
async fn model_info_answers_404_for_an_unmapped_model() {
    let state = state_for(&empty_config());
    let error = model_info::lookup(&state, "definitely-not-a-real-model-xyz", None)
        .await
        .expect_err("an unknown model is not in the cost map");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_text(response).await;
    assert!(body.contains(
        "model=definitely-not-a-real-model-xyz, custom_llm_provider=None is not in the model cost map"
    ));
}

const OLLAMA_RUNTIME_REPLY: &str = r#"{"model_info":{"llama.context_length":8192}}"#;
const LEMONADE_RUNTIME_REPLY: &str = r#"{"recipe_options":{"ctx_size":8192}}"#;

fn self_hosted_state(address: SocketAddr) -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("OLLAMA_API_BASE"), format!("http://{address}")),
        (
            String::from("LEMONADE_API_BASE"),
            format!("http://{address}/api/v1"),
        ),
    ]);
    let source = "general_settings:
  master_key: sk-test
  background_health_checks: false
model_list:
  - model_name: gpt-4o-mini
    litellm_params:
      model: openai/gpt-4o-mini
";
    let loaded = ConfigLoader {
        lookup: environment,
    }
    .load(source)
    .expect("the test config parses");
    state_for(&loaded)
}

async fn read_http_request(socket: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let byte = socket.read_u8().await.expect("the request head reads");
        head.push(byte);
    }
    let text = String::from_utf8(head).expect("the request head is UTF-8");
    let length = text
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0_usize);
    let mut body = vec![0_u8; length];
    if length > 0 {
        socket
            .read_exact(&mut body)
            .await
            .expect("the request body reads");
    }
    let payload = String::from_utf8(body).expect("the request body is UTF-8");
    format!("{text}{payload}")
}

async fn serve_self_hosted_reply(
    listener: TcpListener,
    body: &'static str,
) -> (String, TcpListener) {
    let (mut socket, _) = listener.accept().await.expect("the lookup request arrives");
    let request = read_http_request(&mut socket).await;
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket
        .write_all(response.as_bytes())
        .await
        .expect("the reply is written");
    socket.shutdown().await.expect("the reply is closed");
    (request, listener)
}

async fn assert_not_in_cost_map(error: UtilityRouteError, model: &str) {
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let expected = format!(
        r#"{{"detail":{{"error":"model={model}, custom_llm_provider=None is not in the model cost map"}}}}"#
    );
    assert_eq!(body_text(response).await, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn self_hosted_ollama_lookup_posts_api_show() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = self_hosted_state(address);
    let mut server = JoinSet::new();
    server.spawn(serve_self_hosted_reply(listener, OLLAMA_RUNTIME_REPLY));
    let error = model_info::lookup(&state, "ollama/test-runtime", None)
        .await
        .expect_err("the runtime model is not a cost map key");
    assert_not_in_cost_map(error, "ollama/test-runtime").await;
    let (captured, returned) = timeout(Duration::from_secs(5), server.join_next())
        .await
        .expect("the lookup request arrives within the timeout")
        .expect("the server task finishes")
        .expect("the server answers");
    assert!(
        captured.starts_with("POST /api/show HTTP/1.1\r\n"),
        "{captured}"
    );
    assert!(
        captured
            .to_lowercase()
            .contains("content-type: application/json"),
        "{captured}"
    );
    assert!(
        captured.ends_with(r#"{"name":"test-runtime"}"#),
        "{captured}"
    );
    timeout(Duration::from_millis(100), returned.accept())
        .await
        .expect_err("the lookup sends one request");
}

#[tokio::test(flavor = "multi_thread")]
async fn self_hosted_lemonade_lookup_gets_model_info() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = self_hosted_state(address);
    let mut server = JoinSet::new();
    server.spawn(serve_self_hosted_reply(listener, LEMONADE_RUNTIME_REPLY));
    let error = model_info::lookup(&state, "lemonade/test-runtime", None)
        .await
        .expect_err("the runtime model is not a cost map key");
    assert_not_in_cost_map(error, "lemonade/test-runtime").await;
    let (captured, returned) = timeout(Duration::from_secs(5), server.join_next())
        .await
        .expect("the lookup request arrives within the timeout")
        .expect("the server task finishes")
        .expect("the server answers");
    assert!(
        captured.starts_with("GET /api/v1/models/test-runtime HTTP/1.1\r\n"),
        "{captured}"
    );
    timeout(Duration::from_millis(100), returned.accept())
        .await
        .expect_err("the lookup sends one request");
}

#[tokio::test]
async fn self_hosted_openai_lookup_sends_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = self_hosted_state(address);
    let answer = model_info::lookup(&state, "gpt-4o", Some("openai"))
        .await
        .expect("gpt-4o is in the cost map");
    assert_eq!(answer.custom_llm_provider, "openai");
    let Json::Object(fields) = &answer.model_info else {
        panic!("model_info is an object");
    };
    assert!(fields.contains_key("input_cost_per_token"));
    assert!(fields.contains_key("max_tokens"));
    timeout(Duration::from_millis(100), listener.accept())
        .await
        .expect_err("the openai lookup sends no self-hosted request");
}

#[tokio::test(flavor = "multi_thread")]
async fn self_hosted_ollama_cost_map_model_sends_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = self_hosted_state(address);
    let mut server = JoinSet::new();
    server.spawn(serve_self_hosted_reply(listener, OLLAMA_RUNTIME_REPLY));
    let answer = model_info::lookup(&state, "ollama/codellama", None)
        .await
        .expect("codellama is in the cost map");
    assert_eq!(answer.model, "ollama/codellama");
    assert_eq!(answer.custom_llm_provider, "ollama");
    let Json::Object(fields) = &answer.model_info else {
        panic!("model_info is an object");
    };
    assert_eq!(
        fields.get("key"),
        Some(&Json::Text(String::from("ollama/codellama")))
    );
    timeout(Duration::from_millis(100), server.join_next())
        .await
        .expect_err("the static Ollama model sends no self-hosted request");
}

fn acme_router() -> ProxyRouter {
    let litellm_params = IndexMap::from([(
        String::from("model"),
        Json::Text(String::from("openai/acme-finetune")),
    )]);
    let model_info = IndexMap::from([
        (String::from("id"), Json::Text(String::from("acme-id"))),
        (
            String::from("max_input_tokens"),
            Json::Number(Number::from(4096_i64)),
        ),
        (
            String::from("max_output_tokens"),
            Json::Number(Number::from(1024_i64)),
        ),
    ]);
    let entry = ModelEntry {
        model_name: String::from("acme"),
        litellm_params,
        model_info,
        extra: JsonObject::new(),
    };
    ProxyRouter::build(RouterParts {
        entries: vec![entry],
        generated_ids: Vec::new(),
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: false,
        environment: BTreeMap::new(),
        construction: RouterConstruction::default(),
        timezones: TimeZoneDatabase::from_env(),
    })
    .expect("the router builds")
}

#[tokio::test]
async fn registered_backend_key_answers_its_model_info_limits() {
    let state = state_for(&empty_config());
    assert!(state.shared.router.install(acme_router()));
    let answer = model_info::lookup(&state, "openai/acme-finetune", None)
        .await
        .expect("the registration wrote the backend key");
    assert_eq!(answer.model, "openai/acme-finetune");
    assert_eq!(answer.custom_llm_provider, "openai");
    let Json::Object(fields) = &answer.model_info else {
        panic!("model_info is an object");
    };
    assert_eq!(
        fields.get("key"),
        Some(&Json::Text(String::from("openai/acme-finetune")))
    );
    assert_eq!(
        fields.get("max_input_tokens"),
        Some(&Json::Number(Number::from(4096_i64)))
    );
    assert_eq!(
        fields.get("max_output_tokens"),
        Some(&Json::Number(Number::from(1024_i64)))
    );
}

#[tokio::test]
async fn registered_backend_key_answers_404_without_a_router() {
    let state = state_for(&empty_config());
    let error = model_info::lookup(&state, "openai/acme-finetune", None)
        .await
        .expect_err("the bundled map has no registrations");
    assert_not_in_cost_map(error, "openai/acme-finetune").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn registered_router_caches_the_lemonade_record() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = self_hosted_state(address);
    assert!(state.shared.router.install(acme_router()));
    let mut server = JoinSet::new();
    server.spawn(serve_self_hosted_reply(listener, LEMONADE_RUNTIME_REPLY));
    let first = model_info::lookup(&state, "lemonade/test-runtime", None)
        .await
        .expect_err("the runtime model is not a cost map key");
    assert_not_in_cost_map(first, "lemonade/test-runtime").await;
    let (captured, returned) = timeout(Duration::from_secs(5), server.join_next())
        .await
        .expect("the lookup request arrives within the timeout")
        .expect("the server task finishes")
        .expect("the server answers");
    assert!(
        captured.starts_with("GET /api/v1/models/test-runtime HTTP/1.1\r\n"),
        "{captured}"
    );
    let second = timeout(
        Duration::from_secs(5),
        model_info::lookup(&state, "lemonade/test-runtime", None),
    )
    .await
    .expect("the cached record answers at once")
    .expect_err("the runtime model is not a cost map key");
    assert_not_in_cost_map(second, "lemonade/test-runtime").await;
    timeout(Duration::from_millis(100), returned.accept())
        .await
        .expect_err("the second lookup reads the router's cache");
}

fn transform_body(model: &str) -> transform::TransformRequestBody {
    transform::TransformRequestBody {
        call_type: String::from("completion"),
        request_body: IndexMap::from([
            (String::from("model"), Json::Text(model.to_owned())),
            (
                String::from("messages"),
                Json::List(vec![Json::Object(message("user", "hi"))]),
            ),
        ]),
    }
}

#[tokio::test]
async fn transform_request_answers_the_raw_request() {
    let state = state_for(&empty_config());
    let answer = transform::transform_request(&state, &transform_body("groq/llama-3.1-8b"))
        .expect("the raw request is captured");
    let Json::Object(raw) = answer else {
        panic!("the raw request is an object");
    };
    assert_eq!(
        raw.get("raw_request_api_base"),
        Some(&Json::Text(String::from(
            "https://api.groq.com/openai/v1/chat/completions"
        )))
    );
    assert_eq!(raw.get("error"), Some(&Json::Null));
    let Some(Json::Object(request_body)) = raw.get("raw_request_body") else {
        panic!("the raw request carries its body");
    };
    assert_eq!(
        request_body.get("model"),
        Some(&Json::Text(String::from("llama-3.1-8b")))
    );
    assert!(request_body.contains_key("messages"));
}

#[tokio::test]
async fn transform_request_rejects_a_client_side_model_list() {
    let state = state_for(&empty_config());
    let held = transform::TransformRequestBody {
        call_type: String::from("completion"),
        request_body: IndexMap::from([(String::from("model_list"), Json::List(Vec::new()))]),
    };
    let error = transform::transform_request(&state, &held)
        .expect_err("a client-side model list is refused");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Rejected Request: model_list is not allowed in the request body."}}"#
    );
}

fn auth() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an empty key builds")
}

struct HideReal;

#[async_trait]
impl ProxyCallback for HideReal {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: true,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "HideReal"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn filter_listed_models(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        model_names: Vec<String>,
    ) -> Result<Vec<String>, ProxyHookError> {
        Ok(model_names
            .into_iter()
            .filter(|name| name != "real")
            .collect())
    }
}

fn alias_config() -> Config {
    config(
        "model_list:\n  - model_name: friendly\n    litellm_params:\n      model: openai/gpt-4o\n  - model_name: real\n    litellm_params:\n      model: openai/gpt-4o-mini\nrouter_settings:\n  model_group_alias:\n    friendly:\n      model: real\n      hidden: false\n",
    )
}

#[tokio::test]
async fn listing_filters_keep_everything_when_nothing_is_hidden() {
    let config = alias_config();
    let filters = ListingFilters::new(
        Arc::new(CallbackCapabilities::default()),
        &config.sections.deployment_catalog.model_group_alias,
    );
    let key = auth();
    let names = vec![String::from("friendly"), String::from("real")];
    assert!(
        filters
            .hidden_listing_names(&key, &names)
            .await
            .expect("no filter hides anything")
            .is_empty()
    );
    let entries = vec![(String::from("friendly"), String::from("friendly"))];
    assert_eq!(
        filters
            .kept_listing_entries(&key, &entries)
            .await
            .expect("entries stay"),
        entries
    );
    assert!(
        !filters
            .deployment_hidden(&config.model_list[0], &key)
            .await
            .expect("the deployment stays")
    );
}

#[tokio::test]
async fn listing_filters_hide_an_alias_of_a_hidden_group() {
    let config = alias_config();
    let callback: Arc<dyn ProxyCallback> = Arc::new(HideReal);
    let filters = ListingFilters::new(
        Arc::new(CallbackCapabilities::from_callbacks(&[callback])),
        &config.sections.deployment_catalog.model_group_alias,
    );
    let key = auth();
    let names = vec![String::from("friendly"), String::from("real")];
    let hidden = filters
        .hidden_listing_names(&key, &names)
        .await
        .expect("the filter hides real");
    assert!(hidden.contains("real"));
    assert!(hidden.contains("friendly"));
    let entries = vec![
        (String::from("real"), String::from("real")),
        (String::from("kept"), String::from("kept")),
    ];
    let kept = filters
        .kept_listing_entries(&key, &entries)
        .await
        .expect("the hidden entry goes");
    assert_eq!(kept, vec![(String::from("kept"), String::from("kept"))]);
    assert!(
        filters
            .deployment_hidden(&config.model_list[1], &key)
            .await
            .expect("the deployment is hidden")
    );
}

const PROVIDER_REPLY: &[u8] = b"HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";

const OPENAI_COUNT_REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"input_tokens\": 42}";

// answers one request with the reply and hands back the request head it read
pub(super) async fn serve_once(listener: TcpListener, reply: &'static [u8]) -> String {
    let (mut socket, _) = listener.accept().await.expect("the test request arrives");
    let mut buffer = [0_u8; 2048];
    let read = socket
        .read(&mut buffer)
        .await
        .expect("the request head is read");
    socket.write_all(reply).await.expect("the reply is written");
    socket.shutdown().await.expect("the reply is closed");
    let head = buffer.get(..read).expect("the read fits the buffer");
    String::from_utf8(head.to_vec()).expect("the request head is UTF-8")
}

fn openai_config(address: SocketAddr, disabled: bool) -> Config {
    config(&format!(
        "litellm_settings:\n  disable_token_counter: {disabled}\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n      api_base: http://{address}\n"
    ))
}

fn gemini_config(address: SocketAddr) -> Config {
    config(&format!(
        "model_list:\n  - model_name: gemini-pro\n    litellm_params:\n      model: gemini/gemini-pro\n      api_key: sk-test\n      api_base: http://{address}\n"
    ))
}

#[tokio::test]
async fn token_counter_provider_error_raises_the_proxy_exception() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&openai_config(address, true));
    let mut held = request("gpt-4o");
    held.messages = Some(vec![message("user", "hello")]);
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(Duration::from_secs(5), serve_once(listener, PROVIDER_REPLY))
    );
    served.expect("the provider request arrives within the timeout");
    let error = result.expect_err("the provider error raises");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_text(response).await;
    assert!(body.contains("\"type\":\"token_counting_error\""));
    assert!(body.contains("\"param\":\"model\""));
    assert!(body.contains("\"code\":\"429\""));
}

#[tokio::test]
async fn token_counter_falls_back_to_local_counting_after_a_provider_error() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&openai_config(address, false));
    let mut held = request("gpt-4o");
    held.messages = Some(vec![message("user", "hello")]);
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(Duration::from_secs(5), serve_once(listener, PROVIDER_REPLY))
    );
    served.expect("the provider request arrives within the timeout");
    let answer = result.expect("the local count answers");
    assert!(!answer.error);
    assert!(answer.total_tokens > 0);
    assert_eq!(answer.model_used, "gpt-4o");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
}

#[tokio::test]
async fn token_counter_answers_the_provider_count() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&openai_config(address, false));
    let mut held = request("gpt-4o");
    held.messages = Some(vec![message("user", "hello")]);
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(
            Duration::from_secs(5),
            serve_once(listener, OPENAI_COUNT_REPLY)
        )
    );
    served.expect("the provider request arrives within the timeout");
    let answer = result.expect("the provider count answers");
    assert_eq!(answer.total_tokens, 42);
    assert_eq!(answer.request_model, "gpt-4o");
    assert_eq!(answer.model_used, "gpt-4o");
    assert_eq!(answer.tokenizer_type, "openai_api");
    assert!(!answer.error);
    let Some(Json::Object(original)) = &answer.original_response else {
        panic!("the provider response is kept");
    };
    assert_eq!(
        original.get("input_tokens"),
        Some(&Json::Number(Number::from(42_u8)))
    );
}

#[tokio::test]
async fn token_counter_answers_the_generic_internal_error_body() {
    let state = state_for(&empty_config());
    let mut held = request("gpt-4");
    held.prompt = Some(String::from("hello"));
    held.messages = Some(vec![message("user", "hello")]);
    let error = token_counter(&state, &held, false)
        .await
        .expect_err("prompt and messages together fail inside the counter");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn token_counter_answers_the_generic_internal_error_body_when_gemini_fails() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let state = routed(&gemini_config(address));
    let mut held = request("gemini-pro");
    held.messages = Some(vec![message("user", "hello")]);
    let unauthorized = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\nauth";
    let (result, served) = tokio::join!(
        token_counter(&state, &held, true),
        timeout(Duration::from_secs(5), serve_once(listener, unauthorized))
    );
    served.expect("the provider request arrives within the timeout");
    let error = result.expect_err("the gemini APIError escapes");
    let response = error_response(error);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn token_counter_keeps_the_prefixed_model_of_a_custom_provider() {
    let config = config(
        "model_list:\n  - model_name: custom-anthropic\n    litellm_params:\n      model: anthropic/claude-3\n      custom_llm_provider: my_custom\n",
    );
    let state = routed(&config);
    let mut held = request("custom-anthropic");
    held.prompt = Some(String::from("hello"));
    let answer = token_counter(&state, &held, true)
        .await
        .expect("the local tokenizer counts");
    assert_eq!(answer.model_used, "my_custom/anthropic/claude-3");
    assert_eq!(answer.request_model, "custom-anthropic");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
}

#[tokio::test]
async fn token_counter_keeps_the_cut_model_of_a_known_provider_without_a_counter() {
    let config = config(
        "model_list:\n  - model_name: known-anthropic\n    litellm_params:\n      model: anthropic/claude-3\n      custom_llm_provider: mistral\n",
    );
    let state = routed(&config);
    let mut held = request("known-anthropic");
    held.prompt = Some(String::from("hello"));
    let answer = token_counter(&state, &held, true)
        .await
        .expect("the local tokenizer counts");
    assert_eq!(answer.model_used, "claude-3");
    assert_eq!(answer.request_model, "known-anthropic");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
}

#[tokio::test]
async fn token_counter_runs_the_anthropic_fallback_for_a_registry_only_provider() {
    let config = config(
        "model_list:\n  - model_name: aihubmix-anthropic\n    litellm_params:\n      model: anthropic/claude-3\n      custom_llm_provider: aihubmix\n",
    );
    let state = routed(&config);
    let mut held = request("aihubmix-anthropic");
    held.prompt = Some(String::from("hello"));
    let answer = token_counter(&state, &held, true)
        .await
        .expect("the local tokenizer counts");
    assert_eq!(answer.model_used, "anthropic/claude-3");
    assert_eq!(answer.request_model, "aihubmix-anthropic");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
    assert!(answer.total_tokens > 0);
    assert!(!answer.error);
}

const SWAPPED_MODEL: &str = "betterlite-swapped-model";
const SWAPPED_MAP: &str = r#"{"betterlite-swapped-model":{"litellm_provider":"openai","mode":"chat","max_tokens":77,"input_cost_per_token":0.5,"output_cost_per_token":1.5}}"#;

// a reload's swap: the catalog and its raw map from the same bytes, with a model the bundled map lacks
fn swap_cost_map(state: &ServerState) {
    let bytes = SWAPPED_MAP.as_bytes();
    let snapshot = CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).expect("the catalog")),
        cost_map: Arc::new(ModelCostMap::parse(bytes).expect("the raw map")),
        provenance: CatalogProvenance::default(),
    };
    state.executor.model_cost.store(Arc::new(snapshot));
}

#[tokio::test]
async fn model_info_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let before = model_info::lookup(&state, SWAPPED_MODEL, Some("openai")).await;
    before.unwrap_err();
    swap_cost_map(&state);
    let answer = model_info::lookup(&state, SWAPPED_MODEL, Some("openai"))
        .await
        .expect("the swapped map has the model");
    assert_eq!(answer.custom_llm_provider, "openai");
    let Json::Object(fields) = &answer.model_info else {
        panic!("model_info is an object");
    };
    assert_eq!(
        fields.get("max_tokens"),
        Some(&Json::Number(Number::from(77_u8)))
    );
}

#[tokio::test]
async fn supported_params_follow_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let before = supported_params::lookup(&state, SWAPPED_MODEL);
    before.unwrap_err();
    swap_cost_map(&state);
    let params = supported_params::lookup(&state, SWAPPED_MODEL)
        .expect("the swapped map resolves the model to openai")
        .expect("an openai model supports OpenAI parameters");
    assert!(params.iter().any(|name| name == "temperature"));
}
