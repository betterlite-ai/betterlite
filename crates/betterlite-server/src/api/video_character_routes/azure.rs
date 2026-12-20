use std::collections::BTreeMap;
use std::sync::Arc;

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

use super::sdk::invalid;
use crate::shared_ports::secrets::azure::ProductionAzureTokens;
use crate::state::ServerState;

mod tests;

fn variables(row: &DeploymentSettings) -> BTreeMap<String, String> {
    let reveal = |key: &SecretString| key.expose_secret().to_owned();
    [
        ("AZURE_AD_TOKEN", row.azure_ad_token.as_ref().map(reveal)),
        ("AZURE_SCOPE", Some(row.azure_scope.clone())),
        ("AZURE_CLIENT_ID", row.client_id.clone()),
        ("AZURE_TENANT_ID", row.tenant_id.clone()),
        (
            "AZURE_CLIENT_SECRET",
            row.client_secret.as_ref().map(reveal),
        ),
        ("AZURE_USERNAME", row.azure_username.clone()),
        ("AZURE_PASSWORD", row.azure_password.as_ref().map(reveal)),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_owned(), value?)))
    .collect()
}

struct Entra<'call>(&'call DeploymentSettings);

impl CallableTokenProvider for Entra<'_> {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        let mut environment = variables(self.0);
        environment.insert(
            "AZURE_CREDENTIAL".to_owned(),
            "DefaultAzureCredential".to_owned(),
        );
        let source = ProductionAzureTokens { environment };
        match source.token(&self.0.azure_scope) {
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
    let defaults = row.map(variables);
    let mut credentials =
        params.deployment_settings(defaults.as_ref().unwrap_or(&server.shared.environment));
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
        provider: provider(&credentials),
        sources: &NoSources,
    };
    let validated = video_validate_environment(auth, key, &mut request_key)
        .map_err(|error| invalid(&error.to_string()))?;
    Ok(validated
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect())
}

fn provider(row: &DeploymentSettings) -> Option<Arc<dyn CallableTokenProvider + '_>> {
    row.client_id.as_ref()?;
    if (row.tenant_id.is_some() && row.client_secret.is_some())
        || (row.azure_username.is_some() && row.azure_password.is_some())
    {
        return Some(Arc::new(Entra(row)));
    }
    None
}
