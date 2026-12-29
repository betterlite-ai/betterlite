use super::super::failure::CompletionFailure;
use super::super::request::{check_size, convert};
use crate::openai_base_config::Object;
use crate::text_completion_transport::sdk::SdkError;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::headers::affinity::add_provider_affinity_header;
use betterlite_models::headers::provider_specific::{self, ProviderSpecificHeader};
use http::HeaderValue;
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;

// Borrow the secret for the wire representation without making a plaintext copy.
#[derive(Serialize)]
#[serde(remote = "SecretString")]
struct HeaderText(#[serde(getter = "ExposeSecret::expose_secret")] str);

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct HeaderSecret(#[serde(serialize_with = "HeaderText::serialize")] pub SecretString);

impl PartialEq for HeaderSecret {
    fn eq(&self, other: &Self) -> bool {
        let bytes = self.0.expose_secret().as_bytes();
        bool::from(bytes.ct_eq(other.0.expose_secret().as_bytes()))
    }
}

pub fn attach(
    params: &Params,
    provider: &str,
    mut options: Object,
) -> Result<Object, CompletionFailure> {
    let values = |value: Option<&JsonValue>| {
        convert::<Option<IndexMap<String, String>>, _>(&value).map(Option::unwrap_or_default)
    };
    let mut headers = values(params.get("headers"))?;
    headers.extend(values(params.get("extra_headers"))?);
    let entries: Vec<ProviderSpecificHeader> = match params.get("provider_specific_header") {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(single @ JsonValue::Object(_)) => vec![convert(single)?],
        Some(list) => convert(list)?,
    };
    let scoped = provider_specific::provider_specific_headers(Some(&entries), Some(provider));
    headers.extend(scoped);
    if params.contains_key("provider_affinity_header") {
        headers = add_provider_affinity_header(&headers, &convert(params)?)
            .map_err(|error| CompletionFailure::new(400, None, error.to_string()))?;
    }
    let lengths = headers
        .iter()
        .map(|(key, value)| key.len().saturating_add(value.len()));
    check_size("extra_headers", lengths)?;
    if provider != "text-completion-inception" && !headers.is_empty() {
        let pairs = headers.into_iter().collect::<Vec<_>>();
        options.insert("extra_headers".to_owned(), convert(&pairs)?);
    }
    Ok(options)
}

pub(super) fn header_value(name: &str, value: &str) -> Result<HeaderValue, SdkError> {
    let mut field = HeaderValue::try_from(value).map_err(|source| SdkError::Other {
        message: format!("the {name} header value is not valid: {source}"),
    })?;
    field.set_sensitive(true);
    Ok(field)
}
