use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_azure::credentials::selection::{
    AzureCredentialRequest, AzureTokenError, get_azure_ad_token,
};
use betterlite_azure::credentials::source::CredentialSources;
use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_core::api::realtime_connect::{
    AzureAdTokenRequest, RealtimeConnectDispatch, RealtimeConnectError,
};
use betterlite_core::api::realtime_connection_plan::RealtimeProbeError;
use betterlite_core::api::realtime_connection_plan::azure::AzureAdTokens;
use betterlite_core::api::realtime_connection_plan::vertex::VertexTokenSource;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::Object as PromptsObject;
use secrecy::SecretString;

use super::RealtimeConfigs;

// B1011's production dispatch: the config port B10214 builds, the Vertex token source its token impl answers, and the CredentialSources B1125 hands over
pub struct ProviderRealtimeDispatch<Configs, Sources> {
    configs: Arc<Configs>,
    tokens: Arc<VertexTokenSource>,
    sources: Sources,
    environment: BTreeMap<String, String>,
    refresh_enabled: bool,
}

impl<Configs, Sources> ProviderRealtimeDispatch<Configs, Sources>
where
    Sources: CredentialSources + Send + Sync,
{
    #[must_use]
    pub const fn new(
        configs: Arc<Configs>,
        tokens: Arc<VertexTokenSource>,
        sources: Sources,
        environment: BTreeMap<String, String>,
        refresh_enabled: bool,
    ) -> Self {
        Self {
            configs,
            tokens,
            sources,
            environment,
            refresh_enabled,
        }
    }

    // get_azure_ad_token over the request's Entra fields and the configured sources; a refresh is off unless the caller enabled it
    fn resolve(&self, params: &EntraParams) -> Result<Option<SecretString>, AzureTokenError> {
        let settings = params.deployment_settings(&self.environment);
        get_azure_ad_token(&AzureCredentialRequest {
            params: &settings,
            refresh_enabled: self.refresh_enabled,
            provider: None,
            sources: &self.sources,
        })
    }
}

impl<Configs, Sources> RealtimeConnectDispatch for ProviderRealtimeDispatch<Configs, Sources>
where
    Configs: RealtimeConfigs,
    Sources: CredentialSources + Send + Sync,
{
    type Error = VertexTokenError;
    type ProviderConfig = Configs::Config;

    fn provider_config(
        &self,
        tag: RealtimeConfigTag,
    ) -> Result<Arc<Self::ProviderConfig>, RealtimeConnectError<Self::Error>> {
        Ok(self.configs.provider_config(tag))
    }

    fn vertex_access_tokens(
        &self,
    ) -> Result<Arc<VertexTokenSource>, RealtimeConnectError<Self::Error>> {
        Ok(Arc::clone(&self.tokens))
    }

    fn azure_ad_token(
        &self,
        request: AzureAdTokenRequest<'_>,
    ) -> Result<Option<SecretString>, RealtimeConnectError<Self::Error>> {
        // B1011 hands the named token separately; every other Entra field comes from the request's params
        let params = EntraParams {
            azure_ad_token: request.azure_ad_token.cloned(),
            tenant_id: request.params.tenant_id.clone(),
            client_id: request.params.client_id.clone(),
            client_secret: request.params.client_secret.clone(),
            azure_scope: request.params.azure_scope.clone(),
            azure_username: request.params.azure_username.clone(),
            azure_password: request.params.azure_password.clone(),
        };
        self.resolve(&params).map_err(|error| {
            RealtimeConnectError::Token(VertexTokenError {
                message: error.to_string(),
            })
        })
    }
}

// B8540's health probe and the session resolve Azure AD tokens through the same call
impl<Configs, Sources> AzureAdTokens for ProviderRealtimeDispatch<Configs, Sources>
where
    Configs: RealtimeConfigs,
    Sources: CredentialSources + Send + Sync,
{
    fn token(&self, params: &JsonObject) -> Result<Option<SecretString>, RealtimeProbeError> {
        let mapping = prompts_mapping(params)?;
        let entra = EntraParams::from_mapping(Some(&mapping)).map_err(|error| {
            RealtimeProbeError::Token {
                message: error.to_string(),
            }
        })?;
        self.resolve(&entra)
            .map_err(|error| RealtimeProbeError::Token {
                message: error.to_string(),
            })
    }
}

// the merged deployment parameters in the shape EntraParams reads
fn prompts_mapping(params: &JsonObject) -> Result<PromptsObject, RealtimeProbeError> {
    let value = serde_json::to_value(params).map_err(|error| RealtimeProbeError::Token {
        message: error.to_string(),
    })?;
    serde_json::from_value(value).map_err(|error| RealtimeProbeError::Token {
        message: error.to_string(),
    })
}
