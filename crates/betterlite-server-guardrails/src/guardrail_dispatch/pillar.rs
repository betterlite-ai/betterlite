mod hook;
mod tests;

use std::sync::Arc;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::pillar_runtime::Raw;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::pillar_error::PillarBuildError;
use betterlite_guardrails::pillar_runtime::PillarGuard;
use betterlite_guardrails::third_party_init_b::pillar::PillarArgs;

use self::hook::PillarHook;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::vendor_hook::SharedEnvironment;

pub(super) fn build(
    ports: &ClassPorts,
    args: &PillarArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let settings = Raw::default()
        .convert(&environment)
        .map_err(|error| PillarBuildError::Settings(Box::new(error)))?;
    let guard = PillarGuard::new(args, &settings, base.clone(), ports.client.client.clone())
        .map_err(|error| PillarBuildError::Runtime(Box::new(error)))?
        .with_catalog(Arc::clone(&ports.model_cost));
    Ok(LiveGuardrail::Vendor(Box::new(PillarHook(guard))))
}
