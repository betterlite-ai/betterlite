use betterlite_config::sections::compatible_providers_m_z::Settings;
use betterlite_models::identity::provider_id::ProviderId;

use super::identity::custom_defaults;
use super::support::parse_url;
use crate::compatible_providers::credentials::{Chains, Link};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Purpose};
use crate::regional_host_dispatch::compatible_gateway::gpt_complete_url;

// The shared stage applies the key and base, but OpenAI embeddings derive their URL from the call's endpoint.
pub(crate) fn update_endpoint(
    provider: ProviderId,
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    let (Some(_), Some(purpose)) = (&deployment.regional, Purpose::of(request)) else {
        return Ok(());
    };
    if custom_defaults(provider, purpose).is_some() {
        deployment.endpoint = parse_url(&gpt_complete_url(Some(&deployment.api_base)))?;
    }
    Ok(())
}

// the own main.py arms of the hosts custom_defaults names: Maritalk, Nadir and OVHCloud chat and the Nebius, Wandb, SambaNova and OVHCloud embeddings; None for every other host and purpose
pub(crate) fn chains<'call>(
    provider: ProviderId,
    purpose: Purpose,
    passed: Passed<'call>,
    settings: &'call Settings,
) -> Option<Chains<'call>> {
    let custom = custom_defaults(provider, purpose)?;
    // _complete_maritalk reads its two names with get_secret, which refuses a boolean; the other arms use get_secret_str
    let (key_name, base_name) = if provider == ProviderId::Maritalk {
        (Link::Secret(custom.key), Link::Secret(custom.base))
    } else {
        (Link::Variable(custom.key), Link::Variable(custom.base))
    };
    let passed_key = Link::Key(passed.api_key);
    let litellm_key = Link::Key(settings.common.api_key.as_ref());
    // an embedding arm reads litellm.api_key before its variable, the Maritalk and OVHCloud chat arms their own litellm key first and litellm.api_key last
    let key = if purpose == Purpose::Embedding {
        vec![passed_key, litellm_key, key_name]
    } else if provider == ProviderId::Maritalk {
        let own_key = Link::Key(settings.maritalk_key.as_ref());
        vec![passed_key, own_key, key_name, litellm_key]
    } else if provider == ProviderId::Ovhcloud {
        let own_key = Link::Key(settings.ovhcloud_key.as_ref());
        vec![passed_key, own_key, key_name, litellm_key]
    } else {
        Vec::new()
    };
    Some(Chains {
        key,
        base: vec![
            Link::Text(passed.api_base),
            Link::Text(settings.common.api_base.as_deref()),
            base_name,
            Link::Text(Some(custom.default_base)),
        ],
    })
}
