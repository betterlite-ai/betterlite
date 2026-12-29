use std::collections::BTreeMap;
use std::sync::Arc;

use percent_encoding::{AsciiSet, percent_decode_str, utf8_percent_encode};
use regex::{Captures, Regex};
use secrecy::SecretString;

use super::bidi::proxy_label;
use super::{
    DECIMAL_ZEROS, HTTPX_NO_PROXY_PREFIX, MOUNT, Mount, Routes, decimal_port, entries, hostname,
    ipv6,
};
use crate::proxy::ProxyRoute::{Forward, Invalid, Unsupported};
use crate::proxy::{ProxyCredentials, ProxyPolicy, ProxyRoute, ProxyServer};
use crate::sections::provider_url_destination::pattern::Scheme;

const LIMIT: usize = 0x0001_0000;
const HOST: &AsciiSet = &quoted(b" <>[]^");
const FRAGMENT: &AsciiSet = &quoted(b" \"<>`");
const QUERY: &AsciiSet = &FRAGMENT.remove(b'`').add(b'#');
const PATH: &AsciiSet = &FRAGMENT.add(b'{').add(b'}');
const USER: &AsciiSet = &PATH.union(quoted(b";=@[\\]^|"));

const fn quoted(mut delimiters: &[u8]) -> AsciiSet {
    let mut set = AsciiSet::EMPTY;
    while let [byte, rest @ ..] = delimiters {
        set = set.add(*byte);
        delimiters = rest;
    }
    set
}

#[must_use]
pub fn httpx_mount<'policy>(policy: &'policy ProxyPolicy, scheme: &str) -> Option<&'policy Mount> {
    policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
    [scheme, "all"]
        .into_iter()
        .find_map(|key| policy.primary.get_key_value(key).map(|(mount, _)| mount))
}

#[must_use]
pub fn httpx_proxy_error(policy: &ProxyPolicy) -> Option<String> {
    policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
    let Invalid { name } = policy.primary.get("invalid")? else {
        return None;
    };
    Some(name.clone())
}

pub(super) fn routes(proxies: &BTreeMap<String, String>, exclusions: &mut String) -> Routes {
    let mut mounts = Routes::new();
    for key in ["http", "https", "all"] {
        let Some(value) = proxies.get(key) else {
            continue;
        };
        if entries(exclusions).any(|entry| entry.strip_suffix("://") == Some(key)) {
            continue;
        }
        let Some((mount, route)) = httpx_settings(key, value) else {
            exclusions.clear();
            // The all route rejects every request. Only construction failures have the invalid marker.
            return Routes::from(["all", "invalid"].map(|slot| {
                let (name, target, scheme) = (key.to_owned(), slot.to_owned(), Scheme::Http);
                (Mount { target, scheme }, Invalid { name })
            }));
        };
        if let Unsupported { scheme } = &route
            && !matches!(scheme.as_str(), "socks5" | "socks5h")
        {
            exclusions.clear();
            let target = "all".to_owned();
            return Routes::from([(Mount { target, ..mount }, route)]);
        }
        mounts.insert(mount, route);
    }
    mounts
}

fn raw_host(name: &str) -> Option<String> {
    if let Some(inner) = name.strip_prefix('[')
        && let Some(ip) = inner.strip_suffix(']')
    {
        return (ip.is_ascii() && ipv6(ip)).then(|| name.to_owned());
    }
    // A proxy uses raw_host, so an ASCII A-label never goes through URL.host's IDNA decoder.
    let mut lower = name.to_ascii_lowercase();
    if !name.is_empty() && (!name.is_ascii() || !lower.starts_with("xn--")) {
        lower = hostname(name, proxy_label)?;
    }
    Some(utf8_percent_encode(&lower, HOST).to_string())
}

fn port(text: &str, original: &str, default: u16) -> Option<(Option<u16>, usize)> {
    if text.is_empty() {
        return Some((Some(default), 0));
    }
    let raw = text.trim();
    let number = decimal_port(raw)?;
    let value = u16::try_from(number).ok();
    if original.bytes().all(|byte| byte.is_ascii_lowercase()) && value == Some(default) {
        return Some((value, 0));
    }
    // Even an integer too wide to dial counts in the serialized authority.
    let plain = raw.replace(['+', '-', '_'], "");
    let significant = plain.trim_start_matches(|ch: char| DECIMAL_ZEROS.contains(ch));
    let digits = significant.chars().count().max(1);
    let prefix = if number.is_negative() { 2_usize } else { 1 };
    Some((value, prefix.saturating_add(digits)))
}

fn path_without_dots(path: &str) -> String {
    let mut segments = Vec::new();
    for part in path.split('/') {
        match part {
            ".." if segments.len() > 1 => {
                segments.pop();
            }
            "." | ".." => {}
            other => segments.push(other),
        }
    }
    segments.join("/")
}

fn copy_fits(fields: &Captures<'_>, host: &str, port_width: usize) -> bool {
    let field = |key| fields.name(key).map_or("", |found| found.as_str());
    let path = path_without_dots(field("path"));
    let suffix = host.len().saturating_add(port_width).saturating_add(1);
    [
        (field("user"), USER, suffix),
        (path.as_str(), PATH, 0),
        (field("query"), QUERY, 0),
        (field("fragment"), FRAGMENT, 0),
    ]
    .iter()
    .all(|&(value, set, extra)| {
        let length = utf8_percent_encode(value, set).map(str::len).sum::<usize>();
        length.saturating_add(extra) <= LIMIT
    })
}

fn server(name: &str, fields: &Captures<'_>, scheme: String, default: u16) -> Option<ProxyRoute> {
    let field = |key| fields.name(key).map_or("", |found| found.as_str());
    let mut host = match fields.name("ip") {
        Some(ip) => raw_host(&format!("[{}]", ip.as_str()))?,
        None => raw_host(field("name"))?,
    };
    let (number, width) = port(field("port"), field("scheme"), default)?;
    if !matches!(scheme.as_str(), "http" | "https") {
        return Some(Unsupported { scheme });
    }
    let user = field("user");
    let (login, secret) = user.split_once(':').unwrap_or((user, ""));
    let credentials = if login.is_empty() && secret.is_empty() {
        None
    } else {
        copy_fits(fields, &host, width).then_some(())?;
        host = raw_host(&host)?;
        let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
        Some(ProxyCredentials {
            username: decode(login),
            password: SecretString::from(decode(secret)),
        })
    };
    let Some(port) = number.filter(|_| !host.is_empty()) else {
        let failed = name.to_owned();
        return Some(Invalid { name: failed });
    };
    Some(Forward(Arc::new(ProxyServer {
        host,
        port,
        credentials,
    })))
}

pub(in crate::proxy) fn httpx_settings(name: &str, value: &str) -> Option<(Mount, ProxyRoute)> {
    let prefix = if value.contains("://") { "" } else { "http://" };
    let input = format!("{prefix}{value}");
    if input.chars().count() > LIMIT || input.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let pattern = format!(r"{MOUNT}(?:\?(?<query>[^#]*))?(?:#(?<fragment>.*))?$");
    let fields = Regex::new(&pattern).ok()?.captures(&input)?;
    let protocol = fields.name("scheme")?.as_str().to_ascii_lowercase();
    let target = name.to_owned();
    let (scheme, default) = match protocol.as_str() {
        "https" => (Scheme::Https, 443),
        _ => (Scheme::Http, 80),
    };
    let route = server(name, &fields, protocol, default)?;
    Some((Mount { target, scheme }, route))
}
