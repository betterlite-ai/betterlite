use std::collections::BTreeMap;
use std::future::ready;

use betterlite_logging::prometheus_query::clock::Clock;
use betterlite_logging::prometheus_query::daily_spend::PrometheusDailySpend;
use betterlite_logging::prometheus_query::error::QueryError;
use betterlite_logging::prometheus_query::transport::{QueryRequest, Transport};
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use chrono::{DateTime, Utc};
use rstest::rstest;
use url::Url;

use super::super::prometheus::{
    DailySpendFailure, DailySpendSource as _, PrometheusDailySpendSource, daily_spend_source,
};
use super::support::{
    PROMETHEUS_DAYS, decimal, outbound_client, production_source, prometheus_server,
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
#[case::empty(BTreeMap::from([("PROMETHEUS_URL".to_owned(), String::new())]))]
fn daily_spend_source_needs_prometheus_url(#[case] environment: BTreeMap<String, String>) {
    assert!(daily_spend_source(&environment, &outbound_client()).is_none());
}

#[rstest]
#[case::every_key(None, "sum(delta(litellm_spend_metric_total[1d]))")]
#[case::one_key(
    Some("hashed-key"),
    r#"sum(delta(litellm_spend_metric_total{hashed_api_key="hashed-key"}[1d]))"#
)]
#[tokio::test]
async fn daily_spend_source_queries_the_configured_server(
    #[case] api_key: Option<&str>,
    #[case] promql: &str,
) {
    let serving = prometheus_server();
    let source = production_source(serving.address);
    let spend = source.daily_spend(api_key).await.unwrap();
    assert_eq!(spend, days());
    let sent = serving.finish().unwrap();
    let mut words = sent.line.split(' ');
    assert_eq!(words.next(), Some("GET"), "{}", sent.line);
    let target = words.next().unwrap();
    let url = Url::parse(&format!("http://prometheus{target}")).unwrap();
    assert_eq!(url.path(), "/api/v1/query_range");
    let query: Vec<String> = url
        .query_pairs()
        .filter(|(name, _value)| name == "query")
        .map(|(_name, value)| value.into_owned())
        .collect();
    assert_eq!(query, [promql]);
}
