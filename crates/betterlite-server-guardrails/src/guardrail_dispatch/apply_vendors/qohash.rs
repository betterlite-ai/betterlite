use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_guardrails::generic_guardrail_contracts::GenericGuardrailAPISettings;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::qohash::init::QohashArgs;
use betterlite_guardrails::qohash::{QostodianNexus, QostodianNexusParams};

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;
use super::contract_live;

pub(super) fn build(
    ports: &ClassPorts,
    args: &QohashArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let provider_params = match &args.provider_params {
        Some(params) => params.0.clone(),
        None => BTreeMap::new(),
    };
    let nexus = QostodianNexus::new(
        QostodianNexusParams {
            api_key: None,
            api_base: args.api_base.clone(),
            guardrail_name: Some(args.name.clone()),
            extra_headers: args.extra_headers.clone(),
            provider_params,
            settings: GenericGuardrailAPISettings::from_optional(None),
            client: ports.client.client.clone(),
            timeout: args.timeout,
        },
        &environment,
    )?;
    Ok(contract_live(nexus, "QostodianNexus"))
}
