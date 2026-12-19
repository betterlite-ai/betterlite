use betterlite_core::api::responses_compact_http::service as compact_http;
use betterlite_core::api::responses_compact_http::service::SharedSession as CompactSharedSession;
use betterlite_core::api::responses_provider_selection::provider_config::{
    ConfigLookup, NativeConfig,
};
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::responses_write_http::service as write_http;
use betterlite_core::api::responses_write_http::service::SharedSession as WriteSharedSession;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service as read_http;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::{LogRecord, LogSink};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel, resolve,
};
use betterlite_openai::credentials::LiteLlmGlobals;

use super::session::LifecycleCore;

// The pooled client the read executor asks for; a Python session has no shared aiohttp session.
pub(crate) struct ReadSource<'core>(pub(crate) &'core LifecycleCore);

impl read_http::ClientSource for ReadSource<'_> {
    type Client = ProxiedClient;

    #[cfg_attr(test, mutants::skip)]
    fn client(&self, ssl_verify: Option<bool>) -> Result<ProxiedClient, ClientError> {
        self.0.proxied_client(ssl_verify)
    }
}

impl write_http::ClientSource for LifecycleCore {
    type Client = ProxiedClient;

    #[cfg_attr(test, mutants::skip)]
    fn client(
        &self,
        ssl_verify: Option<bool>,
        _shared_session: Option<WriteSharedSession>,
    ) -> Result<ProxiedClient, ClientError> {
        self.proxied_client(ssl_verify)
    }
}

impl compact_http::ClientSource for LifecycleCore {
    type Client = ProxiedClient;

    #[cfg_attr(test, mutants::skip)]
    fn client(
        &self,
        ssl_verify: Option<bool>,
        _shared_session: Option<CompactSharedSession>,
    ) -> Result<ProxiedClient, ClientError> {
        self.proxied_client(ssl_verify)
    }
}

// The module-level credentials a call reads at call time.
#[cfg_attr(test, mutants::skip)]
pub(super) fn llm_globals(core: &LifecycleCore) -> LiteLlmGlobals {
    LiteLlmGlobals {
        api_base: core.globals.api_base.clone(),
        api_key: core.globals.api_key.clone(),
        openai_key: core.openai_key.clone(),
        organization: core.credentials.organization.clone(),
    }
}

// LiteLLM's OpenAI branch reads litellm.api_key and litellm.api_base after the call's own values.
#[cfg_attr(test, mutants::skip)]
fn resolve_with_globals(
    core: &LifecycleCore,
    request: &ResolutionRequest<'_>,
) -> Result<ResolvedModel, ResolutionError> {
    let mut resolved = resolve(
        request,
        &ResolutionContext {
            catalog: &core.catalog,
            known_model_names: &core.known_model_names,
            custom_providers: &core.custom_providers,
            environment: &core.environment,
            registry: core.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: core.globals.clone(),
        },
    )?;
    if matches!(
        resolved.provider,
        ProviderIdentity::Known(ProviderId::Openai)
    ) {
        if request.api_key.is_none() && resolved.api_key.is_none() {
            resolved.api_key.clone_from(&core.globals.api_key);
        }
        if request.api_base.is_none() && resolved.api_base.is_none() {
            resolved.api_base.clone_from(&core.globals.api_base);
        }
    }
    Ok(resolved)
}

impl ModelResolver for LifecycleCore {
    #[cfg_attr(test, mutants::skip)]
    fn resolve_model(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        resolve_with_globals(self, request)
    }
}

impl ConfigLookup for LifecycleCore {
    #[cfg_attr(test, mutants::skip)]
    fn responses_api_config(
        &self,
        _model: &str,
        provider: &str,
        _api_base: Option<&str>,
    ) -> Option<NativeConfig> {
        (provider == "openai").then_some(NativeConfig {
            encrypted_agent_messages: true,
        })
    }
}

// The session logger: a Python call writes no pre- or post-call record.
pub(crate) struct SilentSink;

impl LogSink for SilentSink {
    fn emit(&self, _record: LogRecord) {}
}
