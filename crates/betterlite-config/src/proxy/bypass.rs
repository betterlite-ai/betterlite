use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use secrecy::SecretString;
use unicode_general_category::{GeneralCategory, get_general_category};
use url::{Host, Url};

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
        if !entry.is_empty() && pattern(entry).is_none() {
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
    let mut mounts = exclusions.split(',').map(str::trim).filter_map(pattern);
    mounts.any(|mount| {
        let specific = !matches!(mount.scheme.as_str(), "" | "all");
        if specific && mount.scheme != target.scheme() {
            return false;
        }
        let any_host = matches!(mount.host.as_str(), "" | "*");
        // A proxy wins ties when HTTPX sorts mounts by port, host, then scheme.
        match mount.port {
            Port::OutOfRange => return false,
            Port::Exact(port) if Some(port) != target.port() => return false,
            Port::Any if any_host => return specific && !scheme_proxy,
            Port::Any | Port::Exact(_) => {}
        }
        any_host || matches_host(&mount.host, target.host_str().unwrap_or_default())
    })
}

struct Pattern {
    scheme: String,
    host: String,
    port: Port,
}

enum Port {
    Any,
    Exact(u16),
    OutOfRange,
}

fn pattern(entry: &str) -> Option<Pattern> {
    if entry.is_empty() || entry.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    // HTTPX classifies the original entry before parsing the resulting mount authority.
    let address = entry.split('/').next()?;
    let mount = if entry.contains("://") {
        entry.to_owned()
    } else if address.parse::<Ipv4Addr>().is_ok() || entry.eq_ignore_ascii_case("localhost") {
        format!("all://{entry}")
    } else if ipv6(address) {
        format!("all://[{entry}]")
    } else {
        format!("all://*{entry}")
    };
    if mount.chars().count() > 65_536 {
        return None;
    }
    let (scheme, authority) = split_authority(&mount)?;
    let bracketed = authority
        .strip_prefix('[')
        .and_then(|rest| rest.rsplit_once(']'));
    let (host, text) = if let Some((literal, tail)) = bracketed {
        if !ipv6(literal) {
            return None;
        }
        (literal.to_owned(), tail.strip_prefix(':').unwrap_or(tail))
    } else {
        let (name, port) = authority.split_once(':').unwrap_or((authority, ""));
        (hostname(name)?, port)
    };
    Some(Pattern {
        scheme: scheme.to_ascii_lowercase(),
        host,
        port: normalize_port(scheme, text)?,
    })
}

fn split_authority(mount: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = mount.split_once(':')?;
    let mut bytes = scheme.bytes();
    let valid = bytes.next().is_none_or(|first| first.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte));
    let (name, path) = if valid { (scheme, rest) } else { ("", mount) };
    let suffix = path.strip_prefix("//").unwrap_or_default();
    let authority = suffix.split(['/', '?', '#']).next()?;
    Some((name, authority.rsplit('@').next()?))
}

fn ipv6(address: &str) -> bool {
    let host = match address.split_once('%') {
        Some((_, scope)) if scope.is_empty() || scope.contains('%') => return false,
        Some((literal, _)) => literal,
        None => address,
    };
    host.parse::<Ipv6Addr>().is_ok()
}

fn hostname(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if !name.is_ascii() || lower.starts_with("xn--") {
        if name.contains('*') {
            return None;
        }
        return Some(Host::parse(name).ok()?.to_string());
    }
    let mut parts = name.split('.');
    if parts.clone().count() == 4
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        name.parse::<Ipv4Addr>().ok()?;
    }
    Some(lower)
}

fn decimal(digit: char) -> Option<char> {
    // Unicode decimal digits occur in contiguous sets of ten, sometimes adjacent.
    let run = ('0'..=digit)
        .rev()
        .take_while(|value| get_general_category(*value) == GeneralCategory::DecimalNumber)
        .count();
    let offset = u32::try_from(run.checked_sub(1)?).ok()?;
    char::from_digit(offset.checked_rem(10)?, 10)
}

fn normalize_port(scheme: &str, text: &str) -> Option<Port> {
    if text.is_empty() {
        return Some(Port::Any);
    }
    let trimmed = text.trim();
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.split('_').any(str::is_empty) {
        return None;
    }
    let values = digits.split('_').flat_map(str::chars);
    let number = values.map(decimal).collect::<Option<String>>()?;
    if number.len() > 4300 {
        return None;
    }
    match (scheme, number.parse::<u16>()) {
        (_, Err(_)) => Some(Port::OutOfRange),
        (_, Ok(1..)) if trimmed.starts_with('-') => Some(Port::OutOfRange),
        ("http" | "ws", Ok(80)) | ("https" | "wss", Ok(443)) | ("ftp", Ok(21)) => Some(Port::Any),
        (_, Ok(value)) => Some(Port::Exact(value)),
    }
}

fn matches_host(expected: &str, host: &str) -> bool {
    let actual = host.trim_matches(['[', ']']);
    let Some(suffix) = expected.strip_prefix('*') else {
        return actual == expected;
    };
    let domain = suffix.strip_prefix('.').unwrap_or(suffix);
    let prefix = actual
        .strip_suffix(domain)
        .and_then(|part| part.strip_suffix('.'));
    (domain == suffix && actual == domain) || prefix.is_some_and(|part| !part.is_empty())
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
