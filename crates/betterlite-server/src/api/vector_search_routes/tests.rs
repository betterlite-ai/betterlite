#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::master_caller;
use clap::Parser as _;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use tower::ServiceExt as _;

use super::registry::{Stores, registration};
use super::target_models;
use crate::auth::auth_identity::AuthContext;
use crate::routes::{router, tests::state_for};

const SEARCH: &str = "/v1/vector_stores/vs_a/search";
const INDEX: &str = "/v1/indexes";
const INDEX_BODY: &str = r#"{"index_name":"docs","litellm_params":{"vector_store_index":"real","vector_store_name":"azure-ai-search"}}"#;
const RESULT: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[]}"#;
const CREATE: &str = r#"{"id":"vs_a","name":"notes","object":"vector_store"}"#;
const KEY: &str = "Bearer sk-master";

fn gateway(extra: &str) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: sk-master\n{extra}"
    ))
    .unwrap();
    router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

fn provider(status: &str, body: &str) -> (Router, Serving) {
    let answer = reply(
        status,
        &[("content-type", "application/json"), ("retry-after", "17")],
        body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let app = gateway(&format!(
        "litellm_settings:\n  api_base: http://{}/v1\n  api_key: sk-provider",
        server.address
    ));
    (app, server)
}

fn post(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("authorization", KEY)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "track-vector")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>, status: StatusCode) -> (HeaderMap, JsonValue) {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, stream) = response.into_parts();
    let bytes = to_bytes(stream, 65536).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    assert_eq!(
        parts.headers.get("content-type").unwrap(),
        "application/json"
    );
    (parts.headers, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::short("/vector_stores/vs_a/search", "vs_a")]
#[case::versioned(SEARCH, "vs_a")]
#[case::slash("/v1/vector_stores/region/a/search", "region%2Fa")]
#[case::encoded("/vector_stores/region%2Fa/search", "region%2Fa")]
#[tokio::test]
async fn search_aliases_and_path_id(#[case] path: &str, #[case] expected: &str) {
    let (app, server) = provider("200 OK", RESULT);
    let request = post(
        path,
        r#"{"query":"hello","vector_store_id":"body_id","other":42}"#,
    );
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(RESULT).unwrap());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "track-vector");
    let wire = server.finish().unwrap();
    assert_eq!(
        wire.line,
        format!("POST /v1/vector_stores/{expected}/search HTTP/1.1")
    );
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-provider")
    );
    assert!(!wire.head.contains("sk-master"));
    let payload: JsonValue = serde_json::from_str(&wire.body).unwrap();
    assert_eq!(payload.get("query"), Some(&json!("hello")));
}

#[rstest]
#[case::missing(None)]
#[case::invalid(Some("Bearer sk-wrong"))]
#[tokio::test]
async fn auth_precedes_selection(#[case] credential: Option<&str>) {
    let app = gateway("");
    let mut request = post(SEARCH, r#"{"embedding_model":null}"#);
    request.headers_mut().remove("authorization");
    if let Some(value) = credential {
        request
            .headers_mut()
            .insert("authorization", value.parse().unwrap());
    }
    let (_, body) = send(&app, request, StatusCode::UNAUTHORIZED).await;
    assert_error(&body, "authentication_error", "401");
}

fn assert_error(body: &JsonValue, kind: &str, code: &str) {
    let error = body.get("error").unwrap();
    assert_eq!(error.get("type"), Some(&json!(kind)));
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error.get("code"), Some(&json!(code)));
}

#[tokio::test]
async fn upstream_limit_keeps_retry_after() {
    let (app, server) = provider(
        "429 Too Many Requests",
        r#"{"error":{"message":"slow down"}}"#,
    );
    let (headers, body) = send(
        &app,
        post(SEARCH, r#"{"query":"hello"}"#),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert_error(&body, "rate_limit_error", "429");
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert!(server.finish().unwrap().line.contains("vs_a/search"));
}

#[rstest]
#[case::first(r#"{"embedding_model":null}"#, "embedding_model")]
#[case::credential(r#"{"litellm_credential_name":null}"#, "litellm_credential_name")]
#[case::model(r#"{"litellm_embedding_model":null}"#, "litellm_embedding_model")]
#[case::config(r#"{"litellm_embedding_config":null}"#, "litellm_embedding_config")]
#[case::sorted(r#"{"litellm_embedding_model":"x","litellm_embedding_config":{},"litellm_credential_name":"c","embedding_model":"y"}"#,"embedding_model")]
#[tokio::test]
async fn caller_embedding_selection_is_rejected(#[case] payload: &str, #[case] name: &str) {
    let (_, body) = send(&gateway(""), post(SEARCH, payload), StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body,
        json!({"detail":{"error":format!("'{name}' cannot be set in the search request body. Embedding configuration comes from the vector store's server-side registration.")}})
    );
}

#[tokio::test]
async fn registered_search_overlay() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let config = format!(
        "vector_store_registry:\n  - vector_store_name: notes\n    litellm_params:\n      vector_store_id: vs_a\n      custom_llm_provider: openai\n      api_key: sk-server\n      api_base: http://{}/registered\n      litellm_credential_name: inner",
        server.address
    );
    let request = post(
        SEARCH,
        r#"{"query":"hello","custom_llm_provider":"gemini"}"#,
    );
    let (_, body) = send(&gateway(&config), request, StatusCode::OK).await;
    assert_eq!(body.get("search_query"), Some(&json!("hello")));
    let actual = server.finish().unwrap();
    assert!(
        actual
            .line
            .contains("/registered/vector_stores/vs_a/search")
    );
    assert!(actual.head.contains("sk-server"));
}

#[rstest]
#[case::omitted(r#"{"vector_store_name":"not-projected"}"#,json!({}))]
#[case::nulls(r#"{"custom_llm_provider":null,"litellm_credential_name":null,"litellm_params":null}"#,json!({"custom_llm_provider":null,"litellm_credential_name":null}))]
#[case::inner(r#"{"custom_llm_provider":"openai","litellm_credential_name":"outer","litellm_params":{"api_key":"sk-server","litellm_credential_name":"inner"}}"#,json!({"custom_llm_provider":"openai","litellm_credential_name":"inner","api_key":"sk-server"}))]
fn registration_fields(#[case] raw: &str, #[case] expected: JsonValue) {
    let record: ManagedVectorStore = serde_json::from_str(raw).unwrap();
    assert_eq!(JsonValue::Object(registration(&record).unwrap()), expected);
}

#[rstest]
#[case::short("/vector_stores", "")]
#[case::versioned("/v1/vector_stores", "")]
#[case::null("/vector_stores", r#","target_model_names":null"#)]
#[case::empty("/vector_stores", r#","target_model_names":"""#)]
#[case::empty_list("/v1/vector_stores", r#","target_model_names":[]"#)]
#[case::zero("/v1/vector_stores", r#","target_model_names":0"#)]
#[tokio::test]
async fn create_target_models_without_enterprise(#[case] path: &str, #[case] suffix: &str) {
    let (app, server) = provider("200 OK", CREATE);
    let request = post(path, &format!(r#"{{"name":"notes"{suffix}}}"#));
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(CREATE).unwrap());
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/vector_stores HTTP/1.1");
    assert!(!sent.body.contains("target_model_names"));
    assert!(sent.body.contains("notes"));
}

#[rstest]
#[case::csv(json!(" gpt-4, ,gemini-2.0 "),json!(["gpt-4","","gemini-2.0"]))]
#[case::list(json!([" x ","y"]),json!([" x ","y"]))]
#[tokio::test]
async fn unavailable_managed_hook(#[case] names: JsonValue, #[case] parsed: JsonValue) {
    assert_eq!(
        JsonValue::Array(target_models(Some(names.clone())).unwrap()),
        parsed
    );
    let request = post(
        "/vector_stores",
        &json!({"target_model_names":names}).to_string(),
    );
    let (_, body) = send(&gateway(""), request, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(
        body,
        json!({"detail":"Managed vector stores not configured. Please ensure the proxy is initialized with database support."})
    );
}

#[tokio::test]
async fn invalid_target() {
    let request = post("/v1/vector_stores", r#"{"target_model_names":1}"#);
    let (_, body) = send(&gateway(""), request, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        body,
        json!({"detail":"target_model_names must be a comma-separated string or list of model names"})
    );
}

fn index_request(method: Method, identity: AuthContext) -> Request<Body> {
    let mut request = post(INDEX, INDEX_BODY);
    *request.method_mut() = method;
    request.extensions_mut().insert(identity);
    request
}

fn member() -> AuthContext {
    let mut identity = master_caller();
    identity.principal.roles.clear();
    let fields = BTreeMap::from([(
        "user_role".to_owned(),
        JsonData::String("internal_user".to_owned()),
    )]);
    identity.principal.source_key.0 =
        Some(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap());
    identity
}

#[rstest]
#[case::create(Method::POST, "create")]
#[case::list(Method::GET, "list")]
#[tokio::test]
async fn admin_before_database(#[case] method: Method, #[case] verb: &str) {
    let app = gateway("");
    let (_, denied) = send(
        &app,
        index_request(method.clone(), member()),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        denied,
        json!({"detail":format!("Only proxy admins can {verb} vector store indexes. Contact your LiteLLM administrator.")})
    );
    let (_, missing) = send(
        &app,
        index_request(method, master_caller()),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        missing,
        json!({"detail":CommonProxyErrors::DbNotConnectedError.as_str()})
    );
}

#[tokio::test]
async fn index_name_is_required() {
    let request = post(
        INDEX,
        r#"{"litellm_params":{"vector_store_index":"i","vector_store_name":"s"}}"#,
    );
    let (_, body) = send(&gateway(""), request, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        body,
        json!({"detail":[{"type":"missing","msg":"Field required","loc":["body","index_name"]}]})
    );
}

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[tokio::test]
async fn index_admin_create_and_list() {
    let url = Environment::parse_from(["indexes"])
        .url
        .map(SecretString::from);
    let schema = include_str!(
        "../../../../betterlite-db/src/schema_contract/fixtures/sql/20251101131415_add_managed_vector_store_index_table.sql"
    );
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![schema.to_owned()])
        .resolve()
        .await
        .unwrap();
    let app = gateway(&format!(
        "  database_url: '{}'",
        fixture.options.url.expose_secret()
    ));
    let mut admin = master_caller();
    let mut key = admin.principal.source_key.0.take().unwrap();
    key.view.token.user_id = Some("writer".to_owned());
    admin.principal.source_key.0 = Some(key);
    let (_, empty) = send(
        &app,
        index_request(Method::GET, admin.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(empty, json!({"object":"list","data":[]}));
    let (_, created) = send(
        &app,
        index_request(Method::POST, admin.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(created.get("created_by"), Some(&json!("writer")));
    assert_eq!(created.get("updated_by"), Some(&json!("writer")));
    assert_eq!(created.get("index_name"), Some(&json!("docs")));
    let (_, duplicate) = send(
        &app,
        index_request(Method::POST, admin.clone()),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(duplicate, json!({"detail":"Index docs already exists"}));
    let (_, listed) = send(&app, index_request(Method::GET, admin), StatusCode::OK).await;
    assert_eq!(listed, json!({"object":"list","data":[created]}));
    drop(app);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn registered_store_requires_grant() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap();
    let mut stores = Stores::new(&state_for(&config), None).unwrap();
    stores.registry.add_store(serde_json::from_str(r#"{"vector_store_id":"private","team_id":"owner","litellm_params":{"api_key":"server"}}"#).unwrap());
    let mut data = serde_json::from_str(r#"{"api_key":"caller"}"#).unwrap();
    let credential = member().principal.source_key.0.unwrap();
    let failure = stores
        .overlay(&mut data, "private", Some(&credential))
        .await
        .unwrap_err();
    assert_eq!(failure.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(failure.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonValue>(&bytes).unwrap(),
        json!({"detail":"Access denied: You do not have permission to access this vector store"})
    );
    stores
        .overlay(&mut data, "other", Some(&credential))
        .await
        .unwrap();
    assert_eq!(data.get("api_key"), Some(&json!("caller")));
    stores.overlay(&mut data, "private", None).await.unwrap();
    assert_eq!(data.get("api_key"), Some(&json!("server")));
}

#[rstest]
#[case::create("/v1/vector_stores",r#"{"name":"notes","custom_llm_provider":"gemini"}"#,r#"{"name":"fileSearchStores/a","displayName":"notes","createTime":"2025-01-01T00:00:00.000Z"}"#,"/v1beta/fileSearchStores")]
#[case::search(
    "/vector_stores/fileSearchStores/a/search",
    r#"{"query":["hello","world"],"custom_llm_provider":"gemini","max_num_results":3}"#,
    r#"{"candidates":[]}"#,
    "/v1beta/models/gemini-2.5-flash:generateContent"
)]
#[tokio::test]
async fn studio_dispatch(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] result: &str,
    #[case] expected: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], result),
        Duration::ZERO,
    )
    .unwrap();
    let env = BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", server.address),
        ),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
    ]);
    let config = ConfigLoader { lookup: env }
        .load("general_settings:\n  master_key: sk-master")
        .unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let (_, response) = send(&app, post(path, payload), StatusCode::OK).await;
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, format!("POST {expected} HTTP/1.1"));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
    let wire: JsonValue = serde_json::from_str(&sent.body).unwrap();
    if path.ends_with("/search") {
        assert_eq!(response.get("search_query"), Some(&json!("hello world")));
        assert_eq!(
            wire.pointer("/tools/0/file_search/file_search_store_names/0"),
            Some(&json!("fileSearchStores/a"))
        );
        assert_eq!(
            wire.pointer("/generationConfig/candidateCount"),
            Some(&json!(1))
        );
    } else {
        assert_eq!(wire, json!({"displayName":"notes"}));
        assert_eq!(response.get("id"), Some(&json!("fileSearchStores/a")));
    }
}
