use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_azure::azure_client_secret::SecretResolver;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::selection::{AzureCredentialRequest, get_azure_ad_token};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::{AzureOidcExchange, OidcExchangeInput};
use betterlite_config::sections::azure_default_chain::AzureCredentialType;
use betterlite_foundry::credentials::params::EntraParams;
use betterlite_ocr::ocr_auth::AzureTokenSource;
use betterlite_ocr::ocr_config::PreparedOcrRequest;
use betterlite_ocr::ocr_config::connection::{OcrInputSource, OcrSourced};
use betterlite_ocr::ocr_error::{OcrAuthError, OcrError};
use betterlite_secret_managers::secret_lookup::ports::AzureOidcTokens as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::JoinSet;

use super::auth_failure;
use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::ProductionClock;
use crate::shared_ports::secrets::azure::ProductionAzureTokens;
use crate::state::ServerState;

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
        let mut tasks = JoinSet::new();
        tasks.spawn_blocking(move || {
            let sources = Sources {
                server,
                environment,
            };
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

pub(super) struct Sources {
    pub(super) server: Arc<ServerState>,
    pub(super) environment: BTreeMap<String, String>,
}

pub(super) struct Provider {
    pub(super) tokens: ProductionAzureTokens,
    pub(super) scope: String,
}

impl CallableTokenProvider for Provider {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        match self.tokens.blocking_token(&self.scope) {
            Some(token) => Ok(TokenReply::Text(token)),
            None => Err(ProviderFailure {
                class: "ClientAuthenticationError".to_owned(),
                message: "Azure token unavailable".to_owned(),
            }),
        }
    }
}

impl SecretResolver for Sources {
    fn get_secret_str<'borrowed>(
        &'borrowed self,
        reference: &'borrowed str,
    ) -> Pin<Box<dyn Future<Output = Option<SecretString>> + Send + 'borrowed>> {
        Box::pin(async move {
            let lookup = &self.server.shared.live_secrets.lookup;
            let read = lookup.get_secret_str(&self.environment, reference, None);
            read.await.ok().flatten()
        })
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
    pub(super) fn provider(&self, grant: Grant<'_>) -> Provider {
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
        Provider {
            tokens: ProductionAzureTokens { environment },
            scope: scope.to_owned(),
        }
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
        .and_then(|exchange| exchange.token(input, self))
        .map_err(|error| SourceFailure {
            class: "AzureOpenAIError".to_owned(),
            status: error.status_code(),
            message: error.to_string(),
        })
    }
}
