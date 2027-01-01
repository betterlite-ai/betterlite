use futures_util::{StreamExt as _, future::join};
use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};

use axum::Router;
use axum::body::to_bytes;
use axum::http::{HeaderMap, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::Utc;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{ANSWER, header};
use crate::app::inference::response_cache::tests::memory_cache;
use crate::cache_routes::live::LiveCache;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_router::tests::router_over;
use crate::routes::chat::call_hooks::tests::{drain_tasks, posted};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;

mod user_cache;

const CHAT: &str = r#"{"model":"primary","messages":[{"role":"user","content":"hi"}]}"#;
const STREAMED: &str =
    r#"{"model":"primary","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const FAILED: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;
const REFUSED: &str = r#"{"error":{"message":"bad key","type":"invalid_request_error"}}"#;
const CHUNKS: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"streamed-hi\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
// an include_usage stream whose usage comes in its own event after the finish chunk
const USAGE_CHUNKS: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"streamed-hi\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[],\"usage\":{\"prompt_tokens\":4242,\"completion_tokens\":7,\"total_tokens\":4249}}\n\ndata: [DONE]\n\n";
const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const SSE_TYPE: (&str, &str) = ("content-type", "text/event-stream");

struct Answered {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

pub(in crate::routes::chat) fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
}

// the booted proxy, whose startup installs the router from the config's model_list
pub(in crate::routes::chat) async fn booted(config: &Config) -> (Router, Arc<ServerState>) {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    let shared = shared_from_process(config, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    application(config, executor, shared, &TaskTracker::new())
        .await
        .unwrap()
}

async fn ask(app: Router, body: &str) -> Answered {
    let response = app
        .oneshot(posted("/v1/chat/completions", body))
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answered {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

pub(in crate::routes::chat) fn deployment(group: &str, id: &str, address: &str) -> String {
    format!(
        "  - {{model_name: {group}, model_info: {{id: {id}}}, litellm_params: {{model: openai/{group}-model, api_base: 'http://{address}/v1', api_key: sk-test, timeout: 5}}}}\n"
    )
}

fn error_type(body: &str) -> String {
    let envelope: JsonValue = serde_json::from_str(body).unwrap();
    envelope["error"]["type"].as_str().unwrap().to_owned()
}

#[rstest]
#[case::buffered(CHAT, reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\"")]
#[case::streamed(STREAMED, reply("200 OK", &[SSE_TYPE], CHUNKS), "streamed-hi")]
#[tokio::test]
async fn router_serves_a_deployment_added_after_startup(
    #[case] body: &str,
    #[case] answer: Vec<u8>,
    #[case] text: &str,
) {
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let startup = config(&format!(
        "model_list:\n{}",
        deployment("early", "early-id", "127.0.0.1:9")
    ));
    let (app, state) = booted(&startup).await;
    let rows = format!(
        "{}{}",
        deployment("early", "early-id", "127.0.0.1:9"),
        deployment("primary", "late-id", &upstream.address.to_string())
    );
    let entries = serde_saphyr::from_str(&rows).unwrap();
    assert!(state.shared.router.install(router_over(&startup, entries)));
    let answered = ask(app, body).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    assert!(answered.body.contains(text), "{}", answered.body);
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("late-id")
    );
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
}

#[tokio::test]
async fn router_retries_the_same_deployment_after_a_500() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &[JSON_TYPE], FAILED),
        reply("200 OK", &[JSON_TYPE], ANSWER),
    ])
    .unwrap();
    let source = format!(
        "model_list:\n{}router_settings: {{num_retries: 1, retry_after: 0}}\n",
        deployment("primary", "primary-id", &upstream.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let answered = ask(app, CHAT).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    let headers = &answered.headers;
    assert_eq!(header(headers, "x-litellm-attempted-retries"), Some("1"));
    assert_eq!(header(headers, "x-litellm-model-id"), Some("primary-id"));
    assert_eq!(upstream.finish().unwrap().len(), 2_usize);
}

#[tokio::test]
async fn router_falls_back_to_the_backup_group() {
    let primary = serve(
        reply("500 Internal Server Error", &[JSON_TYPE], FAILED),
        Duration::ZERO,
    )
    .unwrap();
    let backup = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}{}router_settings: {{num_retries: 0, retry_after: 0, fallbacks: [{{primary: [backup]}}]}}\n",
        deployment("primary", "primary-id", &primary.address.to_string()),
        deployment("backup", "backup-id", &backup.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let answered = ask(app, CHAT).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    let headers = &answered.headers;
    assert_eq!(header(headers, "x-litellm-attempted-fallbacks"), Some("1"));
    assert_eq!(header(headers, "x-litellm-model-id"), Some("backup-id"));
    assert_eq!(header(headers, "x-litellm-model-group"), Some("backup"));
    let _failed = primary.finish().unwrap();
    let _served = backup.finish().unwrap();
}

#[tokio::test]
async fn router_cooled_group_answers_429_without_calling_upstream() {
    let upstream = serve(
        reply("401 Unauthorized", &[JSON_TYPE], REFUSED),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "model_list:\n{}router_settings: {{retry_after: 0}}\n",
        deployment("primary", "primary-id", &upstream.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let refused = ask(app.clone(), CHAT).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    assert_eq!(
        header(&refused.headers, "x-litellm-model-id"),
        Some("primary-id")
    );
    let cooled = ask(app, CHAT).await;
    assert_eq!(
        cooled.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        cooled.body
    );
    assert_eq!(error_type(&cooled.body), "all_deployments_in_cooldown");
    assert!(header(&cooled.headers, "retry-after").is_some());
    assert_eq!(header(&cooled.headers, "x-litellm-model-id"), None);
    assert_eq!(header(&cooled.headers, "x-litellm-timeout"), None);
    // the fixture answers one connection, so a second upstream call would have timed out instead of cooling
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/chat/completions HTTP/1.1"
    );
}

#[tokio::test]
async fn router_stream_reaches_the_client_as_sse() {
    let upstream = serve(reply("200 OK", &[SSE_TYPE], CHUNKS), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}",
        deployment("primary", "primary-id", &upstream.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let answered = ask(app, STREAMED).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    let content_type = header(&answered.headers, "content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("primary-id")
    );
    assert!(answered.body.starts_with("data: {"), "{}", answered.body);
    assert!(answered.body.contains("streamed-hi"), "{}", answered.body);
    assert!(
        answered.body.ends_with("data: [DONE]\n\n"),
        "{}",
        answered.body
    );
    let _sent = upstream.finish().unwrap();
}

// a routed answer counts its tokens on the deployment the router named, under the minute it answered in
#[tokio::test]
async fn router_answer_counts_the_deployments_tokens() {
    let counted = r#"{"id":"c1","object":"chat.completion","created":7,"model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
    let upstream = serve(reply("200 OK", &[JSON_TYPE], counted), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n  - {{model_name: primary, model_info: {{id: primary-id}}, litellm_params: {{model: openai/primary-model, api_base: 'http://{}/v1', api_key: sk-test, timeout: 5, tpm: 1000}}}}\n",
        upstream.address
    );
    let (app, state) = booted(&config(&source)).await;
    let before = Utc::now().format("%H-%M").to_string();
    let answered = ask(app, CHAT).await;
    let after = Utc::now().format("%H-%M").to_string();
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    let model = header(&answered.headers, "x-litellm-model-name").unwrap_or_default();
    let tokens: Vec<_> = [before, after]
        .iter()
        .filter_map(|minute| {
            let key = format!("global_router:primary-id:{model}:tpm:{minute}");
            state.shared.cache.get_cache(&key, true)
        })
        .collect();
    assert_eq!(tokens.first(), Some(&Json::Number(Number::from(7_i64))));
    let _sent = upstream.finish().unwrap();
}

const CLIENT_SIDE: &str = "general_settings: {allow_client_side_credentials: true}\n";
const TEXT: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"up","choices":[{"text":"hi","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const EMBEDDED: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"model":"up","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// route_request pops user_config before the router call, so the provider request never carries it
#[rstest]
#[case::text_completion(
    "/v1/completions",
    "openai/gpt-3.5-turbo-instruct",
    r#""prompt":"hi""#,
    TEXT
)]
#[case::embedding(
    "/v1/embeddings",
    "openai/text-embedding-3-small",
    r#""input":"hi""#,
    EMBEDDED
)]
#[tokio::test]
async fn a_user_config_request_reaches_the_users_row(
    #[case] path: &str,
    #[case] model: &str,
    #[case] field: &str,
    #[case] answer: &str,
) {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], answer), Duration::ZERO).unwrap();
    let source = format!(
        "{CLIENT_SIDE}model_list:\n{}",
        deployment("primary", "primary-id", "127.0.0.1:9")
    );
    let (app, _state) = booted(&config(&source)).await;
    let body = format!(
        r#"{{"model":"client-model",{field},"user_config":{{"model_list":[{{"model_name":"client-model","litellm_params":{{"model":"{model}","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}}}"#,
        upstream.address
    );
    let response = app.oneshot(posted(path, &body)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    assert!(sent.head.to_lowercase().contains("bearer user-key"));
    assert!(!sent.body.contains("user_config"), "{}", sent.body);
}

// a warmed proxy cache never answers a user_config request, whose own router here has no deployment
#[tokio::test]
async fn a_user_config_request_skips_the_proxy_rows_cache() {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let row = deployment("primary", "primary-id", &upstream.address.to_string());
    let (app, state) = booted(&config(&format!("{CLIENT_SIDE}model_list:\n{row}"))).await;
    let router = &state.shared.router;
    let construction = RouterConstruction::default();
    assert!(
        router
            .install_from_config(&state.config, true, construction)
            .unwrap()
    );
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    let first = ask(app.clone(), CHAT).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    state.shared.cache_writes.wait_idle().await;
    // the same request without user_config answers from the warmed cache
    let hit = ask(app.clone(), CHAT).await;
    assert_eq!(hit.status, StatusCode::OK, "{}", hit.body);
    assert!(
        header(&hit.headers, "x-litellm-cache-key").is_some(),
        "{}",
        hit.body
    );
    let body = r#"{"model":"primary","messages":[{"role":"user","content":"hi"}],"user_config":{"model_list":[]}}"#;
    let second = ask(app, body).await;
    assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.body);
    assert!(header(&second.headers, "x-litellm-cache-key").is_none());
    let _served = upstream.finish().unwrap();
}

// a chat on its own router: settings open its user_config, extra ends the body, and the row is user-one on the host
fn user_chat(address: &str, settings: &str, extra: &str) -> String {
    format!(
        r#"{{"model":"client-model","messages":[{{"role":"user","content":"hi"}}]{extra},"user_config":{{{settings}"model_list":[{{"model_name":"client-model","model_info":{{"id":"user-one"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{address}/v1","api_key":"user-key","timeout":5}}}}]}}}}"#
    )
}

// the user router's attempt passes {..deployment, "caching": cache_responses, ..request} to the client decorator, so the flag, the request's own caching and the router defaults all decide the repeat
#[rstest]
#[case::cached([r#""cache_responses":true,"#; 2], "", (reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\""), 1_usize, true)]
#[case::uncached([r#""cache_responses":false,"#; 2], "", (reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\""), 2_usize, false)]
#[case::request_caching([r#""cache_responses":false,"#; 2], r#","caching":true"#, (reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\""), 1_usize, true)]
#[case::new_temperature(
    [
        r#""cache_responses":true,"default_litellm_params":{"temperature":0.1},"#,
        r#""cache_responses":true,"default_litellm_params":{"temperature":0.9},"#,
    ],
    "",
    (reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\""),
    2_usize,
    false
)]
#[case::streamed([r#""cache_responses":true,"#; 2], r#","stream":true"#, (reply("200 OK", &[SSE_TYPE], CHUNKS), "streamed-hi"), 1_usize, true)]
#[case::streamed_usage([r#""cache_responses":true,"#; 2], r#","stream":true,"stream_options":{"include_usage":true}"#, (reply("200 OK", &[SSE_TYPE], USAGE_CHUNKS), "\"prompt_tokens\":4242"), 1_usize, true)]
#[tokio::test]
async fn a_user_config_request_caches_as_its_router_says(
    #[case] settings: [&str; 2],
    #[case] extra: &str,
    #[case] answer: (Vec<u8>, &str),
    #[case] calls: usize,
    #[case] keyed: bool,
) {
    let (served, text) = answer;
    let upstream = serve_each(vec![served; calls]).unwrap();
    let row = deployment("primary", "primary-id", "127.0.0.1:9");
    let (app, state) = booted(&config(&format!("{CLIENT_SIDE}model_list:\n{row}"))).await;
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    let address = upstream.address.to_string();
    let [first_settings, second_settings] = settings;
    let first = ask(app.clone(), &user_chat(&address, first_settings, extra)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    state.shared.cache_writes.wait_idle().await;
    let second = ask(app, &user_chat(&address, second_settings, extra)).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert!(second.body.contains(text), "{}", second.body);
    // the router stamps the picked row on a replayed answer as on a fresh one
    let model_id = header(&second.headers, "x-litellm-model-id");
    assert_eq!(model_id, Some("user-one"), "{}", second.body);
    let api_base = header(&second.headers, "x-litellm-model-api-base");
    assert!(
        api_base.is_some_and(|base| base.contains(&address)),
        "{api_base:?}"
    );
    let stamped = header(&second.headers, "x-litellm-cache-key").is_some();
    assert_eq!(stamped, keyed, "{}", second.body);
    assert_eq!(upstream.finish().unwrap().len(), calls);
}

// the client decorator answers a stored answer before route_request, keyed on the group's startup row
#[tokio::test]
async fn router_cached_answer_skips_the_upstream_call() {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}",
        deployment("primary", "primary-id", &upstream.address.to_string())
    );
    let (app, state) = booted(&config(&source)).await;
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    let first = ask(app.clone(), CHAT).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    state.shared.cache_writes.wait_idle().await;
    let second = ask(app, CHAT).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert!(header(&second.headers, "x-litellm-cache-key").is_some());
    assert!(
        second.body.contains("\"content\":\"hi\""),
        "{}",
        second.body
    );
    // the fixture answers one connection, so an uncached second call would have timed out
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/chat/completions HTTP/1.1"
    );
}

#[rstest]
#[case::direct("api_base", "[]")]
#[case::routed(
    "base_url",
    "[{model_name: primary, litellm_params: {model: openai/primary-model}}]"
)]
#[tokio::test]
async fn router_refuses_client_destinations_without_a_master_key(
    #[case] field: &str,
    #[case] rows: &str,
) {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let source =
        format!("general_settings: {{allow_client_side_credentials: true}}\nmodel_list: {rows}\n");
    let (app, _state) = booted(&config(&source)).await;
    let body = format!(
        r#"{{"model":"openai/primary-model","messages":[],"{field}":"http://{}/v1","api_key":"sk-client"}}"#,
        upstream.address
    );
    let answered = ask(app, &body).await;
    assert_eq!(
        answered.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        answered.body
    );
    assert_eq!(error_type(&answered.body), "auth_error");
    assert!(answered.body.contains(field));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

fn direct_config(address: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::from([("OPENAI_API_BASE".to_owned(), format!("http://{address}/v1"))]),
    }
    .load("general_settings: {allow_client_side_credentials: true}\nmodel_list: []\n")
    .unwrap()
}

#[tokio::test]
async fn router_direct_provider_error_preserves_the_class_and_headers() {
    let upstream = serve(
        reply(
            "429 Too Many Requests",
            &[JSON_TYPE, ("x-ratelimit-remaining-requests", "0")],
            r#"{"error":{"message":"slow down","type":"requests","param":"input"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (app, state) = booted(&direct_config(&upstream.address.to_string())).await;
    let seen = record_failures(&state);
    let answer = ask(
        app,
        r#"{"model":"openai/direct-model","messages":[],"api_key":"sk-client"}"#,
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        answer.body
    );
    let body: JsonValue = serde_json::from_str(&answer.body).unwrap();
    drain_tasks(&state).await;
    assert_eq!(seen.call_ids(), vec![Some("client-call".to_owned())]);
    assert_eq!(body["error"]["type"], "requests");
    assert_eq!(body["error"]["param"], "input");
    assert_eq!(
        header(&answer.headers, "x-ratelimit-remaining-requests"),
        Some("0")
    );
    upstream.finish().unwrap();
}

#[rstest]
#[case::buffered(false, reply("200 OK", &[JSON_TYPE], ANSWER), "\"content\":\"hi\"")]
#[case::streamed(true, reply("200 OK", &[SSE_TYPE], CHUNKS), "streamed-hi")]
#[tokio::test]
async fn router_absent_calls_the_configured_api_base(
    #[case] stream: bool,
    #[case] answer: Vec<u8>,
    #[case] text: &str,
) {
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state) = booted(&direct_config(&upstream.address.to_string())).await;
    let body = format!(
        r#"{{"model":"openai/direct-model","messages":[{{"role":"user","content":"hi"}}],"api_key":"sk-client","stream":{stream}}}"#
    );
    let answered = ask(app, &body).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    assert!(answered.body.contains(text), "{}", answered.body);
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(sent.head.contains("sk-client"), "{}", sent.head);
}

#[rstest]
#[case::empty_model_list("model_list: []\n", "primary")]
#[case::unknown_group(
    "model_list:\n  - {model_name: other, litellm_params: {model: openai/other, api_base: 'http://127.0.0.1:9/v1', api_key: k}}\n",
    "primary"
)]
#[tokio::test]
async fn router_unknown_model_answers_the_not_found_error(
    #[case] source: &str,
    #[case] model: &str,
) {
    let (app, _state) = booted(&config(source)).await;
    let answered = ask(app, CHAT).await;
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{}",
        answered.body
    );
    let envelope: JsonValue = serde_json::from_str(&answered.body).unwrap();
    let error = &envelope["error"];
    let text = format!(
        "/chat/completions: Invalid model name passed in model={model}. Call `/v1/models` to view available models for your key."
    );
    assert_eq!(error["message"], text.as_str());
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error["code"], "400");
}

#[rstest]
#[case::group("primary")]
#[case::deployment("openai/primary-model")]
#[tokio::test]
async fn router_selects_a_named_deployment_and_restores_the_client_model(#[case] requested: &str) {
    let upstream = serve(reply("200 OK", &[JSON_TYPE], ANSWER), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}",
        deployment("primary", "primary-id", &upstream.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = ask(app, &CHAT.replace("primary", requested)).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(
        header(&answer.headers, "x-litellm-model-id"),
        Some("primary-id")
    );
    let body: JsonValue = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(body["model"], requested);
    assert!(body.get("_hidden_params").is_none());
    assert!(upstream.finish().unwrap().body.contains("primary-model"));
}

#[tokio::test]
async fn router_reports_the_effective_timeout_after_selection() {
    let upstream = serve(
        reply("429 Too Many Requests", &[JSON_TYPE], REFUSED),
        Duration::ZERO,
    )
    .unwrap();
    let row = deployment("primary", "primary-id", &upstream.address.to_string())
        .replace("timeout: 5", "timeout: 45.5");
    let (app, _state) = booted(&config(&format!(
        "model_list:\n{row}router_settings: {{num_retries: 0}}\n"
    )))
    .await;
    let answer = ask(app, CHAT).await;
    assert_eq!(answer.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(header(&answer.headers, "x-litellm-timeout"), Some("45.5"));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn router_first_chunk_reaches_the_client_before_the_provider_finishes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let row = deployment("primary", "id", &address.to_string());
    let (app, _state) = booted(&config(&format!("model_list:\n{row}"))).await;
    let (sent, received) = oneshot::channel();
    let provider = async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 8192];
        let count = socket.read(&mut request).await.unwrap();
        assert_ne!(count, 0_usize);
        let (first, rest) = CHUNKS.split_once("\n\n").unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{first}\n\n",
            CHUNKS.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        received.await.unwrap();
        socket.write_all(rest.as_bytes()).await.unwrap();
    };
    let client = async move {
        let response = app
            .oneshot(posted("/v1/chat/completions", STREAMED))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut frames = response.into_body().into_data_stream();
        let first = frames.next().await.unwrap().unwrap();
        assert!(str::from_utf8(&first).unwrap().contains("streamed-hi"));
        sent.send(()).unwrap();
        let last = frames.collect::<Vec<_>>().await.pop().unwrap().unwrap();
        assert!(last.ends_with(b"data: [DONE]\n\n"));
    };
    timeout(Duration::from_secs(8), join(provider, client))
        .await
        .unwrap();
}

#[rstest]
#[case::retry("num_retries: 1", "x-litellm-attempted-retries", "primary")]
#[case::fallback(
    "num_retries: 0, fallbacks: [{primary: [backup]}]",
    "x-litellm-attempted-fallbacks",
    "backup"
)]
#[tokio::test]
async fn router_stream_preserves_attempts_provider_headers_and_fallback_events(
    #[case] settings: &str,
    #[case] count: &str,
    #[case] group: &str,
) {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &[JSON_TYPE], FAILED),
        reply(
            "200 OK",
            &[SSE_TYPE, ("x-ratelimit-remaining-requests", "3")],
            CHUNKS,
        ),
    ])
    .unwrap();
    let address = upstream.address.to_string();
    let source = format!(
        "general_settings: {{expose_fallback_errors_to_caller: true}}\nmodel_list:\n{}{}router_settings: {{{settings}, retry_after: 0}}\n",
        deployment("primary", "first", &address),
        deployment("backup", "second", &address),
    );
    let (app, _state) = booted(&config(&source)).await;
    let body = STREAMED.replace("true", r#"true,"include_fallback_errors":true"#);
    let response = ask(app, &body).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(header(&response.headers, count), Some("1"));
    assert_eq!(
        header(&response.headers, "x-ratelimit-remaining-requests"),
        Some("3")
    );
    assert_eq!(
        header(&response.headers, "x-litellm-model-group"),
        Some(group)
    );
    assert!(
        response.body.contains(&format!(r#""model":"{group}""#)),
        "{}",
        response.body
    );
    assert_eq!(
        response.body.contains("litellm-fallback-metadata"),
        group == "backup",
        "{}",
        response.body
    );
    assert!(!response.body.contains("_hidden_params"));
    assert_eq!(upstream.finish().unwrap().len(), 2_usize);
}

const DISCONNECT: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100\r\nx-ratelimit-remaining-requests: 0\r\nx-primary: yes\r\nConnection: close\r\n\r\n";

#[rstest]
#[case::alone("", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::backup(", fallbacks: [{primary: [backup]}]", StatusCode::OK)]
#[tokio::test]
async fn router_disconnect_after_headers_never_restarts_the_primary(
    #[case] extra: &str,
    #[case] status: StatusCode,
) {
    let primary = serve(DISCONNECT.to_vec(), Duration::ZERO).unwrap();
    let backup = serve(
        reply(
            "200 OK",
            &[
                SSE_TYPE,
                ("x-ratelimit-remaining-requests", "7"),
                ("x-backup", "yes"),
            ],
            CHUNKS,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "model_list:\n{}{}router_settings: {{num_retries: 0, retry_after: 0{extra}}}\n",
        deployment("primary", "first", &primary.address.to_string()),
        deployment("backup", "second", &backup.address.to_string()),
    );
    let (app, _state) = booted(&config(&source)).await;
    // A second primary request would block until the deployment's five second timeout.
    let answer = timeout(Duration::from_secs(3), ask(app, STREAMED))
        .await
        .unwrap();
    assert_eq!(answer.status, status, "{}", answer.body);
    assert!(primary.finish().unwrap().body.contains("primary-model"));
    if extra.is_empty() {
        assert!(
            answer.body.contains(STREAM_FAILURE_MESSAGE),
            "{}",
            answer.body
        );
        assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert!(backup.finish().unwrap().body.contains("backup-model"));
        assert_backup_stream(&answer);
    }
}

fn assert_backup_stream(answer: &Answered) {
    assert!(answer.body.contains("streamed-hi"));
    assert!(
        answer.body.contains(r#""model":"backup""#),
        "{}",
        answer.body
    );
    let headers = &answer.headers;
    for (name, value) in [
        ("x-litellm-model-id", "second"),
        ("x-litellm-model-group", "backup"),
        ("x-litellm-attempted-retries", "0"),
        ("x-litellm-attempted-fallbacks", "1"),
        ("x-ratelimit-remaining-requests", "7"),
        ("llm_provider-x-backup", "yes"),
    ] {
        assert_eq!(header(headers, name), Some(value), "{name}");
    }
    assert!(
        header(headers, "x-litellm-model-name")
            .unwrap()
            .contains("backup-model")
    );
    assert_eq!(header(headers, "llm_provider-x-primary"), None);
}

const BACKUP_FAILED: &str = "data: {\"error\":{\"message\":\"backup broke\",\"code\":500}}\n\n";

// install_fallback adopts the backup before its first read, so the headers name it even when that read fails or ends
#[rstest]
#[case::error_first(BACKUP_FAILED)]
#[case::empty("")]
#[tokio::test]
async fn router_adopted_backup_names_itself_when_its_first_read_fails_or_ends(
    #[case] events: &str,
) {
    let primary = serve(DISCONNECT.to_vec(), Duration::ZERO).unwrap();
    let backup = serve(
        reply("200 OK", &[SSE_TYPE, ("x-backup", "yes")], events),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "model_list:\n{}{}router_settings: {{num_retries: 0, retry_after: 0, fallbacks: [{{primary: [backup]}}]}}\n",
        deployment("primary", "first", &primary.address.to_string()),
        deployment("backup", "second", &backup.address.to_string()),
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = timeout(Duration::from_secs(3), ask(app, STREAMED))
        .await
        .unwrap();
    let headers = &answer.headers;
    assert_eq!(
        header(headers, "x-litellm-model-id"),
        Some("second"),
        "{}",
        answer.body
    );
    assert_eq!(header(headers, "llm_provider-x-backup"), Some("yes"));
    assert_eq!(header(headers, "llm_provider-x-primary"), None);
    primary.finish().unwrap();
    backup.finish().unwrap();
}

// each walk stamps the stream it returned, and the identity the stream adopted after that walk wins over the stamp
#[tokio::test]
async fn router_second_disconnect_names_the_third_deployment() {
    let primary = serve(DISCONNECT.to_vec(), Duration::ZERO).unwrap();
    let dropped = str::from_utf8(DISCONNECT)
        .unwrap()
        .replace("x-primary", "x-backup");
    let backup = serve(dropped.into_bytes(), Duration::ZERO).unwrap();
    let third = serve(
        reply("200 OK", &[SSE_TYPE, ("x-third", "yes")], CHUNKS),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "model_list:\n{}{}{}router_settings: {{num_retries: 0, retry_after: 0, fallbacks: [{{primary: [backup]}}, {{backup: [third]}}]}}\n",
        deployment("primary", "first", &primary.address.to_string()),
        deployment("backup", "second", &backup.address.to_string()),
        deployment("third", "last", &third.address.to_string()),
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = timeout(Duration::from_secs(3), ask(app, STREAMED))
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains("streamed-hi"), "{}", answer.body);
    let headers = &answer.headers;
    assert_eq!(header(headers, "x-litellm-model-id"), Some("last"));
    assert_eq!(header(headers, "llm_provider-x-third"), Some("yes"));
    assert_eq!(header(headers, "llm_provider-x-backup"), None);
    assert_eq!(header(headers, "llm_provider-x-primary"), None);
    assert!(
        header(headers, "x-litellm-model-name")
            .unwrap()
            .contains("third-model")
    );
    third.finish().unwrap();
}

const ROLE_ONLY: &str = "data: {\"id\":\"p1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n";

// each attempt's stream carries the group it routed to, so the backup's chunks name it after a primary chunk was already sent
#[tokio::test]
async fn router_backup_chunks_name_the_backup_group_after_a_role_only_primary_chunk() {
    let head = str::from_utf8(DISCONNECT)
        .unwrap()
        .replace("Content-Length: 100", "Content-Length: 1000");
    let primary = serve(format!("{head}{ROLE_ONLY}").into_bytes(), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &[SSE_TYPE], CHUNKS), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}{}router_settings: {{num_retries: 0, retry_after: 0, fallbacks: [{{primary: [backup]}}]}}\n",
        deployment("primary", "first", &primary.address.to_string()),
        deployment("backup", "second", &backup.address.to_string()),
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = timeout(Duration::from_secs(3), ask(app, STREAMED))
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let content = answer
        .body
        .split("\n\n")
        .find(|line| line.contains("streamed-hi"))
        .unwrap_or_default();
    assert!(content.contains(r#""model":"backup""#), "{}", answer.body);
    assert!(backup.finish().unwrap().body.contains("backup-model"));
    primary.finish().unwrap();
}

#[rstest]
#[case::initial(false, StatusCode::TOO_MANY_REQUESTS)]
#[case::committed(true, StatusCode::OK)]
#[tokio::test]
async fn router_provider_rate_limit_before_and_after_content(
    #[case] started: bool,
    #[case] expected: StatusCode,
) {
    let first = if started {
        CHUNKS.split_once("\n\n").unwrap().0
    } else {
        ""
    };
    let events =
        format!("{first}\n\ndata: {{\"error\":{{\"message\":\"slow down\",\"code\":429}}}}\n\n");
    let upstream = serve(reply("200 OK", &[SSE_TYPE], &events), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}router_settings: {{num_retries: 0}}\n",
        deployment("primary", "first", &upstream.address.to_string())
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = ask(app, STREAMED).await;
    assert_eq!(answer.status, expected, "{}", answer.body);
    assert_eq!(answer.body.contains("streamed-hi"), started);
    assert!(answer.body.contains(r#""code":"429""#), "{}", answer.body);
    assert!(answer.body.contains("throttling_error"), "{}", answer.body);
    assert!(answer.body.contains("slow down"), "{}", answer.body);
    upstream.finish().unwrap();
}

// _handle_stream_fallback_error also reads the status the provider sent, so a 413 mapped to a rate limit still skips the fallback
#[tokio::test]
async fn router_stream_413_mapped_to_429_never_calls_the_backup() {
    let events = "data: {\"error\":{\"message\":\"Request too large\",\"code\":413}}\n\n";
    let primary = serve(reply("200 OK", &[SSE_TYPE], events), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &[SSE_TYPE], CHUNKS), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}{}router_settings: {{num_retries: 0, retry_after: 0, fallbacks: [{{primary: [backup]}}]}}\n",
        deployment("primary", "first", &primary.address.to_string()),
        deployment("backup", "second", &backup.address.to_string()),
    );
    let (app, _state) = booted(&config(&source)).await;
    let answer = timeout(Duration::from_secs(3), ask(app, STREAMED))
        .await
        .unwrap();
    assert_eq!(
        answer.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        answer.body
    );
    assert!(answer.body.contains("Request too large"), "{}", answer.body);
    primary.finish().unwrap();
    assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn router_malformed_chunk_never_exposes_the_offending_value() {
    let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
    let malformed = CHUNKS.replace(r#""created":7"#, &format!(r#""created":"{secret}""#));
    let upstream = serve(reply("200 OK", &[SSE_TYPE], &malformed), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n{}router_settings: {{num_retries: 0}}\n",
        deployment("primary", "first", &upstream.address.to_string())
    );
    let (app, state) = booted(&config(&source)).await;
    let seen = record_failures(&state);
    let answer = ask(app, STREAMED).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        answer.body.contains(STREAM_FAILURE_MESSAGE),
        "{}",
        answer.body
    );
    assert!(!answer.body.contains(secret));
    drain_tasks(&state).await;
    assert_eq!(seen.call_ids(), vec![Some("client-call".to_owned())]);
    upstream.finish().unwrap();
}
