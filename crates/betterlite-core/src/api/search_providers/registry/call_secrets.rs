use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_openai::perplexity_search::PERPLEXITY_CREDENTIAL;
use betterlite_openai::search::credentials::ServerCredential;
use betterlite_openai::search::credentials::live::{
    CallCredential, CredentialReadError, read_name,
};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use strum::IntoEnumIterator as _;

use super::names::SearchProviderName;
use crate::api::search_providers::dataforseo::{self, LOGIN_VARIABLE, PASSWORD_VARIABLE};
use crate::api::search_providers::fastcrw::FASTCRW_CREDENTIAL;
use crate::api::search_providers::firecrawl::FIRECRAWL_CREDENTIAL;
use crate::api::search_providers::google_pse::{self, ENGINE_ID_VAR};
use crate::api::search_providers::tavily::TAVILY_CREDENTIAL;
use crate::api::search_providers::you_com::YOU_COM_CREDENTIAL;
use crate::api::search_providers::{
    apiserpent, brave, duckduckgo, exa_ai, linkup, nimble, parallel_ai, searchapi, searxng, serper,
    tinyfish,
};

mod tests;

// the search names one call read through the secret manager; every other name stays the startup environment's
pub struct CallSecrets<'env> {
    answers: BTreeMap<String, String>,
    environment: &'env dyn EnvironmentLookup,
}

impl<'env> CallSecrets<'env> {
    // get_secret_str for each name the provider's chain reaches, in LiteLLM's order, before its config is built
    pub async fn read(
        provider: &str,
        call: &CallCredential<'_>,
        secrets: &LiveSecrets,
        environment: &'env dyn EnvironmentLookup,
    ) -> Result<Self, CredentialReadError> {
        let mut answers = BTreeMap::new();
        // an unmapped name reads nothing: search_config answers None for it and the call ends Unsupported
        if let Ok(name) = SearchProviderName::from_str(provider) {
            read_provider(name, call, secrets, &mut answers).await?;
        }
        Ok(Self {
            answers,
            environment,
        })
    }
}

impl EnvironmentLookup for CallSecrets<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        if search_names().any(|search_name| search_name == name) {
            return self.answers.get(name).cloned();
        }
        self.environment.lookup(name)
    }
}

async fn read_provider(
    name: SearchProviderName,
    call: &CallCredential<'_>,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), CredentialReadError> {
    let credential = server_credential(name);
    if name == SearchProviderName::DataForSeo {
        return read_login_pair(credential, call, secrets, answers).await;
    }
    let server_key = credential.read_key(call, secrets, answers).await?;
    if let Some(base) = credential.base_read(call, server_key) {
        read_name(secrets, base, answers).await?;
    }
    let caller_key = call
        .api_key
        .is_some_and(|key| !key.expose_secret().is_empty());
    // asearch passes no search_engine_id, so validate_environment reads the engine id on every call that has a key
    if name == SearchProviderName::GooglePse && (server_key || caller_key) {
        read_name(secrets, ENGINE_ID_VAR, answers).await?;
    }
    Ok(())
}

// validate_environment reads both login names before it looks at api_key, and a caller login:password skips the trust check
async fn read_login_pair(
    credential: ServerCredential,
    call: &CallCredential<'_>,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), CredentialReadError> {
    let login = read_name(secrets, LOGIN_VARIABLE, answers).await?;
    let password = read_name(secrets, PASSWORD_VARIABLE, answers).await?;
    let caller_pair = call
        .api_key
        .is_some_and(|key| key.expose_secret().contains(':'));
    if let Some(base) = credential.base_read(call, login && password && !caller_pair) {
        read_name(secrets, base, answers).await?;
    }
    Ok(())
}

// the credential each provider's config resolves its key and base through
const fn server_credential(name: SearchProviderName) -> ServerCredential {
    match name {
        SearchProviderName::Perplexity => PERPLEXITY_CREDENTIAL,
        SearchProviderName::Tavily => TAVILY_CREDENTIAL,
        SearchProviderName::ParallelAi => parallel_ai::CREDENTIAL,
        SearchProviderName::ExaAi => exa_ai::CREDENTIAL,
        SearchProviderName::Brave => brave::CREDENTIAL,
        SearchProviderName::GooglePse => google_pse::CREDENTIAL,
        SearchProviderName::DataForSeo => dataforseo::CREDENTIAL,
        SearchProviderName::Firecrawl => FIRECRAWL_CREDENTIAL,
        SearchProviderName::Fastcrw => FASTCRW_CREDENTIAL,
        SearchProviderName::Searxng => searxng::CREDENTIAL,
        SearchProviderName::Linkup => linkup::CREDENTIAL,
        SearchProviderName::DuckDuckGo => duckduckgo::CREDENTIAL,
        SearchProviderName::SearchApi => searchapi::CREDENTIAL,
        SearchProviderName::Serper => serper::CREDENTIAL,
        SearchProviderName::YouCom => YOU_COM_CREDENTIAL,
        SearchProviderName::Apiserpent => apiserpent::CREDENTIAL,
        SearchProviderName::Tinyfish => tinyfish::CREDENTIAL,
        SearchProviderName::Nimble => nimble::NIMBLE_CREDENTIAL,
    }
}

// every name a provider's reads can ask for, so a call answers them only from what it read
fn search_names() -> impl Iterator<Item = &'static str> {
    SearchProviderName::iter()
        .map(server_credential)
        .flat_map(|credential| {
            credential
                .key_vars
                .iter()
                .copied()
                .chain(credential.base_var)
        })
        .chain([PASSWORD_VARIABLE, ENGINE_ID_VAR])
}
