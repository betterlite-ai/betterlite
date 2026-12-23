use super::invalid;
use super::logging::{self, Local};
use crate::completion::setup::{mcp_transports, outbound_client, redactor};
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_config::sections::{Section as _, studio_identity, vertex_credential_sources};
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::polling::registry::BackgroundPollRegistry;
use betterlite_logging::logging_interactions::completion::InteractionLoggingObject;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::mcp_loop::service::McpTransports;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::credential_sources::sdk::{GoogleAuth, HttpPolicy, SystemClock};
use betterlite_vertex::studio_interactions::config::GoogleInteractionsShared;
use betterlite_vertex::token_cache::access_token_source::configured_credentials;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use pyo3::PyResult;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::task::TaskTracker;

struct Mint {
    environment: AdcEnvironment,
    http: GoogleAuth,
    aws: Arc<dyn AwsCredentialsSource>,
}
impl MintAccessToken for Mint {
    fn mint<'mint>(
        &'mint self,
        credentials: Option<&'mint ConfiguredCredentials>,
        project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(async move {
            let deps = LoadDeps {
                environment: &self.environment,
                files: &StdFiles,
                http: &self.http,
                aws: Arc::clone(&self.aws),
                clock: Arc::new(SystemClock),
            };
            let auth = load_auth(credentials, project, &deps)
                .await
                .map_err(CredentialCacheError::Load)?;
            let token = auth
                .handle
                .access_token()
                .await
                .map_err(CredentialCacheError::Refresh)?;
            Ok(AccessToken {
                token,
                project: auth.project,
            })
        })
    }
}
pub(super) type Host = InteractionLoggingObject<Local>;
pub(super) struct Session {
    pub(super) resources: Arc<Resources>,
    pub(super) polls: Mutex<BackgroundPollRegistry<Host>>,
}
pub(super) struct Resources {
    pub(super) shared: Arc<GoogleInteractionsShared>,
    pub(super) transport: McpTransports,
    pub(super) redactor: Redactor,
    pub(super) timeout: RequestTimeout,
    pub(super) polling: PollSettings,
    pub(super) callbacks: Arc<OwnedSuccessHandler>,
    pub(super) tasks: TaskTracker,
}
#[derive(Deserialize)]
struct Settings {
    vertex_credentials: Option<Json>,
    vertex_project: Option<String>,
    vertex_location: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
}
impl Session {
    pub(super) fn build(text: &str) -> PyResult<Self> {
        let settings: Settings = serde_json::from_str(text).map_err(invalid)?;
        let env = process_environment();
        let shared = settings.google(&env)?;
        let resources = Resources {
            shared: Arc::new(shared),
            transport: mcp_transports(&env).map_err(invalid)?,
            redactor: redactor().map_err(invalid)?,
            timeout: RequestTimeout::resolve(&env).map_err(invalid)?,
            polling: PollSettings::from_env_map(&env).map_err(invalid)?,
            callbacks: logging::callbacks(),
            tasks: TaskTracker::new(),
        };
        Ok(Self {
            resources: Arc::new(resources),
            polls: Mutex::new(BackgroundPollRegistry::default()),
        })
    }
}
impl Settings {
    fn google(self, env: &BTreeMap<String, String>) -> PyResult<GoogleInteractionsShared> {
        let mut studio = studio_identity::Raw::default()
            .convert(env)
            .map_err(invalid)?;
        studio.environment_key = self.api_key.or(studio.environment_key);
        if let Some(base) = self.api_base {
            studio.api_base = base;
        }
        let mut vertex = vertex_credential_sources::Raw::default()
            .convert(env)
            .map_err(invalid)?;
        vertex.credentials = configured_credentials(self.vertex_credentials.as_ref())
            .map_err(invalid)?
            .or(vertex.credentials);
        vertex.project = self.vertex_project.or(vertex.project);
        vertex.location = self.vertex_location.or(vertex.location);
        let client = outbound_client(env).map_err(invalid)?;
        let aws = AwsCredentialChain::from_environment(
            env.clone(),
            &client,
            Arc::new(SecretLookup::environment_only()),
        )
        .map_err(invalid)?;
        let mint = Mint {
            environment: vertex.adc.clone(),
            http: GoogleAuth {
                client,
                policy: HttpPolicy::default(),
            },
            aws: Arc::new(aws),
        };
        Ok(GoogleInteractionsShared {
            studio,
            vertex,
            mint: Arc::new(mint),
            tables: CatalogTables::new(BundledCatalog::default().get()),
            model_alias_map: BTreeMap::new(),
        })
    }
}
