use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use certpath::names::idna::domain_to_ascii;
use dec_from_char::normalize_decimals;
use percent_encoding::percent_decode_str;
use regex::Regex;
use secrecy::SecretString;
use url::Url;

use super::{
    ProxyCredentials, ProxyPolicy, ProxyRoute, ProxyServer, bypasses, environment_proxies,
};

const MAX_URL: usize = 0x0001_0000;

fn proxy_host(raw: &str) -> Option<String> {
    if let Some(inner) = raw.strip_prefix('[') {
        let mut parts = inner.strip_suffix(']')?.split('%');
        parts.next()?.parse::<Ipv6Addr>().ok()?;
        if !raw.is_ascii() || parts.next() == Some("") || parts.next().is_some() {
            return None;
        }
        return Some(raw.to_owned());
    }
    let ipv4 = Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$").ok()?;
    if ipv4.is_match(raw) {
        raw.parse::<Ipv4Addr>().ok()?;
    }
    if raw.is_ascii() {
        return (!raw.contains([':', '[', ']'])).then(|| raw.to_ascii_lowercase());
    }
    let dots = ['\u{3002}', '\u{ff0e}', '\u{ff61}'];
    let host = raw.to_lowercase().replace(dots, ".");
    let mut encoded = domain_to_ascii(host.strip_suffix('.').unwrap_or(&host)).ok()?;
    if host.ends_with('.') {
        encoded.push('.');
    }
    Some(encoded)
}

#[derive(Default)]
struct Mounts {
    secure: Vec<String>,
    deferred: Vec<String>,
}

fn proxy_port(text: &str, default: &str) -> Option<String> {
    let trimmed = text.trim();
    let signed = if text.is_empty() { default } else { trimmed };
    let digits = signed.strip_prefix(['+', '-']).unwrap_or(signed);
    let valid = Regex::new(r"^[\d&&\p{age=15.1}](?:_?[\d&&\p{age=15.1}])*$").ok()?;
    let number = normalize_decimals(&digits.replace('_', ""));
    if number.len() > 4300 || !valid.is_match(digits) {
        return None;
    }
    let magnitude = number.trim_start_matches('0');
    if magnitude.is_empty() {
        return Some("0".to_owned());
    }
    let sign = if signed.starts_with('-') { "-" } else { "" };
    Some(format!("{sign}{magnitude}"))
}

fn quoted_len(text: &str, escaped: &str) -> usize {
    let extra = text
        .bytes()
        .filter(|&byte| !byte.is_ascii() || escaped.contains(char::from(byte)))
        .count();
    text.len().saturating_add(extra.saturating_mul(2))
}

fn proxy_auth(user: &str, suffix: &str, host: &str, port: &str) -> Option<ProxyCredentials> {
    let (resource, fragment) = suffix.split_once('#').unwrap_or((suffix, ""));
    let (path, query) = resource.split_once('?').unwrap_or((resource, ""));
    let mut segments = Vec::new();
    for segment in path.split('/').skip(1).filter(|part| *part != ".") {
        if segment == ".." {
            segments.pop();
        } else {
            segments.push(segment);
        }
    }
    let user_len = quoted_len(user, " \"#<>?`{}/;=@[\\]^|");
    let colon = if port.is_empty() { "" } else { ":" };
    let host_len = quoted_len(&format!("{host}{colon}{port}"), " <>^");
    let authority = user_len.saturating_add(host_len).saturating_add(1);
    let path_len = quoted_len(&segments.join("/"), " \"#<>?`{}").saturating_add(1);
    let search = quoted_len(query, " \"#<>");
    let anchor = quoted_len(fragment, " \"<>`");
    let lengths = [authority, path_len, search, anchor];
    if lengths.into_iter().any(|length| length > MAX_URL) {
        return None;
    }
    let (username, password) = user.split_once(':').unwrap_or((user, ""));
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    Some(ProxyCredentials {
        username: decode(username),
        password: SecretString::from(decode(password)),
    })
}

fn httpx_route(name: &str, value: &str, mounts: &mut Mounts) -> Option<ProxyRoute> {
    if value.chars().count() > MAX_URL || value.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let (scheme, rest) = value.split_once("://")?;
    let protocol = scheme.to_ascii_lowercase();
    let default = match protocol.as_str() {
        "http" => "80",
        "https" => {
            mounts.secure.push(name.to_owned());
            "443"
        }
        _ if protocol.contains([':', '@', '/', '?', '#']) => return None,
        _ => return Some(ProxyRoute::Unsupported { scheme: protocol }),
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let (user, address) = authority.rsplit_once('@').unwrap_or(("", authority));
    let split = address.rsplit_once(':').filter(|_| !address.ends_with(']'));
    let (raw, port_text) = split.unwrap_or((address, ""));
    let host = proxy_host(raw)?;
    let parsed = proxy_port(port_text, default)?;
    let credentials = if matches!(user, "" | ":") {
        None
    } else {
        let suffix = rest.strip_prefix(authority)?;
        let explicit = if parsed == default { "" } else { &parsed };
        Some(proxy_auth(user, suffix, &host, explicit)?)
    };
    let Some(port) = parsed.parse().ok().filter(|_| !host.is_empty()) else {
        mounts.deferred.push(name.to_owned());
        return None;
    };
    Some(ProxyRoute::Forward(Arc::new(ProxyServer {
        host,
        port,
        credentials,
    })))
}

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

// NUL cannot occur in an environment variable. Keep CA path, TLS and deferred mounts separate.
#[must_use]
pub fn httpx_settings(policy: &ProxyPolicy) -> Option<(Option<&str>, &str, &str)> {
    let tagged = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
    let mut fields = tagged.split('\0').skip(1);
    let path = fields.next().filter(|path| !path.is_empty());
    Some((path, fields.next()?, fields.next()?))
}

#[must_use]
pub fn uses_tls(policy: &ProxyPolicy, target: &str) -> bool {
    httpx_settings(policy)
        .is_some_and(|(_, secure, _)| secure.split(',').any(|name| name == target))
}

#[must_use]
pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> ProxyPolicy {
    let mut proxies = environment_proxies(environment);
    let exclusions = proxies.remove("no").unwrap_or_default();
    let mut mounts = Mounts::default();
    let primary = proxies
        .into_iter()
        .filter(|(name, _)| matches!(name.as_str(), "http" | "https" | "all"))
        .map(|(name, value)| {
            let prefix = if value.contains("://") { "" } else { "http://" };
            let route = httpx_route(&name, &format!("{prefix}{value}"), &mut mounts)
                .unwrap_or_else(|| ProxyRoute::Invalid { name: name.clone() });
            (name, route)
        })
        .collect();
    let ca = environment.get("SSL_CERT_FILE").map_or("", String::as_str);
    let names = mounts.secure.join(",");
    let deferred = mounts.deferred.join(",");
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}\0{ca}\0{names}\0{deferred}"),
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
        .and_then(|tag| tag.split('\0').next())
        .map_or_else(
            || {
                let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
                bypasses(&policy.no_proxy, host)
            },
            |exclusions| bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme())),
        )
}
