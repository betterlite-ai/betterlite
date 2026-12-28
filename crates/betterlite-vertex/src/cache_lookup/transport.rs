use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::request::is_credential_header;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::endpoint_target::target::{AuthHeader, EndpointTarget};

use super::error::CacheLookupError;

// B173's pooled client in production and a scripted reply in tests
pub trait CacheTransport: Send + Sync {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send;
}

impl CacheTransport for ProxiedClient {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        // LiteLLM's httpx handlers follow redirects, so the list path must re-check each hop too
        self.send_following(request)
            .await?
            .buffered(self.limits.body_bytes)
            .await
    }
}

pub fn cache_request(
    target: &EndpointTarget,
    page_token: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    deadline: Duration,
) -> Result<OutboundRequest, CacheLookupError> {
    let text = page_url(&target.url, page_token);
    let url = Url::parse(&text).map_err(|source| CacheLookupError::Url { source })?;
    Ok(OutboundRequest {
        method: Method::GET,
        url,
        query: Vec::new(),
        headers: cache_headers(target, extra_headers)?,
        body: RequestBody::Empty,
        deadline,
    })
}

// LiteLLM appends the token as text, so an existing query string keeps every byte before the separator
fn page_url(base: &str, page_token: Option<&str>) -> String {
    page_token.filter(|token| !token.is_empty()).map_or_else(
        || base.to_owned(),
        |token| {
            let separator = if base.contains('?') { '&' } else { '?' };
            format!("{base}{separator}pageToken={token}")
        },
    )
}

pub fn cache_headers(
    target: &EndpointTarget,
    extra_headers: &BTreeMap<String, String>,
) -> Result<HeaderMap, CacheLookupError> {
    let mut merged: IndexMap<String, (SecretString, bool)> = IndexMap::from([(
        String::from("Content-Type"),
        (SecretString::from("application/json"), false),
    )]);
    match &target.auth {
        None => {}
        Some(AuthHeader::Token(token)) => {
            let bearer = SecretString::from(format!("Bearer {}", token.expose_secret()));
            merged.insert(String::from("Authorization"), (bearer, true));
        }
        Some(AuthHeader::Headers(configured)) => {
            for (field, secret) in configured {
                merged.insert(field.clone(), (secret.clone(), true));
            }
        }
    }
    merge_extras(&mut merged, extra_headers);
    // HeaderMap::get returns the first value, so case-variant Content-Type precedes the default
    let mut entries: Vec<_> = merged.into_iter().collect();
    let variant = entries
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, entry)| entry.0.eq_ignore_ascii_case("Content-Type"))
        .map(|(index, _)| index);
    if let Some(index) = variant {
        let moved = entries.remove(index);
        entries.insert(0, moved);
    }
    let mut headers = HeaderMap::new();
    for (field, (secret, sensitive)) in entries {
        let mut parsed = header_value(secret.expose_secret())?;
        parsed.set_sensitive(sensitive);
        headers.append(header_name(&field)?, parsed);
    }
    Ok(headers)
}

fn merge_extras(
    merged: &mut IndexMap<String, (SecretString, bool)>,
    extra_headers: &BTreeMap<String, String>,
) {
    for (field, text) in extra_headers {
        let sensitive = is_credential_header(&field.to_ascii_lowercase());
        if let Some(existing) = merged.get_mut(field) {
            existing.0 = SecretString::from(text.as_str());
            if sensitive {
                existing.1 = true;
            }
        } else {
            merged.insert(
                field.clone(),
                (SecretString::from(text.as_str()), sensitive),
            );
        }
    }
}

fn header_name(name: &str) -> Result<HeaderName, CacheLookupError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|source| CacheLookupError::Header {
        source: http::Error::from(source),
    })
}

fn header_value(value: &str) -> Result<HeaderValue, CacheLookupError> {
    HeaderValue::from_str(value).map_err(|source| CacheLookupError::Header {
        source: http::Error::from(source),
    })
}
