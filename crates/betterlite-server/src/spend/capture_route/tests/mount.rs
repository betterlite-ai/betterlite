use std::collections::BTreeMap;
#[cfg(debug_assertions)]
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use tower::ServiceExt as _;

#[cfg(debug_assertions)]
use crate::routes::tests::{ReplicaPair, executor_and_shared};
use crate::routes::tests::{router, state_for};
#[cfg(debug_assertions)]
use crate::state::ServerState;

const MASTER: &str = "general_settings:\n  master_key: sk-master\n";
const CAPTURE: &str = "/spend/capture_rate?start_date=2026-09-17&end_date=2026-09-18";

#[rstest]
#[case::payload("/spend/logs/ui/absent", StatusCode::OK)]
#[case::legacy("/spend/logs", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::session(
    "/spend/logs/session/ui?session_id=shared",
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::ui("/spend/logs/ui", StatusCode::UNAUTHORIZED)]
#[case::v2("/spend/logs/v2", StatusCode::UNAUTHORIZED)]
#[case::capture(CAPTURE, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn spend_reads_require_auth_even_without_a_database(
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let refused = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .oneshot(
            Request::get(path)
                .header("authorization", "Bearer sk-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    if expected == StatusCode::UNAUTHORIZED {
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("internal_error")
        );
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn mounted_capture_reads_the_live_key_and_the_recorded_bill() {
    let databases = ReplicaPair::open().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap();
    let environment =
        BTreeMap::from([("CAPTURE_BILLING_FIXTURE".to_owned(), "success".to_owned())]);
    let (executor, mut shared) =
        executor_and_shared(&config, environment, Some(databases.stores.clone()));
    // Even a broken fixture selector must never send a test request to OpenAI.
    shared.client.network_mock = true;
    let secrets = Arc::clone(&shared.live_secrets.environment);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let app = router(state, Router::new(), Router::new());
    let missing = app.clone().oneshot(capture_request()).await.unwrap();
    assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
    secrets
        .lock()
        .await
        .insert("OPENAI_ADMIN_KEY".to_owned(), "oracle-admin".to_owned());
    let report = app.oneshot(capture_request()).await.unwrap();
    assert_eq!(report.status(), StatusCode::OK);
    let body = to_bytes(report.into_body(), 4096).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains(r#""provider_spend":15"#));
    assert!(text.contains(r#""captured_spend":0"#));
    databases.close().await;
}

#[cfg(debug_assertions)]
fn capture_request() -> Request<Body> {
    Request::get(format!(
        "{CAPTURE}&project_ids=proj-alpha&project_ids=proj-beta"
    ))
    .header("authorization", "Bearer sk-master")
    .body(Body::empty())
    .unwrap()
}
