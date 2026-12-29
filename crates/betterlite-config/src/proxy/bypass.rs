use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use regex_syntax::hir::{Class, HirKind};
use secrecy::SecretString;
use unicode_ident::is_xid_continue;
use url::Url;

use super::{
    ProxyCredentials, ProxyPolicy, ProxyRoute, ProxyServer, bypasses, environment_proxies,
};

fn proxy_host(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if let Some(inner) = raw.strip_prefix('[') {
        inner.strip_suffix(']')?.parse::<Ipv6Addr>().ok()?;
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
    // HTTPX uses IDNA2008, so reject compatibility mappings that silently change a label.
    let host = raw
        .to_lowercase()
        .replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".");
    let encoded = idna::domain_to_ascii_strict(&host).ok()?;
    let (decoded, _) = idna::domain_to_unicode(&encoded);
    let valid = host.chars().all(|ch| ch.is_ascii() || is_xid_continue(ch));
    (valid && decoded == host).then_some(encoded)
}

#[derive(Default)]
struct Mounts {
    secure: Vec<String>,
    deferred: Vec<String>,
}

fn proxy_port(text: &str, default: u16, name: &str, mounts: &mut Mounts) -> Option<u16> {
    if text.is_empty() {
        return Some(default);
    }
    let signed = text.trim();
    let digits = signed.strip_prefix(['+', '-']).unwrap_or(signed);
    if digits.split('_').any(str::is_empty) {
        return None;
    }
    let mut number = digits.replace('_', "");
    if !number.is_ascii() {
        // Python 3.13 uses Unicode 15.1 decimal blocks, including consecutive sets of ten digits.
        let pattern = regex_syntax::parse(r"[\p{Decimal_Number}&&\p{age:15.1}]").ok()?;
        let HirKind::Class(Class::Unicode(set)) = pattern.kind() else {
            return None;
        };
        let decimal = |ch: char| {
            let range = set
                .iter()
                .find(|block| (block.start()..=block.end()).contains(&ch))?;
            let offset = u32::from(ch).checked_sub(u32::from(range.start()))?;
            char::from_digit(offset.checked_rem(10)?, 10)
        };
        number = number.chars().map(decimal).collect::<Option<_>>()?;
    }
    if number.len() > 4300 || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = number
        .parse::<u16>()
        .ok()
        .filter(|value| *value == 0 || !signed.starts_with('-'));
    // HTTPX accepts numeric ports outside the TCP range until it tries to connect.
    if port.is_none() {
        mounts.deferred.push(name.to_owned());
    }
    port
}

fn httpx_route(name: &str, value: &str, mounts: &mut Mounts) -> Option<ProxyRoute> {
    let control = value.bytes().any(|byte| byte.is_ascii_control());
    if control || value.chars().count() > 65_536 {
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
    let port = proxy_port(port_text, default, name, mounts)?;
    let (username, password) = user.split_once(':').unwrap_or((user, ""));
    let decode = |text: &str| percent_decode_str(text).decode_utf8_lossy().into_owned();
    let credentials = (!username.is_empty() || !password.is_empty()).then(|| ProxyCredentials {
        username: decode(username),
        password: SecretString::from(decode(password)),
    });
    Some(ProxyRoute::Forward(Arc::new(ProxyServer {
        host,
        port,
        credentials,
    })))
}

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

pub struct HttpxSettings<'policy> {
    pub ca_file: Option<&'policy str>,
    pub secure: &'policy str,
    pub deferred: &'policy str,
}

// Environment variables cannot contain NUL, so the separator preserves every path and exclusion.
#[must_use]
pub fn httpx_settings(policy: &ProxyPolicy) -> Option<HttpxSettings<'_>> {
    let tagged = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
    let (_, settings) = tagged.split_once('\0')?;
    let (path, names) = settings.split_once('\0')?;
    let (secure, deferred) = names.split_once('\0')?;
    Some(HttpxSettings {
        ca_file: (!path.is_empty()).then_some(path),
        secure,
        deferred,
    })
}

#[must_use]
pub fn uses_tls(policy: &ProxyPolicy, target: &str) -> bool {
    let Some(settings) = httpx_settings(policy) else {
        return false;
    };
    settings.secure.split(',').any(|name| name == target)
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
    let wide = mounts.deferred.join(",");
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}\0{ca}\0{names}\0{wide}"),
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
