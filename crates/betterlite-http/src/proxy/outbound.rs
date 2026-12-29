use crate::interactions::base::transport::response::header_text;
use crate::proxy::multipart::{MultipartPart as Part, encode};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{ProxiedClient, UpstreamResponse, base_builder, policy_builder};
use cookie_store::{Cookie, CookieDomain, CookiePath, RawCookie};
use dec_from_char::DecimalExtended as _;
use http::{HeaderMap, HeaderValue as Value, Request as HttpRequest, header::CONTENT_TYPE};
use indexmap::IndexMap;
use percent_encoding::percent_encode_byte;
use reqwest::{Body, Client, Method, Request, Url, cookie::CookieStore};
use std::sync::{Arc, Mutex, PoisonError};
use std::{cmp::Reverse, collections::HashMap, mem::replace, time::Duration};
use time::{OffsetDateTime, SignedDuration};
use url::{Host, Origin};

#[derive(Clone, Debug)]
pub enum RequestBody {
    Empty,
    Json(Vec<u8>),
    Bytes { content_type: Value, data: Vec<u8> },
    Multipart { boundary: String, parts: Vec<Part> },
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

type Stored = (Cookie<'static>, Option<String>, bool);
type Jar = IndexMap<CookieDomain, IndexMap<(String, String), Stored>>;
struct RedirectCookies(Mutex<HashMap<Origin, Jar>>, fn() -> OffsetDateTime);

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
    let ipv6 = matches!(url.host(), Some(Host::Ipv6(_)));
    let port = url.port().filter(|_| !ipv6);
    port.unwrap_or(80).to_string()
}

fn cookie_integer(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let mut total = 0_i64;
    let mut symbols = digits.chars().filter(|ch| *ch != '_');
    for symbol in symbols.by_ref().take(4_300) {
        let value = symbol.to_decimal_utf8()?;
        // Unicode 16 added eight decimal blocks after CPython 3.13's Unicode 15.1.
        let zero = u32::from(symbol).checked_sub(u32::from(value))?;
        if [68928, 71376, 71386, 72688, 90416, 93552, 118_000, 124_401].contains(&zero) {
            return None;
        }
        let digit = i64::from(value).saturating_mul(sign);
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

fn unquote(value: &str) -> &str {
    let left = value.strip_prefix('"').unwrap_or(value);
    let inner = left.strip_suffix('"').unwrap_or(left);
    inner.trim()
}

#[must_use]
pub fn parse_redirect_cookie(text: &str, url: &Url, now: OffsetDateTime) -> Option<Stored> {
    let mut raw = RawCookie::parse(text.split(';').next()?).ok()?;
    raw.set_secure(attributes(text, "secure").next().is_some());
    let mut expires = attributes(text, "expires").flatten().find_map(|value| {
        let date = format!("x=; Expires={}", unquote(value));
        RawCookie::parse(date).ok()?.expires_datetime()
    });
    for age in attributes(text, "max-age") {
        expires = Some(now.saturating_add(SignedDuration::seconds(cookie_integer(age?)?.max(0))));
    }
    raw.set_expires(expires);
    let mut cookie = Cookie::try_from_raw_cookie(&raw, url).ok()?;
    let version = attributes(text, "version").next().unwrap_or(Some("0"))?;
    let number = cookie_integer(unquote(version))?;
    let path = attributes(text, "path").next().unwrap_or(Some(""))?;
    let scope = match (path, number) {
        ("", 0) => cookie_path(&cookie.path),
        (_, 2..) if !cookie.expires_by(&now) => return None,
        ("", _) => cookie_path(&format!("{}/", url.path().rsplit_once('/')?.0)),
        _ => cookie_path(path),
    };
    cookie.path = CookiePath::parse(&scope)?;
    let host = url.host_str()?;
    let local = if host.contains('.') { "" } else { ".local" };
    let mut visible = true;
    if let Some(domain) = attributes(text, "domain").next() {
        let name = domain?;
        let suffix = name.strip_prefix('.').unwrap_or(name).to_ascii_lowercase();
        let matches = format!(".{host}{local}").ends_with(&format!(".{suffix}"));
        if host != suffix && (!matches || (!suffix.contains('.') && suffix != "local")) {
            return None;
        }
        visible = matches || number.is_negative();
        cookie.domain = CookieDomain::Suffix(suffix);
    }
    let port = cookie_port(url);
    let specified = attributes(text, "port").next();
    let ports = specified.map(|list| list.unwrap_or(&port).split_whitespace().collect());
    Some((cookie.into_owned(), ports, visible))
}

impl CookieStore for RedirectCookies {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &Value>, url: &Url) {
        let mut jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.entry(url.origin()).or_default();
        let port = cookie_port(url);
        let mut live = Vec::new();
        let now = (self.1)().truncate_to_second();
        let batch = cookie_headers.map(header_text);
        let parsed = batch.filter_map(|text| parse_redirect_cookie(&text, url, now));
        for (cookie, ports, visible) in parsed {
            let key = (String::from(&cookie.path), cookie.name().to_owned());
            if cookie.expires_by(&now) {
                jar.get_mut(&cookie.domain)
                    .and_then(|group| group.shift_remove(&key));
                continue;
            }
            if allows_port(ports.as_deref(), &port) {
                live.push((key, cookie, ports, visible));
            }
        }
        for (key, cookie, ports, visible) in live {
            let group = jar.entry(cookie.domain.clone()).or_default();
            group.insert(key, (cookie, ports, visible));
        }
    }

    fn cookies(&self, url: &Url) -> Option<Value> {
        let jars = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let jar = jars.get(&url.origin())?;
        let mut target = url.clone();
        target.set_path(&cookie_path(url.path()));
        let port = cookie_port(url);
        let mut matched = Vec::new();
        let now = (self.1)();
        for (cookie, ports, visible) in jar.values().flat_map(IndexMap::values) {
            if *visible
                && allows_port(ports.as_deref(), &port)
                && !cookie.expires_by(&now)
                && cookie.path.matches(&target)
                && (cookie.secure() != Some(true) || url.scheme() == "https")
            {
                matched.push(cookie);
            }
        }
        matched.sort_by_key(|cookie| Reverse(cookie.path.len()));
        let pairs = matched.iter().map(|cookie| cookie.stripped().to_string());
        let mut value = Value::try_from(pairs.collect::<Vec<_>>().join("; ")).ok()?;
        value.set_sensitive(true);
        (!value.is_empty()).then_some(value)
    }
}

// A key in the URL beats the same key in the explicit params; repeats stay inside their own source.
pub fn merge_query(url: &mut Url, explicit: &[(String, String)]) {
    if !explicit.is_empty() {
        let original: Vec<_> = url.query_pairs().into_owned().collect();
        let extra = explicit
            .iter()
            .filter(|pair| !original.iter().any(|item| item.0 == pair.0));
        let merged = original.iter().chain(extra);
        url.query_pairs_mut().clear().extend_pairs(merged);
    }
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
        let jar = RedirectCookies(Mutex::default(), OffsetDateTime::now_utc);
        scoped.client = policy_builder(builder, &client.policy, client.limits)
            .cookie_provider(Arc::new(jar))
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
                let json = Value::from_static("application/json");
                headers.entry(CONTENT_TYPE).or_insert(json);
                data
            }
            RequestBody::Bytes { content_type, data } => {
                headers.entry(CONTENT_TYPE).or_insert(content_type);
                data
            }
            RequestBody::Multipart { boundary, parts } => {
                let content_type = format!("multipart/form-data; boundary={boundary}");
                let value = Value::try_from(content_type).map_err(|source| {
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

    pub fn into_http(mut self) -> Result<HttpRequest<Vec<u8>>, TransportError> {
        let data = self.encode_body()?;
        let mut request = Request::new(self.method, self.url);
        *request.headers_mut() = self.headers;
        let target = HttpRequest::<Body>::try_from(request).map_err(TransportError::Build)?;
        Ok(target.map(|_empty| data))
    }
}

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

#[must_use]
pub fn text_headers<Pairs: FromIterator<(String, String)>>(headers: &HeaderMap) -> Pairs {
    headers
        .iter()
        .map(|(name, value)| (name.as_str().to_owned(), header_text(value)))
        .collect()
}

mod tests;
