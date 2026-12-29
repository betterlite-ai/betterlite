use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use netrc_rs::Netrc;
use percent_encoding::percent_decode_str;
use secrecy::SecretString;
use url::Url;

use super::{ProxyCredentials, ProxyPolicy, ProxyRoute, bypasses, environment_proxies, forward};
use crate::sections::provider_url_destination::pattern::Scheme;

// Mount priority and lookup depend on the target scheme alone, regardless of the connection to the proxy.
#[derive(Clone, Debug, Eq)]
pub struct Mount {
    target: String,
    pub scheme: Scheme,
    pub httpx: bool,
    pub ca_file: Option<String>,
}

impl Borrow<str> for Mount {
    fn borrow(&self) -> &str {
        &self.target
    }
}

impl PartialEq for Mount {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
    }
}

impl Ord for Mount {
    fn cmp(&self, other: &Self) -> Ordering {
        self.target.cmp(&other.target)
    }
}

impl PartialOrd for Mount {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(super) fn credentials_from_url(url: &Url, httpx: bool) -> Option<ProxyCredentials> {
    let decode = |value: &str| {
        let bytes = percent_decode_str(value);
        if httpx {
            Some(bytes.decode_utf8_lossy().into_owned())
        } else {
            bytes.decode_utf8().ok().map(Cow::into_owned)
        }
    };
    Some(ProxyCredentials {
        username: decode(url.username())?,
        password: SecretString::from(decode(url.password().unwrap_or_default())?),
    })
}

pub(super) fn parse_route(
    name: &str,
    value: &str,
    netrc: Option<&Netrc>,
    httpx: bool,
) -> (Mount, ProxyRoute) {
    let mut mount = Mount {
        target: name.to_owned(),
        scheme: Scheme::Http,
        httpx,
        ca_file: None,
    };
    let route = match Url::parse(value) {
        Ok(url) if url.scheme() == "http" => forward(name, &url, netrc, httpx),
        Ok(url) if httpx && url.scheme() == "https" => {
            mount.scheme = Scheme::Https;
            forward(name, &url, netrc, httpx)
        }
        Ok(url) => ProxyRoute::Unsupported {
            scheme: url.scheme().to_owned(),
        },
        Err(_) => ProxyRoute::Invalid {
            name: name.to_owned(),
        },
    };
    (mount, route)
}

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

#[must_use]
pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> ProxyPolicy {
    let mut proxies = environment_proxies(environment);
    let exclusions = proxies.remove("no").unwrap_or_default();
    // HTTPX drops replaced mounts before it constructs and validates the proxy URLs.
    for entry in exclusions.split(',').map(str::trim) {
        if entry == "*" {
            proxies.clear();
        } else if let Some(scheme) = entry.strip_suffix("://") {
            proxies.remove(scheme);
        }
    }
    let primary = proxies
        .into_iter()
        .filter(|(name, _)| matches!(name.as_str(), "http" | "https" | "all"))
        .map(|(name, value)| {
            let prefix = if value.contains("://") { "" } else { "http://" };
            let (mut mount, route) = parse_route(&name, &format!("{prefix}{value}"), None, true);
            mount.ca_file = environment
                .get("SSL_CERT_FILE")
                .filter(|path| !path.is_empty())
                .cloned();
            (mount, route)
        })
        .collect();
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}"),
        primary,
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

fn bypasses_url(exclusions: &str, target: &Url, scheme_proxy: bool) -> bool {
    let proxy_scheme = if scheme_proxy { target.scheme() } else { "all" };
    exclusions.split(',').map(str::trim).any(|entry| {
        // A bare wildcard clears all mounts. An identical mount replaces the proxy.
        if entry == "*" || entry.strip_suffix("://") == Some(proxy_scheme) {
            return true;
        }
        pattern(entry).is_some_and(|pattern| {
            // HTTPX orders mounts by port, host, then scheme. A tie keeps the proxy first.
            let specific =
                pattern.port().is_some() || pattern.host_str().is_some_and(|host| host != "*");
            let preferred =
                specific || proxy_scheme == "all" && pattern.scheme() == target.scheme();
            preferred && matches_url(&pattern, target)
        })
    })
}

fn pattern(entry: &str) -> Option<Url> {
    if entry.is_empty() {
        return None;
    }
    if let Some((scheme, suffix)) = entry.split_once("://") {
        let authority = suffix.split(['/', '?', '#']).next()?;
        if authority.is_empty() || authority.starts_with(':') {
            return Url::parse(&format!("{scheme}://*{authority}")).ok();
        }
        return Url::parse(entry).ok();
    }
    let address = entry.split('/').next()?;
    if address.parse::<Ipv6Addr>().is_ok() {
        return Url::parse(&format!("all://[{address}]")).ok();
    }
    if entry.eq_ignore_ascii_case("localhost") || address.parse::<Ipv4Addr>().is_ok() {
        return Url::parse(&format!("all://{entry}")).ok();
    }
    Url::parse(&format!("all://*{entry}")).ok()
}

fn matches_url(pattern: &Url, target: &Url) -> bool {
    if (pattern.scheme() != "all" && pattern.scheme() != target.scheme())
        || pattern
            .port()
            .is_some_and(|port| Some(port) != target.port())
    {
        return false;
    }
    let expected = pattern.host_str().unwrap_or_default().to_ascii_lowercase();
    let actual = target.host_str().unwrap_or_default().to_ascii_lowercase();
    match expected.strip_prefix('*') {
        Some("") => true,
        Some(suffix) if suffix.starts_with('.') => actual.ends_with(suffix),
        Some(domain) => {
            actual == domain
                || actual
                    .strip_suffix(domain)
                    .is_some_and(|subdomain| subdomain.ends_with('.'))
        }
        None => actual == expected,
    }
}

pub(super) fn bypasses_http(policy: &ProxyPolicy, url: &Url) -> bool {
    policy
        .no_proxy
        .strip_prefix(HTTPX_NO_PROXY_PREFIX)
        .map_or_else(
            || {
                let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
                bypasses(&policy.no_proxy, host)
            },
            |exclusions| bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme())),
        )
}
