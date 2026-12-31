use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_file_create::TransportRequest;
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

pub(super) fn parse(
    args: &RequestMap,
    credentials: &ConfigCredentials,
) -> Result<Arguments, GenericError> {
    let mut data = serde_json::to_value(args).map_err(|error| plain_error(&error.to_string()))?;
    if let JsonValue::Object(map) = &mut data
        && let Some(name) = credentials
            .fill_missing(map)
            .map_err(|error| bad_request(error.to_string()))?
    {
        tracing::debug!(credential = %name, "unknown vector store credential");
    }
    bind(&data)
}

fn bad_request(message: String) -> GenericError {
    GenericError::from(ErrorClass::BadRequest(Box::new(
        ResponseDetails::for_provider(message, None, ""),
    )))
}

pub(super) fn bind<Args: DeserializeOwned>(fields: &JsonValue) -> Result<Args, GenericError> {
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

// Bind common keywords first. The remaining fields get a second path-aware decode so
// malformed operation-specific arguments name the field without quoting its value.
#[derive(Deserialize)]
pub(super) struct Arguments {
    pub(super) vector_store_id: String,
    pub(super) extra_headers: Option<BTreeMap<String, String>>,
    pub(super) timeout: Option<f64>,
    pub(super) custom_llm_provider: Option<String>,
    #[serde(flatten)]
    pub(super) fields: JsonValue,
}

pub(super) enum Collection {
    Create(Create),
    List(List),
}

impl Collection {
    pub(super) fn transport<'call>(&'call self, args: &'call Arguments) -> TransportRequest<'call> {
        let (kwargs, extra_query, extra_body) = match self {
            Self::Create(input) => (
                &input.kwargs,
                input.extra_query.as_ref(),
                input.extra_body.as_ref(),
            ),
            Self::List(input) => (&input.kwargs, input.extra_query.as_ref(), None),
        };
        TransportRequest {
            vector_store_id: &args.vector_store_id,
            extra_headers: args.extra_headers.as_ref(),
            extra_query,
            extra_body,
            timeout: args.timeout,
            custom_llm_provider: args.custom_llm_provider.as_deref(),
            kwargs,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Create {
    pub(super) file_id: String,
    pub(super) attributes: Option<Attributes>,
    pub(super) chunking_strategy: Option<RequestMap>,
    extra_query: Option<RequestMap>,
    extra_body: Option<RequestMap>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

#[derive(Deserialize)]
pub(super) struct List {
    pub(super) after: Option<String>,
    pub(super) before: Option<String>,
    pub(super) filter: Option<String>,
    pub(super) limit: Option<i64>,
    pub(super) order: Option<String>,
    extra_query: Option<RequestMap>,
    #[serde(flatten)]
    kwargs: RequestMap,
}

// Retrieve, content and delete bind exactly the same keywords.
#[derive(Deserialize)]
pub(super) struct Item {
    pub(super) file_id: String,
    #[serde(flatten)]
    pub(super) kwargs: RequestMap,
}

#[derive(Deserialize)]
pub(super) struct Update {
    pub(super) file_id: String,
    pub(super) attributes: Attributes,
    pub(super) extra_body: Option<RequestMap>,
    #[serde(flatten)]
    pub(super) kwargs: RequestMap,
}
