use std::{borrow::Cow, sync::Arc};

use crate::redis_cloud_auth::{azure_http::AzureHttp, azure_runtime::ProductionClock};
use crate::state::azure_runtime::{EmbeddingGrants, EmbeddingSources};
use axum::http::HeaderMap;
use betterlite_azure::credentials::selection::{AzureCredentialRequest, get_azure_ad_token};
use betterlite_bedrock::aws_endpoints::region::non_llm_region_name;
use betterlite_bedrock::aws_endpoints::runtime::{
    BedrockEndpointType, RuntimeEndpointInput, runtime_endpoint,
};
use betterlite_config::sections::azure_credentials::{self, DeploymentSettings};
use betterlite_config::sections::bedrock_settings::{self, AwsSettings};
use betterlite_config::sections::foundry_credentials::API_KEY_VAR;
use betterlite_config::types::LiteLlmParams;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingError as Error;
use betterlite_provider::provider::embedding::{Adapter, internal};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::{runtime::Handle, time::timeout};
use url::Url;

use crate::api::ocr_wiring::azure::Sources;
use crate::server::chat_setup::legacy_providers::Configured;
use crate::state::ServerState;

#[derive(Default)]
pub(crate) struct Credentials {
    pub(crate) aws: AwsSettings,
    endpoint: Option<String>,
    base: Option<String>,
    azure: Option<DeploymentSettings>,
}

impl Credentials {
    pub(crate) fn at(
        index: usize,
        aws: &bedrock_settings::Settings,
        azure: &azure_credentials::Settings,
        params: &LiteLlmParams,
    ) -> Option<Self> {
        let target = aws.embedding_targets.get(index)?;
        let mut selected = aws.deployments.get(index)?.clone();
        selected.region_name.clone_from(&target.region);
        let mut identity = azure.deployments.get(index)?.clone();
        if !azure.explicit_token_rows.contains(&index) {
            identity.azure_ad_token = None;
        }
        Some(Self {
            base: params.api_base.clone(),
            aws: selected,
            endpoint: target.endpoint.clone(),
            azure: Some(identity),
        })
    }

    pub(crate) async fn apply(
        &self,
        server: &Arc<ServerState>,
        adapter: &Adapter,
        configured: Configured,
        row: &mut ChatDeployment,
    ) -> Result<Cow<'_, AwsSettings>, Error> {
        let live = &server.shared.live_secrets;
        let mut settings = Cow::Borrowed(&self.aws);
        match adapter {
            Adapter::Foundry if !configured.key => {
                let params = self.azure.clone().ok_or(Error::MissingApiKey)?;
                let result = timeout(row.timeout, foundry_key(server, params)).await;
                row.api_key = Some(result.map_err(|_elapsed| refused(408))??);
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
                    row.api_base = self.bedrock_base(live, region).await?;
                }
            }
            Adapter::Foundry | Adapter::HuggingFace => {}
        }
        Ok(settings)
    }

    async fn bedrock_base(&self, live: &LiveSecrets, region: &str) -> Result<String, Error> {
        let read = live.secret_str("AWS_BEDROCK_RUNTIME_ENDPOINT");
        let endpoint = read.await.map_err(internal)?;
        let url = runtime_endpoint(RuntimeEndpointInput {
            api_base: self.base.as_deref(),
            configured_endpoint: self.endpoint.as_deref(),
            environment_endpoint: endpoint.as_ref().map(ExposeSecret::expose_secret),
            region,
            endpoint_type: BedrockEndpointType::Runtime,
        })
        .endpoint_url;
        // The adapter would treat an explicitly empty URL as permission to use its startup endpoint.
        Url::parse(&url).map_err(internal)?;
        Ok(url)
    }
}

async fn live_region(live: &LiveSecrets) -> Result<String, Error> {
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
    mut params: DeploymentSettings,
) -> Result<SecretString, Error> {
    let runtime = &server.azure_runtime;
    if let Some(key) = &runtime.composition.globals.api_key
        && !key.expose_secret().is_empty()
    {
        return Ok(key.clone());
    }
    let capacity = Arc::clone(&runtime.capacity);
    let permit = capacity.acquire_owned().await.map_err(internal)?;
    let shared = runtime
        .grants
        .get_or_try_init(|| async {
            let http = AzureHttp {
                runtime: Handle::current(),
                client: server.shared.client.clone(),
            };
            EmbeddingGrants::new(server, Arc::new(http), Arc::new(ProductionClock)).map(Arc::new)
        })
        .await
        .map_err(internal)?;
    let grants = Arc::clone(shared);
    let resolver = Sources {
        server: Arc::clone(server),
        environment: server.shared.live_secrets.environment.lock().await.clone(),
    };
    let task = server.shared.http.tracker.spawn_blocking(move || {
        // A timeout drops the awaiting request while the grant can still be running.
        let _permit = permit;
        let production = EmbeddingSources { resolver, grants };
        let state = &production.resolver.server;
        let lookup = &state.shared.live_secrets.lookup;
        let read = |name| {
            lookup
                .get_secret_str(&production.resolver.environment, name, None)
                .map(|value| value.filter(|text| !text.expose_secret().is_empty()))
                .map_err(internal)
        };
        if let Some(key) = read(API_KEY_VAR)? {
            return Ok(key);
        }
        if params.azure_ad_token.is_none() {
            params.azure_ad_token = read("AZURE_AD_TOKEN")?;
        }
        let injected = state.azure_runtime.sources.as_deref();
        let settings = &state.config.sections.azure_credentials;
        get_azure_ad_token(&AzureCredentialRequest {
            params: &params,
            provider: None,
            sources: injected.unwrap_or(&production),
            refresh_enabled: settings.enable_azure_ad_token_refresh,
        })
        .map_err(|error| error.status().map_or(Error::MissingApiKey, refused))?
        .filter(|key| !key.expose_secret().is_empty())
        .ok_or(Error::MissingApiKey)
    });
    task.await.map_err(internal)?
}

fn refused(status: u16) -> Error {
    Error::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    }
}
