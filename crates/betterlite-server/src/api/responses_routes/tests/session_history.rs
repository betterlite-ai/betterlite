use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::spend_bodies::support::Fields;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::{cached_call_write, master_view, other_key_view};
use crate::routes::tests::{executor_and_shared, router, state_for};
use crate::state::ServerState;

const CHAT_ANSWER: &str = r#"{"id":"chat_next","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"6"},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":1,"total_tokens":10}}"#;

const STORED_ANSWER: &str = r#"{"id":"chat_turn","object":"chat.completion","created":1741476541,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"4","refusal":null},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1,"total_tokens":6}}"#;

const STORED_TOOL: &str = r#"{"id":"chat_tool","object":"chat.completion","created":1741476541,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_weather","type":"function","index":0,"provider_specific_fields":null,"function":{"name":"weather","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;

const COLD_KEY: &str = "2026-06-01/time-10-00-01-000000_resp_cold_1.json";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Deserialize)]
struct SentChat<Message> {
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct SentMessage {
    role: String,
    #[serde(default)]
    content: Option<Json>,
    #[serde(default)]
    tool_calls: Option<Vec<SentCall>>,
}

#[derive(Deserialize)]
struct SentCall {
    id: String,
}

#[derive(Deserialize)]
struct FailureBody {
    error: FailureFields,
}

#[derive(Deserialize)]
struct FailureFields {
    #[serde(rename = "type")]
    kind: Json,
    param: Json,
    code: Json,
}

// S3Logger's cold read: the full request a truncated spend log row stands for
struct ColdRequest;

#[async_trait]
impl CallbackLogger for ColdRequest {
    fn callback_name(&self) -> &'static str {
        "s3_v2"
    }

    async fn cold_storage_request(&self, object_key: &str) -> Result<Option<Fields>, LoggerError> {
        if object_key != COLD_KEY {
            return Ok(None);
        }
        let request: Fields =
            serde_json::from_str(r#"{"model":"gpt-4o","input":"What is 2+2?"}"#).unwrap();
        Ok(Some(request))
    }
}

struct Seeded {
    upstream: Serving,
    fixture: PostgresFixture,
    state: Arc<ServerState>,
}

// one chat answer for the bridged call; a create that never reaches the provider leaves it unanswered
fn chat_upstream() -> Serving {
    serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            CHAT_ANSWER,
        ),
        Duration::ZERO,
    )
    .unwrap()
}

// the pinned schema with one stored aresponses turn, behind a server whose prisma_client is that database
async fn stored_turn(
    settings: &str,
    request_id: &str,
    request: &str,
    metadata: &str,
    answer: &str,
) -> Seeded {
    let upstream = chat_upstream();
    let url = Environment::parse_from(["responses-session-history"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .build()
        .unwrap();
    let row = format!(
        r#"INSERT INTO "LiteLLM_SpendLogs" (request_id, call_type, "startTime", "endTime", session_id, proxy_server_request, metadata, response) VALUES ('{request_id}', 'aresponses', '2026-06-01 10:00:00', '2026-06-01 10:00:01', 'sess-{request_id}', '{request}', '{metadata}', '{answer}');"#
    );
    pool.get().await.unwrap().batch_execute(&row).await.unwrap();
    let loaded = config(&upstream, settings);
    let (executor, mut memory) = executor_and_shared(&loaded, BTreeMap::new(), None);
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    Seeded {
        upstream,
        fixture,
        state: Arc::new(state),
    }
}

fn config(upstream: &Serving, settings: &str) -> Config {
    ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n{settings}", upstream.address
    )).unwrap()
}

async fn create(state: Arc<ServerState>, body: &'static str) -> Response {
    super::install(&state);
    router(state, Router::new(), Router::new())
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

// the create answered and the provider got one chat request, whose messages come back once the database is gone
async fn sent_messages<Message>(seeded: Seeded, response: Response) -> Vec<Message>
where
    Message: DeserializeOwned,
{
    let status = response.status();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let captured = seeded.upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(!captured.body.contains("__object__"), "{}", captured.body);
    seeded.fixture.close_async().await.unwrap();
    let sent: SentChat<Message> = serde_json::from_str(&captured.body).unwrap();
    sent.messages
}

fn replays_the_cached_call(messages: &[SentMessage]) -> bool {
    messages
        .iter()
        .filter_map(|message| message.tool_calls.as_ref())
        .flatten()
        .any(|call| call.id == "call_1")
}

#[tokio::test]
async fn session_history_replays_the_stored_turn() {
    let seeded = stored_turn(
        "",
        "resp_turn_1",
        r#"{"model":"gpt-4o","input":"What is 2+2?"}"#,
        "{}",
        STORED_ANSWER,
    )
    .await;
    let response = create(
        Arc::clone(&seeded.state),
        r#"{"model":"gpt-4o","input":"And 3+3?","previous_response_id":"resp_turn_1","use_chat_completions_api":true}"#,
    )
    .await;
    let messages: Vec<Json> = sent_messages(seeded, response).await;
    let expected: Vec<Json> = serde_json::from_str(
        r#"[{"role":"user","content":"What is 2+2?"},{"role":"assistant","content":"4"},{"role":"user","content":"And 3+3?"}]"#,
    ).unwrap();
    assert_eq!(messages, expected);
}

#[tokio::test]
async fn replay_omits_null_tool_fields() {
    let seeded = stored_turn(
        "",
        "resp_weather",
        r#"{"model":"gpt-4o","input":"Weather?"}"#,
        "{}",
        STORED_TOOL,
    )
    .await;
    let response = create(
        Arc::clone(&seeded.state),
        r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_weather","output":"sunny"}],"previous_response_id":"resp_weather","use_chat_completions_api":true}"#,
    )
    .await;
    let messages: Vec<Json> = sent_messages(seeded, response).await;
    let expected: Json = serde_json::from_str(
        r#"{"role":"assistant","tool_calls":[{"id":"call_weather","type":"function","index":0,"function":{"name":"weather","arguments":"{}"}}]}"#,
    ).unwrap();
    assert_eq!(messages[1], expected);
}

#[tokio::test]
async fn session_history_reads_a_truncated_turn_from_cold_storage() {
    let seeded = stored_turn(
        "litellm_settings:\n  cold_storage_custom_logger: s3_v2\n",
        "resp_cold_1",
        r#"{"model":"gpt-4o","input":"What is (litellm_truncated)"}"#,
        &format!(r#"{{"cold_storage_object_key":"{COLD_KEY}"}}"#),
        STORED_ANSWER,
    )
    .await;
    let identity = CallbackIdentity {
        class_name: String::from("s3_v2"),
        attributes: IndexMap::new(),
    };
    let registered = seeded
        .state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .register(
            identity,
            CallbackSink::Logger(Arc::new(ColdRequest)),
            CallbackList::Success,
        );
    assert_eq!(registered, Registration::Registered);
    let response = create(
        Arc::clone(&seeded.state),
        r#"{"model":"gpt-4o","input":"And 3+3?","previous_response_id":"resp_cold_1","use_chat_completions_api":true}"#,
    )
    .await;
    let messages: Vec<SentMessage> = sent_messages(seeded, response).await;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1].role, "assistant");
    assert_eq!(messages[1].content, Some(Json::Text(String::from("4"))));
    assert_eq!(
        messages[0].content,
        Some(Json::Text(String::from("What is 2+2?")))
    );
}

#[tokio::test]
async fn session_history_without_a_database_answers_400() {
    let upstream = chat_upstream();
    let state = state_for(&config(&upstream, ""));
    let response = create(
        state,
        r#"{"model":"gpt-4o","input":[],"previous_response_id":"resp_missing","use_chat_completions_api":true}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let failure: FailureBody = serde_json::from_slice(&bytes).unwrap();
    // LiteLLM's BadRequestError carries no type or param, so the proxy answers its status's type and a null param
    assert_eq!(
        failure.error.kind,
        Json::Text(String::from("invalid_request_error"))
    );
    assert_eq!(failure.error.param, Json::Null);
    assert_eq!(failure.error.code, Json::Text(String::from("400")));
    let Err(_unanswered) = upstream.finish() else {
        panic!("the bridge called the provider before the session raised");
    };
}

// a stored turn whose input is a tool result, replayed with the call cached in the master key's view or another key's
async fn tool_turn_exchange(seed_master: bool) -> bool {
    let seeded = stored_turn(
        "",
        "resp_tool_1",
        r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"sunny"}]}"#,
        "{}",
        STORED_ANSWER,
    )
    .await;
    let view = if seed_master {
        master_view(&seeded.state)
    } else {
        other_key_view(&seeded.state, "sk-second-key")
    };
    store_tool_calls(view.as_ref(), vec![cached_call_write()]);
    let response = create(
        Arc::clone(&seeded.state),
        r#"{"model":"gpt-4o","input":"thanks","previous_response_id":"resp_tool_1","use_chat_completions_api":true}"#,
    )
    .await;
    replays_the_cached_call(&sent_messages(seeded, response).await)
}

#[tokio::test]
async fn session_history_never_replays_another_callers_cached_call() {
    assert!(!tool_turn_exchange(false).await);
    assert!(tool_turn_exchange(true).await);
}
