use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cookie_store::Cookie;
use http::Request as HttpRequest;
use indexmap::IndexMap;
use reqwest::cookie::CookieStore;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
};
use reqwest::{Body, Client, Method, Request, Url};
use url::Origin;

use crate::interactions::base::transport::response::header_text;
use crate::proxy::multipart::{MultipartPart, encode};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{ProxiedClient, UpstreamResponse, base_builder, policy_builder};

const SECRET_HEADERS: [HeaderName; 4] = [
    AUTHORIZATION,
    PROXY_AUTHORIZATION,
    HeaderName::from_static("x-api-key"),
    HeaderName::from_static("api-key"),
];

#[derive(Clone, Debug)]
pub enum RequestBody {
    Empty,
    Json(Vec<u8>),
    Bytes {
        content_type: HeaderValue,
        data: Vec<u8>,
    },
    Multipart {
        boundary: String,
        parts: Vec<MultipartPart>,
    },
}

#[derive(Clone, Debug)]
pub struct OutboundRequest {
    pub method: Method,
    pub url: Url,
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: RequestBody,
    pub deadline: Duration,
}

type Jar = IndexMap<(String, String, String), Cookie<'static>>;

#[derive(Default)]
struct RedirectCookies(Mutex<HashMap<Origin, Jar>>);

impl CookieStore for RedirectCookies {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.entry(url.origin()).or_default();
        for parsed in
            cookie_headers.filter_map(|header| Cookie::parse(header.to_str().ok()?, url).ok())
        {
            let key = (
                String::from(&parsed.domain),
                String::from(&parsed.path),
                parsed.name().to_owned(),
            );
            if parsed.is_expired() {
                jar.shift_remove(&key);
            } else {
                jar.insert(key, parsed.into_owned());
            }
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut matched: Vec<_> = jars
            .get(&url.origin())?
            .values()
            .filter(|cookie| {
                !cookie.is_expired()
                    && cookie.matches(url)
                    && (cookie.secure() != Some(true) || url.scheme() == "https")
            })
            .collect();
        // A stable sort retains cookie creation order for equal paths.
        matched.sort_by_key(|cookie| Reverse(cookie.path.len()));
        if matched.is_empty() {
            return None;
        }
        let pairs: Vec<_> = matched
            .iter()
            .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
            .collect();
        let mut value = HeaderValue::from_str(&pairs.join("; ")).ok()?;
        value.set_sensitive(true);
        Some(value)
    }
}

// A key in the URL beats the same key in the explicit params; repeats stay inside their own source.
pub fn merge_query(url: &mut Url, explicit: &[(String, String)]) {
    if explicit.is_empty() {
        return;
    }
    let mut merged: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let in_url = merged.len();
    for (key, value) in explicit {
        let collides = merged
            .iter()
            .take(in_url)
            .any(|(present, _)| present == key);
        if !collides {
            merged.push((key.clone(), value.clone()));
        }
    }
    url.query_pairs_mut().clear().extend_pairs(&merged);
}

// the method, URL, headers and body bytes a request sends once its body is encoded
struct Encoded {
    method: Method,
    url: Url,
    headers: HeaderMap,
    data: Vec<u8>,
    deadline: Duration,
}

impl OutboundRequest {
    pub async fn send_with_redirect_cookies(
        self,
        client: &ProxiedClient,
        body_limit: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        // A pooled jar would carry provider cookies into unrelated requests and retries.
        let mut scoped = client.clone();
        let builder = base_builder().http1_only();
        scoped.client = policy_builder(builder, &client.policy, client.limits)
            .cookie_provider(Arc::new(RedirectCookies::default()))
            .build()
            .map_err(TransportError::Build)?;
        let response = scoped.send_following(self).await?;
        response.buffered(body_limit).await
    }

    fn encoded(self) -> Result<Encoded, TransportError> {
        let mut url = self.url;
        merge_query(&mut url, &self.query);
        let mut headers = self.headers;
        let data = match self.body {
            RequestBody::Empty => Vec::new(),
            RequestBody::Json(data) => {
                headers
                    .entry(CONTENT_TYPE)
                    .or_insert(HeaderValue::from_static("application/json"));
                data
            }
            RequestBody::Bytes { content_type, data } => {
                headers.entry(CONTENT_TYPE).or_insert(content_type);
                data
            }
            RequestBody::Multipart { boundary, parts } => {
                let content_type = format!("multipart/form-data; boundary={boundary}");
                let value = HeaderValue::try_from(content_type).map_err(|source| {
                    TransportError::MultipartBoundaryHeader {
                        boundary: boundary.clone(),
                        source,
                    }
                })?;
                headers.insert(CONTENT_TYPE, value);
                encode(&boundary, &parts)?
            }
        };
        for (name, value) in &mut headers {
            if SECRET_HEADERS.contains(name) {
                value.set_sensitive(true);
            }
        }
        Ok(Encoded {
            method: self.method,
            url,
            headers,
            data,
            deadline: self.deadline,
        })
    }

    pub(super) fn build(self, client: &Client) -> Result<Request, TransportError> {
        let encoded = self.encoded()?;
        client
            .request(encoded.method, encoded.url)
            .timeout(encoded.deadline)
            .headers(encoded.headers)
            .body(encoded.data)
            .build()
            .map_err(TransportError::Build)
    }

    // the same request for a transport that answers inside this process, so it carries no deadline
    pub fn into_http(self) -> Result<HttpRequest<Vec<u8>>, TransportError> {
        let encoded = self.encoded()?;
        let mut request = Request::new(encoded.method, encoded.url);
        *request.headers_mut() = encoded.headers;
        let target = HttpRequest::<Body>::try_from(request).map_err(TransportError::Build)?;
        Ok(target.map(|_empty| encoded.data))
    }
}

// a provider leaf that keeps its URL and headers as text: one the client cannot carry fails the way its request builder reports it
pub fn text_request(
    client: &Client,
    method: &Method,
    url: &str,
    headers: &[(String, String)],
) -> Result<(Url, HeaderMap), TransportError> {
    let mut builder = client.request(method.clone(), url);
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let built = builder.build().map_err(TransportError::Build)?;
    Ok((built.url().clone(), built.headers().clone()))
}

// the way back to text pairs, each value read the way httpx reads it
#[must_use]
pub fn text_headers<Pairs>(headers: &HeaderMap) -> Pairs
where
    Pairs: FromIterator<(String, String)>,
{
    headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), header_text(value)))
        .collect()
}

mod tests;
