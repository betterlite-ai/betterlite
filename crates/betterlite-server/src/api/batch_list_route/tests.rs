#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, TeamIdentity, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, TeamRole};
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_patterns::grant::ModelGrantPattern;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::batch_list_route::BatchListRouteError;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::limit::BatchListLimitError;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::batch_list_route::{BatchListHeaders, BatchListQuery};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_routing_ids::routing::get_original_file_id;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_error_types::ModelAccessObject;
use betterlite_models::decisions::Json as ProjectedJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::xai_batches::transformation::BatchListObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;
#[path = "tests/live_xai_list.rs"]
mod live_xai_list;

const PAGE: &str = r#"{"object":"list","data":[{"id":"batch_abc","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000,"output_file_id":"file_out","error_file_id":""}],"first_id":"batch_abc","last_id":"batch_abc","has_more":false}"#;
const MANAGED_BATCH_SCHEMA: &str = r#"CREATE TABLE "LiteLLM_ManagedObjectTable" (id TEXT PRIMARY KEY, unified_object_id TEXT NOT NULL, model_object_id TEXT NOT NULL, file_object JSONB NOT NULL, file_purpose TEXT NOT NULL, created_at TIMESTAMP NOT NULL, created_by TEXT, updated_at TIMESTAMP NOT NULL, team_id TEXT, api_key TEXT);"#;

#[derive(Parser)]
struct PostgresEnvironment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn load_batch_config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::default(),
    }
    .load(yaml)
    .expect("the batch-list config loads")
}

async fn managed_batch_database() -> (PostgresFixture, Pool) {
    let url = PostgresEnvironment::parse_from(["batch-list-route-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![MANAGED_BATCH_SCHEMA.to_owned()],
    )
    .resolve()
    .await
    .expect("the managed batch database provisions");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the managed batch pool builds");
    (fixture, pool)
}

fn batch_list_upstream(request: &Request<Body>, requests: &Arc<AtomicUsize>) -> Response {
    requests.fetch_add(1, Ordering::SeqCst);
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let failed_deployment = authorization.ends_with("sk-batch-one");
    let page = if failed_deployment {
        r#"{"object":"list","data":[{"id":"batch_abc","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000}],"first_id":"batch_abc","last_id":"batch_abc","has_more":false}"#
    } else {
        r#"{"object":"list","data":[{"id":"batch_xyz","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000001}],"first_id":"batch_xyz","last_id":"batch_xyz","has_more":true}"#
    };
    let status = if failed_deployment {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    (status, [(CONTENT_TYPE, "application/json")], page).into_response()
}

#[derive(serde::Deserialize)]
struct PageResponse {
    data: Vec<BatchObject>,
    has_more: bool,
}

fn configured_application() -> Router {
    let config = load_batch_config("general_settings:\n  master_key: batch-list-test-key\n");
    configured_route(state_for(&config))
}
fn authenticated_request(path: &str) -> Request<Body> {
    Request::get(path)
        .header("authorization", "Bearer batch-list-test-key")
        .body(Body::empty())
        .expect("the request builds")
}

async fn start_upstream(upstream: Router) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream listener binds");
    let address = listener.local_addr().expect("the listener has an address");
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let _result = axum::serve(listener, upstream).await;
    });
    (address.to_string(), tasks)
}
fn configured_deployments(api_base: &str, deployments: &[(&str, &str)]) -> Config {
    let models = deployments
        .iter()
        .map(|(name, key)| format!("  - model_name: {name}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {api_base}\n      api_key: {key}"))
        .collect::<Vec<_>>()
        .join("\n");
    load_batch_config(&format!(
        "general_settings:\n  master_key: batch-list-test-key\nmodel_list:\n{models}\n"
    ))
}
async fn run_list_request(state: Arc<ServerState>, uri: &str, body: Body) -> Response {
    routes::tests::router(state, Router::new(), Router::new())
        .oneshot(
            Request::get(uri)
                .header("authorization", "Bearer batch-list-test-key")
                .body(body)
                .expect("the request builds"),
        )
        .await
        .expect("the route answers")
}
#[tokio::test]
async fn batch_list_provider_page() {
    let captured = Arc::new(Mutex::new(None));
    let upstream_capture = Arc::clone(&captured);
    let upstream = Router::new().route(
        "/v1/batches",
        any(move |request: Request<Body>| {
            let request_capture = Arc::clone(&upstream_capture);
            async move {
                let query = request.uri().query().unwrap_or_default().to_owned();
                let authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                *request_capture
                    .lock()
                    .expect("the capture lock is available") = Some((query, authorization));
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], PAGE).into_response()
            }
        }),
    );
    let (address, mut upstream_tasks) = start_upstream(upstream).await;
    let config = configured_deployments(
        &format!("http://{address}/v1"),
        &[("list-model", "sk-batch-list")],
    );
    let server_state = state_for(&config);
    assert_route_catalog(&server_state);
    let response = run_list_request(
        server_state,
        "/v1/batches?after=batch_previous&limit=7",
        Body::from(r#"{"model":"list-model"}"#),
    )
    .await;
    assert_provider_page_response(response, &captured).await;
    upstream_tasks.abort_all();
}

#[tokio::test]
async fn xai_batch_list_uses_the_xai_transport() {
    let (address, mut upstream_tasks) = start_upstream(xai_list_upstream()).await;
    let server = state_for(&managed_config());
    let page = xai_list_page(&server, &address).await;
    assert_eq!(page.object, Some(BatchListObject::List));
    assert!(page.data.is_empty());
    assert_eq!(page.has_more, Some(false));
    upstream_tasks.abort_all();
}

fn xai_list_upstream() -> Router {
    Router::new().route(
        "/v1/batches",
        any(|_request: Request<Body>| async {
            (
                StatusCode::OK,
                [(CONTENT_TYPE, "application/json")],
                r#"{"batches":[],"pagination_token":null}"#,
            )
        }),
    )
}

async fn xai_list_page(server: &Arc<ServerState>, address: &str) -> BatchListRouteResult {
    let route_state = super::BatchListRouteState::new(server);
    let base = Some(format!("http://{address}"));
    let key = Some(SecretString::from("xai-test-key"));
    xai_listing(&route_state, base, key)
        .await
        .expect("the XAI batch page decodes")
}

// one xAI listing through the route state's transport, with the call's own base and key
async fn xai_listing(
    route_state: &super::BatchListRouteState,
    base: Option<String>,
    key: Option<SecretString>,
) -> Result<BatchListRouteResult, super::transport::ProviderError> {
    let input = BatchListRouteInput {
        data: JsonObject::new(),
        query: BatchListQuery {
            model: None,
            target_model_names: None,
            provider: None,
            custom_llm_provider: None,
            after: Some(String::from("cursor")),
            limit: Some(7),
        },
        headers: BatchListHeaders::default(),
        provider: None,
    };
    let request = super::transport::provider_input("xai", &input, base, key, None);
    super::transport::list(
        &route_state.server.shared.client,
        &route_state.provider_settings,
        super::transport::XaiSources {
            settings: &route_state.xai_settings,
            secrets: &route_state.secrets,
        },
        request,
    )
    .await
}

async fn assert_provider_page_response(
    response: Response,
    captured: &Mutex<Option<(String, String)>>,
) {
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let page: PageResponse = serde_json::from_slice(&body).expect("the page decodes");
    assert_eq!(page.data.len(), 1);
    assert_ne!(page.data[0].id, "batch_abc");
    assert!(!page.has_more);
    let captured_request = {
        let mut capture_guard = captured.lock().expect("the capture lock is available");
        capture_guard.take()
    };
    let (query, authorization) = captured_request.expect("the provider request was captured");
    assert!(query.contains("after=batch_previous"));
    assert!(query.contains("limit=7"));
    assert_eq!(authorization, "Bearer sk-batch-list");
}
fn assert_route_catalog(server_state: &Arc<ServerState>) {
    let catalog = super::credentials::RouteCatalog {
        server: server_state,
    };
    assert_eq!(
        CredentialCatalog::model_names(&catalog, None).expect("the model catalog reads"),
        vec![String::from("list-model")]
    );
    assert_eq!(
        CredentialCatalog::model_access_groups(&catalog).expect("the model access groups read"),
        IndexMap::<String, Vec<String>>::default()
    );
    assert_eq!(
        ProviderModels::valid_models(&super::credentials::NoProviders, None, None),
        None
    );
    assert_catalog_deployment(&catalog);
}
fn assert_catalog_deployment(catalog: &super::credentials::RouteCatalog<'_>) {
    let deployment_rows =
        CredentialCatalog::deployments(catalog).expect("the deployment rows read");
    assert_eq!(deployment_rows.len(), 1);
    let deployment_id = deployment_rows
        .first()
        .and_then(|row| row.info_text("id"))
        .expect("the deployment has an id");
    assert_eq!(
        CredentialCatalog::resolved_model_info(catalog, "list-model")
            .expect("resolved model info reads"),
        None
    );
    assert_catalog_credentials(catalog, deployment_id);
}
fn assert_catalog_credentials(catalog: &super::credentials::RouteCatalog<'_>, deployment_id: &str) {
    assert_eq!(
        CredentialSource::credentials_with_provider(catalog, "list-model", None)
            .expect("model credentials resolve")
            .and_then(|values| super::credentials::text_field(&values, "api_key")),
        Some(String::from("sk-batch-list"))
    );
    assert_eq!(
        CredentialSource::credentials_with_provider(catalog, deployment_id, None)
            .expect("deployment-id credentials resolve")
            .and_then(|values| super::credentials::text_field(&values, "api_key")),
        Some(String::from("sk-batch-list"))
    );
}
#[tokio::test]
async fn batch_list_provider_fallback_uses_the_configured_credential_catalog() {
    let captured = Arc::new(Mutex::new(None));
    let upstream_capture = Arc::clone(&captured);
    let upstream = Router::new().route(
        "/v1/batches",
        any(move |request: Request<Body>| {
            let request_capture = Arc::clone(&upstream_capture);
            async move {
                *request_capture
                    .lock()
                    .expect("the capture lock is available") = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], PAGE).into_response()
            }
        }),
    );
    let (address, mut upstream_tasks) = start_upstream(upstream).await;
    let response = run_list_request(
        state_for(&configured_deployments(
            &format!("http://{address}/v1"),
            &[("list-model", "sk-batch-list")],
        )),
        "/openai/v1/batches?provider=azure",
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *captured.lock().expect("the capture lock is available"),
        Some(String::from("Bearer sk-batch-list"))
    );
    upstream_tasks.abort_all();
}
#[tokio::test]
async fn managed_batch_list_scopes_visibility_and_encodes_ids() {
    let (_fixture, pool) = managed_batch_database().await;
    insert_managed_batch_rows(&pool).await;
    let config = managed_config();
    let server = state_for(&config);
    attach_store(&server, Some(Arc::new(PostgresStore { pool: Some(pool) })));
    let state = super::BatchListRouteState::new(&server);
    let principal = managed_principal();
    let input = managed_input();
    assert_managed_pages(&state, &input, &principal).await;
    assert_managed_failure(&config, &input, &principal).await;
}

async fn insert_managed_batch_rows(pool: &Pool) {
    let client = pool.get().await.expect("the database client is available");
    client
        .batch_execute(
            r#"
            INSERT INTO "LiteLLM_ManagedObjectTable"
                (id, unified_object_id, model_object_id, file_object, file_purpose,
                 created_at, created_by, updated_at, team_id, api_key)
            VALUES
                ('own', 'model_id:model-a;llm_batch_id:batch-own', 'batch-own',
                 '{"id":"batch-own","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file-own","completion_window":"24h","created_at":1700000000}',
                 'batch', '2026-01-01 00:00:01', 'user-1', '2026-01-01 00:00:01', NULL, NULL),
                ('team', 'model_id:model-a;llm_batch_id:batch-team', 'batch-team',
                 '{"id":"batch-team","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file-team","completion_window":"24h","created_at":1700000001}',
                 'batch', '2026-01-01 00:00:02', NULL, '2026-01-01 00:00:02', 'team-1', NULL),
                ('key', 'model_id:model-a;llm_batch_id:batch-key', 'batch-key',
                 '{"id":"batch-key","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file-key","completion_window":"24h","created_at":1700000002}',
                 'batch', '2026-01-01 00:00:03', NULL, '2026-01-01 00:00:03', NULL, 'key-1'),
                ('other', 'model_id:model-a;llm_batch_id:batch-other', 'batch-other',
                 '{"id":"batch-other","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file-other","completion_window":"24h","created_at":1700000003}',
                 'batch', '2026-01-01 00:00:04', 'user-2', '2026-01-01 00:00:04', 'team-2', 'key-2');
            "#,
        )
        .await
        .expect("the managed batch rows insert");
    drop(client);
}

fn managed_config() -> Config {
    load_batch_config("general_settings:\n  master_key: batch-list-test-key\n")
}

fn attach_store(server: &Arc<ServerState>, store: Option<Arc<PostgresStore>>) {
    *server
        .managed_batch_store
        .lock()
        .expect("the managed batch store lock is available") = Some(store);
}

fn managed_principal() -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: String::from("user-1"),
        issuer: None,
        audience: Vec::new(),
        user: Some(UserIdentity {
            id: String::from("user-1"),
            external_id: None,
            user_name: None,
            email: None,
            display_name: None,
        }),
        organization: None,
        teams: vec![TeamIdentity {
            id: String::from("team-1"),
            name: None,
            role: TeamRole::Member,
        }],
        project: None,
        end_user: None,
        roles: Vec::new(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef {
            key_id: None,
            token_id: Some(String::from("key-1")),
        },
        network: NetworkContext::default(),
        source_key: SourceKey::default(),
    }
}

fn managed_input() -> BatchListRouteInput {
    BatchListRouteInput {
        data: JsonObject::new(),
        query: BatchListQuery {
            model: None,
            target_model_names: Some(String::from("model-a,model-b")),
            provider: None,
            custom_llm_provider: None,
            after: None,
            limit: Some(3),
        },
        headers: BatchListHeaders::default(),
        provider: None,
    }
}

async fn assert_managed_pages(
    state: &super::BatchListRouteState,
    input: &BatchListRouteInput,
    principal: &Principal,
) {
    let Some(page) = super::managed::list(state, input, Some(principal))
        .await
        .expect("the managed batches load")
    else {
        panic!("the configured managed repository returns a page");
    };
    assert_eq!(page.data.len(), 3);
    assert_eq!(page.has_more, Some(false));
    assert_eq!(
        page.data
            .iter()
            .map(|batch| get_original_file_id(&batch.id))
            .collect::<Vec<_>>(),
        vec![
            String::from("batch-key"),
            String::from("batch-team"),
            String::from("batch-own")
        ]
    );
    let mut anonymous = principal.clone();
    anonymous.user = None;
    anonymous.teams.clear();
    anonymous.credential_ref = CredentialRef::default();
    assert!(
        super::managed::list(state, input, Some(&anonymous))
            .await
            .expect("an anonymous principal does not query managed batches")
            .is_none()
    );
    assert_managed_cursor_pages(state, input, principal).await;
}

async fn assert_managed_cursor_pages(
    state: &super::BatchListRouteState,
    input: &BatchListRouteInput,
    principal: &Principal,
) {
    let mut paged_input = input.clone();
    paged_input.query.limit = Some(2);
    let Some(first_page) = super::managed::list(state, &paged_input, Some(principal))
        .await
        .expect("the managed first page loads")
    else {
        panic!("the configured managed repository returns the first page");
    };
    assert_eq!(first_page.data.len(), 2);
    assert_eq!(first_page.has_more, Some(true));
    paged_input.query.after = Some(String::from("batch-team"));
    let Some(after_page) = super::managed::list(state, &paged_input, Some(principal))
        .await
        .expect("the managed page after the cursor loads")
    else {
        panic!("the configured managed repository returns the page after the cursor");
    };
    assert_eq!(after_page.data.len(), 1);
    assert_eq!(get_original_file_id(&after_page.data[0].id), "batch-own");
}

async fn assert_managed_failure(
    config: &Config,
    paged_input: &BatchListRouteInput,
    principal: &Principal,
) {
    let unavailable_server = state_for(config);
    attach_store(
        &unavailable_server,
        Some(Arc::new(PostgresStore { pool: None })),
    );
    let unavailable_state = super::BatchListRouteState::new(&unavailable_server);
    let error = super::managed::list(&unavailable_state, paged_input, Some(principal))
        .await
        .expect_err("a configured database without a pool fails");
    let response =
        super::response::proxy_failure("internal_server_error", None, "500", &error.to_string());
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_field(&body, "error", "type"),
        Some(&ProjectedJson::Text(String::from("internal_server_error")))
    );
    assert_eq!(
        body_field(&body, "error", "param"),
        Some(&ProjectedJson::Null)
    );
    assert_eq!(
        body_field(&body, "error", "code"),
        Some(&ProjectedJson::Text(String::from("500")))
    );
}

#[test]
fn managed_listing_requires_explicit_file_setting() {
    let default_config =
        load_batch_config("general_settings:\n  master_key: batch-list-test-key\n");
    let default_state = state_for(&default_config);
    *default_state
        .managed_batch_store
        .lock()
        .expect("the managed batch store lock is available") =
        Some(Some(Arc::new(PostgresStore { pool: None })));
    let default_route_state = super::BatchListRouteState::new(&default_state);
    assert!(!super::managed::listing_enabled(&default_route_state));

    let managed_config = load_batch_config(
        "general_settings:\n  master_key: batch-list-test-key\nlitellm_settings:\n  require_managed_files: true\n",
    );
    let managed_state = state_for(&managed_config);
    let managed_route_state = super::BatchListRouteState::new(&managed_state);
    assert!(super::managed::listing_enabled(&managed_route_state));
}

#[tokio::test]
async fn target_model_names_merge_all_deployments_without_encoding_ids() {
    let requests = Arc::new(AtomicUsize::new(0));
    let upstream_requests = Arc::clone(&requests);
    let upstream = Router::new().route(
        "/v1/batches",
        any(move |request: Request<Body>| {
            let request_capture = Arc::clone(&upstream_requests);
            async move { batch_list_upstream(&request, &request_capture) }
        }),
    );
    let (address, mut upstream_tasks) = start_upstream(upstream).await;
    let config = configured_deployments(
        &format!("http://{address}/v1"),
        &[
            ("list-model", "sk-batch-one"),
            ("list-model", "sk-batch-two"),
        ],
    );
    let application = configured_route(state_for(&config));
    assert_target_pages(application, requests).await;
    upstream_tasks.abort_all();
}

fn configured_route(state: Arc<ServerState>) -> Router {
    routes::tests::router(state, Router::new(), Router::new())
}

async fn assert_target_pages(application: Router, requests: Arc<AtomicUsize>) {
    let response = application
        .clone()
        .oneshot(
            Request::get("/v1/batches")
                .header("authorization", "Bearer batch-list-test-key")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"target_model_names":"list-model,ignored-model"}"#,
                ))
                .expect("the request builds"),
        )
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let page: PageResponse = serde_json::from_slice(&body).expect("the page decodes");
    let ids: Vec<&str> = page.data.iter().map(|batch| batch.id.as_str()).collect();
    assert_eq!(ids, ["batch_xyz"]);
    assert!(page.has_more);
    let request_count = requests.load(Ordering::SeqCst);
    assert!(request_count >= 2);
    assert_missing_model_page(application, &requests, request_count).await;
}

async fn assert_missing_model_page(
    application: Router,
    requests: &AtomicUsize,
    request_count: usize,
) {
    let missing_model = application
        .oneshot(
            Request::get("/v1/batches")
                .header("authorization", "Bearer batch-list-test-key")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"target_model_names":"missing-model"}"#))
                .expect("the missing-model request builds"),
        )
        .await
        .expect("the missing-model route answers");
    let (missing_status, missing_body) = response_json(missing_model).await;
    assert_eq!(missing_status, StatusCode::OK);
    assert_eq!(
        missing_body.get("data"),
        Some(&ProjectedJson::List(Vec::new()))
    );
    assert_eq!(requests.load(Ordering::SeqCst), request_count);
}

#[test]
fn batch_list_query_projection_reads_model_and_pagination() {
    let query = super::request::query_params(Some(
        "model=list-model&provider=azure&after=batch_1&limit=7",
    ))
    .expect("the query decodes");
    assert_eq!(
        query,
        BatchListQuery {
            model: Some(String::from("list-model")),
            target_model_names: None,
            provider: Some(String::from("azure")),
            custom_llm_provider: None,
            after: Some(String::from("batch_1")),
            limit: Some(7),
        }
    );
}

#[test]
fn batch_list_header_projection_reads_model_header() {
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-model", HeaderValue::from_static("header-model"));
    assert_eq!(
        super::request::header_text(&headers, "x-litellm-model"),
        Some(String::from("header-model"))
    );
}

#[tokio::test]
async fn batch_list_body_projection_reads_model() {
    let configuration = load_batch_config("general_settings:\n  master_key: batch-list-test-key\n");
    let server = state_for(&configuration);
    let state = super::BatchListRouteState::new(&server);
    let body = super::request::request_body(
        &state,
        Request::post("/v1/batches")
            .body(Body::from(r#"{"model":"body-model"}"#))
            .expect("the request builds"),
    )
    .await
    .expect("the body decodes");
    assert_eq!(
        body.get("model"),
        Some(&ProjectedJson::Text(String::from("body-model")))
    );
}

#[rstest]
#[case::bare("/batches")]
#[case::v1("/v1/batches")]
#[case::provider("/openai/v1/batches")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    let response = configured_application()
        .oneshot(authenticated_request(path))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    assert!(
        str::from_utf8(&body)
            .expect("the body is UTF-8")
            .contains("No LLM router")
    );
    let envelope = str::from_utf8(&body).expect("the error body is UTF-8");
    assert!(envelope.contains("\"param\":null"));
    assert!(envelope.contains("\"code\":\"500\""));
}

#[rstest]
#[case::bare("/batches")]
#[case::v1("/v1/batches")]
#[case::provider("/openai/v1/batches")]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let response = configured_application()
        .oneshot(
            Request::get(path)
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let error = str::from_utf8(&body).expect("the body is UTF-8");
    assert!(error.contains("\"type\":\"auth_error\""));
    assert!(error.contains("\"code\":\"401\""));
    assert!(error.contains("\"param\":\"None\""));
}

#[tokio::test]
async fn auth_invalid() {
    let request = Request::get("/v1/batches")
        .header("authorization", "Bearer not-the-master")
        .body(Body::empty())
        .expect("the request builds");
    let response = configured_application()
        .oneshot(request)
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 4096).await.expect("bounded");
    let error = str::from_utf8(&body).expect("the error body is UTF-8");
    assert!(error.contains("\"type\":\"no_db_connection\",\"param\":null,\"code\":\"400\""));
}

#[tokio::test]
async fn batch_list_error_envelopes_keep_status_and_nullable_fields() {
    assert_route_and_provider_setup_errors().await;
    assert_input_errors().await;
    assert_provider_status_error().await;
}

async fn assert_route_and_provider_setup_errors() {
    assert_error_envelope(
        super::response::no_router_failure(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_server_error",
        None,
        "500",
    )
    .await;
    let unsupported = super::transport::ProviderError::Unsupported {
        provider: String::from("azure"),
    };
    assert_error_envelope(
        super::transport::failure_response(&unsupported),
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        None,
        "400",
    )
    .await;
    assert_error_envelope(
        super::response::model_failure("missing-model"),
        StatusCode::BAD_REQUEST,
        "internal_server_error",
        None,
        "400",
    )
    .await;
    assert_error_envelope(
        super::response::limit_failure(&BatchListLimitError::BelowMinimum { limit: -1 }),
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("limit"),
        "400",
    )
    .await;
}

async fn assert_input_errors() {
    let error = BatchListRouteError::FieldType {
        field: "model",
        expected: "a string",
    };
    let (validation_status, validation_body) =
        response_json(super::response::typed_input_failure(&error)).await;
    assert_eq!(validation_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_detail_parameter(&validation_body), Some("model"));
    assert_error_envelope(
        super::response::body_failure(&RequestBodyError::InvalidJson),
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        Some("request_body"),
        "400",
    )
    .await;
}

async fn assert_provider_status_error() {
    let provider_error = super::transport::ProviderError::OpenAi(BatchesError::Sdk {
        source: SdkError::Status {
            status: 401,
            error_type: Some(String::from("auth_error")),
            param: Some(String::from("api_key")),
            code: Some(String::from("invalid_api_key")),
            message: String::from("provider rejected the key"),
        },
    });
    assert_error_envelope(
        super::transport::failure_response(&provider_error),
        StatusCode::UNAUTHORIZED,
        "internal_server_error",
        None,
        "401",
    )
    .await;
}

async fn assert_error_envelope(
    response: Response,
    status: StatusCode,
    error_type: &str,
    param: Option<&str>,
    code: &str,
) {
    let (actual_status, body) = response_json(response).await;
    assert_eq!(actual_status, status);
    let expected = [
        ProjectedJson::Text(error_type.to_owned()),
        param.map_or(ProjectedJson::Null, |value| {
            ProjectedJson::Text(value.to_owned())
        }),
        ProjectedJson::Text(code.to_owned()),
    ];
    assert_eq!(
        ["type", "param", "code"].map(|field| body_field(&body, "error", field)),
        [Some(&expected[0]), Some(&expected[1]), Some(&expected[2])]
    );
}

#[tokio::test]
async fn batch_list_model_grant_denial_is_forbidden() {
    let principal = serde_json::from_str::<Principal>(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .expect("the principal decodes");
    let caller = AuthContext { principal };
    let rule = Arc::new(forbidden_model_rule());
    let config = configured_deployments(
        "http://127.0.0.1:1/v1",
        &[
            ("allowed-model", "sk-batch-list"),
            ("forbidden-model", "sk-batch-list-forbidden"),
        ],
    );
    let server = state_for(&config);
    Box::pin(assert_route_denies_target(&server, caller.principal, rule)).await;
}

fn forbidden_model_rule() -> super::ModelPatternRule {
    super::ModelPatternRule {
        object: ModelAccessObject::Key,
        grant: ModelGrantPattern {
            models: vec![String::from("allowed-model")],
            team_model_aliases: BTreeMap::new(),
            key_model_aliases: BTreeMap::new(),
            team_id: None,
        },
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
    }
}

async fn assert_route_denies_target(
    server: &Arc<ServerState>,
    principal: Principal,
    rule: Arc<super::ModelPatternRule>,
) {
    let route_state = super::BatchListRouteState::new(server);
    let target_input = BatchListRouteInput {
        data: JsonObject::new(),
        query: BatchListQuery {
            model: None,
            target_model_names: Some(String::from("forbidden-model")),
            provider: None,
            custom_llm_provider: None,
            after: None,
            limit: None,
        },
        headers: BatchListHeaders::default(),
        provider: None,
    };
    let target_response = super::dispatch::list_model_or_target(
        &route_state,
        super::dispatch::ModelListRequest {
            input: &target_input,
            model: "forbidden-model",
            principal: Some(&principal),
            rule,
            max_recurse_depth: 100,
            kind: super::dispatch::ModelListKind::Target,
        },
    )
    .await;
    assert_eq!(target_response.status(), StatusCode::FORBIDDEN);
}

fn body_field<'object>(
    body: &'object JsonObject,
    parent: &str,
    field: &str,
) -> Option<&'object ProjectedJson> {
    let ProjectedJson::Object(parent_object) = body.get(parent)? else {
        return None;
    };
    parent_object.get(field)
}

fn body_detail_parameter(body: &JsonObject) -> Option<&str> {
    let ProjectedJson::List(details) = body.get("detail")? else {
        return None;
    };
    let ProjectedJson::Object(issue) = details.first()? else {
        return None;
    };
    let ProjectedJson::List(location) = issue.get("loc")? else {
        return None;
    };
    let ProjectedJson::Text(parameter) = location.get(1)? else {
        return None;
    };
    Some(parameter)
}

async fn response_json(response: Response) -> (StatusCode, JsonObject) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let body = serde_json::from_slice(&bytes).expect("the response JSON decodes");
    (status, body)
}
