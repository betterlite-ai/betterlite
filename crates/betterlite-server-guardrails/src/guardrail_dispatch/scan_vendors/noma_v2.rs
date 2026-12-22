use std::sync::Arc;

use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::noma_v2::config::NomaV2Params;
use betterlite_guardrails::noma_v2::guardrail::NomaV2Guardrail;
use betterlite_guardrails::noma_v2::initialize_guardrail_v2;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{base_builder, policy_builder};

use super::super::apply_vendors::contract_live;
use super::super::collected::Collected;
use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;

pub(in crate::guardrail_dispatch) fn build(
    ports: &ClassPorts,
    args: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let name = base.settings.guardrail_name.as_deref().unwrap_or_default();
    let params = NomaV2Params::from_litellm(args, name, ports.strict_modes)
        .map_err(ScanVendorError::from)?;
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let builder = policy_builder(
        base_builder(),
        &ports.client.policy,
        TransportLimits::DEFAULT,
    );
    let mut collected = Collected::<NomaV2Guardrail>(None);
    let guard = initialize_guardrail_v2(&params, &environment, builder, &mut collected)
        .map_err(ScanVendorError::from)?;
    Ok(contract_live(guard.as_ref().clone(), "NomaV2Guardrail"))
}
