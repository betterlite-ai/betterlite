use std::sync::Arc;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::ovalix::error::OvalixError;
use betterlite_guardrails::ovalix::exception_status::{
    GuardrailRaisedException, OvalixBlockedException,
};
use betterlite_guardrails::ovalix::session_identity::{RequestData, SystemClock};
use betterlite_guardrails::ovalix::{
    CallHook, InputType, Inputs, OvalixGuardrail, Params, initialize_guardrail,
};
use secrecy::SecretString;

use super::super::apply_vendors::APPLY_ONLY;
use super::super::collected::Collected;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::{duration_from_seconds, extra_text, json_failure, mode_names};
use crate::guardrails::callback_caps::traits::HookOverrides;

struct OvalixHook {
    guard: Arc<OvalixGuardrail<SystemClock>>,
}

impl VendorHook for OvalixHook {
    fn class_name(&self) -> &'static str {
        "OvalixGuardrail"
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
        Box::pin(async move {
            let had_texts = inputs.texts.is_some();
            let had_messages = inputs.structured_messages.is_some();
            let encoded = serde_json::to_value(&inputs).map_err(json_failure)?;
            let guard_inputs: Inputs = serde_json::from_value(encoded).map_err(json_failure)?;
            let encoded = serde_json::to_value(&*data).map_err(json_failure)?;
            let request_data: RequestData =
                serde_json::from_value(encoded).map_err(json_failure)?;
            let ovalix_type = match input_type {
                GuardrailInputType::Request => InputType::Request,
                GuardrailInputType::Response => InputType::Response,
            };
            let returned = self
                .guard
                .apply_guardrail(guard_inputs, &request_data, ovalix_type)
                .await
                .map_err(ovalix_failure)?;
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

fn ovalix_failure(error: OvalixError) -> GuardrailFailure {
    match error {
        OvalixError::Blocked(blocked) => blocked_failure(blocked),
        OvalixError::Raised(raised) => raised_failure(raised),
    }
}

fn blocked_failure(blocked: OvalixBlockedException) -> GuardrailFailure {
    GuardrailFailure::GuardrailRaised {
        guardrail_name: Some(blocked.guardrail_name),
        message: blocked.message,
        wrap_default_message: false,
        status_code: OvalixBlockedException::STATUS_CODE,
        blocked_content: OvalixBlockedException::BLOCKED_CONTENT,
    }
}

fn raised_failure(raised: GuardrailRaisedException) -> GuardrailFailure {
    let message = raised.to_string();
    GuardrailFailure::GuardrailRaised {
        guardrail_name: Some(raised.guardrail_name),
        message,
        wrap_default_message: false,
        status_code: GuardrailRaisedException::STATUS_CODE,
        blocked_content: GuardrailRaisedException::BLOCKED_CONTENT,
    }
}

fn call_hooks(mode: &LitellmParamsMode) -> Vec<CallHook> {
    let mut hooks = Vec::new();
    for name in mode_names(mode) {
        let hook = match name.as_str() {
            "pre_call" => Some(CallHook::PreCall),
            "post_call" => Some(CallHook::PostCall),
            _other => None,
        };
        if let Some(hook) = hook
            && !hooks.contains(&hook)
        {
            hooks.push(hook);
        }
    }
    hooks
}

pub(super) fn build(
    ports: &ClassPorts,
    args: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let extra = &args.base.extra;
    let params = Params {
        guardrail_name: base.settings.guardrail_name.clone(),
        tracker_api_base: extra_text(extra, "tracker_api_base")?,
        tracker_api_key: extra_text(extra, "tracker_api_key")?.map(SecretString::from),
        application_id: extra_text(extra, "application_id")?,
        pre_checkpoint_id: extra_text(extra, "pre_checkpoint_id")?,
        post_checkpoint_id: extra_text(extra, "post_checkpoint_id")?,
        event_hooks: Vec::new(),
        mode: call_hooks(&args.mode),
        default_on: args.base.fields.default_on.unwrap_or_default(),
        timeout: duration_from_seconds(args.base.fields.timeout, "timeout")?,
    };
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let mut collected = Collected::<OvalixGuardrail<SystemClock>>(None);
    let guard = initialize_guardrail(
        params,
        &environment,
        SystemClock,
        ports.client.client.clone(),
        &mut collected,
    )
    .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(OvalixHook { guard })))
}
