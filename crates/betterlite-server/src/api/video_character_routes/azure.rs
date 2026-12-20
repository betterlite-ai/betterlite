use std::{collections::BTreeMap, sync::Arc};

use betterlite_azure::credentials::source::{CallableTokenProvider, ProviderFailure, TokenReply};
use betterlite_azure::resource_urls::{ResourceAuth, video_validate_environment};
use betterlite_config::sections::azure_credentials::DeploymentSettings;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_http::interactions::base::RequestHeaders;
use betterlite_models::decisions::{Extra, Json};
use betterlite_secret_managers::secret_lookup::ports::AzureOidcTokens as _;
use secrecy::{ExposeSecret as _, SecretString};

use super::{sdk::invalid, transport::failed};
use crate::shared_ports::secrets::azure::ProductionAzureTokens;
use crate::state::ServerState;

mod tests;

type Environment = BTreeMap<String, String>;

fn variables(row: &DeploymentSettings, env: &Environment) -> Environment {
    let reveal = |key: &SecretString| key.expose_secret().to_owned();
    let mut resolved = env.clone();
    let secret = row.client_secret.as_ref().map(reveal);
    let credential = Some("DefaultAzureCredential".to_owned());
    for (name, value) in [
        ("AZURE_CREDENTIAL", credential),
        ("AZURE_AD_TOKEN", row.azure_ad_token.as_ref().map(reveal)),
        ("AZURE_SCOPE", Some(row.azure_scope.clone())),
        ("AZURE_CLIENT_ID", row.client_id.clone()),
        ("AZURE_TENANT_ID", row.tenant_id.clone()),
        ("AZURE_CLIENT_SECRET", secret),
        ("AZURE_USERNAME", row.azure_username.clone()),
        ("AZURE_PASSWORD", row.azure_password.as_ref().map(reveal)),
    ] {
        if let Some(text) = value {
            resolved.insert(name.to_owned(), text);
        }
    }
    resolved
}

struct Entra(ProductionAzureTokens, String);

impl CallableTokenProvider for Entra {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        match self.0.token(&self.1) {
            Ok(Some(token)) => Ok(TokenReply::Text(token)),
            Ok(None) | Err(_) => Err(ProviderFailure {
                class: "ClientAuthenticationError".to_owned(),
                message: "Azure token unavailable".to_owned(),
            }),
        }
    }
}

pub(super) fn headers(
    server: &ServerState,
    index: Option<usize>,
    key: Option<&SecretString>,
    extra: &Extra,
) -> Result<RequestHeaders, VideoRouterError> {
    let sections = &server.config.sections;
    let settings = &sections.resource_sdk_settings;
    let fields = transcode(extra).map_err(|error| invalid(&error.to_string()))?;
    let params =
        EntraParams::from_mapping(Some(&fields)).map_err(|error| invalid(&error.to_string()))?;
    let row = index.and_then(|slot| sections.azure_credentials.deployments.get(slot));
    let env = &server.shared.environment;
    let defaults = row.map(|deployment| variables(deployment, &Environment::new()));
    let mut credentials = params.deployment_settings(defaults.as_ref().unwrap_or(env));
    let token = credentials.azure_ad_token;
    credentials.azure_ad_token = token.or_else(|| settings.azure_ad_token.clone());
    let mut request_key = match extra.get("api_key") {
        Some(Json::Text(text)) => Some(SecretString::from(text.clone())),
        Some(_) | None => None,
    };
    let auth = ResourceAuth {
        headers: BTreeMap::new(),
        fallback_api_key: settings
            .api_key
            .as_ref()
            .or(settings.azure_key.as_ref())
            .or(settings.azure_openai_api_key.as_ref())
            .or(settings.azure_api_key.as_ref()),
        credentials: &credentials,
        refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
        provider: provider(&credentials, env)
            .map(|source| -> Arc<dyn CallableTokenProvider> { Arc::new(source) }),
        sources: &NoSources,
    };
    let validated = video_validate_environment(auth, key, &mut request_key)
        .map_err(|error| failed(server, "azure", error))?;
    Ok(validated
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect())
}

fn provider(row: &DeploymentSettings, env: &Environment) -> Option<Entra> {
    row.client_id.as_ref()?;
    if (row.tenant_id.is_some() && row.client_secret.is_some())
        || (row.azure_username.is_some() && row.azure_password.is_some())
    {
        let environment = variables(row, env);
        let source = ProductionAzureTokens { environment };
        return Some(Entra(source, row.azure_scope.clone()));
    }
    None
}
