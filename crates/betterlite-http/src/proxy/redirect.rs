use std::cmp::Reverse;
use std::collections::HashMap;

use cookie_store::CookieDomain;
use indexmap::IndexMap;
use percent_encoding::percent_encode_byte;
use reqwest::header::{
    AUTHORIZATION, CONTENT_LENGTH, COOKIE, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
    SET_COOKIE, TRANSFER_ENCODING, WWW_AUTHENTICATE,
};
use reqwest::{Method, Request, Response, Url};
use time::OffsetDateTime;
use url::{Host, Origin as CookieOrigin};

use crate::proxy::ProxiedClient;
use crate::proxy::limits::body_text::{decode_value as decode, header_encoding};
use crate::proxy::limits::read_bounded;
use crate::proxy::outbound::{Stored, cookie_integer, parse_redirect_cookie};
use crate::proxy::transport_error::TransportError;
use crate::url_policy::origin::Origin;
use crate::user_url::error::UserUrlError;
use crate::user_url::httpx_url::HttpxUrl;
use crate::user_url::redirect::{location, redirect_headers, redirect_url};

pub(crate) const MAX_REDIRECTS: usize = 10;
const REDIRECT_BODY_BYTES: usize = 0x4000;

const SECRET_HEADERS: [HeaderName; 8] = [
    AUTHORIZATION,
    COOKIE,
    PROXY_AUTHORIZATION,
    WWW_AUTHENTICATE,
    HeaderName::from_static("cookie2"),
    HeaderName::from_static("api-key"),
    HeaderName::from_static("x-api-key"),
    HeaderName::from_static("x-goog-api-key"),
];

type Jar = IndexMap<CookieDomain, IndexMap<(String, String), Stored>>;

pub(super) struct RedirectCookies {
    pub(super) origins: HashMap<CookieOrigin, Jar>,
    pub(super) now: fn() -> OffsetDateTime,
}

pub(super) fn cookie_path(path: &str) -> String {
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

pub(super) fn cookie_port(url: &Url) -> String {
    let ipv6 = matches!(url.host(), Some(Host::Ipv6(_)));
    let port = url.port().filter(|_| !ipv6);
    port.unwrap_or(80).to_string()
}

fn allows_port(ports: Option<&str>, port: &str) -> bool {
    let Some(list) = ports else { return true };
    list.split(',')
        .take_while(|item| cookie_integer(item).is_some())
        .any(|item| item == port)
}

impl RedirectCookies {
    pub(super) fn set_cookies(&mut self, headers: &HeaderMap, url: &Url) {
        let jar = self.origins.entry(url.origin()).or_default();
        let port = cookie_port(url);
        let mut live = Vec::new();
        let now = (self.now)().truncate_to_second();
        // HTTPX selects one encoding across every response field, including non-cookie headers.
        let codec = header_encoding(headers);
        let fields = headers.get_all(SET_COOKIE);
        let batch = fields.iter().map(|raw| decode(raw.as_bytes(), codec));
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
        // CookieJar clears existing entries while parsing, before admitting any live replacements.
        for (key, cookie, ports, visible) in live {
            let group = jar.entry(cookie.domain.clone()).or_default();
            group.insert(key, (cookie, ports, visible));
        }
    }

    pub(super) fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let jar = self.origins.get(&url.origin())?;
        let mut target = url.clone();
        target.set_path(&cookie_path(url.path()));
        let port = cookie_port(url);
        let mut matched = Vec::new();
        let now = (self.now)();
        for (cookie, ports, visible) in jar.values().flat_map(IndexMap::values) {
            let secure = cookie.secure() != Some(true) || url.scheme() == "https";
            let active = *visible && !cookie.expires_by(&now) && cookie.path.matches(&target);
            if active && secure && allows_port(ports.as_deref(), &port) {
                matched.push(cookie);
            }
        }
        matched.sort_by_key(|cookie| Reverse(cookie.path.len()));
        let pairs = matched.iter().map(|cookie| cookie.stripped().to_string());
        let mut value = HeaderValue::try_from(pairs.collect::<Vec<_>>().join("; ")).ok()?;
        value.set_sensitive(true);
        (!value.is_empty()).then_some(value)
    }
}

fn redirect_method(status: u16, method: &Method) -> Method {
    let becomes_get = match status {
        301 => *method == Method::POST,
        302 | 303 => *method != Method::HEAD,
        _ => false,
    };
    if becomes_get {
        Method::GET
    } else {
        method.clone()
    }
}

// httpx follows five statuses, and only when a Location header says where to
fn redirect_location(response: &Response) -> Option<String> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    location(response.headers())
}

// httpx Client._redirect_url plus betterlite's refusals: no userinfo, no other scheme, no TLS downgrade
fn next_target(current: &HttpxUrl, target_location: &str) -> Result<HttpxUrl, TransportError> {
    let target = redirect_url(current, target_location).map_err(|source| {
        TransportError::RedirectTarget {
            source: Box::new(source),
        }
    })?;
    if !target.userinfo.is_empty() {
        return Err(TransportError::RedirectUserinfo);
    }
    if current.scheme == "https" && target.scheme == "http" {
        return Err(TransportError::InsecureRedirect);
    }
    if target.scheme != "http" && target.scheme != "https" {
        return Err(TransportError::RedirectScheme {
            scheme: target.scheme.into_boxed_str(),
        });
    }
    Ok(target)
}

fn same_origin(current: &HttpxUrl, target: &HttpxUrl) -> bool {
    match (
        Origin::parse(&current.href()),
        Origin::parse(&target.href()),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn strip_credentials(headers: &mut HeaderMap) {
    for name in SECRET_HEADERS {
        headers.remove(name);
    }
    let sensitive: Vec<HeaderName> = headers
        .iter()
        .filter(|(_, value)| value.is_sensitive())
        .map(|(name, _)| name.clone())
        .collect();
    for name in sensitive {
        headers.remove(name);
    }
}

fn next_request(
    request: Request,
    method: &Method,
    current: &HttpxUrl,
    target: &HttpxUrl,
    target_url: Url,
) -> Request {
    let changed = *method != *request.method();
    // httpx drops the caller's Cookie on every hop and Host and Authorization on an origin change
    let headers = redirect_headers(request.headers(), current, target);
    let mut next = if changed {
        let mut fresh = Request::new(method.clone(), target_url);
        *fresh.timeout_mut() = request.timeout().copied();
        fresh
    } else {
        let mut reused = request;
        *reused.url_mut() = target_url;
        reused
    };
    *next.headers_mut() = headers;
    // a rewritten method is always GET, and httpx drops the body headers for it
    if changed {
        next.headers_mut().remove(CONTENT_LENGTH);
        next.headers_mut().remove(TRANSFER_ENCODING);
    }
    if !same_origin(current, target) {
        strip_credentials(next.headers_mut());
    }
    next
}

struct Hop {
    response: Response,
    next: Option<(Request, String)>,
}

async fn send(client: &ProxiedClient, request: Request) -> Result<Hop, TransportError> {
    if let Some(rejection) = client.rejected(request.url()) {
        return Err(TransportError::Rejected(rejection));
    }
    let replay = request.try_clone();
    let response = client
        .client
        .execute(request)
        .await
        .map_err(TransportError::sending)?;
    let next = match redirect_location(&response) {
        Some(location) => Some((replay.ok_or(TransportError::RedirectBody)?, location)),
        None => None,
    };
    Ok(Hop { response, next })
}

// reqwest's Policy cannot rewrite a request, so each hop is rebuilt here with its headers filtered
pub(super) async fn follow(
    client: &ProxiedClient,
    mut request: Request,
    mut cookies: Option<RedirectCookies>,
) -> Result<Response, TransportError> {
    let mut current = HttpxUrl::parse(request.url().as_str()).map_err(|source| {
        TransportError::RedirectTarget {
            source: Box::new(UserUrlError::InvalidUrl(source)),
        }
    })?;
    let mut hops = 0;
    loop {
        let Hop { mut response, next } = send(client, request).await?;
        let Some((template, target_location)) = next else {
            return Ok(response);
        };
        if hops == MAX_REDIRECTS {
            return Err(TransportError::TooManyRedirects {
                limit: MAX_REDIRECTS,
            });
        }
        let target = next_target(&current, &target_location)?;
        let target_url =
            Url::parse(&target.href()).map_err(|source| TransportError::RedirectUrl { source })?;
        let method = redirect_method(response.status().as_u16(), template.method());
        request = next_request(template, &method, &current, &target, target_url);
        if let Some(jar) = &mut cookies {
            jar.set_cookies(response.headers(), response.url());
            if let Some(value) = jar.cookies(request.url()) {
                request.headers_mut().insert(COOKIE, value);
            }
        }
        let _drained = read_bounded(&mut response, REDIRECT_BODY_BYTES).await;
        current = target;
        hops = hops.saturating_add(1);
    }
}

mod tests;
