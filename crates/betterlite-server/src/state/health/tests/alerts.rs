#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::{RawWebhookUrl, WebhookUrl};
use betterlite_config::types::Config;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::budget_email::BudgetEmailError;
use betterlite_logging::budget_email::event::{EntityType, WebhookEvent, WebhookEventType};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::services::{config, get_health};
use crate::alerting::runtime::email::LegacyEmailPort;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingParts};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{CatalogDatabase, executor_and_shared, router, state_for};
use crate::state::ServerState;

pub(super) fn alerting_state(
    config: &Config,
    environment: BTreeMap<String, String>,
    database: Option<RoutedStores>,
) -> Arc<ServerState> {
    let (executor, mut shared) = executor_and_shared(config, environment.clone(), database);
    let mut parts = ProxyLoggingParts::new(
        Arc::new(environment),
        shared.client.clone(),
        Arc::new(|| 1.0_f64),
        shared.http.tracker.clone(),
        Arc::clone(&shared.model_cost),
    );
    let alerts = &config.sections.alert_settings;
    parts.runtime.alerting = Some(transcode(&alerts.alerting).unwrap());
    parts.runtime.alert_types.clone_from(&alerts.alert_types);
    if !alerts.alert_to_webhook_url.is_empty() {
        let webhooks = alerts.alert_to_webhook_url.iter().map(|(kind, urls)| {
            let raw = match urls {
                WebhookUrl::Single(url) => RawWebhookUrl::Single(url.expose_secret().to_owned()),
                WebhookUrl::Multiple(urls) => RawWebhookUrl::Multiple(
                    urls.iter()
                        .map(|url| url.expose_secret().to_owned())
                        .collect(),
                ),
            };
            (*kind, raw)
        });
        parts.runtime.alert_to_webhook_url = Some(webhooks.collect());
    }
    let logging = ProxyLogging::new(Arc::clone(&shared.auth_cache), false, parts).unwrap();
    shared.proxy_logging = Arc::new(logging);
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[derive(Deserialize)]
struct BudgetNotice {
    spend: Decimal,
    max_budget: Decimal,
    event: String,
    event_group: String,
}

#[tokio::test]
async fn mounted_webhook_delivers_the_budget_crossing() {
    let receiver = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let environment = BTreeMap::from([(
        String::from("WEBHOOK_URL"),
        format!("http://{}/budget-test", receiver.address),
    )]);
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  alerting: [webhook]\n  alert_types: [budget_alerts]\n")
    .unwrap();
    let state = alerting_state(&settings, environment, None);
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=webhook").await;
    assert_eq!(response.status(), StatusCode::OK);
    let request = receiver.finish().unwrap();
    assert_eq!(request.line, "POST /budget-test HTTP/1.1");
    let notice: BudgetNotice = serde_json::from_str(&request.body).unwrap();
    assert_eq!(notice.spend, Decimal::ONE);
    assert_eq!(notice.max_budget, Decimal::ZERO);
    assert_eq!(notice.event, "budget_crossed");
    assert_eq!(notice.event_group, "key");
}

#[tokio::test]
async fn mounted_slack_check_posts_to_the_active_webhook() {
    let receiver = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let yaml = format!(
        "general_settings:\n  master_key: sk-health-master\n  alerting: [slack]\n  alert_types: [budget_alerts]\n  alert_to_webhook_url:\n    budget_alerts: http://{address}/active\n    llm_exceptions: http://{address}/inactive\n",
        address = receiver.address
    );
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = alerting_state(&settings, BTreeMap::new(), None);
    let delivery = state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=slack").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 8192_usize).await.unwrap();
    let summary = std::str::from_utf8(&body).unwrap();
    assert!(summary.contains("budget_alerts"));
    assert!(!summary.contains("llm_exceptions"));
    let _flushed = delivery.async_send_batch().await;
    let request = receiver.finish().unwrap();
    assert_eq!(request.line, "POST /active HTTP/1.1");
    assert!(request.body.contains("Budget Alert test alert"));
}

struct TestMailbox(Mutex<Vec<WebhookEvent>>);

#[async_trait]
impl LegacyEmailPort for TestMailbox {
    async fn send_budget_email(
        &self,
        _event: &WebhookEvent,
        _alert_type: AlertType,
    ) -> Result<(), BudgetEmailError> {
        panic!("email test sent a budget message instead of a key invitation");
    }

    async fn send_key_invitation_email(&self, event: &WebhookEvent) -> bool {
        self.0.lock().unwrap().push(event.clone());
        true
    }
}

#[tokio::test]
async fn mounted_email_check_delivers_the_key_invitation_event() {
    let settings = config(BTreeMap::from([(
        String::from("TEST_EMAIL_ADDRESS"),
        String::from("alerts@example.test"),
    )]));
    let state = state_for(&settings);
    let mailbox = Arc::new(TestMailbox(Mutex::new(Vec::new())));
    state
        .shared
        .proxy_logging
        .slack_alerting()
        .attach_email_port(Arc::<TestMailbox>::clone(&mailbox))
        .unwrap();
    let app = router(state, Router::new(), Router::new());
    let response = get_health(app, "/health/services?service=email").await;
    assert_eq!(response.status(), StatusCode::OK);
    let delivered = mailbox.0.lock().unwrap();
    let [event] = delivered.as_slice() else {
        panic!("expected one key invitation, observed {}", delivered.len());
    };
    assert_eq!(event.event, WebhookEventType::KeyCreated);
    assert_eq!(event.event_group, EntityType::Key);
    assert_eq!(event.user_email.as_deref(), Some("alerts@example.test"));
    assert_eq!(event.event_message, "Test Email Alert");
    assert_eq!(event.spend, Decimal::ZERO);
    assert_eq!(event.max_budget, Some(Decimal::ZERO));
}

async fn report_state(database: &CatalogDatabase, webhook: String) -> Arc<ServerState> {
    database
        .execute(
            r#"INSERT INTO "LiteLLM_SpendLogs"
        (request_id, call_type, "startTime", "endTime", spend, request_tags)
        VALUES ('health-check', 'completion', now(), now(), 12.5, '["health"]')"#,
        )
        .await;
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-health-master\n  alerting: [slack]\n  alert_types: [spend_reports]\n")
    .unwrap();
    let environment = BTreeMap::from([
        ("SLACK_WEBHOOK_URL".to_owned(), webhook),
        ("DEFAULT_FLUSH_INTERVAL_SECONDS".to_owned(), "1".to_owned()),
    ]);
    let stores = RoutedStores::writer_only(Arc::new(database.pool.store()));
    alerting_state(&settings, environment, Some(stores))
}

async fn slack_receiver(tasks: &mut JoinSet<()>, posted: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/reports", listener.local_addr().unwrap());
    let sink = Router::new().route(
        "/reports",
        post(move |body: String| {
            let captured = Arc::clone(&posted);
            async move {
                captured.lock().unwrap().push(body);
                StatusCode::OK
            }
        }),
    );
    tasks.spawn(async move { axum::serve(listener, sink).await.unwrap() });
    endpoint
}

#[rstest]
#[case::same_service("/health/services?service=slack")]
#[case::alias("/health/services?service=slack_budget_alerts")]
#[tokio::test]
async fn repeated_mounted_slack_checks_bound_weekly_and_monthly_database_reports(
    #[case] retry_path: &str,
) {
    let mut tasks = JoinSet::new();
    let posted = Arc::new(Mutex::new(Vec::new()));
    let webhook = slack_receiver(&mut tasks, Arc::clone(&posted)).await;
    let database = CatalogDatabase::open(4).await;
    let state = report_state(&database, webhook).await;
    let locked = database.pool.session().await.unwrap();
    locked
        .batch_execute(r#"BEGIN; LOCK TABLE "LiteLLM_SpendLogs" IN ACCESS EXCLUSIVE MODE"#)
        .await
        .unwrap();
    let delivery = state
        .shared
        .proxy_logging
        .slack_alerting()
        .snapshot()
        .delivery;
    delivery.ensure_started(&state.shared.http.tracker);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let full = state.shared.http.tracker.len().saturating_add(2);
    let first = get_health(app.clone(), "/health/services?service=slack").await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(state.shared.http.tracker.len(), full);
    let retry = get_health(app.clone(), retry_path).await;
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(state.shared.http.tracker.len(), full);
    locked.batch_execute("ROLLBACK").await.unwrap();
    drop(locked);
    drain_tasks(&state).await;
    let _flushed = delivery.async_send_batch().await;
    assert_spend_reports(&posted.lock().unwrap());
    drop(app);
    drop(state);
    database.close().await;
}

fn assert_spend_reports(reports: &[String]) {
    assert_eq!(reports.len(), 2);
    assert_eq!(
        reports
            .iter()
            .filter(|body| body.contains("(7 days)"))
            .count(),
        1
    );
    assert_eq!(
        reports
            .iter()
            .filter(|body| body.contains("Monthly Spend Report"))
            .count(),
        1
    );
    assert!(reports.iter().all(|body| body.contains("12.5")));
}
