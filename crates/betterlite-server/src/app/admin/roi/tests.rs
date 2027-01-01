#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_router::catalog_updates::entries::ModelEntry;
use rstest::rstest;
use tower::ServiceExt as _;
use url::Url;

use super::capabilities::ServerCapabilities;
use super::gateway::{GatewayApp, GatewayTransport};
use super::mount_roi;
use crate::proxy_router::tests::router_over;
use crate::roi_github::transport::Transport as _;
use crate::roi_routes::SYNC_PATH;
use crate::roi_routes::tests::support::{Harness, admin, call, post, ready_stored, running_status};
use crate::roi_sync::capabilities::CapabilityLookup as _;
use crate::routes;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const MODELS_ANSWER: &str = r#"{"data":[{"id":"estimator"}]}"#;

const NONE_EFFORT: &str = "supports_none_reasoning_effort";

// a deployment whose model_info registers the capability under a backend key the bundled map does not hold
const ROUTED_DEPLOYMENT: &str = "
- model_name: acme
  litellm_params: {model: openai/acme-finetune}
  model_info: {supports_none_reasoning_effort: true}
";

fn models_request() -> OutboundRequest {
    OutboundRequest {
        method: Method::GET,
        url: Url::parse("http://litellm.internal/v1/models").unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::from_secs(1),
    }
}

async fn booted_status(method: &str, path: &str, body: &'static str) -> StatusCode {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: oracle-master}")
    .unwrap();
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let answer = routes::tests::router(state_for(&config), Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    answer.status()
}

#[rstest]
#[case::settings_write("PUT", "/roi-calculator/settings", "{}")]
#[case::repositories("GET", "/roi-calculator/repositories", "")]
#[case::connections_test("POST", "/roi-calculator/connections/test", "{}")]
#[case::sync_read("GET", "/roi-calculator/sync", "")]
#[case::sync_start("POST", "/roi-calculator/sync", "")]
#[case::sync_cancel("DELETE", "/roi-calculator/sync", "")]
#[case::report("GET", "/roi-calculator/report", "")]
#[case::identity_map("PUT", "/roi-calculator/identity-map", "{}")]
#[case::setup_reset("POST", "/roi-calculator/setup/reset", "")]
#[tokio::test]
async fn oneshot_every_roi_path_is_mounted(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let status = booted_status(method, path, body).await;
    assert_ne!(status, StatusCode::NOT_FOUND);
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED);
}

// the master key's admin context reaches the handler, and the handler finds no database
#[tokio::test]
async fn oneshot_settings_read_without_a_database_answers_500() {
    let status = booted_status("GET", "/roi-calculator/settings", "").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn oneshot_mount_roi_fills_the_slot_once() {
    let state = state_for(&empty_config());
    assert!(state.shared.roi.get().is_none());
    let _first_routes = mount_roi(Router::new(), &state);
    let first = Arc::clone(state.shared.roi.get().unwrap());
    let _second_routes = mount_roi(Router::new(), &state);
    let held = state.shared.roi.get().unwrap();
    assert!(Arc::ptr_eq(&first, held));
    assert!(!held.manager.current_status().running);
}

// a slot the lifespan already filled keeps its state, and the mounted sync route starts that state's manager
#[tokio::test]
async fn oneshot_mounted_sync_route_starts_the_slot_state() {
    let state = state_for(&empty_config());
    let harness = Harness::new();
    harness.seed_settings(&ready_stored());
    harness.manager.accept_start(running_status());
    let seeded = Arc::new(harness.state());
    let preset = state.shared.roi.get_or_init(|| Arc::clone(&seeded));
    assert!(Arc::ptr_eq(preset, &seeded));
    let mounted = mount_roi(Router::new(), &state);
    let held = state.shared.roi.get().unwrap();
    assert!(!held.manager.current_status().running);
    let reply = call(mounted, post(SYNC_PATH, Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    assert!(Arc::ptr_eq(held, &seeded));
    assert!(held.manager.current_status().running);
    assert_eq!(harness.manager.runs().len(), 1);
}

#[tokio::test]
async fn oneshot_gateway_answers_through_the_served_app() {
    let served = Arc::new(Router::new().route("/v1/models", get(|| async { MODELS_ANSWER })));
    let app = Arc::new(GatewayApp::default());
    app.install(&served);
    let transport = GatewayTransport { app };
    let answer = transport.send(models_request()).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, MODELS_ANSWER.as_bytes());
}

#[tokio::test]
async fn oneshot_gateway_is_closed_before_launch() {
    let transport = GatewayTransport {
        app: Arc::new(GatewayApp::default()),
    };
    let refused = transport.send(models_request()).await;
    assert!(matches!(refused, Err(TransportError::Closed)));
}

#[tokio::test]
async fn oneshot_gateway_is_closed_once_the_app_stops() {
    let app = Arc::new(GatewayApp::default());
    app.install(&Arc::new(Router::new()));
    let transport = GatewayTransport { app };
    let refused = transport.send(models_request()).await;
    assert!(matches!(refused, Err(TransportError::Closed)));
}

fn capabilities(state: &Arc<ServerState>) -> ServerCapabilities {
    ServerCapabilities {
        state: Arc::downgrade(state),
        credentials: SelfHostedCredentials::default(),
        client: state.shared.client.clone(),
    }
}

#[rstest]
#[case::declared_true("gpt-5.1", Some("openai"), true)]
#[case::declared_false("gpt-5", Some("openai"), false)]
#[case::unknown_model("no-such-model", None, false)]
#[tokio::test]
async fn oneshot_capabilities_read_the_bundled_map(
    #[case] model: &str,
    #[case] provider: Option<&str>,
    #[case] expected: bool,
) {
    let state = state_for(&empty_config());
    let supported = capabilities(&state)
        .supports(model, provider, NONE_EFFORT)
        .await;
    assert_eq!(supported, expected);
}

// litellm.model_cost holds the router's registrations, so a router installed after the SyncManager was built answers
#[tokio::test]
async fn oneshot_capabilities_read_the_installed_router_map() {
    let state = state_for(&empty_config());
    let lookup = capabilities(&state);
    let entries: Vec<ModelEntry> = serde_saphyr::from_str(ROUTED_DEPLOYMENT).unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    let supported = lookup
        .supports("openai/acme-finetune", None, NONE_EFFORT)
        .await;
    assert!(supported);
}
