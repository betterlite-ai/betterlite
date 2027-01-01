pub(crate) mod sources;
pub(crate) mod wire;
pub(crate) use self::sources::{
    HeaderSource, OrderedHeaders, insert_headers, insert_ordered_secret_defaults, insert_sources,
    mark_sensitive, merge_header_entries, merged_sources, supplied_error,
};
pub(crate) use self::wire::{
    HostedAuth, compatible_headers, deployment_source_headers, openai_headers, sdk_accept,
    sdk_headers_from_entries, url_authorization, validated_wire_headers, wire_headers,
};

use crate::operation::OperationError;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use betterlite_openai::text_completion_execution::http::headers::{HeaderSecret, TextHeaders};
use http::HeaderMap;
use secrecy::SecretString;
use serde_json::Error as JsonError;

pub(crate) fn insert_compatible(
    text: &TextHeaders,
    headers: &mut HeaderMap,
    provider: ProviderId,
    force_auth: bool,
) -> Result<(), OperationError> {
    let mut sources = text_sources(text);
    if force_auth || provider == ProviderId::Bytez {
        sources.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
    }
    if provider == ProviderId::Bytez {
        sources.shift_remove("content-type");
        sources.shift_remove("user-agent");
    }
    if provider == ProviderId::Gdc {
        sources.retain(|name, _| !name.eq_ignore_ascii_case("x-goog-user-project"));
    }
    if provider == ProviderId::Novita {
        sources.shift_remove("Content-Type");
        sources.shift_remove("X-Novita-Source");
    }
    insert_sources(headers, sources)
}

// Every entry is an owned secret, so the map fits whatever lifetime the caller's other sources need.
pub(crate) fn text_sources<'text>(text: &TextHeaders) -> OrderedHeaders<'text> {
    text.merged
        .iter()
        .map(|(name, value)| (name.clone(), HeaderSource::Secret(value.0.clone())))
        .collect()
}

// A configured entry that only echoes a caller's text entry would collapse its case variants, so it is left out.
pub(crate) fn seed_text(
    text: Option<&TextHeaders>,
    configured: &Headers,
) -> Result<(HeaderMap, Headers), OperationError> {
    let mut map = HeaderMap::new();
    let mut kept = configured.clone();
    if let Some(protected) = text {
        insert_sources(&mut map, text_sources(protected))?;
        kept.retain(|name, value| {
            let caller = protected.merged.get(name);
            caller.is_none_or(|secret| *secret != HeaderSecret(SecretString::from(value.as_str())))
        });
    }
    Ok((map, kept))
}

// Both views resolve the request's own text attempt. Direct chat requests keep their existing readers.
pub(crate) trait CallerHeaders {
    fn caller_entries(&self) -> Result<HeaderEntries, JsonError>;
    fn caller_headers(&self) -> Result<Option<Headers>, JsonError>;
    fn immediate_headers(&self, delayed: bool) -> Result<Option<Headers>, JsonError>;
}

impl CallerHeaders for ChatRequest {
    fn immediate_headers(&self, delayed: bool) -> Result<Option<Headers>, JsonError> {
        if delayed {
            return self.supplied_headers();
        }
        self.caller_headers()
    }

    fn caller_entries(&self) -> Result<HeaderEntries, JsonError> {
        let Some(text) = &self.text_headers else {
            return self.supplied_header_entries();
        };
        Ok(TextHeaders::wire_values(&text.merged))
    }

    fn caller_headers(&self) -> Result<Option<Headers>, JsonError> {
        let Some(text) = &self.text_headers else {
            return self.supplied_headers();
        };
        if text.merged.is_empty() && text.extra.is_none() {
            return Ok(None);
        }
        Ok(Some(
            TextHeaders::wire_values(&text.merged).into_iter().collect(),
        ))
    }
}
