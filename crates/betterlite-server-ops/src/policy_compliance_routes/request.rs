mod messages;

use betterlite_core::passthrough_guardrail::errors::PassthroughPayloadError;
use betterlite_core::passthrough_guardrail::wire::parse_request_data;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_with::{DefaultOnNull, FromInto, TryFromInto, serde_as};

use super::error::ComplianceRequestError;

#[serde_as]
#[derive(Debug, Deserialize)]
pub struct TestPoliciesRequest {
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull")]
    pub policy_names: Vec<String>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull")]
    pub guardrail_names: Vec<String>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull<Vec<TryFromInto<InputObject>>>")]
    pub inputs_list: Vec<GuardrailApiInputs>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull<TryFromInto<RequestData>>")]
    pub request_data: Object,
    #[serde(default = "default_input_type")]
    #[serde_as(as = "FromInto<InputDirection>")]
    pub input_type: GuardrailInputType,
    pub agent_id: Option<String>,
}

const fn default_input_type() -> GuardrailInputType {
    GuardrailInputType::Request
}

#[derive(Deserialize)]
#[serde(untagged)]
enum InputDirection {
    Set(GuardrailInputType),
    Null,
}

impl From<InputDirection> for GuardrailInputType {
    fn from(direction: InputDirection) -> Self {
        match direction {
            InputDirection::Set(kind) => kind,
            InputDirection::Null => default_input_type(),
        }
    }
}

// Flatten forces a map here, since serde also accepts positional arrays for a struct.
#[derive(Deserialize)]
struct InputObject {
    #[serde(flatten)]
    inputs: GuardrailApiInputs,
}

impl TryFrom<InputObject> for GuardrailApiInputs {
    type Error = serde_json::Error;

    fn try_from(item: InputObject) -> Result<Self, Self::Error> {
        // A bad message anywhere in the batch must prevent dispatch of even the first item.
        if let Some(rows) = &item.inputs.structured_messages {
            messages::validate(rows)?;
        }
        Ok(item.inputs)
    }
}

// The shared parser needs raw JSON to retain decimals under arbitrary_precision.
#[derive(Deserialize)]
#[serde(transparent)]
struct RequestData(Box<RawValue>);

impl TryFrom<RequestData> for Object {
    type Error = PassthroughPayloadError;

    fn try_from(data: RequestData) -> Result<Self, Self::Error> {
        parse_request_data(data.0.get())
    }
}

pub fn decode_test_request(bytes: &[u8]) -> Result<TestPoliciesRequest, ComplianceRequestError> {
    if bytes.trim_ascii_start().starts_with(b"[") {
        return Err(ComplianceRequestError::from(BodyError::value_error(
            &["body"],
            "expected an object".to_owned(),
        )));
    }
    Ok(decode_body(bytes)?)
}
