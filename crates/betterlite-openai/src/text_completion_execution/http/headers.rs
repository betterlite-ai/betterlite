use super::super::{
    failure::CompletionFailure,
    request::{convert, invalid},
};
use crate::openai_base_config::Object;
use crate::text_completion_transport::sdk::SdkError;
use betterlite_context::non_default_params::Params;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::{
    controls::json_value::JsonValue,
    headers::{
        affinity::add_provider_affinity_header,
        provider_specific::{ProviderSpecificHeader, provider_specific_headers},
    },
};
use http::HeaderValue;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize, Serializer};
use subtle::ConstantTimeEq as _;

#[derive(Debug, Clone, Deserialize)]
#[serde(transparent)]
pub struct HeaderSecret(pub SecretString);

impl Serialize for HeaderSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.expose_secret())
    }
}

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
    headers.extend(provider_specific_headers(Some(&entries), Some(provider)));
    if params.contains_key("provider_affinity_header") {
        headers = add_provider_affinity_header(&headers, &convert(params)?).map_err(invalid)?;
    }
    let bytes = headers.iter().try_fold(
        TransportLimits::DEFAULT.header_bytes,
        |left, (key, value)| left.checked_sub(key.len())?.checked_sub(value.len()),
    );
    if headers.len() > 256 || bytes.is_none() {
        return Err(invalid("extra_headers exceeds 256 fields or 64 KiB"));
    }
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
