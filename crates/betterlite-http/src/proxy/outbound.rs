use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use cookie_store::{Cookie, CookieDomain, CookiePath, RawCookie};
use http::Request as HttpRequest;
use indexmap::IndexMap;
use percent_encoding::percent_encode_byte;
use reqwest::cookie::CookieStore;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
};
use reqwest::{Body, Client, Method, Request, Url};
use url::{Host, Origin};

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

type Stored = (Cookie<'static>, Option<String>);
type Jar = IndexMap<CookieDomain, IndexMap<(String, String), Stored>>;
#[derive(Default)]
struct RedirectCookies(Mutex<HashMap<Origin, Jar>>);

fn cookie_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    let mut bytes = path.as_bytes();
    while let Some((&byte, rest)) = bytes.split_first() {
        bytes = rest;
        if let (b'%', Some((digits, tail))) = (byte, rest.split_first_chunk::<2>())
            && digits.iter().all(u8::is_ascii_hexdigit)
        {
            escaped.push('%');
            escaped.extend(digits.map(|digit| char::from(digit.to_ascii_uppercase())));
            bytes = tail;
        } else if byte.is_ascii_alphanumeric() || b"-._~%/;:@&=+$,!*'()".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(percent_encode_byte(byte));
        }
    }
    escaped
}

fn cookie_port(url: &Url) -> String {
    url.port()
        .filter(|_| !matches!(url.host(), Some(Host::Ipv6(_))))
        .unwrap_or(80)
        .to_string()
}
fn allows_port(ports: Option<&str>, port: &str) -> bool {
    ports.is_none_or(|list| {
        list.split(',')
            .take_while(|item| item.parse::<i64>().is_ok())
            .any(|item| item == port)
    })
}

fn attribute<'line>(text: &'line str, name: &str, bare: &'line str) -> Option<&'line str> {
    text.split(';').skip(1).find_map(|field| {
        let (key, value) = field.split_once('=').unwrap_or((field, bare));
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}
fn stored_cookie(header: &HeaderValue, url: &Url, port: &str) -> Option<Stored> {
    let text = header_text(header);
    let ports = attribute(&text, "port", port).map(|list| list.split_whitespace().collect());
    let mut raw = RawCookie::parse(text.as_str()).ok()?;
    raw.unset_path();
    raw.unset_domain();
    let mut cookie = Cookie::try_from_raw_cookie(&raw, url).ok()?;
    let host = url.host_str()?;
    let local = if host.contains('.') { "" } else { ".local" };
    let effective = format!("{host}{local}");
    // The jar is origin-bound, so a suffix that cannot replay here can never match.
    cookie.domain = if let Some(name) = attribute(&text, "domain", "") {
        let suffix = name.strip_prefix('.').unwrap_or(name).to_ascii_lowercase();
        let matches = format!(".{effective}").ends_with(&format!(".{suffix}"));
        if !matches || (!suffix.contains('.') && suffix != "local") {
            return None;
        }
        CookieDomain::Suffix(suffix)
    } else {
        CookieDomain::HostOnly(effective)
    };
    let path = attribute(&text, "path", "").filter(|attr| !attr.is_empty());
    cookie.path = CookiePath::parse(&cookie_path(path.unwrap_or(&cookie.path)))?;
    allows_port(ports.as_deref(), port).then(|| (cookie.into_owned(), ports))
}

impl CookieStore for RedirectCookies {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.entry(url.origin()).or_default();
        let port = cookie_port(url);
        for (parsed, ports) in cookie_headers.filter_map(|line| stored_cookie(line, url, &port)) {
            let group = jar.entry(parsed.domain.clone()).or_default();
            let key = (String::from(&parsed.path), parsed.name().to_owned());
            if parsed.is_expired() {
                group.shift_remove(&key);
            } else {
                group.insert(key, (parsed, ports));
            }
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.get(&url.origin())?;
        let mut target = url.clone();
        target.set_path(&cookie_path(url.path()));
        let port = cookie_port(url);
        let mut matched = Vec::new();
        for (cookie, ports) in jar.values().flat_map(IndexMap::values) {
            if allows_port(ports.as_deref(), &port)
                && !cookie.is_expired()
                && cookie.path.matches(&target)
                && (cookie.secure() != Some(true) || url.scheme() == "https")
            {
                matched.push(cookie);
            }
        }
        // A stable sort preserves domain order, then name order within equal paths.
        matched.sort_by_key(|cookie| Reverse(cookie.path.len()));
        let pairs = matched.iter().map(|cookie| cookie.stripped().to_string());
        let mut value = HeaderValue::try_from(pairs.collect::<Vec<_>>().join("; ")).ok()?;
        value.set_sensitive(true);
        (!value.is_empty()).then_some(value)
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
