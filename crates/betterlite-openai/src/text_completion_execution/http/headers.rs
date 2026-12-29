use super::super::failure::CompletionFailure;
use super::super::request::{check_size, convert};
use super::{
    ClientConstructor, ClientKind, HeaderValue, HttpCompletionConstructor, HttpCompletionSdk,
    SdkArguments, SdkError, SecretString,
};
use betterlite_context::non_default_params::Params;
use betterlite_models::headers::affinity::add_provider_affinity_header;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use serde_with::{OneOrMany, serde_as};
use subtle::ConstantTimeEq as _;

#[derive(Debug, Clone, Deserialize)]
pub struct HeaderSecret(pub SecretString);

impl PartialEq for HeaderSecret {
    fn eq(&self, other: &Self) -> bool {
        let bytes = self.0.expose_secret().as_bytes();
        bool::from(bytes.ct_eq(other.0.expose_secret().as_bytes()))
    }
}

pub type Headers = IndexMap<String, HeaderSecret>;

// Only caller extras cross the text-to-chat bridge. Prepared secrets cannot be serialized.
#[derive(Serialize)]
#[serde(remote = "SecretString")]
struct HeaderText(#[serde(getter = "secrecy::ExposeSecret::expose_secret")] str);

#[derive(Serialize)]
#[serde(remote = "HeaderSecret")]
struct HeaderWire(#[serde(serialize_with = "HeaderText::serialize")] SecretString);

#[derive(Debug, Clone, Deserialize, PartialEq, Serialize)]
pub struct ExtraHeader(#[serde(serialize_with = "HeaderWire::serialize")] HeaderSecret);
pub type ExtraHeaders = IndexMap<String, ExtraHeader>;

#[serde_as]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ScopedHeaders {
    headers: Option<Headers>,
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
    // Hook maps sort keys. Recover the wire order only if the hook kept these headers.
    pub fn reorder(&mut self, body: Option<&[u8]>) {
        if self.provider_specific_header.is_some()
            && let Some(data) = body
            && let Ok(raw) = serde_json::from_slice::<Self>(data)
            && self.provider_specific_header == raw.provider_specific_header
        {
            self.provider_specific_header = raw.provider_specific_header;
        }
    }

    pub fn prepare(
        &self,
        extra: Option<&ExtraHeaders>,
        params: &Params,
        provider: &str,
    ) -> Result<Headers, CompletionFailure> {
        let mut headers = self.headers.clone().unwrap_or_default();
        let extras = extra.into_iter().flatten();
        headers.extend(extras.map(|(key, value)| (key.clone(), value.0.clone())));
        for entry in self.provider_specific_header.iter().flatten() {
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
        let lengths = headers.iter().map(|(name, HeaderSecret(secret))| {
            name.len().saturating_add(secret.expose_secret().len())
        });
        check_size("extra_headers", lengths)?;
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
        Ok(self.base.construct(arguments, kind)?.map(|mut sdk| {
            sdk.extra.clone_from(&self.headers);
            sdk
        }))
    }
}
