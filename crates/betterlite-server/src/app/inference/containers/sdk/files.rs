use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_file_endpoints::ContainerFileEndpoints;
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_file_endpoints::handler::ContainerConfigLookup as _;
use betterlite_core::api::container_file_list::asynchronous::alist_container_files;
use betterlite_core::api::container_file_list::{ContainerFileListDeps, ContainerFileListRequest};
use betterlite_core::api::container_file_upload::execution::{
    AsyncUploadExecutor, ContainerFileUploadCall,
};
use betterlite_core::api::container_file_upload::{
    ContainerFileUploadDeps, ContainerFileUploadRequest, aupload_container_file,
};
use betterlite_core::api::container_router_calls::types::{
    ContainerReply, ContainerRouteType, ContainerSdkError,
};
use betterlite_core::containers::container_request_parameters::ContainerProviderConfig;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::api::container_contracts::config::BaseContainerConfig;
use betterlite_openai::api::container_contracts::records::ContainerFileObject;
use betterlite_openai::containers::container_file_http::request::ParamValue;
use betterlite_openai::containers::container_file_http::{
    ContainerFileHttpCall, ContainerFileHttpError, ContainerFileReply, GenericContainerHandler,
};
use betterlite_sdk::router_container::stack::{Decoder, NoPreCall};
use betterlite_sdk::router_container::transport::AsyncTransport;

use super::Function::{Explicit, Generated};
use super::{Upstream, argument, encode, resource_request};

pub(super) async fn generated(
    sdk: &Upstream,
    endpoint: &str,
    call: &ContainerFileCall,
) -> Result<ContainerReply, ContainerSdkError> {
    let logging = sdk.logging(Generated(endpoint), call.litellm_call_id.as_deref())?;
    let handler = GenericContainerHandler {
        clients: sdk.pool(call.timeout)?,
        logging: NoPreCall,
    };
    ContainerFileEndpoints::new(&handler, &Decoder, &sdk.configs, &sdk.redactor)
        .map_err(|_error| argument("endpoint", "a container file operation"))?
        .acontainer_file_call(endpoint, call, &logging, sdk.timeout)
        .await
        .map_err(|failure| ContainerSdkError::Class(failure.class))
        .and_then(file_reply)
}

fn file_reply(reply: ContainerFileReply) -> Result<ContainerReply, ContainerSdkError> {
    match reply {
        ContainerFileReply::Bytes(bytes) => Ok(ContainerReply::Bytes(bytes)),
        ContainerFileReply::Raw(value) => Ok(ContainerReply::Json(value)),
        ContainerFileReply::List(list) => encode(list).map(ContainerReply::Json),
        ContainerFileReply::File(file) => encode(file).map(ContainerReply::Json),
        ContainerFileReply::Deleted(deleted) => encode(deleted).map(ContainerReply::Json),
    }
}

// The explicit functions receive these two fields in kwargs. Generated endpoints take them separately.
pub(super) fn file_logging(
    sdk: &Upstream,
    route: ContainerRouteType,
    call: &mut ContainerFileCall,
) -> Result<Mutex<LoggingState>, ContainerSdkError> {
    let logging = sdk.logging(Explicit(route), call.litellm_call_id.as_deref())?;
    if let Some(id) = call.litellm_call_id.take() {
        call.extra
            .insert("litellm_call_id".to_owned(), Json::Text(id));
    }
    if let Some(mock) = call.mock_response.take() {
        call.extra.insert("mock_response".to_owned(), mock);
    }
    Ok(logging)
}

pub(super) async fn direct_list(
    sdk: &Upstream,
    call: &ContainerFileCall,
    logging: &Mutex<LoggingState>,
) -> Result<JsonValue, ContainerSdkError> {
    let base = resource_request(call)?;
    let request = ContainerFileListRequest {
        container_id: base.container_id,
        after: call.after.as_deref(),
        limit: call.limit,
        order: call.order.as_deref(),
        timeout: call.timeout.map(|duration| duration.as_secs_f64()),
        api_key: base.api_key,
        api_base: base.api_base,
        api_version: base.api_version,
        custom_llm_provider: base.custom_llm_provider,
        extra_headers: base.extra_headers,
        extra_query: base.extra_query,
        extra_body: None,
        kwargs: &call.extra,
    };
    let deps = ContainerFileListDeps {
        logging,
        redactor: &sdk.redactor,
        request_timeout_seconds: sdk.timeout,
    };
    let clients = sdk.pool(call.timeout)?;
    let page = alist_container_files(&clients, &NoPreCall, &sdk.configs, deps, &request)
        .await
        .map_err(|failure| ContainerSdkError::Class(failure.class))?;
    encode(page)
}

pub(super) async fn direct_upload(
    sdk: &Upstream,
    call: &ContainerFileCall,
    logging: &Mutex<LoggingState>,
) -> Result<JsonValue, ContainerSdkError> {
    let request = upload_request(call)?;
    let deps = ContainerFileUploadDeps {
        logging,
        redactor: &sdk.redactor,
        request_timeout_seconds: sdk.timeout,
    };
    let uploaded = aupload_container_file(sdk, deps, &request)
        .await
        .map_err(|failure| ContainerSdkError::Class(failure.class))?;
    encode(uploaded)
}

fn upload_config(
    sdk: &Upstream,
    kind: ContainerProviderConfig,
) -> Result<&dyn BaseContainerConfig, ContainerFileHttpError> {
    let provider = match kind {
        ContainerProviderConfig::OpenAi => ProviderId::Openai,
        ContainerProviderConfig::Azure => ProviderId::Azure,
    };

    sdk.configs
        .container_config(provider)
        .ok_or(ContainerFileHttpError::ParamType {
            field: "custom_llm_provider",
            expected: "a configured container provider",
        })
}

fn upload_handler(
    sdk: &Upstream,
    seconds: f64,
) -> Result<GenericContainerHandler<AsyncTransport, NoPreCall>, ContainerFileHttpError> {
    let deadline = Duration::try_from_secs_f64(seconds).map_err(|_error| {
        ContainerFileHttpError::ParamType {
            field: "timeout",
            expected: "seconds",
        }
    })?;
    Ok(GenericContainerHandler {
        clients: AsyncTransport {
            client: sdk.client.clone(),
            deadline,
        },
        logging: NoPreCall,
    })
}

impl AsyncUploadExecutor for Upstream {
    type Failure = ContainerFileHttpError;

    async fn aupload(
        &self,
        call: &ContainerFileUploadCall<'_>,
    ) -> Result<ContainerFileObject, Self::Failure> {
        let config = upload_config(self, call.provider_config)?;
        let handler = upload_handler(self, call.timeout_seconds)?;
        let params = serde_json::to_vec(call.litellm_params)
            .and_then(|encoded| serde_json::from_slice(&encoded))
            .map_err(|source| ContainerFileHttpError::Json { source })?;
        let values = BTreeMap::from([(
            "container_id".to_owned(),
            ParamValue::Text(call.container_id.to_owned()),
        )]);
        let http = ContainerFileHttpCall {
            endpoint_name: call.endpoint_name,
            config,
            litellm_params: &params,
            logging: call.logging,
            extra_headers: call.extra_headers,
            extra_query: call.extra_query,
            timeout: Some(handler.clients.deadline),
            values: &values,
            file: Some(call.file),
            blocking_client: None,
            async_client: None,
        };
        let ContainerFileReply::File(file) = handler.ahandle(&http).await? else {
            return Err(ContainerFileHttpError::ParamType {
                field: "reply",
                expected: "a container file",
            });
        };
        Ok(file)
    }
}

fn upload_request(
    call: &ContainerFileCall,
) -> Result<ContainerFileUploadRequest<'_>, ContainerSdkError> {
    let file = call
        .file
        .as_ref()
        .ok_or_else(|| argument("file", "an upload"))?;
    let base = resource_request(call)?;
    Ok(ContainerFileUploadRequest {
        container_id: base.container_id,
        file,
        timeout: call.timeout.map(|duration| duration.as_secs_f64()),
        api_key: base.api_key,
        api_base: base.api_base,
        api_version: base.api_version,
        custom_llm_provider: base.custom_llm_provider,
        extra_headers: base.extra_headers,
        extra_query: base.extra_query,
        extra_body: None,
        kwargs: &call.extra,
    })
}
