use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use secrecy::SecretString;
use url::Url;

use super::{
    ProxyCredentials, ProxyPolicy, ProxyRoute, ProxyServer, bypasses, environment_proxies,
};
use crate::sections::provider_url_destination::pattern::Scheme;

pub type Routes = BTreeMap<Mount, ProxyRoute>;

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

impl From<String> for Mount {
    fn from(target: String) -> Self {
        Self {
            target,
            scheme: Scheme::Http,
        }
    }
}

fn httpx_route(mount: &mut Mount, value: &str) -> ProxyRoute {
    let invalid = || ProxyRoute::Invalid {
        name: mount.target.clone(),
    };
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return invalid();
    }
    let Ok(url) = Url::parse(value) else {
        return invalid();
    };
    mount.scheme = match url.scheme() {
        "http" => Scheme::Http,
        "https" => Scheme::Https,
        other => {
            let scheme = other.to_owned();
            return ProxyRoute::Unsupported { scheme };
        }
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return invalid();
    };
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    let credentials =
        (!url.username().is_empty() || url.password().is_some()).then(|| ProxyCredentials {
            username: decode(url.username()),
            password: SecretString::from(decode(url.password().unwrap_or_default())),
        });
    ProxyRoute::Forward(Arc::new(ProxyServer {
        host: host.to_owned(),
        port,
        credentials,
    }))
}

// NUL cannot occur in an environment variable. Keep the HTTPX policy tag and trust path separate from the exclusions.
#[must_use]
pub fn httpx_settings(policy: &ProxyPolicy) -> Option<(Option<&str>, &str)> {
    let (path, exclusions) = policy.no_proxy.strip_prefix('\0')?.split_once('\0')?;
    let ca_file = (!path.is_empty()).then_some(path);
    Some((ca_file, exclusions))
}

fn exclusion(entry: &str, validating: bool) -> Option<Url> {
    if entry.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    pattern(entry).or_else(|| {
        let tail = entry.split_once("://").map_or(entry, |(_, rest)| rest);
        let authority = tail.split(['/', '?', '#']).next()?;
        let (host, text) = authority.rsplit_once(':')?;
        let port = text.trim();
        let digits = port.strip_prefix(['+', '-']).unwrap_or(port);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // HTTPX integer ports outside the socket range must pass syntax validation but can never match.
        let number = match port.parse::<u16>() {
            Ok(value) => value,
            Err(_) if digits.trim_matches('0').is_empty() => 0,
            Err(_) if validating => u16::MAX,
            Err(_) => return None,
        };
        pattern(&entry.replacen(authority, &format!("{host}:{number}"), 1))
    })
}

#[must_use]
pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> ProxyPolicy {
    let mut proxies = environment_proxies(environment);
    let exclusions = proxies.remove("no").unwrap_or_default();
    let mut invalid = None;
    for entry in exclusions.split(',').map(str::trim) {
        if entry == "*" {
            proxies.clear();
            invalid = None;
            break;
        }
        if let Some(scheme) = entry.strip_suffix("://") {
            proxies.remove(scheme);
        }
        if !entry.is_empty() && exclusion(entry, true).is_none() {
            let name = "no".to_owned();
            invalid = Some((Mount::from(name.clone()), ProxyRoute::Invalid { name }));
        }
    }
    let primary = proxies
        .into_iter()
        .filter(|(name, _)| matches!(name.as_str(), "http" | "https" | "all"))
        .map(|(name, value)| {
            let prefix = if value.contains("://") { "" } else { "http://" };
            let mut mount = Mount::from(name);
            let route = httpx_route(&mut mount, &format!("{prefix}{value}"));
            (mount, route)
        })
        .chain(invalid)
        .collect();
    let ca = environment.get("SSL_CERT_FILE").map_or("", String::as_str);
    ProxyPolicy {
        no_proxy: format!("\0{ca}\0{exclusions}"),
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
        exclusion(entry, false).is_some_and(|pattern| {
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
        return Url::parse(&format!("all://[{entry}]")).ok();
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
    httpx_settings(policy)
        .map(|(_, exclusions)| exclusions)
        .map_or_else(
            || {
                let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
                bypasses(&policy.no_proxy, host)
            },
            |exclusions| bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme())),
        )
}
