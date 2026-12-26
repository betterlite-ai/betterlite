mod upload;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_create_list::handler::GenericCollectionHandler;
use betterlite_core::api::container_create_list::{
    ContainerCallDeps, ContainerCreateCall, ContainerListCall, acreate_container, alist_containers,
};
use betterlite_core::api::container_file_endpoints::ContainerFileEndpoints;
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_file_list::asynchronous::alist_container_files;
use betterlite_core::api::container_file_list::{ContainerFileListDeps, ContainerFileListRequest};
use betterlite_core::api::container_file_upload::{
    ContainerFileUploadDeps, ContainerFileUploadRequest, aupload_container_file,
};
use betterlite_core::api::container_resource_http::ContainerResourceHandler;
use betterlite_core::api::container_resource_ops::{
    ContainerOperationRequest, ContainerOperations,
};
use betterlite_core::api::container_router_calls::types::{ContainerReply, ContainerSdkError};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::containers::container_file_http::{
    ContainerFileReply, GenericContainerHandler,
};
use betterlite_redact::secret::Redactor;
use serde::Serialize;

use super::keys::{
    CONTAINER_ID, FILE, LITELLM_CALL_ID, LITELLM_METADATA, MOCK_RESPONSE, OBJECT, TEXT, UPLOAD,
};
use super::sdk::ContainerSdk;
use super::stack::{Configs, Decoder, NoPreCall, SessionClock, SessionIds, logging_state};
use super::transport::AsyncTransport;
use crate::call_wrapper::error::plain_error;

pub struct ContainerClient {
    pub configs: Configs,
    pub transport: AsyncTransport,
    pub timeout_seconds: f64,
    pub redactor: Arc<Redactor>,
    pub clock: SessionClock,
}

type Reply = Result<JsonValue, ContainerSdkError>;

fn encode<T: Serialize>(value: &T) -> Reply {
    serde_json::to_value(value).map_err(|_error| ContainerSdkError::Argument {
        key: String::from("reply"),
        expected: "a JSON value",
    })
}

impl ContainerClient {
    fn logging(
        &self,
        name: &str,
        id: Option<&str>,
    ) -> Result<Mutex<LoggingState>, ContainerSdkError> {
        logging_state(name, id, &self.redactor, &SessionIds, &self.clock)
            .map_err(|error| ContainerSdkError::Class(plain_error(&error.to_string())))
    }

    fn collection<'call>(
        &'call self,
        logging: &'call Mutex<LoggingState>,
    ) -> (
        GenericCollectionHandler<AsyncTransport, NoPreCall>,
        ContainerCallDeps<'call>,
    ) {
        let handler = GenericCollectionHandler {
            source: self.transport.clone(),
            hook: NoPreCall,
        };
        let deps = ContainerCallDeps {
            logging,
            redactor: &self.redactor,
            request_timeout_seconds: self.timeout_seconds,
        };
        (handler, deps)
    }

    async fn resource(&self, call: &ContainerFileCall, operation: Resource) -> Reply {
        let request = resource_request(call)?;
        let name = match operation {
            Resource::Retrieve => "retrieve_container",
            Resource::Delete => "delete_container",
        };
        let logging = self.logging(name, request.litellm_call_id)?;
        let handler = ContainerResourceHandler {
            clients: self.transport.clone(),
            logging: NoPreCall,
        };
        let operations = ContainerOperations {
            handler: &handler,
            decoder: &Decoder,
            configs: &self.configs,
            logging: &logging,
            redactor: &self.redactor,
            request_timeout_seconds: self.timeout_seconds,
        };
        match operation {
            Resource::Retrieve => operations
                .aretrieve_container(&request)
                .await
                .map_err(|error| ContainerSdkError::Class(error.class))
                .and_then(|value| encode(&value)),
            Resource::Delete => operations
                .adelete_container(&request)
                .await
                .map_err(|error| ContainerSdkError::Class(error.class))
                .and_then(|value| encode(&value)),
        }
    }
}

#[derive(Clone, Copy)]
enum Resource {
    Retrieve,
    Delete,
}

fn required_id(call: &ContainerFileCall) -> Result<&str, ContainerSdkError> {
    call.container_id
        .as_deref()
        .ok_or_else(|| ContainerSdkError::Argument {
            key: String::from(CONTAINER_ID),
            expected: TEXT,
        })
}

fn resource_request(
    call: &ContainerFileCall,
) -> Result<ContainerOperationRequest<'_>, ContainerSdkError> {
    let metadata = match call.extra.get(LITELLM_METADATA) {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null) | None => None,
        Some(Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Bool(_)) => {
            return Err(ContainerSdkError::Argument {
                key: String::from(LITELLM_METADATA),
                expected: OBJECT,
            });
        }
    };
    Ok(ContainerOperationRequest {
        container_id: required_id(call)?,
        timeout: call.timeout,
        api_key: call.api_key.clone(),
        api_base: call.api_base.as_deref(),
        api_version: call.api_version.as_deref(),
        custom_llm_provider: Some(&call.custom_llm_provider),
        extra_headers: call.extra_headers.as_ref(),
        extra_query: call.extra_query.as_ref(),
        extra_body: None,
        litellm_call_id: call.litellm_call_id.as_deref(),
        litellm_metadata: metadata,
        mock_response: call.mock_response.as_ref(),
        extras: Some(&call.extra),
    })
}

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
        file_kwargs(&mut $call);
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

#[async_trait]
impl ContainerSdk for ContainerClient {
    async fn create(&self, call: ContainerCreateCall) -> Reply {
        let logging = self.logging("create_container", call.litellm_call_id.as_deref())?;
        let (handler, deps) = self.collection(&logging);
        let created = acreate_container(&handler, &self.configs, deps, &call)
            .await
            .map_err(|error| ContainerSdkError::Class(error.class))?;
        encode(&created)
    }

    async fn list(&self, call: ContainerListCall) -> Reply {
        let logging = self.logging("list_containers", call.litellm_call_id.as_deref())?;
        let (handler, deps) = self.collection(&logging);
        let page = alist_containers(&handler, &self.configs, deps, &call)
            .await
            .map_err(|error| ContainerSdkError::Class(error.class))?;
        encode(&page)
    }

    async fn retrieve(&self, call: ContainerFileCall) -> Reply {
        self.resource(&call, Resource::Retrieve).await
    }

    async fn delete(&self, call: ContainerFileCall) -> Reply {
        self.resource(&call, Resource::Delete).await
    }

    async fn file_call(
        &self,
        endpoint: &str,
        call: ContainerFileCall,
    ) -> Result<ContainerReply, ContainerSdkError> {
        let handler = GenericContainerHandler {
            clients: self.transport.clone(),
            logging: NoPreCall,
        };
        let endpoints =
            ContainerFileEndpoints::new(&handler, &Decoder, &self.configs, &self.redactor)
                .map_err(|error| ContainerSdkError::Class(plain_error(&error.to_string())))?;
        let logging = self.logging(endpoint, call.litellm_call_id.as_deref())?;
        let reply = endpoints
            .acontainer_file_call(endpoint, &call, &logging, self.timeout_seconds)
            .await
            .map_err(|error| ContainerSdkError::Class(error.class))?;
        let value = match reply {
            ContainerFileReply::Bytes(bytes) => return Ok(ContainerReply::Bytes(bytes)),
            ContainerFileReply::List(page) => encode(&page)?,
            ContainerFileReply::File(file) => encode(&file)?,
            ContainerFileReply::Deleted(deleted) => encode(&deleted)?,
            ContainerFileReply::Raw(value) => value,
        };
        Ok(ContainerReply::Json(value))
    }

    async fn list_files(&self, mut call: ContainerFileCall) -> Reply {
        let logging = self.logging("list_container_files", call.litellm_call_id.as_deref())?;
        let (deps, request) = explicit_file_call!(
            self, logging, call, ContainerFileListDeps, ContainerFileListRequest,
            after: call.after.as_deref(),
            limit: call.limit,
            order: call.order.as_deref(),
        );
        let page =
            alist_container_files(&self.transport, &NoPreCall, &self.configs, deps, &request)
                .await
                .map_err(|error| ContainerSdkError::Class(error.class))?;
        encode(&page)
    }

    async fn upload_file(&self, mut call: ContainerFileCall) -> Reply {
        let logging = self.logging("upload_container_file", call.litellm_call_id.as_deref())?;
        let (deps, request) = explicit_file_call!(
            self, logging, call, ContainerFileUploadDeps, ContainerFileUploadRequest,
            file: call.file.as_ref().ok_or_else(|| ContainerSdkError::Argument {
                key: String::from(FILE),
                expected: UPLOAD,
            })?,
        );
        let uploaded = aupload_container_file(self, deps, &request)
            .await
            .map_err(|error| ContainerSdkError::Class(error.class))?;
        encode(&uploaded)
    }
}
