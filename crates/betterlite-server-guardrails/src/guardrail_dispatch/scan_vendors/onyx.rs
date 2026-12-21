use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::onyx::OnyxGuardrail;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment};
use super::{ApplyVendor, VendorApply, convert, object_text};

struct OnyxHook(OnyxGuardrail);

impl ApplyVendor for OnyxHook {
    const CLASS: &'static str = "OnyxGuardrail";

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            let guard_inputs: BTreeMap<String, GuardrailValue> = convert(&inputs)?;
            let call_id = object_text(data, "litellm_call_id");
            let returned = self
                .0
                .apply_guardrail(guard_inputs, data, input_type, call_id.as_deref())
                .await
                .map_err(|error| GuardrailFailure::Http {
                    status: error.status_code().as_u16(),
                    detail: error.to_string(),
                })?;
            convert(&returned)
        })
    }
}
pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &LitellmParams,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let guard = OnyxGuardrail::new(
        args.base.fields.api_key.clone(),
        args.base.fields.api_base.clone(),
        args.base.fields.timeout,
        &environment,
        builder,
    )
    .map_err(ScanVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(VendorApply(OnyxHook(
        guard,
    )))))
}
