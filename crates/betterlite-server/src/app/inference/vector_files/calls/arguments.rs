use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_file_create::{
    CreateFileRequest, ListFileRequest, TransportRequest,
};
use betterlite_core::api::vector_file_read::service::ReadCall;
use betterlite_core::api::vector_file_write::{FileUpdateRequest, FileWriteRequest};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_openai::api::vector_file_contracts::records::Attributes;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;

use crate::api::vector_search_routes::registry::ConfigCredentials;

pub(super) fn fields(
    args: &RequestMap,
    credentials: &ConfigCredentials,
) -> Result<JsonValue, GenericError> {
    let mut data = serde_json::to_value(args).map_err(|error| plain_error(&error.to_string()))?;
    if let JsonValue::Object(map) = &mut data
        && let Some(name) = credentials
            .fill_missing(map)
            .map_err(|error| bad_request(error.to_string()))?
    {
        tracing::debug!(credential = %name, "unknown vector store credential");
    }
    Ok(data)
}

fn bad_request(message: String) -> GenericError {
    GenericError::from(ErrorClass::BadRequest(Box::new(
        ResponseDetails::for_provider(message, None, ""),
    )))
}

pub(super) fn bind<Args: DeserializeOwned>(fields: JsonValue) -> Result<Args, GenericError> {
    serde_path_to_error::deserialize(fields).map_err(|error| {
        // A type mismatch can quote the offending value, so only expose the field name.
        let field = error.path().iter().find_map(|part| match part {
            Segment::Map { key } => Some(key.as_str()),
            Segment::Seq { .. } | Segment::Enum { .. } | Segment::Unknown => None,
        });
        let message = field.map_or_else(
            || error.inner().to_string(),
            |name| format!("invalid vector store file argument: {name}"),
        );
        bad_request(message)
    })
}

#[derive(Deserialize)]
pub(super) struct Create {
    vector_store_id: String,
    file_id: String,
    attributes: Option<Attributes>,
    chunking_strategy: Option<RequestMap>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_query: Option<RequestMap>,
    extra_body: Option<RequestMap>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

impl Create {
    pub(super) fn request(&self) -> CreateFileRequest<'_> {
        CreateFileRequest {
            transport: TransportRequest {
                vector_store_id: &self.vector_store_id,
                extra_headers: self.extra_headers.as_ref(),
                extra_query: self.extra_query.as_ref(),
                extra_body: self.extra_body.as_ref(),
                timeout: self.timeout,
                custom_llm_provider: self.custom_llm_provider.as_deref(),
                kwargs: &self.kwargs,
            },
            file_id: &self.file_id,
            attributes: self.attributes.as_ref(),
            chunking_strategy: self.chunking_strategy.as_ref(),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct List {
    vector_store_id: String,
    after: Option<String>,
    before: Option<String>,
    filter: Option<String>,
    limit: Option<i64>,
    order: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_query: Option<RequestMap>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

impl List {
    pub(super) fn request(&self) -> ListFileRequest<'_> {
        ListFileRequest {
            transport: TransportRequest {
                vector_store_id: &self.vector_store_id,
                extra_headers: self.extra_headers.as_ref(),
                extra_query: self.extra_query.as_ref(),
                extra_body: None,
                timeout: self.timeout,
                custom_llm_provider: self.custom_llm_provider.as_deref(),
                kwargs: &self.kwargs,
            },
            after: self.after.as_deref(),
            before: self.before.as_deref(),
            filter: self.filter.as_deref(),
            limit: self.limit,
            order: self.order.as_deref(),
        }
    }
}

// Retrieve, content and delete bind exactly the same keywords.
#[derive(Deserialize)]
pub(super) struct Item {
    vector_store_id: String,
    file_id: String,
    extra_headers: Option<BTreeMap<String, String>>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

impl Item {
    pub(super) fn read(&self) -> ReadCall<'_> {
        ReadCall {
            vector_store_id: &self.vector_store_id,
            file_id: &self.file_id,
            extra_headers: self.extra_headers.as_ref(),
            timeout: self.timeout,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        }
    }

    pub(super) fn delete(&self) -> FileWriteRequest<'_> {
        FileWriteRequest {
            vector_store_id: &self.vector_store_id,
            file_id: &self.file_id,
            extra_headers: self.extra_headers.as_ref(),
            timeout: self.timeout,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Update {
    vector_store_id: String,
    file_id: String,
    attributes: Attributes,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<RequestMap>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

impl Update {
    pub(super) fn request(&self) -> FileUpdateRequest<'_> {
        FileUpdateRequest {
            write: FileWriteRequest {
                vector_store_id: &self.vector_store_id,
                file_id: &self.file_id,
                extra_headers: self.extra_headers.as_ref(),
                timeout: self.timeout,
                custom_llm_provider: self.custom_llm_provider.as_deref(),
                kwargs: &self.kwargs,
            },
            attributes: Some(&self.attributes),
            extra_body: self.extra_body.as_ref(),
        }
    }
}
