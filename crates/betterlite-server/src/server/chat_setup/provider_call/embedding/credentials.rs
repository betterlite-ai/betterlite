use std::borrow::Cow;
use std::sync::Arc;

use betterlite_bedrock::aws_endpoints::region::non_llm_region_name;
use betterlite_bedrock::aws_endpoints::runtime::{
    BedrockEndpointType, RuntimeEndpointInput, runtime_endpoint,
};
use betterlite_config::sections::azure_credentials::{self, DeploymentSettings};
use betterlite_config::sections::bedrock_settings::{self, AwsSettings};
use betterlite_config::sections::foundry_credentials::API_KEY_VAR;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingError;
use betterlite_provider::foundry_dispatch::credentials::embedding_token;
use betterlite_provider::provider::embedding::{Adapter, internal};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;
use url::Url;

use crate::api::ocr_wiring::azure::Sources;
use crate::server::chat_setup::legacy_providers::Configured;
use crate::state::ServerState;

#[derive(Default)]
pub(crate) struct Credentials {
    pub(crate) aws: AwsSettings,
    endpoint: Option<String>,
    azure: Option<DeploymentSettings>,
}

impl Credentials {
    pub(crate) fn at(
        index: usize,
        aws: &bedrock_settings::Settings,
        azure: &azure_credentials::Settings,
    ) -> Option<Self> {
        let target = aws.embedding_targets.get(index)?;
        let mut selected = aws.deployments.get(index)?.clone();
        selected.region_name.clone_from(&target.region);
        Some(Self {
            aws: selected,
            endpoint: target.endpoint.clone(),
            azure: Some(azure.deployments.get(index)?.clone()),
        })
    }

    pub(crate) async fn apply(
        &self,
        server: &Arc<ServerState>,
        adapter: &Adapter,
        configured: Configured,
        row: &mut ChatDeployment,
    ) -> Result<Cow<'_, AwsSettings>, EmbeddingError> {
        let live = &server.shared.live_secrets;
        let mut settings = Cow::Borrowed(&self.aws);
        match adapter {
            Adapter::Foundry => {
                // Model resolution may already have filled the key from the startup environment.
                if !configured.key {
                    row.api_key = Some(foundry_key(server, self.azure.as_ref()).await?);
                }
            }
            Adapter::Bedrock | Adapter::Sagemaker => {
                let region = match &self.aws.region_name {
                    Some(explicit) => explicit,
                    None => settings
                        .to_mut()
                        .region_name
                        .insert(live_region(live).await?),
                };
                if matches!(adapter, Adapter::Bedrock) {
                    let endpoint = live
                        .secret_str("AWS_BEDROCK_RUNTIME_ENDPOINT")
                        .await
                        .map_err(internal)?;
                    row.api_base = runtime_endpoint(RuntimeEndpointInput {
                        api_base: configured.base.then_some(row.api_base.as_str()),
                        configured_endpoint: self.endpoint.as_deref(),
                        environment_endpoint: endpoint.as_ref().map(ExposeSecret::expose_secret),
                        region,
                        endpoint_type: BedrockEndpointType::Runtime,
                    })
                    .endpoint_url;
                    // The adapter would treat an explicitly empty URL as permission to use its startup endpoint.
                    Url::parse(&row.api_base).map_err(internal)?;
                }
            }
            Adapter::HuggingFace => {}
        }
        Ok(settings)
    }
}
async fn live_region(live: &LiveSecrets) -> Result<String, EmbeddingError> {
    let name = live.secret_str("AWS_REGION_NAME").await.map_err(internal)?;
    let standard = live.secret_str("AWS_REGION").await.map_err(internal)?;
    non_llm_region_name(
        None,
        name.as_ref().map(ExposeSecret::expose_secret),
        standard.as_ref().map(ExposeSecret::expose_secret),
    )
    .map_err(internal)
}

async fn foundry_key(
    server: &Arc<ServerState>,
    azure: Option<&DeploymentSettings>,
) -> Result<SecretString, EmbeddingError> {
    let globals = &server.azure_runtime.composition.globals;
    if let Some(key) = &globals.api_key
        && !key.expose_secret().is_empty()
    {
        return Ok(key.clone());
    }
    let live = &server.shared.live_secrets;
    if let Some(key) = live.secret_str(API_KEY_VAR).await.map_err(internal)? {
        return Ok(key);
    }
    let params = azure.ok_or(EmbeddingError::MissingApiKey)?.clone();
    let production = Sources {
        server: Arc::clone(server),
        environment: live.environment.lock().await.clone(),
    };
    let azure_settings = &server.config.sections.azure_credentials;
    let refresh_enabled = azure_settings.enable_azure_ad_token_refresh;
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let injected = production.server.azure_runtime.sources.as_deref();
        embedding_token(&params, refresh_enabled, injected.unwrap_or(&production))
    });
    let joined = tasks.join_next().await;
    let result = joined
        .ok_or(EmbeddingError::MissingApiKey)?
        .map_err(internal)?;
    // The provider failure can echo the client secret even in its Debug output.
    result.ok().flatten().ok_or(EmbeddingError::MissingApiKey)
}
