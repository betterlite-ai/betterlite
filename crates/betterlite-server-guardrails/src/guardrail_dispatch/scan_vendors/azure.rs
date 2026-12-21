use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::{APPLY_AND_PRE_CALL, AZURE_TEXT_OVERRIDES, extra_text, extra_value, timeout_param};
use crate::guardrails::callback_caps::traits::HookOverrides;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_guardrails::azure_content_safety::legacy_wire::ModelResponse;
use betterlite_guardrails::azure_prompt_shield::billing::BillingUsage;
use betterlite_guardrails::azure_prompt_shield::cost::{COST_TIER_KEY, PRICE_KEY};
use betterlite_guardrails::azure_prompt_shield::guardrail::{
    AzurePromptShieldGuardrail, PreCallReturn, PromptShieldParams,
};
use betterlite_guardrails::azure_text_moderation::config::OptionalParams;
use betterlite_guardrails::azure_text_moderation::error::AzureTextModerationError;
use betterlite_guardrails::azure_text_moderation::{
    AzureTextModerationGuardrail, AzureTextModerationParams,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_initializers::azure::{AzureArgs, AzureCommon};
use indexmap::IndexMap;
use std::collections::BTreeMap;
const OPTIONAL_KEYS: [&str; 6] = [
    "severity_threshold",
    "severity_threshold_by_category",
    "categories",
    "blocklistNames",
    "haltOnBlocklistHit",
    "outputType",
];
enum AzureHook {
    PromptShield(AzurePromptShieldGuardrail),
    TextModeration(AzureTextModerationGuardrail),
}
impl AzureHook {
    async fn pre_call_data(
        &self,
        data: &Object,
        call_type: &str,
    ) -> Result<PreCallOutcome, GuardrailFailure> {
        match self {
            Self::PromptShield(guard) => {
                let mut usage = BillingUsage::default();
                match guard
                    .async_pre_call_hook(data, call_type, &mut usage)
                    .await
                    .map_err(GuardrailFailure::from)?
                {
                    PreCallReturn::Data => Ok(PreCallOutcome::Data(data.clone())),
                    PreCallReturn::None => Ok(PreCallOutcome::Unchanged),
                }
            }
            Self::TextModeration(guard) => match guard
                .async_pre_call_hook(data, call_type)
                .await
                .map_err(text_moderation_failure)?
            {
                Some(updated) => Ok(PreCallOutcome::Data(updated)),
                None => Ok(PreCallOutcome::Unchanged),
            },
        }
    }
}
impl VendorHook for AzureHook {
    fn class_name(&self) -> &'static str {
        match self {
            Self::PromptShield(_) => "AzureContentSafetyPromptShieldGuardrail",
            Self::TextModeration(_) => "AzureContentSafetyTextModerationGuardrail",
        }
    }
    fn overrides(&self) -> HookOverrides {
        match self {
            Self::PromptShield(_) => APPLY_AND_PRE_CALL,
            Self::TextModeration(_) => AZURE_TEXT_OVERRIDES,
        }
    }
    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        data: &'call mut Object,
        call_type: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(self.pre_call_data(data, call_type))
    }
    fn post_call_success<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        _data: &'call mut Object,
        response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        Box::pin(async move {
            let Self::TextModeration(guard) = self else {
                return Ok(None);
            };
            let converted = serde_json::to_value(&*response)
                .ok()
                .and_then(|encoded| serde_json::from_value::<ModelResponse>(encoded).ok());
            guard
                .async_post_call_success_hook(converted.as_ref())
                .await
                .map_err(text_moderation_failure)?;
            Ok(None)
        })
    }
    fn streaming_chunk<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        response: &'call str,
    ) -> HookFuture<'call, Option<String>> {
        Box::pin(async move {
            match self {
                Self::PromptShield(_) => Ok(None),
                Self::TextModeration(guard) => guard
                    .async_post_call_streaming_hook(response)
                    .await
                    .map(Some)
                    .map_err(text_moderation_failure),
            }
        })
    }
    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        match self {
            Self::PromptShield(guard) => {
                Box::pin(guard.apply_guardrail(inputs, data, input_type, log))
            }
            Self::TextModeration(guard) => {
                Box::pin(guard.apply_guardrail(inputs, data, input_type, log))
            }
        }
    }
}
fn text_moderation_failure(error: AzureTextModerationError) -> GuardrailFailure {
    let status = error.status_code().as_u16();
    match error {
        violation @ AzureTextModerationError::Violation { .. } => GuardrailFailure::HttpObject {
            status,
            detail: IndexMap::from([(
                "error".to_owned(),
                GuardrailValue::Text(violation.to_string()),
            )]),
        },
        other @ (AzureTextModerationError::ContentSafety(_)
        | AzureTextModerationError::NoChunks
        | AzureTextModerationError::Frame { .. }) => GuardrailFailure::Http {
            status,
            detail: other.to_string(),
        },
    }
}
fn optional_params(extras: &OpaqueParams) -> Result<OptionalParams, ScanVendorError> {
    let mut map = BTreeMap::new();
    for key in OPTIONAL_KEYS {
        if let Some(value) = extra_value(extras, key) {
            map.insert(key.to_owned(), value);
        }
    }
    let encoded = serde_json::to_value(GuardrailValue::Object(map)).map_err(|source| {
        ScanVendorError::InvalidParam {
            field: "optional_params",
            detail: source.to_string(),
        }
    })?;
    serde_json::from_value::<OptionalParams>(encoded).map_err(|source| {
        ScanVendorError::InvalidParam {
            field: "optional_params",
            detail: source.to_string(),
        }
    })
}
pub(super) fn build(
    ports: &ClassPorts,
    args: &AzureArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let hook = match args {
        AzureArgs::PromptShield(common) => {
            let params = PromptShieldParams {
                api_key: common.api_key.clone(),
                api_base: common.api_base.clone(),
                api_version: extra_text(&common.extras, "api_version")?,
                timeout: timeout_param(common.extras.0.get("timeout"), "timeout")?,
                cost_tier: extra_value(&common.extras, COST_TIER_KEY),
                price_per_1000_text_records: extra_value(&common.extras, PRICE_KEY),
                settings: base.settings.clone(),
                strict_modes: ports.strict_modes,
                async_handler: ports.client.client.clone(),
            };
            AzureHook::PromptShield(
                AzurePromptShieldGuardrail::new(params, &*ports.secrets)
                    .map_err(ScanVendorError::from)?,
            )
        }
        AzureArgs::TextModerations(common) => {
            let params = AzureTextModerationParams {
                api_key: common.api_key.clone(),
                api_base: common.api_base.clone(),
                api_version: extra_text(&common.extras, "api_version")?,
                timeout: timeout_param(common.extras.0.get("timeout"), "timeout")?,
                optional_params: optional_params(&common.extras)?,
            };
            AzureHook::TextModeration(AzureTextModerationGuardrail::new(
                params,
                ports.client.client.clone(),
            ))
        }
    };
    Ok(LiveGuardrail::Vendor(Box::new(hook)))
}
