use std::borrow::Cow;

use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use http::HeaderMap;
use http::header::AUTHORIZATION;
use secrecy::{ExposeSecret as _, SecretString};

use crate::operation::OperationError;
use crate::prepared::TextHeaders;
use crate::prepared::body::authorization_value;
use crate::prepared::deployment::Deployment;

use super::sources::{
    HeaderSource, OrderedHeaders, insert_sources, mark_sensitive, merged_sources, supplied_error,
    validated_sources,
};

pub(crate) fn url_authorization(
    headers: &mut HeaderMap,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    if let Some(basic) = &deployment.authorization {
        headers.insert(AUTHORIZATION, authorization_value(basic.expose_secret())?);
    }
    Ok(())
}

pub(crate) fn openai_headers(
    deployment: &Deployment,
    request: Option<&ChatRequest>,
) -> Result<HeaderMap, OperationError> {
    let entries;
    let supplied = match (request, TextHeaders::current()) {
        (Some(_), Some(text)) => text.sources(),
        (Some(chat), None) => {
            entries = chat.supplied_header_entries().map_err(supplied_error)?;
            merged_sources(Headers::new(), &entries)
        }
        (None, _) => OrderedHeaders::new(),
    };
    let experimental = request.is_some()
        && deployment
            .regional
            .as_deref()
            .is_some_and(|runtime| runtime.hosted.experimental_handler);
    deployment_source_headers(deployment, supplied, experimental)
}

fn sdk_defaults<'text>(
    deployment: &Deployment,
    supplied: OrderedHeaders<'text>,
) -> Result<OrderedHeaders<'text>, OperationError> {
    let credential = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut defaults: OrderedHeaders<'text> = OrderedHeaders::new();
    defaults.insert(
        String::from("Authorization"),
        HeaderSource::Secret(credential),
    );
    defaults.insert(
        String::from("Accept"),
        HeaderSource::Text(Cow::Borrowed("application/json")),
    );
    defaults.insert(
        String::from("Content-Type"),
        HeaderSource::Text(Cow::Borrowed("application/json")),
    );
    if let Some(org) = &deployment.organization {
        defaults.insert(
            String::from("OpenAI-Organization"),
            HeaderSource::Text(Cow::Owned(org.clone())),
        );
    }
    defaults.extend(supplied);
    Ok(defaults)
}

// The SDK composition sends JSON Accept on every call; the experimental HTTP handler writes none of its own.
pub(crate) fn deployment_source_headers(
    deployment: &Deployment,
    supplied: OrderedHeaders<'_>,
    experimental: bool,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    let ordered = if experimental {
        validated_sources(deployment.api_key.as_ref(), supplied)
    } else {
        sdk_defaults(deployment, supplied)?
    };
    insert_sources(&mut headers, ordered)?;
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

pub(crate) fn sdk_headers_from_entries(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
) -> Result<HeaderMap, OperationError> {
    let mut ordered: OrderedHeaders<'_> = OrderedHeaders::new();
    if let Some(key) = api_key {
        let bearer = SecretString::from(format!("Bearer {}", key.expose_secret()));
        ordered.insert(String::from("Authorization"), HeaderSource::Secret(bearer));
    }
    ordered.insert(
        String::from("Accept"),
        HeaderSource::Text(Cow::Borrowed("application/json")),
    );
    ordered.insert(
        String::from("Content-Type"),
        HeaderSource::Text(Cow::Borrowed("application/json")),
    );
    ordered.extend(merged_sources(Headers::new(), entries));
    let mut headers = HeaderMap::new();
    insert_sources(&mut headers, ordered)?;
    Ok(headers)
}

pub(crate) fn compatible_headers(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let experimental = deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler);
    let headers = if experimental {
        sources_map(validated_sources(
            api_key,
            merged_sources(Headers::new(), entries),
        ))?
    } else {
        sdk_headers_from_entries(api_key, entries)?
    };
    finish_compatible(headers, deployment)
}

fn finish_compatible(
    mut headers: HeaderMap,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

fn self_hosted_finish(
    headers: &mut HeaderMap,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    mark_sensitive(headers);
    url_authorization(headers, deployment)?;
    Ok(())
}

fn sources_map(sources: OrderedHeaders<'_>) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    insert_sources(&mut headers, sources)?;
    Ok(headers)
}

pub(crate) enum HostedAuth<'key> {
    Raw,
    Keyed(Option<&'key SecretString>),
}

impl HostedAuth<'_> {
    fn caller_sources<'text>(&self, entries: &'text HeaderEntries) -> OrderedHeaders<'text> {
        // Only EdenAI supplies global defaults here. Self-hosted calls already resolved their entries.
        let Some(text) = TextHeaders::current()
            .filter(|text| text.provider == "edenai" && !text.merged.is_empty())
        else {
            return merged_sources(Headers::new(), entries);
        };
        let mut sources = text.sources();
        if matches!(self, Self::Keyed(Some(_))) {
            sources.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        }
        sources
    }
}

pub(crate) fn wire_headers(
    auth: &HostedAuth<'_>,
    entries: &HeaderEntries,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let merged = auth.caller_sources(entries);
    let sources = match auth {
        HostedAuth::Raw => merged,
        HostedAuth::Keyed(api_key) => validated_sources(*api_key, merged),
    };
    let mut headers = sources_map(sources)?;
    self_hosted_finish(&mut headers, deployment)?;
    Ok(headers)
}

pub(crate) fn validated_wire_headers(
    key: &SecretString,
    entries: &HeaderEntries,
) -> Result<HeaderMap, OperationError> {
    sources_map(validated_sources(
        Some(key),
        merged_sources(Headers::new(), entries),
    ))
}

pub(crate) fn sdk_accept(headers: &mut Headers, deployment: &Deployment) {
    if deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler)
        || headers.contains_key("Accept")
    {
        return;
    }
    headers.insert(String::from("Accept"), String::from("application/json"));
}
