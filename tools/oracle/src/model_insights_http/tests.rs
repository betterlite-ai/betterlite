#![cfg(test)]

use std::path::Path;

use serde_json::Value;

use super::peers::{Exchange, InsightsPeers, seeded};
use crate::case::Compare;
use crate::compare::compare;
use crate::http::Response;
use crate::insights_http::pair::GATEWAY_BINARY;

mod access;
mod cache_history;
mod model_insights;
mod task_insights;

const INSIGHTS_PATH: &str = "/model-insights";
const TASKS_PATH: &str = "/model-insights/tasks";
const HISTORY_PATH: &str = "/cost_optimization/prompt_caching/requests";
const WINDOW: &str = "start_date=2026-01-10&end_date=2026-01-11";
const HISTORY_WINDOW: &str = "start_date=2026-01-10T00:00:00Z&end_date=2026-01-11T00:00:00Z";
const WINDOW_SQL: &str = "\"date\" BETWEEN '2026-01-10' AND '2026-01-11'";
const TABLE: &str = "\"LiteLLM_DailyModelUsage\"";

fn seeded_peers() -> Option<InsightsPeers> {
    if !Path::new(GATEWAY_BINARY).exists() {
        return None;
    }
    let databases = seeded().unwrap();
    Some(InsightsPeers::start(databases).unwrap())
}

// SQL orders the daily rows by date alone, so only the deployments inside one date may be sorted
fn canonical(response: &Response) -> Response {
    let mut sorted = response.clone();
    if let Some(Value::Array(rows)) = sorted.body.get_mut("daily") {
        rows.sort_by_key(|row| {
            ["date", "model_group", "model", "provider"].map(|field| row[field].to_string())
        });
    }
    sorted
}

fn compared(peers: &InsightsPeers, path: &str, key: &str, evidence: &str) -> Exchange {
    let exchange = peers.get(path, key).unwrap();
    let rules = Compare {
        headers: vec!["content-type".to_owned(), "www-authenticate".to_owned()],
        headers_present: Vec::new(),
        upstream_headers: Vec::new(),
        ignore: Vec::new(),
        contracts: None,
    };
    let litellm = canonical(&exchange.litellm);
    let betterlite = canonical(&exchange.betterlite);
    if let Err(found) = compare(&litellm, &betterlite, &[], &[], &rules) {
        let folder = peers.keep_evidence(evidence).unwrap();
        panic!(
            "{path}: {} at {}, transcripts and seed SQL in {}",
            found.message,
            found.pointer,
            folder.display()
        );
    }
    exchange
}
