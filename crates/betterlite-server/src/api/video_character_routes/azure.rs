use std::{collections::BTreeMap, sync::Arc};

use betterlite_azure::credentials::source::CallableTokenProvider;
use betterlite_azure::resource_urls::{ResourceAuth, validate_environment};
use betterlite_config::sections::azure_credentials::DeploymentSettings;
use betterlite_config::types::{Config, LiteLlmParams};
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_http::interactions::base::RequestHeaders;
use betterlite_models::decisions::{Extra, Json};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use secrecy::{ExposeSecret as _, SecretString};

use super::{sdk::invalid, transport::failed};
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};
use crate::state::ServerState;

mod tests;

type Environment = BTreeMap<String, String>;

pub(super) struct Prepared {
    pub(super) headers: RequestHeaders,
    pub(super) api_base: Option<SecretString>,
}

pub(super) async fn prepare(
    server: &ServerState,
    index: Option<usize>,
    deployment: Option<&LiteLlmParams>,
    extra: &Extra,
) -> Result<Prepared, VideoRouterError> {
    let key = deployment.and_then(|row| row.api_key.as_ref());
    let headers = headers(server, index, key, extra).await?;
    let settings = &server.config.sections.resource_sdk_settings;
    let declared = deployment.and_then(|row| row.api_base.as_deref());
    let bases = [declared, settings.api_base.as_deref()];
    let api_base = if let Some(base) = bases.into_iter().flatten().find(|text| !text.is_empty()) {
        Some(SecretString::from(base))
    } else {
        server
            .shared
            .live_secrets
            .secret_str("AZURE_API_BASE")
            .await
            .map_err(|error| failed(server, "azure", error))?
    };
    Ok(Prepared { headers, api_base })
}

async fn api_key(
    server: &ServerState,
    deployment: Option<&SecretString>,
    extra: &Extra,
) -> Result<Option<SecretString>, VideoRouterError> {
    let request = match extra.get("api_key") {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(_) | None => None,
    };
    let settings = &server.config.sections.resource_sdk_settings;
    let tiers = [
        deployment,
        settings.api_key.as_ref(),
        settings.azure_key.as_ref(),
    ];
    let configured = tiers.into_iter().flatten().map(SecretString::expose_secret);
    if let Some(value) = request
        .into_iter()
        .chain(configured)
        .find(|text| !text.is_empty())
    {
        return Ok(Some(SecretString::from(value)));
    }
    server
        .shared
        .live_secrets
        .first_str(&["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"])
        .await
        .map_err(|error| failed(server, "azure", error))
}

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

// The credential section fills missing tokens at load, so only the document records their origin.
fn declares_token(config: &Config, index: usize) -> bool {
    let Some(ConfigValue::List(rows)) = config.document.values.get("model_list") else {
        return false;
    };
    let Some(ConfigValue::Object(row)) = rows.get(index) else {
        return false;
    };
    let Some(ConfigValue::Object(params)) = row.get("litellm_params") else {
        return false;
    };
    matches!(params.get("azure_ad_token"), Some(ConfigValue::Text(text)) if !text.is_empty())
}

async fn headers(
    server: &ServerState,
    index: Option<usize>,
    key: Option<&SecretString>,
    extra: &Extra,
) -> Result<RequestHeaders, VideoRouterError> {
    let sections = &server.config.sections;
    let fields = transcode(extra).map_err(|error| invalid(&error.to_string()))?;
    let params =
        EntraParams::from_mapping(Some(&fields)).map_err(|error| invalid(&error.to_string()))?;
    let row = index.and_then(|slot| sections.azure_credentials.deployments.get(slot));
    let shared = &server.shared;
    let defaults = row.map(|deployment| variables(deployment, &Environment::new()));
    let mut credentials =
        params.deployment_settings(defaults.as_ref().unwrap_or(&shared.environment));
    if index.is_none_or(|slot| !declares_token(&server.config, slot)) {
        credentials.azure_ad_token = params.azure_ad_token;
    }
    let selected = api_key(server, key, extra).await?;
    let token = credentials.azure_ad_token.as_ref();
    if selected.is_none() && token.is_none_or(|value| value.expose_secret().is_empty()) {
        credentials.azure_ad_token = shared
            .live_secrets
            .secret_str("AZURE_AD_TOKEN")
            .await
            .map_err(|error| failed(server, "azure", error))?;
    }
    let auth = ResourceAuth {
        headers: BTreeMap::new(),
        fallback_api_key: None,
        credentials: &credentials,
        refresh_enabled: sections.azure_credentials.enable_azure_ad_token_refresh,
        provider: provider(&credentials, &shared.environment)
            .map(|source| -> Arc<dyn CallableTokenProvider> { Arc::new(source) }),
        sources: &NoSources,
    };
    let validated = validate_environment(auth, selected.as_ref())
        .map_err(|error| failed(server, "azure", error))?;
    Ok(validated
        .into_iter()
        .map(|(name, value)| (name, SecretString::from(value)))
        .collect())
}

fn provider(row: &DeploymentSettings, env: &Environment) -> Option<EntraTokens> {
    row.client_id.as_ref()?;
    if (row.tenant_id.is_some() && row.client_secret.is_some())
        || (row.azure_username.is_some() && row.azure_password.is_some())
    {
        let environment = variables(row, env);
        let tokens = ProductionAzureTokens { environment };
        return Some(EntraTokens {
            tokens,
            scope: row.azure_scope.clone(),
        });
    }
    None
}
