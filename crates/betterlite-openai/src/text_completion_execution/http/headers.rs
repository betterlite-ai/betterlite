use std::iter::repeat;

use super::super::failure::CompletionFailure;
use super::super::request::{check_size, convert};
use super::{HttpCompletionConstructor, HttpCompletionSdk};
use crate::text_completion_transport::sdk::{ClientConstructor, SdkArguments, SdkError};
use betterlite_context::non_default_params::Params;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::headers::affinity::add_provider_affinity_header;
use http::HeaderValue;
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_with::{OneOrMany, serde_as};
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

pub type Headers = IndexMap<String, HeaderSecret>;

#[serde_as]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ScopedHeaders {
    pub headers: Option<Headers>,
    #[serde_as(as = "Option<OneOrMany<_>>")]
    provider_specific_header: Option<Vec<ProviderHeader>>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderHeader {
    custom_llm_provider: String,
    extra_headers: Headers,
}

impl ScopedHeaders {
    pub fn prepare(
        &self,
        extra: Option<&Headers>,
        params: &Params,
        provider: &str,
    ) -> Result<Headers, CompletionFailure> {
        let mut headers = self.headers.clone().unwrap_or_default();
        headers.extend(extra.cloned().into_iter().flatten());
        let entries = self.provider_specific_header.iter().flatten();
        for entry in entries.filter(|entry| {
            entry
                .custom_llm_provider
                .split(',')
                .any(|scope| scope.trim() == provider)
        }) {
            headers.extend(entry.extra_headers.clone());
        }
        if params.contains_key("provider_affinity_header") {
            // Affinity needs the existing names to detect a collision, and only returns one new value.
            let names = headers.keys().cloned().zip(repeat(String::new())).collect();
            let mut merged = add_provider_affinity_header(&names, &convert(params)?)
                .map_err(|error| CompletionFailure::new(400, None, error.to_string()))?;
            if merged.len() > headers.len()
                && let Some((name, value)) = merged.pop()
            {
                headers.insert(name, HeaderSecret(SecretString::from(value)));
            }
        }
        check_size(
            "extra_headers",
            headers
                .iter()
                .map(|(key, value)| key.len().saturating_add(value.0.expose_secret().len())),
        )?;
        if provider == "text-completion-inception" {
            headers.clear();
        }
        Ok(headers)
    }
}

pub(super) fn header_value(name: &str, value: &str) -> Result<HeaderValue, SdkError> {
    let mut field = HeaderValue::try_from(value).map_err(|source| SdkError::Other {
        message: format!("the {name} header value is not valid: {source}"),
    })?;
    field.set_sensitive(true);
    Ok(field)
}

pub(in crate::text_completion_execution) struct ProtectedConstructor {
    pub(in crate::text_completion_execution) base: HttpCompletionConstructor,
    pub(in crate::text_completion_execution) headers: Headers,
}

impl ClientConstructor for ProtectedConstructor {
    type Client = HttpCompletionSdk;

    fn construct(
        &self,
        arguments: &SdkArguments,
        kind: ClientKind,
    ) -> Result<Option<Self::Client>, SdkError> {
        let client = self.base.construct(arguments, kind)?;
        Ok(client.map(|mut sdk| {
            sdk.extra.clone_from(&self.headers);
            sdk
        }))
    }
}
