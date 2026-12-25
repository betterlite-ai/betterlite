use std::collections::BTreeMap;

use betterlite_postgres_fixture::dashboard::SpendLogSeed;
use betterlite_postgres_fixture::dashboard::payload::JsonPayload;
use betterlite_postgres_fixture::dashboard_governance::model::{
    GuardrailIndexRow, GuardrailMetricRow,
};
use chrono::{Days, Utc};

// The config guardrail the monitor rows belong to: metrics and the log index name it, not its generated id.
const GUARDRAIL: &str = "blocked-words";
// governance/guardrails.spec.ts opens this request from the monitor's log list and finds its prompt in the drawer.
const REQUEST_ID: &str = "monitor-blocked";
const PROMPT: &str = "share the forbidden launch plan";

// What the guardrails monitor reads for blocked-words: the logged request, its index row and yesterday's metrics.
pub(crate) struct Monitor {
    pub(crate) log: SpendLogSeed,
    pub(crate) index: GuardrailIndexRow,
    pub(crate) metric: GuardrailMetricRow,
}

// Yesterday's 12 evaluations with 3 blocked fall in the default seven-day window, the request logged now in the log viewer's UTC window.
pub(crate) fn monitor() -> Monitor {
    let yesterday = Utc::now()
        .date_naive()
        .checked_sub_days(Days::new(1))
        .expect("yesterday is a calendar date");
    Monitor {
        log: blocked_log(),
        index: GuardrailIndexRow {
            request_id: REQUEST_ID.to_owned(),
            guardrail_id: GUARDRAIL.to_owned(),
            policy_id: None,
            start_time: "now".to_owned(),
        },
        metric: GuardrailMetricRow {
            guardrail_id: GUARDRAIL.to_owned(),
            date: yesterday.to_string(),
            requests_evaluated: 12,
            passed_count: 9,
            blocked_count: 3,
            flagged_count: 0,
            avg_score: None,
            avg_latency_ms: None,
        },
    }
}

// The care key's chat request that blocked-words stopped before the model answered.
fn blocked_log() -> SpendLogSeed {
    SpendLogSeed {
        request_id: REQUEST_ID.to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: "now".to_owned(),
        end_time: "now".to_owned(),
        key_index: 0,
        completion_start_time: None,
        request_duration_ms: None,
        model: Some("gpt-4o-mini".to_owned()),
        model_id: None,
        model_group: Some("gpt-4o-mini".to_owned()),
        custom_llm_provider: Some("openai".to_owned()),
        user: None,
        team_id: None,
        organization_id: None,
        end_user: None,
        session_id: None,
        status: Some("failure".to_owned()),
        cache_hit: None,
        litellm_call_id: None,
        spend: "0".parse().expect("a decimal spend"),
        total_tokens: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        metadata: Some(intervention()),
        request_tags: None,
        messages: Some(JsonPayload::Array(vec![JsonPayload::Object(
            BTreeMap::from([
                ("role".to_owned(), JsonPayload::Text("user".to_owned())),
                ("content".to_owned(), JsonPayload::Text(PROMPT.to_owned())),
            ]),
        )])),
        response: Some(JsonPayload::Object(BTreeMap::new())),
        proxy_server_request: None,
    }
}

// The guardrail_information entry the usage logs read the blocked action and its reason from.
fn intervention() -> JsonPayload {
    let entry = BTreeMap::from([
        (
            "guardrail_name".to_owned(),
            JsonPayload::Text(GUARDRAIL.to_owned()),
        ),
        (
            "guardrail_status".to_owned(),
            JsonPayload::Text("guardrail_intervened".to_owned()),
        ),
        (
            "guardrail_response".to_owned(),
            JsonPayload::Text("Blocked word found: forbidden".to_owned()),
        ),
    ]);
    JsonPayload::Object(BTreeMap::from([(
        "guardrail_information".to_owned(),
        JsonPayload::Array(vec![JsonPayload::Object(entry)]),
    )]))
}
