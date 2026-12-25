use std::collections::BTreeSet;
use std::str::FromStr as _;

use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal::serde::arbitrary_precision;
use serde::Deserialize;

use super::{TABLE, TASKS_PATH, WINDOW, WINDOW_SQL, compared, seeded_peers};
use crate::model_insights_http::peers::{InsightsPeers, MASTER_KEY};

#[derive(Debug, Deserialize)]
struct TaskInsights {
    tasks: Vec<TaskShare>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct TaskShare {
    task_type: String,
    label: String,
    category: String,
    #[serde(deserialize_with = "arbitrary_precision::deserialize")]
    value: Decimal,
    #[serde(deserialize_with = "arbitrary_precision::deserialize")]
    share: Decimal,
    leader: String,
    provider: String,
}

// the pinned model_insights_tasks.json labels; any other task type is LiteLLM's uncategorized entry
fn catalog(task_type: &str) -> (&'static str, &'static str) {
    match task_type {
        "classification" => ("Classification", "General"),
        "code_generation" => ("Code Generation", "Code"),
        _ => ("Uncategorized", "General"),
    }
}

fn fixture_leaders(peers: &InsightsPeers, rank: &str) -> Vec<[String; 3]> {
    let sql = format!(
        "SELECT DISTINCT ON (task_type) task_type, model_group, custom_llm_provider FROM {TABLE} WHERE {WINDOW_SQL} GROUP BY task_type, model_group, model, custom_llm_provider ORDER BY task_type, sum({rank}) DESC"
    );
    peers.rows(&sql).unwrap()
}

// value, share and leader come from the fixture rows, never from the gateway's own reads
fn fixture_shares(peers: &InsightsPeers, rank: &str) -> Vec<TaskShare> {
    let sql = format!(
        "SELECT task_type, sum({rank})::numeric::text FROM {TABLE} WHERE {WINDOW_SQL} GROUP BY task_type ORDER BY sum({rank}) DESC"
    );
    let totals: Vec<[String; 2]> = peers.rows(&sql).unwrap();
    let values: Vec<Decimal> = totals
        .iter()
        .map(|[_task, value]| Decimal::from_str(value).unwrap())
        .collect();
    let grand: Decimal = values.iter().sum();
    let leaders = fixture_leaders(peers, rank);
    let mut shares = Vec::new();
    for ([task_type, _text], value) in totals.into_iter().zip(values) {
        let [_task, leader, provider] = leaders
            .iter()
            .find(|row| row.first() == Some(&task_type))
            .unwrap()
            .clone();
        let (label, category) = catalog(&task_type);
        let fraction = value.checked_div(grand).unwrap();
        shares.push(TaskShare {
            task_type,
            label: label.to_owned(),
            category: category.to_owned(),
            value,
            share: fraction.checked_mul(Decimal::ONE_HUNDRED).unwrap(),
            leader,
            provider,
        });
    }
    shares
}

#[rstest]
#[case::requests("requests", "request_count")]
#[case::spend("spend", "spend")]
#[case::tokens("tokens", "prompt_tokens + completion_tokens")]
fn task_shares_http(#[case] metric: &str, #[case] rank: &str) {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let path = format!("{TASKS_PATH}?{WINDOW}&metric={metric}");
    let exchange = compared(&peers, &path, MASTER_KEY, &format!("task-shares-{metric}"));
    let omitted = compared(
        &peers,
        &format!("{TASKS_PATH}?{WINDOW}"),
        MASTER_KEY,
        &format!("task-shares-default-{metric}"),
    );
    let expected = fixture_shares(&peers, rank);
    peers.close().unwrap();
    assert_eq!(exchange.litellm.status, 200);
    // the task route defaults to spend, where /model-insights defaults to tokens
    assert_eq!(
        omitted.litellm.body == exchange.litellm.body,
        metric == "spend"
    );
    assert_eq!(
        omitted.betterlite.body == exchange.betterlite.body,
        metric == "spend"
    );
    let insights: TaskInsights = serde_json::from_value(exchange.litellm.body).unwrap();
    let identities: BTreeSet<&str> = insights
        .tasks
        .iter()
        .map(|task| task.task_type.as_str())
        .collect();
    let seeded = BTreeSet::from(["classification", "code_generation", "custom-work"]);
    assert_eq!(identities, seeded);
    assert_eq!(insights.tasks, expected);
}

#[test]
fn zero_total_http() {
    let Some(peers) = seeded_peers() else {
        return;
    };
    let path = format!("{TASKS_PATH}?start_date=2025-06-01&end_date=2025-06-01");
    let exchange = compared(&peers, &path, MASTER_KEY, "zero-total");
    peers.close().unwrap();
    assert_eq!(exchange.litellm.status, 200);
    let insights: TaskInsights = serde_json::from_value(exchange.litellm.body).unwrap();
    let only = TaskShare {
        task_type: "summarization".to_owned(),
        label: "Summarization".to_owned(),
        category: "General".to_owned(),
        value: Decimal::ZERO,
        share: Decimal::ZERO,
        leader: "gpt-4.1-nano".to_owned(),
        provider: "openai".to_owned(),
    };
    assert_eq!(insights.tasks, vec![only]);
}
