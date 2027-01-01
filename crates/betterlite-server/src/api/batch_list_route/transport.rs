use super::credentials::text_field;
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
use betterlite_core::api::resource_sdk_settings::live_chains::LiveChainError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::BatchesApi;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::http::{HttpBatchesClient, HttpConstructor};
use betterlite_openai::batches::records::BatchPage;
use betterlite_openai::batches::sdk::{ClientSettings, Connection, TimeoutError};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use betterlite_prompts::arguments::json::Json;
use betterlite_provider::vertex_service_dispatch::{gateway::Gateway, native::NativeError};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

pub(crate) struct ProviderInput {
    pub(super) vertex: Option<(Gateway, JsonObject)>,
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
        vertex: None,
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
    secrets: &LiveSecrets,
    xai_settings: &XaiSettings,
    mut input: ProviderInput,
) -> Result<BatchListRouteResult, ProviderError> {
    let resolved = BatchProviderList {
        settings: settings.clone(),
        secrets: secrets.clone(),
    };
    let vertex = input.vertex.take();
    let mut request = provider_request(input);
    if let Some((_gateway, data)) = &vertex {
        request.api_base = text_field(data, "api_base");
        request.vertex_project = text_field(data, "vertex_project");
        request.vertex_location = text_field(data, "vertex_location");
        request.vertex_credentials = text_field(data, "vertex_credentials").map(Json::Text);
    }
    let gateway = vertex.map(|(gateway, _fields)| gateway);
    dispatch(client, xai_settings, &resolved, &request, gateway).await
}

pub(super) async fn dispatch(
    client: &ProxiedClient,
    xai_settings: &XaiSettings,
    resolved: &BatchProviderList,
    request: &BatchProviderListInput,
    vertex: Option<Gateway>,
) -> Result<BatchListRouteResult, ProviderError> {
    validate_batch_list_limit(request.limit).map_err(ProviderError::Limit)?;
    let result = resolved
        .run(request)
        .await
        .map_err(ProviderError::Prepare)?;
    let BatchProviderListCall {
        window,
        provider: provider_call,
    } = result.call;
    match provider_call {
        BatchListProviderCall::OpenAiCompatible(provider) => {
            run_openai_list(client, window, *provider).await
        }
        BatchListProviderCall::Xai(provider) => {
            run_xai_list(client, xai_settings, &resolved.secrets, window, *provider).await
        }
        BatchListProviderCall::Azure(_) => Err(ProviderError::Unsupported {
            provider: BatchListProvider::Azure.name().to_owned(),
        }),
        BatchListProviderCall::VertexAi(provider) => {
            let gateway = vertex.ok_or_else(|| ProviderError::Unsupported {
                provider: BatchListProvider::VertexAi.name().to_owned(),
            })?;
            Ok(gateway.list(window, *provider).await?)
        }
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
async fn xai_variable(
    secrets: &LiveSecrets,
    name: &'static str,
) -> Result<Option<SecretString>, ProviderError> {
    secrets.secret_str(name).await.map_err(|source| {
        let error = LiveChainError::Lookup { name, source };
        ProviderError::Prepare(BatchProviderListError::Secret(error))
    })
}

async fn run_xai_list(
    client: &ProxiedClient,
    settings: &XaiSettings,
    secrets: &LiveSecrets,
    window: BatchListWindow,
    provider: XaiBatchListCall,
) -> Result<BatchListRouteResult, ProviderError> {
    let timeout = window.timeout.duration().map_err(ProviderError::Timeout)?;
    let api_base = if provider.api_base.is_none() {
        xai_variable(secrets, "XAI_API_BASE")
            .await?
            .map(|text| text.expose_secret().to_owned())
    } else {
        None
    };
    let environment_key = if provider.api_key.is_none() && settings.xai_key.is_none() {
        xai_variable(secrets, "XAI_API_KEY").await?
    } else {
        None
    };
    let context = CallContext {
        api_base: provider.api_base.as_deref(),
        api_key: provider.api_key.as_ref(),
        timeout,
    };
    let limits = ApiLimits::default();
    XaiBatches {
        transport: client.clone(),
        settings: XaiSettings {
            api_base,
            environment_key,
            xai_key: settings.xai_key.clone(),
            generic_api_key: None,
        },
        limits: WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_event_bytes: limits.max_event_bytes,
            max_items: limits.max_items,
        },
    }
    .list_batches(context, window.after.as_deref(), window.limit)
    .await
    .map(BatchListRouteResult::from_xai_page)
    .map_err(ProviderError::Xai)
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
    Vertex(#[from] NativeError),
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
}
pub(crate) fn failure_status(error: &ProviderError) -> StatusCode {
    match error {
        ProviderError::Vertex(failure) => {
            StatusCode::from_u16(failure.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
        }
        ProviderError::Prepare(BatchProviderListError::Secret(_)) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        ProviderError::Limit(_) | ProviderError::Prepare(_) | ProviderError::Unsupported { .. } => {
            StatusCode::BAD_REQUEST
        }
        ProviderError::OpenAi(BatchesError::Sdk {
            source: SdkError::Status { status, .. },
        }) => StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        ProviderError::Xai(xai) => StatusCode::from_u16(xai.status_code().unwrap_or(500))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        ProviderError::Page(_) | ProviderError::OpenAi(_) | ProviderError::Timeout(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}
pub(crate) fn failure_response(error: &ProviderError) -> Response {
    let status = failure_status(error);
    if let ProviderError::Limit(limit) = error {
        return super::response::limit_failure(limit);
    }
    let code = status.as_u16().to_string();
    super::response::proxy_failure("internal_server_error", None, &code, &error.to_string())
}
