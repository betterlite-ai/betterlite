#![cfg(test)]

mod resolution;

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::credentials::CredentialValue;
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use http::Request as HttpRequest;
use rstest::rstest;
use tempfile::NamedTempFile;
use tracing::Level;
use tracing::subscriber::set_default;

use super::{FileRoute, VectorFileCalls};
use crate::api::file_content_route::catalog::ContentGrants;
use crate::api::vector_file_resolution::model_hint::{ModelHintStep, model_hint_precedence};
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;
use crate::api::vector_file_resolution::{Caller, RoutingDeps, StoreDeps};
use crate::api::vector_file_routes::support::request_facts;
use crate::api::vector_file_routes::tests::support::context;
use crate::api::vector_management_read::database::PostgresVectorDatabase;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::failure::generic_failure;
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::messages_call::MessagesCallError;
use crate::routes::tests::ReplicaPair;
use crate::state::ServerState;

const CREATE: &str = "avector_store_file_create";
const LIST: &str = "avector_store_file_list";
const INPUT: &str = r#"{"vector_store_id":"vs_a","file_id":"file_7","attributes":{"tag":"blue"},"litellm_call_id":"call-7"}"#;
const OK: &str = r#"{"id":"file_7","object":"vector_store.file"}"#;
const HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("x-request-id", "req-7"),
];

fn server(deployed: SocketAddr, direct: SocketAddr, extra: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-one}}
    litellm_params:
      model: openai/text-embedding-3-small
      api_key: sk-deployment
      api_base: http://{deployed}
litellm_settings:
  api_base: http://{direct}
router_settings:
  num_retries: 0
{extra}"
    );
    let env = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]);
    let state = state_from(&source, &env);
    assert!(install_router(&state, false));
    state
}

fn returned(outcome: GenericOutcome) -> RequestMap {
    let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
        panic!("the file call did not return a JSON object");
    };
    let Some(Json::Object(hidden)) = fields.shift_remove("_hidden_params") else {
        panic!("attempt metadata missing");
    };
    assert_eq!(
        Json::Object(fields),
        serde_json::from_str::<Json>(OK).unwrap()
    );
    assert!(hidden.contains_key("_response_ms"));
    hidden
}

#[rstest]
#[case::deployment(Some(Json::Text("vs-group".to_owned())), "sk-deployment")]
#[case::absent(None, "sk-direct")]
#[case::null(Some(Json::Null), "sk-direct")]
#[tokio::test]
async fn create_selects_the_right_client(#[case] model: Option<Json>, #[case] key: &str) {
    let deployment = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(deployment.address, direct.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(
        r#"{
        "vector_store_id":"vs_a","file_id":"file_7","attributes":{"tag":"blue"},
        "litellm_call_id":"call-7","chunking_strategy":{"type":"auto"},"extra_body":{"marker":true}
    }"#,
    )
    .unwrap();
    if let Some(value) = model {
        args.insert("model".to_owned(), value);
    }
    let hidden = returned(calls.call_types.call(CREATE, args).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("call-7".to_owned()))
    );
    let (active, idle) = if key == "sk-deployment" {
        let Some(Json::Text(model_name)) = hidden.get("litellm_model_name") else {
            panic!("missing deployment model");
        };
        assert!(model_name.contains("text-embedding-3-small"));
        (deployment, direct)
    } else {
        (direct, deployment)
    };
    check_create(&active.finish().unwrap(), key);
    assert!(matches!(idle.finish(), Err(FixtureError::NoRequest)));
}

fn check_create(request: &Request, key: &str) {
    assert_eq!(request.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    let headers = request.head.to_ascii_lowercase();
    assert!(headers.contains(&format!("authorization: bearer {key}")));
    assert!(headers.contains("openai-beta: assistants=v2"));
    let expected = r#"{"file_id":"file_7","attributes":{"tag":"blue"},"chunking_strategy":{"type":"auto"},"marker":true}"#;
    assert_eq!(
        serde_json::from_str::<Json>(&request.body).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[rstest]
#[case::list("avector_store_file_list", "GET /vector_stores/vs_a/files")]
#[case::retrieve("avector_store_file_retrieve", "GET /vector_stores/vs_a/files/file_7")]
#[case::content(
    "avector_store_file_content",
    "GET /vector_stores/vs_a/files/file_7/content"
)]
#[case::update("avector_store_file_update", "POST /vector_stores/vs_a/files/file_7")]
#[case::delete("avector_store_file_delete", "DELETE /vector_stores/vs_a/files/file_7")]
#[tokio::test]
async fn file_call_uses_its_openai_path(#[case] name: &str, #[case] target: &str) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(INPUT).unwrap();
    args.insert(
        "extra_headers".to_owned(),
        serde_json::from_str(r#"{"X-File-Test":"probe"}"#).unwrap(),
    );
    let hidden = returned(calls.call_types.call(name, args).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("call-7".to_owned()))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, format!("{target} HTTP/1.1"));
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer sk-direct"));
    assert!(headers.contains("x-file-test: probe"));
    if name == "avector_store_file_update" {
        assert_eq!(
            serde_json::from_str::<Json>(&sent.body).unwrap(),
            serde_json::from_str::<Json>(r#"{"attributes":{"tag":"blue"}}"#).unwrap()
        );
    } else {
        assert!(sent.body.is_empty());
    }
}

#[tokio::test]
async fn update_merges_extra_body_last() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(INPUT).unwrap();
    let extra: Json =
        serde_json::from_str(r#"{"marker":true,"attributes":{"tag":"red"}}"#).unwrap();
    args.insert("extra_body".to_owned(), extra.clone());
    returned(
        calls
            .call_types
            .call("avector_store_file_update", args)
            .await
            .unwrap(),
    );
    let sent = mock.finish().unwrap();
    assert_eq!(serde_json::from_str::<Json>(&sent.body).unwrap(), extra);
}

#[tokio::test]
async fn list_forwards_query_and_uses_named_credentials() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(
        mock.address,
        mock.address,
        "credential_list:
  - credential_name: store
    credential_info: {}
    credential_values: {api_key: sk-store, extra_query: {limit: 22}}",
    );
    let calls = router_calls(&state).unwrap();
    let args = serde_json::from_str(
        r#"{
        "vector_store_id":"vs_a","litellm_credential_name":"store",
        "after":"a","before":"b","filter":"completed","limit":5,"order":"desc",
        "extra_query":{"limit":0,"cursor":"c"}
    }"#,
    )
    .unwrap();
    let outcome = calls
        .call_types
        .call("avector_store_file_list", args)
        .await
        .unwrap();
    returned(outcome);
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-store")
    );
    let (_, query) = sent.line.split_once('?').unwrap();
    let mut pairs: Vec<_> = query.split_once(' ').unwrap().0.split('&').collect();
    pairs.sort_unstable();
    assert_eq!(
        pairs.join("&"),
        "after=a&before=b&cursor=c&filter=completed&limit=0&order=desc"
    );
}

#[rstest]
#[case::create(CREATE)]
#[case::list(LIST)]
#[case::retrieve("avector_store_file_retrieve")]
#[case::content("avector_store_file_content")]
#[case::update("avector_store_file_update")]
#[case::delete("avector_store_file_delete")]
#[tokio::test]
async fn provider_failure_keeps_response_fields(#[case] name: &str) {
    let body = r#"{"error":{"message":"file missing","type":"missing_file","param":"file_id","code":"no_file"}}"#;
    let mock = serve(reply("404 Not Found", &HEADERS, body), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let result = calls
        .call_types
        .call(name, serde_json::from_str(INPUT).unwrap())
        .await;
    let Err(error) = result else {
        panic!("provider rejected the file");
    };
    assert!(matches!(error.class(), ErrorClass::NotFound(_)));
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("provider failure was lost");
    };
    assert_eq!(failure.status, Some(404));
    assert_eq!(failure.message, "file missing");
    assert_eq!(failure.error_type, None);
    assert_eq!(failure.param, None);
    assert_eq!(
        failure.provider_headers.unwrap().get("x-request-id"),
        Some("req-7")
    );
    mock.finish().unwrap();
}

#[tokio::test]
async fn executor_uses_the_supplied_logging_handle() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let handle = logging(12.0_f64);
    let request = GenericRequest {
        call_type: CREATE.to_owned(),
        args: serde_json::from_str(INPUT).unwrap(),
        logging: Some(handle.clone()),
        caller: None,
    };
    let executor = calls.call_types.executors.executor(CREATE).unwrap();
    let hidden = returned(executor.call(request).await.unwrap());
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    assert!(
        handle
            .state
            .lock()
            .unwrap()
            .optional_params
            .contains_key("file_id")
    );
    mock.finish().unwrap();
}

#[rstest]
#[case::create(CREATE)]
#[case::list("avector_store_file_list")]
#[case::retrieve("avector_store_file_retrieve")]
#[case::content("avector_store_file_content")]
#[case::update("avector_store_file_update")]
#[case::delete("avector_store_file_delete")]
#[tokio::test]
async fn explicit_unsupported_provider_fails_before_http(#[case] name: &str) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let calls = router_calls(&state).unwrap();
    let mut args: RequestMap = serde_json::from_str(INPUT).unwrap();
    args.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("azure".to_owned()),
    );
    let Err(error) = calls.call_types.call(name, args).await else {
        panic!("azure cannot process vector store files");
    };
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("no call failure");
    };
    assert_eq!(failure.status, Some(500));
    assert!(
        failure.message.contains("not supported for azure"),
        "{}",
        failure.message
    );
    assert_eq!(failure.error_type, None);
    assert!(failure.provider_headers.is_none());
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::direct(false, None, "api_base")]
#[case::alias(false, None, "base_url")]
#[case::model_less(true, None, "api_base")]
#[case::deployment(true, Some("vs-group"), "api_base")]
#[tokio::test]
async fn list_query_cannot_redirect_provider_credentials(
    #[case] table: bool,
    #[case] model: Option<&str>,
    #[case] field: &str,
) {
    let foreign = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let configured = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(configured.address, configured.address, "");
    let mut args = RequestMap::from([
        ("vector_store_id".to_owned(), Json::Text("vs_a".to_owned())),
        (
            field.to_owned(),
            Json::Text(format!("http://{}", foreign.address)),
        ),
    ]);
    if let Some(group) = model {
        args.insert("model".to_owned(), Json::Text(group.to_owned()));
    }
    let error = if table {
        let calls = router_calls(&state).unwrap();
        let Err(failure) = calls.call_types.call(LIST, args).await else {
            panic!("accepted the query destination");
        };
        failure
    } else {
        Box::pin(VectorFileCalls::new(&state).call(FileRoute::List, &args, None))
            .await
            .unwrap_err()
    };
    assert!(matches!(foreign.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(configured.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(generic_failure(error).status(), 400);
}

#[rstest]
#[case::direct_query(false, r#"{"vector_store_id":"vs_a","limit":"7"}"#, 7)]
#[case::routed_query(
    true,
    r#"{"model":"vs-group","vector_store_id":"vs_a","limit":"7"}"#,
    7
)]
#[case::named_limit(true, r#"{"vector_store_id":"vs_a","limit":5}"#, 5)]
#[case::zero(false, r#"{"vector_store_id":"vs_a","limit":"0"}"#, 0)]
#[tokio::test]
async fn list_limit_reaches_openai(
    #[case] table: bool,
    #[case] input: &str,
    #[case] expected: i64,
) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let args = serde_json::from_str(input).unwrap();
    send_list(&state, args, table).await;
    let sent = mock.finish().unwrap();
    assert_eq!(
        sent.line,
        format!("GET /vector_stores/vs_a/files?limit={expected} HTTP/1.1")
    );
}

async fn send_list(state: &Arc<ServerState>, args: RequestMap, table: bool) {
    if table {
        let calls = router_calls(state).unwrap();
        returned(calls.call_types.call(LIST, args).await.unwrap());
    } else {
        Box::pin(VectorFileCalls::new(state).call(FileRoute::List, &args, None))
            .await
            .unwrap();
    }
}

fn rotate_key(state: &ServerState, name: &str, key: &str) {
    let mut item = state.shared.credentials.find_credential(name).unwrap();
    item.credential_values.0.insert(
        "api_key".to_owned(),
        CredentialValue::from(JsonData::String(key.to_owned())),
    );
    state.shared.credentials.upsert_credentials(vec![item]);
}

#[tokio::test]
async fn credential_supplies_file_query_and_destination() {
    let configured = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let named = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let extra = format!(
        "credential_list:
  - credential_name: files
    credential_info: {{}}
    credential_values: {{api_key: sk-stale, api_base: 'http://{}', extra_query: {{limit: 8}}}}",
        named.address
    );
    let state = server(configured.address, configured.address, &extra);
    let args =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"files"}"#)
            .unwrap();
    let calls = router_calls(&state).unwrap();
    rotate_key(&state, "files", "sk-files");
    returned(calls.call_types.call(LIST, args).await.unwrap());
    let sent = named.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-files")
    );
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files?limit=8 HTTP/1.1");
    assert!(matches!(configured.finish(), Err(FixtureError::NoRequest)));
}

async fn database_registry() -> VectorStoreRegistry {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_ManagedVectorStoresTable"
        (vector_store_id, custom_llm_provider, litellm_credential_name, updated_at)
        VALUES ('vs_a', 'openai', 'managed', CURRENT_TIMESTAMP)"#,
    )
    .await;
    let db = PostgresVectorDatabase {
        stores: pair.stores.clone(),
    };
    let mut registry = VectorStoreRegistry::default();
    registry
        .lookup_or_database("vs_a", Some(&db))
        .await
        .unwrap();
    drop(db);
    pair.close().await;
    registry
}

#[tokio::test]
async fn database_store_credential_overrides_the_deployment() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(
        mock.address,
        mock.address,
        "credential_list:
  - credential_name: managed
    credential_info: {}
    credential_values: {api_key: sk-original}",
    );
    let calls = router_calls(&state).unwrap();
    let registry = database_registry().await;
    rotate_key(&state, "managed", "sk-managed");
    *state.shared.vector_stores.stores.write().unwrap() = Some(registry);
    let args =
        serde_json::from_str(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"f"}"#)
            .unwrap();
    returned(calls.call_types.call(CREATE, args).await.unwrap());
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-managed")
    );
    assert!(!sent.head.contains("sk-deployment"));
}

#[tokio::test]
async fn missing_credential_warns_and_preserves_environment_key() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let args =
        serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"missing"}"#)
            .unwrap();
    let sink = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::WARN)
        .with_writer(Arc::new(sink.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    Box::pin(VectorFileCalls::new(&state).call(FileRoute::List, &args, None))
        .await
        .unwrap();
    drop(guard);
    let log = fs::read_to_string(sink.path()).unwrap();
    assert!(log.contains("unknown vector store credential"));
    assert!(log.contains("missing"));
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-direct")
    );
}

#[tokio::test]
async fn routed_create_uses_rate_limit_retry_policy() {
    let body = r#"{"error":{"message":"slow down Bearer abcdefghijklmnop","type":"rate_limit_error","code":"vendor"}}"#;
    let headers = [
        ("content-type", "application/json"),
        ("retry-after", "0"),
        ("x-request-id", "rate"),
    ];
    let limited = reply("429 Too Many Requests", &headers, body);
    let mock = serve_each(vec![limited.clone(), limited]).unwrap();
    let state = server(
        mock.address,
        mock.address,
        "  disable_cooldowns: true
  retry_policy: {RateLimitErrorRetries: 1, DefaultRetries: 0}",
    );
    let calls = router_calls(&state).unwrap();
    let args =
        serde_json::from_str(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"f"}"#)
            .unwrap();
    let Err(error) = calls.call_types.call(CREATE, args).await else {
        panic!("both attempts were throttled");
    };
    let class = error.class();
    assert!(matches!(class, ErrorClass::RateLimit(_)));
    assert_eq!(class.metadata().openai_code.as_deref(), Some("429"));
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("missing rate limit failure");
    };
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.error_type.as_deref(), Some("throttling_error"));
    assert!(failure.message.contains("slow down"));
    assert!(failure.message.contains("REDACTED"));
    assert!(!failure.message.contains("abcdefghijklmnop"));
    assert_eq!(
        failure.provider_headers.unwrap().get("x-request-id"),
        Some("rate")
    );
    assert_eq!(mock.finish().unwrap().len(), 2);
}

fn apply_configured_store(state: &ServerState, live: bool, args: &mut RequestMap) {
    let mut registry = VectorStoreRegistry::default();
    registry
        .load_vector_stores_from_config(&state.config.sections.vector_store_registry.stores)
        .unwrap();
    let deps = StoreDeps {
        managed_store: None,
        registry: Some(&registry),
        should_lookup_registry: true,
    };
    apply_store_overlay(args, "vs_a", &deps).unwrap();
    if live {
        *state.shared.vector_stores.stores.write().unwrap() = Some(registry);
    }
}

fn store_overlay(state: &ServerState, live: bool) -> RequestMap {
    let mut args = serde_json::from_str(r#"{"vector_store_id":"vs_a","limit":"7"}"#).unwrap();
    apply_configured_store(state, live, &mut args);
    args
}

#[rstest]
#[case::direct(false)]
#[case::table(true)]
#[tokio::test]
async fn list_uses_configured_store_destination(#[case] table: bool) {
    let store = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let global = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let extra = format!(
        "vector_store_registry:
  - vector_store_name: files
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{}', api_key: sk-store}}",
        store.address
    );
    let state = server(global.address, global.address, &extra);
    with_resolution(&state, "vs_a", async {
        let args = store_overlay(&state, table);
        send_list(&state, args, table).await;
    })
    .await;
    let sent = store.finish().unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files?limit=7 HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-store")
    );
    assert!(matches!(global.finish(), Err(FixtureError::NoRequest)));
}

async fn hint_overlay(state: &ServerState, hint: &str) -> RequestMap {
    let catalog = FileCatalog::from_state(state).unwrap();
    let deps = RoutingDeps {
        catalog: Some(&catalog),
        grants: &ContentGrants::<FileCatalog>::Configured {
            max_recurse_depth: 5,
        },
        managed_files: None,
        require_managed_files: false,
    };
    let (parts, ()) = HttpRequest::get(format!("/vector_stores/vs_a/files?model={hint}"))
        .body(())
        .unwrap()
        .into_parts();
    let body = RequestBody::new();
    let facts = request_facts(&parts, &body);
    let auth = context(&format!(r#"{{"models":["{hint}"]}}"#));
    let caller = Caller {
        principal: &auth.principal,
        auth: auth.principal.source_key.0.as_ref().unwrap(),
    };
    let mut data = RequestMap::from([
        ("vector_store_id".to_owned(), Json::Text("vs_a".to_owned())),
        ("model".to_owned(), Json::Text(hint.to_owned())),
    ]);
    let step = model_hint_precedence(&mut data, &facts, Some(&caller), &deps)
        .await
        .unwrap();
    assert_eq!(step, ModelHintStep::CredentialsApplied);
    assert!(!data.contains_key("api_key"));
    data
}

#[rstest]
#[case::direct(false)]
#[case::routed(true)]
#[tokio::test]
async fn list_resolves_the_model_hint_destination_and_key(#[case] table: bool) {
    let deployed = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(deployed.address, direct.address, "");
    with_resolution(&state, "vs_a", async {
        let args = hint_overlay(&state, "vs-group").await;
        assert!(args.contains_key("api_base"));
        assert_eq!(
            args["model"],
            Json::Text("openai/text-embedding-3-small".to_owned())
        );
        send_list(&state, args, table).await;
    })
    .await;
    let sent = deployed.finish().unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deployment")
    );
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::wrong_url("api_base", "http://127.0.0.1:1")]
#[case::wrong_model("model", "openai/other-model")]
#[case::wrong_key("api_key", "sk-other")]
#[case::forged_selection("_vector_file_selection", "forged")]
#[tokio::test]
async fn list_rejects_mismatched_hint_fields(#[case] field: &str, #[case] value: &str) {
    let deployed = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(deployed.address, deployed.address, "");
    with_resolution(&state, "vs_a", async {
        let mut args = hint_overlay(&state, "vs-group").await;
        args.insert(field.to_owned(), Json::Text(value.to_owned()));
        let calls = router_calls(&state).unwrap();
        let Err(failure) = calls.call_types.call(LIST, args).await else {
            panic!("accepted mismatched model credentials");
        };
        assert_eq!(generic_failure(failure).status(), 400);
    })
    .await;
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn store_destination_is_bound_to_the_requested_store() {
    let store = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let extra = format!(
        "vector_store_registry:
  - vector_store_name: files
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{}'}}",
        store.address
    );
    let state = server(store.address, store.address, &extra);
    let failure = with_resolution(&state, "vs_a", async {
        let mut args = store_overlay(&state, true);
        args.insert("vector_store_id".to_owned(), Json::Text("vs_b".to_owned()));
        Box::pin(VectorFileCalls::new(&state).call(FileRoute::List, &args, None))
            .await
            .unwrap_err()
    })
    .await;
    assert_eq!(generic_failure(failure).status(), 400);
    assert!(matches!(store.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn first_configured_store_wins_without_a_live_registry() {
    let first = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let later = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let extra = format!(
        "vector_store_registry:
  - vector_store_name: first
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{}', api_key: sk-first}}
  - vector_store_name: later
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{}', api_key: sk-later}}",
        first.address, later.address
    );
    let state = server(later.address, later.address, &extra);
    *state.shared.vector_stores.stores.write().unwrap() = None;
    let mut args = store_overlay(&state, false);
    let sdk = VectorFileCalls::new(&state);
    let untrusted = Box::pin(sdk.call(FileRoute::List, &args, None))
        .await
        .unwrap_err();
    assert_eq!(generic_failure(untrusted).status(), 400);
    let valid = Box::pin(sdk.call(FileRoute::List, &args, None));
    with_resolution(&state, "vs_a", valid).await.unwrap();
    let sent = first.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-first")
    );
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}", later.address)),
    );
    let invalid = Box::pin(sdk.call(FileRoute::List, &args, None));
    let error = with_resolution(&state, "vs_a", invalid).await.unwrap_err();
    assert_eq!(generic_failure(error).status(), 400);
    assert!(matches!(later.finish(), Err(FixtureError::NoRequest)));
}

fn paired_deployments(first: SocketAddr, second: SocketAddr, group: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: other
    model_info: {{id: vs-other}}
    litellm_params: {{model: openai/embedding, api_base: 'http://{first}', api_key: sk-other}}
  - model_name: {group}
    model_info: {{id: vs-chosen}}
    litellm_params: {{model: openai/embedding, api_base: 'http://{second}', api_key: sk-chosen}}
router_settings: {{num_retries: 0}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    state
}

#[rstest]
#[case::direct(false)]
#[case::routed(true)]
#[tokio::test]
async fn shared_model_and_url_keep_the_authorized_group_key(#[case] table: bool) {
    let shared = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = paired_deployments(shared.address, shared.address, "permitted");
    with_resolution(&state, "vs_a", async {
        let args = hint_overlay(&state, "permitted").await;
        send_list(&state, args, table).await;
    })
    .await;
    let sent = shared.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-chosen")
    );
    assert!(!sent.head.contains("sk-other"));
}

#[tokio::test]
async fn deployment_hint_keeps_its_endpoint_and_key_inside_a_group() {
    let other = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let selected = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = paired_deployments(other.address, selected.address, "other");
    with_resolution(&state, "vs_a", async {
        let args = hint_overlay(&state, "vs-chosen").await;
        send_list(&state, args, true).await;
    })
    .await;
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
    let sent = selected.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-chosen")
    );
}

#[rstest]
#[case::direct(false)]
#[case::routed(true)]
#[tokio::test]
async fn wildcard_hint_preserves_the_concrete_model(#[case] table: bool) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:
  - model_name: 'openai/*'
    model_info: {{id: vs-pattern}}
    litellm_params: {{model: 'openai/*', api_base: 'http://{}', api_key: sk-pattern}}
router_settings: {{num_retries: 0}}",
        mock.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    with_resolution(&state, "vs_a", async {
        let args = hint_overlay(&state, "openai/embedding").await;
        assert_eq!(args["model"], Json::Text("openai/embedding".to_owned()));
        send_list(&state, args, table).await;
    })
    .await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-pattern")
    );
}

#[tokio::test]
async fn copying_resolved_fields_cannot_authorize_another_request() {
    let deployed = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(deployed.address, deployed.address, "");
    let args = with_resolution(&state, "vs_a", hint_overlay(&state, "vs-group")).await;
    let sdk = VectorFileCalls::new(&state);
    let failure = with_resolution(
        &state,
        "vs_a",
        Box::pin(sdk.call(FileRoute::List, &args, None)),
    )
    .await
    .unwrap_err();
    assert_eq!(generic_failure(failure).status(), 400);
    let calls = router_calls(&state).unwrap();
    let Err(error) = with_resolution(&state, "vs_a", calls.call_types.call(LIST, args)).await
    else {
        panic!("caller-supplied fields acquired a deployment credential");
    };
    assert_eq!(generic_failure(error).status(), 400);
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}
