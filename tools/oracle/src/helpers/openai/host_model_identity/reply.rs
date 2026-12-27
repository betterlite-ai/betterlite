use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_logging::logging_pre_post::args::RawBody;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::{LogInput, NEW_ID, system_clock};
use betterlite_openai::host_model_identity::error::HostModelIdentityError;
use betterlite_openai::host_model_identity::{
    HostReply, HostReplyMode, ReplyDefaults, process_host_response,
};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{Value, json};

use super::invalid;

const INIT: &str = r#"{"model":"gpt-4o","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplyCall {
    host: ReplyHost,
    #[serde(default)]
    body: String,
    #[serde(default)]
    status: u16,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    model: String,
    messages: Option<Json>,
    #[serde(default)]
    request_data: BTreeMap<String, Json>,
    #[serde(default)]
    json_mode: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReplyHost {
    Clarifai,
    Compactifai,
}

struct Silent;

impl LogSink for Silent {
    fn emit(&self, _record: LogRecord) {}
}

fn with_log<T, A>(action: A) -> Result<(T, LoggingState), Box<HelperError>>
where
    A: FnOnce(&mut LoggingState, &PrePostEnv<'_>) -> T,
{
    let redactor =
        Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(|error| invalid(error.to_string()))?;
    let mut state = LoggingState::new(
        serde_json::from_str::<LoggingInit>(INIT).map_err(|error| invalid(error.to_string()))?,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("trace"),
        Duration::default,
    )
    .map_err(|error| invalid(error.to_string()))?;
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &Silent,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00")
            .map_err(|error| invalid(error.to_string()))?,
    };
    let result = action(&mut state, &env);
    Ok((result, state))
}

pub(super) fn reply(call: &ReplyCall) -> Result<Value, Box<HelperError>> {
    let mode = match call.host {
        ReplyHost::Clarifai => HostReplyMode::Clarifai {
            request_model: &call.model,
        },
        ReplyHost::Compactifai => HostReplyMode::Compactifai {
            request_model: &call.model,
            json_mode: call.json_mode,
        },
    };
    let reply = HostReply {
        mode,
        defaults: ReplyDefaults {
            identifier: NEW_ID,
            clock: system_clock,
        },
        status_code: call.status,
        headers: &call.headers,
    };
    let input = LogInput {
        messages: call
            .messages
            .clone()
            .unwrap_or_else(|| Json::List(Vec::new())),
        data: RawBody::Object(call.request_data.clone().into_iter().collect()),
    };
    let (outcome, state) =
        with_log(|state, env| process_host_response(&call.body, &reply, input, state, env))?;
    let details = &state.model_call_details;
    let complete_input_dict = serde_json::to_value(&details["additional_args"])
        .map_err(|error| invalid(error.to_string()))?
        .get("complete_input_dict")
        .cloned();
    Ok(json!({
        "events": [[details["input"], details["original_response"], complete_input_dict]],
        "outcome": outcome_value(outcome, &call.headers),
    }))
}

fn outcome_value(
    outcome: Result<ChatResponse, HostModelIdentityError>,
    supplied: &BTreeMap<String, String>,
) -> Value {
    match outcome {
        Ok(response) => json!({
            "kind": "reply",
            "object": response.object,
            "model": response.model,
            "usage": [response.usage.prompt_tokens, response.usage.completion_tokens, response.usage.total_tokens],
            "choices": response.choices.iter().map(|choice| json!([
                choice.index,
                choice.finish_reason,
                choice.message.role,
                choice.message.content,
                choice.message.tool_calls,
            ])).collect::<Vec<Value>>(),
        }),
        Err(HostModelIdentityError::ClarifaiJson {
            status_code,
            headers,
            ..
        }) => json!({
            "kind": "error",
            "status": status_code,
            "headers": supplied.keys().map(|name| (name.clone(), headers.get(name).cloned())).collect::<BTreeMap<String, Option<String>>>(),
        }),
        Err(
            HostModelIdentityError::TooLarge
            | HostModelIdentityError::Json { .. }
            | HostModelIdentityError::Malformed { .. }
            | HostModelIdentityError::Reply { .. }
            | HostModelIdentityError::Clock { .. }
            | HostModelIdentityError::ModelName { .. }
            | HostModelIdentityError::ApiBase { .. },
        ) => {
            json!({"kind": "error", "status": null, "headers": null})
        }
    }
}
