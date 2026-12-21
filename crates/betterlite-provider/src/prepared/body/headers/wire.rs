use std::borrow::Cow;

use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use crate::operation::OperationError;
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
    stream: bool,
    request: Option<&ChatRequest>,
) -> Result<HeaderMap, OperationError> {
    let entries = match request {
        Some(chat) => chat.supplied_header_entries().map_err(supplied_error)?,
        None => HeaderEntries::new(),
    };
    let experimental = request.is_some()
        && deployment
            .regional
            .as_deref()
            .is_some_and(|runtime| runtime.hosted.experimental_handler);
    let accept = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    deployment_source_headers(
        deployment,
        merged_sources(Headers::new(), &entries),
        experimental,
        Some(accept),
    )
}

fn sdk_defaults<'text>(
    deployment: &Deployment,
    supplied: OrderedHeaders<'text>,
    accept: &'static str,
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
        HeaderSource::Text(Cow::Borrowed(accept)),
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

// The adapter sets Accept for each call. The SDK composition uses JSON even on a stream.
pub(crate) fn deployment_source_headers(
    deployment: &Deployment,
    supplied: OrderedHeaders<'_>,
    experimental: bool,
    accept: Option<&'static str>,
) -> Result<HeaderMap, OperationError> {
    let mut headers = HeaderMap::new();
    let ordered = if experimental {
        if let Some(value) = accept {
            headers.insert(ACCEPT, HeaderValue::from_static(value));
        }
        validated_sources(deployment.api_key.as_ref(), supplied)
    } else {
        sdk_defaults(deployment, supplied, accept.unwrap_or("application/json"))?
    };
    insert_sources(&mut headers, ordered)?;
    url_authorization(&mut headers, deployment)?;
    Ok(headers)
}

pub(crate) fn sdk_headers_from_entries(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    stream: bool,
) -> Result<HeaderMap, OperationError> {
    let mut ordered: OrderedHeaders<'_> = OrderedHeaders::new();
    if let Some(key) = api_key {
        let bearer = SecretString::from(format!("Bearer {}", key.expose_secret()));
        ordered.insert(String::from("Authorization"), HeaderSource::Secret(bearer));
    }
    let accept = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    ordered.insert(
        String::from("Accept"),
        HeaderSource::Text(Cow::Borrowed(accept)),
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

fn experimental_headers(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    stream: bool,
) -> Result<HeaderMap, OperationError> {
    let validated = validated_sources(api_key, merged_sources(Headers::new(), entries));
    let mut ordered: OrderedHeaders<'_> = OrderedHeaders::new();
    if stream {
        ordered.insert(
            String::from("Accept"),
            HeaderSource::Text(Cow::Borrowed("text/event-stream")),
        );
    }
    ordered.extend(validated);
    let mut mapped = HeaderMap::new();
    insert_sources(&mut mapped, ordered)?;
    Ok(mapped)
}

pub(crate) fn compatible_headers(
    api_key: Option<&SecretString>,
    entries: &HeaderEntries,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let experimental = deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler);
    let headers = if experimental {
        experimental_headers(api_key, entries, stream)?
    } else {
        sdk_headers_from_entries(api_key, entries, stream)?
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
    stream: bool,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    mark_sensitive(headers);
    url_authorization(headers, deployment)?;
    if stream {
        headers
            .entry(ACCEPT)
            .or_insert_with(|| HeaderValue::from_static("text/event-stream"));
    }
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

pub(crate) fn wire_headers(
    auth: &HostedAuth<'_>,
    entries: &HeaderEntries,
    stream: bool,
    deployment: &Deployment,
) -> Result<HeaderMap, OperationError> {
    let merged = merged_sources(Headers::new(), entries);
    let sources = match auth {
        HostedAuth::Raw => merged,
        HostedAuth::Keyed(api_key) => validated_sources(*api_key, merged),
    };
    let mut headers = sources_map(sources)?;
    self_hosted_finish(&mut headers, stream, deployment)?;
    Ok(headers)
}

pub(crate) fn validated_wire_headers(
    key: &SecretString,
    entries: &HeaderEntries,
) -> Result<HeaderMap, OperationError> {
    let validated = validated_sources(Some(key), merged_sources(Headers::new(), entries));
    let mut headers = HeaderMap::new();
    insert_sources(&mut headers, validated)?;
    Ok(headers)
}
