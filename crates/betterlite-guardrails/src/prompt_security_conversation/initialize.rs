mod tests;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use secrecy::SecretString;

use crate::generic_guardrail_contracts::StreamingTransformMode;
use crate::third_party_init_a::decode;
use crate::third_party_init_a::error::ThirdPartyInitAError;

#[derive(Debug, Clone)]
pub struct PromptSecurityArgs {
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
    pub guardrail_name: String,
    pub event_hook: LitellmParamsMode,
    pub default_on: Option<bool>,
    pub streaming_transform_mode: Option<StreamingTransformMode>,
    pub file_sanitization_fail_open: Option<bool>,
    pub block_on_file_modify: Option<bool>,
    pub timeout: Option<f64>,
}

pub fn initialize_prompt_security(
    params: &LitellmParams,
    guardrail_name: Option<&str>,
) -> Result<PromptSecurityArgs, ThirdPartyInitAError> {
    let fields = &params.base.fields;
    let extra = &params.base.extra.0;
    Ok(PromptSecurityArgs {
        api_base: fields.api_base.clone(),
        api_key: fields.api_key.clone(),
        guardrail_name: guardrail_name.unwrap_or_default().to_owned(),
        event_hook: params.mode.clone(),
        default_on: params.raw_default_on,
        streaming_transform_mode: decode(
            "streaming_transform_mode",
            extra.get("streaming_transform_mode"),
        )?,
        file_sanitization_fail_open: decode(
            "file_sanitization_fail_open",
            extra.get("file_sanitization_fail_open"),
        )?,
        block_on_file_modify: decode("block_on_file_modify", extra.get("block_on_file_modify"))?,
        timeout: fields.timeout,
    })
}
