use std::collections::HashMap;
use std::time::Duration;

use cookie_store::{Cookie, CookieDomain, CookiePath, RawCookie};
use dec_from_char::DecimalExtended as _;
use http::Request as HttpRequest;
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
};
use reqwest::{Body, Client, Method, Request, Url};
use time::{OffsetDateTime, SignedDuration};

use crate::interactions::base::transport::response::header_text;
use crate::proxy::multipart::{MultipartPart, encode};
use crate::proxy::redirect::{RedirectCookies, cookie_path, cookie_port};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{Follow, ProxiedClient, UpstreamResponse, base_builder, policy_builder};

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

pub(super) type Stored = (Cookie<'static>, Option<String>, bool);

pub(super) fn cookie_integer(text: &str) -> Option<i64> {
    // Unicode 16 added eight decimal blocks after CPython 3.13's Unicode 15.1.
    let newer = [68928, 71376, 71386, 72688, 90416, 93552, 118_000, 124_401];
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let mut total = 0_i64;
    let mut symbols = digits.chars().filter(|ch| *ch != '_');
    for symbol in symbols.by_ref().take(4_300) {
        let value = symbol.to_decimal_utf8()?;
        let zero = u32::from(symbol).checked_sub(u32::from(value))?;
        (!newer.contains(&zero)).then_some(())?;
        let digit = i64::from(value).saturating_mul(sign);
        total = total.saturating_mul(10).saturating_add(digit);
    }
    (symbols.next().is_none() && !digits.split('_').any(str::is_empty)).then_some(total)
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

fn expiry(value: &str) -> Option<OffsetDateTime> {
    let text = unquote(value);
    let (date, tail) = text.split_at_checked(text.rfind(':')?.checked_add(3)?)?;
    let raw = RawCookie::parse(format!("x=; Expires={date} GMT")).ok()?;
    let stamp = raw.expires_datetime()?;
    (stamp >= OffsetDateTime::UNIX_EPOCH).then_some(())?;
    let zone = tail.trim_start();
    if ["", "GMT", "UT", "UTC", "Z"].contains(&zone.to_ascii_uppercase().as_str()) {
        return Some(stamp);
    }
    let offset = zone.parse::<i64>().ok()?;
    let (hours, minutes) = match zone.trim_start_matches(['+', '-']).len() {
        2 => (offset, 0),
        3 | 4 => (offset.checked_div(100)?, offset.checked_rem(100)?),
        _ => return None,
    };
    let delta = hours.checked_mul(60)?.checked_add(minutes)?;
    stamp.checked_sub(SignedDuration::minutes(delta))
}

#[must_use]
pub fn parse_redirect_cookie(text: &str, url: &Url, now: OffsetDateTime) -> Option<Stored> {
    let mut raw = RawCookie::parse(text.split(';').next()?).ok()?;
    let first = |name| attributes(text, name).next();
    raw.set_secure(first("secure").is_some());
    let mut expires = attributes(text, "expires").flatten().find_map(expiry);
    for age in attributes(text, "max-age") {
        expires = Some(now.saturating_add(SignedDuration::seconds(cookie_integer(age?)?.max(0))));
    }
    raw.set_expires(expires);
    let mut cookie = Cookie::try_from_raw_cookie(&raw, url).ok()?;
    let number = cookie_integer(unquote(first("version").unwrap_or(Some("0"))?))?;
    let path = first("path").unwrap_or(Some(""))?;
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
    if let Some(domain) = first("domain") {
        let name = domain?;
        let suffix = name.strip_prefix('.').unwrap_or(name).to_ascii_lowercase();
        let matches = format!(".{host}{local}").ends_with(&format!(".{suffix}"));
        let allowed = matches && (suffix.contains('.') || suffix == "local");
        (host == suffix || allowed).then_some(())?;
        visible = matches || number.is_negative();
        cookie.domain = CookieDomain::Suffix(suffix);
    }
    let port = cookie_port(url);
    let ports = first("port").map(|list| list.unwrap_or(&port).split_whitespace().collect());
    Some((cookie.into_owned(), ports, visible))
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
            .build()
            .map_err(TransportError::Build)?;
        let jar = RedirectCookies {
            origins: HashMap::new(),
            now: OffsetDateTime::now_utc,
        };
        let (built, lease) = scoped.lease(self)?;
        let response = scoped
            .exchange(built, lease, Follow::Redirects, Some(jar))
            .await?;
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
