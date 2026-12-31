use std::cmp::Reverse;

use betterlite_http::proxy::limits::body_text::{decode_value, header_encoding};
use betterlite_http::proxy::outbound::{OutboundRequest, parse_redirect_cookie};
use betterlite_http::proxy::transport_error::TransportError;
use cookie_store::{CookieDomain, CookieExpiration, CookiePath};
use http::header::{COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use indexmap::IndexMap;
use percent_encoding::percent_encode_byte;
use secrecy::{ExposeSecret as _, SecretString};
use time::OffsetDateTime;
use url::{Host, Origin, Url};

#[derive(Eq, Hash, PartialEq)]
pub(super) struct Scope {
    path: CookiePath,
    name: String,
}

pub(super) struct Stored {
    pair: SecretString,
    expires: CookieExpiration,
    visible: bool,
}

type Groups = IndexMap<CookieDomain, IndexMap<Scope, Stored>>;

// A domain cookie cannot grant access to another origin, even on a different port of the same host.
pub(super) struct RedirectCookies {
    pub(super) entries: IndexMap<Origin, Groups>,
    pub(super) now: fn() -> OffsetDateTime,
}

impl RedirectCookies {
    fn receive(&mut self, headers: &HeaderMap, url: &Url, now: OffsetDateTime) {
        let encoding = header_encoding(headers);
        let groups = self.entries.entry(url.origin()).or_default();
        let mut live = Vec::new();
        for field in headers.get_all(SET_COOKIE) {
            let text = decode_value(field.as_bytes(), encoding);
            let Some((cookie, ports, visible)) = parse_redirect_cookie(&text, url, now) else {
                continue;
            };
            let scope = Scope {
                path: cookie.path.clone(),
                name: cookie.name().to_owned(),
            };
            if cookie.expires_by(&now) {
                groups
                    .get_mut(&cookie.domain)
                    .and_then(|group| group.shift_remove(&scope));
                continue;
            }
            if allows_port(ports.as_deref(), url) {
                let secure = cookie.secure() == Some(true);
                let stored = Stored {
                    pair: SecretString::from(cookie.stripped().to_string()),
                    expires: cookie.expires,
                    visible: visible && (!secure || url.scheme() == "https"),
                };
                live.push((cookie.domain, scope, stored));
            }
        }
        // CookieJar processes expiry before updating each scope with the last live cookie in the batch.
        for (domain, scope, stored) in live {
            groups.entry(domain).or_default().insert(scope, stored);
        }
    }

    pub(super) fn apply(
        &mut self,
        headers: &HeaderMap,
        source_url: &Url,
        next: &mut OutboundRequest,
    ) -> Result<(), TransportError> {
        let now = (self.now)().truncate_to_second();
        self.receive(headers, source_url, now);
        let Some(groups) = self.entries.get(&next.url.origin()) else {
            return Ok(());
        };
        let target = cookie_target(&next.url);
        // Equal-length paths keep CookieJar's domain order and insertion order within each domain.
        let mut selected: Vec<_> = groups
            .values()
            .flat_map(IndexMap::iter)
            .filter(|(scope, cookie)| {
                cookie.visible && !cookie.expires.expires_by(&now) && scope.path.matches(&target)
            })
            .collect();
        if selected.is_empty() {
            return Ok(());
        }
        selected.sort_by_key(|(scope, _)| Reverse(scope.path.len()));
        let pairs = selected
            .iter()
            .map(|(_, cookie)| cookie.pair.expose_secret());
        let mut value =
            HeaderValue::try_from(pairs.collect::<Vec<_>>().join("; ")).map_err(|source| {
                TransportError::InvalidHeader {
                    name: COOKIE.to_string(),
                    source,
                }
            })?;
        value.set_sensitive(true);
        next.headers.insert(COOKIE, value);
        Ok(())
    }
}

fn allows_port(ports: Option<&str>, url: &Url) -> bool {
    let Some(list) = ports else { return true };
    let ipv6 = matches!(url.host(), Some(Host::Ipv6(_)));
    let port = url.port().filter(|_| !ipv6).unwrap_or(80).to_string();
    list.split(',')
        .take_while(|item| item.parse::<i64>().is_ok())
        .any(|item| item == port)
}

// CookieJar uppercases escapes without decoding encoded slashes. The wire URL keeps its spelling.
fn cookie_target(url: &Url) -> Url {
    let mut path = String::with_capacity(url.path().len());
    for (index, part) in url.path().split('%').enumerate() {
        let mut suffix = part;
        if index != 0 {
            path.push('%');
            if let Some((digits, tail)) = part.split_at_checked(2)
                && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                path.push_str(&digits.to_ascii_uppercase());
                suffix = tail;
            }
        }
        for byte in suffix.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/;:@&=+$,!*'()".contains(&byte) {
                path.push(char::from(byte));
            } else {
                path.push_str(percent_encode_byte(byte));
            }
        }
    }
    let mut target = url.clone();
    target.set_path(&path);
    target
}
