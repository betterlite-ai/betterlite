#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_ops::server_registries::mcp::public_source::OverridePublicServers;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::routes::tests::{ReplicaPair, router, state_for, state_over};
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const MASTER: &str = "Bearer sk-master";
const MODEL_LIST: &str = "model_list:\n  - model_name: gpt\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\nlitellm_settings:\n  public_model_groups: [gpt]\n";
const UNPUBLISHED: &str = "model_list:\n  - model_name: gpt\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n";

// SIDE is the fixture side, so the rows match on the writer and the replica
const SEED: &str = r#"INSERT INTO "LiteLLM_ClaudeCodePluginTable" ("id", "name", "description", "enabled") VALUES ('plugin-on', 'hub-skill', 'SIDE', TRUE), ('plugin-off', 'hidden-skill', 'SIDE', FALSE);
INSERT INTO "LiteLLM_HealthCheckTable" ("health_check_id", "model_name", "status", "response_time_ms", "updated_at") VALUES ('check-1', 'gpt', 'healthy', 12.5, CURRENT_TIMESTAMP);"#;

#[derive(Default)]
struct CountingAuth(AtomicUsize);

#[async_trait]
impl CustomAuth for CountingAuth {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let fields = BTreeMap::from([(
            String::from("api_key"),
            JsonData::String(String::from("custom-key")),
        )]);
        Ok(JsonData::Object(fields))
    }
}

fn state(settings: &str) -> Arc<ServerState> {
    state_for(&loaded(settings))
}

fn loaded(settings: &str) -> Config {
    let environment = BTreeMap::from([
        (
            String::from("LITELLM_LOCAL_BLOG_POSTS"),
            String::from("true"),
        ),
        (
            String::from("LITELLM_LOCAL_AUTOROUTER_PRESETS"),
            String::from("true"),
        ),
    ]);
    ConfigLoader {
        lookup: environment,
    }
    .load(&format!(
        "general_settings:\n  master_key: sk-master\n{settings}"
    ))
    .unwrap()
}

fn application(server: &Arc<ServerState>) -> Router {
    router(Arc::clone(server), Router::new(), Router::new())
}

async fn send(app: &Router, method: Method, path: &str, key: Option<&str>) -> (StatusCode, String) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn with_custom_auth(mut server: Arc<ServerState>) -> (Arc<ServerState>, Arc<CountingAuth>) {
    let counter = Arc::new(CountingAuth::default());
    let shared_counter = Arc::clone(&counter);
    let port: Arc<dyn CustomAuth> = shared_counter;
    Arc::get_mut(&mut server)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    (server, counter)
}

#[rstest]
#[case::info("/public/model_hub/info", StatusCode::OK)]
#[case::cost_map("/public/litellm_model_cost_map", StatusCode::OK)]
#[case::blog("/public/litellm_blog_posts", StatusCode::OK)]
#[case::presets("/public/autorouter_presets", StatusCode::OK)]
#[case::scorer("/public/complexity_router/scorer_defaults", StatusCode::OK)]
#[case::fuse("/public/complexity_router/fuse_presets", StatusCode::OK)]
#[case::agents("/public/agent_hub", StatusCode::OK)]
#[case::mcp("/public/mcp_hub", StatusCode::OK)]
#[case::skills("/public/skill_hub", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::legacy("/public/model_hub", StatusCode::BAD_REQUEST)]
#[case::v1_list("/public/v1/model_hub", StatusCode::BAD_REQUEST)]
#[case::providers("/public/v1/model_hub/providers", StatusCode::BAD_REQUEST)]
#[case::modes("/public/v1/model_hub/modes", StatusCode::BAD_REQUEST)]
#[case::features("/public/v1/model_hub/features", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn every_public_hub_path_answers_without_a_key(
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let app = application(&state(""));
    let (status, body) = send(&app, Method::GET, path, None).await;
    assert_eq!(status, expected, "{body}");
}

#[tokio::test]
async fn info_answers_the_default_title_and_links() {
    let app = application(&state(""));
    let (_, body) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    let expected = format!(
        r#"{{"docs_title":"LiteLLM API","custom_docs_description":null,"litellm_version":"{}","useful_links":{{}}}}"#,
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(body, expected);
}

#[tokio::test]
async fn cost_map_is_the_finalized_store() {
    let app = application(&state(""));
    let (status, body) = send(&app, Method::GET, "/public/litellm_model_cost_map", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.starts_with('{'),
        "{}",
        body.get(..80).unwrap_or_default()
    );
    assert!(body.contains(r#""sample_spec":"#));
    assert!(!body.contains(r#""fallback_generalizations":"#));
}

#[tokio::test]
async fn cost_map_shows_router_registrations() {
    let server = state(
        "model_list:\n  - model_name: acme\n    litellm_params:\n      model: openai/acme-finetune\n      api_key: sk-test\n    model_info:\n      max_input_tokens: 4096\n",
    );
    let app = application(&server);
    let registered = r#""openai/acme-finetune":"#;
    let (_, before) = send(&app, Method::GET, "/public/litellm_model_cost_map", None).await;
    assert!(!before.contains(registered));
    server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    let (status, after) = send(&app, Method::GET, "/public/litellm_model_cost_map", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(after.contains(registered));
    assert!(after.contains(r#""sample_spec":"#));
}

#[tokio::test]
async fn custom_auth_runs_once() {
    let (server, counter) = with_custom_auth(state(""));
    let app = application(&server);
    let (status, body) = send(&app, Method::GET, "/public/v1/model_hub", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn legacy_skips_custom_auth() {
    let (server, counter) = with_custom_auth(state(""));
    let app = application(&server);
    let (status, _) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (info, _) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    assert_eq!(info, StatusCode::OK);
    assert_eq!(counter.0.load(Ordering::SeqCst), 0);
}

#[rstest]
#[case::missing(None)]
#[case::invalid(Some("Bearer sk-not-a-key"))]
#[tokio::test]
async fn v1_list_allows_a_missing_or_invalid_key(#[case] key: Option<&str>) {
    let app = application(&state(""));
    let (status, body) = send(&app, Method::GET, "/public/v1/model_hub", key).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("no-llm-router"), "{body}");
}

#[tokio::test]
async fn unknown_facet_requires_auth() {
    let app = application(&state(""));
    let (anonymous, _) = send(&app, Method::GET, "/public/v1/model_hub/unknown", None).await;
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED);
    let (keyed, body) = send(
        &app,
        Method::GET,
        "/public/v1/model_hub/unknown",
        Some(MASTER),
    )
    .await;
    assert_eq!(keyed, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains(r#""literal_error""#), "{body}");
}

#[tokio::test]
async fn late_router_installation() {
    let server = state(MODEL_LIST);
    let app = application(&server);
    let (before, _) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(before, StatusCode::BAD_REQUEST);
    let installed = server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let (after, body) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(after, StatusCode::OK, "{body}");
    assert!(body.contains(r#""model_group":"gpt""#), "{body}");
    let (listed, page) = send(&app, Method::GET, "/public/v1/model_hub", None).await;
    assert_eq!(listed, StatusCode::OK, "{page}");
}

#[tokio::test]
async fn public_groups_follow_the_override_store() {
    let server = state(MODEL_LIST);
    server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    let app = application(&server);
    server
        .shared
        .config_sync
        .runtime_overrides
        .set("public_model_groups", JsonValue::Array(Vec::new()));
    let (status, body) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "[]"));
}

#[tokio::test]
async fn shared_registry_updates() {
    let server = state("");
    let app = application(&server);
    let record = r#"{"server_id":"open","name":"Open","transport":"http"}"#;
    let open: MCPServer = serde_json::from_str(record).unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: vec![String::from("open")],
        public_hub_strict: true,
        internal_ip_ranges: None,
    };
    *server.shared.mcp_registry.servers.write().await =
        ServerRegistry::new(settings, vec![open], Vec::new());
    let (status, body) = send(&app, Method::GET, "/public/mcp_hub", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#""server_id":"open""#), "{body}");
    assert!(body.contains(r#""is_public_explicit":true"#), "{body}");
}

#[tokio::test]
async fn useful_links_after_save() {
    let server = state("litellm_settings:\n  public_model_groups_links:\n    Docs: https://docs\n");
    let app = application(&server);
    let (_, configured) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    assert!(
        configured.ends_with(r#""useful_links":{"Docs":"https://docs"}}"#),
        "{configured}"
    );
    let saved: JsonValue =
        serde_json::from_str(r#"{"Wiki":{"url":"https://wiki","index":0},"Docs":"https://new"}"#)
            .unwrap();
    // B839's update_useful_links publishes into this cell after its save
    server
        .shared
        .config_sync
        .runtime_overrides
        .set("public_model_groups_links", saved);
    let (_, body) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    assert!(body.contains(r#""Wiki":{"#), "{body}");
    assert!(body.contains(r#""Docs":"https://new""#), "{body}");
}

#[tokio::test]
async fn hubs_read_the_shared_database() {
    let pair = ReplicaPair::open().await;
    pair.seed(SEED).await;
    let server = state_over(&loaded(MODEL_LIST), Some(pair.stores.clone()));
    server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    let app = application(&server);
    let (skills, listed) = send(&app, Method::GET, "/public/skill_hub", None).await;
    assert_eq!(skills, StatusCode::OK, "{listed}");
    assert!(listed.contains(r#""name":"hub-skill""#), "{listed}");
    assert!(!listed.contains("hidden-skill"), "{listed}");
    let (hub, rows) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(hub, StatusCode::OK, "{rows}");
    assert!(rows.contains(r#""health_status":"healthy""#), "{rows}");
    pair.close().await;
}

#[tokio::test]
async fn no_duplicate_route_or_fallback() {
    let app = application(&state(""));
    let (missing, body) = send(&app, Method::GET, "/public/not_a_hub", None).await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    assert_eq!(body, r#"{"detail":"Not Found"}"#);
    let (posted, _) = send(&app, Method::POST, "/public/model_hub/info", Some(MASTER)).await;
    assert_eq!(posted, StatusCode::METHOD_NOT_ALLOWED);
}

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn db_override_hub_public_model_groups() {
    let server = state(UNPUBLISHED);
    server
        .shared
        .router
        .install_from_config(&server.config, false, RouterConstruction::default())
        .unwrap();
    let app = application(&server);
    let (_, before) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(before, "[]");
    let overrides = &server.shared.config_sync.runtime_overrides;
    overrides.set("public_model_groups", stored(r#"["gpt"]"#));
    let (status, after) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert!(after.contains(r#""model_group":"gpt""#), "{after}");
    let (_, page) = send(&app, Method::GET, "/public/v1/model_hub", None).await;
    assert!(page.contains(r#""model_group":"gpt""#), "{page}");
    overrides.set("public_model_groups", stored("[]"));
    let (_, cleared) = send(&app, Method::GET, "/public/model_hub", None).await;
    assert_eq!(cleared, "[]");
}

#[tokio::test]
async fn db_override_hub_public_model_groups_links() {
    let server = state("");
    let app = application(&server);
    let (_, before) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    assert!(before.ends_with(r#""useful_links":{}}"#), "{before}");
    let links = stored(r#"{"Docs":"https://docs","Wiki":{"url":"https://wiki"}}"#);
    let overrides = &server.shared.config_sync.runtime_overrides;
    overrides.set("public_model_groups_links", links);
    let (_, after) = send(&app, Method::GET, "/public/model_hub/info", None).await;
    assert!(after.contains(r#""Docs":"https://docs""#), "{after}");
    assert!(
        after.contains(r#""Wiki":{"url":"https://wiki"}"#),
        "{after}"
    );
}

#[tokio::test]
async fn db_override_public_mcp_servers_hub() {
    let server = state("");
    let app = application(&server);
    let mut record: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Docs","transport":"http"}"#).unwrap();
    record.fields.available_on_public_internet = false;
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: true,
        internal_ip_ranges: None,
    };
    let overrides = &server.shared.config_sync.runtime_overrides;
    let source = OverridePublicServers {
        overrides: Arc::clone(overrides),
        startup: Vec::new(),
    };
    let registry = ServerRegistry::new(settings, vec![record], Vec::new());
    *server.shared.mcp_registry.servers.write().await =
        registry.with_public_source(Arc::new(source));
    let (_, before) = send(&app, Method::GET, "/public/mcp_hub", None).await;
    assert_eq!(before, "[]");
    overrides.set("public_mcp_servers", stored(r#"["docs"]"#));
    let (_, after) = send(&app, Method::GET, "/public/mcp_hub", None).await;
    assert!(after.contains(r#""server_id":"docs""#), "{after}");
    assert!(after.contains(r#""is_public_explicit":true"#), "{after}");
}
