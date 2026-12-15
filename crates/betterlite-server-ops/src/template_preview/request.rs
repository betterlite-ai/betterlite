use betterlite_policy::template_catalog::TemplateRecord;
use betterlite_server_base::json_body::{BodyError, decode_body};
use serde::{Deserialize, de::IgnoredAny};

pub type TemplateTestRequestError = BodyError;

#[derive(Debug, Deserialize)]
pub struct TestPolicyTemplateRequest {
    pub guardrail_definitions: Vec<Definition>,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct Definition {
    #[serde(default = "default_guardrail_name")]
    pub guardrail_name: String,
    #[serde(default)]
    pub litellm_params: Params,
    // Flatten forces map input even for positional arrays that would populate all the fields.
    #[serde(flatten)]
    _ignored: IgnoredAny,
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
    _ignored: IgnoredAny,
}

pub fn decode_template_test(
    bytes: &[u8],
) -> Result<TestPolicyTemplateRequest, TemplateTestRequestError> {
    if bytes.trim_ascii_start().starts_with(b"[") {
        return Err(BodyError::value_error(
            &["body"],
            "expected an object".to_owned(),
        ));
    }
    decode_body(bytes)
}
