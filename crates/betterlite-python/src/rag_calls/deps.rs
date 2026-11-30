use super::convert::SessionWire;
use super::embedder::{EmbeddingSettingsWire, WheelEmbedder};
use super::error::BuildFailure;
use super::ocr;
use crate::completion::setup::runtime_config;
use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_config::credentials::CredentialValues;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::user_url_policy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_config::sections::vertex_credential_sources::{self, VertexSettings};
use betterlite_config::types::ProxyTrust;
use betterlite_config::{proxy::ProxyPolicy, tls::TlsPolicy};
use betterlite_core::rag::ingestion::credentials::{CredentialLookup, CredentialLookupError};
use betterlite_http::proxy::pool::ClientPool;
use betterlite_http::proxy::{ProxiedClient, limits::TransportLimits};
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock as BedrockClock;
use betterlite_rag::bedrock_ingestion::client::credentials::RagCredentialResolver;
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransport;
use betterlite_rag::rag_ingest_entry::registry::deps::{RagIngestDeps, UuidIds};
use betterlite_rag::rag_step_ports::url_fetch::ssrf_checked;
use betterlite_rag::rag_store_ports::gemini::GeminiHttp;
use betterlite_rag::rag_store_ports::openai::{OpenAiFilePort, OpenAiStorePort, OpenAiUploadPort};
use betterlite_rag::rag_store_ports::vertex_http::VertexRagHttp;
use betterlite_rag::rag_store_ports::vertex_token::VertexTokenSource;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, SystemClock as VertexClock, TokenSource,
};
use betterlite_vertex::credential_sources::{aws::AwsCredentialsSource, files::StdFiles};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::{future::Future, pin::Pin, time::Duration};
const POOL_CAPACITY: usize = 4;
// the SDK handle keeps its own token and reports no expiry, so a short assumed lifetime only makes the cache ask the handle again
const ASSUMED_TOKEN_LIFETIME: Duration = Duration::from_secs(600);
type Pending<'borrow, Value> =
    Pin<Box<dyn Future<Output = Result<Value, CredentialCacheError>> + Send + 'borrow>>;
// the pooled HTTP stack, the credential chain and the section settings one session resolves from its environment
type HttpStack = (ClientPool, TlsPolicy, Arc<ProxyPolicy>, Arc<ProxiedClient>);
type Environment = (
    HttpStack,
    AwsCredentialChain,
    VertexSettings,
    user_url_policy::Settings,
);
#[cfg_attr(test, mutants::skip)]
fn resolve_environment(
    environment: &BTreeMap<String, String>,
) -> Result<Environment, BuildFailure> {
    let tls = TlsPolicy::resolve(&runtime_config(), environment, None)
        .map_err(|error| BuildFailure::Message(error.to_string()))?;
    let proxy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), environment)
            .map_err(|error| BuildFailure::Message(error.to_string()))?,
    );
    let pool = ClientPool::new(POOL_CAPACITY, TransportLimits::DEFAULT);
    let client = Arc::new(
        pool.client(&tls, &proxy)
            .map_err(|error| BuildFailure::Message(error.to_string()))?,
    );
    let chain = AwsCredentialChain::from_environment(
        environment.clone(),
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .map_err(|error| BuildFailure::Message(error.to_string()))?;
    let vertex = vertex_credential_sources::Raw::default()
        .convert(environment)
        .map_err(|error| BuildFailure::Message(error.to_string()))?;
    let url_policy = user_url_policy::Raw::default()
        .convert(environment)
        .map_err(|error| BuildFailure::Message(error.to_string()))?;
    Ok(((pool, tls, proxy, client), chain, vertex, url_policy))
}
#[cfg_attr(test, mutants::skip)]
pub(crate) fn build(session: &SessionWire) -> Result<RagIngestDeps, BuildFailure> {
    let environment = process_environment();
    let ((pool, tls, proxy, client), chain, vertex, url_policy) =
        resolve_environment(&environment)?;
    let cache = vertex_cache(&client, &chain, &vertex);
    let embedder = WheelEmbedder::build(embedding_settings(session))?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| BuildFailure::Message(error.to_string()))?;
    let store = Arc::clone(&client);
    let files = Arc::clone(&client);
    let uploads = Arc::clone(&client);
    let gemini = Arc::clone(&client);
    let rag_http = Arc::clone(&client);
    Ok(RagIngestDeps {
        ocr: ocr::ocr_port(&pool, &tls, &proxy, &environment, &chain)
            .map_err(|error| BuildFailure::Message(error.to_string()))?,
        uploader: Arc::new(ssrf_checked(ProxiedClient::clone(&client), &url_policy)),
        credentials: Arc::new(WheelCredentials {
            values: session
                .credentials
                .iter()
                .map(|item| (item.credential_name.clone(), item.credential_values.clone()))
                .collect(),
        }),
        embedder: Arc::new(embedder),
        openai_store: Arc::new(OpenAiStorePort { client: store }),
        openai_vector_file: Arc::new(OpenAiFilePort { client: files }),
        openai_file_upload: Arc::new(OpenAiUploadPort { client: uploads }),
        gemini: Arc::new(GeminiHttp { client: gemini }),
        vertex_token: Arc::new(VertexTokenSource { cache }),
        vertex_http: Arc::new(VertexRagHttp { client: rag_http }),
        transport: HttpRagTransport { client },
        aws_credentials: Arc::new(ChainResolver(chain)),
        clock: Arc::new(BedrockClock),
        ids: Arc::new(UuidIds),
        redactor: Arc::new(redactor),
        environment,
        vertex_settings: vertex,
    })
}
#[cfg_attr(test, mutants::skip)]
fn embedding_settings(session: &SessionWire) -> EmbeddingSettingsWire {
    let Some(wire) = &session.embedding else {
        return EmbeddingSettingsWire::default();
    };
    EmbeddingSettingsWire {
        api_base: wire.api_base.clone(),
        api_key: wire.api_key.clone(),
    }
}
#[cfg_attr(test, mutants::skip)]
fn vertex_cache(
    client: &Arc<ProxiedClient>,
    chain: &AwsCredentialChain,
    settings: &VertexSettings,
) -> Arc<CredentialCache> {
    let clock: Arc<dyn CredentialClock> = Arc::new(VertexClock);
    let executor = Arc::new(VertexExecutor {
        environment: settings.adc.clone(),
        google: GoogleAuth {
            client: ProxiedClient::clone(client),
            policy: HttpPolicy::default(),
        },
        clock: Arc::clone(&clock),
        handles: Mutex::new(BTreeMap::new()),
        aws: Arc::new(chain.clone()),
    });
    Arc::new(CredentialCache::new(clock, executor))
}
struct WheelCredentials {
    values: BTreeMap<String, CredentialValues>,
}
impl CredentialLookup for WheelCredentials {
    #[cfg_attr(test, mutants::skip)]
    fn credential_values(
        &self,
        credential_name: &str,
    ) -> Result<CredentialValues, CredentialLookupError> {
        let Some(found) = self.values.get(credential_name).cloned() else {
            return Err(CredentialLookupError::NotFound {
                credential_name: credential_name.to_owned(),
            });
        };
        Ok(found)
    }
}
struct ChainResolver(AwsCredentialChain);
#[async_trait]
impl RagCredentialResolver for ChainResolver {
    #[cfg_attr(test, mutants::skip)]
    async fn credentials(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Credentials, CredentialError> {
        let mut requested = settings.clone();
        requested.region_name = Some(region.to_owned());
        self.0.get_credentials(&requested, None).await
    }
}
// VertexBase.load_auth and refresh_auth over the SDK handles, each kept under the SHA-256 of the token it last produced so no plain copy of a token outlives its SecretString
struct VertexExecutor {
    environment: AdcEnvironment,
    google: GoogleAuth,
    clock: Arc<dyn CredentialClock>,
    handles: Mutex<BTreeMap<String, Arc<dyn TokenSource>>>,
    aws: Arc<dyn AwsCredentialsSource>,
}
impl VertexExecutor {
    #[cfg_attr(test, mutants::skip)]
    fn track(
        &self,
        stale: Option<&str>,
        handle: Arc<dyn TokenSource>,
        token: SecretString,
        project: Option<String>,
    ) -> CredentialSnapshot {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = stale {
            handles.remove(previous);
        }
        let key = hex::encode(Sha256::digest(token.expose_secret().as_bytes()));
        handles.insert(key, handle);
        drop(handles);
        CredentialSnapshot {
            token: Some(token),
            state: None,
            expires_at: self.clock.now().checked_add(ASSUMED_TOKEN_LIFETIME),
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: project,
        }
    }
}
impl CredentialExecutor for VertexExecutor {
    #[cfg_attr(test, mutants::skip)]
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pending<'borrow, LoadedCredential> {
        Box::pin(async move {
            let files = StdFiles;
            let deps = LoadDeps {
                environment: &self.environment,
                files: &files,
                http: &self.google,
                aws: Arc::clone(&self.aws),
                clock: Arc::clone(&self.clock),
            };
            let loaded = load_auth(credentials, project, &deps)
                .await
                .map_err(CredentialCacheError::Load)?;
            let token = loaded
                .handle
                .access_token()
                .await
                .map_err(CredentialCacheError::Load)?;
            let snapshot = self.track(None, loaded.handle, token, Some(loaded.project.clone()));
            Ok(LoadedCredential {
                credential: Some(Arc::new(snapshot)),
                project: Some(loaded.project),
            })
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn refresh<'borrow>(
        &'borrow self,
        credential: &'borrow CredentialSnapshot,
    ) -> Pending<'borrow, CredentialSnapshot> {
        Box::pin(async move {
            let token = credential
                .token
                .as_ref()
                .ok_or(CredentialCacheError::MissingToken)?;
            let stale = hex::encode(Sha256::digest(token.expose_secret().as_bytes()));
            let found = self
                .handles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&stale)
                .cloned();
            let handle = found.ok_or(CredentialCacheError::MissingCredentials)?;
            let refreshed = handle
                .access_token()
                .await
                .map_err(CredentialCacheError::Refresh)?;
            Ok(self.track(
                Some(&stale),
                handle,
                refreshed,
                credential.project_id.clone(),
            ))
        })
    }
}
