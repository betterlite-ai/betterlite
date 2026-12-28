use std::collections::BTreeSet;
use std::str::FromStr as _;

use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal::serde::arbitrary_precision;
use serde::Deserialize;

use super::{INSIGHTS_PATH, TABLE, WINDOW, WINDOW_SQL, canonical, compared, seeded_peers};
use crate::http::Response;
use crate::model_insights_http::peers::{InsightsPeers, MASTER_KEY};

const RANGE_DETAIL: &str = "Date range must be between 1 and 365 days";
const DATE_DETAIL: &str = "Dates must use YYYY-MM-DD";

#[derive(Debug, Deserialize)]
struct Insights {
    top_models: Vec<Deployment>,
    daily: Vec<DailyDeployment>,
    daily_totals: Vec<DailyTotal>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Deployment {
    model_group: String,
    model: String,
    provider: String,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
struct DailyDeployment {
    date: String,
    model_group: String,
    model: String,
    provider: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct DailyTotal {
    date: String,
    #[serde(deserialize_with = "arbitrary_precision::deserialize")]
    spend: Decimal,
    prompt_tokens: u64,
    completion_tokens: u64,
    requests: u64,
}

#[derive(Clone, Copy)]
enum Window {
    Accepted(&'static str),
    Rejected(&'static str),
}

fn fixture_top(peers: &InsightsPeers, rank: &str) -> Vec<Deployment> {
    let sql = format!(
        "SELECT model_group, model, custom_llm_provider FROM {TABLE} WHERE {WINDOW_SQL} GROUP BY model_group, model, custom_llm_provider ORDER BY sum({rank}) DESC LIMIT 10"
    );
    let rows: Vec<[String; 3]> = peers.rows(&sql).unwrap();
    rows.into_iter()
        .map(|[model_group, model, provider]| Deployment {
            model_group,
            model,
            provider,
        })
        .collect()
}

// the daily rows keep every date of a selected deployment and nothing of the others
fn fixture_daily(peers: &InsightsPeers, top: &[Deployment]) -> BTreeSet<DailyDeployment> {
    let sql = format!(
        "SELECT DISTINCT \"date\", model_group, model, custom_llm_provider FROM {TABLE} WHERE {WINDOW_SQL}"
    );
    let rows: Vec<[String; 4]> = peers.rows(&sql).unwrap();
    let mut daily = BTreeSet::new();
    for [date, model_group, model, provider] in rows {
        let selected = top.iter().any(|deployment| {
            deployment.model_group == model_group
                && deployment.model == model
                && deployment.provider == provider
        });
        if selected {
            daily.insert(DailyDeployment {
                date,
                model_group,
                model,
                provider,
            });
        }
    }
    daily
}

// each side keeps SQL's date order, even where its deployments within a date differ
fn dates_ascend(response: &Response) -> bool {
    response.body["daily"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["date"].to_string())
        .is_sorted()
}

// the totals sum every deployment of a date, the two outside the top ten included
fn fixture_totals(peers: &InsightsPeers) -> Vec<DailyTotal> {
    let sql = format!(
        "SELECT \"date\", sum(spend)::numeric::text, sum(prompt_tokens)::text, sum(completion_tokens)::text, sum(request_count)::text FROM {TABLE} WHERE {WINDOW_SQL} GROUP BY \"date\" ORDER BY \"date\""
    );
    let rows: Vec<[String; 5]> = peers.rows(&sql).unwrap();
    rows.into_iter()
        .map(|[date, spend, prompt, completion, requests]| DailyTotal {
            date,
            spend: Decimal::from_str(&spend).unwrap(),
            prompt_tokens: prompt.parse().unwrap(),
            completion_tokens: completion.parse().unwrap(),
            requests: requests.parse().unwrap(),
        })
        .collect()
}

#[rstest]
#[case::requests("requests", "request_count")]
#[case::spend("spend", "spend")]
#[case::tokens("tokens", "prompt_tokens + completion_tokens")]
fn top_models_http(#[case] metric: &str, #[case] rank: &str) {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let path = format!("{INSIGHTS_PATH}?{WINDOW}&metric={metric}");
    let exchange = compared(&peers, &path, MASTER_KEY, &format!("top-models-{metric}"));
    let top = fixture_top(&peers, rank);
    let daily = fixture_daily(&peers, &top);
    let totals = fixture_totals(&peers);
    peers.close().unwrap();
    assert_eq!(exchange.litellm.status, 200);
    assert!(dates_ascend(&exchange.litellm) && dates_ascend(&exchange.betterlite));
    let insights: Insights = serde_json::from_value(exchange.litellm.body).unwrap();
    assert_eq!(top.len(), 10);
    assert_eq!(insights.top_models, top);
    assert_eq!(insights.daily.into_iter().collect::<BTreeSet<_>>(), daily);
    assert_eq!(insights.daily_totals, totals);
}

#[test]
fn empty_window_http() {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let path = format!("{INSIGHTS_PATH}?start_date=2026-02-01&end_date=2026-02-28");
    let exchange = compared(&peers, &path, MASTER_KEY, "empty-window");
    peers.close().unwrap();
    assert_eq!(exchange.litellm.status, 200);
    assert_eq!(exchange.litellm.body["start_date"], "2026-02-01");
    assert_eq!(exchange.litellm.body["end_date"], "2026-02-28");
    let insights: Insights = serde_json::from_value(exchange.litellm.body).unwrap();
    let lengths = (
        insights.top_models.len(),
        insights.daily.len(),
        insights.daily_totals.len(),
    );
    assert_eq!(lengths, (0, 0, 0));
}

#[test]
fn default_metric_http() {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let omitted = compared(
        &peers,
        &format!("{INSIGHTS_PATH}?{WINDOW}"),
        MASTER_KEY,
        "default-metric",
    );
    let tokens = compared(
        &peers,
        &format!("{INSIGHTS_PATH}?{WINDOW}&metric=tokens"),
        MASTER_KEY,
        "default-metric-tokens",
    );
    let requests = compared(
        &peers,
        &format!("{INSIGHTS_PATH}?{WINDOW}&metric=requests"),
        MASTER_KEY,
        "default-metric-requests",
    );
    peers.close().unwrap();
    assert_eq!(omitted.litellm.status, 200);
    let omitted_body = canonical(&omitted.litellm).body;
    assert_eq!(omitted_body, canonical(&tokens.litellm).body);
    assert_ne!(omitted_body, canonical(&requests.litellm).body);
    assert_eq!(
        canonical(&omitted.betterlite).body,
        canonical(&tokens.betterlite).body
    );
}

#[rstest]
#[case::end_date_only("end_date=2026-01-11", Window::Accepted("2025-01-12"))]
#[case::same_day(
    "start_date=2026-01-10&end_date=2026-01-10",
    Window::Accepted("2026-01-10")
)]
#[case::days_364(
    "start_date=2025-01-12&end_date=2026-01-11",
    Window::Accepted("2025-01-12")
)]
#[case::days_365(
    "start_date=2025-01-11&end_date=2026-01-11",
    Window::Rejected(RANGE_DETAIL)
)]
#[case::reversed(
    "start_date=2026-01-11&end_date=2026-01-10",
    Window::Rejected(RANGE_DETAIL)
)]
#[case::invalid_date(
    "start_date=2026-02-30&end_date=2026-03-01",
    Window::Rejected(DATE_DETAIL)
)]
#[case::both_malformed("start_date=yesterday&end_date=today", Window::Rejected(DATE_DETAIL))]
fn window_boundaries_http(#[case] query: &str, #[case] expected: Window) {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let path = format!("{INSIGHTS_PATH}?{query}");
    let exchange = compared(&peers, &path, MASTER_KEY, &format!("window {query}"));
    peers.close().unwrap();
    let body = &exchange.litellm.body;
    match expected {
        Window::Accepted(start) => {
            assert_eq!(exchange.litellm.status, 200);
            assert_eq!(body["start_date"], start);
        }
        Window::Rejected(detail) => {
            assert_eq!(exchange.litellm.status, 400);
            assert_eq!(body["detail"], detail);
        }
    }
}
