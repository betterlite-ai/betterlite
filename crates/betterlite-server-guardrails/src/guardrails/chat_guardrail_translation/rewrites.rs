use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_message_scope::Object;

use self::apply_output_texts::apply_output_texts;
use self::apply_output_tool_calls::apply_output_tool_calls;
use self::principal::user_key_dict;
use self::process_output::{
    extract_response, output_inputs, prepare_output_request_data, response_has_text,
};
use self::response::ChatResponse;
use self::structured::tool_call_objects;

pub mod apply_input_texts;
pub mod apply_input_tool_calls;
pub mod apply_output_texts;
pub mod apply_output_tool_calls;
pub mod ended_stream_gather;
pub mod error;
pub mod principal;
pub mod process_input;
pub mod process_output;
pub mod rebuild_ended_stream;
pub mod response;
pub mod string_choice_contents;
pub mod structured;
pub mod tool_call_fragments;
pub mod tool_call_shapes;
pub mod write_text_rewrites;
pub mod write_tool_rewrites;

mod tests;

pub async fn process_output_response<G>(
    response: &mut ChatResponse,
    guardrail: &G,
    principal: &Principal,
) -> Result<(), GuardrailFailure>
where
    G: GuardrailContract,
{
    process_output_with_request(
        response,
        guardrail,
        None,
        Some(&user_key_dict(principal)),
        None,
    )
    .await
}

// LiteLLM's OpenAI Chat Completions process_output_response on the caller's request data when there is one.
pub async fn process_output_with_request<G>(
    response: &mut ChatResponse,
    guardrail: &G,
    logging_obj: Option<&mut GuardrailLogTarget>,
    user_api_key_dict: Option<&BTreeMap<String, GuardrailValue>>,
    request_data: Option<&mut Object>,
) -> Result<(), GuardrailFailure>
where
    G: GuardrailContract,
{
    if !response_has_text(response) {
        tracing::warn!("OpenAI Chat Completions: No text content in response, skipping guardrail");
        return Ok(());
    }
    let extracted = extract_response(response);
    if extracted.texts.is_empty() && extracted.tool_calls.is_empty() {
        return Ok(());
    }
    let mut fresh_request_data = Object::new();
    let prepared_request_data = request_data.unwrap_or(&mut fresh_request_data);
    prepare_output_request_data(response, user_api_key_dict, prepared_request_data)?;
    let inputs = output_inputs(response, &extracted);
    let guardrailed = guardrail
        .apply_guardrail(
            inputs,
            prepared_request_data,
            GuardrailInputType::Response,
            logging_obj,
        )
        .await?;
    let guardrailed_texts = guardrailed.texts.unwrap_or_default();
    // A guardrail that changes the number of tool calls is ignored, so the originals stay.
    let tool_calls = match guardrailed.tool_calls {
        Some(returned) if returned.len() == extracted.tool_calls.len() => {
            tool_call_objects(returned)?
        }
        Some(_) | None => extracted.tool_calls.clone(),
    };
    if !guardrailed_texts.is_empty() && !extracted.texts.is_empty() {
        apply_output_texts(response, &guardrailed_texts, &extracted.text_mappings)?;
    }
    if !tool_calls.is_empty() {
        apply_output_tool_calls(response, &tool_calls, &extracted.tool_call_mappings)?;
    }
    Ok(())
}
