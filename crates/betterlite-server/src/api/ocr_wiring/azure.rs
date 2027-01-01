use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_azure::azure_client_secret::authority::normalize_authority;
use betterlite_azure::azure_client_secret::provider::ProviderCache;
use betterlite_azure::azure_client_secret::{SecretResolver, SecretSnapshot};
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::azure_default_chain::{
    environment::ChainEnvironment as Env, native::NativeGrants, provider::ProviderRequest,
};
use betterlite_azure::azure_hosted_identity::request::HostedIo;
use betterlite_azure::azure_managed_identity::environment::ManagedIdentityEnvironment;
use betterlite_azure::azure_managed_identity::runtime::ImdsIo;
use betterlite_azure::azure_urls::AuthEnvironment;
use betterlite_azure::credentials::selection::{AzureCredentialRequest, get_azure_ad_token};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeInput};
use betterlite_config::sections::azure_credentials::DeploymentSettings;
use betterlite_config::sections::azure_default_chain::AzureCredentialType;
use betterlite_config::sections::azure_oidc_exchange::Settings;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_ocr::ocr_auth::AzureTokenSource;
use betterlite_ocr::ocr_config::PreparedOcrRequest;
use betterlite_ocr::ocr_config::connection::{OcrInputSource, OcrSourced};
use betterlite_ocr::ocr_error::{OcrAuthError, OcrError};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use super::auth_failure;
use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_http::AzureIo;
use crate::redis_cloud_auth::azure_runtime::ProductionClock;
use crate::shared_ports::secrets::azure::{EntraTokens, ProductionAzureTokens};
use crate::state::ServerState;
use crate::state::azure_runtime::{Built, ClockedHost, EmbeddingSources, issue, uses_host, valid};

pub(super) struct Azure {
    pub(super) server: Arc<ServerState>,
    pub(super) slot: Option<usize>,
}

#[async_trait]
impl AzureTokenSource for Azure {
    async fn token(
        &self,
        request: &PreparedOcrRequest,
    ) -> Result<Option<OcrSourced<SecretString>>, OcrError> {
        let server = Arc::clone(&self.server);
        let refresh_enabled = request.connection.settings.enable_azure_ad_token_refresh;
        let environment = server.shared.live_secrets.environment.lock().await.clone();
        let deployments = &server.config.sections.azure_credentials.deployments;
        let params = self
            .slot
            .and_then(|index| deployments.get(index))
            .cloned()
            .unwrap_or_else(|| EntraParams::default().deployment_settings(&environment));
        let source = self
            .slot
            .map_or(OcrInputSource::Environment, |_| OcrInputSource::Deployment);
        let mut sources = Sources {
            server,
            environment,
            values: SecretSnapshot::default(),
        };
        sources.snapshot(&params, None).await;
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(move || {
            get_azure_ad_token(&AzureCredentialRequest {
                params: &params,
                refresh_enabled,
                provider: None,
                sources: &sources,
            })
        });
        let result = tasks.join_next().await.ok_or_else(|| {
            OcrError::Auth(OcrAuthError::InvalidConfiguration {
                detail: "Azure token task missing".to_owned(),
            })
        })?;
        let token = result.map_err(auth_failure)?.map_err(auth_failure)?;
        Ok(token.map(|value| OcrSourced { value, source }))
    }
}

pub(crate) struct Sources {
    pub(crate) values: SecretSnapshot,
    pub(crate) server: Arc<ServerState>,
    pub(crate) environment: BTreeMap<String, String>,
}

impl SecretResolver for Sources {
    async fn get_secret_str(&self, reference: &str) -> Option<SecretString> {
        let lookup = &self.server.shared.live_secrets.lookup;
        lookup
            .get_secret_str(&self.environment, reference, None)
            .await
            .ok()
            .flatten()
    }
}

#[derive(Clone, Copy)]
pub(super) enum Grant<'input> {
    Client(&'input ClientSecretRecord),
    User(&'input UsernamePasswordRecord),
    Refresh(&'input str),
    Default(&'input str),
}

impl Sources {
    pub(crate) async fn snapshot(
        &mut self,
        params: &DeploymentSettings,
        client: Option<&AuthEnvironment>,
    ) {
        if params.client_id.as_ref().is_some_and(|id| !id.is_empty())
            && params.tenant_id.as_ref().is_some_and(|id| !id.is_empty())
        {
            let token = params.azure_ad_token.as_ref();
            self.values = SecretSnapshot::prepare(&*self, client, token).await;
        }
    }

    pub(super) fn provider(&self, grant: Grant<'_>) -> EntraTokens {
        let mut environment = self.environment.clone();
        let (scope, credential) = match grant {
            Grant::Client(record) => {
                environment.insert("AZURE_TENANT_ID".to_owned(), record.tenant_id.clone());
                environment.insert("AZURE_CLIENT_ID".to_owned(), record.client_id.clone());
                environment.insert(
                    "AZURE_CLIENT_SECRET".to_owned(),
                    record.client_secret.expose_secret().to_owned(),
                );
                (
                    record.scope.as_str(),
                    Some(AzureCredentialType::ClientSecretCredential),
                )
            }
            Grant::User(record) => {
                environment.insert("AZURE_CLIENT_ID".to_owned(), record.client_id.clone());
                environment.insert("AZURE_USERNAME".to_owned(), record.username.clone());
                environment.insert(
                    "AZURE_PASSWORD".to_owned(),
                    record.password.expose_secret().to_owned(),
                );
                (
                    record.scope.as_str(),
                    Some(AzureCredentialType::UsernamePasswordCredential),
                )
            }
            Grant::Refresh(scope) => (scope, None),
            Grant::Default(scope) => (scope, Some(AzureCredentialType::DefaultAzureCredential)),
        };
        if let Some(kind) = credential {
            environment.insert("AZURE_CREDENTIAL".to_owned(), kind.as_str().to_owned());
        }
        EntraTokens {
            tokens: ProductionAzureTokens { environment },
            scope: scope.to_owned(),
        }
    }
}

impl EmbeddingSources {
    fn exchange(&self, env: &Env, active: bool) -> Result<AzureOidcExchange, SourceFailure> {
        let mut settings = Settings::default();
        if active && let Some(authority) = &env.authority_host {
            settings.azure_authority_host = valid(normalize_authority(authority))?;
        }
        let http = Arc::clone(&self.grants.http);
        let clock = Arc::clone(&self.grants.oidc_clock);
        let values = BTreeMap::new();
        valid(AzureOidcExchange::new(settings, values, http, clock))
    }
    pub(crate) fn refresh(&self, scope: &str, kind: Option<AzureCredentialType>) -> Built<'static> {
        let (grants, live) = (&self.grants, &self.live);
        let sections = &live.server.config.sections;
        let env = Env::from_settings(&sections.azure_default_chain, &live.environment);
        let managed = &ManagedIdentityEnvironment::from_lookup(&live.environment);
        let sdk = &grants.sdk;
        let (transport, clock) = (&*grants.http, &*grants.clock);
        let (client, time) = (Arc::clone(&grants.http), Arc::clone(&grants.clock));
        let cache = ProviderCache::new(client, time, sections.azure_client_secret.clone());
        let native = NativeGrants {
            transport: Arc::<dyn AzureIo>::clone(&grants.http),
            clock: Arc::clone(&grants.clock),
            client_secrets: Mutex::new(cache),
            files: &*sdk.files,
            ids: Arc::clone(&sdk.ids),
            token_files: &*sdk.tokens,
            exchange: &self.exchange(&env, uses_host(&env, managed, kind)?)?,
            managed_environment: managed,
            host: &ClockedHost((sdk.host)(live.environment.clone()), clock),
            hosted: HostedIo {
                transport,
                clock,
                redactor: &live.server.redactor,
            },
            arc: transport,
            imds: ImdsIo {
                transport: self,
                scheduler: self,
                ids: &*sdk.ids,
                clock,
            },
            password_transport: transport,
            authority_host: env.authority_host.clone(),
        };
        issue(&ProviderRequest {
            scope: Some(scope),
            credential: kind,
            environment: &env,
            grants: &native,
        })
    }
}

impl CredentialSources for Sources {
    fn client_secret<'source>(
        &'source self,
        record: &ClientSecretRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Ok(Arc::new(self.provider(Grant::Client(record))))
    }

    fn username_password<'source>(
        &'source self,
        record: &UsernamePasswordRecord,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Ok(Arc::new(self.provider(Grant::User(record))))
    }

    fn sdk_refresh<'source>(
        &'source self,
        scope: &str,
    ) -> Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure> {
        Ok(Arc::new(self.provider(Grant::Refresh(scope))))
    }

    fn default_credential<'source>(
        &'source self,
        scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        Some(Arc::new(self.provider(Grant::Default(scope))))
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        let http = AzureHttp {
            runtime: Handle::current(),
            client: self.server.shared.client.clone(),
        };
        AzureOidcExchange::new(
            self.server.config.sections.azure_oidc_exchange.clone(),
            self.environment.clone(),
            Arc::new(http),
            Arc::new(ProductionClock),
        )
        .and_then(|exchange| exchange.token(input, &self.values))
        .map_err(|error| SourceFailure {
            class: "AzureOpenAIError".to_owned(),
            status: error.status_code(),
            message: error.to_string(),
        })
    }
}

pub(crate) struct TokenGrant<F>(pub(crate) F);
impl<F: Fn() -> Option<SecretString> + Send + Sync> CallableTokenProvider for TokenGrant<F> {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        let token = (self.0)().ok_or_else(|| ProviderFailure {
            class: "ClientAuthenticationError".to_owned(),
            message: "Azure token unavailable".to_owned(),
        })?;
        Ok(TokenReply::Text(token))
    }
}
