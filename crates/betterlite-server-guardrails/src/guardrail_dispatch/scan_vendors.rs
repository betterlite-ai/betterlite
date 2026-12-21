mod agent_365;
mod alice;
mod azure;
mod jwt_signer;
mod noma_v2;
mod onyx;
mod openai_moderation;
mod ovalix;
mod rubrik;
#[cfg(test)]
mod tests;

use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::{LitellmParamsMode, ModeTarget};
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;

use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

pub(super) const PRE_CALL_ONLY: HookOverrides = HookOverrides {
    apply_guardrail: false,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

pub(super) const APPLY_AND_PRE_CALL: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

pub(super) const AZURE_TEXT_OVERRIDES: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: true,
        iterator: false,
    },
};

fn numeric_param(value: &GuardrailValue, field: &'static str) -> Result<f64, ScanVendorError> {
    let encoded = serde_json::to_value(value).ok();
    let parsed = encoded.and_then(|json| serde_json::from_value::<f64>(json).ok());
    parsed.ok_or_else(|| invalid_param(field, serde_text(value)))
}

pub(super) fn invalid_param(field: &'static str, detail: String) -> ScanVendorError {
    ScanVendorError::InvalidParam { field, detail }
}

fn serde_text(value: &GuardrailValue) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

pub(super) fn timeout_param(
    value: Option<&GuardrailValue>,
    field: &'static str,
) -> Result<Option<Duration>, ScanVendorError> {
    let seconds = match value {
        None | Some(GuardrailValue::Null) => return Ok(None),
        Some(
            GuardrailValue::Boolean(_)
            | GuardrailValue::Text(_)
            | GuardrailValue::Array(_)
            | GuardrailValue::Object(_),
        ) => {
            return Err(invalid_param(
                field,
                serde_text(value.unwrap_or(&GuardrailValue::Null)),
            ));
        }
        Some(numeric) => numeric_param(numeric, field)?,
    };
    duration_from_seconds(Some(seconds), field)
}

pub(super) fn duration_from_seconds(
    seconds: Option<f64>,
    field: &'static str,
) -> Result<Option<Duration>, ScanVendorError> {
    seconds
        .map(|value| {
            Duration::try_from_secs_f64(value)
                .map_err(|source| ScanVendorError::InvalidTimeout { field, source })
        })
        .transpose()
}

pub(super) fn extra_text(
    extra: &OpaqueParams,
    field: &'static str,
) -> Result<Option<String>, ScanVendorError> {
    match extra.0.get(field) {
        None | Some(GuardrailValue::Null) => Ok(None),
        Some(GuardrailValue::Text(text)) => Ok(Some(text.clone())),
        Some(other) => Err(invalid_param(field, serde_text(other))),
    }
}

pub(super) fn api_version_param(extra: &OpaqueParams) -> Result<Option<String>, ScanVendorError> {
    extra_text(extra, "api_version")
}

pub(super) fn extra_value(extra: &OpaqueParams, field: &'static str) -> Option<GuardrailValue> {
    match extra.0.get(field) {
        None | Some(GuardrailValue::Null) => None,
        Some(value) => Some(value.clone()),
    }
}

pub(super) fn json_failure(error: serde_json::Error) -> GuardrailFailure {
    GuardrailFailure::Other(error.to_string())
}

fn push_target(names: &mut Vec<String>, target: &ModeTarget) {
    match target {
        ModeTarget::One(name) => names.push(name.clone()),
        ModeTarget::Many(items) => names.extend(items.iter().cloned()),
    }
}

pub(super) fn mode_names(mode: &LitellmParamsMode) -> Vec<String> {
    match mode {
        LitellmParamsMode::One(name) => vec![name.clone()],
        LitellmParamsMode::Many(names) => names.clone(),
        LitellmParamsMode::Tagged(tagged) => {
            let mut names = Vec::new();
            for target in tagged.tags.values() {
                push_target(&mut names, target);
            }
            if let Some(target) = &tagged.default {
                push_target(&mut names, target);
            }
            names
        }
    }
}
