use betterlite_logging::logging_state::LoggingInit;
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_models::decisions::Json;
use chrono::{DateTime, Datelike as _, Duration as ChronoDuration, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;
use thiserror::Error;
use uuid::Uuid;

use super::records::{CallbackLogRecord, CallbackLogStatus};

pub const DEFAULT_CALL_TYPE: &str = "acompletion";
pub const REPLAYED_FAILURE: &str = "replayed failure";

#[derive(Debug, Clone, PartialEq)]
pub enum ReplayOutcome {
    Success { response: Json },
    Failure { error_text: String },
}

pub struct ReplayPlan {
    pub init: LoggingInit,
    pub details: IndexMap<String, Json>,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub outcome: ReplayOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReplayTimeError {
    #[error("timestamp out of range for platform time_t")]
    Timestamp,
    #[error("Invalid value NaN (not a number)")]
    NotANumber,
    #[error("year {year} is out of range")]
    Year { year: i32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReplayTime {
    Seconds(f64),
    Typed(DateTime<FixedOffset>),
    Other,
}

// CallbackLogsReplayer._build_logging_obj and replay(): the three separate conversion points read the clock again.
pub fn plan_replay(
    record: &CallbackLogRecord,
    clock: &mut dyn FnMut() -> DateTime<FixedOffset>,
) -> Result<ReplayPlan, ReplayTimeError> {
    let payload = &record.standard_logging_payload;
    let model = text_field(payload.get("model"));
    let configured_call_type = text_field(payload.get("call_type"));
    let call_type = if configured_call_type.is_empty() {
        DEFAULT_CALL_TYPE.to_owned()
    } else {
        configured_call_type
    };
    let init = replay_init(payload, &model, &call_type, clock)?;
    let start_time = resolve_time(&replay_time(payload.get("startTime")), clock)?;
    let end_time = resolve_time(&replay_time(payload.get("endTime")), clock)?;
    let details = seeded_details(payload, &model, &call_type);
    let outcome = match record.status {
        CallbackLogStatus::Success => ReplayOutcome::Success {
            response: response_object(payload),
        },
        CallbackLogStatus::Failure => ReplayOutcome::Failure {
            error_text: failure_text(record, payload),
        },
    };
    Ok(ReplayPlan {
        init,
        details,
        start_time,
        end_time,
        outcome,
    })
}

fn replay_init(
    payload: &IndexMap<String, Json>,
    model: &str,
    call_type: &str,
    clock: &mut dyn FnMut() -> DateTime<FixedOffset>,
) -> Result<LoggingInit, ReplayTimeError> {
    let litellm_call_id = call_id(payload);
    let init_start = resolve_time(&replay_time(payload.get("startTime")), clock)?;
    let messages = match payload.get("messages") {
        Some(Json::List(values)) => Messages::Values(values.clone()),
        _ => Messages::Values(Vec::new()),
    };
    Ok(LoggingInit {
        model: model.to_owned(),
        call_type: call_type.to_owned(),
        start_time: init_start,
        litellm_call_id,
        function_id: String::new(),
        messages: Some(messages),
        stream: Some(false),
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    })
}

// Python's _epoch_to_datetime: a number is a UTC epoch, a datetime is already resolved, anything else reads the clock.
#[must_use]
pub fn replay_time(value: Option<&Json>) -> ReplayTime {
    match value {
        Some(Json::Number(number)) => number
            .as_f64()
            .map_or(ReplayTime::Other, ReplayTime::Seconds),
        _ => ReplayTime::Other,
    }
}

pub fn resolve_time(
    value: &ReplayTime,
    clock: &mut dyn FnMut() -> DateTime<FixedOffset>,
) -> Result<DateTime<FixedOffset>, ReplayTimeError> {
    match value {
        ReplayTime::Seconds(seconds) => epoch_to_datetime(*seconds),
        ReplayTime::Typed(datetime) => Ok(datetime.clone()),
        ReplayTime::Other => Ok(clock()),
    }
}

// datetime.fromtimestamp(value, tz=timezone.utc), including the errors CPython raises for its edges.
pub fn epoch_to_datetime(seconds: f64) -> Result<DateTime<FixedOffset>, ReplayTimeError> {
    if seconds.is_nan() {
        return Err(ReplayTimeError::NotANumber);
    }
    let whole = seconds.trunc().to_i64().ok_or(ReplayTimeError::Timestamp)?;
    let micros = (seconds.fract() * 1_000_000.0_f64)
        .round()
        .to_i64()
        .ok_or(ReplayTimeError::Timestamp)?;
    let base = DateTime::from_timestamp(whole, 0).ok_or(ReplayTimeError::Timestamp)?;
    let instant = base
        .checked_add_signed(ChronoDuration::microseconds(micros))
        .ok_or(ReplayTimeError::Timestamp)?;
    if !(1..=9999).contains(&instant.year()) {
        return Err(ReplayTimeError::Year {
            year: instant.year(),
        });
    }
    Ok(instant.fixed_offset())
}

fn text_field(value: Option<&Json>) -> String {
    match value {
        Some(Json::Text(text)) => text.clone(),
        _ => String::new(),
    }
}

fn call_id(payload: &IndexMap<String, Json>) -> String {
    ["litellm_call_id", "id"]
        .into_iter()
        .map(|key| text_field(payload.get(key)))
        .find(|id| !id.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn seeded_details(
    payload: &IndexMap<String, Json>,
    model: &str,
    call_type: &str,
) -> IndexMap<String, Json> {
    let mut details = IndexMap::new();
    details.insert("model".to_owned(), Json::Text(model.to_owned()));
    details.insert("call_type".to_owned(), Json::Text(call_type.to_owned()));
    details.insert(
        "custom_llm_provider".to_owned(),
        payload
            .get("custom_llm_provider")
            .cloned()
            .unwrap_or(Json::Null),
    );
    details.insert("response_cost".to_owned(), response_cost(payload));
    details.insert(
        "standard_logging_object".to_owned(),
        Json::Object(payload.clone()),
    );
    let mut litellm_params = IndexMap::new();
    litellm_params.insert(
        "metadata".to_owned(),
        Json::Object(litellm_metadata(payload.get("metadata"))),
    );
    details.insert("litellm_params".to_owned(), Json::Object(litellm_params));
    details.insert(
        "cache_hit".to_owned(),
        Json::Bool(matches!(payload.get("cache_hit"), Some(Json::Bool(true)))),
    );
    details
}

fn response_cost(payload: &IndexMap<String, Json>) -> Json {
    match payload.get("response_cost") {
        Some(Json::Number(number)) if number.as_f64() != Some(0.0) => Json::Number(number.clone()),
        _ => Json::Number(Number::from_f64(0.0).map_or(Json::Null, Json::Number)),
    }
}

fn litellm_metadata(value: Option<&Json>) -> IndexMap<String, Json> {
    let empty = IndexMap::new();
    let metadata = match value {
        Some(Json::Object(fields)) => fields,
        _ => &empty,
    };
    let user_api_key_hash = metadata
        .get("user_api_key_hash")
        .cloned()
        .unwrap_or(Json::Null);
    let mut litellm_metadata = IndexMap::from([
        ("user_api_key".to_owned(), user_api_key_hash.clone()),
        ("user_api_key_hash".to_owned(), user_api_key_hash),
    ]);
    for key in [
        "user_api_key_alias",
        "user_api_key_user_id",
        "user_api_key_team_id",
        "user_api_key_org_id",
        "user_api_key_end_user_id",
        "spend_logs_metadata",
    ] {
        litellm_metadata.insert(
            key.to_owned(),
            metadata.get(key).cloned().unwrap_or(Json::Null),
        );
    }
    litellm_metadata
}

fn response_object(payload: &IndexMap<String, Json>) -> Json {
    let zero = Json::Number(Number::from(0_u8));
    let mut usage = IndexMap::new();
    for key in ["prompt_tokens", "completion_tokens", "total_tokens"] {
        usage.insert(
            key.to_owned(),
            payload.get(key).cloned().unwrap_or(zero.clone()),
        );
    }
    let mut response = IndexMap::new();
    response.insert(
        "id".to_owned(),
        payload.get("id").cloned().unwrap_or(Json::Null),
    );
    response.insert("usage".to_owned(), Json::Object(usage));
    Json::Object(response)
}

fn failure_text(record: &CallbackLogRecord, payload: &IndexMap<String, Json>) -> String {
    if let Some(error) = record.error.as_deref()
        && !error.is_empty()
    {
        return error.to_owned();
    }
    if let Some(Json::Text(error_str)) = payload.get("error_str")
        && !error_str.is_empty()
    {
        return error_str.clone();
    }
    REPLAYED_FAILURE.to_owned()
}
