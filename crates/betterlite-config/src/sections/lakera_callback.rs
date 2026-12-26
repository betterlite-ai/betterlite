use std::collections::BTreeMap;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::sections::guardrail_identity::item::GuardrailValue;
use crate::sections::guardrail_params::decode::decode_fields;
use crate::sections::guardrail_params::error::GuardrailParamsError;
use crate::sections::guardrail_params::mode::LitellmParamsMode;
use crate::sections::guardrail_params::records::LakeraCategoryThresholds;

mod tests;

// add_function_to_prompt has one reader already, legacy_guardrails, so this section only decodes the callback's args map
crate::sections::stub_section!();

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationCheck {
    PreCall,
    #[default]
    InParallel,
}

// the keyword arguments lakeraAI_Moderation(**init_params) and CustomGuardrail read; CustomLogger swallows every other key
#[derive(Debug, Default, Deserialize)]
pub struct LakeraCallbackParams {
    #[serde(default)]
    pub moderation_check: ModerationCheck,
    #[serde(default)]
    pub category_thresholds: Option<LakeraCategoryThresholds>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub guardrail_name: Option<String>,
    #[serde(default)]
    pub event_hook: Option<LitellmParamsMode>,
    #[serde(default)]
    pub default_on: bool,
}

// callback_settings.lakera_prompt_injection or a legacy item's callback_args, None when the path has none
pub fn decode_args(
    args: Option<&BTreeMap<String, GuardrailValue>>,
) -> Result<LakeraCallbackParams, GuardrailParamsError> {
    let Some(map) = args else {
        return Ok(LakeraCallbackParams::default());
    };
    let bytes =
        serde_json::to_vec(map).map_err(|source| GuardrailParamsError::Encode { source })?;
    decode_fields(&bytes)
}
