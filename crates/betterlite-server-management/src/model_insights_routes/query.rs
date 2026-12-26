use crate::list_api::plan::query::decode_list_query;
use crate::user_activity::query::{QueryIssue, QueryIssues};

const METRIC_MESSAGE: &str = "Input should be 'requests', 'spend' or 'tokens'";

// ModelInsightsMetric of litellm/types/model_insights.py
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Requests,
    Spend,
    Tokens,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsightsQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub metric: Metric,
}

// FastAPI validates the metric literal before the handler runs and keeps the last value of a repeated parameter; the dates stay text until _resolve_window parses them.
pub fn decode(
    raw_query: Option<&str>,
    default_metric: Metric,
) -> Result<InsightsQuery, QueryIssues> {
    let query = decode_list_query(raw_query.unwrap_or_default().as_bytes());
    let metric = match query.last_value.get("metric").map(String::as_str) {
        None => default_metric,
        Some("requests") => Metric::Requests,
        Some("spend") => Metric::Spend,
        Some("tokens") => Metric::Tokens,
        Some(_) => {
            return Err(QueryIssues(vec![QueryIssue {
                kind: "literal_error",
                loc: ["query", "metric"],
                msg: METRIC_MESSAGE.to_owned(),
            }]));
        }
    };
    Ok(InsightsQuery {
        start_date: query.last_value.get("start_date").cloned(),
        end_date: query.last_value.get("end_date").cloned(),
        metric,
    })
}
