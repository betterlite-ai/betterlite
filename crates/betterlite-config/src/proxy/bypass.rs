use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use url::Url;

use super::{ProxyPolicy, ProxyRoute, bypasses, environment_proxies, parse_route};
use crate::sections::provider_url_destination::pattern::Scheme;

pub(super) type Routes = BTreeMap<Mount, ProxyRoute>;

// Mount priority and lookup depend on the target scheme alone, regardless of the connection to the proxy.
#[derive(Clone, Debug, Eq)]
pub struct Mount {
    pub target: String,
    pub scheme: Scheme,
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

pub(super) fn primary_routes(proxies: &BTreeMap<String, String>, httpx: bool) -> Routes {
    let mut primary = BTreeMap::new();
    for (name, value) in proxies {
        if httpx && !matches!(name.as_str(), "http" | "https" | "all") {
            continue;
        }
        let prefix = if value.contains("://") { "" } else { "http://" };
        let (mount, parsed) = parse_route(name, &format!("{prefix}{value}"), None, httpx);
        let route = match parsed {
            // websockets rewrites an http:// SOCKS_PROXY value to socks5h://, which it cannot dial without python-socks
            ProxyRoute::Forward(_) if name == "socks" => ProxyRoute::Unsupported {
                scheme: "socks5h".to_owned(),
            },
            other @ (ProxyRoute::Forward(_)
            | ProxyRoute::Unsupported { .. }
            | ProxyRoute::Invalid { .. }) => other,
        };
        primary.insert(mount, route);
    }
    primary
}

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

#[must_use]
pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> ProxyPolicy {
    let mut proxies = environment_proxies(environment);
    let exclusions = proxies.remove("no").unwrap_or_default();
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}"),
        primary: primary_routes(&proxies, true),
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

#[must_use]
pub fn exchange_exclusions(policy: &ProxyPolicy, target: &Url) -> String {
    let Some(entries) = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX) else {
        return policy.no_proxy.clone();
    };
    // Reqwest also bypasses the bare domain for a leading dot. HTTPX reserves it for subdomains.
    entries
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.starts_with('.') || bypasses_url(entry, target, true))
        .collect::<Vec<_>>()
        .join(",")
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
