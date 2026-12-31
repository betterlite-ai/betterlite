use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_file_create::TransportRequest;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_file_contracts::records::Attributes;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;

use super::catalog::ModelHint;
use super::{FileRoute, selected_credential};
use crate::credentials::registry::CredentialRegistry;

pub(super) fn parse(
    route: FileRoute,
    args: &RequestMap,
    credentials: &CredentialRegistry,
    hint: Option<&ModelHint>,
) -> Result<Arguments, GenericError> {
    let mut fields = args.clone();
    fill_missing(&mut fields, credentials)?;
    // list_data copies query parameters as text.
    if route == FileRoute::List
        && let Some(Json::Text(limit)) = fields.get("limit")
    {
        let number = limit
            .parse::<i64>()
            .map_err(|_| bad_request("limit must be an integer".to_owned()))?;
        fields.insert(
            "limit".to_owned(),
            Json::Number(serde_json::Number::from(number)),
        );
    }
    if let Some(resolved) = hint {
        resolved.bind(&mut fields);
    }
    let data = serde_json::to_value(fields).map_err(|error| plain_error(&error.to_string()))?;
    bind(&data)
}

fn fill_missing(
    fields: &mut RequestMap,
    credentials: &CredentialRegistry,
) -> Result<(), GenericError> {
    if let Some(value) = fields
        .get("litellm_credential_name")
        .filter(|item| **item != Json::Null)
    {
        let Json::Text(name) = value else {
            return Err(bad_request(
                "litellm_credential_name must be a string".to_owned(),
            ));
        };
        if let Some(values) = selected_credential(credentials, name) {
            for (key, field) in values {
                fields.entry(key).or_insert(field);
            }
        } else if !name.is_empty() {
            tracing::warn!(credential = %name, "unknown vector store credential");
        }
    }
    Ok(())
}

impl ModelHint {
    fn bind(&self, fields: &mut RequestMap) {
        fields.insert("model".to_owned(), Json::Text(self.model.clone()));
        if let Some(base) = &self.base {
            fields.insert("api_base".to_owned(), Json::Text(base.clone()));
        } else {
            fields.shift_remove("api_base");
        }
        if let Some(key) = &self.key {
            fields.insert(
                "api_key".to_owned(),
                Json::Text(key.expose_secret().to_owned()),
            );
        } else {
            fields.shift_remove("api_key");
        }
    }
}

pub(super) fn bad_request(message: String) -> GenericError {
    GenericError::from(ErrorClass::BadRequest(Box::new(
        ResponseDetails::for_provider(message, None, ""),
    )))
}

pub(super) fn bind<Args>(fields: &JsonValue) -> Result<Args, GenericError>
where
    Args: DeserializeOwned,
{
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

// Decode common and operation-specific keywords separately to preserve the failing field's path.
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
