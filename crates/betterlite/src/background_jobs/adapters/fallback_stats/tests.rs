#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::prometheus_query::clock::SystemClock;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use betterlite_models::source::CatalogStore;
use betterlite_server::proxy_logging::state::{ProxyLogging, ProxyLoggingParts};
use indexmap::IndexMap;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use super::{PrometheusFallbackMetric, ProxyAlertSender};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::{FallbackMetricPort as _, ModelAlertPort as _};

const SUCCESSFUL_SERIES: &str = r#"{"data":{"result":[{"metric":{"primary_model":"gpt-4o","fallback_model":"claude-3-5-sonnet"},"values":[[1724000000,"3.9"]]}]}}"#;
const FAILED_SERIES: &str = r#"{"data":{"result":[{"metric":{"primary_model":"gpt-4o","fallback_model":"claude-3-5-sonnet"},"values":[[1724000000,"1.2"]]}]}}"#;

#[derive(Clone)]
struct Prometheus {
    queries: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
}

async fn prometheus_query(
    State(prometheus): State<Prometheus>,
    Query(params): Query<BTreeMap<String, String>>,
) -> (StatusCode, &'static str) {
    let requested = params.get("query").cloned().unwrap_or_default();
    prometheus
        .queries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(params);
    let body = if requested.starts_with("litellm_deployment_successful_fallbacks_total") {
        SUCCESSFUL_SERIES
    } else {
        FAILED_SERIES
    };
    (StatusCode::OK, body)
}

async fn serve_prometheus(prometheus: Prometheus) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/api/v1/query", get(prometheus_query))
        .with_state(prometheus);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), tasks)
}

fn http_transport() -> HttpPrometheusTransport {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    HttpPrometheusTransport {
        client: ProxiedClient::outbound(&policy).unwrap(),
    }
}

fn metric_query(settings: PrometheusSettings) -> PrometheusFallbackMetric {
    PrometheusFallbackMetric {
        query: PrometheusQuery {
            settings,
            transport: http_transport(),
            clock: SystemClock,
        },
    }
}

#[tokio::test]
async fn fallback_metric_reads_both_series() {
    let prometheus = Prometheus {
        queries: Arc::new(Mutex::new(Vec::new())),
    };
    let (url, mut tasks) = serve_prometheus(prometheus.clone()).await;
    let metric = metric_query(PrometheusSettings {
        url: Some(url),
        selected_instance: None,
    });
    let message = metric.fallback_metric().await.unwrap();
    assert_eq!(
        message,
        "`3 successful fallback requests` with primary model=`gpt-4o` -> fallback model=`claude-3-5-sonnet`\n\
         `1 successful fallback requests` with primary model=`gpt-4o` -> fallback model=`claude-3-5-sonnet`\n"
    );
    let queries = prometheus
        .queries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].get("query").map(String::as_str),
        Some("litellm_deployment_successful_fallbacks_total[24h]")
    );
    assert_eq!(
        queries[1].get("query").map(String::as_str),
        Some("litellm_deployment_failed_fallbacks_total[24h]")
    );
    assert!(queries.iter().all(|params| params.contains_key("time")));
    tasks.shutdown().await;
}

#[tokio::test]
async fn fallback_metric_without_a_url_is_an_error() {
    let environment = BTreeMap::<String, String>::new();
    let metric = metric_query(PrometheusSettings::from_lookup(&environment));
    let error = metric.fallback_metric().await.unwrap_err();
    match error {
        JobBodyError::Message { message } => {
            assert_eq!(
                message,
                "PROMETHEUS_URL not set please set 'PROMETHEUS_URL=<>' in .env"
            );
        }
        other @ (JobBodyError::Duration(_)
        | JobBodyError::Cancelled
        | JobBodyError::SpendFlush(_)
        | JobBodyError::SpendLogs(_)) => {
            panic!("expected a message error, got {other:?}");
        }
    }
}

#[derive(Clone)]
struct Webhook {
    texts: Arc<Mutex<Vec<String>>>,
}

#[derive(Deserialize)]
struct SlackPayload {
    text: String,
}

async fn receive_alert(State(webhook): State<Webhook>, body: Bytes) -> StatusCode {
    let payload: SlackPayload = serde_json::from_slice(&body).unwrap();
    webhook
        .texts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(payload.text);
    StatusCode::OK
}

fn alert_logging(webhook_url: &str) -> Arc<ProxyLogging> {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let clock: Clock = Arc::new(|| 1_000.0_f64);
    let environment: Arc<dyn EnvironmentLookup + Send + Sync> = Arc::new(BTreeMap::from([
        ("SLACK_WEBHOOK_URL".to_owned(), webhook_url.to_owned()),
        ("DEFAULT_BATCH_SIZE".to_owned(), "1".to_owned()),
        (
            "DEFAULT_FLUSH_INTERVAL_SECONDS".to_owned(),
            "3600".to_owned(),
        ),
    ]));
    let mut parts = ProxyLoggingParts::new(
        environment,
        client,
        Arc::clone(&clock),
        TaskTracker::new(),
        Arc::new(CatalogStore::bundled()),
    );
    parts.runtime.alerting = Some(vec![AlertDestination::Slack]);
    parts.runtime.alert_types = vec![AlertType::FallbackReports];
    let ordinary = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).unwrap());
    let key_objects = Arc::new(LocalMemoryOps::new(1024_i64, clock).unwrap());
    let auth_cache = gateway_cache(
        ordinary,
        key_objects,
        None,
        DualCacheSettings {
            default_in_memory_ttl: Some(60.0_f64),
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
        45.0_f64,
    );
    Arc::new(ProxyLogging::new(Arc::new(auth_cache), false, parts).unwrap())
}

#[tokio::test]
async fn alert_sender_reaches_the_alert_runtime() {
    let webhook = Webhook {
        texts: Arc::new(Mutex::new(Vec::new())),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/alert", post(receive_alert))
        .with_state(webhook.clone());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let sender = ProxyAlertSender {
        logging: alert_logging(&format!("http://{address}/alert")),
    };
    let metadata = IndexMap::new();
    let alert = Alert {
        message: "fallback statistics",
        level: AlertLevel::Low,
        alert_type: AlertType::FallbackReports,
        alerting_metadata: &metadata,
        user_info: None,
        request_model: None,
        api_base: None,
        kwargs: &metadata,
    };
    sender.send_alert(alert).await.unwrap();
    let delivered = webhook
        .texts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].contains("fallback statistics"));
    assert!(delivered[0].contains("Alert type: `fallback_reports`"));
    tasks.shutdown().await;
}
