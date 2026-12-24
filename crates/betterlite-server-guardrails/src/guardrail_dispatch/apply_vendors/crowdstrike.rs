use std::sync::Arc;
use std::time::SystemTime;

use betterlite_guardrails::crowdstrike_aidr::handler::{
    ConstructorArgs, CrowdStrikeAidr, Dependencies,
};
use betterlite_guardrails::crowdstrike_streaming::StreamingParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::third_party_init_a::crowdstrike::CrowdStrikeArgs;
use secrecy::ExposeSecret as _;

use super::super::live::LiveGuardrail;
use super::super::ports::ClassPorts;
use super::super::vendor_hook::SharedEnvironment;
use super::contract_live;

pub(super) fn build(
    ports: &ClassPorts,
    args: &CrowdStrikeArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ApplyVendorError> {
    let guard = CrowdStrikeAidr::new(
        &ConstructorArgs {
            guardrail_name: Some(args.name.clone()),
            api_key: args
                .api_key
                .as_ref()
                .map(|key| key.expose_secret().to_owned()),
            api_base: args.api_base.clone(),
            fail_on_error: Some(args.fail_on_error),
            streaming: StreamingParams {
                buffer_until_moderated: args.buffer_until_moderated,
                buffer_release_on_scan: args.buffer_release_on_scan,
                end_of_stream_only: args.end_of_stream_only,
                sampling_rate: args.sampling_rate,
            },
            timeout: args.timeout,
        },
        &SharedEnvironment(Arc::clone(&ports.environment)),
        Dependencies {
            client: ports.client.client.clone(),
            sink: Box::new(Arc::clone(&ports.sink)),
            now: SystemTime::now,
        },
    )?;
    Ok(contract_live(guard, "CrowdStrikeAIDRHandler"))
}
