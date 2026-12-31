use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Deserialize;

use super::args::{AdditionalArgs, RawBody};
use super::env::{LogLevel, PrePostEnv};
use super::error::PrePostError;
use super::hooks::{Phase, run_input_callbacks};
use super::masking::{mask_logged_extra_fields, masked_extra_field};
use crate::logging_state::LoggingState;
use crate::python_json;

#[derive(Deserialize)]
pub struct PostCall {
    pub original_response: Json,
    #[serde(default = "default_input")]
    pub input: Json,
    #[serde(default)]
    pub additional_args: AdditionalArgs,
}

const fn default_input() -> Json {
    Json::Null
}

// A dict response is stored as its JSON text, the way LiteLLM's json.dumps does it
fn response_text(response: &Json) -> String {
    match response {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            python_json::dumps(response)
        }
    }
}

fn recorded_args(
    args: &AdditionalArgs,
    previous: Option<&Json>,
    optional_params: &IndexMap<String, Json>,
) -> Result<Json, serde_json::Error> {
    let mut masked = args.with_masked_body()?;
    let Some(RawBody::Object(body)) = &mut masked.complete_input_dict else {
        return Ok(masked.recorded());
    };
    mask_logged_extra_fields(body, optional_params)?;
    // Buffered compatible chat logs no optional_params, so its merged fields keep only verified pre-call masks
    if let Some(Json::Object(prior)) = previous
        && let Some(Json::Object(recorded)) = prior.get("complete_input_dict")
    {
        for (name, value) in body {
            if let Some(shown) = recorded.get(name)
                && *shown != *value
                && *shown == masked_extra_field(name, value)?
            {
                value.clone_from(shown);
            }
        }
    }
    Ok(masked.recorded())
}

pub fn post_call(state: &mut LoggingState, call: &PostCall, env: &PrePostEnv<'_>) {
    let response = if let Json::Object(fields) = &call.original_response {
        Json::Text(python_json::dumps_object(fields))
    } else {
        call.original_response.clone()
    };
    let shown = response_text(&response);
    let details = &mut state.model_call_details;
    details.insert("input".to_owned(), call.input.clone());
    details.insert("original_response".to_owned(), response);
    let recorded = recorded_args(
        &call.additional_args,
        details.get("additional_args"),
        &state.optional_params,
    );
    let args = recorded.unwrap_or_else(|error| {
        env.report_failure(
            "Post-call logging failed",
            &PrePostError::BodyMasking {
                message: error.to_string(),
            },
        );
        Json::Object(IndexMap::new())
    });
    details.insert("additional_args".to_owned(), args);
    details.insert(
        "log_event_type".to_owned(),
        Json::Text("post_api_call".to_owned()),
    );
    let level = if state.litellm_request_debug {
        LogLevel::Warning
    } else {
        LogLevel::Debug
    };
    env.emit(
        level,
        &format!("RAW RESPONSE:\n{shown}\n\n"),
        IndexMap::new(),
    );
    env.run_logger_fn(&state.model_call_details);
    run_input_callbacks(state, Phase::Post, env);
}
