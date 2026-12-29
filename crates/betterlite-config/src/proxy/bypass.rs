use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::ParseIntError;
use std::sync::Arc;

use dec_from_char::normalize_decimals;
use idna::uts46::{AsciiDenyList, DnsLength::VerifyAllowRootDot, Hyphens::Check, Uts46};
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
        if parts.next() == Some("") || parts.next().is_some() {
            return None;
        }
        return Some(raw.to_owned());
    }
    if raw.contains([':', '[', ']']) {
        return None;
    }
    let numeric = |part: &str| !part.is_empty() && part.bytes().all(|digit| digit.is_ascii_digit());
    if raw.split('.').count() == 4 && raw.split('.').all(numeric) {
        raw.parse::<Ipv4Addr>().ok()?;
    }
    if raw.is_ascii() {
        return Some(raw.to_ascii_lowercase());
    }
    let dots = ['\u{3002}', '\u{ff0e}', '\u{ff61}'];
    idna_host(&raw.to_lowercase().replace(dots, "."))
}

fn idna_host(host: &str) -> Option<String> {
    let bytes = host.as_bytes();
    let encoded = Uts46::new()
        .to_ascii(bytes, AsciiDenyList::STD3, Check, VerifyAllowRootDot)
        .ok()?;
    // UTS 46 checks joiners and bidi. HTTPX also enforces RFC 5892 ContextO per label.
    let invalid = Regex::new(concat!(
        r"[^\pL\pM\d\-\u00b7\u0375\u05f3\u05f4\u30fb\u200c\u200d]|",
        r"(^|[^l])\u00b7|\u00b7($|[^l])|\u0375($|\P{sc=Greek})|(^|\P{sc=Hebrew})[\u05f3\u05f4]|",
        r"^[^\p{sc=Han}\p{sc=Hiragana}\p{sc=Katakana}]*\u30fb[^\p{sc=Han}\p{sc=Hiragana}\p{sc=Katakana}]*$"
    )).ok()?;
    let (decoded, _) = idna::domain_to_unicode(&encoded);
    for (source, label) in host.split('.').zip(decoded.split('.')) {
        if invalid.is_match(label) || (!source.is_ascii() && source != label) {
            return None;
        }
    }
    Some(encoded.into_owned())
}

#[derive(Default)]
struct Mounts {
    secure: Vec<String>,
    deferred: Vec<String>,
}

fn proxy_port(text: &str, default: u16) -> Option<Result<u16, ParseIntError>> {
    if text.is_empty() {
        return Some(Ok(default));
    }
    let signed = text.trim();
    let digits = signed.strip_prefix(['+', '-']).unwrap_or(signed);
    let valid = Regex::new(r"^[\d&&\p{age=15.1}](?:_?[\d&&\p{age=15.1}])*$").ok()?;
    let number = normalize_decimals(&digits.replace('_', ""));
    if number.len() > 4300 || !valid.is_match(digits) {
        return None;
    }
    let negative = signed.starts_with('-') && !number.trim_matches('0').is_empty();
    let port = if negative { signed } else { &number };
    Some(port.parse())
}

fn proxy_credentials(user: &str, suffix: &str) -> Option<ProxyCredentials> {
    let url = Url::parse(&format!("proxy://host{suffix}")).ok()?;
    let parts = [Some(url.path()), url.query(), url.fragment()];
    if parts.into_iter().flatten().any(|part| part.len() > MAX_URL) {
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
        "http" => 80,
        "https" => {
            mounts.secure.push(name.to_owned());
            443
        }
        _ if protocol.contains([':', '@', '/', '?', '#']) => return None,
        _ => return Some(ProxyRoute::Unsupported { scheme: protocol }),
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let (user, address) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (raw, port_text) = address
        .rsplit_once(':')
        .filter(|_| !address.ends_with(']'))
        .unwrap_or((address, ""));
    let host = proxy_host(raw)?;
    let credentials = if matches!(user, "" | ":") {
        None
    } else {
        Some(proxy_credentials(user, rest.strip_prefix(authority)?)?)
    };
    let parsed = proxy_port(port_text, default)?;
    // Empty hosts and out-of-range numeric ports fail only when selected.
    let Some(port) = parsed.ok().filter(|_| !host.is_empty()) else {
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
    let (_, settings) = tagged.split_once('\0')?;
    let (path, names) = settings.split_once('\0')?;
    let (secure, deferred) = names.split_once('\0')?;
    Some(((!path.is_empty()).then_some(path), secure, deferred))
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
