use betterlite_config::types::LiteLlmParams;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_defaults_a::error::ProviderDefaultsError as DefaultsAError;
use betterlite_models::provider_defaults_a::policies::MODEL_SET_RENAMES;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest,
    resolve as resolve_model,
};
use secrecy::SecretString;

use super::Provider;

// The routed providers whose LiteLLM completion() and embedding() branches fall back to the OpenAI key, base and organization
const OPENAI_CHAIN: [ProviderId; 3] = [
    ProviderId::Openai,
    // _complete_text_completion_openai
    ProviderId::TextCompletionOpenai,
    // an openai_compatible_providers member in completion() and one of the OpenAI branch's names in embedding()
    ProviderId::LitellmProxy,
];

pub(super) struct Resolved {
    pub(super) provider: Provider,
    pub(super) openai_chain: bool,
    // completion() and embedding() take get_llm_provider's dynamic_api_key when it has one, else the deployment's own key
    pub(super) api_key: Option<SecretString>,
    // get_llm_provider's api_base; completion() and embedding() send it ahead of any OpenAI fallback
    pub(super) api_base: Option<String>,
}

// Only the OpenAI adapter is built, so every other resolved identity stays a clear refusal.
pub(super) fn resolved_provider(
    litellm_model: &str,
    custom_llm_provider: Option<&str>,
    params: &LiteLlmParams,
    context: &ResolutionContext<'_>,
) -> Result<Resolved, ResolutionError> {
    let request = ResolutionRequest {
        model: litellm_model,
        custom_llm_provider,
        api_base: params.api_base.as_deref(),
        api_key: params.api_key.as_ref(),
    };
    let (provider, openai_chain, dynamic_key, dynamic_base) = match resolve_model(&request, context)
    {
        Ok(resolved) => {
            let chained = matches!(
                &resolved.provider,
                ProviderIdentity::Known(known) if OPENAI_CHAIN.contains(known)
            );
            let stored = stored_provider(
                litellm_model,
                custom_llm_provider,
                &resolved.provider,
                resolved.model,
            );
            (stored, chained, resolved.api_key, resolved.api_base)
        }
        // The Mantle endpoint is an input betterlite does not build, so only its missing adapter refuses the call.
        Err(ResolutionError::DefaultsA {
            source: DefaultsAError::MissingMantleEndpoint,
        }) => {
            let model = litellm_model.to_owned();
            (Provider::Unsupported { model }, false, None, None)
        }
        Err(error) => return Err(error),
    };
    Ok(Resolved {
        provider,
        openai_chain,
        api_key: dynamic_key.or_else(|| params.api_key.clone()),
        api_base: dynamic_base.or_else(|| params.api_base.clone()),
    })
}

// main.py dispatches on the provider get_llm_provider returns, so the azure_ai and ai21 renames keep the slug they resolved to
fn stored_provider(
    litellm_model: &str,
    custom_llm_provider: Option<&str>,
    provider: &ProviderIdentity,
    model: String,
) -> Provider {
    if *provider == ProviderIdentity::Known(ProviderId::Openai) {
        return Provider::OpenAi { model };
    }
    let declared = custom_llm_provider
        .filter(|name| !name.is_empty())
        .or_else(|| litellm_model.split_once('/').map(|(prefix, _)| prefix));
    let renamed = MODEL_SET_RENAMES.iter().any(|(from, to)| {
        declared == Some(<&str>::from(*from)) && *provider == ProviderIdentity::Known(*to)
    });
    let stored = if renamed {
        format!("{}/{model}", provider.slug())
    } else {
        litellm_model.to_owned()
    };
    Provider::Unsupported { model: stored }
}
