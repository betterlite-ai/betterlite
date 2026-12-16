use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::{
    error::EntityModelAccessError, key::can_key_call_model,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::database_reencryption::DEFAULT_RECURSE_DEPTH;
use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use betterlite_config::types::Config;
use betterlite_core::api::batch_input_accounting::error::{BatchHttpError, BatchManagedFileError};
use betterlite_core::api::batch_input_accounting::ports::{
    BatchAccessCheck, BatchFileFetch, BatchFileRequest, BatchFileSource, BatchKeyGrant,
    BatchModelAccess, BatchTeamLookup,
};
use betterlite_core::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileContentRequest;
use betterlite_openai::files::transport::FileTransport;
use betterlite_openai::files::{ClientArgs, FilesApi, get_openai_client, select_client};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, convert::Infallible, sync::Arc};
use uuid::Uuid;
#[derive(Debug, thiserror::Error)]
pub enum FileSourceError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error("the batch file fetch parameter `{field}` has the wrong type or value")]
    InvalidParameter { field: &'static str },
    #[error("the outbound HTTP client for batch input file reads is unavailable")]
    ClientUnavailable,
}
pub struct ProviderFileRuntime {
    pub client: ProxiedClient,
    pub policy: Arc<ProxyPolicy>,
    pub environment: BTreeMap<String, String>,
    pub settings: ResourceSdkSettings,
}
impl ProviderFileRuntime {
    #[must_use]
    pub fn from_config(config: &Config, client: ProxiedClient, policy: Arc<ProxyPolicy>) -> Self {
        let environment = config
            .environment_variables
            .iter()
            .map(|(name, value)| {
                let text = value
                    .as_ref()
                    .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
                (name.clone(), text)
            })
            .collect();
        let settings = ResourceSdkSettings::from(config.sections.resource_sdk_settings.clone());
        Self {
            client,
            policy,
            environment,
            settings,
        }
    }
}
pub struct ProviderFileSource<T = ProxiedClient> {
    transport: Option<T>,
    environment: BTreeMap<String, String>,
    settings: ResourceSdkSettings,
}
impl<T> ProviderFileSource<T>
where
    T: FileTransport + Clone + Send + Sync,
{
    #[must_use]
    pub fn with_transport(
        transport: T,
        environment: BTreeMap<String, String>,
        settings: ResourceSdkSettings,
    ) -> Self {
        Self {
            transport: Some(transport),
            environment,
            settings,
        }
    }
}
impl ProviderFileSource<ProxiedClient> {
    #[must_use]
    pub fn new(
        client: ProxiedClient,
        policy: Arc<ProxyPolicy>,
        environment: BTreeMap<String, String>,
        settings: ResourceSdkSettings,
    ) -> Self {
        Self {
            transport: Some(ProxiedClient { policy, ..client }),
            environment,
            settings,
        }
    }
}
impl Default for ProviderFileSource<ProxiedClient> {
    fn default() -> Self {
        Self {
            transport: None,
            environment: BTreeMap::new(),
            settings: ResourceSdkSettings::from(ConfiguredSettings::default()),
        }
    }
}
const fn http_failure(status: u16, message: String) -> BatchFileFetch {
    BatchFileFetch::Http(BatchHttpError {
        status,
        detail: Json::Text(message),
    })
}
type FetchResult = Result<BatchFileFetch, FileSourceError>;
#[async_trait]
impl<T> BatchFileSource for ProviderFileSource<T>
where
    T: FileTransport + Clone + Send + Sync + 'static,
{
    type Error = FileSourceError;
    async fn fetch(&self, request: BatchFileRequest<'_>) -> FetchResult {
        let BatchFileRequest::Provider {
            file_id, params, ..
        } = request
        else {
            return Ok(BatchFileFetch::ManagedUnavailable(
                BatchManagedFileError::HookMissing,
            ));
        };
        let provider =
            optional_text(params, "custom_llm_provider")?.unwrap_or_else(|| String::from("openai"));
        if provider != "openai" {
            return Ok(http_failure(400, format!("unsupported `{provider}`")));
        }
        let args = client_args(params, &self.settings, &self.environment)?;
        let Some(transport) = self.transport.clone() else {
            return Err(FileSourceError::ClientUnavailable);
        };
        let files_client = select_client(get_openai_client(args, None, true)?, true)?;
        let api = FilesApi {
            transport,
            boundaries: Uuid::new_v4,
        };
        let content_request = FileContentRequest {
            file_id: file_id.to_owned(),
            extra_headers: IndexMap::new(),
            extra_body: IndexMap::new(),
            timeout: None,
        };
        api.file_content(&files_client, &content_request)
            .await
            .map(|content| BatchFileFetch::Content(content.body))
            .map_err(FileSourceError::Files)
    }
}
pub(crate) fn client_args(
    params: &JsonObject,
    settings: &ResourceSdkSettings,
    environment: &BTreeMap<String, String>,
) -> Result<ClientArgs, FileSourceError> {
    let options = ResourceSdkRequestOptions {
        api_key: optional_text(params, "api_key")?.map(SecretString::from),
        api_base: optional_text(params, "api_base")?,
        organization: optional_text(params, "organization")?,
        ..ResourceSdkRequestOptions::default()
    };
    let resolved = settings_with_environment(settings, environment);
    let api_key = resolved.openai_api_key(&options).cloned();
    let api_base = Some(resolved.openai_base(&options));
    let organization = resolved.openai_organization(&options).map(str::to_owned);
    Ok(ClientArgs {
        api_key,
        api_base,
        timeout: None,
        max_retries: None,
        organization,
    })
}
fn settings_with_environment(
    settings: &ResourceSdkSettings,
    environment: &BTreeMap<String, String>,
) -> ResourceSdkSettings {
    let mut resolved = settings.clone();
    if let Some(value) = environment.get("OPENAI_API_KEY") {
        resolved.openai_api_key = non_empty_text(value).map(SecretString::from);
    }
    if let Some(value) = environment.get("OPENAI_BASE_URL") {
        resolved.openai_base_url = non_empty_text(value);
    }
    if let Some(value) = environment.get("OPENAI_API_BASE") {
        resolved.openai_api_base = non_empty_text(value);
    }
    if let Some(value) = environment.get("OPENAI_ORGANIZATION") {
        resolved.openai_organization = non_empty_text(value);
    }
    resolved
}
fn non_empty_text(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    Some(value.to_owned())
}
pub(crate) type TextResult = Result<Option<String>, FileSourceError>;
pub(crate) fn optional_text(params: &JsonObject, field: &'static str) -> TextResult {
    match params.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) if text.is_empty() => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(FileSourceError::InvalidParameter { field })
        }
    }
}
type Caller = UserAPIKeyAuth;
type AccessResult = Result<BatchAccessCheck, Infallible>;
type GrantResult = Result<BatchKeyGrant, Infallible>;
type TeamResult = Result<BatchTeamLookup<()>, Infallible>;
pub struct KeyModelAccess;
#[async_trait]
impl BatchModelAccess for KeyModelAccess {
    type Team = ();
    type Error = Infallible;
    fn database_available(&self) -> bool {
        false
    }
    async fn team(&self, _team_id: &str) -> TeamResult {
        Ok(BatchTeamLookup::Failed)
    }
    async fn team_can_access(&self, _: &str, _: &Caller, (): &Self::Team) -> AccessResult {
        Ok(BatchAccessCheck::Failed {
            message: "team model access is unavailable without a database".to_owned(),
        })
    }
    async fn key_group_grants(&self, _: &str, _: &Caller, (): &Self::Team) -> GrantResult {
        Ok(BatchKeyGrant::Denied)
    }
    async fn member_can_access(&self, _: &str, _: &Caller, (): &Self::Team) -> AccessResult {
        Ok(BatchAccessCheck::Allowed)
    }
    async fn key_can_call(&self, model: &str, caller: &Caller) -> AccessResult {
        let requested = RequestedModels::One(model.to_owned());
        let aliases = BTreeMap::new();
        let context = ModelAccessContext {
            view: None,
            global_model_aliases: &aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: DEFAULT_RECURSE_DEPTH,
        };
        let check = can_key_call_model(&requested, caller, &context, None).await;
        Ok(match check {
            Ok(()) => BatchAccessCheck::Allowed,
            Err(EntityModelAccessError::Denied(denial)) => BatchAccessCheck::Denied {
                message: denial.as_proxy_exception().message.clone(),
            },
            Err(error) => BatchAccessCheck::Failed {
                message: error.to_string(),
            },
        })
    }
}
