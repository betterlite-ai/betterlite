pub(super) mod agent_365;
pub(super) mod alice;
pub(super) mod azure;
pub(super) mod jwt_signer;
pub(super) mod noma_v2;
pub(super) mod onyx;
pub(super) mod openai_moderation;
pub(super) mod ovalix;
pub(super) mod rubrik;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::{LitellmParamsMode, ModeTarget};
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_registry::kind::HookKind;
use betterlite_logging::callback_logger::CallbackLogger;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::apply_vendors::APPLY_ONLY;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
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

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::new()
    }

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs>;

    // only Rubrik is also a CustomLogger, the RubrikLogger its initializer registers
    fn callback_logger(&self) -> Option<Arc<dyn CallbackLogger>> {
        None
    }
}
pub(super) struct VendorApply<G>(pub(super) G);

impl<G: ApplyVendor> VendorHook for VendorApply<G> {
    fn class_name(&self) -> &'static str {
        G::CLASS
    }

    fn overrides(&self) -> HookOverrides {
        APPLY_ONLY
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        self.0.streaming_attributes()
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

    fn callback_logger(&self) -> Option<Arc<dyn CallbackLogger>> {
        self.0.callback_logger()
    }
}
// a match here would need the other 45 HookKind variants named, since wildcard arms are denied
pub(super) async fn build(
    ports: &ClassPorts,
    kind: &HookKind,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    if let HookKind::Alice(args) = kind {
        return alice::build(ports, args, base);
    }
    if let HookKind::Onyx(args) = kind {
        return onyx::build(ports, args, base);
    }
    if let HookKind::OpenaiModeration(args) = kind {
        return openai_moderation::build(ports, args, base).await;
    }
    if let HookKind::NomaV2(args) = kind {
        return noma_v2::build(ports, args, base);
    }
    if let HookKind::Ovalix(args) = kind {
        return ovalix::build(ports, args, base);
    }
    if let HookKind::McpJwtSigner(signer) = kind {
        return Ok(jwt_signer::build(signer));
    }
    if let HookKind::Rubrik(args) = kind {
        return rubrik::build(ports, args, base);
    }
    if let HookKind::AzurePromptShield(args) | HookKind::AzureTextModerations(args) = kind {
        return azure::build(ports, args, base).await;
    }
    if let HookKind::Agent365(args) = kind {
        return agent_365::build(ports, args, base);
    }
    Err(ClassBuildError::ScanVendor(ScanVendorError::NotScanVendor))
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
    let seconds = parsed.ok_or_else(|| ScanVendorError::InvalidParam {
        field,
        detail: serde_json::to_string(raw).unwrap_or_default(),
    })?;
    duration_from_seconds(seconds, field)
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
        Some(other) => Err(ScanVendorError::InvalidParam {
            field,
            detail: serde_json::to_string(other).unwrap_or_default(),
        }),
    }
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
    original: &GuardrailApiInputs,
) -> GuardrailApiInputs {
    if original.texts.is_none() && restored.texts.as_ref().is_some_and(Vec::is_empty) {
        restored.texts = None;
    }
    if original.structured_messages.is_none()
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
