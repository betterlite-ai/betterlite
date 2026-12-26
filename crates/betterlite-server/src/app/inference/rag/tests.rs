#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::serve as serve_http;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::app::inference;
use crate::app::inference::router_calls::router_calls;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;

const MASTER: &str = "Bearer sk-master";
const JSON: &str = "application/json";
const EVENTS: &str = "text/event-stream";
const ATTACHED: &str = r#"{"id":"file-rag-1","object":"vector_store.file","status":"completed","vector_store_id":"vs_rag_test"}"#;
const REGISTRY_INGEST: &str = r#"{"file_id":"file-rag-1","ingest_options":{"vector_store":{"custom_llm_provider":"openai","vector_store_id":"vs_rag_test"}}}"#;
const CREDENTIAL_INGEST: &str = r#"{"file_id":"file-rag-2","ingest_options":{"vector_store":{"custom_llm_provider":"openai","vector_store_id":"vs_unmanaged","litellm_credential_name":"rag-openai"}}}"#;
const QUESTION: &str = r#"{"model":"rag-chat","messages":[{"role":"user","content":"what is betterlite?"}],"retrieval_config":{"vector_store_id":"vs_rag_test","custom_llm_provider":"openai","top_k":2}}"#;
const STREAMED: &str = r#"{"model":"rag-chat","messages":[{"role":"user","content":"what is betterlite?"}],"retrieval_config":{"vector_store_id":"vs_rag_test","custom_llm_provider":"openai","top_k":2},"stream":true}"#;
const FOUND: &str = r#"{"object":"vector_store.search_results.page","search_query":"what is betterlite?","data":[{"file_id":"file-1","filename":"notes.txt","score":0.9,"attributes":{},"content":[{"type":"text","text":"betterlite is a gateway"}]}],"has_more":false,"next_page":null}"#;
const ANSWERED: &str = r#"{"id":"chatcmpl-rag","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"a gateway"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const CHUNKS: &str = concat!(
    r#"data: {"id":"chatcmpl-rag","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"a gateway"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-rag","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    "\n\n",
    "data: [DONE]\n\n"
);

struct Seen {
    path: String,
    authorization: Option<String>,
    body: String,
}

// the scripted provider: every request is recorded and takes the next answer in order
struct Upstream {
    seen: Mutex<Vec<Seen>>,
    answers: Mutex<Vec<(&'static str, &'static str)>>,
}

async fn answer(
    State(upstream): State<Arc<Upstream>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_owned());
    let seen = Seen {
        path: uri.path().to_owned(),
        authorization,
        body: String::from_utf8(body.to_vec()).unwrap(),
    };
    upstream
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(seen);
    let mut answers = upstream
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if answers.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (content_type, text) = answers.remove(0);
    ([(header::CONTENT_TYPE, content_type)], text).into_response()
}

// the address, the recorded requests and the task serving them, which ends when the test drops it
async fn upstream(
    answers: Vec<(&'static str, &'static str)>,
) -> (String, Arc<Upstream>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let shared = Arc::new(Upstream {
        seen: Mutex::default(),
        answers: Mutex::new(answers),
    });
    let app = Router::new()
        .fallback(answer)
        .with_state(Arc::clone(&shared));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve_http(listener, app).await.unwrap();
    });
    (format!("http://{address}"), shared, tasks)
}

fn registry(base: &str) -> String {
    format!(
        "vector_store_registry:\n  - vector_store_name: rag-docs\n    litellm_params:\n      vector_store_id: vs_rag_test\n      custom_llm_provider: openai\n      api_base: {base}/v1\n      api_key: rag-store-key\n"
    )
}

fn chat_model(base: &str) -> String {
    format!(
        "model_list:\n  - model_name: rag-chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {base}/v1\n      api_key: rag-chat-key\n"
    )
}

// the SDK target reads the environment's OpenAI base until B9946 hands it the picked deployment's api_base
fn openai_base(base: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(String::from("OPENAI_BASE_URL"), format!("{base}/v1"))])
}

// the inference area behind the same key layers router() puts around it, with the config's router installed
fn gateway(settings: &str, lookup: BTreeMap<String, String>) -> Router {
    let config = ConfigLoader { lookup }
        .load(&format!(
            "general_settings:\n  master_key: sk-master\n{settings}"
        ))
        .unwrap();
    let server = state_for(&config);
    // boot's config_vector_stores fills the registry slot the routes read, and state_for leaves it empty
    let mut stores = VectorStoreRegistry::default();
    let entries = &server.config.sections.vector_store_registry.stores;
    stores.load_vector_stores_from_config(entries).unwrap();
    *server.shared.vector_stores.stores.write().unwrap() = Some(stores);
    let construction = RouterConstruction::default();
    let _installed = server
        .shared
        .router
        .install_from_config(&server.config, false, construction)
        .unwrap();
    let calls = router_calls(&server).unwrap();
    with_key_auth(inference::mount(Router::new(), &server, &calls), &server)
}

async fn send(app: &Router, path: &str, key: Option<&str>, body: &str) -> Response {
    let mut request = Request::post(path).header(header::CONTENT_TYPE, JSON);
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    let built = request.body(Body::from(body.to_owned())).unwrap();
    app.clone().oneshot(built).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    str::from_utf8(&bytes).unwrap().to_owned()
}

fn seen(upstream: &Upstream) -> Vec<(String, Option<String>, String)> {
    let held = upstream.seen.lock().unwrap_or_else(PoisonError::into_inner);
    held.iter()
        .map(|item| {
            (
                item.path.clone(),
                item.authorization.clone(),
                item.body.clone(),
            )
        })
        .collect()
}

#[rstest]
#[case::ingest(
    "/rag/ingest",
    r#"{"ingest_options":{"vector_store":{"custom_llm_provider":"openai"}}}"#
)]
#[case::ingest_v1(
    "/v1/rag/ingest",
    r#"{"ingest_options":{"vector_store":{"custom_llm_provider":"openai"}}}"#
)]
#[case::query("/rag/query", r#"{"messages":[{"role":"user","content":"hi"}]}"#)]
#[case::query_v1("/v1/rag/query", r#"{"messages":[{"role":"user","content":"hi"}]}"#)]
#[tokio::test]
async fn four_paths_need_a_key(#[case] path: &str, #[case] body: &str) {
    let app = gateway("", BTreeMap::new());
    let refused = send(&app, path, None, body).await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let reached = send(&app, path, Some(MASTER), body).await;
    assert_eq!(reached.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ingest_uses_registry_store_credentials() {
    let (base, provider, _serving) = upstream(vec![(JSON, ATTACHED)]).await;
    let app = gateway(&registry(&base), BTreeMap::new());
    let response = send(&app, "/v1/rag/ingest", Some(MASTER), REGISTRY_INGEST).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains(r#""status":"completed""#));
    let requests = seen(&provider);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0, "/v1/vector_stores/vs_rag_test/files");
    assert_eq!(requests[0].1.as_deref(), Some("Bearer rag-store-key"));
    assert!(requests[0].2.contains("file-rag-1"));
}

#[tokio::test]
async fn ingest_resolves_config_credential() {
    let (base, provider, _serving) = upstream(vec![(JSON, ATTACHED)]).await;
    let settings = format!(
        "credential_list:\n  - credential_name: rag-openai\n    credential_info: {{}}\n    credential_values:\n      api_base: {base}/v1\n      api_key: rag-cred-key\n"
    );
    let app = gateway(&settings, BTreeMap::new());
    let response = send(&app, "/rag/ingest", Some(MASTER), CREDENTIAL_INGEST).await;
    assert_eq!(response.status(), StatusCode::OK);
    let requests = seen(&provider);
    assert_eq!(requests[0].0, "/v1/vector_stores/vs_unmanaged/files");
    assert_eq!(requests[0].1.as_deref(), Some("Bearer rag-cred-key"));
}

#[tokio::test]
async fn query_uses_shared_router() {
    let (base, provider, _serving) = upstream(vec![(JSON, FOUND), (JSON, ANSWERED)]).await;
    let app = gateway(
        &format!("{}{}", registry(&base), chat_model(&base)),
        openai_base(&base),
    );
    let response = send(&app, "/v1/rag/query", Some(MASTER), QUESTION).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("a gateway"));
    let requests = seen(&provider);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "/v1/vector_stores/vs_rag_test/search");
    assert_eq!(requests[0].1.as_deref(), Some("Bearer rag-store-key"));
    assert_eq!(requests[1].0, "/v1/chat/completions");
    assert_eq!(requests[1].1.as_deref(), Some("Bearer rag-chat-key"));
    assert!(requests[1].2.contains(r#""model":"gpt-4o-mini""#));
}

#[tokio::test]
async fn query_streams_with_production_generator() {
    let (base, _provider, _serving) = upstream(vec![(JSON, FOUND), (EVENTS, CHUNKS)]).await;
    let app = gateway(
        &format!("{}{}", registry(&base), chat_model(&base)),
        openai_base(&base),
    );
    let response = send(&app, "/rag/query", Some(MASTER), STREAMED).await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response.headers().get(header::CONTENT_TYPE).unwrap();
    assert!(content_type.to_str().unwrap().starts_with(EVENTS));
    let streamed = text(response).await;
    assert!(streamed.contains("a gateway"));
    assert!(streamed.contains("data: [DONE]"));
}

#[tokio::test]
async fn no_database_skips_the_save() {
    let (base, provider, _serving) = upstream(vec![(JSON, ATTACHED)]).await;
    let app = gateway(&registry(&base), BTreeMap::new());
    let response = send(&app, "/rag/ingest", Some(MASTER), REGISTRY_INGEST).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen(&provider).len(), 1);
}
