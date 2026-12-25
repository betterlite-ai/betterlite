use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Mul as _;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::guardrail_usage_rollups::{GuardrailAction, guardrail_status_to_action};
use betterlite_server_management::key_patch_fields::metadata::isoformat_timestamp;
use chrono::NaiveDateTime;
use serde::Deserialize;

use super::models::UsageLogEntry;
use super::projections::rounded;

pub(super) struct IndexRow {
    pub(super) request_id: String,
    pub(super) guardrail_id: String,
}

pub(super) struct Spend {
    pub(super) start: NaiveDateTime,
    pub(super) model: String,
    pub(super) metadata: Option<String>,
    pub(super) messages: Option<JsonData>,
    pub(super) request: Option<JsonData>,
    pub(super) response: Option<JsonData>,
}

#[derive(Deserialize)]
struct Metadata {
    guardrail_information: Option<Vec<Run>>,
}

#[derive(Deserialize)]
struct Run {
    guardrail_id: Option<String>,
    guardrail_name: Option<String>,
    guardrail_status: Option<String>,
    duration: Option<f64>,
    confidence_score: Option<f64>,
    risk_score: Option<f64>,
    guardrail_response: Option<JsonData>,
}

impl Run {
    fn action(&self) -> (u8, &'static str) {
        match guardrail_status_to_action(self.guardrail_status.as_deref()) {
            GuardrailAction::NotRun => (0, "not_run"),
            GuardrailAction::Passed => (1, "passed"),
            GuardrailAction::Flagged => (2, "flagged"),
            GuardrailAction::Blocked => (3, "blocked"),
        }
    }

    fn reason(&self) -> Option<String> {
        let response = self.guardrail_response.as_ref()?;
        match response {
            JsonData::String(_) | JsonData::Object(_) => {
                Some(text(response).chars().take(500).collect())
            }
            JsonData::Null | JsonData::Array(_) | JsonData::Bool(_) | JsonData::Number(_) => None,
        }
    }
}

fn selected(metadata: &str, id: &str) -> Option<Run> {
    let runs = serde_json::from_str::<Metadata>(metadata)
        .ok()?
        .guardrail_information?;
    runs.into_iter()
        .filter(|run| {
            run.guardrail_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .or(run.guardrail_name.as_deref())
                == Some(id)
        })
        .min_by_key(|run| Reverse(run.action().0))
}

pub(super) fn project(
    index: &[IndexRow],
    rows: &BTreeMap<String, Spend>,
    action_filter: Option<&str>,
) -> Vec<UsageLogEntry> {
    let mut entries = Vec::new();
    for row in index {
        let Some(spend) = rows.get(&row.request_id) else {
            continue;
        };
        let run = spend
            .metadata
            .as_deref()
            .and_then(|meta| selected(meta, &row.guardrail_id));
        let best = run.as_ref();
        let action = best.map_or("passed", |entry| entry.action().1);
        if action_filter.is_some_and(|filter| filter != action) {
            continue;
        }
        let score = best.and_then(|entry| entry.confidence_score.or(entry.risk_score));
        let duration = best.and_then(|entry| entry.duration);
        let time = Timestamp::Aware(spend.start.and_utc().fixed_offset());
        entries.push(UsageLogEntry {
            id: row.request_id.clone(),
            timestamp: isoformat_timestamp(&time),
            action,
            score: score.map(|value| rounded(value, 2)),
            latency_ms: duration.map(|value| value.mul(1000.0_f64).round_ties_even()),
            model: spend.model.clone(),
            input_snippet: input(spend),
            output_snippet: spend.response.as_ref().and_then(snippet),
            reason: best.and_then(Run::reason),
        });
    }
    entries
}

fn text(value: &JsonData) -> String {
    if let JsonData::String(string) = value {
        return string.clone();
    }
    serde_json::to_string(value).unwrap_or_default()
}

pub(super) fn snippet(value: &JsonData) -> Option<String> {
    let rendered = match value {
        JsonData::Null => return None,
        JsonData::Array(items) => items
            .iter()
            .map(|item| {
                if let JsonData::Object(fields) = item
                    && let Some(content) = fields.get("content")
                {
                    return text(content);
                }
                text(item)
            })
            .collect::<Vec<_>>()
            .join(" "),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_) => {
            text(value)
        }
    };
    if rendered == "{}" {
        return None;
    }
    if let Some((end, _)) = rendered.char_indices().nth(200) {
        let mut shortened = rendered;
        shortened.truncate(end);
        shortened.push_str("...");
        return Some(shortened);
    }
    Some(rendered)
}

pub(super) fn input(spend: &Spend) -> Option<String> {
    if let Some(value) = spend.messages.as_ref().and_then(snippet) {
        return Some(value);
    }
    let raw = spend.request.as_ref()?;
    let parsed;
    let request = if let JsonData::String(value) = raw {
        parsed = serde_json::from_str(value).ok();
        parsed.as_ref().unwrap_or(raw)
    } else {
        raw
    };
    if let JsonData::Object(fields) = request {
        let mut messages = fields.get("messages");
        if matches!(messages, None | Some(JsonData::Null))
            && let Some(JsonData::Object(body)) = fields.get("body")
        {
            messages = body.get("messages");
        }
        if let Some(value) = messages.and_then(snippet) {
            return Some(value);
        }
    }
    snippet(request)
}
