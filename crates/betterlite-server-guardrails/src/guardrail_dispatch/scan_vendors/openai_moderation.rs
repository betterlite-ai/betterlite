use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_initializers::openai::OpenAiArgs;
use betterlite_guardrails::openai_moderation::error::ModerationError;
use betterlite_guardrails::openai_moderation::{
    Inputs as ModerationInputs, ModerationModel, ModerationParams, OpenAiModerationGuardrail,
    RequestData as ModerationRequestData,
};
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};
use indexmap::IndexMap;
use serde::Serialize;

use super::super::apply_vendors::APPLY_ONLY;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::{invalid_param, json_failure, timeout_param};
use crate::guardrails::callback_caps::traits::HookOverrides;

struct ModerationHook {
    guard: OpenAiModerationGuardrail,
}

impl VendorHook for ModerationHook {
    fn class_name(&self) -> &'static str {
        "OpenAIModerationGuardrail"
    }

    fn overrides(&self) -> HookOverrides {
        APPLY_ONLY
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        _input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let had_texts = inputs.texts.is_some();
            let had_messages = inputs.structured_messages.is_some();
            let encoded = serde_json::to_value(&inputs).map_err(json_failure)?;
            let guard_inputs: ModerationInputs =
                serde_json::from_value(encoded).map_err(json_failure)?;
            let encoded = serde_json::to_value(&*data).map_err(json_failure)?;
            let mut request_data: ModerationRequestData =
                serde_json::from_value(encoded).map_err(json_failure)?;
            let outcome = self
                .guard
                .apply_guardrail(guard_inputs, &mut request_data)
                .await;
            let encoded = serde_json::to_value(&request_data).map_err(json_failure)?;
            let updated: Object = serde_json::from_value(encoded).map_err(json_failure)?;
            *data = updated;
            let returned = outcome.map_err(moderation_failure)?;
            let encoded = serde_json::to_value(&returned).map_err(json_failure)?;
            let mut restored: GuardrailApiInputs =
                serde_json::from_value(encoded).map_err(json_failure)?;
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
            Ok(restored)
        })
    }
}

fn json_value<T: Serialize>(value: &T) -> Result<GuardrailValue, GuardrailFailure> {
    let encoded = serde_json::to_value(value).map_err(json_failure)?;
    serde_json::from_value(encoded).map_err(json_failure)
}

fn moderation_failure(error: ModerationError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    let text = error.to_string();
    let Some(detail) = error.detail() else {
        return GuardrailFailure::Http {
            status,
            detail: text,
        };
    };
    let mut object = IndexMap::new();
    object.insert(
        "error".to_owned(),
        GuardrailValue::Text(detail.error.to_owned()),
    );
    if let Some(details) = detail.details {
        object.insert(
            "details".to_owned(),
            GuardrailValue::Text(details.to_owned()),
        );
    }
    if let Some(result) = detail.moderation_result {
        match json_value(result) {
            Ok(value) => {
                object.insert("moderation_result".to_owned(), value);
            }
            Err(failure) => return failure,
        }
    }
    GuardrailFailure::HttpObject {
        status,
        detail: object,
    }
}

fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn moderation_model(value: Option<&str>) -> Result<Option<ModerationModel>, ScanVendorError> {
    match value {
        None => Ok(None),
        Some("omni-moderation-latest") => Ok(Some(ModerationModel::OmniModerationLatest)),
        Some("text-moderation-latest") => Ok(Some(ModerationModel::TextModerationLatest)),
        Some(other) => Err(invalid_param("model", other.to_owned())),
    }
}

fn sampling_rate(value: Option<i64>) -> Result<Option<u32>, ScanVendorError> {
    value
        .map(|rate| {
            u32::try_from(rate)
                .map_err(|source| invalid_param("streaming_sampling_rate", source.to_string()))
        })
        .transpose()
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &OpenAiArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let params = ModerationParams {
        guardrail_name: args.guardrail_name.clone(),
        api_key: args.api_key.clone(),
        api_base: args.api_base.clone(),
        model: moderation_model(args.model.as_deref())?,
        streaming_end_of_stream_only: args.streaming_end_of_stream_only,
        streaming_sampling_rate: sampling_rate(args.streaming_sampling_rate)?,
        timeout: timeout_param(args.extras.0.get("timeout"), "timeout")?,
    };
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let guard = OpenAiModerationGuardrail::new(
        params,
        ports.global_keys.clone(),
        &environment,
        builder,
        unix_now,
    )
    .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(ModerationHook { guard })))
}
