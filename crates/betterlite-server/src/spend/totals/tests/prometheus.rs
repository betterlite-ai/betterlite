use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::database_views::definitions::{MONTHLY_GLOBAL_SPEND_SQL, SPEND_PER_KEY_SQL};
use betterlite_logging::prometheus_query::clock::Clock;
use betterlite_logging::prometheus_query::daily_spend::PrometheusDailySpend;
use betterlite_logging::prometheus_query::error::QueryError;
use betterlite_logging::prometheus_query::transport::{QueryRequest, Transport};
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use betterlite_models::catalog::CatalogError;
use chrono::{DateTime, Utc};
use rstest::rstest;

use crate::app::spend::mount;
use crate::cost_service::CostServiceError;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};
use crate::spend::startup::tests::with_runtime;
use crate::state::ServerState;
use crate::state::cost_service::SlotError;
use betterlite_core::cost::completion::lookup::LookupError;

use super::super::prometheus::{
    DailySpendFailure, DailySpendSource as _, PrometheusDailySpendSource, daily_spend_source,
};
use super::support::{
    DailyBody, ErrorEnvelope, GLOBAL_QUERY, KeyDailyBody, PROMETHEUS_DAYS, admin, decimal, decode,
    internal, outbound_client, prometheus_server, respond,
};

const END_OF_WINDOW: i64 = 1_724_112_000;

#[derive(Debug, thiserror::Error)]
#[error("the fake Prometheus server refused the request")]
struct Refused;

struct RefusedTransport;

impl Transport for RefusedTransport {
    type Error = Refused;

    fn get(&self, _request: QueryRequest) -> impl Future<Output = Result<Vec<u8>, Refused>> + Send {
        ready(Err(Refused))
    }
}

struct FixedTransport {
    body: Vec<u8>,
}

impl Transport for FixedTransport {
    type Error = Refused;

    fn get(&self, _request: QueryRequest) -> impl Future<Output = Result<Vec<u8>, Refused>> + Send {
        ready(Ok(self.body.clone()))
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(END_OF_WINDOW, 0).unwrap()
    }
}

fn days() -> [PrometheusDailySpend; 2] {
    [
        PrometheusDailySpend {
            date: "2024-08-19T00:00:00+00:00".to_owned(),
            spend: decimal("1.5"),
        },
        PrometheusDailySpend {
            date: "2024-08-20T00:00:00+00:00".to_owned(),
            spend: decimal("2"),
        },
    ]
}

fn settings() -> PrometheusSettings {
    PrometheusSettings {
        url: Some("http://prom:9090".to_owned()),
        selected_instance: None,
    }
}

#[tokio::test]
async fn reads_the_daily_spend_from_a_prometheus_response() {
    let source = PrometheusDailySpendSource {
        query: PrometheusQuery {
            settings: settings(),
            transport: FixedTransport {
                body: PROMETHEUS_DAYS.as_bytes().to_vec(),
            },
            clock: FixedClock,
        },
    };
    let spend = source.daily_spend(None).await.unwrap();
    assert_eq!(spend, days());
}

#[tokio::test]
async fn reports_a_prometheus_failure_as_a_query_failure() {
    let prometheus = PrometheusDailySpendSource {
        query: PrometheusQuery {
            settings: settings(),
            transport: RefusedTransport,
            clock: FixedClock,
        },
    };
    let failure = prometheus.daily_spend(Some("hashed")).await.unwrap_err();
    match failure {
        DailySpendFailure::Query { source } => {
            assert!(matches!(source, QueryError::Transport(Refused)));
        }
    }
}

#[rstest]
#[case::unset(BTreeMap::new())]
#[case::instance_only(BTreeMap::from([("PROMETHEUS_SELECTED_INSTANCE".to_owned(), "one".to_owned())]))]
#[case::empty(BTreeMap::from([("PROMETHEUS_URL".to_owned(), String::new())]))]
fn daily_spend_source_needs_prometheus_url(#[case] environment: BTreeMap<String, String>) {
    assert!(daily_spend_source(&environment, &outbound_client()).is_none());
}

#[rstest]
#[case::every_key(None, GLOBAL_QUERY)]
#[case::empty_key(
    Some(""),
    r#"sum(delta(litellm_spend_metric_total{hashed_api_key=""}[1d]))"#
)]
#[case::one_key(
    Some("hashed-key"),
    r#"sum(delta(litellm_spend_metric_total{hashed_api_key="hashed-key"}[1d]))"#
)]
#[tokio::test]
async fn daily_spend_source_queries_the_configured_server(
    #[case] api_key: Option<&str>,
    #[case] promql: &str,
) {
    let serving = prometheus_server().await;
    let mut environment = serving.environment();
    environment.insert("PROMETHEUS_SELECTED_INSTANCE".to_owned(), "one".to_owned());
    let source = daily_spend_source(&environment, &outbound_client()).unwrap();
    environment.clear();
    assert_eq!(
        source.query.settings.selected_instance.as_deref(),
        Some("one")
    );
    let spend = source.daily_spend(api_key).await.unwrap();
    assert_eq!(spend, days());
    serving.assert_query(promql).await;
}

fn disable_estimates(state: &mut Arc<ServerState>) {
    let owned = Arc::get_mut(state).unwrap();
    owned.cost_service.service = Err(SlotError::Service(CostServiceError::Lookup(
        LookupError::Catalog(CatalogError::TooLarge { size: 2, limit: 1 }),
    )));
}

#[rstest]
#[case::full_reports(true, StatusCode::UNAUTHORIZED)]
#[case::without_estimates(false, StatusCode::NOT_FOUND)]
#[tokio::test]
async fn daily_spend_source_reaches_the_spend_mount(
    #[case] prices_available: bool,
    #[case] other_report: StatusCode,
) {
    let serving = prometheus_server().await;
    let mut state = with_runtime(&empty_config(), serving.environment(), true);
    if !prices_available {
        disable_estimates(&mut state);
    }
    let application = mount(Router::new(), &state);
    let sibling = respond(application.clone(), "/global/spend", None).await;
    assert_eq!(sibling.status, other_report);
    let uri = "/global/spend/logs?api_key=hashed%22key%5C";
    let reply = respond(application, uri, Some(&admin())).await;
    assert_eq!(reply.status, StatusCode::OK);
    let rows: Vec<PrometheusDailySpend> = decode(&reply);
    assert_eq!(rows, days());
    serving
        .assert_query(
            r#"sum(delta(litellm_spend_metric_total{hashed_api_key="hashed\"key\\"}[1d]))"#,
        )
        .await;
}

#[rstest]
#[case::missing_store(false, admin(), "Prisma Client is not initialized")]
#[case::internal_user(true, internal("alice"), "/global/spend/logs Error: No DB Connected")]
#[tokio::test]
async fn daily_spend_source_keeps_the_guards_without_estimates(
    #[case] connected: bool,
    #[case] caller: Principal,
    #[case] message: &str,
) {
    let serving = prometheus_server().await;
    let mut state = with_runtime(&empty_config(), serving.environment(), connected);
    disable_estimates(&mut state);
    let application = mount(Router::new(), &state);
    let uri = "/global/spend/logs";
    let denied = respond(application.clone(), uri, None).await;
    assert_eq!(denied.status, StatusCode::UNAUTHORIZED);
    let reply = respond(application, uri, Some(&caller)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let body: ErrorEnvelope = decode(&reply);
    assert!(body.error.message.starts_with(message));
    assert_eq!(body.error.kind, "internal_error");
    assert_eq!(body.error.param, "None");
    assert_eq!(body.error.code, "500");
    serving.assert_unused().await;
}

#[tokio::test]
async fn daily_spend_source_leaves_monthly_views_available_without_a_url() {
    let database = ReplicaPair::open().await;
    database.seed(MONTHLY_GLOBAL_SPEND_SQL).await;
    database.seed(SPEND_PER_KEY_SQL).await;
    database
        .seed(
            r#"INSERT INTO "LiteLLM_SpendLogs"
               (request_id, call_type, api_key, spend, "startTime", "endTime") VALUES
               ('r1', 'completion', 'one', 1.5, CURRENT_DATE, CURRENT_DATE),
               ('r2', 'completion', 'two', 2, CURRENT_DATE, CURRENT_DATE)"#,
        )
        .await;
    let mut state = state_over(&empty_config(), Some(database.stores.clone()));
    disable_estimates(&mut state);
    let application = mount(Router::new(), &state);
    let caller = admin();
    let all = respond(application.clone(), "/global/spend/logs", Some(&caller)).await;
    assert_eq!(all.status, StatusCode::OK);
    let [total]: [DailyBody; 1] = decode(&all);
    assert_eq!(total.spend, decimal("3.5"));
    let filtered = respond(application, "/global/spend/logs?api_key=one", Some(&caller)).await;
    assert_eq!(filtered.status, StatusCode::OK);
    let [one]: [KeyDailyBody; 1] = decode(&filtered);
    assert_eq!(one.date, total.date);
    assert_eq!(one.api_key, "one");
    assert_eq!(one.spend, decimal("1.5"));
    drop(state);
    database.close().await;
}
