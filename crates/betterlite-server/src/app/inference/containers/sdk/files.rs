use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_file_list::asynchronous::alist_container_files;
use betterlite_core::api::container_file_list::{ContainerFileListDeps, ContainerFileListRequest};
use betterlite_core::api::container_file_upload::{
    ContainerFileUploadDeps, ContainerFileUploadRequest, aupload_container_file,
};
use betterlite_core::api::container_router_calls::types::{ContainerRouteType, ContainerSdkError};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_container::stack::NoPreCall;

use super::{Upstream, argument, encode, resource_request};

const UPLOAD_TIMEOUT: Duration = Duration::from_secs(DEFAULT_TIMEOUT_SECONDS);

// The explicit functions receive these two fields in kwargs. Generated endpoints take them separately.
pub(super) fn file_logging(
    sdk: &Upstream,
    route: ContainerRouteType,
    call: &mut ContainerFileCall,
) -> Result<Mutex<LoggingState>, ContainerSdkError> {
    let logging = sdk.logging(route, call.litellm_call_id.as_deref())?;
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
        redactor: &sdk.state.redactor,
        request_timeout_seconds: sdk.timeout,
    };
    let clients = sdk.pool(call.timeout)?;
    let page = alist_container_files(&clients, &NoPreCall, &sdk.configs(), deps, &request)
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
        redactor: &sdk.state.redactor,
        request_timeout_seconds: sdk.timeout,
    };
    let timeout = call.timeout.unwrap_or(UPLOAD_TIMEOUT);
    let executor = sdk.client(Some(timeout))?;
    let uploaded = aupload_container_file(&executor, deps, &request)
        .await
        .map_err(|failure| ContainerSdkError::Class(failure.class))?;
    encode(uploaded)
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
