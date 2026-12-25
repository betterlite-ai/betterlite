use betterlite_config::sections::compatible_provider_settings::{
    DEFAULT_COMETAPI_API_BASE, DEFAULT_COMPACTIFAI_API_BASE, Settings,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::{ExposeSecret as _, SecretString};

use super::execution::DEFAULT_OPENAI_BASE;
use crate::compatible_embedding_call::credentials as shared_arm;
use crate::compatible_providers_m_z::credentials as m_z;
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::{Passed, Purpose, Resolved, read_failure};

// one link of a main.py `or` chain: a value the call already holds, or a variable read only once every link before it is unset
#[derive(Clone, Copy)]
pub(crate) enum Link<'call> {
    Key(Option<&'call SecretString>),
    Text(Option<&'call str>),
    // get_secret_str, which reads a boolean answer as unset
    Variable(&'static str),
    // get_secret into a str slot, where a boolean answer is an error naming the variable
    Secret(&'static str),
}

const GDC_API_KEY: Link<'static> = Link::Variable("GDC_API_KEY");
const GDC_API_BASE: Link<'static> = Link::Variable("GDC_API_BASE");
const BYTEZ_API_KEY: Link<'static> = Link::Variable("BYTEZ_API_KEY");
const COMETAPI_KEY: Link<'static> = Link::Variable("COMETAPI_KEY");
const COMETAPI_API_BASE: Link<'static> = Link::Variable("COMETAPI_API_BASE");
const COMPACTIFAI_API_KEY: Link<'static> = Link::Variable("COMPACTIFAI_API_KEY");

// one arm's key chain and base chain, read in that order; an empty chain leaves its value as passed
pub(crate) struct Chains<'call> {
    pub(crate) key: Vec<Link<'call>>,
    pub(crate) base: Vec<Link<'call>>,
}

// the stage over the deployment's gateway runtime; a call without one, or a host these chains do not own, keeps its deployment
pub(super) async fn stage(
    provider: ProviderId,
    request: &OperationRequest,
    deployment: &mut Deployment,
) -> Result<(), OperationError> {
    let Some(purpose) = Purpose::of(request) else {
        return Ok(());
    };
    if provider == ProviderId::OpenaiLike && purpose == Purpose::Embedding {
        // a deployment that names no base carries the OpenAI one, which the openai_like arm reads as unset
        if deployment.api_base == DEFAULT_OPENAI_BASE {
            deployment.api_base.clear();
        }
        return shared_arm::stage(deployment).await;
    }
    let Some(runtime) = deployment.regional.clone() else {
        return Ok(());
    };
    let mut passed = Passed::from(&*deployment);
    // a deployment that names no base carries the OpenAI one, which these arms never receive
    passed.api_base = passed.api_base.filter(|base| *base != DEFAULT_OPENAI_BASE);
    let owned = arm_chains(provider, purpose, passed, &runtime.compatible)
        .or_else(|| m_z::chains(provider, purpose, passed, &runtime.compatible_m_z));
    let Some(chains) = owned else {
        return Ok(());
    };
    let answer = read_chains(&chains, &runtime.secrets).await?;
    answer.apply(deployment);
    Ok(())
}

// main.py's chains: each key chain is passed, the host's own litellm key, its variable, then litellm.api_key; GDC's base has no default, Bytez reads no base and Compactifai has no own key and reads no base variable
fn arm_chains<'call>(
    provider: ProviderId,
    purpose: Purpose,
    passed: Passed<'call>,
    settings: &'call Settings,
) -> Option<Chains<'call>> {
    let base = Link::Text(passed.api_base);
    let litellm_base = Link::Text(settings.api_base.as_deref());
    // the CometAPI chat and embedding arms read the same two chains; GDC's own base is litellm.gdc_api_base or the GDC section's global copy
    let (own_key, variable, base_chain) = if provider == ProviderId::Cometapi {
        let public_base = Link::Text(Some(DEFAULT_COMETAPI_API_BASE));
        let chain = vec![base, litellm_base, COMETAPI_API_BASE, public_base];
        (settings.cometapi_key.as_ref(), COMETAPI_KEY, chain)
    } else if purpose == Purpose::Embedding {
        return None;
    } else if provider == ProviderId::Gdc {
        let global_base = settings.gdc.global.gdc_api_base.as_deref();
        let own_base = Link::Text(settings.gdc_api_base.as_deref().or(global_base));
        let chain = vec![base, own_base, GDC_API_BASE, litellm_base];
        (settings.gdc_key.as_ref(), GDC_API_KEY, chain)
    } else if provider == ProviderId::Bytez {
        (settings.bytez_key.as_ref(), BYTEZ_API_KEY, Vec::new())
    } else if provider == ProviderId::Compactifai {
        let public_base = Link::Text(Some(DEFAULT_COMPACTIFAI_API_BASE));
        (None, COMPACTIFAI_API_KEY, vec![base, public_base])
    } else {
        return None;
    };
    let litellm_key = Link::Key(settings.api_key.as_ref());
    Some(Chains {
        key: vec![
            Link::Key(passed.api_key),
            Link::Key(own_key),
            variable,
            litellm_key,
        ],
        base: base_chain,
    })
}

// the key chain, then the base chain, as every arm these tables hold writes them
pub(crate) async fn read_chains(
    chains: &Chains<'_>,
    secrets: &LiveSecrets,
) -> Result<Resolved, OperationError> {
    let api_key = first_set(&chains.key, secrets).await?;
    let api_base = first_set(&chains.base, secrets).await?;
    Ok(Resolved {
        api_key,
        api_base: api_base.map(|text| text.expose_secret().to_owned()),
    })
}

// the first link that holds or answers a non-empty value
pub(crate) async fn first_set(
    links: &[Link<'_>],
    secrets: &LiveSecrets,
) -> Result<Option<SecretString>, OperationError> {
    for link in links {
        let found = match *link {
            Link::Key(held) => held
                .filter(|secret| !secret.expose_secret().is_empty())
                .cloned(),
            Link::Text(held) => held.filter(|text| !text.is_empty()).map(SecretString::from),
            Link::Variable(name) => secrets.secret_str(name).await.map_err(|source| {
                read_failure(SecretTextError::Lookup {
                    name: name.to_owned(),
                    source,
                })
            })?,
            Link::Secret(name) => secrets.secret_text(name).await.map_err(read_failure)?,
        };
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}
