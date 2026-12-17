use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::zscaler_ai_guard::error::ZscalerErrorDetail;
use betterlite_guardrails::zscaler_ai_guard::init::ZscalerArgs;
use betterlite_guardrails::zscaler_ai_guard::{Inputs, ZscalerAiGuard};
use indexmap::IndexMap;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

pub(super) fn build(
    ports: &ClassPorts,
    args: &ZscalerArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let guard = ZscalerAiGuard::new(args.clone(), &environment, ports.client.client.clone())?;
    Ok(LiveGuardrail::Vendor(Box::new(ZscalerHook { guard })))
}

vendor_hook!(ZscalerHook { guard: ZscalerAiGuard }; "ZscalerAIGuard";
(hook, inputs, data, input_type, _log) {
    let selected = Inputs {
        texts: inputs.texts.clone().unwrap_or_default(),
        rest: BTreeMap::new(),
    };
    let outcome = hook.guard.apply_guardrail(selected, &*data, input_type).await;
    match outcome {
        Ok(_processed) => Ok(inputs),
        Err(error) => {
            let status = error.status_code().as_u16();
            let detail = match error.detail() {
                ZscalerErrorDetail::Block { error: message } => {
                    IndexMap::from([("error".to_owned(), GuardrailValue::Text(message))])
                }
                ZscalerErrorDetail::Service { error_type, reason } => IndexMap::from([
                    (
                        "error_type".to_owned(),
                        GuardrailValue::Text(error_type.to_owned()),
                    ),
                    ("reason".to_owned(), GuardrailValue::Text(reason)),
                ]),
            };
            Err(GuardrailFailure::HttpObject { status, detail })
        }
    }
});
