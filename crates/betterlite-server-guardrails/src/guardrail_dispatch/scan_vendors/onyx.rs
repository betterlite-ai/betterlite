use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::onyx::OnyxGuardrail;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};

use super::super::apply_vendors::APPLY_ONLY;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::json_failure;
use crate::guardrails::callback_caps::traits::HookOverrides;

struct OnyxHook {
    guard: OnyxGuardrail,
}

impl VendorHook for OnyxHook {
    fn class_name(&self) -> &'static str {
        "OnyxGuardrail"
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
            let encoded = serde_json::to_value(&inputs).map_err(json_failure)?;
            let guard_inputs: BTreeMap<String, GuardrailValue> =
                serde_json::from_value(encoded).map_err(json_failure)?;
            let call_id = match data.get("litellm_call_id") {
                Some(GuardrailValue::Text(text)) => Some(text.clone()),
                None
                | Some(
                    GuardrailValue::Null
                    | GuardrailValue::Boolean(_)
                    | GuardrailValue::SignedInteger(_)
                    | GuardrailValue::UnsignedInteger(_)
                    | GuardrailValue::Decimal(_)
                    | GuardrailValue::Array(_)
                    | GuardrailValue::Object(_),
                ) => None,
            };
            let returned = self
                .guard
                .apply_guardrail(guard_inputs, data, input_type, call_id.as_deref())
                .await
                .map_err(|error| GuardrailFailure::Http {
                    status: error.status_code().as_u16(),
                    detail: error.to_string(),
                })?;
            let encoded = serde_json::to_value(&returned).map_err(json_failure)?;
            serde_json::from_value(encoded).map_err(json_failure)
        })
    }
}

pub(super) fn build(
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
    Ok(LiveGuardrail::Vendor(Box::new(OnyxHook { guard })))
}
