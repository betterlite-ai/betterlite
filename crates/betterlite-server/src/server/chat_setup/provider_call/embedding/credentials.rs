use std::{borrow::Cow, io, sync::Arc, time::Duration};

use crate::api::ocr_wiring::azure::Sources;
use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler};
use crate::state::ServerState as Server;
use crate::state::azure_runtime::{EmbeddingGrants, EmbeddingSources, Sdk};
use axum::http::HeaderMap;
use betterlite_azure::azure_arc_identity::{MetadataRequest, MetadataResponse};
use betterlite_azure::azure_certificate::{assertion::RandomIds, credential::StdFiles};
use betterlite_azure::azure_client_secret::SecretSnapshot;
use betterlite_azure::azure_managed_identity::imds::ImdsTransport;
use betterlite_azure::azure_managed_identity::runtime::{FsTokenFiles, Scheduler};
use betterlite_azure::azure_urls::AuthEnvironment;
use betterlite_azure::credentials::selection::{AzureCredentialRequest, get_azure_ad_token};
use betterlite_bedrock::aws_endpoints::region::non_llm_region_name;
use betterlite_bedrock::aws_endpoints::runtime::{self, BedrockEndpointType, RuntimeEndpointInput};
use betterlite_config::sections::azure_credentials::DeploymentSettings as Row;
use betterlite_config::sections::azure_credentials::Settings as Azure;
use betterlite_config::sections::bedrock_settings::{AwsSettings, Settings as Aws};
use betterlite_config::sections::foundry_credentials::API_KEY_VAR;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::embedding::EmbeddingError as Error;
use betterlite_provider::provider::embedding::{Adapter, internal};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::time::{Instant, sleep, timeout_at};
use url::Url;

#[derive(Default)]
pub(crate) struct Credentials {
    pub(crate) aws: AwsSettings,
    endpoint: Option<String>,
    base: Option<String>,
    azure: Option<Row>,
}
impl Credentials {
    pub(crate) fn at(index: usize, aws: &Aws, azure: &Azure, base: Option<String>) -> Option<Self> {
        let (region, endpoint) = aws.embedding_targets.get(index)?;
        let mut selected = aws.deployments.get(index)?.clone();
        selected.region_name.clone_from(region);
        let mut identity = azure.deployments.get(index)?.clone();
        if !azure.explicit_token_rows.contains(&index) {
            identity.azure_ad_token = None;
        }
        Some(Self {
            base,
            aws: selected,
            endpoint: endpoint.clone(),
            azure: Some(identity),
        })
    }
    pub(crate) async fn apply(
        &self,
        server: &Arc<Server>,
        adapter: &Adapter,
        has_key: bool,
        row: &mut ChatDeployment,
    ) -> Result<Cow<'_, AwsSettings>, Error> {
        let live = &server.shared.live_secrets;
        let mut aws = Cow::Borrowed(&self.aws);
        match adapter {
            Adapter::Foundry if !has_key => {
                let params = self.azure.clone().ok_or(Error::MissingApiKey)?;
                let deadline = sleep(row.timeout).deadline();
                row.api_key = match timeout_at(deadline, foundry(server, params, deadline)).await {
                    Ok(key) if Instant::now() < deadline => Some(key?),
                    Ok(_) | Err(_) => return Err(refused(Some(408))),
                };
            }
            Adapter::Bedrock | Adapter::Sagemaker => {
                let region = match &self.aws.region_name {
                    Some(explicit) => explicit,
                    None => aws.to_mut().region_name.insert(region(live).await?),
                };
                if matches!(adapter, Adapter::Bedrock) {
                    row.api_base = self.bedrock_base(live, region).await?;
                }
            }
            Adapter::Foundry | Adapter::HuggingFace => {}
        }
        Ok(aws)
    }
    async fn bedrock_base(&self, live: &LiveSecrets, region: &str) -> Result<String, Error> {
        let read = live.secret_str("AWS_BEDROCK_RUNTIME_ENDPOINT");
        let endpoint = read.await.map_err(internal)?;
        let url = runtime::runtime_endpoint(RuntimeEndpointInput {
            api_base: self.base.as_deref(),
            configured_endpoint: self.endpoint.as_deref(),
            environment_endpoint: endpoint.as_ref().map(ExposeSecret::expose_secret),
            region,
            endpoint_type: BedrockEndpointType::Runtime,
        })
        .endpoint_url;
        Url::parse(&url).map_err(internal)?;
        Ok(url)
    }
}

async fn region(live: &LiveSecrets) -> Result<String, Error> {
    let name = live.secret_str("AWS_REGION_NAME").await.map_err(internal)?;
    let standard = live.secret_str("AWS_REGION").await.map_err(internal)?;
    let fallback = name.as_ref().map(ExposeSecret::expose_secret);
    let primary = standard.as_ref().map(ExposeSecret::expose_secret);
    non_llm_region_name(None, fallback, primary).map_err(internal)
}

type Key = Result<SecretString, Error>;
async fn foundry(server: &Arc<Server>, params: Row, end: Instant) -> Key {
    let azure = &server.azure_runtime;
    let global = azure.composition.globals.api_key.as_ref();
    if let Some(key) = global.filter(|key| !key.expose_secret().is_empty()) {
        return Ok(key.clone());
    }
    let capacity = Arc::clone(&azure.capacity);
    let permit = capacity.acquire_owned().await.map_err(internal)?;
    let init = azure.grants.get_or_try_init(|| async {
        let (client, runtime) = (server.shared.client.clone(), Handle::current());
        let handle = runtime.clone();
        let http = Arc::new(AzureHttp { runtime, client });
        let sdk = Sdk {
            host: |environment| Box::new(ProductionHost { environment }),
            files: Arc::new(StdFiles),
            tokens: Arc::new(FsTokenFiles),
            scheduler: Arc::new(ThreadScheduler { runtime: handle }),
            ids: Arc::new(RandomIds),
        };
        EmbeddingGrants::new(server, http, Arc::new(ProductionClock), sdk).map(Arc::new)
    });
    let grants = Arc::clone(init.await.map_err(internal)?);
    let live = Sources {
        server: Arc::clone(server),
        environment: server.shared.live_secrets.environment.lock().await.clone(),
        values: SecretSnapshot::default(),
    };
    let task = server.shared.http.tracker.spawn(async move {
        let _permit = permit;
        grant(live, grants, end, params).await
    });
    task.await.map_err(internal)?
}
async fn grant(
    mut live: Sources,
    grants: Arc<EmbeddingGrants>,
    end: Instant,
    mut params: Row,
) -> Key {
    let secrets = &live.server.shared.live_secrets;
    if let Some(key) = secrets.secret_str(API_KEY_VAR).await.map_err(internal)? {
        return Ok(key);
    }
    if params.azure_ad_token.is_none() {
        params.azure_ad_token = secrets
            .secret_str("AZURE_AD_TOKEN")
            .await
            .map_err(internal)?;
    }
    if live.server.azure_runtime.sources.is_none() {
        let client = AuthEnvironment {
            tenant_id: params.tenant_id.clone(),
            client_id: params.client_id.clone(),
            client_secret: params.client_secret.clone(),
            azure_username: None,
            azure_password: None,
            azure_scope: None,
        };
        live.snapshot(&params, Some(&client)).await;
    }
    let tracker = live.server.shared.http.tracker.clone();
    let task =
        tracker.spawn_blocking(move || acquire(&EmbeddingSources { live, grants, end }, &params));
    task.await.map_err(internal)?
}
fn acquire(source: &EmbeddingSources, params: &Row) -> Key {
    let state = &source.live.server;
    let injected = state.azure_runtime.sources.as_deref();
    let settings = &state.config.sections.azure_credentials;
    get_azure_ad_token(&AzureCredentialRequest {
        params,
        provider: None,
        sources: injected.unwrap_or(source),
        refresh_enabled: settings.enable_azure_ad_token_refresh,
    })
    .map_err(|error| refused(error.status()))?
    .filter(|key| !key.expose_secret().is_empty())
    .ok_or(Error::MissingApiKey)
}

fn refused(upstream: Option<u16>) -> Error {
    upstream.map_or(Error::MissingApiKey, |status| Error::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    })
}

impl Scheduler for EmbeddingSources {
    fn sleep(&self, delay: Duration) {
        if let Some(left) = self.end.checked_duration_since(Instant::now()) {
            self.grants.sdk.scheduler.sleep(delay.min(left));
        }
    }
}
impl ImdsTransport for EmbeddingSources {
    fn get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        let mut limited = request.clone();
        limited.timeout = limited.timeout.min(left);
        ImdsTransport::get(&*self.grants.http, &limited)
    }
}
