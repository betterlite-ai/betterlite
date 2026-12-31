use std::cmp::Reverse;

use betterlite_http::proxy::limits::body_text::{decode_value, header_encoding};
use betterlite_http::proxy::outbound::{OutboundRequest, parse_redirect_cookie};
use betterlite_http::proxy::transport_error::TransportError;
use cookie_store::{CookieDomain, CookieExpiration, CookiePath};
use http::header::{COOKIE, HeaderMap, HeaderValue, SET_COOKIE};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use time::OffsetDateTime;
use url::{Host, Origin, Url};

// A domain cookie cannot grant access to another origin, even on a different port of the same host.
#[derive(Eq, Hash, PartialEq)]
pub(super) struct Scope {
    origin: Origin,
    domain: CookieDomain,
    path: CookiePath,
    name: String,
}

pub(super) struct Stored {
    pair: SecretString,
    expires: CookieExpiration,
    visible: bool,
}

pub(super) struct RedirectCookies {
    pub(super) entries: IndexMap<Scope, Stored>,
    pub(super) now: fn() -> OffsetDateTime,
}

impl RedirectCookies {
    fn receive(&mut self, headers: &HeaderMap, url: &Url, now: OffsetDateTime) {
        let encoding = header_encoding(headers);
        let mut live = Vec::new();
        for field in headers.get_all(SET_COOKIE) {
            let text = decode_value(field.as_bytes(), encoding);
            let Some((cookie, ports, visible)) = parse_redirect_cookie(&text, url, now) else {
                continue;
            };
            let scope = Scope {
                origin: url.origin(),
                domain: cookie.domain.clone(),
                path: cookie.path.clone(),
                name: cookie.name().to_owned(),
            };
            if cookie.expires_by(&now) {
                self.entries.shift_remove(&scope);
            } else if allows_port(ports.as_deref(), url) {
                let secure = cookie.secure() == Some(true);
                let stored = Stored {
                    pair: SecretString::from(cookie.stripped().to_string()),
                    expires: cookie.expires,
                    visible: visible && (!secure || url.scheme() == "https"),
                };
                live.push((scope, stored));
            }
        }
        // CookieJar processes expiry before updating each scope with the last live cookie in the batch.
        self.entries.extend(live);
    }

    pub(super) fn apply(
        &mut self,
        headers: &HeaderMap,
        source_url: &Url,
        next: &mut OutboundRequest,
    ) -> Result<(), TransportError> {
        let now = (self.now)().truncate_to_second();
        self.receive(headers, source_url, now);
        let origin = next.url.origin();
        let mut selected: Vec<_> = self
            .entries
            .iter()
            .filter(|(scope, cookie)| {
                scope.origin == origin
                    && cookie.visible
                    && !cookie.expires.expires_by(&now)
                    && scope.path.matches(&next.url)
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
