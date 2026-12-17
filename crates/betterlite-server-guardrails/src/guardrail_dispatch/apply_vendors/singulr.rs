use betterlite_guardrails::generic_guardrail_api::contract::log_text;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::singulr::error::{STATUS_CODE, SingulrError};
use betterlite_guardrails::singulr::init::SingulrArgs;
use betterlite_guardrails::singulr::{SingulrGuardrail, SingulrLoggingObject};
use std::sync::Arc;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

pub(super) fn build(
    ports: &ClassPorts,
    args: &SingulrArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let guard = SingulrGuardrail::new(args, &environment, ports.client.client.clone())?;
    Ok(LiveGuardrail::Vendor(Box::new(SingulrHook {
        guard,
        name: args.name.clone(),
    })))
}

vendor_hook!(SingulrHook { guard: SingulrGuardrail, name: String }; "SingulrGuardrail";
(hook, inputs, data, input_type, log) {
    let call_type = log_text(log.as_deref(), "call_type");
    let logging = log
        .is_some()
        .then_some(SingulrLoggingObject { call_type: call_type.as_deref() });
    match hook
        .guard
        .apply_guardrail(inputs, &*data, input_type, logging.as_ref())
        .await
    {
        Ok(processed) => Ok(processed),
        Err(error) => {
            let blocked_content = matches!(&error, SingulrError::Blocked { .. });
            Err(GuardrailFailure::GuardrailRaised {
                guardrail_name: Some(hook.name.clone()),
                message: error.to_string(),
                wrap_default_message: true,
                status_code: STATUS_CODE,
                blocked_content,
            })
        }
    }
});
