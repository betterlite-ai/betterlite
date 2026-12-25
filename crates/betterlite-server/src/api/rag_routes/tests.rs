#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::str;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::request_body_safety::SafetyError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::rag::document::RAGIngestResponse;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::rag::upload_security::EICAR_TEST_SIGNATURE;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock;
use betterlite_rag::rag_ingest_entry::entry::IngestCall;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::rag_query_call::pipeline::{QueryAnswer, QueryRequest};
use betterlite_sdk::router_completion::types::{RouterError, RouterStream};
use betterlite_server_ops::server_registries::vectors::VectorStores;
use futures_util::StreamExt as _;
use rstest::rstest;
use tokio::time::sleep;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt;
use tracing_subscriber::util::SubscriberInitExt as _;

use super::services::{Calls, Persistence};
use super::stream::source;
use super::{RagRoutes, StoreAccess, routes};
use crate::api::vector_file_routes::tests::support::{
    NoCache, NoRows, World, context, json, locked, object, store,
};
use crate::rag_ingest_store::entry::{IngestedFile, UploadedFileInfo};
use crate::rag_ingest_store::rows::{
    NewVectorStoreRow, RowError, StoredVectorStore, VectorStoreRows,
};
use crate::rag_ingest_store::store::{RagIngestStore, SaveCall};
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;
use crate::sse_data_generator::types::{CleanupOutcome, StreamCleanup};
use crate::stream_chunks::StreamItem;

const SETTINGS: &str = "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 1";
const ONE_KIB: &str =
    "general_settings:\n  master_key: sk-master\n  max_request_size_mb: 0.0009765625";
const RESPONSE_LIMIT: usize = 0x0001_0000;
const INGEST: &str = "/rag/ingest";
const QUERY: &str = "/rag/query";
const SOURCE: &str =
    r#"{"file_id":"input","ingest_options":{"vector_store":{"vector_store_id":"external"}}}"#;
const COMPLETED: &str =
    r#"{"id":"job","file_id":"output","vector_store_id":"external","status":"completed"}"#;
const REGISTERED: &str = r#"{"vector_store_id":"docs","team_id":"owner","custom_llm_provider":"openai","litellm_params":{"api_key":"server","region":null,"data_source_id":"official"}}"#;
const HIDDEN: &str = r#"{"litellm_call_id":"call","model_id":"deployment","cache_key":"hit","api_base":"https://up.example/v1?secret=yes","response_cost":2}"#;
const VIEWER: &str = r#"{"user_role":"internal_user_viewer"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin","user_id":"user","team_id":"team"}"#;

#[derive(Default)]
struct Script {
    inputs: Mutex<Vec<IngestCall>>,
    queries: Mutex<Vec<QueryRequest>>,
    saves: Mutex<Vec<Saved>>,
    failure: Option<ErrorClass>,
    response: Option<&'static str>,
    delay: Duration,
}

impl Script {
    fn new(failure: Option<ErrorClass>, response: Option<&'static str>, delay: Duration) -> Self {
        Self {
            inputs: Mutex::default(),
            queries: Mutex::default(),
            saves: Mutex::default(),
            failure,
            response,
            delay,
        }
    }
}

fn metadata(data: &JsonObject) {
    let value = serde_json::to_value(data).unwrap();
    let version = value
        .pointer("/metadata/litellm_api_version")
        .or_else(|| value.pointer("/litellm_metadata/litellm_api_version"));
    assert_eq!(version.and_then(JsonValue::as_str), Some("v-test"));
    assert!(!data.contains_key("retrieval_config"));
    assert!(!data.contains_key("ingest_options"));
}

struct Saved {
    result: IngestedFile,
    options: JsonObject,
    managed: bool,
    upload: Option<UploadedFileInfo>,
    url: Option<String>,
    user: Option<String>,
}

struct Chunks(Option<Json>);

#[async_trait]
impl RouterStream for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        Ok(self.0.take())
    }
    async fn close(&mut self) {}
    fn hidden_params(&self) -> JsonObject {
        object(HIDDEN)
    }
}

#[async_trait]
impl Calls for Script {
    async fn ingest(
        &self,
        call: IngestCall,
        data: JsonObject,
    ) -> Result<RAGIngestResponse, ErrorClass> {
        metadata(&data);
        locked(&self.inputs).push(call);
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        Ok(serde_json::from_str(self.response.unwrap_or(COMPLETED)).unwrap())
    }

    async fn query(&self, request: QueryRequest) -> Result<QueryAnswer, ErrorClass> {
        let stream = request.stream;
        metadata(&request.extras);
        locked(&self.queries).push(request);
        if !self.delay.is_zero() {
            sleep(self.delay).await;
        }
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if stream {
            return Ok(QueryAnswer::RouterStream(Box::new(Chunks(Some(json(
                r#"{"id":"delta","choices":[]}"#,
            ))))));
        }
        let body = format!(r#"{{"id":"answer","choices":[],"_hidden_params":{HIDDEN}}}"#);
        Ok(QueryAnswer::Response(serde_json::from_str(&body).unwrap()))
    }
}

#[async_trait]
impl Persistence for Script {
    async fn record(&self, call: SaveCall<'_>) {
        locked(&self.saves).push(Saved {
            result: call.ingested.clone(),
            options: call.options.clone(),
            managed: call.store_is_managed,
            upload: call.file.cloned(),
            url: call.file_url.map(str::to_owned),
            user: call.auth.user_id.clone(),
        });
    }
}

fn app(script: &Arc<Script>, database: bool) -> Router {
    let save = database.then(|| -> Arc<dyn Persistence> { Arc::<Script>::clone(script) });
    with_store(script, save, SETTINGS)
}

fn with_store(script: &Arc<Script>, save: Option<Arc<dyn Persistence>>, settings: &str) -> Router {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(settings).unwrap();
    let server = state_for(&config);
    let mut registry = VectorStoreRegistry::default();
    registry.add_store(store(REGISTERED));
    let state = RagRoutes {
        server: Arc::clone(&server),
        version: String::from("v-test"),
        calls: Arc::<Script>::clone(script),
        save,
        stores: Ok(StoreAccess {
            registry: Arc::new(VectorStores {
                stores: RwLock::new(Some(registry)),
                indexes: RwLock::default(),
            }),
            database: false,
            cache: Arc::new(NoCache),
            rows: Arc::new(NoRows),
            permissions: Arc::new(World),
            teams: Arc::new(World),
            sessions: Arc::new(World),
        }),
        cleanup: Arc::<Script>::clone(script),
    };
    with_key_auth(routes(state), &server)
}

async fn send(router: &Router, path: &str, body: &str, role: Option<&str>) -> Response {
    let mut request = Request::post(path).header("content-type", "application/json");
    if let Some(identity) = role {
        request = request.header("authorization", "Bearer sk-master");
        if !identity.is_empty() {
            request = request.extension(context(identity));
        }
    }
    router
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

async fn check(response: Response, status: StatusCode, expected: &str) -> HeaderMap {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, RESPONSE_LIMIT).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&bytes).unwrap(),
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
    parts.headers
}

async fn error(response: Response, status: StatusCode, message: &str) {
    let text = serde_json::to_string(message).unwrap();
    check(
        response,
        status,
        &format!(r#"{{"detail":{{"error":{text}}}}}"#),
    )
    .await;
}

async fn missing(router: &Router, path: &str, body: &str) {
    let response = send(router, path, body, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), RESPONSE_LIMIT)
        .await
        .unwrap();
    let envelope: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let detail = envelope.get("error").unwrap();
    assert_eq!(detail.get("code").unwrap(), "401");
    assert_eq!(detail.get("type").unwrap(), "auth_error");
}

#[rstest]
#[case::short(INGEST)]
#[case::versioned("/v1/rag/ingest")]
#[tokio::test]
async fn ingest_aliases_and_validation(#[case] path: &str) {
    let script = Arc::new(Script::default());
    let router = app(&script, true);
    let body = r#"{"ingest_options":{"vector_store":{}}}"#;
    missing(&router, path, body).await;
    error(
        send(&router, path, body, Some("")).await,
        StatusCode::BAD_REQUEST,
        "Must provide file, file_url, or file_id",
    )
    .await;
    assert!(locked(&script.inputs).is_empty());
}

#[rstest]
#[case::credentials(r#"{"api_key":"client"}"#, "'api_key' cannot be set in ingest_options.vector_store. Credentials must be configured server-side.".to_owned())]
#[case::nested(r#"{"list":[{"vector_store_id":""}],"base_url":"x"}"#,"vector_store_id must be a non-empty string".to_owned())]
#[case::provider(r#"{"custom_llm_provider":"other"}"#,"Provider 'other' is not supported for RAG ingestion. Supported providers: openai, bedrock, gemini, s3_vectors, vertex_ai".to_owned())]
#[case::destination(r#"{"base_url":"unsafe","custom_llm_provider":"other"}"#,SafetyError::Banned{param:"base_url".to_owned()}.to_string())]
#[tokio::test]
async fn ingest_rejects_before_provider(#[case] record: &str, #[case] text: String) {
    let script = Arc::new(Script::default());
    let body = format!(r#"{{"file_id":"f","ingest_options":{{"vector_store":{record}}}}}"#);
    error(
        send(&app(&script, false), INGEST, &body, Some(ADMIN)).await,
        StatusCode::BAD_REQUEST,
        &text,
    )
    .await;
    assert!(locked(&script.inputs).is_empty());
}

#[rstest]
#[case::absent("{}")]
#[case::empty(r#"{"vector_store_id":""}"#)]
#[tokio::test]
async fn ingest_view_only_role(#[case] record: &str) {
    let script = Arc::new(Script::default());
    let router = app(&script, false);
    let body = format!(
        r#"{{"file_id":"f","ingest_options":{{"other":{{"vector_store_id":"docs"}},"vector_store":{record}}}}}"#
    );
    error(send(&router,INGEST,&body,Some(VIEWER)).await,StatusCode::FORBIDDEN,"internal_user_viewer role can only ingest files to an existing vector store. Provide 'vector_store_id' in ingest_options.vector_store.").await;
    assert!(locked(&script.inputs).is_empty());
    check(
        send(&router, INGEST, SOURCE, Some(VIEWER)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    assert_eq!(locked(&script.inputs).len(), 1);
}

#[tokio::test]
async fn ingest_managed_store_merge() {
    let script = Arc::new(Script::default());
    let options = r#"{"name":"mine","vector_store":{"custom_llm_provider":"other","vector_store_id":"docs","data_source_id":"mine","file_description":"file","ignored":1}}"#;
    let body = format!(r#"{{"file_id":"input","ingest_options":{options}}}"#);
    check(
        send(&app(&script, true), INGEST, &body, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    let inputs = locked(&script.inputs);
    let call = inputs.first().unwrap();
    assert_eq!(call.options.name.as_deref(), Some("mine"));
    let merged = serde_json::to_value(&call.options.vector_store).unwrap();
    assert_eq!(merged,serde_json::from_str::<JsonValue>(r#"{"vector_store_id":"docs","data_source_id":"official","custom_llm_provider":"openai","api_key":"server","file_description":"file"}"#).unwrap());
    let records = locked(&script.saves);
    let saved = records.first().unwrap();
    assert!(saved.managed);
    assert_eq!(saved.options, object(options));
    assert_eq!(saved.user.as_deref(), Some("user"));
}

#[tokio::test]
async fn ingest_success_and_save() {
    let script = Arc::new(Script::default());
    check(
        send(&app(&script, true), INGEST, SOURCE, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    check(
        send(&app(&script, false), INGEST, SOURCE, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    let failed = r#"{"id":"job","status":"failed","error":"failed"}"#;
    let failure = Script::new(None, Some(failed), Duration::ZERO);
    check(
        send(&app(&Arc::new(failure), false), INGEST, SOURCE, Some(ADMIN)).await,
        StatusCode::OK,
        failed,
    )
    .await;
    assert_eq!(
        locked(&script.inputs).first().unwrap().file_id.as_deref(),
        Some("input")
    );
    let records = locked(&script.saves);
    assert_eq!(records.len(), 1);
    let saved = records.first().unwrap();
    assert!(!saved.managed);
    assert_eq!(saved.result.file_id.as_deref(), Some("output"));
    assert_eq!(saved.result.vector_store_id.as_deref(), Some("external"));
    assert_eq!(saved.upload, None);
    assert_eq!(saved.url, None);
}

fn limited() -> ErrorClass {
    serde_json::from_str(r#"{"family":"api","status":429,"context":{"message":"slow","model":"m","provider":"openai"}}"#).unwrap()
}

#[tokio::test]
async fn ingest_unexpected_error_is_500() {
    let script = Script::new(Some(limited()), None, Duration::ZERO);
    let calls = Arc::new(script);
    error(
        send(&app(&calls, true), INGEST, SOURCE, Some(ADMIN)).await,
        StatusCode::INTERNAL_SERVER_ERROR,
        "slow",
    )
    .await;
    assert!(locked(&calls.saves).is_empty());
}

#[rstest]
#[case::missing("{}", "model is required")]
#[case::blank(r#"{"model":""}"#, "model is required")]
#[case::zero(r#"{"model":0}"#, "model is required")]
#[case::absent(r#"{"model":"m"}"#, "messages is required")]
#[case::empty(r#"{"model":"m","messages":[]}"#, "messages is required")]
#[case::null(r#"{"model":"m","messages":null}"#, "messages is required")]
#[case::config(r#"{"model":"m","messages":[{}]}"#, "retrieval_config is required")]
#[case::object(
    r#"{"model":"m","messages":[{}],"retrieval_config":{}}"#,
    "retrieval_config is required"
)]
#[case::off(
    r#"{"model":"m","messages":[{}],"retrieval_config":false}"#,
    "retrieval_config is required"
)]
#[case::string(
    r#"{"model":"m","messages":[{}],"retrieval_config":"test"}"#,
    "retrieval_config must be an object"
)]
#[case::key(
    r#"{"model":"m","messages":[{}],"retrieval_config":{"x":1}}"#,
    "retrieval_config must contain 'vector_store_id'"
)]
#[tokio::test]
async fn query_required_fields(#[case] body: &str, #[case] text: &str) {
    let script = Arc::new(Script::default());
    let router = app(&script, false);
    error(
        send(&router, QUERY, body, Some(ADMIN)).await,
        StatusCode::BAD_REQUEST,
        text,
    )
    .await;
    error(
        send(&router, "/v1/rag/query", body, Some(ADMIN)).await,
        StatusCode::BAD_REQUEST,
        text,
    )
    .await;
    assert!(locked(&script.queries).is_empty());
}

#[rstest]
#[case::model("embedding_model")]
#[case::litellm("litellm_embedding_model")]
#[case::config("litellm_embedding_config")]
#[case::credential("litellm_credential_name")]
#[tokio::test]
async fn query_embedding_selection_and_auth(#[case] field: &str) {
    let script = Arc::new(Script::default());
    let router = app(&script, false);
    let body = format!(
        r#"{{"model":"m","messages":[{{}}],"retrieval_config":{{"vector_store_id":"","{field}":null}}}}"#
    );
    missing(&router, QUERY, &body).await;
    missing(&router, "/v1/rag/query", &body).await;
    let text = format!(
        "'{field}' cannot be set in retrieval_config. Embedding configuration comes from the vector store's server-side registration."
    );
    error(
        send(&router, QUERY, &body, Some(ADMIN)).await,
        StatusCode::BAD_REQUEST,
        &text,
    )
    .await;
    assert!(locked(&script.queries).is_empty());
}

const QUESTION: &str = r#"{"model":"m","messages":[{"content":"hi"}],"retrieval_config":{"vector_store_id":"external"}}"#;
const STREAM: &str = r#"{"model":"m","messages":[{"content":"hi"}],"retrieval_config":{"vector_store_id":"external"},"stream":true}"#;
const ANSWER: &str = r#"{"id":"answer","choices":[]}"#;

#[tokio::test]
async fn query_store_merge() {
    let (output, guard) = capture();
    let script = Arc::new(Script::default());
    let body = r#"{"model":"m","messages":[{"content":"hi"}],"retrieval_config":{"vector_store_id":"docs","region":"caller","custom_llm_provider":"other","top_k":5},"rerank":{"enabled":true}}"#;
    check(
        send(&app(&script, false), QUERY, body, Some(ADMIN)).await,
        StatusCode::OK,
        ANSWER,
    )
    .await;
    drop(guard);
    let logs = String::from_utf8(locked(&output.0).clone()).unwrap();
    assert!(
        logs.contains("RAG Query - model: m, vector_store_id: docs, custom_llm_provider: openai")
    );
    let calls = locked(&script.queries);
    let input = calls.first().unwrap();
    let expected = object(
        r#"{"api_key":"server","region":null,"custom_llm_provider":"openai","data_source_id":"official"}"#,
    );
    assert_eq!(input.vector_store_params.as_ref(), Some(&expected));
    let mut config = object(r#"{"vector_store_id":"docs","top_k":5}"#);
    config.extend(expected);
    assert_eq!(input.retrieval_config, config);
    assert_eq!(input.rerank, Some(object(r#"{"enabled":true}"#)));
}

fn headers(map: &HeaderMap) {
    assert_eq!(map.get("x-litellm-call-id").unwrap(), "call");
    assert_eq!(map.get("x-litellm-model-id").unwrap(), "deployment");
    assert_eq!(map.get("x-litellm-version").unwrap(), "v-test");
    assert_eq!(
        map.get("x-litellm-model-api-base").unwrap(),
        "https://up.example/v1"
    );
    assert_eq!(map.get("x-litellm-response-cost").unwrap(), "2");
    assert_eq!(map.get("x-litellm-cache-key").unwrap(), "hit");
}

#[tokio::test]
async fn query_success_headers() {
    let script = Arc::new(Script::default());
    let response = send(&app(&script, false), QUERY, QUESTION, Some(ADMIN)).await;
    headers(&check(response, StatusCode::OK, ANSWER).await);
    let calls = locked(&script.queries);
    let input = calls.first().unwrap();
    let metadata = input
        .extras
        .get("metadata")
        .or_else(|| input.extras.get("litellm_metadata"))
        .unwrap();
    let fields = serde_json::to_value(metadata).unwrap();
    assert_eq!(fields.get("user_api_key_user_id").unwrap(), "user");
    assert_eq!(fields.get("user_api_key_team_id").unwrap(), "team");
    assert_eq!(input.model, "m");
    assert_eq!(input.messages, json(r#"[{"content":"hi"}]"#));
    assert!(!input.stream);
    assert_eq!(input.vector_store_params, Some(JsonObject::new()));
}

#[tokio::test]
async fn query_streaming() {
    let script = Arc::new(Script::default());
    let response = send(&app(&script, false), QUERY, STREAM, Some(ADMIN)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let map = response.headers();
    headers(map);
    assert!(
        map.get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let bytes = to_bytes(response.into_body(), RESPONSE_LIMIT)
        .await
        .unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.contains("delta"));
    assert!(text.ends_with("data: [DONE]\n\n"));
}

#[tokio::test(start_paused = true)]
async fn slow_stream_sends_ping() {
    let script = Script::new(None, None, Duration::from_secs(3));
    let response = send(&app(&Arc::new(script), false), QUERY, STREAM, Some(ADMIN)).await;
    let bytes = to_bytes(response.into_body(), RESPONSE_LIMIT)
        .await
        .unwrap();
    assert!(bytes.starts_with(b": ping\n\n"));
    assert!(bytes.ends_with(b"data: [DONE]\n\n"));
}

#[rstest]
#[case::ordinary(QUESTION, limited(), StatusCode::TOO_MANY_REQUESTS, "slow")]
#[case::stream(STREAM, limited(), StatusCode::TOO_MANY_REQUESTS, "slow")]
#[case::local(
    QUESTION,
    plain_error("broken"),
    StatusCode::INTERNAL_SERVER_ERROR,
    "broken"
)]
#[tokio::test]
async fn query_error_status(
    #[case] body: &str,
    #[case] failure: ErrorClass,
    #[case] status: StatusCode,
    #[case] message: &str,
) {
    let script = Script::new(Some(failure), None, Duration::ZERO);
    let router = app(&Arc::new(script), false);
    error(
        send(&router, QUERY, body, Some(ADMIN)).await,
        status,
        message,
    )
    .await;
    let nested = r#"{"model":"m","messages":[{}],"retrieval_config":{"vector_store_id":"external","nested":[{"vector_store_id":"docs"}]}}"#;
    check(
        send(&router, QUERY, nested, Some(VIEWER)).await,
        StatusCode::FORBIDDEN,
        r#"{"detail":"Access denied: You do not have permission to access this vector store"}"#,
    )
    .await;
}

impl StreamCleanup<UserAPIKeyAuth> for Script {
    fn finalize(&self, _outcome: CleanupOutcome<UserAPIKeyAuth>) {}
}

#[tokio::test]
async fn ingest_upload_metadata() {
    let script = Arc::new(Script::default());
    let body = r#"{"file":{"filename":"caller.txt","content":"aGVsbG8="},"file_url":"https://example.org/doc","ingest_options":{"vector_store":{}}}"#;
    check(
        send(&app(&script, true), INGEST, body, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    let inputs = locked(&script.inputs);
    let request = inputs.first().unwrap();
    let file = request.file_data.as_ref().unwrap();
    assert_eq!(file.content.as_slice(), b"hello");
    assert_ne!(file.filename, "caller.txt");
    let records = locked(&script.saves);
    let saved = records.first().unwrap();
    assert_eq!(saved.url.as_deref(), Some("https://example.org/doc"));
    assert_eq!(request.file_url, saved.url);
    assert_eq!(
        saved.upload,
        Some(UploadedFileInfo {
            filename: file.filename.clone(),
            size: 5,
            content_type: "text/plain".to_owned()
        })
    );
}

#[derive(Default, Clone)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        locked(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture() -> (Logs, DefaultGuard) {
    let output = Logs::default();
    let writer = output.clone();
    let guard = fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .set_default();
    (output, guard)
}

#[tokio::test]
async fn ingest_log_privacy() {
    let script = Arc::new(Script::default());
    let router = app(&script, false);
    let (output, guard) = capture();
    let body = r#"{"file_id":"input","ingest_options":{"name":"visible","vector_store":{"vector_store_id":"docs","custom_llm_provider":"caller","password":"private-value"}}}"#;
    let response = send(&router, INGEST, body, Some(ADMIN)).await;
    drop(guard);
    assert_eq!(response.status(), StatusCode::OK);
    let logs = String::from_utf8(locked(&output.0).clone()).unwrap();
    let (_, line) = logs
        .lines()
        .find_map(|line| line.split_once("RAG Ingest - options:"))
        .unwrap();
    assert!(line.contains("caller"));
    assert!(line.contains("visible"));
    assert!(line.contains("custom_llm_provider: openai"));
    assert!(!line.contains("private-value"));
    assert!(!line.contains("server"));
    assert!(logs.contains("Checking database save conditions: prisma_client=false, response=true"));
    assert!(logs.contains("Skipping database save: prisma_client=false, response=true"));
}

const MULTIPART: &str = "multipart/form-data; boundary=doc";

fn upload_body(content: &str) -> String {
    format!(
        "--doc\r\nContent-Disposition: form-data; name=\"request\"\r\n\r\n{{\"ingest_options\":{{\"vector_store\":{{}}}}}}\r\n--doc\r\nContent-Disposition: form-data; name=\"file\"; filename=\"file.txt\"\r\nContent-Type: text/plain\r\n\r\n{content}\r\n--doc--\r\n"
    )
}

async fn upload(router: &Router, content: &str) -> Response {
    multipart(router, MULTIPART, upload_body(content)).await
}

async fn multipart(router: &Router, content_type: &str, body: String) -> Response {
    let request = Request::post("/v1/rag/ingest")
        .header("content-type", content_type)
        .header("authorization", "Bearer sk-master")
        .extension(context(ADMIN))
        .body(Body::from(body))
        .unwrap();
    router.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn ingest_multipart_scan() {
    let script = Arc::new(Script::default());
    let router = app(&script, true);
    let signature = str::from_utf8(EICAR_TEST_SIGNATURE).unwrap();
    check(
        upload(&router, signature).await,
        StatusCode::BAD_REQUEST,
        r#"{"detail":{"error":"Uploaded file was flagged by malware scanning (EICAR-STANDARD-ANTIVIRUS-TEST-FILE).","reason":"malware_detected"}}"#,
    )
    .await;
    assert!(locked(&script.inputs).is_empty());
    check(upload(&router, "hello").await, StatusCode::OK, COMPLETED).await;
    let records = locked(&script.saves);
    let file = records.first().unwrap().upload.as_ref().unwrap();
    assert_eq!(file.size, 5);
    assert_eq!(file.content_type, "text/plain");
}

#[derive(Default)]
struct BrokenRows(Mutex<Vec<String>>);

#[async_trait]
impl VectorStoreRows for BrokenRows {
    async fn find(&self, vector_store_id: &str) -> Result<Option<StoredVectorStore>, RowError> {
        locked(&self.0).push(vector_store_id.to_owned());
        Err(RowError::MetadataShape)
    }

    async fn create(&self, _row: NewVectorStoreRow) -> Result<(), RowError> {
        Err(RowError::MetadataShape)
    }

    async fn replace_metadata(&self, _id: &str, _metadata: String) -> Result<(), RowError> {
        Err(RowError::MetadataShape)
    }
}

#[tokio::test]
async fn ingest_survives_database_failure() {
    let script = Arc::new(Script::default());
    let rows = Arc::new(BrokenRows::default());
    let store = RagIngestStore {
        rows: Arc::<BrokenRows>::clone(&rows),
        clock: Arc::new(SystemClock),
    };
    let router = with_store(&script, Some(Arc::new(store)), SETTINGS);
    check(
        send(&router, INGEST, SOURCE, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    assert_eq!(locked(&rows.0).as_slice(), ["external"]);
}

#[tokio::test]
async fn ingest_nested_store_is_not_target() {
    let script = Arc::new(Script::default());
    let body = r#"{"file_id":"input","ingest_options":{"vector_store":{"vector_store_id":"external","custom_metadata":{"vector_store_id":"docs"}}}}"#;
    let router = app(&script, true);
    check(
        send(&router, INGEST, body, Some(ADMIN)).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    assert!(!locked(&script.saves).first().unwrap().managed);
    let inputs = locked(&script.inputs);
    let record = inputs
        .first()
        .unwrap()
        .options
        .vector_store
        .as_ref()
        .unwrap();
    assert!(record.contains_key("custom_metadata"));
    assert!(!record.contains_key("api_key"));
}

#[tokio::test]
async fn query_buffered_stream() {
    let body = format!(r#"[{{"id":"delta","_hidden_params":{HIDDEN}}},null]"#);
    let answer = QueryAnswer::ResponsesStream(json(&body));
    let mut buffered = source(answer).unwrap();
    assert_eq!(buffered.hidden, object(HIDDEN));
    let first = buffered.items.next().await.unwrap().unwrap();
    let StreamItem::Chunk(chunk) = first else {
        panic!("missing completion chunk");
    };
    assert!(!chunk.body.contains_key("_hidden_params"));
    assert_eq!(chunk.body.get("id").unwrap(), &json(r#""delta""#));
    let failure = buffered.items.next().await.unwrap().unwrap_err();
    assert_eq!(failure.message, "Expected an object in the query stream");
}

#[tokio::test]
async fn request_size_setting() {
    let script = Arc::new(Script::default());
    let router = with_store(&script, None, ONE_KIB);
    let accepted = format!("{QUESTION:1024}");
    check(
        send(&router, QUERY, &accepted, Some(ADMIN)).await,
        StatusCode::OK,
        ANSWER,
    )
    .await;
    let rejected = format!("{QUESTION:1025}");
    let response = send(&router, QUERY, &rejected, Some(ADMIN)).await;
    oversized(response, rejected.len(), 1024).await;
    assert_eq!(locked(&script.queries).len(), 1);
}

async fn invalid_body(response: Response, message: &str) {
    let expected = format!(
        r#"{{"error":{{"message":"{message}","type":"invalid_request_error","param":"request_body","code":"400"}}}}"#
    );
    check(response, StatusCode::BAD_REQUEST, &expected).await;
}

#[rstest]
#[case::ingest(INGEST, "{", "the request body is not valid JSON")]
#[case::query(QUERY, "{", "the request body is not valid JSON")]
#[case::ingest_array("/v1/rag/ingest", "[]", "the request body must be a JSON object")]
#[case::query_array("/v1/rag/query", "[]", "the request body must be a JSON object")]
#[tokio::test]
async fn invalid_json_envelope(#[case] path: &str, #[case] body: &str, #[case] message: &str) {
    let script = Arc::new(Script::default());
    let response = send(&app(&script, true), path, body, Some(ADMIN)).await;
    invalid_body(response, message).await;
    assert!(locked(&script.inputs).is_empty());
    assert!(locked(&script.queries).is_empty());
}

#[rstest]
#[case::boundary("multipart/form-data", "undecodable")]
#[case::name(
    MULTIPART,
    "--doc\r\nContent-Disposition: form-data\r\n\r\ntext\r\n--doc--\r\n"
)]
#[tokio::test]
async fn invalid_form_envelope(#[case] content_type: &str, #[case] body: &str) {
    let script = Arc::new(Script::default());
    let response = multipart(&app(&script, true), content_type, body.to_owned()).await;
    invalid_body(response, "the multipart form body was not decoded").await;
    assert!(locked(&script.inputs).is_empty());
}

#[rstest]
#[case::ingest(INGEST, SOURCE)]
#[case::query(QUERY, QUESTION)]
#[case::stream("/v1/rag/query", STREAM)]
#[tokio::test]
async fn missing_session_failure(#[case] path: &str, #[case] body: &str) {
    let script = Arc::new(Script::default());
    let router = with_store(
        &script,
        None,
        "general_settings:\n  master_key: sk-master\n  missing_session_id: reject",
    );
    let response = send(&router, path, body, Some(ADMIN)).await;
    error(
        response,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Request has no session id. Send an `x-litellm-session-id` header or `metadata.session_id`. Required by `general_settings.missing_session_id: reject`.",
    ).await;
    assert!(locked(&script.inputs).is_empty());
    assert!(locked(&script.queries).is_empty());
}

async fn oversized(response: Response, observed: usize, limit: usize) {
    let expected = format!(
        r#"{{"error":{{"message":"the request JSON body is {observed} bytes; the maximum is {limit}","type":"invalid_request_error","param":"body","code":"request_too_large"}}}}"#
    );
    check(response, StatusCode::PAYLOAD_TOO_LARGE, &expected).await;
}

#[tokio::test]
async fn multipart_default_limit() {
    let script = Arc::new(Script::default());
    let router = app(&script, true);
    let limit: usize = 0x0100_0000;
    let payload = limit
        .saturating_sub(upload_body("").len())
        .saturating_add(1);
    let body = upload_body(&"x".repeat(payload));
    let observed = body.len();
    let response = multipart(&router, MULTIPART, body).await;
    oversized(response, observed, limit).await;
    assert!(locked(&script.inputs).is_empty());
}

#[tokio::test]
async fn multipart_header_limit() {
    let script = Arc::new(Script::default());
    let router = with_store(
        &script,
        None,
        "general_settings:\n  master_key: sk-master\n  max_request_size_mb: 0.0000152587890625",
    );
    let response = multipart(&router, MULTIPART, String::new()).await;
    oversized(response, MULTIPART.len(), 16).await;
    assert!(locked(&script.inputs).is_empty());
}

#[tokio::test]
async fn multipart_configured_limit() {
    let script = Arc::new(Script::default());
    let router = with_store(&script, None, ONE_KIB);
    let payload = 1024_usize.saturating_sub(upload_body("").len());
    let accepted = upload_body(&"x".repeat(payload));
    assert_eq!(accepted.len(), 1024);
    check(
        multipart(&router, MULTIPART, accepted).await,
        StatusCode::OK,
        COMPLETED,
    )
    .await;
    let rejected = upload_body(&"x".repeat(payload.saturating_add(1)));
    let response = multipart(&router, MULTIPART, rejected).await;
    oversized(response, 1025, 1024).await;
    assert_eq!(locked(&script.inputs).len(), 1);
}
