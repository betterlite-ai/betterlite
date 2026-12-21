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
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::apply_vendors::APPLY_ONLY;
use super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::{
    HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

pub(super) const PRE_CALL_ONLY: HookOverrides = HookOverrides {
    apply_guardrail: false,
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    ..APPLY_ONLY
};

pub(super) const APPLY_AND_PRE_CALL: HookOverrides = HookOverrides {
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    ..APPLY_ONLY
};

pub(super) const AZURE_TEXT_OVERRIDES: HookOverrides = HookOverrides {
    request: RequestHooks {
        pre_call: true,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: true,
        failure: false,
    },
    streaming: StreamingHooks {
        chunk: true,
        iterator: false,
    },
    ..APPLY_ONLY
};

pub(super) trait ApplyVendor: Send + Sync + 'static {
    const CLASS: &'static str;
    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs>;
}
pub(super) struct VendorApply<G>(pub(super) G);

impl<G: ApplyVendor> VendorHook for VendorApply<G> {
    fn class_name(&self) -> &'static str {
        G::CLASS
    }

    fn overrides(&self) -> HookOverrides {
        APPLY_ONLY
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        self.0.apply(inputs, data, input_type)
    }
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
    let Some(raw) = value else {
        return Ok(None);
    };
    let parsed = serde_json::to_value(raw)
        .ok()
        .and_then(|encoded| serde_json::from_value::<Option<f64>>(encoded).ok());
    match parsed {
        Some(seconds) => duration_from_seconds(seconds, field),
        None => Err(invalid_param(field, serde_text(raw))),
    }
}
pub(super) fn duration_from_seconds(
    seconds: Option<f64>,
    field: &'static str,
) -> Result<Option<Duration>, ScanVendorError> {
    let Some(value) = seconds else {
        return Ok(None);
    };
    Duration::try_from_secs_f64(value)
        .map(Some)
        .map_err(|source| ScanVendorError::InvalidTimeout { field, source })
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
pub(super) fn object_text(data: &Object, field: &str) -> Option<String> {
    let Some(GuardrailValue::Text(text)) = data.get(field) else {
        return None;
    };
    Some(text.clone())
}
pub(super) fn convert<T, U>(value: &T) -> Result<U, GuardrailFailure>
where
    T: Serialize + ?Sized,
    U: DeserializeOwned,
{
    let encoded =
        serde_json::to_value(value).map_err(|error| GuardrailFailure::Other(error.to_string()))?;
    serde_json::from_value(encoded).map_err(|error| GuardrailFailure::Other(error.to_string()))
}
pub(super) fn restore_inputs(
    mut restored: GuardrailApiInputs,
    had_texts: bool,
    had_messages: bool,
) -> GuardrailApiInputs {
    if !had_texts && restored.texts.as_ref().is_some_and(Vec::is_empty) {
        restored.texts = None;
    }
    if !had_messages
        && restored
            .structured_messages
            .as_ref()
            .is_some_and(Vec::is_empty)
    {
        restored.structured_messages = None;
    }
    restored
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
