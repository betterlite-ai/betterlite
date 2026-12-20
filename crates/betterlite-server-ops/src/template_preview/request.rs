use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use betterlite_policy::template_catalog::TemplateRecord;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::{Deserialize, de::IgnoredAny};

pub type TemplateTestRequestError = BodyError;

#[derive(Debug, Deserialize)]
pub struct TestPolicyTemplateRequest {
    pub guardrail_definitions: Vec<Definition>,
    pub text: String,
    #[serde(flatten)]
    pub ignored: IgnoredAny,
}

#[derive(Debug, Deserialize)]
pub struct Definition {
    #[serde(default = "default_guardrail_name")]
    pub guardrail_name: String,
    #[serde(default)]
    pub litellm_params: Params,
    // Flatten forces map input even for positional arrays that would populate all the fields.
    #[serde(flatten)]
    pub ignored: IgnoredAny,
}

fn default_guardrail_name() -> String {
    "unknown".to_owned()
}

#[derive(Default, Debug, Deserialize)]
#[serde(default)]
pub struct Params {
    pub guardrail: String,
    pub patterns: Option<TemplateRecord>,
    pub blocked_words: Option<TemplateRecord>,
    pub categories: Option<TemplateRecord>,
    pub pattern_redaction_format: Option<String>,
    pub default_on: bool,
    #[serde(flatten)]
    pub ignored: IgnoredAny,
}

pub fn decode_template_test(
    bytes: &[u8],
) -> Result<TestPolicyTemplateRequest, TemplateTestRequestError> {
    let request: TestPolicyTemplateRequest = decode_body(bytes)?;
    // The text appears once in the request but may be copied into every result.
    let known_bytes = request
        .text
        .len()
        .saturating_mul(request.guardrail_definitions.len());
    check_size(known_bytes)?;
    Ok(request)
}

pub(super) fn check_size(known_bytes: usize) -> Result<(), BodyError> {
    ApiLimits::default()
        .check(ApiBoundariesInput::Json(JsonBoundary { known_bytes }))
        .map_err(|error| {
            BodyError::value_error(&["body", "guardrail_definitions"], error.to_string())
        })?;
    Ok(())
}
