use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::xai_identity::Settings as XaiSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::limit::{
    BatchListLimitError, validate_batch_list_limit,
};
use betterlite_core::api::batch_list_route::page::{BatchListPageError, BatchListRouteResult};
use betterlite_core::api::batch_provider_list::call::{
    BatchListProviderCall, BatchListWindow, BatchProviderListCall, OpenAiBatchListCall,
    XaiBatchListCall,
};
use betterlite_core::api::batch_provider_list::error::BatchProviderListError;
use betterlite_core::api::batch_provider_list::{
    BatchListProvider, BatchProviderList, BatchProviderListInput,
};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::BatchesApi;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::http::{HttpBatchesClient, HttpConstructor};
use betterlite_openai::batches::records::BatchPage;
use betterlite_openai::batches::sdk::{ClientSettings, Connection, TimeoutError};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

const XAI_API_BASE: &str = "XAI_API_BASE";
const XAI_API_KEY: &str = "XAI_API_KEY";

// the xAI section the config loaded and the live reader for the two variables the batch config reads per call
#[derive(Clone, Copy)]
pub(crate) struct XaiSources<'state> {
    pub(crate) settings: &'state XaiSettings,
    pub(crate) secrets: &'state LiveSecrets,
}

pub(crate) struct ProviderInput {
    provider: BatchListProvider,
    after: Option<String>,
    limit: Option<i64>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    organization: Option<String>,
}
pub(crate) fn provider_input(
    provider: &str,
    route: &BatchListRouteInput,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    organization: Option<String>,
) -> ProviderInput {
    ProviderInput {
        provider: BatchListProvider::from(provider.to_owned()),
        after: route.query.after.clone(),
        limit: route.query.limit,
        api_base,
        api_key,
        organization,
    }
}
pub(crate) async fn list(
    client: &ProxiedClient,
    settings: &ResourceSdkSettings,
    xai: XaiSources<'_>,
    input: ProviderInput,
) -> Result<BatchListRouteResult, ProviderError> {
    validate_batch_list_limit(input.limit).map_err(ProviderError::Limit)?;
    let resolved = BatchProviderList {
        settings: settings.clone(),
    };
    let result = resolved
        .run(&provider_request(input))
        .map_err(ProviderError::Prepare)?;
    let call = result.call;
    let limits = ApiLimits::default();
    let decode_limits = WireDecodeLimits {
        max_json_bytes: limits.max_json_bytes,
        max_event_bytes: limits.max_event_bytes,
        max_items: limits.max_items,
    };
    execute_call(client, xai, call, decode_limits).await
}
async fn execute_call(
    client: &ProxiedClient,
    xai: XaiSources<'_>,
    call: BatchProviderListCall,
    decode_limits: WireDecodeLimits,
) -> Result<BatchListRouteResult, ProviderError> {
    let BatchProviderListCall {
        window,
        provider: provider_call,
    } = call;
    match provider_call {
        BatchListProviderCall::OpenAiCompatible(provider) => {
            run_openai_list(client, window, *provider).await
        }
        BatchListProviderCall::Xai(provider) => {
            run_xai_list(client, xai, window, *provider, decode_limits).await
        }
        BatchListProviderCall::Azure(_) => Err(ProviderError::Unsupported {
            provider: BatchListProvider::Azure.name().to_owned(),
        }),
        BatchListProviderCall::VertexAi(_) => Err(ProviderError::Unsupported {
            provider: BatchListProvider::VertexAi.name().to_owned(),
        }),
    }
}
async fn run_openai_list(
    client: &ProxiedClient,
    window: BatchListWindow,
    provider: OpenAiBatchListCall,
) -> Result<BatchListRouteResult, ProviderError> {
    let connection = openai_connection(&window, provider);
    let page = load_openai_page(client, &window, connection).await?;
    BatchListRouteResult::from_openai_page(page).map_err(ProviderError::Page)
}
async fn load_openai_page(
    client: &ProxiedClient,
    window: &BatchListWindow,
    connection: Connection<HttpBatchesClient>,
) -> Result<BatchPage, ProviderError> {
    batches_api(client)
        .list_batches(connection, window.after.as_deref(), window.limit)
        .await
        .map_err(ProviderError::OpenAi)
}
fn openai_connection(
    window: &BatchListWindow,
    provider: OpenAiBatchListCall,
) -> Connection<HttpBatchesClient> {
    Connection {
        is_async: true,
        settings: ClientSettings {
            api_key: provider.api_key,
            api_base: Some(provider.api_base),
            timeout: Some(window.timeout.clone()),
            max_retries: provider.max_retries,
            organization: provider.organization,
        },
        client: None,
    }
}
async fn run_xai_list(
    client: &ProxiedClient,
    xai: XaiSources<'_>,
    window: BatchListWindow,
    provider: XaiBatchListCall,
    limits: WireDecodeLimits,
) -> Result<BatchListRouteResult, ProviderError> {
    let timeout = window.timeout.duration().map_err(ProviderError::Timeout)?;
    // the model-targeted route passes a deployment's empty base or key as Some(""), and `api_base or ...` treats it as unset
    let api_base = provider.api_base.as_deref().filter(|base| !base.is_empty());
    let api_key = provider
        .api_key
        .as_ref()
        .filter(|key| !key.expose_secret().is_empty());
    let settings = call_settings(xai, api_base, api_key).await?;
    let context = CallContext {
        api_base,
        api_key,
        timeout,
    };
    let response = XaiBatches {
        transport: client.clone(),
        settings,
        limits,
    }
    .list_batches(context, window.after.as_deref(), window.limit)
    .await;
    match response {
        Ok(page) => Ok(BatchListRouteResult::from_xai_page(page)),
        Err(error) => Err(ProviderError::Xai(error)),
    }
}

// get_xai_api_base and the chat-order key read XAI_API_BASE and XAI_API_KEY when the call runs, each only when nothing before it in its chain is set
async fn call_settings(
    xai: XaiSources<'_>,
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> Result<XaiSettings, ProviderError> {
    let mut settings = XaiSettings::clone(xai.settings);
    if api_base.is_none() {
        let base = read_secret(xai.secrets, XAI_API_BASE).await?;
        settings.api_base = base.map(|text| text.expose_secret().to_owned());
    }
    if api_key.is_none() && settings.xai_key.is_none() {
        settings.environment_key = read_secret(xai.secrets, XAI_API_KEY).await?;
    }
    Ok(settings)
}
async fn read_secret(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, ProviderError> {
    secrets
        .secret_str(name)
        .await
        .map_err(|source| ProviderError::SecretRead { name, source })
}
fn provider_request(input: ProviderInput) -> BatchProviderListInput {
    BatchProviderListInput {
        provider: input.provider,
        after: input.after,
        limit: input.limit,
        alist_batches: true,
        api_key: input.api_key,
        api_base: input.api_base,
        api_version: None,
        organization: input.organization,
        timeout: None,
        request_timeout: None,
        max_retries: None,
        vertex_project: None,
        vertex_location: None,
        vertex_credentials: None,
        azure_ad_token: None,
        tenant_id: None,
        client_id: None,
        client_secret: None,
        azure_scope: None,
        azure_username: None,
        azure_password: None,
    }
}
fn batches_api(client: &ProxiedClient) -> BatchesApi<HttpConstructor> {
    BatchesApi {
        constructor: HttpConstructor {
            transport: client.clone(),
            environment_key: None,
            environment_organization: None,
            environment_project: None,
        },
    }
}
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProviderError {
    #[error(transparent)]
    Limit(#[from] BatchListLimitError),
    #[error(transparent)]
    Prepare(#[from] BatchProviderListError),
    #[error(transparent)]
    OpenAi(#[from] BatchesError),
    #[error(transparent)]
    Page(#[from] BatchListPageError),
    #[error(transparent)]
    Xai(#[from] XaiBatchesError),
    #[error("batch listing provider {provider} is unavailable")]
    Unsupported { provider: String },
    #[error("the provider timeout is invalid: {0}")]
    Timeout(#[source] TimeoutError),
    #[error("the secret {name} could not be read")]
    SecretRead {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
}
pub(crate) fn failure_response(error: &ProviderError) -> Response {
    let status = match error {
        ProviderError::Limit(_) | ProviderError::Prepare(_) | ProviderError::Unsupported { .. } => {
            StatusCode::BAD_REQUEST
        }
        ProviderError::OpenAi(BatchesError::Sdk {
            source: SdkError::Status { status, .. },
        }) => StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        ProviderError::Xai(xai) => StatusCode::from_u16(xai.status_code().unwrap_or(500))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        ProviderError::Page(_)
        | ProviderError::OpenAi(_)
        | ProviderError::Timeout(_)
        | ProviderError::SecretRead { .. } => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if let ProviderError::Limit(limit) = error {
        return super::response::limit_failure(limit);
    }
    let code = status.as_u16().to_string();
    super::response::proxy_failure("internal_server_error", None, &code, &error.to_string())
}
