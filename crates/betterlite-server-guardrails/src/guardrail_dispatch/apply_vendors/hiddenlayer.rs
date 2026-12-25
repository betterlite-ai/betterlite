use std::sync::Arc;

use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::hiddenlayer::hiddenlayer_authentication::token::ReqwestJwtTransport;
use betterlite_guardrails::hiddenlayer::hiddenlayer_version_dispatch::{
    HiddenlayerGuardrailInstance, HiddenlayerServices, initialize_guardrail,
};
use uuid::Uuid;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;
use super::contract_live;

pub(super) fn build(
    ports: &ClassPorts,
    params: &LitellmParams,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let instance = initialize_guardrail(
        params,
        base.settings.guardrail_name.as_deref(),
        &environment,
        HiddenlayerServices {
            client: ports.client.client.clone(),
            transport: Arc::new(ReqwestJwtTransport),
            new_id: Uuid::new_v4,
        },
    )?;
    let class_name = match &instance {
        HiddenlayerGuardrailInstance::V1(_) => "HiddenlayerGuardrail",
        HiddenlayerGuardrailInstance::V2(_) => "HiddenlayerGuardrailV2",
    };
    Ok(contract_live(instance, class_name))
}
