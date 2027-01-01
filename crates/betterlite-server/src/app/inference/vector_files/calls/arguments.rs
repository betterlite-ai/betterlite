use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_file_contracts::records::Attributes;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::fields::field;
use betterlite_sdk::router_call_contract::error::GenericError;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_path_to_error::Segment;

use super::catalog::ModelHint;
use super::{FileRoute, public_argument, selected_credential};
use crate::credentials::registry::CredentialRegistry;
use crate::state::request_setup::snapshot;

pub(super) fn parse(
    route: FileRoute,
    args: &RequestMap,
    credentials: &CredentialRegistry,
    hint: Option<&ModelHint>,
) -> Result<Arguments, GenericError> {
    let mut fields = args.clone();
    let mut named_key = fill_missing(&mut fields, credentials)?;
    // list_data copies query parameters as text.
    if route == FileRoute::List
        && let Some(Json::Text(limit)) = fields.get("limit")
    {
        let number = limit
            .parse::<i64>()
            .map_err(|error| bad_request(format!("limit must be an integer: {error}")))?;
        let value = Json::Number(serde_json::Number::from(number));
        fields.insert("limit".to_owned(), value);
    }
    if let Some(selected) = hint {
        if let Some(model) = &selected.concrete_model {
            named_key = None;
            fields.shift_remove("api_key");
            fields.shift_remove("api_base");
            fields.insert("model".to_owned(), Json::Text(model.clone()));
        }
        if let Some(base) = &selected.base {
            fields.insert("api_base".to_owned(), Json::Text(base.clone()));
        }
    }
    let data = serde_json::to_value(fields).map_err(|error| plain_error(&error.to_string()))?;
    let mut input: Arguments = bind(&data)?;
    if let Some(headers) = hint.and_then(|selected| selected.headers.as_ref()) {
        let values = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()));
        input.extra_headers = Some(values.collect());
    }
    input.api_key = hint
        .and_then(|selected| selected.key.clone())
        .or(input.api_key)
        .or(named_key);
    Ok(input)
}

fn fill_missing(
    fields: &mut RequestMap,
    credentials: &CredentialRegistry,
) -> Result<Option<SecretString>, GenericError> {
    let Some(name) = field::<String>(fields, "litellm_credential_name")
        .map_err(|error| bad_request(error.to_string()))?
    else {
        return Ok(None);
    };
    let Some(item) = selected_credential(credentials, &name) else {
        if !name.is_empty() {
            tracing::warn!(credential = %name, "unknown vector store credential");
        }
        return Ok(None);
    };
    let mut values = snapshot(&[item]).values(&name);
    let named_key = if fields.contains_key("api_key") {
        None
    } else {
        field::<String>(&values, "api_key")
            .map_err(|error| bad_request(error.to_string()))?
            .map(SecretString::from)
    };
    values.shift_remove("api_key");
    for (key, value) in values {
        fields.entry(key).or_insert(value);
    }
    Ok(named_key)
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
    pub(super) api_key: Option<SecretString>,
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

#[derive(Deserialize)]
#[serde(from = "RequestMap")]
pub(super) struct PublicKwargs(pub(super) RequestMap);

impl From<RequestMap> for PublicKwargs {
    fn from(mut fields: RequestMap) -> Self {
        fields.retain(|name, value| public_argument(name, value));
        Self(fields)
    }
}

#[derive(Deserialize)]
pub(super) struct Create {
    pub(super) file_id: String,
    pub(super) attributes: Option<Attributes>,
    pub(super) chunking_strategy: Option<RequestMap>,
    pub(super) extra_query: Option<RequestMap>,
    pub(super) extra_body: Option<RequestMap>,
    #[serde(flatten)]
    pub(super) kwargs: PublicKwargs,
}

#[derive(Deserialize)]
pub(super) struct List {
    pub(super) after: Option<String>,
    pub(super) before: Option<String>,
    pub(super) filter: Option<String>,
    pub(super) limit: Option<i64>,
    pub(super) order: Option<String>,
    pub(super) extra_query: Option<RequestMap>,
    #[serde(flatten)]
    pub(super) kwargs: PublicKwargs,
}

#[derive(Deserialize)]
pub(super) struct Item {
    pub(super) file_id: String,
    #[serde(flatten)]
    pub(super) kwargs: PublicKwargs,
}

#[derive(Deserialize)]
pub(super) struct Update {
    pub(super) file_id: String,
    pub(super) attributes: Attributes,
    pub(super) extra_body: Option<RequestMap>,
    #[serde(flatten)]
    pub(super) kwargs: PublicKwargs,
}
