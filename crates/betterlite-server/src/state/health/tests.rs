#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::worker_heartbeat::{HeartbeatDatabase as _, PostgresDatabase};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::timeout;
use tower::ServiceExt as _;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use crate::app::health::start;
use crate::app::inference::router_completion::tests::install_router;
use crate::health_readiness::db_readiness::DatabaseProbe as _;
use crate::routes::guarded;
use crate::routes::tests::{
    CatalogDatabase, ServingDatabase, empty_config, executor_and_shared, router, state_for,
    state_in,
};

mod alerts;
mod connection;
mod readiness;
mod services;
mod strategy;

#[rstest]
#[case::configured(true, "Arize is healthy")]
#[case::unconfigured(false, "ARIZE_")]
#[tokio::test]
async fn arize_checks_loaded_credentials(#[case] configured: bool, #[case] expected: &str) {
    let environment = if configured {
        BTreeMap::from([
            ("ARIZE_SPACE_ID".to_owned(), "health-space".to_owned()),
            ("ARIZE_API_KEY".to_owned(), "health-key".to_owned()),
        ])
    } else {
        BTreeMap::new()
    };
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n")
    .unwrap();
    let app = router(
        state_in(&config, environment),
        axum::Router::new(),
        axum::Router::new(),
    );
    let response = app
        .oneshot(
            Request::get("/health/services?service=arize")
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    assert!(std::str::from_utf8(&body).unwrap().contains(expected));
}

#[rstest]
#[case::unconfigured(&[], true)]
#[case::google(&[("GOOGLE_CLIENT_ID", "health-client"), ("GOOGLE_CLIENT_SECRET", "health-secret")], false)]
#[tokio::test]
async fn readiness_reports_password_login_warning(
    #[case] environment: &[(&str, &str)],
    #[case] warning: bool,
) {
    let config = ConfigLoader {
        lookup: environment
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.to_owned()))
            .collect::<BTreeMap<_, _>>(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  disable_password_login_when_sso_enabled: true\n")
    .unwrap();
    let state = state_for(&config);
    let app = router(state, axum::Router::new(), axum::Router::new());
    let response = app
        .oneshot(
            Request::get("/health/readiness/details")
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let field = format!("\"show_env_credential_login_warning\":{warning}");
    assert!(std::str::from_utf8(&body).unwrap().contains(&field));
}

#[rstest]
#[case::probe_timeout(-1.0_f64, 0.1_f64, "timeout -1")]
#[case::lock_timeout(2.0_f64, -2.0_f64, "timeout -2")]
#[tokio::test]
async fn readiness_reconnect_validates_both_timeouts(
    #[case] timeout: f64,
    #[case] lock_timeout: f64,
    #[case] expected: &str,
) {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/unused"));
    let serving = ServingDatabase::configured(&config, None).unwrap();
    let (_executor, shared) = executor_and_shared(&config, BTreeMap::new(), serving);
    let database = super::readiness::database::Database::from(&shared);
    let error = database
        .attempt_reconnect("health_readiness_check", timeout, lock_timeout)
        .await
        .unwrap_err();
    assert!(error.message.contains(expected));
}

#[tokio::test]
async fn readiness_skips_reconnect_without_a_serving_client() {
    let state = state_for(&empty_config());
    let database = super::readiness::database::Database::from(state.shared.as_ref());
    assert!(
        !database
            .attempt_reconnect("health_readiness_check", 2.0_f64, 0.1_f64)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn readiness_reconnect_uses_the_serving_policy() {
    let fixture = CatalogDatabase::open(2).await;
    let state = fixture.state(&empty_config());
    let database = super::readiness::database::Database::from(state.shared.as_ref());
    let (logs, guard) = capture_logs();
    assert!(
        database
            .attempt_reconnect("readiness-test", 2.0_f64, 0.1_f64)
            .await
            .unwrap()
    );
    assert!(logs.text().contains("reason=\"readiness-test\""));
    drop(guard);
    let shared_reconnect = state.shared.db_reconnect.as_ref().unwrap();
    let mut serving = Arc::clone(shared_reconnect);
    use betterlite_db::database_faults::reconnect::DbReconnect as _;
    assert!(
        !serving
            .attempt_db_reconnect("another-caller", 2.0_f64, 0.1_f64)
            .await
            .unwrap()
    );
    drop(state);
    fixture.close().await;
}

#[tokio::test]
async fn readiness_reads_the_writer_pool() {
    let fixture = CatalogDatabase::open(2).await;
    let state = fixture.state(&empty_config());
    let database = super::readiness::database::Database::from(state.shared.as_ref());
    assert!(database.configured());
    database.health_check().await.unwrap();
    let store = state.shared.db.as_ref().unwrap();
    let writer = PostgresDatabase {
        client: store.session().await.unwrap(),
    };
    writer.upsert("health-worker", "health-host").await.unwrap();
    assert_eq!(database.live_worker_count().await, Some(1));
    drop(writer);
    drop(state);
    fixture.close().await;
}

#[tokio::test]
async fn readiness_worker_census_times_out_independently_of_the_database_ping() {
    let fixture = CatalogDatabase::open(3).await;
    let state = fixture.state(&empty_config());
    let database = super::readiness::database::Database::from(state.shared.as_ref());
    let lock = fixture.pool.session().await.unwrap();
    lock.batch_execute(
        r#"BEGIN; LOCK TABLE "LiteLLM_ProxyWorkerHeartbeat" IN ACCESS EXCLUSIVE MODE"#,
    )
    .await
    .unwrap();
    database.health_check().await.unwrap();
    let report = timeout(Duration::from_secs(12), database.live_worker_count())
        .await
        .unwrap();
    assert_eq!(report, None);
    lock.batch_execute("ROLLBACK").await.unwrap();
    drop(lock);
    drop(state);
    fixture.close().await;
}

#[tokio::test]
async fn backlog_reads_live_admission() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  max_in_flight_requests_per_worker: 1\n  max_queued_requests_per_worker: 0\n")
    .unwrap();
    let state = state_for(&config);
    let stacked = router(Arc::clone(&state), axum::Router::new(), axum::Router::new());
    let app = guarded(stacked, &config, &state.shared);
    let request = |path| {
        Request::get(path)
            .header("authorization", "Bearer sk-health-master")
            .body(Body::empty())
            .unwrap()
    };
    let admitted = app.clone().oneshot(request("/test")).await.unwrap();
    assert_eq!(admitted.status(), StatusCode::OK);
    let rejected = app.clone().oneshot(request("/test")).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
    let backlog = app.oneshot(request("/health/backlog")).await.unwrap();
    let bytes = to_bytes(backlog.into_body(), 4096_usize).await.unwrap();
    let report = std::str::from_utf8(&bytes).unwrap();
    assert!(report.contains("\"admitted_requests\":1"));
    assert!(report.contains("\"queued_requests\":0"));
    assert!(report.contains("\"rejected_requests\":1"));
    drop(admitted);
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .unwrap()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[rstest]
#[case::health(Method::GET, "/health")]
#[case::history(Method::GET, "/health/history")]
#[case::latest(Method::GET, "/health/latest")]
#[case::shared_status(Method::GET, "/health/shared-status")]
#[case::connection(Method::POST, "/health/test_connection")]
#[case::test(Method::GET, "/test")]
#[case::services(Method::GET, "/health/services")]
#[case::readiness(Method::GET, "/health/readiness")]
#[case::details(Method::GET, "/health/readiness/details")]
#[case::backlog(Method::GET, "/health/backlog")]
#[case::license(Method::GET, "/health/license")]
#[case::settings(Method::GET, "/settings")]
#[case::callbacks(Method::GET, "/active/callbacks")]
#[case::drain(Method::GET, "/health/drain")]
#[case::readiness_options(Method::OPTIONS, "/health/readiness")]
#[case::liveliness_options(Method::OPTIONS, "/health/liveliness")]
#[case::liveness_options(Method::OPTIONS, "/health/liveness")]
#[tokio::test]
async fn mounted_health_paths(#[case] method: Method, #[case] path: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  enable_drain_endpoint: true\n  master_key: sk-health-master\n")
    .unwrap();
    let application = router(state_for(&config), axum::Router::new(), axum::Router::new());
    let response = application
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
    assert_ne!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
}

#[tokio::test]
async fn readiness_observes_the_server_shutdown_state() {
    let state = state_for(&empty_config());
    let application = router(Arc::clone(&state), axum::Router::new(), axum::Router::new());
    let healthy = application
        .clone()
        .oneshot(
            Request::get("/health/readiness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(healthy.status(), StatusCode::OK);
    state.shared.shutdown.start_shutdown();
    let shutting_down = application
        .oneshot(
            Request::get("/health/readiness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(shutting_down.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn teams_without_webhook_is_rejected_by_the_mounted_service_adapter() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  alerting: [ms_teams]\n")
    .unwrap();
    let application = router(state_for(&config), axum::Router::new(), axum::Router::new());
    let response = application
        .oneshot(
            Request::get("/health/services?service=ms_teams")
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[rstest]
#[case::accepted("200 OK", StatusCode::OK)]
#[case::rejected("400 Bad Request", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn teams_posts_an_adaptive_card(#[case] status: &str, #[case] expected: StatusCode) {
    let webhook = serve(reply(status, &[], "teams reply"), Duration::ZERO).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  alerting: [ms_teams]\n")
    .unwrap();
    let environment = BTreeMap::from([(
        "MS_TEAMS_WEBHOOK_URL".to_owned(),
        format!("http://{}/teams", webhook.address),
    )]);
    let state = alerts::alerting_state(&config, environment, None);
    let app = router(state, axum::Router::new(), axum::Router::new());
    let response = app
        .oneshot(
            Request::get("/health/services?service=ms_teams")
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let posted = webhook.finish().unwrap();
    assert_eq!(response.status(), expected);
    assert_eq!(posted.line, "POST /teams HTTP/1.1");
    assert!(posted.body.contains("\"type\":\"AdaptiveCard\""));
    assert!(
        posted
            .body
            .contains("This is a test MS Teams alert message")
    );
}

#[tokio::test]
async fn start_logs_the_background_health_check_configuration() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  background_health_checks: true\n")
    .unwrap();
    let state = state_for(&config);
    let (logs, _guard) = capture_logs();
    start(&state).await.unwrap();
    assert!(
        logs.text()
            .contains("background_health_check_config enabled=true")
    );
}

#[tokio::test]
async fn live_health_probes_chat() {
    let upstream = serve(
        reply(
            "200 OK",
            &[
                ("content-type", "application/json"),
                ("x-ratelimit-remaining-requests", "17"),
            ],
            r#"{"id":"chatcmpl-health","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "general_settings:\n  master_key: sk-health-master\nmodel_list:\n  - model_name: health-model\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: health-provider-key\n",
        upstream.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    assert!(install_router(&state, false));
    let app = router(state, axum::Router::new(), axum::Router::new());
    let response = app
        .oneshot(
            Request::get("/health")
                .header("authorization", "Bearer sk-health-master")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let body = std::str::from_utf8(&bytes).unwrap();
    assert!(body.contains("\"healthy_count\":1"));
    assert!(body.contains("\"x-ratelimit-remaining-requests\":\"17\""));
}

#[rstest]
#[case::record("DEFAULT_SHARED_HEALTH_CHECK_TTL")]
#[case::lock("DEFAULT_SHARED_HEALTH_CHECK_LOCK_TTL")]
#[tokio::test]
async fn invalid_shared_ttl_stops_startup_even_without_redis(#[case] variable: &str) {
    use crate::server::shared_state::SharedStateError;
    let state = state_in(
        &empty_config(),
        BTreeMap::from([(variable.to_owned(), "bad".to_owned())]),
    );
    let error = start(&state).await.unwrap_err();
    let SharedStateError::Settings(source) = error else {
        panic!("expected an environment settings error")
    };
    assert!(source.to_string().contains(variable));
}

#[tokio::test]
async fn readiness_reports_stalls_from_the_serving_key_reader() {
    use crate::state::auth_key_lookup::Slot;
    use betterlite_auth::auth_key_lookup::error::KeyLookupError;
    use betterlite_db::database_failures::deadline::DbLookupError;

    let fixture = CatalogDatabase::open(1).await;
    let config = ConfigLoader {
        lookup: BTreeMap::from([(
            "PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(),
            "0.1".to_owned(),
        )]),
    }
    .load("")
    .unwrap();
    let state = fixture.state(&config);
    let app = super::readiness::routes(&state);
    let keys = Slot::install(&state).await.unwrap();
    let request = || {
        Request::get("/health/readiness")
            .body(Body::empty())
            .unwrap()
    };
    let connected = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(connected.status(), StatusCode::OK);
    let held = fixture.pool.session().await.unwrap();
    let result = keys.authenticate("sk-health-blocked").await;
    drop(held);
    assert!(matches!(
        result,
        Err(KeyLookupError::Lookup(DbLookupError::Deadline(_)))
    ));
    let stalled = app.oneshot(request()).await.unwrap();
    assert_eq!(stalled.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(stalled.into_body(), 8192_usize).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("\"db\":\"stalled\"")
    );
    drop(keys);
    drop(state);
    fixture.close().await;
}

#[rstest]
#[case::concrete("deployed")]
#[case::alias("nick")]
#[case::routing_group("pool")]
#[tokio::test]
async fn background_health_uses_the_slot_cache_and_the_current_catalog(#[case] name: &str) {
    use crate::health_cycle::endpoints::HealthCheckResult;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  background_health_checks: true\nmodel_list:\n  - model_name: deployed\n    litellm_params:\n      model: openai/gpt-4o-mini\n    model_info:\n      id: latest-id\nrouter_settings:\n  model_group_alias: {nick: deployed}\n  routing_groups:\n    - group_name: pool\n      models: [deployed]\n      routing_strategy: simple-shuffle\n")
    .unwrap();
    let state = state_for(&config);
    let application = router(Arc::clone(&state), axum::Router::new(), axum::Router::new());
    assert!(install_router(&state, false));
    let path = &format!("/health?model={name}");
    let empty = services::get_health(application.clone(), path).await;
    assert_eq!(empty.status(), StatusCode::SERVICE_UNAVAILABLE);
    let mut result = HealthCheckResult::default();
    result.healthy_endpoints.push(JsonObject::from([(
        "model_id".to_owned(),
        Json::Text("latest-id".to_owned()),
    )]));
    state.health.results.publish(&result);
    let found = services::get_health(application.clone(), path).await;
    assert_eq!(found.status(), StatusCode::OK);
    let live = state.shared.router.get().unwrap();
    {
        let mut catalog = live.catalog.write().unwrap();
        Arc::make_mut(&mut catalog).remove("latest-id", 0).unwrap();
    }
    let removed = services::get_health(application, path).await;
    assert_eq!(removed.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[rstest]
#[case::connected(false, false, StatusCode::OK, "connected")]
#[case::unavailable(true, false, StatusCode::SERVICE_UNAVAILABLE, "stalled")]
#[case::allowed(true, true, StatusCode::OK, "stalled")]
#[tokio::test]
async fn readiness_after_bounded_permission_lookup(
    #[case] block_permission: bool,
    #[case] allowed: bool,
    #[case] status: StatusCode,
    #[case] db: &str,
) {
    use crate::state::auth_key_lookup::Slot;
    use betterlite_db::key_user_writes::hash::hash_token;

    let fixture = CatalogDatabase::open(3).await;
    let config = ConfigLoader {
        lookup: BTreeMap::from([(
            "PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(),
            "1".to_owned(),
        )]),
    }
    .load(&format!(
        "general_settings:\n  allow_requests_on_db_unavailable: {allowed}\n"
    ))
    .unwrap();
    let state = fixture.state(&config);
    let app = super::readiness::routes(&state);
    let keys = Slot::install(&state).await.unwrap();
    let session = fixture.pool.session().await.unwrap();
    session.batch_execute(
        r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_role) VALUES ('owner', 'internal_user');
           INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id) VALUES ('permission');"#,
    ).await.unwrap();
    let token = "sk-readiness-permission";
    let hashed = hash_token(token);
    session.execute(
        r#"INSERT INTO "LiteLLM_VerificationToken" (token, user_id, blocked, models, object_permission_id)
           VALUES ($1, 'owner', false, '{}', 'permission')"#,
        &[&hashed],
    ).await.unwrap();
    if block_permission {
        session
            .batch_execute(
                r#"BEGIN; LOCK TABLE "LiteLLM_ObjectPermissionTable" IN ACCESS EXCLUSIVE MODE"#,
            )
            .await
            .unwrap();
    }
    // Authentication tolerates a timed-out permission enrichment. The key read and ping still succeed.
    let key = keys.authenticate(token).await.unwrap();
    assert_eq!(key.hashed_token, hashed);
    if block_permission {
        session.batch_execute("ROLLBACK").await.unwrap();
    }
    drop(session);
    let request = Request::get("/health/readiness")
        .body(Body::empty())
        .unwrap();
    let answer = app.oneshot(request).await.unwrap();
    assert_eq!(answer.status(), status);
    let body = to_bytes(answer.into_body(), 8192_usize).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(text.contains(&format!("\"db\":\"{db}\"")), "{text}");
    drop(keys);
    drop(state);
    fixture.close().await;
}
