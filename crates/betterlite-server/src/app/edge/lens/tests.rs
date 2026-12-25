#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::auth_identity::errors::AuthError;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_server_mcp::lens_access::state::{Clock as _, IdSource as _, ModelNames as _};
use betterlite_server_mcp::lens_billing::key_validation::KeyResolver as _;
use chrono::Utc;
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::mount;
use super::ports::{IdentityKeys, RandomIds, RouterModelNames, SystemClock};
use crate::proxy_router::handle::RouterHandle;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;

const MASTER: &str = "Bearer lens-master";
const MASTER_CONFIG: &str = "general_settings:\n  master_key: lens-master\n";
const ROUTED_CONFIG: &str = "general_settings:\n  master_key: lens-master\nmodel_list:\n  - model_name: lens-review\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n  - model_name: lens-team-row\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: oracle-key\n    model_info:\n      id: lens-team-deployment\n      team_id: team-1\n      team_public_model_name: lens-team\n";
const KNOWN_MODEL: &str =
    r#"{"name":"Nightly","model":"lens-review","context":"Watch the checkout flow"}"#;
const UNKNOWN_MODEL: &str =
    r#"{"name":"Nightly","model":"not-configured","context":"Watch the checkout flow"}"#;

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Availability {
    traces: bool,
    requests: bool,
}

fn config(text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(text)
    .unwrap()
}

async fn send(
    router: Router,
    method: Method,
    path: &str,
    body: &str,
    key: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(path);
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = router
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    (status, bytes.to_vec())
}

#[rstest]
#[case::list(Method::GET, "/lens", "")]
#[case::create(Method::POST, "/lens", "{}")]
#[case::availability(Method::GET, "/lens/activity/available", "")]
#[case::agents(Method::GET, "/lens/agents", "")]
#[case::preview(Method::POST, "/lens/preview/sample", "{}")]
#[case::register(Method::POST, "/lens/workers/register", "{}")]
#[case::billing(Method::PUT, "/lens/workers/worker-1/billing-key", "{}")]
#[case::revoke(Method::DELETE, "/lens/workers/worker-1", "")]
#[case::update(Method::PUT, "/lens/lens-1", "{}")]
#[case::read(Method::GET, "/lens/lens-1", "")]
#[case::runs(Method::GET, "/lens/lens-1/runs", "")]
#[case::run(Method::POST, "/lens/lens-1/runs", "{}")]
#[case::run_detail(Method::GET, "/lens/lens-1/runs/job-1", "")]
#[case::cancel(Method::POST, "/lens/lens-1/cancel", "")]
#[case::finding(Method::PATCH, "/lens/lens-1/findings/finding-1", "{}")]
#[case::evidence(Method::GET, "/lens/lens-1/executions/execution-1", "")]
#[tokio::test]
async fn lens_admin_paths_sit_inside_the_key_layer(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &str,
) {
    let state = state_for(&config(MASTER_CONFIG));
    let router = with_key_auth(mount(Router::new(), &state), &state);
    let without = send(Router::clone(&router), method.clone(), path, body, None).await;
    let with_master = send(router, method, path, body, Some(MASTER)).await;
    assert_eq!(without.0, StatusCode::UNAUTHORIZED);
    assert_ne!(with_master.0, StatusCode::UNAUTHORIZED);
    assert_ne!(with_master.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn lens_without_a_database_or_tracing_answers_as_litellm_does() {
    let state = state_for(&config(MASTER_CONFIG));
    let router = with_key_auth(mount(Router::new(), &state), &state);
    let listed = send(
        Router::clone(&router),
        Method::GET,
        "/lens",
        "",
        Some(MASTER),
    )
    .await;
    let agents = send(
        Router::clone(&router),
        Method::GET,
        "/lens/agents",
        "",
        Some(MASTER),
    )
    .await;
    let available = send(
        router,
        Method::GET,
        "/lens/activity/available",
        "",
        Some(MASTER),
    )
    .await;
    let flags: Availability = serde_json::from_slice(&available.1).unwrap();
    assert_eq!(listed.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!((agents.0, agents.1), (StatusCode::OK, b"[]".to_vec()));
    assert_eq!(available.0, StatusCode::OK);
    assert_eq!(
        flags,
        Availability {
            traces: false,
            requests: false
        }
    );
}

#[tokio::test]
async fn lens_create_checks_the_model_against_the_router_of_the_request() {
    let routed = config(ROUTED_CONFIG);
    let state = state_for(&routed);
    let router = with_key_auth(mount(Router::new(), &state), &state);
    let before = send(
        Router::clone(&router),
        Method::POST,
        "/lens",
        KNOWN_MODEL,
        Some(MASTER),
    )
    .await;
    let installed = state
        .shared
        .router
        .install_from_config(&routed, false, RouterConstruction::default())
        .unwrap();
    let known = send(
        Router::clone(&router),
        Method::POST,
        "/lens",
        KNOWN_MODEL,
        Some(MASTER),
    )
    .await;
    let unknown = send(router, Method::POST, "/lens", UNKNOWN_MODEL, Some(MASTER)).await;
    assert!(installed);
    assert_eq!(before.0, StatusCode::BAD_REQUEST);
    assert_eq!(known.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unknown.0, StatusCode::BAD_REQUEST);
}

#[test]
fn lens_model_names_follow_the_handle_and_the_team() {
    let handle = Arc::new(RouterHandle::new(None));
    let names = RouterModelNames {
        handle: Arc::clone(&handle),
    };
    let empty = names.get_model_names(None);
    let installed = handle
        .install_from_config(&config(ROUTED_CONFIG), false, RouterConstruction::default())
        .unwrap();
    assert!(empty.is_empty());
    assert!(installed);
    assert_eq!(names.get_model_names(None), vec!["lens-review".to_owned()]);
    assert_eq!(
        names.get_model_names(Some("team-1")),
        vec!["lens-review".to_owned(), "lens-team".to_owned()]
    );
}

#[tokio::test]
async fn lens_keys_without_a_database_answer_the_no_database_error() {
    let keys = IdentityKeys {
        server: state_for(&config(MASTER_CONFIG)),
    };
    let resolved = keys.resolve("deadbeef").await;
    assert!(matches!(resolved, Err(AuthError::NoDatabaseConnection)));
}

#[test]
fn lens_ids_draw_uuid_text_and_the_seeded_generator() {
    let ids = RandomIds {
        generator: Mutex::new(StdRng::seed_from_u64(7)),
    };
    let mut expected = StdRng::seed_from_u64(7);
    let mut first_expected = vec![0_u8; 40];
    let mut second_expected = vec![0_u8; 12];
    expected.fill_bytes(&mut first_expected);
    expected.fill_bytes(&mut second_expected);
    let id = Uuid::parse_str(&ids.new_id()).unwrap();
    assert_eq!(id.get_version_num(), 4);
    assert_eq!(ids.random_bytes(40), first_expected);
    assert_eq!(ids.random_bytes(12), second_expected);
}

#[test]
fn lens_clock_reads_the_system_time() {
    let before = Utc::now();
    let now = SystemClock.now();
    let after = Utc::now();
    assert!(before <= now);
    assert!(now <= after);
}
