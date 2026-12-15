use betterlite_core::passthrough_guardrail::wire::parse_request_data;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::error::ComplianceRequestError;

#[derive(Debug)]
pub struct TestPoliciesRequest {
    pub policy_names: Vec<String>,
    pub guardrail_names: Vec<String>,
    pub inputs_list: Vec<GuardrailApiInputs>,
    pub request_data: Object,
    pub input_type: GuardrailInputType,
    pub agent_id: Option<String>,
}

#[derive(Deserialize)]
struct RequestFields {
    policy_names: Option<Vec<String>>,
    guardrail_names: Option<Vec<String>>,
    inputs_list: Option<Vec<InputObject>>,
    request_data: Option<Box<RawValue>>,
    input_type: Option<GuardrailInputType>,
    agent_id: Option<String>,
}

// Flatten forces a map here, since serde also accepts positional arrays for a struct.
#[derive(Deserialize)]
struct InputObject {
    #[serde(flatten)]
    inputs: GuardrailApiInputs,
}

pub fn decode_test_request(bytes: &[u8]) -> Result<TestPoliciesRequest, ComplianceRequestError> {
    if bytes.trim_ascii_start().starts_with(b"[") {
        return Err(ComplianceRequestError::from(BodyError::value_error(
            &["body"],
            "expected an object".to_owned(),
        )));
    }
    let raw: RequestFields = decode_body(bytes)?;
    let inputs_list = raw
        .inputs_list
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.inputs)
        .collect::<Vec<_>>();
    if raw.agent_id.is_some() {
        // Guardrail messages are open records, but chat requires typed roles and content.
        for messages in inputs_list
            .iter()
            .filter_map(|input| input.structured_messages.as_ref())
        {
            let path = &["body", "inputs_list", "structured_messages"];
            serde_json::to_value(messages)
                .and_then(serde_json::from_value::<Vec<ChatMessage>>)
                .map_err(|error| BodyError::value_error(path, error.to_string()))?;
        }
    }
    let request_data = raw
        .request_data
        .map(|value| parse_request_data(value.get()))
        .transpose()
        .map_err(|error| BodyError::value_error(&["body", "request_data"], error.to_string()))?
        .unwrap_or_default();
    Ok(TestPoliciesRequest {
        policy_names: raw.policy_names.unwrap_or_default(),
        guardrail_names: raw.guardrail_names.unwrap_or_default(),
        inputs_list,
        request_data,
        input_type: raw.input_type.unwrap_or(GuardrailInputType::Request),
        agent_id: raw.agent_id,
    })
}
