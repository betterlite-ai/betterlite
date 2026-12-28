use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use url::Url;

use super::{ProxyPolicy, environment_proxies, parse_route};

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

impl ProxyPolicy {
    #[must_use]
    pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> Self {
        let mut proxies = environment_proxies(environment);
        let exclusions = proxies.remove("no").unwrap_or_default();
        let primary = proxies
            .into_iter()
            .filter(|(name, _)| matches!(name.as_str(), "http" | "https" | "all"))
            .map(|(name, value)| {
                let prefix = if value.contains("://") { "" } else { "http://" };
                let route = parse_route(&name, &format!("{prefix}{value}"), None);
                (name, route)
            })
            .collect();
        Self {
            no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}"),
            primary,
            fallback: BTreeMap::new(),
            warnings: Vec::new(),
        }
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

fn bypasses(no_proxy: &str, host: &str) -> bool {
    if no_proxy == "*" {
        return true;
    }
    let lowered = host.to_lowercase();
    let host_only = lowered
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(lowered.as_str(), |(prefix, _)| prefix);
    no_proxy
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| {
            let name = entry.trim_start_matches('.').to_lowercase();
            let suffix = format!(".{name}");
            // only an IPv6 host loses a tail to the port split, and it has no dots for a suffix
            lowered.ends_with(&suffix) || host_only == name || lowered == name
        })
}

pub(super) fn bypasses_http(policy: &ProxyPolicy, url: &Url) -> bool {
    if let Some(exclusions) = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX) {
        bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme()))
    } else {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        bypasses(&policy.no_proxy, host)
    }
}

pub(super) fn bypasses_websocket(no_proxy: &str, url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    url.port_or_known_default()
        .is_some_and(|port| bypasses(no_proxy, &format!("{host}:{port}")))
}
