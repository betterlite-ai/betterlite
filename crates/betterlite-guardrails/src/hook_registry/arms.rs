mod classes;
mod deferred;
mod hook_init;
mod other_init;
mod ported;
mod third_party_a;
mod third_party_b;
mod vendor_init;

use betterlite_config::sections::guardrail_params::params::LitellmParams;

use super::error::HookRegistryError;
use super::ports::HookPorts;
use super::spec::{HookSettings, HookSpec};

pub(super) async fn build(
    kind: &str,
    params: &LitellmParams,
    guardrail_name: &str,
    settings: &HookSettings,
    ports: &HookPorts,
) -> Option<Result<HookSpec, HookRegistryError>> {
    if let Some(built) = deferred::build(kind) {
        return Some(built);
    }
    if let Some(built) = third_party_a::build(kind, params, guardrail_name, settings, ports) {
        return Some(built);
    }
    if let Some(built) = third_party_b::build(kind, params, guardrail_name, settings, ports) {
        return Some(built);
    }
    if let Some(built) = hook_init::build(kind, params, guardrail_name, settings, ports) {
        return Some(built);
    }
    if let Some(built) = other_init::build(kind, params, guardrail_name, settings, ports).await {
        return Some(built);
    }
    if let Some(built) = vendor_init::build(kind, params, guardrail_name, settings, ports) {
        return Some(built);
    }
    if let Some(built) = classes::build(kind, params, guardrail_name, settings, ports) {
        return Some(built);
    }
    ported::build(kind, params, guardrail_name, settings, ports)
}
