use super::super::failure::CompletionFailure;
use super::super::request::{check_size, convert};
use super::{HeaderValue, SdkError, SecretString};
use crate::openai_base_config::Headers as Plain;
use crate::request::{HeaderEntries, is_credential_header};
use crate::text_completion_request::CompletionRequest;
use betterlite_context::non_default_params::Params;
use betterlite_models::headers::affinity::add_provider_affinity_header;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, OneOrMany, serde_as};
use subtle::ConstantTimeEq as _;

#[derive(Debug, Clone, Deserialize)]
pub struct HeaderSecret(pub SecretString);

impl PartialEq for HeaderSecret {
    fn eq(&self, other: &Self) -> bool {
        let bytes = self.0.expose_secret().as_bytes();
        bool::from(bytes.ct_eq(other.0.expose_secret().as_bytes()))
    }
}

impl Eq for HeaderSecret {}

pub type Headers = IndexMap<String, HeaderSecret>;

// One text attempt's resolved headers ride on its chat request and never serialize.
#[derive(Debug, PartialEq, Eq)]
pub struct TextHeaders {
    pub merged: Headers,
    pub extra: Option<Headers>,
}

// Only caller extras cross the text-to-chat bridge. Prepared secrets cannot be serialized.
#[derive(Serialize)]
#[serde(remote = "SecretString")]
struct HeaderText(#[serde(getter = "secrecy::ExposeSecret::expose_secret")] str);

#[derive(Serialize)]
#[serde(remote = "HeaderSecret")]
struct HeaderWire(#[serde(serialize_with = "HeaderText::serialize")] SecretString);

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Serialize)]
pub struct ExtraHeader(#[serde(serialize_with = "HeaderWire::serialize")] HeaderSecret);
pub type ExtraHeaders = IndexMap<String, ExtraHeader>;

#[serde_as]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ScopedHeaders {
    headers: Option<Headers>,
    #[serde(default)]
    #[serde_as(as = "DefaultOnNull<OneOrMany<_>>")]
    provider_specific_header: Vec<ProviderHeader>,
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
        extra: Option<&ExtraHeaders>,
        params: &Params,
        provider: &str,
    ) -> Result<Headers, CompletionFailure> {
        let size = |(key, value): (&String, &HeaderSecret)| {
            key.len().saturating_add(value.0.expose_secret().len())
        };
        let lengths = self.provider_specific_header.iter().map(|entry| {
            let pairs = entry.extra_headers.iter().map(size);
            pairs.fold(entry.custom_llm_provider.len(), usize::saturating_add)
        });
        check_size("provider_specific_header", lengths)?;
        let mut headers = self.headers.clone().unwrap_or_default();
        let extras = extra.into_iter().flatten();
        headers.extend(extras.map(|(key, value)| (key.clone(), value.0.clone())));
        for entry in &self.provider_specific_header {
            let mut scopes = entry.custom_llm_provider.split(',');
            if scopes.any(|scope| scope.trim() == provider) {
                headers.extend(entry.extra_headers.clone());
            }
        }
        if params.contains_key("provider_affinity_header") {
            // Affinity needs the existing names to detect a collision, and only returns one new value.
            let names = headers.keys().map(|name| (name.clone(), String::new()));
            let mut merged = add_provider_affinity_header(&names.collect(), &convert(params)?)
                .map_err(|error| CompletionFailure::new(400, None, error.to_string()))?;
            if merged.len() > headers.len()
                && let Some((name, value)) = merged.pop()
            {
                headers.insert(name, HeaderSecret(SecretString::from(value)));
            }
        }
        check_size("extra_headers", headers.iter().map(size))?;
        if provider == "text-completion-inception" {
            headers.clear();
        }
        Ok(headers)
    }
}

fn configured(headers: &Plain, params: &Params) -> Result<Headers, CompletionFailure> {
    let invalid = |message| CompletionFailure {
        status: 400,
        error_type: None,
        param: None,
        message,
    };
    let affinity = serde_json::to_vec(params)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|error| invalid(error.to_string()))?;
    let names = headers.keys().map(|name| (name.clone(), String::new()));
    let updated = add_provider_affinity_header(&names.collect(), &affinity)
        .map_err(|error| invalid(error.to_string()))?;
    Ok(updated
        .into_iter()
        .map(|(key, generated)| {
            let value = headers.get(&key).unwrap_or(&generated);
            (key, HeaderSecret(SecretString::from(value.as_str())))
        })
        .collect())
}

impl TextHeaders {
    pub fn prepare(
        request: &CompletionRequest,
        params: &Params,
        provider: &str,
        defaults: Option<&Plain>,
    ) -> Result<Self, CompletionFailure> {
        let supplied = request.extra_headers.as_ref();
        let scoped = &request.scoped_headers;
        let merged = if let Some(headers) = defaults
            && params.contains_key("provider_affinity_header")
            && provider != "text-completion-inception"
            && scoped
                .prepare(supplied, &Params::new(), provider)?
                .is_empty()
        {
            configured(headers, params)?
        } else {
            scoped.prepare(supplied, params, provider)?
        };
        let mut lengths = merged
            .iter()
            .map(|(name, value)| name.len().saturating_add(value.0.expose_secret().len()));
        check_size("extra_headers", lengths.clone())?;
        let remaining = lengths.try_fold(0x0000_F000_usize, usize::checked_sub);
        if remaining.is_none() {
            return Err(CompletionFailure {
                status: 400,
                error_type: Some(String::from("invalid_request_error")),
                param: None,
                message: String::from("the request headers exceed the size limit"),
            });
        }
        let extra = supplied
            .map(|values| ScopedHeaders::default().prepare(Some(values), &Params::new(), provider))
            .transpose()?;
        Ok(Self { merged, extra })
    }

    #[must_use]
    pub fn wire_values(headers: &Headers) -> HeaderEntries {
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.0.expose_secret().to_owned()))
            .collect()
    }

    #[must_use]
    pub fn public_values(headers: &Headers) -> Plain {
        headers
            .iter()
            .filter(|(name, _)| !is_credential_header(&name.to_ascii_lowercase()))
            .map(|(name, value)| (name.clone(), value.0.expose_secret().to_owned()))
            .collect()
    }
}

pub(super) fn header_value(name: &str, value: &str) -> Result<HeaderValue, SdkError> {
    let mut field = HeaderValue::try_from(value).map_err(|source| SdkError::Other {
        message: format!("the {name} header value is not valid: {source}"),
    })?;
    field.set_sensitive(true);
    Ok(field)
}
