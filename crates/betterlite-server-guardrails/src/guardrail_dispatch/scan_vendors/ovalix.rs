use std::sync::Arc;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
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

use super::super::collected::Collected;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment};
use super::{
    ApplyVendor, VendorApply, convert, duration_from_seconds, extra_text, mode_names,
    restore_inputs,
};

struct OvalixHook(Arc<OvalixGuardrail<SystemClock>>);

impl ApplyVendor for OvalixHook {
    const CLASS: &'static str = "OvalixGuardrail";

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let had_texts = inputs.texts.is_some();
            let had_messages = inputs.structured_messages.is_some();
            let guard_inputs: Inputs = convert(&inputs)?;
            let request_data: RequestData = convert(&*data)?;
            let ovalix_type = match input_type {
                GuardrailInputType::Request => InputType::Request,
                GuardrailInputType::Response => InputType::Response,
            };
            let returned = self
                .0
                .apply_guardrail(guard_inputs, &request_data, ovalix_type)
                .await
                .map_err(ovalix_failure)?;
            let restored: GuardrailApiInputs = convert(&returned)?;
            Ok(restore_inputs(restored, had_texts, had_messages))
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
pub(super) fn call_hooks(mode: &LitellmParamsMode) -> Vec<CallHook> {
    let mut hooks = Vec::new();
    for name in mode_names(mode) {
        let matched = match name.as_str() {
            "pre_call" => Some(CallHook::PreCall),
            "post_call" => Some(CallHook::PostCall),
            _other => None,
        };
        if let Some(hook) = matched
            && !hooks.contains(&hook)
        {
            hooks.push(hook);
        }
    }
    hooks
}

pub(in crate::guardrail_dispatch) fn build(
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
    Ok(LiveGuardrail::Vendor(Box::new(VendorApply(OvalixHook(
        guard,
    )))))
}
