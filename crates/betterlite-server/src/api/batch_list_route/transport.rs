use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::xai_identity::Settings as XaiSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::limit::validate_batch_list_limit;
use betterlite_core::api::batch_list_route::page::{BatchListPageError, BatchListRouteResult};
use betterlite_core::api::batch_provider_list::call::BatchListProviderCall;
use betterlite_core::api::batch_provider_list::{
    BatchListProvider, BatchProviderList, BatchProviderListInput,
};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::http::HttpConstructor;
use betterlite_openai::batches::sdk::{ClientSettings, Connection};
use betterlite_openai::batches::{BatchOperation, BatchesApi};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use secrecy::SecretString;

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
    xai_settings: &XaiSettings,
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
    match call.provider {
        BatchListProviderCall::OpenAiCompatible(provider) => {
            let connection = Connection {
                is_async: true,
                settings: ClientSettings {
                    api_key: provider.api_key,
                    api_base: Some(provider.api_base),
                    timeout: Some(call.window.timeout),
                    max_retries: provider.max_retries,
                    organization: provider.organization,
                },
                client: None,
            };
            let page = batches_api(client)
                .list_batches(connection, call.window.after.as_deref(), call.window.limit)
                .await
                .map_err(ProviderError::OpenAi)?;
            BatchListRouteResult::from_openai_page(page).map_err(ProviderError::Page)
        }
        BatchListProviderCall::Xai(provider) => {
            let batches = XaiBatches {
                transport: client.clone(),
                settings: xai_settings.clone(),
                limits: decode_limits,
            };
            let timeout = call
                .window
                .timeout
                .duration()
                .map_err(|error| ProviderError::Timeout(error.to_string()))?;
            let context = CallContext {
                api_base: provider.api_base.as_deref(),
                api_key: provider.api_key.as_ref(),
                timeout,
            };
            batches
                .list_batches(context, call.window.after.as_deref(), call.window.limit)
                .await
                .map(BatchListRouteResult::from_xai_page)
                .map_err(ProviderError::Xai)
        }
        BatchListProviderCall::Azure(_) => Err(ProviderError::Unsupported {
            provider: BatchListProvider::Azure.name().to_owned(),
        }),
        BatchListProviderCall::VertexAi(_) => Err(ProviderError::Unsupported {
            provider: BatchListProvider::VertexAi.name().to_owned(),
        }),
    }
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
    Limit(#[from] betterlite_core::api::batch_list_route::limit::BatchListLimitError),
    #[error(transparent)]
    Prepare(#[from] betterlite_core::api::batch_provider_list::error::BatchProviderListError),
    #[error(transparent)]
    OpenAi(#[from] BatchesError),
    #[error(transparent)]
    Page(#[from] BatchListPageError),
    #[error(transparent)]
    Xai(#[from] XaiBatchesError),
    #[error("batch listing provider {provider} is unavailable")]
    Unsupported { provider: String },
    #[error("the provider timeout is invalid: {0}")]
    Timeout(String),
}

pub(crate) fn failure_response(error: ProviderError) -> Response {
    let (status, error_type, param, code) = match &error {
        ProviderError::Limit(limit) => (400, "invalid_request_error", "limit", "400"),
        ProviderError::Prepare(_) => (400, "bad_request", "None", "400"),
        ProviderError::OpenAi(BatchesError::Sdk {
            source:
                SdkError::Status {
                    status,
                    error_type,
                    param,
                    code,
                    message: _,
                },
        }) => (
            *status,
            error_type.as_str(),
            param.as_deref().unwrap_or("None"),
            code.as_deref().unwrap_or("None"),
        ),
        ProviderError::Xai(XaiBatchesError::Status { status, .. }) => {
            (*status, "provider_error", "None", "None")
        }
        ProviderError::Xai(XaiBatchesError::MissingApiKey) => (401, "auth_error", "None", "401"),
        ProviderError::Xai(XaiBatchesError::InputFileRequired) => {
            (400, "bad_request", "None", "400")
        }
        ProviderError::Unsupported { .. } => (400, "bad_request", "None", "400"),
        ProviderError::Page(_)
        | ProviderError::OpenAi(_)
        | ProviderError::Xai(_)
        | ProviderError::Timeout(_) => (500, "internal_server_error", "None", "500"),
    };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(ProviderErrorBody {
            error: ProviderErrorFields {
                message: error.to_string(),
                error_type: error_type.to_owned(),
                param: param.to_owned(),
                code: code.to_owned(),
            },
        }),
    )
        .into_response()
}

#[derive(serde::Serialize)]
struct ProviderErrorBody {
    error: ProviderErrorFields,
}

#[derive(serde::Serialize)]
struct ProviderErrorFields {
    message: String,
    #[serde(rename = "type")]
    error_type: String,
    param: String,
    code: String,
}
