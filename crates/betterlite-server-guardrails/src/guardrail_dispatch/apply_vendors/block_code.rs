use std::sync::Arc;

use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::block_code_execution::initializer::{self, CallbackRegistry};
use betterlite_guardrails::block_code_execution::lifecycle::BlockCodeExecutionGuardrail;
use betterlite_guardrails::block_code_execution::registration::{self, ApplyGuardrailError};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_records::record::{GuardrailRecordContext, GuardrailSpanSink};
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;

struct GuardrailSlot;

impl CallbackRegistry for GuardrailSlot {
    fn add_litellm_callback(&mut self, _guardrail: Arc<BlockCodeExecutionGuardrail>) {}
}

pub(super) fn build(
    ports: &ClassPorts,
    params: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let row = Guardrail {
        guardrail_id: None,
        guardrail_name: base.settings.guardrail_name.clone().unwrap_or_default(),
        litellm_params: params.clone(),
        guardrail_info: None,
        policy_template: None,
        created_at: None,
        updated_at: None,
        team_id: None,
    };
    let guard =
        initializer::initialize_guardrail(params, &row, ports.strict_modes, &mut GuardrailSlot)?;
    Ok(LiveGuardrail::Vendor(Box::new(BlockCodeHook {
        guard,
        sink: Arc::clone(&ports.sink),
    })))
}

vendor_hook!(BlockCodeHook { guard: Arc<BlockCodeExecutionGuardrail>, sink: Arc<dyn GuardrailSpanSink + Send + Sync> }; "BlockCodeExecutionGuardrail";
(hook, inputs, data, input_type, log) {
    let mut context = GuardrailRecordContext {
        base: &hook.guard.base,
        request_data: data,
        log_target: log,
        sink: hook.sink.as_ref(),
    };
    match registration::apply_guardrail(&hook.guard, inputs, &mut context, input_type) {
        Ok(processed) => Ok(processed),
        Err(ApplyGuardrailError::Guardrail(failure)) => Err(failure),
        Err(ApplyGuardrailError::Record(error)) => {
            Err(GuardrailFailure::Other(error.to_string()))
        }
    }
});
