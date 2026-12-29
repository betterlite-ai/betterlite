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

fn httpx_route(name: &str, value: &str, secure: &mut Vec<String>) -> ProxyRoute {
    let invalid = || ProxyRoute::Invalid {
        name: name.to_owned(),
    };
    let control = value.bytes().any(|byte| byte.is_ascii_control());
    let (false, Ok(url)) = (control, Url::parse(value)) else {
        return invalid();
    };
    match url.scheme() {
        "http" => {}
        "https" => secure.push(name.to_owned()),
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

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

// A NUL separates the trust path and secure mounts because environment variables cannot contain NUL.
#[must_use]
pub fn httpx_settings(policy: &ProxyPolicy) -> Option<(Option<&str>, &str)> {
    let tagged = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
    let (_, settings) = tagged.split_once('\0')?;
    let (path, names) = settings.split_once('\0')?;
    Some(((!path.is_empty()).then_some(path), names))
}

#[must_use]
pub fn uses_tls(policy: &ProxyPolicy, target: &str) -> bool {
    let Some((_, names)) = httpx_settings(policy) else {
        return false;
    };
    names.split(',').any(|name| name == target)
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
        if !entry.is_empty() && pattern(entry, true).is_none() {
            let name = "no".to_owned();
            invalid = Some((name.clone(), ProxyRoute::Invalid { name }));
        }
    }
    let mut secure = Vec::new();
    let primary = proxies
        .into_iter()
        .filter(|(name, _)| matches!(name.as_str(), "http" | "https" | "all"))
        .map(|(name, value)| {
            let prefix = if value.contains("://") { "" } else { "http://" };
            let route = httpx_route(&name, &format!("{prefix}{value}"), &mut secure);
            (name, route)
        })
        .chain(invalid)
        .collect();
    let ca = environment.get("SSL_CERT_FILE").map_or("", String::as_str);
    let names = secure.join(",");
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}\0{ca}\0{names}"),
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
        pattern(entry, false).is_some_and(|pattern| {
            // HTTPX orders mounts by port, host, then scheme. A tie keeps the proxy first.
            let specific =
                pattern.port().is_some() || pattern.host_str().is_some_and(|host| host != "*");
            let preferred =
                specific || proxy_scheme == "all" && pattern.scheme() == target.scheme();
            preferred && matches_url(&pattern, target)
        })
    })
}

fn pattern(entry: &str, validating: bool) -> Option<Url> {
    if entry.is_empty() || entry.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    if let Some((scheme, suffix)) = entry.split_once("://") {
        return mount(scheme, suffix, validating);
    }
    let address = entry.split('/').next()?;
    if ipv6(address).is_some() {
        return mount("all", &format!("[{entry}]"), validating);
    }
    if entry.eq_ignore_ascii_case("localhost") || address.parse::<Ipv4Addr>().is_ok() {
        return mount("all", entry, validating);
    }
    mount("all", &format!("*{entry}"), validating)
}

// Parse a bracketed literal or stop at the first colon before touching HTTPX's integer port.
fn mount(scheme: &str, suffix: &str, validating: bool) -> Option<Url> {
    let parts = [scheme, "://", suffix];
    if parts.into_iter().flat_map(str::chars).count() > 65_536 {
        return None;
    }
    let authority = suffix.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let bracketed = host_port
        .strip_prefix('[')
        .and_then(|rest| rest.rsplit_once(']'));
    let (host, text) = if let Some((literal, tail)) = bracketed {
        ipv6(literal)?;
        let port = tail.strip_prefix(':').unwrap_or(tail);
        (format!("[{literal}]"), port)
    } else {
        let (name, port) = host_port.split_once(':').unwrap_or((host_port, ""));
        let domain = if name.is_empty() { "*" } else { name };
        (hostname(domain)?, port)
    };
    let number = port_number(text, validating)?;
    let label = if validating { "*" } else { &host };
    let url = Url::parse(&format!("{scheme}://{label}:{number}")).ok()?;
    if !validating
        && (url.host_str()? != host
            || !text.is_empty() && scheme != url.scheme() && url.port().is_none())
    {
        return None;
    }
    Some(url)
}

fn ipv6(address: &str) -> Option<Ipv6Addr> {
    let host = match address.split_once('%') {
        Some((_, scope)) if scope.is_empty() || scope.contains('%') => return None,
        Some((literal, _)) => literal,
        None => address,
    };
    host.parse().ok()
}

fn hostname(name: &str) -> Option<String> {
    if !name.is_ascii() || name.starts_with("xn--") {
        let ascii = Host::parse(name).ok()?.to_string();
        return (!name.contains('*')).then_some(ascii);
    }
    let mut parts = name.split('.');
    if parts.clone().count() == 4
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        name.parse::<Ipv4Addr>().ok()?;
    }
    Some(name.to_ascii_lowercase())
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

fn port_number(text: &str, validating: bool) -> Option<String> {
    if text.is_empty() {
        return Some(String::new());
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
    match number.parse::<u16>() {
        Ok(value) if value == 0 || !trimmed.starts_with('-') => Some(value.to_string()),
        Ok(_) | Err(_) => validating.then(String::new),
    }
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
