use std::sync::{Arc, Mutex, PoisonError};
use std::{cmp::Reverse, collections::HashMap, mem::replace, time::Duration};

use cookie_store::{Cookie, CookieDomain, CookieExpiration, CookiePath, RawCookie};
use http::{HeaderMap, HeaderValue, Request as HttpRequest, header::CONTENT_TYPE};
use indexmap::IndexMap;
use percent_encoding::percent_encode_byte;
use reqwest::{Body, Client, Method, Request, Url, cookie::CookieStore};
use url::{Host, Origin};

use crate::interactions::base::transport::response::header_text;
use crate::proxy::multipart::{MultipartPart, encode};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{ProxiedClient, UpstreamResponse, base_builder, policy_builder};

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

fn cookie_integer(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let mut total = 0_i64;
    let mut symbols = digits.chars().filter(|ch| *ch != '_');
    for symbol in symbols.by_ref().take(4_300) {
        let digit = i64::from(symbol.to_digit(10)?).saturating_mul(sign);
        total = total.saturating_mul(10).saturating_add(digit);
    }
    (symbols.next().is_none() && !digits.split('_').any(str::is_empty)).then_some(total)
}

fn allows_port(ports: Option<&str>, port: &str) -> bool {
    let Some(list) = ports else { return true };
    list.split(',')
        .take_while(|item| cookie_integer(item).is_some())
        .any(|item| item == port)
}

fn attributes<'raw>(text: &'raw str, name: &'raw str) -> impl Iterator<Item = Option<&'raw str>> {
    text.split(';').skip(1).filter_map(move |field| {
        let mut pair = field.splitn(2, '=').map(str::trim);
        pair.next()?.eq_ignore_ascii_case(name).then(|| pair.next())
    })
}

#[must_use]
pub fn parse_redirect_cookie(text: &str, url: &Url) -> Option<Stored> {
    let mut raw = RawCookie::parse(text).ok()?;
    raw.unset_path();
    raw.unset_domain();
    let mut cookie = Cookie::try_from_raw_cookie(&raw, url).ok()?;
    for age in attributes(text, "max-age") {
        let seconds = cookie_integer(age?)?;
        cookie.expires = CookieExpiration::from(u64::try_from(seconds).unwrap_or_default());
    }
    let version = attributes(text, "version").next().unwrap_or(Some("0"))?;
    let left = version.strip_prefix('"').unwrap_or(version);
    let unquoted = left.strip_suffix('"').unwrap_or(left);
    let number = cookie_integer(unquoted.trim())?;
    let path = attributes(text, "path").next().unwrap_or(Some(""))?;
    let scope = match (path, number) {
        ("", 0) => cookie_path(&cookie.path),
        (_, 2..) if !cookie.is_expired() => return None,
        ("", _) => cookie_path(&format!("{}/", url.path().rsplit_once('/')?.0)),
        _ => cookie_path(path),
    };
    cookie.path = CookiePath::parse(&scope)?;
    let host = url.host_str()?;
    let local = if host.contains('.') { "" } else { ".local" };
    let effective = format!("{host}{local}");
    // The jar is origin-bound, so a suffix that cannot replay here can never match.
    cookie.domain = if let Some(domain) = attributes(text, "domain").next() {
        let name = domain?;
        let suffix = name.strip_prefix('.').unwrap_or(name).to_ascii_lowercase();
        let matches = format!(".{effective}").ends_with(&format!(".{suffix}"));
        if !matches || (!suffix.contains('.') && suffix != "local") {
            return None;
        }
        CookieDomain::Suffix(suffix)
    } else {
        CookieDomain::HostOnly(effective)
    };
    let port = cookie_port(url);
    let specified = attributes(text, "port").next();
    let ports = specified.map(|list| list.unwrap_or(&port).split_whitespace().collect());
    Some((cookie.into_owned(), ports))
}

impl CookieStore for RedirectCookies {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let mut jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.entry(url.origin()).or_default();
        let port = cookie_port(url);
        let mut live = Vec::new();
        let batch = cookie_headers.filter_map(|raw| parse_redirect_cookie(&header_text(raw), url));
        for (parsed, ports) in batch {
            let key = (String::from(&parsed.path), parsed.name().to_owned());
            if parsed.is_expired() {
                jar.get_mut(&parsed.domain)
                    .and_then(|group| group.shift_remove(&key));
            } else {
                live.push((key, parsed, ports));
            }
        }
        for (key, cookie, ports) in live {
            if allows_port(ports.as_deref(), &port) {
                let group = jar.entry(cookie.domain.clone()).or_default();
                group.insert(key, (cookie, ports));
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
    let original: Vec<_> = url.query_pairs().into_owned().collect();
    let extra = explicit
        .iter()
        .filter(|(key, _)| !original.iter().any(|(name, _)| name == key));
    let merged = original.iter().chain(extra);
    url.query_pairs_mut().clear().extend_pairs(merged);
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

    fn encode_body(&mut self) -> Result<Vec<u8>, TransportError> {
        merge_query(&mut self.url, &self.query);
        let headers = &mut self.headers;
        let data = match replace(&mut self.body, RequestBody::Empty) {
            RequestBody::Empty => Vec::new(),
            RequestBody::Json(data) => {
                let json = HeaderValue::from_static("application/json");
                headers.entry(CONTENT_TYPE).or_insert(json);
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
        for (name, value) in headers {
            if matches!(
                name.as_str(),
                "authorization" | "proxy-authorization" | "x-api-key" | "api-key"
            ) {
                value.set_sensitive(true);
            }
        }
        Ok(data)
    }

    pub(super) fn build(mut self, client: &Client) -> Result<Request, TransportError> {
        let data = self.encode_body()?;
        let target = client.request(self.method, self.url).timeout(self.deadline);
        let request = target.headers(self.headers).body(data);
        request.build().map_err(TransportError::Build)
    }

    // the same request for a transport that answers inside this process, so it carries no deadline
    pub fn into_http(mut self) -> Result<HttpRequest<Vec<u8>>, TransportError> {
        let data = self.encode_body()?;
        let mut request = Request::new(self.method, self.url);
        *request.headers_mut() = self.headers;
        let target = HttpRequest::<Body>::try_from(request).map_err(TransportError::Build)?;
        Ok(target.map(|_empty| data))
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
