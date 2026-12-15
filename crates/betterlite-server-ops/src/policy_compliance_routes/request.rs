mod messages;

use betterlite_core::passthrough_guardrail::wire::parse_request_data;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_with::{DefaultOnNull, DeserializeAs, serde_as};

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
    #[serde_as(as = "DefaultOnNull<Vec<InputObject>>")]
    pub inputs_list: Vec<GuardrailApiInputs>,
    #[serde(default, deserialize_with = "request_data")]
    pub request_data: Object,
    #[serde(default = "default_input_type", deserialize_with = "input_type")]
    pub input_type: GuardrailInputType,
    pub agent_id: Option<String>,
}

const fn default_input_type() -> GuardrailInputType {
    GuardrailInputType::Request
}

fn input_type<'de, D>(deserializer: D) -> Result<GuardrailInputType, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<GuardrailInputType>::deserialize(deserializer)
        .map(|kind| kind.unwrap_or_else(default_input_type))
}

fn request_data<'de, D>(deserializer: D) -> Result<Object, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(raw) = Option::<&RawValue>::deserialize(deserializer)? else {
        return Ok(Object::new());
    };
    parse_request_data(raw.get()).map_err(D::Error::custom)
}

// Flatten forces a map here, since serde also accepts positional arrays for a struct.
#[derive(Deserialize)]
struct InputObject {
    #[serde(flatten)]
    inputs: GuardrailApiInputs,
}

impl<'de> DeserializeAs<'de, GuardrailApiInputs> for InputObject {
    fn deserialize_as<D>(deserializer: D) -> Result<GuardrailApiInputs, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Self { inputs } = Self::deserialize(deserializer)?;
        if let Some(rows) = &inputs.structured_messages {
            messages::validate(rows).map_err(D::Error::custom)?;
        }
        Ok(inputs)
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
