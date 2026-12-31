pub(crate) mod sources;
mod wire;
pub(crate) use self::sources::{
    HeaderSource, OrderedHeaders, insert_headers, insert_ordered_secret_defaults, insert_sources,
    mark_sensitive, merge_header_entries, merged_sources, supplied_error,
};
pub(crate) use self::wire::{
    HostedAuth, compatible_headers, deployment_source_headers, openai_headers, sdk_accept,
    sdk_headers_from_entries, url_authorization, validated_wire_headers, wire_headers,
};

use crate::operation::OperationError;
use crate::prepared::TextHeaders;
use betterlite_context::non_default_params::Params;
use betterlite_models::headers::affinity::add_provider_affinity_header;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::{HeaderEntries, is_credential_header};
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::http::headers::Headers as Protected;
use betterlite_openai::text_completion_execution::http::headers::{HeaderSecret, ScopedHeaders};
use betterlite_openai::text_completion_execution::request::check_size;
use betterlite_openai::text_completion_request::CompletionRequest;
use http::HeaderMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;

use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, Weak};

// A delayed send can keep its headers alive without extending the lifetime of a saved context.
struct Attempt(Arc<TextHeaders>);

fn configured(headers: &Headers, params: &Params) -> Result<Protected, CompletionFailure> {
    let invalid = |message| CompletionFailure {
        status: 400,
        error_type: None,
        param: None,
        message,
    };
    let affinity = serde_json::to_vec(params)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|error| invalid(error.to_string()))?;
    let names = headers
        .keys()
        .map(|name| (name.clone(), String::new()))
        .collect();
    let updated = add_provider_affinity_header(&names, &affinity)
        .map_err(|error| invalid(error.to_string()))?;
    let merged: Protected = updated
        .into_iter()
        .map(|(key, generated)| {
            let value = headers.get(&key).unwrap_or(&generated);
            (key, HeaderSecret(SecretString::from(value.as_str())))
        })
        .collect();
    check_size(
        "extra_headers",
        merged
            .iter()
            .map(|(key, value)| key.len().saturating_add(value.0.expose_secret().len())),
    )?;
    Ok(merged)
}

impl TextHeaders {
    pub async fn scope<F: Future>(self, call: F) -> F::Output {
        let attempt = Arc::new(Attempt(Arc::new(self)));
        let context = Context::current_with_value(Arc::downgrade(&attempt));
        call.with_context(context).await
    }

    pub(crate) fn current() -> Option<Arc<Self>> {
        Context::map_current(|context| {
            let attempt = context.get::<Weak<Attempt>>()?.upgrade()?;
            Some(Arc::clone(&attempt.0))
        })
    }

    pub fn prepare(
        request: &CompletionRequest,
        params: &Params,
        provider: &str,
        defaults: Option<&Headers>,
    ) -> Result<Self, CompletionFailure> {
        let provided = request.extra_headers.as_ref();
        let merged = if let Some(headers) = defaults
            && params.contains_key("provider_affinity_header")
            && provider != "text-completion-inception"
            && request
                .scoped_headers
                .prepare(provided, &Params::new(), provider)?
                .is_empty()
        {
            configured(headers, params)?
        } else {
            request.scoped_headers.prepare(provided, params, provider)?
        };
        // The text reader limits the count to 256. The chat transport also budgets 60 KiB.
        let left = merged
            .iter()
            .try_fold(0x0000_F000_usize, |bytes, (key, value)| {
                bytes
                    .checked_sub(key.len())?
                    .checked_sub(value.0.expose_secret().len())
            });
        if left.is_none() {
            return Err(CompletionFailure {
                status: 400,
                error_type: Some(String::from("invalid_request_error")),
                param: None,
                message: String::from("the request headers exceed the size limit"),
            });
        }
        let extra = provided
            .map(|values| ScopedHeaders::default().prepare(Some(values), &Params::new(), provider))
            .transpose()?;
        Ok(Self {
            merged,
            extra,
            provider: provider.to_owned(),
        })
    }

    pub(crate) fn wire_values(headers: &Protected) -> HeaderEntries {
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.0.expose_secret().to_owned()))
            .collect()
    }

    pub(crate) fn public_values(headers: &Protected) -> Headers {
        headers
            .iter()
            .filter(|(name, _)| !is_credential_header(&name.to_ascii_lowercase()))
            .map(|(name, value)| (name.clone(), value.0.expose_secret().to_owned()))
            .collect()
    }

    pub(crate) fn insert_compatible(
        &self,
        headers: &mut HeaderMap,
        provider: ProviderId,
        force_auth: bool,
    ) -> Result<(), OperationError> {
        let mut sources = self.sources();
        if force_auth || provider == ProviderId::Bytez {
            sources.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        }
        if provider == ProviderId::Bytez {
            sources.shift_remove("content-type");
            sources.shift_remove("user-agent");
        } else if provider == ProviderId::Gdc {
            sources.retain(|name, _| !name.eq_ignore_ascii_case("x-goog-user-project"));
        } else if provider == ProviderId::Novita {
            sources.shift_remove("Content-Type");
            sources.shift_remove("X-Novita-Source");
        }
        insert_sources(headers, sources)
    }

    pub(crate) fn sources(&self) -> OrderedHeaders<'static> {
        self.merged
            .iter()
            .map(|(name, value)| (name.clone(), HeaderSource::Secret(value.0.clone())))
            .collect()
    }
}

// Both views resolve the same attempt. Direct chat requests keep their existing readers.
pub(crate) trait CallerHeaders {
    fn caller_entries(&self) -> Result<HeaderEntries, JsonError>;
    fn caller_headers(&self) -> Result<Option<Headers>, JsonError>;
}

impl CallerHeaders for ChatRequest {
    fn caller_entries(&self) -> Result<HeaderEntries, JsonError> {
        let Some(text) = TextHeaders::current() else {
            return self.supplied_header_entries();
        };
        Ok(TextHeaders::wire_values(&text.merged))
    }

    fn caller_headers(&self) -> Result<Option<Headers>, JsonError> {
        let Some(text) = TextHeaders::current() else {
            return self.supplied_headers();
        };
        if text.merged.is_empty() && text.extra.is_none() {
            return Ok(None);
        }
        Ok(Some(self.caller_entries()?.into_iter().collect()))
    }
}
