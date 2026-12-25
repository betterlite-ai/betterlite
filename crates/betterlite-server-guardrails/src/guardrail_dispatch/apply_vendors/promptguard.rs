use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::promptguard::PromptGuardGuardrail;
use betterlite_guardrails::promptguard::init::PromptGuardArgs;
use std::sync::Arc;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

pub(super) fn build(
    ports: &ClassPorts,
    args: &PromptGuardArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let guard = PromptGuardGuardrail::new(args.clone(), &environment, ports.client.client.clone())?;
    Ok(LiveGuardrail::Vendor(Box::new(PromptGuardHook { guard })))
}

vendor_hook!(PromptGuardHook { guard: PromptGuardGuardrail }; "PromptGuardGuardrail";
(hook, inputs, _data, input_type, _log) {
    match hook.guard.apply_guardrail(inputs, input_type).await {
        Ok(processed) => Ok(processed),
        Err(error) => {
            let raised = error.raised();
            Err(GuardrailFailure::GuardrailRaised {
                guardrail_name: Some(hook.guard.name.clone()),
                message: error.to_string(),
                wrap_default_message: true,
                status_code: raised.status,
                blocked_content: raised.blocked_content,
            })
        }
    }
});
