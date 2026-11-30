use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_core::api::responses_parameters::prompt_merge::{
    ClientMessage, ReturnedMessage, merge_prompt_management_input,
};
use betterlite_models::controls::json_value::JsonValue as ControlsValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;

use super::convert::{controls_of, wire};
use super::{INPUT, MESSAGES, MODEL, PROMPT_KEYS};
use crate::guardrails::callback_caps::errors::ProxyHookError;

pub(super) fn apply_compiled(
    data: &mut JsonMap,
    merge: Option<(&ControlsValue, &[ClientMessage])>,
    compiled: ChatCompletionPrompt,
) -> Result<(), ProxyHookError> {
    for (name, value) in compiled.non_default_params {
        data.insert(name, wire(&value)?);
    }
    data.insert(MODEL.to_owned(), JsonValue::String(compiled.model));
    match merge {
        Some((original, client)) => set_merged_input(data, original, client, &compiled.messages)?,
        None => set_messages(data, &compiled.messages)?,
    }
    for key in PROMPT_KEYS {
        data.remove(key);
    }
    Ok(())
}

// a Responses call keeps its non-message input items around the compiled messages
fn set_merged_input(
    data: &mut JsonMap,
    original: &ControlsValue,
    client: &[ClientMessage],
    messages: &[Json],
) -> Result<(), ProxyHookError> {
    let returned = returned_messages(messages, client);
    let outcome = merge_prompt_management_input(original, &returned).map_err(merge_failure)?;
    if let Some(warning) = outcome.warning {
        tracing::warn!("{}", warning.text());
    }
    data.insert(INPUT.to_owned(), wire(&outcome.input)?);
    Ok(())
}

fn set_messages(data: &mut JsonMap, messages: &[Json]) -> Result<(), ProxyHookError> {
    let converted = messages.iter().map(wire).collect::<Result<Vec<_>, _>>()?;
    data.insert(MESSAGES.to_owned(), JsonValue::Array(converted));
    Ok(())
}

// Python matches client messages by object identity, which JSON lacks; value equality answers it here
fn returned_messages(messages: &[Json], client: &[ClientMessage]) -> Vec<ReturnedMessage> {
    let mut returned = Vec::with_capacity(messages.len());
    for message in messages {
        let converted = controls_of(message);
        let source = client.iter().position(|entry| entry.message == converted);
        returned.push(ReturnedMessage {
            source,
            message: converted,
        });
    }
    returned
}

pub(super) fn merge_failure(error: ResponsesParametersError) -> ProxyHookError {
    ProxyHookError::Http {
        status: 400,
        detail: error.to_string(),
    }
}
