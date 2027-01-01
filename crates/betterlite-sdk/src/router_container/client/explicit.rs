use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_file_list::asynchronous::alist_container_files;
use betterlite_core::api::container_file_list::{ContainerFileListDeps, ContainerFileListRequest};
use betterlite_core::api::container_file_upload::{
    ContainerFileUploadDeps, ContainerFileUploadRequest, aupload_container_file,
};
use betterlite_core::api::container_router_calls::types::ContainerSdkError;
use betterlite_models::decisions::Json;

use super::super::keys::{FILE, LITELLM_CALL_ID, MOCK_RESPONSE, UPLOAD};
use super::super::stack::NoPreCall;
use super::{ContainerClient, Reply, encode, required_id};

// The explicit list and upload functions read mock_response and the logging id from kwargs.
fn file_kwargs(call: &mut ContainerFileCall) {
    if let Some(mock) = call.mock_response.take() {
        call.extra.insert(String::from(MOCK_RESPONSE), mock);
    }
    if let Some(id) = &call.litellm_call_id {
        call.extra
            .insert(String::from(LITELLM_CALL_ID), Json::Text(id.clone()));
    }
}

macro_rules! explicit_file_call {
    ($client:ident, $logging:ident, $call:ident, $deps:ident, $request:ident, $($field:ident: $value:expr),+ $(,)?) => {{
        let deps = $deps {
            logging: &$logging,
            redactor: &$client.redactor,
            request_timeout_seconds: $client.timeout_seconds,
        };
        let request = $request {
            container_id: required_id(&$call)?,
            $($field: $value,)+
            timeout: $call.timeout.map(|duration| duration.as_secs_f64()),
            api_key: $call.api_key.clone(),
            api_base: $call.api_base.as_deref(),
            api_version: $call.api_version.as_deref(),
            custom_llm_provider: Some(&$call.custom_llm_provider),
            extra_headers: $call.extra_headers.as_ref(),
            extra_query: $call.extra_query.as_ref(),
            extra_body: None,
            kwargs: &$call.extra,
        };
        (deps, request)
    }};
}

#[derive(Clone, Copy)]
pub(super) enum ExplicitFile {
    List,
    Upload,
}

impl ExplicitFile {
    pub(super) async fn run(self, client: &ContainerClient, mut call: ContainerFileCall) -> Reply {
        let name = match self {
            Self::List => "list_container_files",
            Self::Upload => "upload_container_file",
        };
        let logging = client.logging(name, call.litellm_call_id.as_deref())?;
        file_kwargs(&mut call);
        match self {
            Self::List => {
                let (deps, request) = explicit_file_call!(
                    client, logging, call, ContainerFileListDeps, ContainerFileListRequest,
                    after: call.after.as_deref(),
                    limit: call.limit,
                    order: call.order.as_deref(),
                );
                let transport = &client.transport;
                alist_container_files(transport, &NoPreCall, &client.configs, deps, &request)
                    .await
                    .map_err(|error| ContainerSdkError::Class(error.class))
                    .and_then(|page| encode(&page))
            }
            Self::Upload => {
                let (deps, request) = explicit_file_call!(
                    client, logging, call, ContainerFileUploadDeps, ContainerFileUploadRequest,
                    file: call.file.as_ref().ok_or_else(|| ContainerSdkError::Argument {
                        key: String::from(FILE),
                        expected: UPLOAD,
                    })?,
                );
                aupload_container_file(client, deps, &request)
                    .await
                    .map_err(|error| ContainerSdkError::Class(error.class))
                    .and_then(|file| encode(&file))
            }
        }
    }
}
