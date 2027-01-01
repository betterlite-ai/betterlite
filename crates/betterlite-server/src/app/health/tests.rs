#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_base_config::Object;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use serde::Deserialize;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{mount, mount_public, probes::mock_delay};
use crate::app::inference::evals::tests::capture;
use crate::routes::tests::{CatalogDatabase, empty_config, state_for};

#[rstest]
#[case::liveliness("/health/liveliness")]
#[case::liveness("/health/liveness")]
#[tokio::test]
async fn public_liveness_tracks_shutdown(#[case] path: &str) {
    let state = state_for(&empty_config());
    let router = mount_public(axum::Router::new(), &state);
    let live = router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    let body = to_bytes(live.into_body(), 256_usize).await.unwrap();
    assert_eq!(&*body, br#""I'm alive!""#);
    state.shared.shutdown.start_shutdown();
    let draining = router
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(draining.status(), StatusCode::SERVICE_UNAVAILABLE);
    let shutdown = to_bytes(draining.into_body(), 256_usize).await.unwrap();
    assert_eq!(&*shutdown, br#"{"status":"shutting_down"}"#);
}

#[tokio::test]
async fn mounted_history_times_out_while_the_database_query_waits_for_a_lock() {
    let database = CatalogDatabase::open(2).await;
    let lock = database.pool.session().await.unwrap();
    lock.batch_execute(r#"BEGIN; LOCK TABLE "LiteLLM_HealthCheckTable" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let state = database.state(&empty_config());
    let app = mount(axum::Router::new(), &state);
    let mut request = Request::get("/health/history").body(Body::empty()).unwrap();
    request.extensions_mut().insert(master_caller());
    let answer = timeout(Duration::from_secs(35), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
    let body = to_bytes(answer.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("request timed out")
    );
    lock.batch_execute("ROLLBACK").await.unwrap();
    drop(lock);
    drop(state);
    database.close().await;
}

const POINTFIVE_HEALTH: &str =
    "litellm_settings:\n  pointfive_params:\n    api_url: http://127.0.0.1:9\n";
const MISSING_KEY: &str = "pointfive logging requires an api key. Set POINTFIVE_API_KEY, or litellm_settings.pointfive_params.api_key in config.yaml";

#[derive(Deserialize)]
struct HealthAnswer {
    status: String,
    message: Option<String>,
}

async fn pointfive_health(app: &axum::Router) -> HealthAnswer {
    let mut request = Request::get("/health/services?service=pointfive")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(master_caller());
    let (status, body) = timeout(Duration::from_secs(30), async {
        let answer = app.clone().oneshot(request).await.unwrap();
        let answer_status = answer.status();
        let answer_body = to_bytes(answer.into_body(), 8192_usize).await.unwrap();
        (answer_status, answer_body)
    })
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}

// LiteLLM's health route builds PointFiveLogger over the same reads, so a key written after startup reaches the next check
#[tokio::test]
async fn pointfive_health_reads_the_live_secrets() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(POINTFIVE_HEALTH)
    .unwrap();
    let state = state_for(&config);
    assert!(!state.shared.environment.contains_key("POINTFIVE_API_KEY"));
    let app = mount(axum::Router::new(), &state);
    let missing = pointfive_health(&app).await;
    assert_eq!(missing.status, "unhealthy");
    assert_eq!(missing.message.as_deref(), Some(MISSING_KEY));
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("POINTFIVE_API_KEY".to_owned(), "pf-live-key".to_owned());
    let pinged = pointfive_health(&app).await;
    assert_ne!(pinged.message.as_deref(), Some(MISSING_KEY));
}

#[tokio::test]
async fn pointfive_health_checks_at_init_and_reads_again_for_one_ping() {
    let state = state_for(&empty_config());
    let app = mount(axum::Router::new(), &state);
    let reader = Arc::new(RecordingReader::default());
    let key = "POINTFIVE_API_KEY";
    let url = "POINTFIVE_API_URL";
    let installed = live_with_reader(
        Arc::clone(&reader),
        Some(vec![key.to_owned(), url.to_owned()]),
        Arc::default(),
    );
    let manager = installed.lookup.manager.read().unwrap().clone();
    *state.shared.live_secrets.lookup.manager.write().unwrap() = manager;
    let missing = pointfive_health(&app).await;
    assert_eq!(missing.message.as_deref(), Some(MISSING_KEY));
    assert_eq!(*reader.reads.lock().unwrap(), [key]);

    let api = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    reader.answers.lock().unwrap().extend([
        (key.to_owned(), "pf-health-key".to_owned()),
        (url.to_owned(), format!("http://{}", api.address)),
    ]);
    let healthy = pointfive_health(&app).await;
    assert_eq!(healthy.status, "healthy");
    assert_eq!(*reader.reads.lock().unwrap(), [key, key, url, key, url]);
    let ping = timeout(Duration::from_secs(10), capture(api))
        .await
        .expect("the PointFive ping fixture finishes")
        .unwrap();
    assert_eq!(ping.line, "POST /ping HTTP/1.1");
    assert!(
        ping.head
            .to_ascii_lowercase()
            .contains("authorization: bearer pf-health-key")
    );
}

mod background;

#[rstest]
#[case::configured("{}", Some(23.0), 23)]
#[case::fallback("{}", None, 600)]
#[case::request(r#"{"timeout":null,"request_timeout":"3"}"#, Some(23.0), 3)]
#[case::direct(r#"{"timeout":1,"request_timeout":3}"#, Some(23.0), 1)]
fn background_loop_resolves_the_completion_mock_timeout(
    #[case] options: &str,
    #[case] configured: Option<f64>,
    #[case] seconds: u64,
) {
    let params: Object = serde_json::from_str(options).unwrap();
    let delay = mock_delay(&params, configured).unwrap();
    assert_eq!(delay, Duration::from_secs(seconds));
}
