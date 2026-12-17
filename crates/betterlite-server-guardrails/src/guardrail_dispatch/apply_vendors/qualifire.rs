use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::qualifire::QualifireGuardrail;
use betterlite_guardrails::qualifire::error::QualifireError;
use betterlite_guardrails::qualifire::init::QualifireArgs;
use betterlite_guardrails::qualifire::wire::BlockDetail;
use indexmap::IndexMap;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;

pub(super) fn build(
    ports: &ClassPorts,
    args: &QualifireArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let secrets: &dyn SecretLookup = &*ports.secrets;
    let environment: &dyn EnvironmentLookup = &*ports.environment;
    let guard = QualifireGuardrail::new(args, secrets, environment, ports.client.client.clone())?;
    Ok(LiveGuardrail::Vendor(Box::new(QualifireHook { guard })))
}

vendor_hook!(QualifireHook { guard: QualifireGuardrail }; "QualifireGuardrail";
(hook, inputs, data, input_type, _log) {
    let outcome = hook.guard.apply_guardrail(inputs, &*data, input_type).await;
    match outcome {
        Ok(processed) => Ok(processed),
        Err(QualifireError::DynamicParams { source }) => Err(GuardrailFailure::from(source)),
        Err(QualifireError::Blocked { detail }) => Err(GuardrailFailure::HttpObject {
            status: 400,
            detail: blocked_detail(detail),
        }),
        Err(error) => Err(GuardrailFailure::Http {
            status: error.status_code().as_u16(),
            detail: error.to_string(),
        }),
    }
});

pub(super) fn blocked_detail(detail: BlockDetail) -> IndexMap<String, GuardrailValue> {
    let response = BTreeMap::from([
        ("score".to_owned(), detail.qualifire_response.score),
        ("status".to_owned(), detail.qualifire_response.status),
    ]);
    IndexMap::from([
        ("error".to_owned(), GuardrailValue::Text(detail.error)),
        (
            "qualifire_response".to_owned(),
            GuardrailValue::Object(response),
        ),
    ])
}
