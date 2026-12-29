#![cfg(test)]

use std::ptr::addr_eq;
use std::sync::Arc;

use axum::Router;
use axum::routing::get;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::reports::FallbackReports;
use crate::background_jobs::bodies::ports::FallbackMetricPort as _;
use crate::background_jobs::ports::VantageSetup;
use crate::lifespan::ports::Env;
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, count, start_handoff};
use crate::lifespan::tests::position;

const REPORTS: &str = r#"general_settings:
  master_key: sk-test
  alerting: [slack]
litellm_settings:
  prometheus_initialize_budget_metrics: true
environment_variables:
  LITELLM_ENABLE_PTU_COST_ATTRIBUTION: "true"
"#;

#[tokio::test]
async fn handoff_jobs_register_once_with_deployment_sync_before_team_budgets() {
    let handoff = start_handoff(HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let started = handoff.started();
    let entries = handoff.entries();
    assert_eq!(count(&entries, "step BackgroundJobs"), 1);
    let registration = position(&entries, "step BackgroundJobs");
    assert!(position(&entries, "step PromptInjection") < registration);
    assert!(registration < position(&entries, "step DefaultTeamBudgets"));
    let inputs = handoff.take_job_inputs().unwrap();
    let sync = &started.model_sync;
    // Deployment completion builds this cleanup job and binds it to the same leases before registration.
    assert!(Arc::ptr_eq(&inputs.handles.cleanup, &sync.cleanup_job));
    assert!(addr_eq(
        Arc::as_ptr(&inputs.spend_lock),
        Arc::as_ptr(&sync.spend_leases.manager)
    ));
    assert!(Arc::ptr_eq(
        &inputs.gateway_requests,
        &started.gateway_requests
    ));
    assert!(Arc::ptr_eq(&inputs.router, &started.router));
    assert!((inputs.current_alerting)().is_none());
    inputs
        .gateway_requests
        .record("completion", "/v1/chat/completions", 200);
    (inputs.gateway_flush)(Arc::clone(&inputs.gateway_requests)).await;
    let session = inputs.database.store.session().await.unwrap();
    let sql = r#"SELECT successful_requests FROM "LiteLLM_DailyGatewayRequests" WHERE category = 'completion'"#;
    let row = session.query_one(sql, &[]).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    drop(session);
    drop(inputs);
    handoff.stop().await;
}

#[rstest]
#[case::array(JsonValue::Array(vec![JsonValue::String("vantage".to_owned())]), VantageSetup::Absent, false)]
#[case::string(JsonValue::String("cloudzero".to_owned()), VantageSetup::Absent, true)]
#[tokio::test]
async fn handoff_jobs_read_live_export_callbacks_and_configured_alerting(
    #[case] callbacks: JsonValue,
    #[case] vantage: VantageSetup,
    #[case] cloudzero: bool,
) {
    let handoff = start_handoff(HandoffSetup {
        config: REPORTS,
        environment: &[("APSCHEDULER_MAX_INSTANCES", "7")],
        extras: &[Extra::Database],
    })
    .await;
    let inputs = handoff.take_job_inputs().unwrap();
    assert!((inputs.current_alerting)().is_some());
    assert!(inputs.prometheus_budget.refresh.is_some());
    assert_eq!(inputs.defaults.max_instances, 7);
    let exports = &inputs.spend_exports;
    assert_eq!(exports.setup().await.vantage, VantageSetup::Absent);
    let overlay = &handoff.started().config_sync.overlay;
    let live = overlay.lock().await.live_config();
    let mut config = live.lock().await;
    config
        .litellm_settings
        .insert("callbacks", callbacks)
        .unwrap();
    drop(config);
    let setup = exports.setup().await;
    assert_eq!(setup.vantage, vantage);
    assert!(handoff.started().vantage_loggers.snapshot().is_empty());
    assert_eq!(setup.cloudzero, cloudzero);
    let mut updated = live.lock().await;
    updated
        .litellm_settings
        .insert("callbacks", JsonValue::Null)
        .unwrap();
    drop(updated);
    let cleared = exports.setup().await;
    assert_eq!(cleared.vantage, VantageSetup::Absent);
    assert!(!cleared.cloudzero);
    drop(inputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_jobs_skip_registration_without_a_database() {
    let handoff = start_handoff(PLAIN).await;
    assert!(handoff.started().stop.scheduler.is_none());
    assert_eq!(count(&handoff.entries(), "step BackgroundJobs"), 0);
    assert!(handoff.take_job_inputs().is_none());
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_jobs_recheck_ptu_in_the_shared_environment() {
    let handoff = start_handoff(HandoffSetup {
        config: REPORTS,
        extras: &[Extra::Database],
        ..PLAIN
    })
    .await;
    let inputs = handoff.take_job_inputs().unwrap();
    assert!(inputs.ptu_rollup.registration().await.is_some());
    handoff.started().environment.lock().await.insert(
        "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
        "false".to_owned(),
    );
    assert!(inputs.ptu_rollup.registration().await.is_none());
    drop(inputs);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_jobs_pin_the_first_fallback_endpoint_and_instance() {
    let environment = Arc::new(Mutex::new(Env::new()));
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &Env::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let reports = FallbackReports::new(Arc::clone(&environment), client);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/api/v1/query",
        get(|| async {
            r#"{"data":{"result":[
                {"metric":{"instance":"east","primary_model":"first"},"values":[[1724000000,"3"]]},
                {"metric":{"instance":"west","primary_model":"second"},"values":[[1724000000,"2"]]}
            ]}}"#
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, app).await.unwrap() });
    environment.lock().await.extend([
        ("PROMETHEUS_URL".to_owned(), base.clone()),
        ("PROMETHEUS_SELECTED_INSTANCE".to_owned(), "east".to_owned()),
    ]);
    let first = reports.fallback_metric().await.unwrap();
    assert!(first.contains("primary model=`first`"));
    assert!(!first.contains("primary model=`second`"));
    environment.lock().await.extend([
        ("PROMETHEUS_URL".to_owned(), format!("{base}/changed")),
        ("PROMETHEUS_SELECTED_INSTANCE".to_owned(), "west".to_owned()),
    ]);
    assert_eq!(reports.fallback_metric().await.unwrap(), first);
    server.shutdown().await;
}
